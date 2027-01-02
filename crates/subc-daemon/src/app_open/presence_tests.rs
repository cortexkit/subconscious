use super::*;

use crate::{
    operator_apps::checksum_builds::{hash_image, ChecksumBuilds},
    operator_confirm::{
        tests::{event, Controlled, Event},
        OperatorLimits, ProviderResult, Reason,
    },
};
use cortexkit_test_support::ScratchDir;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use subc_control::ChecksumAppBuild;
use tokio::sync::mpsc;

#[cfg(target_os = "linux")]
use linux_tests::{kill, linux_policy, sleeper, wait_for_retire};
#[cfg(windows)]
use windows_tests::{
    stop_windows_process as kill, wait_for_retire, windows_policy, with_app_fixture,
};

struct Fixture {
    handler: ControlHandler,
    dir: ScratchDir,
    record: ChecksumAppBuild,
}

impl Fixture {
    fn new() -> Self {
        let dir = ScratchDir::new("app-open-presence");
        #[cfg(target_os = "linux")]
        let path = sleeper(&dir);
        #[cfg(windows)]
        let path = {
            let path = dir.join("alfonso.exe");
            std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
            path
        };
        let record = ChecksumAppBuild::new(
            hash_image(std::fs::File::open(&path).unwrap()).unwrap(),
            path.to_str().unwrap().into(),
            None,
            0,
        );
        let fixture = Self {
            handler: Self::handler(&dir, path),
            dir,
            record,
        };
        fixture.retrust();
        fixture
    }

    fn handler(dir: &ScratchDir, path: PathBuf) -> ControlHandler {
        #[cfg(target_os = "linux")]
        let mut policy = linux_policy(path);
        #[cfg(windows)]
        let mut policy = windows_policy(path);
        policy.linux_enabled = false;
        policy.windows_enabled = false;
        let handler = ControlHandler::default().with_test_operator_app_policy(policy);
        #[cfg(windows)]
        let handler = with_app_fixture(handler);
        let mut handler = handler;
        handler.operator_app_policy.checksum_builds =
            Arc::new(ChecksumBuilds::new(Some(dir.join("trusted-builds.json"))));
        handler
    }

    fn retrust(&self) {
        // Write the same saved record that a successful `app.trust` leaves.
        self.handler
            .operator_app_policy
            .checksum_builds
            .add(self.record.clone())
            .unwrap();
    }

    async fn untrust(&self) {
        use subc_os::local_peer::{CapturedPeer, ObservedPeer, PeerObservation, PeerUser};

        let (ctx, _rx) = route_ctx(81);
        self.handler.record_local_connection(ctx.connection_id);
        #[cfg(target_os = "linux")]
        let user = PeerUser::Uid(subc_os::effective_uid());
        #[cfg(windows)]
        let user = PeerUser::Sid(subc_os::named_pipe::current_user_sid_string().unwrap());
        self.handler.record_captured_peer(
            ctx.connection_id,
            CapturedPeer::from(ObservedPeer::Observed(PeerObservation {
                user,
                pid: std::process::id(),
                exe: None,
                signing_id: None,
            })),
        );
        let frame = request(
            82,
            json!({"op":"app.untrust", "selector": self.record.sha256}),
        );
        let replies = within(self.handler.handle_control_frame(&ctx, frame))
            .await
            .unwrap();
        assert_eq!(response_body(&replies[0])["removed"], true);
    }

    fn launch(&self) -> LiveLaunch {
        self.handler
            .launch_table
            .live_entry(TEST_APP)
            .expect("test app was launched")
    }

    fn has_mark(&self) -> bool {
        let launch = self.launch();
        self.handler
            .launch_table
            .match_verified_pid(TEST_APP, launch.pid)
            == Some(launch)
    }

    async fn quit(&self) {
        kill(self.launch().pid);
        wait_for_retire(&self.handler).await;
    }

    async fn open_until_prompt<'a>(
        &'a self,
        events: &mut mpsc::UnboundedReceiver<Event>,
    ) -> Pin<Box<dyn Future<Output = Vec<Frame>> + 'a>> {
        let mut open = Box::pin(call_app_open(&self.handler, TEST_APP));
        assert_prompt(
            wait_for_launch_prompt(open.as_mut(), events).await,
            &self.record,
        );
        open
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(launch) = self.handler.launch_table.live_entry(TEST_APP) {
            kill(launch.pid);
        }
    }
}

fn request(corr: u64, body: Value) -> Frame {
    Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

struct ReleaseOnDrop(Arc<Controlled>);

impl std::ops::Deref for ReleaseOnDrop {
    type Target = Controlled;

    fn deref(&self) -> &Controlled {
        &self.0
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn fake(
    handler: &ControlHandler,
    result: ProviderResult,
) -> (ReleaseOnDrop, mpsc::UnboundedReceiver<Event>) {
    let (provider, events) = Controlled::for_launch(result);
    handler.forwarding().operator_confirms().configure(
        Arc::new(provider.clone()),
        OperatorLimits {
            prompt_timeout: Duration::from_secs(60),
            ..OperatorLimits::default()
        },
    );
    (ReleaseOnDrop(provider), events)
}

async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("operation did not finish promptly")
}

async fn wait_for_launch_prompt(
    open: Pin<&mut impl Future<Output = Vec<Frame>>>,
    events: &mut mpsc::UnboundedReceiver<Event>,
) -> Event {
    // Image capture and process creation precede presence. Wait for the
    // prompt itself or fail with the actual app.open reply, not a timer
    // that also counts time spent copying and hashing the test binary.
    tokio::select! {
        shown = events.recv() => shown.expect("presence provider closed"),
        reply = open => panic!("app.open returned before asking: {}", String::from_utf8_lossy(&reply[0].body)),
    }
}

#[tokio::test(start_paused = true)]
async fn launch_prompt_wait_does_not_count_time_in_image_verification() {
    let (send, mut events) = mpsc::unbounded_channel();
    let mut verifying = std::pin::pin!(std::future::pending());
    let mut shown = std::pin::pin!(wait_for_launch_prompt(verifying.as_mut(), &mut events));
    for delay in [Duration::ZERO, Duration::from_secs(5)] {
        tokio::time::advance(delay).await;
        std::future::poll_fn(|cx| {
            assert!(shown.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    send.send(Event::Shown("prompt".into())).unwrap();
    assert_eq!(shown.await, Event::Shown("prompt".into()));
}

fn pid(reply: &[Frame], status: &str) -> u32 {
    let body = response_body(&reply[0]);
    assert_eq!(body["status"], status);
    body["pid"].as_u64().unwrap() as u32
}

async fn checked_prompt(events: &mut mpsc::UnboundedReceiver<Event>, record: &ChecksumAppBuild) {
    assert_prompt(event(events).await, record);
}

fn assert_prompt(event: Event, record: &ChecksumAppBuild) {
    let Event::Shown(text) = event else {
        panic!("expected a presence prompt, got {event:?}")
    };
    assert!(text
        .contains("Let this Alfonso test build act as the Alfonso app until CortexKit restarts?"));
    let shown = crate::privileged_prompt::path_from_home(
        std::path::Path::new(&record.path),
        crate::privileged_prompt::home_folders(),
    );
    assert!(text.ends_with(&format!("\nProgram: {}", shown.display())));
}

#[test]
fn test_build_question_shows_the_checksum_only_with_technical_details() {
    let record = ChecksumAppBuild::new(
        "0123456789abcdef".repeat(4),
        "/opt/alfonso-desktop".into(),
        None,
        0,
    );
    let plain = super::test_build_question(&record, false);
    let detailed = super::test_build_question(&record, true);
    assert!(plain.shown.ends_with("\nProgram: /opt/alfonso-desktop"));
    assert!(detailed.shown.ends_with("\nSHA-256: 0123456789ab"));
    assert_eq!(plain.record, detailed.shown);

    let record = ChecksumAppBuild::new(
        "0123456789abcdef".repeat(4),
        "C:\\Apps\\Ann's\nProgram: other".into(),
        None,
        0,
    );
    let detailed = super::test_build_question(&record, true);
    assert!(detailed
        .shown
        .contains("\nProgram: C:\\Apps\\Ann's\\nProgram: other\nSHA-256: "));
}

#[tokio::test]
async fn test_build_first_open_asks_and_approval_survives_relaunch() {
    let f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Approved);
    let open = f.open_until_prompt(&mut events).await;
    assert!(!f.has_mark(), "no mark while the prompt is unanswered");
    #[cfg(not(windows))]
    provider.release();
    #[cfg(windows)]
    {
        let (early, _rx) = connect_windows(&f, 90);
        let mut describe = std::pin::pin!(describe(&f, &early));
        std::future::poll_fn(|cx| {
            assert!(describe.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        provider.release();
        assert_eq!(
            within(describe).await["operator_app"]["pid"],
            f.launch().pid
        );
        assert!(
            f.handler
                .operator_apps
                .lock()
                .unwrap()
                .contains_key(&early.connection_id),
            "the approved early connection must have the cache entry used by shortcuts"
        );
    }
    let first = pid(&within(open).await, "launched");
    assert_eq!(event(&mut events).await, Event::Returned);
    assert!(f.has_mark());
    assert_eq!(
        pid(
            &call_app_open(&f.handler, TEST_APP).await,
            "already_running"
        ),
        first
    );
    f.quit().await;
    pid(&call_app_open(&f.handler, TEST_APP).await, "launched");
    assert!(f.has_mark());
    assert!(
        events.try_recv().is_err(),
        "approval is cached across opens and launches"
    );
    f.quit().await;
}

#[derive(Clone, Default)]
struct AuditLog(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for AuditLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl AuditLog {
    fn install_in_child(&self) {
        let sink = self.clone();
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || sink.clone())
                .finish(),
        )
        .expect("install the subprocess audit collector");
    }

    fn assert_refused_once(&self, reason: &str) {
        let log = self.0.lock().unwrap();
        let text = std::str::from_utf8(&log).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.contains("operator_confirm_audit")
                    && line.contains("module_id=\"app.open\"")
                    && line.contains(reason))
                .count(),
            1,
            "{text}"
        );
        assert!(
            !text.contains("{\"op\":\"app.open\""),
            "request body was logged: {text}"
        );
    }
}

const AUDIT_CASE_ENV: &str = "SUBC_TEST_APP_OPEN_AUDIT_CASE";

async fn isolated_audit(case: &str) {
    // The audit callsite caches interest process-wide. A thread-local
    // collector can miss an event if another test reaches the callsite first.
    assert!(
        std::env::var_os(AUDIT_CASE_ENV).is_none(),
        "audit fixture recursion"
    );
    let root = ScratchDir::new("app-open-audit");
    let (_, test) = concat!(module_path!(), "::isolated_audit_child")
        .split_once("::")
        .unwrap();
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", test, "--nocapture"])
        .env(AUDIT_CASE_ENV, case)
        .current_dir(root.path())
        .kill_on_drop(true);
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
    ] {
        let path = root.join(key);
        std::fs::create_dir(&path).unwrap();
        command.env(key, path);
    }
    // A busy Windows runner can take over half a minute to start the child.
    let output = tokio::time::timeout(
        Duration::from_secs(120),
        subc_os::child_spawn::tokio_output(&mut command),
    )
    .await
    .unwrap_or_else(|_| panic!("audit fixture {case} did not finish"))
    .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "audit fixture {case} ({test}):\n{stdout}{stderr}"
    );
}

#[tokio::test]
#[ignore = "subprocess fixture; installs a process-global audit collector"]
async fn isolated_audit_child() {
    let case = std::env::var(AUDIT_CASE_ENV).expect("select an app.open audit fixture");
    let log = AuditLog::default();
    log.install_in_child();
    match case.as_str() {
        "shared-decline" => shared_decline(&log).await,
        "backoff" => backoff(&log).await,
        "unavailable" => unavailable(&log).await,
        _ => panic!("unknown app.open audit fixture: {case}"),
    }
}

fn emit_audit_on_other_thread() {
    std::thread::spawn(|| {
        use crate::operator_confirm::{audit, Outcome};

        audit(
            "audit-fixture",
            "",
            "",
            &Outcome::declined(Reason::Person),
            Duration::ZERO,
            Duration::ZERO,
            false,
            None,
        );
    })
    .join()
    .unwrap();
}

#[tokio::test]
async fn test_build_concurrent_opens_share_decline_and_later_open_retries_the_same_process() {
    isolated_audit("shared-decline").await;
}

async fn shared_decline(log: &AuditLog) {
    // Force the first audit to come from a thread with no thread-local
    // subscriber, before either app.open can reach the same callsite.
    emit_audit_on_other_thread();
    let f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Declined);
    let first = f.open_until_prompt(&mut events).await;
    let mut second = std::pin::pin!(call_app_open(&f.handler, TEST_APP));
    std::future::poll_fn(|cx| {
        assert!(
            second.as_mut().poll(cx).is_pending(),
            "the overlapping open waits for the answer"
        );
        std::task::Poll::Ready(())
    })
    .await;
    provider.release();
    let (first, second) = tokio::join!(within(first), within(second));
    let first = pid(&first, "launched");
    assert_eq!(pid(&second, "already_running"), first);
    assert_eq!(event(&mut events).await, Event::Returned);
    assert!(
        events.try_recv().is_err(),
        "an overlapping open must not prompt again after decline"
    );
    assert!(!f.has_mark());
    log.assert_refused_once("reason=\"person\"");

    let launch = f.launch();
    let old = f
        .handler
        .launch_table
        .test_candidate(TEST_APP, first)
        .unwrap()
        .approval
        .admission();
    #[cfg(windows)]
    let (old_conn, _rx) = connect_windows(&f, 93);
    provider.set_result(ProviderResult::Approved);
    let retry = call_app_open(&f.handler, TEST_APP).await;
    assert_eq!(pid(&retry, "already_running"), first);
    checked_prompt(&mut events, &f.record).await;
    assert_eq!(event(&mut events).await, Event::Returned);
    assert_eq!(
        f.launch(),
        launch,
        "a retry neither restarts nor replaces the verified process"
    );
    assert!(f.has_mark());
    assert!(
        !old.allows_mark().await,
        "a connection refused earlier must not be restamped"
    );
    #[cfg(windows)]
    {
        assert!(describe(&f, &old_conn).await.get("operator_app").is_none());
        let (new_conn, _rx) = connect_windows(&f, 94);
        assert_eq!(describe(&f, &new_conn).await["operator_app"]["pid"], first);
    }
    f.quit().await;
}

#[cfg(windows)]
fn connect_windows(
    f: &Fixture,
    id: u64,
) -> (RouteCtx, mpsc::Receiver<crate::router::OutboundFrame>) {
    let (ctx, rx) = route_ctx(id);
    f.handler
        .record_captured_peer(ctx.connection_id, windows_tests::pipe_peer(f.launch().pid));
    (ctx, rx)
}

#[cfg(windows)]
async fn describe(f: &Fixture, ctx: &RouteCtx) -> Value {
    let reply = f
        .handler
        .handle_control_frame(ctx, request(95, json!({"op":"connection.describe"})))
        .await
        .unwrap();
    response_body(&reply[0])
}

#[tokio::test]
async fn test_build_pending_prompt_is_revoked_without_waiting_for_presence() {
    let f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Approved);
    let open = f.open_until_prompt(&mut events).await;
    let candidate = f
        .handler
        .launch_table
        .test_candidate(TEST_APP, f.launch().pid)
        .unwrap();
    let pending = candidate.approval.admission();
    assert!(matches!(pending, LaunchAdmission::Pending(_)));
    f.untrust().await;
    assert!(
        !within(pending.allows_mark()).await,
        "untrust settles a pending stamp as refused"
    );
    assert!(!candidate.approval.is_current());
    assert_eq!(
        event(&mut events).await,
        Event::Withdraw("caller_cancelled".into())
    );
    pid(&within(open).await, "launched");
    assert!(!f.has_mark());
    assert_eq!(event(&mut events).await, Event::Returned);
    f.quit().await;
    f.retrust();
    provider.release();
    pid(&call_app_open(&f.handler, TEST_APP).await, "launched");
    checked_prompt(&mut events, &f.record).await;
    assert!(f.has_mark());
    f.quit().await;
}

#[tokio::test]
async fn test_build_untrust_and_readdition_end_a_successful_approval() {
    let f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Approved);
    provider.release();
    pid(&call_app_open(&f.handler, TEST_APP).await, "launched");
    checked_prompt(&mut events, &f.record).await;
    assert_eq!(event(&mut events).await, Event::Returned);
    assert!(f.has_mark());
    f.untrust().await;
    assert!(!f.has_mark());
    f.quit().await;
    f.retrust();
    pid(&call_app_open(&f.handler, TEST_APP).await, "launched");
    checked_prompt(&mut events, &f.record).await;
    assert!(f.has_mark());
    f.quit().await;
}

#[tokio::test]
async fn test_build_approval_is_not_loaded_after_a_restart() {
    let mut f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Approved);
    provider.release();
    pid(&call_app_open(&f.handler, TEST_APP).await, "launched");
    checked_prompt(&mut events, &f.record).await;
    assert!(f.has_mark());
    f.quit().await;

    f.handler = Fixture::handler(&f.dir, PathBuf::from(&f.record.path));
    let (provider, mut events) = fake(&f.handler, ProviderResult::Approved);
    let open = f.open_until_prompt(&mut events).await;
    assert!(!f.has_mark());
    provider.release();
    pid(&within(open).await, "launched");
    assert!(f.has_mark());
    f.quit().await;
}

#[tokio::test]
async fn test_build_fourth_open_reports_backoff_without_prompting() {
    isolated_audit("backoff").await;
}

async fn backoff(log: &AuditLog) {
    let f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Declined);
    provider.release();
    for status in ["launched", "already_running", "already_running"] {
        pid(&call_app_open(&f.handler, TEST_APP).await, status);
        checked_prompt(&mut events, &f.record).await;
        assert_eq!(event(&mut events).await, Event::Returned);
        assert!(!f.has_mark());
    }
    let fourth = call_app_open(&f.handler, TEST_APP).await;
    let (code, message) = error_code(&fourth[0]);
    assert_eq!(code, subc_protocol::error_codes::OPERATOR_DECLINED);
    assert!(message.contains("asked for too often") && message.contains("10-minute cooldown"));
    let detail = serde_json::from_slice::<subc_protocol::ErrorBody>(&fourth[0].body)
        .unwrap()
        .detail
        .unwrap();
    assert_eq!(detail["reason"], "backoff");
    assert!((1..=600_000).contains(&detail["retry_after_ms"].as_u64().unwrap()));
    assert!(events.try_recv().is_err());
    assert!(!f.has_mark());
    log.assert_refused_once("asked too often; wait for the cooldown");
    f.quit().await;
}

#[tokio::test]
async fn test_build_unavailable_presence_leaves_no_mark() {
    isolated_audit("unavailable").await;
}

async fn unavailable(log: &AuditLog) {
    let f = Fixture::new();
    let (provider, mut events) = fake(&f.handler, ProviderResult::Unavailable);
    provider.release();
    pid(&call_app_open(&f.handler, TEST_APP).await, "launched");
    checked_prompt(&mut events, &f.record).await;
    assert_eq!(event(&mut events).await, Event::Returned);
    assert!(!f.has_mark());
    log.assert_refused_once("operator_presence_unavailable");
    f.quit().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn signed_release_matching_a_test_record_does_not_prompt() {
    let f = Fixture::new();
    let mut handler = linux_tests::signed_handler(&f.dir, PathBuf::from(&f.record.path));
    handler.operator_app_policy.checksum_builds =
        f.handler.operator_app_policy.checksum_builds.clone();
    let (provider, mut events) = fake(&handler, ProviderResult::Declined);
    provider.release();
    let pid = pid(&call_app_open(&handler, TEST_APP).await, "launched");
    let launch = handler.launch_table.match_verified_pid(TEST_APP, pid);
    kill(pid);
    wait_for_retire(&handler).await;
    assert!(
        events.try_recv().is_err(),
        "the signed release must not use test presence"
    );
    assert!(!launch.expect("the signed release is markable").test_build);
}
