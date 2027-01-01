use super::*;
use crate::updates::child::{CHECK_DEADLINE, STDOUT_CAP};
use crate::{
    control::{control_flags, ControlHandler},
    registry::ConnectionId,
    router::{OutboundFrame, RouteCtx},
    FrameSink,
};
use rustix::process::{kill_process, test_kill_process, Pid, Signal};
use std::{
    os::unix::fs::PermissionsExt,
    sync::atomic::{AtomicBool, AtomicUsize},
};
use subc_control::{UpdatesStatusReply, UpdatesStatusRequest, UpdatesWatchRequest};
use subc_protocol::{Frame, FrameType};

const WALL_TIME: u64 = 123_456;

struct Fixture {
    root: ScratchDir,
    ck: PathBuf,
    published: PathBuf,
    updates: Arc<Updates>,
}

impl Fixture {
    fn new() -> Self {
        let root = ScratchDir::new("update-check");
        let ck = root.join("fake ck");
        let published = root.join("published file.json");
        let updates = Updates::new(Some(ck.clone()), Some(root.to_path_buf()), || WALL_TIME);
        Self {
            root,
            ck,
            published,
            updates,
        }
    }

    fn ck(&self, script: &str) {
        fs::write(&self.ck, format!(r#"#!/bin/sh
home=${{0%/*}}
export XDG_DATA_HOME="$home/data" XDG_CONFIG_HOME="$home/config" XDG_RUNTIME_DIR="$home/runtime" HOME="$home/home"
if [ "$*" = "upgrade --clean-up" ]; then
    printf 'cleaned\n' >> "$home/clean-ups"
    [ ! -e "$home/clean-up-hangs" ] || exec /bin/sleep 600
    exit 0
fi
printf 'started\n' >> "$home/starts"
{script}
"#)).unwrap();
        fs::set_permissions(&self.ck, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn publish(&self) -> RunningChecks {
        fs::write(&self.published, "published").unwrap();
        self.updates
            .start_after_publication(self.published.clone())
            .unwrap()
    }

    fn source(&self, source: &Value) {
        fs::write(
            self.root.join("source"),
            serde_json::to_vec(source).unwrap(),
        )
        .unwrap();
    }

    fn starts(&self) -> usize {
        self.lines("starts")
    }

    fn clean_ups(&self) -> usize {
        self.lines("clean-ups")
    }

    fn lines(&self, file: &str) -> usize {
        fs::read_to_string(self.root.join(file))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

// Subprocess I/O uses real readiness. Keep the paused timer from advancing to
// its next deadline just because a child has not yet been scheduled by the OS.
struct ManualTime(JoinHandle<()>);

impl ManualTime {
    fn new() -> Self {
        Self(tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        }))
    }
}

impl Drop for ManualTime {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn ready<T>(mut get: impl FnMut() -> Option<T>) -> T {
    let start = std::time::Instant::now();
    loop {
        if let Some(value) = get() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "fixture did not make progress"
        );
        tokio::task::yield_now().await;
    }
}

async fn next(receiver: &mut mpsc::Receiver<Arc<UpdatesStatus>>) -> Arc<UpdatesStatus> {
    ready(|| match receiver.try_recv() {
        Ok(status) => Some(status),
        Err(mpsc::error::TryRecvError::Empty) => None,
        Err(error) => panic!("lost status subscription: {error}"),
    })
    .await
}

fn control_connection(id: u64) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
    let (tx, rx) = mpsc::channel(1);
    (
        RouteCtx {
            connection_id: ConnectionId::new(id),
            egress: FrameSink::new(tx),
        },
        rx,
    )
}

fn request(body: impl serde::Serialize) -> Frame {
    Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn hub_join_retry_runs_only_for_a_due_file_and_uses_fixed_arguments() {
    use crate::hub_join_later::{Enrollment, Retry, FILE};

    let _time = ManualTime::new();
    for (record, expected) in [
        (None, false),
        (Some(WALL_TIME + 1), false),
        (Some(WALL_TIME), true),
    ] {
        let fixture = Fixture::new();
        fixture
            .updates
            .read_app_records_in(fixture.root.to_path_buf());
        let called = fixture.root.join("hub-join");
        fixture.ck(r#"
if [ "$1" = setup ]; then printf '%s\n' "$@" > "$home/hub-join"; fi
exit 2
"#);
        if let Some(not_before) = record {
            let mut record = serde_json::to_value(Retry::new(
                Enrollment::new(1, "example-account").unwrap(),
                WALL_TIME,
                Some(not_before),
            ))
            .unwrap();
            record["args"] = json!(["--uninstall", "a replacement argument"]);
            fs::write(fixture.root.join(FILE), record.to_string()).unwrap();
        }
        let (_stop, mut stopped) = oneshot::channel();
        fixture.updates.retry_hub_join(&mut stopped).await.unwrap();
        assert_eq!(called.exists(), expected);
        if expected {
            assert_eq!(
                fs::read_to_string(called).unwrap(),
                "setup\njoin\n--continue\n--retry\n--json\n"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn hub_join_retry_runs_after_the_services_first_check_and_cleanup() {
    use crate::hub_join_later::{Enrollment, Retry, FILE};

    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture
        .updates
        .read_app_records_in(fixture.root.to_path_buf());
    let record = Retry::new(
        Enrollment::new(1, "example-account").unwrap(),
        WALL_TIME,
        None,
    );
    fs::write(
        fixture.root.join(FILE),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    fixture.ck(r#"
if [ "$*" = 'setup join --continue --retry --json' ]; then
    test -s "$home/clean-ups" && echo ready > "$home/retried"
fi
exit 2
"#);
    let checking = fixture.publish();
    ready(|| {
        fs::read_to_string(fixture.root.join("retried"))
            .ok()
            .filter(|s| s == "ready\n")
    })
    .await;
    checking.shutdown().await;
    assert_eq!(fixture.clean_ups(), 1);
}

async fn wire_status(handler: &ControlHandler, ctx: &RouteCtx, refresh: bool) -> Frame {
    let replies = handler
        .handle_control_frame(ctx, request(UpdatesStatusRequest::new(refresh)))
        .await
        .unwrap();
    let [reply]: [Frame; 1] = replies.try_into().expect("one status reply");
    assert_eq!(reply.header.ty, FrameType::Response);
    reply
}

async fn wire_refresh(handler: &ControlHandler, ctx: &RouteCtx) -> UpdatesStatusReply {
    serde_json::from_slice(&wire_status(handler, ctx, true).await.body).unwrap()
}

async fn assert_wire_report(handler: &ControlHandler, report: &Value) {
    let (ctx, mut rx) = control_connection(99);
    let reply: Value =
        serde_json::from_slice(&wire_status(handler, &ctx, false).await.body).unwrap();
    assert_eq!(&reply["report"], report);
    assert!(reply.get("refresh").is_none());
    assert!(handler
        .handle_control_frame(&ctx, request(UpdatesWatchRequest::new()))
        .await
        .unwrap()
        .is_empty());
    let opening = ready(|| rx.try_recv().ok()).await;
    assert_eq!(opening.header.ty, FrameType::StreamData);
    let body: Value = serde_json::from_slice(&opening.body).unwrap();
    assert_eq!(body, json!({"kind":"status", "status":reply}));
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

fn chrome_finish_report(fix: &str) -> Value {
    let mut report = future_report(false);
    report["still_to_do"] = json!([{
        "code": "chrome_extension", "name": "Browser and Computer Use", "module_id": "cerebellum",
        "fix": fix, "sentence": "The extension for your own Chrome isn't up to date yet.",
        "future_field": true,
    }]);
    report
}

#[tokio::test(start_paused = true)]
async fn chrome_finish_runs_after_check_and_rechecks_at_once() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture.source(&chrome_finish_report("upgrade"));
    fs::write(fixture.root.join("done"), future_report(false).to_string()).unwrap();
    fixture.ck(r#"
if [ "$*" = "upgrade --finish" ]; then
    printf 'finished\n' >> "$home/finishes"
    /bin/mv "$home/done" "$home/source"
    echo '{"result":"finished","changed":true}'
else
    /bin/cat "$home/source"
fi"#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    let before = next(&mut watch).await;
    let after = next(&mut watch).await;
    assert!(before
        .report
        .as_ref()
        .unwrap()
        .extra
        .contains_key("still_to_do"));
    assert!(!after
        .report
        .as_ref()
        .unwrap()
        .extra
        .contains_key("still_to_do"));
    assert_eq!(fixture.lines("finishes"), 1);
    checks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn chrome_finish_failure_waits_an_hour_before_trying_again() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let report = chrome_finish_report("upgrade");
    fixture.source(&report);
    fixture.ck(r#"
if [ "$*" = "upgrade --finish" ]; then
    printf 'tried\n' >> "$home/finishes"
    exit 2
fi
/bin/cat "$home/source""#);
    let checks = fixture.publish();
    ready(|| (fixture.clean_ups() == 1).then_some(())).await;
    assert_eq!(fixture.lines("finishes"), 1);
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    assert_wire_report(&handler, &report).await;

    time::advance(Duration::from_secs(60 * 60 - 1)).await;
    ready(|| (fixture.clean_ups() == 2).then_some(())).await;
    assert_eq!(fixture.lines("finishes"), 1);
    time::advance(Duration::from_secs(10 * 60)).await;
    ready(|| (fixture.clean_ups() == 3).then_some(())).await;
    assert_eq!(fixture.lines("finishes"), 2);
    checks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn chrome_finish_never_runs_for_setup_or_unknown_fixes() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let mut report = chrome_finish_report("setup");
    report["still_to_do"][0]["part"] = json!("cerebellum");
    let notes = report["still_to_do"].as_array_mut().unwrap();
    notes.push(json!({"fix": "future_fix", "sentence": "Future work."}));
    notes.push(json!({"code": "manual", "sentence": "Do it yourself."}));
    fixture.source(&report);
    fixture.ck(r#"
if [ "$*" = "upgrade --finish" ]; then
    printf 'tried\n' >> "$home/finishes"
    exit 2
fi
/bin/cat "$home/source""#);
    let checks = fixture.publish();
    ready(|| (fixture.clean_ups() == 1).then_some(())).await;
    assert_eq!(fixture.lines("finishes"), 0);
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    assert_wire_report(&handler, &report).await;
    checks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn full_upgrade_notes_report_reaches_status_and_watch() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    let mut report = future_report(false);
    let limit = 1024 * 1024;
    let initial = "# New\n\n- ".to_owned() + &"a".repeat(16_128);
    let mut rows: Vec<_> = (0..8)
        .map(|part| {
            let entries: Vec<_> = (1..=8).rev().map(|n| json!({
                "version": format!("1.0.{n}"), "published_at": "2026-12-30T12:15:00Z", "notes": initial,
            })).collect();
            json!({
                "id": format!("part-{part}"), "name": format!("Part {part}"), "from": "1.0.0", "to": "1.0.8",
                "finish": "module_restart", "notes_url": null, "changelog": {"entries": entries},
            })
        })
        .collect();
    let notes_bytes = rows
        .iter()
        .map(|row| b",\"changelog\":".len() + serde_json::to_vec(&row["changelog"]).unwrap().len())
        .sum::<usize>();
    let mut remaining = limit - notes_bytes;
    for row in &mut rows {
        for entry in row["changelog"]["entries"].as_array_mut().unwrap() {
            let count = remaining.min(16 * 1024 - initial.len());
            entry["notes"] = json!(initial.clone() + &"a".repeat(count));
            remaining -= count;
        }
    }
    assert_eq!(remaining, 0, "the fixture spends the entire notes budget");
    report["updates"] = json!(rows);
    let bytes = serde_json::to_vec(&report).unwrap().len();
    assert!(bytes > limit && bytes < subc_protocol::MAX_DELIVERED_FRAME_LEN);

    fixture.source(&report);
    fixture.ck(r#"/bin/cat "$home/source""#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    let status = next(&mut watch).await;
    let received = status.report.as_ref().unwrap();
    assert_eq!(
        received.index.reason, None,
        "the service rejected ck's full report"
    );
    assert_eq!(serde_json::to_value(received).unwrap(), report);
    assert_wire_report(&handler, &report).await;
    checks.shutdown().await;
}

fn assert_failure(status: &UpdatesStatus, code: &str, observations: Option<&Value>) {
    assert!(!status.refreshing);
    let report = serde_json::to_value(status.report.as_ref().unwrap()).unwrap();
    let reason = &report["index"]["reason"];
    assert_eq!(reason["code"], code);
    assert!(!reason["message"].as_str().unwrap().is_empty());
    assert_eq!(
        report,
        json!({
            "schema": "ck.upgrade.check/v1",
            "checked_at_ms": WALL_TIME,
            "index": {"state": "unavailable", "signed_at_ms": null, "reason": reason},
            "plan_digest": null,
            "updates": [], "held": [],
            "app": observations.map_or(Value::Null, |v| v["app"].clone()),
            "unmanaged": observations.map_or_else(|| json!([]), |v| v["unmanaged"].clone()),
        })
    );
}

async fn first_failure(fixture: &Fixture, code: &str) {
    let (opening, mut watch) = fixture.updates.subscribe();
    assert_eq!(*opening, UpdatesStatus::new(None, true));
    let checks = fixture.publish();
    let end = next(&mut watch).await;
    assert_failure(&end, code, None);
    assert_eq!(fixture.updates.snapshot(), *end);
    assert_eq!(
        fixture.updates.status(true).refresh,
        Some(UpdatesRefresh::Throttled)
    );
    checks.shutdown().await;
    assert_eq!(
        serde_json::from_slice::<UpgradeCheckReport>(
            &fs::read(fixture.root.join(REPORT_FILE)).unwrap()
        )
        .unwrap(),
        end.report.clone().unwrap()
    );
}

#[tokio::test(start_paused = true)]
async fn missing_ck_is_reported() {
    let _time = ManualTime::new();
    first_failure(&Fixture::new(), "ck_missing").await;
}

#[tokio::test(start_paused = true)]
async fn existing_ck_that_cannot_execute_is_unreadable() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fs::write(&fixture.ck, "#!/bin/sh\nexit 0").unwrap();
    fs::set_permissions(&fixture.ck, fs::Permissions::from_mode(0o600)).unwrap();
    first_failure(&fixture, "check_unreadable").await;
    let bad_interpreter = Fixture::new();
    fs::write(
        &bad_interpreter.ck,
        format!(
            "#!{}\n",
            bad_interpreter.root.join("missing-interpreter").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&bad_interpreter.ck, fs::Permissions::from_mode(0o700)).unwrap();
    first_failure(&bad_interpreter, "check_unreadable").await;
}

#[tokio::test(start_paused = true)]
async fn invalid_schema_missing_key_garbage_trailing_output_and_nonzero_exit_are_unreadable() {
    let _time = ManualTime::new();
    let valid = future_report(false);
    let mut bad_schema = valid.clone();
    bad_schema["schema"] = json!("ck.upgrade.check/v2");
    let mut missing_key = valid.clone();
    missing_key.as_object_mut().unwrap().remove("plan_digest");
    for (source, script) in [
        (&bad_schema, r#"/bin/cat "$home/source""#),
        (&missing_key, r#"/bin/cat "$home/source""#),
        (&valid, "printf garbage"),
        (&valid, r#"/bin/cat "$home/source"; printf '\n{}'"#),
        (&valid, r#"/bin/cat "$home/source"; exit 9"#),
    ] {
        let fixture = Fixture::new();
        fixture.ck(script);
        fixture.source(source);
        first_failure(&fixture, "check_unreadable").await;
        assert_eq!(fixture.starts(), 1, "{script}");
    }
}

fn recorded_pid(path: &Path) -> Option<Pid> {
    let text = fs::read_to_string(path).ok()?;
    Pid::from_raw(text.trim().parse().ok()?)
}

fn assert_reaped(pid: Pid) {
    assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
}

#[tokio::test(start_paused = true)]
async fn stdout_over_the_cap_finishes_and_reaps_ck_before_the_deadline() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture.ck(&format!(
        r#"
printf '%s\n' "$$" > "$home/pid"
i=0
while [ "$i" -le {} ]; do
    printf '%01024d' 0
    i=$((i + 1))
done
exec /bin/sleep 600
"#,
        STDOUT_CAP / 1024
    ));
    let start = Instant::now();
    first_failure(&fixture, "check_unreadable").await;
    assert!(start.elapsed() < CHECK_DEADLINE);
    assert_reaped(recorded_pid(&fixture.root.join("pid")).unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_hanging_child_is_killed_and_reaped_at_the_deadline() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture.ck(r#"printf '%s\n' "$$" > "$home/pid"; exec /bin/sleep 600"#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    let pid = ready(|| recorded_pid(&fixture.root.join("pid"))).await;
    time::advance(CHECK_DEADLINE - Duration::from_secs(1)).await;
    assert!(fixture.updates.snapshot().refreshing);
    assert!(test_kill_process(pid).is_ok());
    time::advance(Duration::from_secs(1)).await;
    assert_failure(next(&mut watch).await.as_ref(), "check_timeout", None);
    assert_reaped(pid);
    checks.shutdown().await;
}

/// The clean-up belongs to the schedule, not to an update that was found: without
/// a network the check fails, and on most days there is nothing new.
#[tokio::test(start_paused = true)]
async fn every_check_is_followed_by_a_clean_up_whatever_it_found() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let mut nothing_new = future_report(false);
    nothing_new["updates"] = json!([]);
    fixture.source(&nothing_new);
    fixture.ck(r#"/bin/cat "$home/source""#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    next(&mut watch).await;
    ready(|| (fixture.clean_ups() == 1).then_some(())).await;

    fixture.ck("exit 9");
    for clean_ups in 2..4 {
        time::advance(CHECK_INTERVAL).await;
        ready(|| (fixture.clean_ups() == clean_ups).then_some(())).await;
        assert_eq!(fixture.starts(), clean_ups);
    }

    // It doesn't hold up a service that stops.
    fs::write(fixture.root.join("clean-up-hangs"), "").unwrap();
    time::advance(CHECK_INTERVAL).await;
    ready(|| (fixture.clean_ups() == 4).then_some(())).await;
    checks.shutdown().await;
}

/// Counts how often a check asks for a newer list of signing keys.
#[derive(Debug, Default)]
struct KeyList {
    refreshes: AtomicUsize,
    hangs: AtomicBool,
}

impl KeyListSource for KeyList {
    fn local(&self) -> Result<Option<String>, crate::bootstrap::KeyListReadError> {
        unreachable!("a check only asks for a newer list")
    }

    fn refresh(&self) -> (Option<String>, subc_protocol::session::TrustKeysRefresh) {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        let started = std::time::Instant::now();
        while self.hangs.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(2));
        }
        (None, subc_protocol::session::TrustKeysRefresh::Failed)
    }
}

#[tokio::test(start_paused = true)]
async fn every_check_asks_for_newer_signing_keys_whatever_it_found() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture.source(&future_report(false));
    fixture.ck(r#"/bin/cat "$home/source""#);
    let keys = Arc::new(KeyList::default());
    fixture.updates.refresh_key_list_of(keys.clone());
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    next(&mut watch).await;
    ready(|| (fixture.clean_ups() == 1).then_some(())).await;
    assert_eq!(keys.refreshes.load(Ordering::SeqCst), 1);

    fixture.ck("exit 9");
    time::advance(CHECK_INTERVAL).await;
    ready(|| (fixture.clean_ups() == 2).then_some(())).await;
    assert_eq!(keys.refreshes.load(Ordering::SeqCst), 2);

    // A download that hangs doesn't hold up a service that stops.
    keys.hangs.store(true, Ordering::SeqCst);
    time::advance(CHECK_INTERVAL).await;
    ready(|| (keys.refreshes.load(Ordering::SeqCst) == 3).then_some(())).await;
    checks.shutdown().await;
    assert_eq!(fixture.clean_ups(), 2);
    keys.hangs.store(false, Ordering::SeqCst);
}

// Only this fixture writes the pid of the descendant it started. The runner
// must not signal it when the pipe deadline expires, so the test cleans it up.
struct Grandchild(Pid);

impl Drop for Grandchild {
    fn drop(&mut self) {
        let _ = kill_process(self.0, Signal::KILL);
    }
}

#[tokio::test(start_paused = true)]
async fn reaping_ck_does_not_end_the_deadline_while_a_grandchild_holds_stdout_open() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture.source(&future_report(false));
    fixture.ck(r#"
    printf '%s\n' "$$" > "$home/pid"
    /bin/sleep 600 &
    printf '%s\n' "$!" > "$home/grandchild"
    /bin/cat "$home/source"
    "#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    let grandchild = Grandchild(ready(|| recorded_pid(&fixture.root.join("grandchild"))).await);
    let pid = recorded_pid(&fixture.root.join("pid")).unwrap();
    ready(|| (test_kill_process(pid) == Err(rustix::io::Errno::SRCH)).then_some(())).await;
    time::advance(CHECK_DEADLINE - Duration::from_secs(1)).await;
    assert!(fixture.updates.snapshot().report.is_none());
    time::advance(Duration::from_secs(1)).await;
    assert_failure(next(&mut watch).await.as_ref(), "check_timeout", None);
    assert!(test_kill_process(grandchild.0).is_ok());
    drop(grandchild);
    checks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn orderly_stop_reaps_a_running_child_without_waiting_for_its_deadline() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    fixture.ck(r#"printf '%s\n' "$$" > "$home/pid"; exec /bin/sleep 600"#);
    let checks = fixture.publish();
    let pid = ready(|| recorded_pid(&fixture.root.join("pid"))).await;
    let stop = tokio::spawn(checks.shutdown());
    ready(|| stop.is_finished().then_some(())).await;
    stop.await.unwrap();
    assert_reaped(pid);
    assert!(!fixture.root.join(REPORT_FILE).exists());
}

#[tokio::test]
async fn bootstrap_waits_for_publication_and_reaps_the_check_on_sigterm() {
    use crate::bootstrap::{self, BootstrapConfig};

    const ISOLATED: &str = "SUBC_TEST_UPDATE_BOOTSTRAP_PARENT";
    let fixture = Fixture::new();
    let parent = std::process::id();
    if let Some(launcher) = std::env::var_os(ISOLATED) {
        assert_ne!(launcher.to_str().unwrap().parse::<u32>().unwrap(), parent);
    } else {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "updates::tests::process::bootstrap_waits_for_publication_and_reaps_the_check_on_sigterm"])
            .env(ISOLATED, parent.to_string())
            .env("XDG_DATA_HOME", fixture.root.join("data"))
            .env("XDG_CONFIG_HOME", fixture.root.join("config"))
            .env("XDG_RUNTIME_DIR", fixture.root.join("runtime"))
            .env("HOME", fixture.root.join("home"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}\n{stderr}"
        );
        return;
    }

    fixture.ck(r#"
    [ "$2" = "$home/published file.json" ] && [ -f "$2" ] || exit 8
    printf '%s\n' "$$" > "$home/pid"
    exec /bin/sleep 600
    "#);
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    bootstrap::connection_file_write_hook::install(&fixture.published, move || {
        entered_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(15)).unwrap();
    });
    let mut config = BootstrapConfig::new(&fixture.published, 0)
        .with_live_children_record(fixture.root.join("live-children.json"));
    config.test_updates_ck = Some(fixture.ck.clone());
    let daemon = tokio::spawn(bootstrap::run_with_config(config));
    time::timeout(Duration::from_secs(15), entered_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(!fixture.published.exists());
    assert_eq!(fixture.starts(), 0);
    release_tx.send(()).unwrap();
    let pid = ready(|| recorded_pid(&fixture.root.join("pid"))).await;
    assert_eq!(fixture.starts(), 1);
    kill_process(
        Pid::from_raw(parent.try_into().unwrap()).unwrap(),
        Signal::TERM,
    )
    .unwrap();
    time::timeout(Duration::from_secs(15), daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_reaped(pid);
}

#[tokio::test(start_paused = true)]
async fn published_checks_keep_both_future_reports_intact_and_reuse_only_the_last_parsed_observations(
) {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    let (ctx, _rx) = control_connection(1);
    let first = future_report(false);
    let second = future_report(true);
    fixture.source(&first);
    fixture.ck(r#"
    [ "$#" = 6 ] && [ "$1" = --subc ] && [ "$2" = "$home/published file.json" ] &&
    [ -f "$2" ] && [ "$3" = --json ] && [ "$4" = upgrade ] && [ "$5" = --check ] && [ "$6" = --report ] || exit 8
    if IFS= read -r line; then exit 9; fi
    printf 'diagnostic\n' >&2
    /bin/cat "$home/source"
    "#);
    let (opening, mut watch) = fixture.updates.subscribe();
    assert_eq!(*opening, UpdatesStatus::new(None, true));
    for _ in 0..3 {
        let reply = wire_refresh(&handler, &ctx).await;
        assert_eq!(reply.refresh, Some(UpdatesRefresh::Pending));
        assert_eq!(reply.status, UpdatesStatus::new(None, true));
    }
    time::advance(CHECK_INTERVAL).await;
    assert_eq!(fixture.starts(), 0);
    let checks = fixture.publish();
    let end = next(&mut watch).await;
    assert_eq!(fixture.starts(), 1);
    assert!(!end.refreshing);
    assert_eq!(serde_json::to_value(&end.report).unwrap(), first);
    assert_eq!(fixture.updates.snapshot(), *end);
    assert_wire_report(&handler, &first).await;

    fixture.source(&second);
    time::advance(CHECK_INTERVAL - Duration::from_secs(1)).await;
    assert!(matches!(
        watch.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(fixture.starts(), 1);
    time::advance(Duration::from_secs(1)).await;
    let start = next(&mut watch).await;
    assert!(start.refreshing);
    assert_eq!(serde_json::to_value(&start.report).unwrap(), first);
    let end = next(&mut watch).await;
    assert!(!end.refreshing);
    assert_eq!(serde_json::to_value(&end.report).unwrap(), second);
    assert_eq!(fixture.updates.snapshot(), *end);
    assert_wire_report(&handler, &second).await;

    fs::remove_file(&fixture.ck).unwrap();
    time::advance(REFRESH_INTERVAL).await;
    assert_eq!(
        wire_refresh(&handler, &ctx).await.refresh,
        Some(UpdatesRefresh::Started)
    );
    assert!(next(&mut watch).await.refreshing);
    assert_failure(next(&mut watch).await.as_ref(), "ck_missing", Some(&second));

    fixture.ck(r#"printf '%s\n' "$$" > "$home/pid"; exec /bin/sleep 600"#);
    time::advance(REFRESH_INTERVAL).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(4));
    let mut refreshes = tokio::task::JoinSet::new();
    for id in 2..6 {
        let (barrier, handler) = (Arc::clone(&barrier), handler.clone());
        refreshes.spawn(async move {
            let (ctx, _rx) = control_connection(id);
            barrier.wait().await;
            wire_refresh(&handler, &ctx).await
        });
    }
    let mut started = 0;
    while let Some(outcome) = refreshes.join_next().await {
        let reply = outcome.unwrap();
        assert!(reply.status.refreshing);
        match reply.refresh {
            Some(UpdatesRefresh::Started) => started += 1,
            Some(UpdatesRefresh::Running) => {}
            other => panic!("unexpected concurrent refresh: {other:?}"),
        }
    }
    assert_eq!(started, 1);
    assert!(next(&mut watch).await.refreshing);
    let pid = ready(|| recorded_pid(&fixture.root.join("pid"))).await;
    assert_eq!(fixture.starts(), 3);
    time::advance(CHECK_DEADLINE).await;
    let end = next(&mut watch).await;
    assert_failure(&end, "check_timeout", Some(&second));
    assert_reaped(pid);

    // The failed refresh moved the periodic deadline, which is not based on
    // the first attempt, the previous periodic check, or the refresh's start.
    time::advance(CHECK_INTERVAL - Duration::from_secs(1)).await;
    assert!(!fixture.updates.snapshot().refreshing);
    assert_eq!(fixture.starts(), 3);
    fixture.ck("printf garbage");
    time::advance(Duration::from_secs(1)).await;
    assert!(next(&mut watch).await.refreshing);
    assert_failure(
        next(&mut watch).await.as_ref(),
        "check_unreadable",
        Some(&second),
    );
    assert_eq!(fixture.starts(), 4);
    checks.shutdown().await;
}

fn keep_app(root: &Path, version: &str) {
    let folder = waiting_app::folder(root).join("ab");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(waiting_app::ARCHIVE), "archive").unwrap();
    let record = json!({"version": version, "target": "any", "archive_sha256": "ab",
        "index_pair_sha256": "cd", "verified_at_ms": 7});
    fs::write(folder.join(waiting_app::RECORD), record.to_string()).unwrap();
}

fn place_result(root: &Path, contents: &str) {
    let path = waiting_app::result_file(root);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// What `ck` changed on this computer shows at once. Only the look at the
/// network waits until a minute after the last one, and runs once for all the
/// requests in between.
#[tokio::test(start_paused = true)]
async fn a_placement_right_after_a_check_is_visible_at_once_without_another_check() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let install = fixture.root.join("install");
    fixture.updates.read_app_records_in(install.clone());
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    let (ctx, _rx) = control_connection(1);
    let mut first = future_report(false);
    first["app"] = json!({"installed": "0.1.0", "staged": null, "restart_needed": false});
    fixture.source(&first);
    fixture.ck(r#"/bin/cat "$home/source""#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    let checked = next(&mut watch).await;
    assert_eq!(fixture.starts(), 1);
    // The next real check would show something else, so nothing below can come
    // from one.
    let mut later = first.clone();
    later["checked_at_ms"] = json!(99);
    fixture.source(&later);

    keep_app(&install, "0.2.0");
    let result = json!({"version": "0.2.0", "sha256": "ab", "state": "waiting",
        "reason": "app_running", "at_ms": 8, "error": null});
    place_result(&install, &result.to_string());
    let reply = wire_refresh(&handler, &ctx).await;
    assert_eq!(reply.refresh, Some(UpdatesRefresh::Throttled));
    let waiting = next(&mut watch).await;
    assert!(!waiting.refreshing);
    let report = waiting.report.as_ref().unwrap();
    let app = report.app.as_ref().unwrap();
    assert_eq!(app.staged.as_ref().unwrap().version, "0.2.0");
    assert!(app.restart_needed);
    assert_eq!(waiting.app_placement.as_ref(), Some(&result));
    assert_eq!(
        report.checked_at_ms,
        checked.report.as_ref().unwrap().checked_at_ms
    );
    assert_eq!(fixture.updates.snapshot(), *waiting);

    // Placed: nothing waits any more.
    fs::remove_dir_all(waiting_app::folder(&install)).unwrap();
    place_result(&install, &result.to_string().replace("waiting", "placed"));
    for _ in 0..3 {
        let reply = wire_refresh(&handler, &ctx).await;
        assert_eq!(reply.refresh, Some(UpdatesRefresh::Throttled));
    }
    let placed = next(&mut watch).await;
    let app = placed.report.as_ref().unwrap().app.as_ref().unwrap();
    assert!(app.staged.is_none() && !app.restart_needed);
    assert_eq!(placed.app_placement.as_ref().unwrap()["state"], "placed");

    // A damaged record changes nothing.
    place_result(&install, "{");
    wire_refresh(&handler, &ctx).await;
    ready(|| (!fixture.updates.state.lock().unwrap().read_records).then_some(())).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert_eq!(fixture.updates.snapshot(), *placed);
    assert_eq!(fixture.starts(), 1);

    time::advance(REFRESH_INTERVAL - Duration::from_secs(1)).await;
    assert_eq!(fixture.starts(), 1);
    time::advance(Duration::from_secs(1)).await;
    assert!(next(&mut watch).await.refreshing);
    let end = next(&mut watch).await;
    assert_eq!(end.report.as_ref().unwrap().checked_at_ms, 99);
    assert_eq!(fixture.starts(), 2);
    time::advance(CHECK_INTERVAL - Duration::from_secs(1)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert_eq!(fixture.starts(), 2);
    checks.shutdown().await;
}

/// The last check listed what the update has installed since. Without a new check
/// the app would go on offering it for up to a minute.
#[tokio::test(start_paused = true)]
async fn an_update_that_ended_after_the_last_check_is_followed_by_one_check_at_once() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let install = fixture.root.join("install");
    fixture.updates.read_app_records_in(install.clone());
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    let (ctx, _rx) = control_connection(1);
    let mut report = future_report(false);
    report["checked_at_ms"] = json!(1_000);
    report["app"] = json!({"installed": "0.1.0", "staged": null, "restart_needed": false});
    fixture.source(&report);
    fixture.ck(r#"/bin/cat "$home/source""#);
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    next(&mut watch).await;
    assert_eq!(fixture.starts(), 1);

    let run = |id: &str, ended_ms: u64| {
        let file = update_runs::file(&install, id);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let lines = [
            json!({"type": "start", "at_ms": 900, "plan_digest": "ab", "run_id": id}),
            json!({"type": "end", "at_ms": ended_ms, "exit_code": 0,
                "upgrade": {"app": null, "result": "updated", "undo": null}}),
        ];
        fs::write(file, lines.map(|line| format!("{line}\n")).concat()).unwrap();
    };

    ready(|| (fixture.clean_ups() == 1).then_some(())).await;

    // The last check saw what this update left behind.
    run("20261226T183000Z-0001", 1_000);
    let reply = wire_refresh(&handler, &ctx).await;
    assert_eq!(reply.refresh, Some(UpdatesRefresh::Throttled));
    assert_eq!(
        next(&mut watch).await.apply.as_ref().unwrap()["state"],
        "succeeded"
    );
    settle().await;
    assert_eq!(fixture.starts(), 1);

    // This one ended after it. No time passes until the next check ends.
    run("20261226T183400Z-0002", 1_001);
    let reply = wire_refresh(&handler, &ctx).await;
    assert_eq!(reply.refresh, Some(UpdatesRefresh::Throttled));
    let recorded = next(&mut watch).await;
    assert_eq!(recorded.apply.as_ref().unwrap()["finished_at_ms"], 1_001);
    assert!(next(&mut watch).await.refreshing);
    assert!(!next(&mut watch).await.refreshing);
    assert_eq!(fixture.starts(), 2);

    // By that check's clock the update still ended later. It gets no second one.
    wire_refresh(&handler, &ctx).await;
    settle().await;
    assert_eq!(fixture.starts(), 2);
    // A clean-up would stand in the way of an undo of that update.
    assert_eq!(fixture.clean_ups(), 1);
    checks.shutdown().await;
}

#[tokio::test]
async fn updates_status_passes_on_worse_only_when_ck_wrote_it() {
    let fixture = Fixture::new();
    fixture
        .updates
        .read_app_records_in(fixture.root.to_path_buf());
    let report = serde_json::from_value(future_report(false)).unwrap();
    fixture
        .updates
        .state
        .lock()
        .unwrap()
        .publish(UpdatesStatus::new(Some(report), false));
    let handler = ControlHandler::default().with_updates(Arc::clone(&fixture.updates));
    let (ctx, _) = control_connection(1);
    let path = update_runs::file(&fixture.root, "20261226T183000Z-0001");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut example = None;
    for worse in [None, Some(json!([])), Some(json!(["broca"]))] {
        let mut upgrade = json!({"result": "updated"});
        if let Some(worse) = &worse {
            upgrade["worse"] = worse.clone();
        }
        let start = json!({"type": "start", "at_ms": 900, "plan_digest": "ab"});
        let end = json!({"type": "end", "at_ms": 1_000, "upgrade": upgrade});
        fs::write(&path, format!("{start}\n{end}\n")).unwrap();
        let frame = wire_status(&handler, &ctx, false).await;
        let wire: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(wire["apply"].get("worse"), worse.as_ref());
        assert_eq!(wire["report"]["apply"], wire["apply"]);
        example = Some(wire);
    }

    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/updates-v1/daemon-update-worse.json");
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&example.unwrap()).unwrap()
    );
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&sample, &body).unwrap();
    }
    assert_eq!(fs::read_to_string(sample).unwrap(), body);
}

/// Let the service act on everything it was asked, without the paused clock moving.
/// It reads files on other threads, so that takes real time.
async fn settle() {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(400) {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_diagnostic_rename_failure_does_not_hide_the_new_report() {
    let _time = ManualTime::new();
    let fixture = Fixture::new();
    let report = future_report(false);
    fixture.source(&report);
    fixture.ck(r#"/bin/cat "$home/source""#);
    let blocked = fixture.root.join(REPORT_FILE);
    fs::create_dir(&blocked).unwrap();
    let (_, mut watch) = fixture.updates.subscribe();
    let checks = fixture.publish();
    let end = next(&mut watch).await;
    checks.shutdown().await;
    assert!(!end.refreshing);
    assert_eq!(serde_json::to_value(&end.report).unwrap(), report);
    assert_eq!(fixture.updates.snapshot(), *end);
    assert!(blocked.is_dir());
    assert!(!fs::read_dir(&*fixture.root).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")
    }));
}
