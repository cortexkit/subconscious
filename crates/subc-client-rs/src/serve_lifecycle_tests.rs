use super::*;
use std::task::{Context, Poll};
use tokio::io::{DuplexStream, ReadBuf};
use tokio::sync::Notify;

#[test]
fn registration_channel_goodbye_exits_zero() {
    assert_eq!(
        registration_channel_exit_code(&Ok(ConnectionEnd::Goodbye)),
        0
    );
}

#[test]
fn registration_channel_reset_exits_nonzero() {
    assert_eq!(registration_channel_exit_code(&Ok(ConnectionEnd::Reset)), 1);
}

#[test]
fn registration_channel_eof_exits_nonzero() {
    assert_eq!(registration_channel_exit_code(&Ok(ConnectionEnd::Eof)), 1);
}

#[test]
fn registration_channel_closed_exits_nonzero() {
    assert_eq!(
        registration_channel_exit_code(&Ok(ConnectionEnd::Closed)),
        1
    );
}

#[test]
fn registration_channel_error_exits_nonzero() {
    assert_eq!(
        registration_channel_exit_code(&Err(SubcModuleError::WriterClosed)),
        1
    );
}

struct Echo;
#[async_trait]
impl ModuleHandler for Echo {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
}

#[derive(Clone, Default)]
struct EndRecorder(Arc<Mutex<Vec<ConnectionEnd>>>);

#[async_trait]
impl ModuleHandler for EndRecorder {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }

    async fn on_connection_end(&self, end: ConnectionEnd) {
        self.0.lock().unwrap().push(end);
    }
}

fn ack() -> ModuleHelloAckBody {
    ModuleHelloAckBody {
        resume_token: None,
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: Vec::new(),
        subc_capabilities: Vec::new(),
        storage: None,
        machine_id: None,
    }
}

#[tokio::test]
async fn machine_copy_facts_reach_the_module_over_registration() {
    let system = "ef".repeat(32);
    for (facts, expected) in [
        (serde_json::json!({}), None),
        (
            serde_json::json!({"system": system, "counts_since_ms": 19, "counts_again_ms": 18}),
            Some(system.as_str()),
        ),
    ] {
        let (client, mut daemon) = tokio::io::duplex(8192);
        let serving = tokio::spawn(register_connection(
            client,
            ModuleManifest::builder("test", "0.1.0").build(),
            Echo,
            ServeOptions::default(),
        ));
        let hello = read_frame(&mut daemon).await.unwrap().unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let mut reply = serde_json::to_value(ack()).unwrap();
        reply
            .as_object_mut()
            .unwrap()
            .extend(facts.as_object().unwrap().clone());
        reply["machine_id"] = serde_json::json!("0123456789abcdef0123456789abcdef");
        let frame = Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            hello.header.corr,
            serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
        write_frame(&mut daemon, &frame).await.unwrap();
        let (handle, serve) = serving.await.unwrap().unwrap().unwrap();
        assert_eq!(
            handle.machine_id().map(MachineId::as_str),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(handle.system(), expected);
        assert_eq!(handle.counts_since_ms(), expected.map(|_| 19));
        assert_eq!(handle.counts_again_ms(), expected.map(|_| 18));
        drop(daemon);
        serve.await.unwrap();
    }
}

fn start<R, W, H>(
    reader: R,
    writer: W,
    handler: H,
    options: ServeOptions,
) -> (
    ModuleHandle,
    tokio::task::JoinHandle<Result<(), SubcModuleError>>,
)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    H: ModuleHandler,
{
    let (tx, rx) = mpsc::channel(EGRESS_BUFFER);
    let handle = ModuleHandle::new(
        &ack(),
        tx.clone(),
        123,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    handle.install_route(handle.route_handle(1, 1)).unwrap();
    let future = connection_serve_future_with_options(
        reader,
        tx,
        Arc::new(handler),
        handle.clone(),
        tokio::spawn(drain_writer(writer, rx)),
        options,
        None,
    );
    (handle, tokio::spawn(future))
}

fn connected<H: ModuleHandler>(
    handler: H,
    options: ServeOptions,
) -> (
    DuplexStream,
    tokio::task::JoinHandle<Result<(), SubcModuleError>>,
) {
    let (module, daemon) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(module);
    let (_, future) = start(reader, writer, handler, options);
    (daemon, future)
}

async fn request(daemon: &mut DuplexStream) {
    let frame = Frame::build(
        FrameType::Request,
        data_flags(),
        1,
        1,
        42,
        b"request".to_vec(),
    )
    .unwrap();
    write_frame(daemon, &frame).await.unwrap();
}

async fn receive(daemon: &mut DuplexStream) -> Frame {
    timeout(Duration::from_secs(3), read_frame(daemon))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn connector(host: &str, bind: &str) {
    let listener = tokio::net::TcpListener::bind((bind, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stream = connect_endpoint(host, port).await.unwrap();
    let (accepted, _) = listener.accept().await.unwrap();
    assert_eq!(stream.peer_addr().unwrap(), accepted.local_addr().unwrap());
}

#[tokio::test]
async fn connector_unbracketed_ipv6() {
    connector("::1", "::1").await;
}
#[tokio::test]
async fn connector_bracketed_ipv6() {
    connector("[::1]", "::1").await;
}
#[tokio::test]
async fn connector_ipv4() {
    connector("127.0.0.1", "127.0.0.1").await;
}
#[tokio::test]
async fn connector_localhost() {
    connector("localhost", "127.0.0.1").await;
}

struct Panics;
#[async_trait]
impl ModuleHandler for Panics {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        tokio::task::yield_now().await;
        panic!("private request data");
    }
}

#[tokio::test]
async fn handler_panic_sends_redacted_correlated_error_and_fails_serve() {
    let (mut daemon, serve) = connected(Panics, ServeOptions::default());
    request(&mut daemon).await;
    let frame = receive(&mut daemon).await;
    assert_eq!(
        (
            frame.header.ty,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr
        ),
        (FrameType::Error, 1, 1, 42)
    );
    let error: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(error.code, "internal");
    assert_eq!(error.message, "module handler panicked");
    assert!(!String::from_utf8_lossy(&frame.body).contains("private request data"));
    assert!(matches!(
        timeout(Duration::from_secs(3), serve)
            .await
            .unwrap()
            .unwrap(),
        Err(SubcModuleError::HandlerPanic)
    ));
    assert!(read_frame(&mut daemon).await.unwrap().is_none());
}

#[tokio::test]
async fn terminal_send_failure_is_reported_to_dispatcher() {
    let dispatcher = RequestDispatcher::new();
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let handle = ModuleHandle::new(
        &ack(),
        tx.clone(),
        124,
        CancellationToken::new(),
        tokio::runtime::Handle::current(),
    );
    handle.install_route(handle.route_handle(1, 1)).unwrap();
    let frame = Frame::build(FrameType::Request, data_flags(), 1, 1, 42, Vec::new()).unwrap();
    spawn_data_request(frame, tx, Arc::new(Echo), dispatcher.clone(), handle)
        .await
        .unwrap();
    timeout(Duration::from_secs(1), dispatcher.failed.cancelled())
        .await
        .unwrap();
    assert!(matches!(
        dispatcher.take_failure(),
        Some(SubcModuleError::WriterClosed)
    ));
}

struct Reply(HandlerOutcome);
#[async_trait]
impl ModuleHandler for Reply {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        self.0.clone()
    }
}

async fn reply(outcome: HandlerOutcome) -> Frame {
    let stop = ModuleStopHandle::new();
    let (mut daemon, serve) = connected(
        Reply(outcome),
        ServeOptions::default().with_stop_handle(stop.clone()),
    );
    request(&mut daemon).await;
    let response = receive(&mut daemon).await;
    stop.stop();
    assert_eq!(receive(&mut daemon).await.header.ty, FrameType::Goodbye);
    serve.await.unwrap().unwrap();
    response
}

fn assert_oversized(frame: Frame, size: usize) {
    assert_eq!(
        (
            frame.header.ty,
            frame.header.channel,
            frame.header.epoch,
            frame.header.corr
        ),
        (FrameType::Error, 1, 1, 42)
    );
    assert!(!frame.header.flags.is_binary());
    let error: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(error.code, "frame_too_large");
    assert_eq!(
        error.detail,
        Some(serde_json::json!({"size": size, "limit": subc_protocol::MAX_DELIVERED_FRAME_LEN}))
    );
}

#[tokio::test]
async fn response_at_limit_is_sent_and_one_byte_over_gets_fallback() {
    let len = subc_protocol::MAX_DELIVERED_FRAME_LEN - subc_protocol::HEADER_LEN;
    let frame = reply(HandlerOutcome::Response(vec![b'x'; len])).await;
    assert_eq!(frame.header.ty, FrameType::Response);
    assert_eq!(frame.body, vec![b'x'; len]);
    assert_oversized(
        reply(HandlerOutcome::Response(vec![b'x'; len + 1])).await,
        subc_protocol::MAX_DELIVERED_FRAME_LEN + 1,
    );
}

#[tokio::test]
async fn error_at_limit_is_sent_and_one_byte_over_gets_fallback() {
    let overhead = serde_json::to_vec(&ErrorBody::new("test", ""))
        .unwrap()
        .len();
    let len = subc_protocol::MAX_DELIVERED_FRAME_LEN - subc_protocol::HEADER_LEN - overhead;
    let frame = reply(HandlerOutcome::Error {
        code: "test".into(),
        message: "x".repeat(len),
    })
    .await;
    assert_eq!(frame.header.ty, FrameType::Error);
    assert_eq!(
        frame.body.len() + subc_protocol::HEADER_LEN,
        subc_protocol::MAX_DELIVERED_FRAME_LEN
    );
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&frame.body)
            .unwrap()
            .message,
        "x".repeat(len)
    );
    assert_oversized(
        reply(HandlerOutcome::Error {
            code: "test".into(),
            message: "x".repeat(len + 1),
        })
        .await,
        subc_protocol::MAX_DELIVERED_FRAME_LEN + 1,
    );
}

#[tokio::test]
async fn detailed_error_over_limit_gets_fallback() {
    let outcome = HandlerOutcome::ErrorWithDetail {
        code: "test".into(),
        message: "error".into(),
        detail: serde_json::json!({"data": "x".repeat(subc_protocol::MAX_DELIVERED_FRAME_LEN)}),
    };
    let size = if let HandlerOutcome::ErrorWithDetail {
        code,
        message,
        detail,
    } = &outcome
    {
        subc_protocol::HEADER_LEN
            + serde_json::to_vec(&ErrorBody::new(code, message).with_detail(detail.clone()))
                .unwrap()
                .len()
    } else {
        unreachable!()
    };
    assert_oversized(reply(outcome).await, size);
}

struct Held {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}
#[async_trait]
impl ModuleHandler for Held {
    async fn handle(&self, ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        self.entered.notify_one();
        tokio::select! {
            () = ctx.cancelled() => return HandlerOutcome::Response(b"cancelled".to_vec()),
            () = self.release.notified() => {},
        }
        HandlerOutcome::Response(b"finished".to_vec())
    }
}

#[tokio::test]
async fn external_stop_finishes_inflight_handler_then_sends_goodbye() {
    let stop = ModuleStopHandle::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (mut daemon, serve) = connected(
        Held {
            entered: entered.clone(),
            release: release.clone(),
        },
        ServeOptions::default().with_stop_handle(stop.clone()),
    );
    request(&mut daemon).await;
    entered.notified().await;
    stop.stop();
    tokio::task::yield_now().await;
    assert!(!serve.is_finished());
    release.notify_one();
    assert_eq!(receive(&mut daemon).await.body, b"finished");
    assert_eq!(receive(&mut daemon).await.header.ty, FrameType::Goodbye);
    serve.await.unwrap().unwrap();
    assert!(read_frame(&mut daemon).await.unwrap().is_none());
}

#[tokio::test]
async fn late_reply_after_route_goodbye_does_not_fail_the_connection() {
    let entered = Arc::new(Notify::new());
    let (mut daemon, serve) = connected(
        Held {
            entered: entered.clone(),
            release: Arc::new(Notify::new()),
        },
        ServeOptions::default(),
    );
    request(&mut daemon).await;
    entered.notified().await;
    let goodbye = Frame::build(FrameType::Goodbye, data_flags(), 1, 1, 0, Vec::new()).unwrap();
    write_frame(&mut daemon, &goodbye).await.unwrap();
    tokio::task::yield_now().await;
    let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, 99, Vec::new()).unwrap();
    write_frame(&mut daemon, &ping).await.unwrap();
    let pong = receive(&mut daemon).await;
    assert_eq!((pong.header.ty, pong.header.corr), (FrameType::Pong, 99));
    let goodbye = Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 0, Vec::new()).unwrap();
    write_frame(&mut daemon, &goodbye).await.unwrap();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn external_stop_during_handshake_sends_goodbye_and_tears_down() {
    let manifest = ModuleManifest::builder("test", "0.1.0").build();
    let stop = ModuleStopHandle::new();
    let (module, mut daemon) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(register_connection(
        module,
        manifest,
        Echo,
        ServeOptions::default().with_stop_handle(stop.clone()),
    ));
    assert_eq!(receive(&mut daemon).await.header.ty, FrameType::Hello);
    stop.stop();
    assert_eq!(receive(&mut daemon).await.header.ty, FrameType::Goodbye);
    assert!(task.await.unwrap().unwrap().is_none());
    assert!(read_frame(&mut daemon).await.unwrap().is_none());
}

#[tokio::test]
async fn already_stopped_does_not_read_connection_file() {
    let stop = ModuleStopHandle::new();
    stop.stop();
    let manifest = ModuleManifest::builder("test", "0.1.0").build();
    ServeOptions::default()
        .with_stop_handle(stop)
        .serve_with(Path::new("nonexistent-connection-file"), manifest, Echo)
        .await
        .unwrap();
}

struct NeverFinishes {
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

#[async_trait]
impl ModuleHandler for NeverFinishes {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        struct OnDrop(Arc<AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _guard = OnDrop(self.dropped.clone());
        self.entered.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn external_stop_aborts_over_budget_handler_and_tears_down() {
    let entered = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let stop = ModuleStopHandle::new();
    let budget = Duration::from_millis(50);
    let (mut daemon, serve) = connected(
        NeverFinishes {
            entered: entered.clone(),
            dropped: dropped.clone(),
        },
        ServeOptions::default()
            .with_stop_handle(stop.clone())
            .with_writer_drain_timeout(budget),
    );
    request(&mut daemon).await;
    entered.notified().await;
    let started = Instant::now();
    stop.stop();
    assert_eq!(receive(&mut daemon).await.header.ty, FrameType::Goodbye);
    // The module shuts down its sending side after GOODBYE, then keeps
    // reading until the daemon closes. Close like a real daemon, so the
    // elapsed time measures the handler budget alone, not the drain deadline.
    assert!(read_frame(&mut daemon).await.unwrap().is_none());
    drop(daemon);
    serve.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), budget);
    assert!(dropped.load(Ordering::SeqCst));
}

/// How the module ends its own connection in
/// `module_close_sends_eof_and_waits_for_the_daemon_to_close`.
#[derive(Debug)]
enum ModuleEnds {
    /// An internal close through `ModuleHandle::close_connection`.
    Close,
    /// A frame header the module cannot decode, which fails serving.
    ProtocolError,
}

// The module must shut down its sending side (the daemon reads EOF) and keep
// reading until the daemon closes, so the daemon sees no reset from unread data.
#[tokio::test]
async fn module_close_sends_eof_and_waits_for_the_daemon_to_close() {
    for ends in [ModuleEnds::Close, ModuleEnds::ProtocolError] {
        let (module, mut daemon) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(module);
        let (handle, serve) = start(
            reader,
            writer,
            Echo,
            ServeOptions::default().with_writer_drain_timeout(Duration::from_secs(30)),
        );
        match ends {
            ModuleEnds::Close => handle.close_connection(),
            ModuleEnds::ProtocolError => {
                // Byte 4 is the protocol version; zero is not a supported one.
                daemon
                    .write_all(&[0u8; subc_protocol::HEADER_LEN])
                    .await
                    .unwrap();
            }
        }
        let eof = timeout(Duration::from_secs(3), read_frame(&mut daemon))
            .await
            .unwrap_or_else(|_| panic!("{ends:?}: module must shut down its sending side"));
        assert!(eof.unwrap().is_none(), "{ends:?}: expected EOF");
        // A daemon frame sent now is unread data the module must drain.
        let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, 5, Vec::new()).unwrap();
        write_frame(&mut daemon, &ping).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !serve.is_finished(),
            "{ends:?}: module closed before the daemon did"
        );
        drop(daemon);
        let result = timeout(Duration::from_secs(3), serve)
            .await
            .unwrap_or_else(|_| panic!("{ends:?}: serve must end once the daemon closes"))
            .unwrap();
        match ends {
            ModuleEnds::Close => result.unwrap(),
            ModuleEnds::ProtocolError => assert!(
                matches!(
                    result,
                    Err(SubcModuleError::FrameIo(FrameIoError::DecodeHeader(_)))
                ),
                "{result:?}"
            ),
        }
    }
}

struct PanickingHealth;
#[async_trait]
impl ModuleHandler for PanickingHealth {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }
    async fn health(&self) -> HealthReport {
        panic!("private health data");
    }
}

#[tokio::test]
async fn health_panic_sends_redacted_error_and_fails_serve() {
    let (mut daemon, serve) = connected(PanickingHealth, ServeOptions::default());
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        43,
        serde_json::to_vec(&ModuleControlRequest::HealthCheck {}).unwrap(),
    )
    .unwrap();
    write_frame(&mut daemon, &frame).await.unwrap();
    let frame = receive(&mut daemon).await;
    assert_eq!(
        (frame.header.ty, frame.header.channel, frame.header.corr),
        (FrameType::Error, 0, 43)
    );
    let error: ErrorBody = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(error.code, "internal");
    assert_eq!(error.message, "module handler panicked");
    assert!(matches!(
        serve.await.unwrap(),
        Err(SubcModuleError::HandlerPanic)
    ));
}

struct ReadError(io::ErrorKind);
impl AsyncRead for ReadError {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::from(self.0)))
    }
}

struct FlushError(io::ErrorKind);
impl AsyncWrite for FlushError {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::from(self.0)))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn idle_eof_is_ok() {
    let (handle, serve) = start(
        tokio::io::empty(),
        tokio::io::sink(),
        Echo,
        ServeOptions::default(),
    );
    serve.await.unwrap().unwrap();
    assert!(handle.is_closed());
}

#[tokio::test]
async fn read_disconnects_end_the_connection_as_reset() {
    for kind in [
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::BrokenPipe,
    ] {
        let recorder = EndRecorder::default();
        let (handle, serve) = start(
            ReadError(kind),
            tokio::io::sink(),
            recorder.clone(),
            ServeOptions::default(),
        );
        serve.await.unwrap().unwrap();
        assert_eq!(*recorder.0.lock().unwrap(), [ConnectionEnd::Reset]);
        assert!(handle.is_closed());
    }
}

#[tokio::test]
async fn write_disconnect_while_read_side_open_ends_the_connection_as_reset() {
    for kind in [
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
    ] {
        let (module, mut daemon) = tokio::io::duplex(1024);
        let recorder = EndRecorder::default();
        let (handle, serve) = start(
            module,
            FlushError(kind),
            recorder.clone(),
            ServeOptions::default(),
        );
        request(&mut daemon).await;
        timeout(Duration::from_secs(3), serve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(*recorder.0.lock().unwrap(), [ConnectionEnd::Reset]);
        assert!(handle.is_closed());
    }
}

#[tokio::test]
async fn non_disconnect_transport_failures_remain_errors() {
    let kind = io::ErrorKind::PermissionDenied;
    let recorder = EndRecorder::default();
    let (_, serve) = start(
        ReadError(kind),
        tokio::io::sink(),
        recorder.clone(),
        ServeOptions::default(),
    );
    assert!(
        matches!(serve.await.unwrap(), Err(SubcModuleError::FrameIo(FrameIoError::Io(error))) if error.kind() == kind)
    );
    assert!(recorder.0.lock().unwrap().is_empty());

    let (module, mut daemon) = tokio::io::duplex(1024);
    let (_, serve) = start(
        module,
        FlushError(kind),
        recorder.clone(),
        ServeOptions::default(),
    );
    request(&mut daemon).await;
    assert!(
        matches!(timeout(Duration::from_secs(3), serve).await.unwrap().unwrap(), Err(SubcModuleError::FrameIo(FrameIoError::Io(error))) if error.kind() == kind)
    );
    assert!(recorder.0.lock().unwrap().is_empty());
}

struct HandshakeDisconnect {
    read_error: Option<io::ErrorKind>,
    write_error: Option<io::ErrorKind>,
}

impl AsyncRead for HandshakeDisconnect {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.read_error {
            Some(kind) => Poll::Ready(Err(io::Error::from(kind))),
            None => Poll::Pending,
        }
    }
}

impl AsyncWrite for HandshakeDisconnect {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(
            self.write_error
                .map_or(Ok(()), |kind| Err(io::Error::from(kind))),
        )
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn disconnect_before_hello_ack_remains_an_error_without_an_end_hook() {
    for (read_error, write_error) in [
        (Some(io::ErrorKind::ConnectionReset), None),
        (Some(io::ErrorKind::ConnectionAborted), None),
        (None, Some(io::ErrorKind::BrokenPipe)),
        (None, Some(io::ErrorKind::ConnectionReset)),
        (None, Some(io::ErrorKind::ConnectionAborted)),
    ] {
        let recorder = EndRecorder::default();
        let result = register_connection(
            HandshakeDisconnect {
                read_error,
                write_error,
            },
            ModuleManifest::builder("test", "0.1.0").build(),
            recorder.clone(),
            ServeOptions::default(),
        )
        .await;
        assert!(
            matches!(result, Err(SubcModuleError::FrameIo(FrameIoError::Io(error))) if Some(error.kind()) == read_error.or(write_error))
        );
        assert!(recorder.0.lock().unwrap().is_empty());
    }
}

#[test]
fn disconnect_classifier_covers_reset_abort_and_broken_pipe_only() {
    for (kind, expected) in [
        (io::ErrorKind::ConnectionReset, true),
        (io::ErrorKind::ConnectionAborted, true),
        (io::ErrorKind::BrokenPipe, true),
        (io::ErrorKind::ConnectionRefused, false),
        (io::ErrorKind::NotConnected, false),
        (io::ErrorKind::TimedOut, false),
        (io::ErrorKind::WouldBlock, false),
        (io::ErrorKind::Interrupted, false),
        (io::ErrorKind::UnexpectedEof, false),
        (io::ErrorKind::InvalidData, false),
        (io::ErrorKind::PermissionDenied, false),
        (io::ErrorKind::Other, false),
    ] {
        assert_eq!(is_disconnect(&io::Error::from(kind)), expected, "{kind:?}");
    }
}

#[cfg(windows)]
#[test]
fn windows_disconnect_codes_use_the_same_classifier() {
    for code in [10054, 10053, 109, 232] {
        let error = io::Error::from_raw_os_error(code);
        assert!(is_disconnect(&error), "{error:?}");
    }
}

#[test]
fn frame_io_display_has_one_context_prefix_and_preserves_its_source() {
    let error = SubcModuleError::FrameIo(FrameIoError::Io(io::Error::new(
        io::ErrorKind::ConnectionReset,
        "daemon reset",
    )));
    assert_eq!(error.to_string(), "frame I/O error: daemon reset");
    let source = error.source().unwrap();
    assert!(source.is::<FrameIoError>());
    assert!(source.source().unwrap().is::<io::Error>());
}

struct PendingAck {
    entered: Arc<Notify>,
    recorder: EndRecorder,
}

#[async_trait]
impl ModuleHandler for PendingAck {
    async fn handle(&self, _ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Response(body)
    }

    async fn on_hello_ack(&self, _ack: &ModuleHelloAckBody) {
        self.entered.notify_one();
        std::future::pending().await
    }

    async fn on_connection_end(&self, end: ConnectionEnd) {
        self.recorder.on_connection_end(end).await;
    }
}

// TCP flush normally completes before the ACK callback can run. Hold HELLO's
// flush open until the daemon has reset, then make a real socket write expose
// the reset. Only scheduling is controlled; the error comes from the OS.
struct AckRaceStream {
    stream: TcpStream,
    reset: tokio::sync::oneshot::Receiver<()>,
    reset_seen: bool,
    write_error: Arc<Mutex<Option<io::ErrorKind>>>,
}

impl AsyncRead for AckRaceStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for AckRaceStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.reset_seen {
            std::task::ready!(Pin::new(&mut self.reset).poll(cx))
                .expect("daemon must close before releasing the writer");
            self.reset_seen = true;
        }
        // A write may beat delivery of the RST. Retry without blocking the
        // executor until the socket exposes the daemon's abortive close.
        for _ in 0..16 {
            if let Err(error) =
                std::task::ready!(Pin::new(&mut self.stream).poll_write(cx, b"probe"))
            {
                *self.write_error.lock().unwrap() = Some(error.kind());
                return Poll::Ready(Err(error));
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn zero_linger_reset_during_ack_callback_ends_once_as_reset() {
    timeout(Duration::from_secs(5), async {
        for _ in 0..8 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (mut daemon, _) = listener.accept().await.unwrap();
            let (reset_tx, reset) = tokio::sync::oneshot::channel();
            let entered = Arc::new(Notify::new());
            let recorder = EndRecorder::default();
            let write_error = Arc::new(Mutex::new(None));
            let registration = tokio::spawn(register_connection(
                AckRaceStream {
                    stream,
                    reset,
                    reset_seen: false,
                    write_error: Arc::clone(&write_error),
                },
                ModuleManifest::builder("test", "0.1.0").build(),
                PendingAck {
                    entered: Arc::clone(&entered),
                    recorder: recorder.clone(),
                },
                ServeOptions::default(),
            ));
            assert_eq!(
                read_frame(&mut daemon).await.unwrap().unwrap().header.ty,
                FrameType::Hello
            );
            let ack_frame = Frame::build(
                FrameType::HelloAck,
                control_flags(),
                0,
                0,
                HELLO_CORR,
                serde_json::to_vec(&ack()).unwrap(),
            )
            .unwrap();
            write_frame(&mut daemon, &ack_frame).await.unwrap();
            entered.notified().await;
            socket2::SockRef::from(&daemon)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(daemon);
            reset_tx.send(()).unwrap();
            let (handle, serve) = registration.await.unwrap().unwrap().unwrap();
            assert!(matches!(
                *write_error.lock().unwrap(),
                Some(
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                )
            ));
            serve.await.unwrap();
            assert!(handle.is_closed());
            assert_eq!(*recorder.0.lock().unwrap(), [ConnectionEnd::Reset]);
        }
    })
    .await
    .expect("reset must cancel the pending ACK callback and end serving");
}

#[tokio::test]
async fn late_flush_reset_after_goodbye_preserves_goodbye_and_one_end_hook() {
    let goodbye = Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 0, Vec::new()).unwrap();
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &goodbye).await.unwrap();
    let recorder = EndRecorder::default();
    let (handle, serve) = start(
        std::io::Cursor::new(bytes),
        FlushError(io::ErrorKind::ConnectionReset),
        recorder.clone(),
        ServeOptions::default(),
    );
    serve.await.unwrap().unwrap();
    assert!(handle.is_closed());
    assert_eq!(*recorder.0.lock().unwrap(), [ConnectionEnd::Goodbye]);
}

#[tokio::test]
async fn orderly_eof_and_goodbye_allow_late_flush_disconnects() {
    for kind in [
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::ConnectionAborted,
    ] {
        let (_, serve) = start(
            tokio::io::empty(),
            FlushError(kind),
            Echo,
            ServeOptions::default(),
        );
        serve.await.unwrap().unwrap();
        let goodbye =
            Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 0, Vec::new()).unwrap();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &goodbye).await.unwrap();
        let (_, serve) = start(
            std::io::Cursor::new(bytes),
            FlushError(kind),
            Echo,
            ServeOptions::default(),
        );
        serve.await.unwrap().unwrap();
    }
}

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for LogCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                use std::fmt::Write;
                write!(&mut self.0, "{}={value:?} ", field.name()).unwrap();
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

#[tokio::test]
async fn eof_with_inflight_reply_and_broken_pipe_is_ok_and_logs_count_only() {
    let capture = LogCapture::default();
    let dispatch = tracing::Dispatch::new(capture.clone());
    let _guard = tracing::dispatcher::set_default(&dispatch);
    let entered = Arc::new(Notify::new());
    let (module, mut daemon) = tokio::io::duplex(1024);
    let (_, serve) = start(
        module,
        FlushError(io::ErrorKind::BrokenPipe),
        Held {
            entered: entered.clone(),
            release: Arc::new(Notify::new()),
        },
        ServeOptions::default(),
    );
    request(&mut daemon).await;
    entered.notified().await;
    daemon.shutdown().await.unwrap();
    serve.await.unwrap().unwrap();
    let logs = capture.0.lock().unwrap();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(
        logs[0].contains("daemon EOF: replies could not be delivered during drain"),
        "{logs:?}"
    );
    assert!(logs[0].contains("undelivered_replies=1"), "{logs:?}");
    assert!(!logs[0].contains("cancelled"));
}

struct StuckWriter(Arc<AtomicBool>);
impl Drop for StuckWriter {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
impl AsyncWrite for StuckWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Pending
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

#[tokio::test(start_paused = true)]
async fn configured_writer_drain_budget_is_honored_and_writer_is_aborted() {
    let dropped = Arc::new(AtomicBool::new(false));
    let budget = Duration::from_millis(37);
    let started = Instant::now();
    let (_, serve) = start(
        tokio::io::empty(),
        StuckWriter(dropped.clone()),
        Echo,
        ServeOptions::default().with_writer_drain_timeout(budget),
    );
    serve.await.unwrap().unwrap();
    assert_eq!(started.elapsed(), budget);
    assert!(dropped.load(Ordering::SeqCst));
    assert_eq!(
        ServeOptions::default().writer_drain_timeout,
        Duration::from_secs(2)
    );
}

struct CountedReads {
    stream: DuplexStream,
    reads: Arc<std::sync::atomic::AtomicUsize>,
}

impl AsyncRead for CountedReads {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.reads.fetch_add(1, Ordering::SeqCst);
        }
        result
    }
}

impl AsyncWrite for CountedReads {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn frames_right_behind_the_hello_ack_take_one_read_and_are_all_served() {
    let (module, mut daemon) = tokio::io::duplex(64 * 1024);
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let registration = tokio::spawn(register_connection(
        CountedReads {
            stream: module,
            reads: Arc::clone(&reads),
        },
        ModuleManifest::builder("test", "0.1.0").build(),
        Echo,
        ServeOptions::default(),
    ));
    assert_eq!(receive(&mut daemon).await.header.ty, FrameType::Hello);
    let mut burst = Vec::new();
    let body = serde_json::to_vec(&ack()).unwrap();
    let hello_ack =
        Frame::build(FrameType::HelloAck, control_flags(), 0, 0, HELLO_CORR, body).unwrap();
    write_frame(&mut burst, &hello_ack).await.unwrap();
    for corr in 100..120 {
        let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, corr, Vec::new()).unwrap();
        write_frame(&mut burst, &ping).await.unwrap();
    }
    daemon.write_all(&burst).await.unwrap();

    let (_handle, serve) = registration.await.unwrap().unwrap().unwrap();
    let serve = tokio::spawn(serve);
    for corr in 100..120 {
        let pong = receive(&mut daemon).await;
        assert_eq!((pong.header.ty, pong.header.corr), (FrameType::Pong, corr));
    }
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let goodbye = Frame::build(FrameType::Goodbye, control_flags(), 0, 0, 0, Vec::new()).unwrap();
    write_frame(&mut daemon, &goodbye).await.unwrap();
    serve.await.unwrap().unwrap();
}
