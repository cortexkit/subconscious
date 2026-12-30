use super::*;
use crate::federation::hub::{handler::query, record::MemoryChange, HUB_MEMORY_OP};

async fn request(area: &HubArea, params: Value, principal: Option<Principal>) -> Value {
    let (leaf, _dir) = crate::federation::leaf::tests::test_area();
    let caller = caller(principal, "test-module");
    let request = json!({"method": HUB_MEMORY_OP, "params": params});
    let outcome = query(area, &leaf, Some(&caller), &request).await;
    let response = match outcome {
        Some(HandlerOutcome::Response(body)) => serde_json::from_slice(&body).unwrap(),
        Some(HandlerOutcome::Error { code, message }) => {
            json!({"error": {"code": code, "message": message}})
        }
        Some(HandlerOutcome::ErrorWithDetail {
            code,
            message,
            detail,
        }) => {
            json!({"error": {"code": code, "message": message, "detail": detail}})
        }
        _ => panic!("expected a single reply"),
    };
    json!({"request": request, "response": response})
}

pub(super) async fn memory_request(area: &HubArea, params: Value) -> Value {
    request(area, params, reserved("magic-context")).await["response"].clone()
}

impl FakeServer {
    fn memory_fault(&self, fault: Option<&'static str>) {
        self.memory.lock().unwrap().fault = fault;
    }

    pub(super) fn memory_actions(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.memory.lock().unwrap().actions)
    }

    fn has_stream(&self, stream: HubStream) -> bool {
        self.streams.lock().unwrap().contains(&stream)
    }
}

#[tokio::test]
async fn box_appears_only_after_marker_seal_and_file_and_tick_resumes_after_restart() {
    let fixture = running_hub().await;
    let server = &fixture.server;
    assert_eq!(server.memory_actions(), ["old"]);
    assert!(!server.has_stream(HubStream::MemoryBox));

    server.memory_fault(Some("seal"));
    let reply = memory_request(&fixture.area, json!({"step": "change_over"})).await;
    assert_eq!(reply["result"]["state"], "changing");
    assert_eq!(fixture.record().memory_change, Some(MemoryChange::Changing));
    assert_eq!(server.memory_actions(), ["seal"]);
    assert!(!server.has_stream(HubStream::MemoryBox));

    server.memory_fault(None);
    let restarted = fixture.restart(None).await;
    assert_eq!(server.memory_actions(), ["seal", "file", "box"]);
    assert!(server.memory.lock().unwrap().sealed);
    assert_eq!(
        memory_request(&restarted, json!({})).await,
        json!({
            "result": {"state": "changed", "changed_at_ms": BOX_CREATED_MS}
        })
    );
    assert!(server.has_stream(HubStream::MemoryFile));
    assert!(server.has_stream(HubStream::MemoryBox));
}

#[tokio::test(start_paused = true)]
async fn tick_finishes_a_cancelled_hub_memory_request() {
    let fixture = running_hub().await;
    fixture.server.memory_fault(Some("wait"));
    assert!(tokio::time::timeout(
        Duration::from_millis(1),
        memory_request(&fixture.area, json!({"step": "change_over"})),
    )
    .await
    .is_err());
    assert_eq!(fixture.record().memory_change, Some(MemoryChange::Changing));
    fixture.server.memory_fault(None);
    fixture.area.step(Instant::now()).await;
    let reply = memory_request(&fixture.area, json!({})).await;
    assert_eq!(reply["result"]["state"], "changed");
}

#[tokio::test]
async fn delete_old_does_not_recreate_old_even_if_its_reply_is_lost() {
    let fixture = running_hub().await;
    let server = &fixture.server;
    let deletion = json!({"step": "delete_old"});
    let early = memory_request(&fixture.area, deletion.clone()).await;
    assert_eq!(early["error"]["code"], "not_changed");
    assert!(server.has_stream(HubStream::Memory));
    assert!(fixture.record().memory_change.is_none());

    memory_request(&fixture.area, json!({"step": "change_over"})).await;
    server.memory_fault(Some("delete"));
    let reply = memory_request(&fixture.area, deletion.clone()).await;
    assert_eq!(reply["result"]["state"], "changed");
    assert_eq!(
        reply["result"]["error"],
        "delete HUB_MEMORY: request timed out"
    );
    assert_eq!(
        fixture.record().memory_change,
        Some(MemoryChange::Deleting {
            changed_at_ms: BOX_CREATED_MS
        })
    );
    assert!(!server.has_stream(HubStream::Memory));

    server.memory_fault(None);
    server.memory_actions();
    let restarted = fixture.restart(None).await;
    let expected = json!({"result": {"state": "old_deleted", "changed_at_ms": BOX_CREATED_MS}});
    assert_eq!(memory_request(&restarted, json!({})).await, expected);
    assert_eq!(memory_request(&restarted, deletion).await, expected);
    assert_eq!(server.memory_actions(), ["seal", "file", "box"]);
    assert!(!server.has_stream(HubStream::Memory));
}

#[tokio::test]
async fn memory_capacity_errors_leave_the_other_hub_streams_ready() {
    let fixture = running_hub().await;
    fixture.server.memory_fault(Some("file"));
    memory_request(&fixture.area, json!({"step": "change_over"})).await;
    fixture
        .server
        .streams
        .lock()
        .unwrap()
        .retain(|stream| stream == &HubStream::Memory);
    let area = fixture.restart(None).await;
    assert_eq!(area.health_metrics()["fed.hub_setup"], "ready");
    let reason = "create HUB_MEMORY_FILE: insufficient storage resources";
    assert_eq!(area.health_metrics()["fed.hub_setup_error"], reason);
    assert_eq!(
        memory_request(&area, json!({})).await["result"]["error"],
        reason
    );
    for stream in [HubStream::IdLog, HubStream::EngramDeletions] {
        assert!(fixture.server.has_stream(stream));
    }
    assert!(!fixture.server.has_stream(HubStream::MemoryBox));
}

#[tokio::test]
async fn restart_recovers_the_marker_and_seals_a_stream_recreated_by_an_older_bus() {
    let fixture = running_hub().await;
    let server = &fixture.server;
    memory_request(&fixture.area, json!({"step": "change_over"})).await;
    memory_request(&fixture.area, json!({"step": "delete_old"})).await;
    let mut rewritten = fixture.record();
    rewritten.memory_change = None;
    record::write(&fixture.files.store_root, &rewritten).unwrap();
    server
        .streams
        .lock()
        .unwrap()
        .retain(|stream| stream != &HubStream::MemoryFile);
    server.streams.lock().unwrap().push(HubStream::Memory);
    server.memory.lock().unwrap().sealed = false;
    server.memory_actions();

    let restarted = fixture.restart(None).await;
    assert_eq!(server.memory_actions(), ["seal", "file", "box"]);
    assert!(server.memory.lock().unwrap().sealed);
    assert!(server.has_stream(HubStream::MemoryFile));
    assert_eq!(
        fixture.record().memory_change,
        Some(MemoryChange::Changed {
            changed_at_ms: BOX_CREATED_MS
        })
    );
    assert_eq!(
        memory_request(&restarted, json!({"step": "delete_old"})).await["result"]["state"],
        "old_deleted"
    );
}

#[tokio::test]
async fn a_box_info_failure_never_counts_as_an_absent_box() {
    let fixture = Fixture::new();
    fixture.server.memory_fault(Some("info"));
    fixture.become_hub().await;
    assert!(fixture.server.memory_actions().is_empty());
    assert!(fixture.server.has_stream(HubStream::IdLog));
    assert!(fixture.record().memory_change.is_none());
    assert_eq!(
        memory_request(&fixture.area, json!({"step": "change_over"})).await["error"]["code"],
        "not_ready"
    );
    assert!(fixture.record().memory_change.is_none());
}

#[tokio::test]
async fn hub_memory_does_not_make_an_old_stream_when_only_the_marker_survives() {
    let fixture = running_hub().await;
    memory_request(&fixture.area, json!({"step": "change_over"})).await;
    memory_request(&fixture.area, json!({"step": "delete_old"})).await;
    let server = &fixture.server;
    server
        .streams
        .lock()
        .unwrap()
        .retain(|stream| !matches!(stream, HubStream::MemoryBox | HubStream::MemoryFile));
    server.memory_actions();
    assert_eq!(
        memory_request(&fixture.area, json!({})).await["result"]["state"],
        "changing"
    );
    fixture.area.step(Instant::now()).await;
    assert_eq!(server.memory_actions(), ["seal", "file", "box"]);
    assert!(!server.has_stream(HubStream::Memory));
    assert!(server.has_stream(HubStream::MemoryBox));
}

#[tokio::test]
async fn hub_memory_marker_follows_the_store_across_a_tls_key_rotation() {
    let fixture = Fixture::with(
        HubTiming {
            key_poll: Duration::ZERO,
            ..HubTiming::default()
        },
        None,
    );
    fixture.become_hub().await;
    memory_request(&fixture.area, json!({"step": "change_over"})).await;
    let before = fixture.record();
    fixture
        .vault
        .mint(&key(RootCredential::BusHubTls), KeyPair::new_user());
    fixture.area.step(Instant::now()).await;
    let after = fixture.record();
    assert_ne!(before.spki_sha256, after.spki_sha256);
    assert_eq!(before.hub_account, after.hub_account);
    assert_eq!(before.memory_change, after.memory_change);
    assert_eq!(
        memory_request(&fixture.area, json!({})).await["result"]["state"],
        "changed"
    );
}

#[tokio::test]
async fn hub_memory_wire_samples() {
    let fixture = Fixture::new();
    let server = &fixture.server;
    let area = &fixture.area;
    let own = || reserved("magic-context");
    let read = json!({});
    let change = json!({"step": "change_over"});
    let delete = json!({"step": "delete_old"});
    let mut samples = Vec::new();
    let mut record = |name, sample: Value, pointer, expected: &str| {
        assert_eq!(
            sample.pointer(pointer).and_then(Value::as_str),
            Some(expected),
            "{name}"
        );
        samples.push(
            json!({"case": name, "request": sample["request"], "response": sample["response"]}),
        );
    };
    let state = "/response/result/state";
    let error = "/response/error/code";
    record(
        "not-ready-before-view",
        request(area, read.clone(), own()).await,
        error,
        "not_ready",
    );
    area.apply_hub(peer_hub());
    record(
        "not-hub-read",
        request(area, read.clone(), own()).await,
        state,
        "not_hub",
    );
    record(
        "not-hub-change",
        request(area, change.clone(), own()).await,
        state,
        "not_hub",
    );
    record(
        "not-hub-delete",
        request(area, delete.clone(), own()).await,
        state,
        "not_hub",
    );
    assert!(!record::record_path(&fixture.files.store_root).exists());

    fixture.become_hub().await;
    server.down.store(true, Ordering::SeqCst);
    record(
        "server-not-ready",
        request(area, change.clone(), own()).await,
        error,
        "not_ready",
    );
    server.down.store(false, Ordering::SeqCst);
    record(
        "old",
        request(area, read.clone(), own()).await,
        state,
        "old",
    );
    for (name, principal) in [
        ("wrong-module", reserved("callosum")),
        ("direct-caller", Some(Principal::Direct)),
        ("no-principal", None),
    ] {
        record(
            name,
            request(area, change.clone(), principal).await,
            error,
            "not admitted",
        );
        assert!(fixture.record().memory_change.is_none());
    }
    record(
        "unknown-member",
        request(area, json!({"step": "change_over", "extra": true}), own()).await,
        error,
        "bad request",
    );
    record(
        "unknown-step",
        request(area, json!({"step": "replace"}), own()).await,
        error,
        "bad request",
    );
    record(
        "malformed-params",
        request(area, json!(null), own()).await,
        error,
        "bad request",
    );
    record(
        "delete-before-change",
        request(area, delete.clone(), own()).await,
        error,
        "not_changed",
    );

    server.memory_fault(Some("seal"));
    record(
        "changing",
        request(area, change.clone(), own()).await,
        state,
        "changing",
    );
    record(
        "delete-while-changing",
        request(area, delete.clone(), own()).await,
        error,
        "not_changed",
    );
    server.memory_fault(None);
    record(
        "change-over",
        request(area, change.clone(), own()).await,
        state,
        "changed",
    );
    record(
        "changed",
        request(area, read.clone(), own()).await,
        state,
        "changed",
    );
    record(
        "repeat-change-over",
        request(area, change, own()).await,
        state,
        "changed",
    );
    record(
        "delete-old",
        request(area, delete.clone(), own()).await,
        state,
        "old_deleted",
    );
    record(
        "old-deleted",
        request(area, read, own()).await,
        state,
        "old_deleted",
    );
    record(
        "repeat-delete-old",
        request(area, delete, own()).await,
        state,
        "old_deleted",
    );

    let mut lines = samples
        .into_iter()
        .map(|sample| sample.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    lines.push('\n');
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/hub-memory-box-v1/cases.jsonl");
    if std::env::var_os("CK_RECORD_HUB_MEMORY_BOX").is_some() {
        std::fs::write(path, lines).unwrap();
    } else {
        // As values: the order of the members depends on what else is built along.
        let values = |lines: &str| -> Vec<Value> {
            lines
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let recorded = std::fs::read_to_string(path).unwrap();
        assert_eq!(values(&lines), values(&recorded));
    }
}
