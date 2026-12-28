use serde::{de::DeserializeOwned, Serialize};
use subc_protocol::approver::*;

use super::*;
use crate::{config_store::wall_time_ms, supervise::ACCOUNT_BRIDGE};

#[cfg(test)]
mod tests;

pub(crate) enum Question {
    Pairing(ApproverPairing),
    OwnKey(String),
}

pub(crate) struct Confirmation {
    question: Question,
    registry: std::sync::Weak<Registry>,
    runtime: Option<std::sync::Weak<crate::config_gate::runtime::RuntimeOwner>>,
    own_keys: OwnKeys,
}

impl Confirmation {
    pub(crate) async fn record(&self, connection: ConnectionId) -> Result<(), &'static str> {
        // The sender was verified before the prompt. A registration that was
        // replaced while the person answered cannot finish the question.
        if !self.registry.upgrade().is_some_and(|registry| {
            registry
                .get_module(ACCOUNT_BRIDGE)
                .ok()
                .flatten()
                .is_some_and(|registration| registration.connection_id == connection)
        }) {
            return Err(SENDER_NOT_ALLOWED);
        }
        match &self.question {
            Question::Pairing(pairing) => {
                let runtime = self
                    .runtime
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .ok_or(STORE_UNAVAILABLE)?;
                let pairing = pairing.clone();
                tokio::task::spawn_blocking(move || {
                    runtime.update_approvers(|store| {
                        store.confirm_approver_pairing(pairing, wall_time_ms())
                    })
                })
                .await
                .map_err(|_| STORE_UNAVAILABLE)?
            }
            Question::OwnKey(fingerprint) => {
                self.own_keys.remember(fingerprint.clone());
                Ok(())
            }
        }
    }
}

const OWN_KEY_WINDOW: Duration = Duration::from_secs(10 * 60);

pub(super) fn names_approver(body: &[u8]) -> bool {
    serde_json::from_slice::<HashMap<String, &serde_json::value::RawValue>>(body).is_ok_and(
        |fields| fields.contains_key("approver_pairing") || fields.contains_key("approver_key"),
    )
}

#[derive(Clone, Default)]
pub(super) struct OwnKeys(Arc<Mutex<HashMap<String, StdInstant>>>);

impl OwnKeys {
    fn remember(&self, fingerprint: String) {
        let now = StdInstant::now();
        let mut keys = self.0.lock().unwrap_or_else(|p| p.into_inner());
        keys.retain(|_, expiry| now < *expiry);
        keys.insert(fingerprint, now + OWN_KEY_WINDOW);
    }

    fn confirmed(&self, fingerprint: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(fingerprint)
            .is_some_and(|expiry| StdInstant::now() < *expiry)
    }
}

fn read<T: DeserializeOwned>(frame: &Frame) -> Result<T, &'static str> {
    serde_json::from_slice(&frame.body).map_err(|_| KEY_INVALID)
}

fn refuse(frame: &Frame, code: &'static str) -> Result<Vec<Frame>, RouterError> {
    let message = match code {
        KEY_INVALID => "The approval key request is not valid.",
        COMPUTER_CHANGED => "The approval list belongs to a different computer key.",
        TAKE_OVER_FIRST => "Connected Devices must ask for the approval list first.",
        LIST_FULL => "The approval list is full.",
        STORE_UNAVAILABLE => "The approval list cannot be read or written now.",
        SENDER_NOT_ALLOWED => "This connection can't change the approval list.",
        _ => "The approval list request was refused.",
    };
    control_error_frame(frame, code, message).map(|frame| vec![frame])
}

fn reply<T: Serialize>(
    frame: &Frame,
    result: Result<T, &'static str>,
) -> Result<Vec<Frame>, RouterError> {
    match result {
        Ok(body) => {
            control_response_body_frame(frame, &body, "approver reply").map(|frame| vec![frame])
        }
        Err(code) => refuse(frame, code),
    }
}

impl ControlHandler {
    pub(crate) fn approver_confirmation(&self, question: Question) -> Confirmation {
        Confirmation {
            question,
            registry: Arc::downgrade(&self.registry),
            runtime: self.config_runtime.as_ref().map(Arc::downgrade),
            own_keys: self.approver_own_keys.clone(),
        }
    }

    pub(crate) fn approver_sender_allowed(&self, connection: ConnectionId) -> bool {
        self.reserved_module_launched(ACCOUNT_BRIDGE, connection)
    }

    pub(super) async fn handle_approver(
        &self,
        connection: ConnectionId,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        if !self.approver_sender_allowed(connection) {
            return refuse(&frame, SENDER_NOT_ALLOWED);
        }
        let Some(runtime) = self.config_runtime.clone() else {
            return refuse(&frame, STORE_UNAVAILABLE);
        };
        let op = op.to_owned();
        let handler = self.clone();
        tokio::task::spawn_blocking(move || {
            if !handler.approver_sender_allowed(connection) {
                return refuse(&frame, SENDER_NOT_ALLOWED);
            }
            if matches!(op.as_str(), OFFER_OP | END_OP)
                && !handler
                    .registry
                    .approver_take_over_answered(ACCOUNT_BRIDGE, connection)
            {
                return refuse(&frame, TAKE_OVER_FIRST);
            }
            match op.as_str() {
                TAKE_OVER_OP => {
                    let result = runtime.update_approvers(|store| {
                        store.take_over_approvers(&frame.body, wall_time_ms())
                    });
                    if let Ok(body) = result {
                        let response =
                            control_response_body_frame(&frame, &body, "take-over reply")?;
                        handler
                            .registry
                            .note_approver_take_over(ACCOUNT_BRIDGE, connection);
                        Ok(vec![response])
                    } else {
                        reply(&frame, result)
                    }
                }
                OFFER_OP => reply(
                    &frame,
                    read::<OfferRequest>(&frame).and_then(|request| {
                        runtime
                            .update_approvers(|store| {
                                store.offer_approver(
                                    request.device,
                                    |key| handler.approver_own_keys.confirmed(key),
                                    wall_time_ms(),
                                )
                            })
                            .map(OfferReply::new)
                    }),
                ),
                END_OP => reply(
                    &frame,
                    read::<EndRequest>(&frame).and_then(|request| {
                        runtime
                            .update_approvers(|store| store.end_approver(request.what))
                            .map(EndReply::new)
                    }),
                ),
                ANNOUNCED_OP => reply(
                    &frame,
                    read::<AnnouncedRequest>(&frame).and_then(|request| {
                        runtime.update_approvers(|store| {
                            store.approver_notice_announced(&request.id)
                        })?;
                        Ok(request)
                    }),
                ),
                _ => unreachable!("dispatched only for approver operations"),
            }
        })
        .await
        .map_err(|error| RouterError::backend(0, 0, error.to_string()))?
    }
}
