//! Windowless desktop integration. Only the native event thread owns the tray.

use std::{
    io,
    path::PathBuf,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant, SystemTime},
};

use muda::{
    CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem as NativeItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::{
    commands::{self, Commands, Finished, Interactive, InteractiveJob},
    instance::Instance,
    model::{self, Command, IconBase, MenuIcon, MenuInput, MenuItem, MenuModel},
    paths::UserPaths,
    refresh::{Refresh, RefreshResult},
    updates::{UpdateResult, Updates},
};

const TICK: Duration = Duration::from_millis(100);
const TITLE: &str = "CortexKit";

fn warn(message: &str) {
    tracing::warn!(target: "ck_menu", "{message}");
}

pub fn run(paths: UserPaths, instance: Instance) -> io::Result<()> {
    if let Err(error) = cortexkit_log::init(cortexkit_log::Config::for_module("ck-menu")) {
        eprintln!("ck-menu: could not initialize logging: {error}");
    }
    let mut session = Session {
        app: None,
        paths,
        instance,
    };
    platform::run(move |ready, opened| session.step(ready, opened))
        .inspect_err(|error| warn(&format!("menu event loop failed: {error}")))
}

struct Session {
    // Drop the tray before the lock even if the native event loop fails.
    app: Option<App>,
    paths: UserPaths,
    instance: Instance,
}

impl Session {
    fn step(&mut self, ready: bool, opened: bool) -> io::Result<bool> {
        if self.instance.quit_requested()? {
            // Drop the tray while its GUI thread still owns it and before releasing the lock.
            self.app = None;
            return Ok(false);
        }
        if !ready {
            return Ok(true);
        }
        if self.app.is_none() {
            self.app = Some(App::new(&self.paths)?);
        }
        let keep_running = self
            .app
            .as_mut()
            .expect("tray initialized")
            .step(&self.paths, opened)?;
        if !keep_running {
            self.app = None;
        }
        Ok(keep_running)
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
        let (sender, receiver) = mpsc::channel();
        Ok(Self {
            tray,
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

    fn step(&mut self, paths: &UserPaths, opened: bool) -> io::Result<bool> {
        let show_menu = self.tray.menu_requested();
        let menu_opened = opened || show_menu;
        for event in MenuEvent::receiver().try_iter() {
            if !self.activate(paths, &event.id)? {
                return Ok(false);
            }
        }
        let now = Instant::now();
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

        if let Some(job) = self.refresh.tick(now, self.interactive.pending()) {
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
            self.tray.tray.show_menu();
        }
        Ok(true)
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
    menu: Menu,
    view: MenuModel,
    login_check: Option<CheckMenuItem>,
    appearance: Theme,
}

impl NativeTray {
    fn new(view: MenuModel) -> io::Result<Self> {
        let menu = Menu::new();
        let login_check = fill_menu(&view.items, &|item| menu.append(item))?;
        let appearance = platform::theme();
        let asset = appearance.asset(view.icon, cfg!(target_os = "macos"));
        let builder = TrayIconBuilder::new()
            .with_tooltip(TITLE)
            .with_menu(Box::new(menu.clone()))
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(false);
        let icon = asset.decode()?;
        #[cfg(target_os = "macos")]
        let builder = if asset.template {
            builder.with_icon_templated(icon)
        } else {
            builder.with_icon(icon)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon);
        #[cfg(target_os = "linux")]
        let builder = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
            Some(dir) if dir.is_absolute() && dir.is_dir() => builder.with_temp_dir_path(dir),
            _ => builder,
        };
        let tray = builder.build().map_err(io::Error::other)?;
        Ok(Self {
            tray,
            menu,
            view,
            login_check,
            appearance,
        })
    }

    fn menu_requested(&self) -> bool {
        #[cfg(target_os = "linux")]
        return false;
        #[cfg(not(target_os = "linux"))]
        {
            use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
            let mut opened = false;
            for event in TrayIconEvent::receiver().try_iter() {
                opened |= matches!(event, TrayIconEvent::Click { ref id, button: MouseButton::Left | MouseButton::Right, button_state: MouseButtonState::Up, .. }
                    if id == self.tray.id());
            }
            opened
        }
    }

    fn render(&mut self, view: MenuModel) -> io::Result<()> {
        let appearance = platform::theme();
        let mac = cfg!(target_os = "macos");
        let asset = appearance.asset(view.icon, mac);
        if asset != self.appearance.asset(self.view.icon, mac) {
            let icon = Some(asset.decode()?);
            #[cfg(target_os = "macos")]
            let result = if asset.template {
                self.tray.set_icon_templated(icon)
            } else {
                self.tray.set_icon(icon)
            };
            #[cfg(not(target_os = "macos"))]
            let result = self.tray.set_icon(icon);
            result.map_err(io::Error::other)?;
        }
        self.appearance = appearance;

        if self.view.items != view.items {
            // AppIndicator exports one GTK menu; update its children without replacing it.
            for position in (0..self.view.items.len()).rev() {
                self.menu.remove_at(position);
            }
            self.login_check = fill_menu(&view.items, &|item| self.menu.append(item))?;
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

fn fill_menu(
    items: &[MenuItem],
    append: &dyn Fn(&dyn IsMenuItem) -> muda::Result<()>,
) -> io::Result<Option<CheckMenuItem>> {
    let mut login_check = None;
    for item in items {
        match item {
            MenuItem::Text(label) => append(&NativeItem::new(menu_label(label), false, None)),
            MenuItem::Separator => append(&PredefinedMenuItem::separator()),
            MenuItem::Action {
                label,
                command,
                enabled,
            } => append(&NativeItem::with_id(
                command.id().into_owned(),
                menu_label(label),
                *enabled,
                None,
            )),
            MenuItem::Submenu {
                label,
                items,
                enabled,
            } => {
                let submenu = Submenu::new(menu_label(label), *enabled);
                fill_menu(items, &|item| submenu.append(item))?;
                append(&submenu)
            }
            MenuItem::Check {
                label,
                command,
                checked,
                enabled,
            } => {
                let item = CheckMenuItem::with_id(
                    command.id().into_owned(),
                    menu_label(label),
                    *enabled,
                    *checked,
                    None,
                );
                append(&item).map_err(io::Error::other)?;
                if *command == Command::ToggleOpenAtLogin {
                    login_check = Some(item);
                }
                Ok(())
            }
        }
        .map_err(io::Error::other)?;
    }
    Ok(login_check)
}

fn menu_label(label: &str) -> String {
    // Muda interprets '&' as a mnemonic marker, not as literal label text.
    label.replace('&', "&&")
}

#[derive(Clone, Copy)]
enum Theme {
    Light,
    Dark,
}

#[derive(PartialEq, Eq)]
struct Asset {
    png: &'static [u8],
    template: bool,
}

impl Theme {
    fn asset(self, icon: MenuIcon, mac: bool) -> Asset {
        macro_rules! png {
            ($name:expr) => {
                include_bytes!(concat!("../assets/", $name, ".png"))
            };
        }
        macro_rules! themed {
            ($name:literal) => {
                Asset {
                    png: match self {
                        Self::Light => png!(concat!($name, "-light")),
                        Self::Dark => png!(concat!($name, "-dark")),
                    },
                    template: false,
                }
            };
        }
        macro_rules! plain {
            ($name:literal) => {
                if mac {
                    Asset {
                        png: png!(concat!($name, "-template")),
                        template: true,
                    }
                } else {
                    themed!($name)
                }
            };
        }
        match (icon.base, icon.update_dot) {
            (IconBase::Attention, _) => themed!("attention"),
            (IconBase::Running, true) => themed!("running-update"),
            (IconBase::InTransition, true) => themed!("transition-update"),
            (IconBase::Stopped, true) => themed!("stopped-update"),
            (IconBase::Running, false) => plain!("running"),
            (IconBase::InTransition, false) => plain!("transition"),
            (IconBase::Stopped, false) => plain!("stopped"),
        }
    }
}

impl Asset {
    fn decode(&self) -> io::Result<Icon> {
        let mut reader = png::Decoder::new(io::Cursor::new(self.png))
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
        let scale = if cfg!(target_os = "macos") { 2.0 } else { 1.0 };
        Icon::from_rgba_with_scale(bytes, frame.width, frame.height, scale)
            .map_err(io::Error::other)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::atomic::{AtomicBool, Ordering},
    };

    use gtk::{gio, glib, prelude::*};

    use super::*;

    const WATCHER: &str = "org.kde.StatusNotifierWatcher";

    pub fn run(mut step: impl FnMut(bool, bool) -> io::Result<bool> + 'static) -> io::Result<()> {
        if gtk::init().is_err() {
            warn("No display for the CortexKit menu");
            return Ok(());
        }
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
        let filter = Rc::new(RefCell::new(None));
        let watch = gio::bus_watch_name(
            gio::BusType::Session,
            WATCHER,
            gio::BusNameWatcherFlags::NONE,
            {
                let (ready, opened, filter) = (ready.clone(), opened.clone(), filter.clone());
                move |connection, _, _| {
                    let opened = opened.clone();
                    // AppIndicator exports the GTK menu over D-Bus. Observe the shell's
                    // own root-menu open request, not item activation or host registration.
                    let id = connection.add_filter(move |_, message, incoming| {
                        if incoming && menu_open_request(message) {
                            opened.store(true, Ordering::Relaxed);
                        }
                        Some(message.clone())
                    });
                    *filter.borrow_mut() = Some((connection.clone(), id));
                    ready.set(true);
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

        let result = Rc::new(RefCell::new(Ok(())));
        glib::timeout_add_local(TICK, {
            let result = result.clone();
            move || match step(ready.get(), opened.swap(false, Ordering::Relaxed)) {
                Ok(true) => glib::ControlFlow::Continue,
                exit => {
                    *result.borrow_mut() = exit.map(|_| ());
                    gtk::main_quit();
                    glib::ControlFlow::Break
                }
            }
        });
        gtk::main();
        gio::bus_unwatch_name(watch);
        if let Some((connection, id)) = filter.borrow_mut().take() {
            connection.remove_filter(id);
        }
        result.replace(Ok(()))
    }

    fn menu_open_request(message: &gio::DBusMessage) -> bool {
        if message.message_type() != gio::DBusMessageType::MethodCall
            || message.interface().as_deref() != Some("com.canonical.dbusmenu")
        {
            return false;
        }
        let Some(body) = message.body() else {
            return false;
        };
        match message.member().as_deref() {
            Some("AboutToShow") => body.get::<(i32,)>() == Some((0,)),
            Some("Event") => body
                .get::<(i32, String, glib::Variant, u32)>()
                .is_some_and(|(id, event, _, _)| id == 0 && event == "opened"),
            _ => false,
        }
    }

    #[cfg(test)]
    #[test]
    fn app_menu_open_is_the_shells_request_for_the_root_menu() {
        use glib::variant::ToVariant;
        let open = |interface, method, body: glib::Variant| {
            let message =
                gio::DBusMessage::new_method_call(None, "/tray/Menu", Some(interface), method);
            message.set_body(&body);
            menu_open_request(&message)
        };
        let menu = "com.canonical.dbusmenu";
        assert!(open(menu, "AboutToShow", (0i32,).to_variant()));
        assert!(!open(menu, "AboutToShow", (12i32,).to_variant()));
        assert!(open(
            menu,
            "Event",
            (0i32, "opened", 0i32.to_variant(), 1u32).to_variant()
        ));
        assert!(!open(
            menu,
            "Event",
            (0i32, "clicked", 0i32.to_variant(), 1u32).to_variant()
        ));
        assert!(!open(
            "other.interface",
            "AboutToShow",
            (0i32,).to_variant()
        ));
    }

    pub fn theme() -> Theme {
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
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
        NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType, NSScreen,
    };
    use objc2_foundation::{NSArray, NSPoint, NSRunLoop, NSRunLoopCommonModes, NSTimer};

    pub use super::dialogs::{confirm, show_error};
    use super::*;

    pub fn run(step: impl FnMut(bool, bool) -> io::Result<bool> + 'static) -> io::Result<()> {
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
                if let exit @ (Ok(false) | Err(_)) = step(true, false) {
                    *result.borrow_mut() = exit.map(|_| ());
                    // SAFETY: AppKit supplied this timer to its main-thread callback.
                    unsafe { timer.as_ref().invalidate() };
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
        });
        // SAFETY: Only the main run loop invokes the block. The timer never moves
        // between run loops and is invalidated before the captured session is dropped.
        let timer = unsafe {
            let timer =
                NSTimer::timerWithTimeInterval_repeats_block(TICK.as_secs_f64(), true, &tick);
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            timer
        };
        app.run();
        timer.invalidate();
        result.replace(Ok(()))
    }

    pub fn theme() -> Theme {
        let app = NSApplication::sharedApplication(MainThreadMarker::new().expect("main thread"));
        // SAFETY: AppKit exports these immutable appearance name constants.
        let (dark, light) = unsafe { (NSAppearanceNameDarkAqua, NSAppearanceNameAqua) };
        let names = NSArray::from_slice(&[dark, light]);
        if app
            .effectiveAppearance()
            .bestMatchFromAppearancesWithNames(&names)
            .as_deref()
            == Some(dark)
        {
            Theme::Dark
        } else {
            Theme::Light
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::{cell::RefCell, ptr::null_mut};

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CallNextHookEx, DispatchMessageW, GetMessageW, GetSystemMetrics, KillTimer,
            MessageBoxW, SetDlgItemTextW, SetTimer, SetWindowsHookExW, TranslateMessage,
            UnhookWindowsHookEx, HCBT_ACTIVATE, IDCANCEL, IDOK, MB_DEFBUTTON2, MB_ICONERROR,
            MB_ICONQUESTION, MB_OK, MB_OKCANCEL, MB_SETFOREGROUND, MSG, SM_CMONITORS, WH_CBT,
            WM_TIMER,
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

    pub fn run(mut step: impl FnMut(bool, bool) -> io::Result<bool>) -> io::Result<()> {
        // SAFETY: The metric has no pointer arguments or caller-owned state.
        if unsafe { GetSystemMetrics(SM_CMONITORS) } == 0 {
            warn("No display for the CortexKit menu");
            return Ok(());
        }
        // SAFETY: A null HWND creates a thread timer in the current thread's queue.
        let timer = unsafe { SetTimer(null_mut(), 0, TICK.as_millis() as u32, None) };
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
            if message.hwnd.is_null() && message.message == WM_TIMER && message.wParam == timer {
                match step(true, false) {
                    Ok(true) => (),
                    exit => break exit.map(|_| ()),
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
        assert!(session.step(false, false).unwrap());
        assert!(session.step(false, true).unwrap());
        assert!(session.app.is_none());
        assert!(!session.paths.state_path().exists());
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
            items: vec![stop],
            enabled: true,
        };
        let mut items = [MenuItem::Submenu {
            label: "Modules".into(),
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
    fn app_assets_resolve_every_state_and_use_templates_only_for_plain_macos_icons() {
        let mut unique = std::collections::HashSet::new();
        for base in [
            IconBase::Running,
            IconBase::InTransition,
            IconBase::Stopped,
            IconBase::Attention,
        ] {
            for update_dot in [false, true] {
                let icon = MenuIcon { base, update_dot };
                for theme in [Theme::Light, Theme::Dark] {
                    for mac in [false, true] {
                        let asset = theme.asset(icon, mac);
                        assert_eq!(
                            asset.template,
                            mac && !update_dot && base != IconBase::Attention
                        );
                        if unique.insert(asset.png) {
                            asset.decode().unwrap();
                        }
                        if base == IconBase::Attention {
                            assert!(
                                asset
                                    == theme.asset(
                                        MenuIcon {
                                            base,
                                            update_dot: !update_dot
                                        },
                                        mac
                                    )
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(unique.len(), 17);
    }
}
