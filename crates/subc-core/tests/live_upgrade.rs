#![forbid(unsafe_code)]
// The daemon only carries children across exec on Linux and macOS.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "live_upgrade/approvers.rs"]
mod approvers;
mod common;
#[path = "fixtures/channel_module_rs/events.rs"]
mod fixture_events;
#[path = "live_upgrade/held_computer.rs"]
mod held_computer;
#[path = "live_upgrade/machine_copy.rs"]
mod machine_copy;

use std::{
    fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use common::{connect_authed_client, kit::ShortRoot};
use serde_json::{json, Value};
use subc_client_rs::{CallOptions, SubcConsumer};
use subc_control::{ClientControlRequest, ConsumerIdentity};
use subc_protocol::{BindIdentity, Flags, FrameType, Priority, RouteTarget};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UnixListener},
    process::{Child, Command},
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(24);
const CARRY: &str = "carried-stub";
const AUTO: &str = "auto-stub";
const MANUAL: &str = "manual-stub";
const FAILED: &str = "failed-module";
const SWITCHED_OFF: &str = "switched-off-module";
const NONCE_CONSUMER: &str = "nonce-consumer-stub";
const NATS_SERVER: &str = "nats-server";
const NATS_HUB: &str = "nats-hub";

fn isolated(program: impl AsRef<Path>, root: &Path) -> Command {
    let mut command = Command::new(program.as_ref());
    command
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root.join("runtime"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("HOME", root)
        .env("TMPDIR", root)
        .env(
            "SUBC_CONNECTION_FILE",
            root.join("runtime")
                .join(subc_transport::CONNECTION_FILE_NAME),
        )
        .kill_on_drop(true)
        .stdin(Stdio::null());
    command
}

struct Rig {
    root: ShortRoot,
    process: Child,
    connection: PathBuf,
    executable: PathBuf,
}

enum UpgradeFixture {
    Standard,
    Approvers,
    MachineCopy {
        copied: bool,
        settings: bool,
    },
    MachineCopyWithManualStart,
    /// One module that notes its start, and a stand-in for the vault's programs.
    HeldComputer {
        replaced: bool,
    },
    /// One module that fails until the file `repaired` exists, and one that runs.
    /// Neither speaks the wire protocol.
    FailedModule,
    ResumeBindGate,
    NonceConsumer,
    ChannelNonceConsumer,
    /// The program lies in the module's app, and looks for the plain program
    /// `ck-helper` beside itself.
    HelperBeside,
    /// Both instances of the NATS wrapper, each running a real engine.
    NatsWrapper {
        wrapper: PathBuf,
        engine: PathBuf,
    },
    ReleaseOrigin {
        signed_at_launch: bool,
        format_3_recipient: bool,
        wait_for_attestation: bool,
        /// The program lies in the module's app, and the settings name the
        /// link to it, as on macOS.
        in_app: bool,
    },
}

/// Put the module's program into an app and link to it from `bin/`, as
/// `ck upgrade` does on macOS. An app that is there already is replaced, and
/// the old one is deleted. Returns the link.
async fn install_app(root: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_BIN_EXE_channel-module-rs"));
    let name = source.file_name().unwrap();
    let data = root.join("data/cortexkit");
    let app = data.join("apps").join(CARRY).join("Carried Stub.app");
    let old = data.join("old-app");
    let replaces = app.exists();
    if replaces {
        fs::rename(&app, &old).unwrap();
    }
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::create_dir_all(data.join("bin")).unwrap();
    assert!(isolated("cp", root)
        .args([source, &app.join("Contents/MacOS").join(name)])
        .status()
        .await
        .unwrap()
        .success());
    let link = data.join("bin").join(name);
    if replaces {
        fs::remove_dir_all(old).unwrap();
    } else {
        let target = Path::new("../apps")
            .join(CARRY)
            .join("Carried Stub.app/Contents/MacOS");
        std::os::unix::fs::symlink(target.join(name), &link).unwrap();
    }
    link
}

impl Rig {
    async fn start() -> Self {
        Self::start_with(UpgradeFixture::Standard).await
    }

    async fn start_with(fixture: UpgradeFixture) -> Self {
        let root = ShortRoot::create_short_socket_root();
        let executable = root.join("ckdev-subc-upgrade-fixture");
        let connection = root
            .join("runtime")
            .join(subc_transport::CONNECTION_FILE_NAME);
        fs::create_dir_all(root.join("runtime")).unwrap();
        fs::create_dir_all(root.join("config/cortexkit")).unwrap();
        let module = |fixture: &str, enabled: bool, registration_channel: bool| {
            json!({
                "program": env!("CARGO_BIN_EXE_channel-module-rs"),
                "enabled":enabled,"reserved":true,"registration_channel":registration_channel,
                "restart":{"max_restarts":0},"drain_timeout_ms":900,
                "env":{
                    "CHANNEL_MODULE_ROOT":root.path(),"CHANNEL_MODULE_UPGRADE_FIXTURE":fixture,
                    "XDG_DATA_HOME":root.join("data"),"XDG_RUNTIME_DIR":root.join("runtime"),
                    "XDG_CONFIG_HOME":root.join("config"),"HOME":root.path(),
                },
            })
        };
        let modules = match &fixture {
            UpgradeFixture::Approvers => {
                machine_copy::prepare_settings(root.path());
                json!({"callosum": module("approver-bridge", true, true)})
            }
            UpgradeFixture::Standard => json!({
                CARRY:module("e2e-carry", true, true),
                AUTO:module("slow-stop", true, true),
                MANUAL:module("plain", false, true),
            }),
            UpgradeFixture::MachineCopy { settings: true, .. } => {
                machine_copy::prepare_settings(root.path());
                json!({})
            }
            UpgradeFixture::MachineCopy { copied, .. } => {
                machine_copy::configure(root.path(), *copied, module)
            }
            UpgradeFixture::MachineCopyWithManualStart => {
                let mut config = machine_copy::configure(root.path(), false, module);
                config["fixture-e"]["enabled"] = json!(false);
                config
            }
            UpgradeFixture::HeldComputer { replaced } => {
                held_computer::configure(root.path(), *replaced)
            }
            UpgradeFixture::ResumeBindGate => json!({}),
            UpgradeFixture::FailedModule => {
                let shell = |script: String| {
                    let mut module = module("plain", true, false);
                    module["program"] = json!("/bin/sh");
                    module["args"] = json!(["-c", script]);
                    module["protocol"] = json!("none");
                    module["reserved"] = json!(false);
                    module
                };
                let repaired = root.join("repaired");
                json!({
                    FAILED:shell(format!("[ -e '{}' ] && exec sleep 300; exit 17", repaired.display())),
                    SWITCHED_OFF:shell("exec sleep 300".into()),
                })
            }
            UpgradeFixture::NonceConsumer => json!({
                NONCE_CONSUMER:module("nonce-consumer", true, false),
            }),
            UpgradeFixture::ChannelNonceConsumer => json!({
                NONCE_CONSUMER:module("channel-nonce-consumer", true, true),
            }),
            UpgradeFixture::HelperBeside => {
                let mut carried = module("helper-beside", true, true);
                let link = install_app(root.path()).await;
                fs::write(link.with_file_name("ck-helper"), "").unwrap();
                carried["program"] = json!(link);
                carried["overlap"] = json!("safe");
                carried["restart"] = json!({"max_restarts":5,"backoff_ms":10});
                json!({ CARRY:carried })
            }
            UpgradeFixture::NatsWrapper { wrapper, engine } => json!({
                NATS_SERVER:nats_wrapper(root.path(), NATS_SERVER, wrapper, engine),
                NATS_HUB:nats_wrapper(root.path(), NATS_HUB, wrapper, engine),
            }),
            UpgradeFixture::ReleaseOrigin {
                signed_at_launch,
                in_app,
                wait_for_attestation,
                ..
            } => {
                // A module that starts before this computer has any list gets
                // its mark with the first one, also while it runs. So the list
                // exists from the start, and only what it names differs.
                publish_release_origin(root.path(), *signed_at_launch);
                let mut carried = module(
                    if *wait_for_attestation {
                        "release-attestation"
                    } else {
                        "release-carry"
                    },
                    true,
                    true,
                );
                // The mark requires a health answer from this registration.
                carried["health"] = json!({ "cadence_ms": 100 });
                if *in_app {
                    carried["program"] = json!(install_app(root.path()).await);
                }
                json!({ CARRY:carried })
            }
        };
        fs::write(
            root.join("config/cortexkit/subc.jsonc"),
            json!({
                "version":1,"privileged_operator_prompt":"log",
                "modules": modules,
            })
            .to_string(),
        )
        .unwrap();
        let approval = root.join("approvals");
        let approvals = if matches!(fixture, UpgradeFixture::Approvers) {
            "approve\napprove-interactively\n".to_owned()
        } else if matches!(
            fixture,
            UpgradeFixture::MachineCopy {
                copied: true,
                settings: false
            } | UpgradeFixture::HeldComputer { .. }
        ) {
            format!("decline\n{}", "approve\n".repeat(12))
        } else {
            "approve\n".repeat(12)
        };
        fs::write(&approval, approvals).unwrap();
        let binary = common::ckdev_subc_under_test();
        assert!(isolated("cp", root.path())
            .args([&binary, &executable])
            .status()
            .await
            .unwrap()
            .success());
        // Use a fixed port so the old and new images serve the same endpoint.
        // The port comes from a bind to port 0 that is released before the
        // daemon binds it, so a parallel test can take it in between; the daemon
        // then exits at once with "in use". Start again on another port.
        let mut root = root;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let log = fs::File::create(root.join("launch.log")).unwrap();
            let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut command = isolated(&executable, root.path());
            if matches!(fixture, UpgradeFixture::ResumeBindGate) {
                command.env("SUBC_TEST_RESUME_BIND_GATE", root.join("bind.sock"));
            } else if matches!(fixture, UpgradeFixture::Standard) {
                command
                    .env("SUBC_TEST_RESUME_PAUSE_MODULE", CARRY)
                    .env("SUBC_TEST_RESUME_PAUSE_LOCAL_LISTENER", "1");
            } else if matches!(
                fixture,
                UpgradeFixture::Approvers
                    | UpgradeFixture::MachineCopy { .. }
                    | UpgradeFixture::MachineCopyWithManualStart
                    | UpgradeFixture::HeldComputer { .. }
            ) {
                machine_copy::command(&mut command, root.path(), port);
            } else if let UpgradeFixture::ReleaseOrigin {
                format_3_recipient, ..
            } = fixture
            {
                use base64::{engine::general_purpose::STANDARD, Engine as _};

                command
                    .arg("--config-store-root")
                    .arg(root.join("authority"))
                    .env(
                        "CK_TEST_RELEASE_INDEX_PUBKEY",
                        STANDARD.encode(release_signing_key().verifying_key().to_bytes()),
                    )
                    .env("SUBC_TEST_CONFIG_GATE", "1")
                    .env("CK_LOG", "info");
                if format_3_recipient {
                    command.env("SUBC_TEST_UPGRADE_FORMAT_3", "1");
                }
                // Cargo supplies a loader search path on macOS and Linux.
                // Launch the fixture without ambient loader configuration.
                for (name, _) in std::env::vars_os() {
                    let bytes = name.as_encoded_bytes();
                    if bytes.starts_with(b"DYLD_")
                        || matches!(bytes, b"LD_PRELOAD" | b"LD_LIBRARY_PATH" | b"LD_AUDIT")
                    {
                        command.env_remove(name);
                    }
                }
            }
            let process = command
                .env("SUBC_TEST_OPERATOR_SCRIPT", &approval)
                .env("SUBC_CGROUP_PLACEMENT", "disabled")
                .env("SUBC_PORT", port.to_string())
                .env_remove("SUBC_TEST_UPGRADE_TEAM_ID")
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap();
            let mut rig = Self {
                root,
                process,
                connection: connection.clone(),
                executable: executable.clone(),
            };
            let up = timeout(WAIT, async {
                loop {
                    if let Ok(describe) = rig.describe().await {
                        if describe["counters"]["daemon_identity"]["pid"]
                            == rig.process.id().unwrap()
                        {
                            return true;
                        }
                    }
                    if let Ok(Some(_)) = rig.process.try_wait() {
                        return false;
                    }
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await;
            match up {
                Ok(true) => return rig,
                Ok(false) if attempt < 3 && rig.logs().contains("in use on loopback") => {
                    root = rig.root;
                }
                _ => panic!("daemon did not come up: {}", rig.logs()),
            }
        }
    }

    fn run_dir(&self) -> PathBuf {
        self.root.join("data/cortexkit/run")
    }

    fn ck(&self) -> Command {
        let mut command = isolated(common::ckdev_ck(), self.root.path());
        command
            .arg("--subc")
            .arg(&self.connection)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    async fn stage(&self) {
        let stage = self.root.join("staged");
        assert!(isolated("cp", self.root.path())
            .args([&self.executable, &stage])
            .status()
            .await
            .unwrap()
            .success());
        fs::rename(stage, &self.executable).unwrap();
    }

    async fn describe(&self) -> io::Result<Value> {
        control(
            &mut connect_authed_client(&self.connection).await?,
            &ClientControlRequest::ServerDescribe {},
        )
        .await
        .map(|(kind, body)| {
            assert_eq!(kind, FrameType::Response, "{body}");
            body
        })
    }

    async fn carried_origin_and_mark(&self) -> io::Result<(Value, Value)> {
        let (_, catalog) = control(
            &mut connect_authed_client(&self.connection).await?,
            &ClientControlRequest::CatalogList {
                module_id: Some(CARRY.into()),
            },
        )
        .await?;
        let entry = &catalog["modules"][0];
        Ok((entry["origin"].clone(), entry["first_party"].clone()))
    }

    fn events(&self, module: &str) -> Vec<Value> {
        parse_events(&self.event_log(module))
    }

    fn event_log(&self, module: &str) -> String {
        fs::read_to_string(self.root.join(format!("{module}.events"))).unwrap_or_default()
    }

    async fn wait_for_event(&self, module: &str, event: &str, count: usize) -> Vec<Value> {
        timeout(WAIT, async {
            loop {
                let events: Vec<_> = self
                    .events(module)
                    .into_iter()
                    .filter(|entry| entry["event"] == event)
                    .collect();
                if events.len() >= count {
                    break events;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{module} did not record {event}:\n{}\n{}",
                self.event_log(module),
                self.all_logs()
            )
        })
    }

    async fn registered_pid(&self, module: &str, previous: Option<u32>) -> u32 {
        timeout(WAIT, async {
            loop {
                if let Some(pid) =
                    fs::read_to_string(self.root.join(format!("{module}.registered")))
                        .ok()
                        .and_then(|raw| raw.parse().ok())
                {
                    if previous != Some(pid) {
                        break pid;
                    }
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{module} did not register: {}", self.logs()))
    }

    fn logs(&self) -> String {
        let mut logs = fs::read_to_string(self.root.join("launch.log")).unwrap_or_default();
        for entry in fs::read_dir(self.run_dir().join("logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            logs.push_str(&fs::read_to_string(entry.path()).unwrap_or_default());
        }
        logs
    }

    /// The daemon's output and every file under its run folder's logs,
    /// including per-day segments in subfolders, each under its path.
    fn all_logs(&self) -> String {
        let mut text = fs::read_to_string(self.root.join("launch.log")).unwrap_or_default();
        let mut directories = vec![self.run_dir().join("logs")];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    directories.push(entry.path());
                } else {
                    text += &format!(
                        "\n{}:\n{}",
                        entry.path().display(),
                        fs::read_to_string(entry.path()).unwrap_or_default()
                    );
                }
            }
        }
        text
    }

    fn upgrade(&self) -> Child {
        self.ck()
            .args(["--json", "daemon", "upgrade", "--in-place"])
            .spawn()
            .unwrap()
    }

    /// Run an in-place upgrade once the daemon accepts it. The daemon answers
    /// `upgrade_busy` (exit 3) while module lifecycle or background work it
    /// started at launch is still running, and the person is told to try again;
    /// do the same here instead of racing that work.
    async fn upgrade_when_idle(&self) -> Output {
        timeout(WAIT, async {
            loop {
                let output = self.upgrade().wait_with_output().await.unwrap();
                let busy = output.status.code() == Some(3)
                    && serde_json::from_slice::<Value>(&output.stdout)
                        .is_ok_and(|reply| reply["reason"] == "upgrade_busy");
                if !busy {
                    break output;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the daemon stayed busy for an upgrade: {}", self.logs()))
    }
}

fn parse_events(log: &str) -> Vec<Value> {
    log.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[test]
fn live_upgrade_fixture_events_survive_concurrent_appends() {
    struct CompetingAppend {
        output: Vec<u8>,
        config: Option<Value>,
    }

    impl io::Write for CompetingAppend {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            // Schedule the config callback after the first write, even if the
            // connected callback has not finished writing its record yet.
            if let Some(config) = self.config.take() {
                fixture_events::append_event(&mut self.output, &config)?;
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let connected = json!({"event": "connected"});
    let config = json!({"event": "config", "state": "unstamped"});
    let mut writer = CompetingAppend {
        output: Vec::new(),
        config: Some(config.clone()),
    };
    fixture_events::append_event(&mut writer, &connected).unwrap();
    let log = String::from_utf8(writer.output).unwrap();
    assert_eq!(parse_events(&log), [connected, config], "{log:?}");
}

fn report(output: Output, code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ck emits exactly one JSON document")
}

fn release_signing_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[18; 32])
}

fn publish_release_origin(root: &Path, lists_module: bool) {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use cortexkit_release_index::{current_target, kept};
    use ed25519_dalek::Signer;
    use sha2::{Digest, Sha256};

    let program = Path::new(env!("CARGO_BIN_EXE_channel-module-rs"));
    let name = program.file_name().unwrap().to_str().unwrap();
    let digest = format!("{:x}", Sha256::digest(fs::read(program).unwrap()));
    let target = current_target().unwrap();
    let components = if lists_module {
        json!({"fixture": {"release": "v1", "version": "1.0.0", "assets": {
            target: { name: {
                "url": "https://example.invalid/module",
                "sha256": digest,
                "executable_sha256": digest,
            }}
        }}})
    } else {
        json!({})
    };
    let bytes = serde_json::to_vec(
        &json!({"schema": 1, "channel": "alpha", "generated_at_ms": 1, "components": components}),
    )
    .unwrap();
    let signature = STANDARD.encode(release_signing_key().sign(&bytes).to_bytes());
    let index = root.join("data/cortexkit/release-index");
    let generation = kept::stage_generation(&index, &bytes, &signature).unwrap();
    let staged = index.join("next-test-generation");
    std::os::unix::fs::symlink(generation, &staged).unwrap();
    fs::rename(staged, kept::current_path(&index)).unwrap();
}

async fn assert_carried_release_origin(
    signed_at_launch: bool,
    lists_module_at_resume: bool,
    format_3_recipient: bool,
) {
    let rig = Rig::start_with(UpgradeFixture::ReleaseOrigin {
        signed_at_launch,
        format_3_recipient,
        in_app: false,
        wait_for_attestation: false,
    })
    .await;
    let pid = rig.registered_pid(CARRY, None).await;
    rig.wait_for_event(CARRY, "connected", 1).await;
    let wait_for_mark = |expected| {
        let rig = &rig;
        async move {
            let expected_origin = if expected { "release" } else { "other" };
            timeout(WAIT, async {
                loop {
                    if rig
                        .carried_origin_and_mark()
                        .await
                        .is_ok_and(|(origin, mark)| origin == expected_origin && mark == expected)
                    {
                        break;
                    }
                    sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "expected origin={expected_origin}, first_party={expected}: {}",
                    rig.logs()
                )
            });
        }
    };
    wait_for_mark(signed_at_launch).await;
    if signed_at_launch != lists_module_at_resume {
        publish_release_origin(rig.root.path(), lists_module_at_resume);
    }
    rig.stage().await;
    let output = rig.upgrade_when_idle().await;
    let result = report(output, 0);
    assert_eq!(result["outcome"], "upgraded", "{result}");
    let acks = rig.wait_for_event(CARRY, "hello_ack", 2).await;
    assert_eq!(
        acks[1]["pid"],
        pid,
        "the process must resume without a restart: {:?}\n{}",
        rig.events(CARRY),
        rig.all_logs()
    );
    let first_party = signed_at_launch && lists_module_at_resume && !format_3_recipient;
    if !first_party {
        let message = "carried module has no qualifying launch evidence";
        let logs = timeout(WAIT, async {
            loop {
                let logs = rig.logs();
                if logs.contains(message) {
                    break logs;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "resume must report missing or unmatched launch evidence: {}",
                rig.logs()
            )
        });
        assert_eq!(logs.matches(message).count(), 1, "{logs}");
        assert!(
            logs.lines()
                .any(|line| line.contains(message) && line.contains(CARRY)),
            "{logs}"
        );
    }
    wait_for_mark(first_party).await;
}

#[tokio::test]
async fn live_upgrade_carried_release_origin_is_marked_on_resume() {
    assert_carried_release_origin(true, true, false).await;
}

#[tokio::test]
async fn live_upgrade_first_own_bind_waits_for_the_carried_mark() {
    let rig = Rig::start_with(UpgradeFixture::ReleaseOrigin {
        signed_at_launch: true,
        format_3_recipient: false,
        in_app: false,
        wait_for_attestation: true,
    })
    .await;
    let pid = rig.registered_pid(CARRY, None).await;
    rig.wait_for_event(CARRY, "connected", 1).await;
    let binds = rig.wait_for_event(CARRY, "bind", 1).await;
    assert_eq!(
        binds[0]["caller"]["first_party"],
        true,
        "first bind after start: {}; daemon log: {}",
        binds[0],
        rig.logs(),
    );
    rig.stage().await;

    let hold = rig.root.join("hold-resume-health");
    fs::write(&hold, "").unwrap();
    let (output, ()) = tokio::join!(rig.upgrade_when_idle(), async {
        rig.wait_for_event(CARRY, "reconnected_opening", 1).await;
        sleep(Duration::from_millis(300)).await;
        fs::remove_file(hold).unwrap();
    });
    let result = report(output, 0);
    assert_eq!(result["carried"], json!([CARRY]));
    let acks = rig.wait_for_event(CARRY, "hello_ack", 2).await;
    assert_eq!(acks[1]["pid"], pid);

    let binds = rig.wait_for_event(CARRY, "bind", 2).await;
    let caller = &binds[1]["caller"];
    assert_eq!(caller["claim"], "own", "{caller}");
    assert_eq!(caller["origin"], "release", "{caller}");
    assert_eq!(caller["first_party"], true, "{caller}");
    assert_eq!(caller["declaration"], json!({"items": ["test"]}));
    rig.wait_for_event(CARRY, "reconnected", 1).await;
}

#[tokio::test]
async fn live_upgrade_carried_release_origin_is_other_after_withdrawal() {
    assert_carried_release_origin(true, false, false).await;
}

#[tokio::test]
async fn live_upgrade_carried_release_origin_is_other_without_launch_evidence() {
    assert_carried_release_origin(false, true, false).await;
}

#[tokio::test]
async fn live_upgrade_carried_release_origin_is_other_after_format_3_downgrade() {
    assert_carried_release_origin(true, true, true).await;
}

/// The service is upgraded in place while a module runs whose program lies in
/// an app. The module goes on in the same process and still counts as a
/// CortexKit release. After an update has replaced the app's folder, the process
/// goes on only on Linux. macOS gives
/// only a path for a running process, so the new service can't make sure what
/// runs there and starts the module again, as it does for a plain program whose
/// file was replaced.
#[tokio::test]
async fn live_upgrade_carries_a_module_in_an_app() {
    let rig = Rig::start_with(UpgradeFixture::ReleaseOrigin {
        signed_at_launch: true,
        format_3_recipient: false,
        in_app: true,
        wait_for_attestation: false,
    })
    .await;
    let pid = rig.registered_pid(CARRY, None).await;
    rig.wait_for_event(CARRY, "connected", 1).await;
    let wait_for_mark = || async {
        timeout(WAIT, async {
            while !rig
                .carried_origin_and_mark()
                .await
                .is_ok_and(|(origin, mark)| origin == "release" && mark == true)
            {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no mark: {}", rig.logs()));
    };
    let image = |pid: u32, expected: &'static str| {
        let rig = &rig;
        async move {
            let (kind, reply) = control(
                &mut connect_authed_client(&rig.connection).await.unwrap(),
                &ClientControlRequest::SupervisorProvenance {
                    module_id: Some(CARRY.into()),
                },
            )
            .await
            .unwrap();
            assert_eq!(kind, FrameType::Response, "{reply}");
            let observed = &reply["modules"][0]["daemon_observed"];
            assert_eq!(observed["pid"], pid, "{reply}");
            let program = Path::new(env!("CARGO_BIN_EXE_channel-module-rs"));
            let link = rig
                .root
                .join("data/cortexkit/bin")
                .join(program.file_name().unwrap());
            assert_eq!(observed["spawned_from"], json!(link), "{reply}");
            assert_eq!(observed["running_image"]["status"], expected, "{reply}");
        }
    };
    let upgrade = |acks: usize| {
        let rig = &rig;
        async move {
            rig.stage().await;
            let result = report(rig.upgrade_when_idle().await, 0);
            assert_eq!(result["outcome"], "upgraded", "{result}");
            let acks = rig.wait_for_event(CARRY, "hello_ack", acks).await;
            acks.last().unwrap()["pid"].as_u64().unwrap() as u32
        }
    };
    wait_for_mark().await;
    image(pid, "match").await;
    assert_eq!(upgrade(2).await, pid, "the process must resume");
    wait_for_mark().await;
    image(pid, "match").await;

    install_app(rig.root.path()).await;
    // Linux compares what is in the files, and this is the same build again.
    let replaced = if cfg!(target_os = "macos") {
        "mismatch"
    } else {
        "match"
    };
    image(pid, replaced).await;
    let after = upgrade(3).await;
    assert_eq!(after == pid, cfg!(target_os = "linux"));
    wait_for_mark().await;
    image(after, "match").await;
}

/// On macOS a module's program lies in an app, and its helpers stay plain
/// programs in `bin/`. A module finds a helper beside the path it was started by,
/// so every start must use the link in `bin/` that the settings name, and never
/// the place it leads to.
#[tokio::test]
async fn a_module_in_an_app_is_always_started_by_its_link() {
    let rig = Rig::start_with(UpgradeFixture::HelperBeside).await;
    let name = Path::new(env!("CARGO_BIN_EXE_channel-module-rs"))
        .file_name()
        .unwrap();
    let link = rig.root.join("data/cortexkit/bin").join(name);
    // Linux reports the place of the file in either case.
    let by_link = json!({"argv0":true, "current_exe":cfg!(target_os = "macos")});
    for (program, expected) in [
        (link.clone(), by_link.clone()),
        (
            fs::canonicalize(&link).unwrap(),
            json!({"argv0":false, "current_exe":false}),
        ),
    ] {
        let output = isolated(&program, rig.root.path())
            .arg("--helper-beside")
            .output()
            .await
            .unwrap();
        let found: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(found, expected, "{}", program.display());
    }

    let crash = |pid: u32| {
        let root = rig.root.path();
        async move {
            let killed = isolated("kill", root)
                .args(["-9", &pid.to_string()])
                .status();
            assert!(killed.await.unwrap().success());
        }
    };
    let looked = |start: &'static str, count: usize| {
        let (rig, by_link) = (&rig, &by_link);
        async move {
            let events = rig.wait_for_event(CARRY, "looked", count).await;
            assert_eq!(events.len(), count, "{start}: {events:?}");
            let last = &events[count - 1];
            assert_eq!(&last["found"], by_link, "{start}");
            last["pid"].as_u64().unwrap() as u32
        }
    };
    let first = looked("an ordinary start", 1).await;
    assert_eq!(rig.registered_pid(CARRY, None).await, first);
    crash(first).await;
    let restarted = looked("a restart after a crash", 2).await;
    assert_eq!(rig.registered_pid(CARRY, Some(first)).await, restarted);

    let (kind, reply) = control(
        &mut connect_authed_client(&rig.connection).await.unwrap(),
        &ClientControlRequest::SupervisorSwap {
            module_id: CARRY.into(),
            ready_timeout_ms: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(kind, FrameType::Response, "{reply}");
    let swapped = looked("a swap", 3).await;
    assert_eq!(rig.registered_pid(CARRY, Some(restarted)).await, swapped);

    rig.stage().await;
    let result = report(rig.upgrade_when_idle().await, 0);
    assert_eq!(result["outcome"], "upgraded", "{result}");
    let adopted = looked("a module that the next service adopted", 4).await;
    assert_eq!(adopted, swapped, "it must be the same process");

    crash(adopted).await;
    let after = looked("a crash after the adoption", 5).await;
    assert_ne!(after, adopted);
}

/// The config entry for one instance of the NATS wrapper. Its server listens on ports the
/// kernel chooses and names them in a file under `<instance>-ports`.
fn nats_wrapper(root: &Path, module_id: &str, wrapper: &Path, engine: &Path) -> Value {
    let ports = root.join(format!("{module_id}-ports"));
    fs::create_dir_all(&ports).unwrap();
    let config = root.join(format!("{module_id}.conf"));
    fs::write(
        &config,
        format!(
            "listen: \"127.0.0.1:-1\"\nports_file_dir: {}\njetstream {{ store_dir: {} }}\n",
            json!(ports),
            json!(root.join(format!("{module_id}-js"))),
        ),
    )
    .unwrap();
    json!({
        "program":wrapper,"args":["-c",config,"--engine",engine],
        "protocol":"subc","enabled":true,"reserved":true,"registration_channel":true,
        "restart":{"max_restarts":0},"drain_timeout_ms":5000,
        "env":{
            "XDG_DATA_HOME":root.join("data"),"XDG_RUNTIME_DIR":root.join("runtime"),
            "XDG_CONFIG_HOME":root.join("config"),"HOME":root,
        },
    })
}

/// The wrapper's one child, its engine.
async fn engine_of(rig: &Rig, wrapper: u32) -> u32 {
    timeout(WAIT, async {
        loop {
            let output = isolated("pgrep", rig.root.path())
                .args(["-P", &wrapper.to_string()])
                .output()
                .await
                .unwrap();
            if let Ok(pid) = String::from_utf8_lossy(&output.stdout).trim().parse() {
                return pid;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("wrapper {wrapper} has no engine: {}", rig.all_logs()))
}

/// The client port in the ports file the engine writes once it listens.
async fn client_port(rig: &Rig, module_id: &str) -> u16 {
    let ports = rig.root.join(format!("{module_id}-ports"));
    timeout(WAIT, async {
        loop {
            let port = fs::read_dir(&ports)
                .unwrap()
                .filter_map(|entry| fs::read_to_string(entry.unwrap().path()).ok())
                .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
                .find_map(|ports| {
                    let url = ports["nats"][0].as_str()?;
                    url.rsplit(':').next()?.parse().ok()
                });
            if let Some(port) = port {
                return port;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{module_id} did not listen: {}", rig.all_logs()))
}

async fn supervised_pid(rig: &Rig, module_id: &str) -> u32 {
    let (kind, provenance) = control(
        &mut connect_authed_client(&rig.connection).await.unwrap(),
        &ClientControlRequest::SupervisorProvenance {
            module_id: Some(module_id.into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(kind, FrameType::Response, "{provenance}");
    provenance["modules"][0]["daemon_observed"]["pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("no pid for {module_id}: {provenance}")) as u32
}

/// Asks the module for its health now, over whatever connection it holds.
async fn probe_health(rig: &Rig, module_id: &str) -> Value {
    timeout(WAIT, async {
        loop {
            let (kind, report) = control(
                &mut connect_authed_client(&rig.connection).await.unwrap(),
                &ClientControlRequest::SupervisorHealthProbe {
                    module_id: module_id.into(),
                },
            )
            .await
            .unwrap();
            if kind == FrameType::Response && report["status"] == "ok" {
                return report;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{module_id} never reported ok: {}", rig.all_logs()))
}

/// A NATS client on a plain socket, so nothing can reconnect it behind the test's back.
struct NatsClient(io::BufReader<std::net::TcpStream>);

impl NatsClient {
    fn connect(port: u16) -> Self {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut client = Self(io::BufReader::new(stream));
        assert!(client.line().starts_with("INFO "));
        client.send("CONNECT {\"verbose\":false,\"pedantic\":false}\r\nSUB upgrade.check 1\r\n");
        client.round_trip("before");
        client
    }

    fn send(&mut self, text: &str) {
        io::Write::write_all(self.0.get_mut(), text.as_bytes()).unwrap();
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        assert_ne!(self.0.read_line(&mut line).unwrap(), 0, "connection closed");
        line.trim_end().to_string()
    }

    /// Publishes to the client's own subscription. Receiving it needs the connection and
    /// the subscription the server has held since `connect`.
    fn round_trip(&mut self, payload: &str) {
        self.send(&format!(
            "PUB upgrade.check {}\r\n{payload}\r\n",
            payload.len()
        ));
        loop {
            let line = self.line();
            if line == "PING" {
                self.send("PONG\r\n");
            } else if line.starts_with("MSG upgrade.check 1 ") {
                assert_eq!(self.line(), payload);
                return;
            } else {
                assert!(line.starts_with("INFO "), "unexpected line: {line}");
            }
        }
    }
}

/// Build the wrapper with `cargo build --locked -p ck-nats-server` and the engine with
/// `bash scripts/go-toolchain.sh bash scripts/build-nats-engine.sh`, then name them in
/// `CK_NATS_WRAPPER_TEST_BIN` and `CK_NATS_ENGINE_BIN`. Run this case with
/// `cargo test --locked -p subc-core --features test-support --test live_upgrade live_upgrade_keeps_the_nats_engines_and_their_connections -- --ignored --exact`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a separately built ck-nats-server and ck-nats-engine; see doc comment"]
async fn live_upgrade_keeps_the_nats_engines_and_their_connections() {
    let binary = |name: &str| {
        cortexkit_test_support::ckdev_binary(
            std::env::var_os(name).unwrap_or_else(|| panic!("build the binary and set {name}")),
        )
    };
    let mut rig = Rig::start_with(UpgradeFixture::NatsWrapper {
        wrapper: binary("CK_NATS_WRAPPER_TEST_BIN"),
        engine: binary("CK_NATS_ENGINE_BIN"),
    })
    .await;
    let mut before = Vec::new();
    for module_id in [NATS_SERVER, NATS_HUB] {
        probe_health(&rig, module_id).await;
        let wrapper = supervised_pid(&rig, module_id).await;
        before.push((module_id, wrapper, engine_of(&rig, wrapper).await));
    }
    // An idle hub's engine runs without opening any port, so only the local server has a
    // client.
    let port = client_port(&rig, NATS_SERVER).await;
    let mut client = NatsClient::connect(port);

    rig.stage().await;
    let result = report(rig.upgrade_when_idle().await, 0);
    assert_eq!(result["outcome"], "upgraded", "{result}");
    assert_eq!(result["carried"], json!([NATS_HUB, NATS_SERVER]));
    assert_eq!(result["restarted"], json!([]));

    let mut engines = Vec::new();
    client.round_trip("after");
    for (module_id, wrapper, engine) in before {
        assert_eq!(supervised_pid(&rig, module_id).await, wrapper);
        assert_eq!(engine_of(&rig, wrapper).await, engine);
        probe_health(&rig, module_id).await;
        engines.push(engine);
    }

    // The new daemon stops the wrappers normally, and no engine is left behind.
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(rig.process.id().unwrap() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(timeout(WAIT, rig.process.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    for engine in engines {
        let pid = rustix::process::Pid::from_raw(engine as i32).unwrap();
        assert!(
            rustix::process::test_kill_process(pid).is_err(),
            "engine {engine} outlived the daemon: {}",
            rig.all_logs()
        );
    }
}

fn host_cold_starts() -> usize {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return 0;
    };
    // Only read the host's daemon log, not any connection or state file. The test
    // uses a separate HOME and all three XDG paths in every spawned command.
    let run = home.join(".local/share/cortexkit/run");
    let segments = fs::read_dir(run.join("logs"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with("subc.") && name.ends_with(".log")).then(|| entry.path())
        });
    segments
        .chain(std::iter::once(run.join("subc.log")))
        .filter_map(|path| fs::File::open(path).ok())
        .map(|file| {
            io::BufReader::new(file)
                .split(b'\n')
                .map_while(Result::ok)
                .filter(|line| {
                    line.windows(b"subc daemon starting".len())
                        .any(|part| part == b"subc daemon starting")
                })
                .count()
        })
        .sum()
}

async fn call(
    consumer: &SubcConsumer,
    payload: &[u8],
) -> Result<Vec<u8>, subc_client_rs::CallError> {
    consumer
        .call(
            RouteTarget::ToolProvider {
                module_id: CARRY.into(),
            },
            BindIdentity::new("upgrade-test", "session"),
            payload.to_vec(),
            CallOptions {
                timeout: WAIT,
                ..Default::default()
            },
        )
        .await
}

async fn control(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    request: &impl serde::Serialize,
) -> io::Result<(FrameType, Value)> {
    control_with_corr(stream, request, 1).await
}

async fn control_with_corr(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    request: &impl serde::Serialize,
    corr: u64,
) -> io::Result<(FrameType, Value)> {
    let frame = subc_daemon::Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        serde_json::to_vec(request)?,
    )
    .unwrap();
    subc_daemon::write_frame(stream, &frame)
        .await
        .map_err(io::Error::other)?;
    let frame = subc_daemon::read_frame(stream)
        .await
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    assert_eq!(frame.header.corr, corr);
    Ok((frame.header.ty, serde_json::from_slice(&frame.body)?))
}

#[tokio::test]
async fn live_upgrade_keeps_loopback_ports_reserved_across_exec() {
    let mut rig = Rig::start_with(UpgradeFixture::ResumeBindGate).await;
    let gate = UnixListener::bind(rig.root.join("bind.sock")).unwrap();
    let old = subc_transport::read_for_client(&rig.connection).unwrap();
    let described = rig.describe().await.unwrap();
    let mut requester = connect_authed_client(&rig.connection).await.unwrap();
    let request = ClientControlRequest::DaemonUpgradeInPlace {
        executable_sha256: described["counters"]["daemon_identity"]["executable_sha256"]
            .as_str()
            .unwrap()
            .to_owned(),
    };
    let (kind, receipt) = timeout(WAIT, control(&mut requester, &request))
        .await
        .unwrap_or_else(|_| panic!("upgrade returned no receipt: {}", rig.logs()))
        .unwrap();
    assert_eq!(kind, FrameType::Response, "{receipt}");
    assert_eq!(receipt["outcome"], "exec_started");
    let (mut resume, _) = timeout(WAIT, gate.accept())
        .await
        .unwrap_or_else(|_| panic!("replacement did not reach its bind gate: {}", rig.logs()))
        .unwrap();
    assert_eq!(timeout(WAIT, resume.read_u8()).await.unwrap().unwrap(), 1);

    // The old image is gone and the replacement has not started serving yet.
    // Try the same bind the replacement would make at this exact point.
    for endpoint in &old.endpoints {
        match tokio::net::TcpListener::bind((endpoint.host.as_str(), endpoint.port)).await {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::AddrInUse),
            Ok(competing) => {
                resume.write_u8(1).await.unwrap();
                let exit = timeout(WAIT, rig.process.wait()).await;
                drop(competing);
                panic!("competing listener took {endpoint:?} during exec; replacement exit: {exit:?}\n{}", rig.logs());
            }
        }
    }
    resume.write_u8(1).await.unwrap();

    let current = timeout(WAIT, async {
        loop {
            if let Ok(info) = subc_transport::read_for_client(&rig.connection) {
                if info.daemon_id != old.daemon_id {
                    break info;
                }
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "replacement did not publish its connection file: {}",
            rig.logs()
        )
    });
    assert_eq!(current.pid, old.pid);
    assert_eq!(current.endpoints, old.endpoints);
    for endpoint in &current.endpoints {
        let mut tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .unwrap();
        subc_transport::authenticate_client(&mut tcp, &current, WAIT)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn live_upgrade_channel_registered_launch_nonce_opens_fresh_consumer_routes() {
    let rig = Rig::start_with(UpgradeFixture::ChannelNonceConsumer).await;
    let pid = rig.registered_pid(NONCE_CONSUMER, None).await;
    let nonce = fs::read_to_string(rig.root.join(format!("{NONCE_CONSUMER}.nonce"))).unwrap();

    // Send the consumer identity directly on a new socket, without using an SDK-minted claim.
    async fn open(rig: &Rig, phase: &str, module: &str, nonce: &str) -> (FrameType, Value) {
        let mut consumer = connect_authed_client(&rig.connection).await.unwrap();
        let request = ClientControlRequest::RouteOpen {
            target: RouteTarget::ToolProvider {
                module_id: NONCE_CONSUMER.into(),
            },
            identity: BindIdentity::new(phase, "live-upgrade"),
            consumer_identity: Some(ConsumerIdentity {
                module_id: module.into(),
                launch_nonce: nonce.into(),
            }),
            consumer_capabilities: None,
            role_versions: None,
            busy_refusals: None,
            admission_facts: None,
            scope: None,
        };
        timeout(WAIT, control(&mut consumer, &request))
            .await
            .unwrap()
            .unwrap()
    }

    let (kind, body) = open(&rig, "before-exec", NONCE_CONSUMER, &nonce).await;
    assert_eq!(kind, FrameType::Response, "before exec: {body}");
    rig.stage().await;
    let result = report(rig.upgrade_when_idle().await, 0);
    assert_eq!(result["carried"], json!([NONCE_CONSUMER]));
    assert_eq!(result["restarted"], json!([]));
    assert_eq!(rig.registered_pid(NONCE_CONSUMER, None).await, pid);

    let (kind, body) = open(&rig, "after-resume", NONCE_CONSUMER, &nonce).await;
    assert_eq!(kind, FrameType::Response, "after resume: {body}");
    let (kind, body) = open(&rig, "wrong-module", "other-stub", &nonce).await;
    assert_eq!(kind, FrameType::Error, "wrong module: {body}");
    assert_eq!(body["code"], "bad_consumer_identity");
    let binds = rig.wait_for_event(NONCE_CONSUMER, "bind", 2).await;
    assert_eq!(binds.len(), 2);
    for (bind, phase) in binds.iter().zip(["before-exec", "after-resume"]) {
        assert_eq!(
            bind["principal"],
            json!({"kind":"reserved","module_id":NONCE_CONSUMER})
        );
        assert_eq!(
            bind["identity"],
            serde_json::to_value(BindIdentity::new(phase, "live-upgrade")).unwrap()
        );
    }
}

#[tokio::test]
async fn live_upgrade_retained_nonce_consumer_opens_routes_as_the_reserved_module() {
    let mut rig = Rig::start_with(UpgradeFixture::NonceConsumer).await;
    let pid = rig.registered_pid(NONCE_CONSUMER, None).await;
    let assert_route = |event: &Value, phase: &str, epoch: u64| {
        assert_eq!(event["phase"], phase);
        assert_eq!(event["epoch"], epoch);
        assert_eq!(event["pid"], pid);
        assert_eq!(event["opened"], true, "{phase} route failed: {event}");
    };
    let before = rig
        .wait_for_event(NONCE_CONSUMER, "retained_route", 1)
        .await;
    assert_route(&before[0], "before-exec", 1);

    rig.stage().await;
    let output = rig.upgrade_when_idle().await;
    let result = report(output, 0);
    assert_eq!(result["carried"], json!([NONCE_CONSUMER]));
    assert_eq!(result["restarted"], json!([]));
    let after = rig
        .wait_for_event(NONCE_CONSUMER, "retained_route", 2)
        .await;
    let binds: Vec<_> = rig
        .events(NONCE_CONSUMER)
        .into_iter()
        .filter(|event| event["event"] == "bind")
        .collect();

    rustix::process::kill_process(
        rustix::process::Pid::from_raw(rig.process.id().unwrap() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(timeout(WAIT, rig.process.wait())
        .await
        .unwrap()
        .unwrap()
        .success());

    assert_route(&after[1], "after-resume", 2);
    assert_eq!(
        binds.len(),
        2,
        "expected a fresh bind on each transport: {binds:?}"
    );
    for (bind, (phase, claim)) in binds
        .iter()
        .zip([("before-exec", "legacy"), ("after-resume", "own")])
    {
        assert_eq!(
            bind["principal"],
            json!({"kind":"reserved","module_id":NONCE_CONSUMER})
        );
        assert_eq!(bind["claim"], claim, "{phase} attestation: {bind}");
        assert_eq!(
            bind["identity"],
            serde_json::to_value(BindIdentity::new(phase, "live-upgrade")).unwrap()
        );
    }
}

/// A module that failed isn't handed over. The new service tries it at once, and
/// an update that worked is a success also if the module fails again. A module
/// that a person stopped stays stopped.
#[tokio::test]
async fn live_upgrade_tries_a_failed_module_again_and_leaves_a_stopped_one_off() {
    async fn row(rig: &Rig, module: &str) -> Value {
        let output = rig.ck().args(["--json", "module", "list"]).output().await;
        report(output.unwrap(), 0)["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["module_id"] == module)
            .unwrap()
            .clone()
    }
    async fn wait_for_state(rig: &Rig, module: &str, state: &str) {
        timeout(WAIT, async {
            while row(rig, module).await["state"] != state {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{module} isn't {state}: {}", rig.logs()));
    }

    let rig = Rig::start_with(UpgradeFixture::FailedModule).await;
    wait_for_state(&rig, FAILED, "failed").await;
    let stop = ["--json", "module", "stop", SWITCHED_OFF];
    report(rig.ck().args(stop).output().await.unwrap(), 0);
    rig.stage().await;
    for repaired in [false, true] {
        if repaired {
            fs::write(rig.root.join("repaired"), "").unwrap();
        }
        let result = report(rig.upgrade_when_idle().await, 0);
        assert_eq!(result["outcome"], "upgraded");
        assert_eq!(result["restarted"], json!([]));
        assert_eq!(result["stopped"], json!([SWITCHED_OFF]));
        let state = if repaired { "running" } else { "failed" };
        wait_for_state(&rig, FAILED, state).await;
        assert_eq!(row(&rig, FAILED).await["enabled"], true);
        assert_eq!(row(&rig, SWITCHED_OFF).await["state"], "disabled");
    }
}

#[tokio::test]
async fn live_upgrade_carries_a_handler_and_restarts_both_kinds_of_module_twice() {
    let host_starts = host_cold_starts();
    let mut rig = Rig::start().await;
    assert_eq!(rig.logs().matches("subc daemon starting").count(), 1);
    assert_eq!(rig.logs().matches("subc daemon resuming").count(), 0);
    let daemon_pid = rig.process.id().unwrap();
    let carried_pid = rig.registered_pid(CARRY, None).await;
    let mut auto_pid = rig.registered_pid(AUTO, None).await;
    assert!(!rig.root.join(format!("{MANUAL}.registered")).exists());
    let started = rig
        .ck()
        .args(["--json", "module", "start", MANUAL])
        .output()
        .await
        .unwrap();
    assert_eq!(report(started, 0)["module_id"], MANUAL);
    let mut manual_pid = rig.registered_pid(MANUAL, None).await;
    rig.wait_for_event(CARRY, "connected", 1).await;

    let gate = UnixListener::bind(rig.run_dir().join("rp.sock")).unwrap();
    let local_gate = UnixListener::bind(
        rig.connection
            .with_file_name("resume-local-listener.test.sock"),
    )
    .unwrap();
    let original_consumer = SubcConsumer::connect(&rig.connection, Default::default())
        .await
        .unwrap();
    let waiting =
        tokio::spawn(async move { call(&original_consumer, b"original-generation payload").await });
    rig.wait_for_event(CARRY, "entered_barrier", 1).await;
    let mut known_tokens = vec![];
    let mut prior_attempt = Value::Null;
    let first_ack = &rig.wait_for_event(CARRY, "hello_ack", 1).await[0];
    known_tokens.push(first_ack["token_sha256"].as_str().unwrap().to_owned());

    // Replace the startup path before asking ck to hash it. On Linux the
    // currently executing inode no longer has that pathname after the rename.
    rig.stage().await;
    for generation in 1..=2 {
        let old = subc_transport::read_for_client(&rig.connection).unwrap();
        let mut old_tcp_client = connect_authed_client(&rig.connection).await.unwrap();
        let upgrading = rig.upgrade();
        let (mut local, _) = timeout(WAIT, local_gate.accept()).await.unwrap().unwrap();
        assert_eq!(local.read_u8().await.unwrap(), 1);
        let endpoint = &old.endpoints[0];
        let mut tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .unwrap();
        let proof =
            subc_transport::authenticate_client(&mut tcp, &old, Duration::from_secs(1)).await;
        // Receiving a new ServerProof proves the TCP accept loop is running,
        // even though local readiness has kept the new keys unpublished.
        assert!(
            matches!(
                proof,
                Err(subc_transport::AuthError::InvalidServerProof
                    | subc_transport::AuthError::DaemonIdMismatch)
            ),
            "TCP handshake while local is paused: {proof:?}"
        );
        assert_eq!(
            rig.logs().matches("resume_accept_ms=").count(),
            generation - 1,
            "the TCP accept loop must not finish the local readiness measurement"
        );
        local.write_u8(1).await.unwrap();
        let (mut held, _) = timeout(WAIT, gate.accept())
            .await
            .unwrap_or_else(|_| panic!("resume did not start: {}", rig.logs()))
            .unwrap();
        assert_eq!(timeout(WAIT, held.read_u8()).await.unwrap().unwrap(), 1);
        let current = subc_transport::read_for_client(&rig.connection).unwrap();
        assert_eq!(current.pid, daemon_pid);
        assert_ne!(current.daemon_id, old.daemon_id);
        assert_eq!(current.endpoints[0].port, old.endpoints[0].port);
        // Drain any close notification and require EOF on the old connection.
        let mut closed_frames = Vec::new();
        timeout(WAIT, old_tcp_client.read_to_end(&mut closed_frames))
            .await
            .unwrap()
            .unwrap();
        assert!(connect_authed_client(&rig.connection).await.is_ok());

        let described = rig.describe().await.unwrap();
        let pending = &described["counters"]["last_upgrade"];
        assert_eq!(pending["outcome"], "pending");
        assert!(pending["modules"]
            .as_array()
            .unwrap()
            .contains(&json!({"id":CARRY,"disposition":"pending"})));
        let busy = timeout(WAIT, rig.upgrade().wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report(busy, 3)["reason"], "upgrade_busy");
        let mut direct = connect_authed_client(&rig.connection).await.unwrap();
        let (kind, refusal) = control(
            &mut direct,
            &ClientControlRequest::DaemonUpgradeInPlace {
                executable_sha256: described["counters"]["daemon_identity"]["executable_sha256"]
                    .as_str()
                    .unwrap()
                    .into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(kind, FrameType::Error);
        assert_eq!(refusal["detail"]["reason"], "upgrade");
        held.write_u8(1).await.unwrap();

        let result = timeout(WAIT, upgrading.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        let result = report(result, 0);
        assert_eq!(result["outcome"], "upgraded");
        assert_eq!(result["daemon_pid"], daemon_pid);
        assert_eq!(result["attempt_id"], pending["attempt_id"]);
        assert_ne!(result["attempt_id"], prior_attempt);
        prior_attempt = result["attempt_id"].clone();
        assert_eq!(result["carried"], json!([CARRY]));
        assert_eq!(result["restarted"], json!([AUTO, MANUAL]));
        assert_eq!(result["stopped"], json!([]));
        assert_eq!(result["blocked"], json!([]));
        assert_eq!(
            result["build"]["core_version"],
            described["counters"]["daemon_identity"]["core_version"]
        );
        assert_eq!(
            result["build"]["build_git_sha"],
            described["counters"]["daemon_identity"]["build_git_sha"]
        );
        auto_pid = rig.registered_pid(AUTO, Some(auto_pid)).await;
        manual_pid = rig.registered_pid(MANUAL, Some(manual_pid)).await;
        assert_eq!(rig.registered_pid(CARRY, None).await, carried_pid);
        let ack = &rig.wait_for_event(CARRY, "hello_ack", generation + 1).await[generation];
        assert_eq!(ack["pid"], carried_pid);
        let hash = ack["token_sha256"].as_str().unwrap();
        assert!(
            !known_tokens.iter().any(|token| token == hash),
            "each image must issue a new token"
        );
        known_tokens.push(hash.to_owned());
        rig.wait_for_event(CARRY, "reconnected", generation).await;

        if generation == 1 {
            // Release the old handler only after a fresh call has proven the
            // replacement session can still authenticate as the same module.
            let counters = rig.describe().await.unwrap()["counters"].clone();
            fs::write(rig.root.join("release-handler"), "release").unwrap();
            rig.wait_for_event(CARRY, "finished_barrier", 1).await;
            let fresh = SubcConsumer::connect(&rig.connection, Default::default())
                .await
                .unwrap();
            assert_eq!(
                call(&fresh, b"replacement-generation payload")
                    .await
                    .unwrap(),
                b"replacement-generation payload"
            );
            let after = &rig.describe().await.unwrap()["counters"];
            assert_eq!(
                after["module_frames_dropped_no_route"], counters["module_frames_dropped_no_route"],
                "an old terminal must not even be received and dropped on the resumed connection"
            );
        }
    }
    assert!(
        timeout(WAIT, waiting).await.unwrap().unwrap().is_err(),
        "the terminal response for the original-generation payload must not be delivered"
    );
    let events = rig.events(CARRY);
    assert!(
        !events
            .iter()
            .any(|event| event["event"] == "connection_end"),
        "retry must never end the module: {events:?}"
    );
    let self_binds: Vec<_> = events
        .iter()
        .filter(|event| event["event"] == "bind" && event["principal"]["kind"] == "reserved")
        .collect();
    assert_eq!(
        self_binds.len(),
        3,
        "one self-identified bind in each session: {events:?}"
    );
    for bind in self_binds {
        assert_eq!(
            bind["principal"],
            json!({"kind":"reserved","module_id":CARRY})
        );
    }
    let logs = rig.logs();
    for (text, count) in [
        ("subc daemon starting", 1),
        ("subc daemon resuming", 2),
        ("upgrade output crosses the exec", 1),
        ("upgrade stderr before exec", 1),
        ("upgrade original-generation handler completed", 1),
    ] {
        assert_eq!(
            logs.matches(text).count(),
            count,
            "unexpected count for {text}: {logs}"
        );
    }
    let expiry: Vec<_> = logs
        .lines()
        .filter(|line| {
            line.contains("drain budget expired before the module exited") && line.contains(AUTO)
        })
        .collect();
    assert_eq!(
        expiry.len(),
        2,
        "the autostarted module must exhaust its stop budget on each attempt: {logs}"
    );
    let accept: Vec<_> = logs
        .lines()
        .filter_map(|line| line.split_once("resume_accept_ms="))
        .map(|(_, metric)| {
            metric
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .collect();
    assert_eq!(
        accept.len(),
        2,
        "missing local listener measurements: {logs}"
    );
    assert!(
        accept.iter().all(|ms| *ms < 5_000),
        "resume listener took {accept:?} ms"
    );

    rustix::process::kill_process(
        rustix::process::Pid::from_raw(daemon_pid as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(timeout(WAIT, rig.process.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert_eq!(
        host_cold_starts(),
        host_starts,
        "the test must not restart the host's live daemon"
    );
}

mod cli {
    use super::*;
    use common::scripted_daemon::{
        ScriptedControlAction, ScriptedControlStep, ScriptedDaemon, ScriptedDescribeDaemon,
    };
    use sha2::{Digest, Sha256};
    use subc_protocol::ErrorBody;

    struct Stub {
        root: ShortRoot,
        identity: Value,
        ask: ClientControlRequest,
    }

    impl Stub {
        fn new() -> Self {
            let root = ShortRoot::create_short_socket_root();
            let candidate = root.join("candidate");
            let fixture = b"bytes ck must hash, not the previous image's digest";
            fs::write(&candidate, fixture).unwrap();
            let checksum = format!("{:x}", Sha256::digest(fixture));
            let identity = json!({
                "pid":std::process::id(), "executable":candidate,
                "executable_sha256":"0".repeat(64), "core_version":"1.0.0", "build_git_sha":null,
            });
            Self {
                root,
                identity,
                ask: ClientControlRequest::DaemonUpgradeInPlace {
                    executable_sha256: checksum,
                },
            }
        }

        fn describe(&self, attempt: Value) -> ScriptedControlStep {
            describe(json!({"daemon_identity":self.identity,"last_upgrade":attempt}))
        }

        async fn output(&self, daemon: &mut ScriptedDaemon, code: i32) -> Value {
            let result = self.output_at(&daemon.connection_file_path, code).await;
            daemon.assert_complete().await;
            result
        }

        async fn output_at(&self, connection: &Path, code: i32) -> Value {
            let ck = common::ckdev_ck();
            let output = timeout(
                WAIT,
                isolated(ck, self.root.path())
                    .arg("--subc")
                    .arg(connection)
                    .args(["daemon", "upgrade", "--in-place", "--json"])
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            report(output, code)
        }
    }

    fn describe(counters: Value) -> ScriptedControlStep {
        response(
            ClientControlRequest::ServerDescribe {},
            describe_body(counters),
        )
    }

    fn describe_body(counters: Value) -> Value {
        json!({
            "op":"server.describe", "protocol_ver":subc_protocol::PROTOCOL_VERSION, "subc_ops":[],
            "capabilities":[], "connected_clients":1, "counters":counters,
        })
    }

    fn response(expected: ClientControlRequest, body: Value) -> ScriptedControlStep {
        ScriptedControlStep {
            expected,
            action: ScriptedControlAction::Reply(Box::new(serde_json::from_value(body).unwrap())),
        }
    }

    #[tokio::test]
    async fn live_upgrade_without_identity_refuses_before_sending_the_op() {
        let stub = Stub::new();
        let daemon = ScriptedDescribeDaemon::start(
            "upgrade-no-identity",
            common::TEST_DAEMON_VER,
            describe_body(json!({})),
        )
        .await;
        let result = stub.output_at(&daemon.connection_file_path, 3).await;
        assert_eq!(result["outcome"], "refused");
        assert_eq!(result["reason"], "daemon_identity_unavailable");
        assert_eq!(result["daemon_pid"], std::process::id());
        assert_eq!(result["build"], Value::Null);
    }

    #[tokio::test]
    async fn live_upgrade_retries_the_initial_identity_lookup_before_sending_the_op() {
        let stub = Stub::new();
        let mut daemon = ScriptedDaemon::start(
            "upgrade-identity-ready-on-retry",
            vec![
                describe(json!({})),
                stub.describe(Value::Null),
                ScriptedControlStep {
                    expected: stub.ask.clone(),
                    action: ScriptedControlAction::Error(ErrorBody::new(
                        "operator_declined",
                        "test operator declined the request",
                    )),
                },
            ],
        )
        .await;
        let result = stub.output(&mut daemon, 3).await;
        assert_eq!(result["outcome"], "refused");
        assert_eq!(result["reason"], "operator_declined");
    }

    #[tokio::test]
    async fn live_upgrade_distinguishes_refusal_from_an_attempt_that_failed() {
        for (code, exit) in [
            ("unknown_control_op", 3),
            ("operator_declined", 3),
            ("upgrade_failed", 4),
        ] {
            let stub = Stub::new();
            let mut error = ErrorBody::new(code, "test daemon refused the request");
            if exit == 4 {
                error = error.with_detail(json!({"stage":"planned_stop","attempt_id":"failed-attempt","restarted":["worker"]}));
            }
            let mut daemon = ScriptedDaemon::start(
                "upgrade-refusal",
                vec![
                    stub.describe(Value::Null),
                    ScriptedControlStep {
                        expected: stub.ask.clone(),
                        action: ScriptedControlAction::Error(error),
                    },
                ],
            )
            .await;
            let result = stub.output(&mut daemon, exit).await;
            if exit == 4 {
                assert_eq!(result["outcome"], "failed");
                assert_eq!(result["reason"], "planned_stop");
                assert_eq!(result["attempt_id"], "failed-attempt");
                assert_eq!(result["restarted"], json!(["worker"]));
            } else {
                assert_eq!(result["outcome"], "refused");
                assert_eq!(result["reason"], code);
                assert!(result.get("attempt_id").is_none());
            }
        }
    }

    #[tokio::test]
    async fn live_upgrade_lost_receipt_ignores_the_prior_and_polls_without_resending() {
        let mut stub = Stub::new();
        // Give the prior attempt a timestamp after the call; only the id can
        // rule it out. A different id alone is also insufficient.
        let attempt = |id, started_at_ms| json!({"attempt_id":id,"started_at_ms":started_at_ms,"outcome":"upgraded","modules":[]});
        let prior = attempt("prior-attempt", u64::MAX);
        let first = vec![
            stub.describe(prior.clone()),
            ScriptedControlStep {
                expected: stub.ask.clone(),
                action: ScriptedControlAction::Close,
            },
        ];
        let invalid_id = vec![stub.describe(prior)];
        let invalid_time = vec![stub.describe(attempt("stale-attempt", 0))];
        let ClientControlRequest::DaemonUpgradeInPlace { executable_sha256 } = &stub.ask else {
            unreachable!()
        };
        stub.identity["executable_sha256"] = executable_sha256.clone().into();
        stub.identity["core_version"] = "2.0.0".into();
        let last = vec![
            stub.describe(attempt("new-attempt", u64::MAX)),
            response(
                ClientControlRequest::SupervisorList {},
                json!({"op":"supervisor.list","generation":1,"modules":[]}),
            ),
        ];
        let mut daemon = ScriptedDaemon::start_sessions(
            "upgrade-no-reply",
            vec![first, invalid_id, invalid_time, last],
        )
        .await;
        let result = stub.output(&mut daemon, 0).await;
        assert_eq!(result["outcome"], "upgraded");
        assert_eq!(result["attempt_id"], "new-attempt");
        assert_eq!(result["build"]["core_version"], "2.0.0");
    }
}
