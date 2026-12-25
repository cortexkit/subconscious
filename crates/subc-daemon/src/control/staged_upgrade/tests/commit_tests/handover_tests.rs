mod announcement_tests;

use super::*;
use crate::{
    control::{
        upgrade_in_place::{BootImage, Runtime},
        AsyncTestPause,
    },
    operator_confirm::{OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult},
    supervise::{handover::LockRole, Supervisor},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
use subc_control::upgrade_in_place::UPGRADE_FAILED;

const RUNNING: &[u8] = b"original executable";

#[derive(Default)]
struct Presence {
    prompts: AtomicUsize,
    pause: Mutex<Option<AsyncTestPause>>,
}

impl OperatorProvider for Presence {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        let pause = self.pause.lock().unwrap().take();
        if let Some((entered, release)) = pause {
            entered.send(()).unwrap();
            release.blocking_recv().unwrap();
        }
        ProviderResult::Approved
    }
}

struct Service {
    root: ScratchDir,
    supervisor: Option<Supervisor>,
    runtime: Arc<Runtime>,
    handler: Arc<ControlHandler>,
    presence: Arc<Presence>,
    wire: Wire,
    startup: PathBuf,
    candidate: PathBuf,
    digest: String,
}

impl Service {
    async fn new(fail_before_receipt: bool) -> Self {
        Self::with_control(fail_before_receipt, |_| control()).await
    }

    async fn with_control(
        fail_before_receipt: bool,
        control: impl FnOnce(&std::path::Path) -> ControlHandler,
    ) -> Self {
        let root = ScratchDir::new("staged-commit");
        let startup = root.path().join("executable");
        let candidate = root.path().join("candidate");
        let helper = cortexkit_test_support::cargo_profile_bin("ck-subc-under-test");
        fs::copy(helper, &candidate).unwrap();
        let mut digest = Sha256::new();
        std::io::copy(&mut fs::File::open(&candidate).unwrap(), &mut digest).unwrap();
        let digest = format!("{:x}", digest.finalize());
        fs::write(&startup, RUNNING).unwrap();
        let boot = BootImage::capture(
            startup.clone(),
            Arc::new(fs::File::open(&startup).unwrap()),
            "running".into(),
            None,
            Some(HexBytes(Sha256::digest(RUNNING).into())),
            &Default::default(),
        )
        .await
        .with_fixture_probe(root.path().join("unexpected-exec"));
        let mut handler = control(root.path());
        let supervisor = Supervisor::new(handler.registry.clone(), Default::default())
            .with_handle(handler.supervisor.clone());
        let run = crate::run_dir_lock::RunDirLock::acquire(&root.path().join("live-children.json"))
            .unwrap();
        let mut runtime = Runtime::for_settings_cutover_test(
            boot,
            &[LockRole::RunDir],
            run,
            supervisor.retained_children(),
        );
        if fail_before_receipt {
            // Connecting to an absent fixture socket fails before the receipt.
            runtime = runtime.with_freeze_gate_for_test(root.path().join("no-socket"));
        }
        let runtime = Arc::new(runtime);
        handler.upgrade = Some(runtime.clone());
        let presence = Arc::new(Presence::default());
        handler
            .forwarding
            .operator_confirms()
            .configure(presence.clone(), OperatorLimits::default());
        let handler = Arc::new(handler);
        let router = Arc::new(Router::with_control_handler(handler.clone()));
        let (_, client, reader) = config_test_connection_loop(router);
        Self {
            root,
            supervisor: Some(supervisor),
            runtime,
            handler,
            presence,
            wire: Wire { client, reader },
            startup,
            candidate,
            digest,
        }
    }

    async fn send_prepare(&mut self, corr: u64) {
        self.wire
            .send(request(
                corr,
                DaemonPrepareUpgradeRequest::new(&self.digest).unwrap(),
            ))
            .await;
    }

    async fn approval(&mut self, corr: u64) -> String {
        let frame = self.wire.recv(corr, FrameType::Response).await;
        let approval: DaemonPrepareUpgradeReply = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(approval.executable_sha256(), self.digest);
        approval.attempt_id().to_owned()
    }

    async fn commit(&mut self, corr: u64, id: &str) {
        self.wire
            .send(request(
                corr,
                DaemonCommitUpgradeRequest::new(id, &self.digest).unwrap(),
            ))
            .await;
    }

    fn place(&self) {
        fs::rename(&self.candidate, &self.startup).unwrap();
    }

    async fn assert_handover_failed(&self, id: &str) {
        timeout(WAIT, self.runtime.wait_for_idle()).await.unwrap();
        let mut counters = serde_json::Map::new();
        self.runtime.describe(&mut counters);
        let report = &counters["last_upgrade"];
        assert_eq!(report["attempt_id"], id);
        assert_eq!(report["outcome"], "failed");
        assert_eq!(report["stage"], "handover_write");
        assert!(!self.root.path().join("unexpected-exec").exists());
        assert!(!self.handler.forwarding.upgrade_admission.phase().fenced());
        assert!(!self.handler.supervisor.upgrade_active());
    }
}

#[derive(Clone, Copy)]
enum UnusableApproval {
    WrongAttemptId,
    WrongDigest,
    Expired,
}

fn different_hex(original: &str) -> String {
    let mut different = original.to_owned();
    different.replace_range(..1, if original.starts_with('0') { "1" } else { "0" });
    different
}

async fn assert_unusable_approval(case: UnusableApproval) {
    let mut service = Service::new(true).await;
    let runs = service.runtime.subscribe_to_upgrade_runs_for_test();
    service.send_prepare(1).await;
    let approved_id = service.approval(1).await;
    let approved_digest = service.digest.clone();
    service.place();
    let (id, digest) = match case {
        UnusableApproval::WrongAttemptId => (different_hex(&approved_id), approved_digest.clone()),
        UnusableApproval::WrongDigest => (approved_id.clone(), different_hex(&approved_digest)),
        UnusableApproval::Expired => {
            // Advance the already installed grant's timer without waiting for
            // the host clock or pausing the operator and file-check tasks.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(300)).await;
            tokio::time::resume();
            (approved_id.clone(), approved_digest.clone())
        }
    };
    service.wire.assert_spent(2, &id, &digest).await;
    service
        .wire
        .assert_spent(3, &approved_id, &approved_digest)
        .await;
    // The watch version changes even if an incorrectly admitted run has
    // already completed and the current value is back to idle.
    assert!(
        !runs.has_changed().unwrap(),
        "commit started an upgrade run"
    );
    assert_eq!(service.presence.prompts.load(Ordering::SeqCst), 1);
    service.wire.close().await;
}

#[tokio::test]
async fn real_runtime_rejects_wrong_attempt_id_and_exact_replay() {
    assert_unusable_approval(UnusableApproval::WrongAttemptId).await;
}

#[tokio::test]
async fn real_runtime_rejects_wrong_digest_and_exact_replay() {
    assert_unusable_approval(UnusableApproval::WrongDigest).await;
}

#[tokio::test]
async fn real_runtime_rejects_expired_approval_and_exact_replay() {
    assert_unusable_approval(UnusableApproval::Expired).await;
}

#[tokio::test]
async fn review_time_blocker_and_candidate_mismatch_each_spend_authority() {
    let mut service = Service::new(false).await;
    let (entered, reviewing) = oneshot::channel();
    let (allow, decision) = oneshot::channel();
    *service.presence.pause.lock().unwrap() = Some((entered, decision));
    service.send_prepare(1).await;
    timeout(WAIT, reviewing).await.unwrap().unwrap();
    let settings = service.handler.upgrade_settings_guard().unwrap().unwrap();
    allow.send(()).unwrap();
    // Work that began while the person was deciding refuses the approval, so
    // no file is ever replaced for it.
    assert_eq!(
        service.wire.code(1, UPGRADE_BUSY).await.detail.unwrap(),
        json!({"reason": "settings"})
    );
    drop(settings);

    service.send_prepare(1).await;
    let id = service.approval(1).await;
    let settings = service.handler.upgrade_settings_guard().unwrap().unwrap();
    service.commit(2, &id).await;
    assert_eq!(
        service.wire.code(2, UPGRADE_BUSY).await.detail.unwrap(),
        json!({
            "reason": "settings", "attempt_id": id,
        })
    );
    drop(settings);
    service.wire.assert_spent(3, &id, &service.digest).await;

    service.send_prepare(4).await;
    let fresh = service.approval(4).await;
    assert_ne!(fresh, id);
    // The legacy request must review separately and cannot spend this grant.
    service
        .wire
        .send(request(
            5,
            json!({
                "op": "daemon.upgrade_in_place", "executable_sha256": service.digest,
            }),
        ))
        .await;
    assert!(service
        .wire
        .code(5, UPGRADE_EXECUTABLE_MISMATCH)
        .await
        .detail
        .is_none());
    timeout(WAIT, service.runtime.wait_for_idle())
        .await
        .unwrap();

    let (entered, reached) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    service
        .runtime
        .pause_candidate_refusal_for_test((entered, release));
    service.commit(6, &fresh).await;
    timeout(WAIT, reached).await.unwrap().unwrap();
    service.send_prepare(6).await;
    service.wire.code(6, UPGRADE_BUSY).await;
    service
        .wire
        .send(request(6, json!({"op":"server.describe"})))
        .await;
    service.wire.code(6, UPGRADE_BUSY).await;
    service.commit(6, &fresh).await;
    assert_eq!(
        service.wire.code(6, UPGRADE_BUSY).await.detail.unwrap(),
        json!({
            "reason": "correlation", "attempt_id": fresh,
        })
    );
    resume.send(()).unwrap();
    assert_eq!(
        service
            .wire
            .code(6, UPGRADE_EXECUTABLE_MISMATCH)
            .await
            .detail
            .unwrap(),
        json!({
            "attempt_id": fresh,
        })
    );
    assert_eq!(fs::read(&service.startup).unwrap(), RUNNING);
    assert_eq!(service.presence.prompts.load(Ordering::SeqCst), 4);
    service.place();
    service.wire.assert_spent(7, &fresh, &service.digest).await;
    service.wire.close().await;
}

#[tokio::test]
async fn prepared_id_is_used_for_receipt_and_handover_failure() {
    for fail_before_receipt in [false, true] {
        let mut service = Service::new(fail_before_receipt).await;
        service.send_prepare(1).await;
        let id = service.approval(1).await;
        service.place();
        service.commit(2, &id).await;
        if fail_before_receipt {
            let detail = service.wire.code(2, UPGRADE_FAILED).await.detail.unwrap();
            assert_eq!(
                detail,
                json!({
                    "attempt_id": id, "stage": "handover_write", "announced": [],
                    "restarted": [], "stop_failed": [], "restart_failed": [],
                })
            );
            service.wire.assert_spent(3, &id, &service.digest).await;
        } else {
            let receipt = service.wire.recv(2, FrameType::Response).await;
            let body: Value = serde_json::from_slice(&receipt.body).unwrap();
            assert_eq!(body["outcome"], "exec_started");
            assert_eq!(body["attempt_id"], id);
            assert_eq!(
                body["expected"],
                json!({"core_version":"1.2.3", "build_git_sha":null})
            );
            for field in ["carried", "restarting"] {
                assert_eq!(body[field], json!([]));
            }
            for field in [
                "refusals_tracked",
                "refusals_unconfirmed",
                "unacknowledged_connections",
                "unacknowledged_tasks",
            ] {
                assert_eq!(body[field], 0);
            }
            assert_eq!(body["settled_in_time"], true);
        }
        service.assert_handover_failed(&id).await;
        assert_eq!(service.presence.prompts.load(Ordering::SeqCst), 1);
        service.wire.close().await;
    }
}

/// The next service image reads the manifests from disk, so a change that still
/// waits is written before the handover.
#[tokio::test]
async fn an_upgrade_writes_the_catalog_manifests_before_the_handover() {
    use crate::{registry::CatalogLifecycle, supervise::ModuleState};
    use subc_control::ModuleProtocol;

    let mut service = Service::new(false).await;
    let store = service.root.path().join("catalog-manifests.json");
    let (records, writer) =
        crate::catalog_manifest_store::open_with_delay(store.clone(), Duration::MAX).await;
    let registry = service.handler.registry.clone();
    registry
        .set_catalog_store(
            records,
            writer,
            [("notes".to_owned(), ModuleProtocol::Subc)].into_iter(),
        )
        .unwrap();
    registry
        .catalog_install(
            "notes",
            ModuleProtocol::Subc,
            CatalogLifecycle {
                state: ModuleState::Stopped,
                enabled: true,
                draining_to_replace: false,
            },
        )
        .unwrap();
    let connection = crate::ConnectionId::new(77);
    registry
        .register_with_control_ops(
            subc_protocol::manifest::ModuleManifest::builder("notes", "0.2.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            connection,
            vec![],
        )
        .unwrap();
    registry.deregister_connection(connection).unwrap();
    assert!(!store.exists());

    service.send_prepare(1).await;
    let id = service.approval(1).await;
    service.place();
    service.commit(2, &id).await;
    service.wire.recv(2, FrameType::Response).await;
    service.assert_handover_failed(&id).await;
    let file: Value = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
    assert_eq!(
        file["modules"]["notes"]["declaration"]["manifest"]["module_version"],
        "0.2.0"
    );
    service.wire.close().await;
}

/// Something that refuses an upgrade, for as long as the returned value lives.
type Block = fn(&mut Service) -> Box<dyn std::any::Any>;

fn blockers() -> [(&'static str, Block); 7] {
    [
        ("shutdown", |service| {
            // This one can't be taken back, so its cases run on new services.
            service.handler.daemon_shutdown.set_for_test();
            Box::new(())
        }),
        ("shutdown", |service| {
            service.handler.supervisor.announce_daemon_restart();
            Box::new(())
        }),
        ("settings", |service| {
            Box::new(service.handler.upgrade_settings_guard().unwrap().unwrap())
        }),
        ("upgrade", |service| {
            Box::new(service.handler.supervisor.begin_upgrade().unwrap())
        }),
        ("module_lifecycle", |service| {
            let operation = service.handler.supervisor.operation_lock();
            Box::new(operation.try_lock_owned().unwrap())
        }),
        ("retained_children", |service| {
            // Without the list of children, none can be shown to be gone.
            drop(service.supervisor.take());
            Box::new(())
        }),
        // Two at once report the same one in the same order at both steps.
        ("settings", |service| {
            let operation = service.handler.supervisor.operation_lock();
            Box::new((
                service.handler.upgrade_settings_guard().unwrap().unwrap(),
                operation.try_lock_owned().unwrap(),
            ))
        }),
    ]
}

#[tokio::test]
async fn whatever_would_refuse_the_commit_refuses_the_prepare_first() {
    for (reason, block) in blockers() {
        let refused = |error: ErrorBody| {
            let mut detail = error.detail.unwrap();
            detail.as_object_mut().unwrap().remove("attempt_id");
            assert_eq!(detail, json!({"reason": reason}));
        };

        // Already blocked: nobody is asked.
        let mut service = Service::new(false).await;
        let blocked = block(&mut service);
        service.send_prepare(1).await;
        refused(service.wire.code(1, UPGRADE_BUSY).await);
        assert_eq!(service.presence.prompts.load(Ordering::SeqCst), 0);
        drop(blocked);
        service.wire.close().await;

        // Blocked while the person decides: the approval isn't issued.
        let mut service = Service::new(false).await;
        let (entered, reviewing) = oneshot::channel();
        let (allow, decision) = oneshot::channel();
        *service.presence.pause.lock().unwrap() = Some((entered, decision));
        service.send_prepare(1).await;
        timeout(WAIT, reviewing).await.unwrap().unwrap();
        let blocked = block(&mut service);
        allow.send(()).unwrap();
        refused(service.wire.code(1, UPGRADE_BUSY).await);
        drop(blocked);
        service.wire.close().await;

        // Blocked only after the approval: the commit gives the same answer.
        let mut service = Service::new(false).await;
        service.send_prepare(1).await;
        let id = service.approval(1).await;
        let blocked = block(&mut service);
        service.commit(2, &id).await;
        refused(service.wire.code(2, UPGRADE_BUSY).await);
        assert_eq!(fs::read(&service.startup).unwrap(), RUNNING);
        drop(blocked);
        service.wire.close().await;
    }
}

#[tokio::test]
async fn checking_for_blockers_keeps_nothing_locked() {
    let service = Service::new(false).await;
    for _ in 0..2 {
        assert!(service.runtime.blocker(&service.handler).is_none());
        assert!(!service.handler.supervisor.upgrade_active());
        drop(service.handler.upgrade_settings_guard().unwrap().unwrap());
        let operation = service.handler.supervisor.operation_lock();
        drop(operation.try_lock_owned().unwrap());
    }
    drop(service.handler.supervisor.begin_upgrade().unwrap());
}
