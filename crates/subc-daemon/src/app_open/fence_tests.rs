//! App launches and local connections on a kernel without `SO_PEERPIDFD`, with
//! the real accept loop and real processes. Whether an app is then recognized
//! as a whole is tested in `tests/linux_app_stamp.rs`.

use super::*;
use crate::{
    accept_fence::{AcceptFence, FenceNumber, FENCE_BUDGET},
    control::upgrade_in_place::Admission,
    local_listener::{self, LocalListenerConfig},
    server::{serve_local_listener, serve_resumed_local_listener, ServerAuth},
    Router,
};
use cortexkit_test_support::ScratchDir;
use linux_tests::{compile, kill, launched_pid, signed_handler, sleeper, wait_for_retire};
use std::{
    collections::HashMap,
    os::unix::net::{UnixListener as StdListener, UnixStream as StdStream},
    process::{Child, Command},
    sync::Arc,
    time::{Duration, Instant},
};
use subc_transport::{
    authenticate_client, generate_daemon_id, generate_key, ConnectionInfo, Endpoint, LocalEndpoint,
    SCHEMA_VERSION,
};

/// Longer than any test here, so that a connection can stay unauthenticated.
const HANDSHAKE: Duration = Duration::from_secs(300);
const OPENERS: usize = 400;

struct Service {
    handler: Arc<ControlHandler>,
    router: Arc<Router>,
    info: ConnectionInfo,
    socket: PathBuf,
    accepting: tokio::task::JoinHandle<()>,
    folder: ScratchDir,
}

impl Drop for Service {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

impl Service {
    /// `resumed` serves the socket as after an in-place upgrade.
    fn start(resumed: bool, prepare: impl FnOnce(&ScratchDir, &mut ControlHandler)) -> Self {
        let folder = ScratchDir::new("fence");
        let mut handler = signed_handler(&folder, sleeper(&folder));
        handler.launch_table = Arc::new(LaunchTable::on_kernel(true));
        prepare(&folder, &mut handler);
        let handler = Arc::new(handler);
        let router = Arc::new(Router::with_control_handler(Arc::clone(&handler)));
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: 1,
            }],
            key: generate_key().unwrap(),
            daemon_id: generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "test".into(),
        };
        let config = LocalListenerConfig::in_socket_dir(folder.path().join("run"));
        let bound = local_listener::bind(&config, &folder.path().join("unused.json")).unwrap();
        let LocalEndpoint::Unix { path: socket } = bound.endpoint() else {
            panic!("a Unix listener publishes a socket path");
        };
        let auth = ServerAuth::with_limits(
            info.key.clone(),
            info.daemon_id,
            info.daemon_ver.clone(),
            HANDSHAKE,
            2 * OPENERS,
        );
        let accepting = tokio::spawn({
            let router = Arc::clone(&router);
            async move {
                let _ = if resumed {
                    serve_resumed_local_listener(bound, router, auth, || {}).await
                } else {
                    serve_local_listener(bound, router, auth).await
                };
            }
        });
        Self {
            handler,
            router,
            info,
            socket,
            accepting,
            folder,
        }
    }

    fn connect(&self) -> StdStream {
        StdStream::connect(&self.socket).unwrap()
    }

    /// Finish the handshake and ask how the service sees this connection.
    async fn describe(&self, stream: StdStream) -> (tokio::net::UnixStream, Value) {
        stream.set_nonblocking(true).unwrap();
        let mut stream = tokio::net::UnixStream::from_std(stream).unwrap();
        authenticate_client(&mut stream, &self.info, Duration::from_secs(10))
            .await
            .unwrap();
        let ask = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            1,
            serde_json::to_vec(&subc_control::ConnectionDescribeRequest::new()).unwrap(),
        )
        .unwrap();
        crate::write_frame(&mut stream, &ask).await.unwrap();
        let reply = crate::read_frame(&mut stream).await.unwrap().unwrap();
        (stream, serde_json::from_slice(&reply.body).unwrap())
    }

    /// The number that the service gave this connection.
    async fn number(&self, stream: StdStream) -> FenceNumber {
        let before = self.handler.accepted_numbers();
        let (_open, _) = self.describe(stream).await;
        let after = self.handler.accepted_numbers();
        let new: Vec<_> = after.iter().filter(|now| !before.contains(now)).collect();
        let [(_, number)] = new[..] else {
            panic!("expected one new connection: {before:?} {after:?}");
        };
        number.expect("the accept loop numbers every connection")
    }

    fn launch_number(&self) -> FenceNumber {
        let live = self.handler.launch_table.live_entry(TEST_APP).unwrap();
        live.fence.expect("the launch has a number")
    }

    fn pause(&self, phase: Admission) {
        self.router.forwarding().set_upgrade_admission(phase);
    }
}

/// Every connection that waits when a launch asks was made before it, also when
/// the service hasn't accepted it yet. Both for a service that just started and
/// for one that goes on after an in-place upgrade.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_connections_stay_older_than_the_launch_that_asks_for_a_number() {
    for resumed in [false, true] {
        let service = Service::start(resumed, |_, _| {});
        // A pause ends every connection that hasn't signed in yet, so this one
        // has to be through before it.
        let accepted = service.number(service.connect()).await;
        service.pause(Admission::ListenersPaused);
        let waiting: Vec<_> = (0..20).map(|_| service.connect()).collect();
        let fence: &AcceptFence = &service.handler.launch_table.accept_fence;
        let raised = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            service.pause(Admission::Open);
        };
        let (number, ()) = tokio::join!(fence.raise(), raised);
        let number = number.expect("the accept loop answers");
        let later = service.connect();
        assert!(accepted < number);
        for earlier in waiting {
            assert!(service.number(earlier).await < number);
        }
        assert!(service.number(later).await >= number);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_takes_its_number_while_the_app_exists_but_cannot_connect() {
    let service = Service::start(false, |folder, handler| {
        handler.operator_app_policy.linux_test_pause = Some(folder.path().join("held"));
    });
    let before = service.connect();
    let held = service.folder.path().join("held");
    let launch = tokio::spawn({
        let handler = Arc::clone(&service.handler);
        async move { launched_pid(&call_app_open(&handler, TEST_APP).await[0]) }
    });
    while !held.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The app's process exists now and waits for its release.
    let during = service.connect();
    std::fs::write(held.with_extension("release"), b"").unwrap();
    let pid = launch.await.unwrap();
    let after = service.connect();
    let number = service.launch_number();
    assert!(service.number(before).await < number);
    assert!(service.number(during).await < number);
    assert!(service.number(after).await >= number);
    kill(pid);
    wait_for_retire(&service.handler).await;
}

/// Without an answer from the accept loop, the app could never be recognized.
/// The person gets an error instead of an app with empty panes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_launch_without_a_number_starts_nothing() {
    let service = Service::start(false, |_, _| {});
    service.pause(Admission::ListenersPaused);
    let started = Instant::now();
    let replies = call_app_open(&service.handler, TEST_APP).await;
    assert_eq!(
        error_code(&replies[0]).0,
        subc_control::APP_VERIFICATION_FAILED
    );
    assert!(started.elapsed() >= FENCE_BUDGET);
    assert!(service.handler.launch_table.live_entry(TEST_APP).is_none());

    service.pause(Admission::Open);
    let pid = launched_pid(&call_app_open(&service.handler, TEST_APP).await[0]);
    kill(pid);
    wait_for_retire(&service.handler).await;
}

/// The account of a connection is known without a handle for its program, so
/// its owner may change settings and trust apps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_connection_counts_as_such_without_a_peer_handle() {
    let service = Service::start(false, |_, _| {});
    let (mut open, _) = service.describe(service.connect()).await;
    let ask = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        2,
        serde_json::to_vec(&subc_control::AppTrustedRequest::new()).unwrap(),
    )
    .unwrap();
    crate::write_frame(&mut open, &ask).await.unwrap();
    let reply = crate::read_frame(&mut open).await.unwrap().unwrap();
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply.header.ty, FrameType::Response, "{body}");
}

/// On a kernel that names the peer itself, a launch asks for no number, so it
/// doesn't depend on the accept loop.
#[tokio::test]
async fn a_kernel_with_peer_handles_needs_no_numbers() {
    let folder = ScratchDir::new("fence");
    let mut handler = signed_handler(&folder, sleeper(&folder));
    handler.launch_table = Arc::new(LaunchTable::on_kernel(false));
    assert!(handler
        .launch_table
        .accept_fence
        .start_accepting()
        .is_none());
    let pid = launched_pid(&call_app_open(&handler, TEST_APP).await[0]);
    let live = handler.launch_table.live_entry(TEST_APP).unwrap();
    assert_eq!(live.fence, None);
    kill(pid);
    wait_for_retire(&handler).await;
}

#[test]
fn only_one_accept_loop_at_a_time_numbers_connections() {
    let fence = AcceptFence::on_kernel(true);
    let first = fence.start_accepting().unwrap();
    assert!(fence.start_accepting().is_none());
    drop(first);
    assert!(fence.start_accepting().is_some());
}

/// `connect SOCKET HANDOVER COUNT`: COUNT programs, one after the other, connect
/// to SOCKET, hand that connection to whoever listens at HANDOVER, and end.
/// `use-up-pids`: take one PID after the other until killed.
const PROGRAMS: &str = r#"
#define _GNU_SOURCE
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static int reach(const char *path) {
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    strncpy(address.sun_path, path, sizeof address.sun_path - 1);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    return connect(fd, (struct sockaddr *)&address, sizeof address) ? -1 : fd;
}

static int open_and_hand_over(const char *socket, const char *handover) {
    int opened = reach(socket), other = reach(handover);
    if (opened < 0 || other < 0) return 1;
    int pid = getpid();
    struct iovec data = {&pid, sizeof pid};
    union { char bytes[CMSG_SPACE(sizeof(int))]; struct cmsghdr align; } control = {{0}};
    struct msghdr message = {.msg_iov = &data, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof control.bytes};
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    header->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(header), &opened, sizeof opened);
    return sendmsg(other, &message, 0) != sizeof pid;
}

static void *nothing(void *unused) { return unused; }

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "use-up-pids")) {
        alarm(200);
        for (pthread_t thread;;)
            if (!pthread_create(&thread, NULL, nothing, NULL)) pthread_join(thread, NULL);
    }
    if (argc != 5 || strcmp(argv[1], "connect")) return 2;
    for (int left = atoi(argv[4]); left > 0; --left) {
        pid_t child = fork();
        if (child == 0) _exit(open_and_hand_over(argv[2], argv[3]));
        int status;
        if (waitpid(child, &status, 0) != child || status) return 3;
    }
    return 0;
}
"#;

fn receive(handover: &StdListener) -> (u32, StdStream) {
    use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
    let (from, _) = handover.accept().unwrap();
    let mut pid = [0; 4];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = recvmsg(
        &from,
        &mut [std::io::IoSliceMut::new(&mut pid)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )
    .unwrap();
    assert_eq!(
        (message.bytes, message.flags),
        (4, ReturnFlags::CMSG_CLOEXEC)
    );
    let mut handed: Vec<_> = control
        .drain()
        .filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(fds) => Some(fds),
            _ => None,
        })
        .flatten()
        .collect();
    (u32::from_ne_bytes(pid), handed.pop().unwrap().into())
}

struct UsingUpPids(Vec<Child>);

impl Drop for UsingUpPids {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn pid_max() -> u32 {
    let max = std::fs::read_to_string("/proc/sys/kernel/pid_max").unwrap();
    max.trim().parse().unwrap()
}

fn last_pid() -> u32 {
    let load = std::fs::read_to_string("/proc/loadavg").unwrap();
    load.split_whitespace().last().unwrap().parse().unwrap()
}

/// How many PIDs the kernel gives out before it comes to `pid`. It counts up to
/// the maximum and starts again at 300.
fn pids_until(pid: u32) -> u32 {
    let last = last_pid();
    if last < pid {
        pid - last
    } else {
        pid + pid_max() - last - 300
    }
}

/// The one way in which another program's connection can carry the app's PID:
/// the program connected before the launch, handed its open connection to
/// somebody else and ended, and the app was given its PID.
///
/// The kernel has to go once through all its PIDs for that. Where it has many,
/// that takes half a minute of every processor, so it runs only when
/// `SUBC_TEST_REUSE_PIDS` is set. The conditions themselves are tested
/// everywhere in `operator_apps/linux_stamp/tests.rs`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handed_over_connection_is_not_the_app_that_got_its_openers_pid() {
    if pid_max() > 100_000 && std::env::var_os("SUBC_TEST_REUSE_PIDS").is_none() {
        eprintln!("skipped: this computer has {} PIDs", pid_max());
        return;
    }
    let service = Service::start(false, |_, _| {});
    let program = service.folder.path().join("programs");
    compile(PROGRAMS, &program);

    let handover = StdListener::bind(service.folder.path().join("handover")).unwrap();
    let mut openers = Command::new(&program)
        .arg("connect")
        .arg(&service.socket)
        .arg(service.folder.path().join("handover"))
        .arg(OPENERS.to_string())
        .spawn()
        .unwrap();
    let mut handed: HashMap<u32, StdStream> = (0..OPENERS).map(|_| receive(&handover)).collect();
    assert!(openers.wait().unwrap().success());
    let first = *handed.keys().min().unwrap();
    let last = *handed.keys().max().unwrap();

    // Leave a processor to this test, which has to notice in time that the
    // count comes near.
    let programs = std::thread::available_parallelism().unwrap().get() - 1;
    let using_up = UsingUpPids(
        (0..programs.max(1))
            .map(|_| Command::new(&program).arg("use-up-pids").spawn().unwrap())
            .collect(),
    );
    let give_up = Instant::now() + Duration::from_secs(180);
    let near = (pid_max() / 4).min(200_000);
    while pids_until(first) > near {
        assert!(Instant::now() < give_up, "the PIDs did not come round");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(using_up);
    // The last ones one by one, until the count has passed `first`.
    while pids_until(first) <= near {
        std::thread::spawn(|| {}).join().unwrap();
    }

    let (pid, old) = loop {
        assert!(last_pid() < last, "no launch got an opener's PID");
        let pid = launched_pid(&call_app_open(&service.handler, TEST_APP).await[0]);
        if let Some(old) = handed.remove(&pid) {
            break (pid, old);
        }
        kill(pid);
        wait_for_retire(&service.handler).await;
    };
    // Finishing the handshake only now makes the connection a candidate for
    // the app that runs with its PID.
    let (_open, reply) = service.describe(old).await;
    assert_eq!(
        reply["linux_app"],
        json!({"status": "unstamped", "reason": "peer_identity_unverified"}),
        "{reply}"
    );
    assert!(reply.get("operator_app").is_none(), "{reply}");
    eprintln!("the app got PID {pid} of a program that had connected and ended");
    kill(pid);
    wait_for_retire(&service.handler).await;
}
