//! A tool route carrying `expect_digest` runs only against the reviewed server entry.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use cortexkit_test_support::ScratchDir;
use mcp_stdio_adapter::{
    adapter::{AdapterHandler, CredentialResolutionError, CredentialResolver, LifecycleSettings},
    registry::parse_document,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_client_rs::{
    async_trait,
    config::{ConfigStatus, ConfigView},
    HandlerOutcome, ModuleHandler,
};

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

/// The `entry` that `mcp.server_entry` reports for a fixture server.
fn entry(events: &Path, level: &str) -> Value {
    json!({
        "command": fixture_path(),
        "args": [],
        "env": {
            "FIXTURE_EVENTS_PATH": {"value": events.to_string_lossy()},
            "LEVEL": {"value": level},
        },
    })
}

/// Computed from the documented definition, independently of the adapter's code.
fn digest(entry: &Value) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_jcs::to_vec(entry).expect("entry canonicalizes"))
    )
}

fn settings(entry: &Value) -> Value {
    json!({"servers": {"demo": entry}})
}

fn handler(entry: &Value) -> AdapterHandler {
    let (registry, _) = parse_document(
        Path::new("fixture-registry.jsonc"),
        &settings(entry).to_string(),
    )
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

async fn route(handler: &AdapterHandler, expect_digest: Option<Value>) -> HandlerOutcome {
    let mut request = json!({
        "server": "demo",
        "op": "tools/call",
        "payload": {"method": "tools/call", "params": {"name": "echo"}},
    });
    if let Some(expect_digest) = expect_digest {
        request["expect_digest"] = expect_digest;
    }
    handler
        .route_outcome(&serde_json::to_vec(&request).unwrap())
        .await
}

async fn served(handler: &AdapterHandler, expect_digest: Option<&str>) -> Value {
    let outcome = route(handler, expect_digest.map(|digest| json!(digest))).await;
    let HandlerOutcome::Response(body) = outcome else {
        panic!("call must succeed: {outcome:?}");
    };
    serde_json::from_slice(&body).unwrap()
}

async fn refused(handler: &AdapterHandler, expect_digest: Value) -> (String, String, Value) {
    let outcome = route(handler, Some(expect_digest)).await;
    let HandlerOutcome::ErrorWithDetail {
        code,
        message,
        detail,
    } = outcome
    else {
        panic!("call must be refused: {outcome:?}");
    };
    (code, message, detail)
}

/// Every frame each fixture child generation read from its stdin. A child may still be
/// appending its last line, so only lines that end in a newline count.
fn frames(events: &Path) -> Vec<Value> {
    std::fs::read_to_string(events)
        .map(|text| {
            text.split_inclusive('\n')
                .filter(|line| line.ends_with('\n'))
                .map(|line| serde_json::from_str(line.trim_end()).unwrap())
                .collect()
        })
        .unwrap_or_default()
}

fn tool_calls(events: &Path) -> usize {
    frames(events)
        .iter()
        .filter(|frame| frame["method"] == "tools/call")
        .count()
}

fn assert_server_changed((code, message, detail): (String, String, Value)) {
    assert_eq!(code, "server_changed");
    assert_eq!(detail, json!({"server": "demo"}));
    assert!(
        !message.contains(fixture_path()),
        "the refusal must not reveal entry contents"
    );
}

fn spawns(handler: &AdapterHandler) -> u64 {
    handler.metrics().snapshot()["spawns_total"]
        .as_u64()
        .unwrap()
}

#[tokio::test]
async fn stale_digest_on_a_cold_server_starts_nothing() {
    let home = ScratchDir::new("expect-digest-cold");
    let events = home.join("frames.jsonl");
    let installed = entry(&events, "current");
    let handler = handler(&installed);
    let reviewed = digest(&entry(&events, "reviewed"));

    assert_server_changed(refused(&handler, json!(reviewed)).await);
    assert_eq!(spawns(&handler), 0);
    assert!(
        !events.exists(),
        "no child may start, so no frame may be read"
    );
}

#[tokio::test]
async fn stale_digest_never_reaches_a_warm_child_and_absent_digest_is_unchanged() {
    let home = ScratchDir::new("expect-digest-warm");
    let events = home.join("frames.jsonl");
    let installed = entry(&events, "current");
    let handler = handler(&installed);

    // Without the field, requests behave as before.
    let first = served(&handler, None).await;
    assert_eq!(first["served_from"], "live");
    let frames_before = frames(&events);
    assert_eq!(tool_calls(&events), 1);

    let stale = digest(&entry(&events, "reviewed"));
    assert_server_changed(refused(&handler, json!(stale)).await);
    assert_eq!(
        frames(&events),
        frames_before,
        "the live child must read no byte of a refused request"
    );

    let matching = served(&handler, Some(&digest(&installed))).await;
    assert_eq!(matching["payload"]["pid"], first["payload"]["pid"]);
    assert_eq!(
        served(&handler, None).await["payload"]["pid"],
        first["payload"]["pid"]
    );
    assert_eq!(spawns(&handler), 1);
}

#[tokio::test]
async fn settings_change_while_warm_refuses_the_reviewed_digest() {
    let home = ScratchDir::new("expect-digest-settings-change");
    let events = home.join("frames.jsonl");
    let reviewed = entry(&events, "old");
    let handler = handler(&reviewed);
    let old = served(&handler, Some(&digest(&reviewed))).await;
    assert_eq!(old["payload"]["environment"]["LEVEL"], "old");

    let updated = entry(&events, "new");
    handler
        .config_apply(ConfigView::new(
            1,
            settings(&updated),
            BTreeMap::new(),
            vec![],
            ConfigStatus::Active,
        ))
        .await
        .unwrap();
    // The changed server restarted with its new entry while it had a live child.
    assert_eq!(spawns(&handler), 2);
    let calls_before = tool_calls(&events);

    assert_server_changed(refused(&handler, json!(digest(&reviewed))).await);
    assert_eq!(
        tool_calls(&events),
        calls_before,
        "the restarted child must not receive a request reviewed against the old entry"
    );
    assert_eq!(spawns(&handler), 2);

    let new = served(&handler, Some(&digest(&updated))).await;
    assert_eq!(new["payload"]["environment"]["LEVEL"], "new");
    assert_ne!(new["payload"]["pid"], old["payload"]["pid"]);
}

#[tokio::test]
async fn malformed_digest_is_refused_before_any_start() {
    let home = ScratchDir::new("expect-digest-malformed");
    let events = home.join("frames.jsonl");
    let installed = entry(&events, "current");
    let handler = handler(&installed);
    let valid = digest(&installed);

    for malformed in [
        json!(valid.to_ascii_uppercase()),
        json!(&valid[1..]),
        json!(format!("{valid}0")),
        json!(format!("g{}", &valid[1..])),
        json!(""),
        json!(null),
        json!(42),
        json!([valid]),
    ] {
        let (code, _, detail) = refused(&handler, malformed.clone()).await;
        assert_eq!(code, "invalid_params", "{malformed}");
        assert_eq!(detail, json!({"field": "expect_digest"}), "{malformed}");
    }
    assert_eq!(spawns(&handler), 0);
    assert!(!events.exists());
}
