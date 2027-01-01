//! Windowless desktop integration. Only the native event thread owns the tray.

use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use muda::{CheckMenuItem, Menu, MenuEvent, MenuId};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::{
    commands::{self, Commands, Finished, Interactive, InteractiveJob},
    instance::Instance,
    model::{self, Command, IconBase, MenuIcon, MenuInput, MenuItem, MenuModel},
    paths::UserPaths,
    refresh::{Refresh, RefreshResult},
    updates::{UpdateResult, Updates},
};

mod dots;
#[cfg(target_os = "macos")]
mod macos_badge;
mod native_menu;

const TICK: Duration = Duration::from_millis(100);
const IDLE_TICK: Duration = Duration::from_secs(1);
/// A menu whose closing nobody reported counts as closed after this time.
const OPEN_LIMIT: Duration = Duration::from_secs(60);
const TITLE: &str = "CortexKit";

fn warn(message: &str) {
    tracing::warn!(target: "ck_menu", "{message}");
}

/// The time from one step to the next. Clicks and the request to quit don't wait
/// for it, they call `wake`.
fn pace(menu_open: bool, busy: bool) -> Duration {
    if menu_open || busy {
        TICK
    } else {
        IDLE_TICK
    }
}

/// Set by `wake` until the next step begins. A menu or dialog that a step shows runs
/// a loop of its own, which can take the platform's wake-up away.
static WOKEN: AtomicBool = AtomicBool::new(false);

/// Makes the event loop take its next step now. Any thread may call it.
fn wake() {
    WOKEN.store(true, Ordering::SeqCst);
    platform::wake();
}

/// What the event loop knows about the menu. Only Linux says when it is open:
/// there the desktop shows it. Elsewhere a step shows it and lasts until it closes.
#[derive(Clone, Copy, Default)]
struct Seen {
    /// The tray can be shown.
    ready: bool,
    /// The menu was opened since the last step.
    opened: bool,
    open: bool,
}

pub fn run(paths: UserPaths, mut instance: Instance) -> io::Result<()> {
    if let Err(error) = cortexkit_log::init(cortexkit_log::Config::for_module("ck-menu")) {
        eprintln!("ck-menu: could not initialize logging: {error}");
    }
    if let Err(error) = instance.on_quit(wake) {
        warn(&format!("the menu may quit a second late: {error}"));
    }
    let mut session = Session {
        app: None,
        paths,
        instance,
    };
    platform::run(move |seen| session.step(seen))
        .inspect_err(|error| warn(&format!("menu event loop failed: {error}")))
}

struct Session {
    // Drop the tray before the lock even if the native event loop fails.
    app: Option<App>,
    paths: UserPaths,
    instance: Instance,
}

impl Session {
    /// Returns the time to the next step, or `None` to quit.
    fn step(&mut self, seen: Seen) -> io::Result<Option<Duration>> {
        WOKEN.store(false, Ordering::SeqCst);
        if self.instance.quit_requested()? {
            // Drop the tray while its GUI thread still owns it and before releasing the lock.
            self.app = None;
            return Ok(None);
        }
        if !seen.ready {
            return Ok(Some(IDLE_TICK));
        }
        if self.app.is_none() {
            self.app = Some(App::new(&self.paths)?);
        }
        let next = self
            .app
            .as_mut()
            .expect("tray initialized")
            .step(&self.paths, seen)?;
        if next.is_none() {
            self.app = None;
        } else if WOKEN.load(Ordering::SeqCst) {
            return Ok(Some(Duration::ZERO));
        }
        Ok(next)
    }
}

enum Received {
    Interactive(Finished),
    Refresh(Instant, RefreshResult),
    Update(UpdateResult),
    Terminal(Result<(), String>),
}

struct App {
    tray: NativeTray,
    /// The menu items that were clicked.
    clicked: mpsc::Receiver<MenuId>,
    opened_at: Option<Instant>,
    cmd: Arc<Commands>,
    executable: PathBuf,
    interactive: Interactive,
    refresh: Refresh,
    updates: Updates,
    login: bool,
    sender: mpsc::Sender<Received>,
    receiver: mpsc::Receiver<Received>,
    errors: Vec<(Instant, String)>,
    terminal_in_flight: bool,
}

impl App {
    fn new(paths: &UserPaths) -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        let cmd = Arc::new(Commands::new(&executable)?);
        let login = read_login(paths);
        let interactive = Interactive::default();
        let refresh = Refresh::default();
        let updates = Updates::load(&cmd, &executable, paths.state_path(), warn);
        let tray = NativeTray::new(view(
            &refresh,
            &interactive,
            &updates,
            login,
            Instant::now(),
        ))?;
        let (clicks, clicked) = mpsc::channel();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let _ = clicks.send(event.id);
            wake();
        })));
        let (sender, receiver) = mpsc::channel();
        Ok(Self {
            tray,
            clicked,
            opened_at: None,
            cmd,
            executable,
            interactive,
            refresh,
            updates,
            login,
            sender,
            receiver,
            errors: Vec::new(),
            terminal_in_flight: false,
        })
    }

    fn step(&mut self, paths: &UserPaths, seen: Seen) -> io::Result<Option<Duration>> {
        let show_menu = self.tray.menu_requested();
        let menu_opened = seen.opened || show_menu;
        while let Ok(id) = self.clicked.try_recv() {
            if !self.activate(paths, &id)? {
                return Ok(None);
            }
        }
        let now = Instant::now();
        if seen.opened {
            self.opened_at = Some(now);
        }
        let menu_open = seen.open && self.opened_at.is_some_and(|at| now - at < OPEN_LIMIT);
        if menu_opened {
            self.login = read_login(paths);
            self.refresh.menu_opened(now);
        }

        // An interactive completion invalidates older refresh cycles even if both
        // results arrived while the native menu was tracking a click.
        let mut readings = Vec::new();
        for result in self.receiver.try_iter() {
            if let Received::Interactive(finished) = result {
                if let Some(done) = self.interactive.complete(finished) {
                    self.refresh.interactive_finished(done.finished_at);
                    if let Some(next) = done.next {
                        self.run_interactive(next)?;
                    }
                    if let Some(message) = done.message {
                        self.errors.push((done.finished_at, message));
                    }
                }
            } else {
                readings.push(result);
            }
        }
        let mut messages = Vec::new();
        for result in readings {
            match result {
                Received::Refresh(started, result) => {
                    self.refresh.complete(result, now, warn);
                    self.errors.retain_mut(|(finished, message)| {
                        if *finished <= started {
                            messages.push(std::mem::take(message));
                            false
                        } else {
                            true
                        }
                    });
                }
                Received::Update(result) => self.updates.complete(result, warn),
                Received::Terminal(result) => {
                    self.terminal_in_flight = false;
                    if let Err(message) = result {
                        messages.push(message);
                    }
                }
                Received::Interactive(_) => unreachable!(),
            }
        }

        if let Some(job) = self
            .refresh
            .tick(now, self.interactive.pending(), menu_open)
        {
            self.spawn("refresh", move |cmd| Received::Refresh(now, job.run(cmd)))?;
        }
        if let Some(job) = self.updates.tick(SystemTime::now(), menu_opened, warn) {
            self.spawn("update", move |cmd| Received::Update(job.run(cmd)))?;
        }
        self.tray.render(view(
            &self.refresh,
            &self.interactive,
            &self.updates,
            self.login,
            now,
        ))?;
        for message in messages {
            platform::show_error(&message);
        }
        if show_menu {
            self.tray.show_menu();
        }
        Ok(Some(pace(menu_open, self.busy())))
    }

    fn busy(&self) -> bool {
        self.refresh.busy()
            || self.updates.busy()
            || self.interactive.pending().is_some()
            || self.terminal_in_flight
    }

    fn activate(&mut self, paths: &UserPaths, id: &muda::MenuId) -> io::Result<bool> {
        let Some((command, label)) = action_for(&self.tray.view.items, id.as_ref(), None) else {
            return Ok(true);
        };
        match command {
            Command::Quit => return Ok(false),
            Command::ToggleOpenAtLogin => {
                let result = paths.login_entry.present().and_then(|present| {
                    if present {
                        paths.login_entry.disable()
                    } else {
                        paths.login_entry.enable(&self.executable)
                    }
                });
                self.login = read_login(paths);
                if let Err(error) = result {
                    platform::show_error(&format!("Could not change Open at login: {error}"));
                }
            }
            Command::Update => {
                if !self.terminal_in_flight {
                    self.updates.mark_stale(warn);
                    self.spawn("terminal", |cmd| {
                        Received::Terminal(cmd.launch_update_terminal())
                    })?;
                    self.terminal_in_flight = true;
                }
            }
            command => {
                if self.interactive.pending().is_none()
                    && commands::confirmation(&command, label)
                        .as_ref()
                        .is_none_or(platform::confirm)
                {
                    if let Some(job) = self.interactive.begin(command) {
                        self.run_interactive(job)?;
                    }
                }
            }
        }
        Ok(true)
    }

    fn run_interactive(&self, job: InteractiveJob) -> io::Result<()> {
        self.spawn("action", move |cmd| Received::Interactive(job.run(cmd)))
    }

    fn spawn(
        &self,
        name: &str,
        work: impl FnOnce(&Commands) -> Received + Send + 'static,
    ) -> io::Result<()> {
        let cmd = Arc::clone(&self.cmd);
        let sender = self.sender.clone();
        thread::Builder::new()
            .name(format!("ck-menu-{name}"))
            .spawn(move || {
                let _ = sender.send(work(&cmd));
            })?;
        Ok(())
    }
}

fn action_for<'a>(
    items: &'a [MenuItem],
    id: &str,
    parent: Option<&'a str>,
) -> Option<(Command, Option<&'a str>)> {
    for item in items {
        match item {
            MenuItem::Submenu {
                label,
                items,
                enabled: true,
                ..
            } => {
                if let Some(action) = action_for(items, id, Some(label)) {
                    return Some(action);
                }
            }
            MenuItem::Action {
                command,
                enabled: true,
                ..
            }
            | MenuItem::Check {
                command,
                enabled: true,
                ..
            } if command.id() == id => {
                let command = match command {
                    Command::OpenAlfonso { start_stack } => Command::OpenAlfonso {
                        start_stack: *start_stack,
                    },
                    Command::Module { verb, id } => Command::Module {
                        verb: *verb,
                        id: id.clone(),
                    },
                    Command::Stack(verb) => Command::Stack(*verb),
                    Command::Update => Command::Update,
                    Command::ToggleOpenAtLogin => Command::ToggleOpenAtLogin,
                    Command::Quit => Command::Quit,
                };
                return Some((command, parent));
            }
            _ => (),
        }
    }
    None
}

struct NativeTray {
    tray: TrayIcon,
    /// A click on the icon that opens the menu. On Linux the desktop opens it.
    icon_clicked: mpsc::Receiver<()>,
    menu: Menu,
    view: MenuModel,
    login_check: Option<CheckMenuItem>,
    #[cfg(not(target_os = "macos"))]
    appearance: Theme,
    #[cfg(target_os = "macos")]
    badge: objc2::rc::Retained<macos_badge::BadgeView>,
}

impl NativeTray {
    fn new(view: MenuModel) -> io::Result<Self> {
        let (clicks, icon_clicked) = mpsc::channel();
        // This process has one tray icon, so every event is about it.
        TrayIconEvent::set_event_handler(Some(move |event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left | MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = clicks.send(());
                wake();
            }
        }));
        let menu = Menu::new();
        let login_check = native_menu::fill(&menu, &view.items)?;
        let builder = TrayIconBuilder::new()
            .with_tooltip(TITLE)
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false);
        #[cfg(target_os = "macos")]
        let asset = MacAsset::for_icon(view.icon);
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(asset.template.decode()?);
        #[cfg(not(target_os = "macos"))]
        let appearance = platform::theme();
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(appearance.asset(view.icon).decode()?);
        #[cfg(target_os = "linux")]
        let builder = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
            Some(dir) if dir.is_absolute() && dir.is_dir() => builder.with_temp_dir_path(dir),
            _ => builder,
        };
        let tray = builder.build().map_err(io::Error::other)?;
        #[cfg(target_os = "macos")]
        let badge = {
            let mtm = objc2::MainThreadMarker::new().expect("main thread");
            let button = tray
                .ns_status_item()
                .and_then(|item| item.button(mtm))
                .ok_or_else(|| io::Error::other("missing menu bar button"))?;
            let badge = macos_badge::BadgeView::attach(&button);
            badge.set_png(asset.badge.map(|badge| badge.png().0))?;
            badge
        };
        Ok(Self {
            tray,
            icon_clicked,
            menu,
            view,
            login_check,
            #[cfg(not(target_os = "macos"))]
            appearance,
            #[cfg(target_os = "macos")]
            badge,
        })
    }

    fn menu_requested(&self) -> bool {
        self.icon_clicked.try_iter().count() > 0
    }

    fn show_menu(&self) {
        // The person may have changed the scale since the menu was last open.
        #[cfg(windows)]
        if let Err(error) = native_menu::fit_dots(&self.menu, &self.view.items, platform::dpi()) {
            warn(&format!("the menu's dots don't fit the display: {error}"));
        }
        self.tray.show_menu();
    }

    fn render(&mut self, view: MenuModel) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            let previous = MacAsset::for_icon(self.view.icon);
            let asset = MacAsset::for_icon(view.icon);
            if asset.template != previous.template {
                self.tray
                    .set_icon_templated(Some(asset.template.decode()?))
                    .map_err(io::Error::other)?;
            }
            if asset.badge != previous.badge {
                self.badge.set_png(asset.badge.map(|badge| badge.png().0))?;
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let appearance = platform::theme();
            let asset = appearance.asset(view.icon);
            if asset != self.appearance.asset(self.view.icon) {
                self.tray
                    .set_icon(Some(asset.decode()?))
                    .map_err(io::Error::other)?;
            }
            self.appearance = appearance;
        }

        if self.view.items != view.items {
            // AppIndicator exports one GTK menu; update its children without replacing it.
            for position in (0..self.view.items.len()).rev() {
                self.menu.remove_at(position);
            }
            self.login_check = native_menu::fill(&self.menu, &view.items)?;
        }
        // Native check items toggle on activation even if the login entry write failed.
        if let Some(check) = &self.login_check {
            if let Some(&MenuItem::Check { checked, .. }) = view.items.iter().find(|item| {
                matches!(
                    item,
                    MenuItem::Check {
                        command: Command::ToggleOpenAtLogin,
                        ..
                    }
                )
            }) {
                if check.is_checked() != checked {
                    check.set_checked(checked);
                }
            }
        }
        self.view = view;
        Ok(())
    }
}

#[cfg(any(not(target_os = "macos"), test))]
#[derive(Clone, Copy)]
enum Theme {
    Light,
    Dark,
}

#[derive(Debug, PartialEq, Eq)]
struct Asset(&'static [u8]);

macro_rules! asset {
    ($name:expr) => {
        Asset(include_bytes!(concat!("../assets/", $name, ".png")))
    };
}

#[cfg(any(not(target_os = "macos"), test))]
impl Theme {
    fn asset(self, icon: MenuIcon) -> Asset {
        macro_rules! themed {
            ($name:literal) => {
                match self {
                    Self::Light => asset!(concat!($name, "-light")),
                    Self::Dark => asset!(concat!($name, "-dark")),
                }
            };
        }
        match (icon.base, icon.update_dot) {
            (IconBase::Attention, _) => themed!("attention"),
            (IconBase::Running, true) => themed!("running-update"),
            (IconBase::InTransition, true) => themed!("transition-update"),
            (IconBase::Stopped, true) => themed!("stopped-update"),
            (IconBase::Running, false) => themed!("running"),
            (IconBase::InTransition, false) => themed!("transition"),
            (IconBase::Stopped, false) => themed!("stopped"),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Badge {
    Update,
    Attention,
}

#[cfg(any(target_os = "macos", test))]
impl Badge {
    fn png(self) -> Asset {
        match self {
            Self::Update => asset!("update-mark"),
            Self::Attention => asset!("attention-mark"),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
struct MacAsset {
    template: Asset,
    badge: Option<Badge>,
}

#[cfg(any(target_os = "macos", test))]
impl MacAsset {
    fn for_icon(icon: MenuIcon) -> Self {
        let (template, badge) = match (icon.base, icon.update_dot) {
            (IconBase::Attention, _) => (asset!("running-update-template"), Some(Badge::Attention)),
            (IconBase::Running, true) => (asset!("running-update-template"), Some(Badge::Update)),
            (IconBase::InTransition, true) => {
                (asset!("transition-update-template"), Some(Badge::Update))
            }
            (IconBase::Stopped, true) => (asset!("stopped-update-template"), Some(Badge::Update)),
            (IconBase::Running, false) => (asset!("running-template"), None),
            (IconBase::InTransition, false) => (asset!("transition-template"), None),
            (IconBase::Stopped, false) => (asset!("stopped-template"), None),
        };
        Self { template, badge }
    }
}

impl Asset {
    fn decode(&self) -> io::Result<Icon> {
        let (bytes, frame) = self.rgba()?;
        let scale = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };
        Icon::from_rgba_with_scale(bytes, frame.width, frame.height, scale)
            .map_err(io::Error::other)
    }

    fn rgba(&self) -> io::Result<(Vec<u8>, png::OutputInfo)> {
        let mut reader = png::Decoder::new(io::Cursor::new(self.0))
            .read_info()
            .map_err(io::Error::other)?;
        let mut bytes = vec![
            0;
            reader
                .output_buffer_size()
                .ok_or_else(|| io::Error::other("tray PNG is too large"))?
        ];
        let frame = reader.next_frame(&mut bytes).map_err(io::Error::other)?;
        if frame.color_type != png::ColorType::Rgba || frame.bit_depth != png::BitDepth::Eight {
            return Err(io::Error::other("tray PNG is not 8-bit RGBA"));
        }
        bytes.truncate(frame.buffer_size());
        Ok((bytes, frame))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    use gtk::{gio, glib, prelude::*};

    use super::*;

    const WATCHER: &str = "org.kde.StatusNotifierWatcher";

    type Step = dyn FnMut() -> io::Result<Option<Duration>>;

    struct Timer {
        step: RefCell<Box<Step>>,
        next: RefCell<Option<glib::SourceId>>,
        result: RefCell<io::Result<()>>,
    }

    thread_local! {
        static TIMER: RefCell<Option<Rc<Timer>>> = const { RefCell::new(None) };
    }

    impl Timer {
        fn fire_after(self: &Rc<Self>, delay: Duration) {
            let timer = self.clone();
            let next = glib::timeout_add_local_once(delay, move || {
                timer.next.take();
                timer.fire();
            });
            if let Some(earlier) = self.next.replace(Some(next)) {
                earlier.remove();
            }
        }

        fn fire(self: &Rc<Self>) {
            // A dialog that a step shows runs a nested event loop.
            let Ok(mut step) = self.step.try_borrow_mut() else {
                return;
            };
            match step() {
                Ok(Some(delay)) => self.fire_after(delay),
                exit => {
                    *self.result.borrow_mut() = exit.map(|_| ());
                    gtk::main_quit();
                }
            }
        }
    }

    pub fn wake() {
        // Not the step itself: the caller can be a click that GTK still handles.
        glib::timeout_add_once(Duration::ZERO, || {
            if let Some(timer) = TIMER.with_borrow(Clone::clone) {
                timer.fire_after(Duration::ZERO);
            }
        });
    }

    pub fn run(
        mut step: impl FnMut(Seen) -> io::Result<Option<Duration>> + 'static,
    ) -> io::Result<()> {
        if gtk::init().is_err() {
            warn("No display for the CortexKit menu");
            return Ok(());
        }
        native_menu::show_pictures();
        // tray-icon's backend dlopens these libraries. Check first because its
        // loader panics rather than returning an error when neither is available.
        let Some(_indicator) = ["libayatana-appindicator3.so.1", "libappindicator3.so.1"]
            .into_iter()
            // SAFETY: These are the native libraries used by the GTK3 tray backend.
            .find_map(|name| unsafe { libloading::Library::new(name).ok() })
        else {
            warn("No AppIndicator library for the CortexKit menu");
            return Ok(());
        };

        let ready = Rc::new(Cell::new(false));
        let opened = Arc::new(AtomicBool::new(false));
        let open = Arc::new(AtomicBool::new(false));
        let filter = Rc::new(RefCell::new(None));
        let watch = gio::bus_watch_name(
            gio::BusType::Session,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            {
                let (ready, filter) = (ready.clone(), filter.clone());
                let (opened, open) = (opened.clone(), open.clone());
                move |connection, _, _| {
                    let (opened, open) = (opened.clone(), open.clone());
                    // AppIndicator exports the GTK menu over D-Bus. Observe the shell's
                    // own root-menu open request, not item activation or host registration.
                    let id = connection.add_filter(move |_, message, incoming| {
                        if let Some(shown) = menu_shown(message).filter(|_| incoming) {
                            open.store(shown, Ordering::Relaxed);
                            opened.fetch_or(shown, Ordering::Relaxed);
                            super::wake();
                        }
                        Some(message.clone())
                    });
                    *filter.borrow_mut() = Some((connection.clone(), id));
                    ready.set(true);
                    super::wake();
                }
            },
            {
                let (ready, filter) = (ready.clone(), filter.clone());
                move |_, _| {
                    ready.set(false);
                    if let Some((connection, id)) = filter.borrow_mut().take() {
                        connection.remove_filter(id);
                    }
                }
            },
        );

        let timer = Rc::new(Timer {
            step: RefCell::new(Box::new(move || {
                step(Seen {
                    ready: ready.get(),
                    opened: opened.swap(false, Ordering::Relaxed),
                    open: open.load(Ordering::Relaxed),
                })
            })),
            next: RefCell::default(),
            result: RefCell::new(Ok(())),
        });
        TIMER.set(Some(timer.clone()));
        timer.fire_after(TICK);
        gtk::main();
        TIMER.take();
        if let Some(next) = timer.next.take() {
            next.remove();
        }
        gio::bus_unwatch_name(watch);
        if let Some((connection, id)) = filter.borrow_mut().take() {
            connection.remove_filter(id);
        }
        timer.result.replace(Ok(()))
    }

    /// Whether the message says that the menu itself opens (`true`) or closed.
    fn menu_shown(message: &gio::DBusMessage) -> Option<bool> {
        if message.message_type() != gio::DBusMessageType::MethodCall
            || message.interface().as_deref() != Some("com.canonical.dbusmenu")
        {
            return None;
        }
        let body = message.body()?;
        match message.member().as_deref()? {
            "AboutToShow" => (body.get::<(i32,)>()? == (0,)).then_some(true),
            "Event" => {
                let (id, event, _, _) = body.get::<(i32, String, glib::Variant, u32)>()?;
                match event.as_str() {
                    "opened" if id == 0 => Some(true),
                    "closed" if id == 0 => Some(false),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    #[cfg(test)]
    #[test]
    fn app_menu_open_is_the_shells_request_for_the_root_menu() {
        use glib::variant::ToVariant;
        let shown = |interface, method, body: glib::Variant| {
            let message =
                gio::DBusMessage::new_method_call(None, "/tray/Menu", Some(interface), method);
            message.set_body(&body);
            menu_shown(&message)
        };
        let menu = "com.canonical.dbusmenu";
        let event = |id: i32, name: &str| {
            let body = (id, name, 0i32.to_variant(), 1u32).to_variant();
            shown(menu, "Event", body)
        };
        assert_eq!(shown(menu, "AboutToShow", (0i32,).to_variant()), Some(true));
        assert_eq!(shown(menu, "AboutToShow", (12i32,).to_variant()), None);
        assert_eq!(event(0, "opened"), Some(true));
        assert_eq!(event(0, "closed"), Some(false));
        assert_eq!(event(12, "closed"), None);
        assert_eq!(event(0, "clicked"), None);
        assert_eq!(
            shown("other.interface", "AboutToShow", (0i32,).to_variant()),
            None
        );
    }

    /// GNOME draws its top bar dark, whichever look the windows have.
    fn bar_is_always_dark(desktop: Option<&str>) -> bool {
        desktop.is_some_and(|names| names.split(':').any(|name| name == "GNOME"))
    }

    #[cfg(test)]
    #[test]
    fn app_icon_is_light_on_gnomes_bar_in_the_light_look_too() {
        for (desktop, dark) in [
            (Some("ubuntu:GNOME"), true),
            (Some("GNOME"), true),
            (Some("KDE"), false),
            (Some("X-Cinnamon"), false),
            (None, false),
        ] {
            assert_eq!(bar_is_always_dark(desktop), dark, "{desktop:?}");
        }
    }

    pub fn theme() -> Theme {
        if bar_is_always_dark(std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref()) {
            return Theme::Dark;
        }
        if gtk::Settings::default().is_some_and(|settings| {
            settings.is_gtk_application_prefer_dark_theme()
                || settings
                    .gtk_theme_name()
                    .is_some_and(|name| name.to_ascii_lowercase().contains("dark"))
        }) {
            Theme::Dark
        } else {
            Theme::Light
        }
    }

    pub fn confirm(prompt: &commands::Confirmation) -> bool {
        let dialog = gtk::MessageDialog::new(
            None::<&gtk::Window>,
            gtk::DialogFlags::MODAL,
            gtk::MessageType::Question,
            gtk::ButtonsType::None,
            &prompt.text,
        );
        dialog.set_title(TITLE);
        dialog.add_button(prompt.cancel, gtk::ResponseType::Cancel);
        dialog.add_button(prompt.confirm, gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Cancel);
        let accepted = dialog.run() == gtk::ResponseType::Accept;
        dialog.close();
        accepted
    }

    pub fn show_error(message: &str) {
        let dialog = gtk::MessageDialog::new(
            None::<&gtk::Window>,
            gtk::DialogFlags::MODAL,
            gtk::MessageType::Error,
            gtk::ButtonsType::Ok,
            message,
        );
        dialog.set_title(TITLE);
        dialog.run();
        dialog.close();
    }
}

#[cfg(target_os = "macos")]
mod dialogs {
    use super::*;
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};

    pub fn confirm(prompt: &commands::Confirmation) -> bool {
        MessageDialog::new()
            .set_title(TITLE)
            .set_description(&prompt.text)
            .set_buttons(MessageButtons::OkCancelCustom(
                prompt.confirm.into(),
                prompt.cancel.into(),
            ))
            .show()
            == MessageDialogResult::Custom(prompt.confirm.into())
    }

    pub fn show_error(message: &str) {
        MessageDialog::new()
            .set_title(TITLE)
            .set_description(message)
            .set_level(MessageLevel::Error)
            .show();
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::{cell::RefCell, ptr::NonNull, rc::Rc};

    use block2::RcBlock;
    use objc2::{rc::Retained, MainThreadMarker};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
        NSScreen,
    };
    use objc2_foundation::{
        NSDate, NSOperationQueue, NSPoint, NSRunLoop, NSRunLoopCommonModes, NSTimer,
    };

    pub use super::dialogs::{confirm, show_error};
    use super::*;

    thread_local! {
        static TIMER: RefCell<Option<Retained<NSTimer>>> = const { RefCell::new(None) };
    }

    fn fire_after(timer: &NSTimer, delay: Duration) {
        let delay = delay.as_secs_f64();
        // Lets macOS join this wake-up with others.
        timer.setTolerance(delay / 4.0);
        timer.setFireDate(&NSDate::dateWithTimeIntervalSinceNow(delay));
    }

    pub fn wake() {
        let fire = RcBlock::new(|| {
            TIMER.with_borrow(|timer| {
                if let Some(timer) = timer {
                    fire_after(timer, Duration::ZERO);
                }
            });
        });
        // SAFETY: The block holds nothing. The main queue runs it on the main thread,
        // which has the timer.
        unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&fire) };
    }

    pub fn run(step: impl FnMut(Seen) -> io::Result<Option<Duration>> + 'static) -> io::Result<()> {
        let mtm = MainThreadMarker::new()
            .ok_or_else(|| io::Error::other("menu needs the main thread"))?;
        let app = NSApplication::sharedApplication(mtm);
        if NSScreen::screens(mtm).count() == 0 {
            warn("No display for the CortexKit menu");
            return Ok(());
        }
        // In its app the menu has this policy already, from `LSUIElement`, and then
        // macOS answers "no" to the change. So look at the policy, not at the answer.
        let menu_only = NSApplicationActivationPolicy::Accessory;
        app.setActivationPolicy(menu_only);
        if app.activationPolicy() != menu_only {
            return Err(io::Error::other(
                "could not configure the menu-only activation policy",
            ));
        }
        let step = RefCell::new(step);
        let result = Rc::new(RefCell::new(Ok(())));
        let tick = RcBlock::new({
            let result = result.clone();
            let app = app.clone();
            move |timer: NonNull<NSTimer>| {
                // Tracking a menu or modal dialog can run a nested event loop.
                let Ok(mut step) = step.try_borrow_mut() else {
                    return;
                };
                // SAFETY: AppKit supplied this timer to its main-thread callback.
                let timer = unsafe { timer.as_ref() };
                let seen = Seen {
                    ready: true,
                    ..Seen::default()
                };
                match step(seen) {
                    Ok(Some(delay)) => fire_after(timer, delay),
                    exit => {
                        *result.borrow_mut() = exit.map(|_| ());
                        timer.invalidate();
                        app.stop(None);
                        // stop() takes effect after AppKit dispatches its next event.
                        if let Some(event) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                            NSEventType::ApplicationDefined, NSPoint::new(0.0, 0.0),
                            NSEventModifierFlags::empty(), 0.0, 0, None, 0, 0, 0,
                        ) {
                            app.postEvent_atStart(&event, false);
                        }
                    }
                }
            }
        });
        // SAFETY: Only the main run loop invokes the block. The timer never moves
        // between run loops and is invalidated before the captured session is dropped.
        let timer = unsafe {
            let timer =
                NSTimer::timerWithTimeInterval_repeats_block(IDLE_TICK.as_secs_f64(), true, &tick);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            timer
        };
        fire_after(&timer, TICK);
        TIMER.set(Some(timer.clone()));
        app.run();
        TIMER.take();
        timer.invalidate();
        result.replace(Ok(()))
    }
}

#[cfg(windows)]
mod platform {
    use std::{cell::RefCell, ptr::null_mut, sync::atomic::AtomicU32};

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY},
        System::Threading::GetCurrentThreadId,
        UI::HiDpi::{
            GetDpiForMonitor, SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
        },
        UI::WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetMessageW, GetSystemMetrics, KillTimer,
            MessageBoxW, PostThreadMessageW, SetDlgItemTextW, SetTimer, SetWindowsHookExW,
            TranslateMessage, UnhookWindowsHookEx, HCBT_ACTIVATE, IDCANCEL, IDOK, MB_DEFBUTTON2,
            MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND, MSG, SM_CMONITORS,
            WH_CBT, WM_APP, WM_TIMER,
        },
    };
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    use super::*;

    struct ButtonLabels {
        stop: Vec<u16>,
        cancel: Vec<u16>,
    }

    thread_local! {
        static BUTTONS: RefCell<Option<ButtonLabels>> = const { RefCell::new(None) };
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16()
            .map(|ch| if ch == 0 { 0xfffd } else { ch })
            .chain(Some(0))
            .collect()
    }

    unsafe extern "system" fn label_confirmation(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // MessageBoxW's controls are ready when it receives its activation. Only
        // the calling UI thread is hooked and the labels are consumed once.
        if code == HCBT_ACTIVATE as i32 {
            if let Some(ButtonLabels { stop, cancel }) = BUTTONS.take() {
                let dialog = wparam as HWND;
                // SAFETY: WH_CBT supplies the activated HWND. Both strings are NUL-terminated.
                unsafe {
                    SetDlgItemTextW(dialog, IDOK, stop.as_ptr());
                    SetDlgItemTextW(dialog, IDCANCEL, cancel.as_ptr());
                }
            }
        }
        // SAFETY: Pass the original callback parameters through to the next hook.
        unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }

    pub fn confirm(prompt: &commands::Confirmation) -> bool {
        BUTTONS.set(Some(ButtonLabels {
            stop: wide(prompt.confirm),
            cancel: wide(prompt.cancel),
        }));
        // SAFETY: This UI-thread-only hook runs only during the synchronous message box.
        let hook = unsafe {
            SetWindowsHookExW(
                WH_CBT,
                Some(label_confirmation),
                null_mut(),
                GetCurrentThreadId(),
            )
        };
        if hook.is_null() {
            BUTTONS.take();
            warn("Could not prepare the native stop confirmation");
            return false;
        }
        let pressed = message_box(&prompt.text, MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2);
        // SAFETY: The hook belongs to this thread and the modal call has finished.
        unsafe { UnhookWindowsHookEx(hook) };
        BUTTONS.take();
        pressed == IDOK
    }

    pub fn show_error(message: &str) {
        message_box(message, MB_OK | MB_ICONERROR);
    }

    fn message_box(message: &str, flags: u32) -> i32 {
        // SAFETY: The UTF-16 strings live through the synchronous call and have trailing NULs.
        unsafe {
            MessageBoxW(
                null_mut(),
                wide(message).as_ptr(),
                wide(TITLE).as_ptr(),
                flags | MB_SETFOREGROUND,
            )
        }
    }

    /// The thread that runs the event loop.
    static LOOP: AtomicU32 = AtomicU32::new(0);

    pub fn wake() {
        // SAFETY: The message carries no pointer. Without a loop the call only fails.
        unsafe { PostThreadMessageW(LOOP.load(Ordering::SeqCst), WM_APP, 0, 0) };
    }

    pub fn run(mut step: impl FnMut(Seen) -> io::Result<Option<Duration>>) -> io::Result<()> {
        // For a program that doesn't say that it handles the display's scale itself,
        // Windows draws the menu and the dialogs at 100 % and stretches the picture,
        // which blurs the letters. This has to come before the first window. The
        // resources from the build script have no place for the same entry in a manifest.
        // Where Windows has settled the scale for the program already, as for every one
        // that a service starts, this thread can still choose. All windows are its own.
        // SAFETY: The value is one of the constants that Windows defines for these calls.
        let own_scale = unsafe {
            let scale = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
            SetProcessDpiAwarenessContext(scale) != 0
                || !SetThreadDpiAwarenessContext(scale).is_null()
        };
        if !own_scale {
            warn("the menu may look blurred: Windows keeps its scale for this program");
        }
        // SAFETY: The metric has no pointer arguments or caller-owned state.
        if unsafe { GetSystemMetrics(SM_CMONITORS) } == 0 {
            warn("No display for the CortexKit menu");
            return Ok(());
        }
        // SAFETY: The call has no arguments and cannot fail.
        LOOP.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
        // SAFETY: A null HWND creates a thread timer in the current thread's queue.
        let mut timer = unsafe { SetTimer(null_mut(), 0, TICK.as_millis() as u32, None) };
        if timer == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = loop {
            let mut message = MSG::default();
            // SAFETY: MSG is writable. Null HWND listens to the entire current thread queue.
            let status = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if status < 0 {
                break Err(io::Error::last_os_error());
            }
            if status == 0 {
                break Ok(());
            }
            let fired = message.message == WM_TIMER && message.wParam == timer;
            if message.hwnd.is_null() && (fired || message.message == WM_APP) {
                let seen = Seen {
                    ready: true,
                    ..Seen::default()
                };
                let delay = match step(seen) {
                    Ok(Some(delay)) => delay,
                    exit => break exit.map(|_| ()),
                };
                // SAFETY: The timer belongs to this thread. SetTimer replaces it and
                // returns its id, or else a new timer's, and then the old one goes.
                unsafe {
                    let next = SetTimer(null_mut(), timer, delay.as_millis() as u32, None);
                    if next == 0 {
                        break Err(io::Error::last_os_error());
                    }
                    if next != timer {
                        KillTimer(null_mut(), timer);
                        timer = next;
                    }
                }
            } else {
                // SAFETY: GetMessageW initialized this message before dispatch.
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        };
        // SAFETY: The timer was allocated for this thread and is no longer needed.
        unsafe { KillTimer(null_mut(), timer) };
        result
    }

    /// The dots per inch of the main display, which is the one with the tray.
    pub fn dpi() -> u32 {
        let (mut across, mut down) = (0, 0);
        // SAFETY: Both numbers are writable. Windows always has a main display to name.
        let result = unsafe {
            GetDpiForMonitor(
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
                MDT_EFFECTIVE_DPI,
                &mut across,
                &mut down,
            )
        };
        if result == 0 {
            across
        } else {
            96
        }
    }

    #[cfg(test)]
    #[test]
    fn app_draws_at_the_scale_of_the_display_from_its_first_window() {
        use windows_sys::Win32::UI::HiDpi::{
            AreDpiAwarenessContextsEqual, GetThreadDpiAwarenessContext,
        };
        // SAFETY: Neither call takes a pointer to anything.
        let own_scale = || unsafe {
            AreDpiAwarenessContextsEqual(
                GetThreadDpiAwarenessContext(),
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            ) != 0
        };
        // Don't ask for it before `run`. The first question about a program's scaling
        // settles it, and Windows then refuses the change.
        // The first step makes the tray's window. Without a display there is none.
        let mut at_first_step = None;
        run(|_| {
            at_first_step = Some(own_scale());
            Ok(None)
        })
        .unwrap();
        assert!(at_first_step.unwrap_or_else(own_scale));
    }

    pub fn theme() -> Theme {
        let light = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
            .and_then(|key| key.get_value::<u32, _>("SystemUsesLightTheme"))
            .unwrap_or(1);
        if light == 0 {
            Theme::Dark
        } else {
            Theme::Light
        }
    }
}

fn read_login(paths: &UserPaths) -> bool {
    paths.login_entry.present().unwrap_or_else(|error| {
        warn(&format!("could not read Open at login: {error}"));
        false
    })
}

fn view(
    refresh: &Refresh,
    interactive: &Interactive,
    updates: &Updates,
    login: bool,
    now: Instant,
) -> MenuModel {
    model::build_menu(MenuInput {
        status: refresh.status(now),
        modules: refresh.modules(),
        update: updates.state(),
        pending: interactive.pending(),
        login_entry_present: login,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Verb;

    #[cfg(target_os = "linux")]
    #[test]
    fn app_without_watcher_does_not_initialize_the_tray_or_schedule_workers() {
        let home = tempfile::tempdir().unwrap();
        let paths = UserPaths::from_home(home.path(), None, None).unwrap();
        let instance = Instance::acquire(&paths.lock_path()).unwrap().unwrap();
        let mut session = Session {
            app: None,
            paths,
            instance,
        };
        for opened in [false, true] {
            let seen = Seen {
                opened,
                ..Seen::default()
            };
            assert_eq!(session.step(seen).unwrap(), Some(IDLE_TICK));
        }
        assert!(session.app.is_none());
        assert!(!session.paths.state_path().exists());
    }

    #[test]
    fn app_steps_quickly_only_while_the_menu_is_open_or_work_runs() {
        assert_eq!(pace(false, false), Duration::from_secs(1));
        for (menu_open, busy) in [(true, false), (false, true), (true, true)] {
            assert_eq!(pace(menu_open, busy), Duration::from_millis(100));
        }
    }

    #[test]
    fn app_nested_stop_uses_the_module_id_and_the_displayed_label() {
        let stop = MenuItem::Action {
            label: "Stop…".into(),
            command: Command::Module {
                verb: Verb::Stop,
                id: "local:module".into(),
            },
            enabled: true,
        };
        let module = MenuItem::Submenu {
            label: "Module & Tools".into(),
            dot: None,
            items: vec![stop],
            enabled: true,
        };
        let mut items = [MenuItem::Submenu {
            label: "Modules".into(),
            dot: None,
            items: vec![module],
            enabled: true,
        }];
        let (command, label) = action_for(&items, "module:stop:local:module", None).unwrap();
        assert_eq!(
            command,
            Command::Module {
                verb: Verb::Stop,
                id: "local:module".into()
            }
        );
        assert_eq!(label, Some("Module & Tools"));
        assert!(action_for(&items, "module:stop:Module & Tools", None).is_none());

        if let MenuItem::Submenu { enabled, .. } = &mut items[0] {
            *enabled = false;
        }
        assert!(action_for(&items, "module:stop:local:module", None).is_none());
    }

    #[test]
    fn app_disabled_action_cannot_dispatch() {
        let items = [MenuItem::Action {
            label: "Stop CortexKit…".into(),
            command: Command::Stack(Verb::Stop),
            enabled: false,
        }];
        assert!(action_for(&items, "stack:stop", None).is_none());
    }

    #[test]
    fn app_assets_resolve_every_state_with_macos_templates_and_separate_badges() {
        for (base, plain, marked, opacity) in [
            (
                IconBase::Running,
                asset!("running-template"),
                asset!("running-update-template"),
                255,
            ),
            (
                IconBase::InTransition,
                asset!("transition-template"),
                asset!("transition-update-template"),
                178,
            ),
            (
                IconBase::Stopped,
                asset!("stopped-template"),
                asset!("stopped-update-template"),
                102,
            ),
            (
                IconBase::Attention,
                asset!("running-update-template"),
                asset!("running-update-template"),
                255,
            ),
        ] {
            for update_dot in [false, true] {
                let icon = MenuIcon { base, update_dot };
                let expected_badge = if base == IconBase::Attention {
                    Some(Badge::Attention)
                } else {
                    update_dot.then_some(Badge::Update)
                };
                let mac = MacAsset::for_icon(icon);
                assert_eq!(mac.badge, expected_badge);
                assert_eq!(&mac.template, if update_dot { &marked } else { &plain });
                mac.template.decode().unwrap();
                let (pixels, frame) = mac.template.rgba().unwrap();
                let (pixels, []) = pixels.as_chunks::<4>() else {
                    panic!("incomplete RGBA pixel");
                };
                assert_eq!((frame.width, frame.height), (36, 36));
                assert!(pixels.iter().all(|p| p[3] == 0 || p[..3] == [0; 3]));
                assert_eq!(pixels.iter().map(|p| p[3]).max(), Some(opacity));

                let mark_color = expected_badge.map(|badge| match badge {
                    Badge::Update => [49, 133, 239, 255],
                    Badge::Attention => [231, 154, 0, 255],
                });
                if let Some(badge) = mac.badge {
                    let (mark, frame) = badge.png().rgba().unwrap();
                    assert_eq!((frame.width, frame.height), (36, 36));
                    let center = 7 * 36 + 28;
                    assert_eq!(mark.as_chunks::<4>().0[center], mark_color.unwrap());
                    assert_eq!(pixels[center][3], 0);
                }

                for (theme, ink) in [(Theme::Light, 0), (Theme::Dark, 255)] {
                    let asset = theme.asset(icon);
                    asset.decode().unwrap();
                    let (pixels, frame) = asset.rgba().unwrap();
                    assert_eq!((frame.width, frame.height), (32, 32));
                    let (pixels, []) = pixels.as_chunks::<4>() else {
                        panic!("incomplete RGBA pixel");
                    };
                    assert!(pixels.contains(&[ink, ink, ink, opacity]));
                    let mut colors = pixels.iter().filter(|p| p[3] == 255);
                    assert_eq!(colors.any(|p| p[..3] != [ink; 3]), mark_color.is_some());
                    if let Some(mark_color) = mark_color {
                        assert!(pixels.contains(&mark_color));
                    }
                }
            }
        }
    }
}
