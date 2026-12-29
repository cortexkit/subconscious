use super::*;
use serde_json::{json, Value};

const HERE: &str = "B9A1761C7EC74193803D8397D3BB60C4";
const ELSEWHERE: &str = "9835670578dec274cd21736a866bddd1";

struct Fixture {
    _root: cortexkit_test_support::ScratchDir,
    file: PathBuf,
    id: MachineId,
}

impl Fixture {
    fn new() -> Self {
        let root = cortexkit_test_support::ScratchDir::new("machine-copy");
        let file = root.join(FILE_NAME);
        let id = MachineId::parse("0123456789abcdef0123456789abcdef").unwrap();
        Self {
            _root: root,
            file,
            id,
        }
    }

    fn load(&self, system: Option<&str>) -> MachineCopy {
        MachineCopy::load(self.file.clone(), self.id.clone(), Ok(system))
    }

    /// As a released service does it.
    fn released(&self, system: &str) -> MachineCopy {
        MachineCopy::load_offering(self.file.clone(), self.id.clone(), Ok(Some(system)), false)
    }

    fn put(&self, body: Value) {
        std::fs::write(&self.file, serde_json::to_vec(&body).unwrap()).unwrap();
    }

    fn disk(&self) -> Value {
        serde_json::from_slice(&std::fs::read(&self.file).unwrap()).unwrap()
    }
}

#[test]
fn startup_absent_equal_replaced_different_and_unknown() {
    let f = Fixture::new();
    assert_eq!(f.load(None).status().state, MachineState::NoSystemId);
    assert!(!f.file.exists());
    assert_eq!(f.load(Some(HERE)).status().state, MachineState::Ok);
    assert_eq!(
        f.disk(),
        json!({"v": 1, "system": fingerprint(&f.id, HERE)})
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&f.file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let original = std::fs::read(&f.file).unwrap();
    assert!(f.load(Some(&HERE.to_ascii_lowercase())).hold().is_none());
    assert_eq!(std::fs::read(&f.file).unwrap(), original);
    assert_eq!(f.load(Some(ELSEWHERE)).status().state, MachineState::Copied);
    assert_eq!(std::fs::read(&f.file).unwrap(), original);
    f.load(Some(HERE)).replaced(33, true).unwrap();
    let replaced = std::fs::read(&f.file).unwrap();
    assert_eq!(f.load(Some(HERE)).status().state, MachineState::Replaced);
    assert_eq!(f.load(Some(ELSEWHERE)).status().state, MachineState::Copied);
    assert_eq!(std::fs::read(&f.file).unwrap(), replaced);
}

#[test]
fn a_replaced_machine_stays_held_without_its_system_id() {
    let f = Fixture::new();
    f.load(Some(HERE)).replaced(33, true).unwrap();
    let replaced = std::fs::read(&f.file).unwrap();
    assert_eq!(f.load(None).status().state, MachineState::Replaced);
    let unreadable = MachineCopy::load(
        f.file.clone(),
        f.id.clone(),
        Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    );
    assert_eq!(unreadable.status().state, MachineState::Replaced);
    assert_eq!(
        unreadable.hold(),
        Some(crate::supervise::HoldReason::ReplacedComputer)
    );
    assert_eq!(std::fs::read(&f.file).unwrap(), replaced);
}

#[test]
fn the_account_can_repeat_its_number_even_without_a_current_system_id() {
    let f = Fixture::new();
    assert!(matches!(
        f.load(None).account_told(1),
        Err(Refusal::Changed)
    ));
    let original = f.load(Some(HERE));
    original.replaced(1, false).unwrap();
    original.begin(MachineDecision::ReplacesOld, 2).unwrap();
    original.finish(3).unwrap();
    assert!(!original.account_told(3).unwrap());
    let record = f.disk();
    for system in [None, Some(HERE), Some(ELSEWHERE)] {
        let copy = f.load(system);
        assert!(matches!(copy.account_told(2), Err(Refusal::Changed)));
        assert!(!copy.account_told(3).unwrap());
        assert_eq!(f.disk(), record);
    }
}

#[test]
fn an_old_account_step_is_not_a_decision_to_take_the_computer_back() {
    let f = Fixture::new();
    let system = fingerprint(&f.id, HERE);
    f.put(json!({"v":1, "system":system, "counts_since_ms":1,
        "pending":{"system":system,"decision":"replaces_old","at_ms":1,"step":"account"},
        "replaced":{"at_ms":2,"same_key":true}}));
    let copy = f.load(Some(HERE));
    assert_eq!(copy.status().state, MachineState::Replaced);
    for module in ["claustrum", "callosum", "another-part"] {
        assert_eq!(
            copy.module_hold(module),
            Some(crate::supervise::HoldReason::ReplacedComputer)
        );
    }
    assert!(copy.replaced(3, true).unwrap());
    assert_eq!(copy.status().pending, None);
}

#[test]
fn a_third_machine_does_not_resume_a_decision_made_on_the_copy() {
    let f = Fixture::new();
    f.load(Some(HERE));
    f.load(Some(ELSEWHERE))
        .begin(MachineDecision::ReplacesOld, 1)
        .unwrap();
    let third = f.load(Some("0123456789abcdef0123456789abcdef"));
    assert_eq!(third.status().state, MachineState::Copied);
    assert_eq!(third.status().pending, None);
    assert!(matches!(third.finish(2), Err(Refusal::Changed)));
    assert_eq!(f.disk().get("pending"), None);
}

#[test]
fn machine_replacement_time_must_leave_room_for_the_next_decision() {
    let f = Fixture::new();
    let machine = f.load(Some(HERE));
    assert!(matches!(
        machine.replaced(u64::MAX, true),
        Err(Refusal::InvalidReplacementTime)
    ));
    assert_eq!(machine.status().state, MachineState::Ok);
    assert!(machine.replaced(u64::MAX - 1, true).unwrap());
    machine.begin(MachineDecision::ReplacesOld, 1).unwrap();
    machine.finish(2).unwrap();
    assert_eq!(machine.facts().counts_since_ms, Some(u64::MAX));
}

#[cfg(unix)]
#[test]
fn machine_record_write_reports_failure_to_open_its_directory_for_sync() {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    let f = Fixture::new();
    let directory = f.file.parent().unwrap();
    let permissions = fs::metadata(directory).unwrap().permissions();
    // Writing and renaming by name still work, but opening the directory for
    // fsync requires read permission.
    fs::set_permissions(directory, fs::Permissions::from_mode(0o300)).unwrap();
    let can_read = fs::File::open(directory).is_ok();
    let result = record::write(&f.file, &Record::new(fingerprint(&f.id, HERE)));
    fs::set_permissions(directory, permissions).unwrap();
    assert!(f.file.is_file(), "replacement must precede the sync");
    if !can_read {
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}

#[test]
fn damaged_future_or_unreadable_records_are_never_overwritten() {
    let f = Fixture::new();
    for bad in [
        "{\"v\":1,",
        "not json",
        &format!(r#"{{"v":2,"system":"{}"}}"#, fingerprint(&f.id, HERE)),
    ] {
        std::fs::write(&f.file, bad).unwrap();
        let copy = f.load(Some(ELSEWHERE));
        assert!(copy.hold().is_none());
        assert!(copy.replaced(1, true).is_err());
        assert_eq!(std::fs::read_to_string(&f.file).unwrap(), bad);
    }
    std::fs::remove_file(&f.file).unwrap();
    std::fs::create_dir(&f.file).unwrap();
    let copy = f.load(Some(ELSEWHERE));
    assert!(copy.hold().is_none());
    assert!(copy.replaced(1, true).is_err());
    assert!(f.file.is_dir());
}

#[test]
fn replaces_old_resumes_after_each_published_record_and_preserves_unknown_members() {
    let f = Fixture::new();
    f.put(json!({"v": 1, "system": fingerprint(&f.id, HERE), "other": {"enabled": true}}));
    let copy = f.load(Some(ELSEWHERE));
    assert!(matches!(copy.finish(1), Err(Refusal::Changed)));
    assert!(copy.begin(MachineDecision::KeepBoth, 1).unwrap().is_none());
    assert!(f.disk().get("pending").is_none());
    let pending = copy
        .begin(MachineDecision::ReplacesOld, 2)
        .unwrap()
        .unwrap();
    assert_eq!(pending.step, MachineStep::Vault);
    drop(copy);
    let mut disk = f.disk();
    disk["pending"]["extra"] = json!("kept");
    f.put(disk);
    let copy = f.load(Some(ELSEWHERE));
    assert!(copy.hold().is_some());
    assert_eq!(
        copy.before_begin(MachineDecision::ReplacesOld).unwrap(),
        Some(pending)
    );
    assert!(matches!(
        copy.before_begin(MachineDecision::KeepBoth),
        Err(Refusal::Changed)
    ));
    copy.finish(5).unwrap();
    assert!(copy.hold().is_none());
    assert_eq!(f.disk()["pending"]["extra"], "kept");
    drop(copy);
    let copy = f.load(Some(ELSEWHERE));
    assert!(copy.hold().is_none());
    assert_eq!(copy.status().pending.unwrap().step, MachineStep::Account);
    assert_eq!(copy.status().machine.counts_since_ms, Some(5));
    assert!(matches!(copy.account_told(4), Err(Refusal::Changed)));
    assert!(matches!(copy.replaced(4, true), Err(Refusal::Changed)));
    copy.account_told(5).unwrap();
    drop(copy);
    let copy = f.load(Some(ELSEWHERE));
    assert_eq!(copy.status().pending, None);
    assert_eq!(f.disk()["other"], json!({"enabled": true}));
}

#[test]
fn the_original_discards_a_copy_pending_unless_it_was_replaced() {
    let f = Fixture::new();
    f.load(Some(HERE));
    let copy = f.load(Some(ELSEWHERE));
    copy.begin(MachineDecision::ReplacesOld, 1).unwrap();
    copy.drop_decision().unwrap();
    assert!(copy.hold().is_some());
    assert_eq!(f.disk().get("pending"), None);
    copy.begin(MachineDecision::ReplacesOld, 1).unwrap();
    drop(copy);
    let original = f.load(Some(HERE));
    assert!(original.hold().is_none());
    assert_eq!(f.disk().get("pending"), None);
    original.replaced(2, true).unwrap();
    original.begin(MachineDecision::ReplacesOld, 3).unwrap();
    drop(original);
    let original = f.load(Some(HERE));
    assert_eq!(original.status().state, MachineState::Replaced);
    assert_eq!(original.status().pending.unwrap().step, MachineStep::Vault);
    original.finish(4).unwrap();
    assert_eq!(original.status().machine.counts_since_ms, Some(4));
    assert_eq!(f.disk()["replaced"]["same_key"], true);
    assert!(original.status().state.needs_sign_in());
    assert_eq!(
        original.status().pending.unwrap().step,
        MachineStep::Account
    );
    assert!(original.account_told(4).unwrap());
    assert_eq!(f.disk().get("replaced"), None);
}

#[test]
fn a_later_copy_keeps_the_replacement_timestamp_and_finish_advances_a_rewound_clock() {
    let f = Fixture::new();
    let original = f.load(Some(HERE));
    assert_eq!(original.facts().counts_since_ms, None);
    assert_eq!(original.facts().counts_again_ms, None);
    assert!(original.replaced(19, false).unwrap());
    let replaced = std::fs::read(&f.file).unwrap();
    assert!(!original.replaced(19, true).unwrap());
    assert!(!original.replaced(18, true).unwrap());
    assert_eq!(std::fs::read(&f.file).unwrap(), replaced);
    assert!(!original.status().replaced.unwrap().same_key);
    original.begin(MachineDecision::ReplacesOld, 2).unwrap();
    original.finish(3).unwrap();
    assert_eq!(original.status().state, MachineState::Ok);
    assert!(original.hold().is_none());
    assert_eq!(original.facts().counts_since_ms, Some(20));
    assert_eq!(original.facts().counts_again_ms, Some(20));
    drop(original);
    let copy = f.load(Some(ELSEWHERE));
    assert_eq!(copy.status().state, MachineState::Copied);
    copy.begin(MachineDecision::ReplacesOld, 3).unwrap();
    copy.finish(4).unwrap();
    assert_eq!(copy.status().state, MachineState::Ok);
    assert!(copy.hold().is_none());
    assert_eq!(copy.facts().counts_since_ms, Some(21));
    assert_eq!(copy.facts().counts_again_ms, Some(20));
    assert_eq!(f.disk()["counts_since_ms"], 21);
    assert_eq!(f.disk()["counts_again_ms"], 20);
}

#[test]
fn a_released_service_never_uses_a_replaced_computer_again() {
    let f = Fixture::new();
    f.load(Some(HERE)).replaced(5, true).unwrap();
    let before = f.disk();
    let replaced = f.released(HERE);
    assert!(matches!(
        replaced.begin(MachineDecision::ReplacesOld, 6),
        Err(Refusal::UseAgainNotYet)
    ));
    assert_eq!(f.disk(), before);

    // An older service took the choice, once up to the vault and once up to the sign-in.
    for finished in [false, true] {
        let older = f.load(Some(HERE));
        older.begin(MachineDecision::ReplacesOld, 6).unwrap();
        if finished {
            older.finish(7).unwrap();
            assert!(older.status().state.needs_sign_in());
        }
        let updated = f.released(HERE);
        assert_eq!(updated.status().state, MachineState::Replaced);
        assert_eq!(updated.status().pending, None);
        assert_eq!(f.disk().get("pending"), None);
        assert!(updated.finish(8).is_err());
        assert_eq!(updated.status().state, MachineState::Replaced);
    }

    let copy = f.released(ELSEWHERE);
    assert_eq!(copy.status().state, MachineState::Copied);
    assert!(matches!(
        copy.begin(MachineDecision::ReplacesOld, 9),
        Err(Refusal::UseAgainNotYet)
    ));
}

#[test]
fn a_released_service_lets_a_copy_replace_the_old_computer() {
    let f = Fixture::new();
    f.released(HERE);
    let copy = f.released(ELSEWHERE);
    copy.begin(MachineDecision::ReplacesOld, 1).unwrap();
    drop(copy);
    let copy = f.released(ELSEWHERE);
    copy.finish(2).unwrap();
    assert!(copy.hold().is_none());
    assert!(!copy.account_told(2).unwrap());
}
