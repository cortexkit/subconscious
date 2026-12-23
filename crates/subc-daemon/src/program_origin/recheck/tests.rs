use super::*;

use std::fs;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::peer::CallerOrigin;

use crate::{config_gate::runtime::DeliverySpawn, supervise::ModuleSpec};
use unstamped::tests::{component, release_test_sandbox, watch_evidence_reads, write_generation};

const BINARY: &str = "ck-recheck";

fn capture(path: &Path, bytes: &[u8]) -> (CapturedProgram, String) {
    fs::write(path, bytes).unwrap();
    let file = fs::File::open(path).unwrap();
    let identity = subc_os::retained_file_identity(&file).unwrap();
    (
        CapturedProgram::read(path, path, &file, identity).unwrap(),
        format!("{:x}", Sha256::digest(bytes)),
    )
}

fn program_path(sandbox: &Path) -> PathBuf {
    sandbox.join(if cfg!(windows) {
        "ck-recheck.exe"
    } else {
        BINARY
    })
}

fn publish(root: &Path, components: Value) -> PathBuf {
    let (generation, _) = write_generation(root, &components, true);
    kept::swap_current(root, &generation).unwrap();
    generation
}

fn release(version: &str, digest: &str) -> Value {
    json!({"widget": component(json!(version), BINARY, digest)})
}

fn enroll(
    owner: &RuntimeOwner,
    number: u64,
    program: CapturedProgram,
    evidence: Option<unstamped::ReleaseEvidence>,
) -> Arc<SpawnAuthorityRecord> {
    let spawn = SpawnAuthorityRecord::new("incarnation", number, "widget");
    let candidate = evidence.as_ref().map(|_| CallerOrigin::Release);
    spawn.record_unstamped_origin(
        &owner.origin_rechecks,
        Some(program),
        true,
        evidence,
        #[cfg(feature = "dev-placement")]
        None,
        candidate,
    );
    assert!(spawn
        .freeze_declarations(Default::default(), true, Some(false))
        .is_some());
    spawn
}

fn admit(owner: &RuntimeOwner, spawn: &Arc<SpawnAuthorityRecord>) -> DeliverySpawn {
    let spec = ModuleSpec {
        module_id: "widget".into(),
        #[cfg(unix)]
        program: crate::config_gate::program::native_fixture_for_test(),
        #[cfg(windows)]
        program: PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe"),
        script: None,
        args: vec![],
        env: vec![],
        reserved: false,
        reserved_prefixes: vec![],
        protocol: subc_control::ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let admission = owner.prepare_spawn(&spec).unwrap();
    owner
        .delivery_spawned_for_admission_in_slot(
            &spec.module_id,
            &admission,
            Instant::now(),
            Duration::ZERO,
            Duration::ZERO,
            true,
            Some(spawn.clone()),
        )
        .unwrap()
        .unwrap()
}

fn accept_proof(owner: &RuntimeOwner, delivery: &DeliverySpawn) {
    owner.mark_ready(delivery).unwrap();
    owner.publish_unstamped_image_proof(delivery, true);
}

fn pass(owner: &Arc<RuntimeOwner>, root: &Path, trigger: Trigger) {
    owner
        .origin_rechecks
        .pass(&Arc::downgrade(owner), Some(root), trigger);
}

#[tokio::test]
async fn origin_recheck_enrollment_gap_and_pending_proof_never_activate() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::origin_recheck_enrollment_gap_and_pending_proof_never_activate"
    )) else {
        return;
    };
    let (program, digest) = capture(&program_path(&sandbox), b"release");
    let root = sandbox.join("index");
    let original = publish(&root, release("1.0.0", &digest));
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    pass(&owner, &root, Trigger::Poll);
    let evidence = unstamped::derive_release(&root, &program).unwrap();
    let enrolled = enroll(&owner, 1, program.clone(), Some(evidence.clone()));
    let pending = admit(&owner, &enrolled);
    owner.mark_ready(&pending).unwrap();

    publish(&root, json!({}));
    pass(&owner, &root, Trigger::Poll);
    let delayed = enroll(&owner, 2, program.clone(), Some(evidence));
    let other = enroll(&owner, 3, program, None);
    let (records, _) = owner.origin_rechecks.snapshot();
    assert_eq!(records.len(), 2, "other is never enrolled");
    tokio::time::timeout(
        Duration::from_secs(1),
        owner.origin_rechecks.catch_up.notified(),
    )
    .await
    .expect("enrollment must immediately wake the worker");
    pass(&owner, &root, Trigger::Enrollment);
    assert_eq!(
        delayed.mark_status(),
        crate::spawn_authority::MarkStatus::AwaitingAcknowledgement
    );
    let delayed_delivery = admit(&owner, &delayed);
    kept::swap_current(&root, &original).unwrap();
    pass(&owner, &root, Trigger::Poll);
    for (record, delivery) in [
        (&enrolled, pending),
        (&delayed, delayed_delivery),
        (&other, admit(&owner, &other)),
    ] {
        accept_proof(&owner, &delivery);
        let capture = record.capture().unwrap();
        assert_eq!(capture.origin, CallerOrigin::Other);
        assert!(!capture.first_party);
        assert!(capture.approved.entries.is_empty());
        assert_eq!(
            capture.epoch, 0,
            "withdrawal before activation does not close routes"
        );
    }
}

/// A spawn that started without any kept list, with its image proof.
fn waiting(owner: &RuntimeOwner, number: u64, program: CapturedProgram) -> DeliverySpawn {
    let spawn = enroll(owner, number, program, None);
    spawn.await_first_release_list();
    let delivery = admit(owner, &spawn);
    accept_proof(owner, &delivery);
    delivery
}

fn marked(delivery: &DeliverySpawn) -> bool {
    delivery.authority().unwrap().first_party()
}

#[test]
fn first_list_is_compared_once_with_the_launch_hash_of_each_spawn() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::first_list_is_compared_once_with_the_launch_hash_of_each_spawn"
    )) else {
        return;
    };
    let path = program_path(&sandbox);
    let (started, started_digest) = capture(&path, b"started");
    let (replaced, replaced_digest) = capture(&path, b"replaced on disk later");
    let root = sandbox.join("index");
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let old = waiting(&owner, 1, started.clone());
    let newer = waiting(&owner, 2, replaced.clone());
    // The newest spawn has no proof of its image.
    let unproven = enroll(&owner, 3, started.clone(), None);
    unproven.await_first_release_list();
    let unproven = admit(&owner, &unproven);
    owner.mark_ready(&unproven).unwrap();
    owner.publish_unstamped_image_proof(&unproven, false);
    pass(&owner, &root, Trigger::Poll);
    assert!(![&old, &newer, &unproven].into_iter().any(marked));

    let reads = Arc::new(Mutex::new(0));
    let seen = reads.clone();
    watch_evidence_reads(move |_| *seen.lock().unwrap() += 1);
    publish(&root, release("1.0.0", &started_digest));
    pass(&owner, &root, Trigger::Poll);
    assert!(marked(&old), "the hash from its launch decides");
    assert!(!marked(&newer), "a newer spawn takes nothing over");
    assert!(!marked(&unproven));
    assert_eq!(*reads.lock().unwrap(), 1, "one read for all spawns");
    pass(&owner, &root, Trigger::Poll);
    assert_eq!(*reads.lock().unwrap(), 1, "nobody waits any longer");

    // The first list decided about the newer spawn. A later one doesn't.
    publish(&root, release("2.0.0", &replaced_digest));
    pass(&owner, &root, Trigger::Poll);
    assert!(!marked(&newer));
    assert!(owner
        .origin_rechecks
        .enrollment
        .lock()
        .unwrap()
        .awaiting_first_list
        .is_empty());

    // A list that appeared during the proof of the image is compared at once.
    let late = waiting(&owner, 4, replaced);
    pass(&owner, &root, Trigger::Enrollment);
    assert!(marked(&late));
}

#[test]
fn first_list_waits_for_a_readable_one_and_never_revives_a_lowered_spawn() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::first_list_waits_for_a_readable_one_and_never_revives_a_lowered_spawn"
    )) else {
        return;
    };
    let (program, digest) = capture(&program_path(&sandbox), b"release");
    let root = sandbox.join("index");
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let spawn = waiting(&owner, 1, program.clone());
    let lowered = waiting(&owner, 2, program);
    lowered.authority().unwrap().lower(|_, _| ());

    let reads = Arc::new(Mutex::new(0));
    let seen = reads.clone();
    watch_evidence_reads(move |_| *seen.lock().unwrap() += 1);
    let (damaged, _) = write_generation(&root, &release("1.0.0", &digest), false);
    kept::swap_current(&root, &damaged).unwrap();
    for _ in 0..3 {
        pass(&owner, &root, Trigger::Poll);
        assert!(!marked(&spawn));
    }
    assert_eq!(*reads.lock().unwrap(), 1, "a damaged list is read once");

    publish(&root, release("1.0.0", &digest));
    pass(&owner, &root, Trigger::Poll);
    assert!(marked(&spawn));
    assert!(!marked(&lowered));
    assert_eq!(
        lowered.authority().unwrap().capture().unwrap().origin,
        CallerOrigin::Other
    );
}

#[test]
fn first_list_gives_nothing_to_a_spawn_that_is_lowered_while_the_list_is_read() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::first_list_gives_nothing_to_a_spawn_that_is_lowered_while_the_list_is_read"
    )) else {
        return;
    };
    let (program, digest) = capture(&program_path(&sandbox), b"release");
    let root = sandbox.join("index");
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let spawn = waiting(&owner, 1, program);
    let record = spawn.authority().unwrap().clone();
    watch_evidence_reads(move |_| {
        record.lower(|_, _| ());
    });
    publish(&root, release("1.0.0", &digest));
    pass(&owner, &root, Trigger::Poll);
    let after = spawn.authority().unwrap().capture().unwrap();
    assert_eq!(after.origin, CallerOrigin::Other);
    assert!(!after.first_party);
}

fn result(sequence: u64, generation: &str, qualifies: bool) -> RecheckResult<'_> {
    RecheckResult {
        sequence,
        outcome: Outcome::Release {
            generation: Path::new(generation),
            pair_digest: [42; 32],
            qualifies,
        },
    }
}

#[test]
fn origin_recheck_rejects_delayed_reads_but_accepts_later_aba() {
    let mut enrolled = ReadState::new(1);
    let delayed = result(2, "gen-first", false);
    assert!(!enrolled.apply(result(3, "gen-second", true), false));
    assert!(!enrolled.apply(delayed, false));
    let mut derived_from_second = ReadState::new(3);
    assert!(!derived_from_second.apply(result(2, "gen-first", false), false));
    assert!(!derived_from_second.apply(result(3, "gen-second", false), false));
    assert!(enrolled.apply(result(4, "gen-first", false), false));
    assert!(!enrolled.apply(result(5, "gen-second", true), false));
    assert_eq!(enrolled.sequence, 5);
    assert!(enrolled.withdrawn);
    assert!(!derived_from_second.withdrawn);
}

#[test]
fn origin_recheck_transient_error_needs_the_same_failure_at_the_timer() {
    let mut state = ReadState::new(1);
    let denied = ReadError::Transient(io::Error::from(io::ErrorKind::PermissionDenied));
    let busy = ReadError::Transient(io::Error::from(io::ErrorKind::WouldBlock));
    let failure = |sequence, error| RecheckResult {
        sequence,
        outcome: Outcome::Failure(error),
    };
    assert!(!state.apply(failure(2, &denied), false));
    assert!(state.due(0, true, false), "next settings tick can retry");
    assert!(!state.apply(failure(3, &denied), false));
    assert!(
        !state.apply(failure(4, &busy), true),
        "different transient error"
    );
    assert!(!state.apply(result(5, "gen-current", true), false));
    assert!(
        !state.due(0, true, false),
        "a successful read clears the retry"
    );
    assert!(
        !state.apply(failure(6, &busy), true),
        "not persistent after recovery"
    );
    assert!(state.apply(failure(7, &busy), true));
}

#[test]
fn origin_recheck_release_predicate_checks_only_recorded_program_and_current() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::origin_recheck_release_predicate_checks_only_recorded_program_and_current"
    )) else {
        return;
    };
    let path = program_path(&sandbox);
    let (old, old_digest) = capture(&path, b"v1");
    let root = sandbox.join("index");
    let g1 = publish(&root, release("1.0.0", &old_digest));
    let evidence = unstamped::derive_release(&root, &old).unwrap();
    fs::remove_file(&path).unwrap();
    let (new, new_digest) = capture(&path, b"v2");
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let old_spawn = enroll(&owner, 1, old.clone(), Some(evidence.clone()));
    let old_delivery = admit(&owner, &old_spawn);
    accept_proof(&owner, &old_delivery);
    pass(&owner, &root, Trigger::Poll);

    let (staged, _) = write_generation(&root, &json!({}), true);
    pass(&owner, &root, Trigger::Poll);
    assert!(
        old_spawn.first_party(),
        "a staged withdrawal is not current"
    );
    fs::remove_file(path).unwrap();
    let check_owner = owner.clone();
    let current = kept::current_path(&root);
    let prune = Mutex::new(Some(root.join(staged)));
    watch_evidence_reads(move |path| {
        check_owner.assert_origin_read_unlocked_for_test();
        assert_eq!(path, current, "recheck cannot open history");
        if let Some(staged) = prune.lock().unwrap().take() {
            fs::remove_dir_all(staged).unwrap();
        }
    });
    pass(&owner, &root, Trigger::Timer);
    assert!(
        old_spawn.first_party(),
        "neither pruning nor a missing program path lowers the spawn"
    );

    publish(&root, release("2.0.0", &new_digest));
    pass(&owner, &root, Trigger::Poll);
    assert!(
        old_spawn.first_party(),
        "a newer release without a floor admits the older hash"
    );
    let new_evidence = unstamped::derive_release(&root, &new).unwrap();
    let new_spawn = enroll(&owner, 2, new, Some(new_evidence));
    let new_delivery = admit(&owner, &new_spawn);
    accept_proof(&owner, &new_delivery);
    let mut floor = release("2.0.0", &new_digest);
    floor["widget"]["min_version"] = json!("2.0.0");
    publish(&root, floor);
    pass(&owner, &root, Trigger::Poll);
    assert!(!old_spawn.first_party());
    assert_eq!(old_spawn.capture().unwrap().origin, CallerOrigin::Other);
    assert!(
        new_spawn.first_party(),
        "the replacement spawn gets its own predicate"
    );

    kept::swap_current(&root, &g1).unwrap();
    pass(&owner, &root, Trigger::Poll);
    assert!(
        !old_spawn.first_party(),
        "rollback never revives a withdrawn mark"
    );

    let matching = release("1.0.0", &old_digest);
    let mut ambiguous = matching.clone();
    ambiguous["duplicate"] = matching["widget"].clone();
    let mut other_component = matching.clone();
    other_component["widget"]["assets"] = json!({});
    other_component["other"] = matching["widget"].clone();
    for rejected in [
        json!({}),
        ambiguous,
        other_component,
        release("2.0.0", &old_digest),
    ] {
        publish(&root, rejected);
        let pair = kept::read_kept_pair(&root).unwrap();
        assert!(!release_still_qualifies(
            &pair.index,
            &old,
            &evidence.matched
        ));
    }
}

#[test]
fn origin_recheck_settled_failures_lower_marked_spawns() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::origin_recheck_settled_failures_lower_marked_spawns"
    )) else {
        return;
    };
    let (program, digest) = capture(&program_path(&sandbox), b"release");
    let root = sandbox.join("index");
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    for (number, case) in [
        "absent",
        "invalid-signature",
        "missing-signature",
        "oversized-signature",
        "bad-pointer",
        "file-generation",
        "non-utf8-signature",
    ]
    .into_iter()
    .enumerate()
    {
        let generation = publish(&root, release("1.0.0", &digest));
        let evidence = unstamped::derive_release(&root, &program).unwrap();
        let spawn = enroll(&owner, number as u64 + 1, program.clone(), Some(evidence));
        let delivery = admit(&owner, &spawn);
        accept_proof(&owner, &delivery);
        assert!(spawn.first_party());
        let pointer = kept::current_path(&root);
        let signature = root.join(generation).join("index.json.sig");
        match case {
            "absent" => fs::remove_file(pointer).unwrap(),
            "invalid-signature" => fs::write(signature, "invalid signature").unwrap(),
            "missing-signature" => fs::remove_file(signature).unwrap(),
            "oversized-signature" => fs::write(signature, [b'x'; 1025]).unwrap(),
            "bad-pointer" => {
                fs::remove_file(&pointer).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink("invalid-name", pointer).unwrap();
                #[cfg(windows)]
                fs::write(pointer, "invalid-name").unwrap();
            }
            "file-generation" => {
                fs::write(root.join("gen-file"), b"not a directory").unwrap();
                kept::swap_current(&root, Path::new("gen-file")).unwrap();
            }
            "non-utf8-signature" => fs::write(signature, [0xff]).unwrap(),
            _ => unreachable!(),
        }
        pass(&owner, &root, Trigger::Timer);
        assert!(!spawn.first_party(), "{case}");
        assert_eq!(spawn.epoch_for_test(), 1, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn origin_recheck_timer_detects_in_place_invalidation_without_a_settings_tick() {
    let Some(sandbox) = release_test_sandbox(concat!(
        module_path!(),
        "::origin_recheck_timer_detects_in_place_invalidation_without_a_settings_tick"
    )) else {
        return;
    };
    let (program, digest) = capture(&program_path(&sandbox), b"release");
    let root = unstamped::release_index_root().unwrap();
    let generation = publish(&root, release("1.0.0", &digest));
    let evidence = unstamped::derive_release(&root, &program).unwrap();
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    let spawn = enroll(&owner, 1, program, Some(evidence));
    let delivery = admit(&owner, &spawn);
    accept_proof(&owner, &delivery);
    assert!(spawn.first_party());
    let worker = tokio::spawn(owner.origin_rechecks.clone().run(Arc::downgrade(&owner)));
    tokio::task::yield_now().await;
    fs::remove_file(root.join(generation).join("index.json.sig")).unwrap();
    tokio::time::advance(RECHECK_INTERVAL - Duration::from_secs(1)).await;
    assert!(spawn.first_party());
    tokio::time::advance(Duration::from_secs(1)).await;
    let limit = std::time::Instant::now() + Duration::from_secs(5);
    while spawn.first_party() {
        assert!(
            std::time::Instant::now() < limit,
            "timer did not lower the spawn"
        );
        tokio::task::yield_now().await;
    }
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    assert_eq!(spawn.capture().unwrap().origin, CallerOrigin::Other);
}

#[cfg(feature = "dev-placement")]
#[test]
fn origin_recheck_development_requires_the_entire_start_record() {
    use super::super::dev_placement::DevelopmentRecord;

    let scratch = cortexkit_test_support::ScratchDir::new("development-recheck");
    let path = scratch.join("widget.json");
    let original = DevelopmentRecord {
        schema: 1,
        module_id: "widget".into(),
        program_sha256: "a".repeat(64),
        published_commit: "b".repeat(40),
    };
    let (_store, owner) = RuntimeOwner::unstamped_for_test();
    for (number, updated) in [
        Some(DevelopmentRecord {
            schema: 2,
            ..original.clone()
        }),
        Some(DevelopmentRecord {
            module_id: "other".into(),
            ..original.clone()
        }),
        Some(DevelopmentRecord {
            program_sha256: "c".repeat(64),
            ..original.clone()
        }),
        Some(DevelopmentRecord {
            published_commit: "d".repeat(40),
            ..original.clone()
        }),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        let spawn = SpawnAuthorityRecord::new("incarnation", number as u64 + 1, "widget");
        spawn.record_unstamped_origin(
            &owner.origin_rechecks,
            None,
            true,
            None,
            Some(DevelopmentEvidence {
                path: path.clone(),
                record: original.clone(),
                read_sequence: unstamped::next_origin_read_sequence(),
            }),
            Some(CallerOrigin::Development),
        );
        assert!(spawn
            .freeze_declarations(Default::default(), true, Some(false))
            .is_some());
        let delivery = admit(&owner, &spawn);
        accept_proof(&owner, &delivery);
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        pass(&owner, &scratch, Trigger::Timer);
        assert!(spawn.first_party(), "an identical record still qualifies");
        if let Some(record) = &updated {
            fs::write(&path, serde_json::to_vec(record).unwrap()).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
        pass(&owner, &scratch, Trigger::Timer);
        assert_eq!(
            spawn.capture().unwrap().origin,
            CallerOrigin::Other,
            "{updated:?}"
        );
        assert!(!spawn.first_party());
    }
}
