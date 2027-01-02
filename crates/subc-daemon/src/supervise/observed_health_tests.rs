use super::*;
use crate::registry::ConnectionId;
use std::future::Future;

const MODULE: &str = "fixture";

fn endpoint(generation: u64) -> ModuleEndpointId {
    ModuleEndpointId {
        connection_id: ConnectionId::new(generation),
        generation,
    }
}

fn tick(
    state: &mut ModuleHealth,
    start: Instant,
    seconds: u64,
    readiness: Readiness,
    traffic: TrafficSample,
) -> Vec<Transition> {
    state.evaluate::<ENFORCE_CALL_FAILURES>(
        start + Duration::from_secs(seconds),
        seconds * 1000,
        Some(start),
        readiness,
        Duration::ZERO,
        traffic,
    )
}

fn active(state: &ModuleHealth) -> Option<Reason> {
    state.report.as_ref().unwrap().reason.clone()
}

fn ready() -> Readiness {
    Readiness::Ready
}

fn not_ready() -> Readiness {
    Readiness::NotReady { since: None }
}

fn route(traffic: &Traffic, session: &str) -> Arc<ChannelFlow> {
    route_at(traffic, endpoint(1), session)
}

fn route_at(traffic: &Traffic, endpoint: ModuleEndpointId, session: &str) -> Arc<ChannelFlow> {
    traffic.track_route(endpoint, BindIdentity::new("harness", session), |signal| {
        ChannelFlow::new(32).with_observations(signal)
    })
}

fn sample(traffic: &Traffic) -> TrafficSample {
    traffic
        .sample(&HashSet::from([endpoint(1)]))
        .remove(&endpoint(1))
        .unwrap_or_default()
}

#[test]
fn not_ready_reports_refusals_and_ends_when_the_module_is_ready() {
    let start = Instant::now();
    let mut state = ModuleHealth {
        refusals: vec![start; 140],
        ..ModuleHealth::default()
    };
    assert!(tick(
        &mut state,
        start,
        120,
        not_ready(),
        TrafficSample::default()
    )
    .is_empty());
    assert_eq!(active(&state), None);
    let transitions = tick(
        &mut state,
        start,
        130,
        not_ready(),
        TrafficSample::default(),
    );
    assert_eq!(transitions.len(), 1);
    assert!(transitions[0].entering);
    assert_eq!(active(&state), Some(Reason::NotReady));
    assert_eq!(
        state.report.as_ref().unwrap().detail.as_deref(),
        Some("not ready for 2 minutes; 140 calls refused")
    );
    let transitions = tick(&mut state, start, 140, ready(), TrafficSample::default());
    assert_eq!(transitions.len(), 1);
    assert!(!transitions[0].entering);
    assert_eq!(active(&state), None);
    assert!(tick(&mut state, start, 150, ready(), TrafficSample::default()).is_empty());
}

#[test]
fn newly_not_ready_starts_a_new_clock_after_ready() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    tick(&mut state, start, 1000, ready(), TrafficSample::default());
    let not_ready = Readiness::NotReady {
        since: Some(start + Duration::from_secs(1001)),
    };
    tick(&mut state, start, 1121, not_ready, TrafficSample::default());
    assert_eq!(active(&state), None);
    tick(&mut state, start, 1130, not_ready, TrafficSample::default());
    assert_eq!(active(&state), Some(Reason::NotReady));
}

#[test]
fn configured_registration_grace_and_latest_readiness_period_are_used() {
    let start = Instant::now();
    let at = |s| start + Duration::from_secs(s);
    let mut state = ModuleHealth {
        refusals: vec![at(100), at(201), at(202)],
        ..ModuleHealth::default()
    };
    let ready_since = Readiness::NotReady {
        since: Some(at(200)),
    };
    let mut check = |seconds| {
        state.evaluate::<false>(
            at(seconds),
            seconds * 1000,
            Some(start),
            ready_since,
            Duration::from_secs(240),
            TrafficSample::default(),
        )
    };
    assert!(check(330).is_empty());
    assert!(check(440).is_empty());
    let changes = check(441);
    assert_eq!(changes.len(), 1);
    assert_eq!(
        changes[0].detail,
        "not ready for 4 minutes; 2 calls refused"
    );
}

#[test]
fn a_ready_dependent_is_not_blamed_for_a_missing_required_provider() {
    use subc_protocol::manifest::{CapabilityDeclarations, CapabilityNeed, CapabilityRequirement};
    let start = Instant::now();
    let registration = RouteRegistration {
        module_id: MODULE.into(),
        capabilities: Some(CapabilityDeclarations {
            requires: vec![CapabilityRequirement {
                capability: "missing-provider/v1".into(),
                need: CapabilityNeed::Required,
            }],
            provides: Vec::new(),
            must_never_reach: Vec::new(),
        }),
        ready: true,
        roles: Vec::new(),
        readiness_changed_at: None,
        state: crate::registry::ChannelState::Active,
        connection_id: ConnectionId::new(1),
    };
    let mut state = ModuleHealth::default();
    assert!(tick(
        &mut state,
        start,
        600,
        declared_readiness(Some(&registration)),
        TrafficSample::default()
    )
    .is_empty());
    assert_eq!(active(&state), None);
}

#[test]
fn call_failures_are_measured_without_marking_health() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    let traffic = Traffic::default();
    let a = route(&traffic, "a");
    for _ in 0..380 {
        a.observe_module_frame(FrameType::Response);
    }
    for _ in 0..20 {
        a.observe_module_frame(FrameType::Error);
    }
    tick(&mut state, start, 10, ready(), sample(&traffic));
    for _ in 0..16 {
        a.observe_module_frame(FrameType::Error);
    }
    let another_route_for_a = route(&traffic, "a");
    for _ in 0..16 {
        another_route_for_a.observe_module_frame(FrameType::Error);
    }
    let b = route(&traffic, "b");
    for _ in 0..7 {
        b.observe_module_frame(FrameType::StreamEnd);
    }
    b.observe_module_frame(FrameType::Push);
    // Several routes from one caller still supply just one distinct identity.
    tick(&mut state, start, 140, ready(), sample(&traffic));
    let counts = state.report.as_ref().unwrap().counts;
    assert_eq!(
        (
            counts.window_replies,
            counts.window_errors,
            counts.distinct_callers
        ),
        (39, 32, 1)
    );
    assert!(!counts.exceeds_threshold);
    let c = route(&traffic, "c");
    for _ in 0..8 {
        c.observe_module_frame(FrameType::Response);
    }
    tick(&mut state, start, 145, ready(), sample(&traffic));
    assert!(!state.report.as_ref().unwrap().counts.exceeds_threshold);
    b.observe_module_frame(FrameType::Error);
    c.observe_module_frame(FrameType::Error);
    // Closing a route between ticks must not discard the module's answers.
    drop(c);
    assert!(tick(&mut state, start, 150, ready(), sample(&traffic)).is_empty());
    let report = state.report.as_ref().unwrap();
    assert_eq!(report.state, ObservedHealthState::Ok);
    let counts = report.counts;
    assert_eq!(
        (
            counts.window_replies,
            counts.window_errors,
            counts.distinct_callers
        ),
        (49, 34, 3)
    );
    assert!((counts.usual_error_share - 20.0 / 400.0).abs() < f64::EPSILON);
    assert!(counts.exceeds_threshold);
    assert!(!counts.enforced);
    tick(&mut state, start, 270, ready(), sample(&traffic));
    let counts = state.report.as_ref().unwrap().counts;
    assert_eq!(
        (
            counts.window_replies,
            counts.window_errors,
            counts.distinct_callers
        ),
        (0, 0, 0)
    );
    assert!(!counts.exceeds_threshold);
    tick(
        &mut state,
        start,
        USUAL_WINDOW.as_secs() + 150,
        ready(),
        sample(&traffic),
    );
    assert_eq!(state.report.as_ref().unwrap().counts.usual_error_share, 0.0);
}

#[test]
fn enforcing_call_failures_would_use_the_same_recovery_timer() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    let counts = TrafficSample {
        replies: 20,
        errors: 20,
        callers: ["a", "b", "c"]
            .map(|session| Arc::new(("harness".into(), session.into())))
            .into(),
        ..TrafficSample::default()
    };
    let mut check = |seconds, sample| {
        state.evaluate::<true>(
            start + Duration::from_secs(seconds),
            seconds * 1000,
            Some(start),
            ready(),
            Duration::ZERO,
            sample,
        )
    };
    check(
        0,
        TrafficSample {
            replies: 60,
            ..TrafficSample::default()
        },
    );
    let changes = check(130, counts);
    assert!(changes[0].entering);
    assert_eq!(changes[0].reason, Reason::CallsFailing);
    assert!(check(250, TrafficSample::default()).is_empty());
    assert!(check(369, TrafficSample::default()).is_empty());
    let changes = check(370, TrafficSample::default());
    assert_eq!(changes[0].reason, Reason::CallsFailing);
    assert!(!changes[0].entering);
}

#[tokio::test(start_paused = true)]
async fn idle_then_five_quick_replies_do_not_trip_silence() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    let traffic = Traffic::default();
    let flow = route(&traffic, "a");
    tokio::time::advance(Duration::from_secs(600)).await;
    for corr in 0..5 {
        flow.acquire_tagged(corr, false).await.unwrap();
    }
    assert!(tick(&mut state, start, 600, ready(), sample(&traffic)).is_empty());
    tokio::time::advance(Duration::from_secs(1)).await;
    for corr in 0..5 {
        flow.observe_module_frame(FrameType::Response);
        flow.release_corr(corr);
    }
    tick(&mut state, start, 601, ready(), sample(&traffic));
    assert_eq!(active(&state), None);
}

#[tokio::test(start_paused = true)]
async fn five_old_long_calls_do_not_trip_without_continuing_ordinary_arrivals() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    let traffic = Traffic::default();
    let flow = route(&traffic, "a");
    for corr in 0..5 {
        flow.acquire_tagged(corr, false).await.unwrap();
    }
    for i in 1..=60 {
        tokio::time::advance(PERIOD).await;
        // Even fresh watch admissions are not continuing ordinary demand.
        if i >= 6 {
            flow.acquire_tagged(99, true).await.unwrap();
            flow.release_corr(99);
        }
        tick(&mut state, start, i * 10, ready(), sample(&traffic));
        assert_eq!(active(&state), None);
    }
}

#[tokio::test(start_paused = true)]
async fn old_credits_do_not_make_up_the_three_needed_after_a_terminal_reply() {
    let start = Instant::now();
    let traffic = Traffic::default();
    let flow = route(&traffic, "rpc");
    for corr in 0..5 {
        flow.acquire_tagged(corr, false).await.unwrap();
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    flow.observe_module_frame(FrameType::Response);
    flow.release_corr(0);
    tokio::time::advance(Duration::from_secs(1)).await;
    flow.acquire_tagged(5, false).await.unwrap();
    tokio::time::advance(Duration::from_secs(60)).await;
    flow.acquire_tagged(6, false).await.unwrap();
    let mut state = ModuleHealth::default();
    assert!(tick(&mut state, start, 62, ready(), sample(&traffic)).is_empty());
    assert_eq!(active(&state), None);
    flow.acquire_tagged(7, false).await.unwrap();
    assert_eq!(
        tick(&mut state, start, 62, ready(), sample(&traffic))[0].reason,
        Reason::NoReplies
    );
}

#[tokio::test(start_paused = true)]
async fn silent_calls_require_new_ordinary_credits_and_clear_with_a_reply() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    let traffic = Traffic::default();
    let flow = route(&traffic, "a");
    let watch = route(&traffic, "watch");
    watch.acquire_tagged(99, true).await.unwrap();
    watch.observe_module_frame(FrameType::Response);
    tokio::time::advance(Duration::from_secs(1)).await;
    for corr in 0..7 {
        flow.acquire_tagged(corr, false).await.unwrap();
        watch.observe_module_frame(FrameType::Push);
        watch.observe_module_frame(FrameType::StreamData);
        if corr < 6 {
            assert!(tick(&mut state, start, 1 + corr * 10, ready(), sample(&traffic)).is_empty());
            tokio::time::advance(PERIOD).await;
        }
    }
    let transitions = tick(&mut state, start, 61, ready(), sample(&traffic));
    assert_eq!(transitions.len(), 1);
    assert!(transitions[0].entering);
    assert_eq!(active(&state), Some(Reason::NoReplies));
    assert_eq!(
        transitions[0].detail,
        "no replies for 1 minute; 7 calls waiting"
    );
    tokio::time::advance(PERIOD).await;
    flow.observe_module_frame(FrameType::Response);
    flow.release_corr(0);
    let transitions = tick(&mut state, start, 71, ready(), sample(&traffic));
    assert_eq!(transitions.len(), 1);
    assert!(!transitions[0].entering);
    assert_eq!(active(&state), None);
}

#[tokio::test(start_paused = true)]
async fn silent_calls_that_were_given_up_clear_after_two_minutes() {
    let start = Instant::now();
    let mut state = ModuleHealth::default();
    let traffic = Traffic::default();
    let flow = route(&traffic, "a");
    // A reply from before the silence says nothing about it.
    flow.observe_module_frame(FrameType::Response);
    tokio::time::advance(Duration::from_secs(1)).await;
    for corr in 0..7 {
        flow.acquire_tagged(corr, false).await.unwrap();
        if corr < 6 {
            assert!(tick(&mut state, start, 1 + corr * 10, ready(), sample(&traffic)).is_empty());
            tokio::time::advance(PERIOD).await;
        }
    }
    assert!(tick(&mut state, start, 61, ready(), sample(&traffic))[0].entering);
    tokio::time::advance(PERIOD).await;
    for corr in 0..7 {
        flow.release_corr(corr);
    }
    assert!(tick(&mut state, start, 71, ready(), sample(&traffic)).is_empty());
    assert!(tick(&mut state, start, 190, ready(), sample(&traffic)).is_empty());
    let transitions = tick(&mut state, start, 191, ready(), sample(&traffic));
    assert_eq!(transitions.len(), 1);
    assert!(!transitions[0].entering);
}

#[test]
fn same_cause_automatic_restarts_form_a_loop_but_operator_restarts_do_not() {
    let start = Instant::now();
    let tracker = Observations::default();
    let at = |seconds| start + Duration::from_secs(seconds);
    tracker.restart(MODULE, Some(RestartCause::ProbeUnresponsive), at(0));
    tracker.restart(MODULE, Some(RestartCause::Crash), at(20));
    tracker.restart(MODULE, None, at(40));
    let mut modules = tracker.modules();
    let state = modules.get_mut(MODULE).unwrap();
    assert!(tick(state, start, 40, ready(), TrafficSample::default()).is_empty());
    assert_eq!(active(state), None);
    drop(modules);
    tracker.restart(MODULE, Some(RestartCause::ProbeUnresponsive), at(240));
    let mut modules = tracker.modules();
    let state = modules.get_mut(MODULE).unwrap();
    let transitions = tick(state, start, 240, ready(), TrafficSample::default());
    assert_eq!(transitions.len(), 1);
    assert!(transitions[0].entering);
    assert_eq!(active(state), Some(Reason::RestartLoop));
    assert_eq!(
        transitions[0].detail,
        "restarted 2 times in 4 minutes: stopped answering health checks"
    );
    assert!(tick(state, start, 910, ready(), TrafficSample::default()).is_empty());
    assert_eq!(active(state), Some(Reason::RestartLoop));
    assert!(tick(state, start, 1029, ready(), TrafficSample::default()).is_empty());
    let transitions = tick(state, start, 1030, ready(), TrafficSample::default());
    assert_eq!(transitions.len(), 1);
    assert!(!transitions[0].entering);
    assert_eq!(active(state), None);
}

#[test]
fn operator_remediation_clears_active_loop_and_its_restart_history() {
    let start = Instant::now();
    let tracker = Observations::default();
    let at = |seconds| start + Duration::from_secs(seconds);
    for seconds in [1, 20] {
        tracker.restart(MODULE, Some(RestartCause::Crash), at(seconds));
    }
    tick(
        tracker.modules().get_mut(MODULE).unwrap(),
        start,
        21,
        ready(),
        TrafficSample::default(),
    );
    assert_eq!(
        tracker.report(MODULE, 0).unwrap().reason,
        Some(Reason::RestartLoop)
    );
    let cleared = tracker.operator_action(MODULE, 22_000);
    assert_eq!(cleared.len(), 1);
    assert!(!cleared[0].entering);
    assert_eq!(cleared[0].reason, Reason::RestartLoop);
    assert_eq!(tracker.report(MODULE, 0).unwrap().reason, None);
    tracker.restart(MODULE, Some(RestartCause::Crash), at(25));
    assert!(tick(
        tracker.modules().get_mut(MODULE).unwrap(),
        start,
        26,
        ready(),
        TrafficSample::default()
    )
    .is_empty());
    tracker.restart(MODULE, Some(RestartCause::Crash), at(45));
    assert_eq!(
        tick(
            tracker.modules().get_mut(MODULE).unwrap(),
            start,
            46,
            ready(),
            TrafficSample::default()
        )[0]
        .reason,
        Reason::RestartLoop
    );
}

#[cfg(target_os = "linux")]
mod program_replacement {
    use super::*;
    use crate::supervise::{
        ModuleSpec, ModuleState, ModuleStatus, RestartPolicy, SupervisedModule, Supervisor,
    };
    use cortexkit_test_support::ScratchDir;
    use std::fs;

    struct CrashingProgram {
        dir: ScratchDir,
        registry: Arc<Registry>,
        handle: SupervisorHandle,
        module: SupervisedModule,
    }

    impl CrashingProgram {
        fn start(policy: RestartPolicy) -> Self {
            let dir = ScratchDir::new("replace-crashing-program");
            let program = dir.join("program");
            fs::copy("/bin/false", &program).unwrap();
            fs::copy("/bin/sleep", dir.join("replacement")).unwrap();

            let registry = Arc::new(Registry::default());
            let handle = SupervisorHandle::new();
            let supervisor =
                Supervisor::new_for_test(registry.clone(), policy).with_handle(handle.clone());
            let module = supervisor
                .spawn(ModuleSpec {
                    script: None,
                    carry_containment: false,
                    module_id: MODULE.into(),
                    program,
                    args: vec!["60".into()],
                    env: vec![],
                    reserved: false,
                    reserved_prefixes: vec![],
                    protocol: subc_control::ModuleProtocol::None,
                    overlap: Default::default(),
                })
                .unwrap();
            Self {
                dir,
                registry,
                handle,
                module,
            }
        }

        fn exchange(&self) {
            fs::rename(self.dir.join("replacement"), self.dir.join("program")).unwrap();
        }

        // Keep the test task runnable so a paused clock cannot advance the
        // restart deadline while the operating system is still reaping a child.
        async fn wait_for(&self, ready: impl Fn(&ModuleStatus) -> bool) -> ModuleStatus {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let status = self.module.status().unwrap();
                if ready(&status) {
                    return status;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "last status: {status:?}"
                );
                tokio::task::yield_now().await;
            }
        }

        fn tick(&self) {
            self.handle.check_observed_health(
                &Traffic::default(),
                &ForwardingTable::default(),
                &self.registry,
            );
        }

        fn reason(&self, status: &ModuleStatus) -> Option<Reason> {
            self.handle
                .observed_health
                .report(MODULE, status.spawn_generation)
                .unwrap()
                .reason
        }

        fn restarts(&self) -> usize {
            self.handle.observed_health.modules()[MODULE].restarts.len()
        }
    }

    #[tokio::test]
    async fn update_does_not_inherit_the_replaced_programs_crash_loop() {
        let fixture = CrashingProgram::start(RestartPolicy::new(2, Duration::ZERO));
        let failed = fixture
            .wait_for(|status| status.state == ModuleState::Failed)
            .await;
        assert_eq!(failed.restart_count, 2);
        fixture.tick();
        assert_eq!(
            fixture.reason(&failed),
            Some(Reason::RestartLoop),
            "automatic restarts of the same program must count toward a crash loop"
        );

        let module = &fixture.module;
        assert!(
            module
                .stop_for_update(Duration::from_secs(60), None)
                .await
                .unwrap()
                .0
        );
        fixture.exchange();
        assert!(module.set_enabled(true).await.unwrap());
        let running = module.status().unwrap();
        assert_eq!(running.state, ModuleState::Running);
        assert_eq!(running.restart_count, 0);
        assert!(running.spawn_generation > failed.spawn_generation);
        let immediate = fixture.reason(&running);
        fixture.tick();
        let after_tick = fixture.reason(&running);
        module.stop().await.unwrap();

        assert_eq!(immediate, None, "old restart loop at replacement start");
        assert_eq!(after_tick, None, "old restart loop after the next check");
        assert_eq!(
            fixture.restarts(),
            0,
            "old restarts must not count against the replacement"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn operator_enable_clears_old_crashes_but_counts_new_ones() {
        let backoff = Duration::from_secs(1);
        let fixture =
            CrashingProgram::start(RestartPolicy::new(2, backoff).with_max_backoff(backoff));
        let pending = |status: &ModuleStatus| {
            status.state == ModuleState::Restarting
                && lock_snapshot(&fixture.module.inner.snapshot)
                    .unwrap()
                    .respawn_pending
        };
        fixture.wait_for(pending).await;
        tokio::time::advance(backoff).await;
        fixture
            .wait_for(|status| pending(status) && status.restart_count == 1)
            .await;
        tokio::time::advance(backoff).await;
        let failed = fixture
            .wait_for(|status| status.state == ModuleState::Failed)
            .await;
        fixture.tick();
        assert_eq!(fixture.reason(&failed), Some(Reason::RestartLoop));

        assert!(fixture.module.set_enabled(true).await.unwrap());
        let restarted = fixture.wait_for(pending).await;
        fixture.tick();
        assert_eq!(fixture.reason(&restarted), None);
        assert_eq!(fixture.restarts(), 0);

        tokio::time::advance(backoff).await;
        fixture
            .wait_for(|status| pending(status) && status.restart_count == 1)
            .await;
        assert_eq!(fixture.restarts(), 1);
        tokio::time::advance(backoff).await;
        let failed_again = fixture
            .wait_for(|status| status.state == ModuleState::Failed)
            .await;
        fixture.tick();
        assert_eq!(failed_again.restart_count, 2);
        assert_eq!(fixture.restarts(), 2);
        assert_eq!(fixture.reason(&failed_again), Some(Reason::RestartLoop));
    }

    #[tokio::test]
    async fn update_resume_of_the_same_program_preserves_crash_observations() {
        let fixture = CrashingProgram::start(RestartPolicy::new(2, Duration::ZERO));
        let failed = fixture
            .wait_for(|status| status.state == ModuleState::Failed)
            .await;
        fixture.tick();
        assert_eq!(fixture.restarts(), 2);
        assert_eq!(fixture.reason(&failed), Some(Reason::RestartLoop));

        let module = &fixture.module;
        assert!(
            module
                .stop_for_update(Duration::from_secs(60), None)
                .await
                .unwrap()
                .0
        );
        assert!(module.set_enabled(true).await.unwrap());
        let failed_again = fixture
            .wait_for(|status| {
                status.state == ModuleState::Failed
                    && status.spawn_generation > failed.spawn_generation
            })
            .await;
        fixture.tick();
        assert_eq!(
            fixture.restarts(),
            4,
            "resuming did not replace the program"
        );
        assert_eq!(fixture.reason(&failed_again), Some(Reason::RestartLoop));
    }

    #[tokio::test(start_paused = true)]
    async fn automatic_restart_into_a_new_program_does_not_spend_its_budget() {
        let backoff = Duration::from_secs(1);
        let fixture =
            CrashingProgram::start(RestartPolicy::new(2, backoff).with_max_backoff(backoff));
        let pending = |status: &ModuleStatus| {
            status.state == ModuleState::Restarting
                && lock_snapshot(&fixture.module.inner.snapshot)
                    .unwrap()
                    .respawn_pending
        };
        fixture.wait_for(pending).await;
        tokio::time::advance(backoff).await;
        fixture
            .wait_for(|status| pending(status) && status.restart_count == 1)
            .await;
        assert_eq!(fixture.restarts(), 1);

        fixture.exchange();
        tokio::time::advance(backoff).await;
        let running = fixture
            .wait_for(|status| status.state == ModuleState::Running)
            .await;
        fixture.module.stop().await.unwrap();

        assert_eq!(running.restart_count, 0);
        assert_eq!(running.lifetime_restarts, 2);
        assert_eq!(
            fixture.restarts(),
            0,
            "the cause belongs to the old program"
        );
    }
}

#[test]
fn a_restart_pair_at_the_edge_of_the_window_is_not_lost_between_ticks() {
    let start = Instant::now();
    let tracker = Observations::default();
    let at = |seconds| start + Duration::from_secs(seconds);
    tracker.restart(MODULE, Some(RestartCause::Crash), at(1));
    tracker.restart(MODULE, Some(RestartCause::Crash), at(900));
    let mut modules = tracker.modules();
    let state = modules.get_mut(MODULE).unwrap();
    let changes = tick(state, start, 910, ready(), TrafficSample::default());
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].reason, Reason::RestartLoop);
    assert!(changes[0].entering);
}

#[tokio::test(start_paused = true)]
async fn replacement_clears_process_failures_and_recent_counts_but_keeps_baseline() {
    let start = Instant::now();
    let tracker = Observations::default();
    tracker.start_process(MODULE, 1, start, start, 10_000, false);
    let traffic = Traffic::default();
    let flow = route(&traffic, "old process");
    for _ in 0..4 {
        flow.observe_module_frame(FrameType::Error);
    }
    for _ in 0..16 {
        flow.observe_module_frame(FrameType::Response);
    }
    tick(
        tracker.modules().get_mut(MODULE).unwrap(),
        start,
        0,
        not_ready(),
        sample(&traffic),
    );
    tokio::time::advance(Duration::from_secs(100)).await;
    flow.observe_module_frame(FrameType::Error);
    tick(
        tracker.modules().get_mut(MODULE).unwrap(),
        start,
        100,
        not_ready(),
        sample(&traffic),
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    for corr in 0..5 {
        flow.acquire_tagged(corr, false).await.unwrap();
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    flow.acquire_tagged(5, false).await.unwrap();
    let changes = tick(
        tracker.modules().get_mut(MODULE).unwrap(),
        start,
        190,
        not_ready(),
        sample(&traffic),
    );
    assert_eq!(
        changes
            .iter()
            .map(|change| &change.reason)
            .collect::<Vec<_>>(),
        [&Reason::NotReady, &Reason::NoReplies]
    );
    let before = tracker.report(MODULE, 1).unwrap();
    assert_eq!(before.counts.window_replies, 1);
    assert_eq!(before.counts.usual_error_share, 0.2);
    let now = Instant::now();
    let changes = tracker.start_process(MODULE, 2, now, now, 200_000, false);
    assert!(changes.iter().all(|change| !change.entering));
    assert_eq!(
        changes
            .iter()
            .map(|change| &change.reason)
            .collect::<Vec<_>>(),
        [&Reason::NotReady, &Reason::NoReplies]
    );
    assert!(tracker.report(MODULE, 1).is_none());
    let after = tracker.report(MODULE, 2).unwrap();
    assert_eq!(after.state, ObservedHealthState::Ok);
    assert_eq!(after.counts.window_replies, 0);
    assert_eq!(after.counts.usual_error_share, 0.2);
    assert_eq!(after.since_ms, 200_000);
}

#[tokio::test(start_paused = true)]
async fn closing_a_route_between_flow_reads_discards_the_mixed_tick() {
    let start = Instant::now();
    let traffic = Traffic::default();
    let a = route(&traffic, "a");
    let b = route(&traffic, "b");
    for corr in 0..3 {
        a.acquire_tagged(corr, false).await.unwrap();
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    let mut first = true;
    let mut samples = traffic.sample_with(&HashSet::from([endpoint(1)]), || {
        if std::mem::take(&mut first) {
            a.close();
            let mut add = std::pin::pin!(async {
                for corr in 0..3 {
                    b.acquire_tagged(corr, false).await.unwrap();
                }
            });
            assert!(add
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_ready());
        }
    });
    let mixed = samples.remove(&endpoint(1)).unwrap();
    let silence = mixed.silence.as_ref().unwrap();
    assert_eq!(silence.waiting.in_flight, 6);
    assert!(!silence.valid());
    let mut state = ModuleHealth::default();
    assert!(tick(&mut state, start, 60, ready(), mixed).is_empty());
    assert_eq!(active(&state), None);
}

#[tokio::test(start_paused = true)]
async fn superseded_route_replies_do_not_count_as_progress_for_the_active_endpoint() {
    let start = Instant::now();
    let traffic = Traffic::default();
    let old = route_at(&traffic, endpoint(1), "old");
    let new = route_at(&traffic, endpoint(2), "new");
    for corr in 0..5 {
        new.acquire_tagged(corr, false).await.unwrap();
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    new.acquire_tagged(5, false).await.unwrap();
    old.observe_module_frame(FrameType::Error);
    let mut all = traffic.sample(&HashSet::from([endpoint(2)]));
    assert_eq!(all.remove(&endpoint(1)).unwrap().errors, 1);
    let mut state = ModuleHealth::default();
    tick(
        &mut state,
        start,
        60,
        ready(),
        all.remove(&endpoint(2)).unwrap(),
    );
    assert_eq!(active(&state), Some(Reason::NoReplies));
    assert_eq!(state.report.as_ref().unwrap().counts.window_errors, 0);
}
