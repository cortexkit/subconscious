use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    constants::BASE_ENV_KEYS,
    registry::{parse_document, ServerRegistry},
};
use serde_json::{json, Value};
use subc_client_rs::{async_trait, HandlerOutcome};
use tokio_util::sync::CancellationToken;

struct RotatingResolver {
    value: Mutex<String>,
    calls: Mutex<u64>,
}

impl RotatingResolver {
    fn new(value: &str) -> Self {
        Self {
            value: Mutex::new(value.to_string()),
            calls: Mutex::new(0),
        }
    }

    fn rotate(&self, value: &str) {
        *self.value.lock().unwrap() = value.to_string();
    }

    fn calls(&self) -> u64 {
        *self.calls.lock().unwrap()
    }
}

#[async_trait]
impl CredentialResolver for RotatingResolver {
    async fn resolve(&self, _handle: &str) -> Result<String, CredentialResolutionError> {
        *self.calls.lock().unwrap() += 1;
        Ok(self.value.lock().unwrap().clone())
    }
}

struct MissingResolver;

#[async_trait]
impl CredentialResolver for MissingResolver {
    async fn resolve(&self, _handle: &str) -> Result<String, CredentialResolutionError> {
        Err(CredentialResolutionError)
    }
}

fn fixture_path() -> String {
    warm_fixture();
    env!("CARGO_BIN_EXE_fake-mcp-child").to_string()
}

/// Pay the macOS first-exec assessment toll on the freshly built fixture
/// binary once, outside any spawn/initialize budget. Cargo mints a new inode
/// for the fixture on every rebuild, and under host load the kernel's
/// first-execution assessment of a new inode can stall for tens of seconds;
/// unwarmed, that toll lands inside spawn_initialize_budget and converts
/// framing/idle-shed tests into initialize_failed flakes. The fixture exits
/// on stdin EOF, so a null-stdin run terminates immediately once assessed.
fn warm_fixture() {
    static WARM: std::sync::Once = std::sync::Once::new();
    WARM.call_once(|| {
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_fake-mcp-child"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

fn test_settings() -> LifecycleSettings {
    LifecycleSettings {
        spawn_initialize_budget: Duration::from_secs(30),
        spawn_attempt_budget: 3,
        spawn_retry_cooldown: Duration::from_secs(60),
        eviction_grace: Duration::ZERO,
        ping_answer_budget: Duration::from_millis(200),
        idle_ttl_override: Some(Duration::ZERO),
    }
}

fn registry(servers: Value) -> ServerRegistry {
    parse_document(
        Path::new("fixture-registry.jsonc"),
        &json!({"servers":servers}).to_string(),
    )
    .expect("fixture registry parses")
    .0
}

fn server(env: Value) -> Value {
    json!({
        "command": fixture_path(),
        "env": env,
    })
}

async fn call(handler: &AdapterHandler, server: &str, method: &str, params: Value) -> Value {
    let outcome = handler
        .route_outcome(
            &serde_json::to_vec(&json!({
                "server": server,
                "op": method,
                "payload": { "method": method, "params": params },
            }))
            .unwrap(),
        )
        .await;
    let HandlerOutcome::Response(body) = outcome else {
        panic!("fixture call must succeed: {outcome:?}");
    };
    serde_json::from_slice(&body).unwrap()
}

async fn refusal(handler: &AdapterHandler, server: &str, method: &str) -> (String, Value) {
    let outcome = handler
        .route_outcome(
            &serde_json::to_vec(&json!({
                "server": server,
                "op": method,
                "payload": { "method": method },
            }))
            .unwrap(),
        )
        .await;
    let HandlerOutcome::ErrorWithDetail { code, detail, .. } = outcome else {
        panic!("fixture call must be refused: {outcome:?}");
    };
    (code, detail)
}

/// Mirror of the adapter's declared-override semantics: on Windows a declared
/// variable replaces base keys differing only by case (env keys are
/// case-insensitive there); on Unix keys are distinct.
fn declare(expected: &mut BTreeMap<String, String>, key: &str, value: &str) {
    #[cfg(windows)]
    expected.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
    expected.insert(key.to_string(), value.to_string());
}

/// Waits until the slot's eviction timer has actually fired. The re-armed
/// timer needs a few scheduler rounds to observe the zero test TTL, so a fixed
/// yield count is not enough under load.
async fn evict_after_test_ttl(handler: &AdapterHandler, expected_evictions: u64) {
    for _ in 0..400 {
        let evictions = handler.metrics().snapshot()["idle_evictions_total"]
            .as_u64()
            .unwrap();
        if evictions >= expected_evictions {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("idle eviction count did not reach {expected_evictions}");
}

async fn remove_all_servers(handler: &AdapterHandler) {
    use subc_client_rs::{
        config::{ConfigStatus, ConfigView},
        ModuleHandler,
    };
    let view = ConfigView::new(
        1,
        json!({"servers": {}}),
        BTreeMap::new(),
        vec![],
        ConfigStatus::Active,
    );
    handler.config_apply(view).await.unwrap();
}

/// Waits until no child is left. A child ends in the background, after its last
/// caller got its reply.
async fn wait_for_no_children(handler: &AdapterHandler) {
    let gone = async {
        while handler.metrics().snapshot()["children_live"] != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), gone)
        .await
        .expect("every child must be ended");
}

#[tokio::test]
async fn real_stdio_child_is_lazily_spawned_isolated_and_resolved_again_after_idle_shed() {
    let resolver = Arc::new(RotatingResolver::new("first-secret"));
    let mut env = serde_json::Map::new();
    env.insert("FIXTURE_MODE".to_string(), json!({"value": "normal"}));
    env.insert("PATH".to_string(), json!({"value": "shadowed-path"}));
    env.insert(
        "TAGGED".to_string(),
        json!({"credential_ref": {"vault_ref":"vault:fixture"}}),
    );
    let handler = AdapterHandler::with_resolver(
        registry(json!({"fixture": server(Value::Object(env))})),
        resolver.clone(),
        test_settings(),
    );

    assert_eq!(handler.metrics().snapshot()["children_live"], 0);
    let first = call(&handler, "fixture", "tools/call", json!({"check": "env"})).await;
    assert_eq!(first["served_from"], "live");
    assert!(first.get("spawn_elapsed_ms").is_some());
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 1);

    let child_environment: BTreeMap<String, String> =
        serde_json::from_value(first["payload"]["environment"].clone()).unwrap();
    let mut expected: BTreeMap<String, String> = BASE_ENV_KEYS
        .iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| ((*key).to_string(), value))
        })
        .collect();
    declare(&mut expected, "FIXTURE_MODE", "normal");
    declare(&mut expected, "PATH", "shadowed-path");
    declare(&mut expected, "TAGGED", "first-secret");
    assert_eq!(child_environment, expected);
    assert!(!child_environment.contains_key("SUBC_MODULE_ID"));
    assert!(!child_environment.contains_key("SUBC_LAUNCH_NONCE"));

    evict_after_test_ttl(&handler, 1).await;
    assert_eq!(handler.metrics().snapshot()["idle_evictions_total"], 1);

    resolver.rotate("second-secret");
    let second = call(
        &handler,
        "fixture",
        "tools/call",
        json!({"check": "rotation"}),
    )
    .await;
    assert_eq!(second["served_from"], "live");
    assert_eq!(second["payload"]["environment"]["TAGGED"], "second-secret");
    assert_ne!(first["payload"]["pid"], second["payload"]["pid"]);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 2);
    assert_eq!(resolver.calls(), 2);

    evict_after_test_ttl(&handler, 2).await;
}

#[tokio::test]
async fn spawn_failed_refusal_fence_has_retry_after_ms_for_an_unexecutable_child() {
    let handler = AdapterHandler::with_resolver(
        registry(json!({"missing": {"command": "/definitely/not/a/real/mcp-child"}})),
        Arc::new(MissingResolver),
        test_settings(),
    );

    let (code, detail) = refusal(&handler, "missing", "tools/list").await;

    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["cause"], "exec");
    assert!(detail.get("retry_after_ms").is_some());
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}

#[tokio::test]
async fn vault_miss_spawn_failed_refusal_fence_names_variable_not_handle_or_secret() {
    let handler = AdapterHandler::with_resolver(
        registry(json!({
            "vaulted": server(json!({"TOKEN": {"credential_ref": {"vault_ref":"vault:never-echo-this"}}}))
        })),
        Arc::new(MissingResolver),
        test_settings(),
    );

    let (code, detail) = refusal(&handler, "vaulted", "tools/list").await;
    let rendered = detail.to_string();

    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["cause"], "credential_resolution");
    assert_eq!(detail["env_var"], "TOKEN");
    assert!(!rendered.contains("never-echo-this"));
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}

#[tokio::test]
async fn wedged_child_call_ends_at_deadline_and_later_calls_are_not_queued_behind_it() {
    let handler = AdapterHandler::with_resolver(
        registry(json!({"wedged": {
            "command": fixture_path(),
            "deadline_ms": 15000,
            "env": {"FIXTURE_MODE": {"value": "hang-calls"}}
        }})),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
    );
    // The deadline also covers the child's start, and a call that runs out of
    // time there is refused with another code. A start took more than 15 seconds
    // on a busy Windows machine, so the child runs before the calls that count.
    for attempt in 1.. {
        let list = json!({
            "server": "wedged",
            "op": "tools/list",
            "payload": { "method": "tools/list" },
        });
        match handler
            .route_outcome(&serde_json::to_vec(&list).unwrap())
            .await
        {
            HandlerOutcome::Response(_) => break,
            refused if attempt == 3 => panic!("the fixture didn't start: {refused:?}"),
            _ => {}
        }
    }

    // The first call wedges inside the child, and the second begins while the
    // first is still waiting. Each must end at its own deadline.
    let (first, second) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(60),
            refusal(&handler, "wedged", "tools/call")
        ),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tokio::time::timeout(
                Duration::from_secs(60),
                refusal(&handler, "wedged", "tools/call"),
            )
            .await
        }
    );

    let (code, _detail) = first.expect("first call must end at the configured deadline, not hang");
    assert_eq!(code, "child_unresponsive");
    let (code, _detail) = second.expect("second call must not queue behind the wedged one");
    assert_eq!(code, "child_unresponsive");
    wait_for_no_children(&handler).await;
}

#[tokio::test]
async fn cancelled_call_stops_waiting_on_a_wedged_child() {
    let handler = Arc::new(AdapterHandler::with_resolver(
        registry(json!({"wedged": {
            "command": fixture_path(),
            "deadline_ms": 60000,
            "env": {"FIXTURE_MODE": {"value": "hang"}}
        }})),
        Arc::new(MissingResolver),
        test_settings(),
    ));
    let caller = Arc::clone(&handler);
    let token = CancellationToken::new();
    let cancel = token.clone();
    let call = tokio::spawn(async move {
        caller
            .route_outcome_with_cancellation(
                &serde_json::to_vec(&json!({
                    "server": "wedged",
                    "op": "tools/call",
                    "payload": { "method": "tools/call" },
                }))
                .unwrap(),
                cancel,
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    token.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("a cancelled call must stop waiting on the child")
        .expect("call task must not panic");
    let HandlerOutcome::ErrorWithDetail { code, .. } = outcome else {
        panic!("cancelled call must end as a refusal: {outcome:?}");
    };
    assert_eq!(code, "child_unresponsive");
    wait_for_no_children(&handler).await;
}

#[tokio::test]
async fn idle_eviction_keeps_one_timer_task_per_server_across_calls() {
    let handler = AdapterHandler::with_resolver(
        registry(json!({
            "one": server(json!({"FIXTURE_MODE": {"value": "normal"}})),
            "two": server(json!({"FIXTURE_MODE": {"value": "normal"}})),
        })),
        Arc::new(MissingResolver),
        LifecycleSettings {
            // Long production TTL: the timers stay asleep for the whole test,
            // so every live timer is observable in the metric.
            idle_ttl_override: None,
            ..test_settings()
        },
    );

    for _ in 0..3 {
        call(&handler, "one", "tools/call", json!({})).await;
    }
    assert_eq!(handler.metrics().snapshot()["eviction_timers_live"], 1);

    call(&handler, "two", "tools/call", json!({})).await;
    assert_eq!(handler.metrics().snapshot()["eviction_timers_live"], 2);
}

#[tokio::test]
async fn framing_kill_refusal_fence_names_the_ceiling_and_other_server_remains_live() {
    let handler = AdapterHandler::with_resolver(
        registry(json!({
            "oversized": {
                "command": fixture_path(),
                "frame_ceiling_bytes": 64,
                "env": {"FIXTURE_MODE": {"value": "oversized"}}
            },
            "normal": server(json!({"FIXTURE_MODE": {"value": "normal"}})),
        })),
        Arc::new(MissingResolver),
        test_settings(),
    );

    let (code, detail) = refusal(&handler, "oversized", "tools/list").await;

    assert_eq!(code, "child_framing_error");
    assert_eq!(detail["ceiling_bytes"], 64);
    assert!(detail["observed_bytes"].as_u64().unwrap() > 64);
    wait_for_no_children(&handler).await;
    let normal = call(&handler, "normal", "tools/list", json!({})).await;
    assert_eq!(normal["payload"]["tools"][0]["name"], "fixture");

    evict_after_test_ttl(&handler, 1).await;
}

fn mode_handler(mode: &str) -> AdapterHandler {
    AdapterHandler::with_resolver(
        registry(json!({"fixture": server(json!({"FIXTURE_MODE": {"value": mode}}))})),
        Arc::new(MissingResolver),
        test_settings(),
    )
}

#[tokio::test]
async fn initialize_error_is_refused_before_tool_dispatch() {
    let home = cortexkit_test_support::ScratchDir::new("initialize-error-frames");
    let events = home.join("frames.jsonl");
    let handler = AdapterHandler::with_resolver(
        registry(
            json!({"fixture":server(json!({"FIXTURE_MODE":{"value":"initialize-error"},
            "FIXTURE_EVENTS_PATH":{"value":events.to_string_lossy()}}))}),
        ),
        Arc::new(MissingResolver),
        test_settings(),
    );
    let (code, _) = refusal(&handler, "fixture", "tools/call").await;
    assert_eq!(code, "initialize_failed");
    wait_for_no_children(&handler).await;
    let frames: Vec<Value> = std::fs::read_to_string(events)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        frames.len(),
        1,
        "initialize refusal must not write initialized or a tool request"
    );
    assert_eq!(frames[0]["method"], "initialize");
}

#[tokio::test]
async fn tools_list_cache_preserves_cursor_pages_in_both_orders() {
    for second_first in [false, true] {
        let handler = mode_handler("paginated");
        let params = if second_first {
            json!({"cursor":"p2"})
        } else {
            json!({})
        };
        let first = call(&handler, "fixture", "tools/list", params.clone()).await;
        assert_eq!(
            first["payload"]["tools"][0]["name"],
            if second_first { "second" } else { "first" }
        );
        let other_params = if second_first {
            json!({})
        } else {
            json!({"cursor":"p2"})
        };
        let other = call(&handler, "fixture", "tools/list", other_params).await;
        assert_eq!(
            other["payload"]["tools"][0]["name"],
            if second_first { "first" } else { "second" }
        );
        let cached = call(&handler, "fixture", "tools/list", params).await;
        assert_eq!(cached["served_from"], "cache");
        assert_eq!(cached["payload"], first["payload"]);
    }
}

#[tokio::test]
async fn server_request_with_call_id_is_not_a_response() {
    let handler = mode_handler("same-id-ping");
    let result = call(&handler, "fixture", "tools/call", json!({"name":"fixture"})).await;
    assert_eq!(result["payload"]["echo"]["name"], "fixture");
    evict_after_test_ttl(&handler, 1).await;
}

#[tokio::test]
async fn discovery_deadline_is_not_retried_and_reports_child_unresponsive() {
    // The deadline covers the start of the child, too. On a busy Windows machine that
    // alone can take longer than 200 ms, and then the refusal is another one.
    let handler = AdapterHandler::with_resolver(
        registry(
            json!({"fixture": {"command":fixture_path(), "deadline_ms":3_000,
            "env":{"FIXTURE_MODE":{"value":"hang"}}}}),
        ),
        Arc::new(MissingResolver),
        test_settings(),
    );
    let (code, _) = refusal(&handler, "fixture", "tools/list").await;
    assert_eq!(code, "child_unresponsive");
    assert_eq!(
        handler.metrics().snapshot()["spawns_total"],
        1,
        "deadline exhaustion cannot buy another full deadline"
    );
}

#[tokio::test]
async fn spawn_elapsed_excludes_slow_tool_execution() {
    let handler = mode_handler("slow");
    let start = std::time::Instant::now();
    let reply = call(&handler, "fixture", "tools/call", json!({})).await;
    let total = start.elapsed().as_millis() as u64;
    let spawn = reply["spawn_elapsed_ms"].as_u64().unwrap();
    assert!(
        total.saturating_sub(spawn) >= 180,
        "tool latency belongs outside spawn cost: total={total}, spawn={spawn}"
    );
    evict_after_test_ttl(&handler, 1).await;
}

#[tokio::test]
async fn early_child_exits_exhaust_spawn_budget() {
    let handler = AdapterHandler::with_resolver(
        registry(json!({"fixture":server(json!({"FIXTURE_MODE":{"value":"early-exit"}}))})),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
    );
    for _ in 0..3 {
        assert_eq!(
            refusal(&handler, "fixture", "tools/call").await.0,
            "call_outcome_unknown"
        );
    }
    let (code, detail) = refusal(&handler, "fixture", "tools/call").await;
    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["cause"], "early_exit");
    assert!(detail["retry_after_ms"].as_u64().unwrap() > 0);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 3);
}

#[tokio::test]
async fn child_exit_after_healthy_window_resets_earlier_failure_streak() {
    let home = cortexkit_test_support::ScratchDir::new("early-exit-recovery");
    let generations = home.join("generations");
    std::fs::write(&generations, "0").unwrap();
    let handler = AdapterHandler::with_resolver(
        registry(json!({"fixture":server(json!({
            "FIXTURE_MODE":{"value":"early-exit-recovery"},
            "FIXTURE_GENERATION_PATH":{"value":generations.to_string_lossy()},
        }))})),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
    );

    // Two early failures precede a replacement that survives the window and
    // exits during its first call. No subsequent call observes it still alive.
    // Recovery must leave a fresh budget for three more early failures.
    for generation in 1..=6 {
        let (code, _) = refusal(&handler, "fixture", "tools/call").await;
        assert_eq!(
            code, "call_outcome_unknown",
            "generation {generation} must be admitted"
        );
        assert_eq!(
            std::fs::read_to_string(&generations).unwrap(),
            generation.to_string()
        );
    }
    let (code, detail) = refusal(&handler, "fixture", "tools/call").await;
    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["cause"], "early_exit");
    assert!(detail["retry_after_ms"].as_u64().unwrap() > 0);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 6);
    assert_eq!(handler.metrics().snapshot()["spawn_failures_total"], 5);
    wait_for_no_children(&handler).await;
}

#[tokio::test]
async fn idle_children_are_evicted_at_global_capacity() {
    let servers: serde_json::Map<String, Value> = (0..9)
        .map(|i| (format!("s{i}"), server(json!({}))))
        .collect();
    let handler = AdapterHandler::with_resolver(
        registry(Value::Object(servers)),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
    );
    for i in 0..9 {
        call(&handler, &format!("s{i}"), "tools/call", json!({})).await;
        assert!(
            handler.metrics().snapshot()["children_live"]
                .as_u64()
                .unwrap()
                <= 8
        );
    }
    assert_eq!(handler.metrics().snapshot()["idle_evictions_total"], 1);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 9);
}

#[cfg(unix)]
#[tokio::test]
async fn teardown_kills_grandchild_ignoring_sigterm() {
    let handler = mode_handler("tree");
    let reply = call(&handler, "fixture", "tools/call", json!({})).await;
    let pid =
        rustix::process::Pid::from_raw(reply["payload"]["grandchild_pid"].as_u64().unwrap() as i32)
            .unwrap();
    evict_after_test_ttl(&handler, 1).await;
    let gone = tokio::task::spawn_blocking(move || {
        cortexkit_test_support::wait_until_gone(pid.as_raw_nonzero().get(), Duration::from_secs(2))
    })
    .await
    .expect("wait for grandchild exit");
    // A failed regression must not leave its intentionally uncontained helper behind.
    if !gone {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
    assert!(
        gone,
        "session teardown must kill descendants even when they ignore SIGTERM"
    );
}

#[tokio::test]
async fn busy_children_refuse_at_global_capacity() {
    let servers: serde_json::Map<String, Value> = (0..9)
        .map(|i| {
            (
                format!("s{i}"),
                server(json!({"FIXTURE_MODE":{"value":"hang"}})),
            )
        })
        .collect();
    let handler = Arc::new(AdapterHandler::with_resolver(
        registry(Value::Object(servers)),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
    ));
    let token = CancellationToken::new();
    let mut calls = Vec::new();
    for i in 0..8 {
        let handler = Arc::clone(&handler);
        let token = token.clone();
        calls.push(tokio::spawn(async move { handler.route_outcome_with_cancellation(
            &serde_json::to_vec(&json!({"server":format!("s{i}"), "op":"tools/call", "payload":{"method":"tools/call"}})).unwrap(), token,
        ).await }));
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while handler.metrics().snapshot()["children_live"]
            .as_u64()
            .unwrap()
            < 8
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let ninth_handler = Arc::clone(&handler);
    let ninth_token = token.clone();
    let mut ninth_call = tokio::spawn(async move {
        ninth_handler
            .route_outcome_with_cancellation(
                br#"{"server":"s8","op":"tools/call","payload":{"method":"tools/call"}}"#,
                ninth_token,
            )
            .await
    });
    let ninth = tokio::time::timeout(Duration::from_secs(2), &mut ninth_call).await;
    token.cancel();
    if ninth.is_err() {
        ninth_call.await.unwrap();
    }
    for call in calls {
        call.await.unwrap();
    }
    let outcome = ninth
        .expect("busy capacity must refuse instead of spawning")
        .unwrap();
    let HandlerOutcome::ErrorWithDetail { code, .. } = outcome else {
        panic!("capacity must refuse: {outcome:?}");
    };
    assert_eq!(code, "child_capacity");
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 8);
    // A child whose call was cancelled before it was sent stays, idle.
    remove_all_servers(&handler).await;
    wait_for_no_children(&handler).await;
}

#[tokio::test]
async fn managed_settings_restarts_only_changed_live_children_and_retires_old_cache() {
    use subc_client_rs::{
        config::{ConfigStatus, ConfigView},
        ModuleHandler,
    };

    let old = json!({
        "change": server(json!({"LEVEL":{"value":"old"}})),
        "keep": server(json!({})),
        "remove": server(json!({})),
        "disable": server(json!({})),
    });
    let handler = AdapterHandler::with_resolver(
        registry(old.clone()),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
    );
    let old_changed = call(&handler, "change", "tools/call", json!({})).await;
    let kept = call(&handler, "keep", "tools/call", json!({})).await;
    call(&handler, "remove", "tools/call", json!({})).await;
    call(&handler, "disable", "tools/call", json!({})).await;
    for server in ["keep", "change"] {
        assert_eq!(
            call(&handler, server, "tools/list", json!({})).await["served_from"],
            "live"
        );
        assert_eq!(
            call(&handler, server, "tools/list", json!({})).await["served_from"],
            "cache"
        );
    }

    let mut updated = old.clone();
    updated["change"]["env"]["LEVEL"]["value"] = json!("new");
    updated["disable"]["disabled"] = json!(true);
    updated.as_object_mut().unwrap().remove("remove");
    updated["cold"] = server(json!({}));
    let view = ConfigView::new(
        1,
        json!({"servers":updated}),
        BTreeMap::new(),
        vec![],
        ConfigStatus::Active,
    );
    handler.config_apply(view).await.unwrap();

    let metrics = handler.metrics().snapshot();
    assert_eq!(
        metrics["spawns_total"], 5,
        "only the changed live child restarted"
    );
    assert_eq!(
        metrics["children_live"], 2,
        "removed and disabled live children stopped"
    );
    assert_eq!(
        call(&handler, "keep", "tools/list", json!({})).await["served_from"],
        "cache"
    );
    assert_eq!(
        call(&handler, "change", "tools/list", json!({})).await["served_from"],
        "live"
    );
    let still_kept = call(&handler, "keep", "tools/call", json!({})).await;
    assert_eq!(kept["payload"]["pid"], still_kept["payload"]["pid"]);
    let changed = call(&handler, "change", "tools/call", json!({})).await;
    assert_ne!(old_changed["payload"]["pid"], changed["payload"]["pid"]);
    assert_eq!(changed["payload"]["environment"]["LEVEL"], "new");
    assert_eq!(
        refusal(&handler, "remove", "tools/call").await.0,
        "server_unknown"
    );
    assert_eq!(
        refusal(&handler, "disable", "tools/call").await.0,
        "server_disabled"
    );
    call(&handler, "cold", "tools/call", json!({})).await;
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 6);
}

#[tokio::test]
async fn full_access_keeps_the_configured_cwd_and_ignores_folder_restrictions() {
    let root = cortexkit_test_support::ScratchDir::new("mcp-full-access-child");
    let working = root.join("working");
    std::fs::create_dir(&working).unwrap();
    let inherited_tmpdir = std::env::var("TMPDIR").ok();
    let handler = AdapterHandler::with_resolver_in_data_dir(
        registry(json!({"fixture": {
            "command": fixture_path(),
            "access": "full",
            "folders": [root.join("missing-folder")],
            "cwd": working.clone(),
        }})),
        Arc::new(MissingResolver),
        test_settings(),
        root.join("data"),
    );

    let reply = call(&handler, "fixture", "tools/call", json!({})).await;

    // Compare resolved paths: on Windows the child may report a short (8.3)
    // form while canonicalize returns the verbatim long form.
    let reported = PathBuf::from(reply["payload"]["working_folder"].as_str().unwrap());
    assert_eq!(
        reported.canonicalize().unwrap(),
        working.canonicalize().unwrap()
    );
    assert_eq!(
        reply["payload"]["environment"]
            .get("TMPDIR")
            .and_then(Value::as_str),
        inherited_tmpdir.as_deref()
    );
    assert!(!root.join("data").exists());
}

#[cfg(not(windows))]
#[tokio::test]
async fn restricted_access_refuses_launcher_missing_without_spawning_the_program() {
    let root = cortexkit_test_support::ScratchDir::new("mcp-launcher-missing");
    let selected = root.join("selected");
    std::fs::create_dir(&selected).unwrap();
    let events = root.join("events.jsonl");

    for access in ["folders_internet", "folders_offline"] {
        let handler = AdapterHandler::with_resolver_in_data_dir(
            registry(json!({"fixture": {
                "command": fixture_path(),
                "access": access,
                "folders": [selected.clone()],
                "env": {"FIXTURE_EVENTS_PATH": {"value": events.to_string_lossy()}},
            }})),
            Arc::new(MissingResolver),
            test_settings(),
            root.join("data"),
        );

        let (code, detail) = refusal(&handler, "fixture", "tools/list").await;

        assert_eq!(code, "spawn_failed");
        assert_eq!(detail["cause"], "launcher_missing");
        assert_eq!(detail["reason"], "launcher_missing");
        assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
        assert_eq!(handler.metrics().snapshot()["children_live"], 0);
        assert!(!events.exists(), "the restricted program was executed");
        assert!(root.join("data/servers/fixture/tmp").is_dir());
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn cwd_outside_selected_folders_is_refused_without_spawning_the_program() {
    let root = cortexkit_test_support::ScratchDir::new("mcp-cwd-refusal");
    let selected = root.join("selected");
    let outside = root.join("outside");
    std::fs::create_dir(&selected).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let events = root.join("events.jsonl");
    let handler = AdapterHandler::with_resolver_in_data_dir(
        registry(json!({"fixture": {
            "command": fixture_path(),
            "access": "folders_internet",
            "folders": [selected],
            "cwd": outside,
            "env": {"FIXTURE_EVENTS_PATH": {"value": events.to_string_lossy()}},
        }})),
        Arc::new(MissingResolver),
        test_settings(),
        root.join("data"),
    );

    let (code, detail) = refusal(&handler, "fixture", "tools/list").await;

    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["cause"], "cwd_outside_folders");
    assert_eq!(detail["reason"], "cwd_outside_folders");
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
    assert!(!events.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn restricted_access_is_refused_as_unavailable_on_windows_without_spawning() {
    let root = cortexkit_test_support::ScratchDir::new("mcp-windows-access-refusal");
    let handler = AdapterHandler::with_resolver_in_data_dir(
        registry(json!({"fixture": {
            "command": fixture_path(),
            "access": "folders_internet",
        }})),
        Arc::new(MissingResolver),
        test_settings(),
        root.join("data"),
    );

    let (code, detail) = refusal(&handler, "fixture", "tools/list").await;

    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["cause"], "access_unavailable");
    assert_eq!(detail["reason"], "access_unavailable");
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}

#[cfg(not(windows))]
#[tokio::test]
async fn changing_access_folders_or_cwd_restarts_a_live_server() {
    use subc_client_rs::{
        config::{ConfigStatus, ConfigView},
        ModuleHandler,
    };

    let root = cortexkit_test_support::ScratchDir::new("mcp-access-live-restart");
    let first = root.join("first");
    let second = root.join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let initial = json!({
        "command": fixture_path(),
        "access": "full",
        "folders": [first.clone()],
        "cwd": first.clone(),
    });
    let handler = AdapterHandler::with_resolver_in_data_dir(
        registry(json!({"fixture":initial.clone()})),
        Arc::new(MissingResolver),
        LifecycleSettings {
            idle_ttl_override: None,
            ..test_settings()
        },
        root.join("data"),
    );
    let original = call(&handler, "fixture", "tools/call", json!({})).await;
    let apply = |generation, server: Value| {
        let view = ConfigView::new(
            generation,
            json!({"servers":{"fixture":server}}),
            BTreeMap::new(),
            vec![],
            ConfigStatus::Active,
        );
        handler.config_apply(view)
    };

    let mut changed = initial.clone();
    changed["folders"] = json!([first.clone(), second.clone()]);
    apply(1, changed.clone()).await.unwrap();
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 2);
    let folder_change = call(&handler, "fixture", "tools/call", json!({})).await;
    assert_ne!(original["payload"]["pid"], folder_change["payload"]["pid"]);

    changed["cwd"] = json!(second.clone());
    apply(2, changed.clone()).await.unwrap();
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 3);
    let cwd_change = call(&handler, "fixture", "tools/call", json!({})).await;
    assert_ne!(
        folder_change["payload"]["pid"],
        cwd_change["payload"]["pid"]
    );
    assert_eq!(
        cwd_change["payload"]["working_folder"],
        json!(second.canonicalize().unwrap())
    );

    changed["access"] = json!("folders_internet");
    apply(3, changed).await.unwrap();
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 3);
    assert_eq!(handler.metrics().snapshot()["children_live"], 0);
    let (code, detail) = refusal(&handler, "fixture", "tools/list").await;
    assert_eq!(code, "spawn_failed");
    assert_eq!(detail["reason"], "launcher_missing");
}
