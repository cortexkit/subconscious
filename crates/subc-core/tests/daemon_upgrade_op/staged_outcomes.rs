//! What a parent is told when a staged upgrade meets a real service that is
//! restarted, held up or busy. Every case runs real processes in its own
//! scratch directory, and every upgrade here is a real exec.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{read_frame, write_frame};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    process::Command,
    time::{sleep, timeout},
};

use super::{
    alive, common, copy_executable, kill, receipt_checkpoint,
    staged::{daemon_command, wait_for_prompt},
    Daemon, KillOnDrop, UPGRADE_WAIT, WAIT,
};
use crate::staged_parent::{
    describe, isolated_command, Approval, Ck, Image, Installation, Pinned, Terminal,
};

/// Every prompt of these services is answered once this file exists.
const APPROVE: &str = "approve when {root}/allow";
const RECEIPT_GATE: (&str, &str) = ("SUBC_TEST_UPGRADE_RECEIPT_GATE", "rg");

struct Rig {
    daemon: Daemon,
    install: Installation,
}

impl Rig {
    async fn boot(hook: Option<(&str, &str)>) -> Self {
        Self::boot_with(hook, &[("upgrade-child", "carry")], false, json!({})).await
    }

    async fn boot_with(
        hook: Option<(&str, &str)>,
        modules: &[(&str, &str)],
        with_store: bool,
        module_config: Value,
    ) -> Self {
        let daemon = Daemon::boot_fixture_with(
            hook,
            "log",
            APPROVE,
            modules,
            true,
            with_store,
            module_config,
        )
        .await;
        let described = described(&daemon).await;
        let path = described["counters"]["daemon_identity"]["executable"]
            .as_str()
            .unwrap();
        let install = Installation::lock(path.into()).unwrap();
        Self { daemon, install }
    }

    fn pid(&self) -> u32 {
        self.daemon.process.id().unwrap()
    }

    fn allow(&self) {
        fs::write(self.daemon.root.join("allow"), b"").unwrap();
    }

    fn events(&self, name: &str) -> usize {
        fs::read_to_string(self.daemon.root.join("operator-events"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(name))
            .count()
    }

    /// Another build of the daemon: the same program under another digest.
    fn candidate(&self, name: &str) -> PathBuf {
        let path = self.daemon.root.join(name);
        copy_executable(&common::ckdev_subc_under_test(), &path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        #[cfg(target_os = "linux")]
        std::io::Write::write_all(
            &mut fs::OpenOptions::new().append(true).open(&path).unwrap(),
            name.as_bytes(),
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        assert!(std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", name])
            .arg(&path)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success());
        path
    }

    fn ck(&self) -> Command {
        let home = self.daemon.root.join("ck");
        fs::create_dir_all(&home).unwrap();
        let mut command = isolated_command(
            &cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test")),
            &home,
        );
        // A debug daemon on a busy runner can need longer than the shipped
        // budget to start again and hash itself.
        command.env("CK_FIXTURE_STAGED_SERVING_WAIT_MS", "40000");
        command.stderr(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(home.join("stderr"))
                .unwrap(),
        );
        command
    }

    async fn pin(&self) -> Pinned<'_> {
        self.install
            .pin(&self.daemon.connection, self.pid())
            .await
            .unwrap_or_else(|error| panic!("{error}: {}", self.daemon.timeout_diagnostics()))
    }

    /// Run the protocol up to and including placement.
    async fn placed(
        &self,
        pinned: &Pinned<'_>,
        staged: &Path,
        ck: impl Fn() -> Command,
    ) -> (Ck, Approval) {
        let candidate = Image::at(staged).unwrap();
        let mut ck = self.prompted(pinned, &candidate, ck).await;
        self.allow();
        let approval = timeout(UPGRADE_WAIT, ck.approved(&candidate.digest))
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("{error}: {}", self.daemon.timeout_diagnostics()));
        pinned.place(&mut ck, &approval, staged).await.unwrap();
        (ck, approval)
    }

    async fn prompted(
        &self,
        pinned: &Pinned<'_>,
        candidate: &Image,
        ck: impl Fn() -> Command,
    ) -> Ck {
        wait_for_prompt(
            pinned,
            candidate,
            ck,
            &self.daemon.root.join("operator-events"),
        )
        .await
        .unwrap_or_else(|error| panic!("{error}: {}", self.daemon.timeout_diagnostics()))
    }

    async fn finished(&self, ck: Ck) -> Terminal {
        self.ended(ck, true).await
    }

    async fn ended(&self, ck: Ck, abandon_approval: bool) -> Terminal {
        ck.terminal_within(UPGRADE_WAIT + UPGRADE_WAIT, abandon_approval, |pid, stdout| {
            #[cfg(target_os = "linux")]
            let threads = pid.map_or_else(String::new, |pid| {
                super::daemon_thread_states(pid).replacen("daemon", "ck", 1)
            });
            #[cfg(not(target_os = "linux"))]
            let threads = format!("ck pid: {pid:?}\n");
            let stderr = fs::read_to_string(self.daemon.root.join("ck/stderr")).unwrap_or_default();
            let events = fs::read_to_string(self.daemon.root.join("operator-events")).unwrap_or_default();
            format!("ck hung\n{threads}ck stdout: {:?}\nck stderr:\n{stderr}\noperator events:\n{events}", String::from_utf8_lossy(stdout))
        })
        .await
        .unwrap_or_else(|error| panic!("{error}: {}", self.daemon.timeout_diagnostics()))
    }

    /// Ask for an upgrade that must be refused before anyone is prompted.
    async fn refused(&self, reason: &str) {
        let prompts = self.events("prompt_shown");
        let mut command = self.ck();
        command
            .arg("--subc")
            .arg(&self.daemon.connection)
            .args(["daemon", "upgrade", "--in-place", "--staged-sha256"])
            .arg("d".repeat(64));
        let terminal = self.finished(Ck::start(command).unwrap()).await;
        assert_eq!(
            summary(&terminal),
            ("prepare", "refused", Some("upgrade_busy"), Some("original")),
            "{terminal:?}"
        );
        assert_eq!(terminal.detail.as_deref(), Some(reason));
        assert_eq!(self.events("prompt_shown"), prompts, "somebody was asked");
    }

    /// End the service and start whatever is at its startup path.
    async fn restart_cold(&mut self) {
        self.daemon.process.kill().await.unwrap();
        self.start_cold();
    }

    fn start_cold(&mut self) {
        self.daemon.process = daemon_command(&self.daemon)
            .env("SUBC_PORT", "0")
            .spawn()
            .unwrap();
    }
}

async fn described(daemon: &Daemon) -> Value {
    let record = subc_transport::read_for_client(&daemon.connection).unwrap();
    describe(&record).await.unwrap()
}

fn summary(terminal: &Terminal) -> (&str, &str, Option<&str>, Option<&str>) {
    (
        &terminal.phase,
        &terminal.outcome,
        terminal.reason.as_deref(),
        terminal.serving.as_deref(),
    )
}

fn stop(pid: u32) {
    kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::STOP).unwrap();
}

/// The gate keeps every receipt from being sent, so both upgrades must be
/// recognized from the service alone, the second with the first one's success
/// already on record.
#[tokio::test]
async fn a_lost_receipt_is_judged_by_its_own_attempt_after_an_earlier_success() {
    let rig = Rig::boot(Some(RECEIPT_GATE)).await;
    let gate = UnixListener::bind(rig.daemon.root.join(RECEIPT_GATE.1)).unwrap();
    let pid = rig.pid();
    let mut earlier: Option<String> = None;
    for name in ["candidate-1", "candidate-2"] {
        let record = &described(&rig.daemon).await["counters"]["last_upgrade"];
        match &earlier {
            None => assert!(record.is_null(), "{record}"),
            Some(attempt) => {
                assert_eq!(record["attempt_id"], *attempt);
                assert_eq!(record["outcome"], "upgraded");
            }
        }
        let staged = rig.candidate(name);
        let digest = Image::at(&staged).unwrap().digest;
        let pinned = rig.pin().await;
        let (mut ck, approval) = rig.placed(&pinned, &staged, || rig.ck()).await;
        assert_ne!(earlier.as_deref(), Some(&*approval.attempt_id));
        ck.commit().await.unwrap();
        for step in [1, 2] {
            let mut held = receipt_checkpoint(&gate, step).await;
            held.write_u8(0).await.unwrap();
        }
        let terminal = rig.finished(ck).await;
        assert_eq!(
            summary(&terminal),
            ("health", "upgraded", None, None),
            "{terminal:?}: {}",
            rig.daemon.timeout_diagnostics()
        );
        let now = described(&rig.daemon).await;
        assert_eq!(now["pid"], pid);
        assert_eq!(
            now["counters"]["daemon_identity"]["executable_sha256"],
            digest
        );
        assert_eq!(
            now["counters"]["last_upgrade"]["attempt_id"],
            approval.attempt_id
        );
        earlier = Some(approval.attempt_id);
    }
}

#[tokio::test]
async fn a_restart_between_placement_and_commit_is_never_reported_as_not_sent() {
    for (serving, put_old_file_back) in [("candidate", false), ("other", true)] {
        let mut rig = Rig::boot(None).await;
        let original_pid = rig.pid();
        let old = rig.daemon.root.join("old");
        copy_executable(&rig.install.path, &old);
        let old_digest = Image::at(&old).unwrap().digest;
        let staged = rig.candidate("candidate");
        let new_digest = Image::at(&staged).unwrap().digest;

        let pinned = rig.pin().await;
        let (ck, _) = rig.placed(&pinned, &staged, || rig.ck()).await;
        drop(pinned);
        if put_old_file_back {
            fs::rename(&old, &rig.install.path).unwrap();
        }
        rig.restart_cold().await;
        // The parent hasn't sent its commit and keeps ck's stdin open.
        let terminal = rig.ended(ck, false).await;
        assert_eq!(
            summary(&terminal),
            (
                "placement",
                "unknown",
                Some("staged_connection_lost"),
                Some(serving)
            ),
            "{terminal:?}: {}",
            rig.daemon.timeout_diagnostics()
        );
        assert!(!terminal.allows_undo());
        let now = described(&rig.daemon).await;
        assert_ne!(now["pid"], original_pid);
        assert_eq!(
            now["counters"]["daemon_identity"]["executable_sha256"],
            if put_old_file_back {
                old_digest
            } else {
                new_digest
            }
        );
        assert!(now["counters"]["last_upgrade"].is_null());
    }
}

/// A carried module whose durable identity is unreadable is held: the new
/// program neither adopts it nor signals it.
#[tokio::test]
async fn a_held_module_fails_health_at_the_deadline_while_the_new_program_serves() {
    let rig = Rig::boot(Some(RECEIPT_GATE)).await;
    let gate = UnixListener::bind(rig.daemon.root.join(RECEIPT_GATE.1)).unwrap();
    let module = rig.daemon.module_pid(None).await;
    let _module = KillOnDrop(module);
    let staged = rig.candidate("candidate");
    let digest = Image::at(&staged).unwrap().digest;
    let pinned = rig.pin().await;
    let ck = || {
        let mut ck = rig.ck();
        ck.env("CK_FIXTURE_STAGED_POLL_WAIT_MS", "25000");
        ck
    };
    let (mut ck, approval) = rig.placed(&pinned, &staged, ck).await;
    ck.commit().await.unwrap();
    receipt_checkpoint(&gate, 1)
        .await
        .write_u8(0)
        .await
        .unwrap();
    // The module is already parked. Stopped, it can't settle the hold by
    // exiting when its reconnect is refused.
    let mut held = receipt_checkpoint(&gate, 2).await;
    stop(module);
    fs::write(
        rig.daemon.handover().with_file_name("live-children.json"),
        b"not a record",
    )
    .unwrap();
    held.write_u8(0).await.unwrap();

    let terminal = rig.finished(ck).await;
    assert_eq!(
        summary(&terminal),
        ("health", "failed", Some("blocked"), Some("candidate")),
        "{terminal:?}: {}",
        rig.daemon.timeout_diagnostics()
    );
    assert!(!terminal.allows_undo());
    let now = described(&rig.daemon).await;
    assert_eq!(now["pid"], rig.pid());
    assert_eq!(
        now["counters"]["daemon_identity"]["executable_sha256"],
        digest
    );
    let report = &now["counters"]["last_upgrade"];
    assert_eq!(report["attempt_id"], approval.attempt_id);
    assert_eq!(
        report["modules"],
        json!([{"id": "upgrade-child", "disposition": "blocked"}])
    );
}

/// The startup path must still name the verified file at exec: Linux execs the
/// open file, so only this check notices that the next start would run another.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_old_file_put_back_after_verification_stops_the_exec() {
    let rig = Rig::boot(Some(RECEIPT_GATE)).await;
    let gate = UnixListener::bind(rig.daemon.root.join(RECEIPT_GATE.1)).unwrap();
    let old = rig.daemon.root.join("old");
    copy_executable(&rig.install.path, &old);
    let staged = rig.candidate("candidate");
    let pinned = rig.pin().await;
    let (mut ck, approval) = rig.placed(&pinned, &staged, || rig.ck()).await;
    ck.commit().await.unwrap();
    // Verified and drained, before the final hash takes its first sample: a
    // later swap would also change the candidate's own timestamps.
    let mut held = receipt_checkpoint(&gate, 1).await;
    fs::rename(&old, &rig.install.path).unwrap();
    held.write_u8(0).await.unwrap();
    receipt_checkpoint(&gate, 2)
        .await
        .write_u8(0)
        .await
        .unwrap();

    let terminal = rig.finished(ck).await;
    assert_eq!(
        summary(&terminal),
        ("handover", "failed", Some("rehash"), Some("original")),
        "{terminal:?}: {}",
        rig.daemon.timeout_diagnostics()
    );
    assert!(terminal.allows_undo());
    let now = described(&rig.daemon).await;
    assert_eq!(now["pid"], rig.pid());
    assert_eq!(
        now["counters"]["daemon_identity"]["executable_sha256"],
        pinned.original.digest
    );
    assert_eq!(
        now["counters"]["last_upgrade"]["attempt_id"],
        approval.attempt_id
    );
    let logs = super::daemon_logs(&rig.daemon.root);
    assert!(
        logs.contains("candidate pathname changed before exec"),
        "{logs}"
    );
}

const PARENT_ARGV: &str = "STAGED_TEST_PARENT_ARGV";
const PARENT_PID_FILE: &str = "STAGED_TEST_PARENT_PID_FILE";

/// Not a test of its own: the parent process that the next test kills.
#[test]
fn staged_parent_process() {
    let Ok(argv) = std::env::var(PARENT_ARGV) else {
        return;
    };
    let argv: Vec<String> = serde_json::from_str(&argv).unwrap();
    // The test kills this process while ck still runs, so it never waits for it.
    #[allow(clippy::zombie_processes)]
    let ck = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    fs::write(
        std::env::var_os(PARENT_PID_FILE).unwrap(),
        ck.id().to_string(),
    )
    .unwrap();
    // Hold both pipes until killed.
    loop {
        std::thread::park();
    }
}

#[tokio::test]
async fn a_killed_parent_withdraws_the_prompt_and_a_late_approval_goes_nowhere() {
    let rig = Rig::boot(None).await;
    let module = rig.daemon.module_pid(None).await;
    let staged = rig.candidate("candidate");
    let candidate = Image::at(&staged).unwrap();
    let pinned = rig.pin().await;
    let ck = cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test"));
    let argv = [
        ck.to_str().unwrap(),
        "--subc",
        rig.daemon.connection.to_str().unwrap(),
        "daemon",
        "upgrade",
        "--in-place",
        "--staged-sha256",
        &candidate.digest,
    ];
    let pid_file = rig.daemon.root.join("ck.pid");
    // A service that has just started can refuse until it has delivered its
    // modules' settings, so start again until a prompt opens.
    let (mut parent, ck) = timeout(UPGRADE_WAIT, async {
        loop {
            let _ = fs::remove_file(&pid_file);
            let mut parent = isolated_command(
                &std::env::current_exe().unwrap(),
                &rig.daemon.root.join("parent"),
            )
            .args([
                "--exact",
                "staged_outcomes::staged_parent_process",
                "--nocapture",
            ])
            .env(PARENT_ARGV, json!(argv).to_string())
            .env(PARENT_PID_FILE, &pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
            let ck: u32 = loop {
                if let Some(pid) = fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|pid| pid.parse().ok())
                {
                    break pid;
                }
                sleep(Duration::from_millis(10)).await;
            };
            while alive(ck) {
                if rig.events("prompt_shown") == 1 {
                    return (parent, ck);
                }
                sleep(Duration::from_millis(10)).await;
            }
            parent.kill().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no prompt: {}", rig.daemon.timeout_diagnostics()));
    let _ck = KillOnDrop(ck);
    assert_eq!(rig.events("withdraw"), 0);

    parent.kill().await.unwrap();
    timeout(WAIT, async {
        while rig.events("withdraw") == 0 || alive(ck) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the prompt outlived the parent: ck alive {}", alive(ck)));

    // The person answers a prompt that nobody waits for any more.
    rig.allow();
    timeout(WAIT, async {
        while rig.events("provider_returned") == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    sleep(Duration::from_millis(500)).await;
    let now = described(&rig.daemon).await;
    assert!(now["counters"]["last_upgrade"].is_null());
    assert_eq!(now["counters"]["daemon_identity"]["pid"], rig.pid());
    assert_eq!(Image::at(&rig.install.path).unwrap(), pinned.original);
    assert_eq!(rig.daemon.module_pid(None).await, module);

    // A later parent is asked for its own approval, not handed the late one.
    let mut ck = rig.prompted(&pinned, &candidate, || rig.ck()).await;
    ck.approved(&candidate.digest).await.unwrap();
    assert_eq!(rig.events("prompt_shown"), 2);
    let terminal = rig.finished(ck).await;
    assert_eq!(
        summary(&terminal),
        (
            "placement",
            "not_sent",
            Some("staged_input_eof"),
            Some("original")
        )
    );
}

#[tokio::test]
async fn a_planned_shutdown_refuses_a_prepare_without_a_prompt() {
    let rig = Rig::boot(None).await;
    rig.daemon
        .call(json!({"op": "daemon.shutdown_intent", "intent": "restart"}))
        .await
        .unwrap();
    rig.refused("shutdown").await;
}

struct StopHold(subc_os::Process);

impl Drop for StopHold {
    fn drop(&mut self) {
        // The module's connection-end hook will not finish when the test
        // drops its daemon. Stop the specific child that this test started.
        let _ = self.0.signal(subc_os::Signal::Kill);
    }
}

async fn boot_with_stubborn_module() -> (Rig, StopHold) {
    // This module receives GOODBYE and stays in its connection-end hook. A
    // module stopped by signal in a plain process group only gets the group's
    // short TERM grace, even when configured with a longer drain timeout.
    let rig = Rig::boot_with(
        None,
        &[("stubborn", "slow-stop")],
        false,
        json!({"drain_timeout_ms": 120_000}),
    )
    .await;
    let pid = rig.daemon.named_module_pid("stubborn", None).await;
    (rig, StopHold(subc_os::Process::open(pid).unwrap().unwrap()))
}

async fn wait_for_stubborn_goodbye(rig: &Rig, module: &StopHold) {
    let path = rig.daemon.root.join("stubborn.events");
    // A restart acknowledges admission, not completion. Wait for the original
    // child to report GOODBYE and enter the hook that keeps it from exiting.
    timeout(UPGRADE_WAIT, async {
        loop {
            assert!(
                module.0.observe().is_some(),
                "module exited before reporting GOODBYE: {}",
                rig.daemon.timeout_diagnostics()
            );
            if fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .any(|line| {
                    serde_json::from_str::<Value>(line).is_ok_and(|event| {
                        event["event"] == "connection_end"
                            && event["reason"] == "goodbye"
                            && event["pid"] == module.0.pid()
                    })
                })
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "module did not receive GOODBYE: {}",
            rig.daemon.timeout_diagnostics()
        )
    });
}

#[tokio::test]
async fn another_upgrade_refuses_a_prepare_without_a_prompt() {
    let (rig, module) = boot_with_stubborn_module().await;
    rig.allow();
    let candidate = rig.candidate("candidate");
    let digest = Image::at(&candidate).unwrap().digest;
    fs::rename(candidate, &rig.install.path).unwrap();
    let _other = rig
        .daemon
        .issue(json!({"op": "daemon.upgrade_in_place", "executable_sha256": digest}))
        .await
        .unwrap();
    wait_for_stubborn_goodbye(&rig, &module).await;
    rig.refused("upgrade").await;
}

#[tokio::test]
async fn a_module_that_is_stopping_refuses_a_prepare_without_a_prompt() {
    let (rig, module) = boot_with_stubborn_module().await;
    let _restart = rig
        .daemon
        .issue(json!({"op": "supervisor.restart", "module_id": "stubborn"}))
        .await
        .unwrap();
    wait_for_stubborn_goodbye(&rig, &module).await;
    rig.refused("module_lifecycle").await;
}

#[tokio::test]
async fn an_open_settings_approval_refuses_a_prepare_without_a_prompt() {
    let rig = Rig::boot_with(None, &[], true, json!({})).await;
    // Settings can be changed only over the local socket, where the service
    // sees which user is asking.
    let record = subc_transport::read_for_client(&rig.daemon.connection).unwrap();
    let mut local = UnixStream::connect(rig.daemon.socket()).await.unwrap();
    subc_transport::authenticate_client(&mut local, &record, WAIT)
        .await
        .unwrap();

    async fn call(local: &mut UnixStream, corr: u64, body: Value) -> Value {
        let request = Frame::build(
            FrameType::Request,
            Flags::new(false, Priority::Interactive, false),
            0,
            0,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        write_frame(local, &request).await.unwrap();
        let reply = timeout(WAIT, read_frame(local))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_slice(&reply.body).unwrap()
    }

    // Turn settings protection on first. A standard stamp applies without a
    // question; pre-create `allow` so that a stamp question also answers at once.
    let subc_path = rig.daemon.root.join("config/cortexkit/subc.jsonc");
    fs::write(
        &subc_path,
        serde_json::to_vec(&json!({"version":1,"storage":{"backend":"sqlite"},"modules":{}}))
            .unwrap(),
    )
    .unwrap();
    rig.allow();
    let stamp = call(&mut local, 1, json!({"op": "config.stamp"})).await;
    let stamp_digest = stamp["view"]["digest"].clone();
    assert!(stamp_digest.is_string(), "{stamp}");
    let applied = call(
        &mut local,
        2,
        json!({"op": "config.apply", "digest": stamp_digest}),
    )
    .await;
    assert!(applied["generation"].is_u64(), "{applied}");
    fs::remove_file(rig.daemon.root.join("allow")).unwrap();

    // An unstamp plan on a stamped store asks an interactive question, which
    // ScriptProvider leaves waiting for `allow` to appear.
    let unstamp = call(&mut local, 3, json!({"op": "config.unstamp"})).await;
    let digest = unstamp["view"]["digest"].clone();
    assert!(digest.is_string(), "{unstamp}");
    let shown_before = rig.events("prompt_shown");
    let apply_frame = Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        4,
        serde_json::to_vec(&json!({"op": "config.apply", "digest": digest})).unwrap(),
    )
    .unwrap();
    write_frame(&mut local, &apply_frame).await.unwrap();
    timeout(WAIT, async {
        while rig.events("prompt_shown") <= shown_before {
            if let Ok(reply) = timeout(Duration::from_millis(20), read_frame(&mut local)).await {
                let body = reply.unwrap().unwrap().body;
                panic!("no settings prompt: {}", String::from_utf8_lossy(&body));
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no settings prompt: {}", rig.daemon.timeout_diagnostics()));
    rig.refused("settings").await;
    drop(local);
}

/// A service that started cold after an unfinished hand-over keeps the old
/// module alive until it can be settled. Until then no upgrade can start.
#[tokio::test]
async fn a_retained_module_refuses_a_prepare_after_a_cold_restart_into_the_candidate() {
    let mut rig = Rig::boot(Some(("SUBC_TEST_UPGRADE_CORRUPT_HMAC", "1"))).await;
    let module = rig.daemon.module_pid(None).await;
    let _module = KillOnDrop(module);
    let staged = rig.candidate("candidate");
    let pinned = rig.pin().await;
    let (mut ck, _) = rig.placed(&pinned, &staged, || rig.ck()).await;
    drop(pinned);
    ck.commit().await.unwrap();
    assert!(!timeout(UPGRADE_WAIT, rig.daemon.process.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    stop(module);
    rig.start_cold();
    let terminal = rig.finished(ck).await;
    assert_eq!(
        summary(&terminal),
        (
            "handover",
            "failed",
            Some("daemon_restarted_cold"),
            Some("candidate")
        ),
        "{terminal:?}: {}",
        rig.daemon.timeout_diagnostics()
    );
    assert!(!terminal.allows_undo());
    assert!(alive(module));
    rig.refused("retained_children").await;
    kill(module);
}
