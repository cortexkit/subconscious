//! What a start does with a program whose checksum the service remembers.

use super::*;
use crate::program_digests::{tests::settle, PROGRAM_DIGESTS};
use std::{
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
};

/// A module whose program leaves a file behind when it runs. The program ends in
/// some bytes that mean nothing to it, so a changed copy runs as well.
struct Marked {
    rig: Rig,
    owner: Arc<RuntimeOwner>,
    supervisor: Supervisor,
    program: PathBuf,
    mark: PathBuf,
}

impl Marked {
    fn new(name: &str) -> Self {
        let rig = rig();
        let program = rig.path.join("program");
        OpenOptions::new()
            .append(true)
            .open(&program)
            .unwrap()
            .write_all(b"approved")
            .unwrap();
        let mark = rig.path.join("mark");
        let config = json!({"version": 1, "modules": {"a": {"program": program,
            "args": ["mark-sleep", "", mark], "protocol": "none"}}});
        fs::write(rig.path.join("subc.jsonc"), config.to_string()).unwrap();
        let owner = Arc::new(rig.owner(name));
        let supervisor = Supervisor::new_for_test(
            Arc::new(crate::Registry::default()),
            RestartPolicy::default(),
        )
        .with_config_runtime(owner.clone());
        Self {
            rig,
            owner,
            supervisor,
            program,
            mark,
        }
    }

    /// The control: the approved program starts and leaves its mark.
    async fn runs(&self) {
        let module = self.supervisor.spawn_async(spec(&self.rig)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.mark.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the approved program runs");
        module.stop().await.unwrap();
        fs::remove_file(&self.mark).unwrap();
    }

    /// The start ends with the refusal of the program, and nothing ran.
    async fn is_refused(&self) {
        let started = self.supervisor.spawn_async(spec(&self.rig)).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.owner.has_recorded_admission_hold("a") {
                assert!(!self.mark.exists(), "the changed program ran");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the changed program is refused");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!self.mark.exists(), "the changed program ran");
        if let Ok(module) = started {
            assert!(!module.status().unwrap().process_alive);
            module.stop().await.unwrap();
        }
    }
}

/// Nothing that the service remembers lets a changed program start, even if it
/// were wrong about the very file.
#[tokio::test]
async fn a_changed_program_does_not_start_when_the_memory_says_it_is_the_approved_one() {
    let marked = Marked::new("remembered-wrongly");
    marked.rig.stamp(&marked.owner);
    marked.runs().await;
    let approved = PROGRAM_DIGESTS
        .read(&File::open(&marked.program).unwrap(), u64::MAX, &|| Ok(()))
        .unwrap();
    let mut file = OpenOptions::new()
        .write(true)
        .open(&marked.program)
        .unwrap();
    file.seek(SeekFrom::End(-8)).unwrap();
    file.write_all(b"replaced").unwrap();
    drop(file);
    PROGRAM_DIGESTS.pretend(&marked.program, approved);

    let plan = marked.owner.prepare(PlanKind::Change).unwrap();
    assert!(
        !plan.touched_modules.contains("a"),
        "the memory doesn't say what this test needs"
    );
    marked.is_refused().await;
}

/// The program that somebody still has mapped changes without any new time. The
/// service must not remember it from before.
#[tokio::test]
async fn a_program_changed_through_an_old_mapping_is_seen_by_a_plan_and_does_not_start() {
    // When the system saves the file between the two writes, the second one
    // shows after all, and this must be tried again.
    let mut unseen = false;
    for attempt in 0..5 {
        unseen |= changed_through_an_old_mapping(&format!("mapped-program-{attempt}")).await;
        if unseen {
            break;
        }
    }
    assert!(unseen, "each write showed, so this test says nothing");
}

/// Whether the change left the times of the file as they were.
async fn changed_through_an_old_mapping(name: &str) -> bool {
    use std::os::unix::fs::MetadataExt;

    let marked = Marked::new(name);
    let times = || {
        let now = fs::metadata(&marked.program).unwrap();
        (now.mtime(), now.mtime_nsec(), now.ctime(), now.ctime_nsec())
    };
    let mut writer = subc_os::MappedForWriting::new(&marked.program).unwrap();
    writer.set_last(writer.last());
    settle(&marked.program);
    let before = times();
    marked.rig.stamp(&marked.owner);
    writer.set_last(b'!');
    // Linux runs no program that is mapped for writing.
    drop(writer);
    let unseen = times() == before;

    let plan = marked.owner.prepare(PlanKind::Change).unwrap();
    assert!(plan.touched_modules.contains("a"), "the plan missed it");
    marked.is_refused().await;
    unseen
}

/// One start reads a program twice: right before it, and the running one right
/// after it. Every later check of the same process uses what that found.
#[tokio::test]
async fn a_start_reads_each_program_twice_and_later_checks_read_nothing() {
    let rig = rig();
    let ids = ["a", "b", "c"];
    let mut modules = serde_json::Map::new();
    let mut before = std::collections::BTreeMap::new();
    for id in ids {
        let program = rig.path.join(format!("program-{id}"));
        fs::copy(rig.path.join("program"), &program).unwrap();
        modules.insert(
            id.into(),
            json!({"program": program, "args": ["600"], "protocol": "subc",
                "registration_channel": true}),
        );
        settle(&program);
        before.insert(id, PROGRAM_DIGESTS.reads_of(&program));
    }
    let config = json!({"version": 1, "modules": modules}).to_string();
    fs::write(rig.path.join("subc.jsonc"), &config).unwrap();
    let owner = Arc::new(rig.owner("reads-of-a-start"));
    rig.stamp(&owner);
    let handle = channel_handle();
    let supervisor = Supervisor::new_for_test(
        Arc::new(crate::Registry::default()),
        RestartPolicy::default(),
    )
    .with_handle(handle.clone())
    .with_config_runtime(owner.clone());
    let (config, _) =
        crate::daemon_config::parse_with_activity(&config, rig.path.join("subc.jsonc")).unwrap();
    let probe = crate::provenance::ExecutableIdentityProbe::default();
    for module in &config.modules {
        let spec = module.module_spec();
        let approved = PROGRAM_DIGESTS.reads_of(&spec.program);
        assert_eq!(
            approved,
            before[spec.module_id.as_str()] + 1,
            "the plan and its approval read it once"
        );
        if spec.module_id == "c" {
            PROGRAM_DIGESTS.forget(&spec.program);
        }
        let running = supervisor.spawn_async(spec.clone()).await.unwrap();
        let registration = handle.registration_for_test(&spec.module_id).unwrap();
        tokio::time::timeout(Duration::from_secs(10), registration.wait_launch())
            .await
            .unwrap();
        assert_eq!(PROGRAM_DIGESTS.reads_of(&spec.program), approved + 2);

        // As at HELLO, at each claim, and at each later connection.
        for _ in 0..4 {
            registration.check().unwrap();
        }
        let status = running.status().unwrap();
        let answer = probe
            .observe(
                status.pid,
                Some(&spec.program),
                None,
                status.process_start_time,
            )
            .await;
        assert!(
            matches!(answer, subc_control::RunningImageAgreement::Match { .. }),
            "{answer:?}"
        );
        assert_eq!(PROGRAM_DIGESTS.reads_of(&spec.program), approved + 2);
        running.stop().await.unwrap();
    }
}
