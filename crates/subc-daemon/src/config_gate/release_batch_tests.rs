use super::*;
use crate::config_gate::runtime::release_rule::{Admission, Programs};
use crate::config_store::testing::PausePoint;
use std::io::Write;
use std::sync::{mpsc, Mutex};

const WAIT: Duration = Duration::from_secs(10);

/// Each module has its own program and its own signed component version.
fn configure_parts(computer: &Computer, count: usize) -> Vec<ModuleSpec> {
    let path = computer.rig.path.join("subc.jsonc");
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let template = document["modules"]["a"].clone();
    for i in 1..count {
        let name = format!("part-{i}");
        let program = computer.rig.path.join(&name);
        std::fs::copy(computer.rig.path.join(BINARY), &program).unwrap();
        document["modules"][&name] = template.clone();
        document["modules"][&name]["program"] = json!(program);
    }
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    crate::daemon_config::parse_with_activity(&std::fs::read_to_string(&path).unwrap(), &path)
        .unwrap()
        .0
        .modules
        .iter()
        .map(|module| module.module_spec())
        .collect()
}

fn install_parts(computer: &Computer, specs: &[ModuleSpec], major: u64, unlisted: Option<&str>) {
    let mut components = serde_json::Map::new();
    for (i, spec) in specs.iter().enumerate() {
        let module = &spec.module_id;
        let name = if module == "a" { BINARY } else { module };
        let version = format!("{major}.{i}.0");
        let bytes = computer.program(&version);
        let path = computer.rig.path.join(name);
        let staged = path.with_extension("staged");
        std::fs::copy(&path, &staged).unwrap();
        std::fs::write(&staged, &bytes).unwrap();
        std::fs::rename(staged, path).unwrap();
        if unlisted != Some(module) {
            components.insert(
                module.clone(),
                component(
                    json!(version),
                    name,
                    &format!("{:x}", sha2::Sha256::digest(bytes)),
                ),
            );
        }
    }
    computer.keep_components(major, json!(components));
}

struct Request {
    module: String,
    base: Digest,
    approved: Programs,
    actual: Programs,
}

impl Request {
    fn capture(owner: &RuntimeOwner, spec: &ModuleSpec) -> Self {
        let snapshot = GateSnapshot::from_store(&body(owner).approved).unwrap();
        let module = spec.module_id.clone();
        Self {
            base: crate::config_gate::program::approved_base(&snapshot, &module),
            approved: snapshot.programs(&module),
            actual: crate::config_gate::program::capture(spec, &[])
                .unwrap()
                .inputs,
            module,
        }
    }

    fn admit(
        self,
        owner: &RuntimeOwner,
    ) -> Result<std::result::Result<Admission, subc_control::StoppedReason>> {
        owner.admit_release(&self.module, &self.base, &self.approved, &self.actual)
    }
}

fn waiting_together(
    owner: &RuntimeOwner,
    requests: Vec<Request>,
) -> Vec<Result<std::result::Result<Admission, subc_control::StoppedReason>>> {
    std::thread::scope(|scope| {
        let guard = owner.lock().unwrap();
        let count = requests.len();
        let threads: Vec<_> = requests
            .into_iter()
            .map(|request| scope.spawn(move || request.admit(owner)))
            .collect();
        let ready = owner.program_releases.wait_for_requests(count, WAIT);
        drop(guard);
        assert!(ready, "the requests did not reach the release queue");
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect()
    })
}

fn capture_all(owner: &RuntimeOwner, specs: &[ModuleSpec]) -> Vec<Request> {
    specs
        .iter()
        .map(|spec| Request::capture(owner, spec))
        .collect()
}

#[test]
fn waiting_parts_share_one_generation_and_each_part_is_audited() {
    let computer = computer!(waiting_parts_share_one_generation_and_each_part_is_audited);
    let specs = configure_parts(&computer, 3);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch");
    computer.rig.stamp(&owner);
    let before = body(&owner);
    install_parts(&computer, &specs, 2, None);

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Log::default();
    let writer = log.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();
    for result in waiting_together(&owner, capture_all(&owner, &specs)) {
        assert!(result.unwrap().is_ok());
    }
    let after = body(&owner);
    assert_eq!(after.last_generation, before.last_generation + 1);
    let entry = &after.generations[&after.last_generation];
    assert_eq!(entry.generation.approval_channel, ApprovalChannel::Release);
    assert!(
        entry.tuples.is_empty(),
        "the programs do not deliver settings"
    );
    assert_eq!(
        entry.generation.changeset.launch_manifests.len(),
        specs.len()
    );
    assert_eq!(entry.configuration, after.approved);
    let (history, _) = owner.history().unwrap();
    let last = history.last().unwrap();
    assert_eq!(last.id, after.last_generation);
    assert_eq!(
        last.changeset.launch_manifests,
        entry.generation.changeset.launch_manifests
    );
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let admitted: Vec<_> = log
        .lines()
        .filter(|line| line.contains("program admitted without an approval"))
        .collect();
    assert_eq!(admitted.len(), specs.len(), "{log}");
    let new_snapshot = GateSnapshot::from_store(&after.approved).unwrap();
    for (i, spec) in specs.iter().enumerate() {
        let module = &spec.module_id;
        let source = format!("{module} 2.{i}.0");
        assert!(
            entry.approval_id.contains(&format!("{module} ({source})")),
            "{}",
            entry.approval_id
        );
        assert!(
            admitted
                .iter()
                .any(|line| line.contains(&format!("module_id=\"{module}\""))
                    && line.contains(&source)),
            "{log}"
        );
        let record = after.releases.modules[module].admitted.as_ref().unwrap();
        assert_eq!(record.generation, after.last_generation);
        assert_eq!(
            GateSnapshot::from_store(&record.programs).unwrap().inputs,
            new_snapshot.programs(module)
        );
        owner
            .check_spawn(module, &owner.prepare_spawn(spec).unwrap())
            .unwrap();
    }
}

#[test]
fn an_unlisted_part_is_refused_without_holding_up_the_signed_parts() {
    let computer = computer!(an_unlisted_part_is_refused_without_holding_up_the_signed_parts);
    let specs = configure_parts(&computer, 3);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch-refusal");
    computer.rig.stamp(&owner);
    let before = body(&owner);
    let bad = "part-1";
    install_parts(&computer, &specs, 2, Some(bad));

    let replies = waiting_together(&owner, capture_all(&owner, &specs));
    for (spec, reply) in specs.iter().zip(replies) {
        let reply = reply.unwrap();
        if spec.module_id == bad {
            assert_eq!(reply.err().unwrap().code, codes::NEEDS_APPROVAL);
            let error = owner.prepare_spawn(spec).err().unwrap();
            assert_eq!(error.code, "program_refused");
            let reason = owner.published.read().unwrap().stopped_reason(bad).unwrap();
            assert_eq!(reason.code, codes::NEEDS_APPROVAL);
        } else {
            assert!(reply.is_ok());
        }
    }
    let after = body(&owner);
    assert_eq!(after.last_generation, before.last_generation + 1);
    let entry = &after.generations[&after.last_generation];
    assert!(!entry
        .generation
        .changeset
        .launch_manifests
        .contains_key(bad));
    assert_eq!(entry.generation.changeset.launch_manifests.len(), 2);
    assert!(after.releases.modules[bad].admitted.is_none());
}

/// The capture of a program happens before the queue. When the approved
/// program changes in between, the comparison is out of date and starts over.
#[test]
fn a_part_compared_with_a_replaced_approval_is_deferred_alone() {
    let computer = computer!(a_part_compared_with_a_replaced_approval_is_deferred_alone);
    let specs = configure_parts(&computer, 2);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch-stale");
    computer.rig.stamp(&owner);
    install_parts(&computer, &specs, 2, None);
    let mut requests = capture_all(&owner, &specs);
    let outdated = Request::capture(&owner, &specs[0]);
    assert!(requests.remove(0).admit(&owner).unwrap().is_ok());
    let between = body(&owner);

    requests.insert(0, outdated);
    let mut replies = waiting_together(&owner, requests).into_iter();
    let error = replies.next().unwrap().err().unwrap();
    assert_eq!(error.code, "config_delivery_deferred");
    assert!(replies.next().unwrap().unwrap().is_ok());
    let after = body(&owner);
    assert_eq!(after.last_generation, between.last_generation + 1);
    let written = &after.generations[&after.last_generation].generation;
    let parts: Vec<_> = written.changeset.launch_manifests.keys().collect();
    assert_eq!(parts, [&specs[1].module_id]);
}

#[test]
fn parts_arriving_during_the_write_share_the_next_generation() {
    let computer = computer!(parts_arriving_during_the_write_share_the_next_generation);
    let specs = configure_parts(&computer, 3);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch-late");
    computer.rig.stamp(&owner);
    let before = body(&owner).last_generation;
    install_parts(&computer, &specs, 2, None);
    let mut requests = capture_all(&owner, &specs).into_iter();
    let first = requests.next().unwrap();
    let (closing, closed) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    owner.program_releases.before_write(move || {
        closing.send(()).unwrap();
        resume.recv_timeout(WAIT).unwrap();
    });
    std::thread::scope(|scope| {
        let first = scope.spawn(|| first.admit(&owner));
        closed.recv_timeout(WAIT).unwrap();
        let late: Vec<_> = requests
            .map(|request| {
                let owner = &owner;
                scope.spawn(move || request.admit(owner))
            })
            .collect();
        let ready = owner.program_releases.wait_for_requests(late.len(), WAIT);
        release.send(()).unwrap();
        assert!(
            ready,
            "the late requests did not reach the queue during the write"
        );
        assert!(first.join().unwrap().unwrap().is_ok());
        for request in late {
            assert!(request.join().unwrap().unwrap().is_ok());
        }
    });

    let after = body(&owner);
    assert_eq!(after.last_generation, before + 2);
    for (i, spec) in specs.iter().enumerate() {
        let expected = before + if i == 0 { 1 } else { 2 };
        let admitted = after.releases.modules[&spec.module_id]
            .admitted
            .as_ref()
            .unwrap();
        assert_eq!(admitted.generation, expected, "{}", spec.module_id);
    }
}

#[test]
fn a_slow_list_read_does_not_hold_up_another_part() {
    let computer = computer!(a_slow_list_read_does_not_hold_up_another_part);
    let specs = configure_parts(&computer, 2);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch-slow-list");
    computer.rig.stamp(&owner);
    let before = body(&owner).last_generation;
    install_parts(&computer, &specs, 2, None);
    let mut requests = capture_all(&owner, &specs).into_iter();
    let slow = requests.next().unwrap();
    let other = requests.next().unwrap();
    let (blocking, blocked) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(Some(resume));
    crate::program_origin::unstamped::tests::watch_evidence_reads(move |_| {
        if std::thread::current().name() == Some("slow-release-list") {
            if let Some(resume) = resume.lock().unwrap().take() {
                blocking.send(()).unwrap();
                resume.recv_timeout(WAIT).unwrap();
            }
        }
    });
    std::thread::scope(|scope| {
        let slow = std::thread::Builder::new()
            .name("slow-release-list".into())
            .spawn_scoped(scope, || slow.admit(&owner))
            .unwrap();
        blocked.recv_timeout(WAIT).unwrap();
        let (finished, result) = mpsc::channel();
        let owner = &owner;
        scope.spawn(move || finished.send(other.admit(owner)).unwrap());
        let verdict = result.recv_timeout(WAIT);
        let generation = verdict.as_ref().map(|_| body(owner).last_generation);
        release.send(()).unwrap();
        assert_eq!(generation, Ok(before + 1));
        assert!(verdict.unwrap().unwrap().is_ok());
        assert!(slow.join().unwrap().unwrap().is_ok());
    });
    assert_eq!(body(&owner).last_generation, before + 2);
}

#[test]
fn a_write_interrupted_before_rename_leaves_all_parts_waiting_after_restart() {
    let computer =
        computer!(a_write_interrupted_before_rename_leaves_all_parts_waiting_after_restart);
    let specs = configure_parts(&computer, 2);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch-interrupted");
    computer.rig.stamp(&owner);
    let path = computer.rig.path.join("store/approved.json");
    let old_bytes = std::fs::read(&path).unwrap();
    let old = body(&owner);
    install_parts(&computer, &specs, 2, None);
    owner
        .lock()
        .unwrap()
        .store
        .set_test_publication_failure(PausePoint::BeforeRename);

    for result in waiting_together(&owner, capture_all(&owner, &specs)) {
        let err = result.expect_err("an unwritten approval must not be used to start a part");
        assert_eq!(err.code, "config_store_io");
        assert!(err.detail.contains("BeforeRename"), "{err}");
    }
    assert_eq!(std::fs::read(&path).unwrap(), old_bytes);
    assert_eq!(body(&owner).releases, old.releases);
    drop(owner);

    let reopened = computer.rig.owner("release-batch-reopened");
    assert_eq!(body(&reopened).last_generation, old.last_generation);
    assert_eq!(body(&reopened).approved, old.approved);
    for result in waiting_together(&reopened, capture_all(&reopened, &specs)) {
        assert!(result.unwrap().is_ok());
    }
    assert_eq!(body(&reopened).last_generation, old.last_generation + 1);
}

#[test]
fn a_batched_update_can_be_undone_and_the_previous_generation_used_for_rollback() {
    let computer =
        computer!(a_batched_update_can_be_undone_and_the_previous_generation_used_for_rollback);
    let specs = configure_parts(&computer, 2);
    install_parts(&computer, &specs, 1, None);
    let owner = computer.rig.owner("release-batch-undo");
    computer.rig.stamp(&owner);
    let before = body(&owner);
    let saved = computer.rig.path.join("saved");
    std::fs::create_dir(&saved).unwrap();
    for name in [BINARY, "part-1"] {
        std::fs::copy(computer.rig.path.join(name), saved.join(name)).unwrap();
    }
    install_parts(&computer, &specs, 2, None);
    for result in waiting_together(&owner, capture_all(&owner, &specs)) {
        assert!(result.unwrap().is_ok());
    }
    let after = body(&owner);
    assert_eq!(after.last_generation, before.last_generation + 1);
    let old_lists = computer.lists.clone();
    for list in cortexkit_release_index::kept::generation_names(&old_lists).unwrap() {
        std::fs::remove_dir_all(old_lists.join(list)).unwrap();
    }
    // Keep only the update's list. The older bytes must be accepted using the
    // per-module previous-release records, not by finding their old list.
    install_parts(&computer, &specs, 2, None);
    assert!(
        crate::config_gate::refused_after_restore(&after, &computer.lists, |path| {
            Some(saved.join(path.file_name()?))
        })
        .is_empty()
    );
    for name in [BINARY, "part-1"] {
        std::fs::copy(saved.join(name), computer.rig.path.join(name)).unwrap();
    }
    for result in waiting_together(&owner, capture_all(&owner, &specs)) {
        assert!(result.unwrap().is_ok());
    }
    let restored = body(&owner);
    assert_eq!(restored.last_generation, after.last_generation + 1);
    assert!(restored.releases.modules.values().all(|release| {
        release
            .settings_due
            .as_ref()
            .is_some_and(|due| due.restored)
    }));
    assert_eq!(
        owner
            .lock()
            .unwrap()
            .store
            .rollback_configuration(before.last_generation)
            .unwrap(),
        before.approved
    );
    let rollback = approve(
        &computer.rig,
        &owner,
        PlanKind::Rollback(before.last_generation),
    );
    assert_eq!(rollback, restored.last_generation + 1);
    assert_eq!(
        body(&owner).generations[&rollback].kind,
        crate::config_store::CommitKind::Rollback
    );
}
