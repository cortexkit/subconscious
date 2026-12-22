use super::*;
use crate::{router::OutboundFrame, server::drain_writer, FrameSink};
use std::{
    io,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll},
};
use tokio::io::{AsyncReadExt, AsyncWrite};

fn test_clock() -> (Arc<AtomicU64>, Clock) {
    let now = Arc::new(AtomicU64::new(100));
    let clock = Clock::for_test({
        let now = now.clone();
        move || Some(now.load(Ordering::SeqCst))
    });
    (now, clock)
}

fn start_flush(
    sink: FrameSink,
    task: &PrepareTask,
    expires: u64,
    clock: Clock,
) -> (
    DaemonPrepareUpgradeReply,
    tokio::task::JoinHandle<Result<(), RouterError>>,
) {
    let (reply, approval) = task.0.approve(reviewed(expires), clock).unwrap();
    let frame = frame(FrameType::Response, 1, serde_json::to_vec(&reply).unwrap());
    let flush = tokio::spawn(async move { sink.send_staged_approval(frame, approval).await });
    (reply, flush)
}

async fn queued(rx: &mut mpsc::Receiver<OutboundFrame>) -> OutboundFrame {
    timeout(WAIT, rx.recv()).await.unwrap().unwrap()
}

#[tokio::test]
async fn queued_approval_is_skipped_during_teardown_cancel_and_expiry() {
    for invalidate in ["teardown", "cancel", "expiry"] {
        let owner = Ownership::default();
        let lifetime = owner.reader_lifetime();
        let task = owner.start_prepare(1).unwrap();
        let (now, clock) = test_clock();
        let (tx, mut rx) = mpsc::channel(2);
        let sink = FrameSink::new(tx);
        let (_, flush) = start_flush(sink.clone(), &task, 300_000_000_100, clock);
        let approval = queued(&mut rx).await;
        match invalidate {
            "teardown" => drop(lifetime),
            "cancel" => assert!(owner.cancel(1)),
            "expiry" => now.store(300_000_000_100, Ordering::SeqCst),
            _ => unreachable!(),
        }
        let (tx, out) = mpsc::channel(2);
        tx.send(approval).await.unwrap();
        sink.send(frame(FrameType::Pong, 2, Vec::new()))
            .await
            .unwrap();
        tx.send(queued(&mut rx).await).await.unwrap();
        drop(tx);
        let (socket, mut peer) = tokio::io::duplex(8192);
        timeout(WAIT, drain_writer(socket, out))
            .await
            .unwrap()
            .unwrap();
        let pong = read_frame(&mut peer).await.unwrap().unwrap();
        assert_eq!(
            (pong.header.ty, pong.header.corr),
            (FrameType::Pong, 2),
            "{invalidate}"
        );
        assert!(read_frame(&mut peer).await.unwrap().is_none());
        assert!(timeout(WAIT, flush).await.unwrap().unwrap().is_err());
        assert!(owner.take_commit(3).approved.is_none());
    }
}

struct ReportBlockedWrite {
    socket: tokio::io::DuplexStream,
    blocked: Option<oneshot::Sender<()>>,
}

impl AsyncWrite for ReportBlockedWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, bytes);
        if result.is_pending() {
            if let Some(blocked) = self.blocked.take() {
                blocked.send(()).unwrap();
            }
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn cancellation_while_socket_is_unwritable_skips_approval_on_readiness() {
    let (tx, mut rx) = mpsc::channel(3);
    let sink = FrameSink::new(tx);
    let owner = sink.control_ownership();
    let task = owner.start_prepare(1).unwrap();
    let (wire, mut peer) = tokio::io::duplex(subc_protocol::HEADER_LEN);
    let (blocked, first_write_pending) = oneshot::channel();
    sink.send(frame(FrameType::Pong, 2, Vec::new()))
        .await
        .unwrap();
    let first = queued(&mut rx).await;
    let (_, flush) = start_flush(sink.clone(), &task, 300_000_000_100, test_clock().1);
    let approval = queued(&mut rx).await;
    sink.send(frame(FrameType::Pong, 3, Vec::new()))
        .await
        .unwrap();
    let tail = queued(&mut rx).await;
    let (tx, out) = mpsc::channel(3);
    for frame in [first, approval, tail] {
        tx.send(frame).await.unwrap();
    }
    drop(tx);
    let writer = tokio::spawn(drain_writer(
        ReportBlockedWrite {
            socket: wire,
            blocked: Some(blocked),
        },
        out,
    ));
    timeout(WAIT, first_write_pending).await.unwrap().unwrap();
    assert!(owner.cancel(1));
    let successor = owner.start_prepare(1).unwrap();
    for corr in [2, 3] {
        let received = timeout(WAIT, read_frame(&mut peer))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            (received.header.ty, received.header.corr),
            (FrameType::Pong, corr)
        );
    }
    timeout(WAIT, writer).await.unwrap().unwrap().unwrap();
    assert!(read_frame(&mut peer).await.unwrap().is_none());
    assert!(timeout(WAIT, flush).await.unwrap().unwrap().is_err());
    assert!(!*successor.0.revoked.borrow());
}

struct FailFlush {
    entered: Option<oneshot::Sender<()>>,
    fail: oneshot::Receiver<()>,
    written: Arc<AtomicU64>,
}

impl AsyncWrite for FailFlush {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.written.fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        use std::future::Future;
        if let Some(entered) = self.entered.take() {
            entered.send(()).unwrap();
        }
        Pin::new(&mut self.fail)
            .poll(cx)
            .map(|_| Err(io::Error::other("injected flush failure")))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn failed_flush_revokes_and_never_drains_onto_the_failed_stream() {
    let (tx, rx) = mpsc::channel(2);
    let sink = FrameSink::new(tx);
    let owner = sink.control_ownership();
    let task = owner.start_prepare(1).unwrap();
    let (entered, flushing) = oneshot::channel();
    let (fail, release) = oneshot::channel();
    let written = Arc::new(AtomicU64::new(0));
    let writer = tokio::spawn(drain_writer(
        FailFlush {
            entered: Some(entered),
            fail: release,
            written: written.clone(),
        },
        rx,
    ));
    let (_, flush) = start_flush(sink.clone(), &task, 300_000_000_100, test_clock().1);
    timeout(WAIT, flushing).await.unwrap().unwrap();
    let approval_bytes = written.load(Ordering::SeqCst);
    assert!(approval_bytes > 0);
    assert!(
        !flush.is_finished(),
        "no acknowledgement before socket flush"
    );
    sink.send(frame(FrameType::Pong, 2, Vec::new()))
        .await
        .unwrap();
    fail.send(()).unwrap();
    timeout(WAIT, owner.approval_write_failed()).await.unwrap();
    assert!(timeout(WAIT, writer).await.unwrap().unwrap().is_err());
    assert_eq!(written.load(Ordering::SeqCst), approval_bytes);
    assert!(timeout(WAIT, flush).await.unwrap().unwrap().is_err());
    assert!(owner.take_commit(3).approved.is_none());
    assert!(owner.start_prepare(4).is_err());
}

#[tokio::test]
async fn commit_after_wire_flush_beats_ack_and_late_acks_cannot_restore_a_grant() {
    let owner = Ownership::default();
    let (now, clock) = test_clock();
    let mut previous = None;
    for finish in ["consume", "cancel", "expiry"] {
        now.store(100, Ordering::SeqCst);
        let task = owner.start_prepare(1).unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        let (reply, flush) = start_flush(FrameSink::new(tx), &task, 300_000_000_100, clock.clone());
        assert_ne!(previous.as_deref(), Some(reply.attempt_id()));
        previous = Some(reply.attempt_id().to_owned());
        let mut outbound = queued(&mut rx).await;
        let delayed_ack = outbound.flushed.take().unwrap();
        let (ack, flushed_to_peer) = oneshot::channel();
        outbound.flushed = Some(ack);
        let (tx, out) = mpsc::channel(1);
        tx.send(outbound).await.unwrap();
        drop(tx);
        let (socket, mut peer) = tokio::io::duplex(8192);
        timeout(WAIT, drain_writer(socket, out))
            .await
            .unwrap()
            .unwrap();
        flushed_to_peer.await.unwrap();
        let on_wire = read_frame(&mut peer).await.unwrap().unwrap();
        let decoded = serde_json::from_slice::<DaemonPrepareUpgradeReply>(&on_wire.body).unwrap();
        assert_eq!(decoded, reply);
        assert!(
            !flush.is_finished(),
            "the prepare task has not received its acknowledgement"
        );

        let request = DaemonCommitUpgradeRequest::new(decoded.attempt_id(), D).unwrap();
        match finish {
            "consume" => {
                let taken = owner.take_commit(2);
                let grant = taken.approved.unwrap();
                assert!(!taken.collision && grant.matches(&request));
                assert_eq!(grant.boot, boot());
            }
            "cancel" => assert!(owner.cancel(1)),
            "expiry" => now.store(300_000_000_100, Ordering::SeqCst),
            _ => unreachable!(),
        }
        let successor = owner.start_prepare(1).unwrap();
        delayed_ack.send(()).unwrap();
        timeout(WAIT, flush).await.unwrap().unwrap().unwrap();
        drop(task);
        assert!(!*successor.0.revoked.borrow());
        assert!(owner.take_commit(2).approved.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn partial_approval_timeout_closes_both_halves_even_with_a_live_peer() {
    let mut rig = Rig::with_capacity(control(), 1);
    let owner = rig.prepare(1).await;
    let (now, clock) = test_clock();
    owner
        .commands
        .send(Action::Approve(clock, 1_000_000_100))
        .unwrap();
    timeout(WAIT, rig.wire.client.read_u8())
        .await
        .unwrap()
        .unwrap();
    // Keep both peer halves alive and stop reading mid-frame. Fill the writer
    // queue so the reader can be stuck handing off another reply, not at EOF.
    for corr in 20..29 {
        rig.wire
            .send(frame(FrameType::Ping, corr, Vec::new()))
            .await;
    }
    now.store(1_000_000_100, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(1)).await;
    timeout(WAIT, &mut rig.wire.reader)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(*owner.ticket.revoked.borrow());
    let mut rest = Vec::new();
    rig.wire.client.read_to_end(&mut rest).await.unwrap();
    assert!(
        rest.len() <= 1,
        "no more bytes can be written after closure"
    );
}

#[tokio::test(start_paused = true)]
async fn flushed_grant_expires_without_a_followup_request() {
    let mut rig = Rig::new(control());
    let owner = rig.prepare(1).await;
    let (now, clock) = test_clock();
    owner
        .commands
        .send(Action::Approve(clock, 1_000_000_100))
        .unwrap();
    let on_wire = rig.wire.recv(1, FrameType::Response).await;
    let reply: DaemonPrepareUpgradeReply = serde_json::from_slice(&on_wire.body).unwrap();
    assert_eq!(reply.expires_at_monotonic_ns(), 1_000_000_100);
    assert!(!*owner.ticket.revoked.borrow());
    now.store(1_000_000_100, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(1)).await;
    owner.stop().await;
    rig.wire.assert_spent(2, reply.attempt_id(), D).await;
    rig.wire.assert_spent(3, reply.attempt_id(), D).await;
    rig.wire.close().await;
}

/// The clock jumps while tokio's timers stand still, as they do on Linux when
/// the computer sleeps.
#[tokio::test]
async fn time_asleep_counts_against_the_approval() {
    for (asleep, live) in [(299_999_999_999, true), (300_000_000_000, false)] {
        let mut rig = Rig::new(control());
        let owner = rig.prepare(1).await;
        let (now, clock) = test_clock();
        owner
            .commands
            .send(Action::Approve(clock, 300_000_000_100))
            .unwrap();
        let on_wire = rig.wire.recv(1, FrameType::Response).await;
        let reply: DaemonPrepareUpgradeReply = serde_json::from_slice(&on_wire.body).unwrap();
        now.fetch_add(asleep, Ordering::SeqCst);
        if live {
            // The approval is found, and only then refused for the missing runtime.
            rig.wire.send(commit_for(2, reply.attempt_id())).await;
            rig.wire.code(2, UPGRADE_IN_PLACE_UNSUPPORTED).await;
        } else {
            rig.wire.assert_spent(2, reply.attempt_id(), D).await;
        }
        rig.wire.close().await;
    }
}

#[test]
fn approvals_use_the_clock_that_keeps_counting_during_sleep() {
    let nanos = || u64::try_from(subc_uptime::suspend_inclusive_now().as_nanos()).unwrap();
    let before = nanos();
    let read = Clock::default().now().unwrap();
    assert!((before..=nanos()).contains(&read));
}

/// Takes the first write and then never finishes a flush.
struct StalledFlush {
    entered: Option<oneshot::Sender<()>>,
    written: Arc<AtomicU64>,
}

impl AsyncWrite for StalledFlush {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.written.fetch_add(bytes.len() as u64, Ordering::SeqCst);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(entered) = self.entered.take() {
            entered.send(()).unwrap();
        }
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_earlier_flush_ends_the_stream_at_the_approval_deadline() {
    let (tx, rx) = mpsc::channel(3);
    let sink = FrameSink::new(tx);
    let owner = sink.control_ownership();
    let task = owner.start_prepare(1).unwrap();
    let earlier = frame(FrameType::Pong, 2, Vec::new());
    let earlier_bytes = (subc_protocol::HEADER_LEN + earlier.body.len()) as u64;
    // Queue both before the writer runs, so the earlier reply is still
    // buffered when the approval's turn comes.
    sink.send(earlier).await.unwrap();
    let (_, flush) = start_flush(sink.clone(), &task, 1_000_000_100, test_clock().1);
    tokio::task::yield_now().await;
    let (entered, stalled) = oneshot::channel();
    let written = Arc::new(AtomicU64::new(0));
    let started = tokio::time::Instant::now();
    let writer = tokio::spawn(drain_writer(
        StalledFlush {
            entered: Some(entered),
            written: written.clone(),
        },
        rx,
    ));
    timeout(Duration::from_millis(500), stalled)
        .await
        .expect("the earlier reply must be flushed first")
        .unwrap();
    timeout(WAIT, owner.approval_write_failed()).await.unwrap();
    let error = timeout(WAIT, writer).await.unwrap().unwrap().unwrap_err();
    assert!(
        format!("{error:?}").contains("staged approval write expired"),
        "{error:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    assert_eq!(
        written.load(Ordering::SeqCst),
        earlier_bytes,
        "approval bytes were written after the stall"
    );
    assert!(flush.await.unwrap().is_err());
    assert!(owner.take_commit(3).approved.is_none());
    assert!(owner.start_prepare(4).is_err(), "the stream has ended");
}
