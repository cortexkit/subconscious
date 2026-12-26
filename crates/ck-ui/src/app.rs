//! The app: state, keys and mouse, rendering, and the terminal run loop.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;
use tokio::sync::watch;

use crate::draw::{tab_spans, Canvas};
use crate::model::{
    ActionKind, Daemon, LogView, Module, ModuleCommand, PaletteAction, PaletteCommand, Panel,
    ServiceStatus, Snapshot, Status,
};
use crate::pairing::flow::{Flow, Reading};
use crate::screens::activity::ActivityState;
use crate::screens::agents::AgentsState;
use crate::screens::devices::DevicesState;
use crate::screens::logs::{self, LevelFilter, LogState};
use crate::screens::settings::SettingsState;
use crate::screens::usage::{Focus, UsageState};
use crate::screens::{self, overlays, View, MIN_H, MIN_W};
use crate::theme::{detect_theme, Theme};
use crate::time::Timestamp;

pub use crate::model::Tab;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overlay {
    Palette,
    Help,
    Pairing,
}

/// A one-line text field that has the keyboard, such as a list filter, a
/// settings value or a word the person types. While one is open, printable
/// keys go to it ahead of every app-wide key, so typing "q" or "1" into it
/// neither quits nor switches tabs. The screen that opened it reads `text`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextField {
    pub text: String,
}

/// What the app asks of whoever feeds it data. The app never waits for an
/// answer: the effects show up in later snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// The `ck module restart`, `stop` and `start` requests.
    Act {
        kind: ActionKind,
        module: String,
    },
    /// The module whose log the app shows (the Modules pane or the log
    /// view), or `None` when no log is on screen.
    WatchLog(Option<String>),
    /// Start the installed daemon service.
    StartDaemon,
    /// What is on screen now, which decides the sources that run: a module
    /// source runs only while a screen that shows its data is on screen.
    Show(crate::live::schedule::Showing),
    /// Where the Activity list's view is: the row it is on (its selection,
    /// `None` at the top), and whether it reached the oldest loaded row and
    /// wants the next older page. The live layer keeps the rows nearest
    /// that row loaded and reads the newest entries again when the view
    /// returns to the top.
    ActivityView {
        anchor: Option<crate::model::ActivityKey>,
        older: bool,
    },
    /// A call the Add a phone exchange asks for.
    Pairing(crate::pairing::flow::Command),
    Computer(crate::computer::Command),
    /// Ask the daemon what saving `candidate`, the staged `subc.jsonc`
    /// text, would do (`supervisor.rescan_checked` with `preview: true`).
    /// The reply comes back under `ticket` in a later snapshot.
    RescanPreview {
        ticket: crate::live::settings::PreviewTicket,
        candidate: String,
    },
    RescanApply {
        revision: u64,
        expect: subc_control::RescanExpect,
        restarts: Vec<String>,
    },
    /// Run the upgrade Settings → Updates planned, after the person
    /// confirmed it.
    Upgrade,
    /// The person's answer to the rollback question the running upgrade is
    /// waiting on.
    Rollback(crate::upgrade::RollbackChoice),
}

/// A question waiting for an answer before an action is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    pub kind: ActionKind,
    pub module: String,
    /// What the action will do, in a sentence or two.
    pub consequence: String,
}

/// The action a frame highlighted in the palette. Drawing only borrows the
/// app, so the action sits behind a lock.
#[derive(Debug, Default)]
struct Shown(Mutex<Option<PaletteAction>>);

impl Shown {
    fn set(&self, action: Option<PaletteAction>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = action;
    }

    fn take(&self) -> Option<PaletteAction> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// A copy of the app hasn't drawn anything yet.
impl Clone for Shown {
    fn clone(&self) -> Shown {
        Shown::default()
    }
}

/// Everything the app remembers between frames. The data itself lives in the
/// [`Snapshot`] it is handed.
#[derive(Clone, Debug)]
pub struct App {
    pub theme: Theme,
    pub tab: Tab,
    pub overlay: Option<Overlay>,
    /// Selected row of Home's attention list.
    pub home_sel: usize,
    /// Selected module in Modules.
    pub mod_sel: usize,
    pub palette_query: String,
    pub palette_sel: usize,
    /// The action the palette highlights on screen, which is the only one `⏎`
    /// runs: a new snapshot can put another command in the highlighted row
    /// before the next frame shows it. `None` once a key changed what the
    /// palette lists or highlights, until that is drawn.
    palette_shown: Shown,
    /// Seconds since the app started.
    pub tick: u64,
    pub quit: bool,
    setup_requested: bool,
    setup_join_requested: bool,
    /// The window's columns and rows as of the last event. Moving through
    /// Home's attention list depends on how many rows the layout gives it.
    pub size: (u16, u16),
    /// Where `esc` returns to after `⏎` opened something.
    back: Option<Tab>,
    /// The log view's settings while it is open over Modules.
    pub log: Option<LogState>,
    /// A confirmation waiting for an answer.
    pub confirm: Option<Confirm>,
    /// Stops confirmed here but not yet reported complete by the live layer.
    pending_stops: HashMap<String, u64>,
    /// The all-metrics list's scroll position while it is open over
    /// Modules.
    pub metrics: Option<usize>,
    /// Whether the daemon-down screen shows the daemon's log.
    pub down_log: bool,
    /// The text field that has the keyboard, if any.
    pub field: Option<TextField>,
    /// The Activity screen's selection, kind chip and filter.
    pub activity: ActivityState,
    /// The Usage screen's selected provider, account and windows.
    pub usage: UsageState,
    /// The Fonsos screen's selection and filter.
    pub agents: AgentsState,
    /// The Devices screen's selected row.
    pub devices: DevicesState,
    pub settings: SettingsState,
    /// The Add a phone exchange: what its overlay shows, and every pairing
    /// window ck still watches.
    pub pairing: Flow,
    pub computer: crate::computer::Flow,
    computer_seen: u64,
    /// The last pairing result applied from a snapshot (see
    /// [`Snapshot::pairing`]).
    pairing_seen: u64,
    /// The last Save preview reply applied from a snapshot (see
    /// [`Snapshot::previews`]).
    previews_seen: u64,
    applies_seen: u64,
    /// Whether account identifiers are hidden, on Usage and in Home's usage
    /// panel alike: each account's email, id and organization, wherever the
    /// app shows them, read as that account's pseudonym. `x` on Usage
    /// toggles it; it lasts as long as the app runs.
    pub redact: bool,
    /// Requests made since the run loop last collected them.
    pub requests: Vec<Request>,
    /// The upgrade confirmation is open over Settings → Updates.
    pub upgrade_confirm: bool,
    /// Why the last key was refused while an upgrade runs, shown on the
    /// bottom line until the run ends.
    pub refused: Option<&'static str>,
}

impl App {
    pub fn new(theme: Theme) -> App {
        App {
            theme,
            tab: Tab::Home,
            overlay: None,
            home_sel: 0,
            mod_sel: 0,
            palette_query: String::new(),
            palette_sel: 0,
            palette_shown: Shown::default(),
            tick: 0,
            quit: false,
            setup_requested: false,
            setup_join_requested: false,
            size: (120, 36),
            back: None,
            log: None,
            confirm: None,
            pending_stops: HashMap::new(),
            metrics: None,
            down_log: false,
            field: None,
            activity: ActivityState::default(),
            usage: UsageState::default(),
            agents: AgentsState::default(),
            devices: DevicesState::default(),
            settings: SettingsState::default(),
            pairing: Flow::default(),
            computer: crate::computer::Flow::default(),
            computer_seen: 0,
            pairing_seen: 0,
            previews_seen: 0,
            applies_seen: 0,
            redact: false,
            requests: Vec::new(),
            upgrade_confirm: false,
            refused: None,
        }
    }

    /// The module whose log is on screen, if any: the selected module while
    /// Modules is showing.
    pub fn log_focus(&self, snap: &Snapshot) -> Option<String> {
        if matches!(snap.daemon.data, Daemon::Down(_)) || self.tab != Tab::Modules {
            return None;
        }
        self.selected(snap).map(|m| m.id.clone())
    }

    /// What is on screen, for the sources it needs.
    pub fn showing(&self, snap: &Snapshot) -> crate::live::schedule::Showing {
        let mut showing = crate::live::schedule::Showing::tab(self.shown_tab(snap));
        showing.add_phone = self.overlay == Some(Overlay::Pairing);
        showing.pairing_window = showing.add_phone && self.pairing.window.is_some();
        showing.updates = self.tab == Tab::Settings && self.settings.section == 2;
        showing
    }

    /// The module whose palette commands list first: the selected one while
    /// Modules is showing.
    fn preferred_module<'a>(&self, snap: &'a Snapshot) -> Option<&'a str> {
        (self.tab == Tab::Modules)
            .then(|| self.selected(snap).map(|m| m.id.as_str()))
            .flatten()
    }

    /// The tab on screen: the chosen one while it shows, else Home. A tab
    /// stops showing when the module behind it leaves the roster.
    fn shown_tab(&self, snap: &Snapshot) -> Tab {
        if snap.visible_tabs().contains(self.tab) {
            self.tab
        } else {
            Tab::Home
        }
    }

    /// Returns to Home when the chosen tab no longer shows, because the
    /// module behind it left the roster. Returns true when it moved.
    pub fn follow_roster(&mut self, snap: &Snapshot) -> bool {
        if self.shown_tab(snap) == self.tab {
            return false;
        }
        self.tab = Tab::Home;
        self.back = None;
        self.log = None;
        self.metrics = None;
        self.field = None;
        if self.overlay == Some(Overlay::Pairing) {
            self.close_pairing();
        }
        self.computer.close();
        self.pump_computer();
        true
    }

    /// The palette's commands for the tabs that show.
    fn palette_commands(&self, snap: &Snapshot) -> Vec<PaletteCommand> {
        let mut commands = overlays::shown_commands(&snap.commands, snap.visible_tabs());
        commands.retain(|cmd| {
            let PaletteAction::Module {
                id,
                command: ModuleCommand::Act(_),
            } = &cmd.action
            else {
                return true;
            };
            !self.stop_pending(snap, id)
                && !snap.modules.data.iter().any(|m| {
                    m.id == *id
                        && m.action
                            .as_ref()
                            .is_some_and(|a| a.kind == ActionKind::Stop)
                })
        });
        commands
    }

    fn selected<'a>(&self, snap: &'a Snapshot) -> Option<&'a Module> {
        let mods = &snap.modules.data;
        mods.get(
            self.mod_sel
                .min(screens::modules::row_count(snap).saturating_sub(1)),
        )
    }

    fn stop_sequence(snap: &Snapshot, module: &str) -> u64 {
        snap.stop_completions
            .get(module)
            .map_or(0, |completion| completion.sequence)
    }

    fn stop_pending(&self, snap: &Snapshot, module: &str) -> bool {
        self.pending_stops.get(module) == Some(&Self::stop_sequence(snap, module))
    }

    /// The log view's data for the selected module, or an empty panel while
    /// its first reading is on the way.
    fn log_panel<'a>(&self, snap: &'a Snapshot) -> Cow<'a, Panel<LogView>> {
        let id = self
            .selected(snap)
            .map(|m| m.id.clone())
            .unwrap_or_default();
        match &snap.log_view {
            Some(p) if p.data.module == id => Cow::Borrowed(p),
            _ => Cow::Owned(Panel::waiting(
                LogView {
                    module: id,
                    lines: Vec::new(),
                    source: String::new(),
                },
                None,
            )),
        }
    }

    /// Draws the whole frame into `buf`.
    pub fn render(&self, buf: &mut Buffer, snap: &Snapshot, now: Timestamp) {
        // Something else may take the palette's place in this frame.
        self.palette_shown.take();
        let mut c = Canvas::new(buf, self.theme);
        if c.w < MIN_W || c.h < MIN_H {
            screens::too_small(&mut c);
            return;
        }
        let v = View {
            snap,
            now,
            tick: self.tick,
            home_sel: self.home_sel,
            mod_sel: self.mod_sel,
            redact: self.redact,
        };
        if let Daemon::Down(d) = &snap.daemon.data {
            // An upgrade restarts the daemon on purpose; its wizard stays on
            // screen until the daemon is back rather than giving way to the
            // daemon-down screen.
            if !upgrade_holds_screen(snap, now) {
                if self.down_log && d.service != ServiceStatus::NotInstalled {
                    let panel = Panel::new(
                        snap.daemon.received_at,
                        LogView {
                            module: "Service".into(),
                            lines: d.log_tail.clone(),
                            source: "the CortexKit service log".into(),
                        },
                    );
                    screens::logs::draw(&mut c, &v, &panel, &LogState::default());
                } else {
                    screens::down::draw(&mut c, &v, d);
                }
                self.draw_quit_question(&mut c);
                return;
            }
        }
        match (
            self.shown_tab(snap),
            &self.log,
            self.metrics,
            self.selected(snap),
        ) {
            (Tab::Home, ..) => screens::home::draw(&mut c, &v),
            (Tab::Modules, Some(state), ..) => {
                screens::logs::draw(&mut c, &v, &self.log_panel(snap), state)
            }
            (Tab::Modules, None, Some(scroll), Some(m)) => {
                screens::metrics::draw(&mut c, &v, m, scroll)
            }
            (Tab::Modules, ..) => screens::modules::draw_with_pending_stops(&mut c, &v, &|m| {
                self.stop_pending(snap, &m.id)
            }),
            (Tab::Activity, ..) => {
                screens::activity::draw(&mut c, &v, &self.activity, self.field.is_some())
            }
            (Tab::Usage, ..) => screens::usage::draw(&mut c, &v, &self.usage),
            (Tab::Agents, ..) => {
                screens::agents::draw(&mut c, &v, &self.agents, self.field.is_some())
            }
            (Tab::Devices, ..) if self.computer.detail.is_some() => {
                screens::computer::details(&mut c, &v, &self.computer)
            }
            (Tab::Devices, ..) => screens::devices::draw(&mut c, &v, &self.devices),
            (Tab::Settings, ..) => screens::settings::draw(&mut c, &v, &self.settings),
        }
        if self.computer.picker || self.computer.session.is_some() {
            screens::computer::picker(&mut c, &v, &self.computer);
        }
        if self.tab == Tab::Devices {
            if let Some(notice) = &self.computer.notice {
                c.right(
                    c.w - 2,
                    c.h - 3,
                    &format!(" {notice} "),
                    crate::theme::St::O.on(crate::theme::Bg::Key),
                );
            }
        }
        self.draw_quit_question(&mut c);
        screens::result_toast(&mut c, &v);
        if snap.upgrade.running() {
            if let Some(reason) = self.refused {
                c.fill(0, c.h - 1, c.w, 1, ' ', crate::theme::St::NONE);
                c.put(2, c.h - 1, reason, crate::theme::St::W);
            }
        }
        if let Some(question) = snap.upgrade.question() {
            screens::upgrade::rollback_question(&mut c, question);
            return;
        }
        if let Some(q) = &self.confirm {
            let title = match q.kind {
                ActionKind::Restart => format!("Restart {}?", q.module),
                ActionKind::Stop => format!("Stop {}?", q.module),
                ActionKind::Start => format!("Start {}?", q.module),
            };
            let yes = match q.kind {
                ActionKind::Restart => "Restart",
                ActionKind::Stop => "Stop",
                ActionKind::Start => "Start",
            };
            overlays::confirm(&mut c, &title, std::slice::from_ref(&q.consequence), yes);
            return;
        }
        if self.upgrade_confirm {
            if let Some(plan) = snap.upgrade.plan() {
                overlays::confirm(
                    &mut c,
                    "Upgrade CortexKit?",
                    &screens::upgrade::confirmation(plan),
                    "Upgrade",
                );
            }
            return;
        }
        match self.overlay {
            Some(Overlay::Palette) => {
                let shown = overlays::palette(
                    &mut c,
                    &self.palette_commands(snap),
                    &self.palette_query,
                    self.palette_sel,
                    self.preferred_module(snap),
                );
                self.palette_shown.set(shown);
            }
            Some(Overlay::Help) => overlays::help(&mut c, snap.serves, snap.visible_tabs()),
            Some(Overlay::Pairing) => screens::pairing::draw(&mut c, &self.pairing, now),
            None => {}
        }
    }

    /// Handles one terminal event for a window of `size` (columns, rows).
    /// Returns true when the frame needs redrawing.
    pub fn handle_event(&mut self, event: &Event, snap: &Snapshot, size: (u16, u16)) -> bool {
        self.size = size;
        match event {
            Event::Key(key) => self.handle_key(*key, snap),
            Event::Mouse(mouse) => self.handle_mouse(*mouse, snap, size),
            Event::Resize(..) => true,
            _ => false,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, snap: &Snapshot) -> bool {
        // Some terminals also report key releases; act once per press.
        if key.kind == KeyEventKind::Release {
            return false;
        }
        self.follow_roster(snap);
        self.settings.observe(&snap.settings);
        if snap.upgrade.running() {
            return self.upgrade_running_key(key, snap);
        }
        self.refused = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.request_quit();
            return true;
        }
        if self.settings.quit_asked && key.code == KeyCode::Esc {
            self.settings.quit_asked = false;
            return true;
        }
        if self.upgrade_confirm {
            return self.upgrade_confirm_key(key);
        }
        if matches!(snap.daemon.data, Daemon::Down(_))
            && upgrade_holds_screen(snap, snap.daemon.received_at)
        {
            // The daemon-down screen isn't showing, so none of its keys act:
            // in particular ⏎ must not start a daemon the upgrade is
            // restarting.
            return false;
        }
        if let Daemon::Down(d) = &snap.daemon.data {
            match key.code {
                KeyCode::Char('q') => self.request_quit(),
                KeyCode::Enter if d.service == ServiceStatus::NotInstalled => {
                    self.setup_requested = true;
                }
                _ if d.service == ServiceStatus::NotInstalled => return false,
                KeyCode::Char('t') => self.theme = self.theme.toggled(),
                KeyCode::Enter if !self.down_log && d.service.needs_setup() => {
                    self.setup_requested = true;
                }
                KeyCode::Enter if !self.down_log => self.requests.push(Request::StartDaemon),
                KeyCode::Char('l') => self.down_log = !self.down_log,
                KeyCode::Esc if self.down_log => self.down_log = false,
                _ => return false,
            }
            return true;
        }
        if self.confirm.is_some() {
            return self.confirm_key(key, snap);
        }
        if self.overlay == Some(Overlay::Pairing) {
            return self.pairing_key(key, snap);
        }
        if self.overlay.is_none() && self.tab == Tab::Devices {
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                && (self.computer.picker
                    || self.computer.session.is_some()
                    || self.computer.detail.is_some())
            {
                return false;
            }
            if self.computer.picker
                && key.code == KeyCode::Enter
                && self
                    .computer
                    .rendezvous
                    .is_some_and(|state| state.offers_setup())
            {
                self.setup_join_requested = true;
                return true;
            }
            if self.computer.key(key.code, &snap.devices.data) {
                self.pump_computer();
                return true;
            }
            match key.code {
                KeyCode::Char('c')
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
                {
                    self.computer.open();
                    self.pump_computer();
                    return true;
                }
                KeyCode::Enter | KeyCode::Char('x')
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
                {
                    if let Some(d) = self.devices.sel.and_then(|i| snap.devices.data.list.get(i)) {
                        if d.kind == "computer" && d.fingerprint.is_some() {
                            self.computer.detail = d.fingerprint.clone();
                            self.computer.remember(&snap.devices.data);
                            self.computer.notice = None;
                            if key.code == KeyCode::Char('x') {
                                self.computer.forget = true;
                            }
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
        if self.overlay.is_none() && self.tab == Tab::Settings {
            if self.settings.section == 2 && !self.settings.save.open {
                if let Some(handled) = self.updates_key(key, snap) {
                    return handled;
                }
            }
            let handled = if self.settings.save.open {
                Some(self.settings.save_key(key, self.size, snap.serves.save))
            } else {
                self.settings
                    .key(key, self.size.1.saturating_sub(12) as usize)
            };
            self.pump_settings();
            if let Some(handled) = handled {
                return handled;
            }
        }
        if let Some(handled) = self.field_key(key) {
            // Activity's and Agents' lists follow their filter as it is
            // typed; esc closes the field and clears the filter with it.
            let typed = self
                .field
                .as_ref()
                .map(|f| f.text.clone())
                .unwrap_or_default();
            if self.tab == Tab::Activity {
                self.activity.filter = typed;
            } else if self.tab == Tab::Agents && self.agents.filter != typed {
                self.agents.filter = typed;
                self.agents.sel = None;
            }
            return handled;
        }
        if self.overlay == Some(Overlay::Palette) {
            return self.palette_key(key, snap);
        }
        if self.overlay.is_none() && self.tab == Tab::Modules && self.metrics.is_some() {
            if let Some(handled) = self.metrics_key(key, snap) {
                return handled;
            }
        }
        if self.overlay.is_none() && self.tab == Tab::Modules && self.log.is_some() {
            if let Some(handled) = self.log_key(key, snap) {
                return handled;
            }
        }
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return false;
        }
        if self.overlay.is_none() && self.tab == Tab::Activity {
            if let Some(handled) = self.activity_key(key, snap) {
                return handled;
            }
        }
        if self.overlay.is_none() && self.tab == Tab::Usage {
            if let Some(handled) = self.usage_key(key, snap) {
                return handled;
            }
        }
        if self.overlay.is_none() && self.tab == Tab::Agents {
            if let Some(handled) = self.agents_key(key, snap) {
                return handled;
            }
        }
        if self.overlay.is_none() && self.tab == Tab::Devices && key.code == KeyCode::Char('a') {
            self.overlay = Some(Overlay::Pairing);
            self.pairing.observe(Reading::of(&snap.devices));
            self.pairing.open();
            self.pump_pairing();
            return true;
        }
        match key.code {
            KeyCode::Char('k') if ctrl => self.open_palette(),
            KeyCode::Char(':') => self.open_palette(),
            KeyCode::Char('?') => {
                self.overlay = match self.overlay {
                    Some(Overlay::Help) => None,
                    _ => Some(Overlay::Help),
                };
            }
            KeyCode::Char('q') => self.request_quit(),
            KeyCode::Char('t') => self.theme = self.theme.toggled(),
            // Each tab keeps its number while others are hidden, so a hidden
            // tab's key does nothing rather than reaching another tab.
            KeyCode::Char(ch) if Tab::from_key(ch).is_some() => {
                match Tab::from_key(ch).filter(|t| snap.visible_tabs().contains(*t)) {
                    Some(tab) => self.switch(tab),
                    None => return false,
                }
            }
            KeyCode::Esc => {
                if self.overlay.is_some() {
                    self.overlay = None;
                } else if let Some(tab) = self.back.take() {
                    self.tab = tab;
                    // Away from Activity the live layer reads from the top;
                    // back on it, the list's view is where it was left.
                    if tab == Tab::Activity {
                        self.activity_view(false);
                    }
                } else {
                    return false;
                }
            }
            _ if self.overlay.is_some() => return false,
            KeyCode::Up | KeyCode::Char('k') => return self.move_by(-1, snap),
            // Top and bottom of the list.
            KeyCode::Char('g') => return self.move_by(-1_000_000, snap),
            KeyCode::Char('G') => return self.move_by(1_000_000, snap),
            KeyCode::Down | KeyCode::Char('j') => return self.move_by(1, snap),
            KeyCode::Char('r') if self.tab == Tab::Modules => return self.restart(snap),
            KeyCode::Char('s') if self.tab == Tab::Modules => return self.stop_or_start(snap),
            KeyCode::Char('m') if self.tab == Tab::Modules && snap.serves.all_metrics => {
                if self.selected(snap).is_none() {
                    return false;
                }
                self.metrics = Some(0);
            }
            KeyCode::Char('l') if self.tab == Tab::Modules => {
                if self.selected(snap).is_none() {
                    return false;
                }
                self.log = Some(LogState::default());
            }
            KeyCode::Char('e') if self.tab == Tab::Modules && snap.serves.settings => {
                self.settings.section = 0;
                self.settings.focus = 1;
                self.settings.selected = self.selected(snap).map(|m| m.id.clone());
                self.settings.filter.clear();
                self.settings.row = 0;
                self.switch(Tab::Settings);
            }
            KeyCode::Enter if self.tab == Tab::Home => {
                let att = snap.attention();
                let Some(m) = att.get(self.home_sel) else {
                    return false;
                };
                if let Some(i) = snap.modules.data.iter().position(|x| x.id == m.id) {
                    self.mod_sel = i;
                }
                self.tab = Tab::Modules;
                self.back = Some(Tab::Home);
            }
            _ => return false,
        }
        true
    }

    fn request_quit(&mut self) {
        if self.settings.changes() > 0 && !self.settings.quit_asked {
            self.settings.quit_asked = true;
        } else {
            self.computer.close();
            self.pump_computer();
            self.quit = true;
        }
    }

    fn draw_quit_question(&self, c: &mut Canvas) {
        if self.settings.quit_asked {
            c.fill(0, c.h - 1, c.w, 1, ' ', crate::theme::St::NONE);
            let line = format!(
                "{} unsaved changes · q again quits · esc stays",
                self.settings.changes()
            );
            c.put(2, c.h - 1, &line, crate::theme::St::W);
        }
    }

    /// `r` on Modules: always asks first, naming what the restart
    /// interrupts (see [`interruption`]). A restart cuts off whatever the
    /// module is doing once its drain limit runs out, so even a healthy
    /// module's restart can lose work once confirmed.
    fn restart(&mut self, snap: &Snapshot) -> bool {
        let Some(m) = self.selected(snap) else {
            return false;
        };
        if m.action.is_some() || self.stop_pending(snap, &m.id) {
            return false;
        }
        let id = &m.id;
        let state = match m.status {
            Status::Ok => String::new(),
            Status::Stopped => format!("{id} is stopped; a restart starts it. "),
            Status::Degraded => format!("{id} is degraded; a restart stops it mid-recovery. "),
            Status::Failed => format!(
                "{id} has failed; a restart resets its crash budget, and if the cause is still there it fails again. "
            ),
            Status::Starting => {
                format!("{id} is still starting; a restart throws that start away. ")
            }
            Status::Unknown => format!("Nothing has confirmed {id}'s health yet. "),
        };
        let consequence = format!("{state}{}", interruption(m, ActionKind::Restart));
        self.confirm = Some(Confirm {
            kind: ActionKind::Restart,
            module: id.clone(),
            consequence,
        });
        true
    }

    /// `s` on Modules: a stopped module starts and any other stops.
    fn stop_or_start(&mut self, snap: &Snapshot) -> bool {
        match self.selected(snap) {
            Some(m) if m.status == Status::Stopped => self.start(snap),
            _ => self.stop(snap),
        }
    }

    /// Starts the selected module at once, if it is stopped.
    fn start(&mut self, snap: &Snapshot) -> bool {
        let Some(m) = self.selected(snap) else {
            return false;
        };
        if m.action.is_some() || self.stop_pending(snap, &m.id) || m.status != Status::Stopped {
            return false;
        }
        let module = m.id.clone();
        self.requests.push(Request::Act {
            kind: ActionKind::Start,
            module,
        });
        true
    }

    /// Asks whether to stop the selected module, naming what stopping
    /// interrupts, unless it is stopped already.
    fn stop(&mut self, snap: &Snapshot) -> bool {
        let Some(m) = self.selected(snap) else {
            return false;
        };
        if m.action.is_some() || self.stop_pending(snap, &m.id) || m.status == Status::Stopped {
            return false;
        }
        let id = m.id.clone();
        self.confirm = Some(Confirm {
            kind: ActionKind::Stop,
            module: id.clone(),
            consequence: format!(
                "{} {id} stays stopped until you start it again.",
                interruption(m, ActionKind::Stop)
            ),
        });
        true
    }

    /// Keys while the Add a phone overlay shows. It takes every key but
    /// ctrl-c, so a word typed with "q" or "1" in it neither quits nor
    /// switches tabs.
    fn pairing_key(&mut self, key: KeyEvent, snap: &Snapshot) -> bool {
        self.pairing.observe(Reading::of(&snap.devices));
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        let handled = match key.code {
            KeyCode::Esc => {
                self.close_pairing();
                true
            }
            KeyCode::Enter => self.pairing.enter(),
            KeyCode::Tab => self.pairing.tab(),
            KeyCode::BackTab | KeyCode::Left | KeyCode::Up => self.pairing.move_word(-1),
            KeyCode::Right | KeyCode::Down => self.pairing.move_word(1),
            KeyCode::Backspace => self.pairing.backspace(),
            KeyCode::Char(ch) if plain => self.pairing.type_char(ch),
            _ => false,
        };
        // `⏎ Done` after a pairing closes the exchange's screen.
        if !self.pairing.visible() && self.pairing.window.is_none() {
            self.overlay = None;
        }
        self.pump_pairing();
        handled
    }

    /// `esc` on the overlay: it closes, claiming no cancellation.
    fn close_pairing(&mut self) {
        self.overlay = None;
        self.field = None;
        self.pairing.close();
        self.pump_pairing();
    }

    /// Writes requested saves, then hands previews and applies to the data source.
    fn pump_settings(&mut self) {
        for (ticket, candidate) in self.settings.save.outbox.drain(..) {
            self.requests
                .push(Request::RescanPreview { ticket, candidate });
        }
        if let Some(order) = self.settings.save.order.take() {
            if self.settings.write_order(&order)
                && order.mode == crate::screens::save::SaveMode::Apply
            {
                self.settings.save.applying = true;
                self.settings.save.notice = Some("Saved; applying…".into());
                self.requests.push(Request::RescanApply {
                    revision: order.revision,
                    expect: order.expect,
                    restarts: order.restarts,
                });
            }
        }
    }

    /// Hands the exchange's queued calls to whoever feeds the app.
    fn pump_computer(&mut self) {
        for command in self.computer.outbox.drain(..) {
            self.requests.push(Request::Computer(command));
        }
    }

    /// Whether a request is out, or about to go out, that asks whether it's you.
    fn waits_for_the_person(&self) -> bool {
        self.pairing.stage == crate::pairing::flow::Stage::Confirming
            || self.computer.share_pending.is_some()
            || self
                .computer
                .session
                .as_ref()
                .is_some_and(|session| session.confirming)
    }

    fn pump_pairing(&mut self) {
        for command in self.pairing.outbox.drain(..) {
            self.requests.push(Request::Pairing(command));
        }
    }

    /// Takes in a snapshot and the time: the access groups it lists, the
    /// pairing results not yet applied, and the exchange's timeouts.
    /// Returns whether the frame needs redrawing.
    pub fn on_snapshot(&mut self, snap: &Snapshot, now: Timestamp) -> bool {
        self.pending_stops
            .retain(|module, sequence| *sequence == Self::stop_sequence(snap, module));
        let mut settings_changed = self.settings.observe(&snap.settings);
        // A reconnect first, so a reply from before it is not taken for the
        // one the fresh request waits for.
        settings_changed |= self.settings.connected(snap.daemon_connection);
        for (seq, reply) in &snap.previews {
            if *seq > self.previews_seen {
                self.previews_seen = *seq;
                settings_changed |= self.settings.absorb(reply);
            }
        }
        for (seq, reply) in &snap.applies {
            if *seq > self.applies_seen {
                self.applies_seen = *seq;
                if self.settings.applied(reply) {
                    self.tab = Tab::Modules;
                    if let Some(first) = reply.restarts.first() {
                        if let Some(index) = snap.modules.data.iter().position(|m| &m.id == first) {
                            self.mod_sel = index;
                        }
                    }
                }
                settings_changed = true;
            }
        }
        self.pump_settings();
        self.computer.remember(&snap.devices.data);
        self.computer.tick(now.unix_millis());
        for (seq, event) in &snap.computer {
            if *seq > self.computer_seen {
                self.computer_seen = *seq;
                self.computer.absorb(event.clone(), &snap.devices.data);
                settings_changed = true;
            }
        }
        self.pump_computer();
        let before = self.pairing.stage.clone();
        let mut applied = false;
        self.pairing.tick(now);
        self.pairing.observe(Reading::of(&snap.devices));
        for (seq, event) in &snap.pairing {
            if *seq > self.pairing_seen {
                self.pairing_seen = *seq;
                self.pairing.absorb(event.clone());
                applied = true;
            }
        }
        self.pump_pairing();
        settings_changed || applied || before != self.pairing.stage
    }

    /// Keys for the open text field, ahead of every app-wide key. Printable
    /// keys type and backspace deletes; esc closes the field. ⏎, tab,
    /// shift-tab and the arrows are left to the screen that opened the field
    /// (`None`), and every other key is swallowed so it can't act behind
    /// the field. Ctrl-c is handled before this and still quits.
    fn field_key(&mut self, key: KeyEvent) -> Option<bool> {
        let field = self.field.as_mut()?;
        match key.code {
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                field.text.push(ch)
            }
            KeyCode::Backspace => {
                field.text.pop();
            }
            KeyCode::Esc => self.field = None,
            KeyCode::Enter
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right => return None,
            _ => return Some(false),
        }
        Some(true)
    }

    fn confirm_key(&mut self, key: KeyEvent, snap: &Snapshot) -> bool {
        match key.code {
            KeyCode::Enter | KeyCode::Char('y') => {
                if let Some(q) = self.confirm.take() {
                    if q.kind == ActionKind::Stop {
                        self.pending_stops
                            .insert(q.module.clone(), Self::stop_sequence(snap, &q.module));
                    }
                    self.requests.push(Request::Act {
                        kind: q.kind,
                        module: q.module,
                    });
                }
            }
            KeyCode::Esc | KeyCode::Char('n') => self.confirm = None,
            _ => return false,
        }
        true
    }

    /// Keys for Settings → Updates: ⏎ asks to run the planned upgrade, `l`
    /// (later) goes back to Settings' first section. Nothing is written
    /// anywhere, so the next session checks and offers it again. `None`
    /// leaves the key to Settings.
    fn updates_key(&mut self, key: KeyEvent, snap: &Snapshot) -> Option<bool> {
        let updates = &snap.upgrade;
        match key.code {
            KeyCode::Enter => {
                let offered = updates.run.is_none()
                    && updates
                        .plan()
                        .is_some_and(crate::upgrade::UpgradeCheck::newer);
                if offered {
                    self.upgrade_confirm = true;
                }
                Some(offered)
            }
            KeyCode::Char('l') if !updates.running() => {
                self.settings.section = 0;
                self.settings.focus = 0;
                Some(true)
            }
            _ => None,
        }
    }

    /// The upgrade confirmation: ⏎ runs it, esc goes back.
    fn upgrade_confirm_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Enter => {
                self.upgrade_confirm = false;
                self.requests.push(Request::Upgrade);
            }
            KeyCode::Esc => self.upgrade_confirm = false,
            _ => return false,
        }
        true
    }

    /// Keys while an upgrade runs. A run can't stop half way, and quitting
    /// would leave nobody to answer its rollback question, so the wizard
    /// owns the keyboard: ⏎ and esc answer that question when it is open,
    /// the keys that would quit or leave the wizard are refused with a
    /// reason on the bottom line, and every other key does nothing. That
    /// holds on the daemon-down screen too, so ⏎ never starts a daemon the
    /// upgrade is restarting.
    fn upgrade_running_key(&mut self, key: KeyEvent, snap: &Snapshot) -> bool {
        use crate::upgrade::RollbackChoice;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if snap.upgrade.question().is_some() && !ctrl {
            let choice = match key.code {
                KeyCode::Enter => Some(RollbackChoice::RollBack),
                KeyCode::Esc => Some(RollbackChoice::Keep),
                _ => None,
            };
            if let Some(choice) = choice {
                self.requests.push(Request::Rollback(choice));
                return true;
            }
        }
        let leaves = match key.code {
            KeyCode::Char('c' | 'k') if ctrl => true,
            KeyCode::Char('q' | ':' | 'l') | KeyCode::Tab | KeyCode::BackTab => true,
            KeyCode::Char(ch) => Tab::from_key(ch).is_some(),
            _ => false,
        };
        if leaves {
            self.refused = Some(UPGRADE_RUNNING);
        }
        leaves
    }

    /// Keys for the log view. `None` lets the key fall through to the
    /// app-wide keys (tabs, palette, help, quit).
    fn log_key(&mut self, key: KeyEvent, snap: &Snapshot) -> Option<bool> {
        let panel = self.log_panel(snap);
        let rows = logs::rows(i32::from(self.size.1));
        let state = self.log.as_mut()?;
        if state.typing {
            match key.code {
                KeyCode::Esc => {
                    state.typing = false;
                    state.query.clear();
                }
                KeyCode::Enter => state.typing = false,
                KeyCode::Backspace => {
                    state.query.pop();
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    state.query.push(ch)
                }
                _ => return Some(false),
            }
            return Some(true);
        }
        let lines = logs::visible(&panel.data, state);
        let len = lines.len();
        match key.code {
            KeyCode::Esc => {
                if state.query.is_empty() {
                    self.log = None;
                } else {
                    state.query.clear();
                }
            }
            KeyCode::Char('/') => {
                state.typing = true;
                state.query.clear();
            }
            KeyCode::Char('f') => {
                state.paused = !state.paused;
                if !state.paused {
                    state.scroll = 0;
                }
            }
            KeyCode::Tab => {
                state.levels = state.levels.next();
                state.scroll = 0;
            }
            KeyCode::Char('n') => {
                // The next match below the top row shown, wrapping to the
                // first; the view scrolls to put it on the top row.
                let hits = logs::matches(&lines, &state.query);
                let first = logs::first_shown(len, rows, state.scroll);
                let Some(&next) = hits.iter().find(|&&i| i > first).or(hits.first()) else {
                    return Some(false);
                };
                state.paused = true;
                state.scroll = len.saturating_sub(rows).saturating_sub(next);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                state.paused = true;
                state.scroll = (state.scroll + 1).min(len.saturating_sub(rows));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                state.scroll = state.scroll.saturating_sub(1);
            }
            // The oldest line kept, and back to following the newest.
            KeyCode::Char('g') => {
                state.paused = true;
                state.scroll = len.saturating_sub(rows);
            }
            KeyCode::Char('G') => {
                state.paused = false;
                state.scroll = 0;
            }
            KeyCode::Char('m') => {
                let n = snap.modules.data.len();
                if n > 0 {
                    self.mod_sel = (self.mod_sel + 1) % n;
                    *state = LogState {
                        levels: state.levels,
                        ..LogState::default()
                    };
                }
            }
            _ => return None,
        }
        Some(true)
    }

    /// Keys for the all-metrics list. `None` lets the key fall through to
    /// the app-wide keys.
    fn metrics_key(&mut self, key: KeyEvent, snap: &Snapshot) -> Option<bool> {
        let len = self.selected(snap).map_or(0, |m| m.all_metrics.len());
        let rows = screens::metrics::rows(i32::from(self.size.1));
        let bottom = len.saturating_sub(rows);
        let scroll = self.metrics.as_mut()?;
        match key.code {
            KeyCode::Esc => self.metrics = None,
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(bottom),
            KeyCode::Char('g') => *scroll = 0,
            KeyCode::Char('G') => *scroll = bottom,
            _ => return None,
        }
        Some(true)
    }

    fn open_palette(&mut self) {
        self.overlay = Some(Overlay::Palette);
        self.palette_query.clear();
        self.palette_sel = 0;
    }

    fn switch(&mut self, tab: Tab) {
        self.tab = tab;
        self.overlay = None;
        self.back = None;
        self.log = None;
        self.metrics = None;
        self.field = None;
        // The live layer reads the Activity list from the top whenever
        // another tab shows, so the list opens at the top.
        self.activity.sel = None;
    }

    /// Keys for the Activity screen ahead of the app-wide ones. `None` lets
    /// the key fall through to them (tabs, palette, help, quit, moving).
    fn activity_key(&mut self, key: KeyEvent, snap: &Snapshot) -> Option<bool> {
        match key.code {
            // ⏎ in the filter field ends typing and keeps the filter.
            KeyCode::Enter if self.field.is_some() => self.field = None,
            KeyCode::Enter => return Some(self.open_activity_subject(snap)),
            KeyCode::Tab => {
                self.activity.chip = self.activity.chip.next();
                self.activity.sel = None;
                self.activity_view(false);
            }
            KeyCode::BackTab => {
                self.activity.chip = self.activity.chip.prev();
                self.activity.sel = None;
                self.activity_view(false);
            }
            KeyCode::Char('/') if snap.serves.list_filter.contains(Tab::Activity) => {
                self.field = Some(TextField {
                    text: self.activity.filter.clone(),
                });
            }
            KeyCode::Esc if !self.activity.filter.is_empty() && self.overlay.is_none() => {
                self.activity.filter.clear();
            }
            _ => return None,
        }
        Some(true)
    }

    /// `⏎` on Activity expands or collapses a daemon run. On any other row,
    /// a subject in the module roster opens Modules; `esc` comes back.
    fn open_activity_subject(&mut self, snap: &Snapshot) -> bool {
        let rows = screens::activity::selectable(&snap.activity_log.data, &self.activity);
        let Some(row) = rows.get(screens::activity::selected_pos(
            &rows,
            self.activity.sel.as_ref(),
        )) else {
            return false;
        };
        if row.is_group() {
            let key = row.key().clone();
            if !self.activity.expanded.remove(&key) {
                self.activity.expanded.insert(key);
            }
            return true;
        }
        let Some(i) = snap.modules.data.iter().position(|m| m.id == row.subject()) else {
            return false;
        };
        self.mod_sel = i;
        self.tab = Tab::Modules;
        self.back = Some(Tab::Activity);
        true
    }

    /// Tells the live layer where the Activity list's view is: the selected
    /// row, and with `older`, that it reached the oldest loaded row and
    /// wants the next older page.
    fn activity_view(&mut self, older: bool) {
        self.requests.push(Request::ActivityView {
            anchor: self.activity.sel.clone(),
            older,
        });
    }

    /// Moves the Activity selection by `delta` rows. Reaching the last row
    /// shown, or pressing on past it, asks for the next older page while
    /// older entries are kept.
    fn move_activity(&mut self, delta: i32, snap: &Snapshot) -> bool {
        let log = &snap.activity_log.data;
        let rows = screens::activity::selectable(log, &self.activity);
        if rows.is_empty() {
            return false;
        }
        let at = screens::activity::selected_pos(&rows, self.activity.sel.as_ref());
        let next = (at as i64 + i64::from(delta)).clamp(0, rows.len() as i64 - 1) as usize;
        let at_bottom = next + 1 == rows.len();
        let older = at_bottom && delta > 0 && !log.history_exhausted;
        if next == at && !older {
            return false;
        }
        self.activity.sel = (next > 0).then(|| rows[next].key().clone());
        self.activity_view(older);
        true
    }

    /// Keys for the Usage screen ahead of the app-wide ones. `None` lets the
    /// key fall through to them (tabs, palette, help, quit, moving). There
    /// is no `r`: the quota module offers no refresh operation, and no `⏎`
    /// or `m`: an account's detail and the model catalog have no screen.
    fn usage_key(&mut self, key: KeyEvent, snap: &Snapshot) -> Option<bool> {
        match key.code {
            KeyCode::Char('x') => self.redact = !self.redact,
            KeyCode::Tab | KeyCode::BackTab => match self.usage.focus {
                Focus::Accounts => self.usage.focus = Focus::Providers,
                Focus::Providers => {
                    let has_accounts = screens::usage::selected_provider(snap, &self.usage)
                        .is_some_and(|(_, q)| !q.accounts.is_empty());
                    if !has_accounts {
                        return Some(false);
                    }
                    self.usage.focus = Focus::Accounts;
                }
            },
            KeyCode::Left if self.usage.focus == Focus::Accounts => {
                return Some(self.scroll_windows(-1, snap))
            }
            KeyCode::Right if self.usage.focus == Focus::Accounts => {
                return Some(self.scroll_windows(1, snap))
            }
            _ => return None,
        }
        Some(true)
    }

    /// Moves the Usage selection by `delta`: the provider, or the account
    /// while the accounts have the focus. A new provider starts at its first
    /// account, and a new account at its first window.
    fn move_usage(&mut self, delta: i32, snap: &Snapshot) -> bool {
        let Some((at, q)) = screens::usage::selected_provider(snap, &self.usage) else {
            return false;
        };
        let (current, len) = match self.usage.focus {
            Focus::Accounts if !q.accounts.is_empty() => (
                self.usage.account.min(q.accounts.len() - 1),
                q.accounts.len(),
            ),
            _ => (at, screens::usage::providers(snap).len()),
        };
        let next = (current as i64 + i64::from(delta)).clamp(0, len as i64 - 1) as usize;
        if next == current {
            return false;
        }
        match self.usage.focus {
            Focus::Accounts if !q.accounts.is_empty() => self.usage.account = next,
            _ => {
                self.usage.provider = next;
                self.usage.account = 0;
                self.usage.focus = Focus::Providers;
            }
        }
        self.usage.scroll = 0;
        true
    }

    /// Scrolls the selected account's windows by `delta`, as far as its
    /// last window, for an account with more windows than the window shows.
    fn scroll_windows(&mut self, delta: i32, snap: &Snapshot) -> bool {
        let Some((_, q)) = screens::usage::selected_provider(snap, &self.usage) else {
            return false;
        };
        let Some(a) = q
            .accounts
            .get(self.usage.account.min(q.accounts.len().saturating_sub(1)))
        else {
            return false;
        };
        if a.error.is_some() {
            return false;
        }
        let n = a.windows.len();
        let shown = screens::usage::windows_shown(i32::from(self.size.0), n);
        let end = n - shown;
        let current = self.usage.scroll.min(end);
        let next = (current as i64 + i64::from(delta)).clamp(0, end as i64) as usize;
        self.usage.scroll = next;
        next != current
    }

    /// Keys for the Fonsos screen ahead of the app-wide ones. `None` lets
    /// the key fall through to them (tabs, palette, help, quit, moving).
    /// A Fonso's detail and the projects view have no screen, so `⏎`
    /// opens nothing (it only ends typing in the filter field) and `p` is
    /// not handled.
    fn agents_key(&mut self, key: KeyEvent, snap: &Snapshot) -> Option<bool> {
        match key.code {
            // ⏎ in the filter field ends typing and keeps the filter.
            KeyCode::Enter if self.field.is_some() => self.field = None,
            KeyCode::Char('/') if snap.serves.list_filter.contains(Tab::Agents) => {
                self.field = Some(TextField {
                    text: self.agents.filter.clone(),
                });
            }
            KeyCode::Esc if !self.agents.filter.is_empty() && self.overlay.is_none() => {
                self.agents.filter.clear();
                self.agents.sel = None;
            }
            _ => return None,
        }
        Some(true)
    }

    /// Moves the Fonsos selection by `delta` rows among the Fonsos shown.
    /// The first move from no selection selects the first row.
    fn move_agents(&mut self, delta: i32, snap: &Snapshot) -> bool {
        let len = screens::agents::shown(snap, &self.agents).len();
        if len == 0 {
            return false;
        }
        let current = self.agents.sel.map_or(-1, |i| i.min(len - 1) as i64);
        let next = (current + i64::from(delta)).clamp(0, len as i64 - 1) as usize;
        if self.agents.sel == Some(next) {
            return false;
        }
        self.agents.sel = Some(next);
        true
    }

    fn palette_key(&mut self, key: KeyEvent, snap: &Snapshot) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Up => self.palette_sel = self.palette_sel.saturating_sub(1),
            KeyCode::Down => {
                let n = overlays::matches(
                    &self.palette_commands(snap),
                    &self.palette_query,
                    self.preferred_module(snap),
                )
                .len();
                self.palette_sel = (self.palette_sel + 1).min(n.saturating_sub(1));
            }
            KeyCode::Backspace => {
                self.palette_query.pop();
                self.palette_sel = 0;
            }
            KeyCode::Enter => {
                let commands = self.palette_commands(snap);
                let list =
                    overlays::matches(&commands, &self.palette_query, self.preferred_module(snap));
                let shown = self
                    .palette_shown
                    .take()
                    .filter(|shown| list.iter().any(|cmd| cmd.action == *shown));
                // What the person chose is gone, or isn't on screen yet: draw
                // the list as it is now and let them choose from that.
                let Some(action) = shown else {
                    return true;
                };
                self.overlay = None;
                self.run_command(action, snap);
            }
            KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.palette_query.push(ch);
                self.palette_sel = 0;
            }
            _ => return false,
        }
        self.palette_shown.take();
        true
    }

    /// Runs a palette command, each through the same path as its key.
    fn run_command(&mut self, action: PaletteAction, snap: &Snapshot) {
        match action {
            PaletteAction::Switch(tab) => self.switch(tab),
            PaletteAction::Keys => self.overlay = Some(Overlay::Help),
            PaletteAction::LightOrDark => self.theme = self.theme.toggled(),
            PaletteAction::Quit => self.request_quit(),
            PaletteAction::Module { id, command } => {
                let Some(i) = snap.modules.data.iter().position(|m| m.id == id) else {
                    return;
                };
                self.mod_sel = i;
                self.tab = Tab::Modules;
                self.back = None;
                match command {
                    ModuleCommand::Act(ActionKind::Restart) => {
                        self.restart(snap);
                    }
                    ModuleCommand::Act(ActionKind::Stop) => {
                        self.stop(snap);
                    }
                    ModuleCommand::Act(ActionKind::Start) => {
                        self.start(snap);
                    }
                    ModuleCommand::Logs => self.log = Some(LogState::default()),
                    ModuleCommand::Metrics => self.metrics = Some(0),
                }
            }
            PaletteAction::Unserved => {}
        }
    }

    fn move_by(&mut self, delta: i32, snap: &Snapshot) -> bool {
        let (sel, len) = match self.tab {
            Tab::Home => {
                let (w, h) = (i32::from(self.size.0), i32::from(self.size.1));
                let rows = screens::home::attention_rows(w, h, snap.attention().len());
                (&mut self.home_sel, rows)
            }
            Tab::Modules => (&mut self.mod_sel, screens::modules::row_count(snap)),
            Tab::Activity => return self.move_activity(delta, snap),
            Tab::Usage => return self.move_usage(delta, snap),
            Tab::Agents => return self.move_agents(delta, snap),
            Tab::Devices => {
                let len = snap.devices.data.list.len();
                if !snap.devices.loaded || len == 0 {
                    return false;
                }
                let current = self.devices.sel.map_or(-1, |i| i.min(len - 1) as i64);
                let next = (current + i64::from(delta)).clamp(0, len as i64 - 1) as usize;
                let changed = self.devices.sel != Some(next);
                self.devices.sel = Some(next);
                return changed;
            }
            // The other tabs' screens keep no selection here yet.
            _ => return false,
        };
        if len == 0 {
            return false;
        }
        let next = (*sel as i64 + i64::from(delta)).clamp(0, len as i64 - 1) as usize;
        let changed = next != *sel;
        *sel = next;
        changed
    }

    /// Clicks on a tab or a Modules row, and scrolling to move the selection.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, snap: &Snapshot, size: (u16, u16)) -> bool {
        self.follow_roster(snap);
        if self.overlay.is_some()
            || self.confirm.is_some()
            || snap.upgrade.running()
            || matches!(snap.daemon.data, Daemon::Down(_))
        {
            return false;
        }
        let (w, h) = (i32::from(size.0), i32::from(size.1));
        if w < MIN_W || h < MIN_H {
            return false;
        }
        let (x, y) = (i32::from(mouse.column), i32::from(mouse.row));
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if y == 0 {
                    for (sx, sw, tab) in tab_spans(w, self.tab, snap.visible_tabs()) {
                        if x >= sx && x < sx + sw {
                            self.switch(tab);
                            return true;
                        }
                    }
                    return false;
                }
                if let (Tab::Modules, Some(state)) = (self.tab, self.log.as_mut()) {
                    // The level chips on the log view's top row.
                    if y == 3 {
                        let chips = [
                            (22, 12, LevelFilter::All),
                            (35, 10, LevelFilter::Warnings),
                            (46, 8, LevelFilter::Errors),
                        ];
                        if let Some((_, _, f)) =
                            chips.iter().find(|(cx, cw, _)| x >= *cx && x < cx + cw)
                        {
                            state.levels = *f;
                            state.scroll = 0;
                            return true;
                        }
                    }
                    return false;
                }
                if self.tab == Tab::Modules {
                    let l = screens::modules::layout(w, h);
                    if x >= 1 && x < 1 + l.lw {
                        if let Some(i) = screens::modules::row_at(w, h, snap, self.mod_sel, y) {
                            self.mod_sel = i;
                            return true;
                        }
                    }
                }
                false
            }
            MouseEventKind::ScrollUp => self.move_by(-1, snap),
            MouseEventKind::ScrollDown => self.move_by(1, snap),
            _ => false,
        }
    }
}

/// How long after an upgrade run ends its wizard keeps the screen while
/// the daemon is still down: long enough for the live layer, which looks for
/// the daemon every two seconds, to reconnect to the one the run restarted.
const UPGRADE_RECONNECT_GRACE_SECS: f64 = 10.0;

/// The bottom line when a key that would quit or leave the wizard is
/// pressed while an upgrade runs.
pub const UPGRADE_RUNNING: &str = "An update is running; ck can quit when it finishes";

/// Whether Settings → Updates keeps the screen while the daemon is down:
/// its run is going (an upgrade restarts the daemon on purpose), or it ended
/// moments before `now`. Past that, a daemon that is still down gets the
/// daemon-down screen and its start key.
pub fn upgrade_holds_screen(snap: &Snapshot, now: Timestamp) -> bool {
    match &snap.upgrade.run {
        None => false,
        Some(run) => match &run.outcome {
            None => true,
            Some((at, _)) => now.secs_since(*at) < UPGRADE_RECONNECT_GRACE_SECS,
        },
    }
}

/// What a restart or stop of `m` interrupts, from what the snapshot knows:
/// the routes open to it (and who holds them), the work in flight it
/// reports (when it reports any), and how long it gets to finish that work.
/// Unknown routes and an unknown drain limit are said to be unknown.
pub fn interruption(m: &Module, kind: ActionKind) -> String {
    let close = if kind == ActionKind::Restart {
        "close and reopen"
    } else {
        "close"
    };
    let routes = match &m.serving {
        None => "Its open routes are unknown.".to_string(),
        Some(list) if list.is_empty() => "It has no open routes.".to_string(),
        Some(list) => {
            let mut names: Vec<&str> = list.iter().map(String::as_str).collect();
            names.sort_unstable();
            names.dedup();
            format!(
                "Its {} open {} {close} ({}).",
                list.len(),
                if list.len() == 1 { "route" } else { "routes" },
                names.join(", ")
            )
        }
    };
    // In-flight work as the module itself reports it: a metric that says so
    // (among its headline metrics, else among all it reports, a top-level
    // key before a nested one), else its own health sentence.
    let mut all: Vec<&crate::model::Metric> = m.all_metrics.iter().collect();
    all.sort_by_key(|x| x.label.contains('.') || x.label.contains('['));
    let in_flight = m
        .metrics
        .iter()
        .chain(all)
        .find(|x| {
            let l = x.label.to_ascii_lowercase();
            l.contains("in_flight") || l.contains("inflight") || l.contains("in flight")
        })
        .map(|x| format!(" It reports {} {}.", x.label, x.value))
        .or_else(|| {
            (!m.summary.is_empty()).then(|| format!(" It reports: \u{201c}{}\u{201d}.", m.summary))
        })
        .unwrap_or_default();
    let drain = match m.drain_limit_secs {
        Some(d) => format!(
            " Work in flight gets up to {} to finish; whatever is left then is cut off.",
            crate::time::ago(d)
        ),
        None => " How long work in flight gets to finish is unknown.".to_string(),
    };
    format!("{routes}{in_flight}{drain}")
}

// ---- terminal setup ----------------------------------------------------------

/// Turns the terminal's raw mode on and off. The real one is
/// [`CrosstermRawMode`]; tests use a fake so they never touch a terminal.
pub trait RawMode {
    fn enable(&mut self) -> io::Result<()>;
    fn disable(&mut self) -> io::Result<()>;
}

pub struct CrosstermRawMode;

impl RawMode for CrosstermRawMode {
    fn enable(&mut self) -> io::Result<()> {
        crossterm::terminal::enable_raw_mode()
    }

    fn disable(&mut self) -> io::Result<()> {
        crossterm::terminal::disable_raw_mode()
    }
}

/// Clears the whole screen and has the next frame drawn in full.
///
/// `Terminal::clear` first asks the terminal where its cursor is. A slow
/// connection can miss the time for the answer, and then that fails, although
/// a full screen has no use for the cursor's place.
pub(crate) fn clear_screen<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
) -> Result<(), B::Error> {
    terminal.backend_mut().clear()?;
    // The next frame is compared with the last one, so both are emptied.
    terminal.swap_buffers();
    terminal.swap_buffers();
    Ok(())
}

/// Puts the terminal into app mode (raw input, alternate screen, mouse
/// reporting, hidden cursor) and puts it back when dropped, including while a
/// panic unwinds.
pub struct TerminalGuard<W: Write, R: RawMode> {
    out: W,
    raw: R,
    active: bool,
}

impl<W: Write, R: RawMode> TerminalGuard<W, R> {
    pub fn enter(out: W, raw: R) -> io::Result<Self> {
        let mut guard = TerminalGuard {
            out,
            raw,
            active: false,
        };
        guard.resume()?;
        Ok(guard)
    }

    pub(crate) fn resume(&mut self) -> io::Result<()> {
        self.raw.enable()?;
        // From here on, dropping the guard undoes whatever got switched on.
        self.active = true;
        crossterm::execute!(
            self.out,
            crossterm::terminal::EnterAlternateScreen,
            crossterm::event::EnableMouseCapture,
            crossterm::cursor::Hide
        )
    }

    /// Restores the terminal now. Later calls, and the drop, do nothing.
    pub fn restore(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let shown = write_restore(&mut self.out);
        let raw = self.raw.disable();
        shown.and(raw)
    }
}

impl<W: Write, R: RawMode> Drop for TerminalGuard<W, R> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn write_restore(out: &mut impl Write) -> io::Result<()> {
    crossterm::execute!(
        out,
        crossterm::event::DisableMouseCapture,
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::cursor::Show
    )
}

pub(crate) type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Installs a panic hook that restores the terminal before the panic message
/// prints, so the message lands on the normal screen. Returns the previous
/// hook for [`restore_panic_hook`].
pub(crate) fn install_panic_hook() -> Arc<PanicHook> {
    let prev: Arc<PanicHook> = Arc::new(std::panic::take_hook());
    let chained = Arc::clone(&prev);
    std::panic::set_hook(Box::new(move |info| {
        let _ = write_restore(&mut io::stdout());
        let _ = crossterm::terminal::disable_raw_mode();
        chained(info);
    }));
    prev
}

pub(crate) fn restore_panic_hook(prev: Arc<PanicHook>) {
    let _ = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| prev(info)));
}

// ---- run loop ------------------------------------------------------------------

/// Where the app reads the time. The real clock unless a caller, such as the
/// demo, supplies its own.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Gets the terminal ready for a question that asks whether it's you. `None` if
/// it won't come up in this terminal. The question can come for as long as the
/// returned value lives. Called on the thread that runs the app.
pub type AskInTerminal = Arc<dyn Fn() -> Option<Box<dyn std::any::Any + Send>> + Send + Sync>;

pub struct RunOptions {
    pub clock: Clock,
    /// Without it, the app stays on screen while a request waits for the person.
    pub ask_in_terminal: Option<AskInTerminal>,
    /// Where the app's requests go (actions, the log it shows, starting the
    /// daemon). Without it the app only looks.
    pub requests: Option<tokio::sync::mpsc::UnboundedSender<Request>>,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            clock: Arc::new(Timestamp::system_now),
            ask_in_terminal: None,
            requests: None,
        }
    }
}

/// What the run loop last told the data source about the screen.
#[derive(Default)]
struct Told {
    /// The log focus last sent.
    log: Option<Option<String>>,
    /// What was on screen when last sent.
    showing: Option<crate::live::schedule::Showing>,
}

/// Hands the app's queued requests to `out`, and tells it when what is on
/// screen, or the log on screen, changes.
fn forward_requests(
    app: &mut App,
    snap: &Snapshot,
    out: Option<&tokio::sync::mpsc::UnboundedSender<Request>>,
    told: &mut Told,
) {
    let showing = app.showing(snap);
    if told.showing != Some(showing) {
        app.requests.push(Request::Show(showing));
        told.showing = Some(showing);
    }
    let focus = app.log_focus(snap);
    if told.log.as_ref() != Some(&focus) {
        app.requests.push(Request::WatchLog(focus.clone()));
        told.log = Some(focus);
    }
    for request in app.requests.drain(..) {
        let stop = match &request {
            Request::Act {
                kind: ActionKind::Stop,
                module,
            } => Some(module.clone()),
            _ => None,
        };
        if !out.is_some_and(|out| out.send(request).is_ok()) {
            if let Some(module) = stop {
                app.pending_stops.remove(&module);
            }
        }
    }
}

/// The shortest time between two frames: at most 60 a second.
pub(crate) const FRAME: Duration = Duration::from_micros(16_667);

/// How long to wait before asking for input again, `quiet` after the last input:
/// a sixtieth of a second while the person types, then ten times a second.
fn input_pause(quiet: Duration) -> Duration {
    if quiet < Duration::from_secs(1) {
        FRAME
    } else {
        Duration::from_millis(100)
    }
}

/// When to ask for input.
struct InputPoll {
    next: tokio::time::Instant,
    last_input: tokio::time::Instant,
}

async fn next_terminal_event(poll: &mut InputPoll) -> io::Result<Event> {
    // Dropping crossterm's EventStream wakes the terminal reader and can
    // interrupt the next screen's cursor or background-color query. Poll
    // here instead, waiting between polls only when there is no input.
    loop {
        if poll.next > tokio::time::Instant::now() {
            tokio::time::sleep_until(poll.next).await;
        }
        let now = tokio::time::Instant::now();
        if event::poll(Duration::ZERO)? {
            poll.last_input = now;
            return event::read();
        }
        poll.next = now + input_pause(now - poll.last_input);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunExit {
    Quit,
    /// The app has closed and restored the terminal for interactive setup.
    Setup,
    /// The app has closed and restored the terminal to join other computers.
    SetupJoin,
}

/// Runs the app full screen until the user quits or chooses setup, showing
/// whatever snapshot `rx` holds.
pub async fn run(rx: watch::Receiver<Snapshot>) -> io::Result<RunExit> {
    run_with(rx, RunOptions::default()).await
}

pub async fn run_with(rx: watch::Receiver<Snapshot>, options: RunOptions) -> io::Result<RunExit> {
    let prev_hook = install_panic_hook();
    let result = async {
        let mut guard = TerminalGuard::enter(io::stdout(), CrosstermRawMode)?;
        let result = event_loop(rx, options, &mut guard).await;
        guard.restore()?;
        result
    }
    .await;
    restore_panic_hook(prev_hook);
    result
}

const ASKING: &str = "CortexKit asks whether it's you. The ck app comes back after your answer.";

/// If the app is about to send a request that asks whether it's you, and the
/// question comes up in this terminal: leave the screen, send the request and
/// come back when it is answered. No keys are read meanwhile, because the person
/// types a password. Returns whether the app left its screen.
async fn answer_in_terminal<W: Write, R: RawMode>(
    app: &mut App,
    rx: &mut watch::Receiver<Snapshot>,
    options: &RunOptions,
    told: &mut Told,
    guard: &mut TerminalGuard<W, R>,
) -> io::Result<bool> {
    if !app.waits_for_the_person() {
        return Ok(false);
    }
    // Ready before the request goes out: a question that finds no terminal is
    // refused at once.
    let Some(ready) = options.ask_in_terminal.as_ref().and_then(|ask| ask()) else {
        return Ok(false);
    };
    guard.restore()?;
    writeln!(guard.out, "{ASKING}")?;
    guard.out.flush()?;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    let mut source_open = true;
    loop {
        {
            let snap = rx.borrow_and_update();
            app.on_snapshot(&snap, (options.clock)());
            forward_requests(app, &snap, options.requests.as_ref(), told);
        }
        if !app.waits_for_the_person() {
            break;
        }
        tokio::select! {
            // The time limits run on this clock.
            _ = ticker.tick() => {}
            changed = rx.changed(), if source_open => source_open = changed.is_ok(),
        }
    }
    // The question is gone before the screen comes back.
    drop(ready);
    guard.resume()?;
    Ok(true)
}

async fn event_loop<W: Write, R: RawMode>(
    mut rx: watch::Receiver<Snapshot>,
    options: RunOptions,
    guard: &mut TerminalGuard<W, R>,
) -> io::Result<RunExit> {
    // Ask for the background color before anything else reads terminal
    // input, so the reply isn't taken for key presses.
    let theme = tokio::task::spawn_blocking(detect_theme)
        .await
        .unwrap_or_else(|_| Theme::light());
    crate::glyphs::choose_for_terminal();
    let mut app = App::new(theme);
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    clear_screen(&mut terminal)?;
    let size = terminal.size()?;
    app.size = (size.width, size.height);

    let started = tokio::time::Instant::now();
    let mut input = InputPoll {
        next: started,
        last_input: started,
    };
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut dirty = true;
    let mut source_open = true;
    let mut last_draw = tokio::time::Instant::now() - FRAME;
    let mut told = Told::default();
    // The handlers below borrow the snapshot rather than copy it: it holds
    // every list and log on screen. None may wait for anything while it does,
    // because the live layer can't send the next one meanwhile.
    {
        let snap = rx.borrow();
        app.on_snapshot(&snap, (options.clock)());
        forward_requests(&mut app, &snap, options.requests.as_ref(), &mut told);
    }

    loop {
        if app.setup_requested {
            return Ok(RunExit::Setup);
        }
        if app.setup_join_requested {
            return Ok(RunExit::SetupJoin);
        }
        if app.quit {
            return Ok(RunExit::Quit);
        }
        let frame_at = last_draw + FRAME;
        tokio::select! {
            _ = tokio::time::sleep_until(frame_at), if dirty => {
                let now = (options.clock)();
                let snap = rx.borrow_and_update();
                terminal.draw(|f| app.render(f.buffer_mut(), &snap, now))?;
                drop(snap);
                dirty = false;
                last_draw = tokio::time::Instant::now();
            }
            event = next_terminal_event(&mut input) => {
                let event = event?;
                let size = terminal.size()?;
                let waited = app.waits_for_the_person();
                if app.handle_event(&event, &rx.borrow(), (size.width, size.height)) {
                    dirty = true;
                }
                if !waited
                    && answer_in_terminal(&mut app, &mut rx, &options, &mut told, guard).await?
                {
                    clear_screen(&mut terminal)?;
                    dirty = true;
                    continue;
                }
                forward_requests(&mut app, &rx.borrow(), options.requests.as_ref(), &mut told);
            },
            _ = ticker.tick() => {
                app.tick += 1;
                dirty = true;
                // The pairing exchange's timeouts run on this clock.
                let snap = rx.borrow();
                app.on_snapshot(&snap, (options.clock)());
                forward_requests(&mut app, &snap, options.requests.as_ref(), &mut told);
            }
            changed = rx.changed(), if source_open => {
                // A closed source keeps its last snapshot on screen.
                if changed.is_err() {
                    source_open = false;
                } else {
                    dirty = true;
                    let snap = rx.borrow();
                    app.follow_roster(&snap);
                    app.on_snapshot(&snap, (options.clock)());
                    forward_requests(&mut app, &snap, options.requests.as_ref(), &mut told);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::schedule::Showing;
    use crate::live::{assemble, State};

    #[test]
    fn input_is_asked_for_often_only_within_a_second_after_the_last_input() {
        let slow = Duration::from_millis(100);
        assert_eq!(input_pause(Duration::ZERO), FRAME);
        assert_eq!(input_pause(Duration::from_millis(999)), FRAME);
        assert_eq!(input_pause(Duration::from_secs(1)), slow);
        assert_eq!(input_pause(Duration::from_secs(3600)), slow);
    }

    #[test]
    fn the_log_on_screen_is_drawn_without_a_copy() {
        let mut app = App::new(Theme::test());
        app.tab = Tab::Modules;
        let mut snap = Snapshot::fixture();
        let log = |module: &str| {
            let view = LogView {
                module: module.into(),
                lines: Vec::new(),
                source: String::new(),
            };
            Some(Panel::new(Snapshot::fixture_now(), view))
        };
        snap.log_view = log(&snap.modules.data[0].id);
        assert!(matches!(app.log_panel(&snap), Cow::Borrowed(_)));

        // Another module's log isn't shown for this one.
        snap.log_view = log("another");
        let waiting = app.log_panel(&snap);
        assert!(!waiting.loaded);
        assert_eq!(waiting.data.module, snap.modules.data[0].id);
    }

    #[test]
    fn add_a_computer_checks_account_before_listing_or_handing_off_to_join() {
        use crate::computer::{Command, Event, Rendezvous};

        for (wire, expected) in [
            ("not_enrolled", Rendezvous::NotEnrolled),
            ("waiting_for_approval", Rendezvous::WaitingForApproval),
            ("connected", Rendezvous::Connected),
            ("unreachable", Rendezvous::Unreachable),
            ("unknown_future_state", Rendezvous::Unreachable),
        ] {
            let mut app = App::new(Theme::test());
            app.tab = Tab::Devices;
            let mut snap = Snapshot::fixture();
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), &snap);
            let [Request::Computer(Command::ReadRendezvous { ticket })] = app.requests.as_slice()
            else {
                panic!("expected a fresh devices read before candidates");
            };
            let state = Rendezvous::from_devices(
                &serde_json::json!({"self":{"rendezvous": wire, "unknown": true}}),
            );
            assert_eq!(state, expected);
            snap.computer.push((
                1,
                Event::Rendezvous {
                    ticket: *ticket,
                    state,
                },
            ));
            app.requests.clear();
            app.on_snapshot(&snap, Snapshot::fixture_now());
            assert_eq!(
                app.requests
                    .iter()
                    .any(|r| matches!(r, Request::Computer(Command::Candidates { .. }))),
                state == Rendezvous::Connected,
            );
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &snap);
            assert_eq!(
                app.setup_join_requested,
                matches!(wire, "not_enrolled" | "waiting_for_approval")
            );
            assert!(!app.setup_requested);
        }
    }

    #[test]
    fn down_screen_enter_requests_setup_only_when_the_service_needs_it() {
        for service in [ServiceStatus::NotInstalled, ServiceStatus::NotLoaded] {
            let has_log = service == ServiceStatus::NotLoaded;
            let mut snap = Snapshot::fixture_daemon_down();
            let Daemon::Down(down) = &mut snap.daemon.data else {
                panic!("expected a stopped daemon");
            };
            down.service = service;

            let mut app = App::new(Theme::test());
            app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE), &snap);
            assert_eq!(app.down_log, has_log);
            assert!(!app.setup_requested);
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &snap);
            if app.down_log {
                assert!(!app.setup_requested);
                app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &snap);
                app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &snap);
            }
            assert!(app.setup_requested);
            assert!(app.requests.is_empty());

            let mut app = App::new(Theme::test());
            app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), &snap);
            assert!(app.quit);
            assert!(!app.setup_requested);
        }
    }

    #[derive(Clone, Default)]
    struct Steps(Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl Steps {
        fn add(&self, step: &'static str) {
            self.0.lock().unwrap().push(step);
        }
    }

    struct Raw(Steps);

    impl RawMode for Raw {
        fn enable(&mut self) -> io::Result<()> {
            self.0.add("screen");
            Ok(())
        }
        fn disable(&mut self) -> io::Result<()> {
            self.0.add("no screen");
            Ok(())
        }
    }

    struct Question(Steps);

    impl Drop for Question {
        fn drop(&mut self) {
            self.0.add("question over");
        }
    }

    /// An app whose person just said that both computers show the same code.
    fn confirming() -> App {
        use crate::computer::{Candidate, Command, Opened, Session, Watch};
        let mut app = App::new(Theme::test());
        app.computer.session = Some(Session {
            target: Candidate {
                fingerprint: "0".repeat(32),
                name: "studio".into(),
                platform: "linux".into(),
                state: "available".into(),
            },
            opened: Opened {
                window_id: 7,
                expires_at_ms: i64::MAX,
            },
            state: Watch::Code {
                code: "123456".into(),
                confirm_by_ms: i64::MAX,
            },
            confirming: true,
            answered: false,
            retry_at: None,
        });
        app.requests.push(Request::Computer(Command::Confirm {
            window_id: 7,
            matches: true,
        }));
        app
    }

    #[tokio::test]
    async fn the_app_leaves_its_screen_before_it_sends_what_asks_for_the_password() {
        let steps = Steps::default();
        let (requests, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let (source, mut rx) = watch::channel(Snapshot::fixture());
        let options = RunOptions {
            requests: Some(requests),
            ask_in_terminal: Some(Arc::new({
                let steps = steps.clone();
                move || {
                    steps.add("terminal ready");
                    Some(Box::new(Question(steps.clone())) as Box<dyn std::any::Any + Send>)
                }
            })),
            ..RunOptions::default()
        };
        let mut guard = TerminalGuard::enter(Vec::new(), Raw(steps.clone())).unwrap();
        let mut app = confirming();
        let daemon = async {
            while !matches!(sent.recv().await.unwrap(), Request::Computer(_)) {}
            steps.add("sent");
            let mut snap = Snapshot::fixture();
            snap.computer.push((
                1,
                crate::computer::Event::Confirmed {
                    window_id: 7,
                    matches: true,
                    result: Ok(()),
                },
            ));
            steps.add("answered");
            source.send(snap).unwrap();
        };
        let mut told = Told::default();
        let (left, ()) = tokio::join!(
            answer_in_terminal(&mut app, &mut rx, &options, &mut told, &mut guard),
            daemon
        );
        assert!(left.unwrap());
        assert_eq!(
            *steps.0.lock().unwrap(),
            [
                "screen",
                "terminal ready",
                "no screen",
                "sent",
                "answered",
                "question over",
                "screen"
            ]
        );
        assert!(String::from_utf8_lossy(&guard.out).contains(ASKING));
    }

    #[tokio::test]
    async fn the_app_stays_on_screen_when_the_question_comes_up_elsewhere() {
        let steps = Steps::default();
        let (_source, mut rx) = watch::channel(Snapshot::fixture());
        let mut guard = TerminalGuard::enter(Vec::new(), Raw(steps.clone())).unwrap();
        let mut app = confirming();
        for ask_in_terminal in [None, Some(Arc::new(|| None) as AskInTerminal)] {
            let options = RunOptions {
                ask_in_terminal,
                ..RunOptions::default()
            };
            let mut told = Told::default();
            assert!(
                !answer_in_terminal(&mut app, &mut rx, &options, &mut told, &mut guard)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(*steps.0.lock().unwrap(), ["screen"]);
        assert_eq!(app.requests.len(), 1, "the run loop still sends it");
    }

    #[test]
    fn the_run_loop_tells_the_live_layer_what_shows_each_time_it_changes() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let snap = assemble(
            &State::empty("This computer"),
            Timestamp::from_unix_millis(0),
        );
        let mut app = App::new(Theme::test());
        let mut told = Told::default();
        let mut sent = || {
            let mut out = Vec::new();
            while let Ok(r) = rx.try_recv() {
                out.push(r);
            }
            out
        };
        forward_requests(&mut app, &snap, Some(&tx), &mut told);
        assert_eq!(
            sent(),
            [
                Request::Show(Showing::tab(Tab::Home)),
                Request::WatchLog(None)
            ]
        );
        forward_requests(&mut app, &snap, Some(&tx), &mut told);
        assert_eq!(sent(), [], "nothing changed, nothing sent");

        app.tab = Tab::Modules;
        forward_requests(&mut app, &snap, Some(&tx), &mut told);
        assert_eq!(sent(), [Request::Show(Showing::tab(Tab::Modules))]);
    }
}
