//! Consented fixes and restoration of any supervisor stop the run owns.

use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use cortexkit_doctor::runner::{Cancel, FixProgress};

/// The caller's terminal dialogue. An unreadable answer counts as no.
pub trait Prompter {
    fn interactive(&self) -> bool;
    fn confirm(&self, module: &str, finding: &cortexkit_doctor::Finding) -> bool;
    fn confirm_deep_stop(&self, _module: &str) -> bool {
        false
    }
    fn full_progress(&self, _module: &str, _elapsed: Duration, _limit: Duration) {}
    #[doc(hidden)]
    fn fix_progress(&self) -> Option<Box<dyn FnMut(FixProgress) + Send>> {
        None
    }
    #[doc(hidden)]
    fn finish_fix_progress(&self) {}
    /// Run `fix`, which starts a part's program and waits for it. That program asks
    /// whether it's you by itself, so this is the place to get a terminal ready for
    /// its question.
    #[doc(hidden)]
    fn while_part_asks(&self, fix: Box<dyn FnOnce() + Send + '_>) {
        fix();
    }
}

/// Runtime inputs for a program-enabled doctor run.
pub struct Programs<'a> {
    pub prompter: &'a dyn Prompter,
    pub interrupt: &'a Interrupt,
    pub operator_budget: Duration,
    pub mode: cortexkit_doctor::Mode,
    /// Human output can show progress and ask about stopping a module for a check.
    pub full_feedback: bool,
}

/// Protection shared with the caller's signal listener. It installs no handlers.
#[derive(Default)]
pub struct Interrupt(Mutex<InterruptState>);

#[derive(Default)]
struct InterruptState {
    signal: Option<i32>,
    setup_failed: bool,
    next_guard: u64,
    guards: BTreeMap<u64, Wait>,
}

struct Wait {
    operation: &'static str,
    deadline: Instant,
    stopped_check: Option<Cancel>,
}

impl Wait {
    fn restart_after_check(&self) -> bool {
        self.stopped_check.is_some()
    }
}

/// What the signal listener can tell the person after latching a signal.
#[derive(Debug, Clone, Copy)]
pub struct WaitStatus {
    pub operation: &'static str,
    pub remaining: Duration,
    pub restart_after_check: bool,
}

impl Interrupt {
    /// Latch the first signal during protected work. `None` tells the caller
    /// to exit immediately; a latched signal is never replaced or cleared.
    pub fn on_signal(&self, signal: i32) -> Option<WaitStatus> {
        let mut state = self.0.lock().unwrap();
        if !state.guards.is_empty() {
            state.latch(signal);
        }
        state.signal?;
        Some(
            match state.guards.values().max_by_key(|wait| wait.deadline) {
                Some(wait) => WaitStatus {
                    operation: wait.operation,
                    remaining: wait.deadline.saturating_duration_since(Instant::now()),
                    restart_after_check: wait.restart_after_check(),
                },
                _ => WaitStatus {
                    operation: "the report",
                    remaining: Duration::ZERO,
                    restart_after_check: false,
                },
            },
        )
    }

    /// Cancel an app-owned run, including between protected operations.
    #[doc(hidden)]
    pub fn cancel(&self) {
        self.0.lock().unwrap().latch(0);
    }

    pub fn signal(&self) -> Option<i32> {
        self.0.lock().unwrap().signal
    }

    /// Record a registration failure without disabling check protection.
    pub fn signal_setup_failed(&self) {
        self.0.lock().unwrap().setup_failed = true;
    }

    /// Protect a new operation, unless a signal has already been latched.
    pub fn protect(&self, operation: &'static str, deadline: Instant) -> Option<Guard<'_>> {
        let mut state = self.0.lock().unwrap();
        if state.signal.is_some() {
            return None;
        }
        let id = state.next_guard;
        state.next_guard += 1;
        state.guards.insert(
            id,
            Wait {
                operation,
                deadline,
                stopped_check: None,
            },
        );
        Some(Guard {
            interrupt: self,
            id,
        })
    }

    pub(super) fn setup_failed(&self) -> bool {
        self.0.lock().unwrap().setup_failed
    }
}

impl InterruptState {
    fn latch(&mut self, signal: i32) {
        if self.signal.is_none() {
            self.signal = Some(signal);
            for cancel in self
                .guards
                .values()
                .filter_map(|wait| wait.stopped_check.as_ref())
            {
                cancel.cancel();
            }
        }
    }
}

/// Protects a single running operation and releases it when the operation ends.
pub struct Guard<'a> {
    interrupt: &'a Interrupt,
    id: u64,
}

impl Guard<'_> {
    fn update(&self, operation: &'static str, deadline: Instant) {
        self.set_wait(operation, deadline, None);
    }

    pub(super) fn wait_for_stopped_check(&self, deadline: Instant) -> Cancel {
        self.cancellable_check("a full module check", deadline)
    }

    pub(super) fn cancellable_check(&self, operation: &'static str, deadline: Instant) -> Cancel {
        let cancel = Cancel::new();
        self.set_wait(operation, deadline, Some(cancel.clone()));
        cancel
    }

    fn set_wait(&self, operation: &'static str, deadline: Instant, stopped_check: Option<Cancel>) {
        let mut state = self.interrupt.0.lock().unwrap();
        // If Ctrl-C arrived while ck was stopping the module, cancel the full check now,
        // before the runner can launch it.
        if state.signal.is_some() {
            if let Some(cancel) = &stopped_check {
                cancel.cancel();
            }
        }
        state.guards.insert(
            self.id,
            Wait {
                operation,
                deadline,
                stopped_check,
            },
        );
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.interrupt.0.lock().unwrap().guards.remove(&self.id);
    }
}

pub(super) use lifecycle::*;

mod lifecycle {
    use super::{Guard, Programs};
    use crate::doctor::{
        host::{DoctorDaemon, RpcError, SetEnabledError},
        program_checks::{diagnostic, CheckedProgram, ProgramConfig},
        run::{check_rpc, launch},
        DoctorHost, Finding, ModuleFix, ModuleFixDecision, ModuleFixOutcome, ModuleFixResult,
        ModuleFixSkip, ModuleRestart, Severity,
    };
    use cortexkit_doctor::{runner, Crash, FixClass, FixResult, RunError};
    use serde_json::json;
    use std::{
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };
    use subc_control::SupervisorEntry;

    const POLL_LIMIT: Duration = Duration::from_secs(10);
    const POLL_INTERVAL: Duration = Duration::from_millis(100);
    const RECONNECT_LIMIT: Duration = Duration::from_secs(10);
    pub(in crate::doctor) const DRAIN_RESPONSE_MARGIN: Duration = Duration::from_secs(2);

    pub(in crate::doctor) fn offered(
        checked: &[CheckedProgram],
    ) -> Vec<(&CheckedProgram, &cortexkit_doctor::Finding)> {
        let mut offers = checked
            .iter()
            .flat_map(|program| {
                program.check.findings().iter().filter_map(move |finding| {
                    matches!(finding.fix().class(), FixClass::Safe | FixClass::Risky)
                        .then_some((program, finding))
                })
            })
            .collect::<Vec<_>>();
        offers.sort_unstable_by(|(a, x), (b, y)| {
            (x.fix().class() == FixClass::Risky, &a.module_id, x.id()).cmp(&(
                y.fix().class() == FixClass::Risky,
                &b.module_id,
                y.id(),
            ))
        });
        offers
    }

    pub(in crate::doctor) fn skipped(
        checked: &[CheckedProgram],
        reason: ModuleFixSkip,
    ) -> Vec<ModuleFix> {
        offered(checked)
            .into_iter()
            .map(|(program, finding)| {
                let mut row = fix_row(program, finding);
                row.skip_reason = Some(reason);
                row
            })
            .collect()
    }

    fn fix_row(program: &CheckedProgram, finding: &cortexkit_doctor::Finding) -> ModuleFix {
        ModuleFix {
            module: program.module_id.clone(),
            finding: finding.id().to_string(),
            class: finding.fix().class(),
            decision: ModuleFixDecision::Skipped,
            skip_reason: None,
            not_asked: None,
            service_causes: None,
            stopped_for_fix: false,
            result: None,
            restart: None,
        }
    }

    #[derive(Default)]
    pub(in crate::doctor) struct Repairs {
        pub rows: Vec<ModuleFix>,
        pub warnings: Vec<Finding>,
        pub failed: bool,
        pub recheck: bool,
    }

    pub(in crate::doctor) fn repair_selected(
        programs: &Programs<'_>,
        daemon: &mut Daemon<'_>,
        config: &ProgramConfig,
        program: &CheckedProgram,
        finding: &cortexkit_doctor::Finding,
    ) -> ModuleFix {
        let mut row = fix_row(program, finding);
        if programs.interrupt.setup_failed() {
            row.skip_reason = Some(ModuleFixSkip::SignalSetupFailed);
            return row;
        }
        row.skip_reason = attempt(
            programs,
            daemon,
            config,
            &config.runner.clone().with_limits(config.limits),
            (program, finding),
            &mut row,
            &mut Vec::new(),
        );
        row.not_asked = daemon.not_asked.take();
        row.service_causes = daemon.refusal.take();
        row.stopped_for_fix = daemon.stopped_for_fix;
        row
    }

    pub(in crate::doctor) fn repair(
        programs: &Programs<'_>,
        host: &Arc<dyn DoctorHost>,
        daemon: Option<Arc<dyn DoctorDaemon>>,
        rpc_budget: Duration,
        config: &ProgramConfig,
        checked: &[CheckedProgram],
    ) -> Repairs {
        let mut daemon = Daemon::new(host, daemon, rpc_budget);
        let mut repairs = Repairs::default();
        let options = config.runner.clone().with_limits(config.limits);
        for (program, finding) in offered(checked) {
            let mut row = fix_row(program, finding);
            let interrupt = programs.interrupt;
            row.skip_reason = if interrupt.signal().is_some() {
                Some(ModuleFixSkip::Interrupted)
            } else if interrupt.setup_failed() {
                Some(ModuleFixSkip::SignalSetupFailed)
            } else if !programs.prompter.interactive() {
                Some(ModuleFixSkip::NoTerminal)
            } else if !programs.prompter.confirm(&program.module_id, finding) {
                row.decision = ModuleFixDecision::Declined;
                None
            } else {
                attempt(
                    programs,
                    &mut daemon,
                    config,
                    &options,
                    (program, finding),
                    &mut row,
                    &mut repairs.warnings,
                )
            };
            if interrupt.signal().is_some()
                && row.result.is_none()
                && row.decision != ModuleFixDecision::Declined
            {
                row.skip_reason = Some(ModuleFixSkip::Interrupted);
            }
            row.not_asked = daemon.not_asked.take();
            row.service_causes = daemon.refusal.take();
            let outcome = row.result.as_ref().map(|result| result.outcome);
            repairs.recheck |= matches!(
                outcome,
                Some(
                    ModuleFixOutcome::Fixed | ModuleFixOutcome::Failed | ModuleFixOutcome::NoResult
                )
            );
            repairs.failed |= matches!(
                outcome,
                Some(ModuleFixOutcome::Failed | ModuleFixOutcome::NoResult)
            ) || row.restart == Some(ModuleRestart::Failed);
            repairs.rows.push(row);
        }
        repairs
    }

    fn attempt(
        programs: &Programs<'_>,
        daemon: &mut Daemon<'_>,
        config: &ProgramConfig,
        options: &runner::Options,
        (program, finding): (&CheckedProgram, &cortexkit_doctor::Finding),
        row: &mut ModuleFix,
        warnings: &mut Vec<Finding>,
    ) -> Option<ModuleFixSkip> {
        if programs.interrupt.signal().is_some() {
            return Some(ModuleFixSkip::Interrupted);
        }
        if !program.unchanged() {
            return Some(ModuleFixSkip::ProgramChanged);
        }

        let id = &program.module_id;
        let fix = finding.fix();
        let plan = fix
            .plan()
            .expect("a validated safe or risky fix has a plan");
        let entry = if !fix.needs_stop() {
            None
        } else if daemon.require_verified_stop {
            match daemon.verified_entry(id, config) {
                Ok(entry) => entry,
                Err(skip) => return Some(skip),
            }
        } else {
            daemon.entry(id)
        };
        let limits = config.limits;
        let (result, restart) = daemon.with_stopped(
            programs,
            id,
            entry.as_ref(),
            warnings,
            || {},
            |_| {
                let deadline = Instant::now()
                    + limits.fix_timeout(plan.timeout_ms(), program.mode)
                    + limits.term_to_kill.max(limits.exit_grace);
                if !program.unchanged() {
                    return Err(ModuleFixSkip::ProgramChanged);
                }
                let Some(_guard) = programs.interrupt.protect("a module fix", deadline) else {
                    return Err(ModuleFixSkip::Interrupted);
                };
                row.decision = ModuleFixDecision::Applied;
                let progress = programs
                    .prompter
                    .fix_progress()
                    .unwrap_or_else(|| Box::new(|_| {}));
                let mut result = None;
                programs.prompter.while_part_asks(Box::new(|| {
                    result = Some(runner::fix_with_progress(
                        &program.path,
                        finding.id(),
                        plan.digest(),
                        plan.timeout_ms(),
                        program.mode,
                        options,
                        progress,
                    ));
                }));
                let result = result.expect("the prompter runs the fix");
                // A foreground fix can receive the terminal interrupt before ck does.
                if let Err(RunError::Crashed(crash)) = &result {
                    if let Some(signal) = terminal_interrupt(*crash) {
                        programs.interrupt.on_signal(signal);
                    }
                }
                row.result = Some(fix_result(result));
                Ok(())
            },
        );
        programs.prompter.finish_fix_progress();
        row.restart = restart;
        result.err()
    }

    #[cfg(unix)]
    fn terminal_interrupt(crash: Crash) -> Option<i32> {
        use rustix::process::Signal;

        match crash {
            Crash::Signal(signal)
                if signal == Signal::INT.as_raw() || signal == Signal::QUIT.as_raw() =>
            {
                Some(signal)
            }
            _ => None,
        }
    }

    #[cfg(windows)]
    fn terminal_interrupt(crash: Crash) -> Option<i32> {
        // Windows reports a console interrupt as STATUS_CONTROL_C_EXIT, not a signal.
        const CONTROL_C_EXIT: i32 = 0xc000_013au32 as i32;
        (crash == Crash::ExitCode(CONTROL_C_EXIT)).then_some(2)
    }

    fn fix_result(
        result: Result<cortexkit_doctor::FixOutput, cortexkit_doctor::RunError>,
    ) -> ModuleFixResult {
        match result {
            Ok(output) => ModuleFixResult {
                outcome: match output.result() {
                    FixResult::Fixed => ModuleFixOutcome::Fixed,
                    FixResult::Refused => ModuleFixOutcome::Refused,
                    FixResult::Failed => ModuleFixOutcome::Failed,
                    _ => ModuleFixOutcome::NoResult,
                },
                code: output.code().map(str::to_owned),
                evidence: output.evidence().map(<[_]>::to_vec),
                part_sentence: output.sentence().map(str::to_owned),
            },
            Err(error) => ModuleFixResult {
                outcome: ModuleFixOutcome::NoResult,
                code: Some(error.as_str().into()),
                evidence: None,
                part_sentence: None,
            },
        }
    }

    fn mutation_budget(entry: &SupervisorEntry, operator: Duration) -> Duration {
        entry
            .drain_timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(subc_daemon::DEFAULT_DRAIN_TIMEOUT)
            .saturating_add(DRAIN_RESPONSE_MARGIN)
            .saturating_add(operator)
    }

    pub(in crate::doctor) struct Daemon<'a> {
        host: &'a Arc<dyn DoctorHost>,
        current: Option<Arc<dyn DoctorDaemon>>,
        rpc_budget: Duration,
        require_verified_stop: bool,
        /// Set when the module couldn't be stopped for a fix because the daemon
        /// could ask nobody whether it's them: the sentence that says why.
        not_asked: Option<&'static str>,
        refusal: Option<cortexkit_causes::Causes>,
        stopped_for_fix: bool,
    }

    impl<'a> Daemon<'a> {
        pub(in crate::doctor) fn new(
            host: &'a Arc<dyn DoctorHost>,
            current: Option<Arc<dyn DoctorDaemon>>,
            rpc_budget: Duration,
        ) -> Self {
            Self {
                host,
                current,
                rpc_budget,
                require_verified_stop: false,
                not_asked: None,
                refusal: None,
                stopped_for_fix: false,
            }
        }

        pub(in crate::doctor) fn require_verified_stop(mut self) -> Self {
            self.require_verified_stop = true;
            self
        }

        fn verified_entry(
            &mut self,
            id: &str,
            config: &ProgramConfig,
        ) -> Result<Option<SupervisorEntry>, ModuleFixSkip> {
            let entry = self
                .read_entry(id, Instant::now() + self.rpc_budget, None)
                .map_err(|error| {
                    if let RpcError::Refused(_, causes) = error {
                        self.refusal = Some(causes);
                    }
                    ModuleFixSkip::StopFailed
                })?;
            if entry.is_some() {
                return Ok(entry);
            }
            // An empty supervisor lookup only clears a repair when the module
            // is configured not to start. An enabled module should have a row.
            let disabled = subc_daemon::daemon_config::load(&config.path)
                .ok()
                .flatten()
                .is_some_and(|config| {
                    config
                        .modules
                        .iter()
                        .any(|row| row.module_id == id && !row.enabled)
                });
            if disabled {
                Ok(None)
            } else {
                Err(ModuleFixSkip::StopFailed)
            }
        }

        /// Restore an owned stop before returning, even if the action fails or a signal arrives.
        pub(in crate::doctor) fn with_stopped<T>(
            &mut self,
            programs: &Programs<'_>,
            id: &str,
            entry: Option<&SupervisorEntry>,
            warnings: &mut Vec<Finding>,
            starting: impl FnOnce(),
            action: impl FnOnce(Option<&Guard<'_>>) -> Result<T, ModuleFixSkip>,
        ) -> (Result<T, ModuleFixSkip>, Option<ModuleRestart>) {
            let mut owned = None;
            let mut stopped = Ok(());
            if let Some(entry) = entry.filter(|entry| {
                entry.enabled || (self.require_verified_stop && !verified_stopped(entry))
            }) {
                let budget = mutation_budget(entry, programs.operator_budget);
                let deadline = Instant::now() + budget;
                let Some(guard) = programs
                    .interrupt
                    .protect("a module stop or operator approval", deadline)
                else {
                    return (Err(ModuleFixSkip::Interrupted), None);
                };
                let (owns_stop, result) = if entry.enabled {
                    self.stop(id, deadline, &guard, programs)
                } else {
                    (
                        false,
                        self.await_stopped(id, &guard, programs)
                            .then_some(())
                            .ok_or(ModuleFixSkip::StopFailed),
                    )
                };
                stopped = result;
                if owns_stop {
                    owned = Some((guard, budget));
                }
            }
            use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
            // The action may unwind after the stop. Restore the module before
            // propagating the panic, just as on an ordinary check failure.
            let result = catch_unwind(AssertUnwindSafe(|| {
                if programs.interrupt.signal().is_some() {
                    Err(ModuleFixSkip::Interrupted)
                } else {
                    stopped.and_then(|()| action(owned.as_ref().map(|(guard, _)| guard)))
                }
            }));
            let mut starting_result = Ok(());
            let restart = owned.map(|(guard, budget)| {
                starting_result = catch_unwind(AssertUnwindSafe(starting));
                let deadline = Instant::now() + budget;
                guard.update("a module start or operator approval", deadline);
                let stop_refusal = self.refusal.take();
                match self.start(id, deadline, &guard) {
                    Ok(()) => {
                        self.refusal = stop_refusal;
                        ModuleRestart::Enabled
                    }
                    Err(error) => {
                        warnings.push(
                            diagnostic(
                                "restart_failed",
                                Some(id),
                                Severity::Warning,
                                "Could not restore the module's enabled state",
                                json!({"error": error}),
                            )
                            .with_origin(self.refusal.as_ref(), "subc"),
                        );
                        ModuleRestart::Failed
                    }
                }
            });
            starting_result.unwrap_or_else(|panic| resume_unwind(panic));
            (result.unwrap_or_else(|panic| resume_unwind(panic)), restart)
        }

        fn replace(&mut self, guard: Option<&Guard<'_>>, cutoff: Option<Instant>) {
            self.current = None;
            let deadline = Instant::now() + RECONNECT_LIMIT;
            let deadline = cutoff.map_or(deadline, |cutoff| cutoff.min(deadline));
            if let Some(guard) = guard {
                guard.update("the daemon to reconnect", deadline);
            }
            let host = self.host.clone();
            self.current = check_rpc(
                launch(deadline, move || host.describe(None, deadline, &|_| {})).receive(),
            )
            .ok();
        }

        fn list_entry(
            &mut self,
            id: &str,
            deadline: Instant,
            guard: Option<&Guard<'_>>,
        ) -> Option<SupervisorEntry> {
            self.read_entry(id, deadline, guard).ok().flatten()
        }

        fn read_entry(
            &mut self,
            id: &str,
            deadline: Instant,
            guard: Option<&Guard<'_>>,
        ) -> Result<Option<SupervisorEntry>, RpcError> {
            let result = self
                .current
                .as_ref()
                .ok_or(RpcError::ConnectionLost)?
                .list(deadline);
            if matches!(result, Err(RpcError::ConnectionLost)) {
                self.replace(guard, None);
            }
            Ok(result?
                .modules
                .into_iter()
                .find(|entry| entry.module_id == id))
        }

        pub(in crate::doctor) fn entry(&mut self, id: &str) -> Option<SupervisorEntry> {
            self.list_entry(id, Instant::now() + self.rpc_budget, None)
        }

        pub(in crate::doctor) fn refusal(&self) -> Option<&cortexkit_causes::Causes> {
            self.refusal.as_ref()
        }

        fn stop(
            &mut self,
            id: &str,
            deadline: Instant,
            guard: &Guard<'_>,
            programs: &Programs<'_>,
        ) -> (bool, Result<(), ModuleFixSkip>) {
            let result = self
                .current
                .as_ref()
                .expect("an enabled entry requires a daemon")
                .set_enabled(id, false, deadline);
            let stopped = |ready: bool| ready.then_some(()).ok_or(ModuleFixSkip::StopFailed);
            self.stopped_for_fix = matches!(result, Ok(true));
            self.refusal = result.as_ref().err().and_then(refusal_causes).cloned();
            match result {
                Ok(false) => (
                    false,
                    stopped(!self.require_verified_stop || self.await_stopped(id, guard, programs)),
                ),
                Ok(true) => (true, stopped(self.await_stopped(id, guard, programs))),
                Err(SetEnabledError::NotAsked(why, _)) => {
                    self.not_asked = Some(why);
                    (false, Err(ModuleFixSkip::OperatorPresenceUnavailable))
                }
                Err(SetEnabledError::Reply(code, _)) if code == "operator_presence_unavailable" => {
                    (false, Err(ModuleFixSkip::OperatorPresenceUnavailable))
                }
                Err(SetEnabledError::Reply(code, _)) if code == "operator_declined" => {
                    (false, Err(ModuleFixSkip::StopFailed))
                }
                Err(SetEnabledError::Reply(..)) => {
                    let deadline = Instant::now() + self.rpc_budget;
                    guard.update("a module state read", deadline);
                    let untouched = self
                        .list_entry(id, deadline, Some(guard))
                        .is_some_and(|row| row.enabled && row.state != "draining");
                    (!untouched, Err(ModuleFixSkip::StopFailed))
                }
                Err(SetEnabledError::Rpc(error)) => {
                    // The disable can still be queued. A snapshot of its old state
                    // cannot prove that it is safe to omit the compensating start.
                    if matches!(error, RpcError::ConnectionLost) {
                        self.replace(Some(guard), None);
                    }
                    (true, Err(ModuleFixSkip::StopFailed))
                }
            }
        }

        fn await_stopped(&mut self, id: &str, guard: &Guard<'_>, programs: &Programs<'_>) -> bool {
            let cutoff = Instant::now() + POLL_LIMIT;
            guard.update("the module to stop", cutoff);
            while self.current.is_some()
                && Instant::now() < cutoff
                && programs.interrupt.signal().is_none()
            {
                let deadline = cutoff.min(Instant::now() + self.rpc_budget);
                if self
                    .list_entry(id, deadline, Some(guard))
                    .as_ref()
                    .is_some_and(verified_stopped)
                {
                    return true;
                }
                thread::sleep(POLL_INTERVAL.min(cutoff.saturating_duration_since(Instant::now())));
            }
            false
        }

        fn start(
            &mut self,
            id: &str,
            deadline: Instant,
            guard: &Guard<'_>,
        ) -> Result<(), &'static str> {
            let daemon = self.current.as_ref().ok_or("no_daemon")?;
            let mut result = daemon.set_enabled(id, true, deadline);
            if matches!(result, Err(SetEnabledError::Rpc(RpcError::ConnectionLost))) {
                // Enabling is idempotent: repeat it once even if the old daemon
                // received the first request, without extending the start budget.
                self.replace(Some(guard), Some(deadline));
                let daemon = self.current.as_ref().ok_or("no_daemon")?;
                if Instant::now() >= deadline {
                    return Err("timed_out");
                }
                guard.update("a module start or operator approval", deadline);
                result = daemon.set_enabled(id, true, deadline);
            }
            match result {
                Ok(_) => Ok(()),
                Err(error @ (SetEnabledError::Reply(..) | SetEnabledError::NotAsked(..))) => {
                    self.refusal = refusal_causes(&error).cloned();
                    Err("error_reply")
                }
                Err(SetEnabledError::Rpc(RpcError::TimedOut)) => Err("timed_out"),
                Err(SetEnabledError::Rpc(RpcError::Failed(_) | RpcError::Refused(..))) => {
                    Err("failed")
                }
                Err(SetEnabledError::Rpc(RpcError::ConnectionLost)) => {
                    self.current = None;
                    Err("connection_lost")
                }
            }
        }
    }

    fn refusal_causes(error: &SetEnabledError) -> Option<&cortexkit_causes::Causes> {
        match error {
            SetEnabledError::Reply(_, causes) | SetEnabledError::NotAsked(_, causes) => {
                causes.as_ref()
            }
            SetEnabledError::Rpc(_) => None,
        }
    }

    fn verified_stopped(row: &SupervisorEntry) -> bool {
        !row.enabled
            && !row.live
            && row.waiting_for_previous_pid.is_none()
            && matches!(row.state.as_str(), "stopped" | "disabled")
    }
}
