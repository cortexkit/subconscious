use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cortexkit_doctor::Mode;
use serde_json::json;
use subc_control::{CatalogEntry, ModuleProtocol};

use crate::{stack::MarkerState, window::sweep::SweepReport};

use super::{
    account_checks, classify_service_and_daemon, fix,
    host::{DoctorDaemon, RpcError, RpcResult, SystemHost},
    module_checks::{self, ModuleFindings, OfflineLogs, HEALTH, LIST},
    module_log::LogFileReads,
    placement_checks::{self, ProgramFacts},
    program_checks::{
        self, CheckedProgram, CompletedCheck, FullObserver, ProgramChecks, ProgramConfig,
    },
    program_fixes::Programs,
    protection_checks,
    report::{DoctorReport, DoctorRun, Finding, Layer, LogTailRecord, Offer, Severity},
    stack_checks::{self, SignatureProbes},
    window_checks::{self, WindowFindings, WindowScan},
    DescribeOutcome, DoctorHost, DoctorOptions, Interrupt, LogFallback, ModuleCheck,
};

/// Run one diagnostic pass and, when requested, attempt the offered window revert.
///
/// This is synchronous. Call it outside an async executor; the checks own their
/// deadlines and a revert can wait for operating-system approval.
pub fn run(options: DoctorOptions, logs: Arc<dyn LogFallback>) -> DoctorRun {
    run_with(
        Arc::new(SystemHost::default()),
        effective_options(options),
        logs,
        &Limits::default(),
    )
}

fn effective_options(mut options: DoctorOptions) -> DoctorOptions {
    options.connection_override = options.connection_override.or_else(|| {
        std::env::var_os("SUBC_CONNECTION_FILE")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    });
    options
}

/// The final report and the validated program checks that contributed to it.
#[derive(Debug)]
pub struct ProgramRun {
    pub run: DoctorRun,
    pub checked: Vec<CheckedProgram>,
}

/// Run the stack doctor and check local module programs. When requested, apply
/// consented fixes or the existing window revert, but not both in one run.
/// This is synchronous; the caller owns terminal dialogue and signal delivery.
pub fn run_with_programs(
    options: DoctorOptions,
    programs: Programs<'_>,
    logs: Arc<dyn LogFallback>,
) -> ProgramRun {
    run_with_programs_and_summary(options, programs, logs).0
}

/// How many modules run, for the CLI's plain summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunningModules {
    pub count: usize,
    /// Those whose health the service doesn't know yet. Right after a start it takes only a
    /// good answer, because a module may still be starting; a bad one counts about half a
    /// minute later.
    pub unreported: usize,
}

/// The CLI's plain summary uses the supervised running-module count.
#[doc(hidden)]
pub fn run_with_programs_and_summary(
    options: DoctorOptions,
    programs: Programs<'_>,
    logs: Arc<dyn LogFallback>,
) -> (ProgramRun, Option<RunningModules>) {
    let options = effective_options(options);
    let host = if options.fix || (programs.mode == Mode::Full && programs.full_feedback) {
        mutation_host(programs.operator_budget)
    } else {
        SystemHost::default()
    };
    run_with_programs_on(
        Arc::new(host),
        options,
        programs,
        logs,
        &Limits::default(),
        &ProgramConfig::default(),
    )
}

fn mutation_host(operator_budget: Duration) -> SystemHost {
    // The connection-wide timeout must not cut off a long drain or prompt.
    // The host still bounds each call by its own deadline.
    SystemHost {
        call_timeout: Duration::from_millis(u64::MAX)
            .saturating_add(super::program_fixes::DRAIN_RESPONSE_MARGIN)
            .saturating_add(operator_budget),
    }
}

#[doc(hidden)]
pub enum FullCheckRefusal {
    UnknownModule,
    NoChecks,
    ModuleStopped,
}

#[doc(hidden)]
pub struct FullCheckRun {
    pub row: ModuleCheck,
    pub findings: Vec<Finding>,
    pub restart: Option<super::ModuleRestart>,
    pub retry_skipped: Option<super::ModuleFixSkip>,
    pub service_causes: Option<cortexkit_causes::Causes>,
}

/// Run only the named module's program. The observer answers `ConfirmStop`;
/// its other return values are ignored. It can cancel the run through `Interrupt`.
#[doc(hidden)]
pub fn full_check_with_progress(
    programs: &Programs<'_>,
    id: &str,
    observe: &FullObserver<'_>,
) -> Result<FullCheckRun, FullCheckRefusal> {
    let host: Arc<dyn DoctorHost> = Arc::new(mutation_host(programs.operator_budget));
    full_check_progress_on(
        &host,
        programs,
        id,
        &Limits::default(),
        &ProgramConfig::default(),
        observe,
    )
}

pub(super) fn full_check_progress_on(
    host: &Arc<dyn DoctorHost>,
    programs: &Programs<'_>,
    id: &str,
    limits: &Limits,
    config: &ProgramConfig,
    observe: &FullObserver<'_>,
) -> Result<FullCheckRun, FullCheckRefusal> {
    let (configured, jobs) = program_checks::configured(config, None);
    let job = jobs.into_iter().find(|job| job.0 == id);
    let daemon = host
        .describe(None, Instant::now() + limits.describe, &|_| {})
        .ok();
    let mut lifecycle =
        super::program_fixes::Daemon::new(host, daemon.clone(), limits.rpc).require_verified_stop();
    let entry = lifecycle.entry(id);
    if entry
        .as_ref()
        .is_some_and(module_checks::stopped_by_operator)
    {
        return Err(FullCheckRefusal::ModuleStopped);
    }
    let catalog_entry = daemon.and_then(|daemon| {
        daemon
            .catalog(Instant::now() + limits.rpc)
            .ok()?
            .into_iter()
            .find(|row| row.module_id == id)
    });
    let Some((id, path)) = job else {
        return Err(
            if entry.is_some()
                || catalog_entry.is_some()
                || configured.modules.iter().any(|row| row.id == id)
            {
                FullCheckRefusal::NoChecks
            } else {
                FullCheckRefusal::UnknownModule
            },
        );
    };
    let declared = catalog_entry
        .iter()
        .filter(|row| super::host::declares_doctor(row))
        .map(|row| row.module_id.clone())
        .collect();

    observe(super::FullCheckProgress::Start {
        title: catalog_entry
            .as_ref()
            .and_then(|row| row.display_name.as_deref()),
        limit: config.limits.full_check,
    });
    let mut full = program_checks::FullChecks {
        programs,
        daemon: lifecycle,
        asked: &mut BTreeSet::new(),
    };
    let (check, restart, retry_skipped) =
        full.check(id, path, config, &mut Vec::new(), Some(observe));
    let (row, findings) = check.classify(&declared);
    Ok(FullCheckRun {
        row,
        findings,
        restart,
        retry_skipped,
        service_causes: full.daemon.refusal().cloned(),
    })
}

/// Progress from a read-only check pass. Program results need the daemon's
/// capability declarations before they can be classified.
#[doc(hidden)]
pub enum CheckProgress<'a> {
    Configured(&'a [String]),
    ModuleStarted(&'a str),
    Stack(&'a DoctorReport, Option<RunningModules>),
    ModuleFinished(ModuleCheck, Vec<Finding>),
}

/// Check the local stack and module programs without prompting or reading stdin.
#[doc(hidden)]
pub fn check_with_progress(
    connection_override: Option<PathBuf>,
    first_module: Option<&str>,
    logs: Arc<dyn LogFallback>,
    progress: impl FnMut(CheckProgress<'_>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    check_progress_on(
        Arc::new(SystemHost::default()),
        connection_override,
        first_module,
        logs,
        &Limits::default(),
        &ProgramConfig::default(),
        progress,
    )
}

pub(super) fn check_progress_on(
    host: Arc<dyn DoctorHost>,
    path: Option<PathBuf>,
    first_module: Option<&str>,
    logs: Arc<dyn LogFallback>,
    limits: &Limits,
    config: &ProgramConfig,
    mut progress: impl FnMut(CheckProgress<'_>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    enum Update {
        Stack(Box<Pass>),
        Admitted(String),
        Completed(CompletedCheck),
    }

    let start = Instant::now();
    let (configured, mut jobs) = program_checks::configured(config, path.as_deref());
    let mut ids: Vec<_> = configured
        .modules
        .iter()
        .map(|row| row.id.clone())
        .collect();
    ids.extend(jobs.iter().map(|(id, _)| id.clone()));
    ids.sort_unstable();
    if let Some(index) = jobs
        .iter()
        .position(|(id, _)| Some(id.as_str()) == first_module)
    {
        jobs[..=index].rotate_right(1);
    }
    progress(CheckProgress::Configured(&ids))?;
    let asked: BTreeSet<_> = jobs.iter().map(|(id, _)| id.clone()).collect();
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let stack = sender.clone();
        let stack_path = path.clone();
        scope.spawn(move || {
            let local = pass(&host, &logs, stack_path, limits, false, true);
            let _ = stack.send(Update::Stack(Box::new(local)));
        });
        scope.spawn(move || {
            program_checks::quick_checks(
                config,
                &Interrupt::default(),
                start,
                jobs,
                |id| {
                    let _ = sender.send(Update::Admitted(id.to_owned()));
                },
                |check| {
                    let _ = sender.send(Update::Completed(check));
                },
            );
        });

        let mut declarations = None;
        let mut stack: Option<Box<Pass>> = None;
        let mut waiting: Vec<CompletedCheck> = Vec::new();
        let mut not_asked = configured.modules;
        for update in receiver {
            match update {
                Update::Admitted(id) => progress(CheckProgress::ModuleStarted(&id))?,
                Update::Stack(local) => stack = Some(local),
                Update::Completed(check) => match &declarations {
                    Some(declared) => {
                        let (row, findings) = check.classify(declared);
                        progress(CheckProgress::ModuleFinished(row, findings))?;
                    }
                    None => waiting.push(check),
                },
            }
            // The stack's findings offer an undo. Whether they may depends on what the
            // failing parts' own checks say, so wait for those.
            let Some(mut local) = stack.take_if(|local| {
                !asked
                    .iter()
                    .filter(|id| local.undo.parts.contains(*id))
                    .any(|id| !waiting.iter().any(|check| check.id == *id))
            }) else {
                continue;
            };
            let running = local.running_modules;
            let declared = std::mem::take(&mut local.doctor_declarations);
            let finished: Vec<_> = waiting
                .drain(..)
                .map(|check| check.classify(&declared))
                .collect();
            for (_, findings) in &finished {
                local.leave_out_of_undo(&window_checks::explained_by_part(findings));
            }
            local.findings.extend(configured.findings.iter().cloned());
            Finding::sort(&mut local.findings);
            progress(CheckProgress::Stack(
                &local.report(path.clone(), None, None).document,
                running,
            ))?;
            // A group includes daemon and helper findings, so do not emit
            // a helper result before the stack's module observations.
            for row in not_asked.drain(..) {
                progress(CheckProgress::ModuleStarted(&row.id))?;
                progress(CheckProgress::ModuleFinished(row, Vec::new()))?;
            }
            for (row, findings) in finished {
                progress(CheckProgress::ModuleFinished(row, findings))?;
            }
            declarations = Some(declared);
        }
        Ok(())
    })
}

pub(super) struct Limits {
    pub(super) describe: Duration,
    pub(super) rpc: Duration,
    pub(super) sweep: Duration,
    pub(super) window: Duration,
    pub(super) local: Duration,
    pub(super) modules: Duration,
    pub(super) network: Duration,
    #[cfg(test)]
    pub(super) budget_override: Option<(Budget, Duration)>,
    #[cfg(test)]
    pub(super) before_describe_launch: Option<fn(Instant)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Budget {
    Manager,
    Cpu,
    List,
}

impl Limits {
    fn budget(&self, stage: Budget) -> Duration {
        #[cfg(test)]
        if let Some((overridden, duration)) = self.budget_override {
            if overridden == stage {
                return duration;
            }
        }
        match stage {
            // As long as `modules`, which the pass waits for anyway. Windows' Task
            // Scheduler can need more than five seconds after a start of the
            // computer, and doctor then called a healthy service a problem.
            Budget::Manager => self.modules,
            Budget::Cpu => self.local,
            Budget::List => self.rpc,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            // The checks beside it can fill a small computer, and right after an install
            // all modules start at once. A healthy service then needed more than five
            // seconds, and doctor called it unreachable. One that is down refuses the
            // connection at once.
            describe: Duration::from_secs(10),
            rpc: Duration::from_secs(3),
            sweep: Duration::from_secs(30),
            window: Duration::from_secs(3),
            local: Duration::from_secs(5),
            modules: Duration::from_secs(15),
            network: crate::setup::inspected_network::LIMIT,
            #[cfg(test)]
            budget_override: None,
            #[cfg(test)]
            before_describe_launch: None,
        }
    }
}

pub(super) fn run_with(
    host: Arc<dyn DoctorHost>,
    options: DoctorOptions,
    logs: Arc<dyn LogFallback>,
    limits: &Limits,
) -> DoctorRun {
    let connection_override = options.connection_override;
    if options.fix && connection_override.is_some() {
        return Pass::default().report(connection_override, None, Some(2));
    }
    let check = || {
        pass(
            &host,
            &logs,
            connection_override.clone(),
            limits,
            false,
            false,
        )
    };
    let first = check();
    let (final_pass, fix, exit) = if options.fix {
        let (pass, result, exit) = fix::attempt(host.as_ref(), first, check);
        (pass, Some(result), exit)
    } else {
        (first, None, None)
    };
    final_pass.report(connection_override, fix, exit)
}

pub(super) fn run_with_programs_on(
    host: Arc<dyn DoctorHost>,
    options: DoctorOptions,
    programs: Programs<'_>,
    logs: Arc<dyn LogFallback>,
    limits: &Limits,
    config: &ProgramConfig,
) -> (ProgramRun, Option<RunningModules>) {
    let path = options.connection_override;
    if options.fix && path.is_some() {
        let pass = Pass {
            programs: Some(ProgramChecks::default()),
            ..Pass::default()
        };
        return (pass.program_report(path, None, Some(2)), None);
    }
    let asked = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let check = || {
        if programs.mode == Mode::Full {
            let mut pass = pass(&host, &logs, path.clone(), limits, true, true);
            let checks = program_checks::check_all(
                config,
                path.as_deref(),
                programs.interrupt,
                Instant::now(),
                Some(program_checks::FullChecks {
                    programs: &programs,
                    daemon: super::program_fixes::Daemon::new(
                        &host,
                        pass.daemon.clone(),
                        limits.rpc,
                    ),
                    asked: &mut asked.borrow_mut(),
                }),
            );
            pass.add_program_checks(checks);
            return pass;
        }
        quick_program_pass(
            &host,
            &logs,
            path.clone(),
            limits,
            config,
            programs.interrupt,
            options.fix,
        )
    };
    let first = check();
    if !options.fix {
        let running = first.running_modules;
        return (first.program_report(path, None, None), running);
    }
    let (last, fix, exit) = fix_program_pass(&host, first, check, &programs, limits, config);
    let running = last.running_modules;
    (last.program_report(path, Some(fix), exit), running)
}

fn quick_program_pass(
    host: &Arc<dyn DoctorHost>,
    logs: &Arc<dyn LogFallback>,
    path: Option<PathBuf>,
    limits: &Limits,
    config: &ProgramConfig,
    interrupt: &Interrupt,
    guard_revert: bool,
) -> Pass {
    thread::scope(|scope| {
        let start = Instant::now();
        let override_path = path.as_deref();
        let checks = scope.spawn(move || {
            program_checks::check_all(config, override_path, interrupt, start, None)
        });
        let mut pass = pass(host, logs, path.clone(), limits, guard_revert, true);
        pass.add_program_checks(checks.join().expect("program check worker panicked"));
        pass
    })
}

fn fix_program_pass(
    host: &Arc<dyn DoctorHost>,
    first: Pass,
    check: impl Fn() -> Pass,
    programs: &Programs<'_>,
    limits: &Limits,
    config: &ProgramConfig,
) -> (Pass, super::FixReport, Option<u8>) {
    use super::{FixReport, FixSkip};

    if programs.interrupt.signal().is_some() {
        let report = FixReport {
            result: None,
            skipped: Some(FixSkip::Interrupted),
            findings_before: first.findings.clone(),
            module_fixes: super::program_fixes::skipped(
                first.checked(),
                super::ModuleFixSkip::Interrupted,
            ),
        };
        return (first, report, None);
    }
    {
        use super::{program_fixes, ModuleFixOutcome, ModuleFixSkip};

        // After half an update, the programs don't belong together. A part's repair
        // by one of them could be lost or do harm, so the undo comes first.
        if first.offer.is_some() && (first.manager_overdue || first.undo.unfinished) {
            let reason = if first.manager_overdue {
                ModuleFixSkip::ManagerObservationOverdue
            } else {
                ModuleFixSkip::RevertFirst
            };
            let rows = program_fixes::skipped(first.checked(), reason);
            let (last, mut report, exit) = fix::attempt(host.as_ref(), first, check);
            report.module_fixes = rows;
            return (last, report, exit);
        }
        // What the parts can repair themselves comes before the undo of an update. That
        // undo takes back every part of it, and an older program may know no repair.
        let mut first = first;
        let daemon = first.daemon.take();
        let repairs =
            program_fixes::repair(programs, host, daemon, limits.rpc, config, first.checked());
        let findings_before = first.findings.clone();
        // A part that explained its trouble, or that has just been repaired and may
        // still be starting, is no reason for an undo in this run any more.
        let mut settled = window_checks::explained_by_part(&findings_before);
        settled.extend(
            repairs
                .rows
                .iter()
                .filter(|row| {
                    row.result
                        .as_ref()
                        .is_some_and(|result| result.outcome == ModuleFixOutcome::Fixed)
                })
                .map(|row| row.module.clone()),
        );
        let mut last = if repairs.recheck && programs.interrupt.signal().is_none() {
            check()
        } else {
            first
        };
        last.leave_out_of_undo(&settled);
        let mut exit = None;
        let mut report = FixReport {
            result: None,
            skipped: Some(FixSkip::NothingToFix),
            findings_before: Vec::new(),
            module_fixes: Vec::new(),
        };
        if last.offer.is_some() {
            if programs.interrupt.signal().is_some() {
                report.skipped = Some(FixSkip::Interrupted);
            } else {
                (last, report, exit) = fix::attempt(host.as_ref(), last, check);
                last.leave_out_of_undo(&settled);
            }
        }
        report.findings_before = findings_before;
        report.module_fixes = repairs.rows;
        last.findings.extend(repairs.warnings);
        Finding::sort(&mut last.findings);
        (last, report, exit.or(repairs.failed.then_some(1)))
    }
}

#[derive(Default)]
pub(super) struct Pass {
    pub(super) findings: Vec<Finding>,
    pub(super) offer: Option<Offer>,
    undo: window_checks::UndoReasons,
    pub(super) manager_overdue: bool,
    daemon_answered: bool,
    tails: Vec<LogTailRecord>,
    programs: Option<ProgramChecks>,
    daemon: Option<Arc<dyn DoctorDaemon>>,
    doctor_declarations: BTreeSet<String>,
    running_modules: Option<RunningModules>,
    module_names: BTreeMap<String, String>,
}

impl Pass {
    fn add_program_checks(&mut self, mut checks: ProgramChecks) {
        checks.classify(&self.doctor_declarations);
        // On a computer that waits for the person, the modules are stopped on purpose.
        // What their own checks miss there follows from it, and the advice can't be taken.
        if self.findings.iter().any(module_checks::is_held_computer) {
            checks.findings.clear();
        }
        self.findings.append(&mut checks.findings);
        self.leave_out_of_undo(&window_checks::explained_by_part(&self.findings));
        Finding::sort(&mut self.findings);
        self.programs = Some(checks);
    }

    fn leave_out_of_undo(&mut self, parts: &BTreeSet<String>) {
        window_checks::leave_out_of_undo(
            parts,
            &mut self.findings,
            &mut self.offer,
            &mut self.undo,
        );
    }

    fn checked(&self) -> &[CheckedProgram] {
        self.programs
            .as_ref()
            .map_or(&[], |programs| &programs.checked)
    }

    fn program_report(
        mut self,
        path: Option<PathBuf>,
        fix: Option<super::FixReport>,
        exit: Option<u8>,
    ) -> ProgramRun {
        let checked = self
            .programs
            .as_mut()
            .map_or_else(Vec::new, |programs| std::mem::take(&mut programs.checked));
        ProgramRun {
            run: self.report(path, fix, exit),
            checked,
        }
    }

    pub(super) fn report(
        self,
        connection_override: Option<PathBuf>,
        fix: Option<super::FixReport>,
        exit: Option<u8>,
    ) -> DoctorRun {
        let ok = !self
            .findings
            .iter()
            .any(|finding| finding.severity == Severity::Error);
        DoctorRun {
            document: DoctorReport {
                schema: "ck.doctor.report/v1",
                ok,
                daemon_answered: self.daemon_answered,
                connection_override,
                findings: self.findings,
                offer: self.offer,
                report: None,
                fix,
                modules: self.programs.map(|programs| programs.modules),
                module_names: self.module_names,
            },
            log_tails: self.tails,
            exit_code: exit.unwrap_or(u8::from(!ok)),
        }
    }
}

/// One validated module program and the exact finding that can be displayed for approval.
#[doc(hidden)]
pub struct StreamFix<'a> {
    pub program: &'a CheckedProgram,
    pub finding: &'a cortexkit_doctor::Finding,
}

impl ProgramRun {
    #[doc(hidden)]
    pub fn stream_fix(&self, owner: &str, id: &str) -> Option<StreamFix<'_>> {
        stream_fix(&self.run.document.findings, &self.checked, owner, id)
    }
}

fn stream_fix<'a>(
    findings: &[Finding],
    checked: &'a [CheckedProgram],
    owner: &str,
    id: &str,
) -> Option<StreamFix<'a>> {
    let mut rows = findings
        .iter()
        .filter(|row| row.owner == owner && row.id == id);
    rows.next()?.stream_fix()?;
    if rows.next().is_some() {
        return None;
    }
    let program = checked.iter().find(|program| program.module_id == owner)?;
    let finding = program
        .check
        .findings()
        .iter()
        .find(|row| row.id().as_str() == id)?;
    Some(StreamFix { program, finding })
}

/// Recheck the approved finding against current configuration and observations,
/// then apply it once through the same stop/restore path as a terminal fix.
/// `None` means the approval is stale and nothing was applied.
#[doc(hidden)]
pub fn apply_stream_fix(
    programs: &Programs<'_>,
    logs: Arc<dyn LogFallback>,
    approved: &StreamFix<'_>,
) -> Option<super::ModuleFix> {
    let limits = Limits::default();
    let config = ProgramConfig::default();
    let host: Arc<dyn DoctorHost> = Arc::new(mutation_host(programs.operator_budget));
    apply_stream_fix_on(programs, &host, &logs, &limits, &config, approved)
}

pub(super) fn apply_stream_fix_on(
    programs: &Programs<'_>,
    host: &Arc<dyn DoctorHost>,
    logs: &Arc<dyn LogFallback>,
    limits: &Limits,
    config: &ProgramConfig,
    approved: &StreamFix<'_>,
) -> Option<super::ModuleFix> {
    let mut fresh = quick_program_pass(host, logs, None, limits, config, programs.interrupt, true);
    let current = stream_fix(
        &fresh.findings,
        &fresh.programs.as_ref()?.checked,
        &approved.program.module_id,
        approved.finding.id().as_str(),
    )?;
    let before = approved.finding.fix();
    let now = current.finding.fix();
    let old_plan = before.plan()?;
    let new_plan = now.plan()?;
    if old_plan.digest() != new_plan.digest()
        || old_plan.timeout_ms() != new_plan.timeout_ms()
        || before.class() != now.class()
        || before.needs_stop() != now.needs_stop()
        || approved.program.path != current.program.path
        || approved.program.identity != current.program.identity
    {
        return None;
    }

    let mut daemon = super::program_fixes::Daemon::new(host, fresh.daemon.take(), limits.rpc)
        .require_verified_stop();
    Some(super::program_fixes::repair_selected(
        programs,
        &mut daemon,
        config,
        current.program,
        current.finding,
    ))
}

fn pass(
    host: &Arc<dyn DoctorHost>,
    logs: &Arc<dyn LogFallback>,
    connection_override: Option<PathBuf>,
    limits: &Limits,
    keep_daemon: bool,
    read_doctor_declarations: bool,
) -> Pass {
    let start = Instant::now();
    let local_deadline = start + limits.local;
    // macOS may still be checking newly installed programs. Other checks
    // already use the modules budget, so this need not extend the pass.
    let install_deadline = start + limits.modules;
    let probes = SignatureProbes::default();
    let install = launch(install_deadline, {
        let (host, probes) = (host.clone(), probes.clone());
        move || stack_checks::install(host.as_ref(), install_deadline, probes)
    });
    let disk = launch(local_deadline, {
        let host = host.clone();
        move || stack_checks::disk(host.as_ref())
    });
    let operator_prompt = launch(local_deadline, {
        let host = host.clone();
        move || stack_checks::operator_prompt(host.as_ref())
    });
    let program_protection = launch(local_deadline, {
        let host = host.clone();
        move || stack_checks::program_protection(host.as_ref())
    });
    let account_deadline = (start + account_checks::BUDGET).min(local_deadline);
    let account_deletion = launch(account_deadline, {
        let host = host.clone();
        // This pass stops waiting at the deadline and `ck` may exit then, so a
        // program that hangs has to be ended a little earlier.
        let program_deadline = account_deadline - account_checks::ENDING;
        move || host.pending_account_deletion(program_deadline)
    });
    let protection = launch(start + limits.network, {
        let host = host.clone();
        let connection = connection_override.clone();
        move || host.settings_protection(connection.as_deref())
    });
    let network = launch(start + limits.network, {
        let host = host.clone();
        move || stack_checks::network(host.as_ref())
    });
    let service = launch(start + limits.budget(Budget::Manager), {
        let host = host.clone();
        let use_process = connection_override.is_none();
        move || {
            let (manager, marker) = host.manager();
            let process = if use_process {
                manager
                    .as_ref()
                    .ok()
                    .and_then(|job| job.pid)
                    .and_then(|pid| host.process_entry(pid))
            } else {
                None
            };
            (manager, marker, process)
        }
    });
    let windows = WindowChecks::launch(host.clone(), limits.sweep, limits.window);

    let hint = Arc::new(AtomicU64::new(0));
    let describe_deadline = start + limits.describe;
    #[cfg(test)]
    if let Some(before_launch) = limits.before_describe_launch {
        before_launch(start);
    }
    let describe = launch(describe_deadline, {
        let (host, connection_override, hint) =
            (host.clone(), connection_override.clone(), hint.clone());
        move || {
            host.describe(connection_override.as_deref(), describe_deadline, &|pid| {
                if Instant::now() < describe_deadline {
                    hint.store(u64::from(pid) + 1, Ordering::Release);
                }
            })
        }
    });
    let daemon = check_rpc(describe.receive()).ok();
    let describe = DescribeOutcome {
        answered: daemon.is_some(),
        connection_pid_hint: hint
            .load(Ordering::Acquire)
            .checked_sub(1)
            .map(|pid| pid as u32),
        override_path: connection_override,
    };
    let fix_daemon = keep_daemon.then(|| daemon.clone()).flatten();
    let catalog = if read_doctor_declarations && describe.override_path.is_none() {
        daemon.clone().map(|daemon| {
            launch_rpc(limits.rpc, move |deadline| {
                daemon.doctor_capabilities(deadline)
            })
        })
    } else {
        None
    };

    let mut findings = Vec::new();
    let (
        daemon_findings,
        ModuleFindings {
            findings: module_findings,
            tails,
            lost_at,
        },
        running_modules,
        module_names,
        service_process,
    ) = if let Some(daemon) = daemon {
        // Send the daemon its module-list and health requests now, so they are
        // in flight while the local checks below run. Local log files belong to
        // this computer's data folder, so skip them for an override daemon.
        let local = describe.override_path.is_none();
        online(host.clone(), daemon, start + limits.modules, limits, local)
    } else {
        let logs = describe
            .override_path
            .is_none()
            .then(|| OfflineLogs::start(host.clone(), logs.clone(), limits.local));
        (
            stack_checks::resources(Err("daemon did not answer")),
            module_checks::offline(logs),
            None,
            BTreeMap::new(),
            None,
        )
    };
    findings.extend(daemon_findings);
    findings.extend(module_findings);
    if let Some(step) = lost_at {
        findings.push(Finding::new(
            "daemon.connection_lost",
            Layer::Daemon,
            Severity::Error,
            format!(
                "The connection to the CortexKit service was lost during {step}; the pass did not use a replacement"
            ),
            json!({"step": step}),
        ));
    }

    let install_result = install.receive();
    probes.close();
    if !matches!(&install_result, Check::Finished(rows) if rows.iter().any(|row| row.id == "install.versions"))
    {
        findings.push(stack_checks::versions_finding(&Default::default()));
    }
    findings.extend(stack_checks::macos_too_old(host.as_ref()));
    findings.extend(stack_checks::programs_emulated(host.as_ref()));
    findings.extend(local_findings(install_result, Layer::Install, "install"));
    findings.extend(local_findings(disk.receive(), Layer::Disk, "disk"));
    // A check that couldn't read the facts doesn't say the question won't work.
    if let Check::Finished(rows) = operator_prompt.receive() {
        findings.extend(rows);
    }
    // It reads two files of this computer, so an unfinished look says nothing.
    if let Check::Finished(finding) = program_protection.receive() {
        findings.extend(finding);
    }
    // Quiet on timeout or failure: never turn a missing or slow `ck-account`
    // into a check_failed or timed_out finding.
    if let Check::Finished(Some(execute_after_ms)) = account_deletion.receive() {
        findings.extend(account_checks::finding(execute_after_ms));
    }
    // A service that doesn't answer has findings of its own.
    if let Check::Finished(standing) = protection.receive() {
        findings.extend(protection_checks::finding(standing));
    }
    // A missing or slow network doesn't mean that connections are inspected, so
    // an unfinished probe adds no finding.
    if let Check::Finished(inspected) = network.receive() {
        findings.extend(inspected);
    }

    let WindowFindings {
        findings: window_findings,
        offer,
        mut undo,
        blocker,
    } = windows.receive();
    findings.extend(window_findings);

    let mut manager_overdue = false;
    let mut service_findings = match service.receive() {
        Check::Finished((manager, marker, process)) => {
            classify_service_and_daemon(manager, marker, &describe, process)
        }
        Check::TimedOut => {
            manager_overdue = true;
            let mut unknown = classify_service_and_daemon(
                Err("manager observation timed out".into()),
                MarkerState::Unknown,
                &describe,
                None,
            );
            unknown.retain(|finding| finding.layer == Layer::Daemon);
            unknown.push(timeout(Layer::Service, "manager observation"));
            unknown
        }
        Check::Failed => classify_service_and_daemon(
            Err("manager observation worker did not finish".into()),
            MarkerState::Unknown,
            &describe,
            None,
        ),
    };
    stack_checks::explain_port(&mut service_findings, || host.port_in_use());
    stack_checks::advise_start(
        &mut service_findings,
        blocker
            .as_ref()
            .map(|(id, subject)| (*id, subject.as_str())),
    );
    findings.extend(service_findings);
    // Nothing runs before the person has answered, and no undo changes that.
    let held = findings.iter().any(module_checks::is_held_computer);
    let mut offer = offer.filter(|_| !held && describe.override_path.is_none());
    window_checks::leave_out_of_undo(
        &window_checks::explained_by_part(&findings),
        &mut findings,
        &mut offer,
        &mut undo,
    );
    window_checks::settle_older_updates(&mut findings, offer.as_ref());
    // The service answers the checks above, which costs it processor time. If it
    // was busy meanwhile, measure again now that they have ended.
    if let Some((pid, start_time_ms)) = service_process.filter(|_| was_busy(&findings)) {
        findings.retain(|finding| {
            !["daemon.resources", "daemon.cpu_high"].contains(&finding.id.as_str())
        });
        let sample = stack_checks::sample_cpu(host.as_ref(), pid, start_time_ms);
        findings.extend(stack_checks::resources(sample));
    }
    Finding::sort(&mut findings);
    Pass {
        findings,
        offer,
        undo,
        manager_overdue,
        daemon_answered: describe.answered,
        tails,
        programs: None,
        daemon: fix_daemon,
        doctor_declarations: catalog
            .and_then(|read| check_rpc(read.receive()).ok())
            .unwrap_or_default(),
        running_modules,
        module_names,
    }
}

/// What the running service told: findings, those of each module, how many modules run,
/// their names, and the service's process with the start time of it.
type OnlineChecks = (
    Vec<Finding>,
    ModuleFindings,
    Option<RunningModules>,
    BTreeMap<String, String>,
    Option<(u32, u64)>,
);

fn online(
    host: Arc<dyn DoctorHost>,
    daemon: Arc<dyn DoctorDaemon>,
    cutoff: Instant,
    limits: &Limits,
    local: bool,
) -> OnlineChecks {
    let log_host = host.clone();
    let list = launch_rpc(limits.budget(Budget::List), {
        let daemon = daemon.clone();
        move |deadline| daemon.list(deadline)
    });
    let catalog = launch_rpc(limits.rpc, {
        let daemon = daemon.clone();
        move |deadline| daemon.catalog(deadline)
    });
    let health = launch_rpc(limits.rpc, {
        let daemon = daemon.clone();
        move |deadline| daemon.health(deadline)
    });
    let settings = launch_rpc(limits.rpc, {
        let daemon = daemon.clone();
        move |deadline| daemon.config_modules(deadline)
    });
    let setting_notes = launch_rpc(limits.rpc, {
        let daemon = daemon.clone();
        move |deadline| daemon.setting_notes(deadline)
    });
    let mcp = local.then(|| {
        launch_rpc(limits.rpc, {
            let daemon = daemon.clone();
            move |deadline| daemon.mcp_settings(deadline)
        })
    });

    let safety = launch_rpc(limits.rpc, {
        let daemon = daemon.clone();
        move |deadline| daemon.safety_level(deadline)
    });

    let mut module_findings = Vec::new();
    let mut first_loss = None;
    let mut cpu = None;
    let mut service_process = None;
    let mut unmeasured = "no resource row";
    let mut running = None;
    let modules = match check_rpc(list.receive()) {
        Ok(mut list) => {
            let rows = || list.modules.iter().filter(|row| row.state == "running");
            running = Some(RunningModules {
                count: rows().count(),
                unreported: rows()
                    .filter(|row| {
                        row.protocol == ModuleProtocol::Subc && row.last_probe_ms.is_none()
                    })
                    .count(),
            });
            if let Some(row) = list.daemon {
                let host = host.clone();
                service_process = Some((row.pid, row.start_time_ms));
                cpu = Some(launch(
                    Instant::now() + limits.budget(Budget::Cpu),
                    move || stack_checks::sample_cpu(host.as_ref(), row.pid, row.start_time_ms),
                ));
            }
            list.modules.sort_by(|a, b| a.module_id.cmp(&b.module_id));
            list.modules
        }
        Err(error) => {
            unmeasured = match &error {
                RpcError::TimedOut => "supervisor.list timed out",
                RpcError::Failed(_) | RpcError::Refused(..) => "supervisor.list failed",
                RpcError::ConnectionLost => {
                    first_loss = Some(LIST);
                    "daemon connection lost"
                }
            };
            module_findings.push(module_checks::rpc_finding(LIST, None, error));
            Vec::new()
        }
    };
    let bus_port = (local && module_checks::bus_server_failed(&modules)).then(|| {
        let host = host.clone();
        launch(cutoff.min(Instant::now() + limits.rpc), move || {
            host.message_bus_port_in_use()
        })
    });
    let hub = modules
        .iter()
        .any(|module| module.enabled && module.module_id == crate::setup::callosum::MODULE)
        .then(|| {
            let daemon = daemon.clone();
            launch_rpc(limits.rpc, move |deadline| {
                module_checks::hub_finding(daemon.as_ref(), deadline)
            })
        });
    let log_files = LogFileReads::start(
        log_host,
        modules.iter().map(|row| row.module_id.clone()).collect(),
        cutoff,
        limits.rpc,
        local,
    );
    let reads = module_checks::collect_modules(daemon, &modules, cutoff, limits.rpc);
    if let Some(hub) = hub {
        match check_rpc(hub.receive()) {
            Ok(Some(finding)) => module_findings.push(finding),
            Err(RpcError::ConnectionLost) => {
                first_loss.get_or_insert(crate::setup::callosum::DEVICES_READ);
            }
            // A failed device read does not tell us whether a hub is set.
            _ => (),
        }
    }
    let health = match check_rpc(health.receive()) {
        Ok(health) => health,
        Err(error) => {
            if matches!(error, RpcError::ConnectionLost) {
                first_loss.get_or_insert(HEALTH);
            }
            module_findings.push(module_checks::rpc_finding(HEALTH, None, error));
            Vec::new()
        }
    };
    module_findings.extend(module_checks::held_computer(&modules));
    module_findings.extend(module_checks::locked_vault(&modules, &health));
    if let Some(Check::Finished(Some((port, program)))) = bus_port.map(Pending::receive) {
        module_findings.push(module_checks::bus_port_in_use(port, program));
    }
    let mut module = reads.findings(&modules, &health, now_ms());
    // Findings and their stderr previews above never read log_file tails; only
    // the private report's log_tails list carries them.
    module.tails.extend(log_files.collect());
    module.lost_at = first_loss.or(module.lost_at);
    module.findings.extend(module_findings);
    let settings = check_rpc(settings.receive()).ok();
    let stamped = settings.as_ref().map(|settings| settings.stamped);
    if let Some(settings) = settings {
        module
            .findings
            .extend(module_checks::settings_view_problems(settings.modules));
    }
    if let Ok(notes) = check_rpc(setting_notes.receive()) {
        module
            .findings
            .extend(module_checks::unused_project_settings(notes));
    }
    if let Some(Ok(settings)) = mcp.map(|rpc| check_rpc(rpc.receive())) {
        module
            .findings
            .extend(super::mcp_checks::findings(&settings));
    }
    // A service that is too old or too slow to answer doesn't lack a level.
    let safety = check_rpc(safety.receive()).unwrap_or_default();
    module.findings.extend(stack_checks::safety_level(safety));
    // A failed catalog read adds no finding of its own: names fall back to the
    // built-in ones, and nothing is known about the running programs.
    let catalog = check_rpc(catalog.receive()).unwrap_or_default();
    // A daemon chosen with an override can belong to another installation, so
    // the files here don't say which program it should run.
    if local {
        module.findings.extend(unrecognized_modules(
            host,
            &placement_checks::unrecognized(&catalog, &modules, stamped),
            limits,
        ));
    }
    let names = catalog
        .into_iter()
        .filter_map(|entry| Some((entry.module_id, entry.display_name?)))
        .collect();
    (
        cpu_findings(cpu, unmeasured),
        module,
        running,
        names,
        service_process,
    )
}

/// Whether the service used more than half a core while the checks ran.
fn was_busy(findings: &[Finding]) -> bool {
    findings.iter().any(|finding| {
        finding.id == "daemon.resources"
            && finding.evidence["cores"]
                .as_f64()
                .is_some_and(|cores| cores > 0.5)
    })
}

fn unrecognized_modules(
    host: Arc<dyn DoctorHost>,
    entries: &[&CatalogEntry],
    limits: &Limits,
) -> Vec<Finding> {
    if entries.is_empty() {
        return Vec::new();
    }
    let ids = entries
        .iter()
        .map(|entry| entry.module_id.clone())
        .collect::<Vec<_>>();
    let developer = placement_checks::developer_computer(host.as_ref());
    if !developer && placement_checks::awaits_first_list(host.as_ref()) {
        return Vec::new();
    }
    // Hashing large programs can be slow. The findings don't depend on the
    // hashes, so a late or failed read leaves them out of the evidence.
    let facts = match launch(Instant::now() + limits.local, move || {
        ids.iter()
            .map(|id| ProgramFacts::read(host.as_ref(), id))
            .collect::<Vec<_>>()
    })
    .receive()
    {
        Check::Finished(facts) => facts,
        _ => Vec::new(),
    };
    let facts = facts
        .into_iter()
        .chain(std::iter::repeat_with(ProgramFacts::default));
    entries
        .iter()
        .zip(facts)
        .filter_map(|(entry, facts)| placement_checks::finding(entry, developer, facts))
        .collect()
}

fn cpu_findings(
    cpu: Option<Pending<Result<stack_checks::CpuSample, &'static str>>>,
    absent: &str,
) -> Vec<Finding> {
    match cpu.map(Pending::receive) {
        None => stack_checks::resources(Err(absent)),
        Some(Check::Finished(sample)) => stack_checks::resources(sample),
        Some(Check::TimedOut) => {
            let mut findings = stack_checks::resources(Err("CPU sample timed out"));
            findings.push(timeout(Layer::Daemon, "CPU sample"));
            findings
        }
        Some(Check::Failed) => {
            let mut findings = stack_checks::resources(Err("CPU sample failed"));
            findings.push(Finding::check(
                Layer::Daemon,
                Severity::Warning,
                false,
                "CPU sample",
                None,
                "The check worker did not finish",
            ));
            findings
        }
    }
}

pub(super) fn check_rpc<T>(result: Check<RpcResult<T>>) -> RpcResult<T> {
    match result {
        Check::Finished(result) => result,
        Check::TimedOut => Err(RpcError::TimedOut),
        Check::Failed => Err(RpcError::Failed("The check worker did not finish".into())),
    }
}

fn local_findings(check: Check<Vec<Finding>>, layer: Layer, name: &'static str) -> Vec<Finding> {
    match check {
        Check::Finished(findings) => findings,
        Check::TimedOut => vec![timeout(layer, name)],
        Check::Failed => vec![Finding::check(
            layer,
            Severity::Warning,
            false,
            name,
            None,
            "The check worker did not finish",
        )],
    }
}

struct WindowChecks {
    sweep: mpsc::Receiver<Pending<Result<SweepReport, String>>>,
    read: mpsc::Receiver<Pending<WindowScan>>,
}

impl WindowChecks {
    fn launch(host: Arc<dyn DoctorHost>, sweep_budget: Duration, read_budget: Duration) -> Self {
        let (sweep_started, sweep) = mpsc::channel();
        let (read_started, read) = mpsc::channel();
        thread::spawn(move || {
            // A timed-out sweep can still be writing to the journals. Only
            // start the read when the sweep has returned within its budget.
            if window_stage(sweep_budget, sweep_started, || host.sweep_windows()) {
                window_stage(read_budget, read_started, || host.windows());
            }
        });
        Self { sweep, read }
    }

    fn receive(self) -> WindowFindings {
        let sweep = self.sweep.recv().map_or(Check::Failed, Pending::receive);
        let read = matches!(sweep, Check::Finished(_))
            .then(|| self.read.recv().map_or(Check::Failed, Pending::receive));
        let (scan, read_findings) = match read {
            Some(Check::Finished(scan)) => (scan, Vec::new()),
            Some(check) => (
                WindowScan::default(),
                local_findings(check.map(|_| Vec::new()), Layer::Window, "window read"),
            ),
            None => Default::default(),
        };
        let mut result = window_checks::classify(scan, sweep, crate::window::sweep::sweep_time());
        result.findings.extend(read_findings);
        result
    }
}

fn window_stage<T>(
    budget: Duration,
    started: mpsc::Sender<Pending<T>>,
    check: impl FnOnce() -> T,
) -> bool {
    let (sender, receiver) = mpsc::sync_channel(1);
    // Send the deadline before any filesystem I/O, so scheduling the worker
    // does not use up a stage's budget and the collector can bound its wait.
    let deadline = Instant::now() + budget;
    if started.send(Pending { receiver, deadline }).is_err() {
        return false;
    }
    let result = check();
    let finished = Instant::now();
    sender.send((finished, result)).is_ok() && finished <= deadline
}

fn timeout(layer: Layer, name: &'static str) -> Finding {
    let severity = match layer {
        Layer::Install | Layer::Disk => Severity::Info,
        _ => Severity::Error,
    };
    Finding::check(
        layer,
        severity,
        true,
        name,
        None,
        "The check did not finish before its deadline",
    )
}

pub(super) enum Check<T> {
    Finished(T),
    TimedOut,
    Failed,
}

impl<T> Check<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Check<U> {
        match self {
            Self::Finished(value) => Check::Finished(f(value)),
            Self::TimedOut => Check::TimedOut,
            Self::Failed => Check::Failed,
        }
    }
}

pub(super) struct Pending<T> {
    receiver: mpsc::Receiver<(Instant, T)>,
    deadline: Instant,
}

impl<T> Pending<T> {
    pub(super) fn receive(self) -> Check<T> {
        match self
            .receiver
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
        {
            Ok((finished, result)) if finished <= self.deadline => Check::Finished(result),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => Check::TimedOut,
            Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() >= self.deadline => {
                Check::TimedOut
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Check::Failed,
        }
    }
}

pub(super) fn launch<T: Send + 'static>(
    deadline: Instant,
    check: impl FnOnce() -> T + Send + 'static,
) -> Pending<T> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        if Instant::now() < deadline {
            let result = check();
            let _ = sender.send((Instant::now(), result));
        }
    });
    Pending { receiver, deadline }
}

fn launch_rpc<T: Send + 'static>(
    budget: Duration,
    rpc: impl FnOnce(Instant) -> RpcResult<T> + Send + 'static,
) -> Pending<RpcResult<T>> {
    let deadline = Instant::now() + budget;
    launch(deadline, move || rpc(deadline))
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
