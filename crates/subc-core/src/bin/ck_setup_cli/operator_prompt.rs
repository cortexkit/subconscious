//! Setup's last part on Linux, for which an administrator types a password
//! once: let CortexKit ask whether it's you, and let Alfonso work. A computer that
//! joins others in the terminal does it before the pairing.

use ck_ui::setup::Question;
use subc_control::operator_prompt::{OperatorPromptState, NO_POLKIT, SETUP_COMMAND};
use subc_core::setup::{
    app_protection::{self, Changed, Protection},
    operator_prompt::{
        app_protection_result, install, missing, Administrator, InstallError, Missing, Work,
        APP_PROTECTION_EFFECT, APP_PROTECTION_WHY, NO_APP_PROTECTION, PASSWORD_CONDITION,
    },
    presentation::{self, SetupEvent, SetupSession, StreamQuestion},
    Component, SetupOperation, SetupPlan, SetupRequest,
};

const NAME: &str = "Verify it's you";
const APP: &str = "Alfonso";
const NOW: &str = "Do it now";
const NOT_NOW: &str = "Not now";

/// What setup found before it changed anything.
#[derive(Clone, Debug)]
pub(super) struct Planned {
    prompt: Option<Missing>,
    /// [`Protection::On`] also without an app that it could protect.
    protection: Protection,
}

impl Planned {
    fn work(&self) -> Work {
        Work {
            rule: self.prompt.as_ref().is_some_and(|missing| missing.rule),
            app_protection: self.protection == Protection::Off,
        }
    }

    /// The rule that the administrator is asked for.
    fn rule(&self) -> Option<&Missing> {
        self.prompt.as_ref().filter(|missing| missing.rule)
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
    let app = app_protection::app_is_installed()
        || setup
            .operations
            .contains(&SetupOperation::InstallComponent {
                component: Component::AlfonsoDesktop,
            });
    let protection = if app {
        app_protection::read()
    } else {
        Protection::On
    };
    let prompt = (!only_the_app || protection == Protection::Off)
        .then(missing)
        .flatten();
    if prompt.is_none() && protection == Protection::On {
        return None;
    }
    if let Some(stream) = session.stream() {
        // An app shows only the parts that the plan names.
        stream.plan_operator_prompt();
    }
    Some(Planned { prompt, protection })
}

/// [`PASSWORD_CONDITION`] for the app, whose texts name no command.
const PASSWORD_CONDITION_IN_THE_APP: &str = "If your account on this computer has no password, set one first in the system's settings, under Users.";
/// [`APP_PROTECTION_EFFECT`] for the app.
const APP_PROTECTION_EFFECT_IN_THE_APP: &str =
    "Afterwards a debugger needs administrator rights to look into a running program.";

/// The same words in the app and in the terminal, except where they name a
/// command. `rule` or `protect` is asked for, or both at once.
fn question(rule: Option<&Missing>, protect: bool, terminal: bool) -> Question {
    let in_terminal = |yes, no| if terminal { yes } else { no };
    let mut body = Vec::new();
    if rule.is_some() {
        body.push("Before something important, such as pairing a phone, CortexKit asks for your own password to make sure it's really you.");
    }
    if rule.is_some() && !protect {
        body.push("An administrator has to allow that once. So Linux asks for the administrator's password now, not CortexKit.");
    }
    if let Some(rule) = rule {
        body.push(if rule.outdated {
            "Without it, you can confirm things only at this computer's own screen, not from another computer."
        } else {
            "Without it, nobody can confirm anything on this computer. Then you can't pair it with a phone or another computer, or allow more than you do now."
        });
    }
    if protect {
        body.push(APP_PROTECTION_WHY);
        body.push(in_terminal(
            APP_PROTECTION_EFFECT,
            APP_PROTECTION_EFFECT_IN_THE_APP,
        ));
        body.push(if rule.is_some() {
            "An administrator has to allow both once. So Linux asks for the administrator's password now, not CortexKit."
        } else {
            "An administrator has to change that once. So Linux asks for the administrator's password now, not CortexKit."
        });
    }
    if rule.is_some_and(|rule| rule.password_unknown) {
        body.push(in_terminal(
            PASSWORD_CONDITION,
            PASSWORD_CONDITION_IN_THE_APP,
        ));
    }
    let title = match (rule.is_some(), protect) {
        (true, true) => "Let CortexKit ask whether it's you, and let Alfonso work?",
        (false, true) => "Let Alfonso work on this computer?",
        _ => "Let CortexKit ask whether it's you?",
    };
    Question::paragraphs(
        title,
        &body,
        if terminal { &[NOW, NOT_NOW] } else { &[NOW] },
    )
}

/// Ask and do it. Whatever happens here, CortexKit itself is installed, so this
/// never makes setup fail.
pub(super) async fn finish(session: &SetupSession, planned: Option<Planned>, may_ask: bool) {
    let Some(mut planned) = planned else {
        return;
    };
    if !app_protection::app_is_installed() {
        // Setup had to leave the app out after all.
        planned.protection = Protection::On;
    }
    if session.stream().is_some() {
        in_the_app(session, &planned);
    } else {
        for line in in_the_terminal(session, &planned, may_ask) {
            presentation::emit(SetupEvent::SummaryNote { line });
        }
    }
}

/// Ask before this computer is paired with another one, because a person has to
/// confirm the pairing here. Returns what became of it, or `None` if nothing was
/// missing.
pub(super) fn before_pairing(session: &SetupSession) -> Option<String> {
    let planned = Planned {
        prompt: Some(missing()?),
        protection: Protection::On,
    };
    in_the_terminal(session, &planned, true).pop()
}

fn in_the_app(session: &SetupSession, planned: &Planned) {
    let stream = session.stream().expect("checked by the caller");
    let work = planned.work();
    let not_now = || {
        stream.operator_prompt(
            "not_now",
            if work.app_protection {
                "Not set up yet. Alfonso won't work on this computer until then: its window stays empty."
            } else {
                "Not set up yet."
            },
        );
    };
    let mut refused = false;
    if work.rule || work.app_protection {
        // Questions are paragraphs; the empty lines between them are only for
        // the terminal.
        let mut question = question(planned.rule(), work.app_protection, false);
        question.body.retain(|line| !line.is_empty());
        if stream.ask(question, StreamQuestion::new("operator_prompt", NOT_NOW)) != Some(0) {
            return not_now();
        }
        stream.operator_prompt("working", "Waiting for the administrator's password.");
        presentation::prompt(match (work.rule, work.app_protection) {
            (true, true) => "Linux asks for the administrator's password, so that CortexKit can ask whether it's you and Alfonso works.",
            (false, _) => "Linux asks for the administrator's password, so that Alfonso works on this computer.",
            _ => "Linux asks for the administrator's password, so that CortexKit can ask whether it's you.",
        });
        let installed = install(Administrator::Window, work);
        presentation::prompt_ended();
        match installed {
            Ok(()) => {}
            Err(InstallError::Closed) => return not_now(),
            Err(InstallError::Failed(error)) => {
                presentation::log(format!("{NAME}: {error}"));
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
            }
            _ => {
                presentation::log(&left.prompt.message);
                app_sentence(left)
            }
        });
    }
    match planned.protection {
        Protection::On => {}
        Protection::Unavailable => limits.push(NO_APP_PROTECTION),
        Protection::Off => {
            let changed = app_protection::after_change();
            if changed != Changed::Lasting {
                presentation::log(format!("{APP}: {}", app_protection_result(&changed)));
            }
            match changed {
                Changed::Lasting => {}
                Changed::StillOff if refused => limits.push("Linux didn't allow the change for Alfonso, so its window stays empty on this computer."),
                Changed::StillOff => limits.push("Linux didn't keep the change for Alfonso, so its window stays empty on this computer."),
                Changed::UntilRestart(_) => limits.push("Alfonso works until this computer restarts. Another setting on this computer then turns the change off again."),
            }
        }
    }
    if limits.is_empty() {
        stream.operator_prompt(
            "done",
            match (work.rule, work.app_protection) {
                (true, true) => "CortexKit can ask whether it's you, and Alfonso can work.",
                (_, true) => "Alfonso can work on this computer.",
                (true, _) => "CortexKit can ask whether it's you.",
                // Only an app was missing, and setup left it out.
                _ => "Nothing to set up.",
            },
        );
    } else {
        stream.operator_prompt("limited", &limits.join(" "));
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

/// Returns the lines for the run's summary, one for each of the two.
fn in_the_terminal(session: &SetupSession, planned: &Planned, may_ask: bool) -> Vec<String> {
    let work = planned.work();
    let mut lines = Vec::new();
    if let Some(prompt) = planned.prompt.as_ref().filter(|missing| !missing.rule) {
        lines.push(format!("{NAME}: {}", prompt.prompt.message));
    }
    if planned.protection == Protection::Unavailable {
        lines.push(format!("{APP}: {NO_APP_PROTECTION}"));
    }
    if !work.rule && !work.app_protection {
        return lines;
    }
    let later = |mut lines: Vec<String>, why: &str| {
        let how = format!(
            "Do it later with `{SETUP_COMMAND}`. It needs the administrator password once."
        );
        if work.rule {
            lines.push(format!("{NAME}: {why}. {how}"));
        }
        if work.app_protection {
            lines.push(format!(
                "{APP}: it won't work on this computer yet, and its window stays empty. {how}"
            ));
        }
        lines
    };
    if !may_ask {
        return later(lines, "not set up yet");
    }
    let answer = super::ask_on_terminal(
        session,
        &question(planned.rule(), work.app_protection, true),
    );
    if answer != Some(0) {
        return later(lines, "not set up");
    }
    let installed = session.with_terminal(|| {
        println!(
            "Linux asks for your password, so that {}.",
            match (work.rule, work.app_protection) {
                (true, true) => "CortexKit can ask whether it's you and Alfonso works",
                (false, _) => "Alfonso works on this computer",
                _ => "CortexKit can ask whether it's you",
            }
        );
        install(Administrator::Terminal, work)
    });
    let error = match installed {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.to_string()),
        Err(error) => Some(error.to_string()),
    };
    if let Some(error) = error {
        presentation::log(format!("{NAME}: {error}"));
        return later(lines, "not set up, because Linux didn't allow it");
    }
    if work.rule {
        lines.push(match missing() {
            None => format!("{NAME}: set up"),
            Some(left) => format!("{NAME}: {}", left.prompt.message),
        });
    }
    if work.app_protection {
        let changed = app_protection::after_change();
        lines.push(format!("{APP}: {}", app_protection_result(&changed)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_control::operator_prompt::OperatorPrompt;

    #[test]
    fn the_question_says_who_asks_and_what_is_lost() {
        for outdated in [false, true] {
            let mut missing = Missing {
                rule: true,
                outdated,
                password_unknown: false,
                prompt: OperatorPrompt::rule_missing(),
            };
            let app = question(Some(&missing), false, false);
            assert_eq!(app.choices, ["Do it now"]);
            assert!(app.title.chars().count() <= 80);
            let text = app.body.join(" ");
            assert!(text.contains("administrator's password now"));
            assert!(text.contains("Without it"));
            assert!(!text.contains("ck ") && !text.contains("SSH"));
            let terminal = question(Some(&missing), false, true);
            assert_eq!(terminal.choices, ["Do it now", "Not now"]);
            assert_eq!(terminal.body, app.body);

            // Red Hat doesn't tell an account whether it has a password.
            missing.password_unknown = true;
            let last = |terminal| {
                let mut question = question(Some(&missing), false, terminal);
                question.body.pop().unwrap()
            };
            assert_eq!(
                last(true),
                "If your account has no password, set one first with `sudo passwd $USER`."
            );
            assert!(last(false).starts_with("If your account on this computer has no password"));
            assert!(!last(false).contains('`'));
        }
    }

    /// Alfonso's sentences are there exactly when its setting is changed, also
    /// when the same password allows the rule.
    #[test]
    fn the_question_says_what_alfonso_needs_and_what_else_changes() {
        let missing = Missing {
            rule: true,
            outdated: false,
            password_unknown: false,
            prompt: OperatorPrompt::rule_missing(),
        };
        for rule in [None, Some(&missing)] {
            for terminal in [false, true] {
                let question = question(rule, true, terminal);
                assert_eq!(question.choices[0], "Do it now");
                assert_eq!(question.choices.len(), 1 + usize::from(terminal));
                assert!(question.title.chars().count() <= 80);
                let text = question.body.join(" ");
                assert!(text.contains(
                    "Other programs on this computer may change a running one. Alfonso only works when that's off. Without it, its window stays empty."
                ));
                assert_eq!(text.matches("administrator's password").count(), 1);
                assert_eq!(text.contains("pairing a phone"), rule.is_some());
                assert_eq!(text.contains("a debugger needs `sudo`"), terminal);
                assert!(text.contains("Afterwards a debugger needs"));
                assert!(terminal || !text.contains('`'));
            }
        }
        let without = question(Some(&missing), false, true).body.join(" ");
        assert!(!without.contains("Alfonso") && !without.contains("debugger"));
    }
}
