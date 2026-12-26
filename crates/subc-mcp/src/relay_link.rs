//! A request on a relay connection has one deadline, and a connection that has
//! gone silent ends.
//!
//! A socket whose other end vanished without closing it says nothing: writes
//! disappear and reads wait. The only sign is a request without an answer,
//! which can also have another cause. So when a request gets no answer in
//! time, the service is sent a Ping, and any frame it sends within a short
//! window shows that the connection works. Silence ends the connection the way
//! a read error does.

use super::*;
use std::sync::atomic::AtomicUsize;
use subc_client_rs::consumer::DEFAULT_LIVENESS_PROBE_WINDOW;
use tokio::io::BufWriter;

/// What a connection's probe has to know of its reader and its requests.
#[derive(Default)]
pub(super) struct Liveness {
    /// Goes up when the reader gets a frame and when it is done with it.
    progress: AtomicU64,
    /// Set while the reader works on a frame. It can have to wait for an MCP
    /// host then, and reads nothing for a reason of its own.
    handling: AtomicBool,
    /// Control requests that may keep the service from answering a Ping.
    slow_requests: AtomicUsize,
    /// Set during a probe, so that a connection has one at a time.
    probing: AtomicBool,
}

impl Liveness {
    pub(super) fn waits_for_frame(&self) {
        if self.handling.swap(false, Ordering::AcqRel) {
            self.progress.fetch_add(1, Ordering::Release);
        }
    }

    pub(super) fn got_frame(&self) {
        self.handling.store(true, Ordering::Release);
        self.progress.fetch_add(1, Ordering::Release);
    }

    /// Marks a control request that waits for its answer. The service reads
    /// the frames of a connection one after another and handles most control
    /// requests in that loop, where a Ping behind one has to wait.
    pub(super) fn slow_request(self: &Arc<Self>) -> SlowRequest {
        self.slow_requests.fetch_add(1, Ordering::AcqRel);
        SlowRequest(Arc::clone(self))
    }
}

pub(super) struct SlowRequest(Arc<Liveness>);

impl Drop for SlowRequest {
    fn drop(&mut self) {
        self.0.slow_requests.fetch_sub(1, Ordering::AcqRel);
    }
}

impl SubcConnection {
    /// Registers `frame`'s reply queue and queues the frame for the writer,
    /// which has to have room for it before `deadline`.
    ///
    /// Fails with [`RelayNotSent`] when this connection or the frame's route has
    /// already ended, the writer is gone or the queue stayed full: in all cases
    /// the frame never left this process.
    pub(super) async fn register_and_send(
        &self,
        frame: SubcFrame,
        route_session: Option<Arc<RelaySession>>,
        deadline: time::Instant,
    ) -> Result<mpsc::Receiver<SubcReply>> {
        let key = (frame.header.channel, frame.header.epoch, frame.header.corr);
        let (reply_tx, reply_rx) = mpsc::channel(PENDING_FRAME_BUFFER + 1);
        let pending_request = PendingRequest {
            reply: reply_tx,
            route_session,
        };
        let not_sent = |reason: String| -> BoxError { Box::new(RelayNotSent::Transient(reason)) };
        let closed = "the subc connection closed before the request was sent";
        if self.is_closed() {
            return Err(not_sent(closed.to_owned()));
        }
        // The place in the queue comes first: whatever is registered below is
        // sent, so nothing stays registered that never left this process.
        let place = match time::timeout_at(deadline, self.tx.reserve()).await {
            Ok(Ok(place)) => place,
            Ok(Err(error)) => return Err(not_sent(format!("subc writer is closed: {error}"))),
            Err(_elapsed) => {
                self.probe();
                return Err(not_sent(
                    "the subc connection took no further request in time".to_owned(),
                ));
            }
        };
        {
            let mut pending = self.pending.lock().await;
            if self.is_closed() {
                return Err(not_sent(closed.to_owned()));
            }
            // Its route can have ended while the request waited for a place, and
            // took only the requests along that were registered.
            if key.0 != 0 && !self.relay.is_open(key.0, key.1).await {
                return Err(Box::new(RelayNotSent::RouteClosed));
            }
            if pending.insert(key, pending_request).is_some() {
                return Err(other_error(format!(
                    "duplicate pending subc request for handle ({}, {}) corr {}",
                    key.0, key.1, key.2
                )));
            }
        }
        place.send(frame);
        Ok(reply_rx)
    }

    /// Finds out whether the service still sends anything, after a request got
    /// no answer in time, and ends the connection if it doesn't.
    pub(super) fn probe(&self) {
        // The next request without an answer tries again.
        if self.liveness.slow_requests.load(Ordering::Acquire) > 0
            || self.liveness.probing.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let liveness = Arc::clone(&self.liveness);
        let tx = self.tx.clone();
        let shutdown = self.shutdown.clone();
        let progress = liveness.progress.load(Ordering::Acquire);
        tokio::spawn(async move {
            let window_end = time::Instant::now() + DEFAULT_LIVENESS_PROBE_WINDOW;
            // A Ping that can't be sent doesn't prove anything. The silence does.
            if let Ok(ping) = build_frame(FrameType::Ping, control_flags(), 0, 0, 0, Vec::new()) {
                let _ = time::timeout_at(window_end, tx.send(ping)).await;
            }
            time::sleep_until(window_end).await;
            if !liveness.handling.load(Ordering::Acquire)
                && liveness.progress.load(Ordering::Acquire) == progress
            {
                tracing::warn!(
                    "ending the subc connection: the service sent nothing for {DEFAULT_LIVENESS_PROBE_WINDOW:?} after a Ping"
                );
                let _ = shutdown.send(true);
            }
            liveness.probing.store(false, Ordering::Release);
        });
    }
}

/// Sends `frame` and returns its answer. `wait` covers both, the time until
/// the frame is queued and the time until the answer is here.
pub(super) async fn await_terminal(
    connection: &SubcConnection,
    frame: SubcFrame,
    wait: Duration,
    route_session: Option<Arc<RelaySession>>,
) -> Result<SubcFrame> {
    let deadline = time::Instant::now() + wait;
    let key = (frame.header.channel, frame.header.epoch, frame.header.corr);
    let retain_late_route_open = route_session.is_some();
    let mut reply_rx = connection
        .register_and_send(frame, route_session, deadline)
        .await?;
    // The service opens a route beside its reading loop.
    let slow_request =
        (key.0 == 0 && !retain_late_route_open).then(|| connection.liveness.slow_request());

    match time::timeout_at(deadline, async {
        loop {
            let Some(frame) = reply_rx.recv().await else {
                return Err(other_error(format!(
                    "subc connection closed before response for handle ({}, {}) corr {}",
                    key.0, key.1, key.2
                )));
            };
            if is_terminal_frame_type(frame.header.ty) {
                return Ok(frame.frame);
            }
        }
    })
    .await
    {
        Ok(result) => result,
        Err(_elapsed) => {
            if !retain_late_route_open {
                connection.relay.end_call(key, CALL_ENDED).await;
            }
            drop(slow_request);
            connection.probe();
            Err(other_error(format!(
                "timed out waiting {wait:?} for subc response on handle ({}, {}) corr {}",
                key.0, key.1, key.2
            )))
        }
    }
}

/// Writes the queued frames until `shutdown` is sent or a write fails. The
/// reader ends when this does.
pub(super) async fn subc_writer_loop<W>(
    write_half: W,
    rx: mpsc::Receiver<SubcFrame>,
    mut shutdown: watch::Receiver<bool>,
) where
    W: AsyncWrite + Unpin,
{
    tokio::select! {
        // This also interrupts a write that waits for a service that has
        // stopped reading.
        _ = shutdown.changed() => {}
        () = write_frames(write_half, rx) => {}
    }
}

async fn write_frames<W>(write_half: W, mut rx: mpsc::Receiver<SubcFrame>)
where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(write_half);
    while let Some(frame) = rx.recv().await {
        if let Err(error) = write_frame(&mut writer, &frame).await {
            tracing::error!("subc write failed: {error}");
            return;
        }
        while let Ok(frame) = rx.try_recv() {
            if let Err(error) = write_frame(&mut writer, &frame).await {
                tracing::error!("subc write failed: {error}");
                return;
            }
        }
        if let Err(error) = writer.flush().await {
            tracing::error!("subc flush failed: {error}");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::DuplexStream;

    /// Plays the service. It reads everything, sends what the test gives it
    /// and, if `answers_ping`, a Pong for every Ping.
    fn play(
        stream: DuplexStream,
        answers_ping: bool,
    ) -> (
        mpsc::UnboundedSender<SubcFrame>,
        mpsc::UnboundedReceiver<SubcFrame>,
    ) {
        let (mut read_half, mut write_half) = tokio_io::split(stream);
        let (answers, mut to_write) = mpsc::unbounded_channel::<SubcFrame>();
        let (seen, received) = mpsc::unbounded_channel();
        let pongs = answers.clone();
        tokio::spawn(async move {
            let read = async {
                while let Ok(Some(frame)) = read_frame(&mut read_half).await {
                    if answers_ping && frame.header.ty == FrameType::Ping {
                        let corr = frame.header.corr;
                        let pong =
                            build_frame(FrameType::Pong, control_flags(), 0, 0, corr, Vec::new());
                        let _ = pongs.send(pong.unwrap());
                    }
                    let _ = seen.send(frame);
                }
            };
            let write = async {
                while let Some(frame) = to_write.recv().await {
                    if write_frame(&mut write_half, &frame).await.is_err() {
                        return;
                    }
                }
            };
            tokio::join!(read, write);
        });
        (answers, received)
    }

    fn received_types(received: &mut mpsc::UnboundedReceiver<SubcFrame>) -> Vec<FrameType> {
        std::iter::from_fn(|| received.try_recv().ok())
            .map(|frame| frame.header.ty)
            .collect()
    }

    async fn open(subc: &SubcClient, session: &Arc<RelaySession>) -> Result<RouteHandle> {
        let identity = BindIdentity::new(DEFAULT_HARNESS.to_owned(), "session".to_owned());
        open_provider_route(subc, "aft", &identity, None, Arc::clone(session), None).await
    }

    fn tool_call(subc: &SubcClient, route: RouteHandle, body: Vec<u8>) -> SubcFrame {
        let corr = subc.next_corr().unwrap();
        subc.build_route_frame(FrameType::Request, data_flags(), route, corr, body)
            .unwrap()
    }

    /// An open route to a module, as `route.open` leaves it.
    async fn install(subc: &SubcClient, channel: u16) -> RouteHandle {
        let route = subc.route_handle(channel, 1);
        let session = Arc::new(RelaySession::new("session".to_owned()));
        subc.relay().install_route(route, session).await.unwrap();
        route
    }

    /// Sends calls until the socket and the queue take no more. The service
    /// must not be reading.
    async fn fill_the_queue(
        subc: &SubcClient,
        route: RouteHandle,
    ) -> Vec<mpsc::Receiver<SubcReply>> {
        let connection = subc.connection();
        let mut accepted = Vec::new();
        loop {
            while connection.tx.capacity() > 0 {
                assert!(accepted.len() < 1000, "the queue never fills up");
                let call = tool_call(subc, route, vec![b' '; 4096]);
                accepted.push(subc.request_route_frames(route, call).await.unwrap());
            }
            // The writer takes what still fits in the socket.
            time::sleep(Duration::from_millis(1)).await;
            if connection.tx.capacity() == 0 {
                return accepted;
            }
        }
    }

    async fn after_the_window() {
        time::sleep(DEFAULT_LIVENESS_PROBE_WINDOW + Duration::from_millis(50)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_service_ends_the_connection_and_all_that_waits_on_it() {
        let (subc, stream) = test_support::connect();
        let (_answers, mut received) = play(stream, false);
        let silent = subc.connection();
        let session = Arc::new(RelaySession::new("session".to_owned()));
        let route = subc.route_handle(7, 1);
        silent
            .relay
            .install_route(route, Arc::clone(&session))
            .await
            .unwrap();
        let call = tool_call(&subc, route, b"{}".to_vec());
        let mut call = subc.request_route_frames(route, call).await.unwrap();

        let (first, second) = tokio::join!(open(&subc, &session), open(&subc, &session));
        assert!(first.unwrap_err().to_string().contains("timed out"));
        assert!(second.is_err());
        assert!(!silent.is_closed(), "a late answer alone proves nothing");

        after_the_window().await;
        assert!(silent.is_closed());
        assert_eq!(
            received_types(&mut received),
            [
                FrameType::Request,
                FrameType::Request,
                FrameType::Request,
                FrameType::Ping
            ],
            "one probe for both requests"
        );
        let settled = call.recv().await.unwrap();
        assert!(settled.gateway_outcome_unknown);
        let error: ErrorBody = serde_json::from_slice(&settled.body).unwrap();
        assert_eq!(error.code, SUBC_CONNECTION_LOST_CODE);
        assert!(silent.pending.lock().await.is_empty());
        assert_eq!(Arc::strong_count(&session), 1, "the session is let go");
        assert_eq!(subc.health_report().await.status, HealthStatus::Degraded);

        // What the reconnect does once the reader has ended.
        let (gateway, _service) = tokio_io::duplex(1 << 16);
        let replacement = test_support::start_connection(gateway, subc.events.clone());
        subc.current.send_replace(replacement);
        let next = subc.live_connection().await.unwrap();
        assert_ne!(next.connection_token, silent.connection_token);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_answer_leaves_a_working_connection_alone() {
        let (subc, stream) = test_support::connect();
        let (answers, mut received) = play(stream, true);
        let connection = subc.connection();
        let session = Arc::new(RelaySession::new("session".to_owned()));

        assert!(open(&subc, &session).await.is_err());
        after_the_window().await;
        assert!(!connection.is_closed());
        let request = received.recv().await.unwrap();
        assert_eq!(received_types(&mut received), [FrameType::Ping]);

        // The route that opens after all belongs to nobody and is closed.
        let opened = ClientControlResponse::RouteOpen {
            request_window: None,
            watch_window: None,
            route_channel: 7,
            route_epoch: 1,
        };
        let opened = build_frame(
            FrameType::Response,
            control_flags(),
            0,
            0,
            request.header.corr,
            serde_json::to_vec(&opened).unwrap(),
        );
        answers.send(opened.unwrap()).unwrap();
        after_the_window().await;
        assert_eq!(received_types(&mut received), [FrameType::Goodbye]);
        assert!(connection.pending.lock().await.is_empty());

        // The service may be busy with a control request and get to a Ping late.
        let busy = connection.liveness.slow_request();
        assert!(open(&subc, &session).await.is_err());
        after_the_window().await;
        assert_eq!(received_types(&mut received), [FrameType::Request]);
        drop(busy);
        assert!(!connection.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_write_ends_the_connection() {
        // Reading goes on without an end, writing fails.
        let (read_side, _service) = tokio_io::duplex(64);
        let (write_side, gone) = tokio_io::duplex(64);
        drop(gone);
        let (events, _) = broadcast::channel(SUBC_EVENT_BUFFER);
        let (connection, reader) = SubcConnection::start_on(
            read_side,
            write_side,
            DaemonLink::default(),
            events.clone(),
            None,
        );
        let subc = SubcClient::with_connection(connection, events);
        let route = install(&subc, 7).await;
        let call = tool_call(&subc, route, b"{}".to_vec());
        let mut replies = subc.request_route_frames(route, call).await.unwrap();

        let settled = time::timeout(Duration::from_secs(1), replies.recv())
            .await
            .expect("the call is settled without waiting for an answer");
        assert!(settled.unwrap().gateway_outcome_unknown);
        reader.await.unwrap();
        assert!(subc.connection().is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_full_queue_counts_toward_the_deadline() {
        // The service never reads: the socket fills up first, then the queue.
        let (subc, _service) = test_support::connect();
        let connection = subc.connection();
        let route = install(&subc, 7).await;
        let accepted = fill_the_queue(&subc, route).await;
        let started = time::Instant::now();
        let call = tool_call(&subc, route, b"{}".to_vec());
        let refused = subc.request_route_frames(route, call).await.unwrap_err();
        let waited = started.elapsed();
        let tick = Duration::from_millis(10);
        assert!(
            (SUBC_RESPONSE_TIMEOUT..SUBC_RESPONSE_TIMEOUT + tick).contains(&waited),
            "{waited:?}"
        );
        assert!(refused.is::<RelayNotSent>(), "{refused}");
        assert_eq!(connection.pending.lock().await.len(), accepted.len());

        after_the_window().await;
        assert!(connection.is_closed());
        for mut replies in accepted {
            assert!(replies.recv().await.unwrap().gateway_outcome_unknown);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_whose_route_closes_while_it_waits_for_room_is_not_sent() {
        let (subc, mut service) = test_support::connect();
        let connection = subc.connection();
        let route = install(&subc, 7).await;
        let other = install(&subc, 8).await;
        let accepted = fill_the_queue(&subc, other).await;
        let call = tool_call(&subc, route, b"{}".to_vec());
        let corr = call.header.corr;
        let waiting = tokio::spawn({
            let subc = subc.clone();
            async move { subc.request_route_frames(route, call).await }
        });

        let goodbye = build_frame(FrameType::Goodbye, data_flags(), 7, 1, 0, Vec::new());
        write_frame(&mut service, &goodbye.unwrap()).await.unwrap();
        time::sleep(Duration::from_millis(1)).await;
        assert!(subc.relay().route_session(route).await.is_none());
        assert!(!waiting.is_finished());

        let (_answers, mut received) = play(service, true);
        let refused = waiting.await.unwrap().unwrap_err();
        assert!(
            matches!(refused.downcast_ref(), Some(RelayNotSent::RouteClosed)),
            "{refused}"
        );
        assert_eq!(
            relay_error_to_mcp(refused).data.unwrap()["send_outcome"],
            "not_sent"
        );
        time::sleep(Duration::from_millis(1)).await;
        while let Ok(frame) = received.try_recv() {
            assert_ne!(frame.header.corr, corr, "sent on a route that is gone");
        }
        assert_eq!(connection.pending.lock().await.len(), accepted.len());
    }
}
