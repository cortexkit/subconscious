//! Alfonso as it runs on Linux, for tests of what its connection may do: a
//! program that the service opened itself, that hides its memory from other
//! programs, and that connects to a local socket.

use super::{
    after_exit_frame, app_open_frame, assert_app_open_status, assert_worker_event,
    attach_app_open_handler,
};
use super::{call_app_open, linux_tests::*, response_body, route_ctx};
use crate::{
    control::ControlHandler,
    operator_apps::{
        checksum_builds::{hash_image, ChecksumBuilds},
        TestOperatorAppPolicy,
    },
    registry::ConnectionId,
    router::RouteCtx,
};
use cortexkit_test_support::ScratchDir;
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use std::{
    os::unix::fs::MetadataExt as _,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
    time::Duration,
};
use subc_control::ChecksumAppBuild;
use subc_protocol::{Flags, Frame, FrameType, Priority};
use tokio::net::{UnixListener, UnixStream};

const ALFONSO: &str = "alfonso-desktop";

/// SOCKET stands for the path to connect to. SIGUSR1 lets other programs of the
/// account look into this one again. SIGUSR2 starts a child that connects, too.
const PROGRAM: &str = r#"
#include <signal.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void open_up(int signal) { (void)signal; prctl(PR_SET_DUMPABLE, 1); }

static int connect_and_stay(void) {
    alarm(60);
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    strncpy(address.sun_path, "SOCKET", sizeof address.sun_path - 1);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (connect(fd, (struct sockaddr *)&address, sizeof address)) return 2;
    for (;;) pause();
}

static void start_child(int signal) {
    (void)signal;
    if (fork()) return;
    prctl(PR_SET_PDEATHSIG, SIGKILL);
    /* As after the start of another program: that one can be looked into. */
    prctl(PR_SET_DUMPABLE, 1);
    _exit(connect_and_stay());
}

int main(void) {
    signal(SIGUSR1, open_up);
    signal(SIGUSR2, start_child);
    if (prctl(PR_SET_DUMPABLE, 0)) return 1;
    return connect_and_stay();
}
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Build {
    /// Listed in the signed release index.
    Release,
    /// Trusted by the person, who also allowed this launch.
    Test,
}

pub(crate) struct LinuxApp {
    pid: u32,
    /// The app's own connection.
    stream: UnixStream,
    listener: UnixListener,
    program: PathBuf,
    checksum: String,
    _folder: ScratchDir,
}

/// The same program, started by somebody else than the service.
pub(crate) struct OtherProgram {
    child: Child,
    _stream: UnixStream,
}

impl Drop for OtherProgram {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for LinuxApp {
    fn drop(&mut self) {
        kill(self.pid);
    }
}

async fn accept(listener: &UnixListener) -> UnixStream {
    tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("the program connects")
        .unwrap()
        .0
}

fn record(handler: &ControlHandler, connection: ConnectionId, stream: &UnixStream) {
    let (peer, _) = handler.launch_table.accept_fence.capture(None, stream);
    handler.record_local_connection(connection);
    handler.record_captured_peer(connection, peer);
}

async fn request(handler: &ControlHandler, ctx: &RouteCtx, body: Value) -> Value {
    let ask = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        1,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    response_body(&handler.handle_control_frame(ctx, ask).await.unwrap()[0])
}

impl LinuxApp {
    /// Open Alfonso through `handler`. A test build asks the person first, and
    /// for that this replaces the provider that answers questions.
    pub(crate) async fn open(handler: &mut ControlHandler, build: Build) -> Self {
        let folder = ScratchDir::new("linux-app");
        let socket = folder.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let program = folder.join("alfonso");
        compile(
            &PROGRAM.replace("SOCKET", socket.to_str().unwrap()),
            &program,
        );
        let checksum = hash_image(std::fs::File::open(&program).unwrap()).unwrap();
        handler.operator_app_policy = TestOperatorAppPolicy {
            app: ALFONSO,
            // Marks that fixtures store for other connections follow this one.
            macos_enabled: true,
            linux_enabled: build == Build::Release,
            ..linux_policy(program.clone())
        }
        .into();
        match build {
            Build::Release => {
                let signed = signed_handler(&folder, program.clone()).operator_app_policy;
                let policy = &mut handler.operator_app_policy;
                policy.linux_release_index_dir = signed.linux_release_index_dir;
                policy.release_index_test_key = signed.release_index_test_key;
            }
            Build::Test => {
                let builds = ChecksumBuilds::new(Some(folder.join("trusted-builds.json")));
                let path = program.to_str().unwrap().into();
                builds
                    .add(ChecksumAppBuild::new(checksum.clone(), path, None, 0))
                    .unwrap();
                handler.operator_app_policy.checksum_builds = Arc::new(builds);
                crate::operator_confirm::tests::approve_immediately(handler);
            }
        }
        let pid = launched_pid(&call_app_open(handler, ALFONSO).await[0]);
        let app = Self {
            pid,
            stream: accept(&listener).await,
            listener,
            program,
            checksum,
            _folder: folder,
        };
        let (ctx, _rx) = route_ctx(9_998);
        app.connect(handler, ctx.connection_id);
        let seen = request(handler, &ctx, json!({"op":"connection.describe"})).await;
        assert_eq!(seen["operator_app"]["pid"], pid, "{seen}");
        handler.cleanup_connection(ctx.connection_id).unwrap();
        app
    }

    /// Make `connection` the one that Alfonso opened.
    pub(crate) fn connect(&self, handler: &ControlHandler, connection: ConnectionId) {
        record(handler, connection, &self.stream);
    }

    /// Start Alfonso's program past the service and make `connection` its own.
    pub(crate) async fn connect_other_program(
        &self,
        handler: &ControlHandler,
        connection: ConnectionId,
    ) -> OtherProgram {
        let child = Command::new(&self.program).spawn().unwrap();
        let stream = accept(&self.listener).await;
        record(handler, connection, &stream);
        OtherProgram {
            child,
            _stream: stream,
        }
    }

    /// Let Alfonso start a program of its own, whose connection is `connection`.
    pub(crate) async fn connect_child(
        &self,
        handler: &ControlHandler,
        connection: ConnectionId,
    ) -> UnixStream {
        kill_process(Pid::from_raw(self.pid as i32).unwrap(), Signal::USR2).unwrap();
        let stream = accept(&self.listener).await;
        record(handler, connection, &stream);
        stream
    }

    pub(crate) async fn end(&self, handler: &ControlHandler) {
        kill(self.pid);
        tokio::time::timeout(Duration::from_secs(10), async {
            while handler.launch_table.live_entry(ALFONSO).is_some() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the launch ends");
    }

    /// Let other programs of the account look into Alfonso, which goes on
    /// running.
    pub(crate) async fn open_up(&self) {
        kill_process(Pid::from_raw(self.pid as i32).unwrap(), Signal::USR1).unwrap();
        let status = format!("/proc/{}/status", self.pid);
        tokio::time::timeout(Duration::from_secs(10), async {
            // A mount can hide the file for as long as the program is protected.
            while !std::fs::metadata(&status)
                .is_ok_and(|status| status.uid() == subc_os::effective_uid())
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the program opens up");
    }

    /// Withdraw the trust of a test build, from a connection of this process.
    pub(crate) async fn untrust(&self, handler: &ControlHandler) {
        let (ctx, _rx) = route_ctx(9_999);
        let (own, _peer) = UnixStream::pair().unwrap();
        record(handler, ctx.connection_id, &own);
        let ask = json!({"op":"app.untrust", "selector": self.checksum});
        let reply = request(handler, &ctx, ask).await;
        assert_eq!(reply["removed"], true);
    }
}

#[tokio::test]
async fn linux_app_open_after_exit_relaunches_once_without_the_connection() {
    let mut handler = ControlHandler::default();
    let app = LinuxApp::open(&mut handler, Build::Release).await;
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    handler.app_open_after_exit.test_events = Some(events_tx);
    let handler = attach_app_open_handler(handler);
    let old = handler.launch_table.live_entry(ALFONSO).unwrap();
    let (ctx, _rx) = route_ctx(7);
    app.connect(&handler, ctx.connection_id);
    for corr in [1, 2] {
        assert_app_open_status(
            &handler,
            &ctx,
            after_exit_frame(corr, ALFONSO),
            "after_exit",
            old.pid,
        )
        .await;
    }
    assert_worker_event(&mut events, "started").await;
    assert_eq!(handler.launch_table.live_entry(ALFONSO), Some(old));
    handler.cleanup_connection(ctx.connection_id).unwrap();
    drop(ctx);
    kill(old.pid);
    assert_worker_event(&mut events, "launched").await;
    let new = handler.launch_table.live_entry(ALFONSO).unwrap();
    assert_ne!(new.pid, old.pid);
    assert_ne!(new.incarnation, old.incarnation);
    assert!(
        events.try_recv().is_err(),
        "one wait and one background open"
    );
    kill(new.pid);
}

#[tokio::test]
async fn linux_app_open_after_exit_ignores_other_callers_and_requires_the_flag() {
    let mut handler = ControlHandler::default();
    let app = LinuxApp::open(&mut handler, Build::Release).await;
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    handler.app_open_after_exit.test_events = Some(events_tx);
    let handler = attach_app_open_handler(handler);
    let (other, _other_rx) = route_ctx(8);
    let _other_app = app
        .connect_other_program(&handler, other.connection_id)
        .await;
    assert_app_open_status(
        &handler,
        &other,
        after_exit_frame(1, ALFONSO),
        "already_running",
        app.pid,
    )
    .await;
    let (own, _own_rx) = route_ctx(7);
    app.connect(&handler, own.connection_id);
    assert_app_open_status(
        &handler,
        &own,
        app_open_frame(1, ALFONSO),
        "already_running",
        app.pid,
    )
    .await;
    app.end(&handler).await;
    assert!(events.try_recv().is_err(), "neither caller starts a wait");
    assert!(handler.launch_table.live_entry(ALFONSO).is_none());
}

#[tokio::test]
async fn linux_app_open_after_exit_times_out_without_relaunching() {
    let mut handler = ControlHandler::default();
    let app = LinuxApp::open(&mut handler, Build::Release).await;
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    handler.app_open_after_exit.test_events = Some(events_tx);
    handler.app_open_after_exit.test_limit = Some(Duration::from_millis(100));
    let handler = attach_app_open_handler(handler);
    let old = handler.launch_table.live_entry(ALFONSO).unwrap();
    let (ctx, _rx) = route_ctx(7);
    app.connect(&handler, ctx.connection_id);
    assert_app_open_status(
        &handler,
        &ctx,
        after_exit_frame(1, ALFONSO),
        "after_exit",
        old.pid,
    )
    .await;
    assert_worker_event(&mut events, "started").await;
    assert_worker_event(&mut events, "still_running").await;
    assert_eq!(handler.launch_table.live_entry(ALFONSO), Some(old));
    app.end(&handler).await;
    assert!(handler.launch_table.live_entry(ALFONSO).is_none());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn linux_app_open_after_exit_places_the_waiting_version_before_verification() {
    let mut handler = ControlHandler::default();
    let app = LinuxApp::open(&mut handler, Build::Release).await;
    // The new release index names only the waiting image. Launch cannot succeed
    // until the placement operation replaces the old installed bytes with it.
    let installed = app.program.clone();
    let old_bytes = std::fs::read(&installed).unwrap();
    let release = ScratchDir::new("app-open-waiting-release");
    let waiting = sleeper(&release);
    let new_bytes = std::fs::read(&waiting).unwrap();
    assert_ne!(old_bytes, new_bytes);
    let signed = signed_handler(&release, waiting.clone()).operator_app_policy;
    handler.operator_app_policy.linux_release_index_dir = signed.linux_release_index_dir;
    handler.operator_app_policy.release_index_test_key = signed.release_index_test_key;
    handler.app_open_test_place = Some(Arc::new(move || {
        std::fs::rename(&waiting, &installed).unwrap();
        r#"{"schema":"ck.app.place/v1","state":"placed","version":"1.2.10","reopened":false,"reason":null,"sentence":""}"#.into()
    }));
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    handler.app_open_after_exit.test_events = Some(events_tx);
    let handler = attach_app_open_handler(handler);
    let (ctx, _rx) = route_ctx(7);
    app.connect(&handler, ctx.connection_id);
    assert_app_open_status(
        &handler,
        &ctx,
        after_exit_frame(1, ALFONSO),
        "after_exit",
        app.pid,
    )
    .await;
    assert_worker_event(&mut events, "started").await;
    assert_eq!(std::fs::read(&app.program).unwrap(), old_bytes);
    kill(app.pid);
    assert_worker_event(&mut events, "launched").await;
    let new = handler.launch_table.live_entry(ALFONSO).unwrap();
    assert_ne!(new.pid, app.pid);
    assert_eq!(std::fs::read(&app.program).unwrap(), new_bytes);
    kill(new.pid);
}

#[tokio::test]
async fn linux_app_open_after_exit_stops_waiting_on_daemon_shutdown() {
    let mut handler = ControlHandler::default();
    let app = LinuxApp::open(&mut handler, Build::Release).await;
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    handler.app_open_after_exit.test_events = Some(events_tx);
    let handler = attach_app_open_handler(handler);
    let (ctx, _rx) = route_ctx(7);
    app.connect(&handler, ctx.connection_id);
    assert_app_open_status(
        &handler,
        &ctx,
        after_exit_frame(1, ALFONSO),
        "after_exit",
        app.pid,
    )
    .await;
    assert_worker_event(&mut events, "started").await;
    handler.daemon_shutdown.set_for_test();
    app.end(&handler).await;
    assert_worker_event(&mut events, "refused").await;
    assert!(handler.launch_table.live_entry(ALFONSO).is_none());
}
