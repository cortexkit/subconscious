//! Setup's very last step: turn settings protection on. Whatever happens here,
//! CortexKit itself is installed, so this never makes setup fail.

use std::path::Path;

use subc_core::setup::{
    presentation::{self, SetupEvent},
    settings_protection::{turn_on, TurnOn},
};

/// `well` tells that no part of this run failed. After one that did, the next
/// complete run turns it on.
pub(super) fn finish(connection: Option<&Path>, well: bool) {
    if !well {
        presentation::log(
            "Settings protection wasn't looked at, because a part of this run isn't finished.",
        );
        return;
    }
    let outcome = turn_on(connection);
    if let TurnOn::Failed(error) = &outcome {
        presentation::log(format!("could not turn settings protection on: {error}"));
    }
    if let Some((on, reason)) = outcome.state() {
        presentation::emit(SetupEvent::SettingsProtection {
            on,
            reason,
            line: outcome.line(),
        });
    }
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
