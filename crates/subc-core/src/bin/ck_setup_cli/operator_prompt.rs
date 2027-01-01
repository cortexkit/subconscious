//! Setup's last part on Linux, for which an administrator types a password
//! once: let CortexKit ask whether it's you, keep programs from looking into each
//! other, and install what keeps commands within their limits. A computer that joins
//! others in the terminal does it before the pairing.
//!
//! On Windows, the only thing that can be missing is PowerShell 7, and Setup asks for
//! no password.

use std::{
    io::{self, Write as _},
    time::Duration,
};

use ck_ui::{screens::upgrade::wrap_verbatim, setup::Question};
use subc_control::{
    operator_prompt::{NO_POLKIT, SETUP_COMMAND},
    ClientControlRequest,
};
use subc_core::setup::{
    self,
    app_protection::{self, Changed, Protection},
    left_over::{sentence, without_protection, LeftOver, LIMITS, VERIFY, WITHOUT_LIMITS},
    operator_prompt::{
        app_protection_result, app_protection_state, command_for_an_administrator, install,
        limits_why, missing, missing_for_the_command, nothing_to_install, print_commands,
        several_administrators, uninstall, Administrator, InstallError, Missing, Progress, Work,
        APP_PROTECTION_EFFECT, NO_APP_PROTECTION, PASSWORD_CONDITION,
    },
    presentation::{self, command_block, SetupEvent, SetupSession, SetupStream, StreamQuestion},
    setup_steps::{self, Needed, Outcome, Proof, WingetEnd},
    Component, CutOff, SetupOperation, SetupPlan, SetupRequest, Unfinished,
};

use super::super::{
    connection_choice::discover_connection_file_quiet, vault_lock::vault_program, CkClient,
};

const NOW: &str = "Do it now";
const NOT_NOW: &str = "Not now";
const INSTALLING: &str = "Installing bubblewrap. This can take a few minutes.";
const INSTALLING_POWERSHELL: &str = "Installing PowerShell 7. This can take a few minutes.";
const POWERSHELL_WORKS: &str =
    "CortexKit can keep your Fonsos' commands within their limits on this computer.";
const WAITING: &str = "Another program is installing something. Setup waits until it's done.";

/// For a run that does only this part and finds nothing to do.
const NOTHING_MISSING: &str = "Everything is set up here already.";
/// For an account that can't do it. The command stands below the sentence, and in the
/// app it is a member of its own.
const NEEDS_ADMINISTRATOR: &str =
    "Only an administrator of this computer can allow this. Ask one to run this command:";
const CHOOSE_YOURSELF: &str = " This computer has several administrators: if the window names somebody else, choose your own name there.";
const NEEDS_ADMINISTRATOR_IN_THE_APP: &str =
    "Only an administrator of this computer can allow this. Ask one to do it.";
const NOT_SET_UP: &str = "CortexKit isn't set up yet. Finish setup, then try again.";
/// How long a run waits until the service has looked again.
const SERVICE_LOOKS_AGAIN: Duration = Duration::from_secs(4);

/// What setup found before it changed anything.
#[derive(Clone, Debug)]
pub(super) struct Planned {
    prompt: Option<Missing>,
    /// [`Protection::Unavailable`] only with `app`.
    protection: Protection,
    /// Alfonso is on this computer, or this run installs it. It needs the setting,
    /// too, and not only commands that use saved keys.
    app: bool,
    own_apps_only: bool,
    /// The module that knows whether packages are missing is there at the end.
    ask_module: bool,
    /// What that module said.
    needed: Option<Needed>,
}

impl Planned {
    fn work(&self) -> Work {
        Work {
            rule: self.rule().is_some(),
            app_protection: self.protection == Protection::Off,
            app: self.app,
            step: self.needed.as_ref().map(|needed| needed.step),
        }
    }

    /// The rule that the administrator is asked for.
    fn rule(&self) -> Option<&Missing> {
        self.prompt.as_ref().filter(|missing| missing.rule)
    }

    /// PowerShell 7 is missing on this Windows. Then nothing else is.
    fn powershell(&self) -> Option<&Needed> {
        self.needed
            .as_ref()
            .filter(|needed| needed.step.is_powershell())
    }

    /// Also when an administrator can't change what is missing.
    fn misses_something(&self) -> bool {
        self.prompt.is_some() || self.protection != Protection::On || self.needed.is_some()
    }

    fn protection_name(&self) -> &'static str {
        LeftOver::Protection { app: self.app }.name()
    }
}

/// What this run has to do at its end. `None` for runs that change one part,
/// remove CortexKit or only show a plan, and when nothing is missing. A run that
/// installs only Alfonso has it when Alfonso couldn't work without it.
pub(super) fn plan(
    request: &SetupRequest,
    setup: &SetupPlan,
    session: &SetupSession,
) -> Option<Planned> {
    let only_the_app = request.check_installed_program_files
        && request.optional_components == [Component::AlfonsoDesktop];
    if request.choose
        || request.uninstall
        || request.dry_run
        || (request.check_installed_program_files && !only_the_app)
        || request.convert.is_some()
    {
        return None;
    }
    let installs = |component| {
        setup
            .operations
            .contains(&SetupOperation::InstallComponent { component })
    };
    let app = app_protection::app_is_installed() || installs(Component::AlfonsoDesktop);
    let protection = app_protection_state(app);
    let everything = !only_the_app || protection == Protection::Off;
    let prompt = everything.then(missing).flatten();
    let mut ask_module = everything
        && if installs(Component::Aft) {
            setup_steps::may_be_needed()
        } else {
            setup_steps::module_is_installed()
        };
    if let Some(stream) = session.stream() {
        let missing = prompt.is_some() || protection != Protection::On;
        if !missing && ask_module && !installs(Component::Aft) {
            // An app shows only the parts that the plan names, so it has to be
            // known now.
            ask_module = setup_steps::find().is_some();
        }
        if missing || ask_module {
            stream.plan_operator_prompt();
        }
    }
    (prompt.is_some() || protection != Protection::On || ask_module).then_some(Planned {
        prompt,
        protection,
        app,
        own_apps_only: super::installation_use::small(request),
        ask_module,
        needed: None,
    })
}

/// [`PASSWORD_CONDITION`] for the app, whose texts name no command.
const PASSWORD_CONDITION_IN_THE_APP: &str = "If your account on this computer has no password, set one first in the system's settings, under Users.";
/// [`APP_PROTECTION_EFFECT`] for the app.
const APP_PROTECTION_EFFECT_IN_THE_APP: &str =
    "A debugger now needs administrator rights to look into a running program.";

/// One thing on the page.
struct Item {
    title: &'static str,
    text: Vec<String>,
}

/// Only what is missing on this computer.
fn items(planned: &Planned, terminal: bool) -> Vec<Item> {
    let mut items = Vec::new();
    if let Some(rule) = planned.rule() {
        let without = if rule.outdated {
            "Without this, you can confirm things only at this computer's own screen, not from another computer."
        } else {
            "Without this, nobody can confirm anything on this computer."
        };
        let important = if planned.own_apps_only {
            "Before something important"
        } else {
            "Before something important, such as pairing a phone,"
        };
        let mut text = vec![format!(
            "{important} CortexKit asks for your own password. {without}"
        )];
        if rule.password_unknown {
            text.push(
                if terminal {
                    PASSWORD_CONDITION
                } else {
                    PASSWORD_CONDITION_IN_THE_APP
                }
                .into(),
            );
        }
        items.push(Item {
            title: "Ask whether it's you",
            text,
        });
    }
    if planned.protection == Protection::Off {
        items.push(Item {
            title: if planned.app {
                "Let Alfonso work"
            } else {
                "Let commands use your saved keys"
            },
            text: vec![format!(
                "One Linux setting keeps other programs from looking into a running one. Without it, {}.",
                without_protection(planned.app)
            )],
        });
    }
    if planned.powershell().is_some() {
        items.push(Item {
            title: "PowerShell 7",
            text: vec!["Fonsos run their commands in Microsoft's PowerShell 7. The older PowerShell that comes with Windows can't keep a command within its limits. Setup gets it from Microsoft with winget, the installer that is part of Windows. It's free. Without it, CortexKit can't keep your Fonsos' commands within their limits on this computer.".into()],
        });
    } else if let Some(needed) = &planned.needed {
        let from = needed.system_name.unwrap_or("your Linux system");
        let rule = if needed.step.has_rule() {
            format!(
                ", with the rule that {} needs for it",
                needed.system_name.unwrap_or("the system")
            )
        } else {
            String::new()
        };
        items.push(Item {
            title: "Keep commands within their limits",
            text: vec![format!("Setup installs bubblewrap, a small program from {from}{rule}. Without it, {WITHOUT_LIMITS}.")],
        });
    }
    items
}

/// The same words in the app and in the terminal, except where they name a
/// command. `columns` is the terminal's width, and `None` stands for the app, which
/// lays the paragraphs out itself.
fn question(planned: &Planned, columns: Option<usize>) -> Question {
    let items = items(planned, columns.is_some());
    let (count, once) = match items.len() {
        1 => ("One thing", "once"),
        2 => ("Two things", "once, for both"),
        _ => ("Three things", "once, for all three"),
    };
    let (title, lead) = if planned.powershell().is_some() {
        (
            "One thing that Fonsos need on Windows".into(),
            "It takes about a minute, and Windows asks nothing.".into(),
        )
    } else {
        (
            format!("{count} that only an administrator can allow"),
            format!(
                "Linux asks for the administrator's password {once}. CortexKit doesn't see it."
            ),
        )
    };
    let numbered = items.len() > 1;
    // The full-screen page has a frame of ten columns.
    let room = columns.map(|columns| columns.saturating_sub(10));
    let mut body = match room {
        Some(room) => wrap_verbatim(&lead, room)
            .iter()
            .map(|line| line.trim_end().to_owned())
            .collect(),
        None => vec![lead],
    };
    for (index, item) in items.iter().enumerate() {
        let title = if numbered {
            format!("{}. {}", index + 1, item.title)
        } else {
            item.title.into()
        };
        let Some(room) = room else {
            body.push(title);
            body.extend(item.text.iter().cloned());
            continue;
        };
        body.extend([String::new(), title]);
        let indent = if numbered { "   " } else { "" };
        let width = room.saturating_sub(indent.len()).clamp(20, 84);
        for paragraph in &item.text {
            body.extend(
                wrap_verbatim(paragraph, width)
                    .iter()
                    .map(|line| format!("{indent}{}", line.trim_end())),
            );
        }
    }
    let choices: &[&str] = if columns.is_some() {
        &[NOW, NOT_NOW]
    } else {
        &[NOW]
    };
    let mut question = Question::paragraphs(&title, &[], choices);
    question.body = body;
    question
}

/// Which lines of the app's page are the titles of its things.
fn headings(planned: &Planned) -> Vec<usize> {
    // The first line speaks about all of them.
    let mut line = 1;
    items(planned, false)
        .iter()
        .map(|item| {
            let title = line;
            line += 1 + item.text.len();
            title
        })
        .collect()
}

/// "a", "a and b", or "a, b and c".
fn and(parts: &[&str]) -> String {
    match parts {
        [] => String::new(),
        [one] => (*one).into(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// What Linux asks for the password for.
fn purpose(work: Work) -> String {
    let parts: Vec<_> = [
        (work.rule, "CortexKit can ask whether it's you"),
        (work.app_protection && work.app, "Alfonso works"),
        (work.app_protection, "commands can use your saved keys"),
        (work.step.is_some(), "commands keep within their limits"),
    ]
    .into_iter()
    .filter_map(|(wanted, part)| wanted.then_some(part))
    .collect();
    and(&parts)
}

/// Ask and do it. Whatever happens here, CortexKit itself is installed, so this
/// never makes setup fail.
pub(super) async fn finish(session: &SetupSession, planned: Option<Planned>, may_ask: bool) {
    let Some(mut planned) = planned else {
        return;
    };
    if planned.app && !app_protection::app_is_installed() {
        // Setup had to leave the app out after all.
        planned.app = false;
        if planned.protection == Protection::Unavailable {
            planned.protection = Protection::On;
        }
    }
    if planned.ask_module {
        planned.needed = setup_steps::find();
    }
    if session.stream().is_some() {
        in_the_app(session, &planned);
    } else {
        let result = in_the_terminal(Some(session), &planned, may_ask);
        for line in result.lines {
            presentation::emit(SetupEvent::SummaryNote { line });
        }
        if let Some(command) = result.for_an_administrator {
            presentation::emit(SetupEvent::SummaryCommand {
                line: NEEDS_ADMINISTRATOR.into(),
                command,
            });
        }
    }
}

/// Before a question that a person has to confirm here, such as showing the code for
/// adding this computer: on a new Linux computer nobody can confirm until an
/// administrator allowed it, and the question would end as "not confirmed" at once. So
/// this does what the end of setup would do, and takes it from `planned`. Returns
/// whether somebody can confirm now.
pub(super) async fn before_a_confirmation(
    session: &SetupSession,
    planned: &mut Option<Planned>,
    may_ask: bool,
) -> bool {
    // An older rule asks at the computer's own screen, which is where this is.
    let can_confirm = || missing().is_none_or(|missing| missing.outdated);
    if !can_confirm() {
        finish(session, planned.take(), may_ask).await;
    }
    can_confirm()
}

/// Look what is missing on an installation that is already there.
fn look(prompt: Option<Missing>) -> Planned {
    let app = app_protection::app_is_installed();
    Planned {
        prompt,
        protection: app_protection_state(app),
        app,
        own_apps_only: false,
        ask_module: true,
        needed: setup_steps::find(),
    }
}

/// `ck setup operator-prompt`: the same page, whenever a person wants it.
pub(super) fn command(remove: bool, interactive: bool) -> io::Result<()> {
    if remove {
        return uninstall(interactive);
    }
    if !interactive {
        return print_commands();
    }
    let planned = look(missing_for_the_command());
    if planned.work().is_empty() {
        for line in nothing_to_install() {
            println!("{line}");
        }
        return Ok(());
    }
    let result = in_the_terminal(None, &planned, true);
    for line in &result.lines {
        println!("{line}");
    }
    if let Some(command) = &result.for_an_administrator {
        println!("{}", command_block(NEEDS_ADMINISTRATOR, command));
    }
    if result.worked {
        Ok(())
    } else {
        Err(io::Error::other("not everything is set up yet"))
    }
}

/// `ck setup operator-prompt --stream`: the same part in an app, without the rest of
/// a setup. Returns the exit code.
pub(super) async fn alone_in_the_app(session: &SetupSession, stream: &SetupStream) -> i32 {
    stream.start(None);
    match is_set_up() {
        Ok(true) => {}
        Ok(false) => {
            stream.error_with_causes(
                "not_installed",
                NOT_SET_UP,
                false,
                &super::not_started(subc_core::causes::setup::NOT_INSTALLED),
            );
            return 1;
        }
        // The part itself needs none of the files that couldn't be read.
        Err(error) => presentation::log(format!("could not read the installation: {error}")),
    }
    let planned = look(missing());
    let something = planned.misses_something();
    stream.plan_only_operator_prompt(something);
    let installed = if something {
        in_the_app(session, &planned)
    } else {
        stream.operator_prompt("done", NOTHING_MISSING);
        false
    };
    super::protection::finish(None, true, presentation::alfonso_is_installed());
    if installed && missing().is_none() {
        wait_for_the_service().await;
    }
    presentation::emit(SetupEvent::Summary {
        settings_path: subc_daemon::daemon_config::default_config_path(),
    });
    0
}

/// Whether a setup has finished on this computer. A setup or an update that works on
/// the installation right now doesn't matter.
fn is_set_up() -> Result<bool, String> {
    let unfinished = setup::unfinished(&setup::data_directory()?)?;
    if matches!(unfinished, Some(Unfinished::CutOff(CutOff::Setup))) {
        return Ok(false);
    }
    Ok(!setup::dashboard_installed_binaries()?.is_empty() && vault_program().is_some())
}

/// `server.describe` says whether "Verify it's you" can be asked, and the service keeps
/// that answer for two seconds. An app that reads it right after the run must not hear
/// that the rule is still missing.
async fn wait_for_the_service() {
    let look = async {
        let service = discover_connection_file_quiet(None).ok()?;
        let mut client = CkClient::connect(service).await.ok()?;
        loop {
            let request = ClientControlRequest::ServerDescribe {};
            let described = client.rpc_value(request).await.ok()?;
            if described["operator_prompt"]["state"] != "setup_required" {
                return Some(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    if !matches!(
        tokio::time::timeout(SERVICE_LOOKS_AGAIN, look).await,
        Ok(Some(()))
    ) {
        presentation::log("The service hasn't confirmed yet that it can ask.");
    }
}

/// Ask before this computer is paired with another one, because a person has to
/// confirm the pairing here. Returns what became of it, or `None` if nothing was
/// missing.
pub(super) fn before_pairing(session: &SetupSession) -> Option<String> {
    let planned = Planned {
        prompt: Some(missing()?),
        protection: Protection::On,
        app: false,
        own_apps_only: false,
        ask_module: false,
        needed: None,
    };
    let mut result = in_the_terminal(Some(session), &planned, true);
    match result.for_an_administrator {
        Some(command) => Some(command_block(NEEDS_ADMINISTRATOR, &command)),
        None => result.lines.pop(),
    }
}

/// Returns whether the administrator allowed it.
fn in_the_app(session: &SetupSession, planned: &Planned) -> bool {
    use subc_core::causes::{self, setup as words};
    let stream = session.stream().expect("checked by the caller");
    if let Some(needed) = planned.powershell() {
        powershell_in_the_app(stream, planned, needed);
        return false;
    }
    let work = planned.work();
    let not_now = || {
        let mut text = vec!["Not set up yet.".to_owned()];
        if work.app_protection {
            text.push(LeftOver::Protection { app: work.app }.problem());
        }
        if work.step.is_some() {
            text.push(LeftOver::Limits.problem());
        }
        let cause = causes::one(causes::new(words::OPERATOR_SETUP_LEFT_FOR_LATER));
        stream.operator_prompt_result("not_now", &text.join(" "), Some(&cause));
    };
    let (mut allowed, mut refused) = (false, false);
    let mut outcome = None;
    if !work.is_empty() {
        let mut question = question(planned, None);
        if several_administrators() {
            question.body[0].push_str(CHOOSE_YOURSELF);
        }
        let mut meta = StreamQuestion::new("operator_prompt", NOT_NOW);
        meta.headings = headings(planned);
        if stream.ask(question, meta) != Some(0) {
            not_now();
            return false;
        }
        stream.operator_prompt("working", "Waiting for the administrator's password.");
        presentation::prompt(format!(
            "Linux asks for the administrator's password, so that {}.",
            purpose(work)
        ));
        let mut asking = true;
        let installed = install(Administrator::Window, work, &mut |progress| {
            if std::mem::take(&mut asking) {
                presentation::prompt_ended();
            }
            match progress {
                Progress::Installing => stream.operator_prompt("working", INSTALLING),
                Progress::Waiting => stream.operator_prompt("working", WAITING),
                Progress::Still => {}
            }
        });
        if asking {
            presentation::prompt_ended();
        }
        match installed {
            Ok(result) => {
                outcome = result;
                allowed = true;
            }
            Err(InstallError::Closed) => {
                not_now();
                return false;
            }
            Err(InstallError::NeedsAdministrator(error)) => {
                presentation::log(format!("{VERIFY}: {error}"));
                stream.operator_prompt_needs_administrator(
                    NEEDS_ADMINISTRATOR_IN_THE_APP,
                    &command_for_an_administrator(work),
                );
                return false;
            }
            Err(InstallError::Failed(error)) => {
                presentation::log(format!("{VERIFY}: {error}"));
                refused = true;
            }
        }
    }
    let mut limits = Vec::new();
    let left = if work.rule {
        missing()
    } else {
        planned.prompt.clone()
    };
    if let Some(left) = &left {
        limits.push(match planned.rule() {
            Some(planned) if refused && left.rule => {
                if planned.outdated {
                    "Linux didn't allow it, so you can confirm things only at this computer's own screen. CortexKit itself works."
                } else {
                    "Linux didn't allow it, so nobody can confirm anything on this computer yet. CortexKit itself works."
                }
                .into()
            }
            _ => {
                presentation::log(&left.prompt.message);
                app_sentence(left)
            }
        });
    }
    match planned.protection {
        Protection::On => {}
        Protection::Unavailable => limits.push(NO_APP_PROTECTION.into()),
        Protection::Off => {
            let changed = app_protection::after_change();
            if changed != Changed::Lasting {
                presentation::log(format!(
                    "{}: {}",
                    planned.protection_name(),
                    app_protection_result(&changed, planned.app)
                ));
            }
            match changed {
                Changed::Lasting => {}
                Changed::StillOff => limits.push(format!(
                    "Linux didn't {} the change, so {}.",
                    if refused { "allow" } else { "keep" },
                    without_protection(planned.app)
                )),
                Changed::UntilRestart(_) => limits.push(format!(
                    "{} until this computer restarts. Another setting on this computer then turns the change off again.",
                    if planned.app {
                        "Alfonso works, and commands can use your saved keys,"
                    } else {
                        "Commands can use your saved keys"
                    }
                )),
            }
        }
    }
    if let Some(needed) = &planned.needed {
        if refused {
            limits.push(format!(
                "Linux didn't allow it. {}",
                LeftOver::Limits.problem()
            ));
        } else {
            limits.extend(step_problem(needed, outcome, false));
        }
    }
    if limits.is_empty() {
        stream.operator_prompt("done", &done(work));
    } else {
        let definition = if left.as_ref().is_some_and(|left| {
            left.prompt.state == subc_control::operator_prompt::OperatorPromptState::PasswordMissing
        }) {
            words::ACCOUNT_HAS_NO_PASSWORD
        } else {
            words::OPERATOR_SETUP_NOT_FINISHED
        };
        let cause = causes::one(causes::new(definition));
        stream.operator_prompt_result("limited", &limits.join(" "), Some(&cause));
    }
    allowed
}

/// The same page for PowerShell 7. Windows asks nothing, so no line announces a question
/// of the system.
fn powershell_in_the_app(stream: &SetupStream, planned: &Planned, needed: &Needed) {
    use subc_core::causes::{self, setup as words};
    let mut meta = StreamQuestion::new("operator_prompt", NOT_NOW);
    meta.headings = headings(planned);
    let end = (stream.ask(question(planned, None), meta) == Some(0)).then(|| {
        stream.operator_prompt("working", INSTALLING_POWERSHELL);
        setup_steps::install_powershell(&mut || {})
    });
    match end {
        None | Some(WingetEnd::Refused) => stream.operator_prompt_result(
            "not_now",
            &format!("Not set up yet. {}", needed.left_over().problem()),
            Some(&causes::one(causes::new(
                words::OPERATOR_SETUP_LEFT_FOR_LATER,
            ))),
        ),
        Some(end) => match powershell_problem(needed.proof(), end, false) {
            None => stream.operator_prompt("done", POWERSHELL_WORKS),
            Some(problem) => {
                let definition = match end {
                    WingetEnd::Offline => words::DOWNLOAD_FAILED,
                    WingetEnd::DiskFull => words::DISK_TOO_FULL,
                    WingetEnd::TookTooLong => words::OPERATOR_INSTALL_TIMED_OUT,
                    WingetEnd::Complete
                    | WingetEnd::AlreadyThere
                    | WingetEnd::Refused
                    | WingetEnd::Other(_) => words::OPERATOR_SETUP_NOT_FINISHED,
                };
                let cause = causes::one(causes::new(definition));
                stream.operator_prompt_result("limited", &problem, Some(&cause));
            }
        },
    }
}

/// What to say after winget, or `None` when the module can use what is there now.
fn powershell_problem(proof: Proof, end: WingetEnd, terminal: bool) -> Option<String> {
    if proof == Proof::Works {
        return None;
    }
    presentation::log(format!("PowerShell 7: {end:X?}, {proof:?}"));
    let again = if terminal {
        format!("run `{SETUP_COMMAND}`")
    } else {
        "run Setup again".into()
    };
    let doctor = if terminal {
        "`ck doctor` says more."
    } else {
        "CortexKit's doctor says more."
    };
    Some(match end {
        WingetEnd::Complete if proof == Proof::Unknown => format!(
            "Setup installed PowerShell 7, but couldn't check whether CortexKit can keep your Fonsos' commands within their limits now. {doctor}"
        ),
        WingetEnd::Complete => format!(
            "Setup installed PowerShell 7, but CortexKit still can't keep your Fonsos' commands within their limits. {doctor}"
        ),
        WingetEnd::AlreadyThere => format!(
            "PowerShell 7 is on this computer already, but CortexKit still can't keep your Fonsos' commands within their limits. {doctor}"
        ),
        WingetEnd::Refused => "The installation of PowerShell 7 was stopped.".into(),
        WingetEnd::Offline => format!(
            "Setup couldn't download PowerShell 7. Check the internet connection, then {again}."
        ),
        WingetEnd::DiskFull => format!(
            "The disk is full, so Setup couldn't install PowerShell 7. Free some space, then {again}."
        ),
        WingetEnd::TookTooLong => format!(
            "PowerShell 7 wasn't installed after 15 minutes, so Setup ended the installation. Wait a little, then {again}."
        ),
        // `ck setup operator-prompt` in a terminal has no log.
        WingetEnd::Other(Some(code)) if !presentation::is_listening() => format!(
            "PowerShell 7 couldn't be installed: winget ended with the code 0x{code:08X}. To try again, {again}."
        ),
        WingetEnd::Other(None) if !presentation::is_listening() => format!(
            "PowerShell 7 couldn't be installed, because winget didn't run. To try again, {again}."
        ),
        WingetEnd::Other(_) => format!(
            "PowerShell 7 couldn't be installed. Setup's log says why. To try again, {again}."
        ),
    })
}

/// What works now, for the app.
fn done(work: Work) -> String {
    let parts: Vec<_> = [
        (work.rule, "CortexKit can ask whether it's you"),
        (work.app_protection && work.app, "Alfonso can work"),
        (work.app_protection, "commands can use your saved keys"),
        (work.step.is_some(), "commands keep within their limits"),
    ]
    .into_iter()
    .filter_map(|(done, part)| done.then_some(part))
    .collect();
    let mut text = match parts.as_slice() {
        // The module doesn't miss anything after all.
        [] => "Nothing to set up.".into(),
        [one] if work.rule => sentence(one),
        [one] => sentence(&format!("{one} on this computer")),
        [first @ .., last] => sentence(&format!("{}, and {last}", first.join(", "))),
    };
    if work.app_protection {
        text.push(' ');
        text.push_str(APP_PROTECTION_EFFECT_IN_THE_APP);
    }
    text
}

/// What to say after the packages, or `None` when the module's own doctor finds
/// nothing any more. How the installation ended only explains what is still wrong.
fn step_problem(needed: &Needed, outcome: Option<Outcome>, terminal: bool) -> Option<String> {
    let proof = needed.proof();
    if proof == Proof::Works {
        return None;
    }
    let outcome = outcome.unwrap_or(Outcome::Failed);
    presentation::log(format!("{LIMITS}: {outcome:?}, {proof:?}"));
    let (what, try_again) = match outcome {
        Outcome::Complete if proof == Proof::Unknown => (
            "Setup installed bubblewrap, but couldn't check whether commands keep within their limits now.",
            false,
        ),
        Outcome::Complete => (
            "Setup installed bubblewrap, but commands still don't keep within their limits.",
            false,
        ),
        Outcome::Locked => (
            "Another program was installing something the whole time, so Setup couldn't install bubblewrap.",
            true,
        ),
        Outcome::NotFound => (
            "This Linux system's package sources don't have bubblewrap, so Setup couldn't install it.",
            false,
        ),
        Outcome::Offline => (
            "Setup couldn't download bubblewrap. Check the internet connection.",
            true,
        ),
        Outcome::DiskFull => (
            "The disk is full, so Setup couldn't install bubblewrap.",
            true,
        ),
        Outcome::Failed => (
            "This Linux system couldn't install bubblewrap.",
            false,
        ),
        Outcome::RuleFailed => (
            "Setup installed bubblewrap, but Linux didn't take the rule that it needs, so commands still don't keep within their limits.",
            false,
        ),
        Outcome::ForeignRule => (
            "An administrator's own rule for bubblewrap is on this computer, and Setup didn't replace it. Commands still don't keep within their limits.",
            false,
        ),
    };
    let next = match (terminal, try_again) {
        (true, true) => format!("Then run `{SETUP_COMMAND}`. `ck doctor` says whether it works."),
        (true, false) => "`ck doctor` says more.".into(),
        (false, true) => "Then run Setup again.".into(),
        (false, false) => "CortexKit's doctor says more.".into(),
    };
    Some(format!("{what} {next}"))
}

/// The app's person has a desktop. These sentences name no command, and don't
/// speak about logins over SSH.
fn app_sentence(missing: &Missing) -> String {
    let text = LeftOver::Confirm(missing.clone()).text();
    if missing.prompt.reason.as_deref() == Some(NO_POLKIT) {
        format!("{text} The package is called polkitd or polkit. Then run Setup again.")
    } else {
        text
    }
}

/// What the run says at its end in the terminal.
struct InTheTerminal {
    /// One for each thing.
    lines: Vec<String>,
    /// This account can't do it, and an administrator can run this.
    for_an_administrator: Option<String>,
    /// Everything that the person wanted worked.
    worked: bool,
}

/// Without a session, the terminal has no other output.
fn in_the_terminal(
    session: Option<&SetupSession>,
    planned: &Planned,
    may_ask: bool,
) -> InTheTerminal {
    if let Some(needed) = planned.powershell() {
        return powershell_in_the_terminal(session, planned, needed, may_ask);
    }
    let work = planned.work();
    let end = |lines, worked| InTheTerminal {
        lines,
        for_an_administrator: None,
        worked,
    };
    let mut lines = Vec::new();
    if let Some(prompt) = planned.prompt.as_ref().filter(|missing| !missing.rule) {
        lines.push(format!("{VERIFY}: {}", prompt.prompt.message));
    }
    if planned.protection == Protection::Unavailable {
        lines.push(format!("Alfonso: {NO_APP_PROTECTION}"));
    }
    if work.is_empty() {
        return end(lines, true);
    }
    let later = |mut lines: Vec<String>, why: &str| {
        let how = format!(
            "Do it later with `{SETUP_COMMAND}`. It needs the administrator password once."
        );
        if work.rule {
            lines.push(format!("{VERIFY}: {why}. {how}"));
        }
        if work.app_protection {
            lines.push(format!(
                "{}: {} {how}",
                planned.protection_name(),
                LeftOver::Protection { app: work.app }.problem()
            ));
        }
        if work.step.is_some() {
            lines.push(format!("{LIMITS}: {why}. {} {how}", limits_why()));
        }
        lines
    };
    if !may_ask {
        return end(later(lines, "not set up yet"), true);
    }
    let columns = terminal_size::terminal_size().map_or(100, |(width, _)| width.0);
    let answer = super::ask_on_terminal(session, &question(planned, Some(columns.into())));
    if answer != Some(0) {
        return end(later(lines, "not set up"), true);
    }
    let run = || {
        println!("Linux asks for your password, so that {}.", purpose(work));
        let mut dots = false;
        let installed = install(Administrator::Terminal, work, &mut |progress| {
            if progress == Progress::Still {
                print!(".");
                dots = true;
            } else {
                if std::mem::take(&mut dots) {
                    println!();
                }
                println!(
                    "{}",
                    if progress == Progress::Waiting {
                        WAITING
                    } else {
                        INSTALLING
                    }
                );
            }
            // Only the sign that something is going on. The work doesn't depend on it.
            let _ = io::stdout().flush();
        });
        if dots {
            println!();
        }
        installed
    };
    let installed = match session {
        Some(session) => session.with_terminal(run),
        None => Ok(run()),
    };
    let outcome = match installed {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(InstallError::NeedsAdministrator(error))) => {
            presentation::log(format!("{VERIFY}: {error}"));
            return InTheTerminal {
                lines,
                for_an_administrator: Some(command_for_an_administrator(work)),
                worked: false,
            };
        }
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            presentation::log(format!("{VERIFY}: {error}"));
            let why = "not set up, because Linux didn't allow it";
            return end(later(lines, why), false);
        }
    };
    let mut worked = true;
    if work.rule {
        lines.push(match missing() {
            None => format!("{VERIFY}: set up"),
            Some(left) => format!("{VERIFY}: {}", left.prompt.message),
        });
    }
    if work.app_protection {
        let changed = app_protection::after_change();
        worked &= changed == Changed::Lasting;
        let effect = if changed == Changed::StillOff {
            String::new()
        } else {
            format!(". {APP_PROTECTION_EFFECT}")
        };
        lines.push(format!(
            "{}: {}{effect}",
            planned.protection_name(),
            app_protection_result(&changed, planned.app)
        ));
    }
    if let Some(needed) = &planned.needed {
        let problem = step_problem(needed, outcome, true);
        worked &= problem.is_none();
        lines.push(format!(
            "{LIMITS}: {}",
            problem.as_deref().unwrap_or("set up")
        ));
    }
    end(lines, worked)
}

fn powershell_in_the_terminal(
    session: Option<&SetupSession>,
    planned: &Planned,
    needed: &Needed,
    may_ask: bool,
) -> InTheTerminal {
    let left = needed.left_over();
    let end = |text: String, worked| InTheTerminal {
        lines: vec![format!("{}: {text}", left.name())],
        for_an_administrator: None,
        worked,
    };
    let later = |why: &str| {
        format!(
            "{why}. {} Do it later with `{SETUP_COMMAND}`.",
            left.problem()
        )
    };
    if !may_ask {
        return end(later("not set up yet"), true);
    }
    let columns = terminal_size::terminal_size().map_or(100, |(width, _)| width.0);
    let answer = super::ask_on_terminal(session, &question(planned, Some(columns.into())));
    if answer != Some(0) {
        return end(later("not set up"), true);
    }
    let run = || {
        println!("{INSTALLING_POWERSHELL}");
        let mut dots = false;
        let installed = setup_steps::install_powershell(&mut || {
            print!(".");
            dots = true;
            // Only the sign that something is going on. The work doesn't depend on it.
            let _ = io::stdout().flush();
        });
        if dots {
            println!();
        }
        installed
    };
    let installed = match session {
        Some(session) => session.with_terminal(run),
        None => Ok(run()),
    };
    match installed {
        Ok(WingetEnd::Refused) => end(later("not set up"), true),
        Ok(installed) => match powershell_problem(needed.proof(), installed, true) {
            None => end(POWERSHELL_WORKS.into(), true),
            Some(problem) => end(problem, false),
        },
        Err(error) => {
            presentation::log(format!("PowerShell 7: {error}"));
            end(later("not set up"), false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_control::operator_prompt::OperatorPrompt;

    /// `rule`, `alfonso` and `step` are the three things that can be missing.
    /// Without Alfonso, the setting can still be missing: see [`only_keys`].
    fn planned(rule: bool, alfonso: bool, step: Option<&str>) -> Planned {
        Planned {
            prompt: rule.then(|| Missing {
                rule: true,
                outdated: false,
                password_unknown: false,
                prompt: OperatorPrompt::rule_missing(),
            }),
            protection: if alfonso {
                Protection::Off
            } else {
                Protection::On
            },
            app: alfonso,
            own_apps_only: false,
            ask_module: true,
            needed: step.map(Needed::sample),
        }
    }

    /// A computer without Alfonso whose setting is off.
    fn only_keys(rule: bool, step: Option<&str>) -> Planned {
        Planned {
            protection: Protection::Off,
            ..planned(rule, false, step)
        }
    }

    const UBUNTU: &str = "ID=ubuntu\nVERSION_ID=24.04\n";
    const DEBIAN: &str = "ID=debian\n";
    const MINT: &str = "ID=linuxmint\nID_LIKE=ubuntu\nUBUNTU_CODENAME=noble\n";

    /// The page as the person approved it, word by word.
    #[test]
    fn the_page_with_all_three_reads_as_approved() {
        let page = question(&planned(true, true, Some(UBUNTU)), Some(100));
        assert_eq!(
            page.title,
            "Three things that only an administrator can allow"
        );
        assert_eq!(page.choices, ["Do it now", "Not now"]);
        let lines = [
            "Linux asks for the administrator's password once, for all three. CortexKit doesn't see it.",
            "",
            "1. Ask whether it's you",
            "   Before something important, such as pairing a phone, CortexKit asks for your own",
            "   password. Without this, nobody can confirm anything on this computer.",
            "",
            "2. Let Alfonso work",
            "   One Linux setting keeps other programs from looking into a running one. Without it,",
            "   your Fonsos' commands can't use your saved keys, and Alfonso's window stays empty.",
            "",
            "3. Keep commands within their limits",
            "   Setup installs bubblewrap, a small program from Ubuntu, with the rule that Ubuntu",
            "   needs for it. Without it, a command that runs with limits can still use your SSH",
            "   keys, and it can change CortexKit's own files.",
        ];
        assert_eq!(page.body, lines, "{:#?}", page.body);
    }

    #[test]
    fn only_what_is_missing_stands_on_the_page() {
        let one = question(&planned(false, false, Some(DEBIAN)), None);
        assert_eq!(one.title, "One thing that only an administrator can allow");
        assert_eq!(one.choices, ["Do it now"]);
        assert_eq!(
            one.body,
            [
                "Linux asks for the administrator's password once. CortexKit doesn't see it.",
                "Keep commands within their limits",
                "Setup installs bubblewrap, a small program from Debian. Without it, a command that runs with limits can still use your SSH keys, and it can change CortexKit's own files.",
            ]
        );
        let two = question(&planned(false, true, Some(MINT)), None);
        assert_eq!(two.title, "Two things that only an administrator can allow");
        assert!(two.body[0].contains("once, for both."));
        assert_eq!(two.body[1], "1. Let Alfonso work");
        assert_eq!(two.body[3], "2. Keep commands within their limits");
        assert!(two.body[4].contains(
            "a small program from your Linux system, with the rule that the system needs for it."
        ));
    }

    #[test]
    fn without_alfonso_the_page_speaks_only_of_saved_keys() {
        let page = question(&only_keys(false, None), None);
        assert_eq!(
            page.body[1..],
            [
                "Let commands use your saved keys",
                "One Linux setting keeps other programs from looking into a running one. Without it, your Fonsos' commands can't use your saved keys.",
            ]
        );
        for rule in [false, true] {
            for step in [None, Some(DEBIAN)] {
                let with = planned(rule, true, step).work();
                let without = only_keys(rule, step).work();
                assert!(without.app_protection);
                for text in [purpose(without), done(without)] {
                    assert!(!text.contains("Alfonso"), "{text}");
                    assert!(text.contains("ommands can use your saved keys"), "{text}");
                }
                for text in [purpose(with), done(with)] {
                    assert!(text.contains("Alfonso"), "{text}");
                    assert!(text.contains("commands can use your saved keys"), "{text}");
                }
            }
        }
        assert_eq!(
            done(only_keys(false, None).work()),
            "Commands can use your saved keys on this computer. A debugger now needs administrator rights to look into a running program."
        );
        assert_eq!(
            done(planned(true, true, Some(DEBIAN)).work()),
            "CortexKit can ask whether it's you, Alfonso can work, commands can use your saved keys, and commands keep within their limits. A debugger now needs administrator rights to look into a running program."
        );
    }

    /// The app gets the same words as paragraphs, and never a command.
    #[test]
    fn the_app_and_the_terminal_say_the_same() {
        for rule in [false, true] {
            for alfonso in [false, true] {
                for step in [None, Some(UBUNTU), Some(DEBIAN)] {
                    let planned = planned(rule, alfonso, step);
                    if planned.work().is_empty() {
                        continue;
                    }
                    let app = question(&planned, None);
                    let terminal = question(&planned, Some(80));
                    let words = |question: &Question| {
                        let text = question.body.join(" ");
                        text.split_whitespace().collect::<Vec<_>>().join(" ")
                    };
                    assert_eq!(words(&app), words(&terminal));
                    assert!(app.title.chars().count() <= 80);
                    assert!(app.body.iter().all(|line| !line.is_empty()));
                    let titles: Vec<_> = headings(&planned)
                        .iter()
                        .map(|line| {
                            app.body[*line].trim_start_matches(|c: char| !c.is_alphabetic())
                        })
                        .collect();
                    let things: Vec<_> = items(&planned, false)
                        .iter()
                        .map(|item| item.title)
                        .collect();
                    assert_eq!(titles, things);
                    assert!(app.body.iter().all(|line| line.chars().count() <= 500));
                    assert!(!words(&app).contains(['`', '/']));
                    // The full screen has room for 70 columns here.
                    assert!(terminal.body.iter().all(|line| line.chars().count() <= 70));
                    assert_eq!(words(&app).contains("pairing a phone"), rule);
                    assert_eq!(words(&app).contains("window stays empty"), alfonso);
                    assert_eq!(words(&app).contains("your saved keys"), alfonso);
                    assert_eq!(words(&app).contains("bubblewrap"), step.is_some());
                }
            }
        }
    }

    #[test]
    fn an_older_rule_and_an_unknown_password_have_their_own_sentences() {
        let mut planned = planned(true, false, None);
        planned.prompt.as_mut().unwrap().outdated = true;
        let text = question(&planned, None).body.join(" ");
        assert!(text
            .contains("Without this, you can confirm things only at this computer's own screen"));
        assert!(!text.contains("nobody can confirm") && !text.contains("SSH"));
        // Red Hat doesn't tell an account whether it has a password.
        planned.prompt.as_mut().unwrap().password_unknown = true;
        let last = |columns| question(&planned, columns).body.pop().unwrap();
        assert_eq!(
            last(Some(120)),
            "If your account has no password, set one first with `sudo passwd $USER`."
        );
        assert!(last(None).starts_with("If your account on this computer has no password"));
        assert!(!last(None).contains('`'));
    }

    /// The page for Windows, word by word. The terminal wraps the same words.
    #[test]
    fn the_page_for_powershell_reads_as_approved() {
        let planned = Planned {
            needed: Some(Needed::powershell_sample()),
            ..planned(false, false, None)
        };
        let page = question(&planned, None);
        assert_eq!(page.title, "One thing that Fonsos need on Windows");
        assert_eq!(page.choices, ["Do it now"]);
        assert_eq!(headings(&planned), [1]);
        assert_eq!(
            page.body,
            [
                "It takes about a minute, and Windows asks nothing.",
                "PowerShell 7",
                "Fonsos run their commands in Microsoft's PowerShell 7. The older PowerShell that comes with Windows can't keep a command within its limits. Setup gets it from Microsoft with winget, the installer that is part of Windows. It's free. Without it, CortexKit can't keep your Fonsos' commands within their limits on this computer.",
            ]
        );
        let terminal = question(&planned, Some(80));
        assert_eq!(terminal.choices, ["Do it now", "Not now"]);
        let words = |body: &[String]| {
            let text = body.join(" ");
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        assert_eq!(words(&terminal.body), words(&page.body));
        assert!(terminal.body.iter().all(|line| line.chars().count() <= 70));
    }

    #[test]
    fn each_end_of_winget_has_its_sentence_and_only_the_terminal_names_a_command() {
        use WingetEnd::*;
        for (end, starts) in [
            (
                Complete,
                "Setup installed PowerShell 7, but CortexKit still can't",
            ),
            (AlreadyThere, "PowerShell 7 is on this computer already"),
            (
                Offline,
                "Setup couldn't download PowerShell 7. Check the internet",
            ),
            (DiskFull, "The disk is full"),
            (
                TookTooLong,
                "PowerShell 7 wasn't installed after 15 minutes",
            ),
            (Other(Some(1)), "PowerShell 7 couldn't be installed"),
            (Other(None), "PowerShell 7 couldn't be installed"),
        ] {
            let text = |terminal| powershell_problem(Proof::StillMissing, end, terminal).unwrap();
            assert!(text(false).starts_with(starts), "{}", text(false));
            assert!(!text(false).contains('`'), "{}", text(false));
            assert!(text(true).starts_with(starts) && text(true).contains("`ck "));
            // What winget said doesn't count when the module can work.
            assert_eq!(powershell_problem(Proof::Works, end, false), None);
        }
        let unknown = powershell_problem(Proof::Unknown, Complete, false).unwrap();
        assert!(unknown.contains("couldn't check"), "{unknown}");
        let code = powershell_problem(Proof::StillMissing, Other(Some(0x8A15_0011)), true).unwrap();
        assert!(code.contains("0x8A150011"), "{code}");
    }
}
