use super::*;
use crate::{
    local_listener::BoundLocalListener,
    server::serve_local_listener,
    supervise::fake_cgroups::{self, FakeCgroups},
};
use subc_protocol::{FrameType, ModuleHelloAckBody};

/// Like `wait_until`, naming what did not happen.
async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    timeout(Duration::from_secs(20), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not in time: {what}"));
}

/// The real writer hands over a module that keeps its cgroup, the real reader
/// takes it with its container, and can hand both over again. The container
/// then still is what it was: a restart leaves the helper in it running, and
/// a stop ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_carried_cgroup_can_be_handed_over_again_and_keeps_its_helper() {
    let scratch = ScratchDir::new("cc");
    let cgroups = FakeCgroups::new("carried-cgroup-wire");
    let id = "sample";
    let mut spec = spec(id, &scratch);
    spec.program = crate::config_gate::program::native_fixture_for_test();
    spec.args = vec!["relay".into(), scratch.path().display().to_string()];
    spec.protocol = ModuleProtocol::Subc;
    spec.carry_containment = true;

    let old_handle = SupervisorHandle::new();
    old_handle.capture_registration_channels_for_test();
    let old_registry = Arc::new(Registry::default());
    let (router, auth, info) = wire_router(&old_registry, &old_handle);
    let old_path = scratch.join("old-roster");
    let old_runtime = Supervisor::new_for_test(old_registry.clone(), RestartPolicy::default())
        .with_handle(old_handle.clone())
        .with_cgroup_placement(Some(cgroups.placement.clone()))
        .with_live_children_record(&old_path)
        .runtime_config();
    let child = spawn_child_async(&spec, &old_runtime).await.unwrap();
    let pid = child.pid;
    until("the module started", || scratch.join("started").is_file()).await;
    let registration = old_handle.registration_for_test(id).unwrap();
    let mut peer = wire_registration(&router, &auth, &info, registration).await;
    let ack = wire_hello(&mut peer, id, None).await;
    assert_eq!(ack.header.ty, FrameType::HelloAck);
    let token = serde_json::from_slice::<ModuleHelloAckBody>(&ack.body)
        .unwrap()
        .resume_token
        .unwrap();
    let handed_over = select_child(&child, &old_registry, Some(&old_handle)).unwrap();
    assert!(handed_over.carried_container.is_none());
    // An exec ends the old image without running its cleanup.
    std::mem::forget(containment::current(&old_runtime.child_roster.containment));
    std::mem::forget(child);
    drop(peer);

    let rows = live_children::read_record_entries(&old_path).unwrap().0;
    let is_container = |row: &&live_children::RecordedChild| row.child.is_cgroup_container();
    let container = rows.iter().find(is_container).unwrap().clone();
    let process = rows.iter().find(|row| !is_container(row)).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        container.child.pid, process.child.pid,
        "the first process still runs"
    );
    let folder = container.child.container.as_ref().unwrap();
    let folder = folder.cgroup_path.clone().unwrap();
    let helper = group_child(&scratch, 0);
    fake_cgroups::join(&folder, &[helper.0.id()]);
    let helper_runs = || matches!(subc_os::child_exit::observe(helper.0.id()), Ok(None));

    let reconcile = |witness, process, row| {
        let reconciled =
            reconcile_child_with_cgroup(witness, Some(process), row, Some(&cgroups.placement));
        let ReconciledChild::Adopt(prepared) = reconciled.unwrap() else {
            panic!("a proven carried cgroup should be taken over");
        };
        assert!(matches!(
            prepared.carried,
            Some(ProvenContainer::Cgroup(..))
        ));
        prepared
    };
    // Another folder at the same path, or a process that isn't in the folder, proves
    // nothing, so the module would be ended and started again.
    let refused = |witness: &ChildWitness| {
        prove_carried_cgroup(witness, Some(process), &container, Some(&cgroups.placement))
            .map(drop)
            .unwrap_err()
    };
    let mut replaced = handed_over.clone();
    let ContainmentWitness::Cgroup { inode, .. } = &mut replaced.containment else {
        panic!("a carried cgroup is handed over as a cgroup");
    };
    *inode += 1;
    assert_eq!(
        refused(&replaced),
        "the cgroup folder is not the one that was handed over"
    );
    fake_cgroups::leave(&folder, pid);
    assert_eq!(
        refused(&handed_over),
        "the module process is not in the cgroup"
    );
    fake_cgroups::come_back(&folder, pid);
    let prepared = reconcile(handed_over, process, &container);
    let path = scratch.join("roster");
    live_children::write_record_with_reasons(&path, &rows, BTreeMap::new()).unwrap();
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    handle.begin_resume_report("attempt".into(), 1, [id.into()]);
    let restart = RestartPolicy::new(3, Duration::from_millis(5));
    let supervisor = Supervisor::new_for_test(registry.clone(), restart)
        .with_handle(handle.clone())
        .with_cgroup_placement(Some(cgroups.placement.clone()));
    let protected = live_children::AdoptedPids::from_classes([pid], [])
        .with_cgroup_containers([(id.to_owned(), pid)], []);
    supervisor
        .child_roster
        .record_to_with_adopted(path.clone(), &protected);
    let registered = supervisor
        .register_configured_with_health(
            spec,
            true,
            HealthConfig::default(),
            // Enough for the program to end by SIGTERM.
            Some(10_000),
            restart,
            Duration::from_secs(30),
        )
        .unwrap();
    supervisor
        .start_adopted_after_upgrade(
            registered,
            *prepared,
            [None, None],
            [1; 16],
            Instant::now() + Duration::from_secs(20),
            true,
        )
        .await
        .unwrap();

    let (router, auth, info) = wire_router(&registry, &handle);
    let socket = scratch.join("s");
    let listener = BoundLocalListener::Unix {
        listener: std::os::unix::net::UnixListener::bind(&socket).unwrap(),
        path: socket,
    };
    let listener = tokio::spawn(serve_local_listener(listener, router, auth));
    let speaks = tokio::net::UnixListener::bind(scratch.join("t")).unwrap();
    let (mut peer, _) = timeout(Duration::from_secs(5), speaks.accept())
        .await
        .unwrap()
        .unwrap();
    subc_transport::authenticate_client(&mut peer, &info, Duration::from_secs(5))
        .await
        .unwrap();
    let ack = wire_hello(&mut peer, id, Some(&token)).await;
    assert_eq!(ack.header.ty, FrameType::HelloAck);
    until("the module resumed", || {
        handle.upgrade_state.disposition(id) == Some(Disposition::Resumed)
    })
    .await;

    let attempt = handle.begin_upgrade().unwrap();
    let mut selected = attempt.select().await.unwrap();
    let again = selected
        .carried
        .remove(id)
        .expect("a resumed module is handed over again");
    let rows = live_children::read_record_entries(&path).unwrap().0;
    assert_eq!(rows.iter().find(is_container), Some(&container));
    let process = rows.iter().find(|row| !is_container(row)).unwrap();
    drop(reconcile(again, process, &container));
    drop(attempt);

    let module = handle.get(id).unwrap();
    let restarting = tokio::spawn({
        let module = module.clone();
        async move { module.restart(None).await }
    });
    until("the module restarted", || {
        module.status().unwrap().pid.is_some_and(|now| now != pid)
    })
    .await;
    assert!(helper_runs(), "a restart keeps what runs in the container");
    let rows = live_children::read_record_entries(&path).unwrap().0;
    assert_eq!(rows.iter().find(is_container), Some(&container));
    restarting.abort();
    module.stop().await.unwrap();
    until("the helper ended", || !helper_runs()).await;
    assert!(!folder.exists());
    assert!(live_children::read_record_entries(&path)
        .unwrap()
        .0
        .is_empty());
    listener.abort();
}
