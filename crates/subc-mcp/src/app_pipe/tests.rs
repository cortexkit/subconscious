//! An app and gateways that the tests play, on tokio's paused clock.

use super::*;
use tokio::io::{DuplexStream, WriteHalf};

const ROOM: usize = 1 << 20;

/// One end of a connection that carries a message in each line.
struct End<R, W> {
    lines: Lines<R>,
    out: W,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> End<R, W> {
    async fn send(&mut self, message: Value) {
        self.send_line(&line_of(&message)).await;
    }

    async fn send_line(&mut self, line: &[u8]) {
        self.out.write_all(line).await.unwrap();
    }

    async fn next_line(&mut self) -> Vec<u8> {
        time::timeout(SERVICE_WAIT * 2, self.lines.next_whole())
            .await
            .expect("a message arrives")
            .expect("the other side is there")
    }

    async fn next(&mut self) -> Value {
        serde_json::from_slice(&self.next_line().await).unwrap()
    }

    /// Nothing arrives for a while.
    async fn stays_quiet(&mut self) {
        let next = time::timeout(Duration::from_secs(5), self.lines.next_whole()).await;
        if let Ok(line) = next {
            panic!("unexpected {:?}", line.map(String::from_utf8));
        }
    }
}

type FakeGateway = End<ReadHalf<DuplexStream>, WriteHalf<DuplexStream>>;

fn gateway() -> (FakeGateway, DuplexStream) {
    let (ours, theirs) = tokio_io::duplex(ROOM);
    let (read_half, out) = tokio_io::split(ours);
    let lines = Lines::new(read_half);
    (End { lines, out }, theirs)
}

/// The program between an app and the gateways that a test starts.
struct Rig {
    app: End<DuplexStream, DuplexStream>,
    next_gateways: Arc<std::sync::Mutex<VecDeque<DuplexStream>>>,
    attempts: Arc<AtomicU64>,
    program: JoinHandle<Result<()>>,
}

impl Rig {
    fn start() -> (Self, FakeGateway) {
        let (app_in, program_in) = tokio_io::duplex(ROOM);
        let (program_out, app_out) = tokio_io::duplex(ROOM);
        let (first, stream) = gateway();
        let next_gateways = Arc::new(std::sync::Mutex::new(VecDeque::new()));
        let attempts = Arc::new(AtomicU64::new(0));
        let (gateways, tried) = (Arc::clone(&next_gateways), Arc::clone(&attempts));
        let program = tokio::spawn(async move {
            let connect = || {
                tried.fetch_add(1, Ordering::SeqCst);
                let next: Option<DuplexStream> = gateways.lock().unwrap().pop_front();
                async move { next.ok_or_else(|| other_error("nobody listens")) }
            };
            run(program_in, program_out, stream, connect).await
        });
        let app = End {
            lines: Lines::new(app_out),
            out: app_in,
        };
        let rig = Self {
            app,
            next_gateways,
            attempts,
            program,
        };
        (rig, first)
    }

    /// Starts with an app that says `initialize`, up to the end of its greeting.
    async fn start_initialized() -> (Self, FakeGateway) {
        let (mut rig, mut first) = Self::start();
        rig.app.send(initialize()).await;
        assert_eq!(first.next().await, initialize());
        first.send(initialize_answer("2025-11-25")).await;
        assert_eq!(rig.app.next().await, initialize_answer("2025-11-25"));
        rig.app.send(initialized()).await;
        assert_eq!(first.next().await, initialized());
        (rig, first)
    }

    /// Ends the connection to `gateway`, and lets the program notice.
    async fn lose(&self, gateway: FakeGateway) {
        drop(gateway);
        time::sleep(Duration::from_millis(1)).await;
    }

    /// The gateway that the program finds from now on.
    fn restart_gateway(&self) -> FakeGateway {
        let (gateway, stream) = gateway();
        self.next_gateways.lock().unwrap().push_back(stream);
        gateway
    }

    /// Takes the greeting that `start_initialized` gave, for a new connection.
    async fn greet_again(&mut self, gateway: &mut FakeGateway) {
        assert_eq!(gateway.next().await, initialize());
        gateway.send(initialize_answer("2025-11-25")).await;
        assert_eq!(gateway.next().await, initialized());
        for list in ["tools", "prompts"] {
            let method = format!("notifications/{list}/list_changed");
            let change = json!({ "jsonrpc": "2.0", "method": method });
            assert_eq!(self.app.next().await, change);
        }
    }
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": { "elicitation": {} },
            "clientInfo": { "name": "app", "version": "1" } },
    })
}

fn initialize_answer(version: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": 0, "result": { "protocolVersion": version } })
}

fn initialized() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

fn request(id: u64, method: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": { "name": "notes_write" } })
}

fn answer(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [] } })
}

#[tokio::test(start_paused = true)]
async fn a_sent_call_ends_with_the_connection_and_is_never_sent_again() {
    let (mut rig, mut first) = Rig::start_initialized().await;
    rig.app.send(request(1, "tools/call")).await;
    first.next().await;
    drop(first);

    let error = rig.app.next().await;
    assert_eq!(error["id"], 1);
    assert_eq!(error["error"]["code"], -32603);
    let text = error["error"]["message"].as_str().unwrap();
    assert!(text.starts_with("CortexKit restarted"), "{text}");
    assert!(text.contains("The call may have run."), "{text}");
    assert_eq!(
        error["error"]["data"],
        json!({
            "subc_code": "subc_connection_lost",
            "send_outcome": "outcome_unknown",
            "request_dispatched": true,
        })
    );
    let mut second = rig.restart_gateway();
    rig.greet_again(&mut second).await;
    second.stays_quiet().await;
}

#[tokio::test(start_paused = true)]
async fn a_call_during_the_restart_goes_out_with_only_its_remaining_time() {
    let (mut rig, first) = Rig::start_initialized().await;
    rig.lose(first).await;
    rig.app.send(request(1, "tools/call")).await;
    time::sleep(Duration::from_secs(50)).await;
    let mut second = rig.restart_gateway();
    rig.greet_again(&mut second).await;
    let forwarded = second.next().await;
    let remaining = forwarded["params"]["_meta"][SHIM_WAIT_META_KEY]
        .as_u64()
        .unwrap();
    assert!(
        (9_000..=10_000).contains(&remaining),
        "remaining: {remaining} ms"
    );
    assert_tool_call(forwarded, 1);
    second.send(answer(1)).await;
    assert_eq!(rig.app.next().await, answer(1));
    // And so do the ones after it.
    rig.app.send(request(2, "tools/call")).await;
    let forwarded = second.next().await;
    let remaining = forwarded["params"]["_meta"][SHIM_WAIT_META_KEY]
        .as_u64()
        .unwrap();
    assert!(
        (59_000..=60_000).contains(&remaining),
        "remaining: {remaining} ms"
    );
    assert_tool_call(forwarded, 2);
}

fn assert_tool_call(mut forwarded: Value, id: u64) {
    let mut meta = forwarded["params"]
        .as_object_mut()
        .unwrap()
        .remove("_meta")
        .unwrap();
    assert!(meta
        .as_object_mut()
        .unwrap()
        .remove(SHIM_WAIT_META_KEY)
        .is_some());
    assert_eq!(meta, json!({}));
    assert_eq!(forwarded, request(id, "tools/call"));
}

#[tokio::test(start_paused = true)]
async fn a_call_waits_a_minute_and_the_next_one_tries_again() {
    let (mut rig, first) = Rig::start_initialized().await;
    rig.lose(first).await;
    let started = time::Instant::now();
    rig.app.send(request(1, "tools/call")).await;
    // An app that looks whether this program is still there is answered.
    rig.app.send(request(2, "ping")).await;
    assert_eq!(rig.app.next().await["id"], 2);
    let error = rig.app.next().await;
    assert_eq!(started.elapsed().as_secs(), SERVICE_WAIT.as_secs());
    assert_eq!(error["id"], 1);
    assert_eq!(
        error["error"]["message"],
        restart_wait::NO_ANSWER_FOR_A_MINUTE_MESSAGE
    );
    assert_eq!(error["error"]["data"]["send_outcome"], "not_sent");

    // Nobody asks for anything, so nothing is tried any more.
    time::sleep(Duration::from_secs(5)).await;
    let attempts = rig.attempts.load(Ordering::SeqCst);
    time::sleep(Duration::from_secs(60 * 60)).await;
    assert_eq!(rig.attempts.load(Ordering::SeqCst), attempts);

    let mut second = rig.restart_gateway();
    rig.app.send(request(3, "tools/call")).await;
    rig.greet_again(&mut second).await;
    assert_tool_call(second.next().await, 3);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_call_is_not_sent_later() {
    let (mut rig, first) = Rig::start_initialized().await;
    rig.lose(first).await;
    rig.app.send(request(1, "tools/call")).await;
    let cancelled = json!({ "jsonrpc": "2.0", "method": CANCELLED, "params": { "requestId": 1 } });
    rig.app.send(cancelled).await;
    let mut second = rig.restart_gateway();
    rig.greet_again(&mut second).await;
    second.stays_quiet().await;
    rig.app.stays_quiet().await;
}

#[tokio::test(start_paused = true)]
async fn a_request_that_changes_nothing_is_sent_again() {
    let (mut rig, mut first) = Rig::start_initialized().await;
    rig.app.send(request(1, "tools/list")).await;
    first.next().await;
    rig.lose(first).await;
    let mut second = rig.restart_gateway();
    rig.greet_again(&mut second).await;
    assert_eq!(second.next().await, request(1, "tools/list"));
    second.send(answer(1)).await;
    assert_eq!(rig.app.next().await, answer(1));
}

/// Both gateways count their questions from 0.
#[tokio::test(start_paused = true)]
async fn an_answer_to_an_old_question_never_counts_for_a_new_one() {
    let question = json!({ "jsonrpc": "2.0", "id": 0, "method": "elicitation/create" });
    let (mut rig, mut first) = Rig::start_initialized().await;
    first.send(question.clone()).await;
    assert_eq!(rig.app.next().await, question);
    rig.lose(first).await;
    let cancelled = rig.app.next().await;
    assert_eq!(cancelled["method"], CANCELLED);
    assert_eq!(cancelled["params"]["requestId"], 0);

    let mut second = rig.restart_gateway();
    rig.greet_again(&mut second).await;
    second.send(question).await;
    let shown = rig.app.next().await["id"].clone();
    assert_ne!(shown, 0);
    let approval =
        |id: Value| json!({ "jsonrpc": "2.0", "id": id, "result": { "action": "accept" } });
    rig.app.send(approval(json!(0))).await;
    second.stays_quiet().await;
    rig.app.send(approval(shown.clone())).await;
    assert_eq!(second.next().await, approval(json!(0)));

    // The gateway can take a question back under the id that the app knows.
    second
        .send(json!({ "jsonrpc": "2.0", "id": 1, "method": "elicitation/create" }))
        .await;
    let shown = rig.app.next().await["id"].clone();
    second
        .send(json!({ "jsonrpc": "2.0", "method": CANCELLED, "params": { "requestId": 1 } }))
        .await;
    assert_eq!(rig.app.next().await["params"]["requestId"], shown);
}

#[tokio::test(start_paused = true)]
async fn a_subscription_goes_on_and_hears_that_the_tools_changed() {
    let meta = json!({ "io.modelcontextprotocol/subscriptionId": 5 });
    let listen = json!({
        "jsonrpc": "2.0", "id": 5, "method": "subscriptions/listen",
        "params": { "notifications": { "toolsListChanged": true } },
    });
    let acknowledged = json!({
        "jsonrpc": "2.0", "method": SUBSCRIBED,
        "params": { "_meta": meta, "notifications": { "toolsListChanged": true } },
    });
    let change = json!({
        "jsonrpc": "2.0", "method": "notifications/tools/list_changed",
        "params": { "_meta": meta },
    });
    // This app sends no `initialize`.
    let (mut rig, mut first) = Rig::start();
    rig.app.send(listen.clone()).await;
    assert_eq!(first.next().await, listen);
    first.send(acknowledged.clone()).await;
    assert_eq!(rig.app.next().await, acknowledged);

    for _ in 0..2 {
        rig.lose(first).await;
        let mut next = rig.restart_gateway();
        let ping = next.next().await;
        assert_eq!(ping["method"], "ping");
        next.send(json!({ "jsonrpc": "2.0", "id": ping["id"], "result": {} }))
            .await;
        assert_eq!(next.next().await, listen);
        next.send(acknowledged.clone()).await;
        assert_eq!(rig.app.next().await, change);
        next.send(change.clone()).await;
        assert_eq!(rig.app.next().await, change);
        first = next;
    }
}

/// A gateway that ends the connection before it has answered the greeting has
/// not accepted this program, so no call goes out to it.
#[tokio::test(start_paused = true)]
async fn a_connection_without_an_answer_costs_no_call() {
    let (mut rig, first) = Rig::start_initialized().await;
    rig.lose(first).await;
    rig.app.send(request(1, "tools/call")).await;
    for _ in 0..3 {
        let mut refusing = rig.restart_gateway();
        assert_eq!(refusing.next().await, initialize());
    }
    let mut last = rig.restart_gateway();
    rig.greet_again(&mut last).await;
    assert_tool_call(last.next().await, 1);
}

#[tokio::test(start_paused = true)]
async fn a_gateway_that_never_accepts_the_app_ends_the_program() {
    let (mut rig, mut first) = Rig::start();
    rig.app.send(initialize()).await;
    first.next().await;
    drop(first);
    rig.program.await.unwrap().unwrap();
    assert_eq!(rig.attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn another_version_of_mcp_ends_the_program() {
    let (rig, first) = Rig::start_initialized().await;
    drop(first);
    let mut second = rig.restart_gateway();
    second.next().await;
    second.send(initialize_answer("2024-11-05")).await;
    let error = rig.program.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("2024-11-05"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn an_app_that_leaves_still_gets_its_answers() {
    let (mut rig, mut first) = Rig::start_initialized().await;
    rig.app.send(request(1, "tools/call")).await;
    first.next().await;
    rig.app.out.shutdown().await.unwrap();
    assert!(first.lines.next_whole().await.is_none(), "it hears the end");
    first.send(answer(1)).await;
    drop(first);
    assert_eq!(rig.app.next().await, answer(1));
    rig.program.await.unwrap().unwrap();
    assert_eq!(rig.attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn an_app_that_leaves_during_a_restart_ends_the_program() {
    let (mut rig, first) = Rig::start_initialized().await;
    rig.lose(first).await;
    time::sleep(Duration::from_secs(1)).await;
    rig.app.out.shutdown().await.unwrap();
    rig.program.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn unrelated_messages_are_forwarded_byte_for_byte_on_the_first_connection() {
    let (mut rig, mut first) = Rig::start();
    for line in [
        "{ \"id\":7, \"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"params\":{\"z\":1.0,\"a\":2} }\r\n",
        "not JSON\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":99}}\n",
    ] {
        rig.app.send_line(line.as_bytes()).await;
        assert_eq!(first.next_line().await, line.as_bytes());
        let back = line.replace("tools/list", "elicitation/create");
        first.send_line(back.as_bytes()).await;
        assert_eq!(rig.app.next_line().await, back.as_bytes());
    }
}

#[test]
fn tool_wait_metadata_preserves_existing_request_metadata() {
    for meta in [
        Value::Null,
        json!({"progressToken": 7, "claudecode/toolUseId": "test"}),
    ] {
        let mut original = request(1, "tools/call");
        original["params"]["_meta"] = meta.clone();
        let line = GatewayLine {
            line: line_of(&original),
            tool_until: Some(time::Instant::now()),
        }
        .encode();
        let mut forwarded: Value = serde_json::from_slice(&line).unwrap();
        let forwarded_meta = forwarded["params"]["_meta"].as_object_mut().unwrap();
        assert_eq!(forwarded_meta.remove(SHIM_WAIT_META_KEY), Some(json!(0)));
        if meta.is_null() {
            assert!(forwarded_meta.is_empty());
            forwarded["params"]["_meta"] = Value::Null;
        }
        assert_eq!(forwarded, original);
    }
}
