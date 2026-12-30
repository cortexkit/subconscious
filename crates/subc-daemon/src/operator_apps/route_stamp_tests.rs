use super::*;
use crate::control::tests::{hello_frame, hello_via_sink, route_bind_ack, route_ctx};
use crate::operator_apps::{dev_builds, TestOperatorAppPolicy, COMPILED_APP, MACOS_REQUIREMENT};
use crate::peer_identity_lane::{CheckPoint, PeerIdentityLane};
use crate::router::{
    test_log::{captured_logs, log_capture},
    OutboundFrame,
};
use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Condvar;
use std::task::Poll;
use std::time::{Duration, Instant};
use subc_os::local_peer::{
    check_dev_app_bundle,
    fixture::{SignedAppFixture, SignedPeerFixture},
};
use tokio::sync::Semaphore;

const CONNECTION: ConnectionId = ConnectionId::new(73);
const IDENTIFIER: &str = "io.cortexkit.fixture.route-stamp";

struct Fixture {
    handler: ControlHandler,
    lane: Arc<PeerIdentityLane>,
    checks: Arc<AtomicUsize>,
    caps: CapabilityDeclarations,
    bundle: SignedAppFixture,
    _socket: std::os::unix::net::UnixStream,
    _process: SignedPeerFixture,
    _root: cortexkit_test_support::ScratchDir,
}

impl Fixture {
    fn new() -> Self {
        Self::with_check_probe(false, |_| {})
    }

    fn with_check_probe(dev: bool, probe: impl Fn(CheckPoint) + Send + Sync + 'static) -> Self {
        let identifier = if dev {
            dev_builds::IDENTIFIER
        } else {
            IDENTIFIER
        };
        Self::with_app(identifier, dev, false, probe)
    }

    fn with_app(
        identifier: &str,
        trusted: bool,
        compiled_requirement: bool,
        probe: impl Fn(CheckPoint) + Send + Sync + 'static,
    ) -> Self {
        Self::with_prepared_app(identifier, trusted, compiled_requirement, probe, |_| {})
    }

    fn with_prepared_app(
        identifier: &str,
        trusted: bool,
        compiled_requirement: bool,
        probe: impl Fn(CheckPoint) + Send + Sync + 'static,
        prepare: impl FnOnce(&SignedAppFixture),
    ) -> Self {
        let root = cortexkit_test_support::ScratchDir::new("route-stamp-lane");
        let bundle =
            SignedAppFixture::new(&root.join("app"), identifier, Some("1.2.10"), true, None);
        prepare(&bundle);
        let mut process = bundle.launch();
        let (socket, peer) = process.connect();
        let checks = Arc::new(AtomicUsize::new(0));
        let lane = Arc::new(
            PeerIdentityLane::start()
                .with_probe({
                    let checks = checks.clone();
                    move || {
                        checks.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .with_check_probe(probe),
        );
        let mut handler =
            ControlHandler::default().with_test_operator_app_policy(TestOperatorAppPolicy {
                macos_enabled: true,
                windows_enabled: false,
                linux_enabled: false,
                app: "test-app",
                requirement: if compiled_requirement {
                    MACOS_REQUIREMENT
                } else {
                    "identifier \"io.cortexkit.fixture.route-stamp\""
                },
                floor: semver::Version::new(1, 2, 10),
                windows_path: None,
                linux_path: None,
                windows_breakaway: true,
                linux_force_direct: false,
            });
        let store = dev_builds::TrustedBuilds::memory_for_tests();
        if trusted {
            add_dev_trust(&store, &bundle, identifier);
        }
        handler.operator_app_policy.trusted_builds = Arc::new(store);
        handler.operator_app_policy.test_lane = Some(lane.clone());
        handler.record_captured_peer(CONNECTION, peer);
        handler.record_local_connection(CONNECTION);
        let caps =
            serde_json::from_value(serde_json::json!({"provides": [OPERATOR_APP_CAPABILITY]}))
                .unwrap();
        Self {
            handler,
            lane,
            checks,
            caps,
            bundle,
            _socket: socket,
            _process: process,
            _root: root,
        }
    }

    async fn bind(&self) -> Option<OperatorAppStamp> {
        self.candidate()
            .await
            .and_then(|candidate| candidate.into_current_stamp(&self.handler.launch_table))
    }

    async fn candidate(&self) -> Option<RouteOperatorApp> {
        self.handler
            .route_operator_app(CONNECTION, Some(&self.caps), "restarted-module", "test")
            .await
    }

    async fn describe(&self) -> subc_control::ConnectionDescribeReply {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let ctx = RouteCtx {
            connection_id: CONNECTION,
            egress: crate::router::FrameSink::new(tx),
        };
        let request = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&subc_control::ConnectionDescribeRequest::new()).unwrap(),
        )
        .unwrap();
        let reply = self
            .handler
            .handle_control_frame(&ctx, request)
            .await
            .unwrap();
        serde_json::from_slice(&reply[0].body).unwrap()
    }

    async fn route_open(&self, opted_in: bool) -> (Vec<Frame>, Option<Frame>) {
        use serde_json::{json, Value};

        let (connection, module) = if opted_in {
            (1, "opted-in")
        } else {
            (2, "legacy")
        };
        let (target, mut target_rx) = route_ctx(ConnectionId::new(connection));
        let frame = hello_frame(module, subc_protocol::PROTOCOL_VERSION, 1);
        let mut hello: Value = serde_json::from_slice(&frame.body).unwrap();
        if opted_in {
            hello["manifest"]["capabilities"] = json!({"provides": [OPERATOR_APP_CAPABILITY]});
        }
        let hello = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            1,
            hello.to_string().into_bytes(),
        )
        .unwrap();
        hello_via_sink(&self.handler, &target, &mut target_rx, hello).await;

        let (client, _client_rx) = route_ctx(CONNECTION);
        self.open_route(module, &client, &target, &mut target_rx)
            .await
    }

    async fn open_route(
        &self,
        module: &str,
        client: &RouteCtx,
        target: &RouteCtx,
        target_rx: &mut tokio::sync::mpsc::Receiver<OutboundFrame>,
    ) -> (Vec<Frame>, Option<Frame>) {
        let request = ClientControlRequest::RouteOpen {
            target: RouteTarget::ToolProvider {
                module_id: module.into(),
            },
            identity: BindIdentity::new("test", "desktop"),
            consumer_identity: None,
            consumer_capabilities: None,
            role_versions: None,
            busy_refusals: None,
            admission_facts: None,
            scope: None,
        };
        let open = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            2,
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let mut opened = pin!(self.handler.handle_control_frame(client, open));
        tokio::select! {
            result = &mut opened => (result.unwrap(), None),
            outbound = target_rx.recv() => {
                let bind = outbound.expect("module receives route.bind").frame;
                self.handler.handle_control_frame(target, route_bind_ack(bind.header.corr)).await.unwrap();
                (opened.await.unwrap(), Some(bind))
            }
        }
    }
}

fn add_dev_trust(store: &dev_builds::TrustedBuilds, bundle: &SignedAppFixture, identifier: &str) {
    let code = check_dev_app_bundle(bundle.bundle(), identifier).unwrap();
    store
        .add(subc_control::TrustedAppBuild::new(
            identifier.into(),
            dev_builds::format_hash(code.cdhash),
            "1.2.10".into(),
            code.build_time,
            0,
        ))
        .unwrap();
}

fn assert_route_refused(
    opened: (Vec<Frame>, Option<Frame>),
    code: &str,
) -> subc_protocol::ErrorBody {
    let (reply, bind) = opened;
    assert!(bind.is_none(), "refused route must not reach the module");
    assert_eq!(reply.len(), 1);
    assert_eq!(reply[0].header.ty, FrameType::Error);
    let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply[0].body).unwrap();
    assert_eq!(error.code, code);
    error
}

fn assert_route_admitted(opened: (Vec<Frame>, Option<Frame>)) -> serde_json::Value {
    let (reply, bind) = opened;
    assert!(
        reply.is_empty(),
        "the accepted route replies on its sink: {reply:?}"
    );
    serde_json::from_slice(&bind.expect("admitted route reaches the module").body).unwrap()
}

#[tokio::test]
async fn trusted_dev_desktop_confirms_declared_operation_without_bind_opt_in() {
    use crate::operator_confirm::{
        OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult,
    };
    use serde_json::{json, Value};

    struct Decline;
    impl OperatorProvider for Decline {
        fn prompt(
            &self,
            _: &str,
            _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
        ) -> ProviderResult {
            ProviderResult::Declined
        }
    }

    let mut fixture = Fixture::with_prepared_app(
        dev_builds::IDENTIFIER,
        true,
        true,
        |_| {},
        |app| crate::operator_apps::add_large_sealed_resource_for_test(app, dev_builds::IDENTIFIER),
    );
    fixture.handler = fixture
        .handler
        .with_activity_ledger(fixture._root.path(), "shortcut-test".into());
    fixture
        .handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(Decline), OperatorLimits::default());

    let (target, mut target_rx) = route_ctx(ConnectionId::new(2));
    let (client, _client_rx) = route_ctx(CONNECTION);
    let module = "declared-operation-module";
    fixture
        .handler
        .supervisor
        .set_spawn_nonce(module, "nonce".into());
    let frame = hello_frame(module, subc_protocol::PROTOCOL_VERSION, 1);
    let mut hello: Value = serde_json::from_slice(&frame.body).unwrap();
    hello["launch_nonce"] = json!("nonce");
    hello["manifest"]["provides"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "role":"management_surface", "operations":[{"name":"reset","kind":"mutate"}],
            "config_schema":{}, "observability":[], "identity_scope":[]
        }));
    hello["manifest"]["confirm_operations"] = json!(["reset"]);
    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        hello.to_string().into_bytes(),
    )
    .unwrap();
    hello_via_sink(&fixture.handler, &target, &mut target_rx, hello).await;
    fixture
        .handler
        .forwarding
        .cutover_candidate(module)
        .unwrap();

    // Checking this large app can take longer than one open waits for it. A caller
    // is then told to ask again, and so does the test.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let opened = loop {
        let opened = fixture
            .open_route(module, &client, &target, &mut target_rx)
            .await;
        let not_yet = opened.0.first().is_some_and(|reply| {
            serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body).is_ok_and(|error| {
                error.code == subc_protocol::error_codes::OPERATOR_VERIFICATION_UNAVAILABLE
            })
        });
        if !not_yet || std::time::Instant::now() >= deadline {
            break opened;
        }
    };
    let bind = assert_route_admitted(opened);
    assert!(bind.get("operator_app").is_none());
    let confirm = Frame::build(FrameType::Request, control_flags(), 0, 0, 3, serde_json::to_vec(&json!({
        "op": "operator.confirm", "summary": "Reset the settings", "kind": "operation", "operation": "reset",
        "route_channel": bind["route_channel"], "route_epoch": bind["epoch"]
    })).unwrap()).unwrap();
    assert!(fixture
        .handler
        .handle_control_frame(&target, confirm)
        .await
        .unwrap()
        .is_empty());
    let reply = tokio::time::timeout(Duration::from_secs(5), target_rx.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    let ledger =
        std::fs::read_to_string(fixture._root.path().join("activity.jsonl")).unwrap_or_default();
    let audited = ledger.lines().any(|line| {
        let record: Value = serde_json::from_str(line).unwrap();
        record["kind"] == "operator_shortcut" && record["details"]["via"] == "operator_app"
    });
    assert_eq!(
        body["outcome"], "confirmed",
        "reply: {body}, shortcut attempt recorded: {audited}"
    );
    assert!(audited, "grant must be backed by an activity record");
}

#[tokio::test]
async fn desktop_route_open_requires_trust_on_all_modules_and_keeps_control() {
    use subc_protocol::error_codes::OPERATOR_CARRIER_REQUIRED;

    let fixture = Fixture::with_app(dev_builds::IDENTIFIER, false, true, |_| {});
    let (output, _logs) = log_capture(tracing::Level::INFO);
    for opted_in in [false, true] {
        let body = assert_route_refused(
            fixture.route_open(opted_in).await,
            OPERATOR_CARRIER_REQUIRED,
        );
        crate::control::app_trust_vectors::check_daemon_sample(
            "route-open-operator-carrier-required.json",
            body,
        );
    }
    let described = fixture.describe().await;
    assert!(described.local);
    assert!(described.operator_app.is_none());
    assert!(matches!(
        described.dev_build,
        Some(subc_control::ConnectionDevBuild::Untrusted { .. })
    ));
    assert_eq!(
        fixture.checks.load(Ordering::Relaxed),
        1,
        "refusals and describe share recognition"
    );
    let logs = captured_logs(&output);
    let mut refusals = logs
        .lines()
        .filter(|line| line.contains("Alfonso Desktop module routes refused"));
    let line = refusals.next().expect("desktop refusal is logged");
    assert!(
        line.contains("pid=") && line.contains("reason=\"untrusted\""),
        "{line}"
    );
    assert!(refusals.next().is_none(), "one refusal log per connection");

    let trusted = Fixture::with_app(dev_builds::IDENTIFIER, true, true, |_| {});
    let bind = assert_route_admitted(trusted.route_open(true).await);
    assert_eq!(bind["operator_app"]["app"], "test-app");
    let bind = assert_route_admitted(trusted.route_open(false).await);
    assert!(bind.get("operator_app").is_none());
}

#[tokio::test]
async fn desktop_route_open_refuses_a_dev_build_trusted_after_connection_open() {
    let fixture = Fixture::with_app(dev_builds::IDENTIFIER, false, true, |_| {});
    // Approve after capture but before the connection's first code check.
    add_dev_trust(
        &fixture.handler.operator_app_policy.trusted_builds,
        &fixture.bundle,
        dev_builds::IDENTIFIER,
    );

    assert_route_refused(
        fixture.route_open(true).await,
        subc_protocol::error_codes::OPERATOR_CARRIER_REQUIRED,
    );
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn desktop_route_open_does_not_verify_a_nonclaiming_peer() {
    let fixture = Fixture::with_app(IDENTIFIER, false, true, |_| {});
    let bind = assert_route_admitted(fixture.route_open(true).await);
    assert!(bind.get("operator_app").is_none());
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn desktop_route_open_refuses_an_unverified_release() {
    let fixture = Fixture::with_app(COMPILED_APP.macos_bundle_id, false, true, |_| {});
    assert_route_refused(
        fixture.route_open(false).await,
        subc_protocol::error_codes::OPERATOR_CARRIER_REQUIRED,
    );
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn desktop_route_open_verification_timeout_is_retryable() {
    let hold = Occupancy::new();
    let fixture = Fixture::with_app(
        dev_builds::IDENTIFIER,
        false,
        true,
        hold.check_probe(CheckPoint::RecognitionStarted),
    );
    let body = assert_route_refused(
        fixture.route_open(false).await,
        subc_protocol::error_codes::OPERATOR_VERIFICATION_UNAVAILABLE,
    );
    assert!(subc_protocol::error_codes::is_retryable_route_open_refusal(
        &body
    ));
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
}

struct Hold {
    entered: Semaphore,
    released: Mutex<bool>,
    wake: Condvar,
}

struct Occupancy(Arc<Hold>);

type Filler<'a> = Pin<Box<dyn Future<Output = Option<()>> + 'a>>;

impl Occupancy {
    fn new() -> Self {
        Self(Arc::new(Hold {
            entered: Semaphore::new(0),
            released: Mutex::new(false),
            wake: Condvar::new(),
        }))
    }

    fn check_probe(&self, point: CheckPoint) -> impl Fn(CheckPoint) + Send + Sync + 'static {
        let hold = self.0.clone();
        move |reached| {
            if reached == point {
                hold.block();
            }
        }
    }

    async fn fill<'a>(&self, lane: &'a PeerIdentityLane, count: usize) -> Vec<Filler<'a>> {
        let mut jobs = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..count {
            let hold = self.0.clone();
            let mut job: Filler<'_> = Box::pin(lane.run_until(deadline, move || hold.block()));
            assert!(poll_once(job.as_mut()).await.is_pending());
            jobs.push(job);
        }
        jobs
    }

    async fn workers_entered(&self) {
        self.entered(2).await;
    }

    async fn entered(&self, n: u32) {
        tokio::time::timeout(Duration::from_secs(5), self.0.entered.acquire_many(n))
            .await
            .expect("worker reached the hold")
            .unwrap()
            .forget();
    }

    fn release(&self) {
        *self.0.released.lock().unwrap() = true;
        self.0.wake.notify_all();
    }
}

impl Hold {
    fn block(&self) {
        let released = self.released.lock().unwrap();
        self.entered.add_permits(1);
        drop(
            self.wake
                .wait_while(released, |released| !*released)
                .unwrap(),
        );
    }
}

impl Drop for Occupancy {
    fn drop(&mut self) {
        self.release();
    }
}

async fn poll_once<F: Future + ?Sized>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn first_bind_stamps_after_the_describe_budget_elapses() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RecognitionStarted));
    let mut bind = pin!(fixture.bind());
    assert!(poll_once(bind.as_mut()).await.is_pending());
    hold.entered(1).await;

    let described = tokio::time::timeout(Duration::from_secs(1), fixture.describe())
        .await
        .expect("describe must not wait for the full bind budget");
    assert!(described.operator_app.is_none());
    hold.release();

    assert!(bind.await.is_some(), "bind should outwait describe");
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn describe_times_out_but_joining_bind_gets_its_recognition() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RecognitionStarted));
    let mut describe = pin!(fixture.describe());
    assert!(poll_once(describe.as_mut()).await.is_pending());
    hold.entered(1).await;
    let mut bind = pin!(fixture.bind());
    assert!(poll_once(bind.as_mut()).await.is_pending());

    let described = tokio::time::timeout(Duration::from_secs(1), describe)
        .await
        .expect("joining bind must not prolong describe's wait");
    assert!(described.check_incomplete);
    assert!(described.operator_app.is_none());
    hold.release();

    assert!(
        bind.await.is_some(),
        "bind should extend the in-flight check"
    );
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
    let finished = fixture.describe().await;
    assert!(!finished.check_incomplete);
    assert!(finished.operator_app.is_some());
}

#[tokio::test]
async fn describe_reports_finished_check_for_an_unrecognised_peer() {
    let fixture = Fixture::with_app("io.cortexkit.fixture.unrecognised", false, false, |_| {});
    let described = fixture.describe().await;
    assert!(!described.check_incomplete);
    assert!(described.operator_app.is_none());
    assert!(described.dev_build.is_none());
}

#[tokio::test]
async fn expired_describe_cannot_fall_back_to_the_late_cached_stamp() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RecognitionStarted));
    let mut delayed = pin!(fixture.describe());
    assert!(poll_once(delayed.as_mut()).await.is_pending());
    hold.entered(1).await;
    let mut bind = pin!(fixture.bind());
    assert!(poll_once(bind.as_mut()).await.is_pending());

    // Let another describe exhaust the same budget before polling the earlier
    // describe again, as if its task was not scheduled until the bind finished.
    assert!(fixture.describe().await.operator_app.is_none());
    hold.release();
    assert!(bind.await.is_some());
    assert!(delayed.await.operator_app.is_none());
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn revocation_fences_slow_recognition_before_it_publishes() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(true, hold.check_probe(CheckPoint::RecognitionReturned));
    let store = &fixture.handler.operator_app_policy.trusted_builds;
    let hash = store.list().unwrap().remove(0).cdhash;
    let mut bind = pin!(fixture.bind());
    assert!(poll_once(bind.as_mut()).await.is_pending());
    hold.entered(1).await;
    assert!(fixture.describe().await.operator_app.is_none());

    assert!(store.remove(&hash).unwrap());
    hold.release();

    assert!(
        bind.await.is_none(),
        "revoked evidence must not stamp the bind"
    );
    assert!(!fixture
        .handler
        .operator_apps
        .lock()
        .unwrap()
        .contains_key(&CONNECTION));
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn completed_recognition_of_an_untrusted_peer_does_not_warn() {
    let fixture = Fixture::with_check_probe(true, |_| {});
    let store = &fixture.handler.operator_app_policy.trusted_builds;
    let hash = store.list().unwrap().remove(0).cdhash;
    assert!(store.remove(&hash).unwrap());
    let (output, _logs) = log_capture(tracing::Level::WARN);

    assert!(fixture.bind().await.is_none());
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 1);
    assert!(!captured_logs(&output).contains("unstamped_binds"));
}

#[tokio::test]
async fn concurrent_reopened_binds_share_only_the_in_flight_check() {
    let fixture = Fixture::new();
    let original = fixture.bind().await.expect("recognize stamped peer");
    let occupied = Occupancy::new();
    let _workers = occupied.fill(&fixture.lane, 2).await;
    occupied.workers_entered().await;
    let before = fixture.checks.load(Ordering::Relaxed);
    let mut pending = Vec::new();
    for _ in 0..6 {
        let mut bind = Box::pin(fixture.bind());
        assert!(
            poll_once(bind.as_mut()).await.is_pending(),
            "a reopened bind was refused while the workers were busy"
        );
        pending.push(bind);
    }
    occupied.release();
    for bind in pending {
        assert!(original.same_generation(&bind.await.expect("reopened route is stamped")));
    }
    assert_eq!(fixture.checks.load(Ordering::Relaxed), before + 1);
    assert!(original.same_generation(&fixture.bind().await.unwrap()));
    assert_eq!(
        fixture.checks.load(Ordering::Relaxed),
        before + 2,
        "a later bind must revalidate again"
    );
}

#[tokio::test]
async fn reopened_bind_waits_for_a_full_identity_queue() {
    bind_waits_for_full_queue(true).await;
}

#[tokio::test]
async fn first_bind_waits_for_a_full_identity_queue() {
    bind_waits_for_full_queue(false).await;
}

async fn bind_waits_for_full_queue(recognize_first: bool) {
    let fixture = Fixture::new();
    if recognize_first {
        fixture.bind().await.expect("recognize stamped peer");
    }
    let occupied = Occupancy::new();
    let _workers = occupied.fill(&fixture.lane, 2).await;
    occupied.workers_entered().await;
    let _queued = occupied.fill(&fixture.lane, 2).await;
    let mut bind = pin!(fixture.bind());
    tokio::select! {
        () = fixture.lane.waiting_for_capacity.notified() => {},
        _ = &mut bind => panic!("bind did not wait for lane capacity"),
    }
    occupied.release();
    assert!(bind.await.is_some(), "bind stamps after a queue slot opens");
}

#[tokio::test]
async fn first_bind_retries_refused_immediate_recognition() {
    let fixture = Fixture::new();
    let occupied = Occupancy::new();
    let _workers = occupied.fill(&fixture.lane, 2).await;
    occupied.workers_entered().await;
    let _queued = occupied.fill(&fixture.lane, 2).await;

    let mut describe = pin!(fixture.handler.recognize_operator_peer(
        CONNECTION,
        Admission::Immediate,
        Instant::now() + EVIDENCE_BUDGET
    ));
    assert!(poll_once(describe.as_mut()).await.is_pending());
    let original_deadline = fixture.handler.captured_peers.lock().unwrap()[&CONNECTION]
        .recognized
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .deadline
        .current();
    let before_bind = Instant::now();
    let mut bind = pin!(fixture.bind());
    assert!(poll_once(bind.as_mut()).await.is_pending());
    let after_bind = Instant::now();
    let described = describe.await;
    assert!(described.fresh.is_none());
    assert!(poll_once(bind.as_mut()).await.is_pending());
    let capture = fixture.handler.captured_peers.lock().unwrap()[&CONNECTION].clone();
    {
        let recognition = capture.recognized.lock().unwrap();
        let retry = recognition.as_ref().unwrap();
        let retry_deadline = retry.deadline.current();
        assert!(
            retry_deadline > original_deadline
                && (before_bind + BIND_EVIDENCE_BUDGET..=after_bind + BIND_EVIDENCE_BUDGET)
                    .contains(&retry_deadline),
            "retry is bounded by the bind's original deadline, not describe's deadline"
        );
        assert!(matches!(
            *retry.verdict.borrow(),
            RecognitionVerdict::Pending
        ));
    }
    occupied.release();
    assert!(bind.await.is_some());
}

#[tokio::test]
async fn reopened_binds_fail_closed_and_warn_once_when_admission_expires() {
    let fixture = Fixture::new();
    fixture.bind().await.expect("recognize stamped peer");
    let occupied = Occupancy::new();
    let _workers = occupied.fill(&fixture.lane, 2).await;
    occupied.workers_entered().await;
    let _queued = occupied.fill(&fixture.lane, 2).await;
    let before = fixture.checks.load(Ordering::Relaxed);
    let (output, _logs) = log_capture(tracing::Level::WARN);

    let (first, second) = tokio::join!(fixture.bind(), fixture.bind());
    assert!(first.is_none() && second.is_none());
    assert_eq!(
        fixture.checks.load(Ordering::Relaxed),
        before,
        "native work did not run"
    );
    let logs = captured_logs(&output);
    let mut warnings = logs
        .lines()
        .filter(|line| line.contains("operator app stamp could not be revalidated"));
    let warning = warnings.next().expect("timed-out stamp check warns");
    assert!(warning.contains("connection_id=73"), "{warning}");
    assert!(
        warning.contains("module_id=\"restarted-module\""),
        "{warning}"
    );
    assert!(warning.contains("reason=\"deadline\""), "{warning}");
    assert!(warning.contains("unstamped_binds=1"), "{warning}");
    assert!(
        warnings.next().is_none(),
        "concurrent binds should not repeat the warning: {logs}"
    );
}

#[tokio::test]
async fn revocation_fences_a_bind_joining_an_already_checked_flight() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(true, hold.check_probe(CheckPoint::RevalidationChecked));
    let original = fixture.bind().await.expect("approved dev build is stamped");
    let hash = original
        .dev_hash()
        .expect("fixture stamped through dev trust");
    let mut first = Box::pin(fixture.bind());
    assert!(poll_once(first.as_mut()).await.is_pending());
    hold.entered(1).await;

    // Store removal precedes eviction of stamps and closing their connections.
    assert!(fixture
        .handler
        .operator_app_policy
        .trusted_builds
        .remove(&hash)
        .unwrap());
    let mut joining = Box::pin(fixture.bind());
    let joined = poll_once(joining.as_mut()).await;
    hold.release();
    let stamp = match joined {
        Poll::Ready(stamp) => stamp,
        Poll::Pending => joining.await,
    };
    assert!(
        stamp.is_none(),
        "a bind joining after revocation reused the old trust check"
    );
    assert!(
        first.await.is_none(),
        "revocation also invalidates the first bind"
    );
}

#[tokio::test]
async fn revocation_after_verification_fences_the_stamp_at_attachment() {
    let fixture = Fixture::with_check_probe(true, |_| {});
    let candidate = fixture
        .candidate()
        .await
        .expect("approved dev build is verified");
    let hash = candidate
        .stamp
        .dev_hash()
        .expect("fixture stamped through dev trust");
    assert!(fixture
        .handler
        .operator_app_policy
        .trusted_builds
        .remove(&hash)
        .unwrap());
    assert!(candidate
        .into_current_stamp(&fixture.handler.launch_table)
        .is_none());
}

#[tokio::test]
async fn first_recognition_cannot_resubmit_while_its_native_check_hangs() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RecognitionStarted));
    let mut first = Box::pin(fixture.bind());
    assert!(poll_once(first.as_mut()).await.is_pending());
    hold.entered(1).await;
    let (output, _logs) = log_capture(tracing::Level::WARN);
    assert!(first.await.is_none());
    assert!(fixture.bind().await.is_none());
    assert!(fixture.bind().await.is_none());
    assert_eq!(
        fixture.checks.load(Ordering::Relaxed),
        1,
        "a hung recognition resubmitted native work"
    );
    let logs = captured_logs(&output);
    assert_eq!(logs.matches("reason=\"deadline\"").count(), 1, "{logs}");
    assert!(!logs.contains("reason=\"check_running\""), "{logs}");
    assert!(
        logs.contains("connection_id=73") && logs.contains("restarted-module"),
        "{logs}"
    );
    assert_eq!(
        fixture.lane.run(|| 42).await,
        Some(42),
        "the other worker remains available"
    );
    hold.release();
}

#[tokio::test]
async fn a_bind_joining_after_native_recognition_returned_revalidates() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RecognitionReturned));
    let mut first = Box::pin(fixture.bind());
    assert!(poll_once(first.as_mut()).await.is_pending());
    hold.entered(1).await;
    let mut later = Box::pin(fixture.bind());
    assert!(poll_once(later.as_mut()).await.is_pending());
    hold.release();

    let original = first.await.expect("recognition stamps the original bind");
    assert!(original.same_generation(&later.await.expect("later bind revalidated")));
    assert_eq!(
        fixture.checks.load(Ordering::Relaxed),
        2,
        "late bind reused evidence from a check that finished before it arrived"
    );
}

#[tokio::test]
async fn cancelling_the_bind_that_started_a_flight_does_not_cancel_the_check() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RevalidationStarted));
    fixture.bind().await.expect("recognize stamped peer");
    let mut first = Box::pin(fixture.bind());
    assert!(poll_once(first.as_mut()).await.is_pending());
    hold.entered(1).await;
    drop(first);
    let mut follower = Box::pin(fixture.bind());
    assert!(poll_once(follower.as_mut()).await.is_pending());
    hold.release();
    assert!(follower.await.is_some());
    assert_eq!(
        fixture.checks.load(Ordering::Relaxed),
        2,
        "recognition plus one flight"
    );
}

#[tokio::test]
async fn reopened_bind_warns_when_its_previous_native_check_is_still_running() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RevalidationStarted));
    fixture.bind().await.expect("recognize stamped peer");
    let mut first = Box::pin(fixture.bind());
    assert!(poll_once(first.as_mut()).await.is_pending());
    hold.entered(1).await;
    let (output, _logs) = log_capture(tracing::Level::WARN);
    assert!(first.await.is_none());
    assert!(fixture.bind().await.is_none());
    assert!(fixture.bind().await.is_none());
    let logs = captured_logs(&output);
    assert_eq!(logs.matches("reason=\"deadline\"").count(), 1, "{logs}");
    assert!(!logs.contains("reason=\"check_running\""), "{logs}");

    // Move the previous warning back to the edge of the quiet period without
    // waiting out a minute or letting the held native worker finish.
    let capture = fixture.handler.captured_peers.lock().unwrap()[&CONNECTION].clone();
    capture.route_fallbacks.lock().unwrap().last_warning =
        Some(Instant::now() - Duration::from_secs(60));
    assert!(fixture.bind().await.is_none());
    assert_eq!(fixture.checks.load(Ordering::Relaxed), 2);
    let logs = captured_logs(&output);
    assert_eq!(
        logs.matches("reason=\"check_running\"").count(),
        1,
        "{logs}"
    );
    assert!(
        logs.lines()
            .any(|line| line.contains("reason=\"check_running\"")
                && line.contains("unstamped_binds=3")),
        "{logs}"
    );
    assert!(
        logs.contains("connection_id=73") && logs.contains("restarted-module"),
        "{logs}"
    );
}

fn set_recognition(
    fixture: &Fixture,
    deadline: Instant,
    initial: RecognitionVerdict,
    progress: Arc<RecognitionProgress>,
) -> watch::Sender<RecognitionVerdict> {
    let (publish, verdict) = watch::channel(initial);
    let capture = fixture.handler.captured_peers.lock().unwrap()[&CONNECTION].clone();
    *capture.recognized.lock().unwrap() = Some(Recognition {
        deadline: CheckDeadline::Fixed(deadline),
        admission: Admission::Immediate,
        verdict,
        progress,
    });
    publish
}

#[tokio::test]
async fn expired_recognition_result_cannot_stamp_a_waiting_bind() {
    let fixture = Fixture::new();
    // The fixture stamp lacks a token for a new native check. A stamp on the
    // bind would therefore mean it reused the expired recognition result.
    let stamp = OperatorAppStamp::fixture("test-app", 42);
    fixture
        .handler
        .operator_apps
        .lock()
        .unwrap()
        .insert(CONNECTION, stamp.clone());
    let deadline = Instant::now() + EVIDENCE_BUDGET;
    let progress = Arc::<RecognitionProgress>::default();
    let publish = set_recognition(
        &fixture,
        deadline,
        RecognitionVerdict::Pending,
        progress.clone(),
    );
    let mut bind = pin!(fixture.bind());
    assert!(poll_once(bind.as_mut()).await.is_pending());
    progress.complete_for_test(deadline);
    tokio::time::sleep_until(deadline.into()).await;
    publish.send_replace(RecognitionVerdict::Complete {
        stamp: Some(Box::new(stamp)),
        dev_build: None,
    });
    assert!(
        bind.await.is_none(),
        "a ready recognition verdict must not beat its elapsed deadline"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_complete_recognition_cannot_be_fresh_on_retry() {
    let hold = Occupancy::new();
    let fixture =
        Fixture::with_check_probe(false, hold.check_probe(CheckPoint::RecognitionRetrying));
    let deadline = Instant::now() + EVIDENCE_BUDGET;
    let publish = set_recognition(
        &fixture,
        deadline,
        RecognitionVerdict::Pending,
        Arc::default(),
    );
    let handler = fixture.handler.clone();
    let mut waiting = Box::pin(async move {
        handler
            .recognize_operator_peer(CONNECTION, Admission::Wait, deadline)
            .await
            .fresh
    });
    assert!(poll_once(waiting.as_mut()).await.is_pending());
    publish.send_replace(RecognitionVerdict::Failed(PeerIdentityError::Busy));
    let retrying = tokio::spawn(waiting);
    hold.entered(1).await;
    // Another waiter completes the retry in time, but the original waiter
    // cannot read it until after the shared deadline.
    let progress = Arc::<RecognitionProgress>::default();
    progress.complete_for_test(deadline);
    let _completed = set_recognition(
        &fixture,
        deadline,
        RecognitionVerdict::Complete {
            stamp: Some(Box::new(OperatorAppStamp::fixture("test-app", 42))),
            dev_build: None,
        },
        progress,
    );
    tokio::time::sleep_until(deadline.into()).await;
    hold.release();
    assert!(
        retrying.await.unwrap().is_none(),
        "a completed retry must not supply fresh evidence after its deadline"
    );
}
