//! Setup's very last step: turn settings protection on. Whatever happens here,
//! CortexKit itself is installed, so this never makes setup fail.

use std::path::Path;

use subc_core::causes::{self, setup as words};
use subc_core::setup::{
    presentation::{self, SetupEvent},
    settings_protection::{turn_on, TurnOn, WHERE},
};

const IN_A_TERMINAL: &str = "Turn it on with ck config protect on.";

/// `well` tells that no part of this run failed. After one that did, the next
/// complete run turns it on. Returns whether this run turned it on. `alfonso` tells
/// whether the person can be sent to the app.
pub(super) fn finish(connection: Option<&Path>, well: bool, alfonso: bool) -> bool {
    if !well {
        presentation::log(
            "Settings protection wasn't looked at, because a part of this run isn't finished.",
        );
        return false;
    }
    let outcome = turn_on(connection);
    presentation::log(outcome.for_log());
    if let Some((on, reason)) = outcome.state() {
        let event = SetupEvent::SettingsProtection {
            on,
            reason,
            line: line(&outcome, alfonso),
        };
        let definition = match &outcome {
            TurnOn::TurnedOff => Some(words::PROTECTION_TURNED_OFF),
            TurnOn::NotStandard(_) => Some(words::PROTECTION_NEEDS_REVIEW),
            TurnOn::NobodyToAsk(_) => Some(words::PROTECTION_CANNOT_CONFIRM),
            TurnOn::Failed(_) => Some(words::PROTECTION_NOT_ENABLED),
            TurnOn::TurnedOn | TurnOn::AlreadyOn | TurnOn::Unknown => None,
        };
        if let Some(definition) = definition {
            presentation::emit_with_causes(event, causes::one(causes::new(definition)));
        } else {
            presentation::emit(event);
        }
    }
    outcome == TurnOn::TurnedOn
}

/// After `ck setup operator-prompt`: somebody can be asked now, and that may
/// have been the only thing missing.
pub(super) fn after_operator_prompt(connection: Option<&Path>) {
    if subc_core::setup::operator_prompt::missing().is_some() {
        return;
    }
    if let Some(line) = line(&turn_on(connection), presentation::alfonso_is_installed()) {
        println!("{line}");
    }
}

fn line(outcome: &TurnOn, alfonso: bool) -> Option<String> {
    let line = outcome.line()?;
    Some(if alfonso {
        line
    } else {
        line.replace(WHERE, IN_A_TERMINAL)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_alfonso_settings_protection_names_the_command() {
        let by_hand = TurnOn::NotStandard(vec!["Usage Limits starts with another option.".into()]);
        assert_eq!(
            line(&by_hand, false).unwrap(),
            "Settings protection is off. Turn it on with ck config protect on. Usage Limits starts with another option."
        );
        assert_eq!(
            line(&by_hand, true).unwrap(),
            "Settings protection is off. Turn it on in Alfonso: Settings, Settings protection. Usage Limits starts with another option."
        );
        let failed = TurnOn::Failed("the service was busy".into());
        assert_eq!(
            line(&failed, false).unwrap(),
            "Settings protection is off. Turn it on with ck config protect on."
        );
        for outcome in [
            TurnOn::TurnedOn,
            TurnOn::AlreadyOn,
            TurnOn::TurnedOff,
            TurnOn::NobodyToAsk("Set it up with `ck setup operator-prompt`.".into()),
            TurnOn::Unknown,
        ] {
            assert!(
                line(&outcome, false).is_none_or(|line| !line.contains("Alfonso")),
                "{outcome:?}"
            );
        }
    }
}
