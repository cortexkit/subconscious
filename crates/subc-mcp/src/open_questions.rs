//! How a question that a module asked the host begins and ends: with the
//! host's answer, with the end of the call it belongs to, or with the end of
//! its route.

use super::*;

/// What a module hears about a question whose call has ended.
pub(super) const CALL_ENDED: &str =
    "the tool call ended before the MCP host answered this question";

/// A question that a module asked. `key` holds the module's own number for it,
/// which the module may use again once the question is over, and a new
/// connection has the same routes again. `id` never comes back. So whoever
/// still holds a question that is over, such as the host's request that shows
/// it, can't answer or end a later one with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Question {
    pub(super) key: PendingKey,
    pub(super) id: u64,
}

impl Question {
    /// Takes the question off the list of open ones, unless it is over. A later
    /// one with the same number stays.
    pub(super) fn take_from(
        self,
        open: &mut HashMap<PendingKey, PendingRelayEntry>,
    ) -> Option<PendingRelayEntry> {
        open.get(&self.key).filter(|entry| entry.id == self.id)?;
        open.remove(&self.key)
    }
}

impl PendingRelayEntry {
    /// Takes the question `key` of `session` off the host's screen, or off its
    /// way there. The host is told from a task of its own: the connection's
    /// reader comes through here for every session, and must not wait for one
    /// slow host.
    pub(super) fn withdraw_from_host(
        self,
        key: PendingKey,
        session: Option<&RelaySession>,
        reason: &'static str,
    ) {
        if let Some(session) = session {
            session.close_input_ask(Question { key, id: self.id });
        }
        if let Some(task) = self.task {
            task.abort();
        }
        if let Some(cancel) = self.cancel {
            tokio::spawn(cancel.cancel(reason));
        }
    }
}

impl ReverseRelay {
    /// Answers `question` and closes it, if it is still open. `frame` is
    /// `None` when the answer could not be put in a frame, most likely because
    /// it is too large. The module gets an error then, since it waits for an
    /// answer.
    pub(super) async fn settle_pending_frame(&self, question: Question, frame: Option<SubcFrame>) {
        let key = question.key;
        let Some(frame) = frame.or_else(|| {
            self.build_reverse_error(
                self.route_handle(key.0, key.1),
                key.2,
                ErrorData::internal_error(
                    format!("the MCP host's answer could not be passed on; the largest answer possible has {MAX_FRAME_BODY_LEN} bytes"),
                    None,
                ),
            )
        }) else {
            return;
        };
        // The removal and the queueing are one step for the end of a session:
        // `fail_session` either owns the question or finds its answer queued.
        let mut pending = self.pending.lock().await;
        if question.take_from(&mut pending).is_some() {
            self.queue_frame(frame);
        }
    }

    pub(super) async fn settle_host_answer(
        &self,
        question: Question,
        result: std::result::Result<ClientResult, ServiceError>,
    ) {
        let key = question.key;
        let handle = self.route_handle(key.0, key.1);
        let frame = match result {
            Ok(result) => self.build_reverse_response(handle, key.2, result),
            Err(error) => {
                self.build_reverse_error(handle, key.2, service_error_to_reverse_error(error))
            }
        };
        self.settle_pending_frame(question, frame).await;
    }

    pub(super) async fn expire_pending(&self, question: Question) {
        let Some(entry) = self.remove_question(question).await else {
            return;
        };
        if let Some(cancel) = entry.cancel {
            cancel.cancel("reverse MCP request relay expired").await;
        }
    }

    pub(super) async fn fail_session(&self, session: &RelaySession, message: &'static str) {
        let entries = self
            .remove_pending_where(|_, entry| entry.session_id == session.id())
            .await;
        for (key, mut entry) in entries {
            if let Some(task) = entry.task.take() {
                task.abort();
            }
            if let Some(cancel) = entry.cancel.take() {
                cancel.cancel(message).await;
            }
            self.refuse(
                self.route_handle(key.0, key.1),
                key.2,
                ErrorData::internal_error(message, None),
            );
        }
    }

    pub(super) async fn clear_all(&self) {
        let sessions = std::mem::take(&mut *self.routes.lock().await);
        self.live_epochs.lock().await.clear();
        let entries = self.remove_pending_where(|_, _| true).await;
        for (key, entry) in entries {
            let session = sessions.get(&self.route_handle(key.0, key.1));
            entry.withdraw_from_host(key, session.map(Arc::as_ref), "subc connection closed");
        }
    }

    pub(super) async fn remove_question(&self, question: Question) -> Option<PendingRelayEntry> {
        question.take_from(&mut *self.pending.lock().await)
    }

    /// Admits a question of the module on `key`'s route, bounded per MCP
    /// session. Returns it with the time, or `None` when it goes no further:
    /// it is already open or its route has ended, or the module is answered with
    /// an Error frame here because the session is at its cap or the call that
    /// the question names has ended.
    pub(super) async fn admit_pending(
        &self,
        key: PendingKey,
        session: &RelaySession,
        in_reply_to: Option<u64>,
    ) -> Option<(Question, time::Instant)> {
        let on_route = |call: &PendingKey| (call.0, call.1) == (key.0, key.1);
        let refusal = {
            let calls = self.calls.lock().await;
            if !self.is_open(key.0, key.1).await {
                return None;
            }
            let mut pending = self.pending.lock().await;
            if pending.contains_key(&key) {
                return None;
            }
            let session_pending = pending
                .values()
                .filter(|entry| entry.session_id == session.id())
                .count();
            if in_reply_to.is_some_and(|call| !calls.contains_key(&(key.0, key.1, call))) {
                "the tool call this question belongs to has ended"
            } else if session_pending >= self.max_pending_per_session {
                "too many pending reverse MCP requests for this MCP session"
            } else {
                let mut entry = PendingRelayEntry::new(session.id().to_owned());
                entry.in_reply_to = in_reply_to;
                entry.asked_in_call = calls.keys().any(on_route);
                let admitted = (Question { key, id: entry.id }, entry.created_at);
                pending.insert(key, entry);
                return Some(admitted);
            }
        };
        self.refuse(
            self.route_handle(key.0, key.1),
            key.2,
            ErrorData::internal_error(refusal, None),
        );
        None
    }

    /// Puts an admitted question to the host. If the question ends meanwhile,
    /// the host is told as soon as it has it.
    pub(super) async fn ask_host(
        self,
        peer: Peer<RoleServer>,
        question: Question,
        host_request: ServerRequest,
        ttl_deadline: time::Instant,
    ) {
        let sending = peer.send_cancellable_request(host_request, PeerRequestOptions::no_options());
        let host_handle = match time::timeout_at(ttl_deadline, sending).await {
            Ok(Ok(handle)) => handle,
            Ok(Err(error)) => return self.settle_host_answer(question, Err(error)).await,
            Err(_elapsed) => return self.expire_pending(question).await,
        };

        let cancel_handle = RelayCancelHandle {
            peer: host_handle.peer.clone(),
            request_id: host_handle.id.clone(),
        };
        let relay = self.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                result = host_handle.await_response() => {
                    relay.settle_host_answer(question, result).await;
                }
                _ = time::sleep_until(ttl_deadline) => {
                    relay.expire_pending(question).await;
                }
            }
        });

        let mut task = Some(task);
        let mut cancel_if_gone = None;
        {
            let mut pending = self.pending.lock().await;
            let entry = pending
                .get_mut(&question.key)
                .filter(|entry| entry.id == question.id);
            if let Some(entry) = entry {
                entry.cancel = Some(cancel_handle.clone());
                entry.task = task.take();
            } else {
                cancel_if_gone = Some(cancel_handle);
            }
        }
        if let Some(task) = task {
            task.abort();
        }
        if let Some(cancel) = cancel_if_gone {
            cancel
                .cancel("reverse MCP request was settled before the host request started")
                .await;
        }
    }

    /// Forgets a route that the gateway closes; see `end_route`.
    pub(super) async fn drop_route(&self, handle: RouteHandle) {
        self.end_route(handle, "subc route closed by the gateway")
            .await;
    }

    /// Forgets a route that has ended. Its questions end first, and then the
    /// calls on it are settled with `message`: a call must not find both its end
    /// and a question for the host. Nobody is left to hear the answers to the
    /// questions, so of their end only the host is told.
    pub(super) async fn end_route(&self, handle: RouteHandle, message: &str) {
        if handle.connection_token != self.connection_token {
            return;
        }
        let on_route = |key: &PendingKey| (key.0, key.1) == (handle.channel, handle.epoch);
        let (session, calls, questions) = {
            let mut calls = self.calls.lock().await;
            let session = self.routes.lock().await.remove(&handle);
            {
                let mut live_epochs = self.live_epochs.lock().await;
                if live_epochs.get(&handle.channel) == Some(&handle.epoch) {
                    live_epochs.remove(&handle.channel);
                }
            }
            (
                session,
                take_where(&mut calls, |key, _| on_route(key)),
                self.remove_pending_where(|key, _| on_route(key)).await,
            )
        };
        for (key, entry) in questions {
            entry.withdraw_from_host(
                key,
                session.as_deref(),
                "the module that asked is no longer connected",
            );
        }
        for (key, call) in calls {
            settle_route_closed(&call.reply, key, message);
        }
    }

    /// Takes the call `key` off the list, whether it was answered, cancelled or
    /// given up, and withdraws the questions that belonged only to it with
    /// `message`. All calls of a session to one module share a route. So a
    /// question that doesn't name its call stays open while another call runs
    /// on the route: it may be that one's.
    pub(super) async fn end_call(
        &self,
        key: PendingKey,
        message: &'static str,
    ) -> Option<PendingRequest> {
        let on_route = |other: &PendingKey| (other.0, other.1) == (key.0, key.1);
        let (call, questions) = {
            let mut calls = self.calls.lock().await;
            let call = calls.remove(&key)?;
            // The service itself, on channel 0, asks no questions.
            if key.0 == 0 {
                return Some(call);
            }
            let questions = self
                .remove_pending_where(|question, entry| {
                    on_route(question)
                        && match entry.in_reply_to {
                            Some(asked_by) => asked_by == key.2,
                            None => entry.asked_in_call && !calls.keys().any(on_route),
                        }
                })
                .await;
            (call, questions)
        };
        for (question, entry) in questions {
            self.withdraw_question(question, entry, message).await;
        }
        Some(call)
    }

    pub(super) async fn remove_pending_where(
        &self,
        wanted: impl FnMut(&PendingKey, &PendingRelayEntry) -> bool,
    ) -> Vec<(PendingKey, PendingRelayEntry)> {
        let mut pending = self.pending.lock().await;
        take_where(&mut pending, wanted)
    }

    /// Withdraws the question `corr` for the module that asked it. The number
    /// is the module's own: a call of the gateway can have the same one, and
    /// goes on.
    pub(super) async fn take_back_question(&self, handle: RouteHandle, corr: u64) {
        let key = (handle.channel, handle.epoch, corr);
        let withdrawn = self.pending.lock().await.remove(&key);
        if let Some(entry) = withdrawn {
            self.withdraw_question(key, entry, "the module withdrew its question")
                .await;
        }
    }

    async fn withdraw_question(
        &self,
        key: PendingKey,
        entry: PendingRelayEntry,
        message: &'static str,
    ) {
        let route = self.route_handle(key.0, key.1);
        let session = self.route_session(route).await;
        entry.withdraw_from_host(key, session.as_deref(), message);
        self.refuse(route, key.2, ErrorData::internal_error(message, None));
    }
}

fn take_where<T>(
    entries: &mut HashMap<PendingKey, T>,
    mut wanted: impl FnMut(&PendingKey, &T) -> bool,
) -> Vec<(PendingKey, T)> {
    let keys = entries
        .iter()
        .filter_map(|(key, entry)| wanted(key, entry).then_some(*key))
        .collect::<Vec<_>>();
    keys.into_iter()
        .filter_map(|key| entries.remove(&key).map(|entry| (key, entry)))
        .collect()
}

/// Queues the terminal Error a call receives when its route ends.
fn settle_route_closed(reply: &PendingTx, (channel, epoch, corr): PendingKey, message: &str) {
    let body = serde_json::to_vec(&ErrorBody {
        // Pending requests have already been dispatched. A provider closing
        // its route cannot establish that a mutating request never executed.
        code: "route_closed".to_owned(),
        message: message.to_owned(),
        detail: Some(
            serde_json::json!({"send_outcome":"outcome_unknown", "request_dispatched":true}),
        ),
    })
    .unwrap_or_default();
    match build_frame(FrameType::Error, data_flags(), channel, epoch, corr, body) {
        // Terminal, so it may take the queue's reserved slot; never waits.
        Ok(frame) => {
            let _ = deliver_reply(reply, SubcReply::outcome_unknown(frame), true);
        }
        Err(error) => {
            tracing::error!(target: "route", "failed to build route closed error: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::connect, *};
    use rmcp::{
        model::{ClientConfig, ElicitRequestParams, ElicitResult},
        service::{MaybeSendFuture, NotificationContext as HostContext},
        ClientHandler, RoleClient,
    };
    use std::sync::atomic::AtomicUsize;
    use tokio::io::DuplexStream;

    async fn call(subc: &SubcClient, route: RouteHandle) -> (u64, mpsc::Receiver<SubcReply>) {
        let corr = subc.next_corr().unwrap();
        let frame = subc
            .build_route_frame(
                FrameType::Request,
                data_flags(),
                route,
                corr,
                b"{}".to_vec(),
            )
            .unwrap();
        let replies = subc.request_route_frames(route, frame).await.unwrap();
        (corr, replies)
    }

    /// Type and number of the next `count` frames that the service gets.
    async fn next_frames(service: &mut DuplexStream, count: usize) -> Vec<(FrameType, u64)> {
        let mut frames = Vec::new();
        while frames.len() < count {
            let frame = time::timeout(Duration::from_secs(5), read_frame(service))
                .await
                .unwrap_or_else(|_| panic!("only {frames:?} arrived"))
                .unwrap()
                .unwrap();
            frames.push((frame.header.ty, frame.header.corr));
        }
        frames
    }

    fn accepted() -> std::result::Result<ClientResult, ServiceError> {
        Ok(serde_json::from_value(serde_json::json!({ "action": "accept" })).unwrap())
    }

    /// A module's route with two running calls. The frames that sent them have
    /// been read.
    async fn two_calls() -> (SubcClient, DuplexStream, Arc<RelaySession>, [u64; 2]) {
        let (subc, mut service) = connect();
        let route = subc.route_handle(7, 1);
        let session = Arc::new(RelaySession::new("host".to_owned()));
        subc.relay()
            .install_route(route, Arc::clone(&session))
            .await
            .unwrap();
        // A call counts as running until it is answered, also if nobody waits for it.
        let (first, _) = call(&subc, route).await;
        let (second, _) = call(&subc, route).await;
        next_frames(&mut service, 2).await;
        (subc, service, session, [first, second])
    }

    async fn ask(
        subc: &SubcClient,
        session: &RelaySession,
        question: u64,
        in_reply_to: Option<u64>,
    ) -> Option<Question> {
        let relay = subc.relay();
        let admitted = relay
            .admit_pending((7, 1, question), session, in_reply_to)
            .await;
        admitted.map(|(question, _)| question)
    }

    async fn answer_call(service: &mut DuplexStream, call: u64) {
        let answer = build_frame(
            FrameType::Response,
            data_flags(),
            7,
            1,
            call,
            br#"{"content":[]}"#.to_vec(),
        );
        write_frame(service, &answer.unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_call_leaves_the_questions_of_other_calls_open() {
        let (subc, mut service, session, [first, second]) = two_calls().await;
        let relay = subc.relay();
        let route = subc.route_handle(7, 1);
        let of_first = ask(&subc, &session, 901, Some(first)).await.unwrap();
        for (question, in_reply_to) in [(902, Some(second)), (903, None)] {
            ask(&subc, &session, question, in_reply_to).await.unwrap();
        }

        send_module_cancel(&subc, route, second).await.unwrap();
        relay.settle_host_answer(of_first, accepted()).await;
        assert_eq!(
            next_frames(&mut service, 3).await,
            [
                (FrameType::Error, 902),
                (FrameType::Cancel, second),
                (FrameType::Response, 901),
            ]
        );

        // No other call is left that could have asked the unnamed question.
        send_module_cancel(&subc, route, first).await.unwrap();
        assert_eq!(
            next_frames(&mut service, 2).await,
            [(FrameType::Error, 903), (FrameType::Cancel, first)]
        );
        assert!(relay.pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn an_unnamed_question_ends_with_the_last_call_that_may_have_asked_it() {
        let (subc, mut service, session, [first, second]) = two_calls().await;
        let route = subc.route_handle(7, 1);
        ask(&subc, &session, 901, None).await.unwrap();

        send_module_cancel(&subc, route, first).await.unwrap();
        answer_call(&mut service, second).await;
        assert_eq!(
            next_frames(&mut service, 2).await,
            [(FrameType::Cancel, first), (FrameType::Error, 901)]
        );

        // A module may also ask while it handles no call at all. The end of a
        // later call says nothing about that question.
        ask(&subc, &session, 902, None).await.unwrap();
        let (third, _) = call(&subc, route).await;
        send_module_cancel(&subc, route, third).await.unwrap();
        assert_eq!(
            next_frames(&mut service, 2).await,
            [(FrameType::Request, third), (FrameType::Cancel, third)]
        );
        let relay = subc.relay();
        assert!(relay.pending.lock().await.contains_key(&(7, 1, 902)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn of_two_calls_cancelled_together_one_takes_the_unnamed_question_along() {
        for _ in 0..100 {
            let (subc, mut service, session, calls) = two_calls().await;
            let route = subc.route_handle(7, 1);
            ask(&subc, &session, 901, None).await.unwrap();
            let start = Arc::new(tokio::sync::Barrier::new(2));
            let cancels = calls.map(|call| {
                let (subc, start) = (subc.clone(), Arc::clone(&start));
                tokio::spawn(async move {
                    start.wait().await;
                    send_module_cancel(&subc, route, call).await.unwrap();
                })
            });
            for cancel in cancels {
                cancel.await.unwrap();
            }
            let frames = next_frames(&mut service, 3).await;
            assert!(frames.contains(&(FrameType::Error, 901)), "{frames:?}");
        }
    }

    #[tokio::test]
    async fn a_question_that_arrives_after_its_call_has_ended_is_refused() {
        let (subc, mut service, session, [first, second]) = two_calls().await;
        let route = subc.route_handle(7, 1);
        send_module_cancel(&subc, route, first).await.unwrap();
        assert_eq!(ask(&subc, &session, 901, Some(first)).await, None);
        ask(&subc, &session, 902, Some(second)).await.unwrap();
        assert_eq!(
            next_frames(&mut service, 2).await,
            [(FrameType::Cancel, first), (FrameType::Error, 901)]
        );
        assert!(!subc.relay().pending.lock().await.contains_key(&(7, 1, 901)));
    }

    /// Both sides number their requests from 1, so the withdrawn question and
    /// the running call can have the same number.
    #[tokio::test]
    async fn a_cancel_from_a_module_ends_one_question_and_no_call() {
        let (subc, mut service) = connect();
        let relay = subc.relay();
        let route = subc.route_handle(7, 1);
        let session = Arc::new(RelaySession::new("host".to_owned()));
        relay
            .install_route(route, Arc::clone(&session))
            .await
            .unwrap();
        let (running, mut replies) = call(&subc, route).await;
        let other = running + 1;
        for question in [running, other] {
            relay
                .admit_pending((7, 1, question), &session, Some(running))
                .await
                .unwrap();
        }

        let cancel =
            build_frame(FrameType::Cancel, data_flags(), 7, 1, running, Vec::new()).unwrap();
        write_frame(&mut service, &cancel).await.unwrap();
        assert_eq!(
            next_frames(&mut service, 2).await,
            [(FrameType::Request, running), (FrameType::Error, running)]
        );
        let open = relay
            .pending
            .lock()
            .await
            .keys()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(open, [(7, 1, other)]);

        let answer = build_frame(
            FrameType::Response,
            data_flags(),
            7,
            1,
            running,
            br#"{"content":[]}"#.to_vec(),
        )
        .unwrap();
        write_frame(&mut service, &answer).await.unwrap();
        let reply = time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Response);
    }

    #[tokio::test]
    async fn an_answer_too_large_for_a_frame_ends_the_question_with_an_error() {
        let (tx, mut rx) = mpsc::channel(4);
        let relay = ReverseRelay::new(tx, 1);
        let session = Arc::new(RelaySession::new("host".to_owned()));
        relay
            .install_route(relay.route_handle(7, 1), Arc::clone(&session))
            .await
            .unwrap();
        let too_large = serde_json::json!({ "unknown": "x".repeat(MAX_FRAME_BODY_LEN as usize) });
        let mut questions = Vec::new();
        for question in [901, 902] {
            let admitted = relay.admit_pending((7, 1, question), &session, None).await;
            questions.push(admitted.unwrap().0);
        }

        relay.settle_with_answer(questions[0], &too_large).await;
        let too_large = serde_json::from_value::<ClientResult>(too_large).unwrap();
        relay.settle_host_answer(questions[1], Ok(too_large)).await;

        for question in [901, 902] {
            let reply = rx.try_recv().unwrap();
            assert_eq!(
                (reply.header.ty, reply.header.corr),
                (FrameType::Error, question)
            );
        }
        assert!(relay.pending.lock().await.is_empty());
    }

    /// The gateway's side of a host's MCP connection, for sending it questions.
    struct Gateway;

    impl ServerHandler for Gateway {}

    /// A host whose person never answers.
    #[derive(Clone, Default)]
    struct Host {
        asked: Arc<AtomicUsize>,
        withdrawn: Arc<AtomicUsize>,
    }

    impl ClientHandler for Host {
        fn get_info(&self) -> ClientConfig {
            let mut capabilities = ClientCapabilities::default();
            capabilities.elicitation = Some(Default::default());
            ClientConfig::new(capabilities, Implementation::new("test-host", "0"))
                .with_protocol_version(ProtocolVersion::V_2025_11_25)
        }

        fn create_elicitation(
            &self,
            _request: ElicitRequestParams,
            _context: RequestContext<RoleClient>,
        ) -> impl Future<Output = std::result::Result<ElicitResult, ErrorData>> + MaybeSendFuture + '_
        {
            self.asked.fetch_add(1, Ordering::SeqCst);
            std::future::pending()
        }

        fn on_cancelled(
            &self,
            _params: CancelledNotificationParam,
            _context: HostContext<RoleClient>,
        ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
            self.withdrawn.fetch_add(1, Ordering::SeqCst);
            std::future::ready(())
        }
    }

    async fn wait_for_one(count: &AtomicUsize, what: &str) {
        time::timeout(Duration::from_secs(5), async {
            while count.load(Ordering::SeqCst) == 0 {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {what}"));
    }

    #[tokio::test]
    async fn the_end_of_a_route_withdraws_its_questions_from_the_host() {
        let host = Host::default();
        let (gateway_end, host_end) = tokio_io::duplex(1 << 16);
        let (server, client) = tokio::join!(
            rmcp::serve_server(Gateway, gateway_end),
            rmcp::serve_client(host.clone(), host_end)
        );
        let (server, _client) = (server.unwrap(), client.unwrap());
        let session = Arc::new(RelaySession::new("host".to_owned()));
        session.record_peer(server.peer().clone());

        let (subc, mut service) = connect();
        subc.relay()
            .install_route(subc.route_handle(7, 1), session)
            .await
            .unwrap();
        let question = serde_json::to_vec(&serde_json::json!({
            "method": "elicitation/create",
            "params": {
                "mode": "url",
                "message": "approve",
                "url": "https://example.invalid/approve",
                "elicitationId": "approve",
            },
        }))
        .unwrap();
        let question = build_frame(FrameType::Request, data_flags(), 7, 1, 901, question).unwrap();
        write_frame(&mut service, &question).await.unwrap();
        wait_for_one(&host.asked, "question").await;

        let goodbye = build_frame(FrameType::Goodbye, data_flags(), 7, 1, 0, Vec::new()).unwrap();
        write_frame(&mut service, &goodbye).await.unwrap();
        wait_for_one(&host.withdrawn, "withdrawal").await;
        assert!(subc.relay().pending.lock().await.is_empty());
    }
}
