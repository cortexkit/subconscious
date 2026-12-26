//! A request on a relay connection has one deadline, and a connection that has
//! gone silent ends.
//!
//! A socket whose other end vanished without closing it says nothing: writes
//! disappear and reads wait. The only sign is a request without an answer,
//! which can also have another cause. So when a request gets no answer in
//! time, the service is sent a Ping, and any frame it sends within a short
//! window shows that the connection works. Silence ends the connection the way
//! a read error does.
//!
//! A tool call may take as long as it likes and has no such time. While one is
//! open, the Ping goes out whenever the service has sent nothing for a while.
//!
//! A service that still sends but reads nothing any more ends its connection
//! too: a write to it takes too long, or too much waits to be written.

use super::*;
use std::{
    collections::VecDeque,
    sync::{Mutex as StdMutex, MutexGuard},
};
use subc_client_rs::consumer::DEFAULT_LIVENESS_PROBE_WINDOW;
use tokio::io::BufWriter;

/// Most bytes of frames that wait for room in the writer's queue. Everything
/// sent through [`ReverseRelay::queue_frame`] is small, apart from the answers
/// of a host, so a connection that works stays far below this.
const MAX_WAITING_BYTES: usize = 8 * 1024 * 1024;

/// How long the service may send nothing before it gets a Ping, while a tool
/// call is open.
const QUIET_LIMIT: Duration = Duration::from_secs(30);

/// Longest time that the service may take to accept one frame. It reads the
/// frames one after another and answers some requests in between, so it can be
/// slow, but not for so long.
const WRITE_LIMIT: Duration = Duration::from_secs(30);

/// Frames that found no room in the writer's queue, in the order in which they
/// go out. They have one sender, which runs as long as there are any.
#[derive(Default)]
pub(super) struct WaitingFrames {
    frames: VecDeque<SubcFrame>,
    bytes: usize,
}

/// What `frame` takes while it waits.
fn waiting_bytes(frame: &SubcFrame) -> usize {
    std::mem::size_of::<SubcFrame>() + frame.body.len()
}

/// What a connection's probe has to know of its reader and its requests.
#[derive(Default)]
pub(super) struct Liveness {
    /// Goes up when the reader gets a frame.
    frames: AtomicU64,
    /// How many control requests wait for an answer that may keep the service
    /// from answering a Ping. It reads the frames of a connection one after
    /// another and handles most control requests in that loop, where a Ping
    /// behind one has to wait. Such a request is counted and queued under this
    /// lock, and so is a Ping: it is never sent behind an uncounted one.
    slow_requests: StdMutex<usize>,
    /// Set during a probe, so that a connection has one at a time.
    probing: AtomicBool,
    /// Set while [`ReverseRelay::watch_calls`] runs.
    watching: AtomicBool,
}

impl Liveness {
    pub(super) fn got_frame(&self) {
        self.frames.fetch_add(1, Ordering::Release);
    }

    fn slow_requests(&self) -> MutexGuard<'_, usize> {
        self.slow_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queues a control request that the service handles in its reading loop.
    fn queue_slow_request(
        self: &Arc<Self>,
        place: mpsc::Permit<'_, SubcFrame>,
        frame: SubcFrame,
    ) -> SlowRequest {
        let mut slow_requests = self.slow_requests();
        *slow_requests += 1;
        place.send(frame);
        SlowRequest(Arc::clone(self))
    }

    /// Queues `ping`, for which there may be no room, unless a slow request is
    /// open. Returns whether there was none.
    fn queue_ping(&self, place: Option<mpsc::Permit<'_, SubcFrame>>, ping: SubcFrame) -> bool {
        let slow_requests = self.slow_requests();
        if *slow_requests > 0 {
            return false;
        }
        if let Some(place) = place {
            place.send(ping);
        }
        true
    }
}

/// Counts a slow request until it is dropped.
pub(super) struct SlowRequest(Arc<Liveness>);

impl Drop for SlowRequest {
    fn drop(&mut self) {
        *self.0.slow_requests() -= 1;
    }
}

impl ReverseRelay {
    fn waiting(&self) -> MutexGuard<'_, WaitingFrames> {
        self.waiting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queues a frame without waiting for room: if there is none, the frame
    /// waits behind the others that found none, and the caller goes on. When
    /// too much waits already, the connection ends: modules can go on asking
    /// questions while the service takes no answers, and those must not fill
    /// the memory.
    pub(super) fn queue_frame(&self, frame: SubcFrame) {
        let mut waiting = self.waiting();
        let is_first = waiting.frames.is_empty();
        let frame = if is_first {
            match self.tx.try_send(frame) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full(frame)) => frame,
                Err(error @ mpsc::error::TrySendError::Closed(_)) => {
                    tracing::error!(target: "relay", "failed to send relay frame: {error}");
                    return;
                }
            }
        } else {
            frame
        };
        if waiting.bytes >= MAX_WAITING_BYTES {
            tracing::warn!(
                "ending the subc connection: {} frames wait to be written",
                waiting.frames.len()
            );
            let _ = self.shutdown.send(true);
            return;
        }
        waiting.bytes += waiting_bytes(&frame);
        waiting.frames.push_back(frame);
        if is_first {
            tokio::spawn(self.clone().send_waiting());
        }
    }

    /// Sends the waiting frames until there are none. When there is no room for
    /// a long time, that is a sign of a dead connection, like a request that
    /// finds none.
    async fn send_waiting(self) {
        loop {
            let mut room = std::pin::pin!(self.tx.reserve());
            let place = loop {
                match time::timeout(SUBC_RESPONSE_TIMEOUT, &mut room).await {
                    Ok(place) => break place,
                    Err(_elapsed) => self.probe(),
                }
            };
            let mut waiting = self.waiting();
            // Without a place the connection is over, and with it its frames.
            let (Ok(place), Some(frame)) = (place, waiting.frames.pop_front()) else {
                *waiting = WaitingFrames::default();
                return;
            };
            waiting.bytes -= waiting_bytes(&frame);
            place.send(frame);
            if waiting.frames.is_empty() {
                return;
            }
        }
    }

    /// Probes the service whenever it sends nothing for `QUIET_LIMIT`, until no
    /// call is open on a route any more. The caller has registered one and holds
    /// the lock of `calls`, under which this also finds that there are none.
    fn watch_calls(&self) {
        if self.liveness.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let relay = self.clone();
        tokio::spawn(async move {
            loop {
                let frames = relay.liveness.frames.load(Ordering::Acquire);
                time::sleep(QUIET_LIMIT).await;
                {
                    let calls = relay.calls.lock().await;
                    if !calls.keys().any(|(channel, ..)| *channel != 0) {
                        relay.liveness.watching.store(false, Ordering::Release);
                        return;
                    }
                }
                if relay.liveness.frames.load(Ordering::Acquire) == frames {
                    relay.probe();
                }
            }
        });
    }

    /// Finds out whether the service still sends anything, after a request got
    /// no answer in time or an open call heard nothing for long. Ends the
    /// connection if it doesn't.
    pub(super) fn probe(&self) {
        // The next request without an answer tries again, and so does
        // `watch_calls`.
        if *self.liveness.slow_requests() > 0 || self.liveness.probing.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let relay = self.clone();
        let frames = relay.liveness.frames.load(Ordering::Acquire);
        tokio::spawn(async move {
            relay.end_if_silent(frames).await;
            relay.liveness.probing.store(false, Ordering::Release);
        });
    }

    /// Ends the connection unless the service sends something within the probe
    /// window. `frames` is how many frames it had sent when the probe began.
    async fn end_if_silent(&self, frames: u64) {
        let window_end = time::Instant::now() + DEFAULT_LIVENESS_PROBE_WINDOW;
        let Ok(ping) = build_frame(FrameType::Ping, control_flags(), 0, 0, 0, Vec::new()) else {
            return;
        };
        // A Ping that can't be sent doesn't prove anything. The silence does.
        let place = time::timeout_at(window_end, self.tx.reserve()).await;
        if !self
            .liveness
            .queue_ping(place.ok().and_then(std::result::Result::ok), ping)
        {
            return;
        }
        time::sleep_until(window_end).await;
        if self.liveness.frames.load(Ordering::Acquire) == frames {
            tracing::warn!(
                "ending the subc connection: the service sent nothing for {DEFAULT_LIVENESS_PROBE_WINDOW:?} after a Ping"
            );
            let _ = self.shutdown.send(true);
        }
    }
}

impl Drop for SubcConnection {
    /// The reader and the writer run on their own and would keep the
    /// connection open.
    fn drop(&mut self) {
        let _ = self.relay.shutdown.send(true);
    }
}

impl SubcConnection {
    /// Registers `frame`'s reply queue and queues the frame for the writer,
    /// which has to have room for it before `deadline`. For a control request
    /// that the service handles in its reading loop, the second value is to be
    /// kept until the answer is here or is given up.
    ///
    /// Fails with [`RelayNotSent`] when this connection or the frame's route has
    /// already ended, the writer is gone or the queue stayed full: in all cases
    /// the frame never left this process.
    pub(super) async fn register_and_send(
        &self,
        frame: SubcFrame,
        opening: Option<RouteOpening>,
        deadline: time::Instant,
    ) -> Result<(mpsc::Receiver<SubcReply>, Option<SlowRequest>)> {
        let key = (frame.header.channel, frame.header.epoch, frame.header.corr);
        let (reply_tx, reply_rx) = mpsc::channel(PENDING_FRAME_BUFFER + 1);
        // The service opens a route beside its reading loop.
        let is_slow = key.0 == 0 && opening.is_none();
        let pending_request = PendingRequest {
            reply: reply_tx,
            opening,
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
            if key.0 != 0 {
                self.relay.watch_calls();
            }
        }
        if is_slow {
            let slow_request = self.relay.liveness.queue_slow_request(place, frame);
            return Ok((reply_rx, Some(slow_request)));
        }
        place.send(frame);
        Ok((reply_rx, None))
    }

    pub(super) fn probe(&self) {
        self.relay.probe();
    }
}

/// Sends `frame` and returns its answer. `wait` covers both, the time until
/// the frame is queued and the time until the answer is here.
pub(super) async fn await_terminal(
    connection: &SubcConnection,
    frame: SubcFrame,
    wait: Duration,
    opening: Option<RouteOpening>,
) -> Result<SubcFrame> {
    await_terminal_until(connection, frame, time::Instant::now() + wait, opening).await
}

pub(super) async fn await_terminal_until(
    connection: &SubcConnection,
    frame: SubcFrame,
    deadline: time::Instant,
    opening: Option<RouteOpening>,
) -> Result<SubcFrame> {
    let wait = deadline.saturating_duration_since(time::Instant::now());
    let key = (frame.header.channel, frame.header.epoch, frame.header.corr);
    let retain_late_route_open = opening.is_some();
    let (mut reply_rx, slow_request) = connection
        .register_and_send(frame, opening, deadline)
        .await?;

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

/// Writes the queued frames until `shutdown` is sent, or a write fails or takes
/// too long. The reader ends when this does.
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
        let mut next = Some(frame);
        while let Some(frame) = next {
            if !is_written(write_frame(&mut writer, &frame)).await {
                return;
            }
            next = rx.try_recv().ok();
        }
        if !is_written(writer.flush()).await {
            return;
        }
    }
}

/// Whether `write` succeeded in time. A service that takes nothing any more may
/// still send, and then only this ends the wait of everything behind the write.
async fn is_written<E: std::fmt::Display>(
    write: impl Future<Output = std::result::Result<(), E>>,
) -> bool {
    match time::timeout(WRITE_LIMIT, write).await {
        Ok(Ok(())) => return true,
        Ok(Err(error)) => tracing::error!("subc write failed: {error}"),
        Err(_elapsed) => {
            tracing::error!("subc write failed: the service took nothing for {WRITE_LIMIT:?}");
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::AtomicUsize,
        task::{Context, Poll},
    };
    use test_support::{fill_the_queue, install, tool_call};
    use tokio::io::{DuplexStream, ReadBuf};

    /// Counts the reads that got something.
    struct CountsReads(DuplexStream, Arc<AtomicUsize>);

    impl AsyncRead for CountsReads {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<stdio::Result<()>> {
            let filled = buf.filled().len();
            let read = Pin::new(&mut self.0).poll_read(cx, buf);
            if buf.filled().len() > filled {
                self.1.fetch_add(1, Ordering::SeqCst);
            }
            read
        }
    }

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
        open_provider_route(
            subc,
            "aft",
            &identity,
            None,
            Arc::clone(session),
            None,
            RouteOpenTiming::Control,
        )
        .await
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
    }

    /// No other request is there to notice the silence.
    #[tokio::test(start_paused = true)]
    async fn a_single_call_on_a_dead_connection_comes_to_an_end() {
        let (subc, stream) = test_support::connect();
        let (_answers, _received) = play(stream, false);
        let route = install(&subc, 7).await;
        let call = tool_call(&subc, route, b"{}".to_vec());
        let mut call = subc.request_route_frames(route, call).await.unwrap();

        let settled = time::timeout(Duration::from_secs(60 * 60), call.recv()).await;
        let settled = settled.expect("the call ends").unwrap();
        assert!(settled.gateway_outcome_unknown);
        assert!(subc.connection().is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_may_take_hours_while_the_service_answers_pings() {
        let (subc, stream) = test_support::connect();
        let (answers, mut received) = play(stream, true);
        let route = install(&subc, 7).await;
        let call = tool_call(&subc, route, b"{}".to_vec());
        let corr = call.header.corr;
        let mut call = subc.request_route_frames(route, call).await.unwrap();
        time::sleep(Duration::from_secs(2 * 60 * 60)).await;
        assert!(call.try_recv().is_err());
        assert!(!subc.connection().is_closed());
        assert!(received_types(&mut received).contains(&FrameType::Ping));

        let answer = build_frame(FrameType::Response, data_flags(), 7, 1, corr, Vec::new());
        answers.send(answer.unwrap()).unwrap();
        let answer = call.recv().await.unwrap();
        assert_eq!(answer.header.ty, FrameType::Response);
        time::sleep(QUIET_LIMIT).await;
        received_types(&mut received);
        time::sleep(Duration::from_secs(60 * 60)).await;
        assert!(received_types(&mut received).is_empty(), "nothing is open");
    }

    /// The service handles a control request in its reading loop, and reaches
    /// a Ping behind one only afterwards.
    #[tokio::test(start_paused = true)]
    async fn a_ping_never_waits_behind_a_control_request() {
        let (subc, mut stream) = test_support::connect();
        let service = tokio::spawn(async move {
            let mut received = Vec::new();
            while let Ok(Some(frame)) = read_frame(&mut stream).await {
                received.push(frame.header.ty);
                if frame.header.ty != FrameType::Request {
                    continue;
                }
                time::sleep(DEFAULT_LIVENESS_PROBE_WINDOW * 2).await;
                let list = ClientControlResponse::CatalogList {
                    generation: 1,
                    modules: vec![],
                    subc_ops: vec![],
                };
                let list = build_frame(
                    FrameType::Response,
                    control_flags(),
                    0,
                    0,
                    frame.header.corr,
                    serde_json::to_vec(&list).unwrap(),
                );
                write_frame(&mut stream, &list.unwrap()).await.unwrap();
            }
            received
        });

        let connection = subc.connection();
        // The probe's own task runs once this one waits, behind the request.
        connection.probe();
        catalog_list(&subc).await.unwrap();
        // While a request is open already, there is no probe at all.
        let list = tokio::spawn({
            let subc = subc.clone();
            async move { catalog_list(&subc).await.map(|_| ()) }
        });
        time::sleep(Duration::from_millis(1)).await;
        connection.probe();
        list.await.unwrap().unwrap();
        assert!(!connection.is_closed());

        drop((connection, subc));
        assert_eq!(
            service.await.unwrap(),
            [FrameType::Request, FrameType::Request]
        );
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

    /// The connection's reader owes the service an answer that finds no room.
    /// It has to go on reading, or it can't see that the connection is dead.
    #[tokio::test(start_paused = true)]
    async fn a_reader_with_something_to_send_does_not_hide_a_dead_connection() {
        let (subc, mut service) = test_support::connect();
        let connection = subc.connection();
        let session = Arc::new(RelaySession::new("session".to_owned()));
        let route = install(&subc, 7).await;
        let open_corr = subc.next_corr().unwrap() + 1;
        let opening = tokio::spawn({
            let (subc, session) = (subc.clone(), Arc::clone(&session));
            async move { open(&subc, &session).await }
        });
        time::sleep(Duration::from_millis(1)).await;
        let accepted = fill_the_queue(&subc, route).await;
        assert!(opening.await.unwrap().is_err());

        // Too late, so the gateway has to close the route again.
        let opened = ClientControlResponse::RouteOpen {
            request_window: None,
            watch_window: None,
            route_channel: 9,
            route_epoch: 1,
        };
        let opened = build_frame(
            FrameType::Response,
            control_flags(),
            0,
            0,
            open_corr,
            serde_json::to_vec(&opened).unwrap(),
        );
        write_frame(&mut service, &opened.unwrap()).await.unwrap();
        after_the_window().await;
        assert!(!connection.is_closed(), "it did send something");
        assert_eq!(connection.pending.lock().await.len(), accepted.len());

        let call = tool_call(&subc, route, b"{}".to_vec());
        assert!(subc.request_route_frames(route, call).await.is_err());
        after_the_window().await;
        assert!(connection.is_closed());
        for mut replies in accepted {
            assert!(replies.recv().await.unwrap().gateway_outcome_unknown);
        }
    }

    /// The service reads nothing but goes on sending questions. Each of them
    /// shows that it is still there, so only the amount of answers that wait can
    /// end the connection.
    #[tokio::test(start_paused = true)]
    async fn answers_that_the_service_never_takes_do_not_pile_up() {
        let (subc, mut service) = test_support::connect();
        let connection = subc.connection();
        install(&subc, 7).await;
        let started = time::Instant::now();
        // The refusal names the method.
        let question = serde_json::json!({ "method": "x".repeat(1 << 16) });
        let question = serde_json::to_vec(&question).unwrap();
        let mut asked = 0;
        while !connection.is_closed() {
            asked += 1;
            assert!(asked < 1000, "all the refusals are kept");
            let body = question.clone();
            let frame = build_frame(FrameType::Request, data_flags(), 7, 1, asked, body);
            if write_frame(&mut service, &frame.unwrap()).await.is_err() {
                break;
            }
        }
        time::sleep(Duration::from_millis(1)).await;
        assert!(connection.is_closed());
        assert!(started.elapsed() < SUBC_RESPONSE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_service_that_sends_but_takes_nothing_does_not_keep_calls_waiting() {
        let (subc, mut service) = test_support::connect();
        let connection = subc.connection();
        let route = install(&subc, 7).await;
        let accepted = fill_the_queue(&subc, route).await;
        for _ in 0..2 * WRITE_LIMIT.as_secs() {
            let pong = build_frame(FrameType::Pong, control_flags(), 0, 0, 0, Vec::new());
            let _ = write_frame(&mut service, &pong.unwrap()).await;
            time::sleep(Duration::from_secs(1)).await;
        }
        assert!(connection.is_closed());
        for mut replies in accepted {
            assert!(replies.recv().await.unwrap().gateway_outcome_unknown);
        }
    }

    #[tokio::test]
    async fn frames_that_arrive_together_are_read_together() {
        let (gateway, mut service) = tokio_io::duplex(1 << 16);
        let mut frames = Vec::new();
        for progress in 0..50 {
            let body = format!(r#"{{"progress":{progress}}}"#).into_bytes();
            let frame = build_frame(FrameType::Push, data_flags(), 7, 1, 1, body).unwrap();
            write_frame(&mut frames, &frame).await.unwrap();
        }
        // The last frame arrives in two parts.
        let (first, last) = frames.split_at(frames.len() - 5);
        service.write_all(first).await.unwrap();

        let reads = Arc::new(AtomicUsize::new(0));
        let (events, _) = broadcast::channel(SUBC_EVENT_BUFFER);
        let (connection, reader) = SubcConnection::start_on(
            CountsReads(gateway, Arc::clone(&reads)),
            tokio_io::sink(),
            DaemonLink::default(),
            events.clone(),
            None,
        );
        let subc = SubcClient::with_connection(connection, events);
        let route = install(&subc, 7).await;
        let call = tool_call(&subc, route, b"{}".to_vec());
        assert_eq!(call.header.corr, 1);
        let mut replies = subc.request_route_frames(route, call).await.unwrap();

        for expected in 0..50 {
            if expected == 49 {
                service.write_all(last).await.unwrap();
            }
            let progress = replies.recv().await.unwrap();
            let progress: RouteToolProgress = serde_json::from_slice(&progress.body).unwrap();
            assert_eq!(progress.progress, f64::from(expected));
        }
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        drop(service);
        reader.await.unwrap();
    }
}
