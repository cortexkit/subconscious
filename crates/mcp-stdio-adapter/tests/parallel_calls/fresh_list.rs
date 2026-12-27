use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
const LIST: &[u8] = br#"{"op":"connectors.list"}"#;
const WATCH: &[u8] = br#"{"op":"connectors.watch"}"#;

fn tools_request(cursor: Option<&str>, fresh: Option<Value>) -> Value {
    let mut request = json!({
        "server": "catalog", "op": "tools/list", "payload": {"method": "tools/list"},
    });
    if let Some(cursor) = cursor {
        request["payload"]["params"] = json!({"cursor": cursor});
    }
    if let Some(fresh) = fresh {
        request["fresh"] = fresh;
    }
    request
}

fn tool(name: &str, read_only: bool) -> Value {
    json!({"name": name, "annotations": {"readOnlyHint": read_only, "destructiveHint": false}})
}

async fn live_request(child: &mut Child, call: &mut Call) -> Value {
    tokio::select! {
        message = child.read() => message,
        outcome = &mut call.outcome => panic!("the child didn't get a request: {:?}", outcome.unwrap()),
    }
}

async fn reply(child: &mut Child, id: &Value, result: &Value) {
    child
        .say(json!({"jsonrpc": "2.0", "id": id, "result": result}))
        .await;
}

async fn serve_list(child: &mut Child, mut call: Call, result: &Value) -> Value {
    let message = live_request(child, &mut call).await;
    assert_eq!(message["method"], "tools/list");
    assert!(message.get("fresh").is_none());
    reply(child, &message["id"], result).await;
    let answer = answer_of(call.outcome().await);
    assert_eq!(answer["served_from"], "live");
    assert_eq!(answer["payload"], *result);
    answer
}

async fn cached(stage: &Stage, cursor: Option<&str>, result: &Value) {
    let request = stage.submit(tools_request(cursor, None));
    let answer = answer_of(request.outcome().await);
    assert_eq!(answer["served_from"], "cache");
    assert_eq!(answer["payload"], *result);
}

async fn prime(stage: &Stage, result: &Value) -> Child {
    let request = stage.submit(tools_request(None, None));
    let mut child = stage.next_child().await;
    serve_list(&mut child, request, result).await;
    child
}

async fn connector_route(stage: &Stage) -> RouteHandle {
    let route = RouteHandle::detached(99, 1);
    let request = RouteBindRequest::new(
        route,
        RouteTarget::ManagementSurface {
            module_id: "mcp-stdio-adapter".into(),
        },
        BindIdentity::new("cingulate", "tools-list"),
    )
    .with_principal(Principal::Reserved {
        module_id: "cingulate".into(),
    });
    stage.handler.on_bind(&request).await;
    stage.handler.remember_access_choices(Vec::new());
    route
}

async fn row_reply(stage: &Stage, route: RouteHandle) -> Value {
    answer_of(stage.handler.route_outcome_on(route, LIST).await)
}

#[tokio::test]
async fn only_a_successfully_initialized_replacement_drops_old_pages() {
    let stage = Stage::new(&["catalog"]).await;
    let old = json!({"tools": [tool("old", true)], "nextCursor": "next"});
    let old_next = json!({"tools": [tool("old-next", true)]});
    let mut child = prime(&stage, &old).await;
    serve_list(
        &mut child,
        stage.submit(tools_request(Some("next"), None)),
        &old_next,
    )
    .await;
    child.order(json!({"exit": 0})).await;
    child.assert_ended().await;
    stage.wait_for_metric("children_live", 0).await;
    cached(&stage, None, &old).await;
    cached(&stage, Some("next"), &old_next).await;
    assert_eq!(stage.metric("spawns_total"), 1);

    let failed = stage.call("catalog", "test");
    let mut child = stage.next_process().await;
    let hello = child.read().await;
    assert_eq!(hello["method"], "initialize");
    child.say(json!({"jsonrpc": "2.0", "id": hello["id"], "error": {"code": -32603, "message": "not ready"}})).await;
    assert_eq!(failed.refusal().await.0, "initialize_failed");
    cached(&stage, None, &old).await;
    cached(&stage, Some("next"), &old_next).await;

    let started = stage.call("catalog", "test");
    let mut child = stage.next_child().await;
    let (id, _) = child.read_call().await;
    child.answer(id, "started").await;
    started.answer().await;
    let new = json!({"tools": [tool("new", true)], "nextCursor": "next"});
    let new_next = json!({"tools": [tool("new-next", true)]});
    serve_list(&mut child, stage.submit(tools_request(None, None)), &new).await;
    serve_list(
        &mut child,
        stage.submit(tools_request(Some("next"), None)),
        &new_next,
    )
    .await;
    cached(&stage, None, &new).await;
    assert_eq!(stage.metric("spawns_total"), 3);
}

#[tokio::test]
async fn list_changed_drops_kept_pages_and_fences_late_replies() {
    let stage = Stage::new(&["catalog"]).await;
    let old = json!({"tools": [tool("old", true)]});
    let mut child = prime(&stage, &old).await;

    let mut pending = stage.submit(tools_request(Some("pending"), None));
    let request = live_request(&mut child, &mut pending).await;
    child
        .say(json!({"jsonrpc": "2.0", "method": "notifications/message"}))
        .await;
    let barrier = stage.call("catalog", "test");
    let (id, _) = child.read_call().await;
    child.answer(id, "sent a different notification").await;
    barrier.answer().await;
    cached(&stage, None, &old).await;

    child
        .say(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))
        .await;
    reply(&mut child, &request["id"], &old).await;
    assert_eq!(
        pending.answer().await,
        old,
        "the caller still gets its own reply"
    );

    let new = json!({"tools": [tool("changed", true)]});
    serve_list(&mut child, stage.submit(tools_request(None, None)), &new).await;
    serve_list(
        &mut child,
        stage.submit(tools_request(Some("pending"), None)),
        &new,
    )
    .await;
    cached(&stage, None, &new).await;
    cached(&stage, Some("pending"), &new).await;
    assert_eq!(stage.metric("spawns_total"), 1);
}

#[tokio::test]
async fn pages_expire_after_24_hours_of_uptime_for_routes_and_rows() {
    let Stage { handler, listener } = Stage::new(&["catalog"]).await;
    let now = Arc::new(AtomicU64::new(123));
    let clock = Arc::clone(&now);
    let handler = Arc::into_inner(handler)
        .unwrap()
        .with_tools_cache_clock(move || Duration::from_millis(clock.load(Ordering::Relaxed)));
    let stage = Stage {
        handler: Arc::new(handler),
        listener,
    };
    let route = connector_route(&stage).await;
    let old = json!({"tools": [tool("old", true)]});
    let mut child = prime(&stage, &old).await;
    now.store(124, Ordering::Relaxed);
    serve_list(
        &mut child,
        stage.submit(tools_request(Some("later"), None)),
        &old,
    )
    .await;

    now.store(123 + DAY_MS - 1, Ordering::Relaxed);
    cached(&stage, None, &old).await;
    assert_eq!(row_reply(&stage, route).await["rows"][0]["can"]["reads"], 1);
    now.store(123 + DAY_MS, Ordering::Relaxed);
    assert!(row_reply(&stage, route).await["rows"][0]
        .get("can")
        .is_none());
    cached(&stage, Some("later"), &old).await;

    let new = json!({"tools": [tool("new", false)]});
    serve_list(&mut child, stage.submit(tools_request(None, None)), &new).await;
    now.store(123 + 2 * DAY_MS, Ordering::Relaxed);
    serve_list(&mut child, stage.submit(tools_request(None, None)), &old).await;
    assert_eq!(stage.metric("spawns_total"), 1);
}

#[tokio::test]
async fn fresh_requests_bypass_cache_and_share_one_idle_replacement() {
    let stage = Stage::new(&["catalog"]).await;
    let old = json!({"tools": [tool("old", true)]});
    let child = prime(&stage, &old).await;
    let unchanged = stage.submit(tools_request(None, Some(json!(false))));
    assert_eq!(answer_of(unchanged.outcome().await)["served_from"], "cache");

    let mut first = stage.submit(tools_request(None, Some(json!(true))));
    let mut second = stage.submit(tools_request(None, Some(json!(true))));
    let mut successor = tokio::select! {
        process = stage.next_process() => process,
        message = child_got_another_request(child) => panic!("the idle child got {message}"),
        outcome = &mut first.outcome => panic!("first refresh did not start a child: {:?}", outcome.unwrap()),
        outcome = &mut second.outcome => panic!("second refresh did not start a child: {:?}", outcome.unwrap()),
    };
    stage.wait_for_metric("calls_in_flight", 2).await;
    successor.shake_hands().await;
    let a = successor.read().await;
    let b = successor.read().await;
    let new = json!({"tools": [tool("new", true)]});
    for request in [a, b] {
        assert_eq!(request["method"], "tools/list");
        assert!(request.get("fresh").is_none());
        reply(&mut successor, &request["id"], &new).await;
    }
    let mut spawn_reports = 0;
    for request in [first, second] {
        let answer = answer_of(request.outcome().await);
        assert_eq!(answer["served_from"], "live");
        assert_eq!(answer["payload"], new);
        spawn_reports += usize::from(answer.get("spawn_elapsed_ms").is_some());
    }
    assert_eq!(spawn_reports, 1);
    cached(&stage, None, &new).await;
    assert_eq!(stage.metric("spawns_total"), 2);
}

async fn child_got_another_request(mut child: Child) -> Value {
    if let Some(message) = child.try_read().await {
        return message;
    }
    std::future::pending().await
}

#[tokio::test]
async fn a_running_tool_call_survives_a_fresh_list_request() {
    let stage = Stage::new(&["catalog"]).await;
    let old = json!({"tools": [tool("old", true)], "nextCursor": "next"});
    let mut child = prime(&stage, &old).await;
    let old_next = json!({"tools": [tool("old-next", true)]});
    let next = || stage.submit(tools_request(Some("next"), None));
    serve_list(&mut child, next(), &old_next).await;
    let mut running = stage.call("catalog", "test");
    let (id, _) = child.read_call().await;
    let fresh = stage.submit(tools_request(None, Some(json!(true))));
    let new = json!({"tools": [tool("new", true)], "nextCursor": "next"});
    tokio::select! {
        _ = serve_list(&mut child, fresh, &new) => {},
        outcome = &mut running.outcome => panic!("fresh ended the running call: {:?}", outcome.unwrap()),
        _ = stage.next_process() => panic!("fresh started another child while a call was running"),
    }
    // The page that follows belongs to the same list as the fresh one.
    let new_next = json!({"tools": [tool("new-next", true)]});
    serve_list(&mut child, next(), &new_next).await;
    cached(&stage, Some("next"), &new_next).await;
    child.answer(id, "finished as usual").await;
    assert_eq!(running.answer().await["text"], "finished as usual");
    cached(&stage, None, &new).await;
    assert_eq!(stage.metric("spawns_total"), 1);
}

#[tokio::test]
async fn only_tools_list_accepts_a_boolean_fresh_member() {
    let stage = Stage::new(&["catalog"]).await;
    let mut requests = Vec::new();
    for fresh in [json!(true), json!(false), Value::Null] {
        requests.push(json!({"server": "catalog", "op": "tools/call",
            "payload": {"method": "tools/call", "params": {"name": "test"}}, "fresh": fresh}));
    }
    requests.push(tools_request(None, Some(Value::Null)));
    requests.push(tools_request(None, Some(json!("true"))));
    for request in requests {
        let (code, detail) = stage.submit(request).refusal().await;
        assert_eq!(code, "invalid_params");
        assert_eq!(detail["field"], "fresh");
    }
    assert_eq!(stage.metric("spawns_total"), 0);
}

async fn notice(watch: &mut mcp_stdio_adapter::adapter::ConnectorsWatch<'_>) -> Value {
    let bytes = tokio::time::timeout(Duration::from_secs(3), watch.next())
        .await
        .expect("the watcher did not hear about a change to the row");
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn a_watcher_hears_when_counts_change_and_when_they_are_dropped() {
    let stage = Stage::new(&["catalog"]).await;
    let route = connector_route(&stage).await;
    let old = json!({"tools": [tool("old", true)]});
    let mut child = prime(&stage, &old).await;
    let mut watch = stage
        .handler
        .watch_connectors(route, &serde_json::from_slice(WATCH).unwrap())
        .unwrap();
    let initial = notice(&mut watch).await;
    assert_eq!(row_reply(&stage, route).await["rows"][0]["can"]["reads"], 1);

    // Keep the child running so only the counts, not its status, can change.
    let busy = stage.call("catalog", "test");
    let (id, _) = child.read_call().await;
    let new = json!({"tools": [tool("new", false)]});
    serve_list(
        &mut child,
        stage.submit(tools_request(None, Some(json!(true)))),
        &new,
    )
    .await;
    let updated = notice(&mut watch).await;
    assert_eq!(updated["seq"], 2);
    assert_ne!(updated["version"], initial["version"]);
    assert_eq!(
        row_reply(&stage, route).await["rows"][0]["can"]["writes"],
        1
    );

    child
        .say(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))
        .await;
    let dropped = notice(&mut watch).await;
    assert_eq!(dropped["seq"], 3);
    assert_ne!(dropped["version"], updated["version"]);
    let rows = row_reply(&stage, route).await;
    assert_eq!(dropped["version"], rows["version"]);
    assert!(rows["rows"][0].get("can").is_none());
    child.answer(id, "done").await;
    busy.answer().await;
}
