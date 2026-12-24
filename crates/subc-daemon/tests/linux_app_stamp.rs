#![cfg(all(target_os = "linux", feature = "test-support"))]

use std::{
    fs::{self, File},
    os::unix::{
        fs::{symlink, MetadataExt, PermissionsExt},
        net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::linux::{current_path, stage_generation, LINUX_APP_ID};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer as _, SigningKey};
use rustix::process::{getuid, set_dumpable_behavior, DumpableBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::{
    manifest::{
        CapabilityDeclarations, Concurrency, ExecutionMode, IdentityScope, ModuleManifest,
        ProviderRole, Tool,
    },
    session::ModuleControlResponse,
    BindIdentity, Flags, Frame, FrameType, ModuleHelloBody, Priority, RouteTarget,
    PROTOCOL_VERSION,
};
use subc_transport::{
    authenticate_client_with_role,
    connection_file::{read_with_local_endpoint, ConnectionInfoWithLocalEndpoint},
    read_frame, write_frame, LocalEndpoint,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream},
    net::{TcpStream, UnixListener, UnixStream},
    time::{sleep, timeout},
};

const BUDGET: Duration = Duration::from_secs(12);
const MODULE: &str = "linux-stamp-target";
const PROBE_DUMPABLE: &str = "linux-stamp-probe-dumpable";
const PROBE_PROTECTED: &str = "linux-stamp-probe-protected";

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The name of the display server's socket in the test's runtime folder.
const SCREEN: &str = "wayland-test";

/// The folder of one test, and the display server that its app may use.
struct Rig(ScratchDir, #[expect(dead_code)] StdUnixListener);

impl Rig {
    fn new() -> Self {
        let folder = ScratchDir::new("linux-stamp");
        for dir in [
            "home",
            "run",
            "config/cortexkit",
            "data/cortexkit/apps/alfonso-desktop",
        ] {
            fs::create_dir_all(folder.path().join(dir)).unwrap();
        }
        let screen = StdUnixListener::bind(folder.path().join("run").join(SCREEN)).unwrap();
        let rig = Self(folder, screen);
        fs::set_permissions(rig.path("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            rig.path("config/cortexkit/subc.jsonc"),
            r#"{"version":1,"port":0,"modules":{}}"#,
        )
        .unwrap();
        rig
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    fn install(&self, image: &[u8], key: &SigningKey) {
        fs::write(
            self.path("data/cortexkit/apps/alfonso-desktop/alfonso-desktop"),
            image,
        )
        .unwrap();
        let asset = json!({
            "url":"https://invalid.example/app.zip", "sha256":"archive",
            "executable_sha256":format!("{:x}", Sha256::digest(image)),
        });
        let index = serde_json::to_vec(&json!({"schema":1,"channel":"test","generated_at_ms":0,
            "components":{LINUX_APP_ID:{"version":"0.2.0","release":"test","assets":{
                "linux-x64":{LINUX_APP_ID:asset}, "linux-arm64":{LINUX_APP_ID:asset},
            }}}
        }))
        .unwrap();
        let root = self.path("data/cortexkit/release-index");
        let signature = STANDARD.encode(key.sign(&index).to_bytes());
        symlink(
            stage_generation(&root, &index, &signature).unwrap(),
            current_path(&root),
        )
        .unwrap();
    }

    fn approve_test_image(&self, image: &[u8]) -> PathBuf {
        let path = self.path("alfonso-desktop-test");
        fs::write(&path, image).unwrap();
        let store = self.path("data/cortexkit/app-trust");
        fs::create_dir(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
        // Seed the digest-only store. This runner cannot answer an interactive
        // polkit prompt; launch and untrust still go through the real daemon.
        let records = vec![subc_control::ChecksumAppBuild::new(
            format!("{:x}", Sha256::digest(image)),
            path.to_str().unwrap().into(),
            None,
            1,
        )];
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&records).unwrap())
        );
        let file = store.join("trusted-builds.json");
        fs::write(
            &file,
            serde_json::to_vec(&json!({"digest":digest,"records":records})).unwrap(),
        )
        .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn start(&self, yama: &str, probe: &str, key: &SigningKey, approvals: Option<&str>) -> Daemon {
        let log = File::create(self.path("daemon.log")).unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut command = if approvals.is_some() {
            // Only a daemon executable named ckdev-* accepts scripted presence.
            let daemon = self.path("ckdev-linux-app-stamp");
            fs::copy(&exe, &daemon).unwrap();
            Command::new(daemon)
        } else {
            Command::new(exe)
        };
        command
            .args(["--exact", "isolated_daemon", "--ignored", "--nocapture"])
            .env_clear()
            .env("HOME", self.path("home"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("SUBC_STAMP_TEST_ROOT", self.0.path())
            .env("WAYLAND_DISPLAY", SCREEN)
            .env("RUNE_LINUX_FRAME", probe)
            .env("SUBC_TEST_YAMA_PTRACE_SCOPE", yama)
            .env(
                "CK_TEST_RELEASE_INDEX_PUBKEY",
                STANDARD.encode(key.verifying_key().to_bytes()),
            )
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        if let Some(approvals) = approvals {
            let script = self.path("operator-script");
            fs::write(&script, approvals).unwrap();
            command
                .env("SUBC_TEST_OPERATOR_SCRIPT", script)
                .env("SUBC_TEST_OPERATOR_EVENTS", self.path("operator-events"));
        }
        Daemon(command.spawn().unwrap())
    }

    fn assert_presence_answers(&self, expected: &[&str]) {
        let events = fs::read_to_string(self.path("operator-events")).unwrap();
        let answers = events
            .lines()
            .filter_map(|line| {
                let event: Value = serde_json::from_str(line).unwrap();
                (event["event"] == "provider_returned")
                    .then(|| event["result"].as_str().unwrap().to_owned())
            })
            .collect::<Vec<_>>();
        assert_eq!(answers, expected, "{events}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "started by the Linux stamp test with isolated XDG paths"]
async fn isolated_daemon() {
    let root = PathBuf::from(std::env::var_os("SUBC_STAMP_TEST_ROOT").unwrap());
    let config = subc_daemon::bootstrap::BootstrapConfig::from_env_for_daemon_binary()
        .unwrap()
        .with_local_listener_socket_dir(root.join("run/s"))
        .with_capture_logs_dir(root.join("logs"))
        .with_config_store_root(root.join("authority"))
        .unwrap();
    subc_daemon::bootstrap::run_with_config(config)
        .await
        .unwrap();
}

fn frame(kind: FrameType, corr: u64, body: &impl serde::Serialize) -> Frame {
    Frame::build(
        kind,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(body).unwrap(),
    )
    .unwrap()
}

async fn recv(stream: &mut (impl AsyncRead + Unpin)) -> Frame {
    timeout(BUDGET, read_frame(stream))
        .await
        .expect("daemon frame timed out")
        .unwrap()
        .expect("daemon closed connection")
}

async fn request(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    corr: u64,
    body: &impl serde::Serialize,
) -> Value {
    write_frame(stream, &frame(FrameType::Request, corr, body))
        .await
        .unwrap();
    let reply = recv(stream).await;
    assert_eq!(reply.header.corr, corr);
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    serde_json::from_slice(&reply.body).unwrap()
}

async fn connection_info(runtime: &Path) -> ConnectionInfoWithLocalEndpoint {
    timeout(BUDGET, async {
        loop {
            if let Ok(info) = read_with_local_endpoint(runtime.join("subc-connection.json")) {
                return info;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no daemon connection file at {}", runtime.display()))
}

async fn local(info: &ConnectionInfoWithLocalEndpoint) -> UnixStream {
    let Some(LocalEndpoint::Unix { path }) = &info.local_endpoint else {
        panic!("expected a Unix local endpoint");
    };
    let mut stream = UnixStream::connect(path).await.unwrap();
    authenticate_client_with_role(&mut stream, &info.info, BUDGET, "test")
        .await
        .unwrap();
    stream
}

async fn provider(info: &ConnectionInfoWithLocalEndpoint) -> TcpStream {
    let endpoint = &info.info.endpoints[0];
    let mut stream = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .unwrap();
    subc_transport::authenticate_client(&mut stream, &info.info, BUDGET)
        .await
        .unwrap();
    let mut manifest = ModuleManifest::builder(MODULE, "1.0.0")
        .provides(vec![ProviderRole::ToolProvider {
            tools: vec![Tool {
                name: "stamp.fixture".into(),
                description: None,
                execution_mode: ExecutionMode::Pure,
                schema: json!({"type":"object"}),
            }],
            identity_scope: vec![IdentityScope::Project, IdentityScope::Session],
            concurrency: Concurrency::ModuleManaged,
            emits_push: false,
            sub_supervises: false,
        }])
        .build();
    manifest.capabilities = Some(CapabilityDeclarations {
        provides: vec!["operator-app/v1".into()],
        requires: vec![],
        must_never_reach: vec![],
    });
    let hello = ModuleHelloBody {
        protocol_ver: PROTOCOL_VERSION,
        manifest,
        launch_nonce: None,
        resume_token: None,
        module_capabilities: None,
        control_ops: None,
    };
    write_frame(&mut stream, &frame(FrameType::Hello, 1, &hello))
        .await
        .unwrap();
    let reply = recv(&mut stream).await;
    assert_eq!(
        reply.header.ty,
        FrameType::HelloAck,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    stream
}

async fn relay_bind(probe: &mut BufStream<UnixStream>, provider: &mut TcpStream) -> Value {
    probe.write_all(b"b").await.unwrap();
    probe.flush().await.unwrap();
    let request = recv(provider).await;
    let bind: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(request.header.ty, FrameType::Request, "{bind}");
    assert_eq!(bind["op"], "route.bind", "{bind}");
    write_frame(
        provider,
        &frame(
            FrameType::Response,
            request.header.corr,
            &ModuleControlResponse::RouteBindAck {},
        ),
    )
    .await
    .unwrap();
    assert_eq!(probe_reply(probe).await["op"], "route.open");
    bind
}

async fn probe_reply(probe: &mut BufStream<UnixStream>) -> Value {
    let mut line = String::new();
    let bytes = timeout(BUDGET, probe.read_line(&mut line))
        .await
        .expect("app probe reply timed out")
        .unwrap();
    assert_ne!(bytes, 0, "app probe closed without a reply");
    serde_json::from_str(&line).unwrap()
}

async fn describe(stream: &mut UnixStream, corr: u64) -> Value {
    request(
        stream,
        corr,
        &subc_control::ConnectionDescribeRequest::new(),
    )
    .await
}

fn review_watch_request(corr: u64) -> Frame {
    let flags = Flags::new(false, Priority::Interactive, false);
    let flags = Flags(flags.0 | subc_protocol::FLAG_SUBSCRIPTION);
    let body = serde_json::to_vec(&subc_control::OperatorReviewWatchRequest::new()).unwrap();
    Frame::build(FrameType::Request, flags, 0, 0, corr, body).unwrap()
}

async fn review_watch(stream: &mut UnixStream, corr: u64) -> u64 {
    write_frame(stream, &review_watch_request(corr))
        .await
        .unwrap();
    let opening = recv(stream).await;
    assert_eq!(
        (opening.header.ty, opening.header.corr),
        (FrameType::Push, corr)
    );
    let opening: Value = serde_json::from_slice(&opening.body).unwrap();
    let generation = opening["watch"].as_u64().unwrap();
    assert_eq!(
        opening,
        json!({"event":"snapshot_begin","watch":generation,"count":0})
    );
    let end = recv(stream).await;
    assert_eq!((end.header.ty, end.header.corr), (FrameType::Push, corr));
    let end: Value = serde_json::from_slice(&end.body).unwrap();
    assert_eq!(end, json!({"event":"snapshot_end","watch":generation}));
    generation
}

fn review_answer(generation: u64) -> subc_control::OperatorReviewAnswerRequest {
    subc_control::OperatorReviewAnswerRequest::new(
        generation,
        "absent-review".into(),
        "absent-digest".into(),
        subc_control::OperatorReviewDecision::Approve,
    )
}

// The signed executable is this test binary. The launcher's allowlisted
// environment selects the app branch of the sole non-ignored test.
async fn run_probe(dumpable: bool) {
    if !dumpable {
        set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
    }
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let info = connection_info(&runtime).await;
    let mut daemon = local(&info).await;
    let first = describe(&mut daemon, 1).await;
    let mut control = BufStream::new(
        UnixStream::connect(runtime.join("probe.sock"))
            .await
            .unwrap(),
    );
    let mut result = first;
    let mut corr = 1;
    let mut review_generation = None;
    loop {
        control
            .write_all(format!("{result}\n").as_bytes())
            .await
            .unwrap();
        control.flush().await.unwrap();
        corr += 1;
        let mut command = [0];
        if timeout(BUDGET, control.read(&mut command))
            .await
            .unwrap()
            .unwrap()
            == 0
        {
            break;
        }
        result = match command[0] {
            b'b' => {
                request(
                    &mut daemon,
                    corr,
                    &json!({"op":"route.open",
                        "target":RouteTarget::ToolProvider { module_id: MODULE.into() },
                    "identity":BindIdentity::new("linux-stamp-fixture", format!("bind-{corr}")),
                    }),
                )
                .await
            }
            b'u' => {
                set_dumpable_behavior(DumpableBehavior::Dumpable).unwrap();
                describe(&mut daemon, corr).await
            }
            b'd' => describe(&mut daemon, corr).await,
            b'w' => {
                let generation = review_watch(&mut daemon, corr).await;
                review_generation = Some(generation);
                request(&mut daemon, corr + 10_000, &review_answer(generation)).await
            }
            b'x' => {
                write_frame(&mut daemon, &review_watch_request(corr))
                    .await
                    .unwrap();
                let reply = recv(&mut daemon).await;
                assert_eq!(
                    (reply.header.ty, reply.header.corr),
                    (FrameType::Error, corr)
                );
                serde_json::from_slice(&reply.body).unwrap()
            }
            b'a' => {
                let req = frame(
                    FrameType::Request,
                    corr,
                    &review_answer(review_generation.unwrap()),
                );
                write_frame(&mut daemon, &req).await.unwrap();
                let reply = recv(&mut daemon).await;
                assert_eq!(
                    (reply.header.ty, reply.header.corr),
                    (FrameType::Error, corr)
                );
                serde_json::from_slice(&reply.body).unwrap()
            }
            b'r' => {
                daemon = local(&info).await;
                describe(&mut daemon, corr).await
            }
            command => panic!("unexpected probe command {command}"),
        };
    }
}

fn assert_description(body: &Value, stamp: Option<&Value>, reason: Option<&str>) {
    assert_eq!(body["op"], "connection.describe", "{body}");
    assert_eq!(body["local"], true, "{body}");
    assert_eq!(body.get("operator_app"), stamp, "{body}");
    assert_eq!(
        body.get("operator_review"),
        stamp.map(|_| json!({"watch":true,"answer":true})).as_ref(),
        "{body}"
    );
    assert_eq!(
        body.get("linux_app"),
        reason
            .map(|reason| json!({"status":"unstamped","reason":reason}))
            .as_ref(),
        "{body}"
    );
}

fn protected_status_visible(pid: i32) -> bool {
    // The test and daemon run with the same uid and proc mount. On optional
    // runners, inspect the actual protected process rather than guessing from
    // the mount flags (which need not describe what this user can read).
    match fs::metadata(format!("/proc/{pid}/status")) {
        Ok(status) => {
            assert_ne!(
                status.uid(),
                getuid().as_raw(),
                "probe should be non-dumpable"
            );
            status.uid() == 0
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            false
        }
        Err(error) => panic!("could not inspect /proc/{pid}/status: {error}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stamp_real_daemon() {
    match std::env::var("RUNE_LINUX_FRAME").as_deref() {
        Ok(PROBE_DUMPABLE) => return run_probe(true).await,
        Ok(PROBE_PROTECTED) => return run_probe(false).await,
        _ => {}
    }
    let required = std::env::var_os("SUBC_REQUIRE_LINUX_APP_STAMP").is_some();
    if getuid().is_root() {
        assert!(!required, "Linux stamp lane must run as a non-root user");
        eprintln!(
            "skipping Linux stamp cases as root: status ownership cannot distinguish dumpability"
        );
        return;
    }
    let (left, _right) = StdUnixStream::pair().unwrap();
    let capture = subc_os::local_peer::capture_unix_peer(&left);
    let has_peer_pidfd = capture.linux_socket_peer().unwrap().pidfd().is_some();
    if !has_peer_pidfd {
        assert!(
            !required,
            "SO_PEERPIDFD is required in the Linux 6.5+ stamp lane"
        );
        eprintln!("SO_PEERPIDFD is unavailable; real daemon candidates must refuse with peer_identity_unverified");
    }
    let seed = STANDARD
        .decode(
            include_str!("../../cortexkit-release-index/tests/fixtures/index-signing-seed.b64")
                .trim(),
        )
        .unwrap();
    let key = SigningKey::from_bytes(&seed.try_into().unwrap());
    let image = fs::read(std::env::current_exe().unwrap()).unwrap();
    for (yama, probe_mode, reason, withdraw_stamp, approvals) in [
        (
            "0",
            PROBE_PROTECTED,
            Some("ptrace_unrestricted"),
            false,
            None,
        ),
        ("1", PROBE_DUMPABLE, Some("dumpable"), false, None),
        ("1", PROBE_PROTECTED, None, true, None),
        (
            "1",
            PROBE_PROTECTED,
            Some("not_trusted"),
            false,
            Some("decline\n"),
        ),
        ("1", PROBE_PROTECTED, None, true, Some("decline\napprove\n")),
    ] {
        let rig = Rig::new();
        let approved = if approvals.is_some() {
            Some(rig.approve_test_image(&image))
        } else {
            rig.install(&image, &key);
            None
        };
        let probe_server = UnixListener::bind(rig.path("run/probe.sock")).unwrap();
        let _daemon = rig.start(yama, probe_mode, &key, approvals);
        let info = connection_info(&rig.path("run")).await;
        let mut caller = local(&info).await;
        let reply = request(
            &mut caller,
            1,
            &subc_control::AppOpenRequest::new(LINUX_APP_ID),
        )
        .await;
        assert_eq!(reply["status"], "launched", "{reply}");
        let pid = reply["pid"].as_u64().unwrap() as i32;
        let pidfd = rustix::process::pidfd_open(
            rustix::process::Pid::from_raw(pid).unwrap(),
            rustix::process::PidfdFlags::empty(),
        )
        .unwrap();
        let _app = App(pidfd);

        assert_description(&describe(&mut caller, 2).await, None, None);
        let (probe, _) = timeout(BUDGET, probe_server.accept())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "app probe never connected: {}",
                    fs::read_to_string(rig.path("daemon.log")).unwrap()
                );
            })
            .unwrap();
        let mut probe = BufStream::new(probe);
        let mut description = probe_reply(&mut probe).await;
        if approvals.is_some() {
            assert_description(&description, None, Some("not_trusted"));
            if !withdraw_stamp {
                rig.assert_presence_answers(&["declined"]);
                let mut provider = provider(&info).await;
                assert!(relay_bind(&mut probe, &mut provider)
                    .await
                    .get("operator_app")
                    .is_none());
                continue;
            }

            let retry = request(
                &mut caller,
                5,
                &subc_control::AppOpenRequest::new(LINUX_APP_ID),
            )
            .await;
            assert_eq!(retry["status"], "already_running", "{retry}");
            assert_eq!(retry["pid"], pid, "approval must not relaunch the app");
            rig.assert_presence_answers(&["declined", "approved"]);
            probe.write_all(b"d").await.unwrap();
            probe.flush().await.unwrap();
            assert_description(&probe_reply(&mut probe).await, None, Some("not_trusted"));
            probe.write_all(b"r").await.unwrap();
            probe.flush().await.unwrap();
            description = probe_reply(&mut probe).await;
        }
        let reason =
            if !required && has_peer_pidfd && reason.is_none() && !protected_status_visible(pid) {
                eprintln!(
                    "cannot observe protected /proc/{pid}/status; expecting dumpable_unknown"
                );
                Some("dumpable_unknown")
            } else {
                reason
            };
        let stamp = json!({"app":LINUX_APP_ID,"pid":pid});
        let expected_stamp = (has_peer_pidfd && reason.is_none()).then_some(&stamp);
        let expected_reason = if has_peer_pidfd {
            reason
        } else {
            Some("peer_identity_unverified")
        };
        assert_description(&description, expected_stamp, expected_reason);
        if expected_stamp.is_none() {
            probe.write_all(b"x").await.unwrap();
            probe.flush().await.unwrap();
            assert_eq!(
                probe_reply(&mut probe).await["code"],
                "operator_carrier_required"
            );
        }

        if withdraw_stamp || probe_mode == PROBE_DUMPABLE {
            let mut provider = provider(&info).await;
            let bind = relay_bind(&mut probe, &mut provider).await;
            assert_eq!(bind.get("operator_app"), expected_stamp, "{bind}");
            if !withdraw_stamp {
                continue;
            }
            if let Some(path) = approved {
                let reply = request(
                    &mut caller,
                    3,
                    &subc_control::AppUntrustSelectorRequest::new(path.to_str().unwrap().into()),
                )
                .await;
                assert_eq!(reply["removed"], true, "{reply}");
                let reply = request(
                    &mut caller,
                    4,
                    &subc_control::AppTrustedRequest::new().with_launch_check(),
                )
                .await;
                assert_eq!(reply["entries"], json!([]), "{reply}");
                assert_eq!(reply["launch_check"]["reason"], "not_trusted", "{reply}");
                // Untrust closes every connection of the launch it revoked,
                // which ends the route bound above: the app's next request
                // finds its daemon connection gone.
                probe.write_all(b"d").await.unwrap();
                probe.flush().await.unwrap();
                let mut line = String::new();
                let bytes = timeout(BUDGET, probe.read_line(&mut line))
                    .await
                    .expect("app probe did not notice its closed connection")
                    .unwrap();
                assert_eq!(
                    bytes, 0,
                    "the untrusted app's connection stayed open: {line}"
                );
                continue;
            }
            if expected_stamp.is_some() {
                probe.write_all(b"w").await.unwrap();
                probe.flush().await.unwrap();
                assert_eq!(
                    probe_reply(&mut probe).await,
                    json!({"op":"operator.review_answer","outcome":"not_open"})
                );
                assert_eq!(
                    request(&mut provider, 200, &json!({"op":"operator.review_ready"})).await
                        ["desktop"],
                    true
                );
            }
            probe.write_all(b"u").await.unwrap();
            probe.flush().await.unwrap();
            let expected_reason = if has_peer_pidfd {
                "dumpable"
            } else {
                "peer_identity_unverified"
            };
            assert_description(&probe_reply(&mut probe).await, None, Some(expected_reason));
            if expected_stamp.is_some() {
                assert_eq!(
                    request(&mut provider, 201, &json!({"op":"operator.review_ready"})).await
                        ["desktop"],
                    false
                );
                probe.write_all(b"a").await.unwrap();
                probe.flush().await.unwrap();
                assert_eq!(
                    probe_reply(&mut probe).await["code"],
                    "operator_carrier_required"
                );
            }
            let next_bind = relay_bind(&mut probe, &mut provider).await;
            assert!(next_bind.get("operator_app").is_none(), "{next_bind}");
        }
    }
    a_directly_started_release_is_not_recognised(&image, &key).await;
}

/// The person starts the installed, signed and listed program without the
/// daemon. It protects itself as the real app does and still gets no mark.
async fn a_directly_started_release_is_not_recognised(image: &[u8], key: &SigningKey) {
    let rig = Rig::new();
    rig.install(image, key);
    let probe_server = UnixListener::bind(rig.path("run/probe.sock")).unwrap();
    let _daemon = rig.start("1", "", key, None);
    connection_info(&rig.path("run")).await;
    let installed = rig.path("data/cortexkit/apps/alfonso-desktop/alfonso-desktop");
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
    let _app = Daemon(
        Command::new(installed)
            .env_clear()
            .env("XDG_RUNTIME_DIR", rig.path("run"))
            .env("RUNE_LINUX_FRAME", PROBE_PROTECTED)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let (probe, _) = timeout(BUDGET, probe_server.accept())
        .await
        .expect("the directly started app never connected")
        .unwrap();
    let mut probe = BufStream::new(probe);
    assert_description(&probe_reply(&mut probe).await, None, None);
    probe.write_all(b"x").await.unwrap();
    probe.flush().await.unwrap();
    assert_eq!(
        probe_reply(&mut probe).await["code"],
        "operator_carrier_required"
    );
}

struct App(std::os::fd::OwnedFd);

impl Drop for App {
    fn drop(&mut self) {
        let _ = rustix::process::pidfd_send_signal(&self.0, rustix::process::Signal::KILL);
    }
}
