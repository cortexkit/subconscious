//! A computer whose CortexKit was copied from another one, or that another
//! computer has replaced. The service starts no module there until the person
//! has answered. Every command says so first, with the same line.

pub mod vault;

use std::{io, path::Path, time::Duration};

use cortexkit_causes::{Cause, Group};
use serde_json::Value;
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::machine::{
    MachineState, COMPUTER_NEEDS_SIGN_IN, COMPUTER_NEEDS_SIGN_IN_SENTENCE, COPIED_COMPUTER,
    COPIED_COMPUTER_SENTENCE, REPLACED_COMPUTER, REPLACED_COMPUTER_SENTENCE,
};

/// How long a command waits to hear whether this computer is held.
const LOOK: Duration = Duration::from_secs(5);
pub const UNKNOWN_COMPUTER: &str =
    "CortexKit can't tell whether this computer was copied or replaced.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    Copied,
    Replaced,
    NeedsSignIn,
}

impl Held {
    pub fn from_state(state: &MachineState) -> Option<Self> {
        match state {
            MachineState::Copied => Some(Self::Copied),
            MachineState::Replaced => Some(Self::Replaced),
            state if state.needs_sign_in() => Some(Self::NeedsSignIn),
            _ => None,
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            COPIED_COMPUTER => Some(Self::Copied),
            REPLACED_COMPUTER => Some(Self::Replaced),
            COMPUTER_NEEDS_SIGN_IN => Some(Self::NeedsSignIn),
            _ => None,
        }
    }

    /// Reads the computer hold from any module it stops.
    pub fn in_list(modules: &[Value]) -> Option<Self> {
        modules
            .iter()
            .find_map(|module| Self::from_code(module["stopped"]["code"].as_str()?))
    }

    pub fn in_entries(modules: &[subc_control::SupervisorEntry]) -> Option<Self> {
        modules.iter().find_map(Self::of_entry)
    }

    pub fn of_entry(module: &subc_control::SupervisorEntry) -> Option<Self> {
        Self::from_code(&module.stopped.as_ref()?.code)
    }

    /// From a refusal of the service. A route names the reason in its detail.
    pub fn in_refusal(error: &subc_protocol::ErrorBody) -> Option<Self> {
        Self::from_code(&error.code)
            .or_else(|| Self::from_code(error.detail.as_ref()?["reason"].as_str()?))
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Copied => COPIED_COMPUTER,
            Self::Replaced => REPLACED_COMPUTER,
            Self::NeedsSignIn => COMPUTER_NEEDS_SIGN_IN,
        }
    }

    /// The one line that says what the person needs to do next.
    pub fn line(self) -> &'static str {
        match self {
            Self::Copied => COPIED_COMPUTER_SENTENCE,
            Self::Replaced => REPLACED_COMPUTER_SENTENCE,
            Self::NeedsSignIn => COMPUTER_NEEDS_SIGN_IN_SENTENCE,
        }
    }

    pub fn command(self) -> &'static str {
        match self {
            Self::Copied | Self::Replaced => "ck machine",
            Self::NeedsSignIn => "ck account login --pair",
        }
    }

    /// The service's own cause.
    pub fn cause(self) -> Cause {
        Cause::new(self.code(), Group::OTHER).with_module("subc")
    }
}

/// Asks the running service, or checks the data folder if it cannot answer.
/// `None` also covers a folder whose state cannot be determined.
pub async fn look(connection: Option<&Path>) -> Option<Held> {
    look_inner(connection, false).await.ok().flatten()
}

/// Also report an unreadable local state, so callers don't act as if it were safe.
pub async fn look_checked(connection: Option<&Path>) -> io::Result<Option<Held>> {
    look_inner(connection, true).await
}

async fn look_inner(connection: Option<&Path>, checked: bool) -> io::Result<Option<Held>> {
    let ask = async {
        let found = subc_transport::connection_file::discover(connection).ok()?;
        let service = SubcConsumer::connect(&found.path, ConsumerOptions::default())
            .await
            .ok()?;
        Some(service.machine_status().await.ok()?.state)
    };
    let served = tokio::time::timeout(LOOK, ask).await.ok().flatten();
    let held = served.as_ref().and_then(Held::from_state);
    if held.is_some() || (!checked && served.is_some()) {
        return Ok(held);
    }
    let path = subc_daemon::machine_id::default_machine_id_path().map_err(io::Error::other)?;
    let data_dir = path.parent().expect("machine id path has a data folder");
    // The running service can continue after logging an unreadable file; a
    // command that acts on the identity needs to distinguish that from unheld.
    let stored = subc_daemon::machine_copy_state(data_dir)?;
    Ok(served
        .is_none()
        .then(|| Held::from_state(&stored))
        .flatten())
}

/// [`look`] for a thread that may block.
pub(crate) fn look_blocking(connection: Option<&Path>) -> Option<Held> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(look(connection))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The service publishes the same sentences in its cause list.
    #[test]
    fn the_line_is_the_services_own() {
        let causes: Value =
            serde_json::from_str(include_str!("../../../subc-daemon/causes-subc.json")).unwrap();
        for held in [Held::Copied, Held::Replaced, Held::NeedsSignIn] {
            let row = causes["causes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["code"] == held.code())
                .unwrap();
            assert_eq!(row["about"], held.line());
            assert_eq!(row["group"], held.cause().group.as_str());
            // On a replaced computer nothing is left to do, so its line names no command.
            assert_eq!(held.line().contains(held.command()), held != Held::Replaced);
        }
    }

    #[test]
    fn a_route_names_the_hold_in_its_detail() {
        let refusal = |body: Value| serde_json::from_value(body).unwrap();
        assert_eq!(
            Held::in_refusal(&refusal(json!({"code":"copied_computer","message":""}))),
            Some(Held::Copied)
        );
        assert_eq!(
            Held::in_refusal(&refusal(json!({"code":"target_unavailable","message":"",
                "detail":{"reason":"replaced_computer"}}))),
            Some(Held::Replaced)
        );
        assert_eq!(
            Held::in_refusal(&refusal(json!({"code":"target_unavailable","message":"",
                "detail":{"reason":"stopped"}}))),
            None
        );
    }

    #[test]
    fn only_computer_holds_count_in_a_list() {
        let list = |code: &str| [json!({"module_id":"a"}), json!({"stopped":{"code":code}})];
        assert_eq!(Held::in_list(&list("copied_computer")), Some(Held::Copied));
        assert_eq!(
            Held::in_list(&list("replaced_computer")),
            Some(Held::Replaced)
        );
        assert_eq!(Held::in_list(&list("restoring")), None);
        assert_eq!(
            Held::in_list(&list("computer_needs_sign_in")),
            Some(Held::NeedsSignIn)
        );
    }
}
