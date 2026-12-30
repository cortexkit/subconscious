//! What an administrator has to allow once on Linux: the per-user rule for
//! "Verify it's you", the setting without which commands get no saved keys and
//! Alfonso isn't recognized ([`super::app_protection`]), and the packages that a
//! module needs ([`super::setup_steps`]). One password is enough for all of them.

use std::io;

use subc_control::operator_prompt::OperatorPrompt;
#[cfg(any(target_os = "linux", feature = "test-support", test))]
use subc_control::operator_prompt::OperatorPromptState;

#[cfg(target_os = "linux")]
use subc_presence::polkit::RuleState;

#[cfg(target_os = "linux")]
use super::app_protection;
use super::{
    app_protection::Protection,
    left_over::{without_protection, WITHOUT_LIMITS},
    setup_steps::{self, Outcome, Step},
};

/// CortexKit's files outside the person's own folders: the rule of this account, and
/// the setting, which counts for the whole computer. The setting isn't among them
/// while another account needs it.
#[cfg(target_os = "linux")]
fn ours(uid: u32) -> Vec<String> {
    let mut files = vec![subc_presence::polkit::action_path(uid)];
    if !another_account_uses_cortexkit(uid) {
        files.push(app_protection::FILE.to_owned());
    }
    files
}

/// Whether there is the rule for "Verify it's you" of another account than `uid`. No
/// account may look into another one's home folder, so this is what tells.
#[cfg(target_os = "linux")]
fn another_account_uses_cortexkit(uid: u32) -> bool {
    let Some(root) = app_protection::root() else {
        return false;
    };
    let own = subc_presence::polkit::action_path(uid);
    let own = std::path::Path::new(own.trim_start_matches('/'));
    let Some(folder) = own.parent() else {
        return false;
    };
    std::fs::read_dir(root.join(folder))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let name = entry.file_name();
            Some(name.as_os_str()) != own.file_name()
                && name
                    .to_str()
                    .and_then(|name| name.strip_prefix("io.cortexkit.subc.elevate.u"))
                    .and_then(|name| name.strip_suffix(".policy"))
                    .is_some_and(|uid| uid.parse::<u32>().is_ok())
        })
}

/// Said when the setting stays because of another account.
#[cfg(target_os = "linux")]
fn shared_setting(uid: u32) -> Option<String> {
    (app_protection::is_there(app_protection::FILE) && another_account_uses_cortexkit(uid)).then(
        || {
            format!(
                "Kept, because another account on this computer uses CortexKit, too: {}.",
                app_protection::FILE
            )
        },
    )
}

/// What stays behind when CortexKit is removed, and how an administrator removes
/// it. `None` when there is nothing.
#[cfg(target_os = "linux")]
pub(super) fn left_behind() -> Option<String> {
    let uid = subc_os::effective_uid();
    let files: Vec<_> = ours(uid)
        .into_iter()
        .filter(|file| app_protection::is_there(file))
        .collect();
    let ours = (!files.is_empty()).then(|| {
        format!(
            "Kept for an administrator to remove: {}. Run: sudo rm {}",
            files.join(" and "),
            files.join(" ")
        )
    });
    let packages = setup_steps::left_behind()
        .map(|packages| format!("Kept, because other programs may use it: {packages}."));
    // The command stands at the end, so that it can be copied.
    let notes: Vec<_> = [shared_setting(uid), packages, ours]
        .into_iter()
        .flatten()
        .collect();
    (!notes.is_empty()).then(|| notes.join(" "))
}

#[cfg(target_os = "linux")]
fn removal_command(uid: u32) -> String {
    format!(
        "sudo rm -f -- {}\n",
        ours(uid)
            .iter()
            .map(|file| format!("'{file}'"))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// One command that does `work` for the account `uid`, for an administrator to copy
/// and run under any account of this computer. It needs no file of ours, because
/// nobody else may be able to read this person's home folder. A shell reads it as one
/// quoted text, so that `bash`, `zsh`, `dash` and `fish` take it alike. So nothing in it
/// may contain an apostrophe. Running it again changes nothing.
#[cfg(target_os = "linux")]
fn administrator_command(work: Work, uid: u32, root: &std::path::Path) -> String {
    let mut script = String::from("\nset -e\numask 022\n");
    if work.rule {
        let path = subc_presence::polkit::action_path(uid);
        script.push_str(&format!(
            r#"rule="{}"
cat >"$rule.new.$$" <<"END_OF_RULE"
{}END_OF_RULE
mv -f "$rule.new.$$" "$rule"
"#,
            root.join(path.trim_start_matches('/')).display(),
            rule_without_apostrophes(uid)
        ));
    }
    if work.app_protection {
        script.push_str(&app_protection::administrator_lines(root));
    }
    if let Some(step) = work.step {
        script.push_str(&step.administrator_lines(root));
    }
    script.push_str(if work.rule {
        "echo \"Done. CortexKit can ask on this computer now.\"\n"
    } else {
        "echo \"Done. This computer is set up now.\"\n"
    });
    format!("sudo /bin/sh -c '{script}'")
}

/// polkit reads the same rule from it. The shell's own way to write an apostrophe
/// (`'\''`) makes `fish` remove spaces from the lines after it when a person pastes them.
#[cfg(target_os = "linux")]
fn rule_without_apostrophes(uid: u32) -> String {
    subc_presence::polkit::action_xml(uid).replace('\'', "&apos;")
}

/// The same for this account. Empty on macOS and Windows, where nothing is missing.
pub fn command_for_an_administrator(work: Work) -> String {
    #[cfg(target_os = "linux")]
    {
        let root = app_protection::root().unwrap_or_else(|| "/".into());
        administrator_command(work, rustix::process::getuid().as_raw(), &root)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = work;
        String::new()
    }
}

/// What is missing before "Verify it's you" can be asked here. Always `None` on
/// macOS and Windows, which bring their own prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missing {
    /// The rule has to be installed. False when the way is blocked otherwise.
    pub rule: bool,
    /// There is a rule, but it asks only at the computer's own screen.
    pub outdated: bool,
    /// This computer doesn't tell the account whether it has a password. Say
    /// [`PASSWORD_CONDITION`] before the person allows anything.
    pub password_unknown: bool,
    /// The same as in `server.describe`, with the finished sentence.
    pub prompt: OperatorPrompt,
}

/// For a terminal. Without a password nobody can answer the check.
pub const PASSWORD_CONDITION: &str =
    "If your account has no password, set one first with `sudo passwd $USER`.";

/// Look what is missing. This can take up to three seconds; nobody is asked.
pub fn missing() -> Option<Missing> {
    read_missing(true)
}

/// Doctor won't suggest a password repair unless the need for one is known.
pub(crate) fn missing_for_doctor() -> Option<Missing> {
    read_missing(false)
}

fn read_missing(include_password_hint: bool) -> Option<Missing> {
    // A test's result must not depend on the polkit of the computer it runs on, so
    // `.cargo/config.toml` sets this for every test. A test build that a person
    // installs doesn't have it, and looks at the real computer.
    #[cfg(feature = "test-support")]
    if let Ok(state) = std::env::var("CK_TEST_OPERATOR_PROMPT") {
        return scripted(&state);
    }
    #[cfg(target_os = "linux")]
    {
        let uid = subc_os::effective_uid();
        let rule = subc_presence::polkit::rule_state(uid);
        let outdated =
            rule == RuleState::Outdated && !subc_os::login_session::has_graphical_session(uid);
        let mut missing = needed(
            rule == RuleState::Missing,
            outdated,
            subc_daemon::operator_prompt::read(),
        )?;
        missing.password_unknown =
            include_password_hint && missing.rule && subc_presence::password_is_unknown();
        Some(missing)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = include_password_hint;
        None
    }
}

/// What is missing for a person who typed `ck setup operator-prompt`. Unlike
/// [`missing`], this also counts an older rule that still asks at the computer's own
/// screen, so that the command replaces it.
pub fn missing_for_the_command() -> Option<Missing> {
    #[cfg(feature = "test-support")]
    if let Ok(state) = std::env::var("CK_TEST_OPERATOR_PROMPT") {
        return scripted(&state);
    }
    #[cfg(target_os = "linux")]
    {
        let rule = subc_presence::polkit::rule_state(subc_os::effective_uid());
        let prompt = subc_daemon::operator_prompt::read();
        if rule == RuleState::Current && prompt.state == OperatorPromptState::Ready {
            return None;
        }
        Some(Missing {
            rule: rule != RuleState::Current,
            outdated: rule == RuleState::Outdated,
            password_unknown: rule != RuleState::Current && subc_presence::password_is_unknown(),
            prompt,
        })
    }
    #[cfg(not(target_os = "linux"))]
    None
}

#[cfg(any(target_os = "linux", feature = "test-support", test))]
fn needed(missing: bool, outdated: bool, prompt: OperatorPrompt) -> Option<Missing> {
    let blocked = prompt.state == OperatorPromptState::NotPossible;
    let rule = !blocked && (missing || outdated);
    (rule || prompt.state != OperatorPromptState::Ready).then_some(Missing {
        rule,
        outdated: rule && outdated,
        password_unknown: false,
        prompt,
    })
}

/// Which program asks for the administrator's password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Administrator {
    /// `sudo`, in the terminal that this process has.
    Terminal,
    /// `pkexec`, in the system's own window.
    Window,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InstallError {
    /// The person closed the window.
    Closed,
    /// This account may not act as an administrator here, so trying again doesn't
    /// help. [`command_for_an_administrator`] does.
    NeedsAdministrator(String),
    Failed(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("the password window was closed"),
            Self::NeedsAdministrator(error) | Self::Failed(error) => f.write_str(error),
        }
    }
}

/// What the administrator's password is needed for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Install the rule for this account, or replace the one that is there.
    pub rule: bool,
    /// Keep other programs from looking into a running one, now and after a restart.
    pub app_protection: bool,
    /// Alfonso is on this computer, so the setting is for it, too.
    pub app: bool,
    /// Install the packages of this step.
    pub step: Option<&'static Step>,
}

impl Work {
    pub fn is_empty(&self) -> bool {
        !self.rule && !self.app_protection && self.step.is_none()
    }
}

/// What happens after the password. Installing a package can take minutes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// The password was right, and the packages are being installed.
    Installing,
    /// Another program installs something. The script waits until it is done.
    Waiting,
    /// Nothing new for some seconds.
    Still,
}

#[cfg(target_os = "linux")]
impl Work {
    /// The last argument of the script, which doesn't use it. The password window
    /// shows the first 38 and the last 37 characters of the command, and nothing
    /// else that this program could write. So the script starts with a comment that
    /// this text ends, and each text has 37 characters.
    fn in_the_window(self) -> &'static str {
        match (self.rule, self.app_protection, self.step.is_some()) {
            (true, false, false) => "CortexKit's question: Verify it's you",
            (true, true, false) if self.app => "Verify it's you, and Alfonso's window",
            (true, true, false) => "Verify it's you, and your saved keys.",
            (false, _, false) if self.app => "what Alfonso needs to show its window",
            (false, _, false) => "saved keys for your Fonsos' commands.",
            (true, false, true) => "Verify it's you, and commands' limits",
            (true, true, true) => "the three things that you just chose.",
            (false, true, true) if self.app => "Alfonso's window and commands' limits",
            (false, true, true) => "your saved keys and commands' limits.",
            (false, false, true) => "the limits for your Fonsos' commands.",
        }
    }
}

/// Do it with one question for the password. Success says only that Linux let
/// it happen: look again with [`missing`], `app_protection::after_change` and
/// `setup_steps::Needed::proof`. The packages' own end is in the result, so that
/// a missing network doesn't hide what else was done.
pub fn install(
    administrator: Administrator,
    work: Work,
    progress: &mut dyn FnMut(Progress),
) -> Result<Option<Outcome>, InstallError> {
    #[cfg(feature = "test-support")]
    if let Ok(result) = std::env::var("CK_TEST_OPERATOR_PROMPT_INSTALL") {
        return match result.as_str() {
            "ok" | "setting-has-no-effect" => {
                // The next look must see the new rule.
                *INSTALLED_FOR_TEST
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) |= work.rule;
                #[cfg(target_os = "linux")]
                {
                    // The real script, in the folder that the test gave.
                    let protect = work.app_protection && result == "ok";
                    if !protect && work.step.is_none() {
                        return Ok(None);
                    }
                    let root = app_protection::root().expect("a test's own folder");
                    let mut command = std::process::Command::new("/bin/sh");
                    command.args(["-c", app_protection::SCRIPT, "sh", "", ""]);
                    let work = Work {
                        app_protection: protect,
                        ..work
                    };
                    command.args(later_arguments(work, &root));
                    administrator.run(command, work, progress)
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (administrator, progress);
                    Ok(None)
                }
            }
            "closed" => Err(InstallError::Closed),
            other => Err(administrator.failed(other.into(), may_try_again)),
        };
    }
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::getuid().as_raw();
        if work.is_empty() {
            return Ok(None);
        }
        let rule = if work.rule {
            subc_presence::polkit::action_xml(uid)
        } else {
            String::new()
        };
        let mut command = administrator.command();
        command
            .args(["/bin/sh", "-c", app_protection::SCRIPT, "sh"])
            .arg(rule)
            .arg(subc_presence::polkit::action_path(uid))
            .args(later_arguments(work, "/".as_ref()));
        administrator.run(command, work, progress)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (administrator, work, progress);
        Ok(None)
    }
}

/// The script's arguments behind the rule for "Verify it's you".
#[cfg(target_os = "linux")]
fn later_arguments(work: Work, root: &std::path::Path) -> Vec<std::ffi::OsString> {
    let mut arguments = if work.app_protection {
        app_protection::script(root).to_vec()
    } else {
        vec![std::ffi::OsString::new(); 3]
    };
    match work.step {
        Some(step) => arguments.extend(step.arguments(root)),
        None => arguments.extend(vec![std::ffi::OsString::new(); 6]),
    }
    arguments.push(work.in_the_window().into());
    arguments
}

#[cfg(target_os = "linux")]
impl Administrator {
    fn command(self) -> std::process::Command {
        match self {
            Self::Terminal => std::process::Command::new("sudo"),
            Self::Window => {
                let mut command = std::process::Command::new("/usr/bin/pkexec");
                // Without a window, it must not turn to a terminal that the
                // app was started from.
                command.arg("--disable-internal-agent");
                command
            }
        }
    }

    /// Wait for the command, however long it takes. The script itself limits what can
    /// be ended without harm; ending a package manager in the middle of its work
    /// would do more damage than waiting for it.
    fn run(
        self,
        mut command: std::process::Command,
        work: Work,
        progress: &mut dyn FnMut(Progress),
    ) -> Result<Option<Outcome>, InstallError> {
        use std::{
            io::BufRead,
            process::Stdio,
            sync::mpsc::{self, RecvTimeoutError},
        };
        let name = match self {
            Self::Terminal => "sudo",
            Self::Window => "pkexec",
        };
        if self == Self::Window {
            // The setup stream owns stdin.
            command.stdin(Stdio::null());
        }
        // `sudo` asks on the terminal itself, so its question still appears.
        let mut child = command.stdout(Stdio::piped()).spawn().map_err(|error| {
            self.failed(format!("could not start {name}: {error}"), may_try_again)
        })?;
        let output = child.stdout.take().expect("stdout is piped");
        let mut outcome = work.step.map(|_| Outcome::Failed);
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in io::BufReader::new(output).split(b'\n') {
                let Ok(line) = line else { break };
                let line = String::from_utf8_lossy(&line).into_owned();
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut installing = false;
        loop {
            let line = match lines.recv_timeout(std::time::Duration::from_secs(3)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => {
                    if installing {
                        progress(Progress::Still);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            match line.split_once(' ').unwrap_or((&line, "")) {
                ("installing", "") => {
                    installing = true;
                    progress(Progress::Installing);
                }
                ("waiting", "") => progress(Progress::Waiting),
                ("put", what) => setup_steps::remember(what),
                ("log", text) => super::presentation::log(text),
                ("result", word) => outcome = Some(Outcome::from_script(word)),
                _ => {}
            }
        }
        let status = child
            .wait()
            .map_err(|error| InstallError::Failed(format!("could not wait for {name}: {error}")))?;
        let (code, status) = (status.code(), status.to_string());
        administrator_result(self, name, code, &status, may_try_again)?;
        Ok(outcome)
    }
}

#[cfg(any(target_os = "linux", feature = "test-support"))]
impl Administrator {
    /// Neither `sudo` nor `pkexec` tells a wrong password from an account that may not
    /// do it: `sudo` ends with 1 for both and `pkexec` with 127, and their words
    /// differ by version and language.
    fn failed(self, error: String, may_try_again: impl FnOnce(Self) -> bool) -> InstallError {
        if may_try_again(self) {
            InstallError::Failed(error)
        } else {
            InstallError::NeedsAdministrator(error)
        }
    }
}

/// Whether the right password could have worked for this person. An account that is
/// named in sudo's own settings, without one of the groups, isn't recognized.
#[cfg(any(target_os = "linux", feature = "test-support"))]
fn may_try_again(administrator: Administrator) -> bool {
    #[cfg(feature = "test-support")]
    if let Ok(state) = std::env::var("CK_TEST_OPERATOR_PROMPT") {
        return !state.split('+').any(|part| part == "not-admin");
    }
    #[cfg(target_os = "linux")]
    return is_administrator()
        && (administrator == Administrator::Terminal || polkit_takes_a_password());
    #[cfg(not(target_os = "linux"))]
    {
        let _ = administrator;
        true
    }
}

/// Unknown counts as yes, so that nobody is sent to somebody else by mistake.
#[cfg(target_os = "linux")]
fn is_administrator() -> bool {
    let id = |args: &[&str]| {
        let output = std::process::Command::new("/usr/bin/id")
            .args(args)
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        output.status.success().then(|| text.trim().to_owned())
    };
    // With a name, `id` looks the account up, as sudo does. Without one, it says only
    // which groups this process got at its login.
    rustix::process::getuid().is_root()
        || id(&["-urn"])
            .and_then(|name| id(&["-Gn", &name]))
            .is_none_or(|groups| has_administrators_group(&groups))
}

/// The groups that systems with `sudo` and polkit give to administrators.
#[cfg(target_os = "linux")]
const ADMINISTRATORS: [&str; 3] = ["sudo", "wheel", "admin"];

#[cfg(target_os = "linux")]
fn has_administrators_group(groups: &str) -> bool {
    groups
        .split_whitespace()
        .any(|group| ADMINISTRATORS.contains(&group))
}

/// The system's window for an administrator's password begins with one of them, and
/// with several it needn't be the person who sits here.
pub fn several_administrators() -> bool {
    #[cfg(target_os = "linux")]
    {
        // `getent` ends with 2 when one of the groups isn't there, and still prints the others.
        std::process::Command::new("/usr/bin/getent")
            .arg("group")
            .args(ADMINISTRATORS)
            .output()
            .is_ok_and(|output| have_several_members(&String::from_utf8_lossy(&output.stdout)))
    }
    #[cfg(not(target_os = "linux"))]
    false
}

/// `groups` has the lines of `/etc/group`.
#[cfg(target_os = "linux")]
fn have_several_members(groups: &str) -> bool {
    let members: std::collections::BTreeSet<_> = groups
        .lines()
        .filter_map(|line| line.rsplit_once(':'))
        .flat_map(|(_, members)| members.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    members.len() > 1
}

/// Whether polkit would take an administrator's password from this person at all.
/// Nobody is asked here. `pkcheck` ends with 1 when no password would be enough.
#[cfg(target_os = "linux")]
fn polkit_takes_a_password() -> bool {
    let started = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            let after_name = stat.rsplit_once(')')?.1;
            after_name.split_whitespace().nth(19).map(str::to_owned)
        });
    let Some(started) = started else { return true };
    let uid = rustix::process::getuid().as_raw();
    let process = format!("{},{started},{uid}", std::process::id());
    std::process::Command::new("/usr/bin/pkcheck")
        .args(["--action-id", "org.freedesktop.policykit.exec"])
        .args(["--process", &process])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_or(true, |status| status.code() != Some(1))
}

/// `pkexec` ends with 126 when the person closed its window, and with 127 when
/// the password was wrong or nobody could be asked.
#[cfg(target_os = "linux")]
fn administrator_result(
    administrator: Administrator,
    name: &str,
    code: Option<i32>,
    status: &str,
    may_try_again: impl FnOnce(Administrator) -> bool,
) -> Result<(), InstallError> {
    match code {
        Some(0) => Ok(()),
        Some(126) if administrator == Administrator::Window => Err(InstallError::Closed),
        _ => Err(administrator.failed(format!("{name} failed ({status})"), may_try_again)),
    }
}

#[cfg(feature = "test-support")]
static INSTALLED_FOR_TEST: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

/// Whether an administrator's command has put the rule into the folder that stands for
/// the computer.
#[cfg(feature = "test-support")]
fn rule_is_in_the_tests_folder() -> bool {
    #[cfg(target_os = "linux")]
    return std::env::var_os("CK_TEST_SYSTEM_ROOT").is_some_and(|root| {
        let uid = rustix::process::getuid().as_raw();
        let path = subc_presence::polkit::action_path(uid);
        let path = std::path::Path::new(&root).join(path.trim_start_matches('/'));
        std::fs::read_to_string(path).is_ok_and(|text| text == rule_without_apostrophes(uid))
    });
    #[cfg(not(target_os = "linux"))]
    false
}

/// The computer that a test describes: `rule`, `old-rule`, `password`,
/// `password-unknown`, `polkit` or several of them with `+`; anything else is
/// ready. `not-admin` beside them is an account that may not act as an administrator.
#[cfg(feature = "test-support")]
fn scripted(state: &str) -> Option<Missing> {
    let installed = *INSTALLED_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        || rule_is_in_the_tests_folder();
    let has = |word: &str| state.split('+').any(|part| part == word);
    let (rule, old) = (has("rule") && !installed, has("old-rule") && !installed);
    let mut missing = needed(
        rule,
        old,
        if has("polkit") {
            OperatorPrompt::no_polkit()
        } else if has("password") {
            OperatorPrompt::password_missing("ada")
        } else if rule {
            OperatorPrompt::rule_missing()
        } else if old {
            OperatorPrompt::rule_outdated()
        } else {
            OperatorPrompt::ready()
        },
    )?;
    missing.password_unknown = missing.rule && has("password-unknown");
    Some(missing)
}

/// What a script reads after the command, with an exit status of its own: it only
/// got the command, and nothing on the computer has changed.
#[cfg(target_os = "linux")]
const NOT_RUN: &str = "nothing has changed yet. Without a terminal, this command only prints what an administrator has to run. In a terminal, it asks for the administrator's password and does it.";

/// Why the setting has to change. `app`: Alfonso is on this computer.
pub fn app_protection_why(app: bool) -> String {
    format!(
        "Other programs on this computer may look into a running one. Until that's off, {}.",
        without_protection(app)
    )
}
/// For a terminal.
pub const APP_PROTECTION_EFFECT: &str =
    "Afterwards a debugger needs `sudo` to look into a running program.";

/// What a person reads in a terminal after the setting was changed.
pub fn app_protection_result(changed: &super::app_protection::Changed, app: bool) -> String {
    use super::app_protection::{Changed, FILE};
    match changed {
        Changed::Lasting => {
            format!("other programs can't look into a running one any more ({FILE})")
        }
        Changed::StillOff => format!(
            "Linux didn't keep the setting `kernel.yama.ptrace_scope`, so {}",
            without_protection(app)
        ),
        Changed::UntilRestart(file) => format!(
            "it works until the next restart, because {} turns the setting off again. Remove `kernel.yama.ptrace_scope` from that file",
            file.display()
        ),
    }
}

/// Whether other programs may look into a running one. `app`: Alfonso is on this
/// computer. A kernel without the setting is only worth a word there, because
/// Alfonso can't work, and nothing that setup does helps.
pub fn app_protection_state(app: bool) -> Protection {
    match super::app_protection::read() {
        Protection::Unavailable if !app => Protection::On,
        protection => protection,
    }
}

/// `ck setup operator-prompt` without a terminal: one command on stdout and nothing
/// else there, what it is for on stderr, and an error, so that nobody takes the printed
/// command for done. No password prompt or privileged mutation happens unseen. In a
/// terminal, the command shows Setup's own page instead.
///
/// On Windows, the command installs PowerShell 7 and needs no administrator's shell.
pub fn print_commands() -> io::Result<()> {
    if let Some(needed) = setup_steps::find().filter(|needed| needed.step.is_powershell()) {
        eprintln!(
            "{} This command installs PowerShell 7.",
            needed.left_over().problem()
        );
        println!("{}", setup_steps::powershell_command());
        return Err(io::Error::other("nothing has changed yet. Without a terminal, this command only prints what has to run. In a terminal, it does it."));
    }
    #[cfg(target_os = "linux")]
    {
        let missing = missing_for_the_command();
        let app = app_protection::app_is_installed();
        let work = Work {
            rule: missing.as_ref().is_some_and(|missing| missing.rule),
            app_protection: app_protection_state(app) == Protection::Off,
            app,
            step: setup_steps::find().map(|needed| needed.step),
        };
        if !work.is_empty() {
            eprintln!("An administrator of this computer can copy this command and run it here, under any account.");
            if work.rule && missing.is_some_and(|missing| missing.password_unknown) {
                eprintln!("{PASSWORD_CONDITION}");
            }
            if work.app_protection {
                eprintln!("{} {APP_PROTECTION_EFFECT}", app_protection_why(app));
            }
            if work.step.is_some() {
                eprintln!("{}", limits_why());
            }
            println!("{}", command_for_an_administrator(work));
            return Err(io::Error::other(NOT_RUN));
        }
        for line in nothing_to_install() {
            println!("{line}");
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        println!("Verify it's you needs no setup on this platform.");
        Ok(())
    }
}

/// What `ck setup operator-prompt` says when an administrator can't help, or doesn't
/// have to.
pub fn nothing_to_install() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let destination = subc_presence::polkit::action_path(subc_os::effective_uid());
        let mut lines = vec![format!("Verify it's you is already set up: {destination}")];
        // The rule alone doesn't help an account that has no password.
        lines.extend(missing().map(|missing| missing.prompt.message));
        if app_protection_state(app_protection::app_is_installed()) == Protection::Unavailable {
            lines.push(NO_APP_PROTECTION.into());
        }
        lines
    }
    #[cfg(not(target_os = "linux"))]
    vec!["Verify it's you needs no setup on this platform.".into()]
}

/// `ck setup operator-prompt --uninstall`.
pub fn uninstall(interactive: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return remove(rustix::process::getuid().as_raw(), interactive);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interactive;
        println!("Verify it's you needs no setup on this platform.");
        Ok(())
    }
}

/// What a computer without bubblewrap means, in the words of Setup's page.
pub fn limits_why() -> String {
    format!("Without bubblewrap, {WITHOUT_LIMITS}.")
}

/// Alfonso is there, and nothing on this computer can make the service
/// recognize it.
pub const NO_APP_PROTECTION: &str = "CortexKit can't recognize Alfonso on this computer, because its Linux kernel can't keep other programs from changing a running one.";

#[cfg(target_os = "linux")]
fn remove(uid: u32, interactive: bool) -> io::Result<()> {
    let shared = shared_setting(uid);
    let setting = shared.is_none() && app_protection::is_there(app_protection::FILE);
    let rule = subc_presence::polkit::rule_state(uid) != RuleState::Missing;
    if let Some(shared) = shared {
        // In a script, everything on stdout is read as commands.
        println!("{}{shared}", if interactive { "" } else { "# " });
        if !rule {
            return Ok(());
        }
    }
    if !interactive && (rule || setting) {
        println!("# Run these commands as this user. sudo asks for the administrator's password.");
        print!("{}", removal_command(uid));
        return Err(io::Error::other(NOT_RUN));
    }
    println!("Removing the Verify it's you policy needs administrator rights once. sudo may ask for your password.");
    let files = ours(uid);
    let mut command = Administrator::Terminal.command();
    command.args(["rm", "-f", "--"]).args(&files);
    Administrator::Terminal
        .run(command, Work::default(), &mut |_| {})
        .map_err(|error| io::Error::other(error.to_string()))?;
    println!("Verify it's you policy removed: {}", files[0]);
    if setting {
        println!(
            "The setting that keeps programs from looking into each other is removed, too: {}. It ends with the next restart.",
            files[1]
        );
    }
    if let Some(packages) = setup_steps::left_behind() {
        println!("Kept, because other programs may use it: {packages}.");
    }
    Ok(())
}

#[cfg(test)]
mod missing_tests {
    use super::*;

    #[test]
    fn nothing_is_missing_only_when_the_check_is_ready() {
        assert_eq!(needed(false, false, OperatorPrompt::ready()), None);
        let rule = needed(true, false, OperatorPrompt::rule_missing()).unwrap();
        assert!(rule.rule && !rule.outdated);
        let old = needed(false, true, OperatorPrompt::rule_outdated()).unwrap();
        assert!(old.rule && old.outdated);
        // Both can be missing: the rule is still worth installing.
        let both = needed(true, false, OperatorPrompt::password_missing("ada")).unwrap();
        assert!(both.rule);
        let password = needed(false, false, OperatorPrompt::password_missing("ada")).unwrap();
        assert!(!password.rule);
        // Without polkit there is nothing that a rule could change.
        for blocked in [OperatorPrompt::no_polkit(), OperatorPrompt::root_user()] {
            assert!(!needed(true, false, blocked).unwrap().rule);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::{app_protection::Changed, setup_steps::Needed};
    use super::*;

    #[test]
    fn only_a_closed_window_counts_as_not_now() {
        let result =
            |administrator, code| administrator_result(administrator, "it", code, "", |_| true);
        assert_eq!(result(Administrator::Window, Some(0)), Ok(()));
        assert_eq!(
            result(Administrator::Window, Some(126)),
            Err(InstallError::Closed)
        );
        for (administrator, code) in [
            (Administrator::Window, Some(127)),
            (Administrator::Window, None),
            // In a terminal, 126 is sudo's word for a program it can't run.
            (Administrator::Terminal, Some(126)),
            (Administrator::Terminal, Some(1)),
        ] {
            assert!(matches!(
                result(administrator, code),
                Err(InstallError::Failed(_))
            ));
        }
    }

    /// Closing the window is "Not now" for everybody, because an administrator could
    /// have sat there. What another failure means depends on the account.
    #[test]
    fn a_failure_is_final_for_an_account_that_is_no_administrator() {
        for administrator in [Administrator::Window, Administrator::Terminal] {
            let result = |code, may| administrator_result(administrator, "it", code, "", |_| may);
            for code in [Some(1), Some(127), None] {
                assert!(matches!(result(code, true), Err(InstallError::Failed(_))));
                assert!(matches!(
                    result(code, false),
                    Err(InstallError::NeedsAdministrator(_))
                ));
            }
            assert_eq!(result(Some(0), false), Ok(()));
        }
        assert_eq!(
            administrator_result(Administrator::Window, "it", Some(126), "", |_| false),
            Err(InstallError::Closed)
        );
        for (groups, administrator) in [
            ("ada adm sudo", true),
            ("ada wheel", true),
            ("admin", true),
            ("ada adm users sudoers", false),
            ("", false),
        ] {
            assert_eq!(has_administrators_group(groups), administrator, "{groups}");
        }
        for (groups, several) in [
            ("sudo:x:27:ada\nadmin:x:118:ada\n", false),
            ("sudo:x:27:ada,ben\n", true),
            ("sudo:x:27:ada\nwheel:x:10:ben\n", true),
            ("sudo:x:27:\n", false),
            ("", false),
        ] {
            assert_eq!(have_several_members(groups), several, "{groups}");
        }
    }

    /// `pkexec` from polkit 123 on shortens the command like this. Older ones
    /// name only the program, `/bin/sh`.
    #[test]
    fn the_password_window_says_who_asks_and_why() {
        /// Whom the setting is for. `None`: it is right already.
        const ALFONSO: Option<bool> = Some(true);
        const KEYS: Option<bool> = Some(false);
        let step = Needed::sample("ID=ubuntu\nVERSION_ID=24.04").step;
        for (rule, setting, step, reason) in [
            (true, None, None, "CortexKit's question: Verify it's you"),
            (true, ALFONSO, None, "Verify it's you, and Alfonso's window"),
            (true, KEYS, None, "Verify it's you, and your saved keys."),
            (
                false,
                ALFONSO,
                None,
                "what Alfonso needs to show its window",
            ),
            (false, KEYS, None, "saved keys for your Fonsos' commands."),
            (
                true,
                None,
                Some(step),
                "Verify it's you, and commands' limits",
            ),
            (
                true,
                KEYS,
                Some(step),
                "the three things that you just chose.",
            ),
            (
                false,
                ALFONSO,
                Some(step),
                "Alfonso's window and commands' limits",
            ),
            (
                false,
                KEYS,
                Some(step),
                "your saved keys and commands' limits.",
            ),
            (
                false,
                None,
                Some(step),
                "the limits for your Fonsos' commands.",
            ),
        ] {
            let work = Work {
                rule,
                app_protection: setting.is_some(),
                app: setting == ALFONSO,
                step,
            };
            let mut command = format!("/bin/sh -c {} sh", app_protection::SCRIPT);
            for argument in later_arguments(work, "/".as_ref()) {
                command.push(' ');
                command.push_str(argument.to_str().unwrap());
            }
            let shown = format!("{} ... {}", &command[..38], &command[command.len() - 37..]);
            assert_eq!(
                shown,
                format!("/bin/sh -c # CortexKit Setup turns on\n ... {reason}")
            );
        }
    }

    /// The words for the password window stand behind the packages' arguments and
    /// must not be taken for one of them.
    #[test]
    fn without_a_step_the_script_installs_nothing() {
        let root = tempfile::tempdir().unwrap();
        let value = root.path().join("proc/sys/kernel/yama/ptrace_scope");
        std::fs::create_dir_all(value.parent().unwrap()).unwrap();
        std::fs::write(&value, "0\n").unwrap();
        let work = Work {
            app_protection: true,
            ..Work::default()
        };
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", app_protection::SCRIPT, "sh", "", ""])
            .args(later_arguments(work, root.path()))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(std::fs::read_to_string(value).unwrap(), "1\n");
    }

    #[test]
    fn only_a_lasting_change_reads_as_done() {
        assert!(app_protection_result(&Changed::Lasting, true).contains(app_protection::FILE));
        let still_off = |app| app_protection_result(&Changed::StillOff, app);
        assert!(still_off(true).contains("Alfonso's window stays empty"));
        assert!(still_off(false).ends_with("so your Fonsos' commands can't use your saved keys"));
        let later = Changed::UntilRestart("/etc/sysctl.d/99-debug.conf".into());
        let text = app_protection_result(&later, true);
        assert!(
            text.contains("until the next restart") && text.contains("/etc/sysctl.d/99-debug.conf")
        );
    }

    /// Every shell that this computer has runs the one command, twice each.
    #[test]
    fn the_administrators_command_works_in_every_shell_and_twice() {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};
        let mut runs = 0;
        for shell in ["sh", "dash", "bash", "zsh", "fish"] {
            let folder = tempfile::tempdir().unwrap();
            let root = folder.path();
            let write = |path: &str, text: &str| {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, text).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            };
            write("bin/sudo", "#!/bin/sh\nexec \"$@\"\n");
            write("proc/sys/kernel/yama/ptrace_scope", "0\n");
            write("etc/apparmor.d/other", "");
            write(
                "usr/share/apparmor/extra-profiles/bwrap-userns-restrict",
                "rule\n",
            );
            // The list of packages is missing until `update` has run.
            write(
                "usr/bin/apt-get",
                &format!(
                    "#!/bin/sh\necho noise\nif [ \"$1\" = update ]; then touch '{0}/list'; exit; fi\n[ -e '{0}/list' ] || {{ echo 'E: Unable to locate package' >&2; exit 100; }}\n",
                    root.display()
                ),
            );
            write("usr/sbin/apparmor_parser", "#!/bin/sh\n");
            let action = subc_presence::polkit::action_path(1234);
            let action = root.join(action.trim_start_matches('/'));
            fs::create_dir_all(action.parent().unwrap()).unwrap();
            let work = Work {
                rule: true,
                app_protection: true,
                app: false,
                step: Some(Needed::sample("ID=ubuntu\nVERSION_ID=24.04").step),
            };
            let command = administrator_command(work, 1234, root);
            assert_eq!(command.matches('\'').count(), 2, "{command}");
            let path = format!("{}/bin:/usr/bin:/bin", root.display());
            for _ in 0..2 {
                let run = Command::new(shell)
                    .args(["-c", &command])
                    .env("PATH", &path)
                    .env("HOME", root)
                    .output();
                let Ok(output) = run else { break };
                runs += 1;
                assert!(
                    output.status.success() && output.stderr.is_empty(),
                    "{shell}: {output:?}"
                );
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    "Done. CortexKit can ask on this computer now.\n",
                    "{shell}"
                );
                let rule = fs::read_to_string(&action).unwrap();
                assert_eq!(
                    rule.replace("&apos;", "'"),
                    subc_presence::polkit::action_xml(1234)
                );
                let mode = fs::metadata(&action).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o644);
                assert_eq!(fs::read_dir(action.parent().unwrap()).unwrap().count(), 1);
                let text = |path: &str| fs::read_to_string(root.join(path)).unwrap();
                assert_eq!(text("proc/sys/kernel/yama/ptrace_scope"), "1\n");
                assert!(text("etc/sysctl.d/60-cortexkit.conf")
                    .ends_with("\nkernel.yama.ptrace_scope = 1\n"));
                assert_eq!(text("etc/apparmor.d/bwrap-userns-restrict"), "rule\n");
            }
        }
        assert!(runs >= 4, "sh and bash have to be there");
    }

    #[test]
    fn the_command_changes_only_what_is_missing() {
        let folder = tempfile::tempdir().unwrap();
        let command = |work| administrator_command(work, 1234, folder.path());
        let rule = command(Work {
            rule: true,
            ..Work::default()
        });
        assert!(rule.starts_with("sudo /bin/sh -c '\nset -e\n"));
        assert!(
            rule.contains("/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u1234.policy\"\n")
        );
        assert!(!rule.contains("sysctl.d") && !rule.contains("apt-get"));
        let setting = command(Work {
            app_protection: true,
            ..Work::default()
        });
        assert!(!setting.contains("polkit") && !setting.contains("can ask"));
        // An administrator chose a stricter value in the meantime.
        let value = folder.path().join("proc/sys/kernel/yama/ptrace_scope");
        std::fs::create_dir_all(value.parent().unwrap()).unwrap();
        std::fs::write(&value, "2\n").unwrap();
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &setting.replacen("sudo ", "", 1)])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(value).unwrap(), "2\n");
        assert_eq!(
            removal_command(1234),
            "sudo rm -f -- '/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u1234.policy' '/etc/sysctl.d/60-cortexkit.conf'\n"
        );
    }
}
