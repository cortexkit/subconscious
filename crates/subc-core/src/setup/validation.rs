use std::time::{Duration, Instant};

use cortexkit_causes::{Causes, Group};
use serde_json::Value;

use super::{
    comeback::{Comeback, Verdict},
    conversion::REQUIRED_COMPONENTS,
    model::Component,
    presentation::{self, PartState},
};

pub struct ValidationResult {
    pub success: bool,
    pub output: String,
}

impl ValidationResult {
    #[cfg(test)]
    pub fn success() -> Self {
        Self {
            success: true,
            output: String::new(),
        }
    }

    pub fn failed(output: impl Into<String>) -> Self {
        Self {
            success: false,
            output: output.into(),
        }
    }
}

pub trait Validator {
    fn run(&mut self, label: &str, args: &[String]) -> Result<ValidationResult, String>;

    /// Wait between settle attempts. Tests override this to keep the clock
    /// out of the suite; production sleeps.
    fn settle_pause(&mut self, pause: Duration) {
        std::thread::sleep(pause);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// How long the first probe may wait for a daemon the service manager was
/// just told to start. Registration acknowledges the request, not the
/// daemon's readiness: the process has to spawn, bind, and publish its
/// connection file before `ck daemon triage` can find anything but the
/// stale file of a previous run. Same contract as post-upgrade verification.
pub const DAEMON_SETTLE_DEADLINE: Duration = Duration::from_secs(15);

/// How long a module's health probe may wait after `ck module start`. The
/// start acknowledges the spawn, not the registration: the module has to
/// execute (first exec on macOS can carry an assessment toll), connect, and
/// send HELLO before `ck health <module>` sees anything but
/// `unknown_module`. Longer than the daemon's budget because a module's
/// HELLO trails its spawn by more than a daemon's bind trails its exec.
pub const MODULE_SETTLE_DEADLINE: Duration = Duration::from_secs(60);
const SETTLE_PAUSE: Duration = Duration::from_millis(500);
const COMEBACK_SETTLE: Duration = Duration::from_secs(2);

pub(super) struct HealthProblem {
    running: bool,
    reason: Option<String>,
}

impl HealthProblem {
    pub(super) fn down(status: Option<&Value>) -> Self {
        let reason = status.and_then(|status| {
            // `last_exit_reason` is a line for the service's log, not for a person.
            summary(&status["health"]).or_else(|| {
                let module = &status["module"];
                if let Some(signal) = module["last_exit_signal"].as_i64() {
                    Some(format!("Its process ended with signal {signal}."))
                } else {
                    module["last_exit_code"]
                        .as_i64()
                        .map(|code| format!("Its process exited with code {code}."))
                }
            })
        });
        Self {
            running: false,
            reason,
        }
    }

    fn sentence(&self, component: Component) -> String {
        let name = presentation::part_plain_name(component);
        let advice = "Run `ck doctor` to see why.";
        match (self.running, self.reason.as_deref()) {
            (true, Some(reason)) => format!("{name} has a problem: {reason}"),
            (true, None) => format!("{name} has a problem. {advice}"),
            (false, reason) => format!("{name} isn't running. {}", reason.unwrap_or(advice)),
        }
    }

    pub(super) fn state(&self, component: Component) -> PartState {
        PartState::InstalledWithProblem {
            running: self.running,
            sentence: self.sentence(component),
        }
    }
}

fn readable(value: &Value) -> Option<String> {
    let text = presentation::plain(value.as_str()?, 300);
    (!text.is_empty()).then_some(text)
}

fn summary(health: &Value) -> Option<String> {
    readable(&health["summary"])
}

/// Whether the part says that its trouble ends by itself soon.
fn still_starting(health: &Value) -> bool {
    Causes::from_object(health)
        .is_some_and(|causes| causes.first().group_for_reader() == Group::WAIT)
}

pub(super) fn check_service(validator: &mut impl Validator) -> Result<(), String> {
    require_settled(
        validator,
        "ck",
        &["daemon".into(), "triage".into()],
        DAEMON_SETTLE_DEADLINE,
    )
}

pub(super) fn module_status(validator: &mut impl Validator, module: &str) -> Option<Value> {
    let result = validator
        .run(
            "ck",
            &["--json", "module", "status", module].map(str::to_owned),
        )
        .ok()?;
    if !result.success {
        return None;
    }
    serde_json::from_str(&result.output).ok()
}

pub(super) fn comeback() -> Comeback {
    Comeback::new(COMEBACK_SETTLE)
}

pub(super) fn part_health(
    validator: &mut impl Validator,
    component: Component,
    fusiform_is_starting: bool,
    started: Option<Instant>,
) -> Result<Option<HealthProblem>, String> {
    let budget = health_deadline(component, fusiform_is_starting);
    let Some(module) = component.module_id() else {
        require_settled(validator, "ck", &["health".into()], budget)?;
        return Ok(None);
    };
    let args = ["--json", "health", module].map(str::to_owned);
    let deadline = started.unwrap_or_else(|| validator.now()) + budget;
    let mut comeback = comeback();
    let problem = loop {
        let result = validator.run("ck", &args)?;
        if result.success {
            let health: Value = serde_json::from_str(&result.output).map_err(|error| {
                format!(
                    "Invalid health answer for {}: {error}",
                    presentation::part_plain_name(component)
                )
            })?;
            match health["status"].as_str() {
                Some("ok" | "healthy" | "degraded") => return Ok(None),
                // A part that is still opening its data can't answer yet, so it
                // calls itself failing for a moment.
                Some("failing") if still_starting(&health) && validator.now() < deadline => {
                    validator.settle_pause(SETTLE_PAUSE);
                    continue;
                }
                Some("failing") => {
                    break HealthProblem {
                        running: true,
                        reason: summary(&health),
                    }
                }
                _ => {}
            }
        }
        let status = module_status(validator, module);
        let now = validator.now();
        if now >= deadline
            || matches!(
                comeback.look(status.as_ref(), now),
                Some(Verdict::Down {
                    process_runs: false
                })
            )
        {
            if status.is_none() {
                // A failed command alone doesn't tell us that a part is down.
                require_settled(
                    validator,
                    "ck",
                    &["daemon".into(), "triage".into()],
                    Duration::ZERO,
                )?;
            }
            break HealthProblem::down(status.as_ref());
        }
        validator.settle_pause(SETTLE_PAUSE.min(deadline.saturating_duration_since(now)));
    };
    if REQUIRED_COMPONENTS.contains(&component) {
        return Err(problem.sentence(component));
    }
    Ok(Some(problem))
}

/// Existing ck interfaces are the post-setup evidence. Runtime registration and
/// current liveness are intentionally validated separately by the runtime layer.
///
/// `ck daemon lint` is deliberately not a setup validator: it is the OFFLINE
/// capability linter, examining each configured binary through `--manifest`,
/// and a module binary that does not emit one (aft does not) is
/// `manifest_unparsable` to it — which its vacuity floor correctly refuses
/// to call clean. For a running install the daemon's live catalog is the
/// authority, and `ck health <module>` reading that catalog is the evidence
/// that the module registered and answers.
pub fn validate_selected<V: Validator>(
    validator: &mut V,
    selected: &[Component],
    fusiform_is_starting: bool,
) -> Result<(), String> {
    require_settled(
        validator,
        "ck",
        &["daemon".to_string(), "triage".to_string()],
        DAEMON_SETTLE_DEADLINE,
    )?;
    for component in selected {
        let mut args = vec!["health".to_string()];
        args.extend(component.module_id().map(str::to_string));
        require_settled(
            validator,
            "ck",
            &args,
            health_deadline(*component, fusiform_is_starting),
        )?;
    }
    Ok(())
}

pub(super) fn health_deadline(component: Component, fusiform_is_starting: bool) -> Duration {
    match component {
        // Core's probe reads the daemon, which `ck daemon triage` already waited for.
        Component::Core => Duration::ZERO,
        // The first registration waits for the model catalog fetch.
        Component::Fusiform if fusiform_is_starting => Duration::from_secs(120),
        _ => MODULE_SETTLE_DEADLINE,
    }
}

/// A failing probe is retried until `deadline` elapses (a zero deadline is
/// a single read). The last attempt's verdict is the verdict: a daemon or
/// module that never comes up fails, just later.
fn require_settled<V: Validator>(
    validator: &mut V,
    label: &str,
    args: &[String],
    deadline: Duration,
) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let result = validator.run(label, args)?;
        if result.success {
            return Ok(());
        }
        if started.elapsed() >= deadline {
            let check = format!("{label} {}", args.join(" "));
            return Err(if result.output.trim().is_empty() {
                format!("validation failed after {}s: {check}", deadline.as_secs())
            } else {
                format!(
                    "validation failed after {}s: {check}\n{}",
                    deadline.as_secs(),
                    result.output
                )
            });
        }
        validator.settle_pause(SETTLE_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ModuleHealth {
        now: Instant,
        health: Option<&'static str>,
        status: Option<&'static str>,
    }

    impl Validator for ModuleHealth {
        fn run(&mut self, _label: &str, args: &[String]) -> Result<ValidationResult, String> {
            let reply = match args[1].as_str() {
                "health" => self.health,
                "module" => self.status,
                _ => panic!("unexpected probe: {args:?}"),
            };
            Ok(reply.map_or_else(
                || ValidationResult::failed("module did not answer"),
                |output| ValidationResult {
                    success: true,
                    output: output.into(),
                },
            ))
        }

        fn settle_pause(&mut self, pause: Duration) {
            self.now += pause;
        }

        fn now(&self) -> Instant {
            self.now
        }
    }

    const CRASHED: &str = r#"{"module":{"state":"restarting","live":false,"restart_count":3,"last_exit_code":7},"last_exit_reason":"crash budget exhausted: max_restarts=3 within window_secs=600"}"#;

    #[test]
    fn setup_crash_uses_the_exit_and_does_not_wait_a_minute() {
        let started = Instant::now();
        let mut validator = ModuleHealth {
            now: started,
            health: None,
            status: Some(CRASHED),
        };
        let problem = part_health(&mut validator, Component::Mc, false, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            problem.sentence(Component::Mc),
            "Context and Memory Manager isn't running. Its process exited with code 7."
        );
        assert!(validator.now - started < MODULE_SETTLE_DEADLINE);
    }

    #[test]
    fn setup_health_wait_spends_only_the_time_left_after_activation() {
        let started = Instant::now();
        let mut validator = ModuleHealth {
            now: started + Duration::from_secs(59),
            health: None,
            status: Some(r#"{"module":{"state":"starting","live":false,"restart_count":0}}"#),
        };
        let problem = part_health(&mut validator, Component::Mc, false, Some(started))
            .unwrap()
            .unwrap();
        assert_eq!(
            problem.sentence(Component::Mc),
            "Context and Memory Manager isn't running. Run `ck doctor` to see why."
        );
        assert_eq!(validator.now - started, MODULE_SETTLE_DEADLINE);
    }

    #[test]
    fn setup_cannot_keep_a_vault_that_did_not_answer() {
        let mut validator = ModuleHealth {
            now: Instant::now(),
            health: None,
            status: Some(CRASHED),
        };
        assert_eq!(
            part_health(&mut validator, Component::Claustrum, false, None)
                .err()
                .unwrap(),
            "Credential Vault isn't running. Its process exited with code 7."
        );
    }

    #[test]
    fn setup_keeps_a_failing_optional_part_and_shows_its_health_summary() {
        let mut validator = ModuleHealth {
            now: Instant::now(),
            health: Some(r#"{"status":"failing","summary":"The store could not be opened."}"#),
            status: None,
        };
        let problem = part_health(&mut validator, Component::Mc, false, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            problem.state(Component::Mc),
            PartState::InstalledWithProblem {
                running: true,
                sentence:
                    "Context and Memory Manager has a problem: The store could not be opened."
                        .into(),
            }
        );
    }

    #[test]
    fn setup_waits_for_a_part_that_is_still_opening_its_data() {
        struct Opening {
            health: ModuleHealth,
            ready_at: Instant,
        }
        impl Validator for Opening {
            fn run(&mut self, label: &str, args: &[String]) -> Result<ValidationResult, String> {
                if self.health.now >= self.ready_at {
                    self.health.health = Some(r#"{"status":"ok"}"#);
                }
                self.health.run(label, args)
            }
            fn settle_pause(&mut self, pause: Duration) {
                self.health.settle_pause(pause);
            }
            fn now(&self) -> Instant {
                self.health.now
            }
        }
        let started = Instant::now();
        let part = |ready_after| Opening {
            health: ModuleHealth {
                now: started,
                health: Some(
                    r#"{"status":"failing","summary":"Model Catalog is starting.","causes":[{"code":"starting","group":"wait","module":"fusiform"}]}"#,
                ),
                status: None,
            },
            ready_at: started + Duration::from_secs(ready_after),
        };
        let look = |validator: &mut Opening| {
            part_health(validator, Component::Fusiform, false, None)
                .unwrap()
                .map(|problem| problem.sentence(Component::Fusiform))
        };
        assert_eq!(look(&mut part(30)), None);

        let mut never = part(3600);
        assert_eq!(
            look(&mut never).unwrap(),
            "Model Catalog has a problem: Model Catalog is starting."
        );
        assert_eq!(never.health.now - started, MODULE_SETTLE_DEADLINE);
    }

    #[derive(Default)]
    struct RecordingValidator {
        calls: Vec<Vec<String>>,
    }
    impl Validator for RecordingValidator {
        fn run(&mut self, _label: &str, args: &[String]) -> Result<ValidationResult, String> {
            self.calls.push(args.to_vec());
            Ok(ValidationResult::success())
        }
    }

    struct FailingValidator;

    impl Validator for FailingValidator {
        fn run(&mut self, _label: &str, _args: &[String]) -> Result<ValidationResult, String> {
            Ok(ValidationResult::failed("captured daemon diagnostic"))
        }
    }

    #[test]
    fn validation_uses_triage_and_health_and_never_fleet_lint() {
        let mut validator = RecordingValidator::default();
        validate_selected(&mut validator, &[Component::Core, Component::Aft], false)
            .expect("healthy fixture");
        assert_eq!(validator.calls[0], ["daemon", "triage"]);
        assert!(validator
            .calls
            .contains(&vec!["health".to_string(), "aft".to_string()]));
        // The offline linter cannot examine a module binary that does not
        // emit --manifest; the live catalog is the authority for an install.
        assert!(
            !validator.calls.iter().any(|args| {
                matches!(
                    (
                        args.first().map(String::as_str),
                        args.get(1).map(String::as_str)
                    ),
                    (Some("daemon"), Some("lint"))
                )
            }),
            "daemon lint is not a setup validator: {:?}",
            validator.calls
        );
    }

    /// A daemon that answers on its Nth probe. Pauses are counted, never
    /// slept, so the settle contract is tested without a clock.
    struct LateDaemon {
        answers_on_probe: usize,
        triage_probes: usize,
        pauses: usize,
    }
    impl Validator for LateDaemon {
        fn run(&mut self, _label: &str, args: &[String]) -> Result<ValidationResult, String> {
            if args.first().map(String::as_str) == Some("daemon") {
                self.triage_probes += 1;
                return Ok(if self.triage_probes >= self.answers_on_probe {
                    ValidationResult::success()
                } else {
                    ValidationResult::failed("daemon is not ready")
                });
            }
            Ok(ValidationResult::success())
        }
        fn settle_pause(&mut self, _pause: Duration) {
            self.pauses += 1;
        }
    }

    /// Ninth finding of the macOS operator drive: the first validation ran
    /// the instant the service manager acknowledged the start and read the
    /// previous run's connection file, calling a healthy daemon dead. The
    /// first probe must wait for the daemon to come up, bounded by a
    /// deadline; later probes are ordinary single reads.
    #[test]
    fn first_daemon_probe_settles_instead_of_reading_once() {
        let mut daemon = LateDaemon {
            answers_on_probe: 4,
            triage_probes: 0,
            pauses: 0,
        };
        validate_selected(&mut daemon, &[Component::Core], false).expect("settles");
        assert_eq!(daemon.triage_probes, 4);
        assert_eq!(
            daemon.pauses, 3,
            "one pause between each failed probe and the next"
        );
    }

    /// A module that registers on its Nth health probe; the daemon and core
    /// answer at once. Distinguishes the module settle from the daemon's.
    struct LateModule {
        registers_on_probe: usize,
        module_probes: usize,
        core_probes: usize,
        pauses: usize,
    }
    impl Validator for LateModule {
        fn run(&mut self, _label: &str, args: &[String]) -> Result<ValidationResult, String> {
            match (args.first().map(String::as_str), args.get(1)) {
                (Some("health"), Some(_)) => {
                    self.module_probes += 1;
                    Ok(if self.module_probes >= self.registers_on_probe {
                        ValidationResult::success()
                    } else {
                        ValidationResult::failed("module is not registered")
                    })
                }
                (Some("health"), None) => {
                    self.core_probes += 1;
                    Ok(ValidationResult::success())
                }
                _ => Ok(ValidationResult::success()),
            }
        }
        fn settle_pause(&mut self, _pause: Duration) {
            self.pauses += 1;
        }
    }

    /// Twelfth finding of the macOS operator drive: `ck health aft` ran the
    /// instant `ck module start` acknowledged and read `unknown_module` —
    /// the module had not sent HELLO yet (it did within the next second).
    /// A module's probe settles on its registration, same contract as the
    /// daemon's first probe; core's own probe reads the already-settled
    /// daemon once.
    #[test]
    fn module_health_probe_settles_on_registration_and_core_reads_once() {
        let mut module = LateModule {
            registers_on_probe: 3,
            module_probes: 0,
            core_probes: 0,
            pauses: 0,
        };
        validate_selected(&mut module, &[Component::Core, Component::Aft], false).expect("settles");
        assert_eq!(module.module_probes, 3, "probed until aft registered");
        assert_eq!(module.core_probes, 1, "core reads the settled daemon once");
        assert_eq!(
            module.pauses, 2,
            "one pause between each failed module probe"
        );
    }

    #[test]
    fn terminal_validation_failure_names_the_check_and_its_captured_output() {
        let mut validator = FailingValidator;
        let error = require_settled(
            &mut validator,
            "ck",
            &["daemon".to_string(), "triage".to_string()],
            Duration::ZERO,
        )
        .expect_err("the failing result must stop validation");
        assert!(error.contains("ck daemon triage"), "{error}");
        assert!(error.contains("captured daemon diagnostic"), "{error}");
    }

    #[test]
    fn a_daemon_that_never_comes_up_still_fails_and_says_how_long_it_waited() {
        let mut daemon = LateDaemon {
            answers_on_probe: usize::MAX,
            triage_probes: 0,
            pauses: 0,
        };
        // The real deadline is wall-clock; drive it with the pure helper and a
        // zero deadline so a single failed probe is terminal.
        let error = require_settled(
            &mut daemon,
            "ck",
            &["daemon".to_string(), "triage".to_string()],
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(error.contains("validation failed after 0s"), "{error}");
        assert_eq!(daemon.triage_probes, 1);
        assert_eq!(daemon.pauses, 0);
    }
    #[test]
    fn bare_setup_validates_only_the_successful_roster() {
        use crate::setup::{
            plan_setup, AlphaTarget, PlanOutcome, PlatformObservation, SetupObserved, SetupRequest,
        };
        for omit_broca in [false, true] {
            let mut observed = SetupObserved::unconfigured_current_host();
            let floor = super::super::planner::SETUP_VAULT_FLOOR;
            observed.claustrum_release = Some((format!("claustrum-v{floor}"), floor.parse().ok()));
            observed.platform = PlatformObservation::Supported(AlphaTarget::LinuxX64);
            observed.releases.insert(
                Component::Mc,
                super::super::model::ReleaseAvailability::DeclaredUnavailable {
                    message: "unpublished".into(),
                },
            );
            if omit_broca {
                observed
                    .configuration_refusals
                    .insert(Component::Broca, "conflicts at modules.broca".into());
            }
            let plan = plan_setup(&observed, &SetupRequest::install(vec![]));
            assert!(plan.is_authorized());
            assert_eq!(
                plan.outcomes
                    .iter()
                    .filter(|outcome| matches!(outcome, PlanOutcome::LeftOut { .. }))
                    .count(),
                if omit_broca { 2 } else { 1 }
            );
            let mut validator = RecordingValidator::default();
            validate_selected(&mut validator, &plan.validation, true).unwrap();
            let mut expected = vec![vec!["daemon", "triage"], vec!["health"]];
            expected.extend(
                [
                    "aft",
                    "insula",
                    "claustrum",
                    "synapse",
                    "fusiform",
                    "cingulate",
                    "entorhinal",
                    "astrocyte",
                    "striatum",
                ]
                .map(|id| vec!["health", id]),
            );
            if !omit_broca {
                expected.push(vec!["health", "broca"]);
            }
            expected.push(vec!["health", "cerebellum"]);
            expected.push(vec!["health", "plexus"]);
            expected.push(vec!["health", "basal"]);
            expected.extend(
                [
                    "callosum",
                    "thalamus-harness",
                    "prefrontal",
                    "occipital",
                    "colliculus",
                    "engram",
                ]
                .map(|id| vec!["health", id]),
            );
            assert_eq!(validator.calls, expected);
        }
    }

    #[test]
    fn fusiform_gets_two_minutes_only_when_started_by_setup() {
        assert_eq!(
            health_deadline(Component::Fusiform, true),
            Duration::from_secs(120)
        );
        assert_eq!(
            health_deadline(Component::Fusiform, false),
            MODULE_SETTLE_DEADLINE
        );
        assert_eq!(
            health_deadline(Component::Striatum, true),
            MODULE_SETTLE_DEADLINE
        );
    }
}
