//! What Setup can do on Linux and Windows about a finding of a module's own doctor.
//!
//! Such a finding names the step that solves it, and nothing else: an id. What the
//! step is called, which packages it installs and which commands run, on Linux as
//! administrator, is written here. An id that isn't in [`STEPS`] and isn't
//! [`PROTECTION_STEP`] only informs, so a module, or a program that exchanged one,
//! can't make an administrator run anything.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use cortexkit_doctor::{runner, CheckOutput, Finding, Mode};
use subc_control::ModuleProtocol;
use subc_daemon::daemon_config;

use super::{
    app_protection::Protection,
    left_over::{LeftOver, VERIFY},
};

/// The program from the packages. Only for a guess, before the module that knows
/// it better is installed.
const BUBBLEWRAP: &str = "/usr/bin/bwrap";
const RULES: &str = "/etc/apparmor.d";
#[cfg(target_os = "linux")]
const RULES_TO_COPY: &str = "/usr/share/apparmor/extra-profiles";
/// Which module is asked. No other module's finding has a step here.
const MODULE: &str = "aft";
/// What Setup itself put on this computer, in the folder of setup's logs.
const RECORD: &str = "installed-by-administrator";

/// PowerShell 7, as winget calls it.
const POWERSHELL: &str = "Microsoft.PowerShell";
/// Everything that Setup tells winget. `--exact` and `--source` keep another package
/// with a similar name out, and the last three keep winget from asking on a console that
/// nobody sees. winget takes the package in the format of the Store, which is for this
/// account alone, so Windows asks for no administrator.
const WINGET_ARGUMENTS: [&str; 9] = [
    "install",
    "--id",
    POWERSHELL,
    "--exact",
    "--source",
    "winget",
    "--accept-source-agreements",
    "--accept-package-agreements",
    "--disable-interactivity",
];
/// A slow connection needs some minutes. After that, somebody should look.
const WINGET_PATIENCE: Duration = Duration::from_secs(15 * 60);
/// How [`RECORD`] names it.
const RECORDED_POWERSHELL: &str = "powershell";

/// Systems for which the same packages do the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum System {
    /// 24.04 and newer: programs without a rule can't make user namespaces, which
    /// bubblewrap needs.
    Ubuntu,
    OlderUbuntu,
    Debian,
    /// Also Fedora and the systems made from Red Hat.
    RedHat,
    /// One that has winget.
    Windows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackageManager {
    Apt,
    Dnf,
    /// Runs as the person and needs no administrator.
    Winget,
}

/// One row: what a step does on one kind of system.
#[derive(Debug, PartialEq, Eq)]
pub struct Step {
    id: &'static str,
    module: &'static str,
    system: System,
    manager: PackageManager,
    packages: &'static [&'static str],
    /// A rule for AppArmor that the packages bring but don't switch on.
    rule: Option<&'static str>,
}

static STEPS: [Step; 5] = [
    Step {
        id: "aft.bubblewrap",
        module: MODULE,
        system: System::Ubuntu,
        manager: PackageManager::Apt,
        packages: &["bubblewrap", "apparmor-profiles"],
        rule: Some("bwrap-userns-restrict"),
    },
    Step {
        id: "aft.bubblewrap",
        module: MODULE,
        system: System::OlderUbuntu,
        manager: PackageManager::Apt,
        packages: &["bubblewrap"],
        rule: None,
    },
    Step {
        id: "aft.bubblewrap",
        module: MODULE,
        system: System::Debian,
        manager: PackageManager::Apt,
        packages: &["bubblewrap"],
        rule: None,
    },
    Step {
        id: "aft.bubblewrap",
        module: MODULE,
        system: System::RedHat,
        manager: PackageManager::Dnf,
        packages: &["bubblewrap"],
        rule: None,
    },
    Step {
        id: "aft.powershell",
        module: MODULE,
        system: System::Windows,
        manager: PackageManager::Winget,
        packages: &[POWERSHELL],
        rule: None,
    },
];

/// The step that turns on [`super::app_protection`]. It has no row above, because it
/// installs nothing and is the same on every system. Setup sees by itself whether
/// that setting is off, so this id only leads to the same place.
const PROTECTION_STEP: &str = "aft.saved_keys";

/// Whether a module's finding is about the setting that `ck doctor` reports itself.
pub fn is_our_own_finding(module: &str, finding: &Finding) -> bool {
    asks_for_protection(module, finding) && super::app_protection::read() == Protection::Off
}

fn asks_for_protection(module: &str, finding: &Finding) -> bool {
    module == MODULE
        && finding
            .setup_step()
            .is_some_and(|id| id.as_str() == PROTECTION_STEP)
}

fn step(module: &str, id: &str, system: System) -> Option<&'static Step> {
    STEPS
        .iter()
        .find(|step| step.module == module && step.id == id && step.system == system)
}

impl Step {
    /// Whether this installs PowerShell 7 on Windows. No administrator's script does it.
    pub fn is_powershell(&self) -> bool {
        self.manager == PackageManager::Winget
    }

    /// Whether the package needs a rule on this system, which Setup copies.
    pub fn has_rule(&self) -> bool {
        self.rule.is_some()
    }

    /// The arguments of the administrator's script for this step, from its sixth on.
    #[cfg(target_os = "linux")]
    pub(super) fn arguments(&self, root: &Path) -> Vec<std::ffi::OsString> {
        // Unattended updates of a system can take minutes. After that, somebody
        // should look, and the person shouldn't wait for it.
        let (patience, pause) = (180, 5);
        #[cfg(feature = "test-support")]
        let (patience, pause) = match std::env::var("CK_TEST_PACKAGE_PATIENCE") {
            Ok(seconds) => (seconds.parse().expect("a number of seconds"), 1),
            Err(_) => (patience, pause),
        };
        let manager = match self.manager {
            PackageManager::Apt => "apt",
            PackageManager::Dnf => "dnf",
            PackageManager::Winget => unreachable!("Linux has no winget"),
        };
        let root = if root == Path::new("/") {
            Path::new("")
        } else {
            root
        };
        [
            manager.into(),
            root.into(),
            patience.to_string().into(),
            pause.to_string().into(),
            self.rule.unwrap_or_default().into(),
            self.packages.join(" ").into(),
        ]
        .into()
    }

    /// The same as lines of a command that an administrator runs themselves. They print
    /// nothing unless something fails. A rule that an administrator wrote stays.
    #[cfg(target_os = "linux")]
    pub(super) fn administrator_lines(&self, root: &Path) -> String {
        let at = |path: &str| {
            root.join(path.trim_start_matches('/'))
                .display()
                .to_string()
        };
        let packages = self.packages.join(" ");
        let mut lines = match self.manager {
            // A new computer often has no list of the packages yet, or an old one.
            PackageManager::Apt => format!(
                r#"export DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1
apt="{}"
install_them() {{ "$apt" install -y --no-remove {packages} </dev/null >/dev/null; }}
install_them 2>/dev/null || {{ "$apt" update </dev/null >/dev/null && install_them; }}
"#,
                at("/usr/bin/apt-get")
            ),
            PackageManager::Dnf => format!(
                "\"{}\" install -y {packages} </dev/null >/dev/null\n",
                at("/usr/bin/dnf")
            ),
            PackageManager::Winget => unreachable!("Linux has no winget"),
        };
        if let Some(rule) = self.rule {
            lines.push_str(&format!(
                r#"limits="{}"
[ -e "$limits" ] || cp "{}" "$limits"
"{}" -r "$limits"
"#,
                at(&format!("{RULES}/{rule}")),
                at(&format!("{RULES_TO_COPY}/{rule}")),
                at("/usr/sbin/apparmor_parser")
            ));
        }
        lines
    }
}

/// A step that a module asks for and that this computer's system has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Needed {
    pub step: &'static Step,
    /// The finding that must be gone afterwards.
    finding: String,
    /// The system as a person knows it, or `None` for one that is made from
    /// another, such as Linux Mint.
    pub system_name: Option<&'static str>,
}

/// A finding, and the step that its module names for it.
type Asked = (String, String);

/// Which steps a module's answer asks for. Only the ids are read. The commands that a
/// finding can carry are for a person to read and never run from here.
fn asked_for(answer: &CheckOutput) -> Vec<Asked> {
    answer
        .findings()
        .iter()
        .filter_map(|finding| {
            let step = finding.setup_step()?;
            Some((finding.id().to_string(), step.to_string()))
        })
        .collect()
}

fn needed(module: &str, asked: Vec<Asked>, (system, system_name): Named) -> Option<Needed> {
    asked.into_iter().find_map(|(finding, id)| {
        Some(Needed {
            step: step(module, &id, system)?,
            finding,
            system_name,
        })
    })
}

/// Ask the module what is missing. This can take some seconds; nobody is asked.
/// `None` when nothing is missing, when Setup can't change it here, and when the
/// module isn't installed.
pub fn find() -> Option<Needed> {
    find_with(&runner::Options::new())
}

/// How much of the time in [`find_within`] is kept for ending a program that
/// doesn't answer.
pub const TIME_TO_STOP: Duration = Duration::from_millis(300);

/// The same for a caller that waits only for `limit`. A module that is slower is
/// ended before that, and then it isn't known.
pub fn find_within(limit: Duration) -> Option<Needed> {
    let ending = TIME_TO_STOP / 3;
    let mut limits = runner::Limits::default();
    limits.check = limit.checked_sub(TIME_TO_STOP)?;
    limits.exit_grace = ending;
    limits.term_to_kill = ending;
    find_with(&runner::Options::new().with_limits(limits))
}

fn find_with(options: &runner::Options) -> Option<Needed> {
    let system = this_system()?;
    let answer = module_answer(options)?;
    needed(MODULE, asked_for(&answer), system)
}

/// Whether `ck setup operator-prompt` offers something about this finding.
pub fn is_offered(module: &str, finding: &Finding) -> bool {
    if asks_for_protection(module, finding) {
        return super::app_protection::read() == Protection::Off;
    }
    finding.setup_step().is_some_and(|id| {
        this_system().is_some_and(|(system, _)| step(module, id.as_str(), system).is_some())
    })
}

/// Whether the step may be needed once the module is installed. An app has to
/// hear of it before.
pub fn may_be_needed() -> bool {
    if winget().is_some() {
        // The module also works with the bash of Git for Windows.
        return !powershell_is_there() && !program_file("ProgramFiles", "Git/bin/bash.exe");
    }
    let Some(root) = root() else { return false };
    let there = |path: &str| root.join(path.trim_start_matches('/')).exists();
    os_release()
        .and_then(|text| system(&text))
        .is_some_and(|(system, _)| {
            let rule_missing = STEPS
                .iter()
                .filter(|step| step.system == system)
                .filter_map(|step| step.rule)
                .any(|rule| !there(&format!("{RULES}/{rule}")));
            rule_missing || !there(BUBBLEWRAP)
        })
}

/// What a person calls Setup's last part here. Where winget is, that part can only
/// install PowerShell 7.
pub(super) fn part_name() -> &'static str {
    if winget().is_some() {
        LeftOver::PowerShell.name()
    } else {
        VERIFY
    }
}

/// What the module says after the step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// The finding is gone.
    Works,
    StillMissing,
    /// The module didn't answer.
    Unknown,
}

impl Needed {
    /// The same as something that a setup left undone.
    pub fn left_over(&self) -> LeftOver {
        if self.step.is_powershell() {
            LeftOver::PowerShell
        } else {
            LeftOver::Limits
        }
    }

    /// The step for bubblewrap on the system that this `/etc/os-release` describes.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn sample(os_release: &str) -> Self {
        let asked = vec![("sample".into(), "aft.bubblewrap".into())];
        needed(MODULE, asked, system(os_release).expect("a known system"))
            .expect("a system from the table")
    }

    /// The step for PowerShell 7 on Windows.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn powershell_sample() -> Self {
        let asked = vec![("sample".into(), "aft.powershell".into())];
        needed(MODULE, asked, WINDOWS).expect("a system from the table")
    }

    /// Ask the module again. Only its answer counts: a package manager's success
    /// doesn't show that the program can do its work on this computer.
    pub fn proof(&self) -> Proof {
        let Some(answer) = module_answer(&runner::Options::new()) else {
            return Proof::Unknown;
        };
        // The finding can come back without a step, which means that Setup can't
        // solve it. It is there all the same.
        let there = |finding: &Finding| finding.id().as_str() == self.finding;
        if answer.findings().iter().any(there) {
            Proof::StillMissing
        } else {
            Proof::Works
        }
    }
}

fn module_answer(options: &runner::Options) -> Option<CheckOutput> {
    let program = module_program()?;
    match runner::check(program, Mode::Quick, options) {
        Ok(answer) => Some(answer),
        Err(error) => {
            super::presentation::log(format!("the doctor of {MODULE}: {}", error.as_str()));
            None
        }
    }
}

/// The module's program from this computer's settings, as `ck doctor` finds it.
fn module_program() -> Option<PathBuf> {
    let config = daemon_config::load(daemon_config::default_config_path()).ok()??;
    config
        .modules
        .into_iter()
        .find(|module| module.module_id == MODULE)
        .filter(|module| module.script.is_none() && module.protocol != ModuleProtocol::None)
        .map(|module| module.program)
        .filter(|program| program.is_absolute())
}

pub fn module_is_installed() -> bool {
    module_program().is_some()
}

/// The folder that holds `/etc` and `/usr`. `None` where Setup offers nothing.
fn root() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return super::app_protection::root();
    #[cfg(not(target_os = "linux"))]
    None
}

fn os_release() -> Option<String> {
    let root = root()?;
    ["etc/os-release", "usr/lib/os-release"]
        .iter()
        .find_map(|file| fs::read_to_string(root.join(file)).ok())
}

/// A system from the table, and its name for a person.
type Named = (System, Option<&'static str>);

const WINDOWS: Named = (System::Windows, Some("Windows"));

/// `None` where Setup offers nothing.
fn this_system() -> Option<Named> {
    if winget().is_some() {
        return Some(WINDOWS);
    }
    system(&os_release()?)
}

/// Which kind of system this is, by what it says about itself. The tools that
/// happen to be installed say nothing: `apt-get` also exists for Fedora.
fn system(os_release: &str) -> Option<Named> {
    let value = |key: &str| {
        os_release.lines().find_map(|line| {
            let (name, value) = line.trim().split_once('=')?;
            (name == key).then(|| value.trim_matches(['"', '\'']))
        })
    };
    let id = value("ID")?;
    let like = value("ID_LIKE").unwrap_or_default();
    let family = std::iter::once(id)
        .chain(like.split_whitespace())
        .find(|name| ["ubuntu", "debian", "fedora", "rhel"].contains(name))?;
    let (system, name) = match family {
        "ubuntu" => (ubuntu(id, value)?, "Ubuntu"),
        "debian" => (System::Debian, "Debian"),
        "fedora" => (System::RedHat, "Fedora"),
        _ => (System::RedHat, "Red Hat"),
    };
    Some((system, (id == family).then_some(name)))
}

/// `None` when the system doesn't say which Ubuntu it is or is made from.
fn ubuntu<'a>(id: &str, value: impl Fn(&str) -> Option<&'a str>) -> Option<System> {
    let newer = if id == "ubuntu" {
        let (year, month) = value("VERSION_ID")?.split_once('.')?;
        (year.parse::<u32>().ok()?, month.parse::<u32>().ok()?) >= (24, 4)
    } else {
        // Its own version number says nothing about Ubuntu's.
        ![
            "trusty", "xenial", "bionic", "focal", "jammy", "kinetic", "lunar", "mantic",
        ]
        .contains(&value("UBUNTU_CODENAME")?)
    };
    Some(if newer {
        System::Ubuntu
    } else {
        System::OlderUbuntu
    })
}

/// How the step ended, as the administrator's script reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Complete,
    /// Another program installed something the whole time.
    Locked,
    /// The system's package sources don't have the package.
    NotFound,
    Offline,
    DiskFull,
    /// The package manager couldn't do it for another reason, or never said how
    /// it ended.
    Failed,
    RuleFailed,
    /// An administrator has a file of their own where the rule goes.
    ForeignRule,
}

#[cfg(target_os = "linux")]
impl Outcome {
    pub(super) fn from_script(word: &str) -> Self {
        match word {
            "complete" => Self::Complete,
            "locked" => Self::Locked,
            "not_found" => Self::NotFound,
            "offline" => Self::Offline,
            "disk_full" => Self::DiskFull,
            "rule_failed" => Self::RuleFailed,
            "foreign_rule" => Self::ForeignRule,
            _ => Self::Failed,
        }
    }
}

/// Remember that Setup put a package or a rule on this computer, so that removing
/// CortexKit names only what came with it.
pub(super) fn remember(what: &str) {
    let write = || -> Result<(), String> {
        let folder = super::presentation::SetupLog::directory()?;
        super::file_modes::create_private_directory(&folder)?;
        let mut kept = fs::read_to_string(folder.join(RECORD)).unwrap_or_default();
        if !kept.lines().any(|line| line == what) {
            kept.push_str(what);
            kept.push('\n');
            fs::write(folder.join(RECORD), kept).map_err(|error| error.to_string())?;
        }
        Ok(())
    };
    if let Err(error) = write() {
        super::presentation::log(format!("could not remember the installed {what}: {error}"));
    }
}

/// What Setup installed and removing CortexKit leaves, because other programs may
/// use it by now.
#[cfg(target_os = "linux")]
pub(super) fn left_behind() -> Option<String> {
    let folder = super::presentation::SetupLog::directory().ok()?;
    let kept = fs::read_to_string(folder.join(RECORD)).ok()?;
    let has = |what: &str| kept.lines().any(|line| line == what);
    let package = (has("package") && super::app_protection::is_there(BUBBLEWRAP))
        .then(|| "the program bubblewrap".to_owned());
    let rule = STEPS
        .iter()
        .find_map(|step| step.rule)
        .map(|rule| format!("{RULES}/{rule}"))
        .filter(|rule| has("rule") && super::app_protection::is_there(rule));
    match (package, rule) {
        (Some(package), Some(rule)) => Some(format!("{package} and its rule {rule}")),
        (package, rule) => package.or_else(|| rule.map(|rule| format!("bubblewrap's rule {rule}"))),
    }
}

/// winget, the installer that is part of Windows, if this account has it. `None` on
/// other systems. The place is fixed, so that no program of the same name on `PATH`
/// can run instead.
fn winget() -> Option<PathBuf> {
    // A test must never install anything, also not on a Windows that has winget.
    #[cfg(feature = "test-support")]
    let program = std::env::var_os("CK_TEST_WINGET").map(PathBuf::from);
    #[cfg(not(feature = "test-support"))]
    let program = cfg!(windows)
        .then(|| std::env::var_os("LOCALAPPDATA"))
        .flatten()
        .map(|folder| PathBuf::from(folder).join(r"Microsoft\WindowsApps\winget.exe"))
        .filter(|program| program.is_absolute());
    program.filter(|program| is_there(program))
}

/// Windows puts links of its own kind into the folder `WindowsApps`. They start a
/// program, but looking at what they lead to fails.
fn is_there(program: &Path) -> bool {
    fs::symlink_metadata(program).is_ok()
}

fn program_file(folder: &str, path: &str) -> bool {
    std::env::var_os(folder).is_some_and(|folder| is_there(&Path::new(&folder).join(path)))
}

/// In the format of the Store or from the older installer.
fn powershell_is_there() -> bool {
    program_file("LOCALAPPDATA", "Microsoft/WindowsApps/pwsh.exe")
        || program_file("ProgramFiles", "PowerShell/7/pwsh.exe")
}

/// The command for a person to run themselves.
pub(super) fn powershell_command() -> String {
    format!("winget {}", WINGET_ARGUMENTS.join(" "))
}

/// PowerShell 7, if Setup installed it and it is still there.
pub(super) fn powershell_left_behind() -> Option<&'static str> {
    let folder = super::presentation::SetupLog::directory().ok()?;
    let kept = fs::read_to_string(folder.join(RECORD)).ok()?;
    let ours = kept.lines().any(|line| line == RECORDED_POWERSHELL);
    (ours && powershell_is_there()).then_some("PowerShell 7")
}

/// How winget ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WingetEnd {
    Complete,
    /// Nothing to install, because it is on this computer.
    AlreadyThere,
    /// The person stopped it.
    Refused,
    Offline,
    DiskFull,
    TookTooLong,
    /// Its exit code, or `None` when it didn't start or was ended by something else.
    Other(Option<u32>),
}

impl WingetEnd {
    /// The first group are winget's own codes, as far as they can come with a package in
    /// the format of the Store. Their names are from
    /// <https://github.com/microsoft/winget-cli/blob/master/doc/windows/package-manager/winget/returnCodes.md>.
    /// An older winget passes on the code of Windows itself for some of them. Those are
    /// the second group, from
    /// <https://learn.microsoft.com/en-us/windows/win32/appxpkg/troubleshooting>.
    fn from_code(code: u32) -> Self {
        match code {
            0 => Self::Complete,
            0x8A15_0008 // APPINSTALLER_CLI_ERROR_DOWNLOAD_FAILED
            // The source is winget's list of packages, which it gets from the internet.
            | 0x8A15_0045 // APPINSTALLER_CLI_ERROR_SOURCE_OPEN_FAILED
            | 0x8A15_004B // APPINSTALLER_CLI_ERROR_FAILED_TO_OPEN_ALL_SOURCES
            | 0x8A15_0107 // APPINSTALLER_CLI_ERROR_INSTALL_NO_NETWORK
            => Self::Offline,
            0x8A15_002B // APPINSTALLER_CLI_ERROR_UPDATE_NOT_APPLICABLE
            | 0x8A15_008E // APPINSTALLER_CLI_ERROR_UPDATE_INSTALL_TECHNOLOGY_MISMATCH
            | 0x8A15_010D // APPINSTALLER_CLI_ERROR_INSTALL_ALREADY_INSTALLED
            | 0x8A15_010E // APPINSTALLER_CLI_ERROR_INSTALL_DOWNGRADE
            => Self::AlreadyThere,
            0x8A15_0105 // APPINSTALLER_CLI_ERROR_INSTALL_DISK_FULL
            => Self::DiskFull,
            0x8A15_010C // APPINSTALLER_CLI_ERROR_INSTALL_CANCELLED_BY_USER
            => Self::Refused,

            0x8007_3CF4 // ERROR_INSTALL_OUT_OF_DISK_SPACE
            => Self::DiskFull,
            0x8007_3CF5 // ERROR_INSTALL_NETWORK_FAILURE
            => Self::Offline,
            0x8007_3CF8 // ERROR_INSTALL_CANCEL
            => Self::Refused,
            0x8007_3CFB // ERROR_PACKAGE_ALREADY_EXISTS
            | 0x8007_3D06 // ERROR_INSTALL_PACKAGE_DOWNGRADE
            => Self::AlreadyThere,
            code => Self::Other(Some(code)),
        }
    }
}

/// Install PowerShell 7 and wait for it, but not without an end. `still` is called every
/// few seconds. Only [`Needed::proof`] says whether the module can use it.
pub fn install_powershell(still: &mut dyn FnMut()) -> WingetEnd {
    let Some(program) = winget() else {
        return WingetEnd::Other(None);
    };
    let there_before = powershell_is_there();
    let patience = WINGET_PATIENCE;
    #[cfg(feature = "test-support")]
    let patience = match std::env::var("CK_TEST_PACKAGE_PATIENCE") {
        Ok(seconds) => Duration::from_secs(seconds.parse().expect("a number of seconds")),
        Err(_) => patience,
    };
    let end = run_winget(&program, patience, still).unwrap_or_else(|error| {
        super::presentation::log(format!("winget: {error}"));
        WingetEnd::Other(None)
    });
    super::presentation::log(format!("winget: {end:X?}"));
    if end == WingetEnd::Complete && !there_before {
        remember(RECORDED_POWERSHELL);
    }
    end
}

fn run_winget(
    program: &Path,
    patience: Duration,
    still: &mut dyn FnMut(),
) -> io::Result<WingetEnd> {
    let mut command = Command::new(program);
    command
        .args(WINGET_ARGUMENTS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // This way it gets no console window. Closing the job also ends what winget started,
    // and Windows closes it when this process ends early.
    #[cfg(windows)]
    let subc_jobobject::ContainedChild { mut child, job } =
        subc_jobobject::spawn_contained(&mut command)?;
    #[cfg(not(windows))]
    let mut child = command.spawn()?;
    let output = child.stdout.take().expect("stdout is piped");
    let (send, said) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use io::BufRead as _;
        for line in io::BufReader::new(output).split(b'\n') {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let log = |line: Vec<u8>| {
        // Its progress bars are lines that it writes over again and again.
        let line = String::from_utf8_lossy(&line);
        let line = line.trim().rsplit('\r').next().unwrap_or_default().trim();
        if line.contains(char::is_alphanumeric) {
            super::presentation::log(line);
        }
    };
    let started = Instant::now();
    let mut said_still = started;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() >= patience {
            break None;
        }
        if said_still.elapsed() >= Duration::from_secs(3) {
            said_still = Instant::now();
            still();
        }
        said.try_iter().for_each(log);
        std::thread::sleep(Duration::from_millis(100));
    };
    if status.is_none() {
        child.kill()?;
        child.wait()?;
    }
    #[cfg(windows)]
    drop(job);
    // A program that winget left running can hold the output open.
    while let Ok(line) = said.recv_timeout(Duration::from_millis(500)) {
        log(line);
    }
    Ok(match status {
        None => WingetEnd::TookTooLong,
        Some(status) => status.code().map_or(WingetEnd::Other(None), |code| {
            WingetEnd::from_code(code.cast_unsigned())
        }),
    })
}

#[cfg(test)]
#[path = "setup_steps_tests.rs"]
mod tests;
