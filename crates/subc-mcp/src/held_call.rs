//! Module questions for MCP hosts on protocol 2026-07-28 or later.
//!
//! That revision forbids server-to-client requests, so the reverse-request
//! relay older hosts get (the gateway sends the host an `elicitation/create`
//! request of its own) is not available. Instead, when a module asks a
//! question while it handles a tools/call, the gateway answers that tools/call
//! with the question in the `inputRequests` form of MCP multi round-trip
//! requests (MRTR) and an opaque `requestState`, and keeps the module's call
//! open: the call is "held". The
//! host asks the person, then repeats the tools/call with `inputResponses` and
//! the same `requestState`. The gateway passes the answer to the module and
//! goes on waiting for the module's result, which answers the repeated call.
//!
//! The module never notices the difference: its reverse request is answered
//! under its own corr, exactly as the relay answers it for older hosts.

use super::{conversation_routes::RouteUse, *};
use tokio::sync::oneshot;

/// Key under which a call's first question appears in `inputRequests`. The
/// later ones have their number behind it: a call carries one question at a
/// time, but an answer can arrive after its question was withdrawn or expired,
/// and must not be taken for the answer to the next one.
const MRTR_INPUT_KEY: &str = "elicitation";

/// The answer a module gets when the host never comes back with one before
/// the relay TTL runs out: the same answer a person declining gives.
fn unanswered_elicitation() -> serde_json::Value {
    serde_json::json!({ "action": "decline" })
}

/// A held call's place in its session's list of calls a module question may
/// travel on. Dropping it takes the call off the list and answers any
/// question still in its hands with an Error frame, so the module never
/// waits out its own timeout on a question nobody will carry.
pub(super) struct InputWaiterGuard {
    session: Arc<RelaySession>,
    relay: Arc<ReverseRelay>,
    id: u64,
    changed: Arc<Notify>,
    /// The module question that went to the host and has not been answered,
    /// and its name in `inputRequests`.
    outstanding: Option<(Question, String)>,
    /// How many questions of this call went to the host.
    put_to_host: u64,
}

impl std::fmt::Debug for InputWaiterGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputWaiterGuard")
            .field("id", &self.id)
            .field("outstanding", &self.outstanding)
            .finish_non_exhaustive()
    }
}

impl InputWaiterGuard {
    pub(super) fn register(
        session: Arc<RelaySession>,
        relay: Arc<ReverseRelay>,
        route: RouteHandle,
        corr: u64,
        eligible: bool,
    ) -> Self {
        let (id, changed) = session.register_input_waiter(route, corr, eligible);
        Self {
            session,
            relay,
            id,
            changed,
            outstanding: None,
            put_to_host: 0,
        }
    }
}

impl Drop for InputWaiterGuard {
    fn drop(&mut self) {
        let Some(stranded) = self.session.remove_input_waiter(self.id) else {
            return;
        };
        let relay = Arc::clone(&self.relay);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                relay
                    .settle_with_error(stranded, ErrorData::internal_error(CALL_ENDED, None))
                    .await;
            });
        }
    }
}

impl RelaySession {
    /// Takes a call off the list. Returns its question if one is outstanding.
    fn remove_input_waiter(&self, id: u64) -> Option<Question> {
        let mut waiters = self.lock_input_waiters();
        let index = waiters.iter().position(|waiter| waiter.id == id)?;
        waiters.remove(index).asked
    }

    /// Opens the call that carries `question` to a further one, after
    /// `question` was answered, expired or withdrawn. If the call hasn't taken it to
    /// the host yet, it never does.
    pub(super) fn close_input_ask(&self, question: Question) {
        if let Some(waiter) = self
            .lock_input_waiters()
            .iter_mut()
            .find(|waiter| waiter.asked == Some(question))
        {
            waiter.asked = None;
            waiter.ask = None;
            waiter.changed.notify_one();
        }
    }

    /// What has changed for the call `id`, whose question `outstanding` is with
    /// the host.
    fn input_change(&self, id: u64, outstanding: Option<Question>) -> Option<InputChange> {
        let mut waiters = self.lock_input_waiters();
        let waiter = waiters.iter_mut().find(|waiter| waiter.id == id)?;
        if outstanding.is_some() && waiter.asked != outstanding {
            return Some(InputChange::Withdrawn);
        }
        let ask = waiter.ask.take()?;
        Some(InputChange::Asked(Box::new(ask)))
    }
}

/// What a module did about the questions of a held call.
pub(super) enum InputChange {
    Asked(Box<InputAsk>),
    /// It took back the question that is with the host.
    Withdrawn,
}

/// The question side of a held call: present only for a call from a host on
/// 2026-07-28 or later.
#[derive(Debug)]
pub(super) struct HeldInput(Option<InputWaiterGuard>);

impl HeldInput {
    /// The next module question for this call, or the withdrawal of the one
    /// that is with the host. Never resolves for a call that cannot carry
    /// questions, so waiting on it alongside the module's frames changes
    /// nothing for older hosts.
    pub(super) async fn next(&mut self) -> InputChange {
        let Some(guard) = &mut self.0 else {
            return std::future::pending().await;
        };
        loop {
            let outstanding = guard.outstanding.as_ref().map(|(question, _)| *question);
            if let Some(change) = guard.session.input_change(guard.id, outstanding) {
                if matches!(change, InputChange::Withdrawn) {
                    guard.outstanding = None;
                }
                return change;
            }
            guard.changed.notified().await;
        }
    }

    /// `next` for a call none of whose questions is with the host.
    async fn next_ask(&mut self) -> Box<InputAsk> {
        loop {
            if let InputChange::Asked(ask) = self.next().await {
                return ask;
            }
        }
    }

    /// Whether `responses` answers the question that is with the host.
    pub(super) fn is_answered_by(&self, responses: &InputResponses) -> bool {
        self.0
            .as_ref()
            .and_then(|guard| guard.outstanding.as_ref())
            .is_some_and(|(_, name)| responses.contains_key(name))
    }

    /// Gives the module the host's answer to its outstanding question, or an
    /// Error frame when the host's follow-up carried none. The call is open
    /// to a further question before the answer goes out, because the module
    /// may ask again as soon as it has it.
    pub(super) async fn deliver_answer(&mut self, responses: Option<&InputResponses>) {
        let Some(guard) = &mut self.0 else {
            return;
        };
        let Some((question, name)) = guard.outstanding.take() else {
            return;
        };
        guard.session.close_input_ask(question);
        match responses.and_then(|responses| responses.get(&name)) {
            Some(answer) => guard.relay.settle_with_answer(question, answer).await,
            None => {
                guard
                    .relay
                    .settle_with_error(
                        question,
                        ErrorData::invalid_params(
                            format!("the MCP host's follow-up carried no inputResponses.{name}"),
                            None,
                        ),
                    )
                    .await
            }
        }
    }

    /// Records that `ask` goes to the host. Returns it as `inputRequests`, and
    /// the deadline for the host's answer: the reverse-request relay's TTL from
    /// when the module asked.
    pub(super) fn put_to_host(&mut self, ask: InputAsk) -> (InputRequests, time::Instant) {
        let mut name = MRTR_INPUT_KEY.to_owned();
        let mut ttl = DEFAULT_REVERSE_RELAY_TTL;
        if let Some(guard) = &mut self.0 {
            guard.put_to_host += 1;
            if guard.put_to_host > 1 {
                name = format!("{MRTR_INPUT_KEY}-{}", guard.put_to_host);
            }
            guard.outstanding = Some((ask.question, name.clone()));
            ttl = guard.relay.ttl;
        }
        let mut requests = InputRequests::new();
        requests.insert(name, ask.request);
        (requests, ask.asked_at + ttl)
    }

    /// The host never answered the outstanding question within the relay
    /// TTL: the module hears what a person declining tells it, and the call
    /// is open to a further question.
    pub(super) async fn decline_outstanding(&mut self) {
        let Some(guard) = &mut self.0 else {
            return;
        };
        let Some((question, _)) = guard.outstanding.take() else {
            return;
        };
        guard.session.close_input_ask(question);
        guard
            .relay
            .settle_with_answer(question, &unanswered_elicitation())
            .await;
    }
}

/// The module's frames for a held call. While the call waits for the host,
/// progress is dropped (there is no host request to report it on) and a
/// terminal frame is kept for the follow-up call.
#[derive(Debug)]
pub(super) struct HeldFrames {
    rx: mpsc::Receiver<SubcReply>,
    stashed: Option<Option<SubcReply>>,
}

impl HeldFrames {
    pub(super) async fn next(&mut self) -> Option<SubcReply> {
        if let Some(stashed) = self.stashed.take() {
            return stashed;
        }
        self.rx.recv().await
    }
}

/// A tools/call sent to a module and not yet answered.
#[derive(Debug)]
pub(super) struct HeldCall {
    pub(super) route: RouteHandle,
    pub(super) corr: u64,
    pub(super) module_id: String,
    pub(super) tool_name: String,
    /// Whether this attempt was a retry after a module outage; see
    /// `unsent_call_attempt`.
    pub(super) retrying: bool,
    /// Trust policy of the authenticated connection that sent this attempt.
    pub(super) daemon_origin_trusted: bool,
    pub(super) frames: HeldFrames,
    pub(super) input: HeldInput,
    /// Keeps the call's route open for as long as the call is held.
    pub(super) route_use: Option<RouteUse>,
}

impl HeldCall {
    pub(super) fn new(
        route: RouteHandle,
        corr: u64,
        provider_tool: (String, String),
        retrying: bool,
        daemon_origin_trusted: bool,
        frames: mpsc::Receiver<SubcReply>,
        input: Option<InputWaiterGuard>,
    ) -> Self {
        Self {
            route,
            corr,
            module_id: provider_tool.0,
            tool_name: provider_tool.1,
            retrying,
            daemon_origin_trusted,
            frames: HeldFrames {
                rx: frames,
                stashed: None,
            },
            input: HeldInput(input),
            route_use: None,
        }
    }
}

/// What ended one wait on a held call.
pub(super) enum HeldCallEvent {
    Cancelled,
    Frame(Option<SubcReply>),
    Input(Box<InputAsk>),
    /// The call has run past its task promotion delay. The caller hands it to
    /// a task if the session has room, and keeps it inline otherwise.
    Promote,
}

/// Waits for the next thing that happens to `held`: the host cancelling its
/// request, a frame from the module, a module question, or `promote_at`
/// passing. Exactly one of them wins. A frame that arrives as `promote_at`
/// passes stays in the call's queue when promotion wins, so the module's
/// answer is read exactly once, either here or by the task that takes the
/// call over.
pub(super) async fn next_held_event(
    held: &mut HeldCall,
    cancelled: impl std::future::Future<Output = ()>,
    promote_at: Option<time::Instant>,
) -> HeldCallEvent {
    let promote = async {
        match promote_at {
            Some(at) => time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = cancelled => HeldCallEvent::Cancelled,
        frame = held.frames.next() => HeldCallEvent::Frame(frame),
        ask = held.input.next_ask() => HeldCallEvent::Input(ask),
        _ = promote => HeldCallEvent::Promote,
    }
}

type ResumeReply = oneshot::Sender<Box<HeldCall>>;

struct ParkedCall {
    /// The tools/call name the host used, which its follow-up has to repeat.
    tool_name: String,
    resume: oneshot::Sender<ResumeReply>,
}

struct HeldCallsInner {
    /// What the tokens of this session begin with.
    token_prefix: String,
    next_token: u64,
    parked: HashMap<String, ParkedCall>,
}

/// One MCP session's calls held while their hosts answer a question, keyed by
/// the `requestState` handed to the host. The state is only a handle: a host
/// can resume nothing but its own session's calls, and every token is used
/// once. It names the app's connection, because an app may send an answer only
/// after it has reconnected, and it must not count for a call of the new one.
#[derive(Clone)]
pub(super) struct HeldCalls {
    inner: Arc<std::sync::Mutex<HeldCallsInner>>,
}

impl HeldCalls {
    /// `connection_id` is the id of the app's connection, which no other has.
    pub(super) fn new(connection_id: &str) -> Self {
        Self {
            inner: Arc::new(std::sync::Mutex::new(HeldCallsInner {
                token_prefix: format!("subc-mcp-input-{connection_id}-"),
                next_token: 0,
                parked: HashMap::new(),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HeldCallsInner> {
        self.inner.lock().unwrap_or_else(|poisoned| {
            tracing::warn!(target: "relay", "recovering from poisoned held-call lock");
            poisoned.into_inner()
        })
    }

    /// Holds `held` until the host's follow-up or the relay TTL, and returns
    /// the answer for the host's tools/call.
    pub(super) fn park(
        &self,
        tool_name: String,
        mut held: Box<HeldCall>,
        ask: InputAsk,
        subc: SubcClient,
    ) -> InputRequiredResult {
        let (requests, deadline) = held.input.put_to_host(ask);
        let (resume, resumed) = oneshot::channel();
        let token = {
            let mut inner = self.lock();
            inner.next_token += 1;
            let token = format!("{}{}", inner.token_prefix, inner.next_token);
            inner
                .parked
                .insert(token.clone(), ParkedCall { tool_name, resume });
            token
        };
        tokio::spawn(hold_parked_call(
            held,
            resumed,
            deadline,
            self.clone(),
            token.clone(),
            subc,
        ));
        InputRequiredResult::new(Some(requests), Some(token))
    }

    /// Takes the call `token` names back for the host's follow-up, gives the
    /// module the host's answer, and returns the call to wait on.
    pub(super) async fn resume(
        &self,
        token: &str,
        tool_name: &str,
        input_responses: Option<&InputResponses>,
    ) -> std::result::Result<Box<HeldCall>, ErrorData> {
        let parked = {
            let mut inner = self.lock();
            match inner.parked.get(token) {
                Some(parked) if parked.tool_name == tool_name => inner.parked.remove(token),
                Some(_) => {
                    return Err(ErrorData::invalid_params(
                        "requestState belongs to a call to a different tool",
                        None,
                    ))
                }
                None => None,
            }
        };
        let Some(parked) = parked else {
            return Err(ErrorData::invalid_params(
                "requestState does not name a tool call waiting for input; it may have expired",
                None,
            ));
        };
        let (reply, replied) = oneshot::channel();
        let ended =
            || ErrorData::internal_error("the tool call ended while it waited for input", None);
        parked.resume.send(reply).map_err(|_| ended())?;
        let mut held = replied.await.map_err(|_| ended())?;
        held.input.deliver_answer(input_responses).await;
        Ok(held)
    }

    /// Takes `token` off the list. False when a follow-up took it first.
    fn claim_for_expiry(&self, token: &str) -> bool {
        self.lock().parked.remove(token).is_some()
    }

    /// Lets go of every held call when the host's session ends. Each one's
    /// module request is cancelled, as an in-flight call's is when its host
    /// goes away.
    pub(super) fn release_all(&self) {
        let parked = std::mem::take(&mut self.lock().parked);
        drop(parked);
    }
}

/// Keeps a parked call until the host's follow-up takes it, the relay TTL
/// runs out, or the session ends.
async fn hold_parked_call(
    mut held: Box<HeldCall>,
    mut resumed: oneshot::Receiver<ResumeReply>,
    deadline: time::Instant,
    calls: HeldCalls,
    token: String,
    subc: SubcClient,
) {
    let expiry = time::sleep_until(deadline);
    tokio::pin!(expiry);
    loop {
        tokio::select! {
            reply = &mut resumed => {
                match reply {
                    Ok(reply) => {
                        let _ = reply.send(held);
                    }
                    // The session ended and dropped the parked entry.
                    Err(_) => cancel_held_call(&held, &subc).await,
                }
                return;
            }
            frame = held.frames.rx.recv(), if held.frames.stashed.is_none() => {
                match frame {
                    Some(frame) if frame.header.ty == FrameType::Push => {}
                    other => held.frames.stashed = Some(other),
                }
            }
            _ = &mut expiry => {
                if calls.claim_for_expiry(&token) {
                    expire_held_call(held, &subc).await;
                    return;
                }
                // A follow-up took the call just as the TTL ran out; hand it over.
                match resumed.await {
                    Ok(reply) => {
                        let _ = reply.send(held);
                    }
                    Err(_) => cancel_held_call(&held, &subc).await,
                }
                return;
            }
        }
    }
}

/// The host never came back with an answer. The module hears what a declined
/// elicitation tells it and finishes its call; nobody is left to read the
/// result, so the gateway stops listening for it.
async fn expire_held_call(mut held: Box<HeldCall>, subc: &SubcClient) {
    held.input.decline_outstanding().await;
    subc.abandon_request(held.route, held.corr).await;
}

async fn cancel_held_call(held: &HeldCall, subc: &SubcClient) {
    let _ = send_module_cancel(subc, held.route, held.corr).await;
}

impl ReverseRelay {
    /// Answers a module question with the host's result as the host sent it.
    pub(super) async fn settle_with_answer(&self, question: Question, answer: &serde_json::Value) {
        let key = question.key;
        let handle = self.route_handle(key.0, key.1);
        let frame = match serde_json::to_vec(answer) {
            Ok(body) => self.build_reverse_frame(FrameType::Response, handle, key.2, body),
            Err(error) => self.build_reverse_error(
                handle,
                key.2,
                ErrorData::internal_error(
                    format!("failed to encode the MCP host's answer: {error}"),
                    None,
                ),
            ),
        };
        self.settle_pending_frame(question, frame).await;
    }

    pub(super) async fn settle_with_error(&self, question: Question, error: ErrorData) {
        let key = question.key;
        let frame = self.build_reverse_error(self.route_handle(key.0, key.1), key.2, error);
        self.settle_pending_frame(question, frame).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The module's answer and the moment a call becomes a task can arrive
    /// together. Whichever wins, the answer must be read exactly once: by the
    /// inline wait, or left queued for the task that takes the call over.
    #[tokio::test]
    async fn answer_racing_task_promotion_is_read_exactly_once() {
        let (mut inline, mut promoted) = (0, 0);
        for _ in 0..200 {
            let (tx, rx) = mpsc::channel(2);
            let answer = build_frame(
                FrameType::Response,
                data_flags(),
                1,
                1,
                7,
                br#"{"content":[]}"#.to_vec(),
            )
            .unwrap();
            tx.send(answer.into()).await.unwrap();
            let route = RouteHandle {
                channel: 1,
                epoch: 1,
                connection_token: 1,
            };
            let mut held = HeldCall::new(
                route,
                7,
                ("module".to_owned(), "tool".to_owned()),
                false,
                false,
                rx,
                None,
            );
            // Already past, so promotion is as ready as the queued answer.
            let promote_at = time::Instant::now().checked_sub(Duration::from_millis(50));
            assert!(promote_at.is_some());
            match next_held_event(&mut held, std::future::pending(), promote_at).await {
                HeldCallEvent::Frame(Some(frame)) => {
                    assert_eq!(frame.header.ty, FrameType::Response);
                    assert!(
                        held.frames.rx.try_recv().is_err(),
                        "an answer read inline must not also reach a task"
                    );
                    inline += 1;
                }
                HeldCallEvent::Promote => {
                    let frame = time::timeout(Duration::from_secs(1), held.frames.next())
                        .await
                        .expect("the answer should still be queued for the task")
                        .expect("the call's frame queue should still be open");
                    assert_eq!(frame.header.ty, FrameType::Response);
                    promoted += 1;
                }
                _ => panic!("expected the answer or the promotion"),
            }
        }
        assert!(
            inline > 0 && promoted > 0,
            "both outcomes should occur over 200 races (inline {inline}, promoted {promoted})"
        );
    }
}
