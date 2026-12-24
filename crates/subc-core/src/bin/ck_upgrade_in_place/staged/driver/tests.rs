use std::{cell::Cell, future::Future, io::Read, path::PathBuf, task::Poll};

use serde_json::{json, Value};
use subc_control::{DaemonPrepareUpgradeReply, DaemonPrepareUpgradeRequest};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_server,
    connection_file::{write_atomic, ConnectionInfo, Endpoint, SCHEMA_VERSION},
    read_frame, write_frame,
};
use tokio::net::{TcpListener, TcpStream};

use super::*;

const A: &str = "0123456789abcdef0123456789abcdef";
const D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const WINDOW: Duration = Duration::from_secs(2);
const BUDGET: Duration = Duration::from_secs(10);
const APPROVED: &str = concat!(
    "{\"state\":\"approved\",\"attempt_id\":\"0123456789abcdef0123456789abcdef\",",
    "\"executable_sha256\":\"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd\"}\n"
);

struct Fixture {
    prepared: Prepared,
    peer: TcpStream,
    record: ConnectionInfo,
    path: PathBuf,
    _root: tempfile::TempDir,
}

/// A connection file with a listener behind it, before anything connects.
struct Unanswered {
    listener: TcpListener,
    record: ConnectionInfo,
    path: PathBuf,
    root: tempfile::TempDir,
}

impl Unanswered {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let path = root.path().join("connection.json");
        let record = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![
                Endpoint {
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                },
                Endpoint {
                    host: "::1".into(),
                    port: 4322,
                },
            ],
            pid: 4321,
            key: vec![42; 32],
            daemon_id: [17; 16],
            daemon_ver: "fixture".into(),
        };
        write_atomic(&path, &record).unwrap();
        std::fs::write(root.path().join("private-daemon"), b"original fixture").unwrap();
        Self {
            listener,
            record,
            path,
            root,
        }
    }

    fn options(&self) -> Options {
        Options {
            path: self.path.clone(),
            request: DaemonPrepareUpgradeRequest::new(D).unwrap(),
        }
    }

    /// Accept one connection and answer everything up to the approval.
    async fn peer_waiting_for_a_decision(&self) -> TcpStream {
        let record = &self.record;
        let (mut peer, _) = self.listener.accept().await.unwrap();
        authenticate_server(
            &mut peer,
            &record.key,
            &record.daemon_id,
            &record.daemon_ver,
            BUDGET,
        )
        .await
        .unwrap();
        expect_request(&mut peer, 1, json!({"op":"server.describe"})).await;
        reply(&mut peer, 1, FrameType::Response, json!({
            "op":"server.describe", "subc_ops":["daemon.prepare_upgrade","daemon.commit_upgrade"],
            "counters": {"daemon_identity": {"pid":record.pid,
                "executable":self.root.path().join("private-daemon"),
                "executable_sha256":"a".repeat(64), "core_version":"1.0.0", "build_git_sha":null}}
        })).await;
        expect_request(
            &mut peer,
            2,
            json!({"op":"daemon.prepare_upgrade","executable_sha256":D}),
        )
        .await;
        peer
    }
}

impl Fixture {
    async fn new() -> Self {
        let service = Unanswered::new().await;
        let serve = async {
            let mut peer = service.peer_waiting_for_a_decision().await;
            let expires = prepare::approval_clock().unwrap() + 300_000_000_000;
            let approval = DaemonPrepareUpgradeReply::new(A, D, expires).unwrap();
            reply(&mut peer, 2, FrameType::Response, json!(approval)).await;
            peer
        };
        let mut installation = None;
        let (prepared, peer) = time::timeout(BUDGET, async {
            tokio::join!(
                prepare::prepare(service.options(), &mut installation, std::future::pending()),
                serve
            )
        })
        .await
        .unwrap();
        Self {
            prepared: prepared.unwrap(),
            peer,
            record: service.record,
            path: service.path,
            _root: service.root,
        }
    }
}

async fn expect_request(peer: &mut TcpStream, corr: u64, body: Value) {
    let frame = read_frame(peer).await.unwrap().unwrap();
    assert_eq!(frame.header.ty, FrameType::Request);
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.corr, corr);
    assert_eq!(serde_json::from_slice::<Value>(&frame.body).unwrap(), body);
}

async fn reply(peer: &mut TcpStream, corr: u64, ty: FrameType, body: Value) {
    let frame = Frame::build(
        ty,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    write_frame(peer, &frame).await.unwrap();
}

struct Pipes {
    input: Pipe,
    parent_in: io::PipeWriter,
    output: Pipe,
    parent_out: io::PipeReader,
}

impl Pipes {
    fn new() -> Self {
        let (input, parent_in) = io::pipe().unwrap();
        let (parent_out, output) = io::pipe().unwrap();
        Self {
            input: Pipe::input(input.as_fd()).unwrap(),
            output: Pipe::new(output.as_fd()).unwrap(),
            parent_in,
            parent_out,
        }
    }
}

fn clock(prepared: &Prepared) -> impl Fn() -> Result<u64, &'static str> + use<> {
    let start = Instant::now();
    let expires = prepared.approval.expires_at_monotonic_ns();
    move || Ok(expires - WINDOW.as_nanos() as u64 + start.elapsed().as_nanos() as u64)
}

fn fill(output: &Pipe) -> usize {
    let mut filled = 0;
    loop {
        match rustix::io::write(output, &[b'x'; 512]) {
            Ok(n) => filled += n,
            Err(rustix::io::Errno::AGAIN) => return filled,
            Err(err) => panic!("could not fill pipe: {err}"),
        }
    }
}

fn drain_filler(reader: &mut io::PipeReader, n: usize) {
    let mut filler = vec![0; n];
    reader.read_exact(&mut filler).unwrap();
    assert_eq!(filler, vec![b'x'; n]);
}

async fn read_approval(reader: &io::PipeReader) {
    let pipe = Pipe::input(reader.as_fd()).unwrap();
    let until = Instant::now() + BUDGET;
    let mut line = [0; APPROVED.len()];
    let mut used = 0;
    while used < line.len() {
        let n = pipe
            .read_some(&mut line[used..], until)
            .await
            .unwrap()
            .expect("approval write timed out");
        assert_ne!(n, 0, "approval pipe closed");
        used += n;
    }
    assert_eq!(&line, APPROVED.as_bytes());
}

async fn assert_no_commit(peer: &mut TcpStream) {
    assert!(time::timeout(BUDGET, read_frame(peer))
        .await
        .expect("staged connection remained open")
        .unwrap()
        .is_none());
}

fn assert_final(final_line: &Final, phase: &str, outcome: &str, id: Option<&str>, reason: &str) {
    assert_eq!(
        serde_json::to_value(final_line).unwrap(),
        json!({
            "state":"final", "phase":phase, "outcome":outcome, "attempt_id":id, "reason":reason,
            "detail":null, "serving":"unknown",
        })
    );
}

async fn verify_pending<F: Future>(mut future: std::pin::Pin<&mut F>) {
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test]
async fn staged_pipe_write_at_expiry_never_signals_and_full_output_exits_unknown() {
    for drain_at_expiry in [true, false] {
        let Fixture {
            prepared,
            mut peer,
            _root,
            ..
        } = Fixture::new().await;
        let Pipes {
            input,
            output,
            mut parent_out,
            parent_in: _parent_in,
        } = Pipes::new();
        let filled = fill(&output);
        let expires = prepared.approval.expires_at_monotonic_ns();
        let ns = Cell::new(expires - WINDOW.as_nanos() as u64);
        let now = || Ok(ns.get());
        let final_line = {
            let task = drive(prepared, &input, &output, &now);
            tokio::pin!(task);
            verify_pending(task.as_mut()).await;
            if drain_at_expiry {
                ns.set(expires);
                drain_filler(&mut parent_out, filled);
            } else {
                time::pause();
                time::advance(WINDOW).await;
            }
            time::timeout(BUDGET, task).await.unwrap()
        };
        assert_final(&final_line, "prepare", "unknown", None, EXPIRED);
        if !drain_at_expiry {
            // A paused clock jumps to the limit whenever nothing is ready, and
            // the end of a real connection needs a moment to arrive.
            time::resume();
        }
        assert_no_commit(&mut peer).await;
        if !drain_at_expiry {
            time::pause();
            let before = Instant::now();
            assert_eq!(
                final_line
                    .emit_with(async |line| {
                        output.write_line(&line, Instant::now() + WINDOW).await
                    })
                    .await,
                5
            );
            assert!(before.elapsed() >= WINDOW);
            drain_filler(&mut parent_out, filled);
        }
        drop(output);
        let mut tail = Vec::new();
        parent_out.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty(), "wrote approval or a partial line");
        if !drain_at_expiry {
            time::resume();
        }
    }
}

#[tokio::test]
async fn staged_pipe_late_approval_has_only_the_original_remainder() {
    let Fixture {
        prepared,
        mut peer,
        _root,
        ..
    } = Fixture::new().await;
    let Pipes {
        input,
        output,
        mut parent_out,
        parent_in,
    } = Pipes::new();
    let filled = fill(&output);
    let expires = prepared.approval.expires_at_monotonic_ns();
    let ns = Cell::new(expires - WINDOW.as_nanos() as u64);
    let now = || Ok(ns.get());
    let task = drive(prepared, &input, &output, &now);
    tokio::pin!(task);
    verify_pending(task.as_mut()).await;
    ns.set(expires - WATCH_INTERVAL.as_nanos() as u64);
    drain_filler(&mut parent_out, filled);
    let parent = async {
        read_approval(&parent_out).await;
        assert_eq!(rustix::io::write(&parent_in, b"comm").unwrap(), 4);
        ns.set(expires);
    };
    let (result, ()) = tokio::join!(time::timeout(BUDGET, task), parent);
    assert_final(&result.unwrap(), "placement", "not_sent", Some(A), EXPIRED);
    assert_no_commit(&mut peer).await;
}

#[tokio::test]
async fn staged_pipe_checks_full_record_after_each_writability_or_input_wait() {
    for (after_signal, daemon_id_only) in
        [(false, true), (false, false), (true, true), (true, false)]
    {
        let Fixture {
            prepared,
            mut peer,
            mut record,
            path,
            _root: root,
        } = Fixture::new().await;
        let Pipes {
            input,
            output,
            mut parent_out,
            parent_in,
        } = Pipes::new();
        let now = clock(&prepared);
        let changed = |record: &mut ConnectionInfo| {
            if daemon_id_only {
                record.daemon_id[0] ^= 1;
            } else {
                record.endpoints[1].port += 1;
            }
            write_atomic(&path, record).unwrap();
        };
        let result = if after_signal {
            let parent = async {
                read_approval(&parent_out).await;
                changed(&mut record);
                rustix::io::write(&parent_in, COMMIT_LINE).unwrap();
            };
            let (result, ()) = tokio::join!(
                time::timeout(BUDGET, drive(prepared, &input, &output, &now)),
                parent
            );
            result.unwrap()
        } else {
            let filled = fill(&output);
            let task = drive(prepared, &input, &output, &now);
            tokio::pin!(task);
            verify_pending(task.as_mut()).await;
            changed(&mut record);
            drain_filler(&mut parent_out, filled);
            time::timeout(BUDGET, task).await.unwrap()
        };
        let (phase, outcome, id) = if after_signal {
            ("placement", "unknown", Some(A))
        } else {
            ("prepare", "unknown", None)
        };
        assert_final(&result, phase, outcome, id, "connection_file_changed");
        assert_no_commit(&mut peer).await;
        drop(output);
        let mut tail = Vec::new();
        parent_out.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty(), "wrote an extra line");
        assert_eq!(
            std::fs::read(root.path().join("private-daemon")).unwrap(),
            b"original fixture"
        );
    }
}

#[tokio::test]
async fn staged_pipe_bad_input_or_closed_output_disconnects_without_a_send() {
    for (bytes, close_output, reason) in [
        (&b""[..], false, "staged_input_eof"),
        (b"comm", false, "staged_input_eof"),
        (b"COMMIT\n", false, "invalid_staged_commit_input"),
        (b"commit\r\n", false, "invalid_staged_commit_input"),
        (&[b'x'; 4096], false, "invalid_staged_commit_input"),
        (b"", true, "staged_output_unavailable"),
        (COMMIT_LINE, true, "staged_output_unavailable"),
    ] {
        let Fixture {
            prepared,
            mut peer,
            _root,
            ..
        } = Fixture::new().await;
        let Pipes {
            input,
            output,
            parent_out,
            parent_in,
        } = Pipes::new();
        let mut parent_out = Some(parent_out);
        let mut parent_in = Some(parent_in);
        let now = clock(&prepared);
        let parent = async {
            read_approval(parent_out.as_ref().unwrap()).await;
            if close_output {
                drop(parent_out.take());
            }
            if !bytes.is_empty() {
                assert_eq!(
                    rustix::io::write(parent_in.as_ref().unwrap(), bytes).unwrap(),
                    bytes.len()
                );
            }
            if close_output {
                // Keep stdin open so the output monitor, not EOF or expiry, ends the wait.
                time::sleep(WATCH_INTERVAL * 2).await;
            }
            drop(parent_in.take());
        };
        let (result, ()) = tokio::join!(
            time::timeout(BUDGET, drive(prepared, &input, &output, &now)),
            parent
        );
        let result = result.unwrap();
        assert_final(&result, "placement", "not_sent", Some(A), reason);
        assert_no_commit(&mut peer).await;
        if close_output {
            assert_eq!(
                result
                    .emit_with(async |line| {
                        output.write_line(&line, Instant::now() + WINDOW).await
                    })
                    .await,
                5
            );
        }
    }
}

#[tokio::test]
async fn staged_pipe_loss_of_issuing_socket_prevents_dispatch() {
    let Fixture {
        prepared,
        peer,
        _root,
        ..
    } = Fixture::new().await;
    let Pipes {
        input,
        output,
        parent_out,
        parent_in,
    } = Pipes::new();
    let now = clock(&prepared);
    // A second handle on ck's socket shows when the loss has reached it. On a
    // busy machine that can be after `drop` returns, and a commit sent before
    // then is correctly treated as possibly delivered.
    let issuing = rustix::io::dup(&prepared.client.stream).unwrap();
    let parent = async {
        read_approval(&parent_out).await;
        drop(peer);
        time::timeout(BUDGET, async {
            while poll_events(PollFd::new(&issuing, PollFlags::IN))
                .unwrap()
                .is_empty()
            {
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        rustix::io::write(&parent_in, COMMIT_LINE).unwrap();
    };
    let (result, ()) = tokio::join!(
        time::timeout(BUDGET, drive(prepared, &input, &output, &now)),
        parent
    );
    assert_final(
        &result.unwrap(),
        "placement",
        "unknown",
        Some(A),
        "staged_connection_lost",
    );
}

#[tokio::test]
async fn staged_pipe_output_loss_after_commit_still_reconciles_matching_reply() {
    let Fixture {
        prepared,
        mut peer,
        _root,
        ..
    } = Fixture::new().await;
    let Pipes {
        input,
        output,
        parent_out,
        parent_in,
    } = Pipes::new();
    let now = clock(&prepared);
    let parent = async {
        read_approval(&parent_out).await;
        rustix::io::write(&parent_in, b"com").unwrap();
        rustix::io::write(&parent_in, b"mit\n").unwrap();
        expect_request(
            &mut peer,
            3,
            json!({"op":"daemon.commit_upgrade","attempt_id":A,"executable_sha256":D}),
        )
        .await;
        drop(parent_out);
        reply(&mut peer, 3, FrameType::Error, json!({
            "code":"upgrade_executable_mismatch", "message":"fixture refusal", "detail":{"attempt_id":A},
        })).await;
        assert_no_commit(&mut peer).await;
    };
    let (result, ()) = time::timeout(BUDGET, async {
        tokio::join!(drive(prepared, &input, &output, &now), parent)
    })
    .await
    .unwrap();
    assert_final(
        &result,
        "commit",
        "rejected",
        Some(A),
        "upgrade_executable_mismatch",
    );
    assert_eq!(
        result
            .emit_with(async |line| { output.write_line(&line, Instant::now() + WINDOW).await })
            .await,
        5
    );
}

#[tokio::test]
async fn a_parent_that_goes_away_withdraws_the_open_prompt() {
    for (close_input, reason) in [
        (true, "staged_input_eof"),
        (false, "staged_output_unavailable"),
    ] {
        let service = Unanswered::new().await;
        let Pipes {
            input,
            output,
            parent_out,
            parent_in,
        } = Pipes::new();
        let mut installation = None;
        let prepare = prepare::prepare(
            service.options(),
            &mut installation,
            parent_gone(&input, &output),
        );
        let service = async {
            let mut peer = service.peer_waiting_for_a_decision().await;
            // Bytes that arrive early are not a parent that went away.
            rustix::io::write(&parent_in, b"com").unwrap();
            assert!(
                time::timeout(WATCH_INTERVAL * 4, read_frame(&mut peer))
                    .await
                    .is_err(),
                "the prompt was withdrawn while the parent was still there"
            );
            // Close one end only: either alone must be noticed.
            let _still_open: Box<dyn Send> = if close_input {
                drop(parent_in);
                Box::new(parent_out)
            } else {
                drop(parent_out);
                Box::new(parent_in)
            };
            // The service withdraws its prompt when this connection closes.
            assert_no_commit(&mut peer).await;
        };
        let (result, ()) = time::timeout(BUDGET, async { tokio::join!(prepare, service) })
            .await
            .unwrap();
        assert_eq!(result.err(), Some(Failure::Unknown(reason)));
        assert!(installation.is_some());
    }
}

/// The clock jumps while tokio's timers stand still, as they do on Linux when
/// the computer sleeps.
#[test]
fn time_asleep_counts_against_the_approval() {
    let now = Cell::new(1_000);
    let clock = || Ok(now.get());
    let deadline = Deadline::new(1_000 + 300_000_000_000, &clock).unwrap();
    now.set(1_000 + 299_999_999_999);
    assert!(deadline.check().is_ok());
    now.set(1_000 + 300_000_000_000);
    assert!(Instant::now() < deadline.until, "no timer has run out");
    assert_eq!(deadline.check(), Err(EXPIRED));
}
