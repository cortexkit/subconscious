use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde_json::{json, Value};
use subc_control::{
    PermissionSetupFileIdentity, PermissionSetupInstallId, PermissionSetupProgram,
    PermissionSetupResolveReply,
};
use subc_protocol::{
    manifest::{CapabilityDeclarations, ModuleManifest},
    Flags, ModuleHelloAckBody, ModuleHelloBody, FLAG_SUBSCRIPTION, PROTOCOL_VERSION,
};
use subc_transport::{
    authenticate_client, read_frame, write_frame, ConnectionInfo, SCHEMA_VERSION,
};
use tokio::{
    io::{duplex, AsyncRead, AsyncWrite, DuplexStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

use crate::{
    config_gate::runtime::mark::MarkPublisher,
    control::caller_attestation::ControlMarkPublisher,
    operator_apps::OperatorAppStamp,
    server::{handle_connection_with_origin, ConnectionError, LocalOrigin},
    Registry, Router, ServerAuth,
};

use super::*;

#[cfg(target_os = "macos")]
mod macos;

const WAIT: Duration = Duration::from_secs(8);
const OPS: &[&str] = super::super::SETUP_OPS;

#[derive(Default)]
pub(super) struct Injection {
    revision: AtomicU64,
    verifications: AtomicUsize,
    check: Mutex<Option<(ConnectionId, PauseCheck)>>,
    verify: Mutex<Option<PauseVerify>>,
    installation: Mutex<FakeInstallation>,
}

#[derive(Default)]
enum FakeInstallation {
    #[default]
    Original,
    Replaced,
    Unverified,
}

struct PauseCheck {
    reached: oneshot::Sender<()>,
    resume: oneshot::Receiver<bool>,
}

struct PauseVerify {
    reached: oneshot::Sender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}

impl Injection {
    pub(super) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(super) async fn revalidate(&self, connection: ConnectionId) -> bool {
        let pause = {
            let mut slot = self.check.lock().unwrap();
            if slot.as_ref().is_some_and(|(id, _)| *id == connection) {
                slot.take()
            } else {
                None
            }
        };
        if let Some((_, pause)) = pause {
            let _ = pause.reached.send(());
            return pause.resume.await.unwrap_or(false);
        }
        true
    }

    pub(super) fn verify(
        &self,
        program: PermissionSetupProgram,
    ) -> Option<PermissionSetupResolveReply> {
        self.verifications.fetch_add(1, Ordering::Release);
        let pause = self.verify.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.reached.send(()).unwrap();
            if pause.resume.recv_timeout(WAIT).is_err() {
                return None;
            }
        }
        let install_id = match *self.installation.lock().unwrap() {
            FakeInstallation::Original => "i1",
            FakeInstallation::Replaced => "i2",
            FakeInstallation::Unverified => return None,
        };
        PermissionSetupResolveReply::new(
            PermissionSetupInstallId::new(install_id).unwrap(),
            program,
            format!("/example/bin/{}", program.as_str()).into(),
            "a".repeat(64),
            PermissionSetupFileIdentity {
                device: 12,
                inode: 34,
                mtime_sec: -2,
                mtime_nsec: 3,
                ctime_sec: -4,
                ctime_nsec: 5,
            },
        )
        .ok()
    }

    fn pause_check(
        &self,
        connection: ConnectionId,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<bool>) {
        let (reached, entered) = oneshot::channel();
        let (resume, permit) = oneshot::channel();
        assert!(self
            .check
            .lock()
            .unwrap()
            .replace((
                connection,
                PauseCheck {
                    reached,
                    resume: permit
                }
            ))
            .is_none());
        (entered, resume)
    }

    fn pause_verify(&self) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, entered) = oneshot::channel();
        let (resume, permit) = std::sync::mpsc::channel();
        assert!(self
            .verify
            .lock()
            .unwrap()
            .replace(PauseVerify {
                reached,
                resume: permit
            })
            .is_none());
        (entered, resume)
    }
}

struct Daemon {
    handler: Arc<ControlHandler>,
    router: Arc<Router>,
    next_id: u64,
}

struct Peer<S = DuplexStream> {
    stream: S,
    task: JoinHandle<Result<(), ConnectionError>>,
    id: ConnectionId,
}

impl Daemon {
    fn new(inject: bool) -> Self {
        let mut handler = ControlHandler::new(Arc::new(Registry::default()));
        if inject {
            let mut service = Service::new(31);
            service.test = Some(Injection::default());
            handler.setup = Some(Arc::new(service));
        }
        let handler = Arc::new(handler);
        let router = Arc::new(Router::with_control_handler(handler.clone()));
        Self {
            handler,
            router,
            next_id: 1,
        }
    }

    fn injection(&self) -> &Injection {
        self.handler.setup.as_ref().unwrap().test.as_ref().unwrap()
    }

    async fn connect(&mut self, local: bool, marked: bool) -> Peer {
        let (stream, server) = duplex(512);
        self.connect_on(stream, server, local, marked).await
    }

    async fn connect_on<S>(
        &mut self,
        mut stream: S,
        server: S,
        local: bool,
        marked: bool,
    ) -> Peer<S>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let key = vec![3; 32];
        let daemon_id = [4; 16];
        let origin = if local {
            LocalOrigin::Local
        } else {
            LocalOrigin::Tcp
        };
        let task = tokio::spawn(handle_connection_with_origin(
            server,
            self.router.clone(),
            ServerAuth::new(key.clone(), daemon_id, "setup-test"),
            origin,
        ));
        authenticate_client(
            &mut stream,
            &ConnectionInfo {
                schema: SCHEMA_VERSION,
                wire_version: None,
                endpoints: vec![],
                key,
                daemon_id,
                pid: std::process::id(),
                daemon_ver: "setup-test".into(),
            },
            WAIT,
        )
        .await
        .unwrap();
        let id = ConnectionId::new(self.next_id);
        self.next_id += 1;
        let mut peer = Peer { stream, task, id };
        // The first reply also ensures the authenticated connection has been registered.
        peer.ping(100).await;
        if marked {
            self.handler
                .operator_apps
                .lock()
                .unwrap()
                .insert(id, OperatorAppStamp::fixture("alfonso-desktop", 21));
        }
        peer
    }

    async fn module(&mut self, nonce_proven: bool) -> (Peer, Value, Arc<SpawnAuthorityRecord>) {
        self.module_providing(nonce_proven, 7, &["mail"]).await
    }

    async fn module_providing(
        &mut self,
        nonce_proven: bool,
        spawn: u64,
        features: &[&str],
    ) -> (Peer, Value, Arc<SpawnAuthorityRecord>) {
        let mut peer = self.connect(false, false).await;
        let module = "cerebellum";
        let nonce = "permission-setup-fixture-nonce".to_owned();
        if nonce_proven {
            self.handler
                .supervisor
                .set_reserved_nonce(module, nonce.clone());
        }
        let manifest = ModuleManifest::builder(module, "0.1.0")
            .capabilities(Some(CapabilityDeclarations {
                provides: ["permission-setup/v1", "operator-app/v1"]
                    .into_iter()
                    .map(str::to_owned)
                    .chain(
                        features
                            .iter()
                            .map(|feature| format!("permission-feature-{feature}/v1")),
                    )
                    .collect(),
                requires: vec![],
                must_never_reach: vec![],
            }))
            .build();
        let hello = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: nonce_proven.then_some(nonce),
        };
        peer.send(FrameType::Hello, 1, false, json!(hello)).await;
        let ack = peer.expect(FrameType::HelloAck, 1).await;
        let record = SpawnAuthorityRecord::new("fixture", spawn, module);
        self.handler
            .forwarding
            .bind_target_authority(peer.id, record.clone(), None)
            .unwrap();
        (peer, ack, record)
    }

    fn revoke(&self, connection: ConnectionId) {
        let mut stamps = self.handler.operator_apps.lock().unwrap();
        self.injection().revision.fetch_add(1, Ordering::AcqRel);
        self.handler.setup.as_ref().unwrap().revoke(connection);
        stamps.remove(&connection);
    }

    fn revoke_before_close(&self, connection: ConnectionId) {
        let mut stamps = self.handler.operator_apps.lock().unwrap();
        self.injection().revision.fetch_add(1, Ordering::AcqRel);
        self.handler
            .setup
            .as_ref()
            .unwrap()
            .revoke_before_close(connection);
        stamps.remove(&connection);
        self.handler.forwarding.request_connection_close(
            connection,
            crate::forwarding::CloseReason::new(
                "app_untrusted",
                "The desktop build's trust was removed.",
            ),
        );
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Peer<S> {
    async fn send(&mut self, ty: FrameType, corr: u64, subscription: bool, body: Value) {
        let payload = if matches!(ty, FrameType::Cancel | FrameType::Ping) {
            vec![]
        } else {
            serde_json::to_vec(&body).unwrap()
        };
        self.send_raw(ty, corr, subscription, payload).await;
    }

    async fn send_raw(&mut self, ty: FrameType, corr: u64, subscription: bool, body: Vec<u8>) {
        let flags = Flags(control_flags().0 | if subscription { FLAG_SUBSCRIPTION } else { 0 });
        let frame = Frame::build(ty, flags, 0, 0, corr, body).unwrap();
        timeout(WAIT, write_frame(&mut self.stream, &frame))
            .await
            .unwrap()
            .unwrap();
    }

    async fn read(&mut self) -> Frame {
        timeout(WAIT, read_frame(&mut self.stream))
            .await
            .expect("wire reply timed out")
            .unwrap()
            .expect("open connection")
    }

    async fn expect(&mut self, ty: FrameType, corr: u64) -> Value {
        let frame = self.read().await;
        let header = frame.header;
        assert_eq!(
            (header.channel, header.epoch, header.corr, header.ty),
            (0, 0, corr, ty),
            "unexpected frame on setup connection"
        );
        assert!(!header.flags.is_subscription());
        if ty == FrameType::Pong {
            return Value::Null;
        }
        serde_json::from_slice(&frame.body).unwrap()
    }

    async fn request(&mut self, corr: u64, body: Value) {
        self.send(FrameType::Request, corr, false, body).await;
    }

    async fn ping(&mut self, corr: u64) {
        self.send(FrameType::Ping, corr, false, Value::Null).await;
        self.expect(FrameType::Pong, corr).await;
    }

    async fn error(&mut self, corr: u64, code: &str) {
        let body = self.expect(FrameType::Error, corr).await;
        assert_eq!(body["code"], code);
        assert!(body.get("detail").is_none());
    }

    async fn watch(&mut self, corr: u64) {
        self.send(
            FrameType::Request,
            corr,
            true,
            json!({"op":"permission.setup_watch"}),
        )
        .await;
    }

    async fn close(self) {
        drop(self.stream);
        timeout(WAIT, self.task).await.unwrap().unwrap().unwrap();
    }
}

fn show() -> Value {
    json!({"op":"permission.setup_show","feature":"mail","permissions":["full-disk-access"]})
}
fn inventory() -> Value {
    json!({"op":"permission.setup_inventory"})
}
fn resolve() -> Value {
    json!({"op":"permission.setup_resolve","feature":"mail","permission":"full-disk-access","module_id":"cerebellum","target":{"incarnation":"fixture","spawn":7},"install_id":"i1"})
}
fn empty_watch() -> Value {
    json!({"op":"permission.setup_watch","requests":[]})
}

async fn platform() {
    let mut daemon = Daemon::new(false);
    let (module, ack, _) = daemon.module(false).await;
    let ack: ModuleHelloAckBody = serde_json::from_value(ack).unwrap();
    let mut peer = daemon.connect(true, false).await;
    peer.request(1, json!({"op":"server.describe"})).await;
    let describe = peer.expect(FrameType::Response, 1).await;
    for (index, op) in OPS.iter().enumerate() {
        assert_eq!(
            ack.subc_ops.iter().any(|entry| entry == op),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            describe["subc_ops"]
                .as_array()
                .unwrap()
                .contains(&json!(op)),
            cfg!(target_os = "macos")
        );
        let corr = 10 + index as u64;
        peer.request(corr, json!({"op":op})).await;
        peer.error(
            corr,
            if cfg!(target_os = "macos") {
                DENIED
            } else {
                "unknown_control_op"
            },
        )
        .await;
    }
    peer.close().await;
    module.close().await;
}

async fn transcript() {
    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    let mut tcp = daemon.connect(false, true).await;
    tcp.watch(1).await;
    tcp.error(1, DENIED).await;
    module.request(2, show()).await;
    module.error(2, DENIED).await;
    let publisher = ControlMarkPublisher((*daemon.handler).clone());
    assert!(publisher.activate(&record));
    let mut desktop = daemon.connect(true, true).await;
    desktop
        .request(3, json!({"op":"permission.setup_watch"}))
        .await;
    desktop.error(3, INVALID).await;

    desktop.watch(4).await;
    assert_eq!(desktop.expect(FrameType::Push, 4).await, empty_watch());
    desktop.watch(5).await;
    desktop.error(5, BUSY).await;
    desktop.request(6, show()).await;
    desktop.error(6, DENIED).await;
    module.request(7, inventory()).await;
    module.error(7, DENIED).await;
    module.send_raw(FrameType::Request, 8, false, br#"{"op":"permission.setup_show","op":"permission.setup_show","feature":"mail","permissions":["full-disk-access"]}"#.to_vec()).await;
    module.error(8, INVALID).await;

    module.request(9, show()).await;
    let id = module.expect(FrameType::Response, 9).await["request_id"].clone();
    let snapshot = desktop.expect(FrameType::Push, 4).await;
    assert_eq!(snapshot["op"], "permission.setup_watch");
    assert_eq!(snapshot["requests"].as_array().unwrap().len(), 1);
    let remaining = snapshot["requests"][0]["remaining_ms"].as_u64().unwrap();
    assert!((1..=300_000).contains(&remaining));
    assert_eq!(
        snapshot,
        json!({"op":"permission.setup_watch","requests":[{"request_id":id,"module_id":"cerebellum","target":{"incarnation":"fixture","spawn":7},"feature":"mail","permissions":["full-disk-access"],"remaining_ms":remaining}]})
    );
    module
        .request(
            10,
            json!({"op":"permission.setup_withdraw","request_id":id}),
        )
        .await;
    assert_eq!(
        module.expect(FrameType::Response, 10).await,
        json!({"op":"permission.setup_withdraw"})
    );
    assert_eq!(desktop.expect(FrameType::Push, 4).await, empty_watch());

    desktop.request(11, inventory()).await;
    assert_eq!(
        desktop.expect(FrameType::Response, 11).await,
        json!({"op":"permission.setup_inventory","modules":[{"module_id":"cerebellum","target":{"incarnation":"fixture","spawn":7},"rows":[{"feature":"mail","permission":"full-disk-access","program":"ck-cerebellum-fda","install_id":"i1"}]}]})
    );
    desktop.request(12, resolve()).await;
    let resolution = desktop.expect(FrameType::Response, 12).await;
    assert_eq!(resolution["install_id"], "i1");
    assert_eq!(resolution["mtime_sec"], -2);
    assert_eq!(resolution["ctime_sec"], -4);
    desktop.send_raw(FrameType::Request, 13, false, br#"{"op":"permission.setup_resolve","feature":"mail","permission":"full-disk-access","module_id":"cerebellum","target":{"incarnation":"fixture","spawn":7,"spawn":7},"install_id":"i1"}"#.to_vec()).await;
    desktop.error(13, INVALID).await;

    desktop.send(FrameType::Cancel, 4, false, Value::Null).await;
    desktop.ping(14).await;
    module.request(15, show()).await;
    module.error(15, "desktop_unavailable").await;
    desktop.watch(16).await;
    assert_eq!(desktop.expect(FrameType::Push, 16).await, empty_watch());
    daemon.revoke(desktop.id);
    desktop.error(16, DENIED).await;
    desktop.ping(17).await;
    module.request(18, show()).await;
    module.error(18, "desktop_unavailable").await;
    desktop.close().await;
    module.close().await;
    tcp.close().await;
}

async fn initial_admission() {
    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));
    let mut pending_watch = daemon.connect(true, true).await;
    let (watch_entered, finish_watch) = daemon.injection().pause_check(pending_watch.id);
    pending_watch.watch(1).await;
    timeout(WAIT, watch_entered).await.unwrap().unwrap();
    let mut pending_read = daemon.connect(true, true).await;
    let (read_entered, finish_read) = daemon.injection().pause_check(pending_read.id);
    pending_read.request(1, inventory()).await;
    timeout(WAIT, read_entered).await.unwrap().unwrap();

    module.request(1, show()).await;
    module.error(1, "desktop_unavailable").await;
    assert_eq!(daemon.injection().verifications.load(Ordering::Acquire), 0);

    // Fill both lanes with authorized callers while the initial checks are
    // suspended. The last authorized caller must still get the last slot.
    let mut watchers = Vec::new();
    for _ in 0..16 {
        let mut desktop = daemon.connect(true, true).await;
        desktop.watch(1).await;
        assert_eq!(desktop.expect(FrameType::Push, 1).await, empty_watch());
        watchers.push(desktop);
    }
    let mut authorized = daemon.connect(true, true).await;
    authorized.watch(1).await;
    authorized.error(1, BUSY).await;
    let mut verifiers = Vec::new();
    for corr in 2..=5 {
        let (entered, finish) = daemon.injection().pause_verify();
        authorized.request(corr, inventory()).await;
        timeout(WAIT, entered).await.unwrap().unwrap();
        verifiers.push((corr, finish));
    }
    authorized.request(6, inventory()).await;
    authorized.error(6, BUSY).await;

    finish_watch.send(false).unwrap();
    finish_read.send(false).unwrap();
    pending_watch.error(1, DENIED).await;
    pending_read.error(1, DENIED).await;
    assert_eq!(daemon.injection().verifications.load(Ordering::Acquire), 4);
    for (corr, finish) in verifiers {
        finish.send(()).unwrap();
        authorized.expect(FrameType::Response, corr).await;
    }
    pending_watch.close().await;
    pending_read.close().await;
    authorized.close().await;
    for desktop in watchers {
        desktop.close().await;
    }
    module.close().await;
}

async fn trust_fences() {
    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    let publisher = ControlMarkPublisher((*daemon.handler).clone());
    assert!(publisher.activate(&record));
    let mut desktop = daemon.connect(true, true).await;

    desktop.watch(4).await;
    assert_eq!(desktop.expect(FrameType::Push, 4).await, empty_watch());
    let (read_entered, finish_read) = daemon.injection().pause_verify();
    desktop.request(5, inventory()).await;
    timeout(WAIT, read_entered).await.unwrap().unwrap();
    let (writer_entered, finish_writer_check) = daemon.injection().pause_check(desktop.id);
    module.request(6, show()).await;
    let request_id = module.expect(FrameType::Response, 6).await["request_id"].clone();
    timeout(WAIT, writer_entered).await.unwrap().unwrap();
    daemon.revoke(desktop.id);
    let _ = finish_writer_check.send(true);
    finish_read.send(()).unwrap();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let frame = desktop.read().await;
        assert_eq!(
            (frame.header.channel, frame.header.ty),
            (0, FrameType::Error)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap()["code"],
            DENIED
        );
        seen.push(frame.header.corr);
    }
    seen.sort_unstable();
    assert_eq!(seen, [4, 5]);
    desktop.ping(7).await;
    module.request(8, show()).await;
    module.error(8, "desktop_unavailable").await;

    let mut returning = daemon.connect(true, true).await;
    returning.watch(9).await;
    assert_eq!(
        returning.expect(FrameType::Push, 9).await["requests"][0]["request_id"],
        request_id
    );
    publisher.lower(&record);
    assert_eq!(returning.expect(FrameType::Push, 9).await, empty_watch());
    module.request(10, show()).await;
    module.error(10, DENIED).await;
    returning.close().await;
    desktop.close().await;
    module.close().await;
}

async fn staged_upgrade_correlation() {
    use subc_control::upgrade_in_place::{UPGRADE_BUSY, UPGRADE_IN_PLACE_UNSUPPORTED};

    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));
    let mut desktop = daemon.connect(true, true).await;
    let prepare = json!({"op":ops::DAEMON_PREPARE_UPGRADE,"executable_sha256":"a".repeat(64)});

    desktop.watch(1).await;
    assert_eq!(desktop.expect(FrameType::Push, 1).await, empty_watch());
    // The watch answers under correlation 1 until it ends, so no upgrade
    // approval may be delivered under it.
    desktop.request(1, prepare.clone()).await;
    let refused = desktop.expect(FrameType::Error, 1).await;
    assert_eq!(refused["code"], UPGRADE_BUSY);
    assert_eq!(refused["detail"], json!({"reason":"correlation"}));

    // The refusal leaves the watch running, and CANCEL still reaches it.
    module.request(2, show()).await;
    let request_id = module.expect(FrameType::Response, 2).await["request_id"].clone();
    assert_eq!(
        desktop.expect(FrameType::Push, 1).await["requests"][0]["request_id"],
        request_id
    );
    desktop.send(FrameType::Cancel, 1, false, Value::Null).await;
    desktop.ping(3).await;
    module.request(4, show()).await;
    module.error(4, "desktop_unavailable").await;

    // The correlation is free again once the watch's task has ended.
    timeout(WAIT, async {
        loop {
            desktop.request(1, prepare.clone()).await;
            let reply = desktop.expect(FrameType::Error, 1).await;
            if reply["code"] == UPGRADE_IN_PLACE_UNSUPPORTED {
                break;
            }
            assert_eq!(reply["code"], UPGRADE_BUSY);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the ended watch releases its correlation");
    desktop.close().await;
    module.close().await;
}

async fn blocked_writer() {
    use tokio::io::AsyncReadExt;

    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));
    let mut desktop = daemon.connect(true, true).await;
    let mut fast = daemon.connect(true, true).await;
    desktop.watch(1).await;
    fast.watch(2).await;
    assert_eq!(desktop.expect(FrameType::Push, 1).await, empty_watch());
    assert_eq!(fast.expect(FrameType::Push, 2).await, empty_watch());

    desktop.request(3, json!({"op":"server.describe"})).await;
    // Take only the first byte. The ordinary description is larger than the
    // duplex buffer and keeps the writer from granting the watch's next turn.
    let first = timeout(WAIT, desktop.stream.read_u8())
        .await
        .unwrap()
        .unwrap();
    module.request(4, show()).await;
    let id = module.expect(FrameType::Response, 4).await["request_id"].clone();
    assert_eq!(
        fast.expect(FrameType::Push, 2).await["requests"][0]["request_id"],
        id
    );
    module
        .request(5, json!({"op":"permission.setup_withdraw","request_id":id}))
        .await;
    module.expect(FrameType::Response, 5).await;
    assert_eq!(fast.expect(FrameType::Push, 2).await, empty_watch());
    let mut reader = std::io::Cursor::new([first]).chain(&mut desktop.stream);
    let description = timeout(WAIT, read_frame(&mut reader))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(description.header.corr, 3);
    assert!(description.body.len() > 512);
    assert_eq!(desktop.expect(FrameType::Push, 1).await, empty_watch());

    let (entered, release) = daemon.injection().pause_check(desktop.id);
    module.request(6, show()).await;
    module.expect(FrameType::Response, 6).await;
    timeout(WAIT, entered).await.unwrap().unwrap();
    desktop.send(FrameType::Cancel, 1, false, Value::Null).await;
    desktop.ping(7).await;
    assert!(
        release.send(true).is_err(),
        "cancellation released the held writer turn"
    );
    desktop.close().await;
    fast.close().await;
    module.close().await;
}

async fn forced_close() {
    use tokio::io::AsyncReadExt;

    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));
    for blocked in [false, true] {
        let mut desktop = daemon.connect(true, true).await;
        desktop.watch(1).await;
        assert_eq!(desktop.expect(FrameType::Push, 1).await, empty_watch());
        let prefix = if blocked {
            desktop.request(2, json!({"op":"server.describe"})).await;
            vec![timeout(WAIT, desktop.stream.read_u8())
                .await
                .unwrap()
                .unwrap()]
        } else {
            Vec::new()
        };
        // A pending update cannot pass the revocation after the preceding
        // write drains. The close remains independent of that blocked writer.
        if blocked {
            module.request(3, show()).await;
            module.expect(FrameType::Response, 3).await;
        }
        daemon.revoke_before_close(desktop.id);
        module.request(4, show()).await;
        module.error(4, "desktop_unavailable").await;
        let mut reader = std::io::Cursor::new(prefix).chain(&mut desktop.stream);
        if blocked {
            let description = timeout(WAIT, read_frame(&mut reader))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(description.header.corr, 2);
        }
        let terminal = timeout(WAIT, read_frame(&mut reader))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                terminal.header.channel,
                terminal.header.corr,
                terminal.header.ty
            ),
            (0, 1, FrameType::Error)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&terminal.body).unwrap()["code"],
            DENIED
        );
        assert!(timeout(WAIT, read_frame(&mut reader))
            .await
            .unwrap()
            .unwrap()
            .is_none());
        desktop.close().await;
    }
    module.close().await;
}

async fn lane() {
    let mut daemon = Daemon::new(true);
    let (mut module, _, record) = daemon.module(true).await;
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));
    let mut desktop = daemon.connect(true, true).await;
    desktop.watch(20).await;
    assert_eq!(desktop.expect(FrameType::Push, 20).await, empty_watch());
    let mut resume = Vec::new();
    for corr in 1..=4 {
        let (entered, finish) = daemon.injection().pause_verify();
        desktop.request(corr, inventory()).await;
        timeout(WAIT, entered).await.unwrap().unwrap();
        resume.push(finish);
    }
    desktop.request(5, resolve()).await;
    desktop.error(5, BUSY).await;
    desktop.send(FrameType::Cancel, 1, false, Value::Null).await;
    desktop.request(6, inventory()).await;
    desktop.error(6, BUSY).await;

    // Both readers and watch publication continue while every verification slot is held.
    module.request(21, show()).await;
    let request_id = module.expect(FrameType::Response, 21).await["request_id"].clone();
    assert_eq!(
        desktop.expect(FrameType::Push, 20).await["requests"][0]["request_id"],
        request_id
    );
    module
        .request(
            22,
            json!({"op":"permission.setup_withdraw","request_id":request_id}),
        )
        .await;
    module.expect(FrameType::Response, 22).await;
    assert_eq!(desktop.expect(FrameType::Push, 20).await, empty_watch());
    module.request(23, show()).await;
    module.expect(FrameType::Response, 23).await;
    desktop.expect(FrameType::Push, 20).await;
    daemon
        .handler
        .setup
        .as_ref()
        .unwrap()
        .lock()
        .requests
        .expire(monotonic_now() + Duration::from_secs(300));
    assert_eq!(desktop.expect(FrameType::Push, 20).await, empty_watch());
    for (index, finish) in resume.into_iter().enumerate() {
        finish.send(()).unwrap();
        if index != 0 {
            desktop.expect(FrameType::Response, index as u64 + 1).await;
        }
    }
    desktop.ping(7).await;
    desktop.close().await;
    module.close().await;
}

async fn inventory_waits() {
    // Nothing is registered or supervised: the answer comes at once.
    let mut daemon = Daemon::new(true);
    let mut desktop = daemon.connect(true, true).await;
    let empty = json!({"op":"permission.setup_inventory","modules":[]});
    let asked = tokio::time::Instant::now();
    desktop.request(1, inventory()).await;
    assert_eq!(desktop.expect(FrameType::Response, 1).await, empty);
    assert!(
        asked.elapsed() < Duration::from_millis(900),
        "nothing to wait for"
    );

    // The restarted module is back but not recognised yet: the answer waits.
    let (module, _, record) = daemon.module(true).await;
    desktop.request(2, inventory()).await;
    desktop.ping(3).await;
    assert!(ControlMarkPublisher((*daemon.handler).clone()).activate(&record));
    let reply = desktop.expect(FrameType::Response, 2).await;
    assert_eq!(reply["modules"][0]["module_id"], "cerebellum");
    module.close().await;

    // A module that is never recognised doesn't hold the answer for good.
    let (module, _, _) = daemon.module_providing(true, 8, &["mail"]).await;
    desktop.request(4, inventory()).await;
    assert_eq!(desktop.expect(FrameType::Response, 4).await, empty);

    // The person can leave the page meanwhile.
    desktop.request(5, inventory()).await;
    desktop.send(FrameType::Cancel, 5, false, Value::Null).await;
    desktop.ping(6).await;
    desktop.close().await;
    module.close().await;
}

async fn resolution() {
    let mut daemon = Daemon::new(true);
    let (module, _, record) = daemon
        .module_providing(true, 7, &["mail", "calendar"])
        .await;
    let publisher = ControlMarkPublisher((*daemon.handler).clone());
    assert!(publisher.activate(&record));
    let mut desktop = daemon.connect(true, true).await;
    desktop.request(1, inventory()).await;
    let before = desktop.expect(FrameType::Response, 1).await;
    let rows = before["modules"][0]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["feature"], "calendar");
    assert_eq!(rows[1]["feature"], "mail");
    assert_eq!(rows[1]["install_id"], "i1");

    let mut undeclared = resolve();
    undeclared["feature"] = json!("messages");
    desktop.request(2, undeclared.clone()).await;
    desktop.error(2, INVALID).await;
    undeclared["target"]["spawn"] = json!(6);
    desktop.request(3, undeclared).await;
    desktop.error(3, "target_changed").await;

    *daemon.injection().installation.lock().unwrap() = FakeInstallation::Unverified;
    desktop.request(4, resolve()).await;
    desktop.error(4, "installation_unverified").await;
    desktop.request(5, inventory()).await;
    let mut expected = before.clone();
    for row in expected["modules"][0]["rows"].as_array_mut().unwrap() {
        row["install_id"] = Value::Null;
    }
    assert_eq!(desktop.expect(FrameType::Response, 5).await, expected);

    *daemon.injection().installation.lock().unwrap() = FakeInstallation::Replaced;
    desktop.request(6, resolve()).await;
    desktop.error(6, "target_changed").await;
    desktop.request(7, inventory()).await;
    assert_eq!(
        desktop.expect(FrameType::Response, 7).await["modules"][0]["rows"][1]["install_id"],
        "i2"
    );

    let mut fresh = resolve();
    fresh["install_id"] = json!("i2");
    let (entered, finish) = daemon.injection().pause_verify();
    desktop.request(8, fresh).await;
    timeout(WAIT, entered).await.unwrap().unwrap();
    module.close().await;
    let (replacement, _, replacement_record) =
        daemon.module_providing(true, 8, &["calendar"]).await;
    assert!(publisher.activate(&replacement_record));
    finish.send(()).unwrap();
    desktop.error(8, "target_changed").await;
    desktop.request(9, inventory()).await;
    let latest = desktop.expect(FrameType::Response, 9).await;
    assert_eq!(latest["modules"][0]["target"]["spawn"], 8);
    assert_eq!(latest["modules"][0]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(latest["modules"][0]["rows"][0]["feature"], "calendar");

    let (entered, finish) = daemon.injection().pause_verify();
    desktop.request(10, inventory()).await;
    timeout(WAIT, entered).await.unwrap().unwrap();
    desktop.close().await;
    assert_eq!(
        daemon
            .handler
            .setup
            .as_ref()
            .unwrap()
            .verification
            .available_permits(),
        3
    );
    finish.send(()).unwrap();
    replacement.close().await;
}

const CASE_ENV: &str = "SUBC_TEST_PERMISSION_SETUP_CASE";

#[tokio::test]
#[ignore = "started by the permission setup tests with isolated XDG directories"]
async fn isolated_child() {
    match std::env::var(CASE_ENV).unwrap().as_str() {
        "platform" => platform().await,
        "transcript" => transcript().await,
        "initial_admission" => initial_admission().await,
        "trust" => trust_fences().await,
        "writer" => blocked_writer().await,
        "staged_upgrade" => staged_upgrade_correlation().await,
        "forced_close" => forced_close().await,
        "lane" => lane().await,
        "resolution" => resolution().await,
        "inventory_waits" => inventory_waits().await,
        #[cfg(target_os = "macos")]
        "macos" => macos::watch_inventory_and_resolve().await,
        _ => panic!("unknown permission setup fixture"),
    }
}

fn isolated(case: &str) {
    let root = cortexkit_test_support::ScratchDir::new("permission-setup-daemon");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    for dir in [
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "HOME",
        "USERPROFILE",
    ] {
        let path = root.join(dir);
        std::fs::create_dir(&path).unwrap();
        command.env(dir, path);
    }
    let child = format!(
        "{}::isolated_child",
        module_path!().split_once("::").unwrap().1
    );
    let output = command
        .args(["--ignored", "--exact", &child, "--nocapture"])
        .env(CASE_ENV, case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "setup case {case}:\n{stdout}{stderr}"
    );
}

#[test]
fn platform_advertisement_and_dispatch() {
    isolated("platform");
}

#[test]
fn raw_control_transcript() {
    isolated("transcript");
}

#[test]
fn initial_authorization_preserves_watch_and_verification_capacity() {
    isolated("initial_admission");
}

#[cfg(target_os = "macos")]
#[test]
fn macos_watch_inventory_and_resolve() {
    isolated("macos");
}

#[test]
fn async_admission_and_revocation_fences() {
    isolated("trust");
}

#[test]
fn blocked_writer_coalesces_and_cancel_releases_turn() {
    isolated("writer");
}

#[test]
fn staged_upgrade_cannot_reuse_a_live_watch_correlation() {
    isolated("staged_upgrade");
}

#[test]
fn forced_revocation_enqueues_one_terminal_before_close() {
    isolated("forced_close");
}

#[test]
fn verification_slots_follow_blocking_work_after_cancel() {
    isolated("lane");
}

#[test]
fn resolution_refuses_unverified_replaced_and_retired_installations() {
    isolated("resolution");
}

#[test]
fn inventory_waits_for_a_module_that_just_restarted() {
    isolated("inventory_waits");
}
