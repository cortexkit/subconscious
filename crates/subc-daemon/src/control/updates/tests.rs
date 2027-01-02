use super::*;
use crate::{operator_apps::OperatorAppStamp, router::OutboundFrame, FrameSink};
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use subc_protocol::ErrorBody;
use tokio::{sync::mpsc, time};

#[cfg(all(unix, feature = "test-support"))]
mod worse;

const MINUTE: Duration = Duration::from_secs(60);

fn connection(id: u64, capacity: usize) -> (RouteCtx, mpsc::Receiver<OutboundFrame>) {
    let (tx, rx) = mpsc::channel(capacity);
    (
        RouteCtx {
            connection_id: ConnectionId::new(id),
            egress: FrameSink::new(tx),
        },
        rx,
    )
}

fn frame(ty: FrameType, corr: u64, body: Vec<u8>) -> Frame {
    Frame::build(ty, control_flags(), 0, 0, corr, body).unwrap()
}

async fn request(handler: &ControlHandler, ctx: &RouteCtx, corr: u64, body: Value) -> Vec<Frame> {
    handler
        .handle_control_frame(
            ctx,
            frame(FrameType::Request, corr, body.to_string().into_bytes()),
        )
        .await
        .unwrap()
}

async fn watch(handler: &ControlHandler, ctx: &RouteCtx, corr: u64) {
    assert!(request(handler, ctx, corr, json!({"op":"updates.watch"}))
        .await
        .is_empty());
}

async fn cancel(handler: &ControlHandler, ctx: &RouteCtx, corr: u64) -> Vec<Frame> {
    handler
        .handle_control_frame(ctx, frame(FrameType::Cancel, corr, vec![]))
        .await
        .unwrap()
}

async fn next(rx: &mut mpsc::Receiver<OutboundFrame>) -> OutboundFrame {
    // Keep paused time still while the diagnostic file writer runs on a
    // blocking thread. Wall time here only guards against a hung fixture.
    let start = std::time::Instant::now();
    loop {
        match rx.try_recv() {
            Ok(frame) => return frame,
            Err(mpsc::error::TryRecvError::Disconnected) => panic!("writer disconnected"),
            Err(mpsc::error::TryRecvError::Empty) => {}
        }
        assert!(start.elapsed() < Duration::from_secs(15), "no watch frame");
        tokio::task::yield_now().await;
    }
}

async fn event(rx: &mut mpsc::Receiver<OutboundFrame>, corr: u64) -> Value {
    let mut outbound = next(rx).await;
    assert_eq!(outbound.header.ty, FrameType::StreamData);
    assert_eq!(outbound.header.channel, 0);
    assert_eq!(outbound.header.epoch, 0);
    assert_eq!(outbound.header.corr, corr);
    assert!(!outbound.header.flags.is_last());
    let body: Value = serde_json::from_slice(&outbound.body).unwrap();
    assert_eq!(body["kind"], "status");
    assert!(body["status"].get("refresh").is_none());
    outbound.flushed.take().unwrap().send(()).unwrap();
    body["status"].clone()
}

fn assert_error(reply: &Frame, corr: u64, code: &str) {
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(reply.header.channel, 0);
    assert_eq!(reply.header.corr, corr);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&reply.body)
            .unwrap()
            .code,
        code
    );
}

struct Fixture {
    root: ScratchDir,
    handler: ControlHandler,
}

impl Fixture {
    fn new() -> Self {
        static CHECKED_AT: AtomicU64 = AtomicU64::new(0);
        let root = ScratchDir::new("updates-control");
        let service = crate::updates::Updates::new(None, Some(root.to_path_buf()), || {
            CHECKED_AT.fetch_add(1, Ordering::Relaxed)
        });
        let handler = ControlHandler::default().with_updates(service);
        Self { root, handler }
    }

    fn publish(&self) -> crate::updates::RunningChecks {
        let connection_file: PathBuf = self.root.join("connection.json");
        std::fs::write(&connection_file, "published").unwrap();
        self.handler
            .updates
            .start_after_publication(connection_file)
            .unwrap()
    }

    async fn refresh(&self, ctx: &RouteCtx) -> Value {
        let replies = request(
            &self.handler,
            ctx,
            4,
            json!({"op":"updates.status", "refresh":true}),
        )
        .await;
        let [reply] = &replies[..] else {
            panic!("one status reply expected")
        };
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(reply.header.channel, 0);
        assert_eq!(reply.header.corr, 4);
        serde_json::from_slice(&reply.body).unwrap()
    }
}

#[tokio::test]
async fn status_and_watch_are_reads_for_direct_and_operator_app_connections() {
    let fixture = Fixture::new();
    let handler = &fixture.handler;
    let (direct, mut direct_rx) = connection(1, 8);
    let (app, mut app_rx) = connection(2, 8);
    handler.operator_apps.lock().unwrap().insert(
        app.connection_id,
        OperatorAppStamp::fixture("alfonso-desktop", std::process::id()),
    );
    let expected =
        json!({"report":null, "refreshing":true, "apply":null, "app_placement":null, "undo":null});
    for (ctx, rx) in [(&direct, &mut direct_rx), (&app, &mut app_rx)] {
        for body in [
            json!({"op":"updates.status"}),
            json!({"op":"updates.status", "refresh":false}),
        ] {
            let replies = request(handler, ctx, 7, body).await;
            let [reply] = &replies[..] else {
                panic!("one status reply expected")
            };
            assert_eq!(reply.header.ty, FrameType::Response);
            assert_eq!(reply.header.channel, 0);
            assert_eq!(reply.header.corr, 7);
            assert_eq!(
                serde_json::from_slice::<Value>(&reply.body).unwrap(),
                expected
            );
        }
        let mut pending = expected.clone();
        pending["refresh"] = json!("pending");
        assert_eq!(fixture.refresh(ctx).await, pending);
        let invalid = request(
            handler,
            ctx,
            6,
            json!({"op":"updates.status", "refresh":"true"}),
        )
        .await;
        assert_error(&invalid[0], 6, "invalid_control_body");
        watch(handler, ctx, 8).await;
        assert_eq!(event(rx, 8).await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn watch_opens_at_capture_then_replays_both_changes_and_cancels_by_connection_and_correlation(
) {
    let fixture = Fixture::new();
    let handler = &fixture.handler;
    let (slow, mut slow_rx) = connection(1, 1);
    let (fast, mut fast_rx) = connection(2, 8);
    watch(handler, &fast, 8).await;
    let opening = event(&mut fast_rx, 8).await;
    assert!(opening["report"].is_null());
    assert_eq!(opening["refreshing"], true);
    let checks = fixture.publish();
    let first = event(&mut fast_rx, 8).await;
    assert_eq!(
        first["report"]["index"]["reason"]["code"],
        "check_unreadable"
    );
    assert_eq!(first["refreshing"], false);

    // Hold the opening behind a full writer queue after registration. The
    // first check predates capture; the next start and finish do not.
    slow.egress
        .try_send(frame(FrameType::Pong, 1, vec![]))
        .unwrap();
    watch(handler, &slow, 8).await;
    let duplicate = request(handler, &slow, 8, json!({"op":"updates.watch"})).await;
    assert_error(&duplicate[0], 8, "duplicate_subscription");
    time::advance(MINUTE).await;
    let reply = fixture.refresh(&fast).await;
    assert_eq!(reply["refresh"], "started");
    assert_eq!(reply["refreshing"], true);
    let start = event(&mut fast_rx, 8).await;
    assert_eq!(start["report"], first["report"]);
    assert_eq!(start["refreshing"], true);
    let finish = event(&mut fast_rx, 8).await;
    assert_ne!(finish["report"], first["report"]);
    assert_eq!(finish["refreshing"], false);

    assert_eq!(next(&mut slow_rx).await.header.ty, FrameType::Pong);
    for expected in [first, start, finish] {
        assert_eq!(event(&mut slow_rx, 8).await, expected);
    }
    let wrong = cancel(handler, &slow, 9).await;
    assert_error(&wrong[0], 9, "unknown_subscription");
    assert!(cancel(handler, &slow, 8).await.is_empty());
    assert_error(
        &cancel(handler, &slow, 8).await[0],
        8,
        "unknown_subscription",
    );
    time::advance(MINUTE).await;
    assert_eq!(fixture.refresh(&fast).await["refresh"], "started");
    assert_eq!(event(&mut fast_rx, 8).await["refreshing"], true);
    assert_eq!(event(&mut fast_rx, 8).await["refreshing"], false);
    assert!(slow_rx.try_recv().is_err());
    checks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn watch_drains_four_queued_events_before_lagged_and_reopens_at_the_current_snapshot() {
    let fixture = Fixture::new();
    let handler = &fixture.handler;
    let (slow, mut slow_rx) = connection(1, 1);
    let (fast, mut fast_rx) = connection(2, 8);
    watch(handler, &slow, 8).await;
    // Stop the writer after it takes the opening but before it writes or
    // acknowledges it. The watch task must not dequeue any changes yet.
    let mut held = next(&mut slow_rx).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&held.body).unwrap()["status"]["report"],
        Value::Null
    );
    watch(handler, &fast, 7).await;
    event(&mut fast_rx, 7).await;
    let checks = fixture.publish();
    let mut published = vec![event(&mut fast_rx, 7).await];
    for _ in 0..3 {
        time::advance(MINUTE).await;
        assert_eq!(fixture.refresh(&fast).await["refresh"], "started");
        published.push(event(&mut fast_rx, 7).await);
        published.push(event(&mut fast_rx, 7).await);
    }
    assert!(slow_rx.try_recv().is_err());
    held.flushed.take().unwrap().send(()).unwrap();
    for expected in &published[..4] {
        assert_eq!(&event(&mut slow_rx, 8).await, expected);
    }
    let lagged = next(&mut slow_rx).await;
    assert_error(&lagged, 8, "updates_watch_lagged");
    let current = published.last().unwrap();
    assert_ne!(current, &published[3]);
    watch(handler, &slow, 9).await;
    assert_eq!(&event(&mut slow_rx, 9).await, current);
    checks.shutdown().await;
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod vectors {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    fn append_watch_frame(bytes: &mut Vec<u8>, frame: &OutboundFrame, kind: &str, corr: u64) {
        assert_eq!(frame.header.channel, 0);
        assert_eq!(frame.header.epoch, 0);
        assert_eq!(frame.header.corr, corr);
        let last = frame.header.flags.is_last();
        let header = format!(
            "{{\"type\":\"{kind}\",\"channel\":0,\"epoch\":0,\"correlation_id\":{corr},\"last\":{last},\"body\":"
        );
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(&frame.body);
        bytes.extend_from_slice(b"}\n");
    }

    fn append_event(bytes: &mut Vec<u8>, frame: &OutboundFrame, corr: u64) -> Value {
        assert_eq!(frame.header.ty, FrameType::StreamData);
        assert!(!frame.header.flags.is_last());
        append_watch_frame(bytes, frame, "STREAM_DATA", corr);
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["kind"], "status");
        assert!(body["status"].get("refresh").is_none());
        body["status"].clone()
    }

    async fn record(dir: &Path) -> (Vec<u8>, Vec<u8>) {
        let root = ScratchDir::new("updates-vectors");
        let ck = root.join("replay-ck");
        let replay = root.join("replay.json");
        fs::copy(dir.join("ck-mixed.json"), &replay).unwrap();
        fs::write(&ck, concat!(
            "#!/bin/sh\nroot=${0%/*}\n",
            "export HOME=\"$root\" XDG_DATA_HOME=\"$root/data\" XDG_RUNTIME_DIR=\"$root/run\" XDG_CONFIG_HOME=\"$root/config\"\n",
            "exec /bin/cat \"$root/replay.json\"\n",
        )).unwrap();
        fs::set_permissions(&ck, fs::Permissions::from_mode(0o700)).unwrap();
        let service =
            crate::updates::Updates::new(Some(ck.clone()), Some(root.to_path_buf()), || {
                1_000_001_000
            });
        let handler = ControlHandler::default().with_updates(service);
        let fixture = Fixture { root, handler };
        let handler = &fixture.handler;
        let (slow, mut slow_rx) = connection(1, 1);
        let (fast, mut fast_rx) = connection(2, 8);
        let mut pending = request(
            handler,
            &fast,
            4,
            json!({"op":"updates.status", "refresh":true}),
        )
        .await;
        assert_eq!(pending.len(), 1);
        let pending = pending.pop().unwrap();
        assert_eq!(pending.header.ty, FrameType::Response);
        assert_eq!(pending.header.channel, 0);
        assert_eq!(pending.header.corr, 4);
        let status: Value = serde_json::from_slice(&pending.body).unwrap();
        assert_eq!(status["refresh"], "pending");
        assert_eq!(status["refreshing"], true);
        assert_eq!(status["report"], Value::Null);
        let mut pending = pending.body;
        pending.push(b'\n');

        let mut transcript = Vec::new();
        watch(handler, &slow, 8).await;
        let mut opening = next(&mut slow_rx).await;
        let opened = append_event(&mut transcript, &opening, 8);
        assert_eq!(opened["report"], Value::Null);
        watch(handler, &fast, 7).await;
        assert_eq!(event(&mut fast_rx, 7).await, opened);

        let checks = fixture.publish();
        let good = event(&mut fast_rx, 7).await;
        assert_eq!(good["report"]["index"]["state"], "ok");
        fs::copy(dir.join("ck-index-stale.json"), &replay).unwrap();
        time::advance(MINUTE).await;
        assert_eq!(fixture.refresh(&fast).await["refresh"], "started");
        let start_stale = event(&mut fast_rx, 7).await;
        let stale = event(&mut fast_rx, 7).await;
        assert_eq!(stale["report"]["index"]["reason"]["code"], "index_stale");
        for field in ["app", "unmanaged"] {
            assert_eq!(stale["report"][field], good["report"][field]);
        }

        fs::remove_file(ck).unwrap();
        time::advance(MINUTE).await;
        assert_eq!(fixture.refresh(&fast).await["refresh"], "started");
        let start_missing = event(&mut fast_rx, 7).await;
        let missing = event(&mut fast_rx, 7).await;
        assert_eq!(missing["report"]["index"]["reason"]["code"], "ck_missing");
        assert_eq!(missing["report"]["checked_at_ms"], 1_000_001_000);
        for field in ["app", "unmanaged"] {
            assert_eq!(missing["report"][field], stale["report"][field]);
        }

        // The slow writer has not acknowledged the opening, so only the
        // first four changes fit in its queue. The fifth ends the subscription.
        assert!(slow_rx.try_recv().is_err());
        opening.flushed.take().unwrap().send(()).unwrap();
        for expected in [good, start_stale, stale, start_missing] {
            let mut frame = next(&mut slow_rx).await;
            assert_eq!(append_event(&mut transcript, &frame, 8), expected);
            frame.flushed.take().unwrap().send(()).unwrap();
        }
        let lagged = next(&mut slow_rx).await;
        assert_error(&lagged, 8, "updates_watch_lagged");
        append_watch_frame(&mut transcript, &lagged, "ERROR", 8);
        watch(handler, &slow, 9).await;
        let mut reopened = next(&mut slow_rx).await;
        assert_eq!(append_event(&mut transcript, &reopened, 9), missing);
        reopened.flushed.take().unwrap().send(()).unwrap();
        assert!(cancel(handler, &slow, 9).await.is_empty());
        assert!(cancel(handler, &fast, 7).await.is_empty());
        checks.shutdown().await;
        (pending, transcript)
    }

    /// The status after a check that found a waiting version, and after a later
    /// check that failed: the last known state of the app stays.
    async fn record_app(dir: &Path) -> Vec<u8> {
        let root = ScratchDir::new("updates-app-vectors");
        let ck = root.join("replay-ck");
        fs::copy(dir.join("ck-app-waiting.json"), root.join("replay.json")).unwrap();
        fs::write(&ck, "#!/bin/sh\nexec /bin/cat \"${0%/*}/replay.json\"\n").unwrap();
        fs::set_permissions(&ck, fs::Permissions::from_mode(0o700)).unwrap();
        let service =
            crate::updates::Updates::new(Some(ck.clone()), Some(root.to_path_buf()), || {
                1_000_001_000
            });
        let handler = ControlHandler::default().with_updates(service);
        let fixture = Fixture { root, handler };
        let (ctx, mut rx) = connection(1, 8);
        watch(&fixture.handler, &ctx, 8).await;
        event(&mut rx, 8).await;
        let checks = fixture.publish();
        let good = event(&mut rx, 8).await;
        let mut reply = request(&fixture.handler, &ctx, 4, json!({"op":"updates.status"})).await;
        let mut bytes = reply.pop().unwrap().body;
        let status: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["app_placement"]["state"], "waiting");
        assert_eq!(status["app_placement"], status["report"]["app_placement"]);
        assert_eq!(status["report"]["app"]["restart_needed"], true);

        fs::remove_file(ck).unwrap();
        time::advance(MINUTE).await;
        fixture.refresh(&ctx).await;
        event(&mut rx, 8).await;
        let missing = event(&mut rx, 8).await;
        assert_eq!(missing["report"]["index"]["reason"]["code"], "ck_missing");
        assert_eq!(missing["report"]["app"], good["report"]["app"]);
        assert_eq!(missing["app_placement"], good["app_placement"]);
        checks.shutdown().await;
        bytes.push(b'\n');
        bytes
    }

    #[tokio::test(start_paused = true)]
    async fn updates_daemon_vectors_match_recordings() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/updates-v1");
        let app = record_app(&dir).await;
        let first = record(&dir).await;
        let second = record(&dir).await;
        assert_eq!(
            first, second,
            "different scratch roots changed daemon vectors"
        );
        let update = std::env::var_os("UPDATE_GOLDEN").as_deref() == Some("1".as_ref());
        let sums = if update {
            String::new()
        } else {
            fs::read_to_string(dir.join("SHA256SUMS")).unwrap()
        };
        for (name, bytes) in [
            ("daemon-pending.json", first.0),
            ("daemon-watch.jsonl", first.1),
            ("daemon-app-waiting.json", app),
        ] {
            let path = dir.join(name);
            if update {
                fs::write(path, bytes).unwrap();
            } else {
                let recorded = fs::read(path).unwrap();
                // As text, so that a failure can be read.
                assert_eq!(
                    String::from_utf8_lossy(&bytes),
                    String::from_utf8_lossy(&recorded),
                    "changed {name}"
                );
                let entries: Vec<_> = sums
                    .lines()
                    .filter(|line| line.ends_with(&format!("  {name}")))
                    .collect();
                assert_eq!(
                    entries,
                    [format!("{:x}  {name}", Sha256::digest(&bytes))],
                    "checksum for {name}"
                );
            }
        }
    }
}
