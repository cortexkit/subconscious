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
#[cfg(target_os = "linux")]
use super::setup_steps::{self, Needed};
use super::{
    app_protection::Protection,
    left_over::{without_protection, WITHOUT_LIMITS},
    setup_steps::{Outcome, Step},
};

/// CortexKit's two files outside the person's own folders.
#[cfg(target_os = "linux")]
fn ours(uid: u32) -> [String; 2] {
    [
        subc_presence::polkit::action_path(uid),
        app_protection::FILE.to_owned(),
    ]
}

/// What stays behind when CortexKit is removed, and how an administrator removes
/// it. `None` when there is nothing.
#[cfg(target_os = "linux")]
pub(super) fn left_behind() -> Option<String> {
    let files: Vec<_> = ours(subc_os::effective_uid())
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
    let packages = setup_steps::left_behind();
    match (ours, packages) {
        // The command stands at the end, so that it can be copied.
        (Some(ours), Some(packages)) => Some(format!(
            "Kept, because other programs may use it: {packages}. {ours}"
        )),
        (ours, packages) => ours.or_else(|| {
            packages.map(|packages| format!("Kept, because other programs may use it: {packages}"))
        }),
    }
}

#[cfg(target_os = "linux")]
fn administrator_script(uid: u32, uninstall: bool) -> String {
    let destination = subc_presence::polkit::action_path(uid);
    if uninstall {
        return format!(
            "sudo rm -f -- {}\n",
            ours(uid).map(|file| format!("'{file}'")).join(" ")
        );
    }
    format!(
        "sudo /bin/sh -c 'umask 022; cat >\"$1.new\" && mv -f \"$1.new\" \"$1\"' sh '{destination}' <<'CORTEXKIT_POLICY'\n{}CORTEXKIT_POLICY\n",
        subc_presence::polkit::action_xml(uid)
    )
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
        missing.password_unknown = missing.rule && subc_presence::password_is_unknown();
        Some(missing)
    }
    #[cfg(not(target_os = "linux"))]
    None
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
    Failed(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => f.write_str("the password window was closed"),
            Self::Failed(error) => f.write_str(error),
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
            other => Err(InstallError::Failed(other.into())),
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
        let mut child = command
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| InstallError::Failed(format!("could not start {name}: {error}")))?;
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
        administrator_result(self, name, status.code(), &status.to_string())?;
        Ok(outcome)
    }
}

/// `pkexec` ends with 126 when the person closed its window, and with 127 when
/// the password was wrong or nobody could be asked.
#[cfg(target_os = "linux")]
fn administrator_result(
    administrator: Administrator,
    name: &str,
    code: Option<i32>,
    status: &str,
) -> Result<(), InstallError> {
    match code {
        Some(0) => Ok(()),
        Some(126) if administrator == Administrator::Window => Err(InstallError::Closed),
        _ => Err(InstallError::Failed(format!("{name} failed ({status})"))),
    }
}

#[cfg(feature = "test-support")]
static INSTALLED_FOR_TEST: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

/// The computer that a test describes: `rule`, `old-rule`, `password`,
/// `password-unknown`, `polkit` or several of them with `+`; anything else is
/// ready.
#[cfg(feature = "test-support")]
fn scripted(state: &str) -> Option<Missing> {
    let installed = *INSTALLED_FOR_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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

/// What a script reads after the commands, with an exit status of its own: it only
/// got the commands, and nothing on the computer has changed.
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

/// `ck setup operator-prompt` without a terminal: the complete policy and commands,
/// and an error, so that nobody takes the printed commands for done. No password
/// prompt or privileged mutation happens unseen. In a terminal, the command shows
/// Setup's own page instead.
pub fn print_commands() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let missing = missing_for_the_command();
        let rule = missing.as_ref().is_some_and(|missing| missing.rule);
        let app = app_protection::app_is_installed();
        let protection = app_protection_state(app);
        let needed = setup_steps::find();
        if rule || protection == Protection::Off || needed.is_some() {
            println!(
                "# Run these commands as this user. sudo asks for the administrator's password."
            );
            if rule {
                if missing.is_some_and(|missing| missing.password_unknown) {
                    println!("# {PASSWORD_CONDITION}");
                }
                print!(
                    "{}",
                    administrator_script(rustix::process::getuid().as_raw(), false)
                );
            }
            if protection == Protection::Off {
                println!("# {}\n# {APP_PROTECTION_EFFECT}", app_protection_why(app));
                println!("{}", app_protection::administrator_command());
            }
            if let Some(Needed { step, .. }) = needed {
                println!("# {}", limits_why());
                for command in step.administrator_commands() {
                    println!("{command}");
                }
            }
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
    let setting = app_protection::is_there(app_protection::FILE);
    let rule = subc_presence::polkit::rule_state(uid) != RuleState::Missing;
    if !interactive && (rule || setting) {
        println!("# Run these commands as this user. sudo asks for the administrator's password.");
        print!("{}", administrator_script(uid, true));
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
    use super::super::app_protection::Changed;
    use super::*;

    #[test]
    fn only_a_closed_window_counts_as_not_now() {
        let result = |administrator, code| administrator_result(administrator, "it", code, "");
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

    #[test]
    fn administrator_commands_touch_only_the_current_users_action() {
        let install = administrator_script(1234, false);
        assert!(install.contains(
            "' sh '/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u1234.policy' <<"
        ));
        assert!(install.contains(&subc_presence::polkit::action_xml(1234)));
        assert_eq!(
            administrator_script(1234, true),
            "sudo rm -f -- '/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u1234.policy' '/etc/sysctl.d/60-cortexkit.conf'\n"
        );
    }
}
