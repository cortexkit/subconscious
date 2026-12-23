use super::*;
use crate::{
    child_roster::ChildRoster,
    live_children::{self, AdoptedPids, ContainerIdentity, LiveChild},
    run_dir_lock::RunDirLock,
};
use cortexkit_test_support::ScratchDir;
use subc_control::ModuleProtocol;

struct Fixture {
    root: ScratchDir,
    placement: Placement,
    module: PathBuf,
}
impl Fixture {
    fn new(label: &str) -> Self {
        let root = ScratchDir::new(label);
        fs::write(root.join("cgroup.procs"), "").unwrap();
        let placement = subc_cgroup::prepare_at(&root).unwrap().unwrap();
        let module = placement.module_path("owned").unwrap();
        fs::write(module.join("cgroup.kill"), "0").unwrap();
        fs::write(module.join("cgroup.events"), "populated 1\n").unwrap();
        // These are ordinary owned scratch files, not kernel interfaces. An
        // atomic-kill marker is present and no freezer is present, so policy
        // checks can never signal these illustrative PID values.
        fs::write(module.join("cgroup.procs"), "42\n").unwrap();
        Self {
            root,
            placement,
            module,
        }
    }
    fn entry(&self, path: &Path) -> LiveChild {
        LiveChild {
            module_id: "recorded-cgroup".into(),
            pid: 0,
            protocol: ModuleProtocol::None,
            start_time: None,
            executable: None,
            cgroup_name: Some("owned".into()),
            container: Some(ContainerIdentity {
                pgid: None,
                created_start_time: None,
                cgroup_path: Some(path.to_owned()),
                ..ContainerIdentity::test_metadata()
            }),
        }
    }
    fn roster(&self, path: &Path, placement: Option<Placement>, label: &str) -> ChildRoster {
        let record = self.root.join(label);
        live_children::write_record(&record, &[self.entry(path)]).unwrap();
        let roster = ChildRoster::default();
        roster.set_cgroup_placement(placement);
        roster.record_to(record);
        roster
    }
    fn empty(&self) {
        fs::write(self.module.join("cgroup.procs"), "").unwrap();
        fs::write(self.module.join("cgroup.events"), "populated 0\n").unwrap();
    }
}

/// The text status shows for the blocked fixture module.
fn blocked_text(roster: &ChildRoster) -> String {
    assert!(matches!(
        roster.previous_instance("recorded-cgroup"),
        Some((_, RetainedReason::ContainerUnverifiable(_)))
    ));
    roster
        .retained_view()
        .waiting_detail("recorded-cgroup")
        .unwrap()
        .1
}

#[test]
fn populated_recorded_cgroup_blocks_until_kernel_reports_empty() {
    let fixture = Fixture::new("populated-carried-cgroup-record");
    let roster = fixture.roster(
        &fixture.module,
        Some(fixture.placement.clone()),
        "record.json",
    );
    assert_eq!(
        roster.previous_instance("recorded-cgroup"),
        Some((0, RetainedReason::ContainerSurvivors(vec![42])))
    );
    assert_eq!(fs::read(fixture.module.join("cgroup.kill")).unwrap(), b"1");
    assert_eq!(
        roster
            .retained_view()
            .waiting_detail("recorded-cgroup")
            .unwrap()
            .1,
        "waiting: container survivors (pids [42])"
    );
    fs::write(fixture.module.join("cgroup.procs"), "").unwrap();
    assert!(
        roster.previous_instance("recorded-cgroup").is_some(),
        "a non-frozen empty process list must not overrule populated 1"
    );
    fixture.empty();
    assert_eq!(roster.previous_instance("recorded-cgroup"), None);
    assert_eq!(
        roster.retained_view().waiting_detail("recorded-cgroup"),
        None
    );
    // Ordinary interface stand-ins prevent rmdir. That is a persisted cleanup
    // retry, not a live-holder block; a kernel cgroup has no regular files.
    let (_, reasons) =
        live_children::read_record_with_reasons(&fixture.root.join("record.json")).unwrap();
    assert_eq!(
        reasons.get(&0),
        Some(&RetainedReason::EmptyContainerDirectory)
    );
    assert!(fixture.module.is_dir());
}

#[test]
fn untrusted_recorded_cgroup_blocks_without_touching_its_control_files() {
    let fixture = Fixture::new("untrusted-carried-cgroup-record");
    let outside = fixture.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("cgroup.kill"), "untouched").unwrap();
    fs::write(outside.join("cgroup.freeze"), "untouched").unwrap();
    fs::write(outside.join("cgroup.events"), "populated 1\n").unwrap();
    fs::write(outside.join("cgroup.procs"), "999\n").unwrap();
    for (index, placement) in [Some(fixture.placement.clone()), None]
        .into_iter()
        .enumerate()
    {
        let roster = fixture.roster(&outside, placement, &format!("record-{index}.json"));
        let expected = if index == 0 {
            "may still run in"
        } else {
            "the service has no cgroup folder of its own"
        };
        assert!(blocked_text(&roster).contains(expected));
        assert_eq!(fs::read(outside.join("cgroup.kill")).unwrap(), b"untouched");
        assert_eq!(
            fs::read(outside.join("cgroup.freeze")).unwrap(),
            b"untouched"
        );
    }
}

#[test]
fn nested_cgroup_member_keeps_the_recorded_container_blocked() {
    let fixture = Fixture::new("nested-carried-cgroup-record");
    fs::write(fixture.module.join("cgroup.procs"), "").unwrap();
    let nested = fixture.module.join("child");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("cgroup.procs"), "43\n").unwrap();
    let roster = fixture.roster(
        &fixture.module,
        Some(fixture.placement.clone()),
        "record.json",
    );
    assert_eq!(
        roster.previous_instance("recorded-cgroup"),
        Some((0, RetainedReason::ContainerSurvivors(vec![43])))
    );
    assert_eq!(
        roster
            .retained_view()
            .waiting_detail("recorded-cgroup")
            .unwrap()
            .1,
        "waiting: container survivors (pids [43])"
    );
    fs::write(nested.join("cgroup.procs"), "").unwrap();
    fixture.empty();
    assert_eq!(roster.previous_instance("recorded-cgroup"), None);
}

#[tokio::test]
async fn boot_sweep_uses_the_recorded_cgroup_even_without_a_live_leader() {
    let fixture = Fixture::new("boot-carried-cgroup-record");
    let entry = fixture.entry(&fixture.module);
    let record = fixture.root.join("record.json");
    live_children::write_record(&record, std::slice::from_ref(&entry)).unwrap();
    let owner = RunDirLock::acquire(&record).unwrap();
    let decisions = live_children::sweep_orphans_with_placement(
        &owner,
        &AdoptedPids::none(),
        SweepBounds {
            term_grace: Duration::ZERO,
            kill_bound: Duration::ZERO,
        },
        Some(&fixture.placement),
    )
    .await;
    assert_eq!(
        decisions,
        vec![(entry.clone(), SweepDecision::ContainerSurvivors(vec![42]))]
    );
    assert_eq!(fs::read(fixture.module.join("cgroup.kill")).unwrap(), b"1");
    assert_eq!(live_children::read_record(&record).unwrap(), vec![entry]);
}

/// Where a daemon in another systemd unit kept this module's cgroup.
fn old_unit_folder(fixture: &Fixture) -> PathBuf {
    fixture.root.join("old.service/subc-modules/m-owned")
}

/// A pid no process can have.
const NO_PROCESS: u32 = i32::MAX as u32;

/// The row of this very test process, which is certainly still running.
fn running_row(fixture: &Fixture, path: &Path) -> LiveChild {
    let observed = Process::open(std::process::id())
        .unwrap()
        .unwrap()
        .observe()
        .unwrap();
    LiveChild {
        pid: std::process::id(),
        start_time: Some(observed.start_time),
        executable: observed.executable.map(Into::into),
        ..fixture.entry(path)
    }
}

/// What the start-time sweep decides about one row, and what it leaves in the
/// record.
async fn sweep_row(fixture: &Fixture, row: &LiveChild) -> (SweepDecision, Vec<LiveChild>) {
    let run = ScratchDir::new("old-unit-sweep-run");
    let record = run.join("live-children.json");
    live_children::write_record(&record, std::slice::from_ref(row)).unwrap();
    let owner = RunDirLock::acquire(&record).unwrap();
    let mut decisions = live_children::sweep_orphans_with_placement(
        &owner,
        &AdoptedPids::none(),
        SweepBounds {
            term_grace: Duration::ZERO,
            kill_bound: Duration::ZERO,
        },
        Some(&fixture.placement),
    )
    .await;
    assert_eq!(decisions.len(), 1);
    (
        decisions.remove(0).1,
        live_children::read_record(&record).unwrap(),
    )
}

fn roster_with(fixture: &Fixture, row: &LiveChild, protected: &AdoptedPids) -> ChildRoster {
    let record = fixture.root.join(format!("record-{}.json", row.pid));
    live_children::write_record(&record, std::slice::from_ref(row)).unwrap();
    let roster = ChildRoster::default();
    roster.set_cgroup_placement(Some(fixture.placement.clone()));
    roster.record_to_with_adopted(record, protected);
    roster
}

#[tokio::test]
async fn a_row_of_a_vanished_unit_is_dropped_once_its_process_is_gone() {
    let fixture = Fixture::new("vanished-unit-dropped");
    let gone = LiveChild {
        pid: NO_PROCESS,
        start_time: Some(1),
        ..fixture.entry(&old_unit_folder(&fixture))
    };
    assert_eq!(
        sweep_row(&fixture, &gone).await,
        (SweepDecision::Gone, vec![])
    );
    let roster = roster_with(&fixture, &gone, &AdoptedPids::none());
    assert_eq!(roster.previous_instance("recorded-cgroup"), None);

    // The pid now belongs to another process, which must not block the module.
    let mut reused = running_row(&fixture, &old_unit_folder(&fixture));
    reused.start_time = reused.start_time.map(|start| start - 1);
    assert_eq!(
        sweep_row(&fixture, &reused).await,
        (SweepDecision::Gone, vec![])
    );
    assert!(
        !fixture.root.join("old.service").exists(),
        "looking for a folder must not create it"
    );
}

#[tokio::test]
async fn a_row_of_a_vanished_unit_stays_while_its_process_runs() {
    let fixture = Fixture::new("vanished-unit-still-running");
    let row = running_row(&fixture, &old_unit_folder(&fixture));
    let (decision, kept) = sweep_row(&fixture, &row).await;
    assert!(
        matches!(&decision, SweepDecision::Unverifiable(why) if why.contains("may still run as process")),
        "{decision:?}"
    );
    assert_eq!(kept, std::slice::from_ref(&row));
    let text = blocked_text(&roster_with(&fixture, &row, &AdoptedPids::none()));
    assert!(
        text.contains(&format!("Stop process {};", std::process::id())),
        "{text}"
    );
}

/// The kernel keeps a cgroup while a live process is inside, so survivors an
/// earlier daemon listed left with the folder. Their pids may have been given
/// to other processes since, as this test's own pid shows here.
#[test]
fn listed_survivors_do_not_keep_a_row_whose_folder_is_gone() {
    let fixture = Fixture::new("vanished-unit-survivors");
    let row = LiveChild {
        pid: NO_PROCESS,
        start_time: Some(1),
        ..fixture.entry(&old_unit_folder(&fixture))
    };
    let record = fixture.root.join("record.json");
    live_children::write_record_with_reasons(
        &record,
        std::slice::from_ref(&row),
        [(
            NO_PROCESS,
            RetainedReason::ContainerSurvivors(vec![std::process::id()]),
        )]
        .into(),
    )
    .unwrap();
    let roster = ChildRoster::default();
    roster.set_cgroup_placement(Some(fixture.placement.clone()));
    roster.record_to(record.clone());
    assert_eq!(roster.previous_instance("recorded-cgroup"), None);
    assert!(live_children::read_record(&record).unwrap().is_empty());
}

#[tokio::test]
async fn a_row_the_handover_protects_stays_without_its_folder() {
    let fixture = Fixture::new("vanished-unit-protected");
    let row = LiveChild {
        pid: NO_PROCESS,
        start_time: Some(1),
        ..fixture.entry(&old_unit_folder(&fixture))
    };
    let held = AdoptedPids::from_classes([], [NO_PROCESS]);
    let roster = roster_with(&fixture, &row, &held);
    assert!(roster.previous_instance("recorded-cgroup").is_some());

    let run = ScratchDir::new("protected-sweep-run");
    let record = run.join("live-children.json");
    live_children::write_record(&record, std::slice::from_ref(&row)).unwrap();
    let decisions = live_children::sweep_orphans_with_placement(
        &RunDirLock::acquire(&record).unwrap(),
        &held,
        SweepBounds::default(),
        Some(&fixture.placement),
    )
    .await;
    assert_eq!(decisions, [(row.clone(), SweepDecision::Held)]);
    assert_eq!(live_children::read_record(&record).unwrap(), [row]);
}

#[tokio::test]
async fn an_existing_folder_of_another_unit_blocks_and_is_left_alone() {
    let fixture = Fixture::new("other-unit-exists");
    let folder = old_unit_folder(&fixture);
    fs::create_dir_all(&folder).unwrap();
    // Empty by its own account, and still not this daemon's to clean up.
    let files = [
        ("cgroup.kill", "untouched"),
        ("cgroup.freeze", "untouched"),
        ("cgroup.events", "populated 0\n"),
        ("cgroup.procs", ""),
    ];
    for (name, content) in files {
        fs::write(folder.join(name), content).unwrap();
    }
    let row = LiveChild {
        pid: NO_PROCESS,
        start_time: Some(1),
        ..fixture.entry(&folder)
    };
    let (decision, kept) = sweep_row(&fixture, &row).await;
    assert!(
        matches!(decision, SweepDecision::Unverifiable(_)),
        "{decision:?}"
    );
    assert_eq!(kept, std::slice::from_ref(&row));
    let roster = roster_with(&fixture, &row, &AdoptedPids::none());
    assert_eq!(
        blocked_text(&roster),
        format!(
            "waiting: an earlier copy of module recorded-cgroup may still run in {} (record: {}). Stop the old service that owns this folder; the module then starts by itself.",
            folder.display(),
            fixture.root.join(format!("record-{NO_PROCESS}.json")).display()
        )
    );
    for (name, content) in files {
        assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), content);
    }
    // Stopping the old unit removes its folder, and that alone ends the block.
    fs::remove_dir_all(fixture.root.join("old.service")).unwrap();
    assert_eq!(roster.previous_instance("recorded-cgroup"), None);
}

#[tokio::test]
async fn only_a_plainly_missing_cgroup_folder_counts_as_gone() {
    let fixture = Fixture::new("vanished-unit-refused");
    let elsewhere = fixture.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, fixture.root.join("link.service")).unwrap();
    let base = fixture.root.display();
    for path in [
        fixture.root.join("link.service/m-owned"),
        PathBuf::from("old.service/m-owned"),
        PathBuf::from(format!("{base}/old.service/../m-owned")),
        // Another file system than the one the daemon's own cgroup is on.
        PathBuf::from("/proc/no-such-unit.service/m-owned"),
        // The lookup fails with an error that doesn't mean "missing".
        fixture.root.join("n".repeat(300)),
    ] {
        let row = LiveChild {
            pid: NO_PROCESS,
            start_time: Some(1),
            ..fixture.entry(&path)
        };
        let (decision, kept) = sweep_row(&fixture, &row).await;
        assert!(
            matches!(decision, SweepDecision::Unverifiable(_)),
            "{}: {decision:?}",
            path.display()
        );
        assert_eq!(kept, std::slice::from_ref(&row));
        let text = blocked_text(&roster_with(&fixture, &row, &AdoptedPids::none()));
        for part in [
            "module recorded-cgroup can't be checked in",
            &path.display().to_string(),
            &format!("record-{NO_PROCESS}.json"),
            "Restart the computer;",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }
}
