//! What an administrator has to allow once on Linux: the per-user rule for
//! "Verify it's you", and the setting without which Alfonso isn't recognized
//! ([`super::app_protection`]). One password is enough for both.

use std::io;

use subc_control::operator_prompt::OperatorPrompt;
#[cfg(any(target_os = "linux", feature = "test-support", test))]
use subc_control::operator_prompt::OperatorPromptState;

#[cfg(target_os = "linux")]
use subc_presence::polkit::RuleState;

#[cfg(target_os = "linux")]
use super::app_protection::{self, Changed, Protection};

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
    (!files.is_empty()).then(|| {
        format!(
            "Kept for an administrator to remove: {}. Run: sudo rm {}",
            files.join(" and "),
            files.join(" ")
        )
    })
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Work {
    /// Install the rule for this account, or replace the one that is there.
    pub rule: bool,
    /// Keep other programs from changing a running one, now and after a restart.
    pub app_protection: bool,
}

#[cfg(target_os = "linux")]
impl Work {
    /// The last argument of the script, which doesn't use it. The password window
    /// shows the first 38 and the last 37 characters of the command, and nothing
    /// else that this program could write. So the script starts with a comment that
    /// this text ends, and each text has 37 characters.
    fn in_the_window(self) -> &'static str {
        match (self.rule, self.app_protection) {
            (true, false) => "CortexKit's question: Verify it's you",
            (true, true) => "Verify it's you, and Alfonso's window",
            (false, _) => "what Alfonso needs to show its window",
        }
    }
}

/// Do it with one question for the password. Success says only that Linux let
/// it happen: look again with [`missing`] and `app_protection::after_change`.
pub fn install(administrator: Administrator, work: Work) -> Result<(), InstallError> {
    #[cfg(feature = "test-support")]
    if let Ok(result) = std::env::var("CK_TEST_OPERATOR_PROMPT_INSTALL") {
        return match result.as_str() {
            "ok" | "setting-has-no-effect" => {
                // The next look must see the new rule.
                *INSTALLED_FOR_TEST
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) |= work.rule;
                #[cfg(target_os = "linux")]
                if work.app_protection && result == "ok" {
                    // The real script, in the folder that the test gave.
                    let root = std::env::var_os("CK_TEST_SYSTEM_ROOT")
                        .expect("the setting is off only in a test's own folder");
                    let status = std::process::Command::new("/bin/sh")
                        .args(["-c", app_protection::SCRIPT, "sh", "", ""])
                        .args(app_protection::script(root.as_ref()))
                        .status()
                        .expect("sh runs");
                    assert!(status.success());
                }
                Ok(())
            }
            "closed" => Err(InstallError::Closed),
            other => Err(InstallError::Failed(other.into())),
        };
    }
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::getuid().as_raw();
        if !work.rule && !work.app_protection {
            return Ok(());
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
            .arg(subc_presence::polkit::action_path(uid));
        if work.app_protection {
            command.args(app_protection::script("/".as_ref()));
        } else {
            command.args(["", "", ""]);
        }
        command.arg(work.in_the_window());
        administrator.run(command)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (administrator, work);
        Ok(())
    }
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

    fn run(self, mut command: std::process::Command) -> Result<(), InstallError> {
        let name = match self {
            Self::Terminal => "sudo",
            Self::Window => "pkexec",
        };
        let status = if self == Self::Window {
            // The setup stream owns stdin and stdout.
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .status()
        } else {
            command.status()
        }
        .map_err(|error| InstallError::Failed(format!("could not start {name}: {error}")))?;
        administrator_result(self, name, status.code(), &status.to_string())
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

/// What Alfonso needs, and what changes besides. Every way to set it up says it.
pub const APP_PROTECTION_WHY: &str = "Other programs on this computer may change a running one. Alfonso only works when that's off. Without it, its window stays empty.";
/// For a terminal.
pub const APP_PROTECTION_EFFECT: &str =
    "Afterwards a debugger needs `sudo` to look into a running program.";

/// What a person reads in a terminal after the setting was changed.
pub fn app_protection_result(changed: &super::app_protection::Changed) -> String {
    use super::app_protection::{Changed, FILE};
    match changed {
        Changed::Lasting => format!("other programs can't change it any more ({FILE})"),
        Changed::StillOff => "Linux didn't keep the setting `kernel.yama.ptrace_scope`, so Alfonso won't work on this computer".into(),
        Changed::UntilRestart(file) => format!(
            "it works until the next restart, because {} turns the setting off again. Remove `kernel.yama.ptrace_scope` from that file",
            file.display()
        ),
    }
}

/// `ck setup operator-prompt`. Interactive sudo inherits the terminal. Scripts
/// get the complete policy and command instead, and an error, so that nobody takes
/// the printed commands for done; no password prompt or privileged mutation happens
/// unseen.
pub fn run(uninstall: bool, interactive: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::getuid().as_raw();
        if uninstall {
            return remove(uid, interactive);
        }
        let destination = subc_presence::polkit::action_path(uid);
        let before = subc_presence::polkit::rule_state(uid);
        let protection = if app_protection::app_is_installed() {
            app_protection::read()
        } else {
            Protection::On
        };
        let mut work = Work {
            rule: before != RuleState::Current,
            app_protection: protection == Protection::Off,
        };
        if !interactive && (work.rule || work.app_protection) {
            println!(
                "# Run these commands as this user. sudo asks for the administrator's password."
            );
            if work.rule {
                if subc_presence::password_is_unknown() {
                    println!("# {PASSWORD_CONDITION}");
                }
                print!("{}", administrator_script(uid, false));
            }
            if work.app_protection {
                println!("# {APP_PROTECTION_WHY}\n# {APP_PROTECTION_EFFECT}");
                println!("{}", app_protection::administrator_command());
            }
            return Err(io::Error::other(NOT_RUN));
        }
        if work.app_protection {
            println!("{APP_PROTECTION_WHY}\n{APP_PROTECTION_EFFECT}");
            work.app_protection = wants_it(&mut io::stdin().lock(), &mut io::stdout().lock())?;
            if !work.app_protection {
                println!("Alfonso won't work on this computer until you change that.");
            }
        }
        if work.rule {
            println!("Installing the Verify it's you policy needs administrator rights once. sudo may ask for your password.");
            if subc_presence::password_is_unknown() {
                println!("{PASSWORD_CONDITION}");
            }
        } else {
            println!("Verify it's you is already set up: {destination}");
            if work.app_protection {
                println!("Changing the setting needs administrator rights once. sudo may ask for your password.");
            }
        }
        install(Administrator::Terminal, work)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if work.rule {
            println!(
                "Verify it's you policy {}: {destination}",
                if before == RuleState::Outdated {
                    "replaced"
                } else {
                    "installed"
                }
            );
        }
        // The rule alone doesn't help an account that has no password.
        if let Some(missing) = missing() {
            println!("{}", missing.prompt.message);
        }
        if protection == Protection::Unavailable {
            println!("{NO_APP_PROTECTION}");
        }
        if work.app_protection {
            let changed = app_protection::after_change();
            let result = format!("Alfonso: {}.", app_protection_result(&changed));
            if changed != Changed::Lasting {
                return Err(io::Error::other(result));
            }
            println!("{result}");
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (uninstall, interactive);
        println!("Verify it's you needs no setup on this platform.");
        Ok(())
    }
}

/// Alfonso is there, and nothing on this computer can make the service
/// recognize it.
pub const NO_APP_PROTECTION: &str = "CortexKit can't recognize Alfonso on this computer, because its Linux kernel can't keep other programs from changing a running one.";

/// Enter means yes: the person typed the command that does it.
#[cfg(target_os = "linux")]
fn wants_it(input: &mut impl io::BufRead, output: &mut impl io::Write) -> io::Result<bool> {
    write!(output, "Do it now? [Y/n] ")?;
    output.flush()?;
    let mut answer = String::new();
    if input.read_line(&mut answer)? == 0 {
        return Ok(false);
    }
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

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
        .run(command)
        .map_err(|error| io::Error::other(error.to_string()))?;
    println!("Verify it's you policy removed: {}", files[0]);
    if setting {
        println!(
            "The setting for Alfonso is removed, too: {}. It ends with the next restart.",
            files[1]
        );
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
        for (rule, app_protection, reason) in [
            (true, false, "CortexKit's question: Verify it's you"),
            (true, true, "Verify it's you, and Alfonso's window"),
            (false, true, "what Alfonso needs to show its window"),
        ] {
            let work = Work {
                rule,
                app_protection,
            };
            let command = [
                "/bin/sh",
                "-c",
                app_protection::SCRIPT,
                "sh",
                work.in_the_window(),
            ]
            .join(" ");
            let shown = format!("{} ... {}", &command[..38], &command[command.len() - 37..]);
            assert_eq!(
                shown,
                format!("/bin/sh -c # CortexKit Setup turns on\n ... {reason}")
            );
        }
    }

    #[test]
    fn enter_means_yes_and_everything_unclear_means_no() {
        for (typed, expected) in [
            ("\n", true),
            ("y\n", true),
            ("Yes\n", true),
            ("n\n", false),
            ("maybe\n", false),
            ("", false),
        ] {
            let answer = wants_it(&mut typed.as_bytes(), &mut Vec::new()).unwrap();
            assert_eq!(answer, expected, "{typed:?}");
        }
    }

    #[test]
    fn only_a_lasting_change_reads_as_done() {
        assert!(app_protection_result(&Changed::Lasting).contains(app_protection::FILE));
        assert!(app_protection_result(&Changed::StillOff).contains("won't work"));
        let later = Changed::UntilRestart("/etc/sysctl.d/99-debug.conf".into());
        let text = app_protection_result(&later);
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
