//! Let CortexKit ask whether it's you, on Linux. Setup's last part, except that a
//! computer that joins others in the terminal does it before the pairing.

use ck_ui::setup::Question;
use subc_control::operator_prompt::{OperatorPromptState, NO_POLKIT, SETUP_COMMAND};
use subc_core::setup::{
    operator_prompt::{install, missing, Administrator, InstallError, Missing},
    presentation::{self, SetupEvent, SetupSession, StreamQuestion},
    SetupRequest,
};

const NAME: &str = "Verify it's you";
const NOW: &str = "Do it now";
const NOT_NOW: &str = "Not now";

/// What this run has to do at its end. `None` for runs that change one part,
/// remove CortexKit or only show a plan, and when nothing is missing.
pub(super) fn plan(request: &SetupRequest, session: &SetupSession) -> Option<Missing> {
    if request.choose
        || request.uninstall
        || request.dry_run
        || request.check_installed_program_files
        || request.convert.is_some()
    {
        return None;
    }
    let missing = missing()?;
    if let Some(stream) = session.stream() {
        // An app shows only the parts that the plan names.
        stream.plan_operator_prompt();
    }
    Some(missing)
}

/// The same words in the app and in the terminal. They name no command.
fn question(outdated: bool, terminal: bool) -> Question {
    let without = if outdated {
        "Without it, you can confirm things only at this computer's own screen, not from another computer."
    } else {
        "Without it, nobody can confirm anything on this computer. Then you can't pair it with a phone or another computer, or allow more than you do now."
    };
    Question::paragraphs(
        "Let CortexKit ask whether it's you?",
        &[
            "Before something important, such as pairing a phone, CortexKit asks for your own password to make sure it's really you.",
            "An administrator has to allow that once. So Linux asks for the administrator's password now, not CortexKit.",
            without,
        ],
        if terminal { &[NOW, NOT_NOW] } else { &[NOW] },
    )
}

/// Ask and do it. Whatever happens here, CortexKit itself is installed, so this
/// never makes setup fail.
pub(super) async fn finish(session: &SetupSession, planned: Option<Missing>, may_ask: bool) {
    let Some(missing) = planned else {
        return;
    };
    if session.stream().is_some() {
        in_the_app(session, &missing);
    } else {
        let line = in_the_terminal(session, &missing, may_ask);
        presentation::emit(SetupEvent::SummaryNote { line });
    }
}

/// Ask before this computer is paired with another one, because a person has to
/// confirm the pairing here. Returns what became of it, or `None` if nothing was
/// missing.
pub(super) fn before_pairing(session: &SetupSession) -> Option<String> {
    missing().map(|missing| in_the_terminal(session, &missing, true))
}

fn in_the_app(session: &SetupSession, planned: &Missing) {
    let stream = session.stream().expect("checked by the caller");
    if planned.rule {
        // Questions are paragraphs; the empty lines between them are only for
        // the terminal.
        let mut question = question(planned.outdated, false);
        question.body.retain(|line| !line.is_empty());
        if stream.ask(question, StreamQuestion::new("operator_prompt", NOT_NOW)) != Some(0) {
            stream.operator_prompt("not_now", "Not set up yet.");
            return;
        }
        stream.operator_prompt("working", "Waiting for the administrator's password.");
        presentation::prompt(
            "Linux asks for the administrator's password, so that CortexKit can ask whether it's you.",
        );
        let installed = install(Administrator::Window);
        presentation::prompt_ended();
        match installed {
            Ok(()) => {}
            Err(InstallError::Closed) => {
                stream.operator_prompt("not_now", "Not set up yet.");
                return;
            }
            Err(InstallError::Failed(error)) => {
                presentation::log(format!("{NAME}: {error}"));
                stream.operator_prompt(
                    "limited",
                    if planned.outdated {
                        "Linux didn't allow it, so you can confirm things only at this computer's own screen. CortexKit itself works."
                    } else {
                        "Linux didn't allow it, so nobody can confirm anything on this computer yet. CortexKit itself works."
                    },
                );
                return;
            }
        }
    }
    let left = if planned.rule {
        missing()
    } else {
        Some(planned.clone())
    };
    match left {
        None => stream.operator_prompt("done", "CortexKit can ask whether it's you."),
        Some(left) => {
            presentation::log(&left.prompt.message);
            stream.operator_prompt("limited", app_sentence(&left));
        }
    }
}

/// The app's person has a desktop. These sentences name no command, and don't
/// speak about logins over SSH.
fn app_sentence(missing: &Missing) -> &'static str {
    match (&missing.prompt.state, missing.prompt.reason.as_deref()) {
        (OperatorPromptState::PasswordMissing, _) => {
            "Your account on this computer has no password, so CortexKit can't check whether it's you. Set one in the system's settings, under Users."
        }
        (_, Some(NO_POLKIT)) => {
            "This Linux has no polkit, which asks for passwords, so nobody can confirm anything on this computer. Install the package polkitd or polkit, then run Setup again."
        }
        _ => "CortexKit can't ask whether it's you on this computer, so nobody can confirm anything here.",
    }
}

/// Returns the line for the run's summary.
fn in_the_terminal(session: &SetupSession, planned: &Missing, may_ask: bool) -> String {
    if !planned.rule {
        return format!("{NAME}: {}", planned.prompt.message);
    }
    let later = |why: &str| {
        format!(
            "{NAME}: {why}. Do it later with `{SETUP_COMMAND}`. It needs the administrator password once."
        )
    };
    if !may_ask {
        return later("not set up yet");
    }
    let answer = super::ask_on_terminal(session, &question(planned.outdated, true));
    if answer != Some(0) {
        return later("not set up");
    }
    let installed = session.with_terminal(|| {
        println!("Linux asks for your password, so that CortexKit can ask whether it's you.");
        install(Administrator::Terminal)
    });
    let error = match installed {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.to_string()),
        Err(error) => Some(error.to_string()),
    };
    if let Some(error) = error {
        presentation::log(format!("{NAME}: {error}"));
        return later("not set up, because Linux didn't allow it");
    }
    match missing() {
        None => format!("{NAME}: set up"),
        Some(left) => format!("{NAME}: {}", left.prompt.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_says_who_asks_and_what_is_lost() {
        for outdated in [false, true] {
            let app = question(outdated, false);
            assert_eq!(app.choices, ["Do it now"]);
            assert!(app.title.chars().count() <= 80);
            let text = app.body.join(" ");
            assert!(text.contains("administrator's password now"));
            assert!(text.contains("Without it"));
            assert!(!text.contains("ck ") && !text.contains("SSH"));
            let terminal = question(outdated, true);
            assert_eq!(terminal.choices, ["Do it now", "Not now"]);
            assert_eq!(terminal.body, app.body);
        }
    }
}
