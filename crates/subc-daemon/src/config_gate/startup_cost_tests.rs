use super::*;
use crate::registration_cost::{self, Cost};
use std::time::{Duration, Instant};
use subc_protocol::config::{ConfigAppliedRequest, ConfigApplyResult};

const MODULES: usize = 25;

struct Startup {
    rig: Rig,
    modules: Vec<(crate::supervise::ModuleSpec, ConfigDeclareRequest)>,
}

impl Startup {
    fn new(count: usize) -> Self {
        Self::with_program_sizes(count, 0)
    }

    fn with_program_sizes(count: usize, program_mib_step: u64) -> Self {
        let rig = Rig::new();
        let mut entries = serde_json::Map::new();
        let mut declarations = BTreeMap::new();
        let fixture = cortexkit_test_support::cargo_profile_bin("config-gate-fixture");
        for index in 0..count {
            let module = format!("module-{index:02}");
            let program = rig.path.join(format!("{module}.exe"));
            let copied = std::fs::copy(&fixture, &program).unwrap();
            let length = program_mib_step * (1 + index as u64 % 5) * 1024 * 1024;
            if length > copied {
                // This benchmark does not execute the fixture. The extra bytes
                // exercise the same file reads and hashing as a larger image.
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&program)
                    .unwrap()
                    .set_len(length)
                    .unwrap();
            }
            entries.insert(
                module.clone(),
                json!({"program": program, "protocol": "subc", "registration_channel": true}),
            );
            let properties: serde_json::Map<_, _> = (0..60)
                .map(|setting| {
                    (
                        format!("setting_{setting}"),
                        json!({"type":"integer", "default":setting, "minimum":0,
                            "description":format!("Setting {setting} for {module}. {}",
                                "What it does and when the default should be changed. ".repeat(4))}),
                    )
                })
                .collect();
            let mut declaration = rig.declaration.clone();
            declaration.schema["properties"] = properties.into();
            declaration.user_file = rig
                .path
                .join(format!("cortexkit/{module}.jsonc"))
                .to_string_lossy()
                .into_owned();
            std::fs::write(&declaration.user_file, br#"{"setting_3":31}"#).unwrap();
            declarations.insert(module, declaration);
        }
        let file = rig.path.join("subc.jsonc");
        let text = json!({"version":1,"modules":entries}).to_string();
        std::fs::write(&file, &text).unwrap();
        let configured = crate::daemon_config::parse_with_activity(&text, &file)
            .unwrap()
            .0;
        let modules = configured
            .modules
            .iter()
            .map(|module| {
                (
                    module.module_spec(),
                    declarations.remove(&module.module_id).unwrap(),
                )
            })
            .collect();
        let startup = Self { rig, modules };
        {
            let owner = startup
                .rig
                .owner("stamp-startup-cost")
                .enable_project_settings();
            for (index, (spec, declaration)) in startup.modules.iter().enumerate() {
                owner
                    .declare(
                        connection(index),
                        &spec.module_id,
                        declaration.clone(),
                        true,
                    )
                    .unwrap();
            }
            startup.rig.stamp(&owner);
        }
        startup
    }
}

fn connection(index: usize) -> ConnectionId {
    ConnectionId::new(100 + index as u64)
}

fn measured<T>(name: &str, run: impl FnOnce() -> T) -> (T, Cost) {
    registration_cost::take();
    let started = Instant::now();
    let result = run();
    let cost = registration_cost::take();
    cost.print(name, 1, started.elapsed());
    (result, cost)
}

#[test]
#[ignore = "measures the cost of registering 25 modules after service start"]
fn measure_settings_protection_startup() {
    let _measurement = registration_cost::begin();
    let program_mib_step = std::env::var("SUBC_STARTUP_TEST_PROGRAM_MIB")
        .map_or(0, |value| value.parse::<u64>().unwrap());
    let startup = Startup::with_program_sizes(MODULES, program_mib_step);
    let size = std::fs::metadata(startup.rig.path.join("store/approved.json"))
        .unwrap()
        .len();
    let program_bytes: u64 = startup
        .modules
        .iter()
        .map(|(spec, _)| std::fs::metadata(&spec.program).unwrap().len())
        .sum();
    println!("{MODULES} modules on {}/{}, {size} bytes of approved settings, {program_bytes} program bytes",
        std::env::consts::OS, std::env::consts::ARCH);
    let (owner, _) = measured("open runtime", || {
        startup.rig.owner("startup-cost").enable_project_settings()
    });
    let mut totals: BTreeMap<&str, (usize, Duration, Cost)> = BTreeMap::new();
    register_all(&startup, &owner, |name, before| {
        let (calls, elapsed, total) = totals.entry(name).or_default();
        *calls += 1;
        *elapsed += before.elapsed();
        total.add(registration_cost::take());
    });
    for (name, (count, time, cost)) in totals {
        cost.print(name, count, time);
    }

    let start = std::sync::Barrier::new(MODULES);
    let started = Instant::now();
    let (elapsed, cost) = std::thread::scope(|scope| {
        let threads: Vec<_> = startup
            .modules
            .iter()
            .enumerate()
            .map(|(index, (spec, _))| {
                let (owner, start) = (&owner, &start);
                scope.spawn(move || {
                    let _measurement = registration_cost::begin();
                    start.wait();
                    let before = Instant::now();
                    get_and_receipt(owner, connection(index), &spec.module_id);
                    (before.elapsed(), registration_cost::take())
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .fold(
                (Duration::ZERO, Cost::default()),
                |(elapsed, mut cost), (one, counts)| {
                    cost.add(counts);
                    (elapsed + one, cost)
                },
            )
    });
    println!(
        "simultaneous config.get: {:.2} ms wall",
        started.elapsed().as_secs_f64() * 1e3
    );
    cost.print(
        "simultaneous config.get and receipt (sum)",
        MODULES,
        elapsed,
    );
    measure_uncached_store_sections(&owner);
}

fn measure_uncached_store_sections(owner: &RuntimeOwner) {
    fn measure(name: &str, value: &impl serde::Serialize) {
        let started = Instant::now();
        let bytes = serde_json::to_vec(value).unwrap();
        println!(
            "uncached JSON {name}: {} bytes, {:.2} ms",
            bytes.len(),
            started.elapsed().as_secs_f64() * 1e3
        );
    }
    let body = owner
        .lock()
        .unwrap()
        .store
        .loaded_admission_state()
        .1
        .clone();
    measure("body", &body);
    measure("approved", &body.approved);
    measure("observed", &body.observed);
    if let Some((_, entry)) = body.generations.last_key_value() {
        measure("latest configuration", &entry.configuration);
        measure("latest delivery", &entry.delivery);
        measure("latest changeset", &entry.generation.changeset);
    }
}

fn register_all(
    startup: &Startup,
    owner: &RuntimeOwner,
    mut tally: impl FnMut(&'static str, Instant),
) {
    for (index, (spec, declaration)) in startup.modules.iter().enumerate() {
        let (connection, module) = (connection(index), &spec.module_id);
        let before = Instant::now();
        let admission = owner.prepare_spawn(spec).unwrap();
        owner.check_spawn(module, &admission).unwrap();
        if let Some(launch) = &admission.launch {
            launch.validate_for_spawn().unwrap();
        }
        let spawn = owner
            .delivery_spawned_for_admission_in_slot(
                module,
                &admission,
                tokio::time::Instant::now(),
                Duration::from_secs(60),
                Duration::from_secs(60),
                true,
                None,
            )
            .unwrap()
            .unwrap();
        owner.delivery_child_registered(connection, &spawn).unwrap();
        tally("spawn gate", before);

        let before = Instant::now();
        owner
            .declare(connection, module, declaration.clone(), true)
            .unwrap();
        tally("config.declare", before);

        let before = Instant::now();
        let reply = get_and_receipt(owner, connection, module);
        tally("config.get and receipt", before);

        let pending = reply.pending.unwrap();
        let before = Instant::now();
        owner.ready(connection, module, pending.generation).unwrap();
        tally("readiness", before);

        let before = Instant::now();
        let applied = owner
            .module_applied(
                connection,
                module,
                ConfigAppliedRequest::new(
                    pending.generation,
                    pending.attempt.unwrap(),
                    ConfigApplyResult::Ack,
                    vec![],
                ),
            )
            .unwrap();
        assert_eq!(applied, AppliedDisposition::Active);
        tally("config.applied", before);
    }
}

fn get_and_receipt(
    owner: &RuntimeOwner,
    connection: ConnectionId,
    module: &str,
) -> subc_protocol::config::ConfigGetReply {
    let reply = owner
        .module_get_for_rpc(connection, module, ConfigGetRequest::new())
        .unwrap();
    owner
        .module_view_delivered(
            connection,
            module,
            &reply,
            tokio::time::Instant::now(),
            true,
        )
        .unwrap();
    reply
}

#[test]
fn settings_protection_startup_checks_each_registration_step_only_as_needed() {
    const COUNT: usize = 4;
    let startup = Startup::new(COUNT);
    let owner = startup
        .rig
        .owner("registration-budget")
        .enable_project_settings();
    let _measurement = registration_cost::begin();
    let mut totals: BTreeMap<&str, Cost> = BTreeMap::new();
    registration_cost::take();
    register_all(&startup, &owner, |phase, _| {
        totals
            .entry(phase)
            .or_default()
            .add(registration_cost::take());
    });
    let declare = totals["config.declare"];
    let applied = totals["config.applied"];
    assert_eq!(totals["config.get and receipt"].projections, 0);
    assert_eq!(totals["spawn gate"].projections, 0);
    // Opening the runtime may have read the store already; the first start then needs no read of its own.
    assert!(
        (COUNT - 1..=COUNT).contains(&totals["spawn gate"].store_reads),
        "one full read after the write before it: {}",
        totals["spawn gate"].store_reads
    );
    assert_eq!(
        (
            declare.store_reads,
            totals["config.get and receipt"].store_reads
        ),
        (0, 0),
        "an unchanged store isn't read again"
    );
    assert_eq!(
        declare.schema_digests, COUNT,
        "one schema digest for each declaration"
    );
    assert_eq!(declare.store_writes, 0);
    assert_eq!(
        applied.store_reads, COUNT,
        "all of the store is read before a write"
    );
    assert_eq!(
        applied.store_writes, COUNT,
        "each new acknowledgement really changes the record"
    );
    assert_eq!(applied.encodes, COUNT);
}

#[test]
fn settings_protection_startup_records_a_receipt_without_republishing_views() {
    let startup = Startup::new(1);
    let owner = startup.rig.owner("registration-receipt-projection");
    let (spec, declaration) = &startup.modules[0];
    let connection = connection(0);
    owner
        .declare(connection, &spec.module_id, declaration.clone(), true)
        .unwrap();
    let before = owner
        .projection_builds
        .load(std::sync::atomic::Ordering::SeqCst);
    let reply = get_and_receipt(&owner, connection, &spec.module_id);
    assert_eq!(
        owner.lock().unwrap().delivery.first_view(connection),
        reply.pending.as_ref()
    );
    assert_eq!(
        owner
            .projection_builds
            .load(std::sync::atomic::Ordering::SeqCst),
        before
    );
}

#[tokio::test(start_paused = true)]
async fn settings_protection_startup_reads_an_unchanged_store_again_after_a_while() {
    let startup = Startup::new(1);
    let owner = startup.rig.owner("unchanged-startup-store");
    let _measurement = registration_cost::begin();
    let reads = || {
        registration_cost::take();
        owner
            .lock()
            .unwrap()
            .store_read(crate::config_store::ConfigStore::check)
            .unwrap();
        registration_cost::take().store_reads
    };
    reads();
    assert_eq!(reads(), 0);
    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    assert_eq!((reads(), reads()), (1, 0));
}

#[test]
fn settings_protection_startup_refuses_a_store_changed_after_get() {
    let startup = Startup::new(1);
    let owner = startup.rig.owner("changed-startup-store");
    let (spec, declaration) = &startup.modules[0];
    let connection = connection(0);
    owner
        .declare(connection, &spec.module_id, declaration.clone(), true)
        .unwrap();
    let reply = owner
        .module_get_for_rpc(connection, &spec.module_id, ConfigGetRequest::new())
        .unwrap();
    let path = startup.rig.path.join("store/approved.json");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.push(b' ');
    std::fs::write(&path, bytes).unwrap();
    let error = owner
        .module_view_delivered(
            connection,
            &spec.module_id,
            &reply,
            tokio::time::Instant::now(),
            true,
        )
        .unwrap_err();
    assert_eq!(error.code, "store_tampered");
}

#[test]
fn settings_protection_startup_observes_an_edit_without_serving_unapproved_settings() {
    let startup = Startup::new(1);
    let owner = startup
        .rig
        .owner("changed-startup-settings")
        .enable_project_settings();
    let (spec, declaration) = &startup.modules[0];
    let connection = connection(0);
    let module = &spec.module_id;
    owner
        .declare(connection, module, declaration.clone(), true)
        .unwrap();
    owner
        .lock()
        .unwrap()
        .store
        .record_delivery(
            &crate::config_store::Tuple {
                module: module.clone(),
                project: None,
            },
            1,
            true,
        )
        .unwrap();
    let observed = owner
        .observe_settings(BTreeSet::new(), true)
        .unwrap()
        .unwrap();
    assert!(!observed.files.needs_observation());
    std::fs::write(&declaration.user_file, br#"{"setting_3":150}"#).unwrap();
    assert!(observed.files.needs_observation());
    let active = owner
        .module_get_for_rpc(connection, module, ConfigGetRequest::new())
        .unwrap()
        .active
        .unwrap();
    assert_eq!(
        active.layers[0].bytes.as_deref(),
        Some(br#"{"setting_3":31}"#.as_slice())
    );
}

#[test]
fn settings_protection_startup_refuses_a_changed_program_after_admission() {
    let startup = Startup::new(1);
    let owner = startup.rig.owner("changed-startup-program");
    let (spec, _) = &startup.modules[0];
    let first = owner.prepare_spawn(spec).unwrap();
    first.launch.unwrap().validate_for_spawn().unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&spec.program)
        .unwrap();
    std::io::Write::write_all(&mut file, b"changed program").unwrap();
    drop(file);
    let code = owner.prepare_spawn(spec).err().unwrap().code;
    assert!(
        code == "program_refused" || code == "config_delivery_deferred",
        "{code}"
    );
}
