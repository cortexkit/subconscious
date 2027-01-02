use super::*;
use crate::{router::OutboundFrame, FrameSink};
use std::path::Path;
use subc_control::{
    ChildMemoryKind, ChildResourceReading, ChildResourceUsage, CpuLastHour, ModuleProtocol,
    StoppedReason, SupervisorHealthStatus, UpdateProgress, UpdateRun, UpdatesStatus,
};

pub(super) fn report(rows: Vec<Value>) -> subc_control::UpgradeCheckReport {
    serde_json::from_value(json!({
        "schema":"ck.upgrade.check/v1", "checked_at_ms":1798816490000_u64,
        "index":{"state":"ok","signed_at_ms":1798815000000_u64,"reason":null},
        "updates":rows, "plan_digest":"12".repeat(32), "held":[], "unmanaged":[],
        "app":{"installed":"0.6.1","staged":null,"restart_needed":false},
    }))
    .unwrap()
}

pub(super) fn row() -> Value {
    json!({"id":"example", "name":"Example", "from":null, "to":"2.0.0",
        "finish":"module_restart", "notes_url":"https://example.invalid/release",
        "changelog":{"entries":[],"earlier_missing":true}, "changelog_in":"core"})
}

fn fixture_part(
    id: &str,
    state: &str,
    health: SupervisorHealthStatus,
    summary: Option<String>,
) -> subc_control::computer::ComputerPart {
    let running = state == "running";
    let mut entry = SupervisorEntry::new(id, state, running, running, health);
    entry.version = Some("1.0.0".into());
    if !running {
        entry.stopped = Some(StoppedReason::new(
            "switched_off",
            "This part is switched off.",
        ));
    }
    let observations = crate::supervise::ModuleHealthStatus {
        summary,
        last_probe_ms: (running && id != "bus").then_some(1798816499000),
        ..Default::default()
    };
    project::part(entry, id.to_owned(), observations, vec![], id == "bus")
}

fn snapshot(
    status: &UpdatesStatus,
    asks: bool,
    parts: Vec<subc_control::computer::ComputerPart>,
) -> Value {
    encode_snapshot(snapshot_facts(status, asks, parts), Vec::new()).unwrap()
}

fn snapshot_facts(
    status: &UpdatesStatus,
    asks: bool,
    parts: Vec<subc_control::computer::ComputerPart>,
) -> ComputerSnapshot {
    ComputerSnapshot {
        schema: SCHEMA.into(),
        read_at_ms: 1798816500000,
        cortexkit: CortexKit {
            version: Some("0.25.80".into()),
            system: "linux-arm64".into(),
            started_at_ms: Some(1798812000000),
            resources: None,
            cpu_last_hour: None,
        },
        parts,
        update_from_here: project::update_from_here(status, asks),
        updates: project::updates(status),
    }
}

#[test]
fn computer_read_uses_only_portable_facts() {
    let private = "A sentence with /home/fictitious-owner/secret.";
    let entry = SupervisorEntry::new(
        "example",
        "draining",
        true,
        false,
        SupervisorHealthStatus::Degraded,
    )
    .with_protocol(ModuleProtocol::Subc)
    .with_waiting_for_previous_pid(Some(998877))
    .with_waiting_for_previous_detail(Some("Private waiting detail".into()))
    .with_last_exit_code(Some(654321))
    .with_stopped(Some(StoppedReason::new("updating", private)));
    let observations = crate::supervise::ModuleHealthStatus {
        detail: Some("Private health detail and launch command".into()),
        summary: Some(private.into()),
        metrics: Some(json!({"log":"Private log", "pid":998877})),
        last_probe_ms: Some(16),
        ..Default::default()
    };
    let part = project::part(
        entry,
        "Example".into(),
        observations,
        vec![
            json!({"code":"path", "value": private}),
            json!({"code":"path", "value":"file:///home/fictitious-owner"}),
            json!({"code":"path", "value":"~/fictitious-owner"}),
            json!({"code":"path", "value":"C:\\Users\\fictitious-owner"}),
            json!({"code":"path", "value":"\\\\example.invalid\\fictitious-owner"}),
            json!({"code":"safe", "count": 2}),
        ],
        false,
    );
    let mut report = report(vec![row()]);
    report.index.reason = Some(subc_control::UpgradeCheckReason {
        code: "offline".into(),
        message: private.into(),
        extra: Default::default(),
    });
    report.extra.insert(
        "still_to_do".into(),
        json!([{"code":"retry", "sentence":private, "folder":private}]),
    );
    report.extra.insert("local_snapshot".into(), json!(private));
    let mut status = UpdatesStatus::new(Some(report), false);
    status.apply = Some(json!({"state":"failed", "pid":998877, "error":{
        "code":"failed", "sentence":private, "detail":"Private update detail", "exit_code":654321
    }}));
    status.app_placement = Some(
        json!({"state":"failed", "error":{"code":"place_failed", "message":private},
        "sentence":private, "path":private}),
    );
    let body = snapshot(&status, false, vec![part]);
    let bytes = body.to_string();
    for forbidden in [
        "fictitious-owner",
        "998877",
        "654321",
        "Private",
        "\"changelog\":",
        "earlier_missing",
        "notes_url",
    ] {
        assert!(!bytes.contains(forbidden), "leaked {forbidden}: {bytes}");
    }
    let part = &body["parts"][0];
    assert_eq!(part["waits_for_previous"], true);
    assert_eq!(part["health_line"], "Working, with a problem");
    assert_eq!(part["causes"], json!([{"code":"safe", "count":2}]));
    assert_eq!(part["checked_at_ms"], 16);
    assert_eq!(
        body["updates"]["report"]["index"]["reason"],
        json!({"code":"offline"})
    );
    assert_eq!(
        body["updates"]["report"]["updates"],
        json!([{
            "id":"example", "name":"Example", "from":null, "to":"2.0.0", "finish":"module_restart",
            "changelog_in":"core"
        }])
    );
}

#[test]
fn computer_read_vectors() {
    let healthy = || fixture_part("example", "running", SupervisorHealthStatus::Ok, None);
    let mut degraded = fixture_part(
        "example",
        "running",
        SupervisorHealthStatus::Degraded,
        Some("The search index is still being built.".into()),
    );
    degraded
        .causes
        .push(json!({"code":"index_building","group":"wait","module":"example"}));
    let mut never_reports = fixture_part("bus", "running", SupervisorHealthStatus::Unknown, None);
    never_reports.comes_with = Some("core".into());
    never_reports.version = Some("0.25.80".into());
    let stopped = fixture_part("sample", "stopped", SupervisorHealthStatus::Unknown, None);
    assert_eq!(never_reports.health, "not_reported");
    assert!(never_reports.checked_at_ms.is_none());
    assert_eq!(stopped.health, "unknown");

    let current = UpdatesStatus::new(Some(report(vec![])), false);
    let mut example = row();
    example["from"] = "1.0.0".into();
    let mut core = row();
    core["id"] = "core".into();
    core["name"] = "CortexKit".into();
    core["from"] = "0.25.80".into();
    core["to"] = "0.25.81".into();
    core["finish"] = "service_restart".into();
    core.as_object_mut().unwrap().remove("changelog_in");
    let mut widget = row();
    widget["id"] = "widget".into();
    widget["name"] = "Widget".into();
    widget.as_object_mut().unwrap().remove("changelog_in");
    let ready = UpdatesStatus::new(Some(report(vec![example, core, widget])), false);
    let mut running = ready.clone();
    let mut run = UpdateRun::running("20270101T170000Z-0000");
    run.set_progress(UpdateProgress {
        phase: "download".into(),
        part: Some("example".into()),
        done: 3,
        of: 12,
        done_bytes: Some(41_943_040),
        total_bytes: Some(67_108_864),
    });
    running.apply = Some(serde_json::to_value(run).unwrap());
    let mut interrupted = running.clone();
    interrupted.apply.as_mut().unwrap()["state"] = "interrupted".into();
    interrupted
        .apply
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("progress");
    let reading = |memory, user, system| {
        Some(ChildResourceUsage::Measured(ChildResourceReading::new(
            memory,
            ChildMemoryKind::ResidentSet,
            user,
            system,
        )))
    };
    let mut waiting_restart = fixture_part("helper", "running", SupervisorHealthStatus::Ok, None);
    waiting_restart.installed_version = Some("1.1.0".into());
    let mut opening = snapshot_facts(
        &current,
        false,
        vec![healthy(), never_reports, waiting_restart],
    );
    opening.cortexkit.resources = reading(28_311_552, 11_400, 3_900);
    opening.cortexkit.cpu_last_hour = Some(CpuLastHour::new(8_200, 3_600_000));
    opening.parts[0].resources = reading(73_400_320, 79_000, 13_500);
    opening.parts[0].cpu_last_hour = Some(CpuLastHour::new(53_000, 3_600_000));
    let opening = encode_snapshot(opening, Vec::new()).unwrap();
    let changed = snapshot(&ready, false, vec![degraded, stopped]);
    let updating = snapshot(&running, false, vec![healthy()]);
    assert_eq!(opening["update_from_here"]["code"], "nothing_to_update");
    assert_eq!(changed["update_from_here"], json!({"possible":true}));
    assert_eq!(updating["update_from_here"]["code"], "update_running");
    assert_eq!(
        updating["updates"]["apply"]["progress"]["done_bytes"],
        41_943_040
    );
    let mut ended = current.clone();
    let mut run = UpdateRun::running("20270101T170000Z-0000");
    run.state = subc_control::UpdateRunState::Succeeded;
    run.can_stop = false;
    run.result = Some(subc_control::UpdateRunResult::Updated);
    run.plan_digest = Some("12".repeat(32));
    run.started_at_ms = Some(1798816200000);
    run.finished_at_ms = Some(1798816480000);
    run.worse = Some(vec!["example".into()]);
    ended.apply = Some(serde_json::to_value(run).unwrap());
    let failing = fixture_part("example", "running", SupervisorHealthStatus::Failing, None);
    let ended = snapshot(&ended, false, vec![failing]);
    assert_eq!(ended["updates"]["apply"]["worse"], json!(["example"]));
    let locked = snapshot(&ready, true, vec![healthy()]);
    let unfinished = snapshot(&interrupted, false, vec![healthy()]);
    let not_checked = snapshot(&UpdatesStatus::new(None, true), false, vec![healthy()]);
    assert_eq!(locked["update_from_here"]["code"], "asks_there");
    assert_eq!(unfinished["update_from_here"]["code"], "unfinished");
    assert_eq!(not_checked["update_from_here"]["code"], "not_checked_yet");

    let by = "ab".repeat(16);
    let issued_at_ms = "1798816200000";
    let accepted = encode_snapshot(snapshot_facts(&ready, false, vec![healthy()]), vec![
        json!({"plan_digest": ready.report.as_ref().unwrap().plan_digest, "good_until_ms": 1798823400000_u64,
            "by": by, "issued_at_ms": issued_at_ms}),
        json!({"plan_digest": ready.report.as_ref().unwrap().plan_digest, "good_until_ms": 1798823401000_u64,
            "by": "cd".repeat(16), "issued_at_ms": "1798816201000"}),
    ]).unwrap();
    let remote = |mut status: UpdatesStatus| {
        let apply = status.apply.as_mut().unwrap();
        apply["by"] = json!(by);
        apply["issued_at_ms"] = json!(issued_at_ms);
        status
    };
    let remotely_running = snapshot(&remote(running), false, vec![healthy()]);
    let mut finished = current.clone();
    finished.apply = Some(
        json!({"run_id":"20270101T170000Z-0000", "state":"succeeded",
        "result":"updated", "plan_digest":"12".repeat(32), "started_at_ms":1798816200000_u64,
        "finished_at_ms":1798816480000_u64, "worse":[], "error":null}),
    );
    let remotely_finished = snapshot(&remote(finished.clone()), false, vec![healthy()]);
    let mut later = remote(finished.clone());
    later.apply.as_mut().unwrap()["worse"] = json!(["example"]);
    let failing = fixture_part("example", "running", SupervisorHealthStatus::Failing, None);
    let mut later = snapshot_facts(&later, false, vec![failing]);
    later.read_at_ms = 1798816660000;
    let remotely_worse_later = encode_snapshot(later, Vec::new()).unwrap();
    let failed = finished.apply.as_mut().unwrap();
    failed["state"] = json!("failed");
    failed["result"] = json!("nothing_changed");
    failed["error"] =
        json!({"code":"plan_stale","sentence":"Read the new update plan and ask again."});
    failed.as_object_mut().unwrap().remove("worse");
    let remotely_failed = snapshot(&remote(finished), false, vec![healthy()]);

    let long = fixture_part(
        "example",
        "running",
        SupervisorHealthStatus::Degraded,
        Some("é".repeat(80_000)),
    );
    let cut = snapshot(&ready, false, vec![long, healthy()]);
    assert!(cut["parts"][0]["health_line"]
        .as_str()
        .unwrap()
        .ends_with('…'));
    assert_eq!(cut["parts"][1]["health_line"], "Running normally");
    let cut_wire_bytes = serde_json::to_vec(&event(&cut)).unwrap().len();
    assert!(
        (subc_control::computer::MAX_BYTES - 1..=subc_control::computer::MAX_BYTES)
            .contains(&cut_wire_bytes)
    );
    let read_frame = read_body(opening.clone());
    let frames = json!([event(&opening), event(&changed), event(&updating)]);
    let scenarios = json!({"healthy":opening, "degraded_stopped_and_update_waiting":changed, "update_running":updating, "update_ended_with_a_worse_part":ended,
        "two_approvals_before_start":accepted, "after_two_approvals_one_run_starts":remotely_running, "remote_run_finished":remotely_finished, "remote_run_failed":remotely_failed, "remote_run_worse_later":remotely_worse_later,
        "asks_there":locked, "unfinished":unfinished, "not_checked_yet":not_checked,
        "wire_read_reply":read_frame, "wire_watch_events":frames});

    compare("snapshots.json", &scenarios);
    compare("size-limit.json", &cut);
}

pub(super) fn compare(name: &str, value: &Value) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/computer-read-v1");
    let path = dir.join(name);
    let mut bytes = subc_config::canonical_json(value).unwrap();
    bytes.push(b'\n');
    if std::env::var_os("WRITE_COMPUTER_READ_VECTORS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[tokio::test]
async fn computer_read_and_watch_dispatch_to_channel_zero() {
    let handler = ControlHandler::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<OutboundFrame>(4);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(1),
        egress: FrameSink::new(tx),
    };
    let request = |op| {
        Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            9,
            serde_json::to_vec(&json!({"op":op})).unwrap(),
        )
        .unwrap()
    };
    let reply = handler
        .handle_control_frame(&ctx, request(ops::COMPUTER_READ))
        .await
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Response);
    let mut snapshot: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(snapshot["op"], "computer.read");
    assert_eq!(snapshot["schema"], SCHEMA);
    assert!(handler.client_ops().contains(&ops::COMPUTER_READ.into()));
    assert!(handler.client_ops().contains(&ops::COMPUTER_WATCH.into()));
    assert!(handler
        .handle_control_frame(&ctx, request(ops::COMPUTER_WATCH))
        .await
        .unwrap()
        .is_empty());
    let mut first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.header.ty, FrameType::StreamData);
    assert_eq!(first.header.corr, 9);
    let watch: Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(watch["kind"], "status");
    snapshot.as_object_mut().unwrap().remove("op");
    snapshot["read_at_ms"] = watch["status"]["read_at_ms"].clone();
    assert_eq!(snapshot, watch["status"]);
    first.flushed.take().unwrap().send(()).unwrap();
    assert!(handler.cancel_updates_subscription(ctx.connection_id, 9));
}

#[tokio::test]
async fn computer_read_and_watch_require_the_launched_connected_devices_registration() {
    let connected = crate::restore::seen::CONNECTED_DEVICES;
    for (id, module, launched, allowed) in [
        (1, connected, true, true),
        (2, connected, false, false),
        (3, "example", true, false),
        (4, "unregistered-module", false, false),
    ] {
        let handler = ControlHandler::default();
        let (tx, _rx) = tokio::sync::mpsc::channel::<OutboundFrame>(4);
        let context = RouteCtx {
            connection_id: ConnectionId::new(id),
            egress: FrameSink::new(tx),
        };
        handler
            .forwarding
            .register_module_connection(
                context.connection_id,
                module.into(),
                subc_protocol::PROTOCOL_VERSION,
                subc_protocol::manifest::Concurrency::default(),
                context.egress.clone(),
            )
            .unwrap();
        if launched {
            let nonce = format!("launch-{id}");
            handler.supervisor.set_spawn_nonce(module, nonce.clone());
            handler.supervisor.set_reserved_nonce(module, nonce.clone());
            handler
                .hello_launch_nonces
                .lock()
                .unwrap()
                .record(context.connection_id, Some(&nonce));
        }
        for op in [ops::COMPUTER_READ, ops::COMPUTER_WATCH, ops::COMPUTER_NOTES] {
            let body = if op == ops::COMPUTER_NOTES {
                json!({"op":op, "part":"example"})
            } else {
                json!({"op":op})
            };
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                9,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            let reply = handler.handle_control_frame(&context, frame).await.unwrap();
            if !allowed {
                assert_eq!(reply[0].header.ty, FrameType::Error);
                let error: subc_protocol::ErrorBody =
                    serde_json::from_slice(&reply[0].body).unwrap();
                assert_eq!(error.code, "computer_sender_not_allowed");
            } else if op == ops::COMPUTER_NOTES {
                let error: subc_protocol::ErrorBody =
                    serde_json::from_slice(&reply[0].body).unwrap();
                assert_eq!(error.code, "no_update");
            } else if op == ops::COMPUTER_READ {
                assert_eq!(reply[0].header.ty, FrameType::Response);
            } else {
                assert!(reply.is_empty());
                assert!(handler.cancel_updates_subscription(context.connection_id, 9));
            }
        }
    }
}
