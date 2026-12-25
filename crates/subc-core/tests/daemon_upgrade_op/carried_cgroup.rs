//! Real in-place upgrades of a daemon that gives each module a cgroup, with
//! modules that keep theirs across restarts. They run only in a delegated
//! cgroup: `scripts/test-carried-cgroups.sh` makes one and requires them.

use super::*;

/// The cgroup this test runs in, which the daemon it starts uses as its own.
fn delegated_cgroup() -> Option<PathBuf> {
    let root = std::env::var_os("SUBC_TEST_CGROUP_ROOT").map(PathBuf::from);
    match &root {
        Some(root) => assert_eq!(&cgroup_of(std::process::id()).unwrap(), root),
        None => {
            assert!(
                std::env::var_os("SUBC_TEST_CGROUP_REQUIRED").is_none(),
                "required cgroup test needs SUBC_TEST_CGROUP_ROOT"
            );
            eprintln!("SKIP: run scripts/test-carried-cgroups.sh");
        }
    }
    root
}

fn cgroup_of(pid: u32) -> Option<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|line| line.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

struct Module {
    id: &'static str,
    pid: u32,
    helper: KillOnDrop,
    cgroup: PathBuf,
}

async fn boot(ids: &[&'static str], hook: Option<(&str, &str)>) -> (Daemon, Vec<Module>) {
    let modules: Vec<_> = ids.iter().map(|id| (*id, "carry-helper")).collect();
    let daemon = Daemon::boot_fixture_placed(
        hook,
        "log",
        "approve",
        &modules,
        true,
        false,
        json!({"carry_containment": true, "restart": {"max_restarts": 5}}),
        true,
    )
    .await;
    let mut started = Vec::new();
    for id in ids.iter().copied() {
        let pid = daemon.named_module_pid(id, None).await;
        let helper = fs::read_to_string(daemon.root.join(format!("{id}.helper"))).unwrap();
        let module = Module {
            id,
            pid,
            helper: KillOnDrop(helper.parse().unwrap()),
            cgroup: cgroup_of(pid).unwrap(),
        };
        assert!(module.cgroup.parent().unwrap().ends_with("subc-modules"));
        assert_in_container(&daemon, &module, pid);
        started.push(module);
    }
    (daemon, started)
}

/// `pid` and the helper run in the module's first cgroup, and the record says
/// once that this cgroup is the module's container.
fn assert_in_container(daemon: &Daemon, module: &Module, pid: u32) {
    let logs = || daemon_logs(&daemon.root);
    assert!(alive(module.helper.0), "{}", logs());
    for pid in [pid, module.helper.0] {
        assert_eq!(cgroup_of(pid).as_ref(), Some(&module.cgroup), "{}", logs());
    }
    let containers: Vec<_> = rows(daemon, module.id)
        .into_iter()
        .filter(|row| row["container"]["created_start_time"].is_u64())
        .collect();
    assert_eq!(containers.len(), 1, "{containers:?}");
    assert_eq!(
        containers[0]["container"]["cgroup_path"],
        module.cgroup.to_str().unwrap()
    );
}

fn rows(daemon: &Daemon, id: &str) -> Vec<Value> {
    let record = daemon.handover().with_file_name("live-children.json");
    let record: Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
    let mut rows = record["children"].as_array().unwrap().clone();
    rows.retain(|row| row["module_id"] == id);
    rows
}

/// Upgrade the daemon in place, and wait until every module is accounted for.
async fn upgrade(daemon: &Daemon, meanwhile: impl std::future::Future<Output = ()>) -> Value {
    let pid = daemon.process.id().unwrap();
    let old = subc_transport::read_for_client(&daemon.connection).unwrap();
    let (kind, receipt) = daemon.request_upgrade(daemon.stage_compatible()).await;
    assert_eq!(kind, FrameType::Response, "{receipt}");
    assert_eq!(receipt["restarting"], json!([]), "{receipt}");
    meanwhile.await;
    let (_, describe) = wait_for_daemon(daemon, Some(old.daemon_id)).await;
    assert_eq!(describe["counters"]["daemon_identity"]["pid"], pid);
    timeout(UPGRADE_WAIT, async {
        loop {
            let outcome = daemon.last_upgrade().await;
            if outcome["attempt_id"] == receipt["attempt_id"] && outcome["outcome"] != "pending" {
                break outcome["modules"].clone();
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "not every module is back:\n{}",
            daemon.timeout_diagnostics()
        )
    })
}

async fn operate(daemon: &Daemon, body: Value) {
    let (kind, reply) = daemon.call(body).await.unwrap();
    assert_eq!(kind, FrameType::Response, "{reply}");
}

async fn gone(pid: u32, daemon: &Daemon) {
    timeout(WAIT, async {
        while alive(pid) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "process {pid} still runs:\n{}",
            daemon.timeout_diagnostics()
        )
    });
}

/// Restart as an operator, and after a crash: both keep the helper.
async fn restarts_keep_the_container(daemon: &Daemon, module: &Module, pid: u32) -> u32 {
    operate(
        daemon,
        json!({"op": "supervisor.restart", "module_id": module.id}),
    )
    .await;
    let restarted = daemon.named_module_pid(module.id, Some(pid)).await;
    assert_in_container(daemon, module, restarted);
    kill(restarted);
    let after_crash = daemon.named_module_pid(module.id, Some(restarted)).await;
    assert_in_container(daemon, module, after_crash);
    after_crash
}

async fn a_stop_ends_the_container(daemon: &Daemon, module: &Module) {
    operate(
        daemon,
        json!({"op": "supervisor.set_enabled", "module_id": module.id, "enabled": false}),
    )
    .await;
    gone(module.helper.0, daemon).await;
    timeout(WAIT, async {
        while module.cgroup.exists() || !rows(daemon, module.id).is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the container is not released: {:?}",
            rows(daemon, module.id)
        )
    });
}

#[tokio::test]
async fn a_carried_cgroup_keeps_running_through_two_handovers_and_the_restarts_between() {
    if delegated_cgroup().is_none() {
        return;
    }
    let (daemon, modules) = boot(&["upgrade-child"], None).await;
    let module = &modules[0];
    let resumed = json!([{"id": "upgrade-child", "disposition": "resumed"}]);

    assert_eq!(upgrade(&daemon, async {}).await, resumed);
    assert_in_container(&daemon, module, module.pid);
    assert_eq!(upgrade(&daemon, async {}).await, resumed);
    assert_in_container(&daemon, module, module.pid);
    let pid = restarts_keep_the_container(&daemon, module, module.pid).await;
    assert_eq!(upgrade(&daemon, async {}).await, resumed);
    assert_in_container(&daemon, module, pid);
    a_stop_ends_the_container(&daemon, module).await;
}

#[tokio::test]
async fn a_restarted_module_is_handed_over_with_its_carried_cgroup() {
    if delegated_cgroup().is_none() {
        return;
    }
    let (daemon, modules) = boot(&["upgrade-child"], None).await;
    let module = &modules[0];
    let pid = restarts_keep_the_container(&daemon, module, module.pid).await;
    assert!(!alive(module.pid), "the container's first process is gone");
    assert_eq!(
        upgrade(&daemon, async {}).await,
        json!([{"id": "upgrade-child", "disposition": "resumed"}])
    );
    assert_in_container(&daemon, module, pid);
    restarts_keep_the_container(&daemon, module, pid).await;
    a_stop_ends_the_container(&daemon, module).await;
}

#[tokio::test]
async fn a_module_that_left_its_carried_cgroup_restarts_while_another_resumes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Some(root) = delegated_cgroup() else {
        return;
    };
    let (daemon, modules) = boot(
        &["upgrade-child", "z-ready-child"],
        Some(("SUBC_TEST_RESUME_PAUSE_MODULE", "upgrade-child")),
    )
    .await;
    let [left, stays] = &modules[..] else {
        unreachable!("two modules were started");
    };
    let gate = tokio::net::UnixListener::bind(daemon.handover().with_file_name("rp.sock")).unwrap();
    let outcome = upgrade(&daemon, async {
        // The new daemon is about to take over this module.
        let (mut paused, _) = timeout(UPGRADE_WAIT, gate.accept()).await.unwrap().unwrap();
        assert_eq!(timeout(WAIT, paused.read_u8()).await.unwrap().unwrap(), 1);
        fs::write(root.join("cgroup.procs"), left.pid.to_string()).unwrap();
        paused.write_u8(1).await.unwrap();
    })
    .await;
    assert_eq!(
        outcome,
        json!([
            {"id": "upgrade-child", "disposition": "restarted"},
            {"id": "z-ready-child", "disposition": "resumed"},
        ]),
        "{}",
        daemon_logs(&daemon.root)
    );
    assert_in_container(&daemon, stays, stays.pid);
    gone(left.pid, &daemon).await;
    gone(left.helper.0, &daemon).await;
    let fresh = daemon.named_module_pid(left.id, Some(left.pid)).await;
    assert_ne!(cgroup_of(fresh).unwrap(), left.cgroup);
    a_stop_ends_the_container(&daemon, stays).await;
}
