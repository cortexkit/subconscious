use cortexkit_restore::folder::FolderEntry;
use sha2::{Digest, Sha256};

use super::*;

const RUN: &str = "rr_11111111111111111111111111111111";
const MODULE: &str = "example";

/// One module's folders, and a backup with one file for each target.
struct Rig {
    _temp: tempfile::TempDir,
    root: PathBuf,
    row: PlanModule,
    handoff: Handoff,
}

impl Rig {
    fn new(replaces: Replaces, targets: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        // macOS may choose a symlinked spelling of /var for the temp root.
        let root = temp.path().canonicalize().unwrap();
        for folder in ["data", "undo", "prepared"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        let mut entries = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            let folder = format!("entry{index}");
            fs::create_dir(root.join("prepared").join(&folder)).unwrap();
            fs::write(root.join("prepared").join(&folder).join("source"), "new").unwrap();
            let lines = format!("{:x}  source\n", Sha256::digest(b"new"));
            let mut entry = FolderEntry::new(format!("{MODULE}/{index}"), folder);
            entry.to = Some((*target).into());
            entry.to_is = Some("file".into());
            entry.formats.insert("store.db".into(), 2);
            entry.digest = Some(format!("{:x}", Sha256::digest(lines)));
            entries.push(entry);
        }
        Self {
            row: PlanModule {
                module: MODULE.into(),
                entries: entries.iter().map(|entry| entry.id.clone()).collect(),
                replaces,
                ..PlanModule::default()
            },
            handoff: Handoff::new(MODULE, entries)
                .with_run("2".repeat(32))
                .with_restore_run(RUN)
                .with_undo(root.join("undo").to_string_lossy()),
            root,
            _temp: temp,
        }
    }

    fn check(&self) -> Result<Checked, Refusal> {
        let folder = self.root.join("prepared");
        self.handoff.write(&folder).unwrap();
        let digest = folder::restore_json_sha256(&folder).unwrap();
        let handoff = handoff(&folder, &self.root.join("undo"), RUN, &self.row, &digest)?;
        check(
            handoff,
            &self.row,
            &BTreeMap::from([("store.db".into(), 2)]),
        )
    }

    fn place(&self) -> Result<(), Refusal> {
        let mut journal = Journal::open(&self.root, RUN).unwrap();
        self.check()?.place(
            &mut journal,
            RUN,
            &self.root.join("data"),
            &self.root.join("undo"),
        )
    }

    fn undo(&self) {
        let mut journal = Journal::open(&self.root, RUN).unwrap();
        let placement = journal.active_placement(MODULE).unwrap();
        journal
            .undo_placement(MODULE, placement, &self.roots(placement))
            .unwrap();
        assert!(journal.active_placement(MODULE).is_none());
    }

    fn roots(&self, placement: u64) -> Roots {
        roots(
            &self.root.join("data"),
            &self.root.join("undo"),
            RUN,
            placement,
        )
        .unwrap()
    }

    fn write(&self, files: &[(&str, &str)]) {
        for (name, text) in files {
            fs::write(self.root.join("data").join(name), text).unwrap();
        }
    }

    /// The files below a folder with what they hold.
    fn files(&self, folder: &str) -> Vec<(String, String)> {
        fn collect(root: &Path, folder: &Path, files: &mut Vec<(String, String)>) {
            for entry in fs::read_dir(folder).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(root, &path, files);
                } else {
                    let name = path.strip_prefix(root).unwrap().to_string_lossy();
                    let text = fs::read_to_string(&path).unwrap();
                    files.push((name.replace('\\', "/"), text));
                }
            }
        }
        let root = self.root.join(folder);
        let mut files = Vec::new();
        collect(&root, &root, &mut files);
        files.sort();
        files
    }
}

fn as_owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(name, text)| ((*name).into(), (*text).into()))
        .collect()
}

#[test]
fn restore_copy_entries_leaves_neighbors_and_undo_keeps_new_work() {
    let old = [
        ("cache", "old cache"),
        ("neighbor", "keep"),
        ("store.db", "old"),
        ("store.db-journal", "old journal"),
        ("store.db-wal", "old wal"),
    ];
    let mut rig = Rig::new(Replaces::Entries, &["store.db"]);
    rig.row
        .extra
        .insert("aside".into(), serde_json::json!(["cache"]));
    rig.write(&old);
    rig.place().unwrap();
    let placed = rig.files("data");
    assert_eq!(placed.len(), 3, "{placed:?}");
    assert_eq!(placed[0], ("neighbor".into(), "keep".into()));
    assert_eq!(placed[1].0, folder::RESTORED_NAME);
    assert_eq!(placed[2], ("store.db".into(), "new".into()));
    fs::remove_file(rig.root.join("data").join(folder::RESTORED_NAME)).unwrap();
    rig.write(&[
        ("store.db", "new work"),
        ("store.db-wal", "new wal"),
        ("store.db-shm", "new shm"),
    ]);
    rig.undo();
    assert_eq!(rig.files("data"), as_owned(&old));
    assert_eq!(
        rig.files("undo"),
        as_owned(&[
            ("taken-back/store.db", "new work"),
            ("taken-back/store.db-shm", "new shm"),
            ("taken-back/store.db-wal", "new wal"),
        ])
    );
}

#[test]
fn restore_a_refused_attempt_leaves_no_answer_for_the_next_one() {
    let rig = Rig::new(Replaces::Entries, &["store.db"]);
    rig.write(&[("store.db", "old")]);
    rig.place().unwrap();
    rig.write(&[
        (folder::REFUSED_NAME, r#"{"code":"update_required"}"#),
        (folder::PROGRESS_NAME, "{}"),
    ]);
    rig.undo();
    assert_eq!(rig.files("data"), as_owned(&[("store.db", "old")]));
    let kept: Vec<_> = rig
        .files("undo")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        kept,
        [
            "taken-back/restored-progress.json",
            "taken-back/restored-refused.json",
            "taken-back/restored.json",
            "taken-back/store.db",
        ]
    );
}

#[test]
fn restore_copy_undo_recovers_sqlite_companions_after_a_cut() {
    for after_rename in [false, true] {
        let old = [
            ("other.db-wal", "keep"),
            ("store.db", "old"),
            ("store.db-wal", "old wal"),
        ];
        let rig = Rig::new(Replaces::Entries, &["store.db"]);
        rig.write(&old);
        rig.place().unwrap();
        rig.write(&[("store.db-shm", "new shm"), ("store.db-wal", "new wal")]);
        let mut journal = Journal::open(&rig.root, RUN).unwrap();
        let placement = journal.active_placement(MODULE).unwrap();
        let name = "store.db-shm";
        let movement = Move::new(Place::new(Root::Data, name), fresh(name));
        journal
            .event(
                "retaining",
                serde_json::json!({"placement":placement,"move":movement}),
            )
            .unwrap();
        if after_rename {
            let stage = rig.roots(placement).stage.join("new");
            fs::create_dir_all(&stage).unwrap();
            fs::rename(rig.root.join("data").join(name), stage.join(name)).unwrap();
        }
        drop(journal);
        rig.undo();
        assert_eq!(rig.files("data"), as_owned(&old));
        let kept = rig.files("undo");
        assert!(kept.contains(&("taken-back/store.db-shm".into(), "new shm".into())));
        assert!(kept.contains(&("taken-back/store.db-wal".into(), "new wal".into())));
    }
}

#[test]
fn restore_sqlite_aside_and_companion_share_one_move_on_the_volume() {
    let mut rig = Rig::new(Replaces::Entries, &["store.db"]);
    rig.row
        .extra
        .insert("aside".into(), serde_json::json!(["STORE.DB-WAL"]));
    let old = [("store.db", "old"), ("STORE.DB-WAL", "old wal")];
    rig.write(&old);
    let aliases = rig.root.join("data/store.db-wal").exists();
    rig.place().unwrap();
    let journal = fs::read_to_string(rig.root.join(format!("restores/{RUN}.jsonl"))).unwrap();
    let absent = journal
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|row| row["type"] == "absent")
        .unwrap();
    assert_eq!(
        !absent["places"]
            .as_array()
            .unwrap()
            .iter()
            .any(|place| place["path"] == "store.db-wal"),
        aliases
    );
    rig.undo();
    let data = rig.root.join("data");
    assert_eq!(fs::read(data.join("STORE.DB-WAL")).unwrap(), b"old wal");
}

#[test]
fn restore_name_probe_uses_case_and_unicode_rules_of_its_volume() {
    let rig = Rig::new(Replaces::Entries, &["store.db"]);
    for (first, second) in [("ck-restore-a", "CK-RESTORE-A"), ("é", "e\u{301}")] {
        fs::write(rig.root.join(first), "one object").unwrap();
        let aliases = rig.root.join(second).exists();
        let mut probe = NameProbe::new(&rig.root.join("probe")).unwrap();
        probe.add(first, false, false).unwrap();
        probe.add(second, false, true).unwrap();
        assert_eq!(probe.names.len(), if aliases { 1 } else { 2 });
        assert!(probe.names.last().unwrap().3);
    }
}

#[test]
fn restore_refuses_a_staged_copy_that_differs_even_if_check_passed() {
    let rig = Rig::new(Replaces::Entries, &["store.db"]);
    rig.write(&[("store.db", "old")]);
    let checked = rig.check().unwrap();
    fs::write(
        rig.root.join("prepared/entry0/source"),
        "changed since check",
    )
    .unwrap();
    let mut journal = Journal::open(&rig.root, RUN).unwrap();
    let error = checked
        .place(
            &mut journal,
            RUN,
            &rig.root.join("data"),
            &rig.root.join("undo"),
        )
        .unwrap_err();
    assert_eq!(error.code, "folder_unreadable");
    assert_eq!(rig.files("data"), as_owned(&[("store.db", "old")]));
    assert!(rig.files("undo").is_empty());
}

#[test]
fn restore_requires_the_source_named_in_the_plan() {
    let mut rig = Rig::new(Replaces::Entries, &["store.db"]);
    let lost = cortexkit_restore::plan::LostComputer {
        machine_id: "01JTESTACCT00000000000000M".into(),
        ..Default::default()
    };
    let mut plan = Plan::default();
    plan.lost = Some(lost);
    assert_eq!(
        check_source(&rig.handoff, &plan).unwrap_err().code,
        "folder_unreadable"
    );
    rig.handoff.computer = Some(
        serde_json::from_value(serde_json::json!({"machine_id": "01JTESTACCT00000000000000N"}))
            .unwrap(),
    );
    assert_eq!(
        check_source(&rig.handoff, &plan).unwrap_err().code,
        "folder_unreadable"
    );
    rig.handoff.computer.as_mut().unwrap().machine_id = Some("01JTESTACCT00000000000000M".into());
    check_source(&rig.handoff, &plan).unwrap();
}

#[test]
fn restore_undo_leaves_an_unrecorded_empty_child_of_a_recorded_folder() {
    let rig = Rig::new(Replaces::Entries, &["notes/saved", "scratch/saved"]);
    rig.place().unwrap();
    let inbox = rig.root.join("data/notes/Inbox");
    fs::create_dir(&inbox).unwrap();
    rig.undo();
    assert!(inbox.is_dir());
    assert!(!rig.root.join("data/scratch").exists());
}

#[test]
fn restore_undo_checks_all_sources_before_moving_the_first_copy() {
    let rig = Rig::new(Replaces::Entries, &["one", "two"]);
    rig.write(&[("one", "old one"), ("two", "old two")]);
    rig.place().unwrap();
    fs::remove_file(rig.root.join("undo/entries/one")).unwrap();
    let before = rig.files("data");
    let mut journal = Journal::open(&rig.root, RUN).unwrap();
    let placement = journal.active_placement(MODULE).unwrap();
    let error = journal
        .undo_placement(MODULE, placement, &rig.roots(placement))
        .unwrap_err();
    assert_eq!(before, rig.files("data"));
    assert!(error.values.contains_key("undo"));
    assert!(!error.values.contains_key("stage"));
}

#[test]
fn restore_does_not_recreate_a_missing_service_owned_undo_folder() {
    let rig = Rig::new(Replaces::Folder, &["store.db"]);
    rig.write(&[("store.db", "old")]);
    let mut journal = Journal::open(&rig.root, RUN).unwrap();
    let placement = journal.placement(MODULE).unwrap();
    fs::create_dir_all(rig.roots(placement).stage.join("new")).unwrap();
    fs::remove_dir(rig.root.join("undo")).unwrap();
    assert!(journal
        .undo_placement(MODULE, placement, &rig.roots(placement))
        .is_err());
    assert!(!rig.root.join("undo").exists());
    assert_eq!(rig.files("data"), as_owned(&[("store.db", "old")]));
}

#[test]
fn restore_a_whole_folder_and_what_was_written_since_trade_places() {
    let old = [("deep", "old too"), ("store.db", "old")];
    let rig = Rig::new(Replaces::Folder, &["store.db"]);
    rig.write(&old);
    rig.place().unwrap();
    assert_eq!(
        rig.files("undo"),
        as_owned(&[("whole/deep", "old too"), ("whole/store.db", "old")])
    );
    fs::remove_file(rig.root.join("data").join(folder::RESTORED_NAME)).unwrap();
    rig.write(&[("work", "since then")]);
    rig.undo();
    assert_eq!(rig.files("data"), as_owned(&old));
    assert_eq!(
        rig.files("undo"),
        as_owned(&[
            ("taken-back/store.db", "new"),
            ("taken-back/work", "since then")
        ])
    );
    let left: Vec<_> = fs::read_dir(&rig.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with(".ck-restore"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_restored_module_finds_what_was_here_before_under_the_same_paths() {
    let before = |rig: &Rig| {
        let note = folder::Restored::take(rig.root.join("data"));
        let note = note.unwrap().unwrap();
        PathBuf::from(note.handoff.undo.unwrap())
    };
    for replaces in [Replaces::Folder, Replaces::Entries] {
        let rig = Rig::new(replaces, &["store.db"]);
        rig.write(&[("store.db", "old")]);
        rig.place().unwrap();
        let old = fs::read_to_string(before(&rig).join("store.db")).unwrap();
        assert_eq!(old, "old", "{replaces:?}");

        // Nothing was here: an empty folder, not one that is missing.
        let rig = Rig::new(replaces, &["store.db"]);
        if replaces == Replaces::Folder {
            fs::remove_dir(rig.root.join("data")).unwrap();
        }
        rig.place().unwrap();
        assert_eq!(fs::read_dir(before(&rig)).unwrap().count(), 0);
    }
}

#[test]
fn restore_refuses_what_it_cannot_use_before_any_move() {
    let mut newer = Rig::new(Replaces::Folder, &["store.db"]);
    newer.handoff.entries[0]
        .formats
        .insert("store.db".into(), 3);
    let mut without_digest = Rig::new(Replaces::Folder, &["store.db"]);
    without_digest.handoff.entries[0].digest = None;
    let mut changed = Rig::new(Replaces::Folder, &["store.db"]);
    changed.handoff.entries[0].digest = Some("0".repeat(64));
    let twice = Rig::new(Replaces::Entries, &["store.db", "store.db"]);
    for (rig, code) in [
        (newer, "update_required"),
        (without_digest, "folder_unreadable"),
        (changed, "folder_unreadable"),
        (twice, "folder_unreadable"),
    ] {
        rig.write(&[("store.db", "old")]);
        assert_eq!(rig.place().unwrap_err().code, code);
        assert_eq!(rig.files("data"), as_owned(&[("store.db", "old")]));
        assert!(rig.files("undo").is_empty());
    }
}

#[test]
fn restore_names_that_are_one_file_here_are_refused_before_any_move() {
    for targets in [
        ["Store.db", "store.db-wal"],
        ["Store.db", "store.db"],
        ["Folder", "folder/store.db"],
    ] {
        let rig = Rig::new(Replaces::Entries, &targets);
        rig.write(&[("neighbor", "keep")]);
        // The volume decides: Linux keeps such names apart, macOS and Windows
        // usually don't.
        let one_file = rig.root.join("DATA/NEIGHBOR").exists();
        let placed = rig.place();
        assert_eq!(placed.is_err(), one_file, "{targets:?}");
        if one_file {
            assert_eq!(rig.files("data"), as_owned(&[("neighbor", "keep")]));
        } else {
            assert_eq!(rig.files("data").len(), 4);
        }
    }
}

#[test]
fn restore_copy_rejects_non_relative_targets_on_every_host() {
    for path in [
        "C:/store.db",
        "a:stream",
        "../outside",
        "/absolute",
        "a\\b",
        "a//b",
        "restored.json",
    ] {
        assert!(relative(path).is_err(), "accepted {path}");
    }
    assert!(relative("data/store.db").is_ok());
    #[cfg(windows)]
    for path in ["con.txt", "com1.db", "dir/aux", "x.", "x "] {
        assert!(relative(path).is_err(), "accepted {path}");
    }
}
