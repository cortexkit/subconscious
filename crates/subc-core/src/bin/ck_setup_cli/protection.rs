//! Setup's very last step: turn settings protection on. Whatever happens here,
//! CortexKit itself is installed, so this never makes setup fail.

use std::path::Path;

use subc_core::causes::{self, setup as words};
use subc_core::setup::{
    presentation::{self, SetupEvent},
    settings_protection::{turn_on, TurnOn},
};

/// `well` tells that no part of this run failed. After one that did, the next
/// complete run turns it on. Returns whether this run turned it on.
pub(super) fn finish(connection: Option<&Path>, well: bool) -> bool {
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
            line: outcome.line(),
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
    if let Some(line) = turn_on(connection).line() {
        println!("{line}");
    }
}
