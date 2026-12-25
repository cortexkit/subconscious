//! Command construction and interactive execution, kept independent of the tray event loop.

use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Arc,
    time::Instant,
};

use crate::{
    model::{Command as MenuCommand, PendingAction, Verb},
    outcome::{self, Kind},
};

const ALFONSO: &str = "alfonso-desktop";
const ALFONSO_BUNDLE: &str = "io.cortexkit.alfonso.desktop";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Platform {
    MacOs,
    Windows,
    Linux,
}

impl Platform {
    fn host() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Background {
    StackStatus,
    ModuleList,
    UpdateCheck,
}

/// Build commands from the running menu's path, never from PATH or the working directory.
#[derive(Clone)]
pub struct Commands {
    /// Where `ck` can be, the current place first.
    places: Vec<PathBuf>,
    platform: Platform,
}

impl Commands {
    pub fn new(menu_exe: &Path) -> io::Result<Self> {
        Self::for_platform(menu_exe, Platform::host())
    }

    fn for_platform(menu_exe: &Path, platform: Platform) -> io::Result<Self> {
        let parent = menu_exe
            .parent()
            .filter(|_| menu_exe.is_absolute() && menu_exe.file_name().is_some())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected absolute menu executable path",
                )
            })?;
        let bin = if platform == Platform::MacOs && parent.ends_with("CortexKit.app/Contents/MacOS")
        {
            parent.ancestors().nth(3).expect("absolute bundle location")
        } else {
            parent
        };
        let name = if platform == Platform::Windows {
            "ck.exe"
        } else {
            "ck"
        };
        // The installer and setup put `ck` in `cmd` beside `bin`; older
        // installs have it in `bin`, beside the menu.
        let cmd = bin
            .parent()
            .filter(|_| bin.ends_with("bin"))
            .map(|install| install.join("cmd").join(name));
        let places = cmd.into_iter().chain([bin.join(name)]).collect();
        Ok(Self { places, platform })
    }

    /// The first place that has `ck`, looked up for each command, because setup
    /// can move it while the menu runs.
    pub fn ck_path(&self) -> &Path {
        self.places
            .iter()
            .find(|place| place.is_file())
            .unwrap_or(&self.places[0])
    }

    /// The caller sets background deadlines and handles failed reads without dialogs.
    pub fn background(&self, action: Background) -> Command {
        let args: &[&str] = match action {
            // The menu asks every half minute and shows nothing of what a setup left
            // unfinished. Looking for that starts programs of the modules.
            Background::StackStatus => &["stack", "status", "--quick"],
            Background::ModuleList => &["module", "list"],
            Background::UpdateCheck => &["upgrade", "--check"],
        };
        self.ck(args)
    }

    fn ck(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Command {
        let mut command = Command::new(self.ck_path());
        command
            .args(args)
            .arg("--json")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        if self.platform == Platform::Windows {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
    }

    fn invocation(&self, action: &Action) -> Invocation {
        let (command, kind) = match action {
            Action::Stack(verb) => (self.ck(["stack", wire(*verb)]), Kind::Ck),
            Action::StartForAlfonso => (self.ck(["stack", "start"]), Kind::Ck),
            Action::Module { verb, id } => (self.ck(["module", wire(*verb), id]), Kind::Ck),
            Action::OpenAlfonso if self.platform == Platform::MacOs => {
                let mut open = Command::new("/usr/bin/open");
                open.args(["-b", ALFONSO_BUNDLE]);
                (open, Kind::OpenWithMacOs)
            }
            Action::OpenAlfonso => (self.ck(["app", "open", ALFONSO]), Kind::OpenWithCk),
        };
        Invocation { command, kind }
    }
}

fn wire(verb: Verb) -> &'static str {
    match verb {
        Verb::Start => "start",
        Verb::Restart => "restart",
        Verb::Stop => "stop",
    }
}

struct Invocation {
    command: Command,
    kind: Kind,
}

impl Invocation {
    fn capture(mut self, action: &Action) -> io::Result<Output> {
        #[cfg(windows)]
        match action {
            Action::Stack(_) | Action::StartForAlfonso => return windows::stack(self.command),
            // The daemon, not this child, may need to show a module prompt.
            Action::Module { .. } => windows::allow_foreground(windows::ASFW_ANY),
            Action::OpenAlfonso => {}
        }
        #[cfg(not(windows))]
        let _ = action;
        self.command.output()
    }
}

#[cfg(windows)]
mod windows {
    use std::{
        collections::HashMap,
        env,
        fs::File,
        io::Read,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr::null,
        thread,
    };

    use subc_os::windows_spawn::{self, Environment};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{
            CreateProcessW, WaitForSingleObject, CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT,
            INFINITE, PROCESS_INFORMATION, STARTUPINFOW,
        },
    };

    use super::*;

    // Let any process set the foreground window, including the daemon.
    pub(super) const ASFW_ANY: u32 = u32::MAX;

    // The tray can replace this declaration with windows-sys once it enables
    // the Win32_UI_WindowsAndMessaging feature for the native menu.
    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(pid: u32) -> i32;
    }

    pub(super) fn allow_foreground(pid: u32) {
        // SAFETY: The argument is a scalar process id or the wildcard value.
        // Windows only honors the grant while the menu can set the foreground.
        unsafe { AllowSetForegroundWindow(pid) };
    }

    pub(super) fn system_cmd() -> io::Result<OsString> {
        windows_spawn::system_locations()?
            .into_iter()
            .find_map(|(name, path)| (name == "ComSpec").then_some(path))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "could not locate system cmd.exe")
            })
    }

    pub(super) fn open_console(command: &Command) -> io::Result<()> {
        let env: HashMap<_, _> = env::vars_os().collect();
        let sorted = Environment::from_entries(
            env.iter()
                .map(|(name, value)| (name.clone(), value.clone())),
            command.get_envs(),
        )?;
        let mut block = Vec::new();
        for name in sorted.names() {
            let value = command
                .get_envs()
                .find_map(|(key, value)| (key == name).then_some(value).flatten())
                .unwrap_or_else(|| env[&name].as_os_str());
            block.extend(name.encode_wide());
            block.push(u16::from(b'='));
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);

        let program = command.get_program();
        let application: Vec<_> = program.encode_wide().chain([0]).collect();
        let mut line = OsString::from("\"");
        line.push(program);
        line.push("\"");
        // The builder's cmd arguments are fixed switches and a single variable
        // reference without spaces or quotes. The install path is in the block.
        for arg in command.get_args() {
            line.push(" ");
            line.push(arg);
        }
        let mut line: Vec<_> = line.encode_wide().chain([0]).collect();
        // Leave STARTF_USESTDHANDLES unset even if the tray inherited redirected
        // handles. Windows supplies the input and output handles for the new console.
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: All input buffers are terminated, line and info are writable,
        // and the startup info is initialized. No parent handles are inherited.
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NEW_CONSOLE | CREATE_UNICODE_ENVIRONMENT,
                block.as_ptr().cast(),
                null(),
                &startup,
                &mut info,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: A successful CreateProcessW transfers both handles to us.
        unsafe {
            drop(OwnedHandle::from_raw_handle(info.hThread));
            drop(OwnedHandle::from_raw_handle(info.hProcess));
        }
        Ok(())
    }

    pub(super) fn stack(command: Command) -> io::Result<Output> {
        // This launcher applies CREATE_NO_WINDOW and leaves the child suspended
        // so ck cannot reach its presence prompt before the grant.
        let env = Environment::from_entries(env::vars_os(), [])?;
        let mut child = windows_spawn::spawn(
            Path::new(command.get_program()),
            command.get_args(),
            &env,
            &env::current_dir()?,
        )?;
        allow_foreground(child.id().expect("suspended ck PID"));
        child.resume()?;

        let stdout = File::from(child.take_stdout().expect("ck stdout pipe"));
        let stderr = File::from(child.take_stderr().expect("ck stderr pipe"));
        thread::scope(|scope| {
            // Drain both pipes while ck runs; either pipe can fill before exit.
            let stdout = scope.spawn(move || read_pipe(stdout));
            let stderr = scope.spawn(move || read_pipe(stderr));
            let process = child.process_handle().expect("running ck handle");
            // SAFETY: The borrowed process handle stays open throughout the wait.
            if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
                let error = io::Error::last_os_error();
                let _ = child.start_kill();
                return Err(error);
            }
            let status = child.try_wait()?.expect("signalled ck process has exited");
            Ok(Output {
                status,
                stdout: stdout.join().expect("stdout reader")?,
                stderr: stderr.join().expect("stderr reader")?,
            })
        })
    }

    fn read_pipe(mut file: File) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// Text and button labels for the tray's native confirmation. The caller must
/// confirm before beginning the action; ck still owns the presence prompt.
#[derive(Debug, PartialEq, Eq)]
pub struct Confirmation {
    pub text: String,
    pub confirm: &'static str,
    pub cancel: &'static str,
}

/// Use the displayed module label (including any disambiguating id), not the
/// action's label, which is just “Stop…”.
pub fn confirmation(command: &MenuCommand, module_label: Option<&str>) -> Option<Confirmation> {
    let text = match command {
        MenuCommand::Stack(Verb::Stop) => {
            "Stop CortexKit? Your agents stop and continue when you start it again.".into()
        }
        MenuCommand::Module {
            verb: Verb::Stop,
            id,
        } => format!(
            "Stop {}? Agents that use it stop working until it is started again.",
            module_label.unwrap_or(id)
        ),
        _ => return None,
    };
    Some(Confirmation {
        text,
        confirm: "Stop",
        cancel: "Cancel",
    })
}

enum Action {
    Stack(Verb),
    Module { verb: Verb, id: String },
    StartForAlfonso,
    OpenAlfonso,
}

/// Owned by the tray thread. Keeps one interactive child in flight, including
/// across the handoff from Stack Start to Open Alfonso.
#[derive(Default)]
pub struct Interactive {
    active: Option<Arc<Action>>,
}

#[must_use = "run the job off the tray thread and return its result to Interactive::complete"]
pub struct InteractiveJob(Arc<Action>);

#[must_use = "return the result to Interactive::complete even when there is no message"]
pub struct Finished {
    action: Arc<Action>,
    finished_at: Instant,
    succeeded: bool,
    message: Option<String>,
}

/// Each completion requires a refresh, including those with no message or a
/// follow-up command. Discard refresh reads that started before `finished_at`.
#[must_use]
pub struct Completion {
    pub finished_at: Instant,
    pub message: Option<String>,
    pub next: Option<InteractiveJob>,
}

impl Interactive {
    pub fn pending(&self) -> Option<PendingAction<'_>> {
        Some(match self.active.as_deref()? {
            Action::Stack(verb) => PendingAction::Stack(*verb),
            Action::StartForAlfonso => PendingAction::Stack(Verb::Start),
            Action::Module { verb, id } => PendingAction::Module { verb: *verb, id },
            Action::OpenAlfonso => PendingAction::OpenAlfonso,
        })
    }

    pub fn begin(&mut self, command: MenuCommand) -> Option<InteractiveJob> {
        if self.active.is_some() {
            return None;
        }
        let action = match command {
            MenuCommand::Stack(verb) => Action::Stack(verb),
            MenuCommand::Module { verb, id } => Action::Module { verb, id },
            MenuCommand::OpenAlfonso { start_stack: true } => Action::StartForAlfonso,
            MenuCommand::OpenAlfonso { start_stack: false } => Action::OpenAlfonso,
            MenuCommand::Update | MenuCommand::ToggleOpenAtLogin | MenuCommand::Quit => {
                return None
            }
        };
        Some(self.reserve(action))
    }

    pub fn complete(&mut self, finished: Finished) -> Option<Completion> {
        let active = self.active.as_ref()?;
        if !Arc::ptr_eq(active, &finished.action) {
            return None;
        }
        let open = matches!(**active, Action::StartForAlfonso) && finished.succeeded;
        self.active = None;
        let next = open.then(|| self.reserve(Action::OpenAlfonso));
        Some(Completion {
            finished_at: finished.finished_at,
            message: finished.message,
            next,
        })
    }

    fn reserve(&mut self, action: Action) -> InteractiveJob {
        let action = Arc::new(action);
        self.active = Some(Arc::clone(&action));
        InteractiveJob(action)
    }
}

impl InteractiveJob {
    /// Blocks for the child's lifetime, including presence prompts and drains.
    pub fn run(self, commands: &Commands) -> Finished {
        self.run_with(commands, Invocation::capture)
    }

    fn run_with(
        self,
        commands: &Commands,
        run: impl FnOnce(Invocation, &Action) -> io::Result<Output>,
    ) -> Finished {
        let invocation = commands.invocation(&self.0);
        let kind = invocation.kind;
        let result = run(invocation, &self.0);
        let finished_at = Instant::now();
        let (succeeded, message) = match result {
            Ok(output) => (
                output.status.success(),
                outcome::message(kind, output.status.code(), &output.stdout, &output.stderr),
            ),
            Err(error) => {
                let program = if matches!(kind, Kind::OpenWithMacOs) {
                    "/usr/bin/open"
                } else {
                    "ck"
                };
                (false, Some(format!("Could not run {program}: {error}")))
            }
        };
        Finished {
            action: self.0,
            finished_at,
            succeeded,
            message,
        }
    }
}

const UPGRADE_ENV: &str = "CORTEXKIT_MENU_UPGRADE";

impl Commands {
    /// Open a terminal off the tray thread. On failure return the full command
    /// for the tray to display; never execute the upgrade outside a terminal.
    pub fn launch_update_terminal(&self) -> Result<(), String> {
        #[cfg(windows)]
        let cmd = windows::system_cmd().map_err(|_| self.upgrade_display())?;
        #[cfg(not(windows))]
        let cmd = OsString::from("cmd.exe");

        for mut terminal in self.upgrade_terminals(&cmd) {
            #[cfg(windows)]
            if terminal.get_program() == cmd {
                return windows::open_console(&terminal).map_err(|_| self.upgrade_display());
            }
            if self.platform == Platform::MacOs {
                // osascript reports whether Terminal accepted the request, not
                // whether the upgrade (which runs independently) succeeded.
                if terminal.status().is_ok_and(|status| status.success()) {
                    return Ok(());
                }
            } else if let Ok(child) = terminal.spawn() {
                reap_terminal(child);
                return Ok(());
            }
        }
        Err(self.upgrade_display())
    }

    fn upgrade_display(&self) -> String {
        if self.platform == Platform::Windows {
            self.windows_upgrade_line().to_string_lossy().into_owned()
        } else {
            format!("{} upgrade", shell_quote(&self.ck_path().to_string_lossy()))
        }
    }

    fn upgrade_terminals(&self, cmd: &OsStr) -> Vec<Command> {
        let candidates = match self.platform {
            Platform::MacOs => {
                let mut terminal = Command::new("/usr/bin/osascript");
                let line = applescript_string(&self.upgrade_display());
                terminal.args([
                    "-e",
                    &format!(
                        "tell application \"Terminal\"\nactivate\ndo script \"{line}\"\nend tell"
                    ),
                ]);
                vec![terminal]
            }
            Platform::Windows => {
                let mut wt = Command::new("wt.exe");
                wt.args(["-w", "new", "new-tab", "--inheritEnvironment"])
                    .arg(cmd);
                let console = Command::new(cmd);
                let mut commands = vec![wt, console];
                for terminal in &mut commands {
                    // Expand the entire quoted line exactly once. A literal %
                    // in the installed path is then not a second expansion,
                    // and /v:off keeps ! literal. /d disables cmd AutoRun.
                    terminal
                        .args(["/d", "/v:off", "/k", "%CORTEXKIT_MENU_UPGRADE%"])
                        .env(UPGRADE_ENV, self.windows_upgrade_line());
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;
                        terminal.creation_flags(CREATE_NEW_CONSOLE);
                    }
                }
                commands
            }
            Platform::Linux => [
                ("x-terminal-emulator", "-e"),
                ("gnome-terminal", "--"),
                ("konsole", "-e"),
            ]
            .into_iter()
            .map(|(name, separator)| {
                let mut terminal = Command::new(name);
                // Pass the path as data, not shell syntax. Even a non-UTF-8
                // Linux path reaches the shell unchanged as its $1.
                terminal
                    .args([separator, "/bin/sh", "-c", LINUX_UPGRADE_SCRIPT, "sh"])
                    .arg(self.ck_path());
                terminal
            })
            .collect(),
        };
        if self.platform == Platform::Windows {
            // The new console must supply cmd's standard handles, not NUL.
            return candidates;
        }
        candidates
            .into_iter()
            .map(|mut command| {
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                command
            })
            .collect()
    }

    fn windows_upgrade_line(&self) -> OsString {
        let mut line = OsString::from("\"");
        line.push(self.ck_path());
        line.push("\" upgrade");
        line
    }
}

const LINUX_UPGRADE_SCRIPT: &str = r#""$1" upgrade
printf '\nPress Enter to close… '
IFS= read -r line"#;

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn applescript_string(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

#[cfg(unix)]
fn reap_terminal(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

#[cfg(windows)]
fn reap_terminal(_child: std::process::Child) {
    // Dropping the process handle is enough on Windows; the console stays open.
}

#[cfg(test)]
mod tests {
    use std::{env, fs, process::ExitStatus};

    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;

    use super::*;

    fn bin_dir() -> PathBuf {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        Path::new(root).join("Cortex Kit & (100%NAME%!)^; ' $")
    }

    fn commands(platform: Platform) -> Commands {
        let menu = match platform {
            Platform::MacOs => "CortexKit.app/Contents/MacOS/ck-menu",
            Platform::Windows => "ck-menu.exe",
            Platform::Linux => "ck-menu",
        };
        Commands::for_platform(&bin_dir().join(menu), platform).unwrap()
    }

    fn output(code: u8, json: &str) -> Output {
        #[cfg(unix)]
        let status = ExitStatus::from_raw(i32::from(code) << 8);
        #[cfg(windows)]
        let status = ExitStatus::from_raw(u32::from(code));
        Output {
            status,
            stdout: json.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn args(command: &Command) -> Vec<&OsStr> {
        command.get_args().collect()
    }

    #[test]
    fn ck_comes_from_cmd_and_in_an_older_install_from_bin() {
        for (platform, menu, name) in [
            (Platform::Linux, "bin/ck-menu", "ck"),
            (Platform::Windows, "bin/ck-menu.exe", "ck.exe"),
            (
                Platform::MacOs,
                "bin/CortexKit.app/Contents/MacOS/ck-menu",
                "ck",
            ),
        ] {
            let install = tempfile::tempdir().unwrap();
            let [current, older] = ["cmd", "bin"].map(|directory| {
                fs::create_dir(install.path().join(directory)).unwrap();
                install.path().join(directory).join(name)
            });
            let commands = Commands::for_platform(&install.path().join(menu), platform).unwrap();
            assert_eq!(commands.ck_path(), current);
            fs::write(&older, "").unwrap();
            assert_eq!(commands.ck_path(), older);
            fs::write(&current, "").unwrap();
            assert_eq!(commands.ck_path(), current);
            let status = commands.background(Background::StackStatus);
            assert_eq!(status.get_program(), current.as_os_str());
        }
    }

    #[test]
    fn builders_pin_sibling_ck_with_an_unrelated_ck_first_on_path() {
        let other = tempfile::tempdir().unwrap();
        for platform in [Platform::Linux, Platform::Windows, Platform::MacOs] {
            let commands = commands(platform);
            let name = if platform == Platform::Windows {
                "ck.exe"
            } else {
                "ck"
            };
            fs::write(other.path().join(name), "not the installed ck").unwrap();
            let path = env::join_paths([other.path(), &bin_dir()]).unwrap();
            let assert_ck = |mut command: Command, expected: &[&str]| {
                command.env("PATH", &path);
                assert_eq!(command.get_program(), bin_dir().join(name).as_os_str());
                assert_eq!(args(&command), expected);
            };

            for (background, expected) in [
                (
                    Background::StackStatus,
                    &["stack", "status", "--quick", "--json"][..],
                ),
                (Background::ModuleList, &["module", "list", "--json"]),
                (Background::UpdateCheck, &["upgrade", "--check", "--json"]),
            ] {
                assert_ck(commands.background(background), expected);
            }
            for (verb, word) in [
                (Verb::Start, "start"),
                (Verb::Stop, "stop"),
                (Verb::Restart, "restart"),
            ] {
                assert_ck(
                    commands.invocation(&Action::Stack(verb)).command,
                    &["stack", word, "--json"],
                );
                let id = "id & $not_shell";
                let action = Action::Module {
                    verb,
                    id: id.into(),
                };
                assert_ck(
                    commands.invocation(&action).command,
                    &["module", word, id, "--json"],
                );
            }
            let open = commands.invocation(&Action::OpenAlfonso).command;
            if platform == Platform::MacOs {
                assert_eq!(open.get_program(), "/usr/bin/open");
                assert_eq!(args(&open), ["-b", "io.cortexkit.alfonso.desktop"]);
            } else {
                assert_ck(open, &["app", "open", "alfonso-desktop", "--json"]);
            }
        }
        assert!(Commands::new(Path::new("relative/ck-menu")).is_err());
    }

    #[test]
    fn only_stop_requires_a_menu_confirmation() {
        let expect = |text: &str| {
            Some(Confirmation {
                text: text.into(),
                confirm: "Stop",
                cancel: "Cancel",
            })
        };
        assert_eq!(
            confirmation(&MenuCommand::Stack(Verb::Stop), None),
            expect("Stop CortexKit? Your agents stop and continue when you start it again.")
        );
        let module = |verb| MenuCommand::Module {
            verb,
            id: "model-runner".into(),
        };
        assert_eq!(confirmation(&module(Verb::Stop), Some("Model Runner (model-runner)")), expect(
            "Stop Model Runner (model-runner)? Agents that use it stop working until it is started again."
        ));
        for command in [
            MenuCommand::Stack(Verb::Start),
            MenuCommand::Stack(Verb::Restart),
            module(Verb::Start),
            module(Verb::Restart),
        ] {
            assert_eq!(confirmation(&command, Some("Model Runner")), None);
        }
    }

    #[test]
    fn stopped_open_requests_refresh_after_each_child_and_only_one_open() {
        let commands = commands(Platform::Linux);
        let mut interactive = Interactive::default();
        let start = interactive
            .begin(MenuCommand::OpenAlfonso { start_stack: true })
            .unwrap();
        assert!(matches!(
            interactive.pending(),
            Some(PendingAction::Stack(Verb::Start))
        ));
        assert!(interactive.begin(MenuCommand::Stack(Verb::Stop)).is_none());
        let before = Instant::now();
        let finished = start.run_with(&commands, |invocation, _| {
            assert_eq!(args(&invocation.command), ["stack", "start", "--json"]);
            Ok(output(
                0,
                r#"{"schema":"ck.stack.result/v1","not_health_checked":["nats"]}"#,
            ))
        });
        let completion = interactive.complete(finished).unwrap();
        assert!(completion.finished_at >= before);
        assert_eq!(completion.message, None);
        assert!(matches!(
            interactive.pending(),
            Some(PendingAction::OpenAlfonso)
        ));
        assert!(interactive.begin(MenuCommand::Stack(Verb::Stop)).is_none());
        let finished = completion
            .next
            .unwrap()
            .run_with(&commands, |invocation, _| {
                assert_eq!(
                    args(&invocation.command),
                    ["app", "open", "alfonso-desktop", "--json"]
                );
                Ok(output(
                    0,
                    r#"{"op":"app.open","status":"launched","pid":42}"#,
                ))
            });
        let end = interactive.complete(finished).unwrap();
        assert!(end.finished_at >= completion.finished_at);
        assert!(end.next.is_none());
        assert_eq!(end.message, None);
        assert!(interactive.pending().is_none());
    }

    #[test]
    fn failed_start_never_opens_and_silent_results_still_complete() {
        let commands = commands(Platform::Linux);
        let mut interactive = Interactive::default();
        for (code, json, error) in [
            (
                1,
                r#"{"schema":"ck.stack.result/v1","message":"Could not start"}"#,
                Some("Could not start"),
            ),
            (
                2,
                r#"{"schema":"ck.stack.result/v1","refusal":"presence_declined"}"#,
                None,
            ),
            (4, "", None),
        ] {
            let job = interactive
                .begin(MenuCommand::OpenAlfonso { start_stack: true })
                .unwrap();
            let finished = job.run_with(&commands, |_, _| Ok(output(code, json)));
            let completion = interactive.complete(finished).unwrap();
            assert!(completion.next.is_none());
            assert_eq!(completion.message.as_deref(), error);
            assert!(interactive.pending().is_none());
        }
        let job = interactive
            .begin(MenuCommand::Module {
                id: "one".into(),
                verb: Verb::Stop,
            })
            .unwrap();
        assert!(matches!(
            interactive.pending(),
            Some(PendingAction::Module {
                id: "one",
                verb: Verb::Stop
            })
        ));
        assert!(interactive
            .begin(MenuCommand::OpenAlfonso { start_stack: false })
            .is_none());
        let finished = job.run_with(&commands, |_, _| Err(io::Error::other("not executable")));
        assert_eq!(
            interactive.complete(finished).unwrap().message.as_deref(),
            Some("Could not run ck: not executable")
        );
        assert!(interactive.pending().is_none());
    }

    #[test]
    fn linux_terminal_builders_pass_the_path_as_data_and_wait_for_enter() {
        let commands = commands(Platform::Linux);
        let terminals = commands.upgrade_terminals(OsStr::new("cmd.exe"));
        assert_eq!(terminals.len(), 3);
        for (terminal, (program, separator)) in terminals.iter().zip([
            ("x-terminal-emulator", "-e"),
            ("gnome-terminal", "--"),
            ("konsole", "-e"),
        ]) {
            assert_eq!(terminal.get_program(), program);
            let args = args(terminal);
            assert_eq!(args[..3], [separator, "/bin/sh", "-c"]);
            let script = args[3].to_str().unwrap();
            assert!(script.starts_with("\"$1\" upgrade\n"));
            assert!(script.ends_with("IFS= read -r line"));
            assert!(!script.contains("--json"));
            assert_eq!(
                args[4..],
                [OsStr::new("sh"), bin_dir().join("ck").as_os_str()]
            );
        }
        assert!(commands.upgrade_display().ends_with(&format!(
            r#"Cortex Kit & (100%NAME%!)^; '\'' ${}ck' upgrade"#,
            std::path::MAIN_SEPARATOR
        )));
    }

    #[test]
    fn mac_terminal_builder_escapes_for_osascript_and_the_shell() {
        let commands = commands(Platform::MacOs);
        let terminals = commands.upgrade_terminals(OsStr::new("cmd.exe"));
        let [terminal] = &terminals[..] else {
            panic!("expected one Terminal launcher")
        };
        assert_eq!(terminal.get_program(), "/usr/bin/osascript");
        let args = args(terminal);
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-e");
        let script = args[1].to_str().unwrap();
        assert!(script.starts_with("tell application \"Terminal\"\nactivate\ndo script \"'"));
        assert!(script.contains(r#"Cortex Kit & (100%NAME%!)^; '\\'' $"#));
        assert!(script.ends_with("ck' upgrade\"\nend tell"));
        assert!(!script.contains("--json"));
        assert_eq!(applescript_string("\"x\\y\n"), "\\\"x\\\\y\\n");
    }

    #[test]
    fn windows_terminal_builders_quote_the_absolute_path_without_reexpanding_it() {
        let commands = commands(Platform::Windows);
        let cmd = OsStr::new(r"C:\Windows\System32\cmd.exe");
        let terminals = commands.upgrade_terminals(cmd);
        let [wt, fallback] = &terminals[..] else {
            panic!("expected wt and cmd launchers")
        };
        assert_eq!(wt.get_program(), "wt.exe");
        let wt_args = args(wt);
        assert_eq!(
            wt_args[..4],
            ["-w", "new", "new-tab", "--inheritEnvironment"]
        );
        assert_eq!(wt_args[4], cmd);
        assert_eq!(fallback.get_program(), cmd);
        let fallback_args = args(fallback);
        assert_eq!(wt_args[5..], fallback_args);
        assert_eq!(
            fallback_args,
            ["/d", "/v:off", "/k", "%CORTEXKIT_MENU_UPGRADE%"]
        );
        let line = format!("\"{}\" upgrade", bin_dir().join("ck.exe").display());
        for terminal in terminals {
            assert_eq!(
                terminal.get_envs().collect::<Vec<_>>(),
                vec![(OsStr::new(UPGRADE_ENV), Some(OsStr::new(&line)))]
            );
        }
        assert_eq!(commands.upgrade_display(), line);
    }
}
