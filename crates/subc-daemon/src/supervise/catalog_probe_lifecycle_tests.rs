use crate::supervise::{RestartPolicy, Supervisor};
use std::sync::Arc;

fn fixture() -> (
    cortexkit_test_support::ScratchDir,
    Supervisor,
    Arc<crate::Registry>,
    ModuleSpec,
) {
    use std::os::unix::fs::PermissionsExt;
    let root = cortexkit_test_support::ScratchDir::new("catalog-probe-lifecycle");
    let registry = Arc::new(crate::Registry::default());
    let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default());
    let program = root.join("program");
    std::fs::write(
        &program,
        "#!/bin/sh\n: >\"$XDG_DATA_HOME/probe-started\"\nexec /bin/sleep 8\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = ModuleSpec {
        script: None,
        module_id: "probe-lifecycle".into(),
        program,
        args: vec![],
        env: ["XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME"]
            .into_iter()
            .map(|name| (name.into(), root.path().to_string_lossy().into_owned()))
            .collect(),
        reserved: false,
        reserved_prefixes: vec![],
        protocol: subc_control::ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    (root, supervisor, registry, spec)
}

#[tokio::test]
async fn catalog_probe_waits_for_previous_instance_then_joins_on_shutdown() {
    let (root, supervisor, _, spec) = fixture();
    let id = spec.module_id.clone();
    // The pending slot models unfinished recovery without naming or signaling
    // any outside process. A disabled supervisor has no snapshot PID for it.
    supervisor.child_roster.begin_pending_admission(&id, 0);
    let module = supervisor.supervise_configured(spec, false).unwrap();
    module.set_enabled(false).await.unwrap();
    assert!(!root.join("probe-started").exists());
    supervisor.child_roster.finish_pending_admission(&id);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("probe-started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    supervisor.begin_daemon_shutdown();
    tokio::time::timeout(Duration::from_secs(2), supervisor.finish_catalog_probes())
        .await
        .expect("shutdown did not cancel and join its probe");
    assert!(supervisor.child_roster.admit_catalog_probe().is_none());
}

#[tokio::test]
async fn catalog_probe_second_sigterm_abandons_a_held_probe_lease() {
    let (_, supervisor, _, _) = fixture();
    let _stuck_probe = supervisor.child_roster.admit_catalog_probe().unwrap();
    let (escalate, second_signal) = tokio::sync::oneshot::channel();
    let shutdown = supervisor.end_children_for_daemon_shutdown(None, false, async {
        second_signal.await.unwrap();
    });
    tokio::pin!(shutdown);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut shutdown)
            .await
            .is_err(),
        "ordinary shutdown did not wait for the probe lease"
    );
    escalate.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), &mut shutdown)
        .await
        .expect("second SIGTERM did not end probe wait");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn catalog_probe_refuses_an_unstamped_launch_without_a_trampoline() {
    let (root, _, registry, spec) = fixture();
    let supervisor = Supervisor::new(registry, RestartPolicy::default());
    let module = supervisor.supervise_configured(spec, false).unwrap();
    module.set_enabled(false).await.unwrap();
    assert!(
        !root.join("probe-started").exists(),
        "probe ran without real launch's privacy trampoline"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn catalog_probe_unresolved_container_blocks_only_its_module_until_empty() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_, supervisor, _, spec) = fixture();
    let roster = &supervisor.child_roster;
    let empty = Arc::new(AtomicBool::new(false));
    let observed = empty.clone();
    roster.retain_catalog_probe_container(&spec.module_id, 41, move || {
        observed.load(Ordering::Acquire)
    });
    assert_eq!(roster.previous_instance_pid(&spec.module_id), Some(41));
    assert_eq!(roster.previous_instance_pid("other-module"), None);
    empty.store(true, Ordering::Release);
    assert_eq!(roster.previous_instance_pid(&spec.module_id), None);
}
