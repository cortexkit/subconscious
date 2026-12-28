use super::*;

use crate::{
    config_gate::capture::{ConfigCapturer, OfflineProjectRegistry},
    config_store::{ConfigStore, StoreRoot},
    router::{FrameSink, OutboundFrame},
    ConnectionId,
};
use plan::Plan;
use serde_json::json;
use subc_protocol::{manifest::Concurrency, ErrorBody, Flags, FLAG_SUBSCRIPTION, PROTOCOL_VERSION};
use tokio::sync::mpsc;

mod source;
mod undo;

const RUN: &str = "rr_0123456789abcdef0123456789abcdef";
const SECRET: &str = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef";

struct Fixture {
    root: cortexkit_test_support::ScratchDir,
    handler: ControlHandler,
    owner: Arc<RuntimeOwner>,
}

impl Fixture {
    fn new() -> Self {
        let root = cortexkit_test_support::ScratchDir::new("restore-control");
        let (handler, owner) = Self::open(&root);
        Self {
            root,
            handler,
            owner,
        }
    }

    fn open(root: &cortexkit_test_support::ScratchDir) -> (ControlHandler, Arc<RuntimeOwner>) {
        let settings = root.join("settings");
        let store = ConfigStore::open_digest_only_for_tests(
            StoreRoot::from_service_definition(settings.clone()).unwrap(),
        );
        Self::open_store(root, store)
    }

    fn open_store(
        root: &cortexkit_test_support::ScratchDir,
        store: ConfigStore,
    ) -> (ControlHandler, Arc<RuntimeOwner>) {
        let owner = Arc::new(RuntimeOwner::new(
            "test".into(),
            store,
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: root.join("settings"),
                config_home: root.to_path_buf(),
                projects: Arc::new(OfflineProjectRegistry),
            },
        ));
        owner.restore.set_fence_root(root.to_path_buf());
        let supervisor = SupervisorHandle::new();
        supervisor.install_binding_retirement(&owner);
        let handler = ControlHandler::default()
            .with_supervisor(supervisor)
            .with_config_runtime(owner.clone());
        (handler, owner)
    }

    fn connection(
        &self,
        id: u64,
        module: Option<&str>,
        reserved: bool,
    ) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
        let (tx, rx) = mpsc::channel(8);
        let connection_id = ConnectionId::new(id);
        let egress = FrameSink::new(tx);
        if let Some(module) = module {
            self.handler
                .forwarding
                .register_module_connection(
                    connection_id,
                    module.into(),
                    PROTOCOL_VERSION,
                    Concurrency::default(),
                    egress.clone(),
                )
                .unwrap();
            if reserved {
                let nonce = format!("launch-{id}");
                self.handler
                    .supervisor
                    .set_spawn_nonce(module, nonce.clone());
                self.handler
                    .supervisor
                    .set_reserved_nonce(module, nonce.clone());
                self.handler
                    .hello_launch_nonces
                    .lock()
                    .unwrap()
                    .record(connection_id, Some(&nonce));
            }
        }
        (
            RouteCtx {
                connection_id,
                egress,
            },
            rx,
        )
    }

    async fn restore(&self, ctx: &RouteCtx, body: Value) -> Vec<Frame> {
        let op = body["op"].as_str().unwrap();
        let flags = Flags(
            control_flags().0
                | if op == RESTORE_WATCH {
                    FLAG_SUBSCRIPTION
                } else {
                    0
                },
        );
        let request = Frame::build(
            FrameType::Request,
            flags,
            0,
            0,
            1,
            body.to_string().into_bytes(),
        )
        .unwrap();
        self.handler
            .handle_restore_in(ctx, request, op, Some(self.root.to_path_buf()))
            .await
            .unwrap()
    }

    fn confirm(&self) {
        let plan = Plan::from_value(json!({
            "schema": "cortexkit.restore-plan/v1", "here": {"machine_id":"sample-machine"},
            "backup": {"account_id": "01JTESTACCT00000000000000Q", "device": "0d".repeat(16),
                "manifest_id": "sample-backup", "commit_hash": "a".repeat(64), "made_at_ms": 1},
            "modules": [],
        }))
        .unwrap();
        let now = crate::clock::wall_now_ms();
        self.owner
            .edit_restore(|records| records.confirm(&plan, RUN.into(), now, now))
            .unwrap();
    }

    async fn bind_worker(&self, ctx: &RouteCtx) {
        self.owner.restore.new_worker(RUN.into(), SECRET.into());
        let replies = self
            .restore(
                ctx,
                json!(RestoreDriveRequest::new(RUN.into()).with_worker(SECRET.into(), 0)),
            )
            .await;
        assert_eq!(replies[0].header.ty, FrameType::Response);
    }
}

/// One installed module whose data `ck` copies while the module is stopped.
fn installed(module: &str) -> std::collections::BTreeMap<String, restore::InstalledRelease> {
    let rules = manifest::RestoreMember::from_value(&json!({"how":"copy"}), module).unwrap();
    let release = restore::InstalledRelease::Current {
        version: "1.0.0".into(),
        rules: Some(rules),
    };
    [(module.to_owned(), release)].into()
}

fn code(replies: Vec<Frame>, expected: &str) {
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&replies[0].body)
            .unwrap()
            .code,
        expected
    );
}

#[tokio::test]
async fn held_computer_refuses_restore_begin_and_the_next_step_of_a_confirmed_run() {
    use subc_control::machine::{COPIED_COMPUTER, REPLACED_COMPUTER};

    for hold in [COPIED_COMPUTER, REPLACED_COMPUTER] {
        let mut f = Fixture::new();
        let id = crate::machine_id::MachineId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let path = f.root.join(crate::machine_copy::FILE_NAME);
        let original =
            crate::machine_copy::MachineCopy::load(path.clone(), id.clone(), Ok(Some("a")));
        let machine = if hold == COPIED_COMPUTER {
            crate::machine_copy::MachineCopy::load(path, id, Ok(Some("b")))
        } else {
            original.replaced(1, true).unwrap();
            original
        };
        f.handler.supervisor.machine_copy = Some(Arc::new(machine));
        let (direct, _rx) = f.connection(1, None, false);
        code(f.restore(&direct, json!({"op": RESTORE_BEGIN})).await, hold);

        f.confirm();
        f.bind_worker(&direct).await;
        code(
            f.restore(&direct, json!({"op": RESTORE_NEXT, "run": RUN}))
                .await,
            hold,
        );
    }
}

#[tokio::test]
async fn idle_restore_watch_only_reads_after_a_commit() {
    use std::sync::atomic::Ordering::Relaxed;

    async fn snapshot(rx: &mut mpsc::Receiver<OutboundFrame>) -> Value {
        let mut frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.header.ty, FrameType::StreamData);
        let event: Value = serde_json::from_slice(&frame.body).unwrap();
        frame.flushed.take().unwrap().send(()).unwrap();
        assert!(event["status"].get("run").is_none());
        event["status"].clone()
    }

    let f = Fixture::new();
    let (direct, mut frames) = f.connection(1, None, false);
    assert!(f
        .restore(&direct, json!({"op":RESTORE_WATCH}))
        .await
        .is_empty());
    let mut previous = snapshot(&mut frames).await;
    let plan = Plan::from_value(json!({
        "schema":"cortexkit.restore-plan/v1", "here":{"machine_id":"sample-machine"},
        "backup":{"account_id":"01JTESTACCT00000000000000Q", "device":"0d".repeat(16),
            "manifest_id":"sample-backup", "commit_hash":"a".repeat(64), "made_at_ms":1}, "modules":[],
    })).unwrap();
    for (index, run) in [RUN, "rr_0123456789abcdef0123456789abcdee"]
        .into_iter()
        .enumerate()
    {
        let before = f.owner.restore.status_reads.load(Relaxed);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(f.owner.restore.status_reads.load(Relaxed), before);
        let now = crate::clock::wall_now_ms() + index as u64;
        f.owner
            .edit_restore(|records| {
                records.confirm(&plan, run.into(), now, now)?;
                records.stop(run, false, now)?;
                records.dismiss(run, now)?;
                Ok(())
            })
            .unwrap();
        let current = snapshot(&mut frames).await;
        assert_ne!(current, previous);
        assert_eq!(f.owner.restore.status_reads.load(Relaxed), before + 1);
        previous = current;
    }
}

#[tokio::test]
async fn phone_restore_bridge_can_read_status_watch_and_tick_core_todos() {
    let f = Fixture::new();
    f.confirm();
    let (direct, _direct_rx) = f.connection(1, None, false);
    f.bind_worker(&direct).await;
    let add = f.restore(&direct, json!({"op": RESTORE_TODO_ADD, "run":RUN, "rows":[
        {"id":"review-settings", "module":"ck", "code":"review_settings", "group":"settings", "values":{}, "done":false}
    ]})).await;
    assert_eq!(add[0].header.ty, FrameType::Response);

    let (bridge, mut watch_rx) = f.connection(2, Some(PHONE_BRIDGE), true);
    let (other, _other_rx) = f.connection(3, Some("another-module"), true);
    let status = f.restore(&bridge, json!({"op": RESTORE_STATUS})).await;
    assert_eq!(status[0].header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&status[0].body).unwrap();
    assert_eq!(body["todo"]["rows"][0]["done"], false);
    assert!(f
        .restore(&bridge, json!({"op": RESTORE_WATCH}))
        .await
        .is_empty());
    let mut event = tokio::time::timeout(Duration::from_secs(5), watch_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.header.ty, FrameType::StreamData);
    let body: Value = serde_json::from_slice(&event.body).unwrap();
    assert_eq!(body["status"]["run"]["run"], RUN);
    event.flushed.take().unwrap().send(()).unwrap();

    let tick = f
        .restore(
            &bridge,
            json!({"op": RESTORE_TODO, "id":"review-settings", "done":true}),
        )
        .await;
    assert_eq!(tick[0].header.ty, FrameType::Response);
    let status = f.restore(&direct, json!({"op": RESTORE_STATUS})).await;
    let body: Value = serde_json::from_slice(&status[0].body).unwrap();
    assert!(body.get("todo").is_none());
    for request in [json!({"op": RESTORE_STATUS}), json!({"op": RESTORE_WATCH})] {
        code(
            f.restore(&other, request).await,
            "restore_sender_not_allowed",
        );
    }
    // A module can't mark the row of another one, whichever way it names it.
    let by_code = json!({"op": RESTORE_TODO, "run":RUN, "code":"review_settings", "done":false});
    code(f.restore(&other, by_code).await, "run_unknown");
    let by_id = json!({"op": RESTORE_TODO, "id":"review-settings", "done":false});
    let refused = f.restore(&other, by_id).await;
    assert_eq!(refused[0].header.ty, FrameType::Error);
    code(
        f.restore(&bridge, json!({"op": RESTORE_STOP, "run":RUN}))
            .await,
        "restore_sender_not_allowed",
    );
}

#[tokio::test]
async fn restore_prepared_refuses_another_registered_module() {
    let f = Fixture::new();
    let (module, _rx) = f.connection(1, Some("another-module"), true);
    let req = json!({"op": RESTORE_PREPARED, "run":RUN, "module":"another-module",
        "folder":"untrusted-folder", "document_sha256":"a".repeat(64)});
    code(f.restore(&module, req).await, "restore_sender_not_allowed");
}

#[tokio::test]
async fn backup_module_reads_the_plan_without_a_row_for_itself() {
    let f = Fixture::new();
    f.confirm();
    let (backup, _rx) = f.connection(1, Some(BACKUP_MODULE), true);
    let replies = f
        .restore(&backup, json!({"op": RESTORE_RUN, "run":RUN}))
        .await;
    assert_eq!(replies[0].header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(body["plan"]["modules"], json!([]));
    assert_eq!(body["state"], "running");
    let (ordinary, _rx) = f.connection(2, Some("another-module"), false);
    code(
        f.restore(&ordinary, json!({"op": RESTORE_RUN, "run":RUN}))
            .await,
        "not_in_plan",
    );
}

#[tokio::test]
async fn enabled_restore_is_advertised_in_describe_and_hello_capabilities() {
    let f = Fixture::new();
    assert!(f
        .handler
        .module_hello_capabilities(false)
        .iter()
        .any(|cap| cap == RESTORE_RUN_CAPABILITY));
    let (direct, _rx) = f.connection(1, None, false);
    let describe = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        br#"{"op":"server.describe"}"#.to_vec(),
    )
    .unwrap();
    let reply = f
        .handler
        .handle_control_frame(&direct, describe)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&reply[0].body).unwrap();
    assert!(body["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|cap| cap == RESTORE_RUN_CAPABILITY));
    assert!(body["subc_ops"]
        .as_array()
        .unwrap()
        .iter()
        .any(|op| op == RESTORE_SOURCE));
}

#[tokio::test]
async fn held_module_refuses_manual_start_and_route_open_without_retry() {
    let f = Fixture::new();
    f.confirm();
    f.owner
        .edit_restore(|records| records.hold(RUN, &installed("sample-reader"), &BTreeSet::new()))
        .unwrap();
    let (direct, _rx) = f.connection(1, None, false);
    let start = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        br#"{"op":"supervisor.set_enabled","module_id":"sample-reader","enabled":true}"#.to_vec(),
    )
    .unwrap();
    code(
        f.handler
            .handle_control_frame(&direct, start)
            .await
            .unwrap(),
        "restoring",
    );
    let route = json!({"op":"route.open", "target":{"kind":"tool_provider","module_id":"sample-reader"},
        "identity":{"harness":"test","session":"restore-test"}});
    let route = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        2,
        route.to_string().into_bytes(),
    )
    .unwrap();
    let reply = f
        .handler
        .handle_control_frame(&direct, route)
        .await
        .unwrap();
    let error = serde_json::from_slice::<ErrorBody>(&reply[0].body).unwrap();
    assert_eq!(error.code, "target_unavailable");
    assert_eq!(
        crate::causes::tests::without_cause(
            serde_json::to_value(&error).unwrap(),
            "part_coming_back"
        )["detail"],
        json!({"reason":"restoring", "expected_back":false})
    );
    crate::causes::tests::pin("part_coming_back", &serde_json::to_value(&error).unwrap());
}
