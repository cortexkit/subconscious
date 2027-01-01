use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::{timeout_at, Instant};

use super::{
    program::{Caller, Program},
    Added, Way, ASKS_AND_CONNECTS_WITHIN, CONNECTS_WITHIN,
};

#[derive(Deserialize, Serialize)]
pub(in super::super) struct Account {
    account: String,
    account_name: Option<String>,
    works_with: Vec<Computer>,
    waits_until_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    work_stays_apart: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Deserialize, Serialize)]
struct Computer {
    name: String,
    /// Tells two computers with the same name apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
    connected: bool,
}

impl Account {
    pub(in super::super) fn added(&self) -> Added {
        Added {
            account_name: None,
            by: None,
            works_with: self
                .works_with
                .iter()
                .map(|peer| (peer.name.clone(), peer.connected))
                .collect(),
            waits_until_ms: self.waits_until_ms,
            accepted: true,
            work_stays_apart: self.work_stays_apart,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(in super::super) struct Refusal {
    pub(in super::super) code: String,
    pub(in super::super) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default, skip_deserializing)]
    causes: Option<Value>,
}

impl Refusal {
    pub(in super::super) fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            causes: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Reply {
    Accepted {
        #[serde(default)]
        asks: bool,
    },
    Confirm {
        #[serde(rename = "for")]
        purpose: String,
    },
    Done(Account),
    Refused(Refusal),
    #[serde(other)]
    Other,
}

pub(in super::super) enum AcceptNotice {
    Accepted { asks: bool },
    ConfirmEarlierWork,
}

pub(in super::super) enum Acceptance {
    Done(Account),
    Refused(Refusal, i32),
}

/// Only accept's protocol members can leave this reader. The account child's
/// output, including stderr and any other account events, is never logged.
pub(in super::super) async fn accept(
    program: &Path,
    subc: Option<&Path>,
    mut notice: impl FnMut(AcceptNotice),
) -> Acceptance {
    let (send, mut replies) = tokio::sync::mpsc::unbounded_channel();
    let caller = Caller::new(program, subc);
    let read = move |line: Option<&[u8]>| {
        let Some(line) = line else { return false };
        let Ok(line) = serde_json::from_slice::<Value>(line) else {
            return true;
        };
        let causes = (line["event"] == "refused")
            .then(|| {
                cortexkit_causes::Causes::from_object(&line)
                    .map(|causes| subc_core::causes::wire(&causes))
            })
            .flatten();
        match serde_json::from_value::<Reply>(line).ok() {
            Some(reply @ (Reply::Accepted { .. } | Reply::Confirm { .. })) => {
                send.send(reply).is_ok()
            }
            Some(Reply::Refused(mut refusal)) => {
                refusal.causes = causes;
                let _ = send.send(Reply::Refused(refusal));
                false
            }
            Some(reply @ Reply::Done(_)) => {
                let _ = send.send(reply);
                false
            }
            _ => true,
        }
    };
    let Ok(mut child) = Program::start(caller.command(Way::Accept.args()), read) else {
        return unavailable(4);
    };
    let mut accepted = false;
    let mut awaits_confirm = false;
    let mut deadline = Instant::now() + CONNECTS_WITHIN;
    let reply = loop {
        match timeout_at(deadline, replies.recv()).await {
            Ok(Some(Reply::Accepted { asks })) if !accepted => {
                accepted = true;
                awaits_confirm = asks;
                if asks {
                    deadline = Instant::now() + ASKS_AND_CONNECTS_WITHIN;
                }
                notice(AcceptNotice::Accepted { asks });
            }
            Ok(Some(Reply::Confirm { purpose })) if awaits_confirm && purpose == "earlier_work" => {
                awaits_confirm = false;
                notice(AcceptNotice::ConfirmEarlierWork);
            }
            Ok(Some(reply @ (Reply::Done(_) | Reply::Refused(_)))) => break Some(reply),
            Ok(Some(_)) => {}
            _ => break None,
        }
    };
    let code = tokio::task::spawn_blocking(move || child.stop())
        .await
        .ok()
        .flatten();
    match (reply, code) {
        (Some(Reply::Done(account)), Some(0)) => Acceptance::Done(account),
        (Some(Reply::Refused(refusal)), code) => {
            Acceptance::Refused(refusal, if code == Some(3) { 3 } else { 4 })
        }
        _ if accepted => Acceptance::Refused(
            Refusal::new(
                "connection_unconfirmed",
                "This computer is added. CortexKit couldn't see yet whether it connects with your other computers. Try again.",
            ),
            4,
        ),
        (_, Some(2)) => Acceptance::Refused(
            Refusal::new(
                "account_update_required",
                "Update CortexKit account before continuing.",
            ),
            4,
        ),
        (_, Some(3)) => unavailable(3),
        _ => unavailable(4),
    }
}

fn unavailable(code: i32) -> Acceptance {
    Acceptance::Refused(
        Refusal::new(
            "account_unavailable",
            "CortexKit account could not confirm this computer. Try again.",
        ),
        code,
    )
}
