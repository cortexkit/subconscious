//! Read the local module configuration and run bounded contract checks.

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use serde_json::json;
use subc_control::ModuleProtocol;
use subc_daemon::daemon_config::{self, DaemonConfigError};

use super::{Finding, Interrupt, Layer, ModuleCheck, ModuleOutcome, ModuleRestart, Severity};
use crate::setup::setup_steps;
use cortexkit_doctor::Mode;

use {
    super::{program_fixes::Daemon, ModuleCheckMode, ModuleFixSkip, Programs},
    cortexkit_doctor::{runner, RunError},
    std::{collections::BTreeSet, sync::mpsc, thread, time::Duration},
};

/// A program and its validated check document, bound to the observed file.
#[derive(Debug)]
pub struct CheckedProgram {
    pub module_id: String,
    pub path: PathBuf,
    pub identity: subc_os::RetainedFileIdentity,
    pub check: cortexkit_doctor::CheckOutput,
    pub mode: Mode,
}

impl CheckedProgram {
    /// A point-in-time comparison, not a guarantee about a later path-based launch.
    pub fn unchanged(&self) -> bool {
        program_identity(&self.path) == Some(self.identity)
    }
}

#[cfg(unix)]
fn program_identity(path: &Path) -> Option<subc_os::RetainedFileIdentity> {
    subc_os::file_identity(path)
}

#[cfg(windows)]
fn program_identity(path: &Path) -> Option<subc_os::RetainedFileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;

    // Match the runner's path resolution, but compare the complete volume and
    // file ID from the opened image rather than a Unix inode or the path itself.
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)
        .ok()?;
    subc_os::retained_file_identity(&file).ok()
}

pub(super) struct ProgramConfig {
    pub path: PathBuf,
    pub runner: cortexkit_doctor::runner::Options,
    pub limits: cortexkit_doctor::runner::Limits,
    #[cfg(test)]
    pub admission: std::time::Duration,
    #[cfg(test)]
    pub identity_lookup: fn(&Path) -> Option<subc_os::RetainedFileIdentity>,
}

impl Default for ProgramConfig {
    fn default() -> Self {
        Self {
            path: daemon_config::default_config_path(),
            runner: cortexkit_doctor::runner::Options::new(),
            limits: cortexkit_doctor::runner::Limits::default(),
            #[cfg(test)]
            admission: std::time::Duration::from_secs(11),
            #[cfg(test)]
            identity_lookup: program_identity,
        }
    }
}

#[derive(Default)]
pub(super) struct ProgramChecks {
    pub modules: Vec<ModuleCheck>,
    pub findings: Vec<Finding>,
    pub checked: Vec<CheckedProgram>,
    completed: Vec<CompletedCheck>,
}

pub(super) struct CompletedCheck {
    pub(super) id: String,
    path: PathBuf,
    job: Job,
    mode: Option<Mode>,
    fallback: bool,
}

impl CompletedCheck {
    pub(super) fn classify(self, declared: &BTreeSet<String>) -> (ModuleCheck, Vec<Finding>) {
        let mut pass = ProgramChecks::default();
        let has_checks = declared.contains(&self.id);
        record(&mut pass, self, has_checks);
        (
            pass.modules.pop().expect("one outcome per check"),
            pass.findings,
        )
    }
}

impl ProgramChecks {
    pub(super) fn classify(&mut self, declared: &BTreeSet<String>) {
        for check in std::mem::take(&mut self.completed) {
            let has_checks = declared.contains(&check.id);
            record(self, check, has_checks);
        }
        self.modules.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    }
}

pub(super) fn diagnostic(
    id: &str,
    owner: Option<&str>,
    severity: Severity,
    summary: &str,
    evidence: serde_json::Value,
) -> Finding {
    let finding = Finding::new(
        format!("module_program.{id}"),
        Layer::ModuleProgram,
        severity,
        summary,
        evidence,
    );
    match owner {
        Some(owner) => finding.for_module(owner),
        None => finding,
    }
}

pub(super) fn check_all(
    config: &ProgramConfig,
    override_path: Option<&Path>,
    interrupt: &Interrupt,
    start: Instant,
    full: Option<FullChecks<'_>>,
) -> ProgramChecks {
    let (mut pass, jobs) = configured(config, override_path);
    if let Some(mut full) = full {
        for (id, path) in jobs {
            let (check, _, _) = full.check(id, path, config, &mut pass.findings, None);
            pass.completed.push(check);
        }
    } else {
        pass.completed = quick_checks(config, interrupt, start, jobs, |_| {}, |check| check);
    }
    pass
}

type ProgramJob = (String, PathBuf);

pub(super) fn configured(
    config: &ProgramConfig,
    override_path: Option<&Path>,
) -> (ProgramChecks, Vec<ProgramJob>) {
    let mut pass = ProgramChecks::default();
    if override_path.is_some() {
        pass.findings.push(diagnostic(
            "connection_override",
            None,
            Severity::Info,
            "Module program checks are not run with a connection override",
            json!({}),
        ));
        return (pass, Vec::new());
    }
    let modules = match daemon_config::load(&config.path) {
        Ok(Some(config)) => config.modules,
        Ok(None) => return (pass, Vec::new()),
        Err(error) => {
            let kind = match error {
                DaemonConfigError::Read { .. } => "read",
                DaemonConfigError::InvalidJsonc { .. } => "invalid_jsonc",
                DaemonConfigError::InvalidJson { .. } => "invalid_json",
                DaemonConfigError::UnsupportedVersion { .. } => "unsupported_version",
                DaemonConfigError::InvalidValue { .. } => "invalid_value",
            };
            pass.findings.push(diagnostic(
                "config_unreadable",
                None,
                Severity::Warning,
                "Module program configuration could not be read",
                json!({"error": kind}),
            ));
            return (pass, Vec::new());
        }
    };
    let mut jobs = Vec::new();
    for module in modules {
        let detail = if module.script.is_some() {
            Some("script")
        } else if module.protocol == ModuleProtocol::None {
            Some("protocol_none")
        } else if !module.program.is_absolute() {
            // A relative path could resolve to a different program via PATH or the working directory.
            Some("program_not_absolute")
        } else {
            None
        };
        if let Some(detail) = detail {
            pass.modules.push(row(
                module.module_id,
                ModuleOutcome::NotAsked,
                Some(detail.into()),
            ));
        } else {
            jobs.push((module.module_id, module.program));
        }
    }
    jobs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    (pass, jobs)
}

fn identity_lookup(_config: &ProgramConfig) -> fn(&Path) -> Option<subc_os::RetainedFileIdentity> {
    #[cfg(test)]
    return _config.identity_lookup;
    #[cfg(not(test))]
    return program_identity;
}

pub(super) fn quick_checks<T: Send>(
    config: &ProgramConfig,
    interrupt: &Interrupt,
    start: Instant,
    jobs: Vec<ProgramJob>,
    admit: impl Fn(&str) + Sync,
    finish: impl Fn(CompletedCheck) -> T + Sync,
) -> Vec<T> {
    #[cfg(test)]
    let cutoff = start + config.admission;
    #[cfg(not(test))]
    let cutoff = start + Duration::from_secs(11);
    let options = config.runner.clone().with_limits(config.limits);
    let complete = |(id, path), job| {
        finish(CompletedCheck {
            id,
            path,
            job,
            mode: None,
            fallback: false,
        })
    };
    pool_observed(
        jobs,
        cutoff,
        |(id, _)| admit(id),
        |(id, path)| {
            let job = check_one(
                &path,
                interrupt,
                &options,
                config.limits,
                Some(cutoff),
                identity_lookup(config),
                false,
            );
            complete((id, path), job)
        },
        |(id, path)| {
            admit(&id);
            complete((id, path), Job::NotStarted)
        },
    )
}

fn row(id: String, outcome: ModuleOutcome, detail: Option<String>) -> ModuleCheck {
    ModuleCheck {
        id,
        outcome,
        findings: 0,
        detail,
        mode: None,
    }
}

/// Run ordered program jobs in a pool of four with eleven seconds to admit work.
/// Each job owns its execution deadline; a slot is not freed until cleanup ends.
/// The returned values preserve input order.
pub fn run_program_pool<T: Send, R: Send>(
    jobs: Vec<T>,
    run: impl Fn(T) -> R + Sync,
    not_started: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    pool_until(
        jobs,
        Instant::now() + std::time::Duration::from_secs(11),
        run,
        not_started,
    )
}

fn pool_until<T: Send, R: Send>(
    jobs: Vec<T>,
    cutoff: Instant,
    run: impl Fn(T) -> R + Sync,
    not_started: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    pool_observed(jobs, cutoff, |_| {}, run, not_started)
}

fn pool_observed<T: Send, R: Send>(
    jobs: Vec<T>,
    cutoff: Instant,
    admit: impl Fn(&T) + Sync,
    run: impl Fn(T) -> R + Sync,
    not_started: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    use std::{sync::Mutex, thread};

    let width = jobs.len().min(4);
    let queue = Mutex::new(jobs.into_iter().enumerate());
    let mut results = thread::scope(|scope| {
        let workers = (0..width)
            .map(|_| {
                scope.spawn(|| {
                    let mut results = Vec::new();
                    loop {
                        let job = {
                            let mut queue = queue.lock().unwrap();
                            if Instant::now() > cutoff {
                                break;
                            }
                            queue.next().inspect(|(_, job)| admit(job))
                        };
                        let Some((i, job)) = job else { break };
                        results.push((i, run(job)));
                    }
                    results
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("program worker panicked"))
            .collect::<Vec<_>>()
    });
    results.extend(
        queue
            .into_inner()
            .unwrap()
            .map(|(i, job)| (i, not_started(job))),
    );
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, result)| result).collect()
}

enum Job {
    Checked(subc_os::RetainedFileIdentity, cortexkit_doctor::CheckOutput),
    IdentityUnavailable,
    Failed(cortexkit_doctor::RunError),
    NotStarted,
}

impl Job {
    fn ran(&self) -> bool {
        !matches!(
            self,
            Self::NotStarted | Self::Failed(RunError::LaunchFailed(_) | RunError::HomeRelative)
        )
    }

    fn from_result(
        identity: Option<subc_os::RetainedFileIdentity>,
        result: Result<cortexkit_doctor::CheckOutput, RunError>,
    ) -> Self {
        match (identity, result) {
            (Some(identity), Ok(output)) => Self::Checked(identity, output),
            (None, Ok(_)) => Self::IdentityUnavailable,
            (_, Err(error)) => Self::Failed(error),
        }
    }
}

fn check_one(
    path: &Path,
    interrupt: &Interrupt,
    options: &cortexkit_doctor::runner::Options,
    limits: cortexkit_doctor::runner::Limits,
    cutoff: Option<Instant>,
    identity_lookup: impl FnOnce(&Path) -> Option<subc_os::RetainedFileIdentity>,
    cancellable: bool,
) -> Job {
    if interrupt.signal().is_some() {
        return Job::NotStarted;
    }
    // Keep the pre-launch identity so repairs and issue reports can detect a
    // replaced program. The runner, not the identity lookup, diagnoses launch failures.
    let identity = identity_lookup(path);
    if cutoff.is_some_and(|cutoff| Instant::now() > cutoff) {
        return Job::NotStarted;
    }
    let deadline = Instant::now() + limits.check + limits.term_to_kill.max(limits.exit_grace);
    let Some(guard) = interrupt.protect("a module check", deadline) else {
        return Job::NotStarted;
    };
    let result = if cancellable {
        let cancel = guard.cancellable_check("a module check", deadline);
        runner::check_cancellable(path, Mode::Quick, options, &cancel)
    } else {
        runner::check(path, Mode::Quick, options)
    };
    Job::from_result(identity, result)
}

pub(super) struct FullChecks<'a> {
    pub programs: &'a Programs<'a>,
    pub daemon: Daemon<'a>,
    pub asked: &'a mut BTreeSet<String>,
}

/// Milestones shared by the app's single-module stream and the full check runner.
#[doc(hidden)]
pub enum FullCheckProgress<'a> {
    Start {
        title: Option<&'a str>,
        limit: Duration,
    },
    Checking,
    ConfirmStop,
    Stopping,
    Starting,
}

pub(super) type FullObserver<'a> = dyn Fn(FullCheckProgress<'_>) -> bool + 'a;

impl FullChecks<'_> {
    pub(super) fn check(
        &mut self,
        id: String,
        path: PathBuf,
        config: &ProgramConfig,
        warnings: &mut Vec<Finding>,
        observe: Option<&FullObserver<'_>>,
    ) -> (CompletedCheck, Option<ModuleRestart>, Option<ModuleFixSkip>) {
        use FullCheckProgress::*;
        let programs = self.programs;
        let interrupt = programs.interrupt;
        let limits = config.limits;
        let options = config.runner.clone().with_limits(limits);
        let identity_lookup = identity_lookup(config);
        let identity = identity_lookup(&path);
        let deadline =
            || Instant::now() + limits.full_check + limits.term_to_kill.max(limits.exit_grace);
        let check_deadline = deadline();
        let run = |cancel: Option<&runner::Cancel>| {
            if let Some(observe) = observe {
                observe(Checking);
            }
            Job::from_result(
                identity,
                wait_for_full_check(programs, &id, &path, &options, limits.full_check, cancel),
            )
        };
        let mut job = if let Some(guard) = interrupt.protect("a full module check", check_deadline)
        {
            let cancel =
                observe.map(|_| guard.cancellable_check("a full module check", check_deadline));
            run(cancel.as_ref())
        } else {
            Job::NotStarted
        };
        let mut restart = None;
        let store_in_use = matches!(&job, Job::Checked(_, check) if check.findings().iter().any(|finding| finding.id().as_str() == "store.in_use"));
        // The stream only reports the attempt that could inspect the store. A
        // non-stream check still reports what it saw if it couldn't retry.
        let mut skipped = (observe.is_some() && store_in_use).then_some(ModuleFixSkip::StopFailed);
        if store_in_use
            && (observe.is_some() || (programs.full_feedback && programs.prompter.interactive()))
            && !interrupt.setup_failed()
            && interrupt.signal().is_none()
            && !self.asked.contains(&id)
        {
            if let Some(entry) = self
                .daemon
                .entry(&id)
                .filter(|entry| entry.enabled && entry.live)
            {
                self.asked.insert(id.clone());
                let approved = observe.map_or_else(
                    || programs.prompter.confirm_deep_stop(&id),
                    |observe| observe(ConfirmStop),
                );
                if approved && identity_lookup(&path) == identity {
                    if let Some(observe) = observe {
                        observe(Stopping);
                    }
                    let (retry, restored) = self.daemon.with_stopped(
                        programs,
                        &id,
                        Some(&entry),
                        warnings,
                        || {
                            if let Some(observe) = observe {
                                observe(Starting);
                            }
                        },
                        |owned| {
                            if identity_lookup(&path) != identity {
                                return Err(ModuleFixSkip::ProgramChanged);
                            }
                            let _guard;
                            let cancel = if let Some(guard) = owned {
                                Some(guard.wait_for_stopped_check(deadline()))
                            } else {
                                _guard = interrupt
                                    .protect("a full module check", deadline())
                                    .ok_or(ModuleFixSkip::Interrupted)?;
                                observe.map(|_| {
                                    _guard.cancellable_check("a full module check", deadline())
                                })
                            };
                            if interrupt.signal().is_some() {
                                return Err(ModuleFixSkip::Interrupted);
                            }
                            Ok(run(cancel.as_ref()))
                        },
                    );
                    restart = restored;
                    match retry {
                        Ok(retry) => {
                            job = retry;
                            skipped = None;
                        }
                        Err(reason) => skipped = Some(reason),
                    }
                } else if approved {
                    skipped = Some(ModuleFixSkip::ProgramChanged);
                }
            }
        }
        let mut mode = Mode::Full;
        let mut fallback = false;
        if matches!(job, Job::Failed(RunError::NoDoctor)) && interrupt.signal().is_none() {
            let quick = check_one(
                &path,
                interrupt,
                &options,
                limits,
                None,
                identity_lookup,
                observe.is_some(),
            );
            if !matches!(quick, Job::NotStarted) {
                job = quick;
                mode = Mode::Quick;
                fallback = true;
            }
        }
        let mode = job.ran().then_some(mode);
        (
            CompletedCheck {
                id,
                path,
                job,
                mode,
                fallback,
            },
            restart,
            skipped,
        )
    }
}

fn wait_for_full_check(
    programs: &Programs<'_>,
    id: &str,
    path: &Path,
    options: &runner::Options,
    limit: Duration,
    cancel: Option<&runner::Cancel>,
) -> Result<cortexkit_doctor::CheckOutput, RunError> {
    let run = || match cancel {
        Some(cancel) => runner::check_cancellable(path, Mode::Full, options, cancel),
        None => runner::check(path, Mode::Full, options),
    };
    if !programs.full_feedback {
        return run();
    }
    // The runner reaps the module's check process before returning, including after
    // `check_cancellable` was cancelled.
    // Never restart the module while its full check could still be running.
    let start = Instant::now();
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel(1);
        scope.spawn(move || {
            let _ = send.send(run());
        });
        loop {
            if programs.interrupt.signal().is_none() {
                programs
                    .prompter
                    .full_progress(id, start.elapsed().min(limit), limit);
            }
            match receive.recv_timeout(Duration::from_secs(1)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("full check worker panicked"),
            }
        }
    })
}

fn io_kind(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::NotFound => "not_found",
        ErrorKind::PermissionDenied => "permission_denied",
        ErrorKind::NotADirectory => "not_a_directory",
        ErrorKind::InvalidInput => "invalid_input",
        _ => "other",
    }
}

fn record(
    pass: &mut ProgramChecks,
    CompletedCheck {
        id,
        path,
        job,
        mode,
        fallback,
    }: CompletedCheck,
    declared: bool,
) {
    use cortexkit_doctor::{Crash, DecodeError};
    let reported_mode = mode.map(|mode| match mode {
        Mode::Quick => ModuleCheckMode::Quick,
        Mode::Full => ModuleCheckMode::Full,
    });
    let detail_with_mode = |detail: Option<String>| match (fallback, detail) {
        (true, Some(detail)) => Some(format!("full_not_supported; {detail}")),
        (true, None) => Some("full_not_supported".into()),
        (false, detail) => detail,
    };

    let (outcome, detail, diagnostic_kind) = match job {
        Job::Checked(identity, check) => {
            // `ck`'s own finding about the same setting of this computer stays, and
            // the module's goes: one fault stands in the report once.
            let findings: Vec<_> = check
                .findings()
                .iter()
                .filter(|finding| !setup_steps::is_our_own_finding(&id, finding))
                .collect();
            let outcome = if findings.is_empty() {
                ModuleOutcome::Clean
            } else {
                ModuleOutcome::Findings
            };
            for finding in &findings {
                let severity = match finding.severity() {
                    cortexkit_doctor::Severity::Error => Severity::Error,
                    cortexkit_doctor::Severity::Warning => Severity::Warning,
                    _ => Severity::Info,
                };
                let mut row = Finding::new(
                    finding.id().as_str(),
                    Layer::ModuleProgram,
                    severity,
                    finding.summary(),
                    finding.evidence(),
                )
                .for_module(&id)
                .with_module_causes(finding.causes());
                row.fix = Some(finding.fix().clone());
                row.detail = finding.detail().map(str::to_owned);
                row.commands = finding.commands().to_vec();
                row.setup_command = setup_steps::is_offered(&id, finding)
                    .then_some(subc_control::operator_prompt::SETUP_COMMAND);
                pass.findings.push(row);
            }
            pass.modules.push(ModuleCheck {
                id: id.clone(),
                outcome,
                findings: findings.len(),
                detail: detail_with_mode(None),
                mode: reported_mode,
            });
            pass.checked.push(CheckedProgram {
                module_id: id,
                path,
                identity,
                check,
                mode: mode.unwrap_or(Mode::Quick),
            });
            return;
        }
        Job::Failed(RunError::Cancelled) => (ModuleOutcome::Interrupted, None, None),
        Job::NotStarted if !declared => (ModuleOutcome::NotStarted, None, None),
        // An undeclared program may not implement the command at all; its exit
        // status or output cannot distinguish that from a broken implementation.
        Job::Failed(_) | Job::IdentityUnavailable if !declared => {
            (ModuleOutcome::NoChecks, None, None)
        }
        Job::Failed(RunError::NoDoctor) => (
            ModuleOutcome::Crashed,
            Some("exit:2".into()),
            Some(("crashed", "The module check exited unsuccessfully")),
        ),
        // The child ran, but output we can't tie to a file identity is unusable.
        Job::IdentityUnavailable => (
            ModuleOutcome::InvalidOutput,
            Some("identity_unreadable".into()),
            Some((
                "identity_unreadable",
                "The module program's file identity could not be read, so its results can't be trusted for repairs",
            )),
        ),
        Job::Failed(RunError::LaunchFailed(kind)) => (
            ModuleOutcome::SpawnFailed,
            Some(io_kind(kind).into()),
            Some(("spawn_failed", "The module check could not launch")),
        ),
        Job::Failed(RunError::Crashed(status)) => (
            ModuleOutcome::Crashed,
            Some(match status {
                Crash::ExitCode(code) => format!("exit:{code}"),
                Crash::Signal(signal) => format!("signal:{signal}"),
            }),
            Some(("crashed", "The module check exited unsuccessfully")),
        ),
        Job::Failed(RunError::TimedOut) => (
            ModuleOutcome::TimedOut,
            None,
            Some(("timed_out", "The module check exceeded its deadline")),
        ),
        Job::Failed(RunError::InvalidOutput(error)) => (
            ModuleOutcome::InvalidOutput,
            Some(
                if error == DecodeError::TooLarge {
                    "oversize"
                } else {
                    error.as_str()
                }
                .into(),
            ),
            Some((
                "invalid_output",
                "The module check did not return a valid document",
            )),
        ),
        Job::Failed(error) => (
            ModuleOutcome::SpawnFailed,
            Some(error.as_str().into()),
            Some(("spawn_failed", "The module check could not launch")),
        ),
        Job::NotStarted => (
            ModuleOutcome::NotStarted,
            None,
            Some(("not_started", "The module check was not started")),
        ),
    };
    if let Some((kind, summary)) = diagnostic_kind {
        pass.findings.push(diagnostic(
            kind,
            Some(&id),
            Severity::Warning,
            summary,
            json!({"detail": detail}),
        ));
    }
    pass.modules.push(ModuleCheck {
        mode: reported_mode,
        ..row(id, outcome, detail_with_mode(detail))
    });
}
