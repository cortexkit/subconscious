//! Calls that run on one child at the same time. The child does nothing by
//! itself: each test reads what the child was sent and decides what it says.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    registry::parse_document,
};
use serde_json::{json, Value};
use subc_client_rs::{
    async_trait,
    config::{ConfigStatus, ConfigView},
    HandlerOutcome, ModuleHandler, RouteBindRequest, RouteHandle,
};
use subc_protocol::{BindIdentity, Principal, RouteTarget};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpListener, TcpStream,
    },
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

#[path = "parallel_calls/fresh_list.rs"]
mod fresh_list;

/// How long a stuck child may stay silent in these tests.
const PING_ANSWER_BUDGET: Duration = Duration::from_millis(300);

struct NoCredentials;

#[async_trait]
impl CredentialResolver for NoCredentials {
    async fn resolve(&self, _: &str) -> Result<String, CredentialResolutionError> {
        Err(CredentialResolutionError)
    }
}

/// Bounds a wait that must end. The time only matters when a test fails.
async fn soon<T>(what: &str, wait: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(60), wait).await {
        Ok(value) => value,
        Err(_) => panic!("{what}: nothing happened"),
    }
}

/// One adapter whose servers are all played by the test.
struct Stage {
    handler: Arc<AdapterHandler>,
    listener: TcpListener,
}

fn settings() -> LifecycleSettings {
    LifecycleSettings {
        eviction_grace: Duration::ZERO,
        ping_answer_budget: PING_ANSWER_BUDGET,
        ..LifecycleSettings::default()
    }
}

impl Stage {
    async fn new(servers: &[&str]) -> Self {
        Self::with(servers, json!({}), json!({}), settings()).await
    }

    /// `entry` and `env` are added to every server's settings and environment.
    async fn with(servers: &[&str], entry: Value, env: Value, settings: LifecycleSettings) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let servers = settings_for(&listener, servers, &entry, &env);
        let (registry, _) =
            parse_document(Path::new("scripted.jsonc"), &servers.to_string()).unwrap();
        let handler =
            AdapterHandler::with_resolver(registry, Arc::new(NoCredentials), settings).into();
        Self { handler, listener }
    }

    async fn apply(&self, servers: &[&str], env: Value) {
        let servers = settings_for(&self.listener, servers, &json!({}), &env);
        let view = ConfigView::new(1, servers, BTreeMap::new(), vec![], ConfigStatus::Active);
        soon("settings", self.handler.config_apply(view))
            .await
            .unwrap();
    }

    /// The next child that starts, before it answered anything.
    async fn next_process(&self) -> Child {
        let (stream, _) = soon("a child", self.listener.accept()).await.unwrap();
        Child::greet(stream).await
    }

    /// The next child that starts, ready for calls.
    async fn next_child(&self) -> Child {
        let mut child = self.next_process().await;
        child.shake_hands().await;
        child
    }

    fn call(&self, server: &str, tool: &str) -> Call {
        self.request(server, "tools/call", json!({"name": tool}))
    }

    fn request(&self, server: &str, method: &str, params: Value) -> Call {
        self.submit(json!({
            "server": server,
            "op": method,
            "payload": {"method": method, "params": params},
        }))
    }

    fn submit(&self, request: Value) -> Call {
        let body = request.to_string();
        let cancel = CancellationToken::new();
        let (handler, token) = (Arc::clone(&self.handler), cancel.clone());
        let outcome = tokio::spawn(async move {
            handler
                .route_outcome_with_cancellation(body.as_bytes(), token)
                .await
        });
        Call { cancel, outcome }
    }

    fn metric(&self, name: &str) -> u64 {
        self.handler.metrics().snapshot()[name].as_u64().unwrap()
    }

    async fn wait_for_metric(&self, name: &str, expected: u64) {
        soon(name, async {
            while self.metric(name) != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    /// Waits until the server has no child for new calls.
    async fn wait_until_retired(&self, server: &str) {
        let request = RouteBindRequest::new(
            RouteHandle::detached(99, 1),
            RouteTarget::ManagementSurface {
                module_id: "mcp-stdio-adapter".to_string(),
            },
            BindIdentity::new("cingulate", "parallel-calls"),
        )
        .with_principal(Principal::Reserved {
            module_id: "cingulate".to_string(),
        });
        self.handler.on_bind(&request).await;
        self.handler.remember_access_choices(Vec::new());
        soon("the child's retirement", async {
            loop {
                let list = br#"{"op":"connectors.list"}"#;
                let reply = answer_of(self.handler.route_outcome_on(request.handle, list).await);
                let rows = reply["rows"].as_array().unwrap();
                let row = rows.iter().find(|row| row["name"] == server).unwrap();
                if row["status"]["state"] != "running" {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
}

fn settings_for(listener: &TcpListener, servers: &[&str], entry: &Value, env: &Value) -> Value {
    let address = listener.local_addr().unwrap().to_string();
    let servers: serde_json::Map<_, _> = servers
        .iter()
        .map(|name| {
            let mut server = entry.clone();
            server["command"] = json!(env!("CARGO_BIN_EXE_fake-mcp-child"));
            server["env"] = json!({
                "FIXTURE_CONTROL": {"value": address},
                "FIXTURE_SERVER": {"value": name},
            });
            for (key, value) in env.as_object().unwrap() {
                server["env"][key] = json!({ "value": value });
            }
            (name.to_string(), server)
        })
        .collect();
    json!({ "servers": servers })
}

struct Call {
    cancel: CancellationToken,
    outcome: JoinHandle<HandlerOutcome>,
}

impl Call {
    async fn outcome(self) -> HandlerOutcome {
        soon("a call's end", self.outcome).await.unwrap()
    }

    /// The payload the caller got.
    async fn answer(self) -> Value {
        answer_of(self.outcome().await)["payload"].clone()
    }

    async fn refusal(self) -> (String, Value) {
        match self.outcome().await {
            HandlerOutcome::ErrorWithDetail { code, detail, .. } => (code, detail),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}

fn answer_of(outcome: HandlerOutcome) -> Value {
    match outcome {
        HandlerOutcome::Response(body) => serde_json::from_slice(&body).unwrap(),
        other => panic!("expected an answer, got {other:?}"),
    }
}

/// `None` for a line that ends in the middle: its writer was killed while it wrote.
fn whole(line: &str) -> Option<Value> {
    match serde_json::from_str(line) {
        Err(error) if error.is_eof() => None,
        message => Some(message.unwrap()),
    }
}

struct Child {
    server: String,
    lines: Lines<BufReader<OwnedReadHalf>>,
    orders: OwnedWriteHalf,
}

impl Child {
    /// A started child first tells which server it plays.
    async fn greet(stream: TcpStream) -> Self {
        let child = Self::try_greet(stream).await;
        child.expect("the child is still there")
    }

    /// `None` if the child ended before it could tell.
    async fn try_greet(stream: TcpStream) -> Option<Self> {
        let (lines, orders) = stream.into_split();
        let mut child = Self {
            server: String::new(),
            lines: BufReader::new(lines).lines(),
            orders,
        };
        child.server = child.try_read().await?["server"]
            .as_str()
            .unwrap()
            .to_string();
        Some(child)
    }

    /// The next message the child was sent, or `None` once it is gone.
    async fn try_read(&mut self) -> Option<Value> {
        let line = soon("a message to the child", self.lines.next_line()).await;
        whole(&line.ok()??)
    }

    async fn read(&mut self) -> Value {
        self.try_read().await.expect("the child is still there")
    }

    /// The next tool request: its id and the tool's name.
    async fn read_call(&mut self) -> (u64, String) {
        let request = self.read().await;
        assert_eq!(request["method"], "tools/call", "{request}");
        (
            request["id"].as_u64().unwrap(),
            request["params"]["name"].as_str().unwrap().to_string(),
        )
    }

    async fn order(&mut self, order: Value) {
        // The child may be gone already.
        let _ = self.orders.write_all(format!("{order}\n").as_bytes()).await;
    }

    async fn say(&mut self, message: Value) {
        self.order(json!({"say": message.to_string()})).await;
    }

    async fn answer(&mut self, id: u64, result: &str) {
        self.say(json!({"jsonrpc": "2.0", "id": id, "result": {"text": result}}))
            .await;
    }

    async fn shake_hands(&mut self) {
        let initialize = self.read().await;
        assert_eq!(initialize["method"], "initialize");
        self.say(json!({"jsonrpc": "2.0", "id": initialize["id"], "result": {}}))
            .await;
        assert_eq!(self.read().await["method"], "notifications/initialized");
    }

    /// Reads what a child is sent when the caller of `id` left, and returns the
    /// id of the ping.
    async fn read_cancellation(&mut self, id: u64) -> u64 {
        let cancelled = self.read().await;
        assert_eq!(cancelled["method"], "notifications/cancelled");
        assert_eq!(cancelled["params"]["requestId"], id);
        assert!(cancelled.get("id").is_none(), "a notification has no id");
        let ping = self.read().await;
        assert_eq!(ping["method"], "ping");
        ping["id"].as_u64().unwrap()
    }

    /// Waits until the process is gone and checks that it got nothing more.
    async fn assert_ended(&mut self) {
        assert_eq!(self.try_read().await, None);
    }
}

// ---- Calls at the same time ----

#[tokio::test]
async fn six_first_calls_share_one_start_and_each_gets_its_own_answer() {
    let stage = Stage::new(&["one"]).await;
    let calls: Vec<_> = (0..6)
        .map(|n| (n, stage.call("one", &format!("tool-{n}"))))
        .collect();
    let mut child = stage.next_child().await;
    // All six are with the child before it answers any.
    let mut requests = Vec::new();
    for _ in 0..6 {
        requests.push(child.read_call().await);
    }
    for (id, tool) in requests.iter().rev() {
        child.answer(*id, tool).await;
    }
    for (n, call) in calls {
        assert_eq!(call.answer().await["text"], format!("tool-{n}"));
    }
    assert_eq!(stage.metric("spawns_total"), 1);
    assert_eq!(stage.metric("calls_in_flight"), 0);
}

#[tokio::test]
async fn equal_ids_never_mix_up_two_servers_or_two_routes() {
    let stage = Stage::new(&["left", "right"]).await;
    let route = |channel: u16, server: &str, tool: &str| {
        let body = json!({
            "server": server,
            "op": "tools/call",
            "payload": {"method": "tools/call", "id": 1, "params": {"name": tool}},
        })
        .to_string();
        let handler = Arc::clone(&stage.handler);
        tokio::spawn(async move {
            let route = RouteHandle::detached(channel, 1);
            answer_of(handler.route_outcome_on(route, body.as_bytes()).await)["payload"].clone()
        })
    };
    // Both routes use the same id for their request, and so do both servers.
    let calls = [
        (route(1, "left", "a"), "left a"),
        (route(2, "left", "b"), "left b"),
        (route(1, "right", "a"), "right a"),
        (route(2, "right", "b"), "right b"),
    ];
    let mut children = [stage.next_child().await, stage.next_child().await];
    let mut ids = Vec::new();
    for child in &mut children {
        let requests = [child.read_call().await, child.read_call().await];
        ids.push(requests.clone().map(|(id, _)| id));
        for (id, tool) in requests.into_iter().rev() {
            let answer = format!("{} {tool}", child.server);
            // An id that belongs to no call of this child.
            child.answer(id + 100, "nobody's").await;
            child.answer(id, &answer).await;
        }
    }
    assert_eq!(ids[0], ids[1], "the two servers must see equal ids");
    for (call, expected) in calls {
        assert_eq!(soon("a routed call", call).await.unwrap()["text"], expected);
    }
}

// ---- Calls that are given up ----

#[tokio::test]
async fn a_cancelled_call_ends_at_once_and_its_late_answer_reaches_nobody() {
    let stage = Stage::new(&["one"]).await;
    let slow = stage.call("one", "slow");
    let mut child = stage.next_child().await;
    let (slow_id, _) = child.read_call().await;

    slow.cancel.cancel();
    // The child has said nothing yet, so the caller didn't wait for it.
    assert_eq!(
        slow.refusal().await,
        ("child_unresponsive".into(), json!({}))
    );
    let ping = child.read_cancellation(slow_id).await;
    child
        .say(json!({"jsonrpc": "2.0", "id": ping, "result": {}}))
        .await;

    let next = stage.call("one", "next");
    let (next_id, tool) = child.read_call().await;
    assert_eq!(tool, "next");
    assert_ne!(next_id, slow_id);
    child.answer(slow_id, "too late").await;
    child.answer(next_id, "in time").await;
    assert_eq!(next.answer().await["text"], "in time");
    assert_eq!(stage.metric("spawns_total"), 1);
}

#[tokio::test]
async fn a_call_past_its_deadline_leaves_the_server_running() {
    let entry = json!({"deadline_ms": 5_000});
    let stage = Stage::with(&["one"], entry, json!({}), settings()).await;
    let slow = stage.call("one", "slow");
    let mut child = stage.next_child().await;
    let (id, _) = child.read_call().await;
    assert_eq!(
        slow.refusal().await,
        ("child_unresponsive".into(), json!({}))
    );
    let ping = child.read_cancellation(id).await;
    child
        .say(json!({"jsonrpc": "2.0", "id": ping, "result": {}}))
        .await;
    let next = stage.call("one", "next");
    let (id, _) = child.read_call().await;
    child.answer(id, "still here").await;
    assert_eq!(next.answer().await["text"], "still here");
}

#[tokio::test]
async fn a_server_that_does_not_know_ping_stays() {
    let stage = Stage::new(&["one"]).await;
    let slow = stage.call("one", "slow");
    let mut child = stage.next_child().await;
    let (id, _) = child.read_call().await;
    slow.cancel.cancel();
    let ping = child.read_cancellation(id).await;
    let unknown = json!({"code": -32601, "message": "Method not found"});
    child
        .say(json!({"jsonrpc": "2.0", "id": ping, "error": unknown}))
        .await;
    // Only time can show that nothing happens.
    tokio::time::sleep(PING_ANSWER_BUDGET * 4).await;
    let next = stage.call("one", "next");
    let (id, _) = child.read_call().await;
    child.answer(id, "same child").await;
    assert_eq!(next.answer().await["text"], "same child");
    assert_eq!(stage.metric("spawns_total"), 1);
}

#[tokio::test]
async fn a_stuck_child_is_replaced_while_its_other_call_still_finishes() {
    let stage = Stage::new(&["one"]).await;
    let cancelled = stage.call("one", "cancelled");
    let mut old = stage.next_child().await;
    let (cancelled_id, _) = old.read_call().await;
    let running = stage.call("one", "running");
    let (running_id, _) = old.read_call().await;

    cancelled.cancel.cancel();
    old.read_cancellation(cancelled_id).await;
    stage.wait_until_retired("one").await;

    let next = stage.call("one", "next");
    let mut fresh = stage.next_child().await;
    let (id, tool) = fresh.read_call().await;
    assert_eq!(tool, "next");
    fresh.answer(id, "fresh").await;
    assert_eq!(next.answer().await["text"], "fresh");
    // Until its last call ends, the old one keeps its place.
    assert_eq!(stage.metric("children_live"), 2);

    old.answer(running_id, "old").await;
    assert_eq!(running.answer().await["text"], "old");
    old.assert_ended().await;
    stage.wait_for_metric("children_live", 1).await;
}

#[tokio::test]
async fn a_request_that_was_never_written_says_so_or_moves_to_a_fresh_child() {
    // The child reads its handshake and one call, then nothing any more.
    let env = json!({"FIXTURE_READ_LINES": "3"});
    let stage = Stage::with(&["one"], json!({}), env, settings()).await;
    let first = stage.call("one", "first");
    let mut child = stage.next_child().await;
    let (id, _) = child.read_call().await;
    child.answer(id, "read").await;
    first.answer().await;

    // Longer than any pipe holds, so everything behind it has to wait.
    let blocking = stage.call("one", &"x".repeat(1024 * 1024));
    stage.wait_for_metric("calls_in_flight", 1).await;
    let unsent = stage.call("one", "unsent");
    let moving = stage.call("one", "moving");
    stage.wait_for_metric("calls_in_flight", 3).await;

    unsent.cancel.cancel();
    assert_eq!(
        unsent.refusal().await,
        ("child_unresponsive".into(), json!({"sent": false}))
    );
    blocking.cancel.cancel();
    // Part of this one was written, so nobody can know what became of it.
    assert_eq!(
        blocking.refusal().await,
        ("child_unresponsive".into(), json!({}))
    );
    let mut fresh = stage.next_child().await;
    let (id, tool) = fresh.read_call().await;
    assert_eq!(tool, "moving");
    fresh.answer(id, "moved").await;
    assert_eq!(moving.answer().await["text"], "moved");
}

// ---- Starts ----

#[tokio::test]
async fn a_start_goes_on_when_the_caller_that_began_it_leaves() {
    let stage = Stage::new(&["one"]).await;
    let first = stage.call("one", "first");
    let mut child = stage.next_process().await;
    let second = stage.call("one", "second");
    stage.wait_for_metric("calls_in_flight", 2).await;
    first.cancel.cancel();
    assert_eq!(
        first.refusal().await,
        ("child_unresponsive".into(), json!({"sent": false}))
    );
    child.shake_hands().await;
    let (id, tool) = child.read_call().await;
    assert_eq!(tool, "second", "a cancelled call must not be sent");
    child.answer(id, "started once").await;
    assert_eq!(second.answer().await["text"], "started once");
    assert_eq!(stage.metric("spawns_total"), 1);
}

#[tokio::test]
async fn calls_that_waited_for_a_start_too_long_say_they_were_never_sent() {
    let entry = json!({"deadline_ms": 3_000});
    let stage = Stage::with(&["one"], entry, json!({}), settings()).await;
    let calls = [stage.call("one", "a"), stage.call("one", "b")];
    let mut child = stage.next_process().await;
    assert_eq!(child.read().await["method"], "initialize");
    for call in calls {
        assert_eq!(call.refusal().await.0, "initialize_failed");
    }
    // Nothing but `initialize` ever reached the server.
    child.assert_ended().await;
}

// ---- Children that end ----

#[tokio::test]
async fn a_dying_child_leaves_every_call_unknown_and_none_is_sent_again() {
    let stage = Stage::new(&["one"]).await;
    let calls = ["a", "b", "c"].map(|tool| stage.call("one", tool));
    let mut child = stage.next_child().await;
    for _ in 0..3 {
        child.read_call().await;
    }
    child.order(json!({"exit": 1})).await;
    for call in calls {
        assert_eq!(call.refusal().await.0, "call_outcome_unknown");
    }
    let next = stage.call("one", "next");
    let mut fresh = stage.next_child().await;
    let (id, tool) = fresh.read_call().await;
    assert_eq!(tool, "next", "a call was sent twice");
    fresh.answer(id, "fresh").await;
    next.answer().await;
}

#[tokio::test]
async fn an_answer_sent_just_before_the_end_still_arrives() {
    let stage = Stage::new(&["one"]).await;
    let answered = stage.call("one", "answered");
    let mut child = stage.next_child().await;
    let (id, _) = child.read_call().await;
    let lost = stage.call("one", "lost");
    child.read_call().await;
    child.answer(id, "last words").await;
    child.order(json!({"exit": 0})).await;
    assert_eq!(answered.answer().await["text"], "last words");
    assert_eq!(lost.refusal().await.0, "call_outcome_unknown");
}

#[tokio::test]
async fn listing_tools_is_asked_once_more_after_a_child_died() {
    for second_answers in [true, false] {
        let stage = Stage::new(&["one"]).await;
        let list = stage.request("one", "tools/list", json!({}));
        let mut first = stage.next_child().await;
        assert_eq!(first.read().await["method"], "tools/list");
        first.order(json!({"exit": 1})).await;
        let mut second = stage.next_child().await;
        let request = second.read().await;
        assert_eq!(request["method"], "tools/list");
        if second_answers {
            let id = request["id"].as_u64().unwrap();
            second.answer(id, "listed").await;
            assert_eq!(list.answer().await["text"], "listed");
        } else {
            second.order(json!({"exit": 1})).await;
            assert_eq!(list.refusal().await.0, "child_unresponsive");
        }
        assert_eq!(stage.metric("spawns_total"), 2);
    }
}

#[tokio::test]
async fn unreadable_output_ends_every_call_that_runs() {
    let entry = json!({"frame_ceiling_bytes": 200});
    let stage = Stage::with(&["one"], entry, json!({}), settings()).await;
    for (line, observed_bytes) in [("not json".to_string(), 8), ("x".repeat(500), 201)] {
        let calls = ["a", "b"].map(|tool| stage.call("one", tool));
        let mut child = stage.next_child().await;
        child.read_call().await;
        child.read_call().await;
        child.order(json!({ "say": line })).await;
        for call in calls {
            assert_eq!(
                call.refusal().await,
                (
                    "child_framing_error".into(),
                    json!({"observed_bytes": observed_bytes, "ceiling_bytes": 200})
                )
            );
        }
    }
}

// ---- Idle time and settings ----

#[tokio::test]
async fn idle_time_starts_when_the_last_running_call_ends() {
    let ttl = Duration::from_millis(300);
    let settings = LifecycleSettings {
        idle_ttl_override: Some(ttl),
        ..settings()
    };
    let stage = Stage::with(&["one"], json!({}), json!({}), settings).await;
    let (short, long) = (stage.call("one", "short"), stage.call("one", "long"));
    let mut child = stage.next_child().await;
    let mut requests = [child.read_call().await, child.read_call().await];
    requests.sort_by(|a, b| b.1.cmp(&a.1));
    let [(short_id, _), (long_id, _)] = requests;
    child.answer(short_id, "short").await;
    short.answer().await;
    // Only time can show that the child isn't ended.
    tokio::time::sleep(ttl * 4).await;
    assert_eq!(stage.metric("idle_evictions_total"), 0);
    child.answer(long_id, "long").await;
    assert_eq!(long.answer().await["text"], "long");
    child.assert_ended().await;
    stage.wait_for_metric("children_live", 0).await;
    assert_eq!(stage.metric("idle_evictions_total"), 1);
}

#[tokio::test]
async fn changed_settings_let_running_calls_finish_on_the_old_child() {
    let stage = Stage::new(&["one"]).await;
    let list = stage.request("one", "tools/list", json!({}));
    let mut old = stage.next_child().await;
    let id = old.read().await["id"].as_u64().unwrap();

    // The new child starts before the old one has answered.
    let ((), mut new) = tokio::join!(
        stage.apply(&["one"], json!({"LEVEL": "new"})),
        stage.next_child()
    );
    let call = stage.call("one", "after the change");
    let (call_id, _) = new.read_call().await;
    new.answer(call_id, "new").await;
    assert_eq!(call.answer().await["text"], "new");

    old.answer(id, "old tools").await;
    assert_eq!(list.answer().await["text"], "old tools");
    old.assert_ended().await;
    // The old server's list says nothing about the new one.
    let list = stage.request("one", "tools/list", json!({}));
    let id = new.read().await["id"].as_u64().unwrap();
    new.answer(id, "new tools").await;
    assert_eq!(list.answer().await["text"], "new tools");
    assert_eq!(stage.metric("spawns_total"), 2);
}

#[tokio::test]
async fn a_call_overtaken_by_changed_settings_is_checked_against_the_new_ones() {
    let stage = Stage::new(&["one"]).await;
    let waiting = stage.call("one", "waiting");
    let mut child = stage.next_process().await;
    assert_eq!(child.read().await["method"], "initialize");
    stage.apply(&[], json!({})).await;
    assert_eq!(waiting.refusal().await.0, "server_unknown");
    child.assert_ended().await;
    stage.wait_for_metric("children_live", 0).await;
}

// ---- Everything at once ----

/// A small generator with a fixed seed, so that a failure can be repeated.
#[derive(Clone)]
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

/// Plays one child: answers late and out of order, sometimes ignores a ping,
/// and sometimes dies or talks nonsense. Returns the tools it was asked for.
async fn play(mut child: Child, mut dice: Dice) -> Vec<String> {
    let mut seen = Vec::new();
    let mut waiting: Vec<(u64, String)> = Vec::new();
    let mut lines_left = 5 + dice.roll(60);
    if dice.roll(8) == 0 {
        // Dies before it is initialized.
        child.order(json!({"exit": 1})).await;
        return seen;
    }
    loop {
        let line = tokio::select! {
            line = child.lines.next_line() => line,
            () = tokio::time::sleep(Duration::from_millis(2)), if !waiting.is_empty() => {
                let (id, tool) = waiting.swap_remove(dice.roll(waiting.len() as u64) as usize);
                let answer = format!("{} {tool}", child.server);
                child.answer(id, &answer).await;
                continue;
            }
        };
        let Ok(Some(line)) = line else { return seen };
        let Some(message) = whole(&line) else {
            return seen;
        };
        let id = message["id"].as_u64();
        match message["method"].as_str().unwrap() {
            "initialize" => {
                child
                    .say(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
                    .await;
            }
            "ping" if dice.roll(3) > 0 => {
                child
                    .say(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
                    .await;
            }
            "tools/call" => {
                let tool = message["params"]["name"].as_str().unwrap().to_string();
                seen.push(tool.clone());
                waiting.push((id.unwrap(), tool));
                lines_left -= 1;
                if lines_left == 0 {
                    let last = [json!({"exit": 1}), json!({"say": "nonsense"})];
                    child.order(last[dice.roll(2) as usize].clone()).await;
                    return seen;
                }
            }
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_calls_beside_starts_cancels_and_deaths_all_end_right() {
    const SERVERS: [&str; 3] = ["red", "green", "blue"];
    let mut dice = Dice(0x5eed_cafe_f00d_1234);
    let settings = LifecycleSettings {
        // Children die all the time here, and must be started again each time.
        spawn_attempt_budget: u64::MAX,
        ..settings()
    };
    let stage = Arc::new(Stage::with(&SERVERS, json!({}), json!({}), settings).await);
    let over = CancellationToken::new();
    let director = {
        let (stage, over, mut dice) = (Arc::clone(&stage), over.clone(), dice.clone());
        tokio::spawn(async move {
            let mut children = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = tokio::select! {
                    child = stage.listener.accept() => child.unwrap(),
                    () = over.cancelled() => break,
                };
                dice.roll(2);
                let dice = dice.clone();
                children.spawn(async move {
                    match Child::try_greet(stream).await {
                        Some(child) => play(child, dice).await,
                        // A call was cancelled, or another child of the server started.
                        None => Vec::new(),
                    }
                });
            }
            children.join_all().await.concat()
        })
    };

    let (mut answered, mut refused, mut callers) = (0, 0, Vec::new());
    for lane in 0..24 {
        let (stage, mut dice) = (Arc::clone(&stage), Dice(dice.roll(u64::MAX) | 1));
        callers.push(tokio::spawn(async move {
            let (mut answered, mut refused) = (0, 0);
            for turn in 0..40 {
                let server = SERVERS[dice.roll(3) as usize];
                let tool = format!("{lane}-{turn}");
                let call = stage.call(server, &tool);
                if dice.roll(5) == 0 {
                    tokio::time::sleep(Duration::from_millis(dice.roll(6))).await;
                    call.cancel.cancel();
                }
                match call.outcome().await {
                    outcome @ HandlerOutcome::Response(_) => {
                        answered += 1;
                        let text = answer_of(outcome)["payload"]["text"].clone();
                        assert_eq!(text, format!("{server} {tool}"));
                    }
                    HandlerOutcome::ErrorWithDetail { code, .. } => {
                        refused += 1;
                        assert!(
                            [
                                "call_outcome_unknown",
                                "child_framing_error",
                                "child_unresponsive",
                                "initialize_failed",
                            ]
                            .contains(&code.as_str()),
                            "{code}"
                        );
                    }
                    other => panic!("unexpected outcome: {other:?}"),
                }
            }
            (answered, refused)
        }));
    }
    for caller in callers {
        let (a, r) = caller.await.unwrap();
        answered += a;
        refused += r;
    }
    println!(
        "{answered} answered, {refused} refused, {} starts",
        stage.metric("spawns_total")
    );
    assert_eq!(answered + refused, 24 * 40);
    assert!(answered > 100, "{answered} answered, {refused} refused");
    assert_eq!(stage.metric("calls_in_flight"), 0);

    // Nothing holds on to a child, and no call was ever sent twice.
    stage.apply(&[], json!({})).await;
    stage.wait_for_metric("children_live", 0).await;
    over.cancel();
    let mut seen = soon("the director", director).await.unwrap();
    let total = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), total, "a call was sent twice");
}
