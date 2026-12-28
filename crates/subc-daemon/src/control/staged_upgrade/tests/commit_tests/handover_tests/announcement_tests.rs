//! Restart announcements (`daemon.shutdown_intent`) and upgrades, on a daemon
//! with an approved settings generation that waits for a restart.

use super::*;
use crate::{
    config_gate::{
        capture::{ConfigCapturer, OfflineProjectRegistry},
        runtime::RuntimeOwner,
    },
    config_store::{
        CommitKind, ConfigStore, DeliverySnapshotData, HistoryEntry, RestartIntent, StoreRoot,
        TestStoreKey,
    },
};
use subc_protocol::config::{ConfigLayer, ConfigLayerSnapshot};

const ACTIVE: u64 = 1;
const WAITING: u64 = 2;
const ANNOUNCED: Option<RestartIntent> = Some(RestartIntent {
    generation: WAITING,
    attempted: false,
});

struct Rig {
    service: Service,
    owner: Arc<RuntimeOwner>,
    key: TestStoreKey,
    corr: u64,
}

fn open(root: &std::path::Path, key: &TestStoreKey) -> ConfigStore {
    ConfigStore::open_sealed_for_tests(
        StoreRoot::from_service_definition(root.to_path_buf()).unwrap(),
        key.clone(),
    )
}

/// The port is read only at startup, so another one waits for a restart.
fn approve(store: &mut ConfigStore, kind: CommitKind, port: u16) {
    let entry = HistoryEntry {
        generation: subc_config::Generation::new(
            0,
            subc_config::ApprovalChannel::OsPrompt,
            subc_config::raw_digest(b"approved-plan"),
            subc_config::InputVector::default(),
            subc_config::Changeset::new(),
        ),
        kind,
        approval_id: "approval".into(),
        outcome: "approved".into(),
        tuples: Default::default(),
        project_outcomes: Default::default(),
        configuration: Default::default(),
        delivery: Some(
            DeliverySnapshotData {
                daemon: Some(ConfigLayerSnapshot::file(
                    "subc",
                    ConfigLayer::User,
                    "/approved/subc.jsonc",
                    Some(format!(r#"{{"version":1,"port":{port},"modules":{{}}}}"#).into_bytes()),
                )),
                ..Default::default()
            }
            .into(),
        ),
    };
    store
        .commit_generation(
            entry,
            crate::config_store::Snapshot::default(),
            crate::config_store::Snapshot::default(),
            1,
        )
        .unwrap();
}

impl Rig {
    async fn new() -> Self {
        Self::booted(|_| {}).await
    }

    async fn booted(before_boot: impl FnOnce(&mut ConfigStore)) -> Self {
        let key = TestStoreKey::default();
        let mut opened = None;
        let service = Service::with_control(false, |root| {
            let store_root = root.join("store");
            fs::create_dir(&store_root).unwrap();
            let mut store = open(&store_root, &key);
            approve(&mut store, CommitKind::Stamp, 41001);
            approve(&mut store, CommitKind::Approved, 41002);
            before_boot(&mut store);
            let owner = Arc::new(RuntimeOwner::new(
                "announcement-test".into(),
                store,
                ConfigCapturer {
                    fleet: Default::default(),
                    daemon_path: root.join("subc.jsonc"),
                    config_home: root.to_owned(),
                    projects: Arc::new(OfflineProjectRegistry),
                },
            ));
            opened = Some(owner.clone());
            control().with_config_runtime(owner)
        })
        .await;
        Self {
            service,
            owner: opened.unwrap(),
            key,
            corr: 0,
        }
    }

    fn next(&mut self) -> u64 {
        self.corr += 1;
        self.corr
    }

    async fn announce(&mut self) {
        let corr = self.next();
        self.service
            .wire
            .send(request(
                corr,
                json!({"op": "daemon.shutdown_intent", "intent": "restart"}),
            ))
            .await;
        self.service.wire.recv(corr, FrameType::Response).await;
    }

    fn skip(&self, seconds: u64) {
        self.service
            .handler
            .supervisor
            .skip_restart_announcement_time_for_test(Duration::from_secs(seconds));
    }

    fn record(&self) -> Option<RestartIntent> {
        self.owner.recorded_daemon_restart_for_test()
    }

    async fn upgrade(&mut self) -> u64 {
        let corr = self.next();
        self.service
            .wire
            .send(request(
                corr,
                json!({
                    "op": "daemon.upgrade_in_place",
                    "executable_sha256": self.service.digest,
                }),
            ))
            .await;
        corr
    }

    /// Both ways to ask for an upgrade give the same refusal. A staged prepare
    /// asks nobody.
    async fn assert_refused(&mut self) {
        let prompts = self.service.presence.prompts.load(Ordering::SeqCst);
        let corr = self.next();
        self.service.send_prepare(corr).await;
        self.assert_busy(corr).await;
        assert_eq!(
            self.service.presence.prompts.load(Ordering::SeqCst),
            prompts
        );
        let corr = self.upgrade().await;
        self.assert_busy(corr).await;
    }

    async fn assert_busy(&mut self, corr: u64) {
        let mut detail = self
            .service
            .wire
            .code(corr, UPGRADE_BUSY)
            .await
            .detail
            .unwrap();
        detail.as_object_mut().unwrap().remove("attempt_id");
        assert_eq!(detail, json!({"reason": "shutdown"}));
    }

    /// The upgrade got as far as replacing the running image, which the test
    /// runtime refuses. The old daemon goes on.
    async fn assert_reached_exec(&mut self, corr: u64) {
        self.service.wire.recv(corr, FrameType::Response).await;
        timeout(WAIT, self.service.runtime.wait_for_idle())
            .await
            .unwrap();
        assert_eq!(self.last_upgrade()["stage"], "handover_write");
        // The attempt closed every connection before the exec.
        let router = Arc::new(Router::with_control_handler(self.service.handler.clone()));
        let (_, client, reader) = config_test_connection_loop(router);
        self.service.wire = Wire { client, reader };
    }

    /// The report of an attempt that began to stop modules, else null.
    fn last_upgrade(&self) -> Value {
        let mut counters = serde_json::Map::new();
        self.service.runtime.describe(&mut counters);
        counters.remove("last_upgrade").unwrap_or_default()
    }

    /// The generation an image started now would boot. The choice writes to
    /// the store, so it runs on the store as the service left it, and the
    /// service must not use its own store afterwards.
    fn boot(&self) -> u64 {
        open(&self.service.root.path().join("store"), &self.key)
            .select_boot_generation()
            .unwrap()
    }
}

#[tokio::test]
async fn an_open_announcement_refuses_an_upgrade_and_keeps_its_record() {
    let mut rig = Rig::new().await;
    rig.announce().await;
    assert_eq!(rig.record(), ANNOUNCED);
    rig.skip(119);
    rig.assert_refused().await;
    assert_eq!(rig.record(), ANNOUNCED);
    assert_eq!(rig.boot(), WAITING, "the announced restart still works");
}

#[tokio::test]
async fn an_upgrade_after_a_lapsed_announcement_boots_the_active_generation() {
    let mut rig = Rig::new().await;
    rig.announce().await;
    rig.skip(120);

    let prepared = rig.next();
    rig.service.send_prepare(prepared).await;
    let id = rig.service.approval(prepared).await;
    assert_eq!(rig.record(), ANNOUNCED, "preparing changes nothing");
    rig.service.place();
    let corr = rig.next();
    rig.service.commit(corr, &id).await;
    rig.assert_reached_exec(corr).await;
    assert_eq!(rig.record(), None);
    assert_eq!(rig.boot(), ACTIVE);
}

#[tokio::test]
async fn a_restart_after_a_failed_upgrade_boots_the_waiting_generation() {
    let mut rig = Rig::new().await;
    rig.announce().await;
    rig.skip(120);
    rig.service.place();
    let corr = rig.upgrade().await;
    rig.assert_reached_exec(corr).await;
    assert_eq!(rig.record(), None);

    // The old daemon goes on, so nothing was put back. A real restart
    // announces itself, and that names the generation again.
    rig.announce().await;
    assert_eq!(rig.record(), ANNOUNCED);
    rig.assert_refused().await;
    assert_eq!(rig.boot(), WAITING);
}

#[tokio::test]
async fn repeated_announcements_stop_refusing_an_upgrade_after_ten_minutes() {
    let mut rig = Rig::new().await;
    for _ in 0..10 {
        rig.announce().await;
        rig.assert_refused().await;
        rig.skip(60);
    }
    rig.announce().await;
    assert_eq!(rig.record(), ANNOUNCED);
    rig.service.place();
    let corr = rig.upgrade().await;
    rig.assert_reached_exec(corr).await;
    assert_eq!(rig.boot(), ACTIVE);
}

#[tokio::test]
async fn a_restart_already_attempted_still_refuses_an_upgrade() {
    let mut rig = Rig::booted(|store| {
        store.assign_daemon_restart().unwrap();
        assert_eq!(store.select_boot_generation().unwrap(), WAITING);
    })
    .await;
    let attempted = rig.record();
    assert!(attempted.unwrap().attempted);
    rig.skip(3_600);
    rig.assert_refused().await;
    assert_eq!(rig.record(), attempted);
}

/// Pauses an upgrade after its approval and the check of the candidate, just
/// before it withdraws the record, and runs `meanwhile` there.
async fn upgrade_interrupted_by(rig: &mut Rig, meanwhile: impl FnOnce(&Rig)) {
    rig.announce().await;
    rig.skip(120);
    rig.service.place();
    let (entered, reached) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    rig.service
        .runtime
        .pause_restart_withdrawal_for_test((entered, release));
    let corr = rig.upgrade().await;
    timeout(WAIT, reached).await.unwrap().unwrap();
    meanwhile(rig);
    resume.send(()).unwrap();
    rig.assert_busy(corr).await;
    timeout(WAIT, rig.service.runtime.wait_for_idle())
        .await
        .unwrap();
    assert_eq!(rig.last_upgrade(), Value::Null, "nothing was stopped");
    assert!(!rig.service.handler.supervisor.upgrade_active());
}

#[tokio::test]
async fn an_announcement_before_the_withdrawal_refuses_the_upgrade() {
    let mut rig = Rig::new().await;
    upgrade_interrupted_by(&mut rig, |rig| {
        rig.service.handler.supervisor.announce_daemon_restart();
    })
    .await;
    assert_eq!(rig.record(), ANNOUNCED);
    rig.assert_refused().await;
    assert_eq!(rig.boot(), WAITING);
}

#[tokio::test]
async fn a_failed_withdrawal_refuses_the_upgrade_before_anything_stops() {
    let mut rig = Rig::new().await;
    let store = rig.service.root.path().join("store");
    let before = files(&store);
    upgrade_interrupted_by(&mut rig, |rig| {
        rig.key
            .fail_load(Some(subc_os::config_keychain::KeychainError::Unavailable));
    })
    .await;
    assert_eq!(files(&store).len(), before.len());
    rig.key.fail_load(None);
    assert_eq!(rig.boot(), WAITING);
}

fn files(root: &std::path::Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}
