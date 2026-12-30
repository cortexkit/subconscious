use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
use serde_json::Map;
use serde_json::Value;
use subc_transport::{
    service_homes::{CONFIG_HOME, DATA_HOME},
    ServiceHomes,
};

mod lifecycle;
pub(crate) mod user_manager;
mod windows_task;
pub(super) use lifecycle::{connected_daemon, pause_after_look};
use lifecycle::{daemon_processes, wait_for_exit};
pub(crate) use lifecycle::{wait_for_service_ready, END_LIMIT};
#[cfg(test)]
pub(crate) use windows_task::asks_for_state as asks_for_windows_task_state;
pub(crate) use windows_task::{state as windows_task_state, State as WindowsTaskState};

#[cfg(unix)]
#[cfg(test)]
use super::file_modes;
use super::{
    definition::{canonical, same_desired_semantics, same_semantics, windows_task_difference},
    inventory::Inventory,
    model::RuntimeState,
};

#[cfg(all(test, windows))]
use super::definition::canonical_registered_windows;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimePlatform {
    Macos,
    Linux,
    Windows,
}

impl RuntimePlatform {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// The name by which the service manager knows this account's service. On Windows
    /// it can differ between accounts, so everything that names the task asks here.
    pub fn identifier(self) -> &'static str {
        match self {
            Self::Macos => "cortexkit.subc",
            Self::Linux => "cortexkit-subc.service",
            Self::Windows => windows_task::name(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimePaths {
    pub definition: PathBuf,
    pub daemon: PathBuf,
    pub config_store_root: PathBuf,
}

const WINDOWS_TASK_FILE: &str = "cortexkit-subc-daemon.xml";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RuntimeStatus {
    pub registered: bool,
    pub live: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CommandResult {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    /// The service manager's own account of a refusal. Every registration
    /// and start step that fails must carry this into its error: a bare
    /// "could not register" sent the first macOS operator drive guessing at
    /// launchctl when launchctl had already said why.
    pub stderr: String,
}

impl CommandResult {
    /// stderr, then stdout, whichever the tool used to explain itself;
    /// `(no output)` when it said nothing, so the refusal never reads as if
    /// the reason were withheld by us.
    pub fn explanation(&self) -> String {
        let text = if self.stderr.trim().is_empty() {
            self.stdout.trim()
        } else {
            self.stderr.trim()
        };
        if text.is_empty() {
            "(no output)".to_string()
        } else {
            text.to_string()
        }
    }
}

pub trait CommandRunner {
    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String>;

    fn callosum_devices(&mut self) -> Result<CommandResult, String> {
        Err("this command runner cannot read Callosum devices".into())
    }

    /// Best-effort daemon restart announcement, separate from service commands
    /// so dry-run runners do not contact a live daemon.
    fn announce_restart(&mut self, _connection: Option<&Path>) -> Result<(), String> {
        Ok(())
    }

    /// Let the running service finish its work and end itself, and return
    /// whether it did. Only Windows needs it, where the service manager can't
    /// ask. Runners that don't touch the real computer never contact a service.
    fn end_service(
        &mut self,
        _daemon: &Path,
        _connection: Option<&Path>,
        _limit: Duration,
    ) -> bool {
        false
    }

    fn daemon_processes(&mut self, daemon: &Path) -> Result<Vec<DaemonProcess>, String> {
        daemon_processes(self, daemon)
    }

    fn process_running(&mut self, process: &DaemonProcess) -> bool {
        subc_os::start_time(process.pid) == Some(process.start_time)
    }
}

#[derive(Clone, Debug)]
pub struct DaemonProcess {
    pub pid: u32,
    pub start_time: u64,
}

impl<R: CommandRunner + ?Sized> CommandRunner for Box<R> {
    fn callosum_devices(&mut self) -> Result<CommandResult, String> {
        (**self).callosum_devices()
    }

    fn announce_restart(&mut self, connection: Option<&Path>) -> Result<(), String> {
        (**self).announce_restart(connection)
    }

    fn end_service(&mut self, daemon: &Path, connection: Option<&Path>, limit: Duration) -> bool {
        (**self).end_service(daemon, connection, limit)
    }

    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        (**self).run(program, args)
    }

    fn daemon_processes(&mut self, daemon: &Path) -> Result<Vec<DaemonProcess>, String> {
        (**self).daemon_processes(daemon)
    }

    fn process_running(&mut self, process: &DaemonProcess) -> bool {
        (**self).process_running(process)
    }
}

const USER_MANAGER_HINT: &str = "refusal: systemd-user-manager-unavailable: systemd is available, but no user session bus is reachable. Log in normally, or run `loginctl enable-linger $USER` then start a new login session; if it exists, export `XDG_RUNTIME_DIR=/run/user/$(id -u)`.";
const SYSTEMD_UNAVAILABLE: &str = "refusal: systemd-unavailable: Linux setup is unsupported because systemd is not available on this host.";
const LAUNCHCTL_DOMAIN_UNAVAILABLE: &str = "125: Domain does not support specified action";
pub(super) const MACOS_DESKTOP_SIGN_IN: &str = "Sign in to this Mac's desktop";

fn macos_desktop_sign_in_hint(retry: &str) -> String {
    let account = std::env::var("USER")
        .ok()
        .filter(|user| !user.trim().is_empty())
        .map_or_else(|| "using this account".into(), |user| format!("as {user}"));
    format!(
        "{MACOS_DESKTOP_SIGN_IN} {account}, then {retry}. CortexKit runs in your desktop session, but no desktop session is available for this account now."
    )
}

pub(super) fn preflight_macos(runner: &mut impl CommandRunner) -> Result<(), String> {
    // A user domain can exist over SSH even when the GUI domain needed by
    // the LaunchAgent doesn't. Ask launchd about the domain, not the job.
    let domain = format!("gui/{}", current_uid());
    let result = runner.run("launchctl", &["print".into(), domain.clone()])?;
    if result.success {
        return Ok(());
    }
    let explanation = result.explanation();
    if result.exit_code == Some(125) || explanation.contains(LAUNCHCTL_DOMAIN_UNAVAILABLE) {
        return Err(format!(
            "{} Nothing was changed.",
            macos_desktop_sign_in_hint("run ck setup again")
        ));
    }
    Err(format!(
        "could not check your desktop session: `launchctl print {domain}` said: {explanation}"
    ))
}

pub(super) fn macos_bootstrap_hint(detail: &str) -> Option<(String, String)> {
    // The session can disappear after preflight. Only translate a domain
    // failure from GUI registration, not other launchctl failures.
    let bootstrap =
        detail.strip_prefix("could not register cortexkit.subc: `launchctl bootstrap gui/")?;
    let (_, explanation) = bootstrap.split_once("` said: ")?;
    explanation.contains(LAUNCHCTL_DOMAIN_UNAVAILABLE).then(|| {
        (
            macos_desktop_sign_in_hint("run ck setup again"),
            macos_desktop_sign_in_hint("try again"),
        )
    })
}

/// Check the Linux user manager before setup reads release metadata.
pub fn preflight<R: CommandRunner>(
    platform: RuntimePlatform,
    runner: &mut R,
) -> Result<(), String> {
    if platform != RuntimePlatform::Linux {
        return Ok(());
    }

    let args = vec!["--user".to_string(), "show-environment".to_string()];
    let result = runner
        .run("systemctl", &args)
        .map_err(|_| SYSTEMD_UNAVAILABLE.to_string())?;
    if result.success {
        return Ok(());
    }

    // A running system manager distinguishes a missing user session from a
    // host that cannot run systemd at all.
    let system_result = runner
        .run("systemctl", &["show-environment".to_string()])
        .map_err(|_| SYSTEMD_UNAVAILABLE.to_string())?;
    if !system_result.success {
        return Err(SYSTEMD_UNAVAILABLE.to_string());
    }

    Err(USER_MANAGER_HINT.to_string())
}

/// Return the operator hint only when loginctl confirms linger is disabled.
/// On a server, everything of the account ends with its last login session unless
/// the account lingers. With a desktop, that's what a person expects, as on macOS
/// and Windows. `loginctl enable-linger` needs no administrator for the own account.
/// An open vault stays open across a logout: the kernel keeps its key in the
/// account's keyring until the computer restarts.
pub fn linger_hint<R: CommandRunner>(
    platform: RuntimePlatform,
    graphical: bool,
    runner: &mut R,
) -> Option<&'static str> {
    if platform != RuntimePlatform::Linux || graphical {
        return None;
    }

    let args = vec![
        "show-user".to_string(),
        current_uid().to_string(),
        "-p".to_string(),
        "Linger".to_string(),
    ];
    let result = runner.run("loginctl", &args).ok()?;
    (result.success && result.stdout.lines().any(|line| line.trim() == "Linger=no")).then_some(
        "CortexKit and all its work stop when you log out of this computer. To keep it running, type this once: loginctl enable-linger",
    )
}

pub struct SystemCommandRunner;

/// Windows PowerShell by its full path. The app that starts `ck` can have a `PATH`
/// without its folder, and a folder earlier in `PATH` can have another program of
/// this name.
fn powershell_program() -> PathBuf {
    #[cfg(feature = "test-support")]
    if let Some(stand_in) = std::env::var_os("CK_TEST_POWERSHELL") {
        return stand_in.into();
    }
    #[cfg(windows)]
    if let Ok(windows) = subc_os::windows_spawn::windows_folder() {
        let program = subc_os::windows_spawn::powershell_folder(&windows).join("powershell.exe");
        if program.is_file() {
            return program;
        }
    }
    "powershell.exe".into()
}

pub(super) fn powershell_command() -> Command {
    let mut command = Command::new(powershell_program());
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        // PowerShell can write to the console host even with captured output.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

fn system_command(program: &str) -> Command {
    if program == "powershell.exe" {
        return powershell_command();
    }
    let mut command = Command::new(program);
    // Some answers of these programs can only be told apart by their text, which would
    // otherwise come in the language of the account.
    if matches!(program, "systemctl" | "loginctl" | "launchctl") {
        command.env("LC_ALL", "C");
    }
    if matches!(program, "systemctl" | "loginctl") {
        user_manager::find_for(&mut command);
    }
    command
}

impl CommandRunner for SystemCommandRunner {
    fn announce_restart(&mut self, connection: Option<&Path>) -> Result<(), String> {
        lifecycle::announce_restart(connection)
    }

    fn end_service(&mut self, daemon: &Path, connection: Option<&Path>, limit: Duration) -> bool {
        lifecycle::end_by_itself(self, daemon, connection, limit, lifecycle::ask_to_end)
    }

    fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
        let output = system_command(program)
            .args(args)
            .output()
            .map_err(|error| format!("could not run {program}: {error}"))?;
        super::presentation::command_output(program, args, &output);
        Ok(CommandResult {
            success: output.status.success(),
            exit_code: output.status.code(),
            stdout: if program == "schtasks.exe" && args.last().is_some_and(|arg| arg == "/XML") {
                login_start::decode_task_xml(&output.stdout)
            } else {
                String::from_utf8_lossy(&output.stdout).into_owned()
            },
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

pub fn runtime_paths(
    platform: RuntimePlatform,
    binary_home: &Path,
    user_home: &Path,
) -> RuntimePaths {
    let daemon = if platform == RuntimePlatform::Macos {
        super::daemon_bundle::executable(binary_home)
    } else {
        binary_home.join(platform_binary("ck-subc"))
    };
    let config_store_root = binary_home
        .parent()
        .unwrap_or(binary_home)
        .join("config-store");
    let definition = match platform {
        RuntimePlatform::Macos => user_home
            .join("Library")
            .join("LaunchAgents")
            .join("cortexkit.subc.plist"),
        RuntimePlatform::Linux => user_home
            .join(".config")
            .join("systemd")
            .join("user")
            .join("cortexkit-subc.service"),
        // Setup passes its data directory's bin folder, including in an isolated home.
        RuntimePlatform::Windows => binary_home
            .parent()
            .unwrap_or(binary_home)
            .join(WINDOWS_TASK_FILE),
    };
    RuntimePaths {
        definition,
        daemon,
        config_store_root,
    }
}

/// Resolve the service definition used by this installation. Linux honors the
/// user manager's search path; Windows keeps an installation at its recorded path.
pub fn session_runtime_paths(
    platform: RuntimePlatform,
    binary_home: &Path,
    user_home: &Path,
) -> Result<RuntimePaths, String> {
    let mut paths = runtime_paths(platform, binary_home, user_home);
    match platform {
        RuntimePlatform::Linux => {
            paths.definition =
                super::systemd_unit::session_unit_path(user_home, &mut SystemCommandRunner);
        }
        RuntimePlatform::Windows => {
            let root = binary_home.parent().unwrap_or(binary_home);
            let inventory = Inventory::load_snapshot(
                root.join("installer-manifest.json"),
                &super::model::PlatformObservation::current().to_string(),
            )?;
            paths.definition =
                windows_definition_path(&paths, user_home, &inventory, &mut SystemCommandRunner)?;
        }
        RuntimePlatform::Macos => {}
    }
    Ok(paths)
}

pub(in crate::setup) fn windows_definition_path(
    paths: &RuntimePaths,
    user_home: &Path,
    inventory: &Inventory,
    runner: &mut impl CommandRunner,
) -> Result<PathBuf, String> {
    let new = &paths.definition;
    let old = user_home.join(WINDOWS_TASK_FILE);
    if old == *new {
        return Ok(old);
    }
    let registration = |path| inventory.owns_path("runtime-registration", path);
    let definition = |path: &Path| inventory.entry_for_path("runtime-definition", path);
    // The registration receipt identifies the XML even when its contents have
    // been edited. Keep using that path so the existing ownership check can refuse.
    match (registration(&old), registration(new)) {
        (true, false) => return Ok(old),
        (false, true) => return Ok(new.clone()),
        (false, false) => match (definition(&old), definition(new)) {
            (Some(_), None) => return Ok(old),
            (None, Some(_)) => return Ok(new.clone()),
            (None, None) => {
                return if windows_task_registered(runner)? {
                    Ok(old)
                } else {
                    Ok(new.clone())
                };
            }
            (Some(_), Some(_)) => {}
        },
        (true, true) => {}
    }

    // Task Scheduler stores the XML, not the filename it was imported from.
    // Two receipts can be resolved only if exactly one owned file matches it.
    let refusal = || {
        format!(
            "refusal: cannot tell which file defines the CortexKit task: {} or {}; neither file was changed",
            old.display(),
            new.display()
        )
    };
    let registered =
        export_windows_task(runner).map_err(|error| format!("{}: {error}", refusal()))?;
    if !registered.success {
        return Err(refusal());
    }
    let user = current_windows_user().map_err(|error| format!("{}: {error}", refusal()))?;
    let matches = |path: &Path| -> Option<bool> {
        let row = definition(path)?;
        use std::io::Read as _;
        let mut text = String::new();
        subc_os::open_regular_nofollow(path)
            .ok()?
            .read_to_string(&mut text)
            .ok()?;
        if !definition_trusted(RuntimePlatform::Windows, paths, row, &text) {
            return None;
        }
        Some(
            windows_task_difference(&text, &registered.stdout, &[&user])
                .ok()?
                .is_none(),
        )
    };
    match (matches(&old), matches(new)) {
        (Some(true), Some(false)) => Ok(old),
        (Some(false), Some(true)) => Ok(new.clone()),
        _ => Err(refusal()),
    }
}

/// How long the service manager lets the daemon run after asking it to stop,
/// before it SIGKILLs it: launchd `ExitTimeOut` (default 20 s) and systemd
/// `TimeoutStopSec` (default 90 s), set to the same value on both.
///
/// The daemon's announced shutdown takes up to 28.25 s: a 0.5 s notice, a 2 s
/// drain, then each child's own drain budget capped at 25 s
/// (`CHILD_SHUTDOWN_CAP` in subc-daemon's child_roster.rs) plus 0.75 s to
/// SIGKILL and reap a straggler. It must finish before this timeout. Modules
/// lead their own process groups, so a daemon killed mid-stop leaves behind
/// whatever it had not ended yet, and a `protocol: "none"` child (which never
/// sees EOF) would be orphaned. launchd's 20 s default is below 28.25 s; 35 s
/// leaves a margin of several seconds.
pub const DAEMON_STOP_TIMEOUT_SECS: u64 = 35;

// macOS otherwise attributes a LaunchAgent's background activity and Login Items
// entry to the signing certificate holder's personal name. This association makes
// it show CortexKit.app ("CortexKit") instead. Setup places that app, signed by
// the same team as the service, before registering either LaunchAgent.
const MACOS_ASSOCIATED_BUNDLE_IDENTIFIERS: &str =
    "<key>AssociatedBundleIdentifiers</key><array><string>io.cortexkit.menu</string></array>";
const MACOS_INTERACTIVE: &str = "<key>ProcessType</key><string>Interactive</string>";

pub(super) fn without_macos_process_type(text: &str) -> String {
    text.replacen(MACOS_INTERACTIVE, "", 1)
}

/// The two exact owned templates for the launchd policy change, using the
/// service's own homes rather than the terminal's environment.
pub(crate) fn macos_process_type_templates(
    paths: &RuntimePaths,
    text: &str,
) -> Result<(String, String), String> {
    let homes = homes_in(&paths.definition, text)?;
    let new = definition_with(RuntimePlatform::Macos, paths, &homes)?;
    let old = without_macos_process_type(&new);
    Ok((old, new))
}

// Tests render definitions without going through setup's error path.
#[cfg(test)]
fn desired_definition(platform: RuntimePlatform, paths: &RuntimePaths) -> String {
    let windows_user = if platform == RuntimePlatform::Windows {
        current_windows_user().unwrap_or_else(|error| panic!("{error}"))
    } else {
        String::new()
    };
    desired_definition_for_user(platform, paths, &windows_user)
}

#[cfg(test)]
fn desired_definition_for_user(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    windows_user: &str,
) -> String {
    render_definition(platform, paths, &ServiceHomes::default(), windows_user)
}

/// The definition that setup writes: a new service gets the folders of this
/// setup, and an installed one keeps its own.
pub(crate) fn desired_definition_checked(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
) -> Result<String, String> {
    definition_with(
        platform,
        paths,
        &homes_of_setup(platform, &paths.definition)?,
    )
}

/// The definition that an update writes. The service keeps the folders it has,
/// also where the terminal names others: its data lies there.
pub(in crate::setup) fn updated_definition(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
) -> Result<String, String> {
    match fs::read_to_string(&paths.definition) {
        Ok(current) => {
            let homes = homes_in(&paths.definition, &current)?;
            definition_with(platform, paths, &homes)
        }
        Err(_) => desired_definition_checked(platform, paths),
    }
}

/// The folders that a definition names. A new definition must not lose one, so
/// it's an error when one can't be read.
fn homes_in(definition: &Path, text: &str) -> Result<ServiceHomes, String> {
    ServiceHomes::read_definition(text).map_err(|name| {
        format!(
            "{name} in {} can't be read, so this file stays as it is. Correct that line, then try again.",
            definition.display()
        )
    })
}

/// The data folder and the settings folder of a service whose environment and
/// definition name none.
pub(super) fn usual_homes() -> Result<(PathBuf, PathBuf), String> {
    let home = super::user_home()?;
    if !cfg!(windows) {
        return Ok((home.join(".local").join("share"), home.join(".config")));
    }
    let folder = |name: &str, usual: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join("AppData").join(usual), PathBuf::from)
    };
    Ok((
        folder("LOCALAPPDATA", "Local"),
        folder("APPDATA", "Roaming"),
    ))
}

/// The folder that this process's environment names in a variable.
fn folder_here(name: &str) -> Result<Option<PathBuf>, String> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(|value| {
            std::path::absolute(value).map_err(|error| format!("could not resolve {name}: {error}"))
        })
        .transpose()
}

fn has_settings(config_home: &Path) -> bool {
    config_home.join("cortexkit").join("subc.jsonc").is_file()
}

/// The data folder and the settings folder for the definition that setup
/// writes, where they aren't the usual ones. The service manager doesn't read
/// the shell's start files, so the service learns them only from its
/// definition. A Windows task has no place for them.
///
/// An installed service keeps the folders that its definition names, and a
/// usual folder that it has worked with: moved to another one, it would start
/// without its data.
fn homes_of_setup(platform: RuntimePlatform, definition: &Path) -> Result<ServiceHomes, String> {
    if platform == RuntimePlatform::Windows {
        return Ok(ServiceHomes::default());
    }
    let (usual_data, usual_config) = usual_homes()?;
    let here = ServiceHomes {
        data: folder_here(DATA_HOME)?.filter(|folder| *folder != usual_data),
        config: folder_here(CONFIG_HOME)?.filter(|folder| *folder != usual_config),
    };
    let Ok(current) = fs::read_to_string(definition) else {
        return Ok(here);
    };
    let service = homes_in(definition, &current)?;
    let data_stays = has_module_data(&usual_data.join("cortexkit"));
    let config_stays = has_settings(&usual_config);
    Ok(ServiceHomes {
        data: service.data.or(here.data.filter(|_| !data_stays)),
        config: service.config.or(here.config.filter(|_| !config_stays)),
    })
}

/// Refuses when a variable of this process names another folder than the
/// installed service uses. Setup and the programs that it starts would read and
/// write files there that the service never sees.
pub(super) fn refuse_other_folders(definition: &Path) -> Result<(), String> {
    let Ok(current) = fs::read_to_string(definition) else {
        return Ok(());
    };
    // Whether this file is setup's own is checked later, with the installation.
    let service = ServiceHomes::in_definition(&current);
    let (usual_data, usual_config) = usual_homes()?;
    let mut others = Vec::new();

    // On Windows, an installation is always below LOCALAPPDATA.
    if let Some(here) = folder_here(DATA_HOME)?.filter(|_| !cfg!(windows)) {
        let used = service.data.unwrap_or(usual_data);
        let installed_in = |data: &Path| {
            data.join("cortexkit")
                .join("installer-manifest.json")
                .exists()
        };
        // An installation can be in this folder although its service keeps its
        // data in the usual one: earlier versions of setup didn't tell the
        // service about the variable.
        if here != used && !installed_in(&here) && installed_in(&used) {
            others.push((DATA_HOME, here, used));
        }
    }
    if let Some(here) = folder_here(CONFIG_HOME)? {
        let used = match service.config {
            Some(named) => Some(named),
            // The user manager found the unit in this folder, so it has the
            // variable, too, and passes it on to the service.
            None if definition.starts_with(here.join("systemd")) => None,
            None => Some(usual_config).filter(|usual| has_settings(usual)),
        };
        if let Some(used) = used.filter(|used| *used != here) {
            others.push((CONFIG_HOME, here, used));
        }
    }
    if others.is_empty() {
        return Ok(());
    }
    let differences: String = others
        .iter()
        .map(|(name, here, used)| {
            format!(
                "The installed CortexKit service uses {}, but {name} is set to {}. ",
                used.display(),
                here.display()
            )
        })
        .collect();
    let names: Vec<_> = others.iter().map(|(name, ..)| *name).collect();
    Err(format!(
        "{differences}Nothing was changed. Remove {} from this terminal, then try again.",
        names.join(" and ")
    ))
}

fn has_module_data(folder: &Path) -> bool {
    // The service makes its run directory at every start, also before it has a module.
    fs::read_dir(folder).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().is_dir() && entry.file_name() != "run")
    })
}

// Setup resolves the Windows account first so a missing account is a setup
// error with a message rather than a panic.
fn definition_with(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    homes: &ServiceHomes,
) -> Result<String, String> {
    let mut paths = paths.clone();
    paths.config_store_root = std::path::absolute(&paths.config_store_root)
        .map_err(|error| format!("could not resolve config store path: {error}"))?;
    let windows_user = if platform == RuntimePlatform::Windows {
        current_windows_user()?
    } else {
        String::new()
    };
    Ok(render_definition(platform, &paths, homes, &windows_user))
}

fn render_definition(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    homes: &ServiceHomes,
    windows_user: &str,
) -> String {
    let raw_daemon = paths.daemon.to_string_lossy();
    let raw_store = paths.config_store_root.to_string_lossy();
    let store = match platform {
        RuntimePlatform::Linux => systemd_argument(&raw_store),
        RuntimePlatform::Macos => xml_text(&raw_store),
        RuntimePlatform::Windows => xml_text(&windows_argument(&raw_store)),
    };
    let daemon = match platform {
        RuntimePlatform::Linux => systemd_argument(&raw_daemon),
        RuntimePlatform::Macos | RuntimePlatform::Windows => xml_text(&raw_daemon),
    };
    let windows_user = xml_text(windows_user);
    let task_name = xml_text(platform.identifier());
    let environment = definition_environment(platform, homes);
    match platform {
        // NO AbandonProcessGroup, deliberately. launchd's default kills what is
        // left in the job's process group when the daemon exits. Supervised
        // modules lead their own process groups, so that kill no longer reaches
        // them (the daemon closes their connections and ends any stragglers
        // itself before exiting). What it still reaches is any process the
        // daemon started that is not a supervised module, which is a cleanup
        // worth keeping.
        //
        // Restart only failed exits: SIGTERM drains and exits 0 on purpose.
        // Ten seconds between launches bounds a crash loop to six starts/minute
        // without delaying recovery for long. ExitTimeOut is the stop timeout,
        // see DAEMON_STOP_TIMEOUT_SECS.
        RuntimePlatform::Macos => format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>cortexkit.subc</string>{MACOS_ASSOCIATED_BUNDLE_IDENTIFIERS}{MACOS_INTERACTIVE}<key>ProgramArguments</key><array><string>{daemon}</string><string>--config-store-root</string><string>{store}</string></array>{environment}<key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>ThrottleInterval</key><integer>10</integer><key>ExitTimeOut</key><integer>{DAEMON_STOP_TIMEOUT_SECS}</integer></dict></plist>\n"
        ),
        // KillMode=mixed: stopping the unit sends SIGTERM to the daemon only,
        // and SIGKILLs the rest of the cgroup after the daemon has exited.
        // The default (control-group) signals every process in the cgroup at
        // once, and module cgroups are delegated subgroups of this unit's, so
        // modules were hit at the same moment the daemon was asked to
        // announce the shutdown, before the notice, the drain, or the EOF
        // teardown that follows. With mixed, the daemon runs that sequence and
        // ends its own children first; the final SIGKILL only catches what it
        // could not. TimeoutStopSec is the stop timeout, see
        // DAEMON_STOP_TIMEOUT_SECS.
        RuntimePlatform::Linux => format!(
            "[Unit]\nDescription=CortexKit subconscious daemon\n\n[Service]\nExecStart={daemon} --config-store-root {store}\n{environment}Restart=on-failure\nDelegate=yes\nDelegateSubgroup=daemon\nKillMode=mixed\nTimeoutStopSec={DAEMON_STOP_TIMEOUT_SECS}\n\n[Install]\nWantedBy=default.target\n"
        ),
        // The Task Scheduler schema namespace is not decoration: `schtasks
        // /Create /XML` refuses a Task element without it ("contains an
        // element or attribute from an unexpected namespace"), and only a
        // real schtasks says so. The fake runner the unit tests drive accepts
        // any bytes, which is how this shipped without it; the test on this
        // template pins the namespace for that reason.
        // One minute spaces crash retries; 255 attempts is the largest count
        // allowed by the schema's unsignedByte (over four hours of retries).
        // Remove runtime/battery limits so power changes do not stop the daemon.
        RuntimePlatform::Windows => format!(
            "<Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><RegistrationInfo><URI>{task_name}</URI></RegistrationInfo><Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{windows_user}</UserId></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{windows_user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable><WakeToRun>false</WakeToRun><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure></Settings><Actions Context=\"Author\"><Exec><Command>{daemon}</Command><Arguments>--config-store-root {store}</Arguments></Exec></Actions></Task>\n"
        ),
    }
}

/// The part of a definition that names folders for the service, empty where it
/// uses the usual ones. `ServiceHomes::in_definition` reads it back.
fn definition_environment(platform: RuntimePlatform, homes: &ServiceHomes) -> String {
    let set: Vec<_> = [(DATA_HOME, &homes.data), (CONFIG_HOME, &homes.config)]
        .into_iter()
        .filter_map(|(name, folder)| Some((name, folder.as_ref()?.to_string_lossy())))
        .collect();
    match platform {
        RuntimePlatform::Macos if !set.is_empty() => {
            let entries: String = set
                .iter()
                .map(|(name, folder)| {
                    format!("<key>{name}</key><string>{}</string>", xml_text(folder))
                })
                .collect();
            format!("<key>EnvironmentVariables</key><dict>{entries}</dict>")
        }
        // A dollar sign has no special meaning here, unlike in ExecStart.
        RuntimePlatform::Linux => set
            .iter()
            .map(|(name, folder)| {
                format!(
                    "Environment={}\n",
                    systemd_quoted(&format!("{name}={folder}"))
                )
            })
            .collect(),
        RuntimePlatform::Macos | RuntimePlatform::Windows => String::new(),
    }
}

// Windows exposes the current logon account as USERDOMAIN and USERNAME. Using
// both scopes the task to this account instead of requiring permission to
// register a task for every user.
#[cfg(windows)]
fn current_windows_user() -> Result<String, String> {
    let read = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                format!("cannot register the logon task: {name} is not set, so the current Windows account is unknown")
            })
    };
    Ok(format!("{}\\{}", read("USERDOMAIN")?, read("USERNAME")?))
}

// Only tests render Windows task definitions on other hosts; they get a stable account.
#[cfg(not(windows))]
fn current_windows_user() -> Result<String, String> {
    Ok("TESTDOMAIN\\testuser".to_string())
}

fn xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// ExecStart is parsed by systemd, not a shell: quotes keep spaces in one
/// argument and doubled percent/dollar signs prevent manager expansion.
fn systemd_argument(value: &str) -> String {
    systemd_quoted(&value.replace('$', "$$"))
}

fn systemd_quoted(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

// Task Scheduler passes Arguments as a Windows command line, not an argv array.
// Backslashes before quotes (including the closing quote) must be doubled.
fn windows_argument(value: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for character in value.chars() {
        if character == '\\' {
            backslashes += 1;
            continue;
        }
        if character == '"' {
            quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
        } else {
            quoted.push_str(&"\\".repeat(backslashes));
        }
        quoted.push(character);
        backslashes = 0;
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// The service's persistent login switch, independent of registration and liveness.
pub(crate) mod login_start {
    use super::{current_uid, CommandResult, CommandRunner, RuntimePaths, RuntimePlatform};

    #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum State {
        On,
        Off,
        Unknown,
    }

    impl std::fmt::Display for State {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(match self {
                Self::On => "on",
                Self::Off => "off",
                Self::Unknown => "unknown",
            })
        }
    }

    pub(crate) fn read(
        platform: RuntimePlatform,
        paths: &RuntimePaths,
        runner: &mut (impl CommandRunner + ?Sized),
    ) -> State {
        let unit = platform.identifier();
        match platform {
            RuntimePlatform::Linux => runner
                .run("systemctl", &linux_query_args())
                .map_or(State::Unknown, |result| linux_state(&result)),
            RuntimePlatform::Macos => {
                let args = ["print-disabled".into(), format!("gui/{}", current_uid())];
                match runner.run("launchctl", &args) {
                    Ok(result) if result.success && paths.definition.is_file() => {
                        macos_state(&result.stdout, unit)
                    }
                    _ => State::Unknown,
                }
            }
            RuntimePlatform::Windows => {
                let args = ["/Query".into(), "/TN".into(), unit.into(), "/XML".into()];
                match runner.run("schtasks.exe", &args) {
                    Ok(result) if result.success => windows_state(&result.stdout),
                    _ => State::Unknown,
                }
            }
        }
    }

    /// Only read-back confirms a change. On failure, return the actual reading.
    pub(crate) fn set(
        platform: RuntimePlatform,
        paths: &RuntimePaths,
        enabled: bool,
        runner: &mut (impl CommandRunner + ?Sized),
    ) -> Result<(), State> {
        let unit = platform.identifier();
        let verb = if enabled { "enable" } else { "disable" };
        let (program, args) = match platform {
            RuntimePlatform::Linux => {
                ("systemctl", vec!["--user".into(), verb.into(), unit.into()])
            }
            RuntimePlatform::Macos => (
                "launchctl",
                vec![verb.into(), format!("gui/{}/{unit}", current_uid())],
            ),
            RuntimePlatform::Windows => (
                "schtasks.exe",
                vec![
                    "/Change".into(),
                    "/TN".into(),
                    unit.into(),
                    if enabled { "/ENABLE" } else { "/DISABLE" }.into(),
                ],
            ),
        };
        let _ = runner.run(program, &args);
        let observed = read(platform, paths, runner);
        let requested = if enabled { State::On } else { State::Off };
        if observed == requested {
            Ok(())
        } else {
            Err(observed)
        }
    }

    pub(crate) fn linux_query_args() -> [String; 3] {
        [
            "--user".into(),
            "is-enabled".into(),
            RuntimePlatform::Linux.identifier().into(),
        ]
    }

    pub(crate) fn linux_state(result: &CommandResult) -> State {
        match result.stdout.trim() {
            "enabled" if result.success => State::On,
            // is-enabled exits 1 for an installed unit that isn't enabled.
            "disabled" | "masked" | "masked-runtime"
                if result.success || result.exit_code == Some(1) =>
            {
                State::Off
            }
            _ => State::Unknown,
        }
    }

    fn macos_state(stdout: &str, unit: &str) -> State {
        for line in stdout.lines() {
            let Some((label, value)) = line.split_once("=>") else {
                continue;
            };
            if label.trim().trim_matches('"') == unit {
                return match value.trim() {
                    "disabled" | "true" => State::Off,
                    "enabled" | "false" => State::On,
                    _ => State::Unknown,
                };
            }
        }
        // A LaunchAgent with no override uses its default (enabled).
        State::On
    }

    pub(in crate::setup) fn decode_task_xml(bytes: &[u8]) -> String {
        // schtasks can emit UTF-16LE when writing XML to redirected stdout.
        let utf16 = bytes
            .strip_prefix(&[0xff, 0xfe])
            .or_else(|| bytes.starts_with(b"<\0").then_some(bytes));
        if let Some(bytes) = utf16 {
            let (pairs, rest) = bytes.as_chunks::<2>();
            if !rest.is_empty() {
                return String::new();
            }
            let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
            return String::from_utf16(&units).unwrap_or_default();
        }
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn windows_state(stdout: &str) -> State {
        let Ok(document) = roxmltree::Document::parse(stdout) else {
            return State::Unknown;
        };
        let task = document.root_element();
        if !task.has_tag_name("Task") {
            return State::Unknown;
        }
        let namespace = task.tag_name().namespace();
        let tag = |node: &roxmltree::Node<'_, '_>, name| {
            node.has_tag_name(name) && node.tag_name().namespace() == namespace
        };
        let enabled = task
            .children()
            .find(|node| tag(node, "Settings"))
            .and_then(|settings| settings.children().find(|node| tag(node, "Enabled")));
        match enabled.map(|node| node.text().map(str::trim)) {
            Some(Some("false")) => State::Off,
            None | Some(Some("true")) => State::On,
            _ => State::Unknown,
        }
    }
}

/// Query persistence and current liveness independently. A registration that
/// starts only at a later login is not reported as a running daemon.
pub fn observe<R: CommandRunner>(
    platform: RuntimePlatform,
    runner: &mut R,
) -> Result<RuntimeStatus, String> {
    let registered = match platform {
        RuntimePlatform::Macos => {
            runner
                .run(
                    "launchctl",
                    &[
                        "print".to_string(),
                        format!("gui/{}/{}", current_uid(), platform.identifier()),
                    ],
                )?
                .success
        }
        RuntimePlatform::Linux => {
            let result = runner.run("systemctl", &login_start::linux_query_args())?;
            result.success || login_start::linux_state(&result) == login_start::State::Off
        }
        RuntimePlatform::Windows => windows_task_registered(runner)?,
    };
    // A missing task can't run, and its state is slow to ask for.
    let live =
        (registered || platform != RuntimePlatform::Windows) && service_live(platform, runner)?;
    Ok(RuntimeStatus { registered, live })
}

fn windows_task_registered(runner: &mut impl CommandRunner) -> Result<bool, String> {
    Ok(runner
        .run(
            "schtasks.exe",
            &["/Query", "/TN", RuntimePlatform::Windows.identifier()].map(str::to_owned),
        )?
        .success)
}

/// Verify registration independently of the login switch when it must be preserved.
pub(super) fn observe_preserving_login<R: CommandRunner>(
    platform: RuntimePlatform,
    runner: &mut R,
) -> Result<RuntimeStatus, String> {
    if platform != RuntimePlatform::Linux {
        return observe(platform, runner);
    }
    Ok(RuntimeStatus {
        registered: super::systemd_unit::loaded_fragment(runner)?.is_some(),
        live: service_live(platform, runner)?,
    })
}

fn service_live<R: CommandRunner>(
    platform: RuntimePlatform,
    runner: &mut R,
) -> Result<bool, String> {
    Ok(match platform {
        RuntimePlatform::Macos => {
            let result = runner.run(
                "launchctl",
                &[
                    "print".to_string(),
                    format!("gui/{}/{}", current_uid(), platform.identifier()),
                ],
            )?;
            result.success && result.stdout.contains("state = running")
        }
        RuntimePlatform::Linux => {
            runner
                .run(
                    "systemctl",
                    &[
                        "--user".to_string(),
                        "is-active".to_string(),
                        platform.identifier().to_string(),
                    ],
                )?
                .success
        }
        RuntimePlatform::Windows => windows_task::state(runner)? == windows_task::State::Running,
    })
}

const UNRECOGNIZED_DEFINITION: &str = "unrecognized or user-edited contents";
const EDITED_DEFINITION: &str = "user-edited contents differ from setup's recorded definition";
const EDITED_TASK: &str = "(user-edited task)";

pub(super) fn definition_was_edited(paths: &RuntimePaths, reason: &str) -> bool {
    reason
        .strip_prefix(&format!(
            "service definition {}: ",
            paths.definition.display()
        ))
        .and_then(|reason| reason.strip_suffix("; nothing will be overwritten"))
        .is_some_and(|reason| {
            matches!(reason, UNRECOGNIZED_DEFINITION | EDITED_DEFINITION)
                || reason.ends_with(EDITED_TASK)
        })
}

/// Compare only parsed values; a legacy inventory row is trusted only when its
/// contents match a previously generated template for this path and account.
pub fn definition_state<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    status: RuntimeStatus,
    runner: &mut R,
    inventory: &Inventory,
) -> Result<RuntimeState, String> {
    let refusal = |reason: &str| RuntimeState::Unowned {
        reason: format!(
            "service definition {}: {reason}; nothing will be overwritten",
            paths.definition.display()
        ),
    };
    let metadata = match fs::symlink_metadata(&paths.definition) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Setup's unit recorded at the other configuration root: `ensure`
            // moves it here, so this is a definition to rewrite, not a
            // stranger's registered service.
            if platform == RuntimePlatform::Linux {
                if let Some(old) =
                    super::systemd_unit::recorded_elsewhere(&paths.definition, inventory)
                {
                    let row = inventory
                        .entry_for_path("runtime-definition", &old)
                        .cloned()
                        .unwrap_or(Value::Null);
                    let is_file =
                        fs::symlink_metadata(&old).is_ok_and(|metadata| metadata.is_file());
                    if is_file
                        && fs::read_to_string(&old)
                            .is_ok_and(|text| definition_trusted(platform, paths, &row, &text))
                    {
                        return Ok(RuntimeState::Outdated { restart: false });
                    }
                }
            }
            return Ok(if status.registered {
                refusal("registered service has no owned definition file")
            } else {
                RuntimeState::Missing
            });
        }
        Err(error) => {
            return Err(format!(
                "could not inspect {}: {error}",
                paths.definition.display()
            ))
        }
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(refusal("not a regular setup-owned file"));
    }
    let Some(entry) = inventory.entry_for_path("runtime-definition", &paths.definition) else {
        return Ok(refusal("no inventory ownership"));
    };
    let current = fs::read_to_string(&paths.definition).map_err(|e| e.to_string())?;
    let Ok(parsed) = canonical(platform, &current) else {
        return Ok(refusal(UNRECOGNIZED_DEFINITION));
    };
    if !definition_trusted(platform, paths, entry, &current) {
        return Ok(refusal(EDITED_DEFINITION));
    }
    let desired = desired_definition_checked(platform, paths)?;
    #[cfg(feature = "test-support")]
    let query_task = std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_none();
    #[cfg(not(feature = "test-support"))]
    let query_task = true;
    // The unit is used by name: make sure the name means this file, or
    // setup's own unit at the other root while a move from there is under
    // way. Asked whether or not the unit is enabled: a loaded foreign unit
    // must not be started either.
    let elsewhere = if platform == RuntimePlatform::Linux {
        super::systemd_unit::recorded_elsewhere(&paths.definition, inventory)
    } else {
        None
    };
    if platform == RuntimePlatform::Linux && query_task {
        // The old file counts as setup's only while its contents are.
        let trusted_elsewhere: Vec<PathBuf> = elsewhere
            .iter()
            .filter(|old| {
                let row = inventory
                    .entry_for_path("runtime-definition", old)
                    .cloned()
                    .unwrap_or(Value::Null);
                super::systemd_unit::regular_contents(old)
                    .ok()
                    .flatten()
                    .is_some_and(|bytes| {
                        definition_trusted(platform, paths, &row, &String::from_utf8_lossy(&bytes))
                    })
            })
            .cloned()
            .collect();
        if let Err(error) = super::systemd_unit::refuse_foreign_fragment(
            &paths.definition,
            &trusted_elsewhere,
            runner,
        ) {
            return Ok(RuntimeState::Unowned {
                reason: error.trim_start_matches("refusal: ").to_string(),
            });
        }
    }
    if elsewhere.is_some() {
        // A move from the other root has not finished: `ensure` finishes it.
        return Ok(RuntimeState::Outdated { restart: false });
    }
    if platform == RuntimePlatform::Windows && status.registered && query_task {
        let result = export_windows_task(runner)?;
        if !result.success {
            return Err(format!(
                "could not read installed task definition: {}",
                result.explanation()
            ));
        }
        // The inventory-verified file proves what setup last registered, not
        // what this release wants. Compare against it to detect edits, then use
        // the current desired definition below to plan an owned upgrade.
        if let Some(field) =
            windows_task_difference(&current, &result.stdout, &[&current_windows_user()?])?
        {
            return Ok(refusal(&format!(
                "installed task differs at {field} {EDITED_TASK}"
            )));
        }
    }
    // Applying only the new launch policy does not justify stopping a live job.
    let policy_only = platform == RuntimePlatform::Macos
        && status.live
        && status.registered
        && same_desired_semantics(
            platform,
            &parsed,
            &canonical(platform, &without_macos_process_type(&desired))?,
        );
    if !policy_only && !same_desired_semantics(platform, &parsed, &canonical(platform, &desired)?) {
        Ok(RuntimeState::Outdated {
            restart: platform == RuntimePlatform::Macos && status.registered && status.live,
        })
    } else if !status.registered || !status.live {
        Ok(RuntimeState::Missing)
    } else {
        Ok(RuntimeState::Correct)
    }
}

/// Whether `text` is a definition setup wrote, for the inventory `row` that
/// records it: its parsed values equal the row's recorded semantics, or for
/// a row from before those were recorded, one of setup's earlier templates.
pub(super) fn definition_trusted(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    row: &Value,
    text: &str,
) -> bool {
    let Ok(parsed) = canonical(platform, text) else {
        return false;
    };
    match row.get("definition_semantics") {
        Some(recorded) => recorded
            .as_str()
            .is_some_and(|text| same_semantics(platform, text, &parsed)),
        // None of the earlier templates named folders.
        None => definition_with(platform, paths, &ServiceHomes::default()).is_ok_and(|desired| {
            legacy_definitions(platform, paths, &desired)
                .into_iter()
                .chain(desired_definition_checked(platform, paths))
                .any(|own| canonical(platform, &own).ok().as_ref() == Some(&parsed))
        }),
    }
}

fn legacy_definitions(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    desired: &str,
) -> Vec<String> {
    let mut definitions = vec![desired.to_string()];
    match platform {
        RuntimePlatform::Macos => {
            let previous = without_macos_process_type(desired);
            let old = previous.replace("<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>ThrottleInterval</key><integer>10</integer>", "");
            definitions.push(old.replace(
                &format!("<key>ExitTimeOut</key><integer>{DAEMON_STOP_TIMEOUT_SECS}</integer>"),
                "",
            ));
            definitions.push(old);
            definitions.push(previous);
        }
        RuntimePlatform::Windows => {
            if let (Some(start), Some(end)) =
                (desired.find("<Settings>"), desired.find("</Settings>"))
            {
                let mut old = desired.to_string();
                old.replace_range(start..end + "</Settings>".len(), "");
                definitions.push(old.clone());
                let user = xml_text(&current_windows_user().unwrap_or_default());
                let old = old.replace(&format!("<UserId>{user}</UserId>"), "");
                definitions.push(old.clone());
                definitions.push(old.replace(
                    " xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"",
                    "",
                ));
            }
        }
        RuntimePlatform::Linux => {
            let mut old =
                desired.replace(&format!("TimeoutStopSec={DAEMON_STOP_TIMEOUT_SECS}\n"), "");
            definitions.push(old.clone());
            old = old.replace("KillMode=mixed\n", "");
            definitions.push(old.clone());
            definitions.push(old.replace("Delegate=yes\nDelegateSubgroup=daemon\n", ""));
        }
    }
    if platform == RuntimePlatform::Linux {
        let raw = paths.daemon.to_string_lossy();
        let encoded = systemd_argument(&raw);
        definitions.extend(
            definitions
                .clone()
                .iter()
                .map(|text| text.replace(&encoded, &raw)),
        );
    }
    if platform == RuntimePlatform::Macos {
        if let Ok(binary_home) = super::daemon_bundle::binary_home(&paths.daemon) {
            let bundled = xml_text(&paths.daemon.to_string_lossy());
            let bare = xml_text(&binary_home.join("ck-subc").to_string_lossy());
            definitions.extend(
                definitions
                    .clone()
                    .iter()
                    .map(|text| text.replace(&bundled, &bare)),
            );
        }
    }
    // Before config-store-root was installed, these same templates launched
    // the daemon without arguments. Keep recognizing owned legacy definitions.
    definitions.extend(
        definitions
            .clone()
            .iter()
            .map(|text| without_config_store_argument(platform, text)),
    );
    if platform == RuntimePlatform::Macos {
        // Releases before the app association wrote every one of these templates
        // without that key. Accept all of those combinations, and no other id.
        definitions.extend(
            definitions
                .clone()
                .iter()
                .map(|text| text.replace(MACOS_ASSOCIATED_BUNDLE_IDENTIFIERS, "")),
        );
    }
    definitions
}

fn without_config_store_argument(platform: RuntimePlatform, text: &str) -> String {
    let (start_marker, end_marker) = match platform {
        RuntimePlatform::Macos => ("<string>--config-store-root</string><string>", "</string>"),
        RuntimePlatform::Linux => (" --config-store-root ", "\n"),
        RuntimePlatform::Windows => ("<Arguments>--config-store-root ", "</Arguments>"),
    };
    let mut legacy = text.to_string();
    if let Some(start) = text.find(start_marker) {
        let value_start = start + start_marker.len();
        if let Some(end) = text[value_start..].find(end_marker) {
            let end = value_start + end;
            let end = if platform == RuntimePlatform::Linux {
                end
            } else {
                end + end_marker.len()
            };
            legacy.replace_range(start..end, "");
        }
    }
    legacy
}

#[cfg(test)]
pub fn ensure<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    status: RuntimeStatus,
    runner: &mut R,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let desired = desired_definition_checked(platform, paths)?;
    let current = fs::read_to_string(&paths.definition).ok();
    let desired_semantics = canonical(platform, &desired)?;
    let current_semantics = current
        .as_deref()
        .and_then(|text| canonical(platform, text).ok());
    let needs_definition = current_semantics
        .as_ref()
        .is_none_or(|current| !same_desired_semantics(platform, current, &desired_semantics))
        && !(platform == RuntimePlatform::Macos
            && status.live
            && status.registered
            && current_semantics.as_ref().is_some_and(|current| {
                canonical(platform, &without_macos_process_type(&desired))
                    .is_ok_and(|previous| same_desired_semantics(platform, current, &previous))
            }));
    if needs_definition && platform == RuntimePlatform::Macos && status.registered && status.live {
        let old = current.as_deref().unwrap_or("<missing definition>");
        let (line, before, after) = first_definition_difference(old, &desired);
        let domain = format!("gui/{}", current_uid());
        let quoted_path = format!(
            "'{}'",
            paths.definition.to_string_lossy().replace('\'', "'\"'\"'")
        );
        return Err(format!(
            "refusal: live launchd definition {} differs at line {line}: current {before:?}; desired {after:?}. Nothing was written. At a time you choose, stop it with `launchctl bootout {domain}/{}` and re-run `ck setup` to write and load the new definition. The manual load command is `launchctl bootstrap {domain} {quoted_path}`. Setup will not stop a running CortexKit service outside an explicitly planned reload.",
            paths.definition.display(), platform.identifier()
        ));
    }
    if let RuntimeState::Unowned { reason } =
        definition_state(platform, paths, status, runner, inventory)?
    {
        return Err(format!("refusal: {reason}"));
    }
    write_definition(
        platform,
        paths,
        &desired,
        needs_definition,
        if needs_definition {
            &desired_semantics
        } else {
            current_semantics.as_ref().expect("current definition")
        },
        inventory,
    )?;

    let mut live = status.live;
    if needs_definition && status.registered {
        if platform == RuntimePlatform::Macos {
            let args = vec![
                "bootout".into(),
                format!("gui/{}/{}", current_uid(), platform.identifier()),
            ];
            let result = runner.run("launchctl", &args)?;
            if !result.success {
                return Err(format!(
                    "could not unload stopped launchd job: {}",
                    result.explanation()
                ));
            }
        }
        if platform == RuntimePlatform::Windows {
            update_windows_task(paths, runner)?;
        } else {
            register(platform, paths, runner)?;
        }
        live = observe(platform, runner)?.live;
    }
    if !status.registered {
        register(platform, paths, runner)?;
        let mut fields = Map::new();
        fields.insert(
            "identifier".to_string(),
            Value::String(platform.identifier().to_string()),
        );
        inventory.record("runtime-registration", &paths.definition, fields);
        live = observe(platform, runner)?.live;
    }
    if !live {
        start(platform, paths, runner)?;
    }
    Ok(())
}

#[cfg(test)]
fn write_definition(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    desired: &str,
    needs_definition: bool,
    semantics: &str,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let store_root = std::path::absolute(&paths.config_store_root)
        .map_err(|error| format!("could not resolve config store path: {error}"))?;
    let store_parent = store_root
        .parent()
        .ok_or_else(|| "config store root has no parent".to_string())?;
    #[cfg(unix)]
    file_modes::ensure_owned_directory(store_parent, 0o700)?;
    #[cfg(windows)]
    subc_os::windows_acl::create_private_dir(store_parent).map_err(|error| {
        format!(
            "could not secure config store parent {}: {error}",
            store_parent.display()
        )
    })?;
    let semantics = semantics.to_owned();
    if needs_definition {
        let parent = paths.definition.parent().ok_or_else(|| {
            format!(
                "runtime definition {} has no parent",
                paths.definition.display()
            )
        })?;
        #[cfg(unix)]
        {
            file_modes::ensure_owned_directory(parent, 0o755)?;
            file_modes::write_atomic(&paths.definition, desired.as_bytes(), 0o644, 0o644)?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "could not create runtime directory {}: {error}",
                    parent.display()
                )
            })?;
            fs::write(&paths.definition, desired).map_err(|error| {
                format!(
                    "could not write runtime definition {}: {error}",
                    paths.definition.display()
                )
            })?;
        }
    }
    let mut fields = Map::new();
    fields.insert(
        "identifier".to_string(),
        Value::String(platform.identifier().to_string()),
    );
    inventory.record("runtime-definition", &paths.definition, fields);

    inventory.update_owned_string(
        "runtime-definition",
        &paths.definition,
        "definition_semantics",
        semantics,
    )?;
    inventory.save()
}

#[cfg(test)]
fn first_definition_difference<'a>(
    current: &'a str,
    desired: &'a str,
) -> (usize, &'a str, &'a str) {
    let mut old = current.lines();
    for (index, line) in desired.lines().enumerate() {
        let previous = old.next().unwrap_or("<absent>");
        if previous != line {
            return (index + 1, previous, line);
        }
    }
    (
        desired.lines().count() + 1,
        old.next().unwrap_or("<absent>"),
        "<absent>",
    )
}

/// Deregisters the daemon from its service manager and leaves no daemon
/// process behind.
///
/// `daemon_pid` is the pid the running daemon published in its connection
/// file, if one is readable; it is what Windows uses to stop a daemon whose
/// task is already gone. launchctl bootout and systemctl disable --now stop
/// the process they deregister and ignore it.
pub fn deregister<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    daemon_pid: Option<u32>,
    runner: &mut R,
) -> Result<(), String> {
    if platform == RuntimePlatform::Windows {
        // schtasks /Delete removes the task and leaves the daemon it started
        // running with its executable open, so the binary removal after it
        // is refused with "Access is denied". /End stops the task's process
        // while the task exists; the pid from the connection file covers a
        // daemon whose task was already deleted by an uninstall that failed
        // later. Both best-effort: a task or process that is already gone
        // must not fail the uninstall. A service that answers ends itself
        // first, so that a running tool call isn't cut.
        if !runner.end_service(&paths.daemon, None, END_LIMIT) {
            let _ = runner.run(
                "schtasks.exe",
                &[
                    "/End".to_string(),
                    "/TN".to_string(),
                    platform.identifier().to_string(),
                ],
            );
            if let Some(pid) = daemon_pid {
                let _ = runner.run(
                    "taskkill.exe",
                    &["/PID".to_string(), pid.to_string(), "/F".to_string()],
                );
            }
        }
    }
    if platform == RuntimePlatform::Linux {
        // `disable --now` acts on the unit by name: never on a unit the
        // manager loads from someone else's file.
        super::systemd_unit::refuse_foreign_fragment(&paths.definition, &[], runner)?;
    }
    let args = match platform {
        RuntimePlatform::Macos => vec![
            "bootout".to_string(),
            format!("gui/{}", current_uid()),
            paths.definition.to_string_lossy().into_owned(),
        ],
        RuntimePlatform::Linux => vec![
            "--user".to_string(),
            "disable".to_string(),
            "--now".to_string(),
            platform.identifier().to_string(),
        ],
        RuntimePlatform::Windows => vec![
            "/Delete".to_string(),
            "/HRESULT".to_string(),
            "/TN".to_string(),
            platform.identifier().to_string(),
            "/F".to_string(),
        ],
    };
    let program = match platform {
        RuntimePlatform::Macos => "launchctl",
        RuntimePlatform::Linux => "systemctl",
        RuntimePlatform::Windows => "schtasks.exe",
    };
    let result = runner.run(program, &args)?;
    if result.success {
        return Ok(());
    }
    // A registration that is already gone is deregistered. A previous
    // uninstall that failed after this step leaves exactly that state, and
    // the retry must get past it rather than refuse forever.
    let already_gone = if platform == RuntimePlatform::Windows {
        windows_task::is_missing(&result)
    } else {
        result.stderr.contains("Could not find") || result.stderr.contains("No such file")
    };
    if already_gone {
        return Ok(());
    }
    Err(format!(
        "could not deregister {}: `{program} {}` said: {}",
        platform.identifier(),
        args.join(" "),
        result.stderr.trim()
    ))
}

fn export_windows_task<R: CommandRunner>(runner: &mut R) -> Result<CommandResult, String> {
    let (path, name) = windows_task::path_and_name();
    export_windows_task_at(path, name, runner)
}

fn export_windows_task_at<R: CommandRunner>(
    task_path: &str,
    task_name: &str,
    runner: &mut R,
) -> Result<CommandResult, String> {
    let task_path = task_path.replace('\'', "''");
    let task_name = task_name.replace('\'', "''");
    let script = format!(
        r#"$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new(); $me=[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; $x=[xml](Export-ScheduledTask -TaskPath '{task_path}' -TaskName '{task_name}'); foreach($u in $x.SelectNodes('//*[local-name()="UserId"]')) {{ $sid=if($u.InnerText -like 'S-1-*') {{ [System.Security.Principal.SecurityIdentifier]::new($u.InnerText) }} else {{ ([System.Security.Principal.NTAccount]::new($u.InnerText)).Translate([System.Security.Principal.SecurityIdentifier]) }}; if($sid.Value -eq $me) {{ $u.InnerText=$env:USERDOMAIN+'\'+$env:USERNAME }} else {{ try {{ $u.InnerText=$sid.Translate([System.Security.Principal.NTAccount]).Value }} catch {{ $u.InnerText=$sid.Value }} }} }}; $x.OuterXml"#
    );
    runner.run(
        "powershell.exe",
        &[
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
    )
}

pub(super) fn update_windows_task<R: CommandRunner>(
    paths: &RuntimePaths,
    runner: &mut R,
) -> Result<(), String> {
    let (path, name) = windows_task::path_and_name();
    update_windows_task_at(paths, path, name, runner)
}

fn update_windows_task_at<R: CommandRunner>(
    paths: &RuntimePaths,
    task_path: &str,
    task_name: &str,
    runner: &mut R,
) -> Result<(), String> {
    let task_path = task_path.replace('\'', "''");
    let task_name = task_name.replace('\'', "''");
    let path = paths.definition.to_string_lossy().replace('\'', "''");
    // Set-ScheduledTask explicitly leaves the current instance unaffected.
    // Read settings from the generated XML rather than a second policy template.
    // Merge only generated fields so the update does not reset other scheduler
    // options, such as UseUnifiedSchedulingEngine, to New-ScheduledTaskSettingsSet defaults.
    let script = format!(
        r#"$ErrorActionPreference='Stop'; $x=[xml](Get-Content -LiteralPath '{path}' -Raw -Encoding UTF8); $v=$x.Task.Settings;
$s=New-ScheduledTaskSettingsSet -MultipleInstances $v.MultipleInstancesPolicy -AllowStartIfOnBatteries:(!$([bool]::Parse($v.DisallowStartIfOnBatteries))) -DontStopIfGoingOnBatteries:(!$([bool]::Parse($v.StopIfGoingOnBatteries))) -StartWhenAvailable:([bool]::Parse($v.StartWhenAvailable)) -RunOnlyIfNetworkAvailable:([bool]::Parse($v.RunOnlyIfNetworkAvailable)) -WakeToRun:([bool]::Parse($v.WakeToRun)) -ExecutionTimeLimit ([System.Xml.XmlConvert]::ToTimeSpan($v.ExecutionTimeLimit)) -RestartCount ([int]$v.RestartOnFailure.Count) -RestartInterval ([System.Xml.XmlConvert]::ToTimeSpan($v.RestartOnFailure.Interval));
$existing=(Get-ScheduledTask -TaskPath '{task_path}' -TaskName '{task_name}').Settings;
foreach($name in @('MultipleInstances','DisallowStartIfOnBatteries','StopIfGoingOnBatteries','StartWhenAvailable','RunOnlyIfNetworkAvailable','WakeToRun','ExecutionTimeLimit','RestartCount','RestartInterval')) {{ $existing.$name=$s.$name }};
$s=$existing;
$a=New-ScheduledTaskAction -Execute ([string]$x.Task.Actions.Exec.Command) -Argument ([string]$x.Task.Actions.Exec.Arguments);
$t=New-ScheduledTaskTrigger -AtLogOn -User ([string]$x.Task.Triggers.LogonTrigger.UserId);
$p=New-ScheduledTaskPrincipal -Id 'Author' -UserId ([string]$x.Task.Principals.Principal.UserId) -LogonType Interactive -RunLevel Limited;
Set-ScheduledTask -TaskPath '{task_path}' -TaskName '{task_name}' -Action $a -Trigger $t -Principal $p -Settings $s | Out-Null"#
    );
    let result = runner.run(
        "powershell.exe",
        &[
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script,
        ],
    )?;
    if !result.success {
        return Err(format!(
            "could not update scheduled task: {}",
            result.explanation()
        ));
    }
    Ok(())
}

/// The copy of a task definition that `schtasks` reads. It is gone when this is dropped.
struct TaskCopy(PathBuf);

impl TaskCopy {
    /// `schtasks` takes a file without a byte order mark for text in the computer's old
    /// code page, and a path with other letters would then name a folder that doesn't
    /// exist. The definition itself stays UTF-8, because its bytes are recorded.
    ///
    /// The copy lies beside the definition, where only the account can write.
    fn write(definition: &Path, xml: &str) -> Result<Self, String> {
        use std::io::Write as _;
        let nonce = getrandom::u64().map_err(|error| error.to_string())?;
        let path = definition.with_extension(format!("{nonce:x}.xml"));
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|error| format!("could not create {}: {error}", path.display()))?;
        let copy = Self(path);
        let bytes: Vec<u8> = std::iter::once(0xfeff)
            .chain(xml.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        file.write_all(&bytes)
            .map_err(|error| format!("could not write {}: {error}", copy.0.display()))?;
        Ok(copy)
    }
}

impl Drop for TaskCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn register_windows_task(
    definition: &Path,
    xml: &str,
    task_name: &str,
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    let copy = TaskCopy::write(definition, xml)?;
    let args = [
        "/Create",
        "/HRESULT",
        "/TN",
        task_name,
        "/XML",
        &copy.0.to_string_lossy(),
        "/F",
    ]
    .map(str::to_owned);
    let result = runner.run("schtasks.exe", &args)?;
    if result.success {
        return Ok(());
    }
    let explanation = result.explanation();
    if windows_task::is_access_denied(&result) {
        // Setup registers the task for the current account only, which
        // Windows allows without administrator rights. A denial here
        // usually means a policy forbids scheduled tasks. Elevating with a
        // different administrator account would register the daemon for
        // that account, so it is not suggested.
        return Err(format!(
            "could not register {task_name}: Task Scheduler refused to add a logon task for your account. ck setup needs no administrator rights for this, so a system policy may be blocking scheduled tasks. Task Scheduler said: {explanation}"
        ));
    }
    Err(format!(
        "could not register {task_name}: `schtasks.exe {}` said: {explanation}",
        args.join(" ")
    ))
}

fn read_windows_definition(definition: &Path) -> Result<String, String> {
    fs::read_to_string(definition)
        .map_err(|error| format!("could not read {}: {error}", definition.display()))
}

pub(crate) fn register<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
) -> Result<(), String> {
    register_with_start(platform, paths, runner, true)
}

pub(super) const TASK_NOT_UPDATED: &str =
    "The CortexKit task was not updated; run ck setup to finish.";

pub(super) fn enable_for_setup(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut impl CommandRunner,
) -> Result<(), String> {
    login_start::set(platform, paths, true, runner).map_err(|observed| {
        format!("CortexKit was not started: could not turn on login start (read back {observed}).")
    })
}

pub(super) fn register_without_start<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    login: login_start::State,
) -> Result<(), String> {
    match platform {
        RuntimePlatform::Macos => Ok(()),
        RuntimePlatform::Linux => register_with_start(platform, paths, runner, false),
        RuntimePlatform::Windows => {
            let enabled = match login {
                login_start::State::On => true,
                login_start::State::Off => false,
                login_start::State::Unknown => {
                    super::messages::notice(TASK_NOT_UPDATED.into());
                    return Ok(());
                }
            };
            // The on-disk definition describes the release, not the current login switch.
            let definition = read_windows_definition(&paths.definition)?;
            let xml = windows_task_with_enabled(&definition, enabled)?;
            register_windows_task(&paths.definition, &xml, platform.identifier(), runner)
        }
    }
}

fn windows_task_with_enabled(xml: &str, enabled: bool) -> Result<String, String> {
    let task = roxmltree::Document::parse(xml).map_err(|error| error.to_string())?;
    let task = task.root_element();
    let namespace = task.tag_name().namespace();
    let settings = task
        .children()
        .find(|node| node.has_tag_name("Settings") && node.tag_name().namespace() == namespace)
        .ok_or("task definition has no Settings element")?;
    let setting = format!("<Enabled>{enabled}</Enabled>");
    let mut result = xml.to_owned();
    if let Some(node) = settings
        .children()
        .find(|node| node.has_tag_name("Enabled") && node.tag_name().namespace() == namespace)
    {
        result.replace_range(node.range(), &setting);
    } else {
        let close = xml[settings.range()]
            .rfind("</")
            .ok_or("task definition has empty Settings")?;
        result.insert_str(settings.range().start + close, &setting);
    }
    Ok(result)
}

/// The apps of this installation, for macOS to know by name. Two places need it:
///
/// - The start file names the menu app (`MACOS_ASSOCIATED_BUNDLE_IDENTIFIERS`), and
///   macOS looks that up once, when it loads the file. Without it, Login Items on a
///   new computer showed the certificate holder's personal name.
/// - The modules' apps, for those that an older `ck` has placed: see
///   [`super::app_bundle::make_known`].
#[cfg(target_os = "macos")]
fn make_apps_known<R: CommandRunner>(
    paths: &RuntimePaths,
    account_home: Option<&Path>,
    runner: &mut R,
) {
    use super::app_bundle::{installed, make_known};
    // <data>/apps/Subconscious.app/Contents/MacOS/ck-subc
    let Some(data) = paths.daemon.ancestors().nth(5) else {
        return;
    };
    for app in installed(data) {
        make_known(&app, account_home, runner);
    }
}

fn register_with_start<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    start: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if platform == RuntimePlatform::Macos {
        make_apps_known(paths, subc_os::real_user_home_dir().ok().as_deref(), runner);
    }
    let (program, args) = match platform {
        RuntimePlatform::Macos => (
            "launchctl",
            vec![
                "bootstrap".to_string(),
                format!("gui/{}", current_uid()),
                paths.definition.to_string_lossy().into_owned(),
            ],
        ),
        RuntimePlatform::Linux => (
            "systemctl",
            vec!["--user".to_string(), "daemon-reload".to_string()],
        ),
        RuntimePlatform::Windows => {
            let xml = read_windows_definition(&paths.definition)?;
            return register_windows_task(&paths.definition, &xml, platform.identifier(), runner);
        }
    };
    let result = runner.run(program, &args)?;
    if !result.success {
        return Err(format!(
            "could not register {}: `{program} {}` said: {}",
            platform.identifier(),
            args.join(" "),
            result.explanation()
        ));
    }
    if platform == RuntimePlatform::Linux {
        super::systemd_unit::verify_fragment(&paths.definition, runner)?;
        if !start {
            return Ok(());
        }
        let result = runner.run(
            "systemctl",
            &[
                "--user".to_string(),
                "enable".to_string(),
                "--now".to_string(),
                platform.identifier().to_string(),
            ],
        )?;
        if !result.success {
            return Err(format!(
                "could not enable cortexkit-subc.service for the user session: systemctl said: {}",
                result.explanation()
            ));
        }
    }
    Ok(())
}

/// The installed daemon service as the service manager and its definition
/// describe it, for the app's daemon-down screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceFacts {
    /// The definition file is on disk.
    pub installed: bool,
    /// The service manager has the service registered: loaded by launchd,
    /// enabled for systemd, a registered task for Task Scheduler. The
    /// screen calls this "loaded".
    pub loaded: bool,
    /// Whether the definition asks for a restart when the daemon fails;
    /// `None` when there is no definition to read.
    pub restarts_on_failure: Option<bool>,
}

impl ServiceFacts {
    /// One line, such as "loaded · restarts on failure".
    pub fn summary(&self) -> String {
        if !self.installed {
            return "not installed · ck setup installs it".to_string();
        }
        let loaded = if self.loaded {
            "loaded"
        } else {
            "installed, not loaded"
        };
        match self.restarts_on_failure {
            Some(true) => format!("{loaded} · restarts on failure"),
            Some(false) => format!("{loaded} · doesn't restart on failure"),
            None => loaded.to_string(),
        }
    }
}

/// Reads the installed service's definition and asks the service manager
/// whether it is registered (see [`ServiceFacts::loaded`]). A failed query
/// counts as not registered.
pub fn service_facts<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
) -> ServiceFacts {
    let definition = fs::read_to_string(&paths.definition).ok();
    let loaded =
        definition.is_some() && observe(platform, runner).is_ok_and(|status| status.registered);
    ServiceFacts {
        installed: definition.is_some(),
        loaded,
        restarts_on_failure: definition
            .as_deref()
            .map(|text| definition_restarts_on_failure(platform, text)),
    }
}

/// Whether a service definition restarts the daemon after a failed exit:
/// launchd `KeepAlive`, systemd `Restart=on-failure`, `on-abnormal` or
/// `always`, Task
/// Scheduler `RestartOnFailure`.
fn definition_restarts_on_failure(platform: RuntimePlatform, text: &str) -> bool {
    match platform {
        RuntimePlatform::Macos => text.contains("<key>KeepAlive</key>"),
        RuntimePlatform::Linux => text.lines().any(|line| {
            matches!(
                line.trim(),
                "Restart=on-failure" | "Restart=always" | "Restart=on-abnormal"
            )
        }),
        RuntimePlatform::Windows => text.contains("<RestartOnFailure>"),
    }
}

/// Starts the installed, loaded service now, the way setup starts it. It
/// refuses a service the manager doesn't report as registered: registering
/// one is `ck setup`'s work, since it also writes and records the
/// definition.
pub fn start_installed<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
) -> Result<(), String> {
    start_installed_for_update(platform, paths, runner, None)
}

pub(super) fn start_installed_for_update<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<(), String> {
    if !paths.definition.exists() {
        return Err("the service isn't installed; run ck setup".to_string());
    }
    let status = observe(platform, runner)?;
    if !status.registered {
        return Err("the service isn't loaded; run ck setup".to_string());
    }
    if platform == RuntimePlatform::Linux {
        super::systemd_unit::verify_fragment(&paths.definition, runner)?;
    }
    if let Some(run) = run {
        run.check_stop()?;
        // A running service needs no start. If it goes away before the
        // connection opens, preflight must not start it behind the stop lock.
        if status.live {
            return Ok(());
        }
        run.before_change()?;
    }
    start(platform, paths, runner)
}

pub(crate) fn start<R: CommandRunner>(
    platform: RuntimePlatform,
    _paths: &RuntimePaths,
    runner: &mut R,
) -> Result<(), String> {
    let (program, args) = match platform {
        // Without `-k`: starts the job if it is not running and is a no-op if
        // it is. `-k` means kill-and-restart, which is an upgrade's verb, not
        // setup's ordinary start verb. Only an explicitly planned LaunchAgent
        // reload may stop a running daemon.
        RuntimePlatform::Macos => (
            "launchctl",
            vec![
                "kickstart".to_string(),
                format!("gui/{}/{}", current_uid(), platform.identifier()),
            ],
        ),
        // Start a registered unit without changing whether it starts at login.
        RuntimePlatform::Linux => (
            "systemctl",
            vec![
                "--user".to_string(),
                "start".to_string(),
                platform.identifier().to_string(),
            ],
        ),
        RuntimePlatform::Windows => (
            "schtasks.exe",
            vec![
                "/Run".to_string(),
                "/TN".to_string(),
                platform.identifier().to_string(),
            ],
        ),
    };
    let result = runner.run(program, &args)?;
    if result.success {
        Ok(())
    } else {
        Err(format!(
            "could not start {}: `{program} {}` said: {}",
            platform.identifier(),
            args.join(" "),
            result.explanation()
        ))
    }
}

pub(super) fn launch_preserving_login<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    runner: &mut R,
    login: login_start::State,
) -> Result<(), String> {
    let launch = |runner: &mut R| match platform {
        RuntimePlatform::Macos => register(platform, paths, runner),
        RuntimePlatform::Linux | RuntimePlatform::Windows => start(platform, paths, runner),
    };
    let temporary_enable = platform != RuntimePlatform::Linux && login == login_start::State::Off;
    let launched = if temporary_enable {
        let launched = login_start::set(platform, paths, true, runner)
            .map_err(|read| format!("Could not temporarily enable login start (read back {read})."))
            .and_then(|()| launch(runner));
        // A failed read-back does not prove that the switch stayed off.
        let restored = login_start::set(platform, paths, false, runner);
        if let Err(read) = restored {
            let restore = format!("Could not restore login start to off (read back {read}).");
            if let Err(error) = launched {
                return Err(format!("{error}\n{restore}\n{NOT_RESTARTED}"));
            }
            return Err(restore);
        }
        launched
    } else {
        launch(runner)
    };
    launched.map_err(|error| format!("{error}\n{NOT_RESTARTED}"))
}

const NOT_RESTARTED: &str = "CortexKit was not restarted; run ck stack start.";

pub(super) fn restart_preserving_login<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    connection: Option<&Path>,
    runner: &mut R,
    old: Option<&DaemonProcess>,
    login: login_start::State,
) -> Result<(), String> {
    let (program, args) = if platform == RuntimePlatform::Linux {
        super::systemd_unit::verify_fragment(&paths.definition, runner)?;
        (
            "systemctl".into(),
            vec!["--user".into(), "stop".into(), platform.identifier().into()],
        )
    } else {
        restart_commands(platform, &paths.definition).remove(0)
    };
    let _ = runner.announce_restart(connection);
    if platform == RuntimePlatform::Windows
        && runner.end_service(&paths.daemon, connection, END_LIMIT)
    {
        return launch_preserving_login(platform, paths, runner, login);
    }
    let output = runner.run(&program, &args)?;
    if platform == RuntimePlatform::Linux && !output.success {
        return Err(format!(
            "{program} {} failed: {}",
            args.join(" "),
            output.explanation()
        ));
    }
    wait_for_exit(
        runner,
        old,
        Duration::from_secs(DAEMON_STOP_TIMEOUT_SECS + 5),
    )?;
    launch_preserving_login(platform, paths, runner, login)
}

fn platform_binary(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Kill-and-restart the per-user daemon through the platform service manager.
///
/// The daemon keeps the config it loaded at start for some sections; rescan
/// reports those as restart_required and cannot apply them. Upgrade uses this
/// after replacing the daemon binary; setup uses it when a live daemon must
/// pick up a restart-required configuration change. One verb table so the two
/// callers cannot drift.
/// `paths` identifies the installed daemon image and service definition. The
/// image check prevents a stale connection file from making restart wait for
/// an unrelated process that reused the old PID.
pub(super) fn restart_via_service_manager_on<R: CommandRunner>(
    platform: RuntimePlatform,
    paths: &RuntimePaths,
    connection: Option<&Path>,
    runner: &mut R,
    old: Option<&DaemonProcess>,
) -> Result<String, String> {
    let definition = paths.definition.as_path();
    if platform == RuntimePlatform::Linux {
        super::systemd_unit::verify_fragment(definition, runner)?;
    }
    let mut details = Vec::new();
    for (index, (program, args)) in restart_commands(platform, definition)
        .into_iter()
        .enumerate()
    {
        if index == 0 {
            let _ = runner.announce_restart(connection);
            if platform == RuntimePlatform::Windows
                && runner.end_service(&paths.daemon, connection, END_LIMIT)
            {
                details
                    .push("the service was asked to stop, had time to finish, and stopped".into());
                continue;
            }
        }
        let output = runner.run(&program, &args)?;
        // A Windows task that is already stopped still needs /Run, and an
        // unloaded macOS agent still needs bootstrap. Only the stop command
        // may fail without aborting; the captured process must still exit.
        if output.success {
            details.push(format!("{program} {} completed", args.join(" ")));
        } else if index != 0 || platform == RuntimePlatform::Linux {
            return Err(format!(
                "{program} {} failed: {}",
                args.join(" "),
                output.explanation()
            ));
        }
        if index == 0 && platform != RuntimePlatform::Linux {
            wait_for_exit(
                runner,
                old,
                Duration::from_secs(DAEMON_STOP_TIMEOUT_SECS + 5),
            )?;
        }
    }
    Ok(details.join("; "))
}

fn restart_commands(platform: RuntimePlatform, definition: &Path) -> Vec<(String, Vec<String>)> {
    match platform {
        // Out and back in, not `kickstart -k`. Two reasons. `kickstart -k`
        // re-executes the loaded job definition and never re-reads the
        // plist, so a definition rewritten by setup is not picked up until
        // the agent is bootstrapped again. And launchd can hold a code
        // requirement for the agent's program (`launchctl print` shows
        // `managed LWCR`); a replaced binary that no longer satisfies it is
        // refused at launch with `last exit reason = OS_REASON_CODESIGNING`,
        // which is how a Developer ID release refused to start after
        // replacing a development-signed daemon under `kickstart -k`, and
        // bootstrapping the definition again is what cleared it. Re-bootstrap
        // makes launchd take both the plist and the requirement from what is
        // on disk now.
        RuntimePlatform::Macos => {
            let domain = format!("gui/{}", current_uid());
            let definition = definition.to_string_lossy().into_owned();
            vec![
                (
                    "launchctl".to_string(),
                    vec!["bootout".to_string(), domain.clone(), definition.clone()],
                ),
                (
                    "launchctl".to_string(),
                    vec!["bootstrap".to_string(), domain, definition],
                ),
            ]
        }
        RuntimePlatform::Linux => vec![(
            "systemctl".to_string(),
            vec![
                "--user".to_string(),
                "restart".to_string(),
                platform.identifier().to_string(),
            ],
        )],
        RuntimePlatform::Windows => vec![
            (
                "schtasks.exe".to_string(),
                vec![
                    "/End".to_string(),
                    "/TN".to_string(),
                    platform.identifier().to_string(),
                ],
            ),
            (
                "schtasks.exe".to_string(),
                vec![
                    "/Run".to_string(),
                    "/TN".to_string(),
                    platform.identifier().to_string(),
                ],
            ),
        ],
    }
}

/// The uid whose launchd GUI domain owns the agent. Read from the kernel:
/// `$UID` is a shell variable that bash and zsh set for scripts and do not
/// export, so a real `ck` process never sees it, and the old fallback of 0
/// bootstrapped every macOS user's agent into root's domain
/// (`Bootstrap failed: 125: Domain does not support specified action`).
#[cfg(unix)]
pub(crate) fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

#[cfg(not(unix))]
pub(crate) fn current_uid() -> u32 {
    0
}

#[cfg(test)]
mod login_start_tests {
    use std::collections::VecDeque;

    use cortexkit_test_support::ScratchDir;

    use super::login_start::{self, State};
    use super::{
        observe, runtime_paths, CommandResult, CommandRunner, RuntimePlatform, RuntimeStatus,
    };

    type Reply = Result<CommandResult, String>;
    type Step<'a> = (&'a str, Vec<&'a str>, Reply);

    struct Script<'a>(VecDeque<Step<'a>>);

    impl CommandRunner for Script<'_> {
        fn run(&mut self, program: &str, args: &[String]) -> Reply {
            let (expected_program, expected_args, result) =
                self.0.pop_front().expect("unexpected service manager call");
            assert_eq!(program, expected_program);
            assert_eq!(args, expected_args);
            result
        }
    }

    fn output(code: i32, stdout: &str) -> Reply {
        Ok(CommandResult {
            success: code == 0,
            exit_code: Some(code),
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }

    fn no_process() -> Reply {
        Err("service manager executable not found".into())
    }

    #[test]
    fn linux_reads_known_states_and_does_not_confuse_failure_with_off() {
        let platform = RuntimePlatform::Linux;
        let root = ScratchDir::new("login-start-linux");
        let paths = runtime_paths(platform, &root.join("bin"), &root);
        for (result, expected) in [
            (output(0, "enabled\n"), State::On),
            (output(1, "disabled\n"), State::Off),
            (output(1, "masked\n"), State::Off),
            (output(1, "masked-runtime\n"), State::Off),
            (output(0, "enabled-runtime"), State::Unknown),
            (output(0, "static"), State::Unknown),
            (output(4, "not-found"), State::Unknown),
            (output(1, "bad"), State::Unknown),
            (output(1, ""), State::Unknown),
            (output(1, "enabled"), State::Unknown),
            (no_process(), State::Unknown),
        ] {
            let mut runner = Script(VecDeque::from([(
                "systemctl",
                vec!["--user", "is-enabled", "cortexkit-subc.service"],
                result,
            )]));
            assert_eq!(login_start::read(platform, &paths, &mut runner), expected);
            assert!(runner.0.is_empty());
        }
    }

    #[test]
    fn existing_disabled_or_masked_linux_unit_is_registered() {
        for state in ["disabled", "masked", "masked-runtime"] {
            let mut runner = Script(VecDeque::from([
                (
                    "systemctl",
                    vec!["--user", "is-enabled", "cortexkit-subc.service"],
                    output(1, state),
                ),
                (
                    "systemctl",
                    vec!["--user", "is-active", "cortexkit-subc.service"],
                    output(3, "inactive"),
                ),
            ]));
            assert_eq!(
                observe(RuntimePlatform::Linux, &mut runner).unwrap(),
                RuntimeStatus {
                    registered: true,
                    live: false
                },
                "is-enabled reported {state}",
            );
            assert!(runner.0.is_empty());
        }
    }

    #[test]
    fn macos_reads_overrides_and_defaults_only_with_a_plist() {
        let platform = RuntimePlatform::Macos;
        let root = ScratchDir::new("login-start-macos");
        let paths = runtime_paths(platform, &root.join("bin"), &root);
        let domain = format!("gui/{}", super::current_uid());
        let read = |result| {
            let mut runner = Script(VecDeque::from([(
                "launchctl",
                vec!["print-disabled", &domain],
                result,
            )]));
            let state = login_start::read(platform, &paths, &mut runner);
            assert!(runner.0.is_empty());
            state
        };
        assert_eq!(read(output(0, "disabled services = {}")), State::Unknown);
        assert_eq!(
            read(output(0, "\"cortexkit.subc\" => disabled")),
            State::Unknown
        );
        std::fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        std::fs::write(&paths.definition, "plist").unwrap();
        for (value, expected) in [
            ("disabled", State::Off),
            ("true", State::Off),
            ("enabled", State::On),
            ("false", State::On),
            ("unrecognized", State::Unknown),
        ] {
            let listing = format!("disabled services = {{\n\t\"cortexkit.subc\" => {value}\n}}");
            assert_eq!(read(output(0, &listing)), expected, "{listing}");
        }
        assert_eq!(
            read(output(0, "\"cortexkit.subc.other\" => disabled")),
            State::On
        );
        assert_eq!(
            read(output(1, "\"cortexkit.subc\" => disabled")),
            State::Unknown
        );
        assert_eq!(read(no_process()), State::Unknown);
    }

    #[test]
    fn windows_reads_only_the_task_setting_not_trigger_enabled_or_localized_text() {
        let platform = RuntimePlatform::Windows;
        let root = ScratchDir::new("login-start-windows");
        let paths = runtime_paths(platform, &root.join("bin"), &root);
        let read = |result| {
            let mut runner = Script(VecDeque::from([(
                "schtasks.exe",
                vec!["/Query", "/TN", "\\CortexKit\\subc-daemon", "/XML"],
                result,
            )]));
            let state = login_start::read(platform, &paths, &mut runner);
            assert!(runner.0.is_empty());
            state
        };
        let xml = |settings| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-16"?>
<Task xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Démarrer au début de la session</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>false</Enabled></LogonTrigger></Triggers>
  <Settings>{settings}</Settings>
</Task>"#
            )
        };
        let disabled = xml("<Enabled> false </Enabled>");
        for bom in [false, true] {
            let bytes: Vec<u8> = bom
                .then_some([0xff, 0xfe])
                .into_iter()
                .flatten()
                .chain(disabled.encode_utf16().flat_map(u16::to_le_bytes))
                .collect();
            assert_eq!(
                read(output(0, &login_start::decode_task_xml(&bytes))),
                State::Off
            );
        }
        assert_eq!(read(output(0, &xml("<Enabled>true</Enabled>"))), State::On);
        assert_eq!(read(output(0, &xml(""))), State::On);
        assert_eq!(
            read(output(0, &xml("<Enabled>?</Enabled>"))),
            State::Unknown
        );
        assert_eq!(read(output(0, "Status: Disabled")), State::Unknown);
        assert_eq!(read(output(1, &disabled)), State::Unknown);
        assert_eq!(read(no_process()), State::Unknown);
    }

    #[test]
    fn setter_outcome_depends_only_on_the_independently_scripted_read() {
        use RuntimePlatform::{Linux, Macos, Windows};

        let root = ScratchDir::new("login-start-setter");
        let domain = format!("gui/{}", super::current_uid());
        let target = format!("{domain}/cortexkit.subc");
        for platform in [Linux, Macos, Windows] {
            let paths = runtime_paths(platform, &root.join("bin"), &root);
            if platform == Macos {
                std::fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
                std::fs::write(&paths.definition, "plist").unwrap();
            }
            let (program, read_args, on, off) = match platform {
                Linux => (
                    "systemctl",
                    vec!["--user", "is-enabled", "cortexkit-subc.service"],
                    output(0, "enabled"),
                    output(1, "disabled"),
                ),
                Macos => (
                    "launchctl",
                    vec!["print-disabled", domain.as_str()],
                    output(0, "\"cortexkit.subc\" => enabled"),
                    output(0, "\"cortexkit.subc\" => disabled"),
                ),
                Windows => (
                    "schtasks.exe",
                    vec!["/Query", "/TN", "\\CortexKit\\subc-daemon", "/XML"],
                    output(
                        0,
                        "<Task><Settings><Enabled>true</Enabled></Settings></Task>",
                    ),
                    output(
                        0,
                        "<Task><Settings><Enabled>false</Enabled></Settings></Task>",
                    ),
                ),
            };
            for enabled in [true, false] {
                let (args, requested) = match (platform, enabled) {
                    (Linux, true) => (
                        vec!["--user", "enable", "cortexkit-subc.service"],
                        State::On,
                    ),
                    (Linux, false) => (
                        vec!["--user", "disable", "cortexkit-subc.service"],
                        State::Off,
                    ),
                    (Macos, true) => (vec!["enable", &target], State::On),
                    (Macos, false) => (vec!["disable", &target], State::Off),
                    (Windows, true) => (
                        vec!["/Change", "/TN", "\\CortexKit\\subc-daemon", "/ENABLE"],
                        State::On,
                    ),
                    (Windows, false) => (
                        vec!["/Change", "/TN", "\\CortexKit\\subc-daemon", "/DISABLE"],
                        State::Off,
                    ),
                };
                for setter in [output(0, ""), output(1, ""), no_process()] {
                    for (state, read_back) in [
                        (State::On, on.clone()),
                        (State::Off, off.clone()),
                        (State::Unknown, no_process()),
                    ] {
                        let mut runner = Script(VecDeque::from([
                            (program, args.clone(), setter.clone()),
                            (program, read_args.clone(), read_back),
                        ]));
                        let expected = if state == requested {
                            Ok(())
                        } else {
                            Err(state)
                        };
                        assert_eq!(login_start::set(platform, &paths, enabled, &mut runner), expected,
                            "{platform:?}, requested {requested:?}, setter {setter:?}, read {state:?}");
                        assert!(runner.0.is_empty());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    #[cfg(windows)]
    #[test]
    fn powershell_is_started_by_its_full_path() {
        // The app that starts `ck` can have a `PATH` without PowerShell's folder.
        let mut command = powershell_command();
        assert!(Path::new(command.get_program()).is_absolute());
        let output = command
            .env("PATH", "")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Write-Output here",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "here");
    }

    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn service_managers_on_unix_answer_in_english() {
        for program in ["systemctl", "loginctl", "launchctl"] {
            let command = system_command(program);
            let language = command.get_envs().find(|(name, _)| *name == "LC_ALL");
            assert_eq!(language, Some(("LC_ALL".as_ref(), Some("C".as_ref()))));
        }
        assert_eq!(system_command("ck").get_envs().count(), 0);
    }

    /// A Windows in another language: `schtasks` answers in it, PowerShell names the state.
    struct TranslatedWindows {
        registered: bool,
        text: &'static str,
        state: &'static str,
    }

    impl CommandRunner for TranslatedWindows {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            if asks_for_windows_task_state(program, args) {
                return Ok(CommandResult {
                    success: true,
                    exit_code: Some(0),
                    stdout: format!("{}\r\n", self.state),
                    ..CommandResult::default()
                });
            }
            assert_eq!(program, "schtasks.exe");
            Ok(CommandResult {
                success: self.registered,
                exit_code: Some(i32::from(!self.registered)),
                stdout: self.text.into(),
                ..CommandResult::default()
            })
        }
    }

    #[test]
    fn a_translated_windows_shows_the_same_task_as_an_english_one() {
        let (german, french) = (
            "Status:        Wird ausgef\u{fc}hrt\r\n",
            "Statut:        En cours d'ex\u{e9}cution\r\n",
        );
        for text in ["Status:        Running\r\n", german, french] {
            for (registered, state, live) in [
                (true, "Running", true),
                (true, "Ready", false),
                (true, "Disabled", false),
                (true, "Missing", false),
                (false, "Missing", false),
            ] {
                let status = observe(
                    RuntimePlatform::Windows,
                    &mut TranslatedWindows {
                        registered,
                        text,
                        state,
                    },
                )
                .unwrap();
                assert_eq!(
                    status,
                    RuntimeStatus { registered, live },
                    "{state}: {text}"
                );
            }
        }
    }

    /// What `schtasks /Create` was given, read the way it reads a file: without a byte
    /// order mark it would be text in the old code page.
    struct Importer {
        exit_code: u32,
        text: &'static str,
        imported: Vec<(PathBuf, String)>,
    }

    impl CommandRunner for Importer {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(program, "schtasks.exe");
            let [create, hresult, tn, _, xml, file, force] = args else {
                panic!("{args:?}")
            };
            assert_eq!(
                [create.as_str(), hresult, tn, xml, force],
                ["/Create", "/HRESULT", "/TN", "/XML", "/F"]
            );
            let bytes = fs::read(file).unwrap();
            assert!(bytes.starts_with(&[0xff, 0xfe]), "no byte order mark");
            self.imported
                .push((file.into(), login_start::decode_task_xml(&bytes)));
            Ok(CommandResult {
                success: self.exit_code == 0,
                exit_code: Some(self.exit_code.cast_signed()),
                stderr: self.text.into(),
                ..CommandResult::default()
            })
        }
    }

    #[test]
    fn windows_registers_a_copy_that_keeps_every_letter_and_removes_it() {
        let platform = RuntimePlatform::Windows;
        let root = fixture_dir("J\u{fc}rgen \u{142} \u{65e5}\u{672c}");
        let paths = runtime_paths(platform, &root.join("bin"), root.path());
        let definition = desired_definition_for_user(platform, &paths, "PC\\J\u{fc}rgen \u{142}");
        fs::write(&paths.definition, &definition).unwrap();
        for (exit_code, text, expected) in [
            (0, "", None),
            (
                0x8007_0005,
                "FEHLER: Zugriff verweigert\r\n",
                Some("a system policy may be"),
            ),
            (
                0x8004_131f,
                "FEHLER: Das Format ist falsch.\r\n",
                Some("Das Format ist falsch"),
            ),
        ] {
            for enabled in [None, Some(login_start::State::Off)] {
                let mut runner = Importer {
                    exit_code,
                    text,
                    imported: Vec::new(),
                };
                let registered = match enabled {
                    None => register(platform, &paths, &mut runner),
                    Some(login) => register_without_start(platform, &paths, &mut runner, login),
                };
                match expected {
                    None => registered.unwrap(),
                    Some(expected) => {
                        let error = registered.unwrap_err();
                        assert!(error.contains(expected), "{error}");
                    }
                }
                let [(copy, imported)] = runner.imported.as_slice() else {
                    panic!("{:?}", runner.imported)
                };
                let given = match enabled {
                    None => definition.clone(),
                    Some(_) => windows_task_with_enabled(&definition, false).unwrap(),
                };
                assert_eq!(*imported, given);
                assert!(imported.contains(&*xml_text(&paths.daemon.to_string_lossy())));
                assert_eq!(copy.parent(), paths.definition.parent());
                assert!(!copy.exists(), "the copy stayed behind");
                assert_eq!(fs::read_to_string(&paths.definition).unwrap(), definition);
            }
        }
    }

    #[derive(Default)]
    struct RecordingRunner {
        calls: Vec<(String, Vec<String>)>,
        results: VecDeque<bool>,
        task_xml: Option<String>,
        /// The unit file systemd reports loading, for `show -p FragmentPath`.
        fragment: String,
    }

    impl CommandRunner for RecordingRunner {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            self.calls.push((program.to_string(), args.to_vec()));
            let success = self.results.pop_front().unwrap_or(true);
            Ok(CommandResult {
                success,
                exit_code: Some(if success { 0 } else { 1 }),
                stdout: if args.join(" ").contains("show -p FragmentPath") {
                    format!("FragmentPath={}", self.fragment)
                } else if program == "powershell.exe"
                    && args
                        .last()
                        .is_some_and(|s| s.contains("Export-ScheduledTask"))
                {
                    self.task_xml.clone().unwrap_or_default()
                } else if asks_for_windows_task_state(program, args) {
                    "Running".to_string()
                } else {
                    "state = running".to_string()
                },
                stderr: String::new(),
            })
        }
    }

    fn fixture_dir(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bundle_runtime_paths_and_launch_agent_use_the_bundle() {
        let root = fixture_dir("bundle-runtime-paths");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        let executable = root.join("apps/Subconscious.app/Contents/MacOS/ck-subc");
        assert_eq!(paths.daemon, executable);
        let definition = desired_definition_for_user(RuntimePlatform::Macos, &paths, "user");
        assert!(definition.contains(&format!(
            "<string>{}</string>",
            xml_text(&executable.to_string_lossy())
        )));
        assert!(!definition.contains(&root.join("bin/ck-subc").to_string_lossy().into_owned()));
        assert_eq!(paths.config_store_root, root.join("config-store"));
    }

    #[test]
    fn service_facts_read_the_definition_and_the_manager() {
        let root = fixture_dir("service-facts");
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Linux,
            RuntimePlatform::Windows,
        ] {
            let paths = runtime_paths(platform, &root.join("bin"), root.path());
            let mut runner = RecordingRunner::default();
            let missing = service_facts(platform, &paths, &mut runner);
            assert_eq!(missing.summary(), "not installed · ck setup installs it");
            assert!(runner.calls.is_empty(), "no definition, no manager query");

            fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
            fs::write(
                &paths.definition,
                desired_definition_for_user(platform, &paths, "user"),
            )
            .unwrap();
            let facts = service_facts(platform, &paths, &mut RecordingRunner::default());
            assert_eq!(
                facts.summary(),
                "loaded · restarts on failure",
                "{platform:?}"
            );
            let mut refused = RecordingRunner {
                results: VecDeque::from([false]),
                ..RecordingRunner::default()
            };
            let facts = service_facts(platform, &paths, &mut refused);
            assert_eq!(
                facts.summary(),
                "installed, not loaded · restarts on failure"
            );
            fs::remove_file(&paths.definition).unwrap();
        }
    }

    #[test]
    fn a_definition_without_a_restart_rule_says_so() {
        assert!(!definition_restarts_on_failure(
            RuntimePlatform::Linux,
            "[Service]\nExecStart=/x\n"
        ));
        assert!(definition_restarts_on_failure(
            RuntimePlatform::Linux,
            "[Service]\nRestart=on-failure\n"
        ));
    }

    /// The CLI's XDG_CONFIG_HOME now names a root without the unit, while the
    /// manager still has setup's unit enabled from the root setup recorded.
    /// Observation must plan the move, not call the registered unit unowned.
    #[test]
    fn a_unit_recorded_at_the_other_root_is_planned_for_its_move_not_refused() {
        let root = fixture_dir("unit-recorded-elsewhere");
        let platform = RuntimePlatform::Linux;
        let mut paths = runtime_paths(platform, &root.join("bin"), root.path());
        let old = paths.definition.clone();
        paths.definition = root.join("xdg/systemd/user/cortexkit-subc.service");
        let desired = desired_definition_checked(platform, &paths).unwrap();
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, &desired).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        let mut fields = Map::new();
        fields.insert(
            "definition_semantics".into(),
            Value::String(canonical(platform, &desired).unwrap()),
        );
        inventory.record("runtime-definition", &old, fields);
        let registered = RuntimeStatus {
            registered: true,
            live: true,
        };

        let state = definition_state(
            platform,
            &paths,
            registered,
            &mut RecordingRunner::default(),
            &inventory,
        )
        .unwrap();

        assert!(
            matches!(state, RuntimeState::Outdated { restart: false }),
            "{state:?}"
        );
        // A user-edited file at the recorded root is still nobody's to move.
        fs::write(&old, "[Service]\nExecStart=/somewhere/else\n").unwrap();
        let state = definition_state(
            platform,
            &paths,
            registered,
            &mut RecordingRunner::default(),
            &inventory,
        )
        .unwrap();
        assert!(matches!(state, RuntimeState::Unowned { .. }), "{state:?}");
    }

    /// A user manager for the unit-move tests: it loads the unit from the
    /// old root until a reload, and afterwards from the new root only when
    #[test]
    fn uninstall_never_disables_a_unit_loaded_from_another_file() {
        let root = fixture_dir("deregister-foreign");
        let platform = RuntimePlatform::Linux;
        let paths = runtime_paths(platform, &root.join("bin"), root.path());
        let mut runner = RecordingRunner {
            fragment: "/home/ada/.config/systemd/user/cortexkit-subc.service".into(),
            ..RecordingRunner::default()
        };

        let error = deregister(platform, &paths, None, &mut runner).unwrap_err();

        assert!(error.contains("not setup's"), "{error}");
        assert!(!runner
            .calls
            .iter()
            .any(|(_, args)| args.contains(&"disable".to_string())));
    }

    /// With setup's correct file on disk but a different file loaded under
    /// the same unit name, nothing setup does by name may touch that unit.
    #[test]
    fn a_unit_loaded_from_another_file_is_never_accepted_started_or_restarted() {
        let root = fixture_dir("unit-loaded-elsewhere");
        let platform = RuntimePlatform::Linux;
        let paths = runtime_paths(platform, &root.join("bin"), root.path());
        let desired = desired_definition_checked(platform, &paths).unwrap();
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        fs::write(&paths.definition, &desired).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        inventory.record("runtime-definition", &paths.definition, Map::new());
        let foreign = || RecordingRunner {
            fragment: "/home/ada/.config/systemd/user/cortexkit-subc.service".into(),
            ..RecordingRunner::default()
        };

        let state = definition_state(
            platform,
            &paths,
            RuntimeStatus {
                registered: true,
                live: true,
            },
            &mut foreign(),
            &inventory,
        )
        .unwrap();
        assert!(matches!(state, RuntimeState::Unowned { .. }), "{state:?}");

        let mut runner = foreign();
        let error = start_installed(platform, &paths, &mut runner).unwrap_err();
        assert!(error.contains("loads it from"), "{error}");
        assert!(!runner
            .calls
            .iter()
            .any(|(_, args)| args.contains(&"start".to_string())));

        let mut runner = foreign();
        let error =
            restart_via_service_manager_on(platform, &paths, None, &mut runner, None).unwrap_err();
        assert!(error.contains("loads it from"), "{error}");
        assert!(!runner
            .calls
            .iter()
            .any(|(_, args)| args.contains(&"restart".to_string())));
    }

    #[test]
    fn start_installed_starts_a_loaded_service_and_refuses_otherwise() {
        let root = fixture_dir("start-installed");
        let platform = RuntimePlatform::Linux;
        let paths = runtime_paths(platform, &root.join("bin"), root.path());
        let err = start_installed(platform, &paths, &mut RecordingRunner::default()).unwrap_err();
        assert!(err.contains("isn't installed"), "{err}");

        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        fs::write(
            &paths.definition,
            desired_definition_for_user(platform, &paths, "user"),
        )
        .unwrap();
        // The manager loads setup's file: starting by name is allowed.
        let mut runner = RecordingRunner {
            fragment: paths.definition.display().to_string(),
            ..RecordingRunner::default()
        };
        start_installed(platform, &paths, &mut runner).unwrap();
        let last = runner.calls.last().unwrap();
        assert_eq!(last.0, "systemctl");
        assert_eq!(last.1, ["--user", "start", "cortexkit-subc.service"]);

        // is-enabled fails: not registered, so nothing is started.
        let mut refused = RecordingRunner {
            results: VecDeque::from([false]),
            ..RecordingRunner::default()
        };
        let err = start_installed(platform, &paths, &mut refused).unwrap_err();
        assert!(err.contains("isn't loaded"), "{err}");
        assert!(!refused
            .calls
            .iter()
            .any(|(_, a)| a.contains(&"start".to_string())));
    }

    struct LingerRunner {
        output: String,
        calls: usize,
    }

    impl CommandRunner for LingerRunner {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            self.calls += 1;
            assert_eq!(program, "loginctl");
            assert_eq!(args.first().map(String::as_str), Some("show-user"));
            assert_eq!(args.get(2).map(String::as_str), Some("-p"));
            assert_eq!(args.get(3).map(String::as_str), Some("Linger"));
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout: self.output.clone(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn linger_hint_is_shown_only_when_loginctl_reports_linger_off() {
        let mut disabled = LingerRunner {
            output: "Linger=no\n".to_string(),
            calls: 0,
        };
        assert_eq!(
            linger_hint(RuntimePlatform::Linux, false, &mut disabled),
            Some("CortexKit and all its work stop when you log out of this computer. To keep it running, type this once: loginctl enable-linger")
        );
        assert_eq!(disabled.calls, 1);

        let mut enabled = LingerRunner {
            output: "Linger=yes\n".to_string(),
            calls: 0,
        };
        assert_eq!(
            linger_hint(RuntimePlatform::Linux, false, &mut enabled),
            None
        );
        assert_eq!(enabled.calls, 1);

        let mut not_linux = LingerRunner {
            output: "Linger=no\n".to_string(),
            calls: 0,
        };
        assert_eq!(
            linger_hint(RuntimePlatform::Macos, false, &mut not_linux),
            None
        );
        assert_eq!(
            linger_hint(RuntimePlatform::Linux, true, &mut not_linux),
            None
        );
        assert_eq!(not_linux.calls, 0);
    }

    #[test]
    fn setup_refuses_when_the_system_service_manager_is_unavailable() {
        let mut runner = RecordingRunner {
            results: VecDeque::from([false, false]),
            ..RecordingRunner::default()
        };

        let error = preflight(RuntimePlatform::Linux, &mut runner).unwrap_err();

        assert!(error.contains("systemd-unavailable"), "{error}");
        assert!(error.contains("unsupported"), "{error}");
        assert_eq!(
            runner.calls,
            vec![
                (
                    "systemctl".to_string(),
                    vec!["--user".to_string(), "show-environment".to_string()]
                ),
                (
                    "systemctl".to_string(),
                    vec!["show-environment".to_string()]
                ),
            ]
        );
    }

    struct AccessDeniedRunner;

    impl CommandRunner for AccessDeniedRunner {
        fn run(&mut self, _program: &str, _args: &[String]) -> Result<CommandResult, String> {
            Ok(CommandResult {
                success: false,
                exit_code: Some(0x8007_0005_u32.cast_signed()),
                stdout: String::new(),
                stderr: "ERROR: Access is denied.".to_string(),
            })
        }
    }

    /// Refuses every command with a reason on stderr, the way launchctl and
    /// systemctl actually do.
    struct RefusingRunner;

    impl CommandRunner for RefusingRunner {
        fn run(&mut self, _program: &str, _args: &[String]) -> Result<CommandResult, String> {
            Ok(CommandResult {
                success: false,
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "Bootstrap failed: 5: Input/output error".to_string(),
            })
        }
    }

    /// Seventh finding of the macOS operator drive: registration failed with
    /// a bare "could not register cortexkit.subc" while launchctl had said
    /// exactly why on stderr and the runner threw it away. A service-manager
    /// refusal must carry the manager's own words and the command that drew
    /// them, so the operator (or the next drive) reads the cause instead of
    /// reproducing the step by hand to see it.
    #[test]
    fn registration_and_start_refusals_carry_the_service_managers_words() {
        let root = fixture_dir("refusal-words");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        let error = register(RuntimePlatform::Macos, &paths, &mut RefusingRunner).unwrap_err();
        assert!(
            error.contains("Bootstrap failed: 5: Input/output error"),
            "{error}"
        );
        assert!(error.contains("launchctl bootstrap"), "{error}");
        let error = start(RuntimePlatform::Macos, &paths, &mut RefusingRunner).unwrap_err();
        assert!(error.contains("Bootstrap failed"), "{error}");
        assert!(error.contains("launchctl kickstart"), "{error}");
    }

    #[test]
    fn windows_access_denied_says_no_elevation_is_needed() {
        let root = fixture_dir("windows-access-denied");
        let paths = runtime_paths(RuntimePlatform::Windows, &root.join("bin"), root.path());
        fs::write(&paths.definition, "<Task/>").unwrap();
        let error =
            register(RuntimePlatform::Windows, &paths, &mut AccessDeniedRunner).unwrap_err();

        assert!(error.contains("needs no administrator rights"), "{error}");
        assert!(!error.contains("Run as administrator"), "{error}");
        assert!(error.contains("Access is denied"), "{error}");
    }

    /// Eighth finding of the macOS operator drive: the agent was bootstrapped
    /// into `gui/0` on every Mac because the uid came from `$UID`, a shell
    /// variable no shell exports. The domain must be the real user's, and it
    /// must not depend on anything in the environment.
    #[cfg(unix)]
    #[test]
    fn macos_agent_domain_is_the_real_users_not_roots_and_not_from_the_environment() {
        let root = fixture_dir("gui-domain");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        let mut runner = RecordingRunner::default();
        // Poison the environment the old code trusted; the kernel must win.
        let previous = std::env::var_os("UID");
        std::env::set_var("UID", "0");
        let result = register(RuntimePlatform::Macos, &paths, &mut runner);
        match previous {
            Some(value) => std::env::set_var("UID", value),
            None => std::env::remove_var("UID"),
        }
        result.expect("register");
        let domain = &runner.calls[0].1[1];
        let real = rustix::process::getuid().as_raw();
        assert_eq!(domain, &format!("gui/{real}"));
        assert_ne!(real, 0, "this test is meaningless as root");
    }

    /// Ninth finding of the macOS operator drive: `ensure` registered (which
    /// starts the daemon) and then started again on the PRE-registration
    /// liveness snapshot — on macOS with `kickstart -k`, a kill-and-restart
    /// of the instance it had just brought up. Liveness must be re-observed
    /// after the mutating step, and setup must never use a restart verb.
    #[test]
    fn ensure_reobserves_liveness_after_registering_and_never_restarts() {
        let root = fixture_dir("ensure-order");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        let mut inventory = Inventory::load(root.join("installer-manifest.json"), "darwin-arm64")
            .expect("inventory");
        // Every command succeeds and reports `state = running`: bootstrap
        // brought the daemon up, so the re-observation sees it live.
        let mut runner = RecordingRunner::default();
        ensure(
            RuntimePlatform::Macos,
            &paths,
            RuntimeStatus {
                registered: false,
                live: false,
            },
            &mut runner,
            &mut inventory,
        )
        .expect("ensure");
        let verbs: Vec<&str> = runner
            .calls
            .iter()
            .map(|(_, args)| args[0].as_str())
            .collect();
        assert_eq!(
            verbs,
            ["bootstrap", "print", "print"],
            "register, then re-observe (registered + live); no start on a live daemon"
        );
        // (The -k check that stood here was vacuous: on this path `start`
        // never runs. The verb is pinned where it fires, below.)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_learns_the_apps_only_of_the_persons_own_installation() {
        let home = ScratchDir::new("apps-known");
        let data = home.path().join(".local/share/cortexkit");
        let menu = data.join("bin/CortexKit.app");
        let module = data.join("apps/callosum/Connected Devices.app");
        let paths = RuntimePaths {
            definition: home
                .path()
                .join("Library/LaunchAgents/cortexkit.subc.plist"),
            daemon: data.join("apps/Subconscious.app/Contents/MacOS/ck-subc"),
            config_store_root: data.join("config-store"),
        };
        let calls = |account_home: &Path| {
            let mut runner = RecordingRunner::default();
            make_apps_known(&paths, Some(account_home), &mut runner);
            runner.calls
        };
        assert!(calls(home.path()).is_empty(), "no app is there yet");
        fs::create_dir_all(&menu).unwrap();
        fs::create_dir_all(&module).unwrap();
        assert!(calls(Path::new("/Users/ada")).is_empty());
        let calls = calls(home.path());
        assert!(calls
            .iter()
            .all(|(program, _)| program.ends_with("/lsregister")));
        let apps: Vec<_> = calls.into_iter().map(|(_, args)| args).collect();
        let expected =
            [menu, module].map(|app| vec!["-f".to_string(), app.to_str().unwrap().into()]);
        assert_eq!(apps, expected);
    }

    /// The start verb itself, on the one path that reaches it: registration
    /// that did not bring the job up (bootstrapped but not running — the
    /// job disabled, or the process gone at spawn). The verb must be a
    /// start, never a kill-and-restart.
    #[test]
    fn macos_start_verb_is_kickstart_without_kill() {
        let root = fixture_dir("start-verb");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        let mut inventory = Inventory::load(root.join("installer-manifest.json"), "darwin-arm64")
            .expect("inventory");
        // Registered after bootstrap, but never live: `state = waiting`.
        let mut runner = InactiveRunner {
            calls: Vec::new(),
            inactive_output: "state = waiting".to_string(),
        };
        ensure(
            RuntimePlatform::Macos,
            &paths,
            RuntimeStatus {
                registered: false,
                live: false,
            },
            &mut runner,
            &mut inventory,
        )
        .expect("ensure");
        let start = runner
            .calls
            .iter()
            .find(|(_, args)| args.first().map(String::as_str) == Some("kickstart"))
            .expect("a not-live registration must be started");
        assert_eq!(
            start.1,
            [
                "kickstart",
                &format!("gui/{}/cortexkit.subc", current_uid())
            ],
            "no -k: setup starts, it never kill-and-restarts"
        );
    }

    #[test]
    fn explanation_prefers_stderr_and_never_reads_as_withheld() {
        let both = CommandResult {
            success: false,
            exit_code: Some(1),
            stdout: "out".into(),
            stderr: "err".into(),
        };
        assert_eq!(both.explanation(), "err");
        let only_out = CommandResult {
            success: false,
            exit_code: Some(1),
            stdout: "out".into(),
            stderr: "  ".into(),
        };
        assert_eq!(only_out.explanation(), "out");
        assert_eq!(CommandResult::default().explanation(), "(no output)");
    }

    #[test]
    fn registration_and_current_liveness_are_separate_observations() {
        let mut runner = RecordingRunner {
            results: VecDeque::from([true, false]),
            ..Default::default()
        };
        let status = observe(RuntimePlatform::Linux, &mut runner).expect("observe runtime");
        assert!(status.registered);
        assert!(!status.live);
        assert_eq!(runner.calls[0].1[1], "is-enabled");
        assert_eq!(runner.calls[1].1[1], "is-active");
    }

    #[test]
    fn persistent_registration_is_not_mistaken_for_liveness_on_macos_or_windows() {
        for (platform, inactive_output) in [
            (RuntimePlatform::Macos, "state = waiting"),
            (RuntimePlatform::Windows, "Ready"),
        ] {
            // A successful service-manager query can still report an inactive
            // job. Persistence alone must not pass setup.
            let mut inactive_runner = InactiveRunner {
                calls: Vec::new(),
                inactive_output: inactive_output.to_string(),
            };
            let inactive =
                observe(platform, &mut inactive_runner).expect("observe inactive runtime");
            assert!(inactive.registered);
            assert!(
                !inactive.live,
                "{platform:?} registration must not imply liveness"
            );
        }
    }

    struct InactiveRunner {
        calls: Vec<(String, Vec<String>)>,
        inactive_output: String,
    }

    impl CommandRunner for InactiveRunner {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            self.calls.push((program.to_string(), args.to_vec()));
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout: if self.calls.len() == 1 {
                    String::new()
                } else {
                    self.inactive_output.clone()
                },
                stderr: String::new(),
            })
        }
    }

    /// Reports the job as live only once a registering verb has run and,
    /// for platforms whose registration does not start the job (`schtasks
    /// /Create`), only once the start verb has run too. Models the service
    /// managers rather than answering "running" unconditionally, so the
    /// start arm is proven to fire exactly when registration alone did not
    /// bring the daemon up.
    #[derive(Default)]
    struct ServiceManagerModel {
        calls: Vec<(String, Vec<String>)>,
        registered: bool,
        started: bool,
        /// The unit file systemd reports loading, for `show -p FragmentPath`.
        fragment: String,
    }

    impl CommandRunner for ServiceManagerModel {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            self.calls.push((program.to_string(), args.to_vec()));
            let joined = args.join(" ");
            if joined.starts_with("bootstrap ") || joined.starts_with("--user enable --now") {
                // RunAtLoad / enable --now: registering starts the job.
                self.registered = true;
                self.started = true;
            } else if joined.starts_with("/Create ") {
                // A task definition does not run.
                self.registered = true;
            } else if joined.starts_with("kickstart ")
                || joined.starts_with("/Run ")
                || joined.starts_with("--user start ")
            {
                self.started = true;
            }
            let live = self.registered && self.started;
            // Mutating verbs succeed; only queries (`print`, `is-enabled`,
            // `is-active`, `/Query`) answer from state.
            let is_query = joined.starts_with("print ")
                || joined.starts_with("--user is-")
                || joined.starts_with("/Query ");
            let success = if is_query {
                if joined.starts_with("--user is-active") {
                    live
                } else {
                    self.registered
                }
            } else {
                true
            };
            Ok(CommandResult {
                success,
                exit_code: Some(if success { 0 } else { 1 }),
                stdout: if joined.contains("show -p FragmentPath") {
                    format!("FragmentPath={}", self.fragment)
                } else if asks_for_windows_task_state(program, args) {
                    if live { "Running" } else { "Ready" }.to_string()
                } else if live {
                    "state = running".to_string()
                } else {
                    "state = waiting".to_string()
                },
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn setup_registers_and_starts_the_platform_runtime_now() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Linux,
            RuntimePlatform::Windows,
        ] {
            let root = fixture_dir(&platform.identifier().replace(['/', '\\'], "-"));
            let paths = runtime_paths(platform, &root.join("bin"), &root);
            let manifest = root.join("installer-manifest.json");
            let mut inventory = Inventory::load(&manifest, "test").expect("inventory");
            let mut runner = ServiceManagerModel {
                fragment: paths.definition.display().to_string(),
                ..Default::default()
            };
            ensure(
                platform,
                &paths,
                RuntimeStatus::default(),
                &mut runner,
                &mut inventory,
            )
            .expect("register and start");
            let rendered = runner
                .calls
                .iter()
                .map(|(_, args)| args.join(" "))
                .collect::<Vec<_>>()
                .join(" | ");
            let after = observe(platform, &mut runner).expect("observe after ensure");
            assert!(after.registered && after.live, "{platform:?}: {rendered}");
            match platform {
                // bootstrap starts the job; no kickstart may follow.
                RuntimePlatform::Macos => {
                    assert!(rendered.contains("bootstrap"), "{rendered}");
                    assert!(!rendered.contains("kickstart"), "{rendered}");
                }
                // enable --now starts the job; no separate start may follow.
                RuntimePlatform::Linux => {
                    assert!(rendered.contains("--user enable --now"), "{rendered}");
                    assert!(!rendered.contains("--user start"), "{rendered}");
                }
                // /Create only defines the task; /Run must follow.
                RuntimePlatform::Windows => {
                    assert!(rendered.contains("/Create"), "{rendered}");
                    assert!(rendered.contains("/Run"), "{rendered}");
                }
            }
            assert!(inventory.owns_path("runtime-definition", &paths.definition));
        }
    }

    #[test]
    fn changed_live_macos_definition_refuses_without_writing_or_commands() {
        let root = fixture_dir("live-definition-drift");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        fs::write(&paths.definition, "old plist\n").unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        let mut runner = RecordingRunner::default();
        let error = ensure(
            RuntimePlatform::Macos,
            &paths,
            RuntimeStatus {
                registered: true,
                live: true,
            },
            &mut runner,
            &mut inventory,
        )
        .expect_err("live job must not be rewritten");
        assert!(
            error.contains(&paths.definition.display().to_string()),
            "{error}"
        );
        assert!(
            error.contains("launchctl bootout") && error.contains("launchctl bootstrap"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&paths.definition).unwrap(),
            "old plist\n"
        );
        assert!(runner.calls.is_empty());
        assert!(!inventory.owns_path("runtime-definition", &paths.definition));
    }

    #[test]
    fn changed_registered_definitions_reload_and_unchanged_live_jobs_are_untouched() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Linux,
            RuntimePlatform::Windows,
        ] {
            let root = fixture_dir("stopped-definition-drift");
            let paths = runtime_paths(platform, &root.join("bin"), root.path());
            fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
            let desired = desired_definition(platform, &paths);
            let old = legacy_definitions(platform, &paths, &desired)[1].clone();
            fs::write(&paths.definition, &old).unwrap();
            let mut inventory =
                Inventory::load(root.join("installer-manifest.json"), "test").unwrap();
            inventory.record("runtime-definition", &paths.definition, Map::new());
            let mut runner = RecordingRunner {
                task_xml: Some(old),
                fragment: paths.definition.display().to_string(),
                ..Default::default()
            };
            ensure(
                platform,
                &paths,
                RuntimeStatus {
                    registered: true,
                    live: false,
                },
                &mut runner,
                &mut inventory,
            )
            .unwrap();
            let verbs: Vec<_> = runner
                .calls
                .iter()
                .map(|(_, args)| args.iter().map(String::as_str).collect::<Vec<_>>())
                .collect();
            let expected = match platform {
                RuntimePlatform::Macos => "bootstrap",
                RuntimePlatform::Linux => "daemon-reload",
                RuntimePlatform::Windows => "Set-ScheduledTask",
            };
            assert!(
                verbs
                    .iter()
                    .any(|args| args.iter().any(|arg| arg.contains(expected))),
                "{platform:?}: {verbs:?}"
            );
            assert_eq!(
                fs::read_to_string(&paths.definition).unwrap(),
                desired_definition(platform, &paths)
            );
            runner.calls.clear();
            runner.task_xml = Some(desired);
            ensure(
                platform,
                &paths,
                RuntimeStatus {
                    registered: true,
                    live: true,
                },
                &mut runner,
                &mut inventory,
            )
            .unwrap();
            // Only read-only queries: the exported task, or which file the
            // user manager loads the unit from.
            assert!(
                runner.calls.iter().all(|(_, args)| args
                    .last()
                    .is_some_and(|s| s.contains("Export-ScheduledTask"))
                    || args.join(" ").contains("show -p FragmentPath")),
                "{platform:?}: {:?}",
                runner.calls
            );
        }
    }

    #[test]
    fn service_definitions_escape_xml_path_metacharacters() {
        let paths = RuntimePaths {
            daemon: PathBuf::from("/Users/R&D/<user>\"'/ck-subc"),
            definition: PathBuf::from("unused"),
            config_store_root: PathBuf::from("/Users/R&D/<user>\"'/config-store"),
        };
        for platform in [RuntimePlatform::Macos, RuntimePlatform::Windows] {
            let xml = desired_definition(platform, &paths);
            assert!(
                xml.contains("/Users/R&amp;D/&lt;user&gt;&quot;&apos;/ck-subc"),
                "{xml}"
            );
        }
    }

    /// Setup in a shell with other folders, and the service that starts without
    /// that shell, must use the same ones.
    #[cfg(unix)]
    #[test]
    fn a_definition_gives_the_service_the_folders_that_setup_used() {
        const TEST: &str =
            "setup::runtime::tests::a_definition_gives_the_service_the_folders_that_setup_used";
        const CHILD: &str = "CK_TEST_FOLDERS_OF_SETUP";
        let data = "/srv/A & B/100% \"$mine\"";
        let homes = |data: Option<&str>, config: Option<&str>| ServiceHomes {
            data: data.map(PathBuf::from),
            config: config.map(PathBuf::from),
        };
        if let Some(expected) = std::env::var_os(CHILD) {
            let root = fixture_dir("folders-of-setup");
            for platform in [RuntimePlatform::Macos, RuntimePlatform::Linux] {
                let paths = runtime_paths(platform, &root.join("bin"), root.path());
                let plain = desired_definition(platform, &paths);
                let setup = desired_definition_checked(platform, &paths).unwrap();
                canonical(platform, &setup).unwrap();
                if expected == "other" {
                    assert_eq!(
                        ServiceHomes::in_definition(&setup),
                        homes(Some(data), Some("/etc/ada"))
                    );
                    assert_ne!(setup, plain);
                } else {
                    assert_eq!(setup, plain, "the usual folders need no line");
                }

                // Without a definition, an update writes what setup would.
                assert_eq!(updated_definition(platform, &paths).unwrap(), setup);
                // It never moves a service that runs with the usual folders.
                fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
                fs::write(&paths.definition, &plain).unwrap();
                assert_eq!(updated_definition(platform, &paths).unwrap(), plain);

                // Neither does setup, once the service has data and settings there.
                assert_eq!(desired_definition_checked(platform, &paths).unwrap(), setup);
                let home = super::super::user_home().unwrap();
                let run = home.join(".local/share/cortexkit/run");
                let vault = home.join(".local/share/cortexkit/claustrum");
                let settings = home.join(".config/cortexkit/subc.jsonc");
                fs::create_dir_all(&run).unwrap();
                fs::create_dir_all(settings.parent().unwrap()).unwrap();
                assert_eq!(desired_definition_checked(platform, &paths).unwrap(), setup);
                fs::create_dir(&vault).unwrap();
                fs::write(&settings, "{}").unwrap();
                assert_eq!(desired_definition_checked(platform, &paths).unwrap(), plain);
                fs::remove_dir(&vault).unwrap();
                fs::remove_file(&settings).unwrap();
            }
            return;
        }
        let home = fixture_dir("home-of-setup");
        let usual_data = format!("{}/.local/share/", home.path().display());
        let usual_config = format!("{}/.config", home.path().display());
        for (expected, data_home, config_home) in [
            ("usual", "", ""),
            ("usual", usual_data.as_str(), usual_config.as_str()),
            ("other", data, "/etc/ada"),
        ] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, expected)
                .env("HOME", home.path())
                .env(DATA_HOME, data_home)
                .env(CONFIG_HOME, config_home)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        // From another terminal, an update keeps the folders that the service has.
        let root = fixture_dir("folders-of-service");
        for platform in [RuntimePlatform::Macos, RuntimePlatform::Linux] {
            let paths = runtime_paths(platform, &root.join("bin"), root.path());
            let folders = homes(Some(data), Some("/etc/ada"));
            let current = definition_with(platform, &paths, &folders).unwrap();
            fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
            fs::write(&paths.definition, &current).unwrap();
            assert_eq!(updated_definition(platform, &paths).unwrap(), current);
            assert_eq!(
                desired_definition_checked(platform, &paths).unwrap(),
                current,
                "setup keeps them, too"
            );
        }
    }

    #[test]
    fn systemd_execstart_quotes_one_literal_path() {
        let paths = RuntimePaths {
            daemon: PathBuf::from("/home/A B/100%/a\"b\\c/$d/ck-subc"),
            definition: PathBuf::from("unused"),
            config_store_root: PathBuf::from("/home/A B/100%/a\"b\\c/$d/config-store"),
        };
        let unit = desired_definition(RuntimePlatform::Linux, &paths);
        assert!(
            unit.contains("ExecStart=\"/home/A B/100%%/a\\\"b\\\\c/$$d/ck-subc\" --config-store-root \"/home/A B/100%%/a\\\"b\\\\c/$$d/config-store\"\n"),
            "{unit}"
        );
    }

    #[test]
    fn linux_runtime_delegates_a_daemon_subgroup_for_module_cgroups() {
        let paths = runtime_paths(
            RuntimePlatform::Linux,
            Path::new("/home/test/bin"),
            Path::new("/home/test"),
        );
        let definition = desired_definition(RuntimePlatform::Linux, &paths);

        assert!(
            definition.contains("Delegate=yes\nDelegateSubgroup=daemon\n"),
            "the systemd unit must delegate the daemon's cgroup subtree: {definition}"
        );
    }

    #[test]
    fn linux_runtime_stops_the_daemon_before_the_rest_of_its_cgroup() {
        let paths = runtime_paths(
            RuntimePlatform::Linux,
            Path::new("/home/test/bin"),
            Path::new("/home/test"),
        );
        let definition = desired_definition(RuntimePlatform::Linux, &paths);

        // Under the default KillMode=control-group, systemd signals every
        // module at the same moment as the daemon, ahead of the daemon's
        // shutdown notice and its own bounded stop of its children.
        assert!(
            definition.contains("\nKillMode=mixed\n"),
            "the systemd unit must signal only the daemon first: {definition}"
        );
    }

    /// The daemon's shutdown (notice, drain, then per-child deadlines capped
    /// at 25 s) takes up to 28.25 s and must finish before the service manager
    /// SIGKILLs it, or a protocol none child is orphaned. Both managers'
    /// defaults are overridden explicitly.
    #[test]
    fn service_stop_timeout_outlasts_the_daemons_bounded_shutdown() {
        assert_eq!(DAEMON_STOP_TIMEOUT_SECS, 35);
        let linux = desired_definition(
            RuntimePlatform::Linux,
            &runtime_paths(
                RuntimePlatform::Linux,
                Path::new("/home/test/bin"),
                Path::new("/home/test"),
            ),
        );
        assert!(
            linux.contains("\nTimeoutStopSec=35\n"),
            "the systemd unit must set its stop timeout: {linux}"
        );
        let macos = desired_definition(
            RuntimePlatform::Macos,
            &runtime_paths(
                RuntimePlatform::Macos,
                Path::new("/Users/test/bin"),
                Path::new("/Users/test"),
            ),
        );
        assert!(
            macos.contains("<key>ExitTimeOut</key><integer>35</integer>"),
            "the launchd plist must set its stop timeout: {macos}"
        );
    }

    #[test]
    fn macos_launch_agent_text_names_the_menu_app_for_background_items() {
        let paths = RuntimePaths {
            definition: PathBuf::from("/Users/test/Library/LaunchAgents/cortexkit.subc.plist"),
            daemon: PathBuf::from("/Users/test/CortexKit/Subconscious.app/Contents/MacOS/ck-subc"),
            config_store_root: PathBuf::from("/Users/test/CortexKit/config-store"),
        };
        assert_eq!(
            desired_definition_for_user(RuntimePlatform::Macos, &paths, "unused"),
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\"><dict>",
                "<key>Label</key><string>cortexkit.subc</string>",
                "<key>AssociatedBundleIdentifiers</key><array><string>io.cortexkit.menu</string></array>",
                "<key>ProcessType</key><string>Interactive</string>",
                "<key>ProgramArguments</key><array>",
                "<string>/Users/test/CortexKit/Subconscious.app/Contents/MacOS/ck-subc</string>",
                "<string>--config-store-root</string><string>/Users/test/CortexKit/config-store</string>",
                "</array><key>RunAtLoad</key><true/>",
                "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>",
                "<key>ThrottleInterval</key><integer>10</integer>",
                "<key>ExitTimeOut</key><integer>35</integer>",
                "</dict></plist>\n"
            )
        );
    }

    #[test]
    fn keyless_macos_definition_is_current_without_a_write_or_reload() {
        for recorded_semantics in [false, true] {
            let root = fixture_dir(if recorded_semantics {
                "keyless-macos-recorded"
            } else {
                "keyless-macos-legacy"
            });
            let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
            let desired = desired_definition(RuntimePlatform::Macos, &paths);
            let old = desired.replace(MACOS_ASSOCIATED_BUNDLE_IDENTIFIERS, "");
            fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
            fs::write(&paths.definition, &old).unwrap();
            let mut inventory =
                Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
            let mut fields = Map::new();
            if recorded_semantics {
                fields.insert(
                    "definition_semantics".into(),
                    Value::String(canonical(RuntimePlatform::Macos, &old).unwrap()),
                );
            }
            inventory.record("runtime-definition", &paths.definition, fields);
            let mut runner = RecordingRunner::default();

            let state = definition_state(
                RuntimePlatform::Macos,
                &paths,
                RuntimeStatus {
                    registered: true,
                    live: true,
                },
                &mut runner,
                &inventory,
            )
            .unwrap();
            assert_eq!(state, RuntimeState::Correct);
            ensure(
                RuntimePlatform::Macos,
                &paths,
                RuntimeStatus {
                    registered: true,
                    live: true,
                },
                &mut runner,
                &mut inventory,
            )
            .unwrap();

            assert_eq!(fs::read_to_string(&paths.definition).unwrap(), old);
            assert!(runner.calls.is_empty(), "{:?}", runner.calls);
            let row = inventory
                .entry_for_path("runtime-definition", &paths.definition)
                .unwrap()
                .clone();
            assert!(definition_trusted(
                RuntimePlatform::Macos,
                &paths,
                &row,
                &old
            ));
            assert_eq!(
                row["definition_semantics"].as_str(),
                Some(canonical(RuntimePlatform::Macos, &old).unwrap().as_str())
            );
        }
    }

    #[test]
    fn another_macos_app_association_is_not_a_setup_owned_definition() {
        let root = fixture_dir("foreign-macos-association");
        let paths = runtime_paths(RuntimePlatform::Macos, &root.join("bin"), root.path());
        let desired = desired_definition(RuntimePlatform::Macos, &paths);
        let foreign = desired.replace("io.cortexkit.menu", "com.example.other");
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        fs::write(&paths.definition, &foreign).unwrap();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "darwin-arm64").unwrap();
        let mut fields = Map::new();
        fields.insert(
            "definition_semantics".into(),
            Value::String(canonical(RuntimePlatform::Macos, &desired).unwrap()),
        );
        inventory.record("runtime-definition", &paths.definition, fields);
        let row = inventory
            .entry_for_path("runtime-definition", &paths.definition)
            .unwrap()
            .clone();
        assert!(!definition_trusted(
            RuntimePlatform::Macos,
            &paths,
            &row,
            &foreign
        ));
        let mut runner = RecordingRunner::default();
        let state = definition_state(
            RuntimePlatform::Macos,
            &paths,
            RuntimeStatus {
                registered: true,
                live: true,
            },
            &mut runner,
            &inventory,
        )
        .unwrap();
        assert!(matches!(state, RuntimeState::Unowned { .. }), "{state:?}");
        ensure(
            RuntimePlatform::Macos,
            &paths,
            RuntimeStatus::default(),
            &mut runner,
            &mut inventory,
        )
        .unwrap_err();
        assert_eq!(fs::read_to_string(&paths.definition).unwrap(), foreign);
        assert!(runner.calls.is_empty(), "{:?}", runner.calls);
    }

    #[test]
    fn macos_keepalive_restarts_failures_but_not_successful_exits() {
        let paths = runtime_paths(
            RuntimePlatform::Macos,
            Path::new("/Users/test/bin"),
            Path::new("/Users/test"),
        );
        let plist = desired_definition(RuntimePlatform::Macos, &paths);
        assert!(
            plist.contains("<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>"),
            "KeepAlive must be conditional, not plain true: {plist}"
        );
        assert_eq!(plist.matches("<key>KeepAlive</key>").count(), 1);
        assert!(plist.contains("<key>RunAtLoad</key><true/>"), "{plist}");
        assert!(
            plist.contains("<key>ThrottleInterval</key><integer>10</integer>"),
            "crash loops must be paced: {plist}"
        );
    }

    #[test]
    fn windows_task_settings_support_long_running_crash_recovery() {
        let paths = runtime_paths(
            RuntimePlatform::Windows,
            Path::new("C:\\Users\\test\\bin"),
            Path::new("C:\\Users\\test"),
        );
        let xml = desired_definition_for_user(RuntimePlatform::Windows, &paths, "DOMAIN\\test");
        let settings_start = xml.find("<Settings>").expect("task settings");
        let settings_end = xml.find("</Settings>").expect("settings end");
        let settings = &xml[settings_start..settings_end];
        for expected in [
            "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<StartWhenAvailable>true</StartWhenAvailable>",
            "<RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>",
            "<WakeToRun>false</WakeToRun>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<RestartOnFailure><Interval>PT1M</Interval><Count>255</Count></RestartOnFailure>",
        ] {
            assert!(settings.contains(expected), "missing {expected}: {xml}");
        }
        // taskType, settingsType and restartType all use xs:all (no required
        // ordering). Pin a conventional layout and one copy of each container.
        assert!(xml.find("</Principals>").unwrap() < settings_start);
        assert!(settings_end < xml.find("<Actions ").unwrap());
        assert_eq!(xml.matches("<Settings>").count(), 1);
        assert_eq!(xml.matches("<RestartOnFailure>").count(), 1);
    }

    /// `schtasks /Create /XML` accepts the definition only with the Task
    /// Scheduler namespace on the root element; a fake runner cannot tell,
    /// so the template is pinned here. The daemon path and logon trigger
    /// are the two facts the task exists to carry.
    /// The Windows uninstall drive: `schtasks /Delete` left the daemon it had
    /// started running with its executable open, and the binary removal
    /// after it was refused. Deregistration must end the task before
    /// deleting it, and the delete must not depend on the end succeeding.
    #[test]
    fn windows_deregistration_stops_the_daemon_before_deleting_the_task() {
        let root = fixture_dir("win-deregister");
        let paths = runtime_paths(RuntimePlatform::Windows, &root.join("bin"), root.path());
        let mut runner = RecordingRunner {
            // /End refuses (task not running), taskkill refuses (already
            // exited); /Delete succeeds. Neither refusal may fail the call.
            results: VecDeque::from([false, false, true]),
            ..RecordingRunner::default()
        };
        deregister(RuntimePlatform::Windows, &paths, Some(4242), &mut runner).unwrap();
        let calls: Vec<(&str, &str)> = runner
            .calls
            .iter()
            .map(|(program, args)| (program.as_str(), args[0].as_str()))
            .collect();
        assert_eq!(
            calls,
            [
                ("schtasks.exe", "/End"),
                ("taskkill.exe", "/PID"),
                ("schtasks.exe", "/Delete"),
            ]
        );
        assert_eq!(runner.calls[1].1[1], "4242");
    }

    /// An uninstall that failed after deleting the task leaves the inventory
    /// owning a registration that no longer exists; the retry must treat the
    /// manager's "not found" as already deregistered, and any other refusal
    /// must carry the manager's words.
    #[test]
    fn deregistering_an_absent_registration_is_already_done() {
        struct NotFound(u32, &'static str);
        impl CommandRunner for NotFound {
            fn run(&mut self, _p: &str, _a: &[String]) -> Result<CommandResult, String> {
                Ok(CommandResult {
                    success: false,
                    exit_code: Some(self.0.cast_signed()),
                    stdout: String::new(),
                    stderr: self.1.into(),
                })
            }
        }
        let root = fixture_dir("deregister-absent");
        let paths = runtime_paths(RuntimePlatform::Windows, &root.join("bin"), root.path());
        for (code, text) in [
            (
                0x8007_0002,
                "ERROR: The system cannot find the file specified.",
            ),
            (
                0x8007_0002,
                "FEHLER: Das System kann die angegebene Datei nicht finden.",
            ),
            (
                0x8007_0003,
                "FEHLER: Das System kann den angegebenen Pfad nicht finden.",
            ),
        ] {
            deregister(
                RuntimePlatform::Windows,
                &paths,
                None,
                &mut NotFound(code, text),
            )
            .unwrap();
        }
        let refused = deregister(
            RuntimePlatform::Windows,
            &paths,
            None,
            &mut NotFound(0x8007_0005, "FEHLER: Zugriff verweigert"),
        )
        .unwrap_err();
        assert!(refused.contains("Zugriff verweigert"), "{refused}");
        let error =
            deregister(RuntimePlatform::Macos, &paths, None, &mut RefusingRunner).unwrap_err();
        assert!(error.contains("Bootstrap failed: 5"), "{error}");
        assert!(error.contains("launchctl bootout"), "{error}");
    }

    #[test]
    fn windows_logon_trigger_is_scoped_to_the_current_user() {
        let paths = runtime_paths(
            RuntimePlatform::Windows,
            Path::new("C:\\Users\\u\\AppData\\Local\\cortexkit\\bin"),
            Path::new("C:\\Users\\u"),
        );
        let xml =
            desired_definition_for_user(RuntimePlatform::Windows, &paths, "DOMAIN\\alice&operator");

        assert!(
            xml.contains("<LogonTrigger><Enabled>true</Enabled><UserId>DOMAIN\\alice&amp;operator</UserId></LogonTrigger>"),
            "{xml}"
        );
        assert!(
            xml.contains("<Principal id=\"Author\"><UserId>DOMAIN\\alice&amp;operator</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal>"),
            "{xml}"
        );
    }

    #[test]
    fn windows_task_definition_carries_the_scheduler_namespace() {
        let paths = runtime_paths(
            RuntimePlatform::Windows,
            Path::new("C:\\Users\\u\\AppData\\Local\\cortexkit\\bin"),
            Path::new("C:\\Users\\u"),
        );
        let xml =
            desired_definition_for_user(RuntimePlatform::Windows, &paths, "TESTDOMAIN\\testuser");
        assert!(
            xml.starts_with(
                "<Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">"
            ),
            "{xml}"
        );
        assert!(xml.contains(
            "<LogonTrigger><Enabled>true</Enabled><UserId>TESTDOMAIN\\testuser</UserId></LogonTrigger>"
        ));
        // The path is rendered by the host's path joiner, so it is compared
        // to what runtime_paths produced rather than to a literal.
        let command = format!("<Command>{}</Command>", paths.daemon.to_string_lossy());
        assert!(xml.contains(&command), "{xml}");
    }

    #[test]
    fn restart_verbs_match_the_upgrade_daemon_target() {
        let plist = Path::new("/Users/u/Library/LaunchAgents/cortexkit.subc.plist");
        let macos = restart_commands(RuntimePlatform::Macos, plist);
        // Out and back in, both against the definition file, so launchd
        // re-derives the program's code requirement from the replaced binary.
        assert_eq!(macos.len(), 2);
        assert_eq!(macos[0].0, "launchctl");
        assert_eq!(macos[0].1[0], "bootout");
        assert_eq!(macos[0].1[2], plist.to_string_lossy());
        assert_eq!(macos[1].0, "launchctl");
        assert_eq!(macos[1].1[0], "bootstrap");
        assert_eq!(macos[1].1[2], plist.to_string_lossy());
        assert!(!macos
            .iter()
            .any(|(_, args)| args.iter().any(|a| a == "kickstart")));
        let linux = restart_commands(RuntimePlatform::Linux, plist);
        assert_eq!(linux[0].0, "systemctl");
        assert_eq!(
            linux[0].1[..2],
            ["--user".to_string(), "restart".to_string()]
        );
        let windows = restart_commands(RuntimePlatform::Windows, plist);
        assert_eq!(windows[0].1[0], "/End");
        assert_eq!(windows[1].1[0], "/Run");
    }
}

#[cfg(test)]
mod reconciliation_tests {
    use super::super::{
        model::{Component, ComponentState, SetupObserved, SetupOperation, SetupRequest},
        planner::{execute_setup, plan_setup, ExecutionMode, SetupExecutor},
    };
    use super::*;
    use cortexkit_test_support::ScratchDir;

    struct Manager {
        calls: Vec<String>,
        announcement_error: Option<&'static str>,
        paths: RuntimePaths,
        task_xml: String,
        old: Option<DaemonProcess>,
        exit_polls: usize,
    }
    impl CommandRunner for Manager {
        fn announce_restart(&mut self, connection: Option<&Path>) -> Result<(), String> {
            if let Some(error) = self.announcement_error {
                self.calls.push(format!(
                    "announce restart {}",
                    connection
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                ));
                return Err(error.into());
            }
            Ok(())
        }
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            let command = format!("{program} {}", args.join(" "));
            self.calls.push(command.clone());
            if command.contains("New-ScheduledTaskAction") && command.contains("Set-ScheduledTask")
            {
                assert!(command.contains("-Argument ([string]$x.Task.Actions.Exec.Arguments)"));
                self.task_xml = fs::read_to_string(&self.paths.definition).unwrap();
            }
            if args
                .first()
                .is_some_and(|s| s == "bootstrap" || s == "/Run")
            {
                assert!(
                    self.old.is_none() || self.exit_polls >= 3,
                    "start raced old process"
                );
                let text = fs::read_to_string(&self.paths.definition).unwrap();
                assert!(
                    text.contains("RestartOnFailure") || text.contains("SuccessfulExit"),
                    "definition must be refreshed before start"
                );
            }
            let stdout = if command.contains("Export-ScheduledTask") {
                self.task_xml.clone()
            } else if command.contains("show -p FragmentPath") {
                format!("FragmentPath={}", self.paths.definition.display())
            } else if asks_for_windows_task_state(program, args) {
                "Running".to_string()
            } else {
                "state = running".to_string()
            };
            Ok(CommandResult {
                success: true,
                exit_code: Some(0),
                stdout,
                stderr: String::new(),
            })
        }

        fn daemon_processes(&mut self, _: &Path) -> Result<Vec<DaemonProcess>, String> {
            Ok(self.old.iter().cloned().collect())
        }

        fn process_running(&mut self, _: &DaemonProcess) -> bool {
            self.exit_polls += 1;
            self.exit_polls < 3
        }
    }
    fn fixture(
        platform: RuntimePlatform,
        old: bool,
        owned: bool,
    ) -> (ScratchDir, RuntimePaths, Inventory, Manager) {
        let root = ScratchDir::new("definition-reconciliation");
        let paths = runtime_paths(platform, &root.join("bin"), root.path());
        fs::create_dir_all(paths.definition.parent().unwrap()).unwrap();
        let desired = desired_definition_checked(platform, &paths).unwrap();
        let text = if old {
            legacy_definitions(platform, &paths, &desired)[1].clone()
        } else {
            desired
        };
        fs::write(&paths.definition, &text).unwrap();
        let mut inventory = Inventory::load(root.join("inventory.json"), "test").unwrap();
        if owned {
            inventory.record("runtime-definition", &paths.definition, Map::new());
        }
        let manager = Manager {
            calls: vec![],
            announcement_error: None,
            paths: paths.clone(),
            task_xml: text,
            old: None,
            exit_polls: 0,
        };
        (root, paths, inventory, manager)
    }
    fn plan(state: RuntimeState) -> super::super::planner::SetupPlan {
        let mut observed = SetupObserved::unconfigured_current_host();
        observed
            .components
            .insert(Component::Core, ComponentState::Correct);
        observed
            .components
            .insert(Component::Claustrum, ComponentState::Correct);
        observed.claustrum_binaries_owned = true;
        observed.owned_auth_version = Some(super::super::planner::SETUP_VAULT_FLOOR.parse());
        observed.runtime = state;
        plan_setup(&observed, &SetupRequest::install(vec![]))
    }
    const LIVE: RuntimeStatus = RuntimeStatus {
        registered: true,
        live: true,
    };

    #[test]
    fn macos_definition_pins_absolute_config_store_root() {
        for data in [
            "/Users/test/.local/share/cortexkit",
            "/Users/Some & One/.local/share/cortexkit",
        ] {
            let paths = RuntimePaths {
                definition: PathBuf::from("unused.plist"),
                daemon: PathBuf::from(format!("{data}/bin/{}", platform_binary("ck-subc"))),
                config_store_root: PathBuf::from(format!("{data}/config-store")),
            };
            let plist = desired_definition_for_user(RuntimePlatform::Macos, &paths, "unused");
            let document = roxmltree::Document::parse_with_options(
                &plist,
                roxmltree::ParsingOptions {
                    allow_dtd: true,
                    ..Default::default()
                },
            )
            .unwrap();
            let arguments = document
                .descendants()
                .find(|node| node.has_tag_name("key") && node.text() == Some("ProgramArguments"))
                .unwrap()
                .next_sibling()
                .unwrap();
            assert!(arguments.has_tag_name("array"));
            let values = arguments
                .children()
                .filter(|node| node.has_tag_name("string"))
                .map(|node| node.text().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                values,
                [
                    format!("{data}/bin/{}", platform_binary("ck-subc")),
                    "--config-store-root".into(),
                    format!("{data}/config-store")
                ]
            );
        }
    }

    #[test]
    fn linux_definition_pins_absolute_config_store_root() {
        for data in [
            "/home/test/.local/share/cortexkit",
            "/home/Some One/.local/share/cortexkit",
        ] {
            let paths = RuntimePaths {
                definition: PathBuf::from("unused.service"),
                daemon: PathBuf::from(format!("{data}/bin/{}", platform_binary("ck-subc"))),
                config_store_root: PathBuf::from(format!("{data}/config-store")),
            };
            let unit = desired_definition_for_user(RuntimePlatform::Linux, &paths, "unused");
            assert!(
                unit.contains(&format!(
                    "ExecStart=\"{data}/bin/{}\" --config-store-root \"{data}/config-store\"\n",
                    platform_binary("ck-subc")
                )),
                "{unit}"
            );
        }
        let mut paths = runtime_paths(
            RuntimePlatform::Linux,
            Path::new("relative/bin"),
            Path::new("unused"),
        );
        paths.config_store_root = PathBuf::from("relative data/config-store");
        let unit = desired_definition_checked(RuntimePlatform::Linux, &paths).unwrap();
        // std::path::absolute is what the renderer calls; on Windows it also
        // rewrites the separators, so a hand-joined path would not match.
        let absolute = std::path::absolute("relative data/config-store").unwrap();
        assert!(unit.contains(&format!(
            "--config-store-root {}\n",
            systemd_argument(&absolute.to_string_lossy())
        )));
    }

    #[test]
    fn windows_definition_pins_absolute_config_store_root() {
        for data in [
            r"C:\Users\test\AppData\Local\cortexkit",
            r"C:\Users\Some & One\AppData\Local\cortexkit",
        ] {
            let paths = RuntimePaths {
                definition: PathBuf::from("unused.xml"),
                daemon: PathBuf::from(format!(r"{data}\bin\ck-subc.exe")),
                config_store_root: PathBuf::from(format!(r"{data}\config-store")),
            };
            let xml = desired_definition_for_user(RuntimePlatform::Windows, &paths, "DOMAIN\\test");
            let document = roxmltree::Document::parse(&xml).unwrap();
            let arguments = document
                .descendants()
                .find(|node| node.has_tag_name("Arguments"))
                .unwrap()
                .text()
                .unwrap();
            assert_eq!(
                arguments,
                format!(r#"--config-store-root "{data}\config-store""#)
            );
        }
    }
    #[test]
    fn upgrade_and_setup_restart_even_when_restart_announcement_is_refused() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Linux,
            RuntimePlatform::Windows,
        ] {
            for error in ["unknown_control_op", "connection refused"] {
                let (_root, paths, _inventory, mut manager) = fixture(platform, false, true);
                manager.announcement_error = Some(error);
                restart_via_service_manager_on(platform, &paths, None, &mut manager, None).unwrap();
                assert_announcement_immediately_precedes_stop(&manager.calls);
            }
        }
    }

    fn assert_announcement_immediately_precedes_stop(calls: &[String]) {
        let stop = calls
            .iter()
            .position(|call| {
                call.contains(" bootout ")
                    || call.contains(" /End ")
                    || call.contains("--user restart ")
            })
            .expect("restart must stop the service");
        assert!(
            stop > 0 && calls[stop - 1].starts_with("announce restart "),
            "{calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("announce restart "))
                .count(),
            1
        );
        assert!(
            calls[stop..].iter().any(|call| call.contains(" bootstrap ")
                || call.contains(" /Run ")
                || call.contains("--user restart ")),
            "restart must still start the service: {calls:?}"
        );
    }

    #[test]
    fn materialized_legacy_task_upgrades_to_current_desired_definition() {
        let platform = RuntimePlatform::Windows;
        let (_root, paths, mut inventory, mut manager) = fixture(platform, true, true);
        let fixture_path = r"C:\Users\fixture\AppData\Local\cortexkit\bin\ck-subc.exe";
        let source = include_str!("fixtures/legacy-task.xml")
            .replace(fixture_path, &xml_text(&paths.daemon.to_string_lossy()));
        // The command runner returns account names after Windows has verified
        // the exported SID, just as export_windows_task does on a real host.
        manager.task_xml = include_str!("fixtures/legacy-task-export.xml")
            .replace(fixture_path, &xml_text(&paths.daemon.to_string_lossy()))
            .replace(
                "S-1-5-21-1-2-3-1001",
                &xml_text(&current_windows_user().unwrap()),
            );
        fs::write(&paths.definition, &source).unwrap();
        assert!(matches!(
            definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap(),
            RuntimeState::Outdated { .. }
        ));
        ensure(platform, &paths, LIVE, &mut manager, &mut inventory).unwrap();
        assert_eq!(
            fs::read_to_string(&paths.definition).unwrap(),
            desired_definition_checked(platform, &paths).unwrap()
        );
    }

    #[test]
    fn edited_registered_command_refuses_with_field_without_writing() {
        let platform = RuntimePlatform::Windows;
        let (_root, paths, mut inventory, mut manager) = fixture(platform, false, true);
        let before = fs::read(&paths.definition).unwrap();
        manager.task_xml = manager.task_xml.replace("ck-subc", "other-daemon");
        let error = ensure(platform, &paths, LIVE, &mut manager, &mut inventory).unwrap_err();
        assert!(
            error.contains("Command[0]") && error.contains("user-edited task"),
            "{error}"
        );
        assert_eq!(fs::read(&paths.definition).unwrap(), before);
        assert!(manager
            .calls
            .iter()
            .all(|call| call.contains("Export-ScheduledTask")));
    }

    #[test]
    fn outdated_owned_definition_plans_update() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Windows,
            RuntimePlatform::Linux,
        ] {
            let (_root, paths, inventory, mut manager) = fixture(platform, true, true);
            let state = definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap();
            let plan = plan(state);
            assert!(plan.is_authorized());
            assert!(
                plan.operations
                    .contains(&SetupOperation::UpdateRuntimeDefinition {
                        restart: platform == RuntimePlatform::Macos
                    }),
                "{}",
                plan.render()
            );
            assert!(plan.render().contains("restart after a crash"));
            if platform == RuntimePlatform::Macos {
                assert!(plan.render().contains("every module"));
            }
        }
    }

    #[test]
    fn current_definition_plans_no_update_despite_formatting() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Windows,
            RuntimePlatform::Linux,
        ] {
            let (_root, paths, inventory, mut manager) = fixture(platform, false, true);
            let text = fs::read_to_string(&paths.definition).unwrap();
            let formatted = if platform == RuntimePlatform::Linux {
                text.replace("=", " = ")
            } else {
                text.replace("><", ">\n  <")
            };
            fs::write(&paths.definition, &formatted).unwrap();
            manager.task_xml = formatted;
            let state = definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap();
            assert_eq!(state, RuntimeState::Correct);
            let plan = plan(state);
            assert!(!plan.operations.iter().any(|s| matches!(
                s,
                SetupOperation::UpdateRuntimeDefinition { .. } | SetupOperation::RegisterRuntime
            )));
        }
    }

    /// Spaces that setup didn't write don't make the file somebody else's, so
    /// they must not take the folders from the service either.
    #[cfg(unix)]
    #[test]
    fn a_formatted_definition_keeps_the_folders_of_its_service() {
        for platform in [RuntimePlatform::Macos, RuntimePlatform::Linux] {
            let (_root, paths, mut inventory, mut manager) = fixture(platform, false, false);
            let homes = ServiceHomes {
                data: Some("/srv/A & B = C".into()),
                config: Some("/etc/ada".into()),
            };
            let written = definition_with(platform, &paths, &homes).unwrap();
            inventory.record(
                "runtime-definition",
                &paths.definition,
                Map::from_iter([(
                    "definition_semantics".into(),
                    Value::String(canonical(platform, &written).unwrap()),
                )]),
            );
            let formatted = if platform == RuntimePlatform::Linux {
                written.replace("Environment=", "Environment = ")
            } else {
                written.replace("><", ">\n  <")
            };
            assert_ne!(formatted, written);
            fs::write(&paths.definition, &formatted).unwrap();

            let state = definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap();
            assert_eq!(state, RuntimeState::Correct, "{platform:?}");
            assert_eq!(updated_definition(platform, &paths).unwrap(), written);
        }

        // A folder that somebody commented out doesn't come back.
        for platform in [RuntimePlatform::Macos, RuntimePlatform::Linux] {
            let (_root, paths, mut inventory, mut manager) = fixture(platform, false, false);
            let folder = |data: &str| ServiceHomes {
                data: Some(data.into()),
                config: Some(format!("{data}/config").into()),
            };
            let written = definition_with(platform, &paths, &folder("/srv/current")).unwrap();
            inventory.record(
                "runtime-definition",
                &paths.definition,
                Map::from_iter([(
                    "definition_semantics".into(),
                    Value::String(canonical(platform, &written).unwrap()),
                )]),
            );
            let old = definition_environment(platform, &folder("/srv/old"));
            let commented = if platform == RuntimePlatform::Linux {
                let old = old.replace("Environment=", "# Environment=");
                written.replacen("Environment=", &format!("{old}Environment="), 1)
            } else {
                let start = "<key>EnvironmentVariables</key><dict>";
                let old = old
                    .strip_prefix(start)
                    .unwrap()
                    .strip_suffix("</dict>")
                    .unwrap();
                written.replace(start, &format!("{start}<!-- {old} -->"))
            };
            assert!(commented.contains("/srv/old/config"));
            fs::write(&paths.definition, &commented).unwrap();

            let state = definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap();
            assert_eq!(state, RuntimeState::Correct, "{platform:?}");
            for new in [
                updated_definition(platform, &paths),
                desired_definition_checked(platform, &paths),
            ] {
                assert_eq!(new.unwrap(), written);
            }
        }

        // A folder that can't be read must not disappear from the definition.
        let platform = RuntimePlatform::Linux;
        let (_root, paths, _inventory, _manager) = fixture(platform, false, false);
        let mut unit = fs::read_to_string(&paths.definition).unwrap();
        unit.push_str("[Service]\nEnvironment=XDG_DATA_HOME=/srv/a\n");
        fs::write(&paths.definition, &unit).unwrap();
        for new in [
            updated_definition(platform, &paths),
            desired_definition_checked(platform, &paths),
        ] {
            let error = new.unwrap_err();
            assert!(error.contains("XDG_DATA_HOME"), "{error}");
        }
    }

    #[test]
    fn unowned_definition_refused_without_overwrite() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Windows,
            RuntimePlatform::Linux,
        ] {
            for owned_but_edited in [false, true] {
                let (_root, paths, mut inventory, mut manager) =
                    fixture(platform, true, owned_but_edited);
                if owned_but_edited {
                    let text = fs::read_to_string(&paths.definition)
                        .unwrap()
                        .replace("ck-subc", "custom-daemon");
                    fs::write(&paths.definition, text).unwrap();
                }
                let before = fs::read(&paths.definition).unwrap();
                let state =
                    definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap();
                let applied = ensure(
                    platform,
                    &paths,
                    RuntimeStatus::default(),
                    &mut manager,
                    &mut inventory,
                );
                assert_eq!(fs::read(&paths.definition).unwrap(), before);
                assert!(applied.is_err());
                assert!(matches!(state, RuntimeState::Unowned { .. }));
                assert!(!plan(state).is_authorized());
                assert!(manager.calls.is_empty());
            }
        }
    }

    #[test]
    fn recorded_windows_definition_trusts_equivalent_json_only() {
        let platform = RuntimePlatform::Windows;
        let (_root, paths, _inventory, _) = fixture(platform, false, true);
        let text = "<Task><Settings><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><RestartOnFailure><Count>255</Count></RestartOnFailure></Settings></Task>";
        let recorded = r#"{
            "name":"Task","namespace":"","attributes":{},"text":"","children":[{
                "name":"Settings","namespace":"","attributes":{},"text":"","children":[
                    {"name":"ExecutionTimeLimit","namespace":"","attributes":{},"text":"PT0S","children":[]},
                    {"name":"RestartOnFailure","namespace":"","attributes":{},"text":"","children":[
                        {"name":"Count","namespace":"","attributes":{},"text":"255","children":[]}
                    ]}
                ]
            }]
        }"#;
        let trust = |semantics: &str, task: &str| {
            let row = serde_json::json!({"definition_semantics": semantics});
            definition_trusted(platform, &paths, &row, task)
        };
        assert!(trust(recorded, text));
        assert!(!trust(recorded, &text.replace("<Count>255", "<Count>1")));
        assert!(!trust("{", text));

        let task_with_actions = |first, second| {
            format!("<Task><Actions><Exec><Command>{first}</Command></Exec><Exec><Command>{second}</Command></Exec></Actions></Task>")
        };
        let recorded = canonical(platform, &task_with_actions("first.exe", "second.exe")).unwrap();
        assert!(!trust(
            &recorded,
            &task_with_actions("second.exe", "first.exe")
        ));
    }

    #[test]
    fn recorded_definition_edits_and_registered_task_edits_are_refused() {
        for platform in [
            RuntimePlatform::Macos,
            RuntimePlatform::Windows,
            RuntimePlatform::Linux,
        ] {
            let (_root, paths, mut inventory, mut manager) = fixture(platform, false, true);
            let text = fs::read_to_string(&paths.definition).unwrap();
            inventory
                .update_owned_string(
                    "runtime-definition",
                    &paths.definition,
                    "definition_semantics",
                    canonical(platform, &text).unwrap(),
                )
                .unwrap();
            let old = legacy_definitions(platform, &paths, &text)[1].clone();
            fs::write(&paths.definition, old).unwrap();
            assert!(matches!(
                definition_state(platform, &paths, LIVE, &mut manager, &inventory).unwrap(),
                RuntimeState::Unowned { .. }
            ));
        }
        let (_root, paths, inventory, mut manager) = fixture(RuntimePlatform::Windows, false, true);
        manager.task_xml = manager
            .task_xml
            .replace("<Count>255</Count>", "<Count>1</Count>");
        assert!(matches!(
            definition_state(
                RuntimePlatform::Windows,
                &paths,
                LIVE,
                &mut manager,
                &inventory
            )
            .unwrap(),
            RuntimeState::Unowned { .. }
        ));
        assert!(manager
            .calls
            .iter()
            .all(|s| s.contains("Export-ScheduledTask")));
    }

    #[test]
    fn windows_restart_reports_the_stop_without_claiming_all_work_finished() {
        struct Stopped;
        impl CommandRunner for Stopped {
            fn run(&mut self, _program: &str, args: &[String]) -> Result<CommandResult, String> {
                assert!(args.iter().any(|arg| arg == "/Run"));
                Ok(CommandResult {
                    success: true,
                    ..CommandResult::default()
                })
            }

            fn end_service(&mut self, _: &Path, _: Option<&Path>, _: Duration) -> bool {
                true
            }
        }

        let platform = RuntimePlatform::Windows;
        let (_root, paths, _, _) = fixture(platform, false, true);
        let details =
            restart_via_service_manager_on(platform, &paths, None, &mut Stopped, None).unwrap();
        assert!(
            details.starts_with("the service was asked to stop, had time to finish, and stopped;"),
            "{details}"
        );
    }

    #[test]
    fn upgrade_definition_restart_waits_for_the_connected_daemon() {
        for platform in [RuntimePlatform::Windows, RuntimePlatform::Macos] {
            let (root, paths, _inventory, mut manager) = fixture(platform, false, true);
            let connection = root.join("connection.json");
            subc_transport::write_atomic(
                &connection,
                &subc_transport::ConnectionInfo {
                    schema: subc_transport::SCHEMA_VERSION,
                    wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                    endpoints: vec![subc_transport::Endpoint {
                        host: "127.0.0.1".into(),
                        port: 1,
                    }],
                    key: vec![7; 32],
                    daemon_id: [8; 16],
                    pid: 123,
                    daemon_ver: "test".into(),
                },
            )
            .unwrap();
            manager.old = Some(DaemonProcess {
                pid: 123,
                start_time: 1,
            });
            let old = connected_daemon(&mut manager, &paths.daemon, Some(&connection)).unwrap();
            restart_via_service_manager_on(
                platform,
                &paths,
                Some(&connection),
                &mut manager,
                old.as_ref(),
            )
            .unwrap();
            assert_eq!(manager.exit_polls, 3);
        }
    }

    #[test]
    fn unplanned_live_owned_macos_definition_still_refuses() {
        let (_root, paths, mut inventory, mut manager) =
            fixture(RuntimePlatform::Macos, true, true);
        let before = fs::read(&paths.definition).unwrap();
        let error = ensure(
            RuntimePlatform::Macos,
            &paths,
            LIVE,
            &mut manager,
            &mut inventory,
        )
        .unwrap_err();
        assert!(error.contains("Nothing was written"), "{error}");
        assert_eq!(fs::read(&paths.definition).unwrap(), before);
        assert!(manager.calls.is_empty());
    }

    #[test]
    fn windows_definition_update_never_stops_or_runs_live_task() {
        let (_root, paths, mut inventory, mut manager) =
            fixture(RuntimePlatform::Windows, true, true);
        ensure(
            RuntimePlatform::Windows,
            &paths,
            LIVE,
            &mut manager,
            &mut inventory,
        )
        .unwrap();
        assert!(manager
            .calls
            .iter()
            .any(|s| s.contains("Set-ScheduledTask")));
        assert!(!manager
            .calls
            .iter()
            .any(|s| s.contains(" /End ") || s.contains(" /Run ") || s.contains(" /Create ")));
    }

    #[test]
    fn confirmed_definition_reload_coalesces_config_restart() {
        struct Executor {
            calls: Vec<SetupOperation>,
        }
        impl SetupExecutor for Executor {
            type Error = ();
            fn apply(&mut self, step: &SetupOperation) -> Result<(), ()> {
                self.calls.push(step.clone());
                Ok(())
            }
            fn runtime_was_live(&self) -> bool {
                true
            }
            fn preview_restart_required(&mut self) -> Result<Vec<String>, ()> {
                Ok(vec!["env".into()])
            }
        }
        let mut plan = plan(RuntimeState::Outdated { restart: true });
        plan.operations.insert(
            0,
            SetupOperation::ConfigureComponent {
                component: Component::Core,
            },
        );
        let mut executor = Executor { calls: vec![] };
        execute_setup(&plan, ExecutionMode::Apply, &mut executor).unwrap();
        assert!(!executor
            .calls
            .iter()
            .any(|s| matches!(s, SetupOperation::RestartRuntime { .. })));
    }
}

#[cfg(all(test, windows))]
#[path = "windows_task_tests.rs"]
mod windows_task_tests;
