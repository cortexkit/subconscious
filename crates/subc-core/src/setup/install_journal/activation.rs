use super::{Action, Build, Journal, Live, Step, Undo};
use crate::setup::restart_wait::{Draining, RestartWait};
use crate::setup::runtime::pause_after_look;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(in crate::setup) enum Intent {
    Module { enabled: bool },
    Daemon { registered: bool },
}

pub(in crate::setup) struct Prior {
    pub live: Option<Live>,
    intent: Option<Intent>,
}

impl Prior {
    pub fn module(live: Option<Live>, enabled: bool) -> Self {
        Self {
            live,
            intent: Some(Intent::Module { enabled }),
        }
    }

    pub fn unconfigured_module() -> Self {
        Self {
            live: None,
            intent: None,
        }
    }

    /// The service had no such module.
    pub fn is_unconfigured(&self) -> bool {
        self.intent.is_none() && self.live.is_none()
    }

    pub fn module_enabled(&self) -> bool {
        self.intent == Some(Intent::Module { enabled: true })
    }

    pub fn module_disabled(&self) -> bool {
        self.intent == Some(Intent::Module { enabled: false })
    }
}

pub(in crate::setup) trait Control {
    /// Results come from the authenticated daemon or manager. An observation
    /// failure is not evidence that the service stopped.
    fn live(&mut self, module: Option<&str>) -> Result<Option<Live>, String>;
    fn stop(&mut self, module: Option<&str>) -> Result<(), String>;
    /// Stop a module that comes back with another program. This can return
    /// before the module has ended.
    fn stop_for_update(&mut self, module: &str) -> Result<(), String> {
        self.stop(Some(module))
    }
    fn start(&mut self, module: Option<&str>) -> Result<(), String>;
    fn restart(&mut self, module: Option<&str>) -> Result<(), String>;
    fn capture(&mut self, module: Option<&str>) -> Result<Prior, String> {
        capture_with_intent(self, module)
    }
    fn intent(&mut self, _module: Option<&str>) -> Result<Option<Intent>, String> {
        Ok(None)
    }
    fn restore_daemon_registration(&mut self, _registered: bool) -> Result<(), String> {
        Ok(())
    }
    fn daemon_live(&mut self) -> Result<bool, String> {
        Ok(true)
    }
    fn module_supervised(&mut self, _module: &str) -> Result<bool, String> {
        Ok(true)
    }
    /// Whether the service manager has stopped trying to start the daemon.
    fn daemon_gave_up(&mut self) -> bool {
        false
    }
    /// Adds the daemon's own words about its failed start to `error`.
    fn explain_failed_start(&mut self, error: String) -> String {
        error
    }
    /// The daemon's report that `module`'s old process is still draining.
    fn draining(&mut self, _module: &str) -> Option<Draining> {
        None
    }

    fn same_process(
        &mut self,
        module: Option<&str>,
        before: Option<&Live>,
    ) -> Result<bool, String> {
        Ok(self.live(module)?.as_ref() == before)
    }

    fn stop_instruction(&self, module: Option<&str>) -> String {
        module.map_or_else(
            || "ck daemon stop".into(),
            |module| format!("ck module stop {module}"),
        )
    }

    fn matches_process(
        &mut self,
        module: Option<&str>,
        before: Option<&Live>,
        after: Option<&Build>,
    ) -> Result<bool, String> {
        let live = self.live(module)?;
        Ok(match (after, live) {
            (None, None) => true,
            (Some(expected), Some(live)) => {
                &live.build == expected
                    && before.is_none_or(|before| before.identity != live.identity)
            }
            _ => false,
        })
    }

    fn verify(&mut self, module: Option<&str>, expected: Option<&Build>) -> Result<bool, String> {
        Ok(self.live(module)?.as_ref().map(|live| &live.build) == expected)
    }
}

pub(in crate::setup) fn prepare(
    journal: &mut Journal,
    target: &Path,
    module: Option<&str>,
    after: Option<Build>,
    control: &mut impl Control,
) -> Result<usize, String> {
    let before = capture(control, module)?;
    prepare_with_before(journal, target, module, before, after)
}

pub(in crate::setup) fn capture(
    control: &mut impl Control,
    module: Option<&str>,
) -> Result<Prior, String> {
    control.capture(module)
}

fn capture_with_intent(
    control: &mut (impl Control + ?Sized),
    module: Option<&str>,
) -> Result<Prior, String> {
    let intent = control.intent(module)?;
    let live = match module {
        Some(module) if intent.is_none() && !control.module_supervised(module)? => None,
        _ => control.live(module)?,
    };
    Ok(Prior { live, intent })
}

/// For image-based proof, capture the old process before its executable is
/// replaced. Once that name holds new bytes, image agreement no longer proves
/// the identity of the old process.
pub(in crate::setup) fn prepare_with_before(
    journal: &mut Journal,
    target: &Path,
    module: Option<&str>,
    before: Prior,
    after: Option<Build>,
) -> Result<usize, String> {
    journal.prepare(Step {
        target: target.to_owned(),
        action: Action::Activation {
            module: module.map(str::to_owned),
            before: before.live,
            after,
            before_intent: before.intent,
        },
    })
}

pub(in crate::setup) fn verify(step: &Step, control: &mut impl Control) -> Result<bool, String> {
    let (module, before, after) = facts(step);
    control.matches_process(module, before, after)
}

pub(in crate::setup) fn can_replay(
    step: &Step,
    control: &mut impl Control,
) -> Result<bool, String> {
    let (module, before, _) = facts(step);
    control.same_process(module, before)
}

pub(in crate::setup) fn replay(step: &Step, control: &mut impl Control) -> Result<(), String> {
    let (module, before, after) = facts(step);
    if !can_replay(step, control)? {
        // The process can move on its own between the write-ahead and this
        // replay: a rescan that already started the module may finish
        // registering in that window. When the process now running is exactly
        // the build this step was going to start, the step's goal is met and
        // nothing is left to do; any other change is still refused.
        if verify(step, control)? {
            return Ok(());
        }
        return Err(refusal(
            step,
            "running process has changed since write-ahead",
        ));
    }
    match (before, after) {
        (_, None) => control.stop(module),
        (None, Some(_)) => control.start(module),
        (Some(_), Some(_)) => control.restart(module),
    }?;
    wait_verified(step, control)
}

/// Stop `module` for its update and wait until its process has ended, as long as
/// a restart may take. It finishes its work first, as before a restart.
pub(in crate::setup) fn stop_for_update(
    control: &mut impl Control,
    module: &str,
    completion: std::time::Duration,
) -> Result<(), String> {
    control.stop_for_update(module)?;
    let mut wait = RestartWait::new(completion, std::time::Instant::now());
    let _quiet = quiet_wait(Some(module));
    loop {
        let began = std::time::Instant::now();
        // No answer says nothing about the process.
        let ended = control
            .same_process(Some(module), None)
            .is_ok_and(|ended| ended)
            && control
                .intent(Some(module))
                .is_ok_and(|intent| intent == Some(Intent::Module { enabled: false }));
        if ended {
            return Ok(());
        }
        follow_drain(&mut wait, Some(module), control);
        if wait.expired(std::time::Instant::now()) {
            return Err(format!(
                "{} didn't end in time, so it keeps its old version. Start the update again later.",
                crate::setup::Component::module_display_name(module).unwrap_or(module)
            ));
        }
        std::thread::sleep(pause_after_look(began.elapsed(), LOOK_AGAIN));
    }
}

pub(super) fn start_new_again(step: &Step, control: &mut impl Control) -> Result<(), String> {
    let (module, _, _) = facts(step);
    if !control.daemon_live()? {
        return Err(daemon_needed(step, "daemon is not running"));
    }
    // The command that placed it may have stopped it before that.
    let stopped = control.intent(module).ok().flatten() == Some(Intent::Module { enabled: false });
    let works = if stopped {
        control.start(module)
    } else {
        control.restart(module)
    }
    .and_then(|()| wait_verified(step, control));
    if let Err(error) = works {
        crate::setup::presentation::log(format!(
            "the new version stays, because its data was updated: {error}"
        ));
    }
    Ok(())
}

pub(in crate::setup) fn wait_verified(
    step: &Step,
    control: &mut impl Control,
) -> Result<(), String> {
    let (module, _, after) = facts(step);
    let starts_daemon = module.is_none() && after.is_some();
    let mut wait = restart_wait();
    let _quiet = quiet_wait(module);
    loop {
        let began = std::time::Instant::now();
        let result = verify(step, control);
        if result.as_ref().is_ok_and(|verified| *verified) {
            return Ok(());
        }
        follow_drain(&mut wait, module, control);
        let gave_up = starts_daemon && control.daemon_gave_up();
        if gave_up || wait.expired(std::time::Instant::now()) {
            let error = match result {
                _ if gave_up => refusal(step, GAVE_UP),
                Err(error) => refusal(step, &error),
                Ok(_) => refusal(
                    step,
                    "candidate did not become ready with the expected build and process identity",
                ),
            };
            return Err(if starts_daemon {
                control.explain_failed_start(error)
            } else {
                error
            });
        }
        std::thread::sleep(pause_after_look(began.elapsed(), LOOK_AGAIN));
    }
}

const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_millis(100);
const GAVE_UP: &str = "the service manager stopped trying to start the service";

fn quiet_wait(module: Option<&str>) -> crate::setup::presentation::Wait {
    crate::setup::presentation::waiting(module.unwrap_or("the CortexKit service"))
}

fn restart_wait() -> RestartWait {
    RestartWait::new(
        crate::setup::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
        std::time::Instant::now(),
    )
}

/// Keeps waiting while the module's old process finishes its work, and says so.
fn follow_drain(wait: &mut RestartWait, module: Option<&str>, control: &mut impl Control) {
    let Some(module) = module else { return };
    let said = wait.follow(std::time::Instant::now(), module, || {
        control.draining(module)
    });
    if let Some(line) = said {
        crate::setup::messages::progress(line);
    }
}

pub(in crate::setup) fn daemon_build(value: &serde_json::Value) -> Result<Build, String> {
    let field = |name, length| {
        value
            .get(name)
            .and_then(serde_json::Value::as_str)
            .filter(|text| {
                text.len() == length && text.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .map(str::to_owned)
            .ok_or_else(|| format!("service build does not report {name}"))
    };
    Ok(Build::Declared {
        git_sha: field("build_git_sha", 40)?,
        lock_digest: field("build_lock_digest", 64)?,
    })
}

pub(in crate::setup) fn installed_daemon_build(path: &Path) -> Result<Build, String> {
    let output = crate::setup::components::run_probe_tolerating_text_busy(
        path,
        "--build-info",
        crate::setup::components::ProbeSubject::PlacedBySetup,
    )
    .map_err(|error| format!("could not read build from {}: {error}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} did not report its offline build identity",
            path.display()
        ));
    }
    let value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("invalid build identity from {}: {error}", path.display()))?;
    daemon_build(&value)
}

pub(in crate::setup) fn module_build(
    expected_declaration: Option<&Build>,
    value: &serde_json::Value,
    placed_image_digest: Option<String>,
    placed_image: &Path,
) -> Result<Build, String> {
    if let Some(expected) = expected_declaration {
        let actual = daemon_build(&value["module_declared"]["build"])?;
        if &actual != expected {
            return Err(
                "authenticated module declaration differs from the verified release build".into(),
            );
        }
        return Ok(actual);
    }

    // The release does not say what the module would declare. Compare the
    // authenticated process's image to the file whose bytes we verified.
    let observed = &value["daemon_observed"];
    if observed["running_image"]["status"] != "match"
        && !spawned_after_placement(observed, placed_image)
    {
        return Err("authenticated module provenance does not match the placed executable".into());
    }
    let sha256 = placed_image_digest.ok_or("managed module executable disappeared")?;
    Ok(Build::Image { sha256 })
}

/// On Linux a module that turns off its own dumpable flag (the vault does, so
/// other processes of the same user can't read its memory) also hides
/// `/proc/<pid>/exe`, so the daemon can't hash the running image. The daemon
/// still confirms the process's pid and start time before it reports that
/// reason. The process then runs the placed bytes when the daemon spawned it
/// from the placed path after the file got there: placement renames the file
/// into place, which sets its change time, so a process spawned earlier, from
/// the old file, started before that time.
fn spawned_after_placement(observed: &serde_json::Value, placed_image: &Path) -> bool {
    if observed["running_image"]["status"] != "unavailable"
        || observed["running_image"]["reason"] != "running_executable_permission_denied"
        || observed["spawned_from"].as_str().map(Path::new) != Some(placed_image)
    {
        return false;
    }
    let Some(spawned_at_ms) = observed["spawned_at_ms"].as_u64() else {
        return false;
    };
    changed_at_ms(placed_image).is_some_and(|changed_at_ms| spawned_at_ms >= changed_at_ms)
}

#[cfg(unix)]
fn changed_at_ms(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path).ok()?;
    let seconds = u64::try_from(metadata.ctime()).ok()?;
    let millis = u64::try_from(metadata.ctime_nsec()).ok()? / 1_000_000;
    seconds.checked_mul(1000)?.checked_add(millis)
}

#[cfg(not(unix))]
fn changed_at_ms(_path: &Path) -> Option<u64> {
    None
}

pub(in crate::setup) fn undo(
    step: &Step,
    phase: Undo,
    control: &mut impl Control,
) -> Result<(), String> {
    let (module, before, after) = facts(step);
    let Action::Activation { before_intent, .. } = &step.action else {
        unreachable!()
    };
    if module.is_some() && phase != Undo::Restore {
        let live = control.daemon_live().map_err(|error| {
            if phase == Undo::Reactivate {
                daemon_needed(step, &error)
            } else {
                refusal(step, &error)
            }
        })?;
        if !live {
            return if phase == Undo::Quiesce {
                Ok(())
            } else {
                Err(daemon_needed(step, "service is not running"))
            };
        }
    }
    match phase {
        Undo::Quiesce => {
            if let Some(module) = module {
                if !control.module_supervised(module)? {
                    return Ok(());
                }
            }
            if before.is_some() && control.same_process(module, before).is_ok_and(|same| same) {
                return Ok(());
            }
            let is_off = module.is_some()
                && control
                    .intent(module)
                    .is_ok_and(|intent| intent == Some(Intent::Module { enabled: false }))
                && control.same_process(module, None).is_ok_and(|ended| ended);
            if is_off {
                // The update has stopped it, and no start is queued. Another
                // stop would end the programs that a module keeps running over a
                // restart, such as the terminals it hosts.
                return Ok(());
            }
            // A requested start can still be queued while it has no PID.
            // Cancel it before restoring any files, even if no process is visible.
            control.stop(module)?;
            wait_for_build(
                step,
                control,
                module,
                None,
                "the replacement is still running",
            )?;
        }
        Undo::Restore => {}
        Undo::Reactivate => {
            let expected = before.map(|live| &live.build);
            let command = control.stop_instruction(module);
            let message = |detail: &str| {
                format!("{detail}; stop it with `{command}`, then rerun the installer command")
            };
            if let Some(module) = module {
                if let Some(Intent::Module { enabled }) = before_intent {
                    if expected.is_none() || !enabled {
                        let current = control
                            .intent(Some(module))
                            .map_err(|error| daemon_needed(step, &error))?;
                        if current != Some(Intent::Module { enabled: *enabled }) {
                            if *enabled {
                                control.start(Some(module))?;
                            } else if current.is_some() {
                                control.stop(Some(module))?;
                            }
                        }
                        if after.is_none() && expected.is_none() && !enabled {
                            // Restoring supervision can briefly spawn a module
                            // that was stopped before removal. Wait for its exit.
                            wait_for_build(
                                step,
                                control,
                                Some(module),
                                None,
                                "the restored module did not stop",
                            )?;
                        }
                        // An enabled module in backoff may have no process to verify yet.
                        return Ok(());
                    }
                } else if before.is_none()
                    && !control
                        .module_supervised(module)
                        .map_err(|error| daemon_needed(step, &error))?
                {
                    return Ok(());
                }
            }
            let restored = match control.verify(module, expected) {
                // On macOS, putting the service's registration back has just
                // started it, and it doesn't answer yet.
                Err(error) if module.is_none() && expected.is_some() => {
                    wait_for_build(step, control, module, expected, &message(&error))
                        .map(|()| true)?
                }
                result => result.map_err(|error| refusal(step, &message(&error)))?,
            };
            if restored {
                // A stop can change the enabled bit before the original
                // process has exited. Restore that bit even if the old image
                // is still live, so a timed-out stop does not leave it disabled.
                if let (Some(module), Some(Intent::Module { enabled: true })) =
                    (module, before_intent)
                {
                    if control.intent(Some(module))? == Some(Intent::Module { enabled: false }) {
                        control.start(Some(module))?;
                    }
                }
            } else {
                if expected.is_none()
                    || control
                        .live(module)
                        .map_err(|error| refusal(step, &message(&error)))?
                        .is_some()
                {
                    return Err(refusal(step, &message("live state did not match the recorded original after restoring the files")));
                }
                control.start(module)?;
                wait_for_build(
                    step,
                    control,
                    module,
                    expected,
                    &message("starting the previous release did not restore the recorded build"),
                )?;
            }
            if let Some(Intent::Daemon { registered }) = before_intent {
                control
                    .restore_daemon_registration(*registered)
                    .map_err(|error| refusal(step, &error))?;
            }
        }
    }
    Ok(())
}

pub(super) fn previously_supervised_removal(step: &Step) -> Option<&str> {
    match &step.action {
        Action::Activation {
            module: Some(module),
            before,
            after: None,
            before_intent,
        } if before.is_some() || matches!(before_intent, Some(Intent::Module { .. })) => {
            Some(module)
        }
        _ => None,
    }
}

pub(super) fn undo_with_store_fallback(
    step: &Step,
    phase: Undo,
    control: &mut impl Control,
) -> Result<(), String> {
    use crate::window::upgrade_recording::record;
    if let (
        Undo::Reactivate,
        Action::Activation {
            module: Some(module),
            ..
        },
    ) = (phase, &step.action)
    {
        // The new version is stopped and the old program is back. It must not
        // start on data that the new version has updated.
        let mut noted = false;
        record(|recording| {
            noted = recording.puts_data_back(module);
            Ok(())
        })?;
        if noted {
            put_data_back(step, module, control)?;
        }
    }
    let result = undo(step, phase, control);
    if let (
        Ok(()),
        Undo::Reactivate,
        Action::Activation {
            module: Some(module),
            ..
        },
    ) = (&result, phase, &step.action)
    {
        let mut stopped = false;
        record(|recording| {
            stopped = recording.has_stopped(module);
            Ok(())
        })?;
        if stopped && control.draining(module).is_some() {
            // The old process still finishes its work and then ends, because the
            // update has told it to. The service starts it again after that.
            if let Err(error) = control.start(Some(module)) {
                crate::setup::presentation::log(format!("{module} may stay stopped: {error}"));
            }
        }
    }
    if let (
        Err(_),
        Undo::Reactivate,
        Action::Activation {
            module: Some(module),
            ..
        },
    ) = (&result, phase, &step.action)
    {
        let mut has_copy = false;
        record(|recording| {
            has_copy = recording.has_armed_store(module)?;
            Ok(())
        })?;
        if has_copy {
            control.stop(Some(module))?;
            wait_for_build(step, control, Some(module), None, "the module did not stop")?;
            record(|recording| recording.latch_failed_reactivation(module))?;
            crate::setup::presentation::diagnostic(format!("{module} could not start on its older version because its data was already updated. Run `ck upgrade --undo` to put its data back."));
            return Ok(());
        }
    }
    result
}

fn put_data_back(step: &Step, module: &str, control: &mut impl Control) -> Result<(), String> {
    use crate::window::upgrade_recording::record;
    let (_, before, _) = facts(step);
    let mut runs = |live: Option<&Live>| {
        control
            .same_process(Some(module), live)
            .map_err(|error| daemon_needed(step, &error))
    };
    if before.is_some() && runs(before)? {
        // The old process never ended, so the new version never ran. It goes on
        // with its data, which has more in it than the copy.
        return record(|recording| recording.leave_data(module));
    }
    if !runs(None)? {
        // A restart that was asked for earlier can start it late.
        control.stop(Some(module))?;
        wait_for_build(step, control, Some(module), None, "the module did not stop")?;
    }
    record(|recording| recording.restore_data(module))
}

fn daemon_needed(step: &Step, reason: &str) -> String {
    refusal(
        step,
        &format!("{reason}; start the service, then rerun the installer command"),
    )
}

fn wait_for_build(
    step: &Step,
    control: &mut impl Control,
    module: Option<&str>,
    expected: Option<&Build>,
    failure: &str,
) -> Result<(), String> {
    let starts_daemon = module.is_none() && expected.is_some();
    let mut wait = restart_wait();
    let _quiet = quiet_wait(module);
    loop {
        let began = std::time::Instant::now();
        if control
            .verify(module, expected)
            .is_ok_and(|verified| verified)
        {
            return Ok(());
        }
        follow_drain(&mut wait, module, control);
        if starts_daemon && control.daemon_gave_up() {
            let error = refusal(step, &format!("{GAVE_UP}; {failure}"));
            return Err(control.explain_failed_start(error));
        }
        if wait.expired(std::time::Instant::now()) {
            return Err(refusal(step, failure));
        }
        std::thread::sleep(pause_after_look(began.elapsed(), LOOK_AGAIN));
    }
}

fn facts(step: &Step) -> (Option<&str>, Option<&Live>, Option<&Build>) {
    let Action::Activation {
        module,
        before,
        after,
        ..
    } = &step.action
    else {
        unreachable!("service operation requires an activation step")
    };
    (module.as_deref(), before.as_ref(), after.as_ref())
}

fn refusal(step: &Step, reason: &str) -> String {
    let (module, _, _) = facts(step);
    let name = step.target.display();
    let module = module.map_or(String::new(), |module| format!(" ({module})"));
    format!("refusal: journaled activation {name}{module}: {reason}")
}

pub(super) mod system;
#[cfg(test)]
mod tests;
