use super::{common, wait_for_daemon, Daemon, ShortRoot, UPGRADE_WAIT, WAIT};
use crate::staged_parent::{describe, isolated_command, Ck, Image, Installation, Pinned, Terminal};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Stdio, time::Duration};
use subc_transport::read_for_client;
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

/// Start `ck` and wait until the service asks for approval. A service that has
/// just started refuses for a moment while it delivers its modules' settings.
/// That refusal changes nothing, so it is safe to start again.
pub(super) async fn wait_for_prompt(
    pinned: &Pinned<'_>,
    candidate: &Image,
    command: impl Fn() -> Command,
    events: &Path,
) -> std::io::Result<Ck> {
    let shown = || {
        fs::read_to_string(events)
            .unwrap_or_default()
            .matches("prompt_shown")
            .count()
    };
    let before = shown();
    timeout(UPGRADE_WAIT, async {
        loop {
            let mut ck = pinned.start(command(), candidate).await?;
            while ck.waiting().await.is_ok() {
                if shown() > before {
                    return Ok(ck);
                }
                sleep(Duration::from_millis(10)).await;
            }
            let terminal = ck.terminal().await?;
            if terminal.detail.as_deref() != Some("settings") {
                return Err(std::io::Error::other(format!("no prompt: {terminal:?}")));
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await?
}

pub(super) fn daemon_command(daemon: &Daemon) -> Command {
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(daemon.root.join("daemon.log"))
        .unwrap();
    let mut command = isolated_command(&daemon.executable, daemon.root.path());
    command
        .env("SUBC_CONNECTION_FILE", &daemon.connection)
        .env("XDG_RUNTIME_DIR", daemon.connection.parent().unwrap())
        .env("SUBC_CGROUP_PLACEMENT", "disabled")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    command
}

#[tokio::test]
async fn staged_native_exec_retains_the_daemon_and_healthy_module() {
    exercise(Case::Exec).await;
}

#[tokio::test]
async fn staged_native_failed_resume_is_attributed_to_the_private_cold_start() {
    exercise(Case::Cold).await;
}

#[tokio::test]
async fn staged_native_decline_and_preapproval_timeout_leave_both_processes_and_files_untouched() {
    exercise(Case::Decline).await;
    exercise(Case::Timeout).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Exec,
    Cold,
    Decline,
    Timeout,
}

async fn exercise(case: Case) {
    // The test provider blocks at a file barrier, not a desktop prompt. In the
    // cold case the existing daemon hook corrupts the handover after admission.
    let root = ShortRoot::create_short_socket_root();
    let executable = root.join("ckdev-staged-daemon");
    common::copy_executable(&common::ckdev_subc_under_test(), &executable);
    let executable = fs::canonicalize(executable).unwrap();
    let staged = root.join("candidate");
    common::copy_executable(&common::ckdev_subc(), &staged);
    let candidate = Image::at(&staged).unwrap();
    let install = Installation::lock(executable.clone()).unwrap();
    let config = root.join("config/cortexkit");
    let connection = root.join("run/subc-connection.json");
    fs::create_dir_all(config.clone()).unwrap();
    let module = root.join("channel-module");
    common::copy_executable(Path::new(env!("CARGO_BIN_EXE_channel-module-rs")), &module);
    fs::write(config.join("subc.jsonc"), json!({
        "version": 1, "privileged_operator_prompt": "log", "modules": {
            "upgrade-child": {
                "program": module, "protocol": "subc", "enabled": true, "reserved": true,
                "registration_channel": true, "restart": {"max_restarts": 0},
                "env": {"CHANNEL_MODULE_ROOT": root.path(), "CHANNEL_MODULE_UPGRADE_FIXTURE": "carry"}
            }
        }
    }).to_string()).unwrap();
    let gate = root.join("allow-review");
    let script = root.join("operator-decisions");
    let events = root.join("operator-events");
    let decision = match case {
        Case::Decline => format!("decline when {}\n", gate.display()),
        Case::Timeout => "hang\n".to_owned(),
        Case::Exec | Case::Cold => format!("approve when {}\n", gate.display()),
    };
    fs::write(&script, decision).unwrap();
    // Reserve a nonzero loopback port for the daemon's inherited TCP listener.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let initial_log = fs::File::create(root.join("daemon.log")).unwrap();
    let mut command = isolated_command(&executable, root.path());
    command
        .env("SUBC_CONNECTION_FILE", &connection)
        .env("SUBC_PORT", port.to_string())
        .env("SUBC_CGROUP_PLACEMENT", "disabled")
        .env("SUBC_TEST_OPERATOR_SCRIPT", script)
        .env("SUBC_TEST_OPERATOR_EVENTS", &events)
        .stdin(Stdio::null())
        .stdout(initial_log.try_clone().unwrap())
        .stderr(initial_log);
    if case == Case::Cold {
        command.env("SUBC_TEST_UPGRADE_CORRUPT_HMAC", "1");
    }
    let mut daemon = Daemon {
        process: command.spawn().unwrap(),
        root,
        executable,
        connection,
    };
    let pid = daemon.process.id().unwrap();
    let (record, _) = wait_for_daemon(&daemon, None).await;
    let module_pid = daemon.module_pid(None).await;
    let module_start = subc_os::process_start_time_ms(module_pid).unwrap();
    let pinned = timeout(WAIT, async {
        loop {
            if let Ok(pinned) = install.pin(&daemon.connection, pid).await {
                break pinned;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("could not bind daemon: {}", daemon.timeout_diagnostics()));
    assert_ne!(pinned.original.digest, candidate.digest);
    let root = tempfile::tempdir_in(daemon.root.path()).unwrap();
    let command = || {
        if case == Case::Timeout {
            let mut command = isolated_command(
                &cortexkit_test_support::ckdev_binary(env!("CARGO_BIN_EXE_ck-under-test")),
                root.path(),
            );
            command.env("CK_FIXTURE_STAGED_PREPARE_WAIT_MS", "6000");
            command
        } else {
            isolated_command(&common::ckdev_ck(), root.path())
        }
    };
    let mut ck = wait_for_prompt(&pinned, &candidate, command, &events)
        .await
        .unwrap_or_else(|error| panic!("{error}: {}", daemon.timeout_diagnostics()));
    ck.waiting().await.unwrap();
    assert_eq!(Image::at(&install.path).unwrap(), pinned.original);
    assert_eq!(
        subc_os::process_start_time_ms(module_pid),
        Some(module_start)
    );
    fs::write(gate, b"").unwrap();
    if matches!(case, Case::Decline | Case::Timeout) {
        let terminal = timeout(WAIT, ck.terminal()).await.unwrap().unwrap();
        assert_eq!(terminal.phase, "prepare");
        assert!(
            terminal.attempt_id.is_none(),
            "no approval may precede this result"
        );
        let (outcome, reason) = if case == Case::Decline {
            ("refused", "operator_declined")
        } else {
            ("unknown", "control_request_timed_out")
        };
        assert_eq!(terminal.outcome, outcome);
        assert_eq!(terminal.reason.as_deref(), Some(reason));
        assert!(terminal.allows_undo(), "{terminal:?}");
        assert_eq!(Image::at(&install.path).unwrap(), pinned.original);
        assert_eq!(Image::at(&staged).unwrap(), candidate);
        assert_eq!(daemon.process.id(), Some(pid));
        assert_eq!(
            subc_os::process_start_time_ms(module_pid),
            Some(module_start)
        );
        assert_eq!(daemon.module_pid(None).await, module_pid);
        assert!(describe(&record).await.unwrap()["counters"]["last_upgrade"].is_null());
        assert!(!daemon.handover().exists());
        return;
    }
    let approval = timeout(UPGRADE_WAIT, ck.approved(&candidate.digest))
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("approval: {error}: {}", daemon.timeout_diagnostics()));
    pinned.place(&mut ck, &approval, &staged).await.unwrap();
    ck.commit().await.unwrap();

    if case == Case::Cold {
        assert!(!timeout(UPGRADE_WAIT, daemon.process.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        let resume = daemon
            .handover()
            .with_file_name("daemon-upgrade.resume-attempt");
        let fresh: Value = serde_json::from_slice(&fs::read(resume).unwrap()).unwrap();
        assert_eq!(fresh["attempt_id"], approval.attempt_id);
        assert_eq!(fresh["children"][0]["pid"], module_pid);
        assert_eq!(
            subc_os::process_start_time_ms(module_pid),
            Some(module_start)
        );
        // Model a separate, explicit restart decision in the disposable run
        // directory. The staged parent never launches a recovery daemon.
        daemon.process = daemon_command(&daemon)
            .env("SUBC_PORT", "0")
            .spawn()
            .unwrap();
    }
    let result: Terminal = timeout(UPGRADE_WAIT + WAIT, ck.terminal())
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("terminal: {error}: {}", daemon.timeout_diagnostics()));
    assert_eq!(
        result.attempt_id.as_deref(),
        Some(approval.attempt_id.as_str())
    );
    let current = read_for_client(&daemon.connection).unwrap();
    assert_ne!(current.daemon_id, record.daemon_id);
    let described = describe(&current).await.unwrap();
    let identity = &described["counters"]["daemon_identity"];
    let report = &described["counters"]["last_upgrade"];
    assert_eq!(report["attempt_id"], approval.attempt_id);
    if case == Case::Cold {
        assert_ne!(current.pid, pid);
        assert_eq!((&*result.phase, &*result.outcome), ("handover", "failed"));
        assert_eq!(result.reason.as_deref(), Some("daemon_restarted_cold"));
        // The service manager started the file that was placed.
        assert_eq!(result.serving.as_deref(), Some("candidate"));
        assert!(!result.allows_undo());
        assert_eq!(report["outcome"], "failed");
        // The cold daemon kept the original process running rather than terminating it.
        // After its resume is refused the module can exit on its own.
        assert_eq!(report["held"], json!(["upgrade-child"]));
    } else {
        assert_eq!(current.pid, pid);
        assert_eq!(identity["executable"], json!(install.path));
        assert_eq!(identity["executable_sha256"], candidate.digest);
        assert_eq!((&*result.phase, &*result.outcome), ("health", "upgraded"));
        assert_eq!(
            report["modules"],
            json!([{"id":"upgrade-child", "disposition":"resumed"}])
        );
        assert_eq!(daemon.module_pid(None).await, module_pid);
        assert_eq!(
            subc_os::process_start_time_ms(module_pid),
            Some(module_start)
        );
    }
    let events = fs::read_to_string(events).unwrap();
    assert_eq!(
        events
            .lines()
            .filter(|line| line.contains("prompt_shown"))
            .count(),
        1
    );
    assert_eq!(
        events
            .lines()
            .filter(|line| line.contains("provider_returned"))
            .count(),
        1
    );
}
