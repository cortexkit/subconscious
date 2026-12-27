//! A computer whose CortexKit was copied from another one, or that another
//! computer has replaced. The service starts no module there until the person
//! has answered. Every command says so first, with the same line.

pub mod vault;

use std::{path::Path, time::Duration};

use cortexkit_causes::{Cause, Group};
use serde_json::Value;
use subc_client_rs::{ConsumerOptions, SubcConsumer};
use subc_control::machine::{
    MachineState, COPIED_COMPUTER, COPIED_COMPUTER_SENTENCE, REPLACED_COMPUTER,
    REPLACED_COMPUTER_SENTENCE,
};

/// How long a command waits to hear whether this computer is held.
const LOOK: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    Copied,
    Replaced,
}

impl Held {
    pub fn from_state(state: &MachineState) -> Option<Self> {
        match state {
            MachineState::Copied => Some(Self::Copied),
            MachineState::Replaced => Some(Self::Replaced),
            _ => None,
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            COPIED_COMPUTER => Some(Self::Copied),
            REPLACED_COMPUTER => Some(Self::Replaced),
            _ => None,
        }
    }

    /// Reads it from the module list as `ck` got it: a held computer names the
    /// same reason at every module.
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
        }
    }

    /// The one line that says it and names `ck machine`.
    pub fn line(self) -> &'static str {
        match self {
            Self::Copied => COPIED_COMPUTER_SENTENCE,
            Self::Replaced => REPLACED_COMPUTER_SENTENCE,
        }
    }

    /// The service's own cause.
    pub fn cause(self) -> Cause {
        Cause::new(self.code(), Group::OTHER).with_module("subc")
    }
}

/// Asks the running service. `None` when the computer isn't held, and also when
/// nobody can say: the service doesn't run, or it is older than this question.
pub async fn look(connection: Option<&Path>) -> Option<Held> {
    let ask = async {
        let found = subc_transport::connection_file::discover(connection).ok()?;
        let service = SubcConsumer::connect(&found.path, ConsumerOptions::default())
            .await
            .ok()?;
        Held::from_state(&service.machine_status().await.ok()?.state)
    };
    tokio::time::timeout(LOOK, ask).await.ok().flatten()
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

    /// The service has its own copy of both sentences.
    #[test]
    fn the_line_is_the_services_own() {
        let causes: Value =
            serde_json::from_str(include_str!("../../../subc-daemon/causes-subc.json")).unwrap();
        for held in [Held::Copied, Held::Replaced] {
            let row = causes["causes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["code"] == held.code())
                .unwrap();
            assert_eq!(row["about"], held.line());
            assert_eq!(row["group"], held.cause().group.as_str());
            assert!(held.line().contains("ck machine"));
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
    fn only_the_two_holds_count_in_a_list() {
        let list = |code: &str| [json!({"module_id":"a"}), json!({"stopped":{"code":code}})];
        assert_eq!(Held::in_list(&list("copied_computer")), Some(Held::Copied));
        assert_eq!(
            Held::in_list(&list("replaced_computer")),
            Some(Held::Replaced)
        );
        assert_eq!(Held::in_list(&list("restoring")), None);
    }
}
