use std::{
    env, fs, io,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use cortexkit_test_support::ScratchDir;
use rustix::{
    io::Errno,
    pipe::{pipe_with, PipeFlags},
    process::{kill_process, Pid, Signal},
};
use serde_json::{json, Value};
use subc_transport::{authenticate_client, connection_file};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpStream, UnixListener},
    process::{Child, Command},
    sync::mpsc,
    time::{sleep, timeout},
};
use zbus::{connection::Builder, object_server::SignalEmitter, Connection};

use super::{run_with_config, startup_publication_hook, BootstrapConfig, CgroupPlacementConfig};
use crate::session_end::Bus;

const SERVICE: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const LIMIT: Duration = Duration::from_secs(15);
const PART: &str = "shutdown-observer";

struct Attempt {
    args: [String; 4],
    pipe: Option<OwnedFd>,
}

struct Logind {
    attempts: mpsc::UnboundedSender<Attempt>,
    refuse: Arc<AtomicBool>,
    signal_before_reply: Option<bool>,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
    async fn inhibit(
        &self,
        what: String,
        who: String,
        why: String,
        mode: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        let args = [what, who, why, mode];
        if self.refuse.load(Ordering::Relaxed) {
            self.attempts.send(Attempt { args, pipe: None }).unwrap();
            return Err(zbus::fdo::Error::AccessDenied("test refusal".into()));
        }
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).unwrap();
        self.attempts
            .send(Attempt {
                args,
                pipe: Some(reader),
            })
            .unwrap();
        if let Some(active) = self.signal_before_reply {
            Self::prepare_for_shutdown(&emitter, active).await?;
        }
        Ok(writer.into())
    }

    #[zbus(signal)]
    async fn prepare_for_shutdown(emitter: &SignalEmitter<'_>, active: bool) -> zbus::Result<()>;
}

struct PrivateBus {
    child: Child,
    socket: PathBuf,
}

impl PrivateBus {
    async fn start(socket: &Path) -> Option<Self> {
        let address = format!("unix:path={}", socket.display());
        let mut child = match Command::new("dbus-daemon")
            .args([
                "--session",
                "--nofork",
                "--nopidfile",
                "--print-address=1",
                "--address",
                &address,
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                eprintln!("skipped: dbus-daemon is not installed");
                return None;
            }
            Err(error) => panic!("start private dbus-daemon: {error}"),
        };
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let printed = timeout(LIMIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            printed.starts_with(&address),
            "unexpected bus address: {printed}"
        );
        Some(Self {
            child,
            socket: socket.to_owned(),
        })
    }

    async fn logind(&self, refuse: bool, signal_before_reply: Option<bool>) -> FakeLogind {
        let (calls, attempts) = mpsc::unbounded_channel();
        let refuse = Arc::new(AtomicBool::new(refuse));
        let connection = timeout(LIMIT, async {
            let address = format!("unix:path={}", self.socket.display());
            Builder::address(address.as_str())?
                .serve_at(
                    MANAGER_PATH,
                    Logind {
                        attempts: calls,
                        refuse: Arc::clone(&refuse),
                        signal_before_reply,
                    },
                )?
                .name(SERVICE)?
                .build()
                .await
        })
        .await
        .unwrap()
        .unwrap();
        FakeLogind {
            connection,
            attempts,
            refuse,
        }
    }

    async fn stop(mut self) {
        self.child.kill().await.unwrap();
        if self.socket.exists() {
            fs::remove_file(self.socket).unwrap();
        }
    }
}

struct FakeLogind {
    connection: Connection,
    attempts: mpsc::UnboundedReceiver<Attempt>,
    refuse: Arc<AtomicBool>,
}

impl FakeLogind {
    async fn next_attempt(&mut self) -> Attempt {
        timeout(LIMIT, self.attempts.recv())
            .await
            .expect("daemon never called Inhibit")
            .unwrap()
    }

    async fn signal(&self, active: bool) {
        let emitter = SignalEmitter::new(&self.connection, MANAGER_PATH).unwrap();
        Logind::prepare_for_shutdown(&emitter, active)
            .await
            .unwrap();
    }
}

struct Daemon {
    child: Child,
    root: ScratchDir,
}

impl Daemon {
    fn start(root: ScratchDir, socket: &Path, with_part: bool) -> Self {
        for dir in ["config", "runtime", "data"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let output = fs::File::create(root.join("daemon.log")).unwrap();
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "bootstrap::session_end_tests::daemon_process",
                "--nocapture",
            ])
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("SUBC_TEST_LOGIND_SOCKET", socket)
            .env_remove("SUBC_TEST_SHUTDOWN_PART")
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .kill_on_drop(true);
        if with_part {
            command.env("SUBC_TEST_SHUTDOWN_PART", "1");
        }
        Self {
            child: command.spawn().unwrap(),
            root,
        }
    }

    async fn ready(&self) {
        let path = self.root.join("runtime/connection.json");
        let connected = timeout(LIMIT, async {
            loop {
                if let Ok(info) = connection_file::read(&path) {
                    let endpoint = &info.endpoints[0];
                    let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
                        .await
                        .unwrap();
                    return authenticate_client(&mut stream, &info, Duration::from_secs(2)).await;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("daemon did not publish readiness: {}", self.log()));
        assert!(
            connected.is_ok(),
            "daemon did not authenticate the probe: {connected:?}\n{}",
            self.log()
        );
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default()
    }

    fn pid(&self) -> u32 {
        self.child.id().unwrap()
    }

    async fn wait_success(&mut self) {
        let status = timeout(LIMIT, self.child.wait())
            .await
            .unwrap_or_else(|_| panic!("daemon did not exit: {}", self.log()))
            .unwrap();
        assert_eq!(
            status.code(),
            Some(0),
            "daemon did not exit successfully: {}",
            self.log()
        );
    }

    async fn stop(&mut self) {
        kill_process(Pid::from_raw(self.pid() as i32).unwrap(), Signal::TERM).unwrap();
        self.wait_success().await;
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(self.root.join("part.pid")) {
            if let Some(pid) = pid.trim().parse().ok().and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }
}

#[tokio::test]
#[ignore = "subprocess for the private logind fixtures"]
async fn daemon_process() {
    let Some(socket) = env::var_os("SUBC_TEST_LOGIND_SOCKET") else {
        return;
    };
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").unwrap());
    let root = runtime.parent().unwrap();
    let connection_path = runtime.join("connection.json");
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .init();
    let mut config = BootstrapConfig::new(&connection_path, 0)
        .with_cgroup_placement(CgroupPlacementConfig::Disabled)
        .with_terminal_journal_path(root.join("terminals.jsonl"));
    config.logind_bus = Bus::for_test(socket.into());
    if env::var_os("SUBC_TEST_SHUTDOWN_PART").is_some() {
        let (entered, release) = startup_publication_hook::install(&connection_path);
        let resume_spawn = root.join("allow-spawn");
        tokio::spawn(async move {
            entered.await.unwrap();
            wait_for("permission to spawn", || {
                resume_spawn.exists().then_some(())
            })
            .await;
            release.send(()).unwrap();
        });
        let program = cortexkit_test_support::cargo_profile_bin("fake-aft-stub");
        assert!(
            program.is_file(),
            "build fake-aft-stub before daemon lib tests"
        );
        let path = root.join("config/subc.jsonc");
        fs::write(
            &path,
            json!({"version": 1, "modules": {(PART): {
                "program": program,
                "env": {
                    "FAKE_AFT_MODULE_ID": PART,
                    "FAKE_AFT_PID_PATH": root.join("part.pid"),
                    "FAKE_AFT_EVENTS_PATH": root.join("part.jsonl"),
                    "FAKE_AFT_LAUNCH_NONCE_PATH": root.join("part.registered"),
                    "FAKE_AFT_RECORD_EOF": "1",
                    "FAKE_AFT_HOLD_EXIT_PATH": root.join("allow-exit"),
                },
            }}})
            .to_string(),
        )
        .unwrap();
        config = config.with_daemon_config_path(path).unwrap();
    }
    run_with_config(config).await.unwrap();
}

async fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    timeout(LIMIT, async {
        loop {
            if let Some(result) = probe() {
                return result;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn process_has_pipe(pid: u32, pipe: &OwnedFd) -> bool {
    let inode = rustix::fs::fstat(pipe).unwrap().st_ino;
    let link = PathBuf::from(format!("pipe:[{inode}]"));
    fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
        .any(|entry| fs::read_link(entry.path()).is_ok_and(|target| target == link))
}

#[tokio::test]
async fn subscribes_before_requesting_the_delay_inhibitor() {
    let root = ScratchDir::new("logind-subscribe-first");
    let socket = root.join("bus");
    let Some(bus) = PrivateBus::start(&socket).await else {
        return;
    };
    // Signal from the method itself, before sending the descriptor reply. A
    // client that subscribes after receiving the reply will miss it entirely.
    let mut logind = bus.logind(false, Some(true)).await;
    let mut daemon = Daemon::start(root, &socket, false);
    let attempt = logind.next_attempt().await;
    assert_eq!(
        attempt.args,
        [
            "shutdown",
            "CortexKit",
            "CortexKit's parts end their work",
            "delay"
        ]
    );
    daemon.wait_success().await;
    assert!(daemon.log().contains("logind announced computer shutdown"));
}

#[tokio::test]
async fn keeps_inhibitor_until_goodbye_and_part_exit() {
    let root = ScratchDir::new("logind-ordered-stop");
    let socket = root.join("bus");
    let Some(bus) = PrivateBus::start(&socket).await else {
        return;
    };
    let mut logind = bus.logind(false, None).await;
    let mut daemon = Daemon::start(root, &socket, true);
    let pipe = logind.next_attempt().await.pipe.unwrap();
    wait_for("daemon to hold the inhibitor", || {
        process_has_pipe(daemon.pid(), &pipe).then_some(())
    })
    .await;
    daemon.ready().await;
    fs::write(daemon.root.join("allow-spawn"), b"").unwrap();
    wait_for("part to register", || {
        daemon.root.join("part.registered").exists().then_some(())
    })
    .await;
    let pid = fs::read_to_string(daemon.root.join("part.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !process_has_pipe(pid, &pipe),
        "part inherited the inhibitor"
    );

    logind.signal(true).await;
    let events_path = daemon.root.join("part.jsonl");
    let events = wait_for("part to reach its exit gate", || {
        let events = records(&events_path);
        events.iter().any(|e| e["kind"] == "eof").then_some(events)
    })
    .await;
    let goodbye = events
        .iter()
        .position(|event| event["kind"] == "goodbye")
        .expect("no GOODBYE");
    let eof = events
        .iter()
        .position(|event| event["kind"] == "eof")
        .unwrap();
    assert!(goodbye < eof);
    let proc = PathBuf::from(format!("/proc/{pid}"));
    assert!(proc.exists(), "part should be waiting at its exit gate");
    assert_eq!(
        rustix::io::read(&pipe, &mut [0u8]),
        Err(Errno::AGAIN),
        "inhibitor was released before the part ended"
    );

    fs::write(daemon.root.join("allow-exit"), b"").unwrap();
    wait_for("inhibitor pipe to close", || {
        match rustix::io::read(&pipe, &mut [0u8]) {
            Ok(0) => Some(()),
            Err(Errno::AGAIN) => None,
            other => panic!("unexpected inhibitor pipe read: {other:?}"),
        }
    })
    .await;
    assert!(
        !proc.exists(),
        "inhibitor pipe closed before the part was reaped"
    );
    daemon.wait_success().await;
    let terminal = records(&daemon.root.join("terminals.jsonl"));
    assert!(
        terminal.iter().any(|event| {
            event["module_id"] == PART
                && event["disposition"] == "daemon_shutdown"
                && event["exit_code"] == 0
                && event["exit_signal"].is_null()
        }),
        "part should have recorded its own exit 0 during shutdown: {terminal:?}"
    );
}

#[tokio::test]
async fn prepare_for_shutdown_false_keeps_serving() {
    let root = ScratchDir::new("logind-false");
    let socket = root.join("bus");
    let Some(bus) = PrivateBus::start(&socket).await else {
        return;
    };
    let mut logind = bus.logind(false, Some(false)).await;
    let mut daemon = Daemon::start(root, &socket, false);
    let pipe = logind.next_attempt().await.pipe.unwrap();
    wait_for("daemon to arm the inhibitor", || {
        daemon
            .log()
            .contains("shutdown inhibitor acquired")
            .then_some(())
    })
    .await;
    // Allow the already queued false signal to be handled before probing the
    // service and later ending it by SIGTERM, not by another logind signal.
    assert!(
        timeout(Duration::from_millis(250), daemon.child.wait())
            .await
            .is_err(),
        "false ended the daemon: {}",
        daemon.log()
    );
    daemon.ready().await;
    assert_eq!(rustix::io::read(&pipe, &mut [0u8]), Err(Errno::AGAIN));
    daemon.stop().await;
    assert!(!daemon.log().contains("logind announced computer shutdown"));
}

#[tokio::test]
async fn missing_refused_and_disconnected_bus_do_not_stop_the_daemon() {
    let root = ScratchDir::new("logind-reconnect");
    let socket = root.join("bus");
    let mut daemon = Daemon::start(root, &socket, false);
    daemon.ready().await;
    wait_for("missing bus to be logged", || {
        daemon
            .log()
            .contains("shutdown inhibitor unavailable")
            .then_some(())
    })
    .await;

    let Some(first_bus) = PrivateBus::start(&socket).await else {
        return;
    };
    let mut refused = first_bus.logind(true, None).await;
    assert!(refused.next_attempt().await.pipe.is_none());
    assert!(refused.next_attempt().await.pipe.is_none());
    assert_eq!(
        daemon
            .log()
            .matches("shutdown inhibitor unavailable")
            .count(),
        1,
        "repeated failures should not flood the log"
    );
    daemon.ready().await;

    refused.refuse.store(false, Ordering::Relaxed);
    let pipe = refused.next_attempt().await.pipe.unwrap();
    wait_for("daemon to hold the recovered inhibitor", || {
        process_has_pipe(daemon.pid(), &pipe).then_some(())
    })
    .await;
    first_bus.stop().await;
    wait_for("lost bus to be logged", || {
        (daemon
            .log()
            .matches("shutdown inhibitor unavailable")
            .count()
            == 2)
            .then_some(())
    })
    .await;
    // The daemon says it just before it closes its end.
    wait_for("daemon to close its end of the pipe", || {
        (rustix::io::read(&pipe, &mut [0u8]) != Err(Errno::AGAIN)).then_some(())
    })
    .await;
    assert_eq!(rustix::io::read(&pipe, &mut [0u8]), Ok(0));
    daemon.ready().await;

    let second_bus = PrivateBus::start(&socket)
        .await
        .expect("dbus-daemon already ran");
    let mut logind = second_bus.logind(false, None).await;
    let new_pipe = logind.next_attempt().await.pipe.unwrap();
    wait_for("daemon to hold the new bus's inhibitor", || {
        process_has_pipe(daemon.pid(), &new_pipe).then_some(())
    })
    .await;
    logind.signal(true).await;
    daemon.wait_success().await;
}

#[tokio::test]
async fn daemon_is_ready_while_bus_authentication_is_stalled() {
    let root = ScratchDir::new("logind-stalled-auth");
    let socket = root.join("bus");
    let listener = UnixListener::bind(&socket).unwrap();
    let mut daemon = Daemon::start(root, &socket, false);
    let (stream, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
    timeout(LIMIT, stream.readable()).await.unwrap().unwrap();
    // Never answer authentication. Readiness must arrive while the first
    // attempt is still connected, not after its authentication timeout.
    daemon.ready().await;
    loop {
        match stream.try_read(&mut [0u8; 128]) {
            Ok(0) => panic!("daemon waited for authentication to time out before serving"),
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("read stalled bus: {error}"),
        }
    }
    daemon.stop().await;
}
