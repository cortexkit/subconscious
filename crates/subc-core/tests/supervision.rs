#![forbid(unsafe_code)]

use std::{ops::Deref, path::PathBuf, sync::Arc, time::Duration};

use cortexkit_test_support::ScratchDir;
use subc_control::{
    ChildMemoryKind, ChildResourceUnavailableReason, ChildResourceUsage, ClientControlRequest,
    ClientControlResponse, ModuleProtocol, SpawnCursor, SpawnEvent, SpawnEventKind, SpawnSnapshot,
    SupervisorEntry, TerminalDisposition,
};
use subc_daemon::{
    stderr_tail::{split_capture_stamp, CaptureState, StderrTailSnapshot, TailEntry},
    ModuleSpec, ModuleState, ModuleStatus, Registry, RestartPolicy, SuperviseError,
    SupervisedModule, Supervisor, SupervisorHandle, SupervisorProcessLiveness,
};
use subc_protocol::{ErrorBody, Flags, FrameType, Priority};
use subc_transport::{read_frame, write_frame};
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    time::{sleep, timeout, Instant},
};

mod common;
use common::{
    connect_authed_client, start_test_daemon_with_process_liveness_and_supervisor, TestDaemon,
};

struct TestServer {
    daemon: TestDaemon,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_call_receipt_precedes_crash_and_client_survives_respawn() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 3, Duration::from_millis(100))
        .with_forwarding(Arc::clone(&server.forwarding));
    let module_id = "delayed-crash-receipt";
    let events = server.temp_dir.join("delayed-crash-events.jsonl");
    let events_path = events.to_string_lossy();
    // Only the first process crashes; the replacement must stay up for the
    // second call, however long a slow runner takes to start it.
    let crash_once = server.temp_dir.join("delayed-crash-once");
    let crash_once_path = crash_once.to_string_lossy();
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        module_id,
        [
            ("FAKE_AFT_CRASH_AFTER_MS", "2500"),
            ("FAKE_AFT_CRASH_ONCE_PATH", crash_once_path.as_ref()),
            ("FAKE_AFT_EVENTS_PATH", events_path.as_ref()),
        ],
    )
    .await;
    let client = Arc::new(
        subc_client_rs::SubcConsumer::connect(&server.connection_file_path, Default::default())
            .await
            .unwrap(),
    );
    let call_client = Arc::clone(&client);
    let identity = subc_protocol::BindIdentity::new("kill-regression", "receipt");
    let call_identity = identity.clone();
    let target = subc_protocol::RouteTarget::ToolProvider {
        module_id: module_id.to_owned(),
    };
    let call_target = target.clone();
    let call = tokio::spawn(async move {
        call_client
            .call(
                call_target,
                call_identity,
                serde_json::to_vec(&serde_json::json!({
                    "name": "fake_read", "arguments": { "delay_ms": 30_000 }
                }))
                .unwrap(),
                subc_client_rs::CallOptions {
                    timeout: Duration::from_secs(10),
                    ..Default::default()
                },
            )
            .await
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let received = std::fs::read_to_string(&events)
            .unwrap_or_default()
            .lines()
            .any(|line| {
                serde_json::from_str::<serde_json::Value>(line).is_ok_and(|event| {
                    event["kind"] == "request_received"
                        && event["body_json"]["name"] == "fake_read"
                        && event["body_json"]["arguments"]["delay_ms"] == 30_000
                })
            });
        if received {
            break;
        }
        assert!(
            !call.is_finished() && Instant::now() < deadline,
            "the delayed request must be received before the initial crash"
        );
        sleep(Duration::from_millis(10)).await;
    }
    assert!(!call.is_finished(), "receipt precedes response completion");
    assert!(timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    wait_for_status(&module, Duration::from_secs(5), |status| {
        status.spawn_generation == 2 && status.live
    })
    .await;
    // The retained consumer can send to the replacement after its first call
    // fails; observing receipt never requires waiting for a delayed response.
    client
        .call(
            target,
            identity,
            serde_json::to_vec(&serde_json::json!({"name": "fake_read", "arguments": {}})).unwrap(),
            subc_client_rs::CallOptions {
                timeout: Duration::from_secs(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    module.stop().await.unwrap();
}

impl TestServer {
    async fn start() -> Self {
        Self {
            daemon: TestDaemon::start("supervision-server").await,
        }
    }
}

impl Deref for TestServer {
    type Target = TestDaemon;

    fn deref(&self) -> &Self::Target {
        &self.daemon
    }
}

fn assert_current_process_facts_cleared(status: &ModuleStatus) {
    assert_eq!(status.pid, None);
    assert_eq!(status.spawned_at_ms, None);
    assert_eq!(status.spawned_from, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_registers_stub_and_reports_running() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-spawn";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    let registration = server
        .registry
        .get_module(module_id)
        .unwrap()
        .expect("spawn_stub waits for registration");
    assert_eq!(registration.manifest.module_id, module_id);

    let status = wait_for_status(&module, Duration::from_secs(1), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;
    assert!(status.process_alive);
    assert!(status.registration_active);
    assert_eq!(status.restart_count, 0);
    assert_eq!(status.spawn_generation, 1);

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_during_operator_restart_backoff_cancels_respawn() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 3, Duration::from_secs(2))
        .with_forwarding(Arc::clone(&server.forwarding));
    let module = spawn_stub(&server, &supervisor, "fake-aft-cancel-operator-backoff").await;
    let generation = module.status().unwrap().spawn_generation;
    module.restart(None).await.unwrap();
    wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Restarting && !status.process_alive
    })
    .await;
    timeout(Duration::from_millis(500), module.set_enabled(false))
        .await
        .expect("disable must be served during the backoff, not after respawn")
        .unwrap();
    sleep(Duration::from_millis(2200)).await;
    let stopped = module.status().unwrap();
    assert_eq!(stopped.state, ModuleState::Disabled);
    assert_eq!(stopped.spawn_generation, generation);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_during_health_restart_backoff_cancels_respawn() {
    assert_disable_cancels_backoff("health").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_during_reload_backoff_cancels_respawn() {
    assert_disable_cancels_backoff("reload").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_during_reload_registration_retry_backoff_cancels_respawn() {
    assert_disable_cancels_backoff("registration-retry").await;
}

// Unix permits unlinking an executing fixture; Windows holds the executable open.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disable_during_reload_spawn_retry_backoff_cancels_respawn() {
    assert_disable_cancels_backoff("spawn-retry").await;
}

async fn assert_disable_cancels_backoff(kind: &str) {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 3, Duration::from_secs(2))
        .with_forwarding(Arc::clone(&server.forwarding))
        .with_health_config(subc_daemon::HealthConfig {
            cadence: Duration::from_millis(50),
            deadline: Duration::from_millis(50),
            failure_threshold: 1,
            ..Default::default()
        });
    let marker = server.temp_dir.join("first-process");
    let mut spec = stub_spec(&server, &format!("fake-aft-cancel-{kind}"), []);
    if kind == "health" {
        spec.env.extend([
            ("FAKE_AFT_ADVERTISE_HEALTH".into(), "1".into()),
            (
                "FAKE_AFT_HEALTH_NEVER_REPLY_FIRST_PATH".into(),
                marker.display().to_string(),
            ),
        ]);
    } else if kind == "registration-retry" {
        spec.env.push((
            "FAKE_AFT_FAIL_REGISTRATION_AFTER_FIRST_PATH".into(),
            marker.display().to_string(),
        ));
    } else if kind == "spawn-retry" {
        let copy = server.temp_dir.join("copied-stub");
        copy_executable(&spec.program, &copy);
        spec.program = copy;
    }
    let module = Arc::new(supervisor.spawn(spec.clone()).unwrap());
    wait_for_registration(&server.registry, &spec.module_id, Duration::from_secs(10)).await;
    let original = module.status().unwrap();
    let reload = if kind != "health" {
        if kind == "spawn-retry" {
            std::fs::remove_file(&spec.program).unwrap();
        }
        let module = Arc::clone(&module);
        Some(tokio::spawn(async move { module.reload().await }))
    } else {
        None
    };
    // A failed spawn admits no replacement. Wait for reload's error to prove
    // that this is the retry backoff, not the initial reload backoff.
    if kind == "spawn-retry" {
        wait_for_status(&module, Duration::from_secs(5), |_| {
            reload.as_ref().is_some_and(|reload| reload.is_finished())
        })
        .await;
    }
    // The reload's own backoff of two seconds and a second start of the stub come first, which
    // takes a busy Windows runner longer than five seconds.
    let pending = wait_for_status(&module, Duration::from_secs(20), |status| {
        status.state == ModuleState::Restarting
            && !status.process_alive
            && (kind != "registration-retry" || status.restart_count > 0)
    })
    .await;
    if kind == "spawn-retry" {
        assert_eq!(pending.spawn_generation, original.spawn_generation);
    }
    timeout(Duration::from_millis(500), module.set_enabled(false))
        .await
        .unwrap_or_else(|_| panic!("disable blocked by {kind} backoff"))
        .unwrap();
    if let Some(reload) = reload {
        assert!(
            timeout(Duration::from_secs(1), reload)
                .await
                .unwrap()
                .unwrap()
                .is_err(),
            "cancelled or failed reload must not acknowledge success"
        );
    }
    sleep(Duration::from_millis(2200)).await;
    let stopped = module.status().unwrap();
    assert_eq!(stopped.state, ModuleState::Disabled);
    assert_eq!(stopped.lifetime_restarts, pending.lifetime_restarts);
    assert_eq!(
        stopped.spawn_generation, pending.spawn_generation,
        "{kind} respawned despite disable"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_budget_exhaustion_is_failed_with_budget_detail_and_start_revives() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 0, Duration::from_millis(10))
        .with_forwarding(Arc::clone(&server.forwarding))
        .with_health_config(subc_daemon::HealthConfig {
            cadence: Duration::from_millis(50),
            deadline: Duration::from_millis(50),
            failure_threshold: 1,
            ..Default::default()
        });
    let health_path = server.temp_dir.join("health-first");
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "fake-aft-health-budget",
        [
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            (
                "FAKE_AFT_HEALTH_NEVER_REPLY_FIRST_PATH",
                health_path.to_str().unwrap(),
            ),
        ],
    )
    .await;
    let failed = wait_for_status(&module, Duration::from_secs(3), |status| {
        matches!(status.state, ModuleState::Failed | ModuleState::Disabled) && !status.process_alive
    })
    .await;
    assert_eq!(failed.state, ModuleState::Failed);
    assert!(failed.enabled);
    let history = module.terminal_history();
    assert_eq!(
        history.entries.len(),
        1,
        "Failed status must publish its terminal record before becoming visible"
    );
    assert_eq!(history.entries[0].disposition, TerminalDisposition::Failed);
    assert_eq!(
        history.entries[0].disposition_detail.as_deref(),
        Some("crash budget exhausted: max_restarts=0 within window_secs=600")
    );
    assert!(module.set_enabled(true).await.unwrap());
    wait_for_status(&module, Duration::from_secs(3), |status| status.live).await;
    module.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_restart_evicts_registration_held_by_inherited_socket() {
    struct HolderGuard(u32);
    impl Drop for HolderGuard {
        fn drop(&mut self) {
            if let Some(pid) = i32::try_from(self.0)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 3, Duration::from_millis(10))
        .with_forwarding(Arc::clone(&server.forwarding))
        .with_health_config(subc_daemon::HealthConfig {
            cadence: Duration::from_millis(50),
            deadline: Duration::from_millis(50),
            failure_threshold: 1,
            ..Default::default()
        });
    let holder_path = server.temp_dir.join("socket-holder-pid");
    let health_path = server.temp_dir.join("unanswered-health-first");
    let module_id = "fake-aft-inherited-socket";
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        module_id,
        [
            (
                "FAKE_AFT_SOCKET_HOLDER_FIRST_PATH",
                holder_path.to_str().unwrap(),
            ),
            ("FAKE_AFT_DESCENDANT_OWN_GROUP", "1"),
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
            (
                "FAKE_AFT_HEALTH_NEVER_REPLY_FIRST_PATH",
                health_path.to_str().unwrap(),
            ),
        ],
    )
    .await;
    let holder = HolderGuard(
        std::fs::read_to_string(&holder_path)
            .unwrap()
            .parse()
            .unwrap(),
    );
    let first = module.status().unwrap();
    let old_connection = server
        .registry
        .get_module(module_id)
        .unwrap()
        .unwrap()
        .connection_id;
    // Verify the failure scenario rather than merely a slow restart:
    // the direct child is reaped while its inherited socket is still registered.
    wait_for_status(&module, Duration::from_secs(3), |status| {
        !status.process_alive
            && status.state == ModuleState::Restarting
            && status.registration_active
    })
    .await;
    let holder_pid = rustix::process::Pid::from_raw(i32::try_from(holder.0).unwrap()).unwrap();
    rustix::process::test_kill_process(holder_pid).unwrap();
    let recovered = wait_for_status(&module, Duration::from_secs(6), |status| {
        status.state == ModuleState::Running
            && status.live
            && status.spawn_generation > first.spawn_generation
    })
    .await;
    assert_ne!(recovered.pid, first.pid);
    assert_ne!(
        server
            .registry
            .get_module(module_id)
            .unwrap()
            .unwrap()
            .connection_id,
        old_connection
    );
    module.stop().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reserved_child_registers_from_pipe_without_environment_nonce() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-nonce-pipe-only";
    let mut spec = stub_spec(&server, module_id, std::iter::empty::<(&str, &str)>());
    spec.reserved = true;
    for name in ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"] {
        spec.env.push((
            name.to_string(),
            server.temp_dir.join(name).display().to_string(),
        ));
    }
    let module = supervisor.spawn(spec).unwrap();
    wait_for_registration(&server.registry, module_id, Duration::from_secs(10)).await;
    assert!(module.status().unwrap().registration_active);
    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_records_exact_process_facts() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-spawn-facts";
    let spec = stub_spec(&server, module_id, std::iter::empty::<(&str, &str)>());
    let expected_program = spec.program.clone();
    #[cfg(windows)]
    let expected_program = std::fs::canonicalize(expected_program).unwrap();
    let before_spawn_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let module = supervisor.spawn(spec).unwrap();
    let after_spawn_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    wait_for_registration(&server.registry, module_id, Duration::from_secs(10)).await;

    let first = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;
    assert!(first.pid.is_some(), "running child PID must be retained");
    assert_ne!(first.spawned_at_ms, Some(0));
    assert!(
        first.spawned_at_ms.unwrap() >= before_spawn_ms
            && first.spawned_at_ms.unwrap() <= after_spawn_ms,
        "spawn time must be captured around Supervisor::spawn: {first:?}"
    );
    assert_eq!(first.spawned_from, Some(expected_program.clone()));

    let before_restart_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    module.restart(None).await.unwrap();
    let restarted = wait_for_status(&module, Duration::from_secs(5), |status| {
        status.state == ModuleState::Running && status.live && status.pid != first.pid
    })
    .await;
    let after_restart_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert_ne!(restarted.pid, first.pid);
    assert!(
        restarted.spawned_at_ms.unwrap() >= before_restart_ms
            && restarted.spawned_at_ms.unwrap() <= after_restart_ms,
        "restart must replace the spawn timestamp: {restarted:?}"
    );
    assert!(restarted.spawned_at_ms.unwrap() > first.spawned_at_ms.unwrap());
    assert_eq!(restarted.spawned_from, Some(expected_program));

    module.stop().await.unwrap();
    let stopped = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Stopped && !status.process_alive
    })
    .await;
    assert_eq!(stopped.pid, None);
    assert_eq!(stopped.spawned_at_ms, None);
    assert_eq!(stopped.spawned_from, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_restarts_and_reregisters_stub() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 5, Duration::from_millis(20));
    let module_id = "fake-aft-restart";
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        module_id,
        [("FAKE_AFT_CRASH_AFTER_MS", "250")],
    )
    .await;

    let status = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.restart_count >= 1 && status.state == ModuleState::Running && status.live
    })
    .await;
    assert!(status.process_alive);
    assert!(status.registration_active);
    assert!(status.restart_count >= 1);

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_clears_current_process_facts_before_replacement() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(250));
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        "fake-aft-crash-clears-process-facts",
        [("FAKE_AFT_CRASH_AFTER_MS", "100")],
    )
    .await;

    let restarting = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Restarting && !status.process_alive
    })
    .await;
    assert_current_process_facts_cleared(&restarting);

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_enabled_current_value_returns_false_without_state_mutation() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-enabled-idempotent";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    let before = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;
    let applied = module.set_enabled(true).await.unwrap();
    assert!(
        !applied,
        "setting enabled=true on an enabled module is a no-op"
    );

    let after = module.status().unwrap();
    assert_eq!(after.state, ModuleState::Running);
    assert!(after.enabled);
    assert!(after.live);
    assert_eq!(after.pid, before.pid);
    assert_eq!(after.restart_count, before.restart_count);

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_spawn_during_enable_allows_a_later_retry() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    // A path that must NOT exist: the spawn is made to fail for real. The guard
    // owns the parent dir; the program path itself is a never-created child.
    let _dir = ScratchDir::new("missing-enable-program");
    let missing_program = _dir.path().join("missing-program");
    assert!(!missing_program.exists());
    let module = supervisor
        .supervise_configured(
            ModuleSpec {
                script: None,
                carry_containment: false,
                module_id: "missing-enable-program".to_string(),
                program: missing_program,
                args: Vec::new(),
                env: Vec::new(),
                reserved: false,
                reserved_prefixes: Vec::new(),
                protocol: ModuleProtocol::Subc,
                overlap: Default::default(),
            },
            false,
        )
        .unwrap();

    let first = module.set_enabled(true).await;
    let failed = module.status().unwrap();
    let second = module.set_enabled(true).await;

    assert!(matches!(first, Err(SuperviseError::Spawn { .. })));
    assert_eq!(
        failed.state,
        ModuleState::Failed,
        "failed enable must leave a retryable state; second enable returned {second:?}"
    );
    assert!(failed.enabled);
    assert!(!failed.process_alive);
    assert_current_process_facts_cleared(&failed);
    assert!(
        matches!(second, Err(SuperviseError::Spawn { .. })),
        "second enable must retry spawning instead of returning {second:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_without_forwarding_table_returns_reload_unavailable_without_state_mutation() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-reload-unavailable";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    let before = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;
    let err = module
        .reload()
        .await
        .expect_err("reload without a forwarding table must be typed");
    assert!(
        matches!(err, SuperviseError::ReloadUnavailable { ref module_id, ref reason }
            if module_id == "fake-aft-reload-unavailable"
                && reason.contains("forwarding table")),
        "expected ReloadUnavailable, got {err:?}"
    );

    let after = module.status().unwrap();
    assert_eq!(after.state, ModuleState::Running);
    assert!(after.enabled);
    assert!(after.live);
    assert_eq!(after.pid, before.pid);
    assert_eq!(after.restart_count, before.restart_count);

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_and_reload_are_rejected_for_a_disabled_module() {
    // restart/reload cycle a RUNNING module. A disabled module is intentionally
    // off, so these must be rejected (with a typed Disabled error) rather than
    // silently re-enabling and spawning it — that requires explicit set_enabled.
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 5, Duration::from_millis(20));
    let module_id = "fake-aft-disabled-guard";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;

    // Disable it, then confirm restart and reload both refuse.
    let changed = module.set_enabled(false).await.unwrap();
    assert!(changed, "module should transition from enabled to disabled");
    let disabled = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Disabled && !status.process_alive
    })
    .await;
    assert_current_process_facts_cleared(&disabled);

    let restart_err = module
        .restart(None)
        .await
        .expect_err("restart on a disabled module must be rejected");
    assert!(
        matches!(restart_err, SuperviseError::Disabled { .. }),
        "expected Disabled, got {restart_err:?}"
    );
    let reload_err = module
        .reload()
        .await
        .expect_err("reload on a disabled module must be rejected");
    assert!(
        matches!(reload_err, SuperviseError::Disabled { .. }),
        "expected Disabled, got {reload_err:?}"
    );

    // It must still be disabled (the rejected commands did not start it).
    let status = module.status().unwrap();
    assert_eq!(status.state, ModuleState::Disabled);
    assert!(!status.process_alive);

    // Explicit enable still works and brings it back.
    let reenabled = module.set_enabled(true).await.unwrap();
    assert!(reenabled);
    wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_restart_resets_restart_count() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 5, Duration::from_millis(20));
    let module_id = "fake-aft-operator-reset";
    let module = spawn_stub_with_env(
        &server,
        &supervisor,
        module_id,
        [("FAKE_AFT_CRASH_AFTER_MS", "750")],
    )
    .await;

    let crashed = wait_for_status(&module, Duration::from_secs(5), |status| {
        status.restart_count == 2
            && status.lifetime_restarts == 2
            && status.state == ModuleState::Running
            && status.live
    })
    .await;
    assert_eq!(crashed.restart_count, 2);
    assert_eq!(crashed.lifetime_restarts, 2);
    assert_eq!(crashed.spawn_generation, 3);

    module.restart(None).await.unwrap();

    let restarted = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.restart_count == 0
            && status.lifetime_restarts == 2
            && status.state == ModuleState::Running
            && status.live
    })
    .await;
    assert_eq!(restarted.restart_count, 0);
    assert_eq!(restarted.lifetime_restarts, 2);
    assert_eq!(restarted.spawn_generation, 4);
    assert!(restarted.process_alive);
    assert!(restarted.registration_active);

    module.stop().await.unwrap();
}

/// Issue #34, arm 2: a spawn failure on OPERATOR restart must land the module
/// in `Failed` -- the observable, revivable terminal -- not strand it in
/// `Restarting` with no child. The spawn is made to fail for real (the program
/// is a per-test copy of the stub, deleted before the restart), not by mocking:
/// the discriminator is the STATE the failure leaves behind, and before the fix
/// this test reads `Restarting` forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_restart_spawn_failure_lands_failed_not_restarting() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 3, Duration::from_millis(10));
    let module_id = "fake-aft-restart-spawn-fail";

    // Per-test copy of the stub so deleting it cannot affect parallel tests.
    // The guard owns the parent dir; the stub copy is a file inside it.
    let _dir = ScratchDir::new("fake-aft-stub-copy");
    let stub_copy = _dir.path().join("fake-aft-stub");
    common::copy_executable(
        std::path::Path::new(env!("CARGO_BIN_EXE_fake-aft-stub")),
        &stub_copy,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub_copy, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut spec = stub_spec(&server, module_id, []);
    spec.program = stub_copy.clone();
    let module = supervisor.spawn(spec).unwrap();
    // 30s: the per-test copy is a FRESH INODE, so its first exec pays the macOS
    // assessment toll (0.5-22s observed); the usual 5s bound flakes here.
    wait_for_status(&module, Duration::from_secs(30), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;

    // The respawn half of the restart must fail: the program is gone. RENAME
    // rather than delete -- the old child is still executing from this path,
    // and Windows refuses to delete a running executable (the lock is on the
    // object, so renaming the name away is permitted on every platform).
    let stub_moved = stub_copy.with_extension("moved");
    std::fs::rename(&stub_copy, &stub_moved).unwrap();
    // The restart command acks at initiation; the failure lands in state.
    module.restart(None).await.unwrap();

    let failed = wait_for_status(&module, Duration::from_secs(5), |status| {
        status.state != ModuleState::Restarting && !status.process_alive
    })
    .await;
    assert_eq!(
        failed.state,
        ModuleState::Failed,
        "spawn failure on operator restart must be visible as Failed, not stranded in a transient state"
    );
    assert_eq!(
        failed.spawn_generation, 1,
        "a failed spawn must not consume a successful-spawn generation"
    );

    // And Failed is the revivable state: restoring the program and re-enabling
    // heals it, which is the property Restarting-stranding denied the operator.
    common::copy_executable(
        std::path::Path::new(env!("CARGO_BIN_EXE_fake-aft-stub")),
        &stub_copy,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub_copy, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let applied = module.set_enabled(true).await.unwrap();
    assert!(applied);
    // Fresh inode again after the re-copy: same assessment-toll bound.
    let revived = wait_for_status(&module, Duration::from_secs(30), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;
    assert!(revived.process_alive);
    assert_eq!(revived.spawn_generation, 2);

    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_cap_marks_module_failed_without_infinite_loop() {
    let server = TestServer::start().await;
    let max_restarts = 2;
    let supervisor = supervisor(&server, max_restarts, Duration::from_millis(10));
    let module_id = "fake-aft-cap";
    let module = supervisor
        .spawn(stub_spec(
            &server,
            module_id,
            [("FAKE_AFT_CRASH_AFTER_MS", "0")],
        ))
        .unwrap();

    let status = wait_for_status(&module, Duration::from_secs(2), |status| {
        status.state == ModuleState::Failed
    })
    .await;

    assert_eq!(status.restart_count, max_restarts);
    assert!(!status.process_alive);
    assert!(!status.live);
}

/// The window must survive the real supervise loop, not only the exit handler
/// the unit tests drive: an operator reading a stopped module gets the spent
/// budget, the cap, AND the span they are counted over from the same status and
/// terminal history a running daemon serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_module_stopped_by_its_budget_reports_the_window_it_was_counted_over() {
    let server = TestServer::start().await;
    let max_restarts = 2;
    let supervisor = supervisor(&server, max_restarts, Duration::from_millis(10));
    let module = supervisor
        .spawn(stub_spec(
            &server,
            "fake-aft-window",
            [("FAKE_AFT_CRASH_AFTER_MS", "0")],
        ))
        .unwrap();

    let status = wait_for_status(&module, Duration::from_secs(2), |status| {
        status.state == ModuleState::Failed
    })
    .await;

    assert_eq!(status.restart_count, max_restarts);
    assert_eq!(status.max_restarts, max_restarts);
    assert_eq!(
        status.restart_window,
        Duration::from_secs(600),
        "the count is only readable against the span it was counted over"
    );

    let history = module.terminal_history();
    let last = history
        .entries
        .last()
        .expect("the refused crash is retained in the terminal ring");
    assert_eq!(last.disposition, TerminalDisposition::Failed);
    assert_eq!(
        last.disposition_detail.as_deref(),
        Some("crash budget exhausted: max_restarts=2 within window_secs=600"),
        "the terminal record must say which limit stopped the module"
    );
}

/// The budget a module is spent against must travel with the count that spends
/// it, on the same status a reader gets.
///
/// Without the pair, an operator reading `restart_count` cannot tell a module
/// one crash from being disabled apart from one with headroom, and the
/// neighbouring health counter cannot supply it because that one returns to zero
/// on any successful probe. The configured value is asserted rather than the
/// default, so a `status()` hard-coding `DEFAULT_MAX_RESTARTS` would fail here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reports_the_restart_budget_alongside_the_count() {
    let server = TestServer::start().await;
    let max_restarts = 2;
    let supervisor = supervisor(&server, max_restarts, Duration::from_millis(10));
    let module = supervisor
        .spawn(stub_spec(
            &server,
            "fake-aft-budget",
            [("FAKE_AFT_CRASH_AFTER_MS", "0")],
        ))
        .unwrap();

    let fresh = module.status().unwrap();
    assert_eq!(
        fresh.max_restarts, max_restarts,
        "the configured budget must be reported, not the default"
    );

    let exhausted = wait_for_status(&module, Duration::from_secs(2), |status| {
        status.state == ModuleState::Failed
    })
    .await;

    // The count moved and the budget did not: a reader can see the module is out
    // of headroom, which a bare count of 2 cannot express.
    assert_eq!(exhausted.restart_count, max_restarts);
    assert_eq!(exhausted.max_restarts, max_restarts);
}

/// `start` (enable on an already-enabled module) must heal a Failed module: the
/// budget is exhausted, no in-band retry remains, and the operator's start IS the
/// recovery act. Regression for the 2026-07-14 aft outage, where set_enabled(true)
/// returned applied=false on the failed module and the only revival was
/// subc-probe --supervisor-restart from a human terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_enabled_true_revives_a_failed_module_and_resets_budget() {
    let server = TestServer::start().await;
    let max_restarts = 2;
    let supervisor = supervisor(&server, max_restarts, Duration::from_millis(10));
    let module_id = "fake-aft-failed-revive";
    let module = supervisor
        .spawn(stub_spec(
            &server,
            module_id,
            [("FAKE_AFT_CRASH_AFTER_MS", "0")],
        ))
        .unwrap();

    let failed = wait_for_status(&module, Duration::from_secs(2), |status| {
        status.state == ModuleState::Failed
    })
    .await;
    assert_eq!(failed.restart_count, max_restarts);

    // The instant-crash env is still in the spec, so the revived child will crash
    // again — but the revival itself must be applied (not the old no-op) and must
    // have reset the budget, observable as the state leaving Failed and the
    // restart counter dropping below the exhausted value.
    let applied = module
        .set_enabled(true)
        .await
        .expect("set_enabled must reach the supervision task");
    assert!(
        applied,
        "start on a failed module must apply the revival, not no-op"
    );
    let revived = wait_for_status(&module, Duration::from_secs(3), |status| {
        status.state != ModuleState::Failed || status.restart_count < max_restarts
    })
    .await;
    assert!(
        revived.state != ModuleState::Failed || revived.restart_count < max_restarts,
        "revival must reset the exhausted budget"
    );
}

/// A clean child exit of an ENABLED module must not kill the supervision task:
/// the command channel has to stay open so a later operator restart can revive
/// the module. Regression for a production wedge where a module that exited 0
/// became permanently unrestartable ("supervisor command channel is closed")
/// and only a full daemon restart recovered it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_exit_keeps_supervision_task_alive_for_operator_restart() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 2, Duration::from_millis(10));
    let module_id = "fake-aft-clean-exit";
    let module = supervisor
        .spawn(stub_spec(
            &server,
            module_id,
            [("FAKE_AFT_CLEAN_EXIT_AFTER_MS", "100")],
        ))
        .unwrap();

    let stopped = wait_for_status(&module, Duration::from_secs(2), |status| {
        status.state == ModuleState::Stopped && !status.process_alive
    })
    .await;
    assert!(!stopped.live);
    assert_current_process_facts_cleared(&stopped);

    // The load-bearing assertion: the supervision task must still answer
    // commands after the clean exit, and restart must fully revive the module.
    module
        .restart(None)
        .await
        .expect("restart after clean exit must reach a live supervision task");

    let running = wait_for_status(&module, Duration::from_secs(5), |status| {
        status.state == ModuleState::Running && status.live
    })
    .await;
    assert!(running.process_alive);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_stops_child_and_releases_registration() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-drain";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    module.drain().await.unwrap();

    let status = wait_for_status(&module, Duration::from_secs(1), |status| {
        status.state == ModuleState::Stopped && !status.registration_active
    })
    .await;
    assert!(!status.process_alive);
    assert!(!status.live);
    assert!(server.registry.get_module(module_id).unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn liveness_requires_process_alive_and_active_registration() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module_id = "fake-aft-live";
    let module = spawn_stub(&server, &supervisor, module_id).await;

    let registration = server
        .registry
        .get_module(module_id)
        .unwrap()
        .expect("spawn_stub waits for registration");
    let live = module.status().unwrap();
    assert_eq!(live.state, ModuleState::Running);
    assert!(live.process_alive);
    assert!(live.registration_active);
    assert!(live.live);

    server
        .registry
        .deregister_connection(registration.connection_id)
        .unwrap();

    let not_live = module.status().unwrap();
    assert_eq!(not_live.state, ModuleState::Running);
    assert!(not_live.process_alive);
    assert!(!not_live.registration_active);
    assert!(!not_live.live);

    module.stop().await.unwrap();
}

fn supervisor(server: &TestServer, max_restarts: u32, backoff: Duration) -> Supervisor {
    Supervisor::new(
        Arc::clone(&server.registry),
        RestartPolicy::new(max_restarts, backoff),
    )
    .with_privacy_trampoline(common::ckdev_subc())
    .with_drain_timeout(Duration::from_millis(25))
    .with_connection_file_path(server.connection_file_path.clone())
}

async fn spawn_stub(
    server: &TestServer,
    supervisor: &Supervisor,
    module_id: &str,
) -> SupervisedModule {
    spawn_stub_with_env(
        server,
        supervisor,
        module_id,
        std::iter::empty::<(&str, &str)>(),
    )
    .await
}

async fn spawn_stub_with_env<'a>(
    server: &TestServer,
    supervisor: &Supervisor,
    module_id: &str,
    extra_env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> SupervisedModule {
    let module = supervisor
        .spawn(stub_spec(server, module_id, extra_env))
        .unwrap();
    // Generous setup hang-guard (deadlock detector, not a latency bound): a
    // spawn/connect/auth/register constellation under heavy parallel CI load
    // must not trip it. See forwarding.rs SETUP_TIMEOUT.
    wait_for_registration(&server.registry, module_id, Duration::from_secs(10)).await;
    module
}

fn stub_spec<'a>(
    server: &TestServer,
    module_id: &str,
    extra_env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> ModuleSpec {
    // ASSERT THE SILENT PRECONDITION EVERY CATALOG-REGISTRATION TEST RESTS ON.
    //
    // A test that asserts "the module registered as `module_id`" is vacuous if
    // `module_id` equals the stub's compiled fallback: a stub that never
    // received its env would register under exactly the string being asserted,
    // so pass and fail become the same observation. Every id in the suite
    // differs from the fallback today, which is why those assertions are real --
    // but that held only because of how they happen to be NAMED, and nothing
    // stated it. The day someone picks the fallback string, the tests keep
    // passing and stop proving anything.
    //
    // Asserted rather than commented for the reason CKE2E gave when they hit the
    // live form of this: a property the suite DEPENDS ON but does not state is a
    // silent precondition, and the day it stops holding is exactly the day
    // nothing complains.
    assert_ne!(
        module_id, "fake-aft",
        "test module id equals the stub's compiled fallback, so a catalog \
         assertion on it cannot distinguish a delivered id from an undelivered \
         one; pick a different id"
    );
    let mut env = vec![("FAKE_AFT_MODULE_ID".to_string(), module_id.to_string())];
    for name in ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"] {
        env.push((
            name.to_string(),
            server.temp_dir.join(name).display().to_string(),
        ));
    }
    env.extend(
        extra_env
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );

    ModuleSpec {
        script: None,
        carry_containment: false,
        module_id: module_id.to_string(),
        program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
        args: Vec::new(),
        env,
        reserved: false,
        reserved_prefixes: Vec::new(),
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
    }
}

async fn wait_for_registration(
    registry: &Registry,
    module_id: &str,
    wait: Duration,
) -> subc_daemon::ModuleRegistration {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(registration) = registry.get_module(module_id).unwrap() {
            return registration;
        }
        if Instant::now() >= deadline {
            panic!("module {module_id} did not register within {wait:?}");
        }
        sleep(Duration::from_millis(10)).await;
    }
}

/// The case #7 was filed about: a module that dies with its cause on stderr.
///
/// The claustrum incident had `exit_code: 1` and the reason -- a missing config
/// section -- only in the text, which was gone from the journal by the time
/// anyone looked. This asserts the text is recoverable from the supervisor after
/// the process is dead, with no log file in the path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_module_leaves_its_stderr_readable_from_the_supervisor() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 0, Duration::from_millis(10));
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "stderr-tail-crasher".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
            args: Vec::new(),
            env: vec![
                (
                    "FAKE_AFT_STDERR_LINE".to_string(),
                    "config error: missing top-level `storage`".to_string(),
                ),
                ("FAKE_AFT_EXIT_CODE".to_string(), "1".to_string()),
            ],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();

    let status = wait_for_status(&module, Duration::from_secs(5), |status| {
        status.state == ModuleState::Failed
    })
    .await;
    assert_eq!(
        status.last_exit.as_ref().and_then(|exit| exit.code),
        Some(1),
        "precondition: the module should have exited non-zero"
    );

    let tail = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        matches!(tail.capture, CaptureState::Captured)
            && tail.entries.iter().any(
                |entry| matches!(entry, TailEntry::Line { text, .. } if text.contains("missing top-level `storage`")),
            )
    })
    .await;
    assert!(
        matches!(tail.capture, CaptureState::Captured),
        "a spawned module must report captured, not an empty tail that reads as silence"
    );

    let lines: Vec<&str> = tail
        .entries
        .iter()
        .filter_map(|entry| match entry {
            TailEntry::Line { text, .. } => Some(text.as_str()),
            TailEntry::ProcessStart => None,
        })
        .collect();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("missing top-level `storage`")),
        "the cause of the exit was not recoverable from the tail; got {lines:?}"
    );
}

/// A module that exits cleanly having printed nothing must not look like one
/// nobody was listening to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_module_reports_captured_and_empty_rather_than_uncaptured() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 0, Duration::from_millis(10));
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "stderr-tail-silent".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
            args: Vec::new(),
            env: vec![("FAKE_AFT_EXIT_CODE".to_string(), "3".to_string())],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();

    wait_for_status(&module, Duration::from_secs(5), |status| {
        status.state == ModuleState::Failed
    })
    .await;

    let tail = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        matches!(tail.capture, CaptureState::Captured) && tail.entries.is_empty()
    })
    .await;
    assert!(
        matches!(tail.capture, CaptureState::Captured),
        "silence and absence must be distinguishable; got {:?}",
        tail.capture
    );
    assert!(
        tail.entries.is_empty(),
        "expected no lines from a module that printed nothing; got {:?}",
        tail.entries
    );
}

/// The tail has to outlive the process whose death it explains.
///
/// A ring recreated per spawn would be empty exactly when asked, and the restart
/// A supervised module INHERITS the daemon's environment.
///
/// The parent's own HOME is the fixture, so this needs no environment mutation:
/// whatever this process has, the child must have. With HOME and XDG_DATA_HOME
/// both unset, `default_data_home()` returns the RELATIVE `.local/share` and
/// every module derives a store path against its own CWD; `ck` also loses the
/// daemon, because connection-file discovery reads HOME and XDG_RUNTIME_DIR.
/// That was live from 0.17.41 to 0.18.3 via `env_clear()`, reported as #104.
///
/// The witness is the child reporting the variable directly (FAKE_AFT_ECHO_ENV)
/// rather than the child's downstream behaviour: a module that silently degrades
/// without HOME looks exactly like one that was configured.
///
/// The companion arm -- that ambient CK_LOG does NOT reach the child -- is a unit
/// test on the command plan (`supervise::tests`), because asserting it here would
/// require mutating this process's environment, which `forbid(unsafe_code)`
/// rightly refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervised_module_inherits_the_parent_environment() {
    // Check the platform's account home variable. The Windows data-home
    // resolver can use USERPROFILE when LOCALAPPDATA is unset, and Windows
    // doesn't normally set HOME.
    #[cfg(windows)]
    let home_var = "USERPROFILE";
    #[cfg(not(windows))]
    let home_var = "HOME";

    let parent_home =
        std::env::var(home_var).unwrap_or_else(|_| panic!("this test needs {home_var} to inherit"));

    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "env-inherit-probe".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
            args: Vec::new(),
            env: vec![
                ("FAKE_AFT_ECHO_ENV".to_string(), home_var.to_string()),
                ("FAKE_AFT_EXIT_CODE".to_string(), "0".to_string()),
            ],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();

    let prefix = format!("echo-env {home_var}=");
    let tail = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        tail.entries
            .iter()
            .any(|entry| matches!(entry, TailEntry::Line { text, .. } if text.starts_with(&prefix)))
    })
    .await;

    let observed = tail
        .entries
        .iter()
        .find_map(|entry| match entry {
            TailEntry::Line { text, .. } if text.starts_with(&prefix) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no {prefix} line"));

    assert_eq!(
        observed,
        format!("{prefix}{parent_home}"),
        "a supervised module must inherit the user's home variable; without it \
         default_data_home() is relative and every module derives its store \
         against its own CWD (#104)"
    );
}

/// boundary has to be visible in-band -- which side of a restart a line falls on
/// is unanswerable from a count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stderr_from_before_a_restart_survives_with_a_marked_boundary() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 3, Duration::from_millis(10));
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "stderr-tail-looper".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
            args: Vec::new(),
            env: vec![
                ("FAKE_AFT_STDERR_LINE".to_string(), "boot {pid}".to_string()),
                ("FAKE_AFT_EXIT_CODE".to_string(), "1".to_string()),
            ],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();

    let tail = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        let boots = tail
            .entries
            .iter()
            .filter(
                |entry| matches!(entry, TailEntry::Line { text, .. } if text.starts_with("boot ")),
            )
            .count();
        let process_starts = tail
            .entries
            .iter()
            .filter(|entry| matches!(entry, TailEntry::ProcessStart))
            .count()
            >= 2;
        boots >= 2 && process_starts
    })
    .await;

    let boots = tail
        .entries
        .iter()
        .filter(|entry| matches!(entry, TailEntry::Line { text, .. } if text.starts_with("boot ")))
        .count();
    assert!(
        boots >= 2,
        "output from before the restart was lost; got {:?}",
        tail.entries
    );
    assert!(
        tail.entries
            .iter()
            .filter(|entry| matches!(entry, TailEntry::ProcessStart))
            .count()
            >= 2,
        "restart boundaries were lost; got {:?}",
        tail.entries
    );
}

/// Escape the group so that the inherited pipe actually outlives group teardown.
#[cfg(unix)]
fn spawn_escaped_stderr_writer(supervisor: &Supervisor, delay_ms: &str) -> SupervisedModule {
    supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "stderr-tail-wedged-pump".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_fake-aft-stub")),
            args: Vec::new(),
            env: vec![
                ("FAKE_AFT_STDERR_LINE".to_string(), "old-start".to_string()),
                ("FAKE_AFT_EXIT_CODE".to_string(), "1".to_string()),
                (
                    "FAKE_AFT_ORPHAN_WRITER_DELAY_MS".to_string(),
                    delay_ms.to_string(),
                ),
                (
                    "FAKE_AFT_ORPHAN_WRITER_LINE".to_string(),
                    "old-trailing".to_string(),
                ),
                ("FAKE_AFT_DESCENDANT_OWN_GROUP".into(), "1".into()),
            ],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_stderr_pipe_marks_the_tail_incomplete_and_its_late_output_stays_with_its_process() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 1, Duration::from_millis(10));
    let module = spawn_escaped_stderr_writer(&supervisor, "1000");
    let pending = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        matches!(&tail.capture, CaptureState::Incomplete { reason } if reason.contains("had not reached EOF"))
    })
    .await;
    assert!(
        !pending
            .entries
            .iter()
            .any(|entry| matches!(entry, TailEntry::Line { text, .. } if text == "old-trailing")),
        "the capture should report the open pipe before its late output: {:?}",
        pending.entries
    );

    // Both processes spawn an orphan, so each section ends with its own
    // orphan's line once both pipes close.
    let settled = wait_for_tail(&module, Duration::from_secs(15), |tail| {
        matches!(tail.capture, CaptureState::Captured)
            && tail
                .entries
                .iter()
                .filter(
                    |entry| matches!(entry, TailEntry::Line { text, .. } if text == "old-trailing"),
                )
                .count()
                == 2
    })
    .await;
    let sections: Vec<Vec<&str>> = settled
        .entries
        .split(|entry| matches!(entry, TailEntry::ProcessStart))
        .map(|section| {
            section
                .iter()
                .filter_map(|entry| match entry {
                    TailEntry::Line { text, .. } => Some(text.as_str()),
                    TailEntry::ProcessStart => None,
                })
                .collect()
        })
        .collect();
    assert_eq!(
        sections,
        vec![
            vec!["old-start", "old-trailing"],
            vec!["old-start", "old-trailing"]
        ],
        "a descendant's late output crossed into its successor's section"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_escaped_stderr_writer_past_the_drain_bound_is_recorded_as_lost() {
    let server = TestServer::start().await;
    let supervisor = supervisor(&server, 0, Duration::ZERO);
    let module = spawn_escaped_stderr_writer(&supervisor, "3500");
    wait_for_status(&module, Duration::from_secs(5), |status| {
        status.state == ModuleState::Failed
    })
    .await;
    assert!(module.terminal_history().entries.iter().any(|entry| entry
        .disposition_detail
        .as_deref()
        .is_some_and(|detail| detail.contains("late child output lost"))));
    let tail = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        matches!(&tail.capture, CaptureState::Incomplete { reason } if reason.contains("late child output lost"))
    }).await;
    assert!(tail
        .entries
        .iter()
        .any(|entry| matches!(entry, TailEntry::Line { text, .. } if text == "old-start")));
    assert!(!tail
        .entries
        .iter()
        .any(|entry| matches!(entry, TailEntry::Line { text, .. } if text == "old-trailing")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_stdout_and_stderr_reach_the_capture_file_while_only_stderr_reaches_the_ring() {
    let server = TestServer::start().await;
    let capture = ScratchDir::new("child-output-capture");
    let logs_dir = capture.join("logs");
    let supervisor =
        supervisor(&server, 0, Duration::from_millis(10)).with_capture_logs_dir(&logs_dir);
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "two-pipe-capture".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_log-child-fixture")),
            args: Vec::new(),
            env: vec![
                (
                    "LOG_CHILD_STDOUT".to_string(),
                    "stdout-complete-line".to_string(),
                ),
                (
                    "LOG_CHILD_STDERR".to_string(),
                    "stderr-complete-line".to_string(),
                ),
            ],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();

    let tail = wait_for_tail(&module, Duration::from_secs(5), |tail| {
        matches!(tail.capture, CaptureState::Captured)
            && tail.entries.iter().any(
                |entry| matches!(entry, TailEntry::Line { text, .. } if text == "stderr-complete-line"),
            )
    })
    .await;
    let path = logs_dir.join("two-pipe-capture.stderr.log");
    let deadline = Instant::now() + Duration::from_secs(5);
    let contents = loop {
        if let Ok(contents) = std::fs::read_to_string(&path) {
            if contents.contains("stdout-complete-line")
                && contents.contains("stderr-complete-line")
            {
                break contents;
            }
        }
        assert!(
            Instant::now() < deadline,
            "capture file did not receive both pipes"
        );
        sleep(Duration::from_millis(10)).await;
    };
    // Each file line is the capture stamp, one space, then the module's line.
    let module_lines = contents
        .lines()
        .map(|line| {
            split_capture_stamp(line)
                .unwrap_or_else(|| panic!("capture line without a stamp: {line:?}"))
                .1
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        module_lines,
        std::collections::BTreeSet::from(["stderr-complete-line", "stdout-complete-line"]),
        "each complete source line must remain intact"
    );
    let ring_lines = tail
        .entries
        .iter()
        .filter_map(|entry| match entry {
            TailEntry::Line { text, .. } => Some(text.as_str()),
            TailEntry::ProcessStart => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ring_lines, ["stderr-complete-line"]);
}

/// The two lines above arrive one after the other, so they cannot tear however
/// the forwarder is written: that test proves DELIVERY. Tearing needs both pipes
/// writing at once, which is the shape a supervisor merging stdout and stderr
/// into one file actually meets, so the framing property needs its own arm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_child_pipes_never_tear_a_line_in_the_capture_file() {
    const BURST: usize = 150;
    let server = TestServer::start().await;
    let capture = ScratchDir::new("child-output-burst");
    let logs_dir = capture.join("logs");
    let supervisor =
        supervisor(&server, 0, Duration::from_millis(10)).with_capture_logs_dir(&logs_dir);
    let module = supervisor
        .spawn(ModuleSpec {
            script: None,
            carry_containment: false,
            module_id: "two-pipe-burst".to_string(),
            program: PathBuf::from(env!("CARGO_BIN_EXE_log-child-fixture")),
            args: Vec::new(),
            env: vec![("LOG_CHILD_BURST".to_string(), BURST.to_string())],
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::Subc,
            overlap: Default::default(),
        })
        .unwrap();

    let capture_path = logs_dir.join("two-pipe-burst.stderr.log");
    let deadline = Instant::now() + Duration::from_secs(20);
    let contents = loop {
        if let Ok(contents) = std::fs::read_to_string(&capture_path) {
            if contents.lines().count() >= BURST * 2 {
                break contents;
            }
        }
        assert!(
            Instant::now() < deadline,
            "capture file never received {} lines from the two pipes",
            BURST * 2
        );
        sleep(Duration::from_millis(20)).await;
    };

    for line in contents.lines() {
        let Some((_, line)) = split_capture_stamp(line) else {
            panic!("capture line without a stamp: {line:?}");
        };
        // A whole line is `<lane>-<4 digits>-` followed by 64 identical
        // padding characters; any split leaves a short line or two prefixes in
        // one. Checked structurally rather than by counting characters, since
        // the lane names themselves contain the padding letters.
        let intact = match line.split_once('-') {
            Some((lane @ ("out" | "err"), rest)) => {
                let padding = if lane == "out" { b'o' } else { b'e' };
                rest.split_once('-').is_some_and(|(index, pad)| {
                    index.len() == 4
                        && index.bytes().all(|b| b.is_ascii_digit())
                        && pad.len() == 64
                        && pad.bytes().all(|b| b == padding)
                })
            }
            _ => false,
        };
        assert!(
            intact,
            "a torn line proves the forwarder split a write between the two pipes: {line:?}"
        );
    }
    assert_eq!(
        contents.lines().count(),
        BURST * 2,
        "every line from both pipes must arrive exactly once"
    );

    module.stop().await.unwrap();
}

async fn wait_for_tail(
    module: &SupervisedModule,
    wait: Duration,
    matches: impl Fn(&StderrTailSnapshot) -> bool,
) -> StderrTailSnapshot {
    let deadline = Instant::now() + wait;
    loop {
        let tail = module.stderr_tail(None, None);
        if matches(&tail) {
            return tail;
        }
        if Instant::now() >= deadline {
            panic!(
                "module {} did not reach the expected stderr tail within {wait:?}; last: {tail:?}",
                module.module_id()
            );
        }
        sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_status(
    module: &SupervisedModule,
    wait: Duration,
    matches: impl Fn(&ModuleStatus) -> bool,
) -> ModuleStatus {
    let deadline = Instant::now() + wait;
    loop {
        let status = module.status().unwrap();
        if matches(&status) {
            return status;
        }
        if Instant::now() >= deadline {
            panic!(
                "module {} did not reach expected status within {wait:?}; last status: {status:?}",
                module.module_id()
            );
        }
        sleep(Duration::from_millis(10)).await;
    }
}

struct SpawnEventHarness {
    server: TestServer,
    supervisor: Supervisor,
    handle: SupervisorHandle,
    incarnation: String,
}

impl SpawnEventHarness {
    async fn start(name: &str, capacity: Option<usize>) -> Self {
        let process_liveness = Arc::new(SupervisorProcessLiveness::new());
        let handle = SupervisorHandle::new();
        if let Some(capacity) = capacity {
            handle.set_spawn_event_capacity_for_test(capacity);
        }
        let daemon = start_test_daemon_with_process_liveness_and_supervisor(
            name,
            process_liveness.clone(),
            handle.clone(),
        )
        .await;
        let server = TestServer { daemon };
        let incarnation = format!("{name}-incarnation");
        let supervisor = Supervisor::new(
            Arc::clone(&server.registry),
            RestartPolicy::new(0, Duration::ZERO),
        )
        .with_privacy_trampoline(common::ckdev_subc())
        .with_process_liveness(process_liveness)
        .with_handle(handle.clone())
        .with_connection_file_path(server.connection_file_path.clone())
        .with_terminal_journal(
            server.temp_dir.join("spawn-events-terminals.jsonl"),
            incarnation.clone(),
        )
        .with_drain_timeout(Duration::from_millis(25));
        Self {
            server,
            supervisor,
            handle,
            incarnation,
        }
    }

    async fn client(&self) -> TcpStream {
        connect_authed_client(&self.server.connection_file_path)
            .await
            .unwrap()
    }

    async fn spawn(&self, module_id: &str) -> SupervisedModule {
        spawn_stub(&self.server, &self.supervisor, module_id).await
    }
}

fn spawn_control_request(corr: u64, request: ClientControlRequest) -> subc_daemon::Frame {
    subc_daemon::Frame::build(
        FrameType::Request,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        corr,
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap()
}

async fn send_spawn_request(client: &mut TcpStream, corr: u64, request: ClientControlRequest) {
    write_frame(client, &spawn_control_request(corr, request))
        .await
        .unwrap();
    client.flush().await.unwrap();
}

async fn spawn_snapshot(client: &mut TcpStream, corr: u64) -> SpawnSnapshot {
    send_spawn_request(
        client,
        corr,
        ClientControlRequest::SupervisorSpawnSnapshot {},
    )
    .await;
    let frame = timeout(Duration::from_secs(5), read_frame(client))
        .await
        .expect("spawn snapshot response timed out")
        .unwrap()
        .expect("connection closed before spawn snapshot response");
    assert_eq!(frame.header.ty, FrameType::Response);
    assert_eq!(frame.header.corr, corr);
    match serde_json::from_slice(&frame.body).unwrap() {
        ClientControlResponse::SupervisorSpawnSnapshot { snapshot } => snapshot,
        other => panic!("unexpected spawn snapshot response: {other:?}"),
    }
}

async fn spawn_event(client: &mut TcpStream, corr: u64) -> SpawnEvent {
    let frame = timeout(Duration::from_secs(5), read_frame(client))
        .await
        .expect("spawn event timed out")
        .unwrap()
        .expect("connection closed before spawn event");
    assert_eq!(frame.header.ty, FrameType::StreamData);
    assert_eq!(frame.header.corr, corr);
    serde_json::from_slice(&frame.body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_snapshot_then_subscribe_has_no_overlap_or_gap() {
    let harness = SpawnEventHarness::start("spawn-snapshot-subscribe", None).await;
    let before = harness.spawn("spawn-before-snapshot").await;
    let mut client = harness.client().await;
    send_spawn_request(&mut client, 70, ClientControlRequest::SupervisorList {}).await;
    let list = timeout(Duration::from_secs(5), read_frame(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let list: ClientControlResponse = serde_json::from_slice(&list.body).unwrap();
    let ClientControlResponse::SupervisorList { modules, .. } = list else {
        panic!("unexpected supervisor.list response: {list:?}");
    };
    assert_eq!(modules[0].spawn_generation, Some(1));

    let snapshot = spawn_snapshot(&mut client, 71).await;
    assert_eq!(snapshot.ring_bound, 4096);
    assert!(snapshot
        .live
        .iter()
        .any(|live| live.module_id == "spawn-before-snapshot"));

    send_spawn_request(
        &mut client,
        72,
        ClientControlRequest::SupervisorSpawnSubscribe {
            since: Some(snapshot.cursor),
        },
    )
    .await;
    let after = harness.spawn("spawn-after-snapshot").await;
    let event = spawn_event(&mut client, 72).await;
    assert_eq!(event.kind, SpawnEventKind::Spawned);
    assert_eq!(event.module_id, "spawn-after-snapshot");
    assert_ne!(event.module_id, "spawn-before-snapshot");

    after.stop().await.unwrap();
    before.stop().await.unwrap();
}

async fn list_modules(client: &mut TcpStream, corr: u64) -> Vec<SupervisorEntry> {
    send_spawn_request(client, corr, ClientControlRequest::SupervisorList {}).await;
    let frame = timeout(Duration::from_secs(5), read_frame(client))
        .await
        .expect("supervisor.list response timed out")
        .unwrap()
        .expect("connection closed before supervisor.list response");
    match serde_json::from_slice(&frame.body).unwrap() {
        ClientControlResponse::SupervisorList { modules, .. } => modules,
        other => panic!("unexpected supervisor.list response: {other:?}"),
    }
}

/// `supervisor.list` reports the running stub's own memory and CPU time, and
/// once the module is stopped says there is no process to read rather than
/// reporting zeros.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_list_reports_a_running_childs_resources() {
    let harness = SpawnEventHarness::start("list-resources", None).await;
    let module = harness.spawn("list-resources-stub").await;
    let mut client = harness.client().await;

    let modules = list_modules(&mut client, 90).await;
    let entry = modules
        .iter()
        .find(|entry| entry.module_id == "list-resources-stub")
        .expect("stub is listed");
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        let Some(ChildResourceUsage::Measured(reading)) = &entry.resources else {
            panic!("running stub was not measured: {:?}", entry.resources);
        };
        assert!(
            reading.memory_bytes > 0,
            "a live process uses memory: {reading:?}"
        );
        let expected_kind = if cfg!(target_os = "macos") {
            ChildMemoryKind::PhysFootprint
        } else if cfg!(windows) {
            assert_eq!(reading.swap_bytes, None);
            ChildMemoryKind::WindowsWorkingSet
        } else {
            ChildMemoryKind::ResidentSet
        };
        assert_eq!(reading.memory_kind, expected_kind);
    } else {
        assert_eq!(
            entry.resources,
            Some(ChildResourceUsage::Unavailable {
                reason: ChildResourceUnavailableReason::UnsupportedPlatform
            })
        );
    }

    module.stop().await.unwrap();
    let modules = list_modules(&mut client, 91).await;
    let entry = modules
        .iter()
        .find(|entry| entry.module_id == "list-resources-stub")
        .expect("stopped stub is still listed");
    assert_eq!(
        entry.resources,
        Some(ChildResourceUsage::Unavailable {
            reason: ChildResourceUnavailableReason::NotRunning
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepting_drain_report_reaches_the_list_and_drain_now_restarts_the_module_once() {
    use subc_control::{SupervisorDrainNowReply, SupervisorDrainNowRequest};
    let mut harness = SpawnEventHarness::start("accepting-report", None).await;
    harness.supervisor = harness
        .supervisor
        .with_forwarding(harness.server.forwarding.clone());
    let id = "accepting-report-stub";
    let module = spawn_stub_with_env(
        &harness.server,
        &harness.supervisor,
        id,
        [
            (
                "FAKE_AFT_CAPABILITIES",
                r#"{"provides":["accepting-drain/v1"]}"#,
            ),
            ("FAKE_AFT_REPORT_DRAIN_WAITING", "1"),
        ],
    )
    .await;
    let first = module.status().unwrap();
    let mut client = harness.client().await;
    let mut other = harness.client().await;
    let before = list_modules(&mut client, 70).await;
    assert!(before
        .iter()
        .find(|row| row.module_id == id)
        .unwrap()
        .drain
        .is_none());
    send_spawn_request(
        &mut client,
        71,
        ClientControlRequest::SupervisorRestart {
            module_id: id.into(),
            drain_timeout_ms: Some(60_000),
        },
    )
    .await;
    let ack = timeout(Duration::from_secs(5), read_frame(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ack.header.ty, FrameType::Response);
    let wait = timeout(Duration::from_secs(5), async {
        let mut corr = 80;
        loop {
            let rows = list_modules(&mut client, corr).await;
            let row = rows.iter().find(|row| row.module_id == id).unwrap();
            if let Some(drain) = row.drain.as_ref().filter(|drain| drain.waiting.is_some()) {
                assert_eq!(row.accepting_drain, Some(true));
                break drain.clone();
            }
            corr += 1;
            sleep(Duration::from_millis(20)).await;
        }
    });
    let drain = wait.await.expect("the real fixture must report work");
    assert!(drain.ends_in_ms > 0);
    assert_eq!(drain.waiting.unwrap()[0].kind, "consultation");
    let end = |corr| {
        subc_daemon::Frame::build(
            FrameType::Request,
            Flags(0),
            0,
            0,
            corr,
            serde_json::to_vec(&SupervisorDrainNowRequest::new(id)).unwrap(),
        )
        .unwrap()
    };
    write_frame(&mut client, &end(1000)).await.unwrap();
    write_frame(&mut other, &end(1001)).await.unwrap();
    let replies = timeout(Duration::from_secs(5), async {
        [read_frame(&mut client).await, read_frame(&mut other).await]
    })
    .await
    .unwrap();
    let ended = replies
        .into_iter()
        .map(|reply| {
            let frame = reply.unwrap().unwrap();
            assert_eq!(frame.header.ty, FrameType::Response);
            serde_json::from_slice::<SupervisorDrainNowReply>(&frame.body)
                .unwrap()
                .ended
        })
        .filter(|ended| *ended)
        .count();
    assert_eq!(ended, 1);
    let replacement = wait_for_status(&module, Duration::from_secs(10), |status| {
        status.state == ModuleState::Running && status.spawn_generation != first.spawn_generation
    })
    .await;
    assert_eq!(replacement.spawn_generation, first.spawn_generation + 1);
    let after = list_modules(&mut client, 1002).await;
    assert!(after
        .iter()
        .find(|row| row.module_id == id)
        .unwrap()
        .drain
        .is_none());
    module.stop().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ck_drain_key_restarts_and_ctrl_c_restores_the_terminal_without_ending_the_drain() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::{Read, Write};

    let mut harness = SpawnEventHarness::start("accepting-terminal", None).await;
    harness.supervisor = harness
        .supervisor
        .with_forwarding(harness.server.forwarding.clone())
        .with_health_config(subc_daemon::HealthConfig {
            cadence: Duration::from_millis(50),
            deadline: Duration::from_secs(1),
            ..Default::default()
        });
    let id = "terminal-report-stub";
    let module = spawn_stub_with_env(
        &harness.server,
        &harness.supervisor,
        id,
        [
            (
                "FAKE_AFT_CAPABILITIES",
                r#"{"provides":["accepting-drain/v1"]}"#,
            ),
            ("FAKE_AFT_REPORT_DRAIN_WAITING", "1"),
            ("FAKE_AFT_ADVERTISE_HEALTH", "1"),
        ],
    )
    .await;
    let mut client = harness.client().await;
    let first = module.status().unwrap().spawn_generation;
    for (key, ends_drain) in [(b"\x03", false), (b"R", true)] {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let tty = pair.master.tty_name().unwrap();
        let termios = || {
            let output = std::process::Command::new("stty")
                .arg("-F")
                .arg(&tty)
                .arg("-g")
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        let original = termios();
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_ck-under-test"));
        command.arg("--subc");
        command.arg(&harness.server.connection_file_path);
        command.args([
            "module",
            "restart",
            id,
            "--drain-timeout-ms",
            "60000",
            "--wait",
        ]);
        command.env("TERM", "xterm-256color");
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let mut child = pair.slave.spawn_command(command).unwrap();
        let (shown, visible) = tokio::sync::oneshot::channel();
        let read = std::thread::spawn(move || {
            let mut shown = Some(shown);
            let mut raw = [0; 4096];
            let mut lines = Vec::new();
            while let Ok(n @ 1..) = reader.read(&mut raw) {
                lines.extend_from_slice(&raw[..n]);
                if String::from_utf8_lossy(&lines).contains("the current step of 1 consultation")
                    && String::from_utf8_lossy(&lines).contains("Press R to restart it now.")
                {
                    if let Some(shown) = shown.take() {
                        let _ = shown.send(());
                    }
                }
            }
            String::from_utf8_lossy(&lines).into_owned()
        });
        if !matches!(timeout(Duration::from_secs(8), visible).await, Ok(Ok(()))) {
            let _ = child.kill();
            let _ = child.wait();
            drop(pair.slave);
            drop(writer);
            drop(pair.master);
            panic!(
                "ck did not show the drain before key {key:?}: {}",
                read.join().unwrap()
            );
        }
        assert_ne!(termios(), original, "the visible key is read in raw mode");
        writer.write_all(key).unwrap();
        writer.flush().unwrap();
        let exit = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if exit.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(termios(), original, "ck must restore every PTY mode bit");
        drop(pair.slave);
        drop(writer);
        drop(pair.master);
        let output = read.join().unwrap();
        assert!(exit.is_ok_and(|status| status.success()), "{output}");
        if ends_drain {
            assert!(
                output.contains("Only what it is writing is written again."),
                "{output}"
            );
        } else {
            assert!(output.contains("Stopped watching"), "{output}");
            assert!(list_modules(&mut client, 91)
                .await
                .iter()
                .any(|row| row.module_id == id && row.drain.is_some()));
            // End the old drain on a separate connection before running ck again.
            let body =
                serde_json::to_vec(&subc_control::SupervisorDrainNowRequest::new(id)).unwrap();
            let frame =
                subc_daemon::Frame::build(FrameType::Request, Flags(0), 0, 0, 92, body).unwrap();
            write_frame(&mut client, &frame).await.unwrap();
            assert_eq!(
                read_frame(&mut client).await.unwrap().unwrap().header.ty,
                FrameType::Response
            );
            wait_for_status(&module, Duration::from_secs(10), |status| {
                status.live && status.spawn_generation == first + 1
            })
            .await;
        }
    }
    module.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_event_sequences_are_dense_across_spawn_and_exit_paths() {
    let harness = SpawnEventHarness::start("spawn-density", None).await;
    for index in 0..3 {
        let module = harness.spawn(&format!("spawn-density-{index}")).await;
        module.stop().await.unwrap();
    }
    let mut client = harness.client().await;
    send_spawn_request(
        &mut client,
        81,
        ClientControlRequest::SupervisorSpawnSubscribe {
            since: Some(SpawnCursor {
                daemon_incarnation: harness.incarnation.clone(),
                seq: 0,
            }),
        },
    )
    .await;
    let mut events = Vec::new();
    for _ in 0..6 {
        events.push(spawn_event(&mut client, 81).await);
    }
    assert_eq!(events.len(), 6);
    for pair in events.windows(2) {
        assert_eq!(pair[1].cursor.seq, pair[0].cursor.seq + 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_subscribe_replays_strictly_after_cursor_then_continues_live() {
    let harness = SpawnEventHarness::start("spawn-replay-live", None).await;
    let first = harness.spawn("spawn-replay-first").await;
    first.stop().await.unwrap();
    let mut client = harness.client().await;
    send_spawn_request(
        &mut client,
        91,
        ClientControlRequest::SupervisorSpawnSubscribe {
            since: Some(SpawnCursor {
                daemon_incarnation: harness.incarnation.clone(),
                seq: 1,
            }),
        },
    )
    .await;
    let replay = spawn_event(&mut client, 91).await;
    assert_eq!(replay.cursor.seq, 2);
    assert_eq!(replay.kind, SpawnEventKind::Exited);

    let live = harness.spawn("spawn-replay-live-next").await;
    let next = spawn_event(&mut client, 91).await;
    assert_eq!(next.cursor.seq, 3);
    assert_eq!(next.module_id, "spawn-replay-live-next");
    live.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_subscribe_refuses_stale_and_foreign_cursors_with_typed_details() {
    let harness = SpawnEventHarness::start("spawn-refusal", Some(2)).await;
    let first = harness.spawn("spawn-refusal-first").await;
    first.stop().await.unwrap();
    let second = harness.spawn("spawn-refusal-second").await;
    second.stop().await.unwrap();
    let mut client = harness.client().await;

    send_spawn_request(
        &mut client,
        101,
        ClientControlRequest::SupervisorSpawnSubscribe {
            since: Some(SpawnCursor {
                daemon_incarnation: harness.incarnation.clone(),
                seq: 0,
            }),
        },
    )
    .await;
    let stale = timeout(Duration::from_secs(5), read_frame(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stale.header.ty, FrameType::Error);
    let stale: ErrorBody = serde_json::from_slice(&stale.body).unwrap();
    assert_eq!(stale.code, "spawn_cursor_too_old");
    assert_eq!(stale.detail.unwrap()["oldest_retained_cursor"]["seq"], 3);

    send_spawn_request(
        &mut client,
        102,
        ClientControlRequest::SupervisorSpawnSubscribe {
            since: Some(SpawnCursor {
                daemon_incarnation: "foreign-incarnation".to_string(),
                seq: 4,
            }),
        },
    )
    .await;
    let foreign = timeout(Duration::from_secs(5), read_frame(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(foreign.header.ty, FrameType::Error);
    let foreign: ErrorBody = serde_json::from_slice(&foreign.body).unwrap();
    assert_eq!(foreign.code, "spawn_cursor_incarnation_mismatch");
    assert_eq!(
        foreign.detail.unwrap()["current_daemon_incarnation"],
        harness.incarnation
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_spawn_event_is_fact_only_while_terminal_keeps_disposition() {
    let harness = SpawnEventHarness::start("spawn-fact-only", None).await;
    let module = harness.spawn("spawn-fact-only-module").await;
    let status = module.status().unwrap();
    let pid = status.pid.expect("spawned module has pid");
    let mut client = harness.client().await;
    let snapshot = spawn_snapshot(&mut client, 111).await;
    send_spawn_request(
        &mut client,
        112,
        ClientControlRequest::SupervisorSpawnSubscribe {
            since: Some(snapshot.cursor),
        },
    )
    .await;
    let kill = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let frame = timeout(Duration::from_secs(5), read_frame(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let raw: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(raw["kind"], "exited");
    assert_eq!(raw["exit_signal"], 9);
    assert!(raw.get("reason").is_none());
    let event: SpawnEvent = serde_json::from_value(raw).unwrap();
    assert_eq!(event.pid, pid);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let history = module.durable_terminal_history();
        if let Some(entry) = history.entries.last() {
            assert_eq!(entry.exit_signal, Some(9));
            assert_eq!(entry.disposition, TerminalDisposition::Failed);
            break;
        }
        assert!(Instant::now() < deadline, "terminal record did not arrive");
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_spawn_subscription_ends_its_stream() {
    let harness = SpawnEventHarness::start("spawn-subscriber-cancel", None).await;
    let mut client = harness.client().await;
    send_spawn_request(
        &mut client,
        120,
        ClientControlRequest::SupervisorSpawnSubscribe { since: None },
    )
    .await;
    let cancel = subc_daemon::Frame::build(
        FrameType::Cancel,
        Flags::new(false, Priority::Passive, false),
        0,
        0,
        120,
        Vec::new(),
    )
    .unwrap();
    write_frame(&mut client, &cancel).await.unwrap();
    client.flush().await.unwrap();
    let end = timeout(Duration::from_secs(5), read_frame(&mut client))
        .await
        .expect("cancelled subscription did not end")
        .unwrap()
        .expect("connection closed before StreamEnd");
    assert_eq!(end.header.ty, FrameType::StreamEnd);
    assert_eq!(end.header.corr, 120);
    assert_eq!(harness.handle.spawn_subscriber_count_for_test(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_spawn_subscriber_is_removed_before_the_next_emit() {
    let harness = SpawnEventHarness::start("spawn-subscriber-cleanup", None).await;
    let mut client = harness.client().await;
    send_spawn_request(
        &mut client,
        121,
        ClientControlRequest::SupervisorSpawnSubscribe { since: None },
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while harness.handle.spawn_subscriber_count_for_test() != 1 {
        assert!(Instant::now() < deadline, "subscriber was not registered");
        sleep(Duration::from_millis(10)).await;
    }
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(2);
    while harness.handle.spawn_subscriber_count_for_test() != 0 {
        assert!(
            Instant::now() < deadline,
            "closed subscriber remained registered"
        );
        sleep(Duration::from_millis(10)).await;
    }
    let module = harness.spawn("spawn-after-subscriber-close").await;
    assert_eq!(module.status().unwrap().spawn_generation, 1);
    module.stop().await.unwrap();
}

/// Copy an executable this test is about to run.
///
/// On Linux, a copy written by this process can fail to start with "Text file
/// busy": while this test holds the new file open for writing, another test
/// thread may fork, and the child keeps that writable descriptor until it
/// execs. Writing the copy in a separate `cp` process means no descriptor of
/// this process ever has it open for writing.
fn copy_executable(from: &std::path::Path, to: &std::path::Path) {
    #[cfg(unix)]
    {
        let status = std::process::Command::new("cp")
            .arg(from)
            .arg(to)
            .status()
            .expect("run cp");
        assert!(
            status.success(),
            "cp {} {} failed: {status}",
            from.display(),
            to.display()
        );
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(from, to).unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn carried_holder_survives_a_real_hello_reload() {
    check_carried_holder_after_real_hello_reload(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn carried_holder_survives_a_program_update_but_not_a_store_update() {
    check_carried_holder_after_real_hello_reload(true).await;
}

#[cfg(unix)]
async fn check_carried_holder_after_real_hello_reload(end_for_store_update: bool) {
    struct OwnedHolder {
        process: subc_os::Process,
        birth: u64,
    }
    impl OwnedHolder {
        fn alive(&self) -> bool {
            self.process
                .observe()
                .is_some_and(|now| now.start_time == self.birth)
        }
    }
    impl Drop for OwnedHolder {
        fn drop(&mut self) {
            if self.alive() {
                let _ = self.process.signal(subc_os::Signal::Kill);
            }
        }
    }
    let SpawnEventHarness {
        server, supervisor, ..
    } = SpawnEventHarness::start("carried-real-hello", None).await;
    let supervisor = supervisor.with_forwarding(Arc::clone(&server.forwarding));
    let holder_path = server.temp_dir.join("carried-socket-holder.pid");
    let module_id = "carried-real-hello-reload";
    let mut spec = stub_spec(
        &server,
        module_id,
        [(
            "FAKE_AFT_SOCKET_HOLDER_FIRST_PATH",
            holder_path.to_str().unwrap(),
        )],
    );
    spec.carry_containment = true;
    let module = supervisor.spawn(spec).unwrap();
    let original = wait_for_status(&module, Duration::from_secs(10), |status| {
        status.live && status.pid.is_some()
    })
    .await;
    let connection = server
        .registry
        .get_module(module_id)
        .unwrap()
        .unwrap()
        .connection_id;
    let pid: u32 = std::fs::read_to_string(&holder_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(subc_os::parent_pid(pid), original.pid);
    let process = subc_os::Process::open(pid).unwrap().unwrap();
    let birth = process.observe().unwrap().start_time;
    assert_eq!(subc_os::parent_pid(pid), original.pid);
    let holder = OwnedHolder { process, birth };
    assert_eq!(subc_os::process_group::pgid(pid).unwrap(), original.pid);
    // The existing holder fixture owns null stdout/stderr and a cloned daemon
    // socket on stdin. This deliberately also exercises releasing an old
    // registration whose descriptor remains open in a carried holder.
    module.reload().await.unwrap();
    let replacement = wait_for_status(&module, Duration::from_secs(10), |status| {
        status.live && status.pid.is_some() && status.spawn_generation > original.spawn_generation
    })
    .await;
    assert_ne!(replacement.pid, original.pid);
    assert_ne!(
        server
            .registry
            .get_module(module_id)
            .unwrap()
            .unwrap()
            .connection_id,
        connection
    );
    assert!(
        holder.alive(),
        "the same holder must survive the complete real-wire HELLO replacement"
    );
    assert_eq!(
        std::fs::read_to_string(&holder_path)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap(),
        pid
    );
    assert_eq!(subc_os::process_group::pgid(pid).unwrap(), original.pid);
    if end_for_store_update {
        use subc_control::{
            StopForUpdateHelpers, SupervisorStopForUpdateReply, SupervisorStopForUpdateRequest,
        };
        let mut client = connect_authed_client(&server.connection_file_path)
            .await
            .unwrap();
        for (corr, end_helpers, applied, helpers) in [
            (1, false, true, None),
            (2, true, false, Some(StopForUpdateHelpers::Ended)),
        ] {
            let body = serde_json::to_vec(
                &SupervisorStopForUpdateRequest::new(module_id, None).with_end_helpers(end_helpers),
            )
            .unwrap();
            let request = subc_protocol::Frame::build(
                FrameType::Request,
                Flags::new(false, Priority::Interactive, false),
                0,
                0,
                corr,
                body,
            )
            .unwrap();
            write_frame(&mut client, &request).await.unwrap();
            client.flush().await.unwrap();
            let reply = timeout(Duration::from_secs(10), read_frame(&mut client))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(reply.header.corr, corr);
            assert_eq!(
                reply.header.ty,
                FrameType::Response,
                "{}",
                String::from_utf8_lossy(&reply.body)
            );
            let reply: SupervisorStopForUpdateReply = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.applied, applied);
            assert_eq!(reply.helpers, helpers);
            assert_eq!(
                holder.alive(),
                !end_helpers,
                "a proof must be sent only after the holder exited"
            );
        }
        return;
    }
    module.stop().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while holder.alive() {
        assert!(
            Instant::now() < deadline,
            "terminal stop must kill the original carried holder"
        );
        sleep(Duration::from_millis(10)).await;
    }
}
