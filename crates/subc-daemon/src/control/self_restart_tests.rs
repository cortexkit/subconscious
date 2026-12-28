//! `module.restart_self` against real child processes. The module's side of the
//! connection is played by the test, which takes each process's registration
//! channel. Ten minutes pass by moving the paused clock.

use super::super::claims::tests::{request, Net};
use super::*;
use crate::{
    supervise::{
        ModuleOverlap, ModuleSpec, ModuleState, RegistrationSpawn, RestartPolicy, Supervisor,
    },
    Router,
};
use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use subc_control::{ModuleProtocol, TerminalDisposition};
use subc_protocol::session::{
    RESTART_SELF_DECLARATION_CHANGED, RESTART_SELF_OS_PERMISSION_GRANTED,
};

const ID: &str = "asks-itself";
const MINUTE: Duration = Duration::from_secs(60);

struct Fixture {
    handler: Arc<ControlHandler>,
    router: Arc<Router>,
    module: SupervisedModule,
    /// Every connection so far, so that none closes before the daemon ends it.
    peers: Vec<Net>,
    registered: Option<Arc<RegistrationSpawn>>,
}

impl Fixture {
    async fn new(overlap: ModuleOverlap) -> Self {
        let registry = Arc::new(Registry::default());
        let forwarding = Arc::new(ForwardingTable::default());
        let handle = SupervisorHandle::new();
        handle.capture_registration_channels_for_test();
        let supervisor = Supervisor::new_for_test(
            registry.clone(),
            RestartPolicy::new(3, Duration::from_millis(1)),
        )
        .with_handle(handle.clone())
        .with_forwarding(forwarding.clone())
        .with_drain_timeout(Duration::ZERO);
        let module = supervisor
            .spawn_async(ModuleSpec {
                script: None,
                module_id: ID.into(),
                program: crate::config_gate::program::native_fixture_for_test(),
                args: vec!["300".into()],
                env: Vec::new(),
                reserved: false,
                reserved_prefixes: Vec::new(),
                protocol: ModuleProtocol::Subc,
                overlap,
                carry_containment: false,
            })
            .await
            .unwrap();
        let handler =
            Arc::new(ControlHandler::with_forwarding(registry, forwarding).with_supervisor(handle));
        let router = Arc::new(Router::with_control_handler(handler.clone()));
        let mut fixture = Self {
            handler,
            router,
            module,
            peers: Vec::new(),
            registered: None,
        };
        fixture.register(true).await;
        fixture
    }

    /// Say HELLO for the newest process, once it exists.
    async fn register(&mut self, ready: bool) {
        let mut newest = None;
        until("a new process", || {
            newest = self.handler.supervisor.registration_for_test(ID);
            newest.as_ref().is_some_and(|newest| {
                !self
                    .registered
                    .as_ref()
                    .is_some_and(|known| Arc::ptr_eq(known, newest))
            })
        })
        .await;
        let spawn = newest.unwrap();
        spawn.wait_launch().await;
        assert!(spawn.launch_ready(), "{:?}", self.module.status());
        let mut peer = Net::new(self.router.clone()).await;
        let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, 2, Vec::new()).unwrap();
        assert_eq!(peer.call(ping).await.header.ty, FrameType::Pong);
        spawn.bind(peer.connection_id(&self.handler));
        let mut manifest = ModuleManifest::builder(ID, "1.0.0").build();
        manifest.ready = Some(ready);
        let hello = subc_protocol::ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: None,
        };
        let hello = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            3,
            serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap();
        assert_eq!(peer.call(hello).await.header.ty, FrameType::HelloAck);
        self.registered = Some(spawn);
        self.peers.push(peer);
    }

    async fn send(&mut self, body: Value) -> Value {
        let reply = self.peers.last_mut().unwrap().call(request(body)).await;
        serde_json::from_slice(&reply.body).unwrap()
    }

    async fn ask(&mut self, reason: &str) {
        assert_eq!(
            self.send(json!({"op": "module.restart_self", "reason": reason}))
                .await,
            json!({"op": "module.restart_self", "state": "scheduled"})
        );
    }

    fn started(&self) -> u64 {
        self.module.status().unwrap().spawn_generation
    }

    /// Wait until process number `number` runs the module's own program. On macOS its
    /// pid shows only then, and before it, time that a test lets pass ends the launch.
    async fn runs(&self, number: u64) {
        until("the new process", || {
            let status = self.module.status().unwrap();
            status.spawn_generation == number && status.pid.is_some()
        })
        .await;
    }

    /// Wait for the process number `number` and register it.
    async fn restarted(&mut self, number: u64) {
        until("the restart", || self.started() == number).await;
        self.register(true).await;
    }

    /// Give the watching task time to do what it must not do, and check that
    /// the module still runs its process number `number`.
    async fn still(&self, number: u64) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(self.started(), number);
        assert_eq!(self.module.state().unwrap(), ModuleState::Running);
    }

    fn waiting(&self) -> bool {
        self.module.self_restart().current().is_some()
    }

    /// Make `ck upgrade` run in a scratch install until the file is dropped.
    fn run_update(&self, install: &ScratchDir) -> std::fs::File {
        let folder = crate::update_runs::folder(install);
        std::fs::create_dir_all(&folder).unwrap();
        let file = std::fs::File::create(folder.join("20261222T160000Z-4f9a.jsonl")).unwrap();
        subc_os::hold_readable_lock(&file).unwrap();
        self.handler
            .updates
            .read_app_records_in(install.path().to_owned());
        file
    }

    fn last_exit(&self) -> crate::terminal_ring::TerminalRecord {
        self.module.terminal_history().entries.pop().unwrap()
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Let `time` pass at once. The clock runs normally again afterwards, because
/// a paused one would also skip every wait for a socket or a process.
async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_request_is_one_planned_restart_that_leaves_the_crash_budget() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    fixture.module.seed_crash_budget_for_test(2);
    fixture.ask("declaration_changed").await;
    fixture.restarted(2).await;

    let notice = loop {
        let frame = fixture.peers[0].recv().await.expect("the drain notice");
        let body: Value = serde_json::from_slice(&frame.body).unwrap_or_default();
        if body["op"] == "module.draining" {
            break body;
        }
    };
    assert_eq!(notice["reason"], "restart");
    let exit = fixture.last_exit();
    assert_eq!(exit.disposition, TerminalDisposition::Restarting);
    let detail = exit.disposition_detail.unwrap();
    assert!(
        detail.contains(r#"the module asked for this restart: "declaration_changed""#),
        "{detail}"
    );
    let status = fixture.module.status().unwrap();
    assert_eq!(status.state, ModuleState::Running);
    assert_eq!(status.restart_count, 2, "neither spent nor given back");
    assert!(!fixture.waiting());
}

#[tokio::test]
async fn two_requests_during_another_operation_become_one_restart_after_it() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    let operation = fixture
        .handler
        .supervisor
        .lifecycle_operation(None)
        .await
        .unwrap();
    fixture.ask("first").await;
    fixture.ask("second").await;
    fixture.still(1).await;
    drop(operation);
    fixture.restarted(2).await;
    let detail = fixture.last_exit().disposition_detail.unwrap();
    assert!(detail.contains("\"second\""), "{detail}");
    pass(11 * MINUTE).await;
    fixture.still(2).await;
}

#[tokio::test]
async fn a_request_waits_while_an_update_runs() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    let install = ScratchDir::new("self-restart-update");
    let update = fixture.run_update(&install);
    fixture.ask("declaration_changed").await;
    fixture.still(1).await;
    pass(5 * MINUTE).await;
    fixture.still(1).await;
    assert!(fixture.waiting());
    drop(update);
    fixture.restarted(2).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_request_waits_while_a_restart_of_the_service_is_announced() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    let supervisor = fixture.handler.supervisor.clone();
    supervisor.announce_daemon_restart();
    fixture.ask("declaration_changed").await;
    fixture.still(1).await;
    assert!(fixture.waiting());
    supervisor.skip_restart_announcement_time_for_test(2 * MINUTE);
    fixture.restarted(2).await;
}

#[tokio::test]
async fn a_request_waits_until_an_exclusive_module_is_ready() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    let ready = |ready| json!({"op": "catalog.update", "provides": [], "ready": ready});
    fixture.send(ready(false)).await;
    fixture.ask("declaration_changed").await;
    fixture.still(1).await;
    assert!(fixture.waiting());
    fixture.send(ready(true)).await;
    fixture.restarted(2).await;
}

#[tokio::test]
async fn a_persons_stop_forgets_a_waiting_request() {
    for for_update in [false, true] {
        let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
        let install = ScratchDir::new("self-restart-stop");
        let update = fixture.run_update(&install);
        fixture.ask("declaration_changed").await;
        assert!(fixture.waiting());
        if for_update {
            fixture.module.stop_for_update(MINUTE, None).await.unwrap();
        } else {
            fixture.module.set_enabled(false).await.unwrap();
        }
        assert!(!fixture.waiting());
        drop(update);
        pass(MINUTE).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fixture.module.state().unwrap(), ModuleState::Disabled);
        fixture.module.set_enabled(true).await.unwrap();
        fixture.restarted(2).await;
        pass(11 * MINUTE).await;
        fixture.still(2).await;
    }
}

#[tokio::test]
async fn the_ten_minutes_count_across_the_restart() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    fixture.ask("declaration_changed").await;
    fixture.restarted(2).await;
    // The new process asks again: the answer is the same, the restart waits.
    fixture.ask("declaration_changed").await;
    fixture.still(2).await;
    pass(9 * MINUTE).await;
    fixture.still(2).await;
    assert!(fixture.waiting());
    pass(MINUTE).await;
    fixture.restarted(3).await;
    assert!(!fixture.waiting());
}

#[tokio::test]
async fn permission_restarts_have_three_places_in_their_own_rolling_window() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    fixture.ask(RESTART_SELF_DECLARATION_CHANGED).await;
    fixture.restarted(2).await;

    for generation in 3..=5 {
        fixture.ask(RESTART_SELF_OS_PERMISSION_GRANTED).await;
        fixture.restarted(generation).await;
        until("the request's end", || !fixture.waiting()).await;
        if generation < 5 {
            pass(2 * MINUTE).await;
        }
    }

    fixture.ask(RESTART_SELF_OS_PERMISSION_GRANTED).await;
    pass(5 * MINUTE).await;
    fixture.still(5).await;
    assert!(
        fixture.waiting(),
        "the fourth request was scheduled, not refused"
    );
    pass(MINUTE).await;
    fixture.restarted(6).await;
    until("the request's end", || !fixture.waiting()).await;
}

#[tokio::test]
async fn a_shared_restart_waits_for_both_limits_and_records_the_latest_reason() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    fixture.ask(RESTART_SELF_DECLARATION_CHANGED).await;
    fixture.restarted(2).await;

    fixture.ask(RESTART_SELF_DECLARATION_CHANGED).await;
    fixture.ask(RESTART_SELF_OS_PERMISSION_GRANTED).await;
    pass(9 * MINUTE).await;
    fixture.still(2).await;
    assert!(fixture.waiting());
    pass(MINUTE).await;
    fixture.restarted(3).await;
    until("the requests' end", || !fixture.waiting()).await;
    let detail = fixture.last_exit().disposition_detail.unwrap();
    assert!(
        detail.contains(r#"the module asked for this restart: "os_permission_granted""#),
        "{detail}"
    );
    assert!(!detail.contains("declaration_changed"), "{detail}");
    fixture.still(3).await;
}

#[tokio::test]
async fn an_operators_restart_fulfils_a_waiting_request() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    fixture.ask("declaration_changed").await;
    fixture.restarted(2).await;
    fixture.ask("declaration_changed").await;
    fixture.module.restart(Some(0)).await.unwrap();
    fixture.restarted(3).await;
    pass(11 * MINUTE).await;
    until("the request's end", || !fixture.waiting()).await;
    fixture.still(3).await;
}

/// Let the next start of the module fail: its program is missing.
async fn lose_the_program(fixture: &Fixture) {
    let (mut spec, health) = fixture.module.configuration().unwrap();
    spec.program = "/missing/asks-itself".into();
    fixture
        .module
        .update_configuration(spec, health, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_failed_start_after_the_modules_own_request_is_tried_again_later() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    lose_the_program(&fixture).await;
    fixture.ask("declaration_changed").await;
    until("the failed start", || {
        fixture.module.state().unwrap() == ModuleState::Failed
    })
    .await;
    assert!(fixture.module.next_retry_at_ms().unwrap().is_some());
}

#[tokio::test]
async fn a_failed_start_after_a_persons_restart_waits_for_that_person() {
    let fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    lose_the_program(&fixture).await;
    fixture.module.restart(Some(0)).await.unwrap();
    until("the failed start", || {
        fixture.module.state().unwrap() == ModuleState::Failed
    })
    .await;
    assert_eq!(fixture.module.next_retry_at_ms().unwrap(), None);
}

#[tokio::test]
async fn a_module_that_allows_two_instances_is_swapped() {
    let mut fixture = Fixture::new(ModuleOverlap::Safe).await;
    fixture.module.seed_crash_budget_for_test(1);
    fixture.ask("declaration_changed").await;
    fixture.register(true).await;
    until("the cutover", || fixture.started() == 2).await;
    until("the old process's exit", || {
        !fixture.module.terminal_history().entries.is_empty()
    })
    .await;
    let detail = fixture.last_exit().disposition_detail.unwrap();
    assert!(
        detail.contains("blue/green swap") && detail.contains("\"declaration_changed\""),
        "{detail}"
    );
    assert_eq!(fixture.module.status().unwrap().restart_count, 1);
    until("the request's end", || !fixture.waiting()).await;
}

#[tokio::test]
async fn a_failed_swap_keeps_the_old_process_and_counts_for_the_ten_minutes() {
    let mut fixture = Fixture::new(ModuleOverlap::Safe).await;
    let pid = fixture.module.status().unwrap().pid;
    fixture.ask("declaration_changed").await;
    until("the candidate", || {
        fixture
            .handler
            .supervisor
            .registration_for_test(ID)
            .is_some_and(|spawn| spawn.is_candidate())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The candidate never registers.
    pass(2 * MINUTE).await;
    until("the request's end", || !fixture.waiting()).await;
    fixture.still(1).await;
    assert_eq!(fixture.module.status().unwrap().pid, pid);
    fixture.ask("declaration_changed").await;
    let slot = fixture.module.self_restart();
    let due = slot.due(&slot.current().unwrap()).unwrap();
    assert!(due > Instant::now() + 9 * MINUTE);
}

#[tokio::test]
async fn a_malformed_request_changes_nothing() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    for body in [
        json!({"op": "module.restart_self"}),
        json!({"op": "module.restart_self", "reason": "x".repeat(65)}),
        json!({"op": "module.restart_self", "reason": "x", "module_id": "other"}),
    ] {
        let reply = fixture.send(body).await;
        assert_eq!(reply["code"], "invalid_control_body", "{reply}");
    }
    assert!(!fixture.waiting());
    fixture.ask(&"x".repeat(64)).await;
    fixture.restarted(2).await;
}

#[tokio::test]
async fn a_reload_gives_the_new_process_the_modules_own_time_to_register() {
    let mut fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    let module = fixture.module.clone();
    let reload = tokio::spawn(async move { module.reload().await });
    fixture.runs(2).await;
    pass(MINUTE).await;
    fixture.still(2).await;
    assert!(!reload.is_finished());
    fixture.register(true).await;
    reload.await.unwrap().unwrap();
    let status = fixture.module.status().unwrap();
    assert_eq!((status.spawn_generation, status.restart_count), (2, 0));
}

#[tokio::test]
async fn a_reload_does_not_wait_for_a_program_that_never_registers() {
    let supervisor = Supervisor::new_for_test(Arc::default(), RestartPolicy::default())
        .with_forwarding(Arc::default());
    let module = supervisor
        .spawn_async(ModuleSpec {
            script: None,
            module_id: "plain".into(),
            program: crate::config_gate::program::native_fixture_for_test(),
            args: vec!["300".into()],
            env: Vec::new(),
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::None,
            overlap: ModuleOverlap::Exclusive,
            carry_containment: false,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), module.reload())
        .await
        .expect("the reload waits for a registration that never comes")
        .unwrap();
    let status = module.status().unwrap();
    assert_eq!((status.spawn_generation, status.restart_count), (2, 0));
    module.set_enabled(false).await.unwrap();
}

#[tokio::test]
async fn another_module_can_be_started_while_a_reload_waits() {
    let fixture = Fixture::new(ModuleOverlap::Exclusive).await;
    let other = Supervisor::new_for_test(Arc::default(), RestartPolicy::default())
        .with_handle(fixture.handler.supervisor.clone())
        .supervise_configured(
            ModuleSpec {
                script: None,
                module_id: "other".into(),
                program: crate::config_gate::program::native_fixture_for_test(),
                args: vec!["300".into()],
                env: Vec::new(),
                reserved: false,
                reserved_prefixes: Vec::new(),
                protocol: ModuleProtocol::None,
                overlap: ModuleOverlap::Exclusive,
                carry_containment: false,
            },
            false,
        )
        .unwrap();
    let handler = fixture.handler.clone();
    let reload = tokio::spawn(async move {
        let frame = request(json!({"op": "supervisor.reload", "module_id": ID}));
        handler
            .handle_supervisor_reload(frame, ID.into(), Principal::Direct)
            .await
    });
    // The new process never says HELLO.
    fixture.runs(2).await;
    let start =
        request(json!({"op": "supervisor.set_enabled", "module_id": "other", "enabled": true}));
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.handler.handle_supervisor_set_enabled(
            None,
            start,
            "other".into(),
            true,
            Principal::Direct,
        ),
    )
    .await
    .expect("the reload keeps other modules from being started")
    .unwrap();
    assert!(other.status().unwrap().process_alive);
    assert!(!reload.is_finished());

    pass(3 * MINUTE).await;
    let reply = reload.await.unwrap().unwrap().remove(0);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["code"], "reload_failed");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("did not register within 120s"),
        "{body}"
    );
    other.set_enabled(false).await.unwrap();
}

#[test]
fn a_refused_swap_or_restart_is_over_repeated_or_done_plainly() {
    let id = || ID.to_owned();
    let swap = |reason| {
        after_swap(
            ID,
            Err(SuperviseError::SwapRefused {
                module_id: id(),
                reason,
            }),
        )
    };
    assert!(matches!(
        swap(SwapRefusal::AlreadySwapping),
        Step::Wait { .. }
    ));
    for reason in [SwapRefusal::NotRegistered, SwapRefusal::ProtocolNone] {
        assert!(matches!(swap(reason), Step::WithoutSwap));
    }
    let carried = SuperviseError::InvalidSpec {
        reason: "a carried container".into(),
    };
    assert!(matches!(after_swap(ID, Err(carried)), Step::WithoutSwap));
    // With settings approval on, a program that isn't approved doesn't start:
    // the module keeps running and the request waits for the approval.
    let held = SuperviseError::ConfigHeld {
        module_id: id(),
        code: "config_gated".into(),
        detail: "not approved".into(),
    };
    let Step::Wait { at, .. } = after_restart(ID, Err(held)) else {
        panic!("a held start must wait");
    };
    assert!(at > Instant::now() + RECHECK);
    let disabled = SuperviseError::Disabled { module_id: id() };
    assert!(matches!(
        after_restart(ID, Err(disabled)),
        Step::Over { caused: false, .. }
    ));
}
