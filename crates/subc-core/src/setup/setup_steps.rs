//! What Setup can do on Linux about a finding of a module's own doctor.
//!
//! Such a finding names the step that solves it, and nothing else: an id. What the
//! step is called, which packages it installs and which commands run as
//! administrator is written here. An id that isn't in [`STEPS`] and isn't
//! [`PROTECTION_STEP`] only informs, so a module, or a program that exchanged one,
//! can't make an administrator run anything.

#[cfg(target_os = "linux")]
use std::path::Path;
use std::{fs, path::PathBuf, time::Duration};

use cortexkit_doctor::{runner, CheckOutput, Finding, Mode};
use subc_control::ModuleProtocol;
use subc_daemon::daemon_config;

use super::app_protection::Protection;

/// The program from the packages. Only for a guess, before the module that knows
/// it better is installed.
const BUBBLEWRAP: &str = "/usr/bin/bwrap";
const RULES: &str = "/etc/apparmor.d";
#[cfg(target_os = "linux")]
const RULES_TO_COPY: &str = "/usr/share/apparmor/extra-profiles";
/// Which module is asked. No other module's finding has a step here.
const MODULE: &str = "aft";
/// What Setup itself put on this computer, in the folder of setup's logs.
#[cfg(target_os = "linux")]
const RECORD: &str = "installed-by-administrator";

/// Linux systems for which the same packages do the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum System {
    /// 24.04 and newer: programs without a rule can't make user namespaces, which
    /// bubblewrap needs.
    Ubuntu,
    OlderUbuntu,
    Debian,
    /// Also Fedora and the systems made from Red Hat.
    RedHat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackageManager {
    Apt,
    Dnf,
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

static STEPS: [Step; 4] = [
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

/// A step that a module asks for and that this computer's Linux has.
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

fn needed(module: &str, asked: Vec<Asked>, os_release: &str) -> Option<Needed> {
    let (system, system_name) = system(os_release)?;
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
    let os_release = os_release()?;
    let answer = module_answer(options)?;
    needed(MODULE, asked_for(&answer), &os_release)
}

/// Whether `ck setup operator-prompt` offers something about this finding.
pub fn is_offered(module: &str, finding: &Finding) -> bool {
    if asks_for_protection(module, finding) {
        return super::app_protection::read() == Protection::Off;
    }
    finding.setup_step().is_some_and(|id| {
        os_release()
            .and_then(|text| system(&text))
            .is_some_and(|(system, _)| step(module, id.as_str(), system).is_some())
    })
}

/// Whether the step may be needed once the module is installed. An app has to
/// hear of it before.
pub fn may_be_needed() -> bool {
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
    /// The step for bubblewrap on the system that this `/etc/os-release` describes.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn sample(os_release: &str) -> Self {
        let asked = vec![("sample".into(), "aft.bubblewrap".into())];
        needed(MODULE, asked, os_release).expect("a system from the table")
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

/// Which kind of system this is, by what it says about itself. The tools that
/// happen to be installed say nothing: `apt-get` also exists for Fedora.
fn system(os_release: &str) -> Option<(System, Option<&'static str>)> {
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
#[cfg(target_os = "linux")]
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

#[cfg(test)]
#[path = "setup_steps_tests.rs"]
mod tests;
