use serde::{de::DeserializeOwned, Serialize};
use subc_control::approver::{self as client, ApproverOp, ApproverRequest};
use subc_protocol::approver::*;

use super::*;
use crate::{config_store::wall_time_ms, supervise::ACCOUNT_BRIDGE};

#[cfg(test)]
pub(super) mod tests;

#[derive(Clone)]
pub(crate) enum Question {
    Pairing(ApproverPairing),
    OwnKey(String),
    StartAnew,
    PlaceAdder,
}

/// The service's own sentence after a module's question whose yes starts the list anew.
const START_ANEW_SENTENCE: &str = "Your devices can't approve here until you allow them again.";
/// The same for a question whose yes lets another computer add this one with a code.
const PLACE_ADDER_SENTENCE: &str =
    "Whoever adds it with this code can then also approve what this computer asks for.";

pub(crate) struct Confirmation {
    question: Question,
    registry: std::sync::Weak<Registry>,
    forwarding: std::sync::Weak<ForwardingTable>,
    runtime: Option<std::sync::Weak<crate::config_gate::runtime::RuntimeOwner>>,
    own_keys: OwnKeys,
    start_anew: ListYes,
    place_adder: ListYes,
}

impl Confirmation {
    /// What the service adds to the module's question: the English text, and the code by
    /// which the word lists know it.
    pub(crate) fn sentence(&self) -> Option<(&'static str, &'static str)> {
        match self.question {
            Question::StartAnew => Some((START_ANEW_SENTENCE, "note_approvers_start_anew")),
            Question::PlaceAdder => Some((PLACE_ADDER_SENTENCE, "note_approvers_place_adder")),
            Question::Pairing(_) | Question::OwnKey(_) => None,
        }
    }

    /// Save what the person confirmed. Only an interactive yes gets here, and for
    /// [`Question::StartAnew`] and [`Question::PlaceAdder`] only one that was given at this
    /// computer.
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
        let start_anew = self.start_anew.clone();
        let place_adder = self.place_adder.clone();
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
                    Question::StartAnew => {
                        // Without a list there is nothing to start anew.
                        if let Some(computer) = store.approver_computer()? {
                            start_anew.remember(computer, START_ANEW_WINDOW);
                        }
                        Ok(None)
                    }
                    Question::PlaceAdder => {
                        // Before the first take-over nobody knows yet whose list it will be.
                        if let Some(computer) = store.approver_computer()? {
                            place_adder.remember(computer, PLACE_ADDER_WINDOW);
                        }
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

/// The members of `operator.confirm` that only Connected Devices may send.
pub(crate) const CONFIRM_MEMBERS: [&str; 3] = ["approver_pairing", "approver_key", "approver_list"];

pub(super) fn names_approver(body: &[u8]) -> bool {
    serde_json::from_slice::<HashMap<String, &serde_json::value::RawValue>>(body).is_ok_and(
        |fields| {
            CONFIRM_MEMBERS
                .iter()
                .any(|name| fields.contains_key(*name))
        },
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

const START_ANEW_WINDOW: Duration = Duration::from_secs(10 * 60);
/// A code is read out or typed on another computer, which takes longer.
const PLACE_ADDER_WINDOW: Duration = Duration::from_secs(30 * 60);

/// A person's yes to one later change of the approval list, given in a question of Connected
/// Devices: the `computer` that the list belonged to at that moment, and until when the yes
/// counts, on the clock that keeps running while the computer sleeps. It is for one use and
/// never outlives this process.
#[derive(Clone, Default)]
pub(super) struct ListYes(Arc<Mutex<Option<(String, Duration)>>>);

impl ListYes {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<(String, Duration)>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn remember(&self, computer: String, window: Duration) {
        *self.lock() = Some((computer, crate::clock::monotonic_now() + window));
    }

    /// The `computer` whose list a yes that still counts is about.
    fn computer(&self) -> Option<String> {
        self.lock()
            .as_ref()
            .filter(|(_, until)| crate::clock::monotonic_now() < *until)
            .map(|(computer, _)| computer.clone())
    }

    fn clear(&self) {
        *self.lock() = None;
    }
}

/// The answer to a take-over.
struct TakenOver {
    reply: TakeOverReply,
    /// A person's remembered yes started the list anew for this take-over.
    started_anew: bool,
    /// The list's new revision, if Connected Devices sees another list than before.
    revision: Option<String>,
}

impl TakenOver {
    fn unchanged(reply: TakeOverReply) -> Self {
        Self {
            reply,
            started_anew: false,
            revision: None,
        }
    }
}

/// The list belongs to `previous`, and Connected Devices named `computer` instead.
struct NewIdentity {
    previous: String,
    computer: String,
}

fn read<T: DeserializeOwned>(frame: &Frame) -> Result<T, &'static str> {
    serde_json::from_slice(&frame.body).map_err(|_| KEY_INVALID)
}

#[derive(serde::Deserialize)]
struct Computer {
    computer: String,
}

fn refusal(code: &'static str) -> subc_protocol::ErrorBody {
    let message = match code {
        KEY_INVALID => "The approval key request is not valid.",
        COMPUTER_CHANGED => "The approval list belongs to a different computer key.",
        TAKE_OVER_FIRST => "Connected Devices must ask for the approval list first.",
        LIST_FULL => "The approval list is full.",
        STORE_UNAVAILABLE => "The approval list cannot be read or written now.",
        SENDER_NOT_ALLOWED => "This connection can't access the approval list.",
        NOT_CONFIRMED => "Nobody has confirmed at this computer that another device adds it.",
        client::REVISION_OLD => "The approval list has changed. Read the list again.",
        client::ID_UNKNOWN => "That device isn't in the approval list.",
        client::LOCAL_REQUIRED => "You can't remove this computer's approval key. The desktop app uses it to sign approvals you give here.",
        client::CANNOT_ALLOW => "A device can't approve with a key held by the vault.",
        _ => "The approval list request was refused.",
    };
    subc_protocol::ErrorBody::new(code, message)
}

fn refuse(frame: &Frame, code: &'static str) -> Result<Vec<Frame>, RouterError> {
    control_error_body_frame(frame, refusal(code)).map(|frame| vec![frame])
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
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        if frame.header.channel != 0 || !self.client_approver_owner(ctx.connection_id) {
            return Ok(vec![control_error_frame(
                &frame,
                "caller_not_authorized",
                "Only a direct connection of this computer's owner can use the approval list.",
            )?]);
        }
        if serde_json::from_slice::<client::StartAnewRequest>(&frame.body).is_ok() {
            return self.handle_start_anew(ctx, frame).await;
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
        let consent = if matches!(&request, ApproverRequest::Decide { .. }) {
            Some(self.updates.consent_lock.clone().lock_owned().await)
        } else {
            None
        };
        let store = Arc::clone(&runtime);
        let result = tokio::task::spawn_blocking(move || {
            let _consent = consent;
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
        let caller = crate::operator_confirm::approver_questions::Caller {
            ctx: ctx.clone(),
            frame: frame.clone(),
            identity: self.resolve_caller(ctx.connection_id).await,
        };
        if let Err(code) = self
            .forwarding
            .operator_confirms()
            .ask_about_waiting_key_for_caller(waiting, &self.forwarding, &self.registry, caller)
            .await
        {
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
            start_anew: self.approver_start_anew.clone(),
            place_adder: self.approver_place_adder.clone(),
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
        let consent = if matches!(op, TAKE_OVER_OP | END_OP) {
            Some(self.updates.consent_lock.clone().lock_owned().await)
        } else {
            None
        };
        let op = op.to_owned();
        let handler = self.clone();
        tokio::task::spawn_blocking(move || {
            let _consent = consent;
            if !handler.approver_sender_allowed(connection) {
                return refuse(&frame, SENDER_NOT_ALLOWED);
            }
            if matches!(op.as_str(), OFFER_OP | PLACE_OP | END_OP | READ_OP)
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
                        let now = wall_time_ms();
                        let mut result = store
                            .take_over_approvers(&frame.body, now)
                            .map(TakenOver::unchanged);
                        let named = read::<Computer>(&frame).map(|named| named.computer);
                        if let (Err(COMPUTER_CHANGED), Ok(computer)) = (&result, named) {
                            if let Some(started) =
                                handler.start_anew_with_yes(store, &frame.body, &computer, now)
                            {
                                result = started;
                            } else if handler.registry.note_approver_computer_changed(
                                ACCOUNT_BRIDGE,
                                connection,
                                computer,
                            ) {
                                let handler = handler.clone();
                                tokio::spawn(async move {
                                    handler.ask_to_reset_approver_list().await;
                                });
                            }
                        }
                        match &result {
                            Ok(_) => handler
                                .registry
                                .note_approver_take_over(ACCOUNT_BRIDGE, connection),
                            Err(COMPUTER_CHANGED) => {}
                            Err(_) => handler
                                .registry
                                .forget_approver_computer_changed(ACCOUNT_BRIDGE, connection),
                        }
                        result
                    });
                    let result = result.map(|taken_over| {
                        if taken_over.started_anew {
                            handler
                                .forwarding
                                .operator_confirms()
                                .withdraw_approver_reset_question();
                        }
                        if let Some(revision) = taken_over.revision {
                            handler
                                .forwarding
                                .send_approver_changed(&handler.registry, revision);
                        }
                        taken_over.reply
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
                                store.offer_approver_added_by(
                                    request.device,
                                    request.added_by.as_ref(),
                                    |key| handler.approver_own_keys.confirmed(key),
                                    wall_time_ms(),
                                )
                            })
                            .map(OfferReply::new)
                    }),
                ),
                PLACE_OP => reply(
                    &frame,
                    read::<PlaceRequest>(&frame).and_then(|request| {
                        let place = request.clone();
                        let revision = runtime.update_approvers(|store| {
                            if !handler
                                .registry
                                .approver_take_over_answered(ACCOUNT_BRIDGE, connection)
                            {
                                return Err(TAKE_OVER_FIRST);
                            }
                            let now = wall_time_ms();
                            let yes = handler.approver_place_adder.computer();
                            let (used, revision) = store.track_approver_change(now, |store| {
                                store.place_approver(place, yes.as_deref(), now)
                            })?;
                            // Only now: a yes must survive a list that can't be saved.
                            if used {
                                handler.approver_place_adder.clear();
                            }
                            Ok(revision)
                        })?;
                        if let Some(revision) = revision {
                            handler
                                .forwarding
                                .send_approver_changed(&handler.registry, revision);
                        }
                        Ok(request)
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

    /// Start the list anew inside a take-over that names another `computer`, if a person has
    /// said yes to that in a question of Connected Devices. `None` if there is no such yes
    /// for this list.
    fn start_anew_with_yes(
        &self,
        store: &mut crate::config_store::ConfigStore,
        take_over: &[u8],
        computer: &str,
        now_ms: u64,
    ) -> Option<Result<TakenOver, &'static str>> {
        let previous = self.approver_start_anew.computer()?;
        store
            .track_approver_change(now_ms, |store| {
                if !store.reset_approvers(&previous, computer.to_owned(), now_ms)? {
                    return Ok(None);
                }
                // The yes is used up only now: it must survive a list that can't be saved.
                self.approver_start_anew.clear();
                self.approver_place_adder.clear();
                self.approver_own_keys.clear();
                store.take_over_approvers(take_over, now_ms).map(Some)
            })
            .map(|(reply, revision)| {
                reply.map(|reply| TakenOver {
                    reply,
                    started_anew: true,
                    revision,
                })
            })
            .transpose()
    }

    /// Whether the running Connected Devices was refused the list because it belongs to
    /// another identity of this computer.
    fn approver_new_identity(&self) -> Result<Option<NewIdentity>, &'static str> {
        let Some((connection, computer)) = self.registry.approver_refused_computer(ACCOUNT_BRIDGE)
        else {
            return Ok(None);
        };
        if !self.approver_sender_allowed(connection) {
            return Ok(None);
        }
        let list = self
            .config_runtime
            .as_ref()
            .and_then(|runtime| runtime.read_approvers())
            .ok_or(STORE_UNAVAILABLE)?;
        Ok((list.computer != computer).then(|| NewIdentity {
            previous: list.computer.clone(),
            computer,
        }))
    }

    /// The service's own question after a refused take-over, once per registration.
    async fn ask_to_reset_approver_list(&self) {
        let confirms = self.forwarding.operator_confirms();
        let slot = confirms.approver_question_slot().await;
        let Ok(Some(identity)) = self.approver_new_identity() else {
            return;
        };
        if confirms.ask_to_reset_approvers(None).await.code == "confirmed" {
            let _ = self.start_approver_list_anew(identity, slot).await;
        }
    }

    /// The same question for a program of this computer's owner, in its terminal.
    async fn handle_start_anew(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let answer = |result| reply(&frame, Ok(client::StartAnewReply::new(result)));
        if self.config_runtime.is_none() {
            return refuse(&frame, STORE_UNAVAILABLE);
        }
        match self.approver_new_identity() {
            Ok(Some(_)) => {}
            Ok(None) => return answer(client::StartAnewResult::NothingToDo),
            Err(code) => return refuse(&frame, code),
        }
        let confirms = self.forwarding.operator_confirms();
        let slot = confirms.approver_question_slot().await;
        let identity = match self.approver_new_identity() {
            Ok(Some(identity)) => identity,
            Ok(None) => return answer(client::StartAnewResult::NothingToDo),
            Err(code) => return refuse(&frame, code),
        };
        let outcome = confirms
            .ask_to_reset_approvers(Some(crate::operator_confirm::approver_questions::Caller {
                ctx: ctx.clone(),
                frame: frame.clone(),
                identity: self.resolve_caller(ctx.connection_id).await,
            }))
            .await;
        if outcome.code != "confirmed" {
            return Ok(vec![outcome.frame(&frame)]);
        }
        // The caller can go away now. The restart must still follow the change of the list,
        // or Connected Devices would keep running without one.
        let handler = self.clone();
        let started =
            tokio::spawn(async move { handler.start_approver_list_anew(identity, slot).await })
                .await
                .unwrap_or_else(|_| Err(refusal(STORE_UNAVAILABLE)));
        match started {
            Ok(true) => answer(client::StartAnewResult::StartedAnew),
            Ok(false) => answer(client::StartAnewResult::NothingToDo),
            Err(error) => control_error_body_frame(&frame, error).map(|frame| vec![frame]),
        }
    }

    /// Save an empty list for the new identity after a person's yes, and restart Connected
    /// Devices so that it registers with it. `false` if the list or Connected Devices has
    /// changed since the question, so that the yes no longer fits. `slot` ends when the list
    /// is saved.
    async fn start_approver_list_anew(
        &self,
        identity: NewIdentity,
        slot: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<bool, subc_protocol::ErrorBody> {
        let runtime = self
            .config_runtime
            .clone()
            .ok_or_else(|| refusal(STORE_UNAVAILABLE))?;
        let _lifecycle = self
            .supervisor
            .lifecycle_operation(Some(ACCOUNT_BRIDGE))
            .await
            .map_err(|busy| busy.body())?;
        let module = self.supervisor.get(ACCOUNT_BRIDGE);
        let handler = self.clone();
        let consent = self.updates.consent_lock.clone().lock_owned().await;
        let started = tokio::task::spawn_blocking(move || {
            let _consent = consent;
            let (started, revision) = runtime.update_approvers(|store| {
                let Some((connection, computer)) =
                    handler.registry.approver_refused_computer(ACCOUNT_BRIDGE)
                else {
                    return Ok((false, None));
                };
                if computer != identity.computer || !handler.approver_sender_allowed(connection) {
                    return Ok((false, None));
                }
                let now = wall_time_ms();
                let (started, revision) = store.track_approver_change(now, |store| {
                    store.reset_approvers(&identity.previous, computer, now)
                })?;
                if started {
                    handler.approver_own_keys.clear();
                    handler.approver_start_anew.clear();
                    handler.approver_place_adder.clear();
                    handler
                        .registry
                        .note_approver_reset(ACCOUNT_BRIDGE, connection);
                }
                Ok((started, revision))
            })?;
            if let Some(revision) = revision {
                handler
                    .forwarding
                    .send_approver_changed(&handler.registry, revision);
            }
            Ok::<_, &'static str>(started)
        })
        .await
        .unwrap_or(Err(STORE_UNAVAILABLE))
        .map_err(refusal)?;
        drop(slot);
        if let Some(module) = module.filter(|_| started) {
            if let Err(error) = module.restart_for_module("approval list ready").await {
                tracing::warn!(target: "subc_daemon::operator_confirm", %error, "Connected Devices could not register again after the approval list was reset");
            }
        }
        Ok(started)
    }
}
