use super::*;
use std::{io::ErrorKind, sync::Mutex, time::Duration};

const APP: &str = "alfonso-desktop";
const UID: u32 = 1000;
const LAUNCH: LiveLaunch = LiveLaunch {
    test_build: false,
    pid: 4242,
    incarnation: 7,
    fence: None,
};

struct Observations {
    pidfd: Option<i32>,
    credentials: bool,
    yama: Option<u32>,
    owner: Result<u32, ErrorKind>,
    tracer: Option<u32>,
    live: bool,
    reads: Mutex<Vec<&'static str>>,
}

impl Default for Observations {
    fn default() -> Self {
        Self {
            pidfd: Some(LAUNCH.pid as i32),
            credentials: false,
            yama: Some(1),
            owner: Ok(0),
            tracer: Some(0),
            live: true,
            reads: Mutex::default(),
        }
    }
}

impl StampObservations for Observations {
    fn peer_pidfd_pid(&self) -> Option<i32> {
        self.reads.lock().unwrap().push("pidfd");
        self.pidfd
    }

    fn credentials_name_launch(&self, launch: LiveLaunch) -> bool {
        assert_eq!(launch, LAUNCH);
        self.reads.lock().unwrap().push("credentials");
        self.credentials
    }

    fn ptrace_scope(&self) -> Option<u32> {
        self.reads.lock().unwrap().push("yama");
        self.yama
    }

    fn status_owner(&self, pid: u32) -> std::io::Result<u32> {
        assert_eq!(pid, LAUNCH.pid);
        self.reads.lock().unwrap().push("status");
        self.owner.map_err(Into::into)
    }

    fn tracer_pid(&self, pid: u32) -> Option<u32> {
        assert_eq!(pid, LAUNCH.pid);
        self.reads.lock().unwrap().push("tracer");
        self.tracer
    }

    fn launch_still_live(&self, launch: LiveLaunch) -> bool {
        assert_eq!(launch, LAUNCH);
        self.reads.lock().unwrap().push("live");
        self.live
    }
}

#[tokio::test]
async fn stamp_rows_run_in_order_and_fail_closed() {
    use StampRefusal::*;
    for (name, uid, obs, result, reads) in [
        (
            "missing pidfd",
            UID,
            Observations {
                pidfd: None,
                ..Observations::default()
            },
            Err(PeerIdentityUnverified),
            2,
        ),
        (
            "credentials instead of a pidfd",
            UID,
            Observations {
                pidfd: None,
                credentials: true,
                ..Observations::default()
            },
            Ok(LAUNCH),
            6,
        ),
        (
            "credentials without the ptrace restriction",
            UID,
            Observations {
                pidfd: None,
                credentials: true,
                yama: Some(0),
                ..Observations::default()
            },
            Err(PtraceUnrestricted),
            3,
        ),
        (
            "credentials against a pidfd that names another process",
            UID,
            Observations {
                pidfd: Some(9),
                credentials: true,
                ..Observations::default()
            },
            Err(PeerIdentityUnverified),
            1,
        ),
        (
            "retired pidfd",
            UID,
            Observations {
                pidfd: Some(-1),
                ..Observations::default()
            },
            Err(PeerIdentityUnverified),
            1,
        ),
        (
            "different live pid",
            UID,
            Observations {
                pidfd: Some(9),
                ..Observations::default()
            },
            Err(PeerIdentityUnverified),
            1,
        ),
        (
            "yama zero",
            UID,
            Observations {
                yama: Some(0),
                ..Observations::default()
            },
            Err(PtraceUnrestricted),
            2,
        ),
        (
            "yama absent or unreadable",
            UID,
            Observations {
                yama: None,
                ..Observations::default()
            },
            Err(PtraceUnrestricted),
            2,
        ),
        (
            "root peer",
            0,
            Observations::default(),
            Err(DumpableUnknown),
            2,
        ),
        (
            "stat denied",
            UID,
            Observations {
                owner: Err(ErrorKind::PermissionDenied),
                ..Observations::default()
            },
            Err(DumpableUnknown),
            3,
        ),
        (
            "process vanished",
            UID,
            Observations {
                owner: Err(ErrorKind::NotFound),
                ..Observations::default()
            },
            Err(DumpableUnknown),
            3,
        ),
        (
            "status owned by another user",
            UID,
            Observations {
                owner: Ok(UID + 1),
                ..Observations::default()
            },
            Err(DumpableUnknown),
            3,
        ),
        (
            "status owned by peer",
            UID,
            Observations {
                owner: Ok(UID),
                ..Observations::default()
            },
            Err(Dumpable),
            3,
        ),
        (
            "traced",
            UID,
            Observations {
                tracer: Some(77),
                ..Observations::default()
            },
            Err(Traced),
            4,
        ),
        (
            "tracer unreadable",
            UID,
            Observations {
                tracer: None,
                ..Observations::default()
            },
            Err(Traced),
            4,
        ),
        (
            "launch exited after stat",
            UID,
            Observations {
                live: false,
                ..Observations::default()
            },
            Err(LaunchExited),
            5,
        ),
        (
            "confirmed",
            UID,
            Observations {
                yama: Some(2),
                ..Observations::default()
            },
            Ok(LAUNCH),
            5,
        ),
    ] {
        let (_tx, rx) = watch::channel(LinuxLaunchPhase::Live(LAUNCH));
        assert_eq!(
            stamp_conditions(rx, uid, Instant::now(), &obs).await,
            result,
            "{name}"
        );
        let order: &[_] = if obs.pidfd.is_some() {
            &["pidfd", "yama", "status", "tracer", "live"]
        } else {
            &["pidfd", "credentials", "yama", "status", "tracer", "live"]
        };
        assert_eq!(*obs.reads.lock().unwrap(), order[..reads], "{name}");
    }
}

/// Each condition under which a connection's PID stands for the launched app on
/// a kernel that has no handle for it.
#[tokio::test]
async fn credentials_name_the_launch_only_with_every_condition() {
    use crate::accept_fence::AcceptFence;

    let fence = AcceptFence::on_kernel(true);
    let accepting = fence.start_accepting().unwrap();
    let raise = async || {
        let answer = async { accepting.raise_to(accepting.wanted().await) };
        tokio::join!(fence.raise(), answer).0.unwrap()
    };
    let numbers = [raise().await, raise().await, raise().await];
    let launch = LiveLaunch {
        fence: Some(numbers[1]),
        ..LAUNCH
    };
    let named = |unsupported, pid, uid, number| {
        PeerCredentials {
            handle_unsupported: unsupported,
            pid,
            uid,
            number,
        }
        .name(launch, UID)
    };
    assert!(named(true, LAUNCH.pid, UID, Some(numbers[1])));
    assert!(named(true, LAUNCH.pid, UID, Some(numbers[2])));

    assert!(!named(true, LAUNCH.pid, UID, Some(numbers[0])), "older");
    assert!(!named(true, LAUNCH.pid, UID, None), "not numbered");
    assert!(!named(true, LAUNCH.pid + 1, UID, Some(numbers[2])), "PID");
    assert!(!named(true, LAUNCH.pid, UID + 1, Some(numbers[2])), "uid");
    assert!(
        !named(false, LAUNCH.pid, UID, Some(numbers[2])),
        "supported"
    );
    let unnumbered = PeerCredentials {
        handle_unsupported: true,
        pid: LAUNCH.pid,
        uid: UID,
        number: Some(numbers[2]),
    };
    assert!(!unnumbered.name(LAUNCH, UID), "a launch without a number");
}

#[tokio::test(start_paused = true)]
async fn pending_launch_waits_for_exec_but_never_past_the_callers_budget() {
    use tokio::time::{sleep, Instant as Clock};

    let budget = Duration::from_secs(2);
    for (completion, expected) in [
        (Some(LinuxLaunchPhase::Live(LAUNCH)), Ok(LAUNCH)),
        (
            Some(LinuxLaunchPhase::Failed),
            Err(StampRefusal::LaunchPending),
        ),
        (None, Err(StampRefusal::CheckIncomplete)),
    ] {
        let obs = Observations::default();
        let started = Clock::now();
        let (tx, rx) = watch::channel(LinuxLaunchPhase::Pending);
        let wait = stamp_conditions(rx, UID, (started + budget).into_std(), &obs);
        let update = async {
            if let Some(phase) = completion {
                sleep(budget / 2).await;
                tx.send_replace(phase);
            }
        };
        let (actual, ()) = tokio::join!(wait, update);
        assert_eq!(actual, expected);
        assert_eq!(
            started.elapsed(),
            if completion.is_some() {
                budget / 2
            } else {
                budget
            }
        );
        assert_eq!(
            obs.reads.lock().unwrap().len(),
            if expected.is_ok() { 5 } else { 0 }
        );
    }
}

#[test]
fn linux_and_windows_launch_stamps_read_their_own_switch() {
    use crate::operator_apps::OperatorAppPolicy;
    let linux = OperatorAppStamp::linux_launch_stamp(OperatorApp::new(APP, LAUNCH.pid), LAUNCH);
    let mut windows = OperatorAppStamp::fixture(APP, LAUNCH.pid);
    windows.launch_incarnation = Some(LAUNCH.incarnation);
    let mut policy = OperatorAppPolicy::default();
    for (linux_enabled, windows_enabled) in [(true, false), (false, true)] {
        policy.linux_enabled = linux_enabled;
        policy.windows_enabled = windows_enabled;
        assert_eq!(linux.delivery_enabled(&policy), linux_enabled);
        assert_eq!(windows.delivery_enabled(&policy), windows_enabled);
    }
}

#[tokio::test]
async fn linux_app_vectors_match_real_handler_bytes() {
    use crate::{
        control::ControlHandler,
        registry::ConnectionId,
        router::{FrameSink, RouteCtx},
    };
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{fs, path::PathBuf};
    use subc_protocol::{Flags, Frame, FrameType, Priority};

    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vectors/linux-app-v1");
    let dir = if update {
        std::env::var_os("UPDATE_GOLDEN_DIR").map_or(default, PathBuf::from)
    } else {
        default
    };
    let check = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        if update {
            fs::write(&path, bytes).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        } else {
            assert_eq!(
                fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display())),
                bytes,
                "{name}"
            );
        }
    };

    let mut handler = ControlHandler::default();
    handler.operator_app_policy.linux_enabled = true;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(1),
        egress: FrameSink::new(tx),
    };
    handler.record_local_connection(ctx.connection_id);
    let body = serde_json::to_vec(&subc_control::ConnectionDescribeRequest::new()).unwrap();
    let mut sums = String::new();
    for (name, phase, obs) in [
        (
            "dumpable",
            Some(LinuxLaunchPhase::Live(LAUNCH)),
            Observations {
                owner: Ok(UID),
                ..Observations::default()
            },
        ),
        (
            "dumpable_unknown",
            Some(LinuxLaunchPhase::Live(LAUNCH)),
            Observations {
                owner: Err(ErrorKind::NotFound),
                ..Observations::default()
            },
        ),
        (
            "launch_exited",
            Some(LinuxLaunchPhase::Live(LAUNCH)),
            Observations {
                live: false,
                ..Observations::default()
            },
        ),
        (
            "launch_pending",
            // A failed launch reports `launch_pending`, but the check is finished.
            Some(LinuxLaunchPhase::Failed),
            Observations::default(),
        ),
        ("not_candidate", None, Observations::default()),
        (
            "peer_identity_unverified",
            Some(LinuxLaunchPhase::Live(LAUNCH)),
            Observations {
                pidfd: None,
                ..Observations::default()
            },
        ),
        (
            "ptrace_unrestricted",
            Some(LinuxLaunchPhase::Live(LAUNCH)),
            Observations {
                yama: Some(0),
                ..Observations::default()
            },
        ),
        (
            "stamped",
            Some(LinuxLaunchPhase::Live(LAUNCH)),
            Observations::default(),
        ),
    ] {
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            1,
            body.clone(),
        )
        .unwrap();
        let reply = handler
            .describe_linux_connection(&ctx, frame, |_| async {
                let Some(phase) = phase else {
                    return StampDecision::NotCandidate;
                };
                let (_tx, rx) = watch::channel(phase);
                match stamp_conditions(rx, UID, Instant::now(), &obs).await {
                    Ok(launch) => StampDecision::Stamped(OperatorAppStamp::linux_launch_stamp(
                        OperatorApp::new(APP, launch.pid),
                        launch,
                    )),
                    Err(reason) => StampDecision::Unstamped(reason),
                }
            })
            .await
            .unwrap();
        assert_eq!(reply.len(), 1);
        assert_eq!(reply[0].header.ty, FrameType::Response);
        let reply: serde_json::Value = serde_json::from_slice(&reply[0].body).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let mut sample = json!({"request": request, "reply": reply});
        sample.sort_all_objects();
        let mut bytes = serde_json::to_vec_pretty(&sample).unwrap();
        bytes.push(b'\n');
        let filename = format!("{name}.json");
        check(&filename, &bytes);
        use std::fmt::Write as _;
        writeln!(sums, "{:x}  {filename}", Sha256::digest(&bytes)).unwrap();
    }
    check("SHA256SUMS", sums.as_bytes());
}

#[tokio::test(start_paused = true)]
async fn linux_describe_distinguishes_pending_launch_from_finished_checks() {
    use crate::{
        control::ControlHandler,
        registry::ConnectionId,
        router::{FrameSink, RouteCtx},
    };
    use subc_control::{ConnectionDescribeReply, ConnectionDescribeRequest};
    use subc_protocol::{Flags, Frame, FrameType, Priority};

    let mut handler = ControlHandler::default();
    handler.operator_app_policy.linux_enabled = true;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(1),
        egress: FrameSink::new(tx),
    };
    let (launch, phase) = watch::channel(LinuxLaunchPhase::Pending);
    let describe = |phase: Option<watch::Receiver<LinuxLaunchPhase>>| {
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            1,
            serde_json::to_vec(&ConnectionDescribeRequest::new()).unwrap(),
        )
        .unwrap();
        handler.describe_linux_connection(&ctx, frame, |deadline| async move {
            let Some(phase) = phase else {
                return StampDecision::NotCandidate;
            };
            match stamp_conditions(phase, UID, deadline, &Observations::default()).await {
                Ok(launch) => StampDecision::Stamped(OperatorAppStamp::linux_launch_stamp(
                    OperatorApp::new(APP, launch.pid),
                    launch,
                )),
                Err(reason) => StampDecision::Unstamped(reason),
            }
        })
    };
    let decode = |frames: Vec<Frame>| {
        serde_json::from_slice::<ConnectionDescribeReply>(&frames[0].body).unwrap()
    };
    let pending = decode(describe(Some(phase.clone())).await.unwrap());
    assert!(pending.check_incomplete);
    assert!(pending.operator_app.is_none());

    launch.send_replace(LinuxLaunchPhase::Live(LAUNCH));
    let finished = decode(describe(Some(phase)).await.unwrap());
    assert!(!finished.check_incomplete);
    assert_eq!(
        finished.operator_app,
        Some(OperatorApp::new(APP, LAUNCH.pid))
    );

    let unrecognised = decode(describe(None).await.unwrap());
    assert!(!unrecognised.check_incomplete);
    assert!(unrecognised.operator_app.is_none());
}
