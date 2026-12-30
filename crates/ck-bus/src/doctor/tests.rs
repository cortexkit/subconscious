use super::*;

use std::{fs, path::PathBuf, time::SystemTime};

use crate::bootstrap::store::{AccountRecord, ACCOUNT_FILE, FED_ACCOUNT_FILE, OWN_USERS_FILE};
use crate::issuance::high_water::HIGH_WATER_FILE;

const MACHINE: &str = "0123456789abcdef0123456789abcdef";

struct Fixture {
    home: tempfile::TempDir,
    root: PathBuf,
    nats: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join("cortexkit");
        Self {
            home,
            root: data.join("ckbus"),
            nats: data.join("nats"),
        }
    }

    fn initialized() -> Self {
        let fixture = Self::new();
        fs::create_dir_all(&fixture.root).unwrap();
        fs::create_dir_all(&fixture.nats).unwrap();
        // The server-files check only checks for the two files, not their config.
        fs::write(fixture.nats.join(SERVER_CONF_FILE), b"server fixture").unwrap();
        fs::write(fixture.nats.join(OPERATOR_JWT_FILE), b"operator fixture").unwrap();
        Store::new(fixture.root.clone())
            .write_account(&AccountRecord {
                machine_id: MACHINE.into(),
                acct: format!("box_{MACHINE}"),
                account_public: nkeys::KeyPair::new_account().public_key(),
            })
            .unwrap();
        fixture
    }

    fn write(&self, name: &str, data: &str) {
        fs::write(self.root.join(name), data).unwrap();
    }

    fn journal(&self) -> PathBuf {
        self.root.join(format!("handoff-v1-{MACHINE}.sqlite3"))
    }

    fn checked(&self) -> Vec<Finding> {
        check(&self.root).unwrap()
    }

    fn expect_finding(&self, id: &str, severity: Severity) -> Finding {
        let mut findings = self.checked();
        assert_eq!(findings.len(), 1, "{findings:?}");
        let finding = findings.remove(0);
        assert_eq!(finding.id().as_str(), id);
        assert_eq!(finding.severity(), severity);
        finding
    }
}

#[test]
fn doctor_reports_an_uninitialized_bus() {
    let fixture = Fixture::new();
    fixture.expect_finding("state.not_initialized", Severity::Info);
    assert_eq!(fs::read_dir(fixture.home.path()).unwrap().count(), 0);
}

#[test]
fn doctor_reports_a_damaged_account() {
    let fixture = Fixture::initialized();
    fixture.write(ACCOUNT_FILE, r#"{"machine_id":"not-a-machine"}"#);
    fixture.expect_finding("account.record_damaged", Severity::Error);
}

#[test]
fn doctor_reports_an_unreadable_access_record() {
    let fixture = Fixture::initialized();
    fixture.write(HIGH_WATER_FILE, "[]");
    fixture.expect_finding("access.record_damaged", Severity::Error);
}

#[test]
fn doctor_counts_damaged_access_entries() {
    let fixture = Fixture::initialized();
    fixture.write(
        HIGH_WATER_FILE,
        r#"{"first.g1":{"epoch":7},"second.g1":{},"third.g1":{"epoch":18446744073709551615}}"#,
    );
    let finding = fixture.expect_finding("access.entries_damaged", Severity::Warning);
    assert_eq!(
        finding.evidence(),
        &[evidence("count", EvidenceValue::Count(2))]
    );
}

#[test]
fn doctor_reports_unreadable_past_sign_ins() {
    let fixture = Fixture::initialized();
    fixture.write(
        OWN_USERS_FILE,
        r#"{"box":[16],"system":[],"pending_revocation":[]}"#,
    );
    fixture.expect_finding("access.past_users_unreadable", Severity::Warning);
}

#[test]
fn doctor_reports_a_damaged_sharing_account() {
    let fixture = Fixture::initialized();
    fixture.write(FED_ACCOUNT_FILE, "{}");
    fixture.expect_finding("sharing.account_damaged", Severity::Error);
}

#[test]
fn doctor_warns_about_a_damaged_hub_record() {
    let fixture = Fixture::initialized();
    fixture.write(record::HUB_RECORD_FILE, "{}");
    fixture.expect_finding("sharing.hub_record_damaged", Severity::Warning);
}

#[test]
fn doctor_reports_a_damaged_queue_header() {
    let fixture = Fixture::initialized();
    fs::write(fixture.journal(), b"not SQLite").unwrap();
    fixture.expect_finding("sharing.queue_damaged", Severity::Error);
}

#[test]
fn doctor_reports_only_required_local_server_files_missing() {
    let fixture = Fixture::initialized();
    for leaf in [SERVER_CONF_FILE, OPERATOR_JWT_FILE] {
        fs::remove_file(fixture.nats.join(leaf)).unwrap();
        let finding = fixture.expect_finding("server.files_missing", Severity::Error);
        assert_eq!(finding.evidence().len(), 1);
        assert_eq!(
            finding.evidence()[0].value(),
            &EvidenceValue::Code(leaf.into())
        );
        fs::write(fixture.nats.join(leaf), b"restored").unwrap();
    }
    assert!(fixture.checked().is_empty());
}

#[test]
fn doctor_skips_queue_header_when_a_sidecar_exists() {
    let fixture = Fixture::initialized();
    let journal = fixture.journal();
    fs::write(&journal, b"would be reported as damaged if opened").unwrap();
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = journal.as_os_str().to_os_string();
        sidecar.push(suffix);
        fs::write(&sidecar, b"").unwrap();
        fixture.expect_finding("store.in_use", Severity::Info);
        fs::remove_file(sidecar).unwrap();
    }
    fixture.expect_finding("sharing.queue_damaged", Severity::Error);
}

#[test]
fn doctor_accepts_a_healthy_folder_and_does_not_inspect_link_history() {
    let fixture = Fixture::initialized();
    let db = rusqlite::Connection::open(fixture.journal()).unwrap();
    db.execute_batch("CREATE TABLE fixture (value INTEGER)")
        .unwrap();
    drop(db);
    fixture.write("last_linked_hub.json", "unreadable history");
    assert!(fixture.checked().is_empty());
}

#[cfg(unix)]
#[test]
fn doctor_does_not_follow_links_out_of_the_data_folder() {
    let fixture = Fixture::initialized();
    // A linked account would parse as healthy if the check read outside data.
    let outside = tempfile::tempdir().unwrap();
    let account = fixture.root.join(ACCOUNT_FILE);
    let target = outside.path().join(ACCOUNT_FILE);
    fs::copy(&account, &target).unwrap();
    fs::remove_file(&account).unwrap();
    std::os::unix::fs::symlink(&target, &account).unwrap();
    fixture.expect_finding("account.record_damaged", Severity::Error);
    // An ancestor symlink must also be refused, before attempting any reads.
    fs::rename(&fixture.root, outside.path().join("store")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("store"), &fixture.root).unwrap();
    assert!(check(&fixture.root).is_err());
}

/// People move the whole data folder to another disk and leave a link behind.
#[cfg(unix)]
#[test]
fn doctor_reads_a_data_folder_that_is_a_link() {
    let fixture = Fixture::initialized();
    let data = fixture.root.parent().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let moved = elsewhere.path().join("data");
    fs::rename(data, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, data).unwrap();
    assert!(fixture.checked().is_empty());
    fs::remove_file(moved.join("nats").join(SERVER_CONF_FILE)).unwrap();
    assert!(!fixture.checked().is_empty(), "it looked into the folder");
}

#[test]
fn doctor_preserves_folder_contents_and_modification_timestamps() {
    fn snapshot(dir: &Path) -> Vec<(PathBuf, SystemTime, Option<Vec<u8>>)> {
        let mut entries = vec![(
            dir.to_path_buf(),
            dir.metadata().unwrap().modified().unwrap(),
            None,
        )];
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                entries.extend(snapshot(&path));
            } else {
                entries.push((
                    path.clone(),
                    path.metadata().unwrap().modified().unwrap(),
                    Some(fs::read(path).unwrap()),
                ));
            }
        }
        entries.sort();
        entries
    }
    let fixture = Fixture::initialized();
    fixture.write("account.json.tmp", "unfinished write");
    fixture.write(HIGH_WATER_FILE, r#"{"fixture.g1":{"epoch":2}}"#);
    let db = rusqlite::Connection::open(fixture.journal()).unwrap();
    db.execute_batch("CREATE TABLE fixture (value INTEGER)")
        .unwrap();
    drop(db);
    let before = snapshot(fixture.home.path());
    assert!(fixture.checked().is_empty());
    assert_eq!(snapshot(fixture.home.path()), before);
}
