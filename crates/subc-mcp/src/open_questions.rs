//! How a question that a module asked the host ends: with the host's answer,
//! with the end of the call it belongs to, or with the end of its route.

use super::*;

impl PendingRelayEntry {
    /// Takes the question off the host's screen. The host is told from a task
    /// of its own: the connection's reader comes through here for every
    /// session, and must not wait for one slow host.
    pub(super) fn withdraw_from_host(self, reason: &'static str) {
        if let Some(task) = self.task {
            task.abort();
        }
        if let Some(cancel) = self.cancel {
            tokio::spawn(cancel.cancel(reason));
        }
    }
}

impl ReverseRelay {
    /// Answers the question `key` and closes it. `frame` is `None` when the
    /// answer could not be put in a frame, most likely because it is too
    /// large. The module gets an error then, since it waits for an answer.
    pub(super) async fn settle_pending_frame(&self, key: PendingKey, frame: Option<SubcFrame>) {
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
        // Wait for writer capacity without blocking pending-request inspection.
        // Ownership removal and enqueue are atomic with respect to teardown:
        // fail_session either owns the request or sees its terminal frame queued.
        let permit = match self.tx.reserve().await {
            Ok(permit) => permit,
            Err(error) => {
                tracing::error!(target: "relay", "failed to reserve reverse relay frame: {error}");
                return;
            }
        };
        let mut pending = self.pending.lock().await;
        if pending.remove(&key).is_some() {
            permit.send(frame);
        }
    }

    /// Forgets a route that has ended, with the questions asked on it. Nobody
    /// is left to answer, so only the host hears of it.
    pub(super) async fn drop_route(&self, handle: RouteHandle) {
        if handle.connection_token != self.connection_token {
            return;
        }
        self.routes.lock().await.remove(&handle);
        {
            let mut live_epochs = self.live_epochs.lock().await;
            if live_epochs.get(&handle.channel) == Some(&handle.epoch) {
                live_epochs.remove(&handle.channel);
            }
        }
        let entries = self
            .remove_pending_where(|key, _| (key.0, key.1) == (handle.channel, handle.epoch))
            .await;
        for (_, entry) in entries {
            entry.withdraw_from_host("the module that asked is no longer connected");
        }
    }

    /// Withdraws the questions of the cancelled call `corr`. All calls of a
    /// session to one module share a route. So a question that doesn't name
    /// its call stays open while another call runs on the route: it may be
    /// that one's.
    pub(super) async fn withdraw_call_questions(
        &self,
        handle: RouteHandle,
        corr: u64,
        calls: &Mutex<HashMap<PendingKey, PendingRequest>>,
        message: &'static str,
    ) {
        if handle.connection_token != self.connection_token {
            return;
        }
        let on_route = |key: &PendingKey| (key.0, key.1) == (handle.channel, handle.epoch);
        let others_running = calls
            .lock()
            .await
            .keys()
            .any(|key| on_route(key) && key.2 != corr);
        let entries = self
            .remove_pending_where(|key, entry| {
                on_route(key)
                    && match entry.in_reply_to {
                        Some(call) => call == corr,
                        None => !others_running,
                    }
            })
            .await;
        for (key, entry) in entries {
            self.withdraw_question(key, entry, message).await;
        }
    }

    /// Withdraws the question `corr` for the module that asked it. The number
    /// is the module's own: a call of the gateway can have the same one, and
    /// goes on.
    pub(super) async fn take_back_question(&self, handle: RouteHandle, corr: u64) {
        let key = (handle.channel, handle.epoch, corr);
        let question = self.remove_pending_for_current_task(key).await;
        if let Some(entry) = question {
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
        entry.withdraw_from_host(message);
        self.send_reverse_error(
            self.route_handle(key.0, key.1),
            key.2,
            ErrorData::internal_error(message.to_owned(), None),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::{
        model::{ClientConfig, ElicitRequestParams, ElicitResult},
        service::{MaybeSendFuture, NotificationContext as HostContext},
        ClientHandler, RoleClient,
    };
    use std::sync::atomic::AtomicUsize;
    use tokio::io::DuplexStream;

    fn connect() -> (SubcClient, DuplexStream) {
        let (gateway, service) = tokio_io::duplex(1 << 16);
        let (read_half, write_half) = tokio_io::split(gateway);
        let (events, _) = broadcast::channel(SUBC_EVENT_BUFFER);
        let (connection, _reader) = SubcConnection::start_on(
            read_half,
            write_half,
            DaemonLink::default(),
            events.clone(),
            None,
        );
        (SubcClient::with_connection(connection, events), service)
    }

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

    #[tokio::test]
    async fn cancelling_a_call_leaves_the_questions_of_other_calls_open() {
        let (subc, mut service) = connect();
        let relay = subc.relay();
        let route = subc.route_handle(7, 1);
        let session = Arc::new(RelaySession::new("host".to_owned()));
        relay
            .install_route(route, Arc::clone(&session))
            .await
            .unwrap();
        let (first, _first_replies) = call(&subc, route).await;
        let (second, _second_replies) = call(&subc, route).await;
        for (question, in_reply_to) in [(901, Some(first)), (902, Some(second)), (903, None)] {
            relay
                .admit_pending((7, 1, question), &session, in_reply_to)
                .await
                .unwrap();
        }

        send_module_cancel(&subc, route, second).await.unwrap();
        subc.abandon_request(route, second).await;
        relay.settle_host_answer((7, 1, 901), accepted()).await;
        assert_eq!(
            next_frames(&mut service, 5).await,
            [
                (FrameType::Request, first),
                (FrameType::Request, second),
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
        let session = RelaySession::new("host".to_owned());
        let too_large = serde_json::json!({ "unknown": "x".repeat(MAX_FRAME_BODY_LEN as usize) });
        for question in [901, 902] {
            relay
                .admit_pending((7, 1, question), &session, None)
                .await
                .unwrap();
        }

        relay.settle_with_answer((7, 1, 901), &too_large).await;
        let too_large = serde_json::from_value::<ClientResult>(too_large).unwrap();
        relay.settle_host_answer((7, 1, 902), Ok(too_large)).await;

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
