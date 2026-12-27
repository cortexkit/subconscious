//! Every successful tool reply names whether its `payload` is the server's JSON-RPC
//! `result` or its `error`, whether it was served live or from the discovery cache.

use std::{fs, path::Path, sync::Arc, time::Duration};

use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    registry::parse_document,
};
use serde_json::{json, Value};
use subc_client_rs::{async_trait, HandlerOutcome};

struct MissingResolver;

#[async_trait]
impl CredentialResolver for MissingResolver {
    async fn resolve(&self, _handle: &str) -> Result<String, CredentialResolutionError> {
        Err(CredentialResolutionError)
    }
}

fn fixture_path() -> &'static str {
    static WARM: std::sync::Once = std::sync::Once::new();
    // Run the freshly built fixture once so macOS's first-launch check of a new binary
    // does not eat into a test's spawn budget.
    WARM.call_once(|| {
        let _ = std::process::Command::new(env!("CARGO_BIN_EXE_fake-mcp-child"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
    env!("CARGO_BIN_EXE_fake-mcp-child")
}

/// One server, `weather`, run by the fixture child in its `catalog` mode, which answers
/// like a small real MCP server.
fn handler() -> AdapterHandler {
    let settings = json!({"servers": {"weather": {
        "command": fixture_path(),
        "env": {"FIXTURE_MODE": {"value": "catalog"}},
    }}});
    let (registry, _) = parse_document(Path::new("fixture-registry.jsonc"), &settings.to_string())
        .expect("fixture registry parses");
    AdapterHandler::with_resolver(
        registry,
        Arc::new(MissingResolver),
        LifecycleSettings {
            spawn_initialize_budget: Duration::from_secs(30),
            eviction_grace: Duration::ZERO,
            ..LifecycleSettings::default()
        },
    )
}

// Requests are spelled out so the sample bytes keep one key order whatever serde_json
// features the workspace enables.
const LIST: &[u8] = br#"{"op":"tools/list","payload":{"method":"tools/list"},"server":"weather"}"#;
const LIST_FRESH: &[u8] =
    br#"{"fresh":true,"op":"tools/list","payload":{"method":"tools/list"},"server":"weather"}"#;
const LIST_NEXT_PAGE: &[u8] = br#"{"op":"tools/list","payload":{"method":"tools/list","params":{"cursor":"page-2"}},"server":"weather"}"#;
const LIST_BAD_CURSOR: &[u8] = br#"{"op":"tools/list","payload":{"method":"tools/list","params":{"cursor":"expired"}},"server":"weather"}"#;
const CALL: &[u8] = br#"{"op":"tools/call","payload":{"method":"tools/call","params":{"arguments":{"city":"Lisbon"},"name":"get_forecast"}},"server":"weather"}"#;
const CALL_UNKNOWN_TOOL: &[u8] = br#"{"op":"tools/call","payload":{"method":"tools/call","params":{"arguments":{},"name":"get_tides"}},"server":"weather"}"#;

async fn served(handler: &AdapterHandler, request: &[u8]) -> Value {
    let outcome = handler.route_outcome(request).await;
    let HandlerOutcome::Response(body) = outcome else {
        panic!("the request must be served: {outcome:?}");
    };
    serde_json::from_slice(&body).unwrap()
}

fn sample_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/mcp-server-entry-v1")
        .join(format!("{name}.json"))
}

fn check_request_vector(name: &str, body: &[u8]) {
    let path = sample_path(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, body).unwrap();
    } else {
        assert_eq!(body, fs::read(&path).unwrap(), "bytes changed: {name}");
    }
}

/// Replies have no fixed key order, so they are compared as JSON values; the sample
/// file holds the RFC 8785 canonical bytes.
fn check_reply_vector(name: &str, reply: &Value) {
    let path = sample_path(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, serde_jcs::to_vec(reply).unwrap()).unwrap();
    } else {
        let sample: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(*reply, sample, "reply changed: {name}");
    }
}

/// The serve time and the start-up cost change on every run. Check that they are
/// whole milliseconds, then pin them to the values the samples show. Returns the
/// real serve time.
fn pin_times(reply: &mut Value, observed_at_ms: u64) -> u64 {
    let real = reply["observed_at_ms"]
        .as_u64()
        .expect("observed_at_ms is epoch milliseconds");
    reply["observed_at_ms"] = json!(observed_at_ms);
    if let Some(spawn) = reply.get_mut("spawn_elapsed_ms") {
        assert!(spawn.is_u64(), "spawn_elapsed_ms is milliseconds: {spawn}");
        *spawn = json!(40);
    }
    real
}

#[tokio::test]
async fn tool_reply_vectors_match_handler_bytes() {
    let handler = handler();
    for (name, request) in [
        ("tools-list-request", LIST),
        ("tools-list-fresh-request", LIST_FRESH),
        ("tools-list-next-page-request", LIST_NEXT_PAGE),
        ("tools-list-bad-cursor-request", LIST_BAD_CURSOR),
        ("tools-call-request", CALL),
    ] {
        check_request_vector(name, request);
    }

    // The first request starts the server, so only its reply carries spawn_elapsed_ms.
    let mut first_page = served(&handler, LIST).await;
    assert!(first_page.get("spawn_elapsed_ms").is_some());
    pin_times(&mut first_page, 1_700_000_000_000);
    check_reply_vector("tools-list-live", &first_page);

    let mut next_page = served(&handler, LIST_NEXT_PAGE).await;
    let captured_at = pin_times(&mut next_page, 1_700_000_001_000);
    check_reply_vector("tools-list-next-page-live", &next_page);

    // The same page again comes from the cache, stamped with the live capture's time.
    let mut cached = served(&handler, LIST_NEXT_PAGE).await;
    assert_eq!(pin_times(&mut cached, 1_700_000_001_000), captured_at);
    check_reply_vector("tools-list-next-page-cache", &cached);

    let mut error = served(&handler, LIST_BAD_CURSOR).await;
    pin_times(&mut error, 1_700_000_002_000);
    check_reply_vector("tools-list-error", &error);

    let mut call = served(&handler, CALL).await;
    pin_times(&mut call, 1_700_000_003_000);
    check_reply_vector("tools-call-result", &call);

    assert_eq!(handler.metrics().snapshot()["spawns_total"], 1);

    let mut fresh = served(&handler, LIST_FRESH).await;
    assert!(fresh.get("spawn_elapsed_ms").is_some());
    pin_times(&mut fresh, 1_700_000_004_000);
    check_reply_vector("tools-list-fresh-live", &fresh);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 2);
}

#[tokio::test]
async fn payload_kind_names_the_json_rpc_member_on_every_success_path() {
    let handler = handler();
    let expect = |reply: &Value, served_from: &str, payload_kind: &str| {
        assert_eq!(reply["served_from"], served_from, "{reply}");
        assert_eq!(reply["payload_kind"], payload_kind, "{reply}");
    };

    let live = served(&handler, LIST).await;
    expect(&live, "live", "result");
    assert_eq!(live["payload"]["nextCursor"], "page-2");
    let cached = served(&handler, LIST).await;
    expect(&cached, "cache", "result");
    assert_eq!(cached["payload"], live["payload"]);

    // An error answer is never cached: asking again reaches the server again.
    for _ in 0..2 {
        let error = served(&handler, LIST_BAD_CURSOR).await;
        expect(&error, "live", "error");
        assert_eq!(error["payload"]["code"], -32602);
    }

    let result = served(&handler, CALL).await;
    expect(&result, "live", "result");
    assert_eq!(result["payload"]["isError"], false);
    let error = served(&handler, CALL_UNKNOWN_TOOL).await;
    expect(&error, "live", "error");
    assert_eq!(error["payload"]["message"], "Unknown tool: get_tides");

    assert_eq!(handler.metrics().snapshot()["cache_served_total"], 1);
}
