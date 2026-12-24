use super::*;
use crate::{
    control::{upgrade_in_place::prepare_image::PrepareBoot, ActivityRequestPause},
    operator_confirm::staged_upgrade::Clock,
    read_frame,
    server::{config_test_connection_loop, config_test_staged_connection_loop},
    supervise::handover::HexBytes,
    write_frame, Router,
};
use cortexkit_test_support::ScratchDir;
use std::time::Duration;
use subc_control::{upgrade_in_place::UPGRADE_EXECUTABLE_MISMATCH, DaemonPrepareUpgradeReply};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

mod commit_tests;
mod delivery_tests;

const WAIT: Duration = Duration::from_secs(10);
const D: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const A: &str = "11111111111111111111111111111111";

#[derive(Clone)]
pub(in crate::control) struct PrepareHook(mpsc::UnboundedSender<Probe>);

struct Probe {
    ticket: Reservation,
    commands: mpsc::UnboundedSender<Action>,
    stopped: oneshot::Receiver<()>,
}

enum Action {
    Register(
        oneshot::Sender<()>,
        oneshot::Sender<()>,
        oneshot::Sender<()>,
    ),
    Recheck(oneshot::Sender<()>),
    Approve(Clock, u64),
}

struct SignalOnDrop(Option<oneshot::Sender<()>>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        if let Some(signal) = self.0.take() {
            let _ = signal.send(());
        }
    }
}

impl PrepareHook {
    pub(super) async fn prepare(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        task: &PrepareTask,
    ) -> Result<(), RouterError> {
        let (commands, mut actions) = mpsc::unbounded_channel();
        let (stop, stopped) = oneshot::channel();
        self.0
            .send(Probe {
                ticket: task.0.clone(),
                commands,
                stopped,
            })
            .unwrap();
        let _stop = SignalOnDrop(Some(stop));
        let (mut local, mut paired) = (SignalOnDrop(None), SignalOnDrop(None));
        while let Some(action) = actions.recv().await {
            match action {
                Action::Register(entered, local_prompt, paired_review) => {
                    local.0 = Some(local_prompt);
                    paired.0 = Some(paired_review);
                    entered.send(()).unwrap();
                }
                Action::Recheck(rechecking) => {
                    drop(local.0.take());
                    drop(paired.0.take());
                    rechecking.send(()).unwrap();
                }
                Action::Approve(clock, expires) => {
                    return task.deliver(ctx, &frame, reviewed(expires), clock).await;
                }
            }
        }
        Ok(())
    }
}

fn boot() -> PrepareBoot {
    PrepareBoot::for_test("fixture-startup-path".into(), HexBytes([3; 32]))
}

fn reviewed(expires: u64) -> review::ReviewedPrepare {
    review::ReviewedPrepare {
        request: DaemonPrepareUpgradeRequest::new(D).unwrap(),
        boot: boot(),
        expires_at_monotonic_ns: expires,
        unasked: false,
    }
}

fn unexpired_review() -> review::ReviewedPrepare {
    reviewed(Clock::default().now().unwrap() + 300_000_000_000)
}

struct Wire {
    client: tokio::io::DuplexStream,
    reader: tokio::task::JoinHandle<Result<(), crate::server::ConnectionError>>,
}

impl Wire {
    async fn send(&mut self, frame: Frame) {
        timeout(WAIT, write_frame(&mut self.client, &frame))
            .await
            .unwrap()
            .unwrap();
    }

    async fn recv(&mut self, corr: u64, ty: FrameType) -> Frame {
        let got = timeout(WAIT, read_frame(&mut self.client))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            (got.header.channel, got.header.corr, got.header.ty),
            (0, corr, ty),
            "{}",
            String::from_utf8_lossy(&got.body)
        );
        got
    }

    async fn code(&mut self, corr: u64, code: &str) -> ErrorBody {
        let error: ErrorBody =
            serde_json::from_slice(&self.recv(corr, FrameType::Error).await.body).unwrap();
        assert_eq!(error.code, code, "{error:?}");
        error
    }

    async fn assert_spent(&mut self, corr: u64, id: &str, digest: &str) {
        self.send(request(
            corr,
            DaemonCommitUpgradeRequest::new(id, digest).unwrap(),
        ))
        .await;
        let body = self.code(corr, UPGRADE_NOT_PREPARED).await;
        assert_eq!(body.detail.unwrap(), serde_json::json!({"attempt_id": id}));
    }

    async fn cancel(&mut self, corr: u64) {
        self.send(frame(FrameType::Cancel, corr, Vec::new())).await;
    }

    async fn barrier(&mut self) {
        self.send(frame(FrameType::Ping, 1000, Vec::new())).await;
        self.recv(1000, FrameType::Pong).await;
    }

    async fn close(self) {
        drop(self.client);
        timeout(WAIT, self.reader).await.unwrap().unwrap().unwrap();
    }
}

fn frame(ty: FrameType, corr: u64, body: Vec<u8>) -> Frame {
    Frame::build(ty, super::super::control_flags(), 0, 0, corr, body).unwrap()
}

fn request(corr: u64, body: impl serde::Serialize) -> Frame {
    frame(FrameType::Request, corr, serde_json::to_vec(&body).unwrap())
}

fn prepare(corr: u64) -> Frame {
    request(corr, DaemonPrepareUpgradeRequest::new(D).unwrap())
}

fn commit(corr: u64) -> Frame {
    commit_for(corr, A)
}

fn commit_for(corr: u64, id: &str) -> Frame {
    request(corr, DaemonCommitUpgradeRequest::new(id, D).unwrap())
}

fn watch(corr: u64) -> Frame {
    request(corr, serde_json::json!({"op":"updates.watch"}))
}

fn activity(corr: u64) -> Frame {
    request(corr, serde_json::json!({"op":"activity.subscribe"}))
}

fn legacy(corr: u64) -> Frame {
    request(
        corr,
        serde_json::json!({"op":"daemon.upgrade_in_place", "executable_sha256":D}),
    )
}

struct Rig {
    wire: Wire,
    router: Arc<Router>,
    handler: Arc<ControlHandler>,
    id: crate::ConnectionId,
    probes: mpsc::UnboundedReceiver<Probe>,
}

impl Rig {
    fn new(handler: ControlHandler) -> Self {
        Self::with_capacity(handler, 64 * 1024)
    }

    fn with_capacity(mut handler: ControlHandler, capacity: usize) -> Self {
        let (hook, probes) = mpsc::unbounded_channel();
        handler.staged_prepare_test_hook = Some(PrepareHook(hook));
        let handler = Arc::new(handler);
        let router = Arc::new(Router::with_control_handler(handler.clone()));
        let (id, client, reader) = config_test_staged_connection_loop(router.clone(), capacity);
        Self {
            wire: Wire { client, reader },
            router,
            handler,
            id,
            probes,
        }
    }

    async fn prepare(&mut self, corr: u64) -> Probe {
        self.wire.send(prepare(corr)).await;
        timeout(WAIT, self.probes.recv()).await.unwrap().unwrap()
    }
}

fn control() -> ControlHandler {
    ControlHandler::new(Arc::new(crate::Registry::default()))
}

impl Probe {
    async fn stop(self) {
        timeout(WAIT, self.stopped).await.unwrap().unwrap();
    }

    async fn approve(&self, wire: &mut Wire, corr: u64) -> String {
        let expires = unexpired_review().expires_at_monotonic_ns;
        self.commands
            .send(Action::Approve(Clock::default(), expires))
            .unwrap();
        let frame = wire.recv(corr, FrameType::Response).await;
        let grant = serde_json::from_slice::<DaemonPrepareUpgradeReply>(&frame.body).unwrap();
        assert_eq!(grant.executable_sha256(), D);
        assert_eq!(grant.expires_at_monotonic_ns(), expires);
        grant.attempt_id().to_owned()
    }
}

#[tokio::test]
async fn activity_reservation_collides_in_both_ingress_orders() {
    let root = ScratchDir::new("staged-activity");
    let mut rig = Rig::new(control().with_activity_ledger(root.path(), "test".into()));
    let pause = Arc::new(ActivityRequestPause {
        connection: rig.id,
        started: Default::default(),
        cancelled: Default::default(),
        cleanup_started: Default::default(),
        cancelled_after_cleanup: Default::default(),
    });
    *rig.handler.activity_request_pause.lock().unwrap() = Some(pause.clone());

    rig.wire.send(activity(1)).await;
    timeout(WAIT, pause.started.notified()).await.unwrap();
    rig.wire.send(prepare(1)).await;
    rig.wire.code(1, UPGRADE_BUSY).await;
    rig.wire.cancel(1).await;
    rig.wire.recv(1, FrameType::StreamEnd).await;
    rig.wire.barrier().await;
    assert!(rig.probes.try_recv().is_err());

    let owner = rig.prepare(2).await;
    rig.wire.send(activity(2)).await;
    rig.wire.code(2, UPGRADE_BUSY).await;
    rig.wire.cancel(2).await;
    owner.stop().await;
    rig.wire.barrier().await;
    rig.wire.close().await;
}

#[tokio::test]
async fn installed_watch_collides_in_both_orders_without_changing_ordinary_duplicates() {
    let mut rig = Rig::new(control());
    rig.wire.send(watch(1)).await;
    rig.wire.recv(1, FrameType::StreamData).await;
    rig.wire.send(watch(1)).await;
    rig.wire.code(1, "duplicate_subscription").await;
    rig.wire.send(prepare(1)).await;
    rig.wire.code(1, UPGRADE_BUSY).await;
    assert!(rig.probes.try_recv().is_err());
    rig.wire.cancel(1).await;
    rig.wire.cancel(1).await;
    rig.wire.code(1, "unknown_subscription").await;

    let owner = rig.prepare(2).await;
    let id = owner.approve(&mut rig.wire, 2).await;
    rig.wire.send(watch(2)).await;
    rig.wire.code(2, UPGRADE_BUSY).await;
    rig.wire.send(watch(3)).await;
    rig.wire.recv(3, FrameType::StreamData).await;
    rig.wire.cancel(3).await;
    rig.wire.cancel(3).await;
    rig.wire.code(3, "unknown_subscription").await;
    rig.wire.send(commit_for(4, &id)).await;
    rig.wire.code(4, UPGRADE_IN_PLACE_UNSUPPORTED).await;
    owner.stop().await;
    rig.wire.close().await;
}

#[tokio::test]
async fn detached_upgrade_collides_until_handoff_in_both_orders() {
    use crate::{
        control::upgrade_in_place::{BootImage, Runtime},
        operator_confirm::{OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult},
        supervise::handover::{HexBytes, LockRole},
    };
    struct Presence;
    impl OperatorProvider for Presence {
        fn prompt(
            &self,
            _: &str,
            _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
        ) -> ProviderResult {
            ProviderResult::Approved
        }
    }
    let root = ScratchDir::new("staged-detached");
    let path = root.path().join("executable");
    std::fs::write(&path, b"not the candidate digest").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let boot = BootImage::capture(
        path,
        Arc::new(file),
        "test".into(),
        None,
        Some(HexBytes([1; 32])),
        &Default::default(),
    )
    .await;
    let run =
        crate::run_dir_lock::RunDirLock::acquire(&root.path().join("live-children.json")).unwrap();
    let mut handler = control();
    let supervisor =
        crate::supervise::Supervisor::new(handler.registry.clone(), Default::default());
    let runtime = Arc::new(Runtime::for_settings_cutover_test(
        boot,
        &[LockRole::RunDir],
        run,
        supervisor.retained_children(),
    ));
    handler.upgrade = Some(runtime.clone());
    handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(Presence), OperatorLimits::default());
    let mut rig = Rig::new(handler);

    let (entered, reached) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    runtime.pause_candidate_refusal_for_test((entered, release));
    rig.wire.send(legacy(1)).await;
    timeout(WAIT, reached).await.unwrap().unwrap();
    rig.wire.send(prepare(1)).await;
    rig.wire.code(1, UPGRADE_BUSY).await;
    assert!(rig.probes.try_recv().is_err());
    resume.send(()).unwrap();
    rig.wire.code(1, UPGRADE_EXECUTABLE_MISMATCH).await;
    runtime.wait_for_idle().await;

    let owner = rig.prepare(1).await;
    rig.wire.send(legacy(1)).await;
    rig.wire.code(1, UPGRADE_BUSY).await;
    owner.approve(&mut rig.wire, 1).await;
    rig.wire.cancel(1).await;
    owner.stop().await;
    rig.wire.barrier().await;
    rig.wire.close().await;
}

#[tokio::test]
async fn cancellation_precedes_registration_and_late_callbacks_cannot_touch_a_successor() {
    let mut rig = Rig::new(control());
    let old = rig.prepare(1).await;
    rig.wire.send(prepare(2)).await;
    rig.wire.code(2, UPGRADE_BUSY).await;
    rig.wire.cancel(1).await;
    let late = old.ticket.clone();
    old.stop().await;
    rig.wire.barrier().await;

    let successor = rig.prepare(1).await;
    // Both tasks have crossed their ingress barriers. Release the old callback
    // only after the new task owns the reused correlation.
    let (release, callback) = oneshot::channel();
    let late = tokio::spawn(async move {
        callback.await.unwrap();
        assert!(late.approve(unexpired_review(), Clock::default()).is_err());
    });
    release.send(()).unwrap();
    timeout(WAIT, late).await.unwrap().unwrap();
    successor.approve(&mut rig.wire, 1).await;
    rig.wire.send(prepare(3)).await;
    rig.wire.code(3, UPGRADE_BUSY).await;
    rig.wire.cancel(1).await;
    successor.stop().await;
    rig.wire.send(commit(4)).await;
    rig.wire.code(4, UPGRADE_NOT_PREPARED).await;
    rig.wire.close().await;
}

#[tokio::test]
async fn cancellation_drops_review_and_recheck_before_any_approval() {
    let mut rig = Rig::new(control());
    for (corr, recheck) in [(1, false), (2, true)] {
        let task = rig.prepare(corr).await;
        let (entered, reviewing) = oneshot::channel();
        let (local, local_withdrawn) = oneshot::channel();
        let (paired, paired_withdrawn) = oneshot::channel();
        task.commands
            .send(Action::Register(entered, local, paired))
            .unwrap();
        timeout(WAIT, reviewing).await.unwrap().unwrap();
        if recheck {
            let (entered, rechecking) = oneshot::channel();
            task.commands.send(Action::Recheck(entered)).unwrap();
            timeout(WAIT, rechecking).await.unwrap().unwrap();
        }
        rig.wire.cancel(corr).await;
        task.stop().await;
        assert_eq!(
            timeout(WAIT, local_withdrawn).await.unwrap().is_ok(),
            !recheck
        );
        assert_eq!(
            timeout(WAIT, paired_withdrawn).await.unwrap().is_ok(),
            !recheck
        );
        rig.wire.barrier().await;
    }
    rig.wire.close().await;
}

#[tokio::test]
async fn commit_consumes_before_validation_collision_and_admission() {
    let mut rig = Rig::new(control());
    for malformed in [
        br#"{"op":"daemon.commit_upgrade","attempt_id":12}"#.as_slice(),
        br#"{"op":"server.describe","op":"daemon.commit_upgrade"}"#.as_slice(),
    ] {
        let task = rig.prepare(1).await;
        let id = task.approve(&mut rig.wire, 1).await;
        rig.wire
            .send(frame(FrameType::Request, 2, malformed.to_vec()))
            .await;
        rig.wire.code(2, "invalid_control_body").await;
        task.stop().await;
        rig.wire.assert_spent(3, &id, D).await;
    }

    let task = rig.prepare(1).await;
    let id = task.approve(&mut rig.wire, 1).await;
    rig.wire.send(commit_for(1, &id)).await;
    let error = rig.wire.code(1, UPGRADE_BUSY).await;
    assert_eq!(error.detail.unwrap()["attempt_id"], id);
    task.stop().await;
    rig.wire.assert_spent(4, &id, D).await;

    let task = rig.prepare(1).await;
    let id = task.approve(&mut rig.wire, 1).await;
    use super::super::upgrade_in_place::Admission;
    rig.router
        .forwarding()
        .set_upgrade_admission(Admission::Fenced);
    rig.wire.send(commit_for(5, &id)).await;
    let error = rig.wire.code(5, UPGRADE_BUSY).await;
    assert_eq!(
        error.detail.unwrap(),
        serde_json::json!({"reason":"upgrade", "attempt_id": id})
    );
    task.stop().await;
    rig.router
        .forwarding()
        .set_upgrade_admission(Admission::Open);
    rig.wire.assert_spent(6, &id, D).await;
    rig.wire.close().await;
}

#[tokio::test]
async fn unidentifiable_and_foreign_commits_cannot_consume_the_grant() {
    let mut rig = Rig::new(control());
    let task = rig.prepare(1).await;
    let id = task.approve(&mut rig.wire, 1).await;
    rig.wire
        .send(request(
            2,
            serde_json::json!({"commit":{"op":"daemon.commit_upgrade"}}),
        ))
        .await;
    rig.wire.recv(2, FrameType::Error).await;
    let (_, client, reader) = config_test_connection_loop(rig.router.clone());
    let mut foreign = Wire { client, reader };
    foreign
        .send(request(
            1,
            serde_json::json!({"op":"daemon.commit_upgrade"}),
        ))
        .await;
    foreign.code(1, "invalid_control_body").await;
    foreign.send(commit_for(2, &id)).await;
    assert_eq!(
        foreign.code(2, UPGRADE_NOT_PREPARED).await.detail.unwrap()["attempt_id"],
        id
    );
    foreign.close().await;
    rig.wire.send(commit_for(3, &id)).await;
    rig.wire.code(3, UPGRADE_IN_PLACE_UNSUPPORTED).await;
    task.stop().await;
    rig.wire.close().await;
}

#[tokio::test]
async fn goodbye_role_change_and_disconnect_revoke_instead_of_restoring_authority() {
    let mut rig = Rig::new(control());
    let goodbye = || frame(FrameType::Goodbye, 2, Vec::new());
    let task = rig.prepare(1).await;
    rig.wire.send(goodbye()).await;
    task.stop().await;
    rig.wire.barrier().await;

    let task = rig.prepare(1).await;
    task.approve(&mut rig.wire, 1).await;
    rig.wire
        .send(super::super::tests::hello_frame(
            "staged-module",
            subc_protocol::PROTOCOL_VERSION,
            3,
        ))
        .await;
    rig.wire.recv(3, FrameType::HelloAck).await;
    task.stop().await;
    rig.wire.send(prepare(4)).await;
    rig.wire.code(4, "unsupported_control_frame").await;
    rig.wire.send(commit(5)).await;
    rig.wire.code(5, "unsupported_control_frame").await;
    assert!(
        rig.probes.try_recv().is_err(),
        "module reached prepare review"
    );
    rig.wire.send(goodbye()).await;
    rig.wire.send(commit(6)).await;
    rig.wire.code(6, UPGRADE_NOT_PREPARED).await;

    let task = rig.prepare(1).await;
    rig.wire.close().await;
    task.stop().await;
}

#[tokio::test]
async fn cutover_revokes_before_the_reader_acknowledges_the_freeze() {
    use super::super::upgrade_in_place::Admission;

    let mut rig = Rig::new(control());
    let task = rig.prepare(1).await;
    task.approve(&mut rig.wire, 1).await;
    let cutover = rig.router.forwarding().freeze_upgrade_readers();
    let mut pending = cutover.subscribe();
    timeout(WAIT, pending.wait_for(|count| *count == 0))
        .await
        .unwrap()
        .unwrap();
    assert!(*task.ticket.revoked.borrow());
    task.stop().await;
    rig.router
        .forwarding()
        .set_upgrade_admission(Admission::Open);
    rig.wire.send(commit(2)).await;
    rig.wire.code(2, UPGRADE_NOT_PREPARED).await;
    rig.wire.close().await;
}

#[test]
fn dropping_an_unpolled_prepare_releases_the_slot() {
    let ownership = Ownership::default();
    let task = ownership.start_prepare(1).unwrap();
    let late = task.0.clone();
    drop(task);
    let next = ownership.start_prepare(1).unwrap();
    assert!(*late.revoked.borrow());
    assert!(late.approve(unexpired_review(), Clock::default()).is_err());
    assert!(next.0.approve(unexpired_review(), Clock::default()).is_ok());
}

#[test]
fn terminal_fence_revokes_and_prevents_reopening_the_slot() {
    let ownership = Ownership::default();
    let task = ownership.start_prepare(1).unwrap();
    ownership.close();
    assert!(*task.0.revoked.borrow());
    assert!(ownership.start_prepare(2).is_err());
    drop(task);
    ownership.revoke();
    assert!(ownership.start_prepare(2).is_err());
}
