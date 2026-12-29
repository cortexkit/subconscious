//! Projects observations from `ck` into a menu without using a clock or a native UI.

use semver::Version;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    time::Duration,
};

const DAEMON_START_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusSource {
    Daemon,
    ManagerAndRoster,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagerState {
    Running,
    Loaded,
    NotLoaded,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginStart {
    On,
    Off,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackStatus {
    pub source: StatusSource,
    pub manager: ManagerState,
    pub login_start: LoginStart,
    pub stopped_by_person: Option<bool>,
    pub lasting_stop_supported: bool,
}

impl StackStatus {
    /// Decode the fields the menu uses from a successful `ck stack status --json`.
    pub fn from_json(value: &Value) -> Option<Self> {
        let source = match value.get("source")?.as_str()? {
            "daemon" => StatusSource::Daemon,
            "manager+roster" => StatusSource::ManagerAndRoster,
            _ => return None,
        };
        let manager = match value.get("manager")?.as_str()? {
            "running" => ManagerState::Running,
            "loaded" => ManagerState::Loaded,
            "not_loaded" => ManagerState::NotLoaded,
            _ => ManagerState::Unknown,
        };
        let login_start = match value.get("login_start").and_then(Value::as_str) {
            Some("on") => LoginStart::On,
            Some("off") => LoginStart::Off,
            _ => LoginStart::Unknown,
        };
        let stopped_by_person = value.get("stopped_by_person").and_then(Value::as_bool);
        // A present but unknown reading differs from an older ck that lacks both fields.
        let lasting_stop_supported =
            value.get("login_start").is_some() || value.get("stopped_by_person").is_some();
        Some(Self {
            source,
            manager,
            login_start,
            stopped_by_person,
            lasting_stop_supported,
        })
    }
}

#[derive(Clone, Copy)]
pub enum StatusRead<'a> {
    Current {
        status: &'a StackStatus,
        /// Time continuously observed with the manager running but no daemon reply.
        /// The caller measures this; other status combinations ignore it.
        daemon_unreachable_for: Duration,
    },
    Failed {
        /// Used only to identify an older `ck`, not to display its old stack state.
        last_success: Option<&'a StackStatus>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleRow {
    pub id: String,
    pub display_name: Option<String>,
    pub state: String,
    pub enabled: bool,
    pub configured_enabled: Option<bool>,
    pub health: String,
}

impl ModuleRow {
    /// Decode `ck --json module list`. An unreadable row fails the list rather
    /// than silently dropping a module from the menu and counts.
    pub fn list_from_json(value: &Value) -> Option<Vec<Self>> {
        value
            .get("modules")?
            .as_array()?
            .iter()
            .map(Self::from_json)
            .collect()
    }

    /// The same rows in `ck stack status --quick --json`. `None` when `ck` is
    /// too old to send them there.
    pub fn list_from_status(status: &Value) -> Option<Vec<Self>> {
        Self::list_from_json(status.get("menu")?)
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            id: value.get("module_id")?.as_str()?.into(),
            display_name: value
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            state: value.get("state")?.as_str()?.into(),
            enabled: value.get("enabled")?.as_bool()?,
            configured_enabled: value.get("configured_enabled").and_then(Value::as_bool),
            health: value.get("health")?.as_str()?.into(),
        })
    }

    fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.id)
    }

    /// The state that the last reading of `ck` shows.
    fn menu_state(&self) -> ModuleState {
        match self.state.as_str() {
            "starting" => ModuleState::InTransition("Starting…"),
            "restarting" => ModuleState::InTransition("Restarting…"),
            "draining" if self.enabled => ModuleState::InTransition("Restarting…"),
            "draining" => ModuleState::InTransition("Stopping…"),
            "disabled" => ModuleState::Stopped,
            _ if !self.enabled => ModuleState::Stopped,
            "running" => match self.health.as_str() {
                "ok" | "unknown" => ModuleState::Running,
                "failing" | "unresponsive" => ModuleState::Failed,
                // "degraded", or a word from a newer daemon: the module runs, so
                // don't claim that it failed.
                _ => ModuleState::Problem,
            },
            // "stopped" here is a module that should run.
            "failed" | "unresponsive" | "stopped" => ModuleState::Failed,
            // A newer daemon can send a state that this menu doesn't know.
            _ => ModuleState::Problem,
        }
    }

    /// The state to show: the person's own click counts before `ck` reports it.
    fn shown_state(&self, pending: Option<&PendingAction<'_>>) -> ModuleState {
        match pending {
            Some(PendingAction::Module { verb, id }) if *id == self.id => {
                ModuleState::InTransition(verb.progress())
            }
            _ => self.menu_state(),
        }
    }
}

#[derive(Clone, Copy)]
pub enum ModuleList<'a> {
    Current(&'a [ModuleRow]),
    Unavailable {
        last_success: Option<&'a [ModuleRow]>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Start,
    Restart,
    Stop,
}

impl Verb {
    fn wire(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Restart => "restart",
            Self::Stop => "stop",
        }
    }

    fn progress(self) -> &'static str {
        match self {
            Self::Start => "Starting…",
            Self::Restart => "Restarting…",
            Self::Stop => "Stopping…",
        }
    }
}

#[derive(Clone, Copy)]
pub enum PendingAction<'a> {
    Stack(Verb),
    Module { verb: Verb, id: &'a str },
    OpenAlfonso,
}

/// A summary of the last successful update result, or the state before one exists.
pub enum UpdateState<'a> {
    Checking,
    UpToDate,
    CoreAvailable {
        version: &'a str,
        other_modules: usize,
    },
    ModulesAvailable(NonZeroUsize),
    Failed,
}

impl<'a> UpdateState<'a> {
    /// Summarize `ck upgrade --check --json`. Pass `None` for an unavailable
    /// exit code or unreadable stdout. A failed check returns `None` so the
    /// caller can keep its last successful result.
    pub fn from_check(exit: Option<i32>, output: Option<&'a Value>) -> Option<Self> {
        if exit != Some(0) {
            return None;
        }

        let mut core: Option<(bool, Version, &str)> = None;
        let mut others = HashSet::new();
        for update in output?.get("updates")?.as_array()? {
            let component = update.get("component")?.as_str()?;
            let target = update.get("target")?.as_str()?;
            let to = update.get("to")?.as_str()?;
            // The plan already lists digest repairs as updates, even when the version is unchanged.
            if component != "core" {
                others.insert(component);
                continue;
            }

            let is_ck = target == "ck";
            let version = Version::parse(to).ok()?;
            if core.as_ref().is_none_or(|(best_is_ck, best, _)| {
                is_ck
                    .cmp(best_is_ck)
                    .then_with(|| version.cmp_precedence(best))
                    .is_gt()
            }) {
                core = Some((is_ck, version, to));
            }
        }

        Some(match core {
            Some((_, _, version)) => Self::CoreAvailable {
                version,
                other_modules: others.len(),
            },
            None => NonZeroUsize::new(others.len()).map_or(Self::UpToDate, Self::ModulesAvailable),
        })
    }
}

pub struct MenuInput<'a> {
    pub status: StatusRead<'a>,
    pub modules: ModuleList<'a>,
    pub update: UpdateState<'a>,
    pub pending: Option<PendingAction<'a>>,
    pub login_entry_present: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconBase {
    Running,
    Attention,
    InTransition,
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuIcon {
    pub base: IconBase,
    pub update_dot: bool,
}

/// Each color is also drawn in a shape of its own, for people who can't tell the
/// colors apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DotColor {
    Green,
    Yellow,
    Red,
    Grey,
}

/// The dot in front of a module's name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModuleDot {
    pub color: DotColor,
    /// What the dot says, for screen readers.
    pub word: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MenuModel {
    pub icon: MenuIcon,
    pub items: Vec<MenuItem>,
}

/// A native click maps to a command by its stable [`Command::id`]. IDs do not
/// depend on translated or deduplicated labels, state, or menu position.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Stack(Verb),
    Module { verb: Verb, id: String },
    OpenAlfonso { start_stack: bool },
    Update,
    ToggleOpenAtLogin,
    Quit,
}

impl Command {
    /// IDs are `stack:<verb>`, `module:<verb>:<module id>`, `app:open:alfonso-desktop`,
    /// `update`, `open-at-login`, or `quit`. In module IDs, everything after the
    /// second colon is the verbatim module id.
    pub fn id(&self) -> Cow<'static, str> {
        match self {
            Self::Stack(Verb::Start) => "stack:start".into(),
            Self::Stack(Verb::Restart) => "stack:restart".into(),
            Self::Stack(Verb::Stop) => "stack:stop".into(),
            Self::Module { verb, id } => format!("module:{}:{id}", verb.wire()).into(),
            Self::OpenAlfonso { .. } => "app:open:alfonso-desktop".into(),
            Self::Update => "update".into(),
            Self::ToggleOpenAtLogin => "open-at-login".into(),
            Self::Quit => "quit".into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum MenuItem {
    Text(String),
    Separator,
    Action {
        label: String,
        command: Command,
        enabled: bool,
    },
    Submenu {
        label: String,
        dot: Option<ModuleDot>,
        items: Vec<Self>,
        enabled: bool,
    },
    Check {
        label: String,
        command: Command,
        checked: bool,
        enabled: bool,
    },
}

impl MenuItem {
    fn action(label: impl Into<String>, command: Command, enabled: bool) -> Self {
        Self::Action {
            label: label.into(),
            command,
            enabled,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StackState {
    Running(Option<usize>),
    NeedsAttention(ModuleCounts),
    Starting,
    Stopping,
    NotResponding,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleState {
    InTransition(&'static str),
    Stopped,
    Running,
    /// It runs but reports a problem, or its state is a word this menu doesn't know.
    Problem,
    /// It should run and doesn't, or it runs and doesn't work.
    Failed,
}

impl ModuleState {
    fn line(self) -> &'static str {
        match self {
            Self::InTransition(line) => line,
            Self::Stopped => "Stopped",
            Self::Running => "Running",
            Self::Problem | Self::Failed => "Needs attention",
        }
    }

    fn dot(self) -> ModuleDot {
        let (color, word) = match self {
            Self::InTransition(line) => (DotColor::Yellow, line),
            Self::Stopped => (DotColor::Grey, "Stopped"),
            Self::Running => (DotColor::Green, "Running"),
            Self::Problem => (DotColor::Yellow, "Has a problem"),
            Self::Failed => (DotColor::Red, "Not working"),
        };
        ModuleDot { color, word }
    }

    /// Whether the first line of the menu counts the module and the tray icon shows trouble.
    fn has_problem(self) -> bool {
        match self {
            Self::Problem | Self::Failed => true,
            Self::InTransition(_) | Self::Stopped | Self::Running => false,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ModuleCounts {
    enabled: usize,
    attention: usize,
}

impl ModuleCounts {
    fn from_rows(rows: &[ModuleRow], pending: Option<&PendingAction<'_>>) -> Self {
        let mut counts = Self::default();
        for row in rows {
            let state = row.shown_state(pending);
            counts.enabled += usize::from(row.enabled && state != ModuleState::Stopped);
            counts.attention += usize::from(state.has_problem());
        }
        counts
    }
}

impl StatusRead<'_> {
    fn stack_state(
        self,
        modules: ModuleList<'_>,
        pending: Option<&PendingAction<'_>>,
    ) -> StackState {
        if let Some(PendingAction::Stack(verb)) = pending {
            return match verb {
                Verb::Stop => StackState::Stopping,
                Verb::Start | Verb::Restart => StackState::Starting,
            };
        }
        let Self::Current {
            status,
            daemon_unreachable_for,
        } = self
        else {
            return StackState::NotResponding;
        };
        if status.source == StatusSource::Daemon {
            let ModuleList::Current(rows) = modules else {
                return StackState::Running(None);
            };
            let counts = ModuleCounts::from_rows(rows, pending);
            return if counts.attention > 0 {
                StackState::NeedsAttention(counts)
            } else {
                StackState::Running(Some(counts.enabled))
            };
        }
        match status.manager {
            ManagerState::Running if daemon_unreachable_for < DAEMON_START_GRACE => {
                StackState::Starting
            }
            ManagerState::Running | ManagerState::Unknown => StackState::NotResponding,
            ManagerState::Loaded | ManagerState::NotLoaded => StackState::Stopped,
        }
    }

    fn old_ck(self) -> bool {
        let latest_success = match self {
            Self::Current { status, .. } => Some(status),
            Self::Failed { last_success } => last_success,
        };
        latest_success.is_some_and(|status| !status.lasting_stop_supported)
    }

    fn can_restart(self) -> bool {
        matches!(self, Self::Current { status, .. }
            if status.manager != ManagerState::Unknown
                && status.login_start == LoginStart::On
                && status.stopped_by_person == Some(false))
    }
}

impl StackState {
    fn icon(self) -> IconBase {
        match self {
            Self::Running(_) => IconBase::Running,
            Self::NeedsAttention(_) | Self::NotResponding => IconBase::Attention,
            Self::Starting | Self::Stopping => IconBase::InTransition,
            Self::Stopped => IconBase::Stopped,
        }
    }

    fn status_line(self) -> String {
        match self {
            Self::Running(None) => "CortexKit is running".into(),
            Self::Running(Some(n)) => format!("CortexKit is running · {}", modules_label(n)),
            Self::NeedsAttention(ModuleCounts { enabled, attention }) => format!(
                "CortexKit is running · {} · {attention} {} a problem",
                modules_label(enabled),
                if attention == 1 { "has" } else { "have" },
            ),
            Self::Starting => "Starting…".into(),
            Self::Stopping => "Stopping…".into(),
            Self::NotResponding => "CortexKit is not responding".into(),
            Self::Stopped => "CortexKit is stopped".into(),
        }
    }
}

/// Build the complete menu from a snapshot. If a read fails, the last successful
/// module list supplies read-only rows and the last successful status can tell us
/// whether `ck stack stop` keeps CortexKit stopped across sign-out and restart.
/// Neither cached read determines the icon.
pub fn build_menu(input: MenuInput<'_>) -> MenuModel {
    let pending = input.pending.as_ref();
    let state = input.status.stack_state(input.modules, pending);
    let base = state.icon();
    let old_ck = input.status.old_ck();
    let mut line = state.status_line();
    if old_ck {
        line.push_str(" · update CortexKit to stop it here");
    }
    let controls_enabled = pending.is_none() && base != IconBase::InTransition;
    let mut items = vec![MenuItem::Text(line), MenuItem::Separator];
    let stopped = state == StackState::Stopped;
    if stopped {
        items.push(MenuItem::action(
            "Start CortexKit",
            Command::Stack(Verb::Start),
            controls_enabled,
        ));
    }
    items.push(MenuItem::action(
        "Open Alfonso",
        Command::OpenAlfonso {
            start_stack: stopped,
        },
        controls_enabled,
    ));
    if !stopped {
        if state != StackState::NotResponding {
            if let Some(modules) = modules_menu(
                input.modules,
                pending,
                controls_enabled,
                base != IconBase::InTransition,
            ) {
                items.extend([MenuItem::Separator, modules]);
            }
        }
        items.extend([
            MenuItem::Separator,
            MenuItem::action(
                "Restart CortexKit",
                Command::Stack(Verb::Restart),
                controls_enabled && input.status.can_restart(),
            ),
            MenuItem::action(
                "Stop CortexKit…",
                Command::Stack(Verb::Stop),
                controls_enabled && !old_ck,
            ),
        ]);
    }
    let (update_item, update_available) = update_item(input.update);
    items.extend([
        MenuItem::Separator,
        update_item,
        MenuItem::Separator,
        MenuItem::Check {
            label: "Open at login".into(),
            command: Command::ToggleOpenAtLogin,
            checked: input.login_entry_present,
            enabled: true,
        },
        MenuItem::action("Quit menu", Command::Quit, true),
    ]);
    MenuModel {
        icon: MenuIcon {
            base,
            update_dot: update_available && base != IconBase::Attention,
        },
        items,
    }
}

fn modules_menu(
    list: ModuleList<'_>,
    pending: Option<&PendingAction<'_>>,
    actions_enabled: bool,
    submenus_enabled: bool,
) -> Option<MenuItem> {
    let (rows, failed) = match list {
        ModuleList::Current(rows) => (rows, false),
        ModuleList::Unavailable { last_success } => (last_success?, true),
    };
    let mut by_label = HashMap::new();
    for row in rows {
        *by_label.entry(row.label()).or_insert(0) += 1;
    }
    let mut labeled = rows
        .iter()
        .map(|row| {
            let label = row.label();
            let label = if by_label[label] > 1 {
                format!("{label} ({})", row.id)
            } else {
                label.to_owned()
            };
            (label, row)
        })
        .collect::<Vec<_>>();
    labeled.sort_by_cached_key(|(label, _)| label.to_lowercase());
    let mut items = Vec::new();
    if failed {
        items.push(MenuItem::Text("Module list could not be read".into()));
    }
    items.extend(labeled.into_iter().map(|(label, row)| {
        module_menu(
            label,
            row,
            pending,
            failed,
            actions_enabled,
            submenus_enabled,
        )
    }));
    Some(MenuItem::Submenu {
        label: "Modules".into(),
        dot: None,
        items,
        enabled: submenus_enabled,
    })
}

fn module_menu(
    label: String,
    row: &ModuleRow,
    pending: Option<&PendingAction<'_>>,
    outdated: bool,
    actions_enabled: bool,
    submenu_enabled: bool,
) -> MenuItem {
    let state = row.menu_state();
    let shown = row.shown_state(pending);
    let dot = if outdated {
        ModuleDot {
            color: DotColor::Grey,
            word: "Not known",
        }
    } else {
        shown.dot()
    };
    let actions_enabled = actions_enabled && !outdated;
    let mut line = shown.line().to_owned();
    if row
        .configured_enabled
        .is_some_and(|configured| configured != row.enabled)
    {
        line.push_str(" (until the next restart)");
    }
    let mut items = vec![MenuItem::Text(line), MenuItem::Separator];
    let action = |label, verb, enabled| {
        MenuItem::action(
            label,
            Command::Module {
                verb,
                id: row.id.clone(),
            },
            enabled,
        )
    };
    if state == ModuleState::Stopped {
        items.push(action("Start", Verb::Start, actions_enabled));
    } else {
        let enabled = actions_enabled && !matches!(state, ModuleState::InTransition(_));
        items.extend([
            action("Restart", Verb::Restart, enabled),
            action("Stop…", Verb::Stop, enabled),
        ]);
    }
    MenuItem::Submenu {
        label,
        dot: Some(dot),
        items,
        enabled: submenu_enabled,
    }
}

fn modules_label(count: usize) -> String {
    if count == 1 {
        "1 module".into()
    } else {
        format!("{count} modules")
    }
}

fn update_item(update: UpdateState<'_>) -> (MenuItem, bool) {
    let available = match update {
        UpdateState::Checking => return (MenuItem::Text("Checking for updates…".into()), false),
        UpdateState::UpToDate => return (MenuItem::Text("Up to date".into()), false),
        UpdateState::Failed => return (MenuItem::Text("Couldn't check for updates".into()), false),
        UpdateState::CoreAvailable {
            version,
            other_modules: 0,
        } => format!("CortexKit {version}"),
        UpdateState::CoreAvailable {
            version,
            other_modules,
        } => format!("CortexKit {version} and {}", modules_label(other_modules)),
        UpdateState::ModulesAvailable(n) => modules_label(n.get()),
    };
    (
        MenuItem::action(
            format!("Update available: {available}…"),
            Command::Update,
            true,
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAEMON: StackStatus = StackStatus {
        source: StatusSource::Daemon,
        manager: ManagerState::Running,
        login_start: LoginStart::On,
        stopped_by_person: Some(false),
        lasting_stop_supported: true,
    };

    fn snapshot<'a>(status: &'a StackStatus, rows: &'a [ModuleRow]) -> MenuInput<'a> {
        MenuInput {
            status: StatusRead::Current {
                status,
                daemon_unreachable_for: Duration::ZERO,
            },
            modules: ModuleList::Current(rows),
            update: UpdateState::UpToDate,
            pending: None,
            login_entry_present: false,
        }
    }

    fn row(id: &str, state: &str, enabled: bool, health: &str) -> ModuleRow {
        ModuleRow::list_from_json(&json!({"op":"supervisor.list","modules":[{
            "module_id": id, "state": state, "enabled": enabled, "health": health
        }]}))
        .unwrap()
        .remove(0)
    }

    fn layout(items: &[MenuItem]) -> Vec<(&str, bool)> {
        items
            .iter()
            .map(|item| match item {
                MenuItem::Text(label) => (label.as_str(), false),
                MenuItem::Separator => ("—", false),
                MenuItem::Action { label, enabled, .. }
                | MenuItem::Submenu { label, enabled, .. }
                | MenuItem::Check { label, enabled, .. } => (label.as_str(), *enabled),
            })
            .collect()
    }

    fn before_tail(model: &MenuModel) -> &[MenuItem] {
        let (body, tail) = model.items.split_at(model.items.len() - 5);
        assert_eq!(
            layout(tail),
            [
                ("—", false),
                ("Up to date", false),
                ("—", false),
                ("Open at login", true),
                ("Quit menu", true),
            ]
        );
        assert!(matches!(tail[0], MenuItem::Separator));
        assert!(matches!(tail[2], MenuItem::Separator));
        assert!(matches!(
            tail[3],
            MenuItem::Check {
                command: Command::ToggleOpenAtLogin,
                ..
            }
        ));
        assert!(matches!(
            tail[4],
            MenuItem::Action {
                command: Command::Quit,
                ..
            }
        ));
        body
    }

    fn submenu<'a>(items: &'a [MenuItem], name: &str) -> &'a [MenuItem] {
        items
            .iter()
            .find_map(|item| match item {
                MenuItem::Submenu { label, items, .. } if label == name => Some(items.as_slice()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing submenu {name}"))
    }

    fn dot(items: &[MenuItem], name: &str) -> Option<ModuleDot> {
        items
            .iter()
            .find_map(|item| match item {
                MenuItem::Submenu { label, dot, .. } if label == name => Some(*dot),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing submenu {name}"))
    }

    #[test]
    fn daemon_source_wins_over_every_manager_state() {
        let rows = [row("alpha", "running", true, "ok")];
        for manager in [
            ManagerState::Running,
            ManagerState::Loaded,
            ManagerState::NotLoaded,
            ManagerState::Unknown,
        ] {
            let status = StackStatus { manager, ..DAEMON };
            let model = build_menu(snapshot(&status, &rows));
            assert_eq!(
                model.icon,
                MenuIcon {
                    base: IconBase::Running,
                    update_dot: false
                }
            );
            assert_eq!(
                layout(before_tail(&model)),
                [
                    ("CortexKit is running · 1 module", false),
                    ("—", false),
                    ("Open Alfonso", true),
                    ("—", false),
                    ("Modules", true),
                    ("—", false),
                    ("Restart CortexKit", manager != ManagerState::Unknown),
                    ("Stop CortexKit…", true),
                ]
            );
        }
    }

    #[test]
    fn offline_manager_running_has_a_sixty_second_grace_period() {
        let status = StackStatus {
            source: StatusSource::ManagerAndRoster,
            ..DAEMON
        };
        for (elapsed_ms, starting) in [(0, true), (59_999, true), (60_000, false), (120_000, false)]
        {
            let mut input = snapshot(&status, &[]);
            input.modules = ModuleList::Unavailable { last_success: None };
            input.status = StatusRead::Current {
                status: &status,
                daemon_unreachable_for: Duration::from_millis(elapsed_ms),
            };
            let model = build_menu(input);
            if starting {
                assert_eq!(model.icon.base, IconBase::InTransition);
                assert_eq!(
                    layout(before_tail(&model)),
                    [
                        ("Starting…", false),
                        ("—", false),
                        ("Open Alfonso", false),
                        ("—", false),
                        ("Restart CortexKit", false),
                        ("Stop CortexKit…", false),
                    ]
                );
            } else {
                assert_eq!(model.icon.base, IconBase::Attention);
                assert_eq!(
                    layout(before_tail(&model)),
                    [
                        ("CortexKit is not responding", false),
                        ("—", false),
                        ("Open Alfonso", true),
                        ("—", false),
                        ("Restart CortexKit", true),
                        ("Stop CortexKit…", true),
                    ]
                );
            }
        }
    }

    #[test]
    fn offline_loaded_or_not_loaded_is_stopped_and_open_requires_start() {
        for manager in [ManagerState::Loaded, ManagerState::NotLoaded] {
            let status = StackStatus {
                source: StatusSource::ManagerAndRoster,
                manager,
                ..DAEMON
            };
            let model = build_menu(snapshot(&status, &[]));
            let items = before_tail(&model);
            assert_eq!(model.icon.base, IconBase::Stopped);
            assert_eq!(
                layout(items),
                [
                    ("CortexKit is stopped", false),
                    ("—", false),
                    ("Start CortexKit", true),
                    ("Open Alfonso", true),
                ]
            );
            assert!(
                matches!(&items[2], MenuItem::Action { command, .. } if command.id() == "stack:start")
            );
            assert!(matches!(
                items[3],
                MenuItem::Action {
                    command: Command::OpenAlfonso { start_stack: true },
                    ..
                }
            ));
        }
    }

    #[test]
    fn offline_unknown_manager_is_not_responding() {
        let status = StackStatus {
            source: StatusSource::ManagerAndRoster,
            manager: ManagerState::Unknown,
            ..DAEMON
        };
        let model = build_menu(snapshot(&status, &[]));
        assert_eq!(model.icon.base, IconBase::Attention);
        assert_eq!(
            layout(before_tail(&model)),
            [
                ("CortexKit is not responding", false),
                ("—", false),
                ("Open Alfonso", true),
                ("—", false),
                ("Restart CortexKit", false),
                ("Stop CortexKit…", true),
            ]
        );
    }

    #[test]
    fn failed_status_only_uses_last_success_to_restrict_legacy_stop() {
        let legacy =
            StackStatus::from_json(&json!({"source":"daemon","manager":"running"})).unwrap();
        for (last_success, status_line, stop_enabled) in [
            (None, "CortexKit is not responding", true),
            (Some(&DAEMON), "CortexKit is not responding", true),
            (
                Some(&legacy),
                "CortexKit is not responding · update CortexKit to stop it here",
                false,
            ),
        ] {
            let model = build_menu(MenuInput {
                status: StatusRead::Failed { last_success },
                ..snapshot(&DAEMON, &[])
            });
            assert_eq!(model.icon.base, IconBase::Attention);
            assert_eq!(
                layout(before_tail(&model)),
                [
                    (status_line, false),
                    ("—", false),
                    ("Open Alfonso", true),
                    ("—", false),
                    ("Restart CortexKit", false),
                    ("Stop CortexKit…", stop_enabled),
                ]
            );
        }
    }

    #[test]
    fn missing_status_fields_are_unknown_and_only_both_missing_indicate_legacy_ck() {
        for (fields, login_start, stopped_by_person, legacy) in [
            (json!({}), LoginStart::Unknown, None, true),
            (json!({"login_start":"on"}), LoginStart::On, None, false),
            (
                json!({"stopped_by_person":false}),
                LoginStart::Unknown,
                Some(false),
                false,
            ),
            (
                json!({"login_start":"unknown","stopped_by_person":null}),
                LoginStart::Unknown,
                None,
                false,
            ),
            (
                json!({"login_start":"off","stopped_by_person":false}),
                LoginStart::Off,
                Some(false),
                false,
            ),
            (
                json!({"login_start":"on","stopped_by_person":true}),
                LoginStart::On,
                Some(true),
                false,
            ),
        ] {
            let mut wire =
                json!({"schema":"ck.stack.status/v1","source":"daemon","manager":"running"});
            wire.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let status = StackStatus::from_json(&wire).unwrap();
            assert_eq!(status.login_start, login_start);
            assert_eq!(status.stopped_by_person, stopped_by_person);
            let model = build_menu(snapshot(&status, &[]));
            let body = layout(before_tail(&model));
            assert_eq!(
                &body[6..],
                [("Restart CortexKit", false), ("Stop CortexKit…", !legacy)]
            );
            assert_eq!(
                body[0].0,
                if legacy {
                    "CortexKit is running · 0 modules · update CortexKit to stop it here"
                } else {
                    "CortexKit is running · 0 modules"
                }
            );
        }
        assert_eq!(
            StackStatus::from_json(&json!({"source":"manager+roster","manager":"not_loaded"}))
                .unwrap()
                .manager,
            ManagerState::NotLoaded
        );
        assert!(StackStatus::from_json(&json!({"error":"missing source and manager"})).is_none());
    }

    #[test]
    fn module_rows_follow_state_precedence_and_wire_health() {
        // After the row's state come the submenu's first line, the dot, the menu's first line,
        // and whether module actions are enabled.
        let up = "CortexKit is running · 1 module";
        let down = "CortexKit is running · 0 modules";
        let attention = "CortexKit is running · 1 module · 1 has a problem";
        let (green, yellow, red, grey) = (
            DotColor::Green,
            DotColor::Yellow,
            DotColor::Red,
            DotColor::Grey,
        );
        for (state, enabled, health, line, color, status, actionable) in [
            ("starting", true, "failing", "Starting…", yellow, up, false),
            (
                "starting",
                false,
                "failing",
                "Starting…",
                yellow,
                down,
                false,
            ),
            (
                "restarting",
                true,
                "failing",
                "Restarting…",
                yellow,
                up,
                false,
            ),
            (
                "restarting",
                false,
                "failing",
                "Restarting…",
                yellow,
                down,
                false,
            ),
            (
                "draining",
                true,
                "failing",
                "Restarting…",
                yellow,
                up,
                false,
            ),
            (
                "draining",
                false,
                "failing",
                "Stopping…",
                yellow,
                down,
                false,
            ),
            ("running", true, "ok", "Running", green, up, true),
            ("running", true, "unknown", "Running", green, up, true),
            (
                "running",
                true,
                "degraded",
                "Needs attention",
                yellow,
                attention,
                true,
            ),
            (
                "running",
                true,
                "failing",
                "Needs attention",
                red,
                attention,
                true,
            ),
            (
                "running",
                true,
                "unresponsive",
                "Needs attention",
                red,
                attention,
                true,
            ),
            (
                "running",
                true,
                "future_health",
                "Needs attention",
                yellow,
                attention,
                true,
            ),
            (
                "unresponsive",
                true,
                "ok",
                "Needs attention",
                red,
                attention,
                true,
            ),
            (
                "failed",
                true,
                "ok",
                "Needs attention",
                red,
                attention,
                true,
            ),
            (
                "stopped",
                true,
                "ok",
                "Needs attention",
                red,
                attention,
                true,
            ),
            (
                "future_state",
                true,
                "ok",
                "Needs attention",
                yellow,
                attention,
                true,
            ),
            ("disabled", false, "failing", "Stopped", grey, down, true),
            ("disabled", true, "failing", "Stopped", grey, down, true),
            ("stopped", false, "failing", "Stopped", grey, down, true),
            ("running", false, "failing", "Stopped", grey, down, true),
            (
                "unresponsive",
                false,
                "failing",
                "Stopped",
                grey,
                down,
                true,
            ),
            ("failed", false, "failing", "Stopped", grey, down, true),
            (
                "future_state",
                false,
                "failing",
                "Stopped",
                grey,
                down,
                true,
            ),
        ] {
            let rows = [row("a", state, enabled, health)];
            let model = build_menu(snapshot(&DAEMON, &rows));
            assert_eq!(
                model.items[0],
                MenuItem::Text(status.into()),
                "{state}/{enabled}/{health}"
            );
            assert_eq!(
                model.icon.base,
                if status == attention {
                    IconBase::Attention
                } else {
                    IconBase::Running
                }
            );
            let word = match (line, color) {
                ("Needs attention", DotColor::Yellow) => "Has a problem",
                ("Needs attention", _) => "Not working",
                (line, _) => line,
            };
            assert_eq!(dot(&model.items, "Modules"), None);
            let modules = submenu(&model.items, "Modules");
            assert_eq!(
                dot(modules, "a"),
                Some(ModuleDot { color, word }),
                "{state}/{enabled}/{health}"
            );
            let module = submenu(modules, "a");
            let expected = if line == "Stopped" {
                vec![(line, false), ("—", false), ("Start", actionable)]
            } else {
                vec![
                    (line, false),
                    ("—", false),
                    ("Restart", actionable),
                    ("Stop…", actionable),
                ]
            };
            assert_eq!(layout(module), expected, "{state}/{enabled}/{health}");
        }
    }

    #[test]
    fn attention_count_is_not_the_enabled_total_and_wins_over_update_dot() {
        let mut rows = (0..22)
            .map(|id| row(&id.to_string(), "running", true, "ok"))
            .collect::<Vec<_>>();
        rows.push(row("bad", "running", true, "failing"));
        rows.push(row("off", "failed", false, "failing"));
        rows.push(row("new", "starting", true, "failing"));
        let model = build_menu(snapshot(&DAEMON, &rows));
        assert_eq!(
            layout(before_tail(&model)),
            [
                ("CortexKit is running · 24 modules · 1 has a problem", false,),
                ("—", false),
                ("Open Alfonso", true),
                ("—", false),
                ("Modules", true),
                ("—", false),
                ("Restart CortexKit", true),
                ("Stop CortexKit…", true),
            ]
        );
        rows[0].health = "degraded".into();
        let model = build_menu(MenuInput {
            update: UpdateState::ModulesAvailable(NonZeroUsize::MIN),
            ..snapshot(&DAEMON, &rows)
        });
        assert_eq!(
            model.icon,
            MenuIcon {
                base: IconBase::Attention,
                update_dot: false
            }
        );
        assert_eq!(
            model.items[0],
            MenuItem::Text("CortexKit is running · 24 modules · 2 have a problem".into())
        );
        assert!(matches!(
            &model.items[9],
            MenuItem::Action {
                command: Command::Update,
                enabled: true,
                ..
            }
        ));
        rows[0].health = "ok".into();
        rows[22].health = "ok".into();
        assert_eq!(
            build_menu(snapshot(&DAEMON, &rows)).items[0],
            MenuItem::Text("CortexKit is running · 24 modules".into())
        );
    }

    #[test]
    fn labels_fall_back_disambiguate_and_sort_without_changing_command_ids() {
        let rows = ModuleRow::list_from_json(&json!({"modules":[
            {"module_id":"z-id","display_name":"Shared","state":"running","enabled":true,"health":"ok"},
            {"module_id":"only-id","display_name":"bravo","state":"running","enabled":true,"health":"ok"},
            {"module_id":"Shared","state":"stopped","enabled":false,"health":"unknown"},
            {"module_id":"a:id","display_name":"Shared","state":"running","enabled":true,"health":"ok"},
            {"module_id":"Charlie","state":"running","enabled":true,"health":"ok"},
        ]})).unwrap();
        assert_eq!(rows[2].display_name, None);
        let model = build_menu(snapshot(&DAEMON, &rows));
        let modules = submenu(&model.items, "Modules");
        assert_eq!(
            layout(modules),
            [
                ("bravo", true),
                ("Charlie", true),
                ("Shared (a:id)", true),
                ("Shared (Shared)", true),
                ("Shared (z-id)", true),
            ]
        );
        let ids = |menu: &[MenuItem]| -> Vec<Cow<'static, str>> {
            menu.iter()
                .filter_map(|item| match item {
                    MenuItem::Action { command, .. } => Some(command.id()),
                    _ => None,
                })
                .collect()
        };
        for id in [
            "bravo",
            "Charlie",
            "Shared (a:id)",
            "Shared (Shared)",
            "Shared (z-id)",
        ] {
            let expected = match id {
                "bravo" => vec!["module:restart:only-id", "module:stop:only-id"],
                "Charlie" => vec!["module:restart:Charlie", "module:stop:Charlie"],
                "Shared (a:id)" => vec!["module:restart:a:id", "module:stop:a:id"],
                "Shared (Shared)" => vec!["module:start:Shared"],
                _ => vec!["module:restart:z-id", "module:stop:z-id"],
            };
            assert_eq!(ids(submenu(modules, id)), expected);
        }
        assert_eq!(
            ids(&model.items),
            [
                "app:open:alfonso-desktop",
                "stack:restart",
                "stack:stop",
                "quit"
            ]
        );
    }

    #[test]
    fn only_observed_live_config_drift_adds_a_note() {
        let rows = ModuleRow::list_from_json(&json!({"modules":[
            {"module_id":"after-stop","state":"stopped","enabled":false,"configured_enabled":true,"health":"failing"},
            {"module_id":"failed","state":"failed","enabled":true,"configured_enabled":false,"health":"ok"},
            {"module_id":"no-config","state":"running","enabled":true,"health":"ok"},
            {"module_id":"agrees","state":"running","enabled":true,"configured_enabled":true,"health":"ok"},
        ]})).unwrap();
        assert_eq!(rows[2].configured_enabled, None);
        let model = build_menu(snapshot(&DAEMON, &rows));
        let modules = submenu(&model.items, "Modules");
        for (id, line) in [
            ("after-stop", "Stopped (until the next restart)"),
            ("failed", "Needs attention (until the next restart)"),
            ("no-config", "Running"),
            ("agrees", "Running"),
        ] {
            assert_eq!(submenu(modules, id)[0], MenuItem::Text(line.into()));
        }
        assert_eq!(
            model.items[0],
            MenuItem::Text("CortexKit is running · 3 modules · 1 has a problem".into())
        );
        let model = build_menu(snapshot(&DAEMON, &[rows[0].clone(), rows[2].clone()]));
        assert_eq!(
            model.items[0],
            MenuItem::Text("CortexKit is running · 1 module".into())
        );
    }

    #[test]
    fn failed_module_list_omits_counts_and_keeps_only_read_only_rows() {
        assert!(ModuleRow::list_from_json(&json!({"modules":[{"module_id":"a"}]})).is_none());
        assert!(ModuleRow::list_from_json(&json!({})).is_none());
        let cached = [
            row("bad", "failed", true, "failing"),
            row("off", "stopped", false, "ok"),
        ];
        for last_success in [None, Some(cached.as_slice())] {
            let model = build_menu(MenuInput {
                modules: ModuleList::Unavailable { last_success },
                ..snapshot(&DAEMON, &[])
            });
            assert_eq!(model.icon.base, IconBase::Running);
            let mut expected = vec![
                ("CortexKit is running", false),
                ("—", false),
                ("Open Alfonso", true),
            ];
            if last_success.is_some() {
                expected.extend([("—", false), ("Modules", true)]);
                let modules = submenu(&model.items, "Modules");
                assert_eq!(
                    layout(modules),
                    [
                        ("Module list could not be read", false),
                        ("bad", true),
                        ("off", true)
                    ]
                );
                // The menu knows what these modules did, not what they do now.
                for id in ["bad", "off"] {
                    assert_eq!(
                        dot(modules, id),
                        Some(ModuleDot {
                            color: DotColor::Grey,
                            word: "Not known",
                        })
                    );
                }
                assert_eq!(
                    layout(submenu(modules, "bad")),
                    [
                        ("Needs attention", false),
                        ("—", false),
                        ("Restart", false),
                        ("Stop…", false),
                    ]
                );
                assert_eq!(
                    layout(submenu(modules, "off")),
                    [("Stopped", false), ("—", false), ("Start", false)]
                );
            }
            expected.extend([
                ("—", false),
                ("Restart CortexKit", true),
                ("Stop CortexKit…", true),
            ]);
            assert_eq!(layout(before_tail(&model)), expected);
        }
    }

    #[test]
    fn pending_stack_verbs_override_the_stack_and_disable_controls_but_leave_the_tail() {
        let rows = [row("a", "running", true, "ok")];
        for (verb, line) in [
            (Verb::Start, "Starting…"),
            (Verb::Restart, "Starting…"),
            (Verb::Stop, "Stopping…"),
        ] {
            let model = build_menu(MenuInput {
                pending: Some(PendingAction::Stack(verb)),
                ..snapshot(&DAEMON, &rows)
            });
            assert_eq!(model.icon.base, IconBase::InTransition);
            assert_eq!(
                layout(before_tail(&model)),
                [
                    (line, false),
                    ("—", false),
                    ("Open Alfonso", false),
                    ("—", false),
                    ("Modules", false),
                    ("—", false),
                    ("Restart CortexKit", false),
                    ("Stop CortexKit…", false),
                ]
            );
            let modules = submenu(&model.items, "Modules");
            assert_eq!(layout(modules), [("a", false)]);
            assert_eq!(
                layout(submenu(modules, "a")),
                [
                    ("Running", false),
                    ("—", false),
                    ("Restart", false),
                    ("Stop…", false)
                ]
            );
        }
    }

    #[test]
    fn pending_stack_actions_leave_out_modules_until_a_list_has_been_read() {
        for (verb, line) in [(Verb::Start, "Starting…"), (Verb::Stop, "Stopping…")] {
            let model = build_menu(MenuInput {
                status: StatusRead::Failed { last_success: None },
                modules: ModuleList::Unavailable { last_success: None },
                pending: Some(PendingAction::Stack(verb)),
                ..snapshot(&DAEMON, &[])
            });
            assert_eq!(model.icon.base, IconBase::InTransition);
            assert_eq!(
                layout(before_tail(&model)),
                [
                    (line, false),
                    ("—", false),
                    ("Open Alfonso", false),
                    ("—", false),
                    ("Restart CortexKit", false),
                    ("Stop CortexKit…", false),
                ]
            );
        }
    }

    #[test]
    fn pending_module_verb_overrides_only_the_target_state_and_disables_controls() {
        let rows = [
            row("alpha", "failed", true, "failing"),
            row("beta", "stopped", false, "ok"),
        ];
        assert_eq!(
            build_menu(snapshot(&DAEMON, &rows)).icon.base,
            IconBase::Attention
        );
        for (verb, line) in [
            (Verb::Start, "Starting…"),
            (Verb::Restart, "Restarting…"),
            (Verb::Stop, "Stopping…"),
        ] {
            let model = build_menu(MenuInput {
                pending: Some(PendingAction::Module { verb, id: "alpha" }),
                ..snapshot(&DAEMON, &rows)
            });
            // The module no longer counts as a problem while it does what the person asked.
            assert_eq!(model.icon.base, IconBase::Running);
            assert_eq!(
                layout(before_tail(&model)),
                [
                    ("CortexKit is running · 1 module", false),
                    ("—", false),
                    ("Open Alfonso", false),
                    ("—", false),
                    ("Modules", true),
                    ("—", false),
                    ("Restart CortexKit", false),
                    ("Stop CortexKit…", false),
                ]
            );
            let modules = submenu(&model.items, "Modules");
            assert_eq!(layout(modules), [("alpha", true), ("beta", true)]);
            assert_eq!(
                dot(modules, "alpha"),
                Some(ModuleDot {
                    color: DotColor::Yellow,
                    word: line,
                })
            );
            assert_eq!(
                dot(modules, "beta"),
                Some(ModuleDot {
                    color: DotColor::Grey,
                    word: "Stopped",
                })
            );
            assert_eq!(
                layout(submenu(modules, "alpha")),
                [
                    (line, false),
                    ("—", false),
                    ("Restart", false),
                    ("Stop…", false)
                ]
            );
            assert_eq!(
                layout(submenu(modules, "beta")),
                [("Stopped", false), ("—", false), ("Start", false)]
            );
        }
    }

    #[test]
    fn update_labels_keep_their_own_enabled_state_even_with_pending_controls() {
        for pending in [
            None,
            Some(PendingAction::Stack(Verb::Stop)),
            Some(PendingAction::Module {
                verb: Verb::Start,
                id: "a",
            }),
            Some(PendingAction::OpenAlfonso),
        ] {
            for (update, label, enabled) in [
                (UpdateState::Checking, "Checking for updates…", false),
                (UpdateState::UpToDate, "Up to date", false),
                (UpdateState::Failed, "Couldn't check for updates", false),
                (
                    UpdateState::CoreAvailable {
                        version: "1.2.3",
                        other_modules: 0,
                    },
                    "Update available: CortexKit 1.2.3…",
                    true,
                ),
                (
                    UpdateState::CoreAvailable {
                        version: "1.2.3",
                        other_modules: 1,
                    },
                    "Update available: CortexKit 1.2.3 and 1 module…",
                    true,
                ),
                (
                    UpdateState::CoreAvailable {
                        version: "1.2.3",
                        other_modules: 2,
                    },
                    "Update available: CortexKit 1.2.3 and 2 modules…",
                    true,
                ),
                (
                    UpdateState::ModulesAvailable(NonZeroUsize::MIN),
                    "Update available: 1 module…",
                    true,
                ),
                (
                    UpdateState::ModulesAvailable(NonZeroUsize::new(2).unwrap()),
                    "Update available: 2 modules…",
                    true,
                ),
            ] {
                let model = build_menu(MenuInput {
                    pending,
                    update,
                    ..snapshot(&DAEMON, &[])
                });
                assert_eq!(model.icon.update_dot, enabled);
                let tail = &model.items[model.items.len() - 5..];
                assert_eq!(
                    layout(tail),
                    [
                        ("—", false),
                        (label, enabled),
                        ("—", false),
                        ("Open at login", true),
                        ("Quit menu", true)
                    ]
                );
                if enabled {
                    assert!(
                        matches!(&tail[1], MenuItem::Action { command, .. } if command.id() == "update")
                    );
                } else {
                    assert_eq!(tail[1], MenuItem::Text(label.into()));
                }
            }
        }
    }

    #[test]
    fn update_check_counts_components_and_selects_the_core_version() {
        let update = |component, target, to| {
            json!({
                "component": component, "target": target, "module_id": null,
                "from": "1.0.0", "to": to, "reason": null,
            })
        };
        let ck = update("core", "ck", "2.0.0");
        let bus = update("core", "ck-bus", "2.9.0");
        let menu = json!({
            "component": "core", "target": "ck-menu", "module_id": null,
            "from": null, "to": "2.10.0", "reason": "first placement",
        });
        let app = update("alfonso-desktop", "alfonso-desktop", "4.0.0");
        let repair = json!({
            "component": "example-tools", "target": "example-tools", "module_id": "example-tools",
            "from": "1.0.0", "to": "1.0.0", "reason": "installed digest differs",
        });
        let asset = update("example-tools", "example-tools-assets", "2.0.0");
        for (updates, expected, available) in [
            (vec![], "Up to date", false),
            (
                vec![menu.clone()],
                "Update available: CortexKit 2.10.0…",
                true,
            ),
            (
                vec![menu.clone(), bus.clone()],
                "Update available: CortexKit 2.10.0…",
                true,
            ),
            (
                vec![menu.clone(), app.clone()],
                "Update available: CortexKit 2.10.0 and 1 module…",
                true,
            ),
            (
                vec![bus, app.clone(), ck, repair.clone(), asset.clone(), menu],
                "Update available: CortexKit 2.0.0 and 2 modules…",
                true,
            ),
            (vec![app.clone()], "Update available: 1 module…", true),
            (vec![repair.clone()], "Update available: 1 module…", true),
            (
                vec![repair.clone(), asset.clone()],
                "Update available: 1 module…",
                true,
            ),
            (
                vec![app, repair, asset],
                "Update available: 2 modules…",
                true,
            ),
        ] {
            let report = json!({"schema":"ck.upgrade/v1", "updates":updates});
            let model = build_menu(MenuInput {
                update: UpdateState::from_check(Some(0), Some(&report)).unwrap(),
                ..snapshot(&DAEMON, &[])
            });
            assert_eq!(model.icon.update_dot, available, "{report}");
            assert_eq!(
                layout(&model.items[model.items.len() - 4..])[0],
                (expected, available),
                "{report}"
            );
        }
    }

    #[test]
    fn unsuccessful_or_unreadable_update_check_has_no_successful_result() {
        let empty = json!({"schema":"ck.upgrade/v1", "updates":[]});
        for exit in [None, Some(1)] {
            assert!(UpdateState::from_check(exit, Some(&empty)).is_none());
        }
        for invalid in [
            json!({"schema":"ck.upgrade/v1", "backup":false, "backup_bytes":0}),
            json!({"updates":null}),
            json!({"updates":[{"component":"core", "target":"ck"}]}),
            json!({"updates":[{"component":"core", "target":"ck-menu", "to":"garbage"}]}),
        ] {
            assert!(
                UpdateState::from_check(Some(0), Some(&invalid)).is_none(),
                "{invalid}"
            );
        }
        let malformed = serde_json::from_str::<Value>(r#"{"updates":["#).ok();
        assert!(UpdateState::from_check(Some(0), malformed.as_ref()).is_none());
    }

    #[test]
    fn only_the_login_check_mark_differs_when_the_login_entry_changes() {
        let mut off = build_menu(snapshot(&DAEMON, &[]));
        let on = build_menu(MenuInput {
            login_entry_present: true,
            ..snapshot(&DAEMON, &[])
        });
        let i = off.items.len() - 2;
        assert!(
            matches!(&off.items[i], MenuItem::Check { command, enabled: true, checked: false, .. } if command.id() == "open-at-login")
        );
        assert!(
            matches!(&on.items[i], MenuItem::Check { command, enabled: true, checked: true, .. } if command.id() == "open-at-login")
        );
        if let MenuItem::Check { checked, .. } = &mut off.items[i] {
            *checked = true;
        }
        assert_eq!(off, on);
    }
}
