//! The Task Scheduler task that starts CortexKit for this account: its name and its state.
//!
//! Task names belong to the whole computer. The first account to set CortexKit up gets
//! the usual name; every other account gets one that ends with its own SID (Windows security identifier).

// Other systems compile the choice only to check it; their tests run it.
#![cfg_attr(not(any(windows, test)), allow(dead_code))]

use super::{CommandResult, CommandRunner};

pub(super) const USUAL_NAME: &str = "\\CortexKit\\subc-daemon";

// What `schtasks /HRESULT` exits with. Its messages are translated on a localized Windows.
const FILE_NOT_FOUND: u32 = 0x8007_0002;
const PATH_NOT_FOUND: u32 = 0x8007_0003;
const ACCESS_DENIED: u32 = 0x8007_0005;

fn failed_with(result: &CommandResult, codes: &[u32]) -> bool {
    result
        .exit_code
        .is_some_and(|code| codes.contains(&code.cast_unsigned()))
}

/// Whether a failed `schtasks /HRESULT` says that the task isn't there. It says "path not
/// found" when only another account still has a task in the folder.
pub(super) fn is_missing(result: &CommandResult) -> bool {
    failed_with(result, &[FILE_NOT_FOUND, PATH_NOT_FOUND])
}

pub(super) fn is_access_denied(result: &CommandResult) -> bool {
    failed_with(result, &[ACCESS_DENIED])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Missing,
    NotRunning,
    Running,
}

/// Whether the task runs. `schtasks` prints that in the language of Windows, so this asks
/// PowerShell, which names the states the same everywhere. Each call starts it, and that
/// takes half a second or more.
///
/// Where a company's policy keeps PowerShell from answering, this is an error and never a
/// guess. Setup couldn't download anything there either.
pub(crate) fn state(runner: &mut (impl CommandRunner + ?Sized)) -> Result<State, String> {
    let (folder, name) = path_and_name();
    state_at(folder, name, runner)
}

pub(super) fn state_at(
    folder: &str,
    name: &str,
    runner: &mut (impl CommandRunner + ?Sized),
) -> Result<State, String> {
    let could_not = |why: &str| {
        format!("Windows PowerShell couldn't read the state of the CortexKit task: {why}")
    };
    // A missing command is an "object not found", too, so the error is known by its id.
    let script = format!(
        "$ErrorActionPreference='Stop'; try {{ [string](Get-ScheduledTask -TaskPath '{folder}' -TaskName '{name}').State }} catch {{ if ($_.FullyQualifiedErrorId -like 'CmdletizationQuery_NotFound*') {{ 'Missing' }} else {{ throw }} }}"
    );
    let args = [
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script,
    ];
    let result = runner
        .run("powershell.exe", &args)
        .map_err(|error| could_not(&error))?;
    if !result.success {
        return Err(could_not(&result.explanation()));
    }
    match result.stdout.trim() {
        "Running" => Ok(State::Running),
        "Ready" | "Disabled" | "Queued" => Ok(State::NotRunning),
        "Missing" => Ok(State::Missing),
        _ => Err(could_not(&format!(
            "it answered {:?}",
            result.explanation()
        ))),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Owner {
    ThisAccount,
    /// Windows refuses to show another account's task, or even its folder, to a normal
    /// user. An administrator can read it, so its principal is compared as well.
    AnotherAccount,
    Nobody,
    Unknown,
}

/// Decided once: one run of `ck` must not change its mind between looking at a task and
/// acting on it.
#[cfg(all(windows, not(test)))]
pub(super) fn name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let user = super::current_windows_user().unwrap_or_default();
        let sid = subc_os::named_pipe::current_user_sid_string()
            .unwrap_or_else(|_| "unknown-account".into());
        choose_name(&mut super::SystemCommandRunner, &sid, &user)
    })
}

/// Unit tests of any platform's commands must not ask a real Task Scheduler.
#[cfg(any(not(windows), test))]
pub(super) fn name() -> &'static str {
    USUAL_NAME
}

/// The folder and the name in it, as PowerShell's task commands take them.
pub(super) fn path_and_name() -> (&'static str, &'static str) {
    let name = name();
    name.split_at(name.rfind('\\').map_or(0, |at| at + 1))
}

/// An account that has the usual task keeps it. Another account's task is never ours to
/// use, whatever Windows would let us do to it.
fn choose_name(runner: &mut impl CommandRunner, sid: &str, user: &str) -> String {
    let own = format!("{USUAL_NAME}-{sid}");
    match owner(runner, USUAL_NAME, sid, user) {
        Owner::ThisAccount => USUAL_NAME.into(),
        Owner::AnotherAccount => own,
        // The usual task may have belonged to an account that has removed CortexKit since.
        // This account's task keeps the name it was registered with.
        Owner::Nobody | Owner::Unknown => {
            if owner(runner, &own, sid, user) == Owner::ThisAccount {
                own
            } else {
                USUAL_NAME.into()
            }
        }
    }
}

pub(super) fn owner(runner: &mut impl CommandRunner, name: &str, sid: &str, user: &str) -> Owner {
    // SystemCommandRunner decodes the XML by the last argument.
    let args = ["/Query", "/HRESULT", "/TN", name, "/XML"].map(str::to_owned);
    let Ok(result) = runner.run("schtasks.exe", &args) else {
        return Owner::Unknown;
    };
    if !result.success {
        return refusal(&result);
    }
    match principal(&result.stdout) {
        Some(id) if id.eq_ignore_ascii_case(sid) || id.eq_ignore_ascii_case(user) => {
            Owner::ThisAccount
        }
        Some(_) => Owner::AnotherAccount,
        None => Owner::Unknown,
    }
}

fn refusal(result: &CommandResult) -> Owner {
    // Measured on Windows 11 with two normal accounts. An account that has no task in
    // `\CortexKit` gets "path not found" for every name in it, as long as the folder
    // exists; with a task of its own there it gets "access denied" for another account's.
    // "File not found" means that neither the task nor a folder of another account is
    // there. An empty folder that an account left behind when it removed CortexKit still
    // answers "path not found". Then this account takes its SID name, which is harmless.
    match result.exit_code.map(i32::cast_unsigned) {
        Some(FILE_NOT_FOUND) => Owner::Nobody,
        Some(PATH_NOT_FOUND | ACCESS_DENIED) => Owner::AnotherAccount,
        _ => Owner::Unknown,
    }
}

/// The account the task runs as: a SID or `DOMAIN\user`.
fn principal(xml: &str) -> Option<String> {
    let document = roxmltree::Document::parse(xml).ok()?;
    let principal = document
        .descendants()
        .find(|node| node.tag_name().name() == "Principal")?;
    let user = principal
        .children()
        .find(|node| node.tag_name().name() == "UserId")?;
    Some(user.text()?.trim().to_owned())
}

/// For the stand-ins of Windows in tests: whether this command asks for the state.
#[cfg(test)]
pub(crate) fn asks_for_state(program: &str, args: &[impl AsRef<str>]) -> bool {
    program == "powershell.exe"
        && args.last().is_some_and(|script| {
            let script = script.as_ref();
            script.contains("Get-ScheduledTask ") && script.contains(").State }")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "S-1-5-21-11-22-33-1002";
    const USER: &str = "FAMILY-PC\\ben";
    const OWN: &str = "\\CortexKit\\subc-daemon-S-1-5-21-11-22-33-1002";

    #[derive(Clone, Copy)]
    enum Answer {
        Task(&'static str),
        Refused(u32, &'static str),
        NoScheduler,
    }
    use Answer::{NoScheduler, Refused, Task};

    const ABSENT: Answer = Refused(
        FILE_NOT_FOUND,
        "ERROR: The system cannot find the file specified.\r\n",
    );

    const FOLDER_OF_ANOTHER: Answer = Refused(
        PATH_NOT_FOUND,
        "ERROR: The system cannot find the path specified.\r\n",
    );

    struct Schtasks {
        usual: Answer,
        own: Answer,
    }

    impl CommandRunner for Schtasks {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(program, "schtasks.exe");
            let [query, hresult, tn, name, xml] = args else {
                panic!("unexpected arguments {args:?}")
            };
            assert_eq!(
                [query.as_str(), hresult, tn, xml],
                ["/Query", "/HRESULT", "/TN", "/XML"],
                "choosing a name only ever reads"
            );
            let answer = match name.as_str() {
                USUAL_NAME => self.usual,
                OWN => self.own,
                other => panic!("unexpected task {other}"),
            };
            match answer {
                Task(user) => Ok(CommandResult {
                    success: true,
                    exit_code: Some(0),
                    stdout: format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><Triggers><LogonTrigger><UserId>FAMILY-PC\\anna</UserId></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{user}</UserId></Principal></Principals></Task>"
                    ),
                    stderr: String::new(),
                }),
                Refused(code, text) => Ok(CommandResult {
                    success: false,
                    exit_code: Some(code.cast_signed()),
                    stdout: String::new(),
                    stderr: text.into(),
                }),
                NoScheduler => Err("could not run schtasks.exe".into()),
            }
        }
    }

    #[test]
    fn an_account_keeps_the_usual_task_only_when_it_is_its_own() {
        for (usual, own, expected) in [
            // One account: before and after it has a task, however Windows writes the account.
            (ABSENT, ABSENT, USUAL_NAME),
            (Task(SID), ABSENT, USUAL_NAME),
            (Task("family-pc\\Ben"), ABSENT, USUAL_NAME),
            // Another account has it, and this one has no task in the folder yet.
            (FOLDER_OF_ANOTHER, FOLDER_OF_ANOTHER, OWN),
            // Both have a task: an administrator can read the other one, a normal user can't.
            (
                Refused(ACCESS_DENIED, "ERROR: Access is denied."),
                Task(SID),
                OWN,
            ),
            (Task("S-1-5-21-11-22-33-1001"), ABSENT, OWN),
            (Task("FAMILY-PC\\anna"), Task(SID), OWN),
            (
                Refused(ACCESS_DENIED, "FEHLER: Zugriff verweigert"),
                ABSENT,
                OWN,
            ),
            // The words never count: without a code there is no answer.
            (Refused(1, "ERROR: Access is denied."), ABSENT, USUAL_NAME),
            // The other account has removed CortexKit; this one keeps its name.
            (ABSENT, Task(SID), OWN),
            // No answer: use the usual name, and let the next command report the reason.
            (NoScheduler, NoScheduler, USUAL_NAME),
            (
                Refused(1, "ERROR: The RPC server is unavailable."),
                Task(SID),
                OWN,
            ),
        ] {
            assert_eq!(
                choose_name(&mut Schtasks { usual, own }, SID, USER),
                expected
            );
        }
    }

    #[test]
    fn the_name_splits_into_the_folder_and_the_task_in_it() {
        assert_eq!(path_and_name(), ("\\CortexKit\\", "subc-daemon"));
    }

    #[test]
    fn the_state_comes_from_its_name_and_never_from_translated_text() {
        struct PowerShell(bool, &'static str);
        impl CommandRunner for PowerShell {
            fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
                assert_eq!(program, "powershell.exe");
                let script = args.last().unwrap();
                assert!(
                    script.contains(
                        "Get-ScheduledTask -TaskPath '\\CortexKit\\' -TaskName 'subc-daemon'"
                    ),
                    "{script}"
                );
                let text = self.1.to_owned();
                let (stdout, stderr) = if self.0 {
                    (text, String::new())
                } else {
                    (String::new(), text)
                };
                Ok(CommandResult {
                    success: self.0,
                    exit_code: Some(i32::from(!self.0)),
                    stdout,
                    stderr,
                })
            }
        }
        for (answer, expected) in [
            ("Running\r\n", State::Running),
            ("Ready\r\n", State::NotRunning),
            ("Disabled\r\n", State::NotRunning),
            ("Queued\r\n", State::NotRunning),
            ("Missing\r\n", State::Missing),
        ] {
            assert_eq!(state(&mut PowerShell(true, answer)), Ok(expected));
        }
        for (success, answer) in [
            // What `schtasks` prints on a German and a French Windows.
            (true, "Status:        Wird ausgef\u{fc}hrt\r\n"),
            (true, "Statut:        En cours d'ex\u{e9}cution\r\n"),
            (true, "Unknown\r\n"),
            (true, ""),
            // Not a missing task: a policy took the command away.
            (
                false,
                "Get-ScheduledTask : Die Benennung wurde nicht erkannt.",
            ),
        ] {
            let error = state(&mut PowerShell(success, answer)).unwrap_err();
            assert!(error.contains("PowerShell couldn't read"), "{error}");
        }
    }
}
