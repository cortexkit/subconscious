//! Settings protection on a computer with as many modules as a full CortexKit
//! has: what the owner of the settings does when nothing changes, how often a
//! module has to try to start, and what a module gets that has no other
//! approved settings than the ones it failed with.

use super::*;
use crate::config_store::Versions;
use crate::router::test_log::{captured_logs, log_capture};
use crate::supervise::{ModuleState, RestartPolicy, SupervisedModule, Supervisor};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;

const MODULES: usize = 25;
/// Settings of each module. With 25 modules the store gets as large as on a
/// computer in use, several megabytes.
const SETTINGS: usize = 60;
const FIRST_CONNECTION: u64 = 100;

struct Many {
    rig: Rig,
    owner: Arc<RuntimeOwner>,
    modules: Vec<String>,
}

fn declaration(rig: &Rig, module: &str) -> ConfigDeclareRequest {
    declaration_of(rig, module, SETTINGS)
}

fn declaration_of(rig: &Rig, module: &str, settings: usize) -> ConfigDeclareRequest {
    let properties: serde_json::Map<_, _> = (0..settings)
        .map(|n| {
            (
                format!("setting_{n}"),
                json!({"type": "integer", "default": n,
                    "description": format!("Setting {n}. {}", "What it does and when to change it. ".repeat(6))}),
            )
        })
        .collect();
    ConfigDeclareRequest::new(
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
            "unevaluatedProperties": false, "x-ck-layers": ["user"], "x-ck-apply": "live",
            "properties": properties,
        }),
        rig.path
            .join(format!("cortexkit/{module}.jsonc"))
            .to_string_lossy(),
        vec![],
    )
}

impl Many {
    /// Protection is on. No module has had its settings yet.
    fn stamped(mode: &'static str) -> Self {
        let many = Self::unstamped(mode);
        many.declare(&many.owner);
        many.rig.stamp(&many.owner);
        many
    }

    fn unstamped(mode: &'static str) -> Self {
        let rig = Rig::new();
        rig.write_native_program(mode);
        let modules: Vec<_> = (0..MODULES).map(|n| format!("m{n:02}")).collect();
        let entries: serde_json::Map<_, _> = modules
            .iter()
            .map(|module| {
                let spec = supervised_spec(&rig, module);
                (
                    module.clone(),
                    json!({"program": spec.program, "args": spec.args,
                        "env": spec.env.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
                        "protocol": "subc", "registration_channel": true, "overlap": "safe"}),
                )
            })
            .collect();
        std::fs::write(
            rig.path.join("subc.jsonc"),
            serde_json::to_vec(&json!({"version": 1, "modules": entries})).unwrap(),
        )
        .unwrap();
        let owner = Arc::new(rig.owner("many-modules").enable_project_settings());
        Self {
            rig,
            owner,
            modules,
        }
    }

    fn connection(&self, index: usize) -> ConnectionId {
        ConnectionId::new(FIRST_CONNECTION + index as u64)
    }

    fn declare(&self, owner: &RuntimeOwner) {
        for (index, module) in self.modules.iter().enumerate() {
            owner
                .declare(
                    self.connection(index),
                    module,
                    declaration(&self.rig, module),
                    true,
                )
                .unwrap();
        }
    }

    /// Every module takes its settings, except those in `not`.
    fn deliver(&self, not: &[&str]) {
        for (index, module) in self.modules.iter().enumerate() {
            self.deliver_one(index, not.contains(&module.as_str()));
        }
    }

    fn deliver_one(&self, index: usize, refused: bool) {
        let (connection, module) = (self.connection(index), &self.modules[index]);
        let reply = self
            .owner
            .module_get(connection, module, ConfigGetRequest::new())
            .unwrap();
        self.owner
            .module_view_delivered(
                connection,
                module,
                &reply,
                tokio::time::Instant::now(),
                true,
            )
            .unwrap();
        let view = reply.pending.unwrap();
        let result = if refused {
            ConfigApplyResult::Nack
        } else {
            ConfigApplyResult::Ack
        };
        self.owner
            .module_applied(
                connection,
                module,
                ConfigAppliedRequest::new(
                    view.generation,
                    view.attempt.unwrap(),
                    result,
                    vec!["not today".into()],
                ),
            )
            .unwrap();
    }

    /// The service as its next start finds everything.
    fn restarted(&mut self) {
        let next = self.rig.owner("the-next-start").enable_project_settings();
        self.owner = Arc::new(next);
    }

    fn supervisor(&self) -> (Supervisor, Arc<crate::ControlHandler>) {
        let handle = crate::supervise::SupervisorHandle::new();
        handle.capture_registration_channels_for_test();
        let registry = Arc::new(crate::Registry::default());
        let supervisor = Supervisor::new_for_test(
            registry.clone(),
            RestartPolicy {
                max_restarts: 3,
                backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
                window: Duration::from_secs(60),
            },
        )
        .with_handle(handle.clone())
        .with_config_runtime(self.owner.clone())
        .with_drain_timeout(Duration::from_millis(20));
        let handler = Arc::new(
            crate::ControlHandler::new(registry)
                .with_supervisor(handle)
                .with_supervisor_rescan(supervisor.clone(), self.rig.path.join("subc.jsonc"), None)
                .with_config_runtime(self.owner.clone()),
        );
        (supervisor, handler)
    }

    fn versions(&self, module: &str) -> Versions {
        self.owner
            .lock()
            .unwrap()
            .store
            .loaded_admission_state()
            .1
            .user_versions(module)
            .unwrap()
            .clone()
    }

    fn launches(&self, module: &str) -> usize {
        std::fs::read_to_string(self.rig.path.join(format!("{module}.launches")))
            .map_or(0, |text| text.lines().count())
    }
}

fn approve_plan(owner: &RuntimeOwner, prepared: PreparedPlan, now_ms: u64) -> u64 {
    let plan = owner.finish_plan(prepared, daemon_review).unwrap();
    owner
        .desktop_view_delivered(ConnectionId::new(7), &plan)
        .unwrap();
    let challenge = owner.begin_approval(&plan.digest, &Rig::facts()).unwrap();
    owner
        .finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            now_ms,
        )
        .unwrap()
}

fn approve_change(owner: &RuntimeOwner, now_ms: u64) -> u64 {
    approve_plan(owner, owner.prepare(PlanKind::Change).unwrap(), now_ms)
}

fn no_version(versions: &Versions) -> bool {
    [versions.active, versions.recovery, versions.pending]
        .iter()
        .all(Option::is_none)
}

#[track_caller]
fn publishes_nothing<T>(owner: &RuntimeOwner, what: &str, run: impl FnOnce() -> T) -> T {
    let before = projection_builds(owner);
    let result = run();
    let publishers = owner.publishers.lock().unwrap();
    let new = projection_builds(owner) - before;
    assert_eq!(
        new,
        0,
        "{what} published {new} times without a change, from {:?}",
        &publishers[publishers.len() - new.min(publishers.len())..]
    );
    result
}

/// Each of these runs all the time in a service in peace, most of them once for
/// each module.
#[tokio::test]
async fn config_many_modules_in_peace_publish_nothing() {
    let many = Many::stamped("pid-sleep");
    let owner = &many.owner;
    many.deliver(&[]);
    let (.., approved) = owner.authority_exit_configuration(1).unwrap().unwrap();
    publishes_nothing(owner, "daemon_entry_reconciled", || {
        for module in &many.modules {
            owner.daemon_entry_reconciled(&approved, module).unwrap();
        }
    });
    owner.complete_authority_exit(&approved).unwrap();
    // The first look after an approval may record what it finds.
    let _ = owner.adopt_standard_entries();
    owner.poll_daemon_settings().unwrap();
    owner.poll_store_integrity().unwrap();

    publishes_nothing(owner, "a pass of the coordinator", || {
        owner.check_recovery().unwrap();
        owner.poll_anchor_retry().unwrap();
        owner.take_phone_withdrawals();
        owner.delivery_exits().unwrap();
        owner.pending_config_restarts().unwrap();
        owner.delivery_take_recoveries().unwrap();
        owner.take_admission_transitions().unwrap();
        owner.pending_authority_exit().unwrap();
        owner.authority_exit_retry_generation().unwrap();
    });
    for (index, module) in many.modules.iter().enumerate() {
        let connection = many.connection(index);
        publishes_nothing(owner, "module_get", || {
            owner
                .module_get(connection, module, ConfigGetRequest::new())
                .unwrap()
        });
        publishes_nothing(owner, "a pass over the module", || {
            assert!(owner.delivery_exit_fence(module).unwrap().is_none());
            owner.take_anchor_hint(connection).unwrap();
            owner.take_unstamp_hint(connection).unwrap();
            owner.policy_probe_due(connection).unwrap();
            owner.project_delivery_pass(connection, module).unwrap();
            owner.delivery_window(connection).unwrap();
        });
        publishes_nothing(owner, "a health answer", || {
            owner
                .delivery_readiness_complete(connection, module, 1)
                .unwrap();
            if let Some(probe) = owner.delivery_health_probe(connection, module).unwrap() {
                owner.delivery_health_result(probe, true).unwrap();
            }
        });
        publishes_nothing(owner, "prepare_spawn", || {
            owner
                .prepare_start(&supervised_spec(&many.rig, module), true)
                .unwrap()
        });
    }
    publishes_nothing(owner, "the settings polls", || {
        owner.poll_store_integrity().unwrap();
        owner.poll_daemon_settings().unwrap();
        owner.adopt_standard_entries().unwrap();
        let base = owner.polled_status().unwrap().base_revision;
        owner.set_pending_settings_card_reason(base, None).unwrap();
    });
    let before = projection_builds(owner);
    owner.refresh_project_membership().await.unwrap();
    owner
        .record_project_write_adoptions(Default::default())
        .await
        .unwrap();
    assert_eq!(projection_builds(owner), before, "the project membership");
}

/// A change after all that quiet still reaches every reader at once.
#[test]
fn config_many_modules_a_change_is_published_when_the_owner_is_released() {
    let many = Many::stamped("pid-sleep");
    many.deliver(&[]);
    let before = projection_builds(&many.owner);
    let mut changed = declaration(&many.rig, "m03");
    changed.schema["properties"]["setting_1"]["default"] = json!(77);
    many.owner
        .declare(ConnectionId::new(1), "m03", changed, true)
        .unwrap();
    assert_eq!(projection_builds(&many.owner), before + 1);
    assert!(many
        .owner
        .polled_status()
        .unwrap()
        .declaration_pending
        .contains_key("m03"));
}

/// The polls look at all declarations again and again. They get the same ones
/// until a module declares something else.
#[test]
fn config_many_modules_a_publication_copies_no_unchanged_declaration() {
    let many = Many::unstamped("pid-sleep");
    many.declare(&many.owner);
    let declarations = || {
        let snapshot = many.owner.polled_snapshot().unwrap();
        let view = &snapshot.projection;
        (
            view.config_declarations.clone(),
            view.all_declarations.clone(),
        )
    };
    let (modules, all) = declarations();
    assert_eq!((modules.len(), all.len()), (MODULES, MODULES + 1));
    let copies = || many.owner.declaration_copies.load(SeqCst);
    let (before, copied) = (projection_builds(&many.owner), copies());
    many.owner.lock().unwrap().changed = true;
    assert_eq!(projection_builds(&many.owner), before + 1);
    assert_eq!(copies(), copied, "nothing was declared anew");
    let (modules_after, all_after) = declarations();
    assert!(Arc::ptr_eq(&modules, &modules_after));
    assert!(Arc::ptr_eq(&all, &all_after));

    let mut changed = declaration(&many.rig, "m03");
    changed.schema["properties"]["setting_1"]["default"] = json!(77);
    many.owner
        .declare(ConnectionId::new(1), "m03", changed.clone(), true)
        .unwrap();
    assert_eq!(copies(), copied + MODULES);
    let (modules, all) = declarations();
    assert_eq!(modules["m03"], changed);
    assert_eq!(all["m03"], changed);
}

/// Each wait for the owner takes a thread of its own.
#[tokio::test]
async fn config_many_modules_a_poll_takes_the_owner_once() {
    let many = Many::stamped("pid-sleep");
    many.deliver(&[]);
    let guards = || many.owner.owner_guards.load(SeqCst);
    let before = guards();
    many.owner.take_config_hints(many.connection(0)).unwrap();
    assert_eq!(guards(), before + 1, "a module's hints");
    let before = guards();
    many.owner.pending_settings_fingerprints().await.unwrap();
    assert_eq!(guards(), before + 1, "the look at the settings files");
}

/// Every generation holds the approved inputs of all modules. Copies in memory
/// would be parsed one by one at each publication.
#[test]
fn config_many_modules_generations_share_the_approved_inputs() {
    let mut many = Many::stamped("pid-sleep");
    many.deliver(&[]);
    many.restarted();
    let state = many.owner.lock().unwrap();
    let body = state.store.loaded_admission_state().1;
    assert!(body.generations[&1].configuration.shares(&body.approved));
    assert!(body.observed.as_ref().unwrap().shares(&body.approved));
}

/// Load as the delivery of settings and a person's look at them make it.
fn keep_busy(many: &Many, stop: &Arc<AtomicBool>) -> Vec<std::thread::JoinHandle<()>> {
    (0..4)
        .map(|worker| {
            let (owner, stop) = (many.owner.clone(), stop.clone());
            let modules = many.modules.clone();
            std::thread::spawn(move || {
                let mut round = worker;
                while !stop.load(SeqCst) {
                    let index = round % modules.len();
                    let connection = ConnectionId::new(FIRST_CONNECTION + index as u64);
                    let _ = owner.module_get(connection, &modules[index], ConfigGetRequest::new());
                    let _ = owner.project_delivery_pass(connection, &modules[index]);
                    // Publishes, and holds the owner for as long as that takes.
                    owner.lock().unwrap().changed = true;
                    round += 1;
                }
            })
        })
        .collect()
}

/// macOS names a process only after its launcher has become the module, which is
/// a moment after the module counts as running.
fn runs(module: &SupervisedModule) -> bool {
    let status = module.status().unwrap();
    status.state == ModuleState::Running && status.pid.is_some()
}

async fn all_run(many: &Many, supervised: &[SupervisedModule]) {
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        while !supervised.iter().all(runs) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "not every module started: {:?}",
        supervised
            .iter()
            .filter(|module| !runs(module))
            .map(|module| (
                module.module_id().to_owned(),
                module.state(),
                many.owner.long_put_off(module.module_id())
            ))
            .collect::<Vec<_>>()
    );
}

async fn cold_start(busy: bool, approving: bool) {
    let mut many = Many::stamped("pid-sleep");
    many.deliver(&[]);
    many.restarted();
    many.declare(&many.owner);
    let (supervisor, _handler) = many.supervisor();
    let stop = Arc::new(AtomicBool::new(false));
    let load = if busy {
        keep_busy(&many, &stop)
    } else {
        Vec::new()
    };
    let approval = approving.then(|| {
        // Setup changes a setting of a module and gets it approved.
        std::fs::write(
            many.rig.path.join("cortexkit/m00.jsonc"),
            br#"{"setting_1": 5}"#,
        )
        .unwrap();
        let owner = many.owner.clone();
        std::thread::spawn(move || approve_change(&owner, 2))
    });
    let mut starts = tokio::task::JoinSet::new();
    for module in &many.modules {
        let (supervisor, spec) = (supervisor.clone(), supervised_spec(&many.rig, module));
        starts.spawn(async move { supervisor.spawn_async(spec).await.unwrap() });
    }
    let supervised = starts.join_all().await;
    all_run(&many, &supervised).await;
    stop.store(true, SeqCst);
    for thread in load {
        thread.join().unwrap();
    }
    if let Some(approval) = approval {
        assert_eq!(approval.join().unwrap(), 2);
    }
    let tries = many.owner.start_tries_for_test();
    // Only an approval changes what a start is compared with, and a start that
    // was under way then has to look once more.
    let allowed = MODULES + if approving { MODULES } else { 2 };
    assert!(
        (MODULES..=allowed).contains(&tries),
        "{tries} tries for {MODULES} modules, put off: {:?}",
        many.owner.put_off_reasons_for_test()
    );
    for module in supervised {
        assert_eq!(module.status().unwrap().restart_count, 0);
        module.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_many_modules_cold_start_needs_one_try_each() {
    cold_start(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_many_modules_cold_start_needs_one_try_each_while_settings_are_delivered() {
    cold_start(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_many_modules_cold_start_ends_while_settings_are_approved() {
    cold_start(true, true).await;
}

async fn start_all(many: &Many, supervisor: &Supervisor) -> Vec<SupervisedModule> {
    let mut supervised = Vec::new();
    for module in &many.modules {
        let mut spec = supervised_spec(&many.rig, module);
        // A part of CortexKit, which a cutover replaces.
        spec.protocol = subc_control::ModuleProtocol::Subc;
        supervised.push(supervisor.spawn_async(spec).await.unwrap());
    }
    all_run(many, &supervised).await;
    supervised
}

/// Protection goes on while every module runs and the owner is busy without a
/// pause. Every process is replaced, and no module has to confirm its settings
/// for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_many_modules_protection_goes_on_under_load_and_every_module_is_replaced() {
    let many = Many::unstamped("pid-sleep");
    many.declare(&many.owner);
    let (supervisor, handler) = many.supervisor();
    let supervised = start_all(&many, &supervisor).await;
    let before: Vec<_> = supervised
        .iter()
        .map(|module| module.status().unwrap().pid.unwrap())
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let load = keep_busy(&many, &stop);
    many.rig.stamp(&many.owner);
    let _worker = WorkerGuard(handler.spawn_config_delivery_worker().unwrap());
    let started = std::time::Instant::now();
    let replaced = tokio::time::timeout(Duration::from_secs(30), async {
        while !supervised.iter().zip(&before).all(|(module, before)| {
            let status = module.status().unwrap();
            status.state == ModuleState::Running && status.pid.is_some_and(|pid| pid != *before)
        }) || many.owner.stamp_channel_cutover_pending()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    println!("every module was replaced after {:?}", started.elapsed());
    stop.store(true, SeqCst);
    for thread in load {
        thread.join().unwrap();
    }
    assert!(
        replaced.is_ok(),
        "{:?}; put off: {:?}",
        supervised
            .iter()
            .map(|module| module.status().unwrap().state)
            .collect::<Vec<_>>(),
        many.owner.put_off_reasons_for_test()
    );
    for module in supervised {
        assert_eq!(module.status().unwrap().restart_count, 0);
        module.stop().await.unwrap();
    }
}

/// What the store holds at each step between the approval and the end of the
/// cutover. A service that starts from it brings up every module.
#[tokio::test]
async fn config_many_modules_a_service_that_ended_during_the_cutover_starts_every_module() {
    for (taken, refused) in [(0, None), (1, None), (12, Some(12)), (MODULES, None)] {
        let mut many = Many::stamped("pid-sleep");
        for index in 0..taken {
            many.deliver_one(index, false);
        }
        if let Some(index) = refused {
            many.deliver_one(index, true);
        }
        many.restarted();
        assert_eq!(
            many.owner
                .lock()
                .unwrap()
                .store
                .select_boot_generation()
                .unwrap(),
            1,
            "{taken} modules had their settings"
        );
        let (supervisor, handler) = many.supervisor();
        let _worker = WorkerGuard(handler.spawn_config_delivery_worker().unwrap());
        for module in start_all(&many, &supervisor).await {
            module.stop().await.unwrap();
        }
    }
}

/// The wait for the owner is limited, and a start that is put off for long says
/// so, once, with the reason.
#[tokio::test(start_paused = true)]
async fn config_many_modules_a_long_put_off_start_says_why_once() {
    let rig = Rig::new();
    let owner = rig.owner("put-off");
    let (logs, _logs_guard) = log_capture(tracing::Level::WARN);
    owner.start_put_off("a", "configuration publication is busy");
    assert_eq!(owner.start_retry_delay("a"), Duration::from_millis(100));
    assert_eq!(owner.long_put_off("a"), None);
    for _ in 0..12 {
        tokio::time::advance(Duration::from_secs(1)).await;
        owner.start_put_off("a", "configuration publication is busy");
    }
    assert_eq!(
        owner.long_put_off("a").as_deref(),
        Some("configuration publication is busy")
    );
    assert_eq!(owner.start_retry_delay("a"), Duration::from_secs(2));
    let text = captured_logs(&logs);
    let said: Vec<_> = text
        .lines()
        .filter(|line| line.contains("still waits for its start"))
        .collect();
    assert_eq!(said.len(), 1, "{text}");
    assert!(said[0].contains("configuration publication is busy"));
    assert!(said[0].contains("module_id=\"a\"") || said[0].contains("module_id=a"));
    owner.start_settled("a");
    assert_eq!(owner.long_put_off("a"), None);
}

/// A module that the service starts and ends again, over and over, has waited since
/// the first time. One that ran for a while begins anew.
#[tokio::test(start_paused = true)]
async fn config_many_modules_a_start_that_is_ended_each_time_says_why() {
    let rig = Rig::new();
    let owner = rig.owner("ended-each-time");
    let (logs, _logs_guard) = log_capture(tracing::Level::WARN);
    let said = || {
        captured_logs(&logs)
            .matches("still waits for its start")
            .count()
    };
    for _ in 0..12 {
        owner.start_put_off("a", "its program can't be checked");
        tokio::time::advance(Duration::from_secs(1)).await;
        owner.start_made("a");
        // While its process is there, nobody says that it waits.
        assert_eq!(owner.long_put_off("a"), None);
    }
    assert_eq!(said(), 1);
    assert_eq!(owner.start_retry_delay("a"), Duration::from_secs(2));
    tokio::time::advance(Duration::from_secs(120)).await;
    owner.start_put_off("a", "its program can't be checked");
    assert_eq!(owner.start_retry_delay("a"), Duration::from_millis(100));
    assert_eq!(owner.long_put_off("a"), None);
}

/// What 0.25.38 left behind: one module failed the only generation there is.
fn left_by_0_25_38(mode: &'static str) -> Many {
    let mut many = Many::stamped(mode);
    many.deliver(&["m18"]);
    assert!(no_version(&many.versions("m18")));
    many.restarted();
    assert!(no_version(&many.versions("m18")));
    {
        let state = many.owner.lock().unwrap();
        let entry = &state.store.loaded_admission_state().1.generations[&1];
        assert_eq!(entry.generation.never_redeliver, ["m18"]);
    }
    many
}

/// A service that finds such a store can start from it, and the module that
/// failed gets the same approved settings again.
#[tokio::test]
async fn config_many_modules_a_store_with_one_failed_module_starts_every_module() {
    let many = left_by_0_25_38("pid-sleep");
    assert_eq!(
        many.owner
            .lock()
            .unwrap()
            .store
            .select_boot_generation()
            .unwrap(),
        1
    );
    let (supervisor, handler) = many.supervisor();
    let _worker = WorkerGuard(handler.spawn_config_delivery_worker().unwrap());
    let mut supervised = Vec::new();
    for module in &many.modules {
        supervised.push(
            supervisor
                .spawn_async(supervised_spec(&many.rig, module))
                .await
                .unwrap(),
        );
    }
    all_run(&many, &supervised).await;
    assert_eq!(many.versions("m18").pending, Some(1));
    many.declare(&many.owner);
    let connection = many.connection(18);
    let reply = many
        .owner
        .module_get(connection, "m18", ConfigGetRequest::new())
        .unwrap();
    many.owner
        .module_view_delivered(connection, "m18", &reply, tokio::time::Instant::now(), true)
        .unwrap();
    let view = reply.pending.unwrap();
    many.owner
        .module_applied(
            connection,
            "m18",
            ConfigAppliedRequest::new(
                view.generation,
                view.attempt.unwrap(),
                ConfigApplyResult::Ack,
                vec![],
            ),
        )
        .unwrap();
    assert_eq!(many.versions("m18").active, Some(1));
    for module in supervised {
        module.stop().await.unwrap();
    }
}

/// The same for the module alone, while the service keeps running.
#[tokio::test]
async fn config_many_modules_a_restart_of_the_failed_module_tries_again() {
    let many = Many::stamped("pid-sleep");
    let (supervisor, _handler) = many.supervisor();
    let module = supervisor
        .spawn_async(supervised_spec(&many.rig, "m18"))
        .await
        .unwrap();
    many.deliver(&["m18"]);
    assert!(no_version(&many.versions("m18")));
    // A program that is stopped before it has begun writes no line.
    wait_for_supervised_stage(&module, "the module started", || many.launches("m18") == 1).await;
    module.restart(Some(20)).await.unwrap();
    wait_for_supervised_stage(&module, "the module started again", || {
        many.launches("m18") == 2
    })
    .await;
    assert_eq!(many.versions("m18").pending, Some(1));
    // Only the module that was started.
    assert_eq!(many.versions("m17").active, Some(1));
    module.stop().await.unwrap();
}

/// A module that never takes them stops after the usual number of tries and is
/// named with the reason.
#[tokio::test]
async fn config_many_modules_a_module_that_always_fails_stops_and_is_named() {
    let many = left_by_0_25_38("exit23");
    let (supervisor, handler) = many.supervisor();
    let _worker = WorkerGuard(handler.spawn_config_delivery_worker().unwrap());
    let module = supervisor
        .spawn_async(supervised_spec(&many.rig, "m18"))
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        while module.state().unwrap() != ModuleState::Failed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(result.is_ok(), "{:?}", module.status());
    let status = module.status().unwrap();
    assert_eq!(status.restart_count, 3, "{status:?}");
    // The last exit is recorded right after the module is given up.
    wait_for_supervised_stage(&module, "the module is named with its reason", || {
        many.owner
            .polled_snapshot()
            .unwrap()
            .stopped_reason("m18")
            .is_some()
    })
    .await;
    let reason = many
        .owner
        .polled_snapshot()
        .unwrap()
        .stopped_reason("m18")
        .unwrap();
    assert_eq!(reason.code, subc_control::stopped_codes::KEEPS_FAILING);
    assert!(
        reason.message.contains("generation 1") && reason.message.contains("it ended before"),
        "{reason:?}"
    );
    // The others have nothing to do with it.
    assert_eq!(
        many.owner.polled_snapshot().unwrap().stopped_reason("m17"),
        None
    );
    module.stop().await.unwrap();
}

/// With an earlier version to fall back to, a failed generation stays failed.
#[tokio::test]
async fn config_many_modules_a_module_with_an_active_version_never_gets_the_failed_one() {
    let (rig, owner, supervisor, _handler) =
        supervised_fixture_with_program(true, false, "pid-sleep");
    // Generation 2 waits. The module refuses it.
    let view = pending(&owner, INCUMBENT);
    assert_eq!(view.generation, 2);
    applied(&owner, INCUMBENT, &view, false).unwrap();
    let module = supervisor
        .spawn_async(supervised_spec(&rig, "a"))
        .await
        .unwrap();
    let state = owner.lock().unwrap();
    let body = state.store.loaded_admission_state().1;
    let versions = body.user_versions("a").unwrap();
    assert_eq!((versions.active, versions.pending), (Some(1), None));
    assert_eq!(body.delivered_again("a"), None);
    assert_eq!(body.generations[&2].generation.never_redeliver, ["a"]);
    drop(state);
    module.stop().await.unwrap();
}

/// A generation that the service itself failed with isn't given to a module
/// either.
#[test]
fn config_many_modules_a_generation_the_service_failed_with_is_not_given_again() {
    let many = left_by_0_25_38("pid-sleep");
    let mut state = many.owner.lock().unwrap();
    let mut body = state.store.body().unwrap().clone();
    assert_eq!(body.delivered_again("m18"), Some(1));
    body.generations
        .get_mut(&1)
        .unwrap()
        .generation
        .never_redeliver
        .push(crate::config_store::DAEMON_MODULE.into());
    assert_eq!(body.delivered_again("m18"), None);
}

/// Releases record their own declarations in generations of their own right
/// after protection goes on. Such a generation holds no settings, so it says
/// nothing about those of a module that isn't connected at that moment.
#[test]
fn config_many_modules_nothing_waits_right_after_protection_went_on() {
    let many = Many::stamped("pid-sleep");
    many.deliver(&[]);
    {
        let mut state = many.owner.lock().unwrap();
        let body = state.store.body().unwrap();
        let (approved, records) = (body.approved.clone(), body.releases.clone());
        let changeset = subc_config::Changeset::new();
        let entry = crate::config_store::HistoryEntry {
            generation: subc_config::Generation::new(
                0,
                subc_config::ApprovalChannel::Release,
                subc_config::raw_digest(b"release declarations"),
                Default::default(),
                changeset,
            ),
            kind: crate::config_store::CommitKind::DeclarationApproval,
            approval_id: "CortexKit release: m05 1.0.0".into(),
            outcome: "approved".into(),
            tuples: Default::default(),
            project_outcomes: Default::default(),
            configuration: approved.clone(),
            delivery: None,
        };
        state
            .store
            .commit_admitted_programs(entry, approved.clone(), approved, "m05", records)
            .unwrap();
    }
    // Nor does status say that a module's approved settings wait for a second review.
    let warnings = many.owner.status().unwrap().warnings;
    assert!(
        !warnings.iter().any(|warning| warning.contains("re-review")),
        "{warnings:?}"
    );
    // The modules that the approval replaces are between two processes.
    for index in [3, 4, 5] {
        many.owner.disconnected(many.connection(index));
    }
    many.owner.check_recovery().unwrap();
    assert_eq!(many.owner.polled_status().unwrap().pending_proposals, 0);
    // A real change of a file still waits.
    std::fs::write(
        many.rig.path.join("cortexkit/m04.jsonc"),
        br#"{"setting_1": 5}"#,
    )
    .unwrap();
    assert_eq!(many.owner.polled_status().unwrap().pending_proposals, 1);
}

/// A module with a settings file that isn't connected at the moment doesn't keep
/// protection from going on again.
#[test]
fn config_many_modules_protection_goes_off_and_on_while_a_module_is_away() {
    let many = Many::stamped("pid-sleep");
    std::fs::write(
        many.rig.path.join("cortexkit/m04.jsonc"),
        br#"{"setting_1": 5}"#,
    )
    .unwrap();
    approve_change(&many.owner, 2);
    many.owner.disconnected(many.connection(4));
    let off = many.owner.prepare(PlanKind::Unstamp).unwrap();
    let generation = approve_plan(&many.owner, off, 3);
    many.owner
        .complete_authority_exit_for_test(generation)
        .unwrap();
    let on = many.owner.prepare(PlanKind::Stamp).unwrap();
    assert_eq!(approve_plan(&many.owner, on, 4), generation + 1);
    assert_eq!(many.owner.polled_status().unwrap().state, "stamped");
}

/// What one publication and one pass over all modules cost. Run with
/// `--ignored --nocapture` in a release build.
#[test]
#[ignore = "a measurement"]
fn config_many_modules_measure() {
    let many = Many::stamped("pid-sleep");
    many.deliver(&[]);
    for round in 2..=17 {
        std::fs::write(
            many.rig.path.join("cortexkit/m00.jsonc"),
            format!(r#"{{"setting_1": {round}}}"#),
        )
        .unwrap();
        approve_change(&many.owner, round);
    }
    let size = std::fs::metadata(many.rig.path.join("store/approved.json"))
        .unwrap()
        .len();
    let time = |what: &str, rounds: u32, run: &mut dyn FnMut()| {
        run();
        let started = std::time::Instant::now();
        for _ in 0..rounds {
            run();
        }
        println!(
            "{what}: {:.3} ms",
            started.elapsed().as_secs_f64() * 1e3 / f64::from(rounds)
        );
    };
    println!("store: {:.1} MB, 17 generations", size as f64 / 1e6);
    time("one publication", 100, &mut || {
        let mut state = many.owner.lock().unwrap();
        state.changed = true;
    });
    time("one pass over 25 modules", 20, &mut || {
        for (index, module) in many.modules.iter().enumerate() {
            let connection = many.connection(index);
            many.owner
                .project_delivery_pass(connection, module)
                .unwrap();
            many.owner
                .module_get(connection, module, ConfigGetRequest::new())
                .unwrap();
        }
    });
}

#[cfg(target_os = "linux")]
fn processor_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let fields: Vec<_> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    // User and system time, in hundredths of a second.
    (fields[11].parse::<f64>().unwrap() + fields[12].parse::<f64>().unwrap()) * 10.0
}

#[cfg(target_os = "linux")]
fn peak_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find(|line| line.starts_with("VmHWM"))
        .unwrap();
    line.split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<f64>()
        .unwrap()
        / 1024.0
}

/// What turning protection on costs, step by step, with 100 settings in each
/// module. Run alone, as the measurement above.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "a measurement"]
fn config_many_modules_measure_turning_on() {
    let many = Many::unstamped("pid-sleep");
    let mut before = processor_ms();
    let mut step = |what: &str| {
        let now = processor_ms();
        println!(
            "{what}: {:.0} ms of processor time, peak {:.0} MB",
            now - before,
            peak_mb()
        );
        before = now;
    };
    for (index, module) in many.modules.iter().enumerate() {
        let declaration = declaration_of(&many.rig, module, 100);
        many.owner
            .declare(many.connection(index), module, declaration, true)
            .unwrap();
    }
    step("declare");
    let owner = &many.owner;
    let prepared = owner.prepare(PlanKind::Stamp).unwrap();
    step("prepare the plan");
    let plan = owner.finish_plan(prepared, daemon_review).unwrap();
    step("finish the plan");
    owner
        .desktop_view_delivered(ConnectionId::new(7), &plan)
        .unwrap();
    step("show the plan");
    let challenge = owner.begin_approval(&plan.digest, &Rig::facts()).unwrap();
    step("begin the approval");
    owner
        .finish_approval(
            challenge.attempt(),
            &Rig::facts(),
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            1,
        )
        .unwrap();
    step("finish the approval");
    many.deliver(&[]);
    step("deliver to every module");
}

/// A start that was put off reads its program again only when the file changed.
/// Within one try every look reads it.
#[test]
fn config_many_modules_a_repeated_start_reads_an_unchanged_program_once() {
    use crate::config_gate::capture::{capture_program_for_start, ProgramReads};
    let rig = Rig::new();
    let program = rig.path.join("program");
    let write = |bytes: &[u8]| {
        std::fs::write(&program, bytes).unwrap();
        // A file that was written just now is read again for safety.
        crate::program_digests::tests::settle(&program);
    };
    write(b"one program");
    let reads = ProgramReads::default();
    let look = || capture_program_for_start(&program, &reads).unwrap().1;
    reads.begin_try();
    let first = look();
    look();
    assert_eq!(reads.fresh_reads(), 2, "each look of the first try reads");
    reads.begin_try();
    assert_eq!(look().value, first.value);
    assert_eq!(reads.fresh_reads(), 2, "the second try knows the file");
    write(b"two program");
    reads.begin_try();
    assert_ne!(look().value, first.value);
    assert_eq!(reads.fresh_reads(), 3, "a changed file is read");
}
