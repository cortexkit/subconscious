use super::{Action, Build, Journal, Live, Step, Undo};
use crate::setup::restart_wait::{DrainDisplay, DrainDisplayMode, DrainKey, Draining, RestartWait};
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

/// What the service says to a stop for an update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::setup) enum StopAnswer {
    /// The module stops because of this request.
    Stopped,
    /// The module was switched off already, so somebody else has done it.
    WasOff,
    /// The request was sent, and its answer got lost.
    Unknown,
    /// An older service cannot prove that a carried container ended.
    HelpersUnsupported,
    /// The stop was sent, but did not prove that the helpers ended.
    HelpersNotEnded,
}

pub(in crate::setup) trait Control {
    /// Results come from the authenticated daemon or manager. An observation
    /// failure is not evidence that the service stopped.
    fn live(&mut self, module: Option<&str>) -> Result<Option<Live>, String>;
    fn stop(&mut self, module: Option<&str>) -> Result<(), String>;
    /// Stop a module that comes back with another program. This can return
    /// before the module has ended.
    fn stop_for_update(&mut self, module: &str) -> Result<StopAnswer, String> {
        self.stop(Some(module)).map(|()| StopAnswer::Stopped)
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
    /// Why the service is no longer expected to start during this wait.
    fn reason_to_stop_waiting_for_daemon(&mut self) -> Option<&'static str> {
        None
    }
    /// Adds the daemon's own words about its failed start to `error`.
    fn explain_failed_start(&mut self, error: String) -> String {
        error
    }
    /// The daemon's report that `module`'s old process is still draining.
    fn draining(&mut self, _module: &str) -> Result<Option<Draining>, String> {
        Ok(None)
    }

    fn offers_drain_now(&self) -> bool {
        false
    }

    fn drain_now(&self, _module: &str) -> bool {
        false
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

pub(in crate::setup) enum SetupStart {
    Verified,
    Absent,
    Conflict(String),
}

pub(in crate::setup) fn can_replay(
    step: &Step,
    control: &mut impl Control,
) -> Result<bool, String> {
    let (module, before, _) = facts(step);
    control.same_process(module, before)
}

pub(in crate::setup) fn replay(step: &Step, control: &mut impl Control) -> Result<(), String> {
    if request_activation(step, control)? {
        wait_verified(step, control)?;
    }
    Ok(())
}

/// Send the start, stop or restart request without waiting for its result.
/// False means the requested process was already observed.
pub(in crate::setup) fn request_activation(
    step: &Step,
    control: &mut impl Control,
) -> Result<bool, String> {
    let (module, before, after) = facts(step);
    if !can_replay(step, control)? {
        // The process can move on its own between the write-ahead and this
        // replay: a rescan that already started the module may finish
        // registering in that window. When the process now running is exactly
        // the build this step was going to start, the step's goal is met and
        // nothing is left to do; any other change is still refused.
        if verify(step, control)? {
            return Ok(false);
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
    Ok(true)
}

/// Stop `module` for its update and wait until its process has ended, as long as
/// a restart may take. It finishes its work first, as before a restart.
///
/// `claim` writes down whether the update is what stops the module, always before
/// that can be true: whoever finds the update cut off then knows whether to start
/// the module again. Returns whether the update has stopped it. `keeps` is the
/// version that the module has if it doesn't end: "old" or "new".
pub(in crate::setup) fn stop_for_update(
    control: &mut impl Control,
    module: &str,
    keeps: &str,
    completion: std::time::Duration,
    mut claim: impl FnMut(bool) -> Result<(), String>,
) -> Result<bool, String> {
    // A module that finishes its work after the person stopped it still has a
    // process, but its switch is off.
    let by_update = if is_switched_off(control, module) {
        false
    } else {
        claim(true)?;
        match control.stop_for_update(module)? {
            StopAnswer::Stopped => true,
            StopAnswer::WasOff => false,
            StopAnswer::Unknown => {
                // The module was on a moment ago, and the service takes longer
                // for its answer whenever the module has work to finish. If the
                // claim were dropped, every such module would stay off.
                crate::setup::presentation::log(format!(
                    "no answer to the stop of {module} for its update; it counts as stopped by the update"
                ));
                true
            }
            StopAnswer::HelpersUnsupported | StopAnswer::HelpersNotEnded => {
                return Err(
                    "CortexKit could not confirm that the programs the module started have ended."
                        .into(),
                );
            }
        }
    };
    if !by_update {
        claim(false)?;
    }
    let mut wait = RestartWait::new(completion, std::time::Instant::now());
    let mut display = SetupDrainDisplay::new(Some(module));
    let _quiet = quiet_wait(Some(module));
    loop {
        let began = std::time::Instant::now();
        // No answer says nothing about the process.
        let ended = control
            .same_process(Some(module), None)
            .is_ok_and(|ended| ended)
            && is_switched_off(control, module);
        if ended {
            return Ok(by_update);
        }
        display.follow(&mut wait, Some(module), control);
        if wait.expired(std::time::Instant::now()) {
            return Err(format!(
                "{} didn't end in time, so it keeps its {keeps} version. Start the update again later.",
                crate::setup::Component::module_display_name(module).unwrap_or(module)
            ));
        }
        std::thread::sleep(pause_after_look(began.elapsed(), LOOK_AGAIN));
    }
}

/// The switch alone. Its process can still be there. No answer counts as on.
fn is_switched_off(control: &mut (impl Control + ?Sized), module: &str) -> bool {
    control
        .intent(Some(module))
        .is_ok_and(|intent| intent == Some(Intent::Module { enabled: false }))
}

/// Whether nothing of `module` runs and the service won't start it by itself.
pub(in crate::setup) fn is_down(control: &mut impl Control, module: &str) -> Result<bool, String> {
    Ok(control.same_process(Some(module), None)?
        && control.intent(Some(module))? == Some(Intent::Module { enabled: false }))
}

/// Whether the new program of a module may have run. Its files are in their
/// place, and the service starts a module that ends by itself again from there.
pub(in crate::setup) fn new_may_have_run(
    step: &Step,
    control: &mut impl Control,
) -> Result<bool, String> {
    let (Some(module), before, _) = facts(step) else {
        return Ok(false);
    };
    if before.is_some() && control.same_process(Some(module), before)? {
        // The old process never ended.
        return Ok(false);
    }
    // While a module is switched off, only a person starts it.
    Ok(!is_down(control, module)?)
}

pub(super) fn start_new_again(step: &Step, control: &mut impl Control) -> Result<(), String> {
    let (module, _, _) = facts(step);
    // A service that starts later starts its modules by itself.
    if !control.daemon_live()? || verify(step, control)? {
        return Ok(());
    }
    // The command that placed it may have stopped it before that.
    let stopped = module.is_some_and(|module| is_switched_off(control, module));
    let works = if stopped {
        control.start(module)
    } else {
        control.restart(module)
    }
    .and_then(|()| wait_verified(step, control));
    if let Err(error) = works {
        crate::setup::presentation::log(format!(
            "the new version stays although it didn't start: {error}"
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
    let mut display = SetupDrainDisplay::new(module);
    let _quiet = quiet_wait(module);
    loop {
        let began = std::time::Instant::now();
        let result = verify(step, control);
        if result.as_ref().is_ok_and(|verified| *verified) {
            return Ok(());
        }
        display.follow(&mut wait, module, control);
        let failed_start = starts_daemon
            .then(|| control.reason_to_stop_waiting_for_daemon())
            .flatten();
        if failed_start.is_some() || wait.expired(std::time::Instant::now()) {
            let error = match (failed_start, result) {
                (Some(reason), _) => refusal(step, reason),
                (None, Err(error)) => refusal(step, &error),
                (None, Ok(_)) => refusal(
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

fn quiet_wait(module: Option<&str>) -> crate::setup::presentation::Wait {
    crate::setup::presentation::waiting(module.unwrap_or("the CortexKit service"))
}

fn restart_wait() -> RestartWait {
    RestartWait::new(
        crate::setup::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
        std::time::Instant::now(),
    )
}

struct SetupDrainDisplay<'a> {
    display: DrainDisplay,
    stream: Option<crate::setup::restart_wait::WaitStream<'a>>,
    offers_restart_now: Option<bool>,
    screen_key: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    attempted: bool,
    showing_report: bool,
}

impl<'a> SetupDrainDisplay<'a> {
    fn new(module: Option<&'a str>) -> Self {
        use crate::setup::{
            presentation::{self, DrainInput},
            restart_wait::WaitStream,
            Component,
        };
        Self {
            display: DrainDisplay::new(match presentation::drain_input() {
                Some(DrainInput::Plain(_)) => DrainDisplayMode::Rendered,
                Some(DrainInput::Screen(_)) => DrainDisplayMode::Managed,
                None if presentation::is_listening()
                    || crate::setup::messages::keeping_output() =>
                {
                    DrainDisplayMode::Lines
                }
                None => DrainDisplayMode::Terminal,
            }),
            stream: module.map(|module| {
                let part = Component::ALL
                    .into_iter()
                    .find(|component| component.module_id() == Some(module));
                let part = match part {
                    Some(component) => component.label(),
                    None => module,
                };
                WaitStream::new(part, module)
            }),
            offers_restart_now: None,
            screen_key: None,
            attempted: false,
            showing_report: false,
        }
    }

    fn follow(&mut self, wait: &mut RestartWait, module: Option<&str>, control: &mut impl Control) {
        use crate::setup::{
            presentation::{self, DrainInput},
            restart_wait::{press_r, restarting_line},
        };
        use std::sync::atomic::Ordering;

        let Some(module) = module else { return };
        let now = std::time::Instant::now();
        if let Some(draining) = wait.observe(now, || control.draining(module).map_err(|_| ())) {
            match draining {
                Some(draining) => {
                    if let Some(detail) = draining.detail() {
                        if let Some(stream) = &mut self.stream {
                            stream.observe(now, detail);
                        }
                        let screen = match presentation::drain_input() {
                            Some(DrainInput::Screen(input)) => Some(input),
                            _ => None,
                        };
                        let offers = !self.attempted
                            && (screen.is_some() || self.display.can_offer_key())
                            && *self
                                .offers_restart_now
                                .get_or_insert_with(|| control.offers_drain_now());
                        if let Some(mut line) = self.display.observe(now, module, detail, offers) {
                            let screen = screen.filter(|_| offers);
                            if screen.is_some() {
                                line.push(' ');
                                line.push_str(&press_r());
                            }
                            self.showing_report = true;
                            Self::render(module, line);
                            if let Some(screen) = screen {
                                self.screen_key.get_or_insert_with(|| screen());
                            }
                        }
                    } else if let Some(line) = wait.tell_legacy(now, module, &draining) {
                        crate::setup::messages::progress(line);
                    }
                }
                None => {
                    self.display.end();
                    if let Some(stream) = &mut self.stream {
                        stream.end();
                    }
                    self.screen_key = None;
                    if std::mem::take(&mut self.showing_report)
                        && !self.attempted
                        && presentation::is_listening()
                    {
                        Self::render(module, "restarting".into());
                    }
                }
            }
        }
        let key = if self
            .screen_key
            .as_ref()
            .is_some_and(|registered| registered.swap(false, Ordering::Relaxed))
        {
            Ok(Some(DrainKey::RestartNow))
        } else {
            self.display.key()
        };
        match key {
            Ok(Some(DrainKey::RestartNow)) => {
                self.display.end();
                self.screen_key = None;
                let ended = control.drain_now(module);
                self.attempted = ended;
                self.display.requested(module, ended);
                if ended {
                    if let Some(stream) = &mut self.stream {
                        stream.end();
                    }
                    if presentation::is_listening() {
                        Self::render(module, restarting_line(module));
                    }
                }
            }
            Ok(Some(DrainKey::Interrupted)) => {
                self.display.end();
                if let Some(DrainInput::Plain(Some(stopped))) = presentation::drain_input() {
                    // Let the interactive installer unwind the current changes
                    // before leaving, just as it does on a normal interrupt.
                    stopped.store(true, Ordering::Relaxed);
                    self.attempted = true;
                } else {
                    std::process::exit(130);
                }
            }
            Err(_) => self.display.end(),
            Ok(None) => {}
        }
    }

    fn render(module: &str, line: String) {
        use crate::setup::{presentation, Component};
        if presentation::is_listening() {
            if let Some(component) = Component::ALL
                .into_iter()
                .find(|component| component.module_id() == Some(module))
            {
                presentation::working(component, line);
                return;
            }
        }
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
    daemon_build(&offline_daemon_build(
        path,
        super::super::components::ProbeSubject::PlacedBySetup,
    )?)
}

pub(in crate::setup) fn offline_daemon_build(
    path: &Path,
    subject: super::super::components::ProbeSubject,
) -> Result<serde_json::Value, String> {
    let output =
        crate::setup::components::run_probe_tolerating_text_busy(path, "--build-info", subject)
            .map_err(|error| format!("could not read build from {}: {error}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} did not report its offline build identity",
            path.display()
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("invalid build identity from {}: {error}", path.display()))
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
    let result = undo(step, phase, control);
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

/// Have a module started again whose old process still finishes its work and then
/// ends, because the update had told it to.
pub(super) fn start_if_draining(step: &Step, control: &mut impl Control) {
    let (Some(module), _, _) = facts(step) else {
        return;
    };
    if matches!(control.draining(module), Ok(Some(_))) {
        if let Err(error) = control.start(Some(module)) {
            crate::setup::presentation::log(format!("{module} may stay stopped: {error}"));
        }
    }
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
    let mut display = SetupDrainDisplay::new(module);
    let _quiet = quiet_wait(module);
    loop {
        let began = std::time::Instant::now();
        if control
            .verify(module, expected)
            .is_ok_and(|verified| verified)
        {
            return Ok(());
        }
        display.follow(&mut wait, module, control);
        let failed_start = starts_daemon
            .then(|| control.reason_to_stop_waiting_for_daemon())
            .flatten();
        if failed_start.is_some() || wait.expired(std::time::Instant::now()) {
            let error = match failed_start {
                Some(reason) => refusal(step, &format!("{reason}; {failure}")),
                None => refusal(step, failure),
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

pub(in crate::setup) mod system;
#[cfg(test)]
mod tests;
