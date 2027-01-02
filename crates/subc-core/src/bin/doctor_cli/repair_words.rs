//! What `ck doctor` says about a part's own repair after it was offered. Apps get
//! the same sentences, without the commands for a terminal.

use subc_core::doctor::{
    ModuleFix, ModuleFixDecision, ModuleFixOutcome, ModuleFixSkip, ModuleRestart,
};

const AGAIN: &str = "Run `ck doctor --fix` again";

/// What happened to the repair, and what the person can do next, in the part's own
/// words if it gave some. Every sentence has its closing mark.
pub(super) fn with_the_parts_words(fix: &ModuleFix) -> String {
    let own = fix
        .result
        .as_ref()
        .and_then(|result| result.part_sentence.clone());
    with_restart(own.unwrap_or_else(|| repair(fix)), fix)
}

/// The same in `ck`'s words only, for apps. An app shows the part's words beside them
/// and has buttons for the next step, so the commands for a terminal are left out.
pub(super) fn for_apps(fix: &ModuleFix) -> String {
    without_commands(&with_restart(repair(fix), fix))
}

/// The part's check found something else after the person had agreed.
pub(super) fn changed_for_apps() -> String {
    without_commands(&refused(Some("plan_changed")))
}

/// Without the sentences that name a command. `ck setup` stays: no app can do that.
fn without_commands(said: &str) -> String {
    let kept: Vec<_> = said
        .trim_end_matches('.')
        .split(". ")
        .filter(|sentence| !sentence.contains("`ck ") || sentence.contains("`ck setup "))
        .collect();
    format!("{}.", kept.join(". "))
}

fn with_restart(mut said: String, fix: &ModuleFix) -> String {
    match fix.restart {
        Some(ModuleRestart::Enabled) => said.push_str(" The part was started again."),
        Some(ModuleRestart::Failed) => said.push_str(&format!(
            " The part couldn't be started again. Start it with `ck module start {}`.",
            fix.module
        )),
        None => {}
    }
    said
}

fn repair(fix: &ModuleFix) -> String {
    if fix.decision == ModuleFixDecision::Declined {
        return "You said no, so the repair didn't start.".into();
    }
    if let Some(skip) = fix.skip_reason {
        return not_started(skip, fix.not_asked);
    }
    let Some(result) = &fix.result else {
        return format!("The repair gave no answer. {AGAIN}.");
    };
    let code = result.code.as_deref();
    match result.outcome {
        ModuleFixOutcome::Fixed => "The repair worked.".into(),
        ModuleFixOutcome::Refused => refused(code),
        ModuleFixOutcome::Failed => format!(
            "The repair didn't work{}. {AGAIN}. If it fails again, report it with `ck doctor --issue`.",
            in_brackets(code)
        ),
        ModuleFixOutcome::NoResult => format!(
            "The repair ended without saying whether it worked{}. Run `ck doctor` to see how the part is now.",
            in_brackets(code)
        ),
    }
}

/// The part's own word for it, for a person who asks for help.
fn in_brackets(code: Option<&str>) -> String {
    code.map_or_else(String::new, |code| format!(" ({code})"))
}

fn refused(code: Option<&str>) -> String {
    match code {
        Some("no_presence_prompt") => {
            let next = super::super::ck_terminal_confirm::why_not_asked(None).map_or_else(
                || {
                    "Sign in to this computer with your own account and run `ck doctor --fix` in a terminal there"
                        .to_owned()
                },
                |why| capitalized(&why),
            );
            format!("The repair didn't start: nobody could confirm it on this computer. {next}.")
        }
        Some("not_confirmed") => format!(
            "The repair didn't start: it wasn't confirmed that it's you. {AGAIN} to be asked once more."
        ),
        Some("plan_changed") => format!(
            "The repair didn't start: the problem has changed since you agreed. {AGAIN} to see it as it is now."
        ),
        code => format!(
            "The repair didn't start: the part refused it{}. Run `ck doctor` to see how the part is now.",
            in_brackets(code)
        ),
    }
}

fn not_started(skip: ModuleFixSkip, not_asked: Option<&str>) -> String {
    let (why, next) = match skip {
        ModuleFixSkip::NoTerminal if cfg!(windows) => (
            "it asks you first, and the answer must be typed in a console window",
            "Run `ck doctor --fix` there",
        ),
        ModuleFixSkip::NoTerminal => (
            "it asks you first, and there is no terminal here to answer in",
            "Run `ck doctor --fix` in a terminal on this computer",
        ),
        ModuleFixSkip::RevertFirst => (
            "the update that stopped halfway has to be undone first",
            "Then run `ck doctor --fix` again",
        ),
        ModuleFixSkip::ManagerObservationOverdue => (
            "this computer took too long to say whether CortexKit is running",
            "Run `ck doctor --fix` again in a minute",
        ),
        ModuleFixSkip::StopFailed => (
            "the part has to stop for it, and that didn't work",
            "Run `ck doctor --fix` again. If it happens again, restart CortexKit with `ck stack restart`",
        ),
        ModuleFixSkip::OperatorPresenceUnavailable => {
            return match not_asked {
                Some(why) => format!(
                    "The repair didn't start: the part has to stop for it, and nobody could confirm that. {}.",
                    capitalized(why)
                ),
                None => format!(
                    "The repair didn't start: the part has to stop for it, and it wasn't confirmed that it's you. {AGAIN} to be asked once more."
                ),
            };
        }
        ModuleFixSkip::ProgramChanged => (
            "the part's program changed meanwhile, for example by an update",
            "Run `ck doctor --fix` again",
        ),
        ModuleFixSkip::Interrupted => ("`ck` was told to stop", "Run `ck doctor --fix` again"),
        ModuleFixSkip::SignalSetupFailed => (
            "`ck` couldn't make sure that Ctrl-C would end it safely",
            "Run `ck doctor --fix` again",
        ),
    };
    format!("The repair didn't start: {why}. {next}.")
}

/// The reasons are written to stand in the middle of a sentence.
fn capitalized(text: &str) -> String {
    let text = text.trim_end_matches('.');
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_core::doctor::ModuleFixResult;

    fn row(outcome: Option<(ModuleFixOutcome, Option<&str>)>) -> ModuleFix {
        ModuleFix {
            module: "engram".into(),
            finding: "store.corrupt".into(),
            class: cortexkit_doctor::FixClass::Risky,
            decision: if outcome.is_some() {
                ModuleFixDecision::Applied
            } else {
                ModuleFixDecision::Skipped
            },
            skip_reason: None,
            not_asked: None,
            service_causes: None,
            stopped_for_fix: false,
            result: outcome.map(|(outcome, code)| ModuleFixResult {
                outcome,
                code: code.map(str::to_owned),
                evidence: None,
                part_sentence: None,
            }),
            restart: None,
        }
    }

    #[test]
    fn a_repair_that_nobody_could_confirm_says_so_once_and_names_what_helps() {
        let fix = row(Some((
            ModuleFixOutcome::Refused,
            Some("no_presence_prompt"),
        )));
        assert_eq!(
            with_the_parts_words(&fix),
            "The repair didn't start: nobody could confirm it on this computer. Sign in to this computer with your own account and run `ck doctor --fix` in a terminal there."
        );
        super::super::super::ck_terminal_confirm::MISSING_HERE.set(Some(
            subc_control::operator_prompt::OperatorPrompt::no_polkit(),
        ));
        let said = with_the_parts_words(&fix);
        assert!(said.starts_with(
            "The repair didn't start: nobody could confirm it on this computer. CortexKit can't ask whether it's you, because polkit isn't running"
        ), "{said}");
        assert!(said.ends_with("run `ck setup operator-prompt`."), "{said}");
    }

    /// Nobody outside knows what a module is, and after bad news a person needs to
    /// know what to do.
    #[test]
    fn every_ending_is_told_without_inside_words_and_bad_ones_name_a_command() {
        use ModuleFixOutcome::*;
        let mut rows = vec![
            row(Some((Refused, Some("not_confirmed")))),
            row(Some((Refused, Some("plan_changed")))),
            row(Some((Refused, Some("store_busy")))),
            row(Some((Refused, None))),
            row(Some((Failed, Some("repair_failed")))),
            row(Some((NoResult, Some("crashed")))),
            row(None),
        ];
        for skip in [
            ModuleFixSkip::NoTerminal,
            ModuleFixSkip::RevertFirst,
            ModuleFixSkip::ManagerObservationOverdue,
            ModuleFixSkip::StopFailed,
            ModuleFixSkip::OperatorPresenceUnavailable,
            ModuleFixSkip::ProgramChanged,
            ModuleFixSkip::Interrupted,
            ModuleFixSkip::SignalSetupFailed,
        ] {
            rows.push(ModuleFix {
                skip_reason: Some(skip),
                ..row(None)
            });
        }
        rows.push(ModuleFix {
            restart: Some(ModuleRestart::Failed),
            ..row(Some((Fixed, None)))
        });
        for fix in rows {
            let said = with_the_parts_words(&fix);
            assert!(said.contains("`ck "), "{said}");
            assert!(said.ends_with('.') && !said.contains(".."), "{said}");
            let outside_commands: String = said.split('`').step_by(2).collect();
            assert!(!outside_commands.contains("module"), "{said}");
        }
        assert_eq!(
            with_the_parts_words(&ModuleFix {
                restart: Some(ModuleRestart::Enabled),
                ..row(Some((Fixed, None)))
            }),
            "The repair worked. The part was started again."
        );
    }
    /// Alfonso shows these in its window, where nobody can type a command.
    #[test]
    fn an_app_gets_the_sentences_without_commands_for_a_terminal() {
        use ModuleFixOutcome::*;
        for (fix, said) in [
            (row(Some((Fixed, None))), "The repair worked."),
            (
                row(Some((Refused, Some("store_busy")))),
                "The repair didn't start: the part refused it (store_busy).",
            ),
            (row(Some((Failed, None))), "The repair didn't work."),
            (
                ModuleFix {
                    restart: Some(ModuleRestart::Failed),
                    ..row(Some((Fixed, None)))
                },
                "The repair worked. The part couldn't be started again.",
            ),
            (
                ModuleFix {
                    skip_reason: Some(ModuleFixSkip::StopFailed),
                    ..row(None)
                },
                "The repair didn't start: the part has to stop for it, and that didn't work.",
            ),
        ] {
            assert_eq!(for_apps(&fix), said);
        }
        assert_eq!(
            changed_for_apps(),
            "The repair didn't start: the problem has changed since you agreed."
        );
        // Only a terminal can set up the question itself.
        super::super::super::ck_terminal_confirm::MISSING_HERE.set(Some(
            subc_control::operator_prompt::OperatorPrompt::no_polkit(),
        ));
        let said = for_apps(&row(Some((Refused, Some("no_presence_prompt")))));
        assert!(said.ends_with("run `ck setup operator-prompt`."), "{said}");
    }
}
