use serde::{de::DeserializeOwned, Serialize};
use subc_control::approver::{self as client, ApproverOp, ApproverRequest};
use subc_protocol::approver::*;

use super::*;
use crate::{config_store::wall_time_ms, supervise::ACCOUNT_BRIDGE};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) enum Question {
    Pairing(ApproverPairing),
    OwnKey(String),
}

pub(crate) struct Confirmation {
    question: Question,
    registry: std::sync::Weak<Registry>,
    forwarding: std::sync::Weak<ForwardingTable>,
    runtime: Option<std::sync::Weak<crate::config_gate::runtime::RuntimeOwner>>,
    own_keys: OwnKeys,
}

impl Confirmation {
    pub(crate) async fn record(&self, connection: ConnectionId) -> Result<(), &'static str> {
        // The sender was verified before the prompt. A registration that was
        // replaced while the person answered cannot finish the question.
        let registry = self.registry.upgrade().ok_or(SENDER_NOT_ALLOWED)?;
        let runtime = self
            .runtime
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or(STORE_UNAVAILABLE)?;
        let question = self.question.clone();
        let own_keys = self.own_keys.clone();
        let forwarding = self.forwarding.clone();
        tokio::task::spawn_blocking(move || {
            let revision = runtime.update_approvers(|store| {
                if !registry
                    .get_module(ACCOUNT_BRIDGE)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.connection_id == connection)
                    || registry.approver_registration_needs_restart(ACCOUNT_BRIDGE, connection)
                {
                    return Err(SENDER_NOT_ALLOWED);
                }
                match question {
                    Question::Pairing(pairing) => {
                        let now = wall_time_ms();
                        store
                            .track_approver_change(now, |store| {
                                store.confirm_approver_pairing(pairing, now)
                            })
                            .map(|((), revision)| revision)
                    }
                    Question::OwnKey(fingerprint) => {
                        own_keys.remember(fingerprint);
                        Ok(None)
                    }
                }
            })?;
            if let (Some(forwarding), Some(revision)) = (forwarding.upgrade(), revision) {
                forwarding.send_approver_changed(&registry, revision);
            }
            Ok(())
        })
        .await
        .map_err(|_| STORE_UNAVAILABLE)?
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

    fn clear(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
}

fn read<T: DeserializeOwned>(frame: &Frame) -> Result<T, &'static str> {
    serde_json::from_slice(&frame.body).map_err(|_| KEY_INVALID)
}

#[derive(serde::Deserialize)]
struct Computer {
    computer: String,
}

fn refuse(frame: &Frame, code: &'static str) -> Result<Vec<Frame>, RouterError> {
    let message = match code {
        KEY_INVALID => "The approval key request is not valid.",
        COMPUTER_CHANGED => "The approval list belongs to a different computer key.",
        TAKE_OVER_FIRST => "Connected Devices must ask for the approval list first.",
        LIST_FULL => "The approval list is full.",
        STORE_UNAVAILABLE => "The approval list cannot be read or written now.",
        SENDER_NOT_ALLOWED => "This connection can't access the approval list.",
        client::REVISION_OLD => "The approval list has changed. Read the list again.",
        client::ID_UNKNOWN => "That device isn't in the approval list.",
        client::LOCAL_REQUIRED => "You can't remove this computer's approval key. The desktop app uses it to sign approvals you give here.",
        client::CANNOT_ALLOW => "A device can't approve with a key held by the vault.",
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
    fn client_approver_owner(&self, connection: ConnectionId) -> bool {
        let local = self
            .local_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&connection);
        local
            && self.config_owner_connection(connection)
            && self.claims.binding(connection).is_none()
            && self.supervisor.registration_spawn(connection).is_none()
            && self
                .registry
                .module_id_for_connection(connection)
                .is_ok_and(|id| id.is_none())
    }

    pub(super) async fn handle_client_approver(
        &self,
        connection: ConnectionId,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        if frame.header.channel != 0 || !self.client_approver_owner(connection) {
            return Ok(vec![control_error_frame(
                &frame,
                "caller_not_authorized",
                "Only a direct connection of this computer's owner can use the approval list.",
            )?]);
        }
        let Ok(request) = serde_json::from_slice::<ApproverRequest>(&frame.body) else {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "The approval list request is not valid.",
            )?]);
        };
        let Some(runtime) = self.config_runtime.clone() else {
            return refuse(&frame, STORE_UNAVAILABLE);
        };
        let store = Arc::clone(&runtime);
        let result = tokio::task::spawn_blocking(move || {
            store.update_approvers(|store| match request {
                ApproverRequest::List {} => store.list_approvers(ApproverOp::List).map(|list| {
                    crate::config_store::approvers::ClientDecision {
                        list,
                        waiting: None,
                        changed: None,
                    }
                }),
                ApproverRequest::Decide {
                    id,
                    allow,
                    revision,
                } => store.decide_approver(&id, allow, &revision),
            })
        })
        .await
        .unwrap_or(Err(STORE_UNAVAILABLE));
        let decision = match result {
            Ok(decision) => decision,
            Err(code) => return refuse(&frame, code),
        };
        if let Some(revision) = decision.changed {
            self.forwarding
                .send_approver_changed(&self.registry, revision);
        }
        let Some(waiting) = decision.waiting else {
            return reply(&frame, Ok(decision.list));
        };
        let answer = self.forwarding.operator_confirms().ask_about_waiting_key(
            waiting,
            &self.forwarding,
            &self.registry,
        );
        if let Err(code) = crate::operator_confirm::approver_questions::settled(answer).await {
            return refuse(&frame, code);
        }
        reply(
            &frame,
            tokio::task::spawn_blocking(move || {
                runtime.update_approvers(|store| store.list_approvers(ApproverOp::Decide))
            })
            .await
            .unwrap_or(Err(STORE_UNAVAILABLE)),
        )
    }

    pub(crate) fn approver_confirmation(&self, question: Question) -> Confirmation {
        Confirmation {
            question,
            registry: Arc::downgrade(&self.registry),
            forwarding: Arc::downgrade(&self.forwarding),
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
            if matches!(op.as_str(), OFFER_OP | END_OP | READ_OP)
                && !handler
                    .registry
                    .approver_take_over_answered(ACCOUNT_BRIDGE, connection)
            {
                return refuse(&frame, TAKE_OVER_FIRST);
            }
            match op.as_str() {
                TAKE_OVER_OP => {
                    let result = runtime.update_approvers(|store| {
                        if handler
                            .registry
                            .approver_registration_needs_restart(ACCOUNT_BRIDGE, connection)
                        {
                            return Err(COMPUTER_CHANGED);
                        }
                        let result = store.take_over_approvers(&frame.body, wall_time_ms());
                        if result == Err(COMPUTER_CHANGED)
                            && handler
                                .registry
                                .note_approver_computer_changed(ACCOUNT_BRIDGE, connection)
                        {
                            if let Ok(Computer { computer }) = read(&frame) {
                                let handler = handler.clone();
                                tokio::spawn(async move {
                                    handler
                                        .ask_to_reset_approver_list(connection, computer)
                                        .await
                                });
                            }
                        }
                        if result.is_ok() {
                            handler
                                .registry
                                .note_approver_take_over(ACCOUNT_BRIDGE, connection);
                        }
                        result
                    });
                    reply(&frame, result)
                }
                OFFER_OP => reply(
                    &frame,
                    read::<OfferRequest>(&frame).and_then(|request| {
                        runtime
                            .update_approvers(|store| {
                                if !handler
                                    .registry
                                    .approver_take_over_answered(ACCOUNT_BRIDGE, connection)
                                {
                                    return Err(TAKE_OVER_FIRST);
                                }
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
                            .update_approvers(|store| {
                                if !handler
                                    .registry
                                    .approver_take_over_answered(ACCOUNT_BRIDGE, connection)
                                {
                                    return Err(TAKE_OVER_FIRST);
                                }
                                store.end_approver(request.what)
                            })
                            .map(EndReply::new)
                    }),
                ),
                READ_OP => reply(
                    &frame,
                    read::<ReadRequest>(&frame).and_then(|_| {
                        runtime.update_approvers(|store| {
                            if !handler
                                .registry
                                .approver_take_over_answered(ACCOUNT_BRIDGE, connection)
                            {
                                return Err(TAKE_OVER_FIRST);
                            }
                            store.read_approver_view(wall_time_ms())
                        })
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

    async fn ask_to_reset_approver_list(&self, connection: ConnectionId, computer: String) {
        let Some(runtime) = self.config_runtime.clone() else {
            return;
        };
        let Some(previous) = runtime
            .read_approvers()
            .map(|list| list.computer.clone())
            .filter(|old| *old != computer)
        else {
            return;
        };
        if !self
            .forwarding
            .operator_confirms()
            .ask_to_reset_approvers()
            .await
        {
            return;
        }
        let Ok(_lifecycle) = self
            .supervisor
            .lifecycle_operation(Some(ACCOUNT_BRIDGE))
            .await
        else {
            return;
        };
        let Some(module) = self.supervisor.get(ACCOUNT_BRIDGE) else {
            return;
        };
        let handler = self.clone();
        let reset = tokio::task::spawn_blocking(move || {
            let (reset, revision) = runtime.update_approvers(|store| {
                if !handler.approver_sender_allowed(connection) {
                    return Err(SENDER_NOT_ALLOWED);
                }
                let now = wall_time_ms();
                let (reset, revision) = store.track_approver_change(now, |store| {
                    store.reset_approvers(&previous, computer, now)
                })?;
                if reset {
                    handler.approver_own_keys.clear();
                    handler
                        .registry
                        .note_approver_reset(ACCOUNT_BRIDGE, connection);
                }
                Ok((reset, revision))
            })?;
            if let Some(revision) = revision {
                handler
                    .forwarding
                    .send_approver_changed(&handler.registry, revision);
            }
            Ok::<_, &'static str>(reset)
        })
        .await;
        if matches!(reset, Ok(Ok(true))) {
            if let Err(error) = module.restart_for_module("approval list ready").await {
                tracing::warn!(target: "subc_daemon::operator_confirm", %error, "Connected Devices could not register again after the approval list was reset");
            }
        }
    }
}
