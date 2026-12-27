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
    assert!(f.load(None).hold().is_none());
    let unreadable = MachineCopy::load(
        f.file.clone(),
        f.id.clone(),
        Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    );
    assert_eq!(unreadable.status().state, MachineState::NoSystemId);
    assert!(unreadable.hold().is_none());
    assert_eq!(std::fs::read(&f.file).unwrap(), replaced);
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
    assert_eq!(original.facts().counts_since_ms, Some(20));
    assert_eq!(original.facts().counts_again_ms, Some(20));
    drop(original);
    let copy = f.load(Some(ELSEWHERE));
    assert_eq!(copy.status().state, MachineState::Copied);
    copy.begin(MachineDecision::ReplacesOld, 3).unwrap();
    copy.finish(4).unwrap();
    assert_eq!(copy.facts().counts_since_ms, Some(21));
    assert_eq!(copy.facts().counts_again_ms, Some(20));
    assert_eq!(f.disk()["counts_since_ms"], 21);
    assert_eq!(f.disk()["counts_again_ms"], 20);
}
