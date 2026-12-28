//! Channel-0 request and response bodies for `machine-copy/v1`.

use serde::{Deserialize, Serialize};

pub const CAPABILITY: &str = "machine-copy/v1";
pub const COPIED_COMPUTER: &str = "copied_computer";
pub const REPLACED_COMPUTER: &str = "replaced_computer";
pub const COMPUTER_NEEDS_SIGN_IN: &str = "computer_needs_sign_in";
pub const NEEDS_SIGN_IN: &str = "needs_sign_in";
/// What a person reads first on a computer that is held, in every program. The
/// service's causes and refusals say the same.
pub const COPIED_COMPUTER_SENTENCE: &str =
    "This CortexKit was copied from another computer. Say which one counts: ck machine";
pub const REPLACED_COMPUTER_SENTENCE: &str =
    "Another computer took this one's place. Say what should happen here: ck machine";
pub const COMPUTER_NEEDS_SIGN_IN_SENTENCE: &str =
    "One step is left before CortexKit runs here: sign in with ck account login --pair";
pub const MACHINE_NOT_COPIED: &str = "machine_not_copied";
pub const MACHINE_STATE_CHANGED: &str = "machine_state_changed";

open_string_enum! {
    /// What the service knows about this installation's computer.
    MachineState {
        Ok => "ok",
        Copied => "copied",
        Replaced => "replaced",
        NoSystemId => "unknown",
    }
}

impl MachineState {
    pub fn needs_sign_in(&self) -> bool {
        self.wire_name() == NEEDS_SIGN_IN
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineDecision {
    ReplacesOld,
    KeepBoth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineStep {
    Vault,
    Account,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinePending {
    pub decision: MachineDecision,
    pub at_ms: u64,
    pub step: MachineStep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineReplacement {
    pub at_ms: u64,
    pub same_key: bool,
}

/// Optional computer facts sent to local programs. The raw OS ID is never
/// shared; `system` is the installation's salted hash, not an authority.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts_again_ms: Option<u64>,
}

/// Module registration reply with additive facts. The legacy ACK and the
/// module callback still accept the original body without these members.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineHelloAck {
    #[serde(flatten)]
    pub ack: subc_protocol::ModuleHelloAckBody,
    #[serde(flatten)]
    pub machine: MachineFacts,
}

macro_rules! bodies {
    ($(
        $name:ident, $tag:ident, $constant:ident, $wire:literal {
            $($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)?
        }
    );+ $(;)?) => {$ (
        pub const $constant: &str = $wire;

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        enum $tag {
            #[serde(rename = $wire)]
            Op,
        }

        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[non_exhaustive]
        pub struct $name {
            op: $tag,
            $($(#[$attr])* pub $field: $ty,)*
        }

        impl $name {
            pub const OP: &'static str = $constant;

            pub fn new($($field: $ty),*) -> Self {
                Self {op: $tag::Op, $($field,)*}
            }
        }
    )+};
}

bodies! {
    MachineStatusRequest, StatusRequestOp, STATUS, "machine.status" {};
    MachineStatusReply, StatusReplyOp, STATUS_REPLY, "machine.status" {
        state: MachineState,
        machine_id: String,
        #[serde(flatten)]
        machine: MachineFacts,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<MachinePending>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced: Option<MachineReplacement>,
    };
    MachineBeginRequest, BeginRequestOp, BEGIN, "machine.begin" { decision: MachineDecision };
    MachineBeginReply, BeginReplyOp, BEGIN_REPLY, "machine.begin" {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<MachinePending>,
    };
    MachineFinishRequest, FinishOp, FINISH, "machine.finish" {};
    MachineDropRequest, DropOp, DROP, "machine.drop" {};
    MachineAccountToldRequest, AccountToldOp, ACCOUNT_TOLD, "machine.account_told" {
        counts_since_ms: u64,
    };
    MachineAccountToldReply, AccountToldReplyOp, ACCOUNT_TOLD_REPLY, "machine.account_told" {};
    MachineReplacedRequest, ReplacedOp, REPLACED, "machine.replaced" { at_ms: u64, same_key: bool };
    MachineReplacedReply, ReplacedReplyOp, REPLACED_REPLY, "machine.replaced" {};
}

pub type MachineFinishReply = MachineFinishRequest;
pub type MachineDropReply = MachineDropRequest;

macro_rules! defaults {
    ($($name:ident),+) => {$ (
        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }
    )+};
}

defaults!(
    MachineStatusRequest,
    MachineFinishRequest,
    MachineDropRequest,
    MachineAccountToldReply,
    MachineReplacedReply
);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn status_keeps_new_state_words_and_does_not_invent_optional_facts() {
        let body = json!({"op":"machine.status", "state":"needs_attention", "machine_id":"sample"});
        let decoded: MachineStatusReply = from_value(body.clone()).unwrap();
        assert_eq!(
            decoded.state,
            MachineState::Unknown("needs_attention".into())
        );
        assert_eq!(decoded.machine, MachineFacts::default());
        assert_eq!(to_value(decoded).unwrap(), body);
    }

    #[test]
    fn replacement_carries_an_explicit_same_key_boolean() {
        let wire = json!({"op":"machine.replaced", "at_ms":5, "same_key":false});
        assert_eq!(
            to_value(MachineReplacedRequest::new(5, false)).unwrap(),
            wire
        );
        assert_eq!(from_value::<MachineReplacedRequest>(wire).unwrap().at_ms, 5);
        assert!(
            from_value::<MachineReplacedRequest>(json!({"op":"machine.replaced", "at_ms":5}))
                .is_err()
        );
    }
}
