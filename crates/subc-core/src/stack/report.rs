use cortexkit_causes::Started;
use serde::{Serialize, Serializer};
use serde_json::{json, Value};
use subc_control::{
    operator_prompt::{OperatorPromptState, NO_POLKIT},
    SupervisorEntry, SupervisorHealthStatus,
};
use subc_daemon::{ExecutableIdentity, RecordReadError};

use crate::causes::{self, hub};
use crate::machine::Held;
use crate::setup::left_over::{terminal_block, LeftOver, RecoveryKey};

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
#[serde(remote = "Self")]
pub struct Survivor {
    pub name: String,
    pub pid: u32,
    pub start_time: Option<u64>,
    pub executable: Option<ExecutableIdentity>,
    pub state: SurvivorState,
    pub reason: Option<SurvivorReason>,
}

impl Serialize for Survivor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = Self::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        if let Some(reason) = self.reason {
            let definition = match reason {
                SurvivorReason::IdentityUnreadable => hub::STACK_IDENTITY_UNREADABLE,
                SurvivorReason::ExecutableChanged => hub::STACK_EXECUTABLE_CHANGED,
                SurvivorReason::ContainerUnproven => hub::STACK_CONTAINER_UNPROVEN,
            };
            let cause = hub::thing(causes::new(definition), "program", &self.name, None);
            row["causes"] = json!([cause]);
        }
        row.serialize(serializer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterErrorKind {
    Unreadable,
    Malformed,
    UnknownVersion,
}

#[derive(Debug, Serialize)]
#[serde(remote = "Self")]
pub struct RosterError {
    pub kind: RosterErrorKind,
    pub version: Option<u32>,
    pub message: String,
}

impl Serialize for RosterError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = Self::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        let definition = match self.kind {
            RosterErrorKind::Unreadable => hub::STACK_ROSTER_UNREADABLE,
            RosterErrorKind::Malformed => hub::STACK_ROSTER_MALFORMED,
            RosterErrorKind::UnknownVersion => hub::STACK_ROSTER_UNKNOWN_VERSION,
        };
        let cause = hub::with_number(
            causes::new(definition),
            "version",
            self.version.map(u64::from),
        );
        row["causes"] = json!([cause]);
        row.serialize(serializer)
    }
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
#[serde(remote = "Self")]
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
    /// Why the service starts no module here, if the person has to say first which
    /// of two computers counts.
    #[serde(skip)]
    pub(super) held: Option<Held>,
    #[serde(skip)]
    vault_causes: Vec<Value>,
}

impl Serialize for StackStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut report = Self::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        let mut entries = Vec::new();
        entries.extend(self.held.map(Held::cause));
        if self.manager_error.is_some() {
            entries.push(causes::new(hub::STACK_MANAGER_ERROR));
        }
        if !entries.is_empty() {
            report["causes"] = json!(entries);
        }
        if let (Some(items), Some(rows)) = (&self.unfinished, report["unfinished"].as_array_mut()) {
            for (item, row) in items.iter().zip(rows) {
                row["causes"] = json!(unfinished_causes(item, &self.vault_causes));
            }
        }
        report.serialize(serializer)
    }
}

fn unfinished_causes(item: &LeftOver, vault_causes: &[Value]) -> Vec<Value> {
    let definition = match item {
        LeftOver::CutOff => hub::UNFINISHED_SETUP_CUT_OFF,
        LeftOver::NoVault => hub::UNFINISHED_VAULT_MISSING,
        // Only Setup checks the published Alfonso release.
        LeftOver::NoAlfonso => return Vec::new(),
        LeftOver::VaultLocked => hub::UNFINISHED_VAULT_LOCKED,
        LeftOver::VaultClosed(_) => hub::UNFINISHED_VAULT_CLOSED,
        LeftOver::Confirm(missing) if missing.rule && missing.outdated => {
            hub::UNFINISHED_CONFIRM_OUTDATED
        }
        LeftOver::Confirm(missing)
            if !missing.rule && missing.prompt.state == OperatorPromptState::PasswordMissing =>
        {
            hub::UNFINISHED_CONFIRM_NEEDS_PASSWORD
        }
        LeftOver::Confirm(missing)
            if !missing.rule && missing.prompt.reason.as_deref() == Some(NO_POLKIT) =>
        {
            hub::UNFINISHED_CONFIRM_NEEDS_SERVICE
        }
        LeftOver::Confirm(_) => hub::UNFINISHED_CONFIRM_NOT_SET_UP,
        LeftOver::Protection { app: true } => hub::UNFINISHED_APP_PROTECTION,
        LeftOver::Protection { app: false } => hub::UNFINISHED_VAULT_PROTECTION,
        LeftOver::Limits => hub::UNFINISHED_COMMAND_LIMITS,
        LeftOver::PowerShell => hub::UNFINISHED_POWERSHELL,
        LeftOver::SafetyLevel => hub::UNFINISHED_SAFETY_LEVEL,
        LeftOver::SettingsProtection => hub::UNFINISHED_SETTINGS_PROTECTION,
        LeftOver::RecoveryKey(reason) => match reason {
            RecoveryKey::Nowhere => hub::UNFINISHED_RECOVERY_KEY_MISSING,
            RecoveryKey::Elsewhere(_) => hub::UNFINISHED_RECOVERY_KEY_ELSEWHERE,
            RecoveryKey::Unheard => hub::UNFINISHED_RECOVERY_KEY_UNHEARD,
            RecoveryKey::ChangePending => hub::UNFINISHED_RECOVERY_KEY_CHANGE,
            RecoveryKey::Conflict => hub::UNFINISHED_RECOVERY_KEY_CONFLICT,
        },
        LeftOver::ComputerAdded { .. } => hub::UNFINISHED_COMPUTER_ADDED,
        LeftOver::SearchModels => hub::UNFINISHED_SEARCH_MODELS,
        LeftOver::RankingModel => hub::UNFINISHED_RANKING_MODEL,
        LeftOver::MissingPart(_) => return Vec::new(),
    };
    let origin = if matches!(item, LeftOver::VaultLocked | LeftOver::VaultClosed(_)) {
        vault_causes.to_vec()
    } else {
        Vec::new()
    };
    hub::preceded_by(causes::new(definition), origin)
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
            held: None,
            vault_causes: Vec::new(),
        }
    }

    pub fn set_unfinished_vault_health(&mut self, health: Option<&Value>) {
        self.vault_causes = hub::relayed(health, "claustrum");
    }

    pub fn human(&self) -> String {
        let mut lines: Vec<_> = self
            .held
            .map(|held| held.line().into())
            .into_iter()
            .collect();
        lines.push(format!(
            "Stack status ({})\nManager: {}; stopped marker: {}; login start: {}\nService: pid {}, start time {}, version {}",
            label(self.source), label(self.manager), label(self.stopped_marker), self.login_start,
            self.daemon_pid.map_or_else(|| "unknown".into(), |pid| pid.to_string()),
            self.daemon_start_time.map_or_else(|| "unknown".into(), |time| time.to_string()),
            self.daemon_version,
        ));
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
#[serde(remote = "Self")]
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

impl Serialize for StackResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut report = Self::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        let mut entries = Vec::new();
        if let Some(refusal) = self.refusal {
            let definition = match refusal {
                StackRefusal::PresenceDeclined => hub::STACK_PRESENCE_DECLINED,
                StackRefusal::PresenceUnavailable => hub::STACK_PRESENCE_UNAVAILABLE,
            };
            entries.push(causes::new(definition).with_started(Started::NO));
        }
        if self.manager_error.is_some() {
            entries.push(causes::new(hub::STACK_MANAGER_ERROR));
        }
        if !entries.is_empty() {
            report["causes"] = json!(entries);
        }
        report.serialize(serializer)
    }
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

    #[test]
    fn stack_causes_keep_existing_fields_and_use_the_correct_objects() {
        let report = StackResult {
            refusal: Some(StackRefusal::PresenceDeclined),
            manager_error: Some("/example/manager: no answer".into()),
            roster_error: Some(RosterError {
                kind: RosterErrorKind::UnknownVersion,
                version: Some(12),
                message: "unknown roster version 12".into(),
            }),
            survivors: vec![Survivor {
                name: "example".into(),
                pid: 70,
                start_time: None,
                executable: None,
                state: SurvivorState::Indeterminate,
                reason: Some(SurvivorReason::ExecutableChanged),
            }],
            ..StackResult::refused("Please verify it is you")
        };
        let value = serde_json::to_value(report).unwrap();
        assert_eq!(value["refusal"], "presence_declined");
        assert_eq!(value["manager_error"], "/example/manager: no answer");
        assert_eq!(
            value["causes"],
            json!([
                {"code":"stack_presence_declined","group":"permission","module":"ck","started":"no"},
                {"code":"stack_manager_error","group":"other","module":"ck"}
            ])
        );
        assert_eq!(
            value["roster_error"]["causes"],
            json!([
                {"code":"stack_roster_unknown_version","group":"update","module":"ck","values":{"version":12}}
            ])
        );
        assert_eq!(
            value["survivors"][0]["causes"],
            json!([
                {"code":"stack_executable_changed","group":"other","module":"ck","values":{"program":{"id":"example"}}}
            ])
        );
        let clean = serde_json::to_value(StackResult::default()).unwrap();
        assert!(clean.get("causes").is_none());
    }

    #[test]
    fn stack_causes_attach_health_only_to_the_unfinished_vault_row() {
        let mut status = StackStatus::new(Running, Absent, On);
        status.manager_error = Some("no reply".into());
        status.unfinished = Some(vec![
            LeftOver::VaultClosed("The vault cannot open.".into()),
            LeftOver::Protection { app: false },
        ]);
        status.set_unfinished_vault_health(Some(&json!({"causes":[
            {"code":"key_lost","group":"disk","future":42}
        ]})));
        let value = serde_json::to_value(status).unwrap();
        assert_eq!(value["causes"][0]["code"], "stack_manager_error");
        assert_eq!(value["unfinished"][0]["text"], "The vault cannot open.");
        assert_eq!(
            value["unfinished"][0]["causes"],
            json!([
                {"code":"unfinished_vault_closed","group":"vault_locked","module":"ck"},
                {"code":"key_lost","group":"disk","module":"claustrum","future":42}
            ])
        );
        assert_eq!(
            value["unfinished"][1]["causes"],
            json!([
                {"code":"unfinished_vault_protection","group":"permission","module":"ck"}
            ])
        );
    }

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
    fn stack_status_of_a_held_computer_says_so_first() {
        for held in [Held::Copied, Held::Replaced] {
            let mut report = StackStatus::new(Running, Absent, On);
            report.held = Some(held);
            assert_eq!(report.human().lines().next(), Some(held.line()));
            let wire = serde_json::to_value(&report).unwrap();
            assert_eq!(
                wire["causes"],
                json!([{"code": held.code(), "group": "other", "module": "subc"}])
            );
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
