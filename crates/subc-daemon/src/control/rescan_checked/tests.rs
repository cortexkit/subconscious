use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use subc_control::{
    ActivityActor, ActivityQueryRequest, ActivityRecordRequest, ClientControlRequest,
    ClientControlResponse, RescanExpect, RescanModuleActionKind, SupervisorLiveChange,
    SupervisorRescanResult, CONFIG_CHANGED_SINCE_PREVIEW, RESCAN_CANDIDATE_MAX_BYTES,
    RESCAN_CANDIDATE_PREVIEW_CAPABILITY,
};
use subc_protocol::{
    manifest::{CapabilityDeclarations, CapabilityNeed, CapabilityRequirement, ModuleManifest},
    FrameType, ModuleHelloBody, Principal, PROTOCOL_VERSION,
};
use tokio::sync::mpsc;

use super::super::{
    control_flags, parse_client_control_request, ControlHandler, ControlRequestBodyError,
};
use super::ModuleEntries;
use crate::{
    registry::{ConnectionId, Registry},
    router::{FrameSink, OutboundFrame, RouteCtx},
    supervise::{RestartPolicy, Supervisor, SupervisorHandle},
    Frame,
};

/// One in-process daemon control handler that rescans `config`.
struct Rig {
    config: PathBuf,
    handler: ControlHandler,
    ctx: RouteCtx,
    _egress: mpsc::Receiver<OutboundFrame>,
    /// Holds the activity ledger. It is a scratch directory of its own, never
    /// `config`'s parent: some tests pass a relative config path, and a ledger
    /// beside it would be created inside the crate's folder.
    _ledger: ScratchDir,
}

impl Rig {
    /// A daemon whose activity ledger and spawn events would carry
    /// `incarnation`, reading `config`.
    fn new(config: &Path, incarnation: &str) -> Self {
        let registry = Arc::new(Registry::default());
        let handle = SupervisorHandle::new();
        let handler = ControlHandler::new(registry.clone());
        // On macOS every child, even one with no control protocol, is started
        // through the privacy trampoline (the helper that execs it as its own
        // responsible process, so it never borrows the daemon's privacy grants).
        // `new_for_test` configures that test helper; a bare
        // `Supervisor::new` refuses to spawn without it.
        let supervisor =
            Supervisor::new_for_test(registry.clone(), RestartPolicy::new(0, Duration::ZERO))
                .with_handle(handle.clone())
                .with_forwarding(handler.forwarding())
                .with_daemon_incarnation(incarnation.to_string());
        let ledger = ScratchDir::new("rescan-checked-ledger");
        let handler = handler
            .with_supervisor(handle)
            .with_activity_ledger(ledger.path(), incarnation.to_string())
            .with_supervisor_rescan(supervisor, config, None);
        let (tx, rx) = mpsc::channel(8);
        Self {
            config: config.to_path_buf(),
            handler,
            ctx: RouteCtx {
                connection_id: ConnectionId::new(41),
                egress: FrameSink::new(tx),
            },
            _egress: rx,
            _ledger: ledger,
        }
    }

    async fn send(&self, request: ClientControlRequest) -> Frame {
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
        if matches!(request, ClientControlRequest::SupervisorList {}) {
            let replies = self.handler.handle_supervisor_list(frame).await.unwrap();
            assert_eq!(replies.len(), 1);
            return replies.into_iter().next().unwrap();
        }
        let mut replies = tokio::time::timeout(
            Duration::from_secs(20),
            self.handler
                .handle_client_control_request(&self.ctx, frame, request, &mut None),
        )
        .await
        .expect("the control request answers")
        .unwrap();
        assert_eq!(replies.len(), 1, "one reply frame: {replies:?}");
        replies.remove(0)
    }

    /// The daemon's answer: the rescan result, or the refusal's code.
    async fn rescan(
        &self,
        request: ClientControlRequest,
    ) -> Result<SupervisorRescanResult, String> {
        let reply = self.send(request).await;
        if reply.header.ty == FrameType::Error {
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            return Err(body["code"].as_str().unwrap().to_string());
        }
        match serde_json::from_slice(&reply.body).unwrap() {
            ClientControlResponse::SupervisorRescan { result } => Ok(result),
            other => panic!("unexpected reply {other:?}"),
        }
    }

    async fn apply_file(&self) -> SupervisorRescanResult {
        self.rescan(ClientControlRequest::SupervisorRescan { preview: false })
            .await
            .expect("the plain rescan applies")
    }

    async fn preview(&self, candidate: &str) -> Result<SupervisorRescanResult, String> {
        self.rescan(ClientControlRequest::SupervisorRescanChecked {
            preview: true,
            candidate: Some(candidate.to_string()),
            expect: None,
        })
        .await
    }

    async fn apply(&self, expect: RescanExpect) -> Result<SupervisorRescanResult, String> {
        self.rescan(ClientControlRequest::SupervisorRescanChecked {
            preview: false,
            candidate: None,
            expect: Some(expect),
        })
        .await
    }

    fn write(&self, doc: &str) {
        std::fs::write(&self.config, doc).unwrap();
    }

    fn supervised(&self) -> Vec<String> {
        let mut ids = self
            .handler
            .supervisor
            .list()
            .into_iter()
            .map(|module| module.module_id().to_string())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    fn enabled(&self, module_id: &str) -> bool {
        self.handler
            .supervisor
            .get(module_id)
            .expect("module is supervised")
            .status()
            .unwrap()
            .enabled
    }

    fn describe(&self) -> Value {
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
        let reply = self.handler.handle_server_describe(frame).unwrap();
        serde_json::from_slice(&reply[0].body).unwrap()
    }

    async fn config_change_count(&self) -> usize {
        let ledger = self.handler.activity.as_ref().unwrap();
        let barrier: ActivityRecordRequest = serde_json::from_value(
            json!({"op":"activity.record", "kind":"barrier.flushed", "summary":"Queue flushed"}),
        )
        .unwrap();
        ledger
            .record(
                "barrier".into(),
                barrier,
                ActivityActor {
                    principal: Principal::Direct,
                    scope_owner: None,
                    agent_id: None,
                    run_id: None,
                    flow_id: None,
                    project_root: None,
                    workdir: None,
                    project_id: None,
                },
                1,
            )
            .await
            .unwrap();
        let query: ActivityQueryRequest =
            serde_json::from_value(json!({"op":"activity.query", "limit":1000})).unwrap();
        ledger
            .query(query)
            .await
            .unwrap()
            .entries
            .iter()
            .filter(|entry| entry.kind == "subc.config_changed")
            .count()
    }
}

fn doc(modules: Value) -> String {
    json!({"version": 1, "modules": modules}).to_string()
}

/// A module entry that starts no process: a disabled module, or an enabled one
/// whose program does not exist, so its spawn fails and it stays supervised
/// and enabled.
fn entry(enabled: bool) -> Value {
    json!({"program": "subc-rescan-checked-test-missing-program", "protocol": "none", "enabled": enabled})
}

async fn assert_rescan_reports_live_change(field: &str, value: Value, launch_change: bool) {
    let dir = ScratchDir::new("rescan-live-change");
    let rig = Rig::new(&dir.join("subc.jsonc"), "live-change");
    let mut a = entry(false);
    let mut b = entry(false);
    b["drain_timeout_ms"] = json!(11_000);
    rig.write(&doc(json!({"a": a, "b": b})));
    assert_eq!(rig.apply_file().await.added, ["a", "b"]);

    if launch_change {
        a["program"] = json!("subc-rescan-checked-test-replacement-program");
    }
    b[field] = value;
    let candidate = doc(json!({"a": a, "b": b}));
    rig.write(&candidate);

    let checked = rig.preview(&candidate).await.unwrap();
    let action = checked
        .module_actions
        .iter()
        .find(|a| a.module_id == "b")
        .unwrap();
    assert_eq!(action.action, RescanModuleActionKind::Reload);
    assert_eq!(action.changed, [field]);

    let pending_reload = if launch_change { vec!["a"] } else { vec![] };
    let live = [SupervisorLiveChange {
        module_id: "b".to_string(),
        fields: vec![field.to_string()],
    }];
    for preview in [true, false] {
        let result = rig
            .rescan(ClientControlRequest::SupervisorRescan { preview })
            .await
            .unwrap();
        assert_eq!(result.preview, preview);
        assert_eq!(result.changed_pending_reload, pending_reload);
        assert_eq!(result.changed_live, live);
        assert_eq!(result.unchanged, u32::from(!launch_change));
    }
    assert_eq!(checked.changed_live, live);
    let unchanged = rig.apply_file().await;
    assert!(unchanged.changed_live.is_empty(), "{unchanged:?}");
    assert_eq!(unchanged.unchanged, 2);
}

#[tokio::test]
async fn rescan_reports_live_drain_only_in_preview_and_apply() {
    assert_rescan_reports_live_change("drain_timeout_ms", json!(12_000), false).await;
}

#[tokio::test]
async fn rescan_reports_live_health_only_in_preview_and_apply() {
    assert_rescan_reports_live_change("health", json!({"cadence_ms": 60_000}), false).await;
}

#[tokio::test]
async fn rescan_reports_live_drain_alongside_another_modules_launch_change() {
    assert_rescan_reports_live_change("drain_timeout_ms", json!(12_000), true).await;
}

#[tokio::test]
async fn rescan_register_timeout_edit_is_pending_not_unchanged() {
    let dir = ScratchDir::new("rescan-register-pending");
    let rig = Rig::new(&dir.path().join("subc.jsonc"), "pending");
    rig.write(&doc(json!({"worker": entry(false)})));
    rig.apply_file().await;
    let mut next = entry(false);
    next["register_timeout_s"] = json!(1800);
    rig.write(&doc(json!({"worker": next})));
    for preview in [true, false, false] {
        let result = rig
            .rescan(ClientControlRequest::SupervisorRescan { preview })
            .await
            .unwrap();
        assert_eq!(result.unchanged, 0);
        assert!(result.changed_pending_reload.is_empty());
        assert_eq!(
            serde_json::to_value(result.changed_pending).unwrap(),
            json!([
                {"module_id":"worker", "fields":[{"field":"register_timeout_s","applies":"next_supervision"}]}
            ])
        );
    }
    assert_eq!(
        rig.handler
            .supervisor
            .get("worker")
            .unwrap()
            .configured_register_timeout()
            .unwrap(),
        Duration::from_secs(120)
    );
}

#[tokio::test]
async fn rescan_status_shows_pending_register_timeout_until_new_supervision() {
    let dir = ScratchDir::new("rescan-status-pending");
    let rig = Rig::new(&dir.path().join("subc.jsonc"), "pending-status");
    rig.write(&doc(json!({"worker": entry(false)})));
    rig.apply_file().await;
    let status = rig.send(ClientControlRequest::SupervisorList {}).await;
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert!(status["modules"][0].get("pending").is_none());
    let mut next = entry(false);
    next["register_timeout_s"] = json!(1800);
    rig.write(&doc(json!({"worker": next.clone()})));
    rig.rescan(ClientControlRequest::SupervisorRescan { preview: true })
        .await
        .unwrap();
    let status = rig.send(ClientControlRequest::SupervisorList {}).await;
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert!(
        status["modules"][0].get("pending").is_none(),
        "preview cannot stage pending values"
    );
    rig.apply_file().await;
    let status = rig.send(ClientControlRequest::SupervisorList {}).await;
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert_eq!(
        status["modules"][0]["pending"],
        json!([
            {"field":"register_timeout_s","applies":"next_supervision","value":1800}
        ])
    );
    rig.write(&doc(json!({})));
    rig.apply_file().await;
    rig.write(&doc(json!({"worker": next})));
    rig.apply_file().await;
    let status = rig.send(ClientControlRequest::SupervisorList {}).await;
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert!(status["modules"][0].get("pending").is_none());
    assert_eq!(
        rig.handler
            .supervisor
            .get("worker")
            .unwrap()
            .configured_register_timeout()
            .unwrap(),
        Duration::from_secs(1800)
    );
}

#[tokio::test]
async fn rescan_unstamped_registration_channel_is_not_pending() {
    let dir = ScratchDir::new("rescan-unstamped-registration");
    let rig = Rig::new(&dir.path().join("subc.jsonc"), "unstamped-registration");
    rig.write(&doc(json!({"worker": entry(false)})));
    rig.apply_file().await;
    let mut next = entry(false);
    next["registration_channel"] = json!(true);
    rig.write(&doc(json!({"worker": next})));
    for preview in [true, false] {
        let result = rig
            .rescan(ClientControlRequest::SupervisorRescan { preview })
            .await
            .unwrap();
        assert!(result.changed_pending.is_empty(), "{result:?}");
        assert_eq!(result.unchanged, 1);
    }
    let status = rig.send(ClientControlRequest::SupervisorList {}).await;
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert!(status["modules"][0].get("pending").is_none(), "{status}");
}

#[cfg(unix)]
#[tokio::test]
async fn rescan_drain_only_change_sets_the_next_restart_accepting_budget() {
    use crate::control::claims::tests::Wire;
    use subc_protocol::session::ACCEPTING_DRAIN_CAPABILITY;

    const NEW_BUDGET_MS: u64 = 60_000;
    let dir = ScratchDir::new("rescan-restart-drain-budget");
    let rig = Rig::new(&dir.join("subc.jsonc"), "drain-budget");
    let handle = &rig.handler.supervisor;
    handle.capture_registration_channels_for_test();
    let mut worker = json!({
        "program": "/bin/sleep", "args": ["600"], "protocol": "subc",
        "reserved": true, "drain_timeout_ms": 0,
        "env": {"XDG_DATA_HOME": dir.path(), "XDG_RUNTIME_DIR": dir.path(), "XDG_CONFIG_HOME": dir.path()},
    });
    rig.write(&doc(json!({"worker": worker})));
    assert_eq!(rig.apply_file().await.added, ["worker"]);
    let module = handle.get("worker").unwrap();
    // On macOS the status leaves the pid out until the module's own program has
    // replaced the launcher that started it.
    let before = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = module.status().unwrap();
            if status.pid.is_some() {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the child must report its pid");
    assert_eq!(before.drain_timeout, Duration::ZERO);
    let pid = rustix::process::Pid::from_raw(before.pid.unwrap() as i32).unwrap();

    let router = Arc::new(crate::Router::with_control_handler(Arc::new(
        rig.handler.clone(),
    )));
    let mut wire = Wire::new(&router);
    let launch = handle.registration_for_test("worker").unwrap();
    tokio::time::timeout(Duration::from_secs(5), launch.wait_launch())
        .await
        .unwrap();
    launch.bind(wire.connection.id());
    let mut manifest = ModuleManifest::builder("worker", "1.0.0").build();
    manifest.capabilities = Some(CapabilityDeclarations {
        provides: vec![ACCEPTING_DRAIN_CAPABILITY.into()],
        requires: Vec::new(),
        must_never_reach: Vec::new(),
    });
    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&ModuleHelloBody {
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            module_capabilities: None,
            resume_token: None,
            control_ops: None,
            launch_nonce: None,
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        wire.call(&router, hello).await.header.ty,
        FrameType::HelloAck
    );

    worker["drain_timeout_ms"] = json!(NEW_BUDGET_MS);
    rig.write(&doc(json!({"worker": worker})));
    let rescan = rig.apply_file().await;
    let staged = module.status().unwrap();
    assert_eq!(
        staged.pid, before.pid,
        "rescan must not replace the process"
    );
    let unix_ms = || std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let earliest_start = unix_ms();
    module.restart(None).await.unwrap();
    let notice = tokio::time::timeout(Duration::from_secs(5), wire.replies.recv())
        .await
        .unwrap()
        .unwrap();
    let latest_start = unix_ms();
    let body: Value = serde_json::from_slice(&notice.frame.body).unwrap();

    // The fixture stands in for the module closing its connection and exiting.
    rig.handler
        .cleanup_connection(wire.connection.id())
        .unwrap();
    match rustix::process::kill_process(pid, rustix::process::Signal::TERM) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        Err(error) => panic!("failed to stop test child: {error}"),
    }
    module.stop().await.unwrap();

    assert_eq!(body["op"], "module.draining");
    assert_eq!(
        body["accepting"], true,
        "plain restart must use the nonzero rescan budget"
    );
    let deadline = body["deadline_ms"].as_u64().unwrap();
    assert!((earliest_start + NEW_BUDGET_MS..=latest_start + NEW_BUDGET_MS).contains(&deadline));
    assert_eq!(staged.drain_timeout, Duration::from_millis(NEW_BUDGET_MS));
    assert!(rescan.changed_pending.is_empty(), "{rescan:?}");
    assert!(rescan.changed_pending_reload.is_empty(), "{rescan:?}");
    assert_eq!(rescan.unchanged, 0);
}

/// An enabled module that is only registered: its program is missing, so no
/// process runs, and the manifest is put in the registry directly.
#[tokio::test]
async fn reported_drain_limit_of_an_accepting_module_follows_registration_and_settings() {
    const CONNECTION: ConnectionId = ConnectionId::new(77);
    let dir = ScratchDir::new("rescan-accepting-drain-limit");
    let rig = Rig::new(&dir.join("subc.jsonc"), "accepting-drain-limit");
    let worker = |fields: Value| {
        let mut worker = json!({"program": "subc-rescan-checked-test-missing-program"});
        for (key, value) in fields.as_object().unwrap() {
            worker[key] = value.clone();
        }
        doc(json!({"worker": worker}))
    };
    let listed = || async {
        let list = rig.send(ClientControlRequest::SupervisorList {}).await;
        let list: Value = serde_json::from_slice(&list.body).unwrap();
        assert!(list["modules"][0].get("pending").is_none(), "{list}");
        list["modules"][0]["drain_timeout_ms"].as_u64().unwrap()
    };
    rig.write(&worker(json!({})));
    rig.apply_file().await;
    assert_eq!(listed().await, 30_000, "not registered yet");

    let mut manifest = ModuleManifest::builder("worker", "1.0.0").build();
    manifest.capabilities = Some(CapabilityDeclarations {
        provides: vec![subc_protocol::session::ACCEPTING_DRAIN_CAPABILITY.into()],
        requires: Vec::new(),
        must_never_reach: Vec::new(),
    });
    rig.handler
        .registry
        .register_with_control_ops(manifest, PROTOCOL_VERSION, CONNECTION, Vec::new())
        .unwrap();
    assert_eq!(listed().await, 600_000, "registered, nothing set");

    // What a preview reports for a change that needs a restart, and for one
    // that stops the module.
    let preview = rig
        .preview(&worker(json!({"args": ["--new"]})))
        .await
        .unwrap();
    assert_eq!(
        preview.module_actions[0].action,
        RescanModuleActionKind::Restart
    );
    assert_eq!(preview.module_actions[0].drain_timeout_ms, Some(600_000));
    let preview = rig
        .preview(&worker(json!({"enabled": false})))
        .await
        .unwrap();
    assert_eq!(
        preview.module_actions[0].action,
        RescanModuleActionKind::Stop
    );
    assert_eq!(preview.module_actions[0].drain_timeout_ms, Some(30_000));

    // Setting the ordinary default is a change, and it wins.
    for limit in [30_000, 0, 1_000] {
        let changed = worker(json!({"drain_timeout_ms": limit, "args": ["--new"]}));
        let preview = rig.preview(&changed).await.unwrap();
        assert_eq!(preview.module_actions[0].drain_timeout_ms, Some(limit));
        rig.write(&worker(json!({"drain_timeout_ms": limit})));
        let result = rig.apply_file().await;
        assert_eq!(result.changed_live.len(), 1, "{limit}");
        assert_eq!(result.changed_live[0].fields, ["drain_timeout_ms"]);
        assert_eq!(listed().await, limit);
    }

    rig.write(&worker(json!({})));
    rig.apply_file().await;
    assert_eq!(listed().await, 600_000, "the setting was removed");
    rig.handler
        .registry
        .deregister_connection(CONNECTION)
        .unwrap();
    assert_eq!(listed().await, 30_000, "no longer registered");
}

#[tokio::test]
async fn rescan_updates_the_inherited_drain_budget_without_changing_an_override() {
    let dir = ScratchDir::new("rescan-default-drain-budget");
    let rig = Rig::new(&dir.join("subc.jsonc"), "default-drain-budget");
    let inherited = entry(false);
    let mut explicit = entry(false);
    explicit["drain_timeout_ms"] = json!(0);
    let config = |default: Option<u64>| {
        let mut config =
            json!({"version": 1, "modules": {"inherited": inherited, "explicit": explicit}});
        if let Some(default) = default {
            config["drain_timeout_ms"] = json!(default);
        }
        config.to_string()
    };
    rig.write(&config(Some(15_000)));
    rig.apply_file().await;

    let draft = config(Some(45_000));
    let preview = rig.preview(&draft).await.unwrap();
    assert_eq!(preview.unchanged, 1);
    assert!(preview.changed_pending.is_empty());
    assert_eq!(preview.module_actions.len(), 1);
    assert_eq!(preview.module_actions[0].module_id, "inherited");
    assert_eq!(
        preview.module_actions[0].action,
        RescanModuleActionKind::Reload
    );
    assert_eq!(preview.module_actions[0].changed, ["drain_timeout_ms"]);

    for (default, expected) in [(Some(45_000), 45_000), (None, 30_000)] {
        rig.write(&config(default));
        let result = rig.apply_file().await;
        assert_eq!(result.unchanged, 1);
        assert!(result.changed_pending.is_empty());
        assert!(result.changed_pending_reload.is_empty());
        let status = rig.send(ClientControlRequest::SupervisorList {}).await;
        let status: Value = serde_json::from_slice(&status.body).unwrap();
        let modules = status["modules"].as_array().unwrap();
        assert_eq!(modules.len(), 2);
        for module in modules {
            match module["module_id"].as_str().unwrap() {
                "explicit" => assert_eq!(module["drain_timeout_ms"], 0),
                "inherited" => assert_eq!(module["drain_timeout_ms"], expected),
                other => panic!("unexpected supervised module: {other}"),
            }
            assert!(module.get("pending").is_none(), "{module}");
        }
    }
}

#[tokio::test]
async fn rescan_pending_restart_and_relay_policies_remain_deferred() {
    for (field, value, applies) in [
        ("restart", json!({"max_restarts": 9}), "next_supervision"),
        (
            "route_bind_relay_timeout_ms",
            json!(60000),
            "daemon_restart",
        ),
    ] {
        let dir = ScratchDir::new("rescan-policy-pending");
        let rig = Rig::new(&dir.path().join("subc.jsonc"), "pending-policy");
        rig.write(&doc(json!({"worker": entry(false)})));
        rig.apply_file().await;
        let mut next = entry(false);
        next[field] = value;
        rig.write(&doc(json!({"worker": next})));
        let result = rig.apply_file().await;
        assert_eq!(result.unchanged, 0, "{field}");
        assert_eq!(result.changed_pending.len(), 1, "{field}");
        assert_eq!(
            serde_json::to_value(&result.changed_pending[0].fields[0]).unwrap(),
            json!({"field":field,"applies":applies})
        );
        let status = rig.send(ClientControlRequest::SupervisorList {}).await;
        let status: Value = serde_json::from_slice(&status.body).unwrap();
        assert_eq!(status["modules"][0]["pending"][0]["field"], field);
        assert_eq!(status["modules"][0]["pending"][0]["applies"], applies);
        rig.write(&doc(json!({"worker": entry(false)})));
        rig.apply_file().await;
        let status = rig.send(ClientControlRequest::SupervisorList {}).await;
        let status: Value = serde_json::from_slice(&status.body).unwrap();
        assert!(status["modules"][0].get("pending").is_none(), "{field}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn audit4_rescan_prefix_transfer_survives_an_old_plain_spawn_spec() {
    use crate::control::claims::tests::{prefix_hello, request, Wire};
    use subc_protocol::claim::{ClaimMintReply, ClaimMintRequest, ClaimPurpose};

    let dir = ScratchDir::new("rescan-prefix-respawn");
    let rig = Arc::new(Rig::new(&dir.join("subc.jsonc"), "prefix-respawn"));
    let handle = rig.handler.supervisor.clone();
    handle.capture_registration_channels_for_test();
    let sleeper = |prefixes: &[&str]| {
        json!({
            "program": "/bin/sleep", "args": ["600"], "protocol": "subc",
            "reserved": true, "reserved_prefixes": prefixes, "drain_timeout_ms": 0,
            "env": {"XDG_DATA_HOME": dir.path(), "XDG_RUNTIME_DIR": dir.path(), "XDG_CONFIG_HOME": dir.path()},
        })
    };
    rig.write(&doc(
        json!({"a-new-owner": sleeper(&[]), "z-old-owner": sleeper(&["p:"])}),
    ));
    rig.apply_file().await;
    assert!(handle.prefix_claim_authorized("z-old-owner", "p:child"));
    let old = handle.get("z-old-owner").unwrap();
    let new = handle.get("a-new-owner").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !old.status().unwrap().process_alive || !new.status().unwrap().process_alive {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (reached, release) = handle.pause_plain_identity_policy_for_test("z-old-owner");
    let restarting = tokio::spawn({
        let old = old.clone();
        async move { old.restart(None).await }
    });
    tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();

    rig.write(&doc(
        json!({"a-new-owner": sleeper(&["p:"]), "z-old-owner": sleeper(&[])}),
    ));
    let rescanning = tokio::spawn({
        let rig = rig.clone();
        async move { rig.apply_file().await }
    });
    // Rescan stages the new owner's supervisor configuration first by ID.
    // The old owner's update is queued behind its replacement preparation.
    let transferred = tokio::time::timeout(Duration::from_secs(5), async {
        while !handle.prefix_claim_authorized("a-new-owner", "p:child") {
            tokio::task::yield_now().await;
        }
    })
    .await;
    release.send(()).unwrap();
    transferred.expect("the new owner must stage before the paused old owner resumes");
    restarting.await.unwrap().unwrap();
    rescanning.await.unwrap();

    let owner_preserved = handle.prefix_claim_authorized("a-new-owner", "p:child");
    let router = Arc::new(crate::Router::with_control_handler(Arc::new(
        rig.handler.clone(),
    )));
    let mut outsider = Wire::new(&router);
    let refused = outsider.call(&router, prefix_hello("p:child")).await;
    let mut primary = Wire::new(&router);
    let launch = handle.registration_for_test("a-new-owner").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(6), launch.wait_launch())
        .await
        .expect("registration launch must settle");
    launch.bind(primary.connection.id());
    let primary_reply = primary.call(&router, prefix_hello("a-new-owner")).await;
    assert_eq!(primary_reply.header.ty, FrameType::HelloAck);
    let minted = primary
        .call(
            &router,
            request(ClaimMintRequest::new(ClaimPurpose::Prefix {
                module_id: "p:child".into(),
            })),
        )
        .await;
    rig.handler
        .cleanup_connection(primary.connection.id())
        .unwrap();
    rig.handler
        .cleanup_connection(outsider.connection.id())
        .unwrap();
    old.stop().await.unwrap();
    new.stop().await.unwrap();
    assert!(
        owner_preserved,
        "the queued old-owner update must not erase the staged new owner"
    );
    assert_eq!(refused.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<Value>(&refused.body).unwrap()["code"],
        "reserved_module"
    );
    assert_eq!(
        minted.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&minted.body)
    );
    let _: ClaimMintReply = serde_json::from_slice(&minted.body).unwrap();
}

#[tokio::test]
async fn a_candidate_preview_changes_nothing_on_disk_or_in_the_running_set() {
    let dir = ScratchDir::new("rescan-checked-noop");
    let rig = Rig::new(&dir.join("subc.jsonc"), "noop");
    let on_disk = doc(json!({"old": entry(false)}));
    rig.write(&on_disk);
    rig.apply_file().await;
    let generation_before = rig
        .handler
        .rescan
        .as_ref()
        .unwrap()
        .generation
        .load(std::sync::atomic::Ordering::SeqCst);

    let preview = rig
        .preview(&doc(json!({"fresh": entry(true)})))
        .await
        .expect("the candidate previews");

    assert!(preview.preview);
    assert_eq!(preview.added, ["fresh"]);
    assert_eq!(preview.removed, ["old"]);
    assert_eq!(std::fs::read_to_string(&rig.config).unwrap(), on_disk);
    assert_eq!(rig.supervised(), ["old"]);
    assert!(!rig.enabled("old"));
    assert_eq!(
        rig.handler
            .rescan
            .as_ref()
            .unwrap()
            .generation
            .load(std::sync::atomic::Ordering::SeqCst),
        generation_before,
        "a preview does not move the staged generation"
    );
}

/// The candidate, not the file the daemon reads, is what a preview describes.
/// A preview that read the file would report the file's module and miss the
/// candidate's.
#[tokio::test]
async fn a_preview_of_the_disk_file_instead_of_the_candidate_fails() {
    let dir = ScratchDir::new("rescan-checked-not-disk");
    let rig = Rig::new(&dir.join("subc.jsonc"), "not-disk");
    rig.write(&doc(json!({"old": entry(false)})));
    rig.apply_file().await;
    // The file moves on without a rescan; the candidate says something else.
    rig.write(&doc(
        json!({"old": entry(false), "on-disk-only": entry(false)}),
    ));

    let preview = rig
        .preview(&doc(json!({"old": entry(false), "fresh": entry(false)})))
        .await
        .expect("the candidate previews");

    assert_eq!(preview.added, ["fresh"]);
    assert!(preview.removed.is_empty());
}

#[tokio::test]
async fn a_candidate_that_adds_env_to_a_module_reports_its_restart() {
    let dir = ScratchDir::new("rescan-checked-env");
    let rig = Rig::new(&dir.join("subc.jsonc"), "env");
    rig.write(&doc(json!({"worker": entry(true), "idle": entry(false)})));
    rig.apply_file().await;

    let mut worker = entry(true);
    worker["env"] = json!({"WORKER_MODE": "fast"});
    worker["drain_timeout_ms"] = json!(1500);
    let preview = rig
        .preview(&doc(json!({"worker": worker, "idle": entry(false)})))
        .await
        .expect("the candidate previews");

    assert_eq!(
        preview.module_actions.len(),
        1,
        "{:?}",
        preview.module_actions
    );
    let action = &preview.module_actions[0];
    assert_eq!(action.module_id, "worker");
    assert_eq!(action.action, RescanModuleActionKind::Restart);
    assert_eq!(action.changed, ["environment", "drain_timeout_ms"]);
    assert_eq!(action.drain_timeout_ms, Some(1500));
    assert!(preview.earlier_pending.is_empty());
}

#[tokio::test]
async fn enable_edits_report_start_and_stop_and_a_health_edit_reports_reload() {
    let dir = ScratchDir::new("rescan-checked-enable");
    let rig = Rig::new(&dir.join("subc.jsonc"), "enable");
    rig.write(&doc(
        json!({"on": entry(true), "off": entry(false), "probed": entry(true)}),
    ));
    rig.apply_file().await;

    let mut probed = entry(true);
    probed["health"] = json!({"cadence_ms": 60_000});
    let preview = rig
        .preview(&doc(
            json!({"on": entry(false), "off": entry(true), "probed": probed}),
        ))
        .await
        .expect("the candidate previews");

    let actions = preview
        .module_actions
        .iter()
        .map(|action| (action.module_id.as_str(), action.action.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        [
            ("off", RescanModuleActionKind::Start),
            ("on", RescanModuleActionKind::Stop),
            ("probed", RescanModuleActionKind::Reload),
        ]
    );
    assert_eq!(preview.module_actions[1].drain_timeout_ms, Some(30_000));
    assert_eq!(preview.module_actions[2].changed, ["health"]);
}

#[tokio::test]
async fn config_only_enabled_drift_reports_no_runtime_action() {
    let dir = ScratchDir::new("rescan-checked-config-enabled");
    let rig = Rig::new(&dir.join("subc.jsonc"), "config-enabled");
    rig.write(&doc(json!({"module": entry(true)})));
    rig.apply_file().await;
    rig.send(ClientControlRequest::SupervisorSetEnabled {
        module_id: "module".into(),
        enabled: false,
    })
    .await;
    assert!(!rig.enabled("module"));
    assert_eq!(
        rig.handler
            .capability_evaluator
            .configured_enabled("module"),
        Some(true)
    );

    let candidate = doc(json!({"module": entry(false)}));
    let preview = rig.preview(&candidate).await.unwrap();
    assert_eq!(preview.enabled_changes, ["module"]);
    assert_eq!(preview.unchanged, 0);
    assert!(preview.module_actions.is_empty());
    rig.write(&candidate);
    let applied = rig.apply(preview.expect.unwrap()).await.unwrap();
    assert_eq!(applied.enabled_changes, ["module"]);
    assert!(!rig.enabled("module"));
    assert_eq!(
        rig.handler
            .capability_evaluator
            .configured_enabled("module"),
        Some(false)
    );
    let second_preview = rig.preview(&candidate).await.unwrap();
    assert!(second_preview.enabled_changes.is_empty());
    assert_eq!(second_preview.unchanged, 1);
}

#[tokio::test]
async fn a_candidate_with_a_changed_top_level_section_reports_restart_required() {
    let dir = ScratchDir::new("rescan-checked-section");
    let rig = Rig::new(&dir.join("subc.jsonc"), "section");
    let mut candidate: Value = serde_json::from_str(&doc(json!({}))).unwrap();
    candidate["port"] = json!(48_123);

    let preview = rig
        .preview(&candidate.to_string())
        .await
        .expect("the candidate previews");

    assert_eq!(preview.restart_required, ["port"]);
}

#[tokio::test]
async fn flow_scope_authority_changes_are_restart_required_and_not_applied() {
    let dir = ScratchDir::new("rescan-checked-flow-scope-authority");
    let rig = Rig::new(&dir.join("subc.jsonc"), "flow-scope-authority");
    let started_with = rig
        .handler
        .start_settings
        .get()
        .flow_scope_authority_owners
        .clone();
    assert_ne!(started_with, ["flow-owner"]);
    let mut candidate: Value = serde_json::from_str(&doc(json!({}))).unwrap();
    candidate["flow_scope_authority_owners"] = json!(["flow-owner"]);

    let preview = rig
        .preview(&candidate.to_string())
        .await
        .expect("the candidate previews");
    assert_eq!(preview.restart_required, ["flow_scope_authority_owners"]);
    assert_eq!(
        rig.handler.start_settings.get().flow_scope_authority_owners,
        started_with
    );

    rig.write(&candidate.to_string());
    let applied = rig
        .apply(preview.expect.unwrap())
        .await
        .expect("the rescan applies its ordinary changes");
    assert_eq!(applied.restart_required, ["flow_scope_authority_owners"]);
    assert_eq!(
        rig.handler.start_settings.get().flow_scope_authority_owners,
        started_with
    );
}

#[tokio::test]
async fn personal_scope_owner_changes_are_restart_required_and_not_applied() {
    let dir = ScratchDir::new("rescan-checked-personal-scope");
    let rig = Rig::new(&dir.join("subc.jsonc"), "personal-scope");
    let candidate =
        json!({"version": 1, "personal_scope_owners": ["chat-owner"], "modules": {}}).to_string();
    let preview = rig
        .preview(&candidate)
        .await
        .expect("the candidate previews");
    assert_eq!(preview.restart_required, ["personal_scope_owners"]);
    rig.write(&candidate);
    let applied = rig
        .apply(preview.expect.unwrap())
        .await
        .expect("the rescan applies ordinary changes");
    assert_eq!(applied.restart_required, ["personal_scope_owners"]);
    assert_eq!(
        rig.handler.start_settings.get().personal_scope_owners,
        ["thalamus-harness"]
    );
}

#[tokio::test]
async fn disabling_the_only_provider_of_a_required_capability_reports_a_warning() {
    const CAPABILITY: &str = "credentials-provider/v1";
    let dir = ScratchDir::new("rescan-checked-capability");
    let rig = Rig::new(&dir.join("subc.jsonc"), "capability");
    let declarations = |provides: Vec<String>, requires: Vec<CapabilityRequirement>| {
        Some(CapabilityDeclarations {
            provides,
            requires,
            must_never_reach: Vec::new(),
        })
    };
    let mut consumer = ModuleManifest::builder("consumer", "0.1.0")
        .protocol_ver(PROTOCOL_VERSION)
        .build();
    consumer.capabilities = declarations(
        Vec::new(),
        vec![CapabilityRequirement {
            capability: CAPABILITY.to_string(),
            need: CapabilityNeed::Required,
        }],
    );
    let mut provider = ModuleManifest::builder("provider", "0.1.0")
        .protocol_ver(PROTOCOL_VERSION)
        .build();
    provider.capabilities = declarations(vec![CAPABILITY.to_string()], Vec::new());
    for (connection, manifest) in [(71, consumer), (72, provider)] {
        let hello = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            connection,
            serde_json::to_vec(&ModuleHelloBody {
                module_capabilities: None,
                resume_token: None,
                protocol_ver: PROTOCOL_VERSION,
                manifest,
                control_ops: None,
                launch_nonce: None,
            })
            .unwrap(),
        )
        .unwrap();
        let reply = rig
            .handler
            .handle_control(ConnectionId::new(connection), hello)
            .expect("module registers");
        assert_eq!(reply[0].header.ty, FrameType::HelloAck);
    }

    let preview = rig
        .preview(&doc(
            json!({"consumer": entry(true), "provider": entry(false)}),
        ))
        .await
        .expect("the candidate previews");

    assert_eq!(
        preview.capability_warnings,
        [format!(
            "disabling provider leaves consumer requires:{CAPABILITY} unprovided"
        )]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn modules_that_cannot_start_do_not_keep_the_other_changes_from_being_applied() {
    let dir = ScratchDir::new("rescan-checked-failures");
    let rig = Rig::new(&dir.join("subc.jsonc"), "rescan-checked-failures");
    let sleeps = |enabled: bool| json!({"program": "/bin/sleep", "args": ["60"], "protocol": "none", "enabled": enabled});
    rig.write(&doc(json!({
        "a-broken": entry(false), "b-good": sleeps(false), "c-off": sleeps(true),
        "d-broken": entry(false), "e-removed": sleeps(true),
    })));
    rig.apply_file().await;
    let logged = rig.config_change_count().await;

    let next = doc(json!({
        "a-broken": entry(true), "b-good": sleeps(true), "c-off": sleeps(false),
        "d-broken": entry(true), "f-new": sleeps(true),
    }));
    let expect = rig.preview(&next).await.unwrap().expect.unwrap();
    rig.write(&next);
    let reply = rig
        .send(ClientControlRequest::SupervisorRescanChecked {
            preview: false,
            candidate: None,
            expect: Some(expect),
        })
        .await;
    assert_eq!(reply.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["code"], "rescan_failed");
    // The message names each module that failed, with its reason, and no other.
    let message = body["message"].as_str().unwrap();
    let failures = message.split("; ").collect::<Vec<_>>();
    assert_eq!(failures.len(), 2, "{message}");
    for (failure, module) in failures.iter().zip(["a-broken", "d-broken"]) {
        assert!(
            failure.contains(&format!(
                "failed to apply module_id '{module}' enabled=true"
            )) && failure.contains("subc-rescan-checked-test-missing-program"),
            "{message}"
        );
    }

    assert_eq!(
        rig.supervised(),
        ["a-broken", "b-good", "c-off", "d-broken", "f-new"]
    );
    assert!(rig.enabled("b-good") && rig.enabled("f-new") && !rig.enabled("c-off"));
    // The rest of a rescan happens as well: here, its entry in the activity log.
    assert_eq!(rig.config_change_count().await, logged + 1);
    // Nothing is left over for a second rescan.
    let again = rig.apply_file().await;
    assert_eq!((again.unchanged, again.enabled_changes.len()), (5, 0));
}

/// The next rescan compares with these entries. One that failed must still differ then, or
/// nobody tries it again.
#[test]
fn an_entry_that_failed_to_apply_stays_as_it_was_for_the_next_rescan() {
    let dir = ScratchDir::new("rescan-checked-entries");
    let config = dir.join("subc.jsonc");
    let read = |modules: Value| {
        std::fs::write(&config, doc(modules)).unwrap();
        let config = crate::daemon_config::load(&config).unwrap().unwrap();
        config
            .modules
            .into_iter()
            .map(|module| (module.module_id.clone(), module))
            .collect::<BTreeMap<_, _>>()
    };
    let starts = |timeout: u64| {
        let mut module = entry(true);
        module["register_timeout_s"] = timeout.into();
        module
    };
    let before = read(json!({"applied": starts(10), "failed": starts(10), "stays": starts(10)}));
    let after = read(json!({"applied": starts(20), "failed": starts(20), "new": starts(20)}));

    let mut entries = ModuleEntries::default();
    entries.seed(&before.values().cloned().collect::<Vec<_>>());
    let not_applied = ["failed", "new", "stays"].map(str::to_owned).into();
    entries.record(&after, &[], &[], &not_applied);

    let timeouts = entries
        .configured
        .iter()
        .map(|(id, module)| (id.as_str(), module.register_timeout.as_secs()))
        .collect::<Vec<_>>();
    assert_eq!(timeouts, [("applied", 20), ("failed", 10), ("stays", 10)]);
}

#[tokio::test]
async fn a_candidate_the_loader_refuses_is_refused_by_name_and_changes_nothing() {
    let dir = ScratchDir::new("rescan-checked-refused");
    let rig = Rig::new(&dir.join("subc.jsonc"), "refused");
    let on_disk = doc(json!({"old": entry(false)}));
    rig.write(&on_disk);
    rig.apply_file().await;

    let refused = rig
        .preview(&json!({"version": 2, "modules": {}}).to_string())
        .await;

    assert_eq!(refused.unwrap_err(), "invalid_daemon_config");
    assert_eq!(std::fs::read_to_string(&rig.config).unwrap(), on_disk);
    assert_eq!(rig.supervised(), ["old"]);
}

#[tokio::test]
async fn an_apply_of_the_previewed_file_applies_it_as_a_rescan_does() {
    let dir = ScratchDir::new("rescan-checked-apply");
    let rig = Rig::new(&dir.join("subc.jsonc"), "apply");
    rig.write(&doc(json!({"old": entry(false)})));
    rig.apply_file().await;

    let candidate = doc(json!({"new": entry(false)}));
    let preview = rig.preview(&candidate).await.unwrap();
    rig.write(&candidate);
    let applied = rig.apply(preview.expect.unwrap()).await.unwrap();

    assert!(!applied.preview);
    assert_eq!(applied.added, ["new"]);
    assert_eq!(applied.removed, ["old"]);
    assert_eq!(rig.supervised(), ["new"]);
}

/// The previewed text is written, then another writer replaces the file before
/// the apply arrives: the apply must not apply the replacement.
#[tokio::test]
async fn another_writer_between_the_write_and_the_apply_is_refused_and_the_module_is_not_stopped() {
    let dir = ScratchDir::new("rescan-checked-writer");
    let rig = Rig::new(&dir.join("subc.jsonc"), "writer");
    rig.write(&doc(json!({"x": entry(true)})));
    rig.apply_file().await;
    assert!(rig.enabled("x"));
    let config_changes_before_preview = rig.config_change_count().await;

    let mut edited = entry(true);
    edited["args"] = json!(["--edited"]);
    let candidate = doc(json!({"x": edited}));
    let preview = rig.preview(&candidate).await.unwrap();
    assert_eq!(
        rig.config_change_count().await,
        config_changes_before_preview
    );
    rig.write(&candidate);
    let other_writer = doc(json!({"x": entry(false)}));
    rig.write(&other_writer);

    let refused = rig.apply(preview.expect.unwrap()).await;

    assert_eq!(refused.unwrap_err(), CONFIG_CHANGED_SINCE_PREVIEW);
    assert!(rig.enabled("x"), "x was not stopped");
    assert_eq!(
        rig.config_change_count().await,
        config_changes_before_preview,
        "a refused checked rescan has no config activity entry"
    );
    // The same file previewed afresh does apply, so the refusal above is what
    // kept x running and not an apply that could never stop it.
    let fresh = rig.preview(&other_writer).await.unwrap();
    rig.apply(fresh.expect.unwrap()).await.unwrap();
    assert!(!rig.enabled("x"));
    assert_eq!(
        rig.config_change_count().await,
        config_changes_before_preview + 1
    );
}

#[tokio::test]
async fn another_rescan_between_the_preview_and_the_apply_is_refused() {
    let dir = ScratchDir::new("rescan-checked-other-rescan");
    let rig = Rig::new(&dir.join("subc.jsonc"), "other-rescan");
    rig.write(&doc(json!({"x": entry(false)})));
    rig.apply_file().await;

    let candidate = doc(json!({"x": entry(false), "mine": entry(false)}));
    let preview = rig.preview(&candidate).await.unwrap();
    // Another client edits the file and rescans before this apply arrives.
    rig.write(&doc(json!({"x": entry(false), "theirs": entry(false)})));
    rig.apply_file().await;
    rig.write(&candidate);

    let refused = rig.apply(preview.expect.unwrap()).await;

    assert_eq!(refused.unwrap_err(), CONFIG_CHANGED_SINCE_PREVIEW);
    assert_eq!(rig.supervised(), ["theirs", "x"]);
    let fresh = rig.preview(&candidate).await.unwrap();
    assert_eq!(fresh.added, ["mine"]);
    assert_eq!(fresh.removed, ["theirs"]);
    rig.apply(fresh.expect.unwrap()).await.unwrap();
    assert_eq!(rig.supervised(), ["mine", "x"]);
}

/// A daemon restarted on the same config file counts its staged generation
/// from zero again, so the counter alone can repeat while the staged specs
/// differ. The incarnation tells the two daemons apart.
#[tokio::test]
async fn a_restarted_daemon_whose_counter_repeats_refuses_the_old_generation() {
    let dir = ScratchDir::new("rescan-checked-restart");
    let config = dir.join("subc.jsonc");
    let first = Rig::new(&config, "first-daemon");
    first.write(&doc(json!({"x": entry(false)})));
    first.apply_file().await;
    let candidate = doc(json!({"x": entry(false), "mine": entry(false)}));
    let stale = first.preview(&candidate).await.unwrap().expect.unwrap();

    let second = Rig::new(&config, "second-daemon");
    second.write(&doc(json!({"x": entry(false), "other": entry(false)})));
    second.apply_file().await;
    let current = second.preview(&candidate).await.unwrap().expect.unwrap();
    assert_eq!(
        current.staged_generation.counter, stale.staged_generation.counter,
        "the counter repeats across the restart"
    );
    second.write(&candidate);

    assert_eq!(
        second.apply(stale).await.unwrap_err(),
        CONFIG_CHANGED_SINCE_PREVIEW
    );
    assert_eq!(second.supervised(), ["other", "x"]);
    second.apply(current).await.unwrap();
    assert_eq!(second.supervised(), ["mine", "x"]);
}

#[tokio::test]
async fn every_other_combination_is_refused_as_an_invalid_body() {
    let dir = ScratchDir::new("rescan-checked-combinations");
    let rig = Rig::new(&dir.join("subc.jsonc"), "combinations");
    rig.write(&doc(json!({})));
    let expect = rig.preview(&doc(json!({}))).await.unwrap().expect.unwrap();
    for (preview, candidate, expect) in [
        (true, None, None),
        (true, Some(doc(json!({}))), Some(expect.clone())),
        (true, None, Some(expect.clone())),
        (false, None, None),
        (false, Some(doc(json!({}))), None),
        (false, Some(doc(json!({}))), Some(expect.clone())),
    ] {
        let refused = rig
            .rescan(ClientControlRequest::SupervisorRescanChecked {
                preview,
                candidate: candidate.clone(),
                expect: expect.clone(),
            })
            .await;
        assert_eq!(
            refused.unwrap_err(),
            "invalid_control_body",
            "preview {preview}, candidate {}, expect {}",
            candidate.is_some(),
            expect.is_some()
        );
    }
    assert!(matches!(
        parse_client_control_request(br#"{"op":"supervisor.rescan_checked"}"#),
        Err((_, ControlRequestBodyError::InvalidBody))
    ));
}

#[tokio::test]
async fn a_candidate_over_the_cap_is_refused() {
    let dir = ScratchDir::new("rescan-checked-cap");
    let rig = Rig::new(&dir.join("subc.jsonc"), "cap");
    let mut candidate = doc(json!({}));
    candidate.push_str(&" ".repeat(RESCAN_CANDIDATE_MAX_BYTES + 1 - candidate.len()));
    assert_eq!(
        rig.preview(&candidate).await.unwrap_err(),
        subc_control::RESCAN_CANDIDATE_TOO_LARGE
    );
    candidate.pop();
    rig.preview(&candidate)
        .await
        .expect("a candidate of exactly the cap previews");
}

#[tokio::test]
async fn describe_advertises_the_op_only_when_it_is_served_and_reports_an_absolute_path() {
    let dir = ScratchDir::new("rescan-checked-describe");
    let config = dir.join("subc.jsonc");
    let served = Rig::new(&config, "describe").describe();
    assert!(served["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|capability| capability == RESCAN_CANDIDATE_PREVIEW_CAPABILITY));
    assert_eq!(served["config_path"], json!(config.to_str().unwrap()));

    let unserved = ControlHandler::new(Arc::new(Registry::default()));
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
    let body: Value =
        serde_json::from_slice(&unserved.handle_server_describe(frame).unwrap()[0].body).unwrap();
    assert!(!body["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|capability| capability == RESCAN_CANDIDATE_PREVIEW_CAPABILITY));
    assert!(body.get("config_path").is_none());

    let relative = Rig::new(
        Path::new("relative-config/cortexkit/subc.jsonc"),
        "relative",
    );
    assert!(relative.describe().get("config_path").is_none());
}

/// Marks the copy of this test binary that
/// `a_daemon_with_a_relative_config_home_omits_config_path` starts.
const RELATIVE_CONFIG_HOME_CHILD: &str = "SUBC_RESCAN_CHECKED_RELATIVE_CONFIG_HOME_CHILD";

/// Builds the describe reply from `default_config_path()`, the path the daemon
/// binary rescans, in a copy of this test binary started with a relative
/// `XDG_CONFIG_HOME`. The environment is set on that child because this crate
/// forbids the unsafe `set_var` that changing it in-process would need.
#[tokio::test]
async fn a_daemon_with_a_relative_config_home_omits_config_path() {
    const TEST: &str =
        "control::rescan_checked::tests::a_daemon_with_a_relative_config_home_omits_config_path";
    if std::env::var_os(RELATIVE_CONFIG_HOME_CHILD).is_some() {
        let config = crate::daemon_config::default_config_path();
        assert!(config.is_relative(), "{}", config.display());
        let describe = Rig::new(&config, "relative-home").describe();
        assert!(describe.get("config_path").is_none(), "{describe}");
        println!("child described {} without config_path", config.display());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(RELATIVE_CONFIG_HOME_CHILD, "1")
        .env("XDG_CONFIG_HOME", "relative-config-home")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("child described relative-config-home"),
        "the child ran the check: {stdout}"
    );
}

/// A module whose running process was started before a launch edit is
/// reported as waiting for a restart, separately from the candidate's own
/// actions.
#[cfg(unix)]
#[tokio::test]
async fn a_module_still_waiting_for_an_earlier_restart_is_listed_separately() {
    let dir = ScratchDir::new("rescan-checked-earlier");
    let rig = Rig::new(&dir.join("subc.jsonc"), "earlier");
    let sleeper = |seconds: &str| {
        json!({
            "program": "/bin/sleep",
            "args": [seconds],
            "protocol": "none",
            "drain_timeout_ms": 0,
            "env": {
                "XDG_DATA_HOME": dir.path(),
                "XDG_RUNTIME_DIR": dir.path(),
                "XDG_CONFIG_HOME": dir.path(),
            },
        })
    };
    rig.write(&doc(json!({"stock": sleeper("600")})));
    rig.apply_file().await;
    let module = rig.handler.supervisor.get("stock").unwrap();
    let started = tokio::time::Instant::now() + Duration::from_secs(10);
    while module.status().unwrap().launch_spec_digest.is_none() {
        assert!(tokio::time::Instant::now() < started, "stock never spawned");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A launch edit is staged without restarting the running process.
    let staged = doc(json!({"stock": sleeper("601")}));
    rig.write(&staged);
    rig.apply_file().await;

    let preview = rig.preview(&staged).await.unwrap();

    assert!(
        preview.module_actions.is_empty(),
        "{:?}",
        preview.module_actions
    );
    assert_eq!(preview.earlier_pending, ["stock"]);
    module.drain().await.unwrap();
}

/// The well-formed apply changes the supervised modules, so it asks the
/// operator exactly as a `supervisor.rescan` apply does. A preview changes
/// nothing, and a malformed combination is refused before it touches anything,
/// so neither prompts.
#[test]
fn only_the_well_formed_checked_rescan_apply_needs_operator_approval() {
    use crate::privileged_prompt::PrivilegedOperation;
    let expect = RescanExpect {
        config_sha256: "00".repeat(32),
        staged_generation: subc_control::StagedGeneration {
            incarnation: "incarnation".to_string(),
            counter: 0,
        },
    };
    let checked = |preview: bool, candidate: Option<&str>, expect: Option<&RescanExpect>| {
        ClientControlRequest::SupervisorRescanChecked {
            preview,
            candidate: candidate.map(str::to_string),
            expect: expect.cloned(),
        }
    };
    assert_eq!(
        super::super::privileged_operation(&checked(false, None, Some(&expect))),
        Some(PrivilegedOperation::Rescan),
        "the apply"
    );
    assert_eq!(
        super::super::privileged_operation(&ClientControlRequest::SupervisorRescan {
            preview: false
        }),
        Some(PrivilegedOperation::Rescan),
        "the plain apply it matches"
    );
    for (preview, candidate, expect) in [
        (true, Some("{}"), None),
        (true, None, None),
        (true, Some("{}"), Some(&expect)),
        (true, None, Some(&expect)),
        (false, None, None),
        (false, Some("{}"), None),
        (false, Some("{}"), Some(&expect)),
    ] {
        assert_eq!(
            super::super::privileged_operation(&checked(preview, candidate, expect)),
            None,
            "preview {preview}, candidate {}, expect {}",
            candidate.is_some(),
            expect.is_some()
        );
    }
}
