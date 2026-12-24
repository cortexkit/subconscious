//! Installation of the one per-user Linux authentication policy.

use std::io;

use subc_control::operator_prompt::OperatorPrompt;
#[cfg(any(target_os = "linux", feature = "test-support", test))]
use subc_control::operator_prompt::OperatorPromptState;

#[cfg(target_os = "linux")]
use subc_presence::polkit::RuleState;

#[cfg(target_os = "linux")]
fn administrator_script(uid: u32, uninstall: bool) -> String {
    let destination = subc_presence::polkit::action_path(uid);
    if uninstall {
        return format!("sudo rm -f -- '{destination}'\n");
    }
    format!(
        "policy=$(mktemp) || exit 1\ncat >\"$policy\" <<'CORTEXKIT_POLICY'\n{}CORTEXKIT_POLICY\nsudo install -m 0644 -o root -g root \"$policy\" '{destination}'\nstatus=$?\nrm -f -- \"$policy\"\n(exit \"$status\")\n",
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

/// For a terminal. Without a password nobody can answer the check, and `sudo`
/// couldn't tell this account so either.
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

/// Install the rule for this account, or replace the one that is there.
pub fn install(administrator: Administrator) -> Result<(), InstallError> {
    #[cfg(feature = "test-support")]
    if let Ok(result) = std::env::var("CK_TEST_OPERATOR_PROMPT_INSTALL") {
        return match result.as_str() {
            "ok" => {
                // The next look must see the new rule.
                *INSTALLED_FOR_TEST
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                Ok(())
            }
            "closed" => Err(InstallError::Closed),
            other => Err(InstallError::Failed(other.into())),
        };
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        let failed = |error: io::Error| InstallError::Failed(error.to_string());
        let uid = rustix::process::getuid().as_raw();
        // Keep the private temporary file until the copy has finished.
        let mut source = tempfile::NamedTempFile::new().map_err(failed)?;
        source
            .write_all(subc_presence::polkit::action_xml(uid).as_bytes())
            .and_then(|()| source.flush())
            .map_err(failed)?;
        let mut command = administrator.command();
        command
            .args(["install", "-m", "0644", "-o", "root", "-g", "root"])
            .arg(source.path())
            .arg(subc_presence::polkit::action_path(uid));
        administrator.run(command)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = administrator;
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

/// `ck setup operator-prompt`. Interactive sudo inherits the terminal. Scripts
/// get the complete policy and command instead, and an error, so that nobody takes
/// the printed commands for done; no password prompt or privileged mutation happens
/// unseen.
pub fn run(uninstall: bool, interactive: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let uid = rustix::process::getuid().as_raw();
        let destination = subc_presence::polkit::action_path(uid);
        let before = subc_presence::polkit::rule_state(uid);
        let wanted = if uninstall {
            RuleState::Missing
        } else {
            RuleState::Current
        };
        if !interactive && before != wanted {
            println!(
                "# Run these commands as this user. sudo asks for the administrator's password."
            );
            if !uninstall && subc_presence::password_is_unknown() {
                println!("# {PASSWORD_CONDITION}");
            }
            print!("{}", administrator_script(uid, uninstall));
            return Err(io::Error::other(NOT_RUN));
        }
        if uninstall {
            println!("Removing the Verify it's you policy needs administrator rights once. sudo may ask for your password.");
            let mut command = Administrator::Terminal.command();
            command.args(["rm", "-f", "--", &destination]);
            Administrator::Terminal
                .run(command)
                .map_err(|error| io::Error::other(error.to_string()))?;
            println!("Verify it's you policy removed: {destination}");
            return Ok(());
        }
        if before == RuleState::Current {
            println!("Verify it's you is already set up: {destination}");
        } else {
            println!("Installing the Verify it's you policy needs administrator rights once. sudo may ask for your password.");
            if subc_presence::password_is_unknown() {
                println!("{PASSWORD_CONDITION}");
            }
            install(Administrator::Terminal)
                .map_err(|error| io::Error::other(error.to_string()))?;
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
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (uninstall, interactive);
        println!("Verify it's you needs no setup on this platform.");
        Ok(())
    }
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

    #[test]
    fn administrator_commands_touch_only_the_current_users_action() {
        let install = administrator_script(1234, false);
        assert!(install.contains("sudo install -m 0644 -o root -g root \"$policy\" '/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u1234.policy'"));
        assert!(install.contains(&subc_presence::polkit::action_xml(1234)));
        assert!(install.contains("policy=$(mktemp) || exit 1"));
        assert_eq!(
            administrator_script(1234, true),
            "sudo rm -f -- '/usr/share/polkit-1/actions/io.cortexkit.subc.elevate.u1234.policy'\n"
        );
    }
}
