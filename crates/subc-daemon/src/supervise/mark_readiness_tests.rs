//! The supervisor's half of the first-party mark: a launch's authority record
//! reaches its configuration delivery spawn, and a healthy probe counts as the
//! spawn reporting ready only when the probed registration is the spawn's own.

use super::*;
use crate::spawn_authority::{MarkStatus, SpawnAuthorityRecord};
use subc_protocol::{peer::CallerOrigin, session::ModuleControlResponse};

const OWN: ConnectionId = ConnectionId::new(40);
const OLDER: ConnectionId = ConnectionId::new(41);

#[tokio::test]
async fn first_party_mark_healthy_probe_marks_only_the_childs_own_registration() {
    check_readiness_mark(ProbeCase::Ordinary).await;
}

#[tokio::test]
async fn caller_attestation_wait_brings_forward_the_first_readiness_probe() {
    check_readiness_mark(ProbeCase::HeldOpen).await;
}

#[tokio::test]
async fn first_party_mark_readiness_answer_does_not_cross_a_registration_change() {
    check_readiness_mark(ProbeCase::ReplacedRegistration).await;
}

#[tokio::test]
async fn draining_endpoint_cannot_earn_readiness_before_send_or_after_reply() {
    check_readiness_mark(ProbeCase::DrainBeforeSend).await;
    tokio::time::resume();
    check_readiness_mark(ProbeCase::DrainAfterReply).await;
}

#[tokio::test]
async fn stamped_swap_candidate_earns_mark_from_first_early_probe() {
    check_readiness_mark(ProbeCase::StampedSwap).await;
}

#[tokio::test]
async fn a_degraded_module_earns_the_mark_and_a_failing_one_does_not() {
    check_readiness_mark(ProbeCase::NotWell).await;
}

#[derive(Clone, Copy)]
enum ProbeCase {
    Ordinary,
    HeldOpen,
    NotWell,
    ReplacedRegistration,
    DrainBeforeSend,
    DrainAfterReply,
    StampedSwap,
}

async fn check_readiness_mark(case: ProbeCase) {
    let (_rig, _owner, supervisor, spec, acknowledge) =
        crate::config_gate::runtime::RuntimeOwner::mark_supervisor_fixture_for_test();
    // The native fixture's first argument selects its mode; the next is the
    // seen marker that keeps this child running instead of exiting at once.
    assert_eq!(spec.args[0], "mark-first-exit23");
    std::fs::write(&spec.args[1], b"").unwrap();
    let forwarding = Arc::new(crate::forwarding::ForwardingTable::default());
    let mut runtime = supervisor.runtime_config();
    runtime.forwarding = Some(forwarding.clone());
    // This test is about the mark, so a failing answer doesn't restart the child.
    runtime.health.on_failing = HealthAction::Report;
    let registry = runtime.registry.clone();
    let snapshot = Arc::new(Mutex::new(SupervisorSnapshot::starting()));
    let mut child = Some(
        spawn_and_mark_running_async(&spec, &runtime, &snapshot)
            .await
            .unwrap(),
    );

    // The launch's authority record reached its delivery spawn, admitted under
    // the stamp.
    let launched = child.as_ref().unwrap();
    let spawn = launched
        .config_delivery
        .clone()
        .expect("a gated launch has a delivery spawn");
    let record = spawn
        .authority()
        .cloned()
        .expect("the launch's authority record reaches its delivery spawn");
    assert!(Arc::ptr_eq(
        &record,
        &launched.registration_spawn.as_ref().unwrap().authority
    ));
    assert!(spawn.stamped());
    record.set_origin_for_test(CallerOrigin::Release);

    // The module's active registration, which health probes reach.
    let (sink, mut module_rx) = tokio::sync::mpsc::channel(8);
    forwarding
        .register_module_connection(
            OWN,
            spec.module_id.clone(),
            subc_protocol::PROTOCOL_VERSION,
            subc_protocol::manifest::Concurrency::ModuleManaged,
            crate::FrameSink::new(sink),
        )
        .unwrap();
    registry
        .register_with_control_ops(
            subc_protocol::manifest::ModuleManifest::builder(&spec.module_id, "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            OWN,
            vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()],
        )
        .unwrap();
    acknowledge(OWN, &spawn);
    assert_eq!(record.mark_status(), MarkStatus::AwaitingReadiness);

    macro_rules! probe {
        ($probed:expr) => {
            probe!($probed, HealthStatus::Ok)
        };
        ($probed:expr, $status:expr) => {
            handle_health_report(
                &spec,
                &runtime,
                &registry,
                &supervisor.process_liveness,
                &snapshot,
                &mut child,
                HealthReport {
                    status: $status,
                    detail: None,
                    metrics: None,
                    summary: None,
                },
                1,
                None,
                health_probe::HealthReportSource::Normal(Some($probed)),
            )
            .await
        };
    }
    // While the active registration belongs to another spawn (an old spawn
    // still registered, or a candidate promoted over this child), its healthy
    // answer is not this child reporting ready.
    for other in ["old spawn", "promoted candidate"] {
        forwarding
            .bind_target_authority(
                OWN,
                SpawnAuthorityRecord::new(other, 99, &spec.module_id),
                None,
            )
            .unwrap();
        probe!(OWN);
        assert!(!record.first_party(), "{other}");
        assert_eq!(
            record.mark_status(),
            MarkStatus::AwaitingReadiness,
            "{other}"
        );
    }
    // The child's own registration is the module's now, but this answer came
    // from an older registration probed before it took over: the answer is
    // that registration's, not this child reporting ready.
    forwarding
        .bind_target_authority(OWN, record.clone(), None)
        .unwrap();
    forwarding
        .bind_target_authority(
            OLDER,
            SpawnAuthorityRecord::new("older", 98, &spec.module_id),
            None,
        )
        .unwrap();
    probe!(OLDER);
    assert!(!record.first_party());
    assert_eq!(record.mark_status(), MarkStatus::AwaitingReadiness);

    if matches!(case, ProbeCase::NotWell) {
        probe!(OWN, HealthStatus::Failing);
        assert_eq!(record.mark_status(), MarkStatus::AwaitingReadiness);
        probe!(OWN, HealthStatus::Degraded);
        assert!(record.first_party(), "{:?}", record.mark_status());
        return;
    }

    let swap_ready = if matches!(case, ProbeCase::StampedSwap) {
        // A healthy candidate can take over, but the swap itself does not
        // give a stamped spawn first-party readiness.
        let credited = swap::credit_candidate_readiness(
            &spec.module_id,
            &runtime,
            &forwarding,
            Some(&spawn),
            OWN,
            Some(HealthStatus::Ok),
        )
        .await;
        assert_eq!(credited, None);
        assert_eq!(record.mark_status(), MarkStatus::AwaitingReadiness);
        credited
    } else {
        None
    };

    // Keep launch/admission on the real clock, then exercise the probe timers
    // with an in-memory wire peer and paused time.
    tokio::time::pause();
    let mut health = HealthProbeRuntime::default();
    let hello = Instant::now();
    let attestation_wait = record.wait_for_attestation();
    tokio::pin!(attestation_wait);
    if matches!(case, ProbeCase::HeldOpen) {
        record.set_origin_for_test(CallerOrigin::Development);
        record.set_development_daemon_for_test(true);
        child
            .as_ref()
            .unwrap()
            .registration_spawn
            .as_ref()
            .unwrap()
            .bind(OWN);
        tokio::select! {
            biased;
            _ = &mut attestation_wait => panic!("the caller is still waiting for its mark"),
            () = std::future::ready(()) => {}
        }
    }
    health.refresh_registration(&spec, &runtime, &registry, &snapshot, swap_ready);
    let before = lock_snapshot(&snapshot).unwrap().health.clone();
    let early = health.next_readiness_at().unwrap();
    let normal = health.next_probe_at.unwrap();
    assert!(early - hello < Duration::from_secs(1));
    if matches!(case, ProbeCase::HeldOpen) {
        assert_eq!(early, hello, "the first probe should be due immediately");
    }
    tokio::time::advance(early - hello).await;
    health.start_due_readiness(&spec.module_id, &runtime, &registry);

    let begin_drain = || {
        let endpoint = forwarding
            .active_module_endpoint(&spec.module_id)
            .unwrap()
            .unwrap();
        assert_eq!(endpoint.connection_id, OWN);
        forwarding
            .begin_endpoint_drain(endpoint, RouteCloseReason::Restart)
            .unwrap()
            .expect("the active endpoint still exists when drain starts");
        assert_eq!(
            forwarding.active_module_endpoint(&spec.module_id).unwrap(),
            Some(endpoint)
        );
        assert!(forwarding.endpoint_is_draining(endpoint).unwrap());
    };
    if matches!(case, ProbeCase::DrainBeforeSend) {
        begin_drain();
        assert!(health.wait_readiness().await.is_none());
        assert!(matches!(
            module_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(lock_snapshot(&snapshot).unwrap().health, before);
        assert!(!record.mark_facts().ready);
        assert_eq!(record.mark_status(), MarkStatus::AwaitingReadiness);
        return;
    }

    let reply = async {
        let frame = super::health_event_tests::wait_for("first readiness RPC", || {
            module_rx.try_recv().ok()
        })
        .await;
        forwarding
            .complete_module_control_rpc(
                OWN,
                frame.header.corr,
                Some(MODULE_CONTROL_OP_HEALTH_CHECK),
                ModuleControlRpcOutcome::Response(ModuleControlResponse::HealthCheck {
                    status: HealthStatus::Ok,
                    detail: None,
                    metrics: None,
                    summary: None,
                }),
            )
            .unwrap();
        if matches!(case, ProbeCase::DrainAfterReply) {
            // Drain cancels pending RPCs, so start it only once forwarding has
            // queued the healthy reply for the supervisor. The queued reply
            // must not mark the spawn or update health after drain starts.
            begin_drain();
        }
    };
    let (answer, ()) = tokio::join!(health.wait_readiness(), reply);
    if matches!(case, ProbeCase::ReplacedRegistration) {
        // The reply was already queued for the supervisor. Publish a different
        // registration before it can apply the result, while the old forwarding
        // endpoint still exists and still names the admitted spawn.
        registry.deregister_connection(OWN).unwrap();
        registry
            .register_with_control_ops(
                subc_protocol::manifest::ModuleManifest::builder(&spec.module_id, "1.0.0").build(),
                subc_protocol::PROTOCOL_VERSION,
                OLDER,
                vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()],
            )
            .unwrap();
    }
    answer
        .unwrap()
        .apply(
            &spec,
            &runtime,
            &registry,
            &supervisor.process_liveness,
            &snapshot,
            &mut child,
        )
        .await;
    let after = &lock_snapshot(&snapshot).unwrap().health;
    if matches!(
        case,
        ProbeCase::ReplacedRegistration | ProbeCase::DrainAfterReply
    ) {
        assert_eq!(*after, before);
        assert!(!record.mark_facts().ready);
        assert_eq!(record.mark_status(), MarkStatus::AwaitingReadiness);
    } else {
        assert!(record.first_party(), "{:?}", record.mark_status());
        assert_eq!(after.status, SupervisorHealthStatus::Ok);
        assert!(after.last_probe_ms.is_some());
        assert!(Instant::now() < hello + Duration::from_secs(1));
        assert!(Instant::now() < normal);
        assert_eq!(health.next_probe_at, Some(normal));
    }
}

#[tokio::test(start_paused = true)]
async fn unstamped_swap_readiness_credit_suppresses_the_early_probes() {
    let (_rig, owner) = crate::config_gate::runtime::RuntimeOwner::unstamped_for_test();
    let registry = Arc::new(Registry::default());
    let forwarding = Arc::new(ForwardingTable::default());
    let runtime = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
        .with_config_runtime(owner.clone())
        .with_forwarding(forwarding.clone())
        .runtime_config();
    let spec = ModuleSpec {
        module_id: "swap-fixture".into(),
        program: PathBuf::from("/bin/sleep"),
        script: None,
        args: vec![],
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let record = SpawnAuthorityRecord::new("swap-fixture", 1, &spec.module_id);
    let admission = owner.prepare_spawn(&spec).unwrap();
    let spawn = owner
        .delivery_spawned_for_admission_in_slot(
            &spec.module_id,
            &admission,
            Instant::now(),
            Duration::ZERO,
            Duration::ZERO,
            false,
            Some(record.clone()),
        )
        .unwrap()
        .unwrap();
    assert!(spawn.admitted_unstamped());
    let (sink, _rx) = mpsc::channel(8);
    forwarding
        .register_candidate_module_connection(
            OWN,
            spec.module_id.clone(),
            subc_protocol::PROTOCOL_VERSION,
            subc_protocol::manifest::Concurrency::ModuleManaged,
            FrameSink::new(sink),
        )
        .unwrap();
    forwarding
        .bind_target_authority(OWN, record.clone(), None)
        .unwrap();
    registry
        .register_candidate_with_control_ops(
            subc_protocol::manifest::ModuleManifest::builder(&spec.module_id, "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            OWN,
            vec![MODULE_CONTROL_OP_HEALTH_CHECK.into()],
        )
        .unwrap();

    assert!(!record.mark_facts().ready);
    let credited = swap::credit_candidate_readiness(
        &spec.module_id,
        &runtime,
        &forwarding,
        Some(&spawn),
        OWN,
        Some(HealthStatus::Ok),
    )
    .await;
    assert!(record.mark_facts().ready);
    assert_eq!(credited, Some(OWN));
    forwarding
        .cutover_candidate(&spec.module_id)
        .unwrap()
        .unwrap();
    registry
        .promote_candidate(&spec.module_id)
        .unwrap()
        .unwrap();

    let mut health = HealthProbeRuntime::default();
    let snapshot = Arc::new(Mutex::new(SupervisorSnapshot::starting()));
    health.refresh_registration(&spec, &runtime, &registry, &snapshot, credited);
    assert_eq!(health.next_readiness_at(), None);
    assert!(health.next_probe_at.is_some());
}
