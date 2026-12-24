//! `daemon.prepare_upgrade` with `release: true` against a real service: what
//! replaces it without a question, and what is refused. Every upgrade here is a
//! real exec, and the release lists are signed with a test key.

use std::{fs, path::Path, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::{current_target, kept};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use subc_client_rs::{CallOptions, SubcConsumer};
use subc_protocol::{BindIdentity, Flags, Frame, FrameType, Priority, RouteTarget};
use subc_transport::{read_frame, write_frame};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

use super::{common, connect_during_upgrade, copy_executable, wait_for_daemon};
use super::{Daemon, UPGRADE_WAIT, WAIT};
use crate::staged_parent::Image;

const CAPABILITY: &str = "release-upgrade/v1";

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[19; 32])
}

/// The key that the test services check release lists with.
pub(super) fn public_key() -> String {
    STANDARD.encode(signing_key().verifying_key().to_bytes())
}

struct Rig {
    daemon: Daemon,
    original: String,
}

impl Rig {
    async fn boot(hook: Option<(&str, &str)>, modules: &[(&str, &str)]) -> Self {
        let daemon = Daemon::boot_fixture_with(
            hook,
            "log",
            "approve",
            modules,
            true,
            true,
            json!({"drain_timeout_ms": 5000}),
        )
        .await;
        let original = Image::at(&daemon.executable).unwrap().digest;
        Self { daemon, original }
    }

    /// Keep a signed list made at `made` with these components.
    fn list(&self, made: u64, components: Value) {
        let index = serde_json::to_vec(&json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": made, "components": components,
        }))
        .unwrap();
        let signature = STANDARD.encode(signing_key().sign(&index).to_bytes());
        let lists = self.daemon.root.join("data/cortexkit/release-index");
        kept::stage_generation(&lists, &index, &signature).unwrap();
    }

    /// Another build of the service: the same program under another digest.
    fn candidate(&self, name: &str) -> String {
        let path = self.daemon.root.join(name);
        // Another process writes it: a program that this one still has open for
        // writing in a parallel test can't be started.
        #[cfg(target_os = "linux")]
        assert!(std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "cat \"$1\" > \"$2\" && printf %s \"$3\" >> \"$2\" && chmod 755 \"$2\"",
                "sh",
            ])
            .arg(common::ckdev_subc_under_test())
            .arg(&path)
            .arg(name)
            .status()
            .unwrap()
            .success());
        #[cfg(target_os = "macos")]
        copy_executable(&common::ckdev_subc_under_test(), &path);
        #[cfg(target_os = "macos")]
        assert!(std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", name])
            .arg(&path)
            .output()
            .unwrap()
            .status
            .success());
        Image::at(&path).unwrap().digest
    }

    /// Put a copy of `name` at the startup path.
    fn place(&self, name: &str) {
        let staged = self.daemon.root.join("being-placed");
        copy_executable(&self.daemon.root.join(name), &staged);
        fs::rename(staged, &self.daemon.executable).unwrap();
    }

    async fn describe(&self) -> Value {
        let (kind, reply) = self
            .daemon
            .call(json!({"op": "server.describe"}))
            .await
            .unwrap();
        assert_eq!(kind, FrameType::Response, "{reply}");
        reply
    }

    fn prompts(&self) -> usize {
        fs::read_to_string(self.daemon.root.join("operator-events"))
            .unwrap_or_default()
            .matches("prompt_shown")
            .count()
    }

    async fn takes_releases(&self) -> bool {
        let described = self.describe().await;
        let capabilities = described["capabilities"].as_array().unwrap();
        capabilities.iter().any(|name| name == CAPABILITY)
    }

    /// Prepare on a fresh connection, which the grant belongs to. A service that
    /// has just started is busy with its modules for a moment.
    async fn prepare(&self, digest: &str, release: bool) -> (Wire, Value) {
        timeout(UPGRADE_WAIT, async {
            loop {
                let mut wire = Wire::connect(&self.daemon.connection).await;
                let mut body = json!({
                    "op": "daemon.prepare_upgrade", "executable_sha256": digest,
                });
                if release {
                    body["release"] = json!(true);
                }
                let (_, reply) = wire.call(1, body).await;
                if reply["code"] != "upgrade_busy" {
                    return (wire, reply);
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("stayed busy: {}", self.daemon.timeout_diagnostics()))
    }

    async fn refused(&self, digest: &str, reason: &str) {
        let (_, reply) = self.prepare(digest, true).await;
        assert_eq!(reply["code"], "upgrade_release_refused", "{reply}");
        assert_eq!(reply["detail"]["reason"], reason, "{reply}");
    }

    async fn admitted(&self, digest: &str, release: bool) -> (Wire, Value) {
        let (wire, reply) = self.prepare(digest, release).await;
        assert_eq!(reply["outcome"], "approved", "{reply}");
        (
            wire,
            json!({
                "op": "daemon.commit_upgrade", "attempt_id": reply["attempt_id"],
                "executable_sha256": digest,
            }),
        )
    }

    /// Prepare, place the file `name` and commit.
    async fn upgrade(&self, name: &str, digest: &str, release: bool) {
        let before = subc_transport::read_for_client(&self.daemon.connection).unwrap();
        let (mut wire, commit) = self.admitted(digest, release).await;
        self.place(name);
        let (kind, receipt) = wire.call(2, commit).await;
        assert_eq!(
            kind,
            FrameType::Response,
            "{receipt}: {}",
            self.daemon.timeout_diagnostics()
        );
        wait_for_daemon(&self.daemon, Some(before.daemon_id)).await;
        timeout(UPGRADE_WAIT, async {
            while self.running().await != digest {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "another program serves: {}",
                self.daemon.timeout_diagnostics()
            )
        });
        assert_eq!(
            self.describe().await["pid"],
            self.daemon.process.id().unwrap()
        );
    }

    async fn running(&self) -> String {
        self.describe().await["counters"]["daemon_identity"]["executable_sha256"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
}

/// A connection that carries both requests of one upgrade.
struct Wire(TcpStream);

impl Wire {
    async fn connect(connection: &Path) -> Self {
        Self(connect_during_upgrade(connection).await.unwrap())
    }

    async fn call(&mut self, corr: u64, body: Value) -> (FrameType, Value) {
        let frame = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        write_frame(&mut self.0, &frame).await.unwrap();
        let reply = timeout(UPGRADE_WAIT, read_frame(&mut self.0))
            .await
            .unwrap()
            .unwrap()
            .expect("the service closed the connection");
        assert_eq!(reply.header.corr, corr);
        (
            reply.header.ty,
            serde_json::from_slice(&reply.body).unwrap(),
        )
    }
}

fn entry(version: &str, lowest: &str, target: &str, program: &str, digest: &str) -> Value {
    json!({
        "release": format!("part-v{version}"), "version": version, "min_version": lowest,
        "assets": {target: {program: {
            "url": "https://example.invalid/program.zip",
            "sha256": "11".repeat(32), "executable_sha256": digest,
        }}},
    })
}

/// The service with this digest, for this computer.
fn service(version: &str, lowest: &str, digest: &str) -> Value {
    json!({"core": entry(version, lowest, current_target().unwrap(), "ck-subc", digest)})
}

/// Going to a release and back is allowed, but every hand-over that nobody was
/// asked about is another chance to swap the file, so it can't go on for ever.
/// The counts pass from one service to the next.
#[tokio::test]
async fn a_release_and_its_undo_need_no_question_until_the_third_in_a_day() {
    let rig = Rig::boot(None, &[("upgrade-child", "carry")]).await;
    let module = rig.daemon.module_pid(None).await;
    let new = rig.candidate("new");
    copy_executable(&rig.daemon.executable, &rig.daemon.root.join("old"));
    // Both are the same build, so the list says which one is newer.
    let older = format!("{:064x}", 7);
    rig.list(1, service("0.0.1", "0.0.1", &older));
    rig.list(2, service("0.0.2", "0.0.1", &rig.original));
    rig.list(3, service("999.0.0", "0.0.1", &new));

    for (name, digest) in [("new", &new), ("old", &rig.original), ("new", &new)] {
        assert!(rig.takes_releases().await);
        if name == "old" {
            // Only the version that ran before this one may come back.
            rig.refused(&older, "not_newer").await;
        }
        rig.upgrade(name, digest, true).await;
    }
    assert!(!rig.takes_releases().await);
    rig.refused(&rig.original, "too_many").await;
    assert_eq!(rig.prompts(), 0, "somebody was asked");

    // The person can still say yes to it, and that resets nothing.
    rig.upgrade("old", &rig.original, false).await;
    assert_eq!(rig.prompts(), 1);
    rig.refused(&new, "too_many").await;
    assert_eq!(rig.daemon.module_pid(None).await, module);
}

#[tokio::test]
async fn what_is_no_newer_release_of_the_service_is_refused_and_the_service_goes_on() {
    let rig = Rig::boot(None, &[]).await;
    let digest = |number: u32| format!("{number:064x}");
    let here = current_target().unwrap();
    let elsewhere = if here == "linux-x64" {
        "darwin-arm64"
    } else {
        "linux-x64"
    };
    rig.refused(&digest(1), "no_current_list").await;
    rig.list(10, service("0.0.1", "0.0.1", &digest(2)));
    rig.list(20, service("998.0.0", "0.0.1", &digest(3)));
    rig.list(
        30,
        json!({"core": entry("999.0.0", "0.0.1", here, "ck-bus", &digest(4))}),
    );
    rig.list(
        40,
        json!({"core": entry("999.0.0", "0.0.1", elsewhere, "ck-subc", &digest(5))}),
    );
    rig.list(50, service("999.0.0", "999.0.0", &digest(6)));
    for (number, reason) in [
        (1, "not_listed"),
        (4, "not_listed"),
        (5, "not_listed"),
        (3, "withdrawn"),
    ] {
        rig.refused(&digest(number), reason).await;
    }
    rig.list(60, service("999.0.0", "0.0.1", &digest(6)));
    rig.refused(&digest(2), "not_newer").await;
    // The service remembers the newest list, also when somebody deletes it.
    let lists = rig.daemon.root.join("data/cortexkit/release-index");
    fs::remove_dir_all(&lists).unwrap();
    rig.list(59, service("999.0.0", "0.0.1", &digest(6)));
    rig.refused(&digest(6), "no_current_list").await;

    let described = rig.describe().await;
    assert_eq!(described["pid"], rig.daemon.process.id().unwrap());
    assert_eq!(rig.running().await, rig.original);
    assert!(described["counters"]["last_upgrade"].is_null());
    assert_eq!(rig.prompts(), 0, "somebody was asked");
}

/// Naming a release and then placing another file starts nothing. The release
/// itself can be committed afterwards, though it already lies at the startup
/// path: that is how a commit that was refused as busy is tried again.
#[tokio::test]
async fn another_file_at_the_startup_path_never_becomes_the_service() {
    let rig = Rig::boot(None, &[]).await;
    let release = rig.candidate("release");
    let other = rig.candidate("other");
    rig.list(1, service("999.0.0", "0.0.1", &release));

    let (mut wire, commit) = rig.admitted(&release, true).await;
    rig.place("other");
    let (kind, reply) = wire.call(2, commit).await;
    assert_eq!(kind, FrameType::Error, "{reply}");
    assert_eq!(reply["code"], "upgrade_executable_mismatch", "{reply}");
    assert_eq!(rig.running().await, rig.original);

    // Neither does the other file count as placed for a prepare.
    let (_, reply) = rig.prepare(&release, true).await;
    assert_eq!(reply["code"], "upgrade_executable_mismatch", "{reply}");
    rig.place("release");
    let (_, reply) = rig.prepare(&other, true).await;
    assert_eq!(reply["code"], "upgrade_executable_mismatch", "{reply}");
    rig.upgrade("release", &release, true).await;
    assert_eq!(rig.prompts(), 0, "somebody was asked");
}

/// Swapping the file between the first and the last check is a try at the race
/// before the exec. The service takes no release without a question after it,
/// also not after an upgrade that the person confirmed.
#[tokio::test]
async fn a_file_swapped_before_the_last_check_ends_unasked_releases() {
    use tokio::{io::AsyncWriteExt as _, net::UnixListener};
    let rig = Rig::boot(Some(("SUBC_TEST_UPGRADE_RECEIPT_GATE", "rg")), &[]).await;
    let gate = UnixListener::bind(rig.daemon.root.join("rg")).unwrap();
    let release = rig.candidate("release");
    let confirmed = rig.candidate("confirmed");
    rig.list(1, service("999.0.0", "0.0.1", &release));

    let (mut wire, commit) = rig.admitted(&release, true).await;
    copy_executable(&rig.daemon.executable, &rig.daemon.root.join("old"));
    rig.place("release");
    let committed = tokio::spawn(async move { wire.call(2, commit).await });
    let mut held = super::receipt_checkpoint(&gate, 1).await;
    rig.place("confirmed");
    held.write_u8(0).await.unwrap();
    super::receipt_checkpoint(&gate, 2)
        .await
        .write_u8(0)
        .await
        .unwrap();
    // The hand-over had begun, so this connection may have ended.
    let _ = committed.await;
    let failed = rig.daemon.last_upgrade().await;
    assert_eq!(failed["stage"], "rehash", "{failed}");
    assert_eq!(rig.running().await, rig.original);
    assert!(!rig.takes_releases().await);
    rig.place("old");
    let before = subc_transport::read_for_client(&rig.daemon.connection).unwrap();
    let (mut wire, commit) = rig.admitted(&confirmed, false).await;
    assert_eq!(rig.prompts(), 1);
    rig.place("confirmed");
    let committed = tokio::spawn(async move { wire.call(2, commit).await });
    for step in [1, 2] {
        super::receipt_checkpoint(&gate, step)
            .await
            .write_u8(0)
            .await
            .unwrap();
    }
    let _ = committed.await;
    wait_for_daemon(&rig.daemon, Some(before.daemon_id)).await;
    timeout(UPGRADE_WAIT, async {
        while rig.running().await != confirmed {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{}", rig.daemon.timeout_diagnostics()));
    assert!(!rig.takes_releases().await);
    rig.refused(&release, "last_check_failed").await;
}

/// This computer confirms every start and stop, so also this one.
#[tokio::test]
async fn a_release_is_asked_about_where_every_restart_is_confirmed() {
    let settings = r#"{"confirm_module_control": true}"#;
    let rig = Rig::boot(Some(("daemon.jsonc", settings)), &[]).await;
    let release = rig.candidate("release");
    rig.list(1, service("999.0.0", "0.0.1", &release));
    rig.refused(&"0".repeat(64), "not_listed").await;
    assert_eq!(rig.prompts(), 0, "a question about something else");
    rig.upgrade("release", &release, true).await;
    assert_eq!(rig.prompts(), 1);
}

/// A request that runs in a carried module goes on through the hand-over and is
/// finished by the same process. A module that can't be carried is told to
/// drain, and starts anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_keeps_running_requests_of_carried_modules_and_drains_the_others() {
    let rig = Rig::boot(
        None,
        &[("carried", "e2e-carry"), ("other", "drain-daemon-shutdown")],
    )
    .await;
    let release = rig.candidate("release");
    rig.list(1, service("999.0.0", "0.0.1", &release));
    let carried = rig.daemon.named_module_pid("carried", None).await;
    let other = rig.daemon.named_module_pid("other", None).await;
    let events = |module: &str| {
        fs::read_to_string(rig.daemon.root.join(format!("{module}.events"))).unwrap_or_default()
    };
    let until = |module: &'static str, event: &'static str| {
        let events = &events;
        let rig = &rig;
        async move {
            timeout(UPGRADE_WAIT, async {
                while !events(module).contains(event) {
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "no {event}: {}\n{}",
                    events(module),
                    rig.daemon.timeout_diagnostics()
                )
            });
        }
    };
    until("carried", "connected").await;
    let consumer = SubcConsumer::connect(&rig.daemon.connection, Default::default())
        .await
        .unwrap();
    let _call = tokio::spawn(async move {
        consumer
            .call(
                RouteTarget::ToolProvider {
                    module_id: "carried".into(),
                },
                BindIdentity::new("long", "release"),
                b"original-generation payload".to_vec(),
                CallOptions {
                    timeout: WAIT * 4,
                    ..Default::default()
                },
            )
            .await
    });
    until("carried", "entered_barrier").await;

    rig.upgrade("release", &release, true).await;
    until("carried", "reconnected").await;
    assert!(!events("carried").contains("finished_barrier"));
    fs::write(rig.daemon.root.join("release-handler"), b"").unwrap();
    until("carried", "finished_barrier").await;
    assert_eq!(rig.daemon.named_module_pid("carried", None).await, carried);
    until("other", "daemon_shutdown").await;
    rig.daemon.named_module_pid("other", Some(other)).await;
    assert_eq!(rig.prompts(), 0, "somebody was asked");
}
