//! Which changed programs start without an approval, and what a person reads
//! about the others. Each test runs in a process of its own, because the
//! release lists come from the environment's data folder and are signed with a
//! test key.

use super::*;
use crate::config_gate::GateSnapshot;
use crate::program_origin::unstamped::tests::{component, release_test_sandbox, signing_key};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_release_index::{current_target, kept};
use ed25519_dalek::Signer;
use sha2::Digest as _;
use std::path::PathBuf;
use subc_config::ApprovalChannel;
use subc_control::stopped_codes as codes;

/// The module of the rig starts the file `program`, so that is the name our
/// lists know it by.
const BINARY: &str = "program";

struct Computer {
    rig: Rig,
    lists: PathBuf,
    original: Vec<u8>,
}

macro_rules! computer {
    ($test:ident) => {
        match release_test_sandbox(concat!(module_path!(), "::", stringify!($test))) {
            Some(root) => Computer::new(root),
            None => return,
        }
    };
}

// After the macro that it uses.
#[path = "release_batch_tests.rs"]
mod batch;
#[path = "release_batch_measurement.rs"]
mod batch_measurement;
#[path = "program_app_tests.rs"]
mod program_app;
#[path = "program_check_tests.rs"]
mod program_check;
#[path = "program_plan_tests.rs"]
mod program_plan;

impl Computer {
    fn new(sandbox: PathBuf) -> Self {
        let rig = rig();
        let original = std::fs::read(rig.path.join(BINARY)).unwrap();
        let data = if cfg!(windows) {
            "windows-data"
        } else {
            "data"
        };
        Self {
            rig,
            lists: sandbox.join(data).join("cortexkit/release-index"),
            original,
        }
    }

    /// The program file of one release.
    fn program(&self, release: &str) -> Vec<u8> {
        [&self.original[..], b"release ", release.as_bytes()].concat()
    }

    fn install(&self, release: &str) {
        replace_program(&self.rig, &self.program(release));
    }

    fn entry(&self, version: serde_json::Value, release: &str) -> serde_json::Value {
        component(
            version,
            BINARY,
            &format!("{:x}", sha2::Sha256::digest(self.program(release))),
        )
    }

    /// Keep a list made at `made` that names `release` in its own version.
    fn keep(&self, made: u64, release: &str) -> PathBuf {
        self.keep_components(made, json!({"widget": self.entry(json!(release), release)}))
    }

    fn keep_components(&self, made: u64, components: serde_json::Value) -> PathBuf {
        let index = serde_json::to_vec(&json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": made, "components": components,
        }))
        .unwrap();
        let signature = STANDARD.encode(signing_key().sign(&index).to_bytes());
        self.lists
            .join(kept::stage_generation(&self.lists, &index, &signature).unwrap())
    }

    /// Start the installed file, or say why it was refused. What a refused
    /// start says, `ck` shows.
    fn start(&self, owner: &RuntimeOwner) -> std::result::Result<(), subc_control::StoppedReason> {
        match owner.prepare_spawn(&spec(&self.rig)) {
            Ok(admission) => {
                assert_eq!(owner.check_spawn("a", &admission), Ok(()));
                assert!(owner
                    .published
                    .read()
                    .unwrap()
                    .stopped_reason("a")
                    .is_none());
                Ok(())
            }
            Err(error) => {
                assert_eq!(error.code, "program_refused");
                let shown = owner.published.read().unwrap().stopped_reason("a").unwrap();
                assert_eq!(error.detail, shown.message);
                assert!(shown.is_refusal());
                let status = owner.polled_status().unwrap();
                assert_eq!(status.waiting_programs.len(), 1);
                assert_eq!(status.waiting_programs[0].reason, shown);
                Err(shown)
            }
        }
    }

    #[track_caller]
    fn refused(&self, owner: &RuntimeOwner, code: &str, words: &str) {
        let reason = self.start(owner).unwrap_err();
        assert_eq!(reason.code, code, "{reason:?}");
        assert!(reason.message.contains(words), "{reason:?}");
    }
}

fn body(owner: &RuntimeOwner) -> crate::config_store::StoreBody {
    owner.lock().unwrap().store.body().unwrap().clone()
}

#[test]
fn kept_release_admits_with_a_retired_key_but_not_after_compromise() {
    use crate::release_trust;
    use cortexkit_trust::{FileStore, KeyListState, TrustRoot};
    use ed25519_dalek::SigningKey;

    let computer = computer!(kept_release_admits_with_a_retired_key_but_not_after_compromise);
    let install = computer.lists.parent().unwrap();
    std::fs::create_dir_all(install).unwrap();
    let root_signer = SigningKey::from_bytes(&[0x76; 32]);
    let root = TrustRoot {
        key_id: "release-kept-test".into(),
        public_key: root_signer.verifying_key(),
    };
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let unused_signer = SigningKey::from_bytes(&[0x43; 32]);
    let envelope = |seq, state| {
        let entry = |id, key: SigningKey, state| {
            json!({
                "purpose": "release-index", "key_id": id,
                "public_key": hex(key.verifying_key().as_bytes()), "state": state,
            })
        };
        let document = json!({
            "format": "cortexkit-keys/v1", "seq": seq, "issued_at": "2027-01-01T00:00:00Z",
            "keys": [entry("widget-release-test", signing_key(), state), entry("other", unused_signer.clone(), "active")],
        }).to_string();
        let message = [
            b"cortexkit-keys/v1\0".as_slice(),
            &sha2::Sha256::digest(document.as_bytes()),
        ]
        .concat();
        let signature = root_signer.sign(&message);
        let envelope = json!({"key_id": root.key_id, "document": document, "signature": hex(&signature.to_bytes())});
        serde_json::to_vec(&envelope).unwrap()
    };

    let bundled = envelope(1, "active");
    let store = FileStore::new(install, root.clone(), release_trust::LOCK_TIMEOUT).unwrap();
    let mut list = KeyListState::open(root.clone(), store, &[&bundled]).unwrap();
    release_trust::set_test_bundle(root.clone(), bundled);
    computer.install("1.0.0");
    let owner = computer.rig.owner("release-key-rotation");
    computer.rig.stamp(&owner);
    computer.keep(10, "1.1.0");
    computer.keep(20, "1.2.0");

    list.accept(&envelope(2, "retired")).unwrap();
    computer.install("1.1.0");
    computer
        .start(&owner)
        .expect("the kept release still counts after retirement");

    list.accept(&envelope(3, "compromised")).unwrap();
    computer
        .start(&owner)
        .expect("the existing approval still counts");
    computer.install("1.2.0");
    computer.refused(
        &owner,
        codes::RELEASE_LIST_MISSING,
        "Approve it with ck config approve-program a.",
    );
}

#[test]
fn a_listed_release_starts_and_is_recorded_as_one() {
    let computer = computer!(a_listed_release_starts_and_is_recorded_as_one);
    let rig = &computer.rig;
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = rig.owner("release");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    computer.start(&owner).unwrap();
    let before = body(&owner);

    computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    // `ck config status` doesn't count an update that will start by itself.
    let status = owner.polled_status().unwrap();
    assert!(status.waiting_programs.is_empty());
    assert_eq!(status.pending_proposals, 0);
    computer.start(&owner).unwrap();

    let after = body(&owner);
    let entry = &after.generations[&after.last_generation];
    assert_eq!(after.last_generation, before.last_generation + 1);
    assert_eq!(entry.generation.approval_channel, ApprovalChannel::Release);
    assert_eq!(entry.approval_id, "CortexKit release: widget 1.1.0");
    assert!(entry.tuples.is_empty());
    // An update leaves nothing for a person to look at.
    let warnings = owner.status().unwrap().warnings;
    assert!(
        !warnings.iter().any(|warning| warning.contains("re-review")),
        "{warnings:?}"
    );
    // Neither after many more updates, when the history has dropped this one.
    let mut long_after = after.clone();
    long_after.generations.remove(&after.last_generation);
    let module = "a".to_owned();
    for body in [&after, &long_after] {
        assert!(
            !crate::config_gate::reviewed_build::pending(body, [&module])
                .unwrap()
                .is_empty()
        );
        assert!(crate::config_gate::reviewed_build::shown(body, [&module])
            .unwrap()
            .is_empty());
    }
    // A program that a person approved after it is no release.
    long_after.releases.modules.get_mut("a").unwrap().admitted = None;
    assert!(
        crate::config_gate::reviewed_build::shown(&long_after, [&module])
            .unwrap()
            .contains_key("a")
    );
    let settings = |body: &crate::config_store::StoreBody| {
        body.approved
            .iter()
            .filter(|(key, _)| !key.contains("\"program\"") && !key.contains("Program"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(settings(&after), settings(&before));
    assert_eq!(
        serde_json::to_value(&after.versions).unwrap(),
        serde_json::to_value(&before.versions).unwrap(),
        "the settings in force stay as they are"
    );
    assert_eq!(after.min_daemon_version.as_deref(), Some("0.70.0"));

    // It is the approved program from now on, also without any list.
    std::fs::remove_dir_all(&computer.lists).unwrap();
    drop(owner);
    let owner = rig.owner("release-restarted");
    computer.start(&owner).unwrap();
    assert_eq!(body(&owner).last_generation, after.last_generation);
}

#[test]
fn a_file_that_no_list_names_for_this_module_and_computer_needs_approval() {
    let computer = computer!(a_file_that_no_list_names_for_this_module_and_computer_needs_approval);
    computer.install("1.0.0");
    let owner = computer.rig.owner("unlisted");
    computer.rig.stamp(&owner);
    let mut other_name = computer.entry(json!("1.1.0"), "1.1.0");
    let programs = &mut other_name["assets"][current_target().unwrap()];
    *programs = json!({"another-program": programs[BINARY]});
    let mut other_target = computer.entry(json!("1.1.0"), "1.1.0");
    other_target["assets"] =
        json!({"another-computer": other_target["assets"][current_target().unwrap()]});
    let twice = json!({"widget": computer.entry(json!("1.1.0"), "1.1.0"),
        "gadget": computer.entry(json!("1.1.0"), "1.1.0")});
    for (made, case, components) in [
        (
            10,
            "not listed",
            json!({"widget": computer.entry(json!("1.1.0"), "1.0.0")}),
        ),
        (
            20,
            "another module's program",
            json!({"widget": other_name}),
        ),
        (
            30,
            "another kind of computer",
            json!({"widget": other_target}),
        ),
        (40, "listed for two components", twice),
    ] {
        let list = computer.keep_components(made, components);
        computer.install("1.1.0");
        println!("{case}");
        computer.refused(
            &owner,
            codes::NEEDS_APPROVAL,
            "Approve it with ck config approve-program a.",
        );
        std::fs::remove_dir_all(list).unwrap();
    }
    assert_eq!(body(&owner).last_generation, 1, "nothing was approved");
}

#[test]
fn an_older_release_is_refused_also_after_a_restart_or_with_an_older_list() {
    let computer =
        computer!(an_older_release_is_refused_also_after_a_restart_or_with_an_older_list);
    computer.keep(10, "1.0.0");
    let newest = computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    let owner = computer.rig.owner("older");
    computer.rig.stamp(&owner);
    // The service sees the lists while it runs, before anything starts.
    owner.follow_program_files().unwrap();
    assert_eq!(body(&owner).releases.newest_list_ms, 20);

    computer.install("1.0.0");
    computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.1.0");
    drop(owner);
    let owner = computer.rig.owner("older-restarted");
    computer.refused(&owner, codes::OLDER_VERSION, "Run ck upgrade");

    // Only the older list is left, as when somebody puts it back.
    std::fs::remove_dir_all(newest).unwrap();
    computer.refused(&owner, codes::RELEASE_LIST_MISSING, "no current list");
    drop(owner);
    let owner = computer.rig.owner("older-list-restarted");
    computer.refused(&owner, codes::RELEASE_LIST_MISSING, "no current list");
    // A release that only the older list names doesn't pass either.
    computer.install("1.1.0");
    computer.start(&owner).unwrap();
}

#[test]
fn an_update_can_be_undone_once_and_made_again() {
    let computer = computer!(an_update_can_be_undone_once_and_made_again);
    for (made, release) in [(10, "1.0.0"), (20, "1.1.0"), (30, "1.2.0")] {
        computer.keep(made, release);
    }
    computer.install("1.0.0");
    let owner = computer.rig.owner("undo");
    computer.rig.stamp(&owner);
    for release in ["1.0.0", "1.1.0", "1.2.0"] {
        computer.install(release);
        computer.start(&owner).unwrap();
    }
    // Two updates back is too far.
    computer.install("1.0.0");
    computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.2.0");
    // The refusal used nothing up: one update back still works, also when the
    // lists that named that version are gone.
    drop(owner);
    let owner = computer.rig.owner("undo-restarted");
    computer.install("1.1.0");
    computer.start(&owner).unwrap();
    assert!(
        body(&owner).releases.modules["a"].previous.is_none(),
        "the undo used up the one way back"
    );
    let floors = |owner: &RuntimeOwner| body(owner).releases.modules["a"].floors.clone();
    assert_eq!(floors(&owner)["widget"], "1.2.0", "an undo lowers nothing");
    // It isn't a way to go back step by step.
    computer.install("1.0.0");
    computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.2.0");
    // The same update again, and the same undo again.
    for release in ["1.2.0", "1.1.0", "1.2.0"] {
        computer.install(release);
        computer.start(&owner).unwrap();
    }
    assert_eq!(floors(&owner)["widget"], "1.2.0");
}

/// Update, undo, the same update, and the same undo once more.
#[test]
fn the_same_update_and_undo_work_a_second_time() {
    let computer = computer!(the_same_update_and_undo_work_a_second_time);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("second-undo");
    computer.rig.stamp(&owner);
    for (step, release) in ["1.1.0", "1.0.0", "1.1.0", "1.0.0"].into_iter().enumerate() {
        computer.install(release);
        computer.start(&owner).unwrap();
        assert_eq!(body(&owner).last_generation, step as u64 + 2);
    }
}

/// `ck` deletes lists of old versions, and then nothing on disk says any more
/// which version an admitted file was.
#[test]
fn the_newest_admitted_version_counts_after_its_list_is_gone() {
    let computer = computer!(the_newest_admitted_version_counts_after_its_list_is_gone);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("floor");
    computer.rig.stamp(&owner);
    let admitted = computer.keep(20, "1.2.0");
    computer.install("1.2.0");
    computer.start(&owner).unwrap();
    std::fs::remove_dir_all(admitted).unwrap();
    computer.keep(30, "1.1.0");
    computer.install("1.1.0");
    computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.2.0");
}

/// While settings approval is off, any program may run, so what the last
/// update replaced before that says nothing any more.
#[test]
fn turning_settings_approval_off_and_on_ends_the_way_back() {
    let computer = computer!(turning_settings_approval_off_and_on_ends_the_way_back);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("restamp");
    computer.rig.stamp(&owner);
    computer.install("1.1.0");
    computer.start(&owner).unwrap();
    super::super::key_access::unstamp(&computer.rig, &owner);
    computer.rig.stamp(&owner);
    computer.install("1.0.0");
    computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.1.0");
}

/// Reading a module's description runs the program too, but only a start may
/// record a release.
#[test]
fn asking_a_new_release_for_its_manifest_admits_nothing() {
    let computer = computer!(asking_a_new_release_for_its_manifest_admits_nothing);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("probe");
    computer.rig.stamp(&owner);
    computer.install("1.1.0");
    let refused = owner.prepare_manifest_probe(&spec(&computer.rig)).err();
    assert_eq!(refused.unwrap().code, "program_refused");
    assert_eq!(body(&owner).last_generation, 1);
    computer.start(&owner).unwrap();
}

/// An approval can change while a start reads the program file. Then nothing
/// may be recorded on top of the new one.
#[test]
fn a_release_compared_with_an_outdated_approval_isnt_recorded() {
    let computer = computer!(a_release_compared_with_an_outdated_approval_isnt_recorded);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("outdated");
    computer.rig.stamp(&owner);
    let approved = GateSnapshot::from_store(&body(&owner).approved)
        .unwrap()
        .programs("a");
    let outdated = subc_config::raw_digest(b"the approval before");
    let refused = owner.admit_release("a", &outdated, &approved, &approved);
    assert_eq!(refused.err().unwrap().code, "config_delivery_deferred");
    assert_eq!(body(&owner).last_generation, 1);
}

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// We signed one list with a clock a year ahead. Its own release starts, and
/// the lists after it count again.
#[test]
fn a_list_dated_a_year_ahead_doesnt_block_the_lists_after_it() {
    let computer = computer!(a_list_dated_a_year_ahead_doesnt_block_the_lists_after_it);
    let now = now_ms();
    computer.keep(now - 10 * DAY_MS, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("year-ahead");
    computer.rig.stamp(&owner);
    computer.keep(now + 365 * DAY_MS, "1.1.0");
    computer.install("1.1.0");
    computer.start(&owner).unwrap();
    let seen = |owner: &RuntimeOwner| body(owner).releases.newest_list_ms;
    assert_eq!(seen(&owner), now - 10 * DAY_MS);

    computer.keep(now - DAY_MS, "1.2.0");
    computer.install("1.2.0");
    computer.start(&owner).unwrap();
    assert_eq!(seen(&owner), now - DAY_MS);
    drop(owner);
    let owner = computer.rig.owner("year-ahead-restarted");
    // A later list withdraws a version also when the wrong one still names it.
    let mut newest = computer.entry(json!("1.3.0"), "1.3.0");
    newest["min_version"] = json!("1.2.0");
    computer.keep_components(now, json!({"widget": newest}));
    computer.install("1.1.0");
    computer.refused(&owner, codes::WITHDRAWN_VERSION, "withdrew version 1.1.0");
    computer.install("1.3.0");
    computer.start(&owner).unwrap();
    assert_eq!(seen(&owner), now);
}

/// A clock that is wrong by a week makes the list look a week old or a week
/// ahead. The computer still accepts the list it has.
#[test]
fn a_clock_that_is_a_week_wrong_still_accepts_the_list() {
    let computer = computer!(a_clock_that_is_a_week_wrong_still_accepts_the_list);
    let now = now_ms();
    for (case, made, seen_before) in [
        ("the clock is a week ahead", now - 7 * DAY_MS, 0),
        ("the clock is a week behind", now + 7 * DAY_MS, 0),
        (
            "the clock fell back a week after the list was seen",
            now + 7 * DAY_MS,
            now + 7 * DAY_MS,
        ),
    ] {
        println!("{case}");
        let _ = std::fs::remove_dir_all(&computer.lists);
        let _ = std::fs::remove_dir_all(computer.rig.path.join("store"));
        std::fs::create_dir(computer.rig.path.join("store")).unwrap();
        computer.install("1.0.0");
        let owner = computer.rig.owner(case);
        computer.rig.stamp(&owner);
        let old = computer.keep(made - DAY_MS, "0.9.0");
        let list = computer.keep(made, "1.1.0");
        if seen_before != 0 {
            let mut state = owner.lock().unwrap();
            let mut releases = state.store.body().unwrap().releases.clone();
            releases.newest_list_ms = seen_before;
            state.store.record_releases(releases).unwrap();
        }
        computer.install("1.1.0");
        computer.start(&owner).unwrap();
        computer.install("0.9.0");
        computer.refused(&owner, codes::OLDER_VERSION, "already had version 1.1.0");
        if seen_before != 0 {
            // The older list alone still counts as older.
            std::fs::remove_dir_all(list).unwrap();
            computer.refused(&owner, codes::RELEASE_LIST_MISSING, "no current list");
        }
        let _ = old;
    }
}

/// Prints how long admitting one release takes on a computer with many modules
/// and a long history. The owner's lock is held for all of it but reading the
/// lists, and `config.get` waits for that lock.
#[test]
#[ignore = "a measurement; run it with --release --ignored --nocapture"]
fn how_long_one_admission_takes() {
    let computer = computer!(how_long_one_admission_takes);
    drop(computer.rig);
    for (modules, generations) in [(8, 10), (25, 200)] {
        let _ = std::fs::remove_dir_all(&computer.lists);
        let rig = rig();
        measure_admission(
            &Computer {
                rig,
                lists: computer.lists.clone(),
                original: computer.original.clone(),
            },
            modules,
            generations,
        );
    }
}

fn measure_admission(computer: &Computer, module_count: usize, generations: usize) {
    let path = computer.rig.path.join("subc.jsonc");
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for module in 1..module_count {
        document["modules"][format!("m{module}")] = document["modules"]["a"].clone();
    }
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    for made in 1..=5 {
        computer.keep(made, "1.0.0");
    }
    computer.install("1.0.0");
    let owner = computer.rig.owner("measured");
    computer.rig.stamp(&owner);
    {
        let mut state = owner.lock().unwrap();
        while state.store.body().unwrap().generations.len() < generations {
            let body = state.store.body().unwrap();
            let number = body.generations.len();
            let mut entry = body.generations[&1].as_ref().clone();
            entry.kind = crate::config_store::CommitKind::Approved;
            // Each module keeps twenty generations of its own.
            entry.tuples = [crate::config_store::Tuple {
                module: format!("m{}", number % (module_count - 1) + 1),
                project: None,
            }]
            .into();
            let approved = body.approved.clone();
            state
                .store
                .commit_generation(entry, approved.clone(), approved, number as u64)
                .unwrap();
        }
    }
    computer.keep(10, "1.1.0");
    computer.install("1.1.0");
    let modules =
        crate::daemon_config::parse_with_activity(&std::fs::read_to_string(&path).unwrap(), &path)
            .unwrap()
            .0
            .modules;
    let store = std::fs::metadata(computer.rig.path.join("store/approved.json")).unwrap();
    println!(
        "{} modules, {} generations, approved store of {} KB",
        modules.len(),
        body(&owner).generations.len(),
        store.len() / 1024
    );
    let time = |what: &str, run: &mut dyn FnMut()| {
        let started = std::time::Instant::now();
        run();
        println!("{what}: {:.1} ms", started.elapsed().as_secs_f64() * 1000.0);
    };
    for configured in modules.iter().take(5) {
        let spec = configured.module_spec();
        let module = &configured.module_id;
        let (base, approved) = {
            let state = owner.lock().unwrap();
            let snapshot = crate::config_gate::GateSnapshot::from_store(
                &state.store.loaded_admission_state().1.approved,
            )
            .unwrap();
            (
                crate::config_gate::program::approved_base(&snapshot, module),
                snapshot.programs(module),
            )
        };
        let actual = crate::config_gate::program::capture(&spec, &[])
            .unwrap()
            .inputs;
        time("reading the lists, before the lock", &mut || {
            super::super::super::release_rule::kept_lists();
        });
        time("judging a release", &mut || {
            assert_eq!(owner.check_release(module, &approved, &actual), Ok(None));
        });
        time("admitting and recording it", &mut || {
            assert!(owner
                .admit_release(module, &base, &approved, &actual)
                .unwrap()
                .is_ok());
        });
    }
    // What every other change of the approved store costs too: writing it, and
    // deriving what the daemon serves from it.
    time("only writing the approved store", &mut || {
        let mut state = owner.inner.lock().unwrap();
        let mut releases = state.store.body().unwrap().releases.clone();
        releases.newest_list_ms += 1;
        state.store.record_releases(releases).unwrap();
    });
    time("only publishing the views of it", &mut || {
        let mut state = owner.lock().unwrap();
        state.changed = true;
    });
    computer.keep(20, "1.2.0");
    time("noting a new list for every module", &mut || {
        owner.note_releases().unwrap();
    });
}

#[test]
fn an_undo_works_after_the_list_of_the_old_version_is_gone() {
    let computer = computer!(an_undo_works_after_the_list_of_the_old_version_is_gone);
    let old = computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("undo-unlisted");
    computer.rig.stamp(&owner);
    computer.install("1.1.0");
    computer.start(&owner).unwrap();
    std::fs::remove_dir_all(old).unwrap();
    computer.install("1.0.0");
    computer.start(&owner).unwrap();
}

#[test]
fn a_program_that_a_person_replaced_can_come_back_once_too() {
    let computer = computer!(a_program_that_a_person_replaced_can_come_back_once_too);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("approved-replacement");
    computer.rig.stamp(&owner);
    computer.install("self-built");
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
    approve(&computer.rig, &owner, PlanKind::Change);
    computer.start(&owner).unwrap();
    computer.install("1.0.0");
    computer.start(&owner).unwrap();
    // What a person approved was never a release, so it needs them again.
    computer.install("self-built");
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
}

#[test]
fn a_withdrawn_version_is_refused_as_an_update_and_as_an_undo() {
    let computer = computer!(a_withdrawn_version_is_refused_as_an_update_and_as_an_undo);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("withdrawn");
    computer.rig.stamp(&owner);
    let mut newest = computer.entry(json!("1.2.0"), "1.2.0");
    newest["min_version"] = json!("1.2.0");
    computer.keep_components(30, json!({"widget": newest}));
    computer.install("1.1.0");
    computer.refused(&owner, codes::WITHDRAWN_VERSION, "withdrew version 1.1.0");
    computer.install("1.2.0");
    computer.start(&owner).unwrap();
    computer.install("1.0.0");
    computer.refused(&owner, codes::WITHDRAWN_VERSION, "withdrew version 1.0.0");
}

/// Our lists give some components no version. Then only the program that the
/// newest list names counts as not older.
#[test]
fn a_release_without_a_version_passes_only_from_the_newest_list() {
    let computer = computer!(a_release_without_a_version_passes_only_from_the_newest_list);
    let keep = |made, release: &str| {
        computer.keep_components(
            made,
            json!({"widget": computer.entry(serde_json::Value::Null, release)}),
        )
    };
    keep(10, "first");
    keep(20, "second");
    computer.install("second");
    let owner = computer.rig.owner("no-version");
    computer.rig.stamp(&owner);
    keep(30, "third");
    computer.install("third");
    computer.start(&owner).unwrap();
    computer.install("first");
    computer.refused(&owner, codes::OLDER_VERSION, "already had a newer one");
    drop(owner);
    let owner = computer.rig.owner("no-version-restarted");
    computer.refused(&owner, codes::OLDER_VERSION, "already had a newer one");
    computer.install("second");
    computer.start(&owner).unwrap();
    computer.install("first");
    computer.refused(&owner, codes::OLDER_VERSION, "already had a newer one");
}

#[test]
fn without_a_list_the_file_waits_and_starts_once_the_list_is_there() {
    let computer = computer!(without_a_list_the_file_waits_and_starts_once_the_list_is_there);
    computer.install("1.0.0");
    let owner = computer.rig.owner("no-list");
    computer.rig.stamp(&owner);
    computer.install("1.1.0");
    computer.refused(
        &owner,
        codes::RELEASE_LIST_MISSING,
        "Approve it with ck config approve-program a.",
    );
    owner.follow_program_files().unwrap();
    owner.take_admission_transitions().unwrap();
    // A list that somebody changed is no list.
    let forged = computer.keep(10, "1.1.0");
    let index = forged.join("index.json");
    let bytes = std::fs::read_to_string(&index).unwrap();
    std::fs::write(&index, bytes.replace("alpha", "omega")).unwrap();
    owner.follow_program_files().unwrap();
    computer.refused(
        &owner,
        codes::RELEASE_LIST_MISSING,
        "Approve it with ck config approve-program a.",
    );

    computer.keep(20, "1.1.0");
    owner.follow_program_files().unwrap();
    assert!(owner.check_module_hold("a").is_ok());
    assert_eq!(owner.take_admission_transitions().unwrap().1, ["a"]);
}

#[test]
fn changed_arguments_beside_a_genuine_program_stay_unused() {
    let computer = computer!(changed_arguments_beside_a_genuine_program_stay_unused);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("arguments");
    computer.rig.stamp(&owner);
    computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    let path = computer.rig.path.join("subc.jsonc");
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    document["modules"]["a"]["args"] = json!(["600", "--unapproved"]);
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let approved = body(&owner).approved;

    let admission = owner.prepare_spawn(&spec(&computer.rig)).unwrap();
    assert_eq!(admission.launch.unwrap().spec.args, ["600"]);
    let after = body(&owner);
    let changed: Vec<_> = after
        .approved
        .iter()
        .filter(|(key, value)| approved.get(*key) != Some(*value))
        .collect();
    assert_eq!(
        changed.len(),
        1,
        "only the program was recorded: {changed:?}"
    );
    let status = owner.polled_status().unwrap();
    assert_eq!(status.pending_proposals, 1, "the arguments wait");
    assert!(status.waiting_programs.is_empty());

    // Another place for the program is a changed entry, whatever lies there,
    // so here lies a genuine release under its own name.
    computer.install("1.2.0");
    computer.keep(30, "1.2.0");
    let elsewhere = computer.rig.path.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let copy = elsewhere.join(BINARY);
    std::fs::rename(computer.rig.path.join(BINARY), &copy).unwrap();
    std::os::unix::fs::symlink(&copy, computer.rig.path.join(BINARY)).unwrap();
    computer.refused(
        &owner,
        codes::NEEDS_APPROVAL,
        "Approve it with ck config approve-program a.",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_swapped_after_the_check_neither_runs_nor_counts_as_approved() {
    let computer = computer!(a_program_swapped_after_the_check_neither_runs_nor_counts_as_approved);
    computer.keep(10, "1.0.0");
    computer.keep(20, "1.1.0");
    computer.install("1.0.0");
    let owner = Arc::new(computer.rig.owner("swapped"));
    computer.rig.stamp(&owner);
    computer.install("1.1.0");
    let staged = computer.rig.path.join("racing-program");
    let program = computer.rig.path.join(BINARY);
    #[cfg(target_os = "linux")]
    let checked = subc_os::file_identity(&program).unwrap();
    std::fs::copy(&program, &staged).unwrap();
    std::fs::write(&staged, computer.program("swapped in")).unwrap();
    owner.set_spawn_exec_hook_for_test(move || std::fs::rename(staged, program).unwrap());
    let supervisor = Supervisor::new_for_test(
        Arc::new(crate::Registry::default()),
        RestartPolicy::default(),
    )
    .with_config_runtime(owner.clone());
    let module = supervisor.spawn_async(spec(&computer.rig)).await.unwrap();
    // Linux starts the very file that was checked. Elsewhere the program is
    // compared once more after its start, and ends then.
    #[cfg(target_os = "linux")]
    {
        let status = module.status().unwrap();
        assert_eq!(status.state, ModuleState::Running);
        let running = format!("/proc/{}/exe", status.pid.unwrap());
        assert_eq!(
            subc_os::file_identity(std::path::Path::new(&running)),
            Some(checked)
        );
        module.stop().await.unwrap();
    }
    #[cfg(not(target_os = "linux"))]
    {
        tokio::time::timeout(Duration::from_secs(10), async {
            while module.status().unwrap().state != ModuleState::Stopped {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the swapped program must not stay");
        assert!(!module.status().unwrap().process_alive);
        let shown = owner.published.read().unwrap().stopped_reason("a").unwrap();
        assert_eq!(shown.code, codes::PROGRAM_CHANGED, "{shown:?}");
        assert!(shown
            .message
            .contains("changed while the module was starting"));
    }
    // The next start reads the file again, and it is no release.
    computer.refused(
        &owner,
        codes::NEEDS_APPROVAL,
        "Approve it with ck config approve-program a.",
    );
    assert_eq!(body(&owner).last_generation, 2, "only 1.1.0 was recorded");
}

#[test]
fn a_genuine_program_doesnt_start_while_the_approved_store_is_unreadable() {
    let computer = computer!(a_genuine_program_doesnt_start_while_the_approved_store_is_unreadable);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("store");
    computer.rig.stamp(&owner);
    computer.start(&owner).unwrap();
    drop(owner);
    std::fs::write(computer.rig.path.join("store/approved.json"), b"broken").unwrap();
    computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    let owner = computer.rig.owner("store-unreadable");
    assert_eq!(
        owner
            .prepare_spawn(&spec(&computer.rig))
            .err()
            .unwrap()
            .code,
        "config_gated"
    );
    let shown = owner.published.read().unwrap().stopped_reason("a").unwrap();
    assert_eq!(shown.code, codes::STORE_UNREADABLE);
    assert!(shown.message.contains("can't read its approved settings"));
}

/// Later settings and older ones both leave an admitted release in place, and
/// a program that a person approves after it wins.
#[test]
fn an_admitted_release_stays_across_settings_changes() {
    let computer = computer!(an_admitted_release_stays_across_settings_changes);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("settings");
    computer.rig.declare(&owner, 10);
    computer.rig.stamp(&owner);
    computer.keep(20, "1.1.0");
    computer.install("1.1.0");
    computer.start(&owner).unwrap();
    std::fs::write(
        computer.rig.path.join("cortexkit/a.jsonc"),
        br#"{"limit": 7}"#,
    )
    .unwrap();
    approve(&computer.rig, &owner, PlanKind::Change);
    computer.start(&owner).unwrap();
    assert_eq!(body(&owner).last_generation, 3, "no further release");
    computer.install("self-built");
    approve(&computer.rig, &owner, PlanKind::Change);
    computer.start(&owner).unwrap();
}

/// A build with a matching placement record starts on a development daemon.
/// A released daemon has no code for such records.
#[test]
fn a_placed_build_counts_only_on_a_development_daemon() {
    let computer = computer!(a_placed_build_counts_only_on_a_development_daemon);
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("placed");
    computer.rig.stamp(&owner);
    computer.install("self-built");
    let folder = crate::daemon_config::default_data_home().join("cortexkit/run/dev-origin");
    std::fs::create_dir_all(&folder).unwrap();
    let place = |module: &str, build: &str| {
        let sha256 = format!("{:x}", sha2::Sha256::digest(computer.program(build)));
        std::fs::write(
            folder.join("a.json"),
            json!({"schema": 1, "module_id": module, "program_sha256": sha256,
                "published_commit": "a".repeat(40)})
            .to_string(),
        )
        .unwrap();
    };
    place("a", "another build");
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
    place("another-module", "self-built");
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
    place("a", "self-built");
    #[cfg(not(feature = "dev-placement"))]
    computer.refused(&owner, codes::NEEDS_APPROVAL, "isn't a CortexKit release");
    #[cfg(feature = "dev-placement")]
    {
        computer.start(&owner).unwrap();
        let after = body(&owner);
        let entry = &after.generations[&after.last_generation];
        assert_eq!(entry.kind, crate::config_store::CommitKind::Development);
        assert!(entry
            .approval_id
            .starts_with("development placement record"));
        assert_ne!(
            after.approved, entry.configuration,
            "a released daemon that opens this store still wants 1.0.0"
        );
        computer.start(&owner).unwrap();
        assert_eq!(body(&owner).last_generation, after.last_generation);
        assert_eq!(after.releases.modules["a"].admitted, None);
        // A release replaces the placed build.
        computer.keep(20, "1.1.0");
        computer.install("1.1.0");
        computer.start(&owner).unwrap();
        let released = body(&owner);
        assert!(released.generations[&released.last_generation].is_release());
        // The next placed build doesn't make that release look newer than what
        // a person approves in between.
        computer.install("another build");
        place("a", "another build");
        computer.start(&owner).unwrap();
        let placed = body(&owner);
        assert_eq!(placed.last_generation, released.last_generation + 1);
        assert_eq!(
            placed.releases.modules["a"].admitted,
            released.releases.modules["a"].admitted
        );
    }
}

#[path = "release_settings_tests.rs"]
mod settings;
