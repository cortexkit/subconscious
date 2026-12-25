//! Headless entry points used by setup, upgrade and teardown.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Map, Value};

use crate::{
    instance::{self, platform::Endpoint, Instance, QUIT_TIMEOUT},
    login_entry::{ignore_missing, write_atomic},
    paths::UserPaths,
};

const LOGIN_INITIALIZED: &str = "login_initialized";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Menu,
    Version,
    LoginOn,
    LoginOff,
    LoginInit,
    Quit,
    Forget,
}

#[derive(Debug)]
pub struct Failure {
    pub exit: u8,
    pub reason: String,
}

/// Dispatch headless controls or hand an acquired instance to the menu loop.
/// The version probe does not even need a home directory.
pub fn run(
    args: impl IntoIterator<Item = OsString>,
    mut out: impl Write,
    menu: impl FnOnce(UserPaths, Instance) -> io::Result<()>,
) -> Result<(), Failure> {
    let mode = parse_mode(args)?;
    if mode == Mode::Version {
        return print_version(out).map_err(|error| failure(1, "could not print version", error));
    }
    let paths = UserPaths::discover().map_err(|error| {
        failure(
            if mode == Mode::Forget { 3 } else { 1 },
            "menu paths",
            error,
        )
    })?;
    execute(
        mode,
        paths,
        &Endpoint::default(),
        QUIT_TIMEOUT,
        std::env::current_exe,
        &mut out,
        menu,
    )
}

fn parse_mode(args: impl IntoIterator<Item = OsString>) -> Result<Mode, Failure> {
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Ok(Mode::Menu);
    };
    let mode = match first.to_str() {
        Some("--version") => Mode::Version,
        Some("--quit") => Mode::Quit,
        Some("--forget") => Mode::Forget,
        Some("--open-at-login") => match args.next().as_deref().and_then(|arg| arg.to_str()) {
            Some("on") => Mode::LoginOn,
            Some("off") => Mode::LoginOff,
            Some("init") => Mode::LoginInit,
            _ => return Err(usage()),
        },
        _ => return Err(usage()),
    };
    if args.next().is_some() {
        Err(usage())
    } else {
        Ok(mode)
    }
}

fn usage() -> Failure {
    Failure {
        exit: 2,
        reason: "usage: ck-menu [--version | --open-at-login on|off|init | --quit | --forget]"
            .into(),
    }
}

fn execute(
    mode: Mode,
    paths: UserPaths,
    endpoint: &Endpoint,
    timeout: Duration,
    executable: impl FnOnce() -> io::Result<PathBuf>,
    out: &mut impl Write,
    menu: impl FnOnce(UserPaths, Instance) -> io::Result<()>,
) -> Result<(), Failure> {
    let login = &paths.login_entry;
    match mode {
        Mode::Version => unreachable!("version does not resolve user paths"),
        Mode::LoginOn => executable()
            .and_then(|path| login.enable(&path))
            .map_err(|error| failure(1, "could not enable Open at login", error)),
        Mode::LoginOff => login
            .disable()
            .map_err(|error| failure(1, "could not disable Open at login", error)),
        Mode::LoginInit => executable()
            .and_then(|path| initialize_login(&paths, &path, store_state))
            .map_err(|error| failure(1, "could not initialize Open at login", error)),
        Mode::Quit | Mode::Forget => {
            let (lock, was_running) = instance::request_quit(&paths.lock_path(), endpoint, timeout)
                .map_err(|error| failure(3, "could not quit", error))?;
            let login_entry_present = login.present().map_err(|error| {
                failure(
                    if mode == Mode::Forget { 3 } else { 1 },
                    "could not read Open at login",
                    error,
                )
            })?;
            if mode == Mode::Quit {
                writeln!(out, "{{\"was_running\":{was_running},\"login_entry_present\":{login_entry_present}}}")
                    .map_err(|error| failure(1, "could not report menu state", error))
            } else {
                login
                    .disable()
                    .map_err(|error| failure(1, "could not remove login entry", error))?;
                ignore_missing(fs::remove_file(paths.state_path()))
                    .map_err(|error| failure(1, "could not remove menu state", error))?;
                lock.remove()
                    .map_err(|error| failure(1, "could not remove menu lock", error))
            }
        }
        Mode::Menu => Instance::acquire_with(&paths.lock_path(), endpoint)
            .and_then(|instance| match instance {
                Some(instance) => menu(paths, instance),
                None => Ok(()),
            })
            .map_err(|error| failure(1, "could not run the menu", error)),
    }
}

fn failure(exit: u8, action: &str, error: io::Error) -> Failure {
    Failure {
        exit,
        reason: format!("{action}: {error}"),
    }
}

fn print_version(mut out: impl Write) -> io::Result<()> {
    let version = package_version(include_str!("../../subc-core/Cargo.toml"))
        .ok_or_else(|| io::Error::other("the Core release version is not a plain semver"))?;
    writeln!(out, "ck-menu {version}")
}

fn package_version(manifest: &str) -> Option<semver::Version> {
    let mut lines = manifest
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[package]");
    lines.next()?;
    let mut version_lines = lines
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "version").then_some(value.trim())
        });
    let value = version_lines.next()?.strip_prefix('"')?.strip_suffix('"')?;
    let version = semver::Version::parse(value).ok()?;
    (version_lines.next().is_none() && version.pre.is_empty() && version.build.is_empty())
        .then_some(version)
}

fn initialize_login(
    paths: &UserPaths,
    executable: &Path,
    write_state: impl FnOnce(&Path, &Map<String, Value>) -> io::Result<()>,
) -> io::Result<()> {
    let path = paths.state_path();
    let mut state: Map<String, Value> = match fs::File::open(&path) {
        Ok(file) => serde_json::from_reader(file)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Map::new(),
        Err(error) => return Err(error),
    };
    if state.contains_key(LOGIN_INITIALIZED) {
        return Ok(());
    }
    let login = &paths.login_entry;
    let created = !login.present()?;
    if created {
        login.enable(executable)?;
    }
    state.insert(LOGIN_INITIALIZED.into(), Value::Bool(true));
    if let Err(error) = write_state(&path, &state) {
        let reason = format!("could not write {}: {error}", path.display());
        if created {
            if let Err(rollback) = login.disable() {
                return Err(io::Error::other(format!(
                    "{reason}; could not remove the new login entry: {rollback}"
                )));
            }
        }
        return Err(io::Error::other(reason));
    }
    Ok(())
}

fn store_state(path: &Path, state: &Map<String, Value>) -> io::Result<()> {
    write_atomic(path, |file| {
        serde_json::to_writer(file, state).map_err(io::Error::from)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::POLL_INTERVAL;
    use std::{
        process::{Child, Command, Stdio},
        thread,
        time::Instant,
    };

    const CHILD_HOME: &str = "CK_MENU_TEST_HOME";
    const CHILD_BEHAVIOR: &str = "CK_MENU_TEST_BEHAVIOR";
    const CHILD_TEST: &str = "control::tests::menu_child";
    const STARTUP: Duration = Duration::from_secs(5);

    struct Fixture(tempfile::TempDir);

    impl Fixture {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn paths(&self) -> UserPaths {
            test_paths(self.0.path())
        }

        fn executable(&self) -> PathBuf {
            self.0.path().join(if cfg!(windows) {
                "CortexKit menu.exe"
            } else {
                "CortexKit menu"
            })
        }

        fn call(&self, mode: Mode, timeout: Duration) -> Result<Vec<u8>, Failure> {
            let mut out = Vec::new();
            execute(
                mode,
                self.paths(),
                &test_endpoint(self.0.path()),
                timeout,
                || Ok(self.executable()),
                &mut out,
                unexpected_menu,
            )?;
            Ok(out)
        }

        fn spawn(&self, behavior: &str) -> ChildMenu {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env(CHILD_HOME, self.0.path())
                .env(CHILD_BEHAVIOR, behavior)
                .env("HOME", self.0.path())
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_STATE_HOME")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .stdout(Stdio::piped());
            ChildMenu(command.spawn().unwrap())
        }

        fn start(&self, behavior: &str) -> ChildMenu {
            let mut child = self.spawn(behavior);
            let ready = ready_path(self.0.path(), child.0.id());
            let deadline = Instant::now() + STARTUP;
            loop {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "menu exited during startup"
                );
                if ready.exists() {
                    return child;
                }
                assert!(Instant::now() < deadline, "menu never took the lock");
                thread::sleep(POLL_INTERVAL);
            }
        }
    }

    #[cfg(windows)]
    impl Drop for Fixture {
        fn drop(&mut self) {
            let user = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
            let _ = user.delete_subkey_all(test_key(self.0.path()));
        }
    }

    fn test_paths(home: &Path) -> UserPaths {
        #[cfg(target_os = "linux")]
        {
            UserPaths::from_home(home, None, None).unwrap()
        }
        #[cfg(target_os = "macos")]
        {
            UserPaths::from_home(home).unwrap()
        }
        #[cfg(windows)]
        {
            UserPaths::from_local_app_data(home, &test_key(home)).unwrap()
        }
    }

    #[cfg(windows)]
    fn test_key(home: &Path) -> String {
        format!(
            r"Software\CortexKit\Test\{}",
            home.file_name().unwrap().to_string_lossy()
        )
    }

    fn test_endpoint(_home: &Path) -> Endpoint {
        #[cfg(windows)]
        {
            Endpoint::named(&format!(
                r"Local\CortexKitMenuQuit-Test-{}",
                _home.file_name().unwrap().to_string_lossy()
            ))
        }
        #[cfg(unix)]
        {
            Endpoint::default()
        }
    }

    fn ready_path(home: &Path, pid: u32) -> PathBuf {
        home.join(format!("ready-{pid}"))
    }

    fn unexpected_menu(_: UserPaths, _: Instance) -> io::Result<()> {
        panic!("a control mode tried to start the menu")
    }

    struct ChildMenu(Child);

    impl ChildMenu {
        fn finish(&mut self) -> String {
            use std::io::Read as _;

            let deadline = Instant::now() + STARTUP;
            let status = loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "menu did not exit");
                thread::sleep(POLL_INTERVAL);
            };
            let mut text = String::new();
            self.0
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert!(status.success(), "{status}: {text}");
            text
        }
    }

    impl Drop for ChildMenu {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn menu_child() {
        let Some(home) = std::env::var_os(CHILD_HOME).map(PathBuf::from) else {
            return;
        };
        let paths = test_paths(&home);
        let endpoint = test_endpoint(&home);
        match std::env::var(CHILD_BEHAVIOR).unwrap().as_str() {
            behavior @ ("menu" | "stuck") => execute(
                Mode::Menu,
                paths,
                &endpoint,
                QUIT_TIMEOUT,
                std::env::current_exe,
                &mut io::stdout(),
                |_, mut instance| {
                    let (sender, asked) = std::sync::mpsc::channel();
                    instance.on_quit(move || sender.send(()).unwrap())?;
                    fs::write(ready_path(&home, std::process::id()), [])?;
                    if behavior == "stuck" {
                        loop {
                            thread::park()
                        }
                    }
                    asked.recv().unwrap();
                    assert!(instance.quit_requested()?);
                    Ok(())
                },
            )
            .unwrap(),
            "version" => run(["--version".into()], io::stdout(), unexpected_menu).unwrap(),
            #[cfg(target_os = "linux")]
            "off" => run(
                ["--open-at-login".into(), "off".into()],
                io::stdout(),
                unexpected_menu,
            )
            .unwrap(),
            #[cfg(target_os = "linux")]
            "quit" => run(["--quit".into()], io::stdout(), unexpected_menu).unwrap(),
            other => panic!("unknown test child behavior {other}"),
        }
    }

    #[test]
    fn version_is_core_release_and_works_while_locked() {
        assert_eq!(
            package_version("[package]\nversion = \"1.2.3\"\n[dependencies]\nversion = \"4.5.6\""),
            Some(semver::Version::new(1, 2, 3))
        );
        for manifest in [
            "[dependencies]\nversion = \"1.2.3\"",
            "[package]\nversion.workspace = true\n[dependencies]\nversion = \"1.2.3\"",
            "[package]\nversion = \"1.2.3-dev\"",
            "[package]\nversion = \"1.2.3+local\"",
            "[package]\nversion = \"01.2.3\"",
            "[package]\nversion = \"1.2.3\"\nversion = \"7.8.9\"",
        ] {
            assert_eq!(package_version(manifest), None, "{manifest}");
        }

        let fixture = Fixture::new();
        let _menu = fixture.start("menu");
        let output = fixture.spawn("version").finish();
        let line = output
            .lines()
            .find(|line| line.starts_with("ck-menu "))
            .unwrap();
        let observed = semver::Version::parse(line.split_whitespace().nth(1).unwrap()).unwrap();
        let manifest_version = include_str!("../../subc-core/Cargo.toml")
            .lines()
            .find(|line| line.starts_with("version = "))
            .unwrap();
        assert_eq!(line, format!("ck-menu {observed}"));
        assert_eq!(manifest_version, format!("version = \"{observed}\""));
    }

    #[test]
    fn quit_reports_all_four_states_and_second_menu_exits() {
        for was_running in [false, true] {
            for login_entry_present in [false, true] {
                let fixture = Fixture::new();
                if login_entry_present {
                    fixture.call(Mode::LoginOn, QUIT_TIMEOUT).unwrap();
                }
                let mut menu = was_running.then(|| fixture.start("menu"));
                if let Some(menu) = &mut menu {
                    fixture.spawn("menu").finish();
                    assert!(menu.0.try_wait().unwrap().is_none());
                }
                let output = fixture.call(Mode::Quit, QUIT_TIMEOUT).unwrap();
                assert_eq!(std::str::from_utf8(&output).unwrap().lines().count(), 1);
                assert_eq!(
                    serde_json::from_slice::<Value>(&output).unwrap(),
                    serde_json::json!({
                        "was_running": was_running, "login_entry_present": login_entry_present
                    })
                );
                if let Some(menu) = &mut menu {
                    menu.finish();
                }
                assert_eq!(
                    fixture.paths().login_entry.present().unwrap(),
                    login_entry_present
                );
            }
        }
    }

    #[test]
    fn forget_quits_then_removes_the_login_entry_state_and_lock() {
        let fixture = Fixture::new();
        fixture.call(Mode::LoginInit, QUIT_TIMEOUT).unwrap();
        let mut menu = fixture.start("menu");
        fixture.call(Mode::Forget, QUIT_TIMEOUT).unwrap();
        menu.finish();
        let paths = fixture.paths();
        assert!(!paths.login_entry.present().unwrap());
        assert!(!paths.state_path().exists());
        assert!(!paths.lock_path().exists());
    }

    #[test]
    fn quit_timeout_and_failed_forget_leave_everything_in_place() {
        let fixture = Fixture::new();
        fixture.call(Mode::LoginInit, QUIT_TIMEOUT).unwrap();
        let mut menu = fixture.start("stuck");
        let paths = fixture.paths();
        let state_before = fs::read(paths.state_path()).unwrap();
        let start = Instant::now();
        let quit = fixture
            .call(Mode::Quit, Duration::from_secs(1))
            .unwrap_err();
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert_eq!(quit.exit, 3);
        assert!(quit.reason.contains("the menu did not quit"));
        let forget = fixture
            .call(Mode::Forget, Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(forget.exit, 3);
        assert!(paths.login_entry.present().unwrap());
        assert_eq!(fs::read(paths.state_path()).unwrap(), state_before);
        assert!(paths.lock_path().is_file());
        assert!(menu.0.try_wait().unwrap().is_none());
    }

    #[test]
    fn login_init_rolls_back_only_a_new_entry_then_remembers_off() {
        let fixture = Fixture::new();
        let executable = fixture.executable();
        let paths = fixture.paths();
        let fail_state_write = |path: &Path, state: &Map<String, Value>| {
            assert!(paths.login_entry.present().unwrap());
            fs::create_dir_all(path)?;
            store_state(path, state)
        };
        let failure = initialize_login(&paths, &executable, fail_state_write).unwrap_err();
        assert!(failure.to_string().contains("could not write"));
        assert!(!paths.login_entry.present().unwrap());
        fs::remove_dir(paths.state_path()).unwrap();

        paths.login_entry.enable(&executable).unwrap();
        assert!(initialize_login(&paths, &executable, fail_state_write).is_err());
        assert!(paths.login_entry.present().unwrap());
        fs::remove_dir(paths.state_path()).unwrap();
        paths.login_entry.disable().unwrap();

        fs::write(paths.state_path(), br#"{"update_result": "keep me"}"#).unwrap();
        fixture.call(Mode::LoginInit, QUIT_TIMEOUT).unwrap();
        assert!(paths.login_entry.present().unwrap());
        let state: Value = serde_json::from_slice(&fs::read(paths.state_path()).unwrap()).unwrap();
        assert_eq!(
            state,
            serde_json::json!({"login_initialized": true, "update_result": "keep me"})
        );
        fixture.call(Mode::LoginOff, QUIT_TIMEOUT).unwrap();
        fixture.call(Mode::LoginInit, QUIT_TIMEOUT).unwrap();
        assert!(!paths.login_entry.present().unwrap());
        // A re-init must not even attempt the state write.
        initialize_login(&paths, &executable, |_, _| panic!("already initialized")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stale_lock_with_a_live_pid_never_signals_it() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let mut unrelated = ChildMenu(Command::new("/bin/sleep").arg("30").spawn().unwrap());
        fs::create_dir_all(&paths.menu_dir).unwrap();
        fs::write(paths.lock_path(), format!("{}\n", unrelated.0.id())).unwrap();
        let output = fixture.call(Mode::Quit, QUIT_TIMEOUT).unwrap();
        assert_eq!(
            output,
            b"{\"was_running\":false,\"login_entry_present\":false}\n"
        );
        assert!(unrelated.0.try_wait().unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn displayless_controls_dispatch_while_the_menu_holds_the_lock() {
        let fixture = Fixture::new();
        fixture.call(Mode::LoginOn, QUIT_TIMEOUT).unwrap();
        let mut menu = fixture.start("menu");
        assert!(fixture.spawn("version").finish().contains("ck-menu "));
        fixture.spawn("off").finish();
        assert!(!fixture.paths().login_entry.present().unwrap());
        assert!(menu.0.try_wait().unwrap().is_none());
        assert!(fixture
            .spawn("quit")
            .finish()
            .contains("{\"was_running\":true,\"login_entry_present\":false}"));
        menu.finish();
    }
}
