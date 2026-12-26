use serde::Serialize;
use subc_control::{SupervisorEntry, SupervisorHealthStatus};
use subc_daemon::{ExecutableIdentity, RecordReadError};

use crate::setup::left_over::{terminal_block, LeftOver};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerState {
    Loaded,
    Running,
    NotLoaded,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerState {
    Absent,
    Present,
    Stale,
    Unknown,
}

impl MarkerState {
    pub(crate) fn stopped_by_person(self) -> Option<bool> {
        match self {
            Self::Present => Some(true),
            Self::Absent | Self::Stale => Some(false),
            Self::Unknown => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleState {
    Running,
    Stopped,
    Indeterminate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    Unhealthy,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Source {
    #[serde(rename = "daemon")]
    Daemon,
    #[serde(rename = "manager+roster")]
    ManagerAndRoster,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SurvivorState {
    Alive,
    Indeterminate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SurvivorReason {
    IdentityUnreadable,
    ExecutableChanged,
    ContainerUnproven,
}

#[derive(Debug, Serialize)]
pub struct Survivor {
    pub name: String,
    pub pid: u32,
    pub start_time: Option<u64>,
    pub executable: Option<ExecutableIdentity>,
    pub state: SurvivorState,
    pub reason: Option<SurvivorReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterErrorKind {
    Unreadable,
    Malformed,
    UnknownVersion,
}

#[derive(Debug, Serialize)]
pub struct RosterError {
    pub kind: RosterErrorKind,
    pub version: Option<u32>,
    pub message: String,
}

impl From<RecordReadError> for RosterError {
    fn from(error: RecordReadError) -> Self {
        let (kind, version) = match &error {
            RecordReadError::Io(_) => (RosterErrorKind::Unreadable, None),
            RecordReadError::Malformed(_) => (RosterErrorKind::Malformed, None),
            RecordReadError::UnknownVersion(version) => {
                (RosterErrorKind::UnknownVersion, Some(*version))
            }
        };
        Self {
            kind,
            version,
            message: error.to_string(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ModuleStatus {
    pub name: String,
    pub state: ModuleState,
    pub health: Health,
    pub detail: Option<String>,
}

/// What the CortexKit menu needs beyond the status itself, so that it doesn't
/// have to start `ck module list` as well.
#[derive(Debug, Serialize)]
pub struct MenuView {
    pub modules: Vec<MenuModule>,
}

/// A module as the service reports it, with the names and values that
/// `ck module list --json` uses. [`ModuleStatus`] says less: it leaves out
/// whether the module is switched on and that it is just starting or stopping.
#[derive(Debug, Serialize)]
pub struct MenuModule {
    pub module_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<&'static str>,
    pub state: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configured_enabled: Option<bool>,
    pub health: SupervisorHealthStatus,
}

impl From<&SupervisorEntry> for MenuModule {
    fn from(module: &SupervisorEntry) -> Self {
        Self {
            module_id: module.module_id.clone(),
            display_name: subc_daemon::cortexkit_modules::display_name(&module.module_id),
            state: module.state.clone(),
            enabled: module.enabled,
            configured_enabled: module.configured_enabled,
            health: module.health,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StackStatus {
    schema: &'static str,
    pub source: Source,
    pub manager: ManagerState,
    pub stopped_marker: MarkerState,
    pub stopped_by_person: Option<bool>,
    pub login_start: LoginStartState,
    pub daemon_pid: Option<u32>,
    pub daemon_start_time: Option<u64>,
    pub daemon_version: String,
    pub roster_error: Option<RosterError>,
    pub manager_error: Option<String>,
    /// Why the stopped service can't start: another program has the port the settings name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_in_use: Option<String>,
    pub modules: Vec<ModuleStatus>,
    /// Absent when the service didn't answer. `ck` shows it only with `--quick`,
    /// which is what the menu asks with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub menu: Option<MenuView>,
    /// What a setup left undone, or `None` when nobody looked or nobody can say.
    /// `ck` fills it in, because it asks more than the service manager and the
    /// service.
    pub unfinished: Option<Vec<LeftOver>>,
}

impl StackStatus {
    pub(super) fn new(
        manager: ManagerState,
        stopped_marker: MarkerState,
        login_start: LoginStartState,
    ) -> Self {
        Self {
            schema: "ck.stack.status/v1",
            source: Source::ManagerAndRoster,
            manager,
            stopped_marker,
            stopped_by_person: stopped_marker.stopped_by_person(),
            login_start,
            daemon_pid: None,
            daemon_start_time: None,
            daemon_version: "unknown".into(),
            roster_error: None,
            manager_error: None,
            port_in_use: None,
            modules: Vec::new(),
            menu: None,
            unfinished: None,
        }
    }

    pub fn human(&self) -> String {
        let mut lines = vec![format!(
            "Stack status ({})\nManager: {}; stopped marker: {}; login start: {}\nService: pid {}, start time {}, version {}",
            label(self.source), label(self.manager), label(self.stopped_marker), self.login_start,
            self.daemon_pid.map_or_else(|| "unknown".into(), |pid| pid.to_string()),
            self.daemon_start_time.map_or_else(|| "unknown".into(), |time| time.to_string()),
            self.daemon_version,
        )];
        if let Some(error) = &self.manager_error {
            lines.push(format!("Manager query failed: {error}"));
        }
        if let Some(error) = &self.roster_error {
            lines.push(format!("Roster {}: {}", label(error.kind), error.message));
        }
        for module in &self.modules {
            let detail = module
                .detail
                .as_deref()
                .map_or_else(String::new, |detail| format!(" ({detail})"));
            lines.push(format!(
                "{}: {}, health {}{detail}",
                module.name,
                label(module.state),
                label(module.health)
            ));
        }
        // Nobody stopped the service, so starting it again would only fail again.
        let summary = match &self.port_in_use {
            Some(reason) if self.stopped_by_person == Some(false) => reason,
            // Asking again would only get the same answer.
            _ if self.manager_error.is_some() => crate::setup::runtime::user_manager::help(),
            _ => self.summary(),
        };
        lines.push(summary.into());
        lines.extend(terminal_block(
            self.unfinished.as_deref().unwrap_or_default(),
        ));
        lines.join("\n")
    }

    fn summary(&self) -> &'static str {
        use LoginStartState::{Off, On};
        use ManagerState::{Loaded, NotLoaded, Running};
        use MarkerState::{Absent, Present, Stale};

        match (self.manager, self.stopped_marker, self.login_start) {
            (ManagerState::Unknown, _, _)
            | (_, MarkerState::Unknown, _)
            | (_, _, LoginStartState::Unknown) => {
                "State not fully known; run ck stack status again."
            }
            (Running, _, On) => "Running.",
            (Running, _, Off) => {
                "Running. Login start is off; it will not start at the next sign-in."
            }
            (Loaded | NotLoaded, Present, Off) => {
                "Stopped by you. It starts again when you run ck stack start."
            }
            (Loaded | NotLoaded, Present, On) => {
                "Stopped by you, but it will start at the next sign-in. Run ck stack stop again."
            }
            (Loaded | NotLoaded, Absent | Stale, On) => "Stopped. It starts at the next sign-in.",
            (Loaded | NotLoaded, Absent | Stale, Off) => {
                "Stopped. Login start is off; run ck stack start."
            }
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DegradedModule {
    pub name: String,
    pub detail: Option<String>,
}

pub use crate::setup::runtime::login_start::State as LoginStartState;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StackRefusal {
    PresenceDeclined,
    PresenceUnavailable,
}

#[derive(Debug, Serialize)]
pub struct StackResult {
    pub(super) schema: &'static str,
    pub exit: u8,
    pub survivors: Vec<Survivor>,
    pub unhealthy: Vec<String>,
    pub not_health_checked: Vec<String>,
    pub degraded: Vec<DegradedModule>,
    pub restored: Vec<String>,
    pub marker_removed: bool,
    pub daemon_unreachable: bool,
    pub daemon_past_bound: bool,
    pub relaunched_pid: Option<u32>,
    pub manager_error: Option<String>,
    pub roster_error: Option<RosterError>,
    pub message: Option<String>,
    pub refusal: Option<StackRefusal>,
    pub login_start: LoginStartState,
    /// The wait ended because the service manager gave up, not at the deadline.
    #[serde(skip)]
    pub(super) start_failed: bool,
}

impl Default for StackResult {
    fn default() -> Self {
        Self {
            schema: "ck.stack.result/v1",
            exit: 0,
            survivors: Vec::new(),
            unhealthy: Vec::new(),
            not_health_checked: Vec::new(),
            degraded: Vec::new(),
            restored: Vec::new(),
            marker_removed: false,
            daemon_unreachable: false,
            daemon_past_bound: false,
            relaunched_pid: None,
            manager_error: None,
            roster_error: None,
            message: None,
            refusal: None,
            login_start: LoginStartState::Unknown,
            start_failed: false,
        }
    }
}

impl StackResult {
    pub fn refused(message: impl Into<String>) -> Self {
        Self {
            exit: 2,
            message: Some(message.into()),
            ..Self::default()
        }
    }

    pub(super) fn note(&mut self, message: impl Into<String>) {
        let message = message.into();
        if let Some(existing) = &mut self.message {
            existing.push('\n');
            existing.push_str(&message);
        } else {
            self.message = Some(message);
        }
    }

    /// Whether the service itself has ended and the stop failed only over
    /// modules. A message stands for a further problem.
    pub(super) fn only_modules_left(&self) -> bool {
        !self.survivors.is_empty()
            && !self.daemon_past_bound
            && self.relaunched_pid.is_none()
            && self.manager_error.is_none()
            && self.roster_error.is_none()
            && self.refusal.is_none()
            && self.message.is_none()
    }

    pub(super) fn describe_failed_restart(&mut self, running: bool) {
        self.exit = 1;
        let detail = self.message.take();
        let message = if running {
            let reason = if !self.unhealthy.is_empty() {
                self.unhealthy.join(", ")
            } else if self.daemon_unreachable {
                "the service did not answer supervisor.list by the deadline".into()
            } else {
                "the start leg did not complete successfully".into()
            };
            format!("CortexKit restarted but is not healthy: {reason}")
        } else {
            "CortexKit is stopped; it starts at the next sign-in or with ck stack start".into()
        };
        self.message = Some(message);
        if let Some(detail) = detail {
            self.note(detail);
        }
    }

    pub fn human(&self, stopping: bool) -> String {
        self.human_result(
            if stopping {
                "Stack stopped."
            } else {
                "Stack started."
            },
            stopping,
        )
    }

    pub fn human_restart(&self) -> String {
        self.human_result("Stack restarted.", false)
    }

    fn human_result(&self, success: &str, stopping: bool) -> String {
        let mut lines = Vec::new();
        if self.exit == 0 {
            lines.push(success.into());
        }
        if let Some(message) = &self.message {
            lines.push(message.clone());
        }
        if let Some(error) = &self.manager_error {
            lines.push(format!("Service manager: {error}"));
        }
        if let Some(error) = &self.roster_error {
            lines.push(format!("Roster {}: {}", label(error.kind), error.message));
        }
        for survivor in &self.survivors {
            let state = match survivor.reason {
                None => "is still running",
                Some(SurvivorReason::ContainerUnproven) => {
                    "or a program it started may still be running"
                }
                Some(_) => "may still be running",
            };
            lines.push(format!(
                "{} (process {}) {state}.",
                module_name(&survivor.name),
                survivor.pid
            ));
        }
        if !self.unhealthy.is_empty() {
            lines.push(format!("Unhealthy: {}", self.unhealthy.join(", ")));
        }
        if !self.not_health_checked.is_empty() {
            lines.push(format!(
                "Running, not health-checked: {}",
                self.not_health_checked.join(", ")
            ));
        }
        for module in &self.degraded {
            let detail = module
                .detail
                .as_deref()
                .map_or_else(String::new, |detail| format!(": {detail}"));
            lines.push(format!("{}: running, degraded{detail}", module.name));
        }
        if self.marker_removed {
            lines.push("Removed the stopped marker.".into());
        }
        if self.daemon_unreachable && !self.start_failed {
            lines.push(
                "The CortexKit service did not answer supervisor.list by the deadline.".into(),
            );
        }
        if self.daemon_past_bound {
            lines.push("The CortexKit service did not stop within its wait bound.".into());
        }
        if stopping {
            lines.push(super::STOP_DURATION.into());
        }
        lines.join("\n")
    }
}

/// What people call a module; its id when it isn't one of ours.
pub(super) fn module_name(id: &str) -> &str {
    subc_daemon::cortexkit_modules::display_name(id).unwrap_or(id)
}

fn label(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use LoginStartState::{Off, On};
    use ManagerState::{Loaded, NotLoaded, Running};
    use MarkerState::{Absent, Present, Stale};

    /// Any further problem means that the service may still run, or that nobody
    /// could tell: then a restart must not start a second one.
    #[test]
    fn only_a_stop_without_any_other_problem_has_only_modules_left() {
        let stop = || StackResult {
            exit: 1,
            survivors: vec![Survivor {
                name: "thalamus-harness".into(),
                pid: 50,
                start_time: None,
                executable: None,
                state: SurvivorState::Indeterminate,
                reason: Some(SurvivorReason::ContainerUnproven),
            }],
            ..StackResult::default()
        };
        assert!(stop().only_modules_left());
        let problems: [fn(&mut StackResult); 7] = [
            |stop| stop.survivors.clear(),
            |stop| stop.daemon_past_bound = true,
            |stop| stop.relaunched_pid = Some(42),
            |stop| stop.manager_error = Some("no answer".into()),
            |stop| {
                stop.roster_error = Some(RosterError {
                    kind: RosterErrorKind::Unreadable,
                    version: None,
                    message: "no answer".into(),
                });
            },
            |stop| stop.refusal = Some(StackRefusal::PresenceDeclined),
            |stop| stop.message = Some("stopped late".into()),
        ];
        for (index, problem) in problems.into_iter().enumerate() {
            let mut stop = stop();
            problem(&mut stop);
            assert!(!stop.only_modules_left(), "problem {index}");
        }
    }

    #[test]
    fn stack_status_summarizes_each_known_state() {
        for (manager, marker, login_start, stopped_by_person, summary) in [
            (Running, Stale, On, false, "Running."),
            (
                Running,
                Absent,
                Off,
                false,
                "Running. Login start is off; it will not start at the next sign-in.",
            ),
            (
                Loaded,
                Present,
                Off,
                true,
                "Stopped by you. It starts again when you run ck stack start.",
            ),
            (
                NotLoaded,
                Present,
                On,
                true,
                "Stopped by you, but it will start at the next sign-in. Run ck stack stop again.",
            ),
            (
                Loaded,
                Absent,
                On,
                false,
                "Stopped. It starts at the next sign-in.",
            ),
            (
                NotLoaded,
                Stale,
                Off,
                false,
                "Stopped. Login start is off; run ck stack start.",
            ),
        ] {
            let report = StackStatus::new(manager, marker, login_start);
            let human = report.human();
            assert_eq!(
                human.lines().skip(3).collect::<Vec<_>>(),
                [summary],
                "{human}"
            );
            let wire = serde_json::to_value(&report).unwrap();
            assert_eq!(wire["stopped_by_person"], stopped_by_person);
        }
    }

    #[test]
    fn stack_status_unknown_takes_precedence() {
        for (manager, marker, login_start, manager_line, stopped_by_person, login) in [
            (
                ManagerState::Unknown,
                Absent,
                On,
                "Manager: unknown; stopped marker: absent; login start: on",
                json!(false),
                "on",
            ),
            (
                Running,
                MarkerState::Unknown,
                On,
                "Manager: running; stopped marker: unknown; login start: on",
                json!(null),
                "on",
            ),
            (
                Loaded,
                Present,
                LoginStartState::Unknown,
                "Manager: loaded; stopped marker: present; login start: unknown",
                json!(true),
                "unknown",
            ),
        ] {
            let report = StackStatus::new(manager, marker, login_start);
            let human = report.human();
            assert_eq!(human.lines().nth(1), Some(manager_line));
            assert_eq!(
                human.lines().skip(3).collect::<Vec<_>>(),
                ["State not fully known; run ck stack status again."],
                "{human}"
            );
            let wire = serde_json::to_value(&report).unwrap();
            assert_eq!(wire.get("stopped_by_person"), Some(&stopped_by_person));
            assert_eq!(wire["login_start"], login);
        }
    }

    #[test]
    fn stack_stop_result_explains_lasting_stop() {
        let human = StackResult::default().human(true);
        assert!(!human.contains("logout or reboot"), "{human}");
        assert_eq!(human.lines().last(), Some(
            "A stop holds until `ck stack start`, including across sign-out and restart. \
             `ck setup` also starts the stack; `ck upgrade` (including app upgrade and undo) and fleet placement tools leave a stopped stack stopped."
        ));
    }
}
