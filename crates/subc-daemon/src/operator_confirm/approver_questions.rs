use super::{any_device::AnyDeviceContext, proof, *};
use crate::{
    config_store::{approvers::WaitingKey, Approvers},
    ForwardingTable, Registry,
};
use cortexkit_causes::Value;
use std::sync::Weak;
use subc_protocol::approver::{
    ApproverKind, ChangedPush, ListedState, CHANGED_V1, STORE_UNAVAILABLE, TAKE_OVER_OP,
};
use tokio::sync::watch;

type Enrollment = (String, String, Option<String>);
type Decision = Result<bool, &'static str>;
type Answer = watch::Sender<Option<Decision>>;

#[derive(Default)]
pub(super) struct Questions {
    serial: Arc<tokio::sync::Mutex<()>>,
    waiting: Mutex<HashMap<Enrollment, Weak<Answer>>>,
}

/// The request that a question about approval keys answers, and who sent it.
pub(crate) struct Caller<'a> {
    pub(crate) ctx: &'a RouteCtx,
    pub(crate) frame: &'a Frame,
    pub(crate) identity: &'a CallerIdentity,
}

impl OperatorConfirms {
    pub(crate) fn ask_about_waiting_key(
        self: &Arc<Self>,
        waiting: WaitingKey,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<Registry>,
    ) -> watch::Receiver<Option<Decision>> {
        let id = waiting.identity();
        let mut pending = self
            .approver_questions
            .waiting
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(question) = pending.get(&id).and_then(Weak::upgrade) {
            return question.subscribe();
        }
        let (answer, receiver) = watch::channel(None);
        let answer = Arc::new(answer);
        pending.insert(id.clone(), Arc::downgrade(&answer));
        let confirms = Arc::clone(self);
        let forwarding = Arc::downgrade(forwarding);
        let registry = Arc::clone(registry);
        tokio::spawn(async move {
            let _slot = confirms.approver_questions.serial.lock().await;
            let decision = confirms.ask_and_record(waiting, forwarding, registry).await;
            let mut pending = confirms
                .approver_questions
                .waiting
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            answer.send_replace(Some(decision));
            pending.remove(&id);
        });
        receiver
    }

    #[cfg(all(test, feature = "test-support", any(unix, windows)))]
    pub(crate) fn approver_question_waiters(&self, waiting: &WaitingKey) -> usize {
        self.approver_questions
            .waiting
            .lock()
            .unwrap()
            .get(&waiting.identity())
            .and_then(Weak::upgrade)
            .map_or(0, |answer| answer.receiver_count())
    }

    async fn ask_and_record(
        self: &Arc<Self>,
        waiting: WaitingKey,
        forwarding: std::sync::Weak<ForwardingTable>,
        registry: Arc<Registry>,
    ) -> Decision {
        if self
            .approver_list()
            .as_deref()
            .and_then(|list| waiting.current(list))
            != Some(&waiting.key)
        {
            return Ok(false);
        }
        let Some(forwarding) = forwarding.upgrade() else {
            return Ok(false);
        };
        let outcome = self
            .approve_approver_question(
                "approver.offer",
                waiting_question(&waiting),
                Some(AnyDeviceContext::for_approver(
                    waiting.clone(),
                    &forwarding,
                    Arc::clone(&registry),
                )),
                None,
            )
            .await;
        let allow = match outcome.presence_answer() {
            Some(subc_protocol::session::PresenceOutcome::Verified) => true,
            Some(subc_protocol::session::PresenceOutcome::Declined) => false,
            _ => return Ok(false),
        };
        let Some(store) = self
            .approver_store
            .lock()
            .ok()
            .and_then(|store| store.upgrade())
        else {
            return Err(STORE_UNAVAILABLE);
        };
        tokio::task::spawn_blocking(move || {
            let (recorded, revision) = store.update_approvers(|store| {
                store.track_approver_change(crate::config_store::wall_time_ms(), |store| {
                    store.answer_waiting_key(&waiting, allow)
                })
            })?;
            if let Some(revision) = revision {
                forwarding.send_approver_changed(&registry, revision);
            }
            Ok(recorded && allow)
        })
        .await
        .unwrap_or(Err(STORE_UNAVAILABLE))
    }

    /// Wait until no other question about approval keys is open. Hold the slot from the
    /// question until its answer is saved, and check under it whether to ask at all: the
    /// question before can have settled the matter.
    pub(crate) async fn approver_question_slot(&self) -> tokio::sync::OwnedMutexGuard<()> {
        Arc::clone(&self.approver_questions.serial)
            .lock_owned()
            .await
    }

    /// Ask whether to start the approval list anew. `caller` is the program that asked for
    /// it, whose terminal can show the question; without one, the service asks by itself.
    pub(crate) async fn ask_to_reset_approvers(
        self: &Arc<Self>,
        caller: Option<Caller<'_>>,
    ) -> Outcome {
        let question = Question::new(false, |_| {
            "This computer has a new identity in your account. Start its list of approving devices anew?".into()
        }).with_words(crate::prompt_words::service_phrase("ask_reset_approvers"));
        let operation = if caller.is_some() {
            subc_control::approver::START_ANEW
        } else {
            TAKE_OVER_OP
        };
        self.approve_approver_question(operation, question, None, caller)
            .await
    }

    /// End the question that the service asks by itself after a refused take-over, because
    /// the list was started anew in the meantime.
    pub(crate) fn withdraw_approver_reset_question(self: &Arc<Self>) {
        self.withdraw_matching(
            |request| {
                request.module_id == TAKE_OVER_OP
                    && matches!(
                        request.kind,
                        RequestKind::Privileged {
                            prompt: ClientPrompt::Approver,
                            ..
                        }
                    )
            },
            "caller_cancelled",
        );
    }

    async fn approve_approver_question(
        self: &Arc<Self>,
        operation: &'static str,
        mut question: Question,
        remote: Option<AnyDeviceContext>,
        caller: Option<Caller<'_>>,
    ) -> Outcome {
        // This question belongs to the service, not to the device or a caller's route.
        question.record = "Approval key list".into();
        if let Some(Caller {
            ctx,
            frame,
            identity,
        }) = caller
        {
            return self
                .approve_client(
                    ctx,
                    frame,
                    operation,
                    question,
                    identity.description(),
                    DeclineKey::for_caller(identity, ctx.connection_id),
                    None,
                    ClientPrompt::Approver,
                    None,
                    remote,
                )
                .await;
        }
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let ctx = RouteCtx {
            connection_id: ConnectionId::new(0),
            egress: crate::FrameSink::new(tx),
        };
        let frame = Frame::build(
            subc_protocol::FrameType::Request,
            crate::control::control_flags(),
            0,
            0,
            0,
            Vec::new(),
        )
        .expect("service question has no wire body");
        self.approve_client(
            &ctx,
            &frame,
            operation,
            question,
            crate::cortexkit_modules::SERVICE_DISPLAY_NAME.into(),
            DeclineKey::Connection(ctx.connection_id),
            None,
            ClientPrompt::Approver,
            None,
            remote,
        )
        .await
    }
}

impl ForwardingTable {
    pub(crate) fn send_approver_changed(&self, registry: &Registry, revision: String) {
        use crate::supervise::ACCOUNT_BRIDGE;

        let lists_it = |registration: &crate::registry::ModuleRegistration| {
            registration.control_ops.iter().any(|op| op == CHANGED_V1)
        };
        let Some(connection) = super::phone::ready_connected_devices(registry, lists_it) else {
            return;
        };
        let Ok(Some(registration)) = registry.get_module(ACCOUNT_BRIDGE) else {
            return;
        };
        if registration.connection_id != connection {
            return;
        }
        let Ok(Some(sink)) = self.config_delivery_sink(ACCOUNT_BRIDGE, connection) else {
            return;
        };
        if sink.egress_terminal() {
            return;
        }
        let Ok(body) = serde_json::to_vec(&ChangedPush::new(revision)) else {
            return;
        };
        if let Ok(frame) = Frame::build_with_version(
            registration.negotiated_ver,
            subc_protocol::FrameType::Push,
            crate::control::control_flags(),
            0,
            0,
            0,
            body,
        ) {
            // A missed notice must not delay a decision. The module can read again.
            let _ = sink.try_send(frame);
        }
    }
}

pub(crate) async fn allowed(answer: watch::Receiver<Option<Decision>>) -> bool {
    settled(answer).await == Ok(true)
}

pub(crate) async fn settled(mut answer: watch::Receiver<Option<Decision>>) -> Decision {
    let result = answer
        .wait_for(Option::is_some)
        .await
        .map_err(|_| STORE_UNAVAILABLE)?;
    result.expect("the decision is settled")
}

fn waiting_question(waiting: &WaitingKey) -> Question {
    let name: String = waiting
        .key
        .name
        .as_deref()
        .unwrap_or("New device")
        .chars()
        .filter(|&ch| !subc_config::safety_line_forbidden(ch))
        .take(40)
        .collect();
    let name = name.replace(['“', '”'], "'");
    let name = if name.trim().is_empty() {
        "New device"
    } else {
        name.trim()
    };
    // The words of other languages choose by the code, which therefore has no spaces.
    let (code, kind) = match waiting.key.kind {
        ApproverKind::Phone => ("phone", "phone"),
        ApproverKind::PairedDesktop => ("paired_computer", "paired computer"),
        _ => ("this_computer", "this computer"),
    };
    let fingerprint = &waiting.fingerprint[..8];
    let words = crate::prompt_words::service_phrase("ask_approver_device").map(|phrase| {
        phrase
            .with_value("device", Value::quote(name))
            .with_value("kind", Value::choice(code))
            .with_value("fingerprint", Value::name(fingerprint))
    });
    Question::new(false, |_| {
        format!("Allow “{name}” ({kind}, {fingerprint}) to approve on this computer? If you did not expect this, don’t approve it.")
    }).with_words(words)
}

pub(super) fn taken_devices(
    list: &Approvers,
    waiting: &WaitingKey,
) -> std::collections::BTreeSet<String> {
    if waiting.current(list) != Some(&waiting.key) {
        return Default::default();
    }
    list.keys
        .values()
        .filter(|key| {
            key.state == ListedState::Taken
                && key.kind.is_paired_device()
                && key.device_key != waiting.key.device_key
        })
        .filter_map(|key| proof::device_fingerprint(key.device_key.as_deref()))
        .collect()
}
