use super::*;
use serde_json::json;

const OURS: &str = "1.5.0";

struct Fixture {
    _scratch: cortexkit_test_support::ScratchDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = cortexkit_test_support::ScratchDir::new("installed-ck");
        let root = fs::canonicalize(scratch.path()).unwrap().join("cortexkit");
        subc_os::create_private_directory_exclusive(&root).unwrap();
        fs::create_dir(root.join("cmd")).unwrap();
        fs::write(root.join("config-store.lock"), b"").unwrap();
        Self {
            _scratch: scratch,
            root,
        }
    }

    /// An installed `ck` with these bytes that the manifest records.
    fn recorded(version: &str) -> Self {
        let fixture = Self::new();
        fs::write(fixture.ck(), b"installed ck").unwrap();
        fixture.record(&files::digest(&fixture.ck()).unwrap().unwrap(), version);
        fixture
    }

    fn ck(&self) -> PathBuf {
        destination(&self.root)
    }

    fn manifest(&self) -> PathBuf {
        self.root.join("installer-manifest.json")
    }

    fn record(&self, sha256: &str, version: &str) {
        self.write_manifest(json!([{
            "kind": "managed-binary", "path": self.ck(), "component": "core",
            "sha256": sha256, "version": version,
        }]));
    }

    fn write_manifest(&self, rows: Value) {
        let manifest = json!({"schema_version": 1, "mutations": rows});
        fs::write(self.manifest(), manifest.to_string()).unwrap();
    }

    fn inspect(&self) -> Result<Installed, BootstrapError> {
        let refusal = freshness::preflight(&self.root).expect_err("this is no first install");
        inspect_for(&self.root, &Version::parse(OURS).unwrap(), &refusal)
    }

    fn assert_refused(&self, reason: &str) {
        let before = fs::read_dir(&self.root).unwrap().count();
        let error = self.inspect().expect_err(reason);
        assert_eq!(error.code(), "setup_unavailable", "{error}");
        assert!(!error.retry());
        assert_eq!(
            error.sentence(),
            "CortexKit's folder on this computer holds files that Setup doesn't know, so it changed nothing."
        );
        assert!(error.detail().contains(reason), "{error}");
        assert_eq!(fs::read_dir(&self.root).unwrap().count(), before);
    }
}

#[test]
fn the_installed_ck_continues_only_when_it_is_intact_and_not_older() {
    for (version, continues) in [
        (OURS, true),
        ("1.5.1", true),
        ("2.0.0", true),
        ("1.4.9", false),
        ("1.5.0-beta.1", false),
        ("unknown", false),
    ] {
        let fixture = Fixture::recorded(version);
        let expected = if continues {
            Installed::HandOver {
                sha256: files::digest(&fixture.ck()).unwrap().unwrap(),
            }
        } else {
            Installed::Replace { unfinished: false }
        };
        assert_eq!(fixture.inspect().unwrap(), expected, "{version}");
    }
}

#[test]
fn a_changed_or_missing_recorded_ck_is_replaced() {
    let changed = Fixture::recorded("2.0.0");
    fs::write(changed.ck(), b"somebody's own build").unwrap();
    let replace = Installed::Replace { unfinished: false };
    assert_eq!(changed.inspect().unwrap(), replace);

    let missing = Fixture::recorded("2.0.0");
    fs::remove_file(missing.ck()).unwrap();
    assert_eq!(missing.inspect().unwrap(), replace);
    fs::remove_dir(missing.root.join("cmd")).unwrap();
    assert_eq!(missing.inspect().unwrap(), replace);
}

#[test]
fn a_folder_that_is_not_ours_stays_refused() {
    let stray = Fixture::new();
    stray.assert_refused("no record of this installation");

    // A manifest without the installed `ck` doesn't make a foreign one ours.
    let foreign = Fixture::new();
    fs::write(foreign.ck(), b"another ck").unwrap();
    foreign.write_manifest(json!([]));
    foreign.assert_refused("no record of");
    assert_eq!(fs::read(foreign.ck()).unwrap(), b"another ck");

    let unreadable = Fixture::recorded(OURS);
    fs::write(unreadable.manifest(), b"{ half a manifest").unwrap();
    unreadable.assert_refused("invalid JSON");

    let folder = Fixture::recorded(OURS);
    fs::remove_file(folder.ck()).unwrap();
    fs::create_dir(folder.ck()).unwrap();
    folder.assert_refused("not a regular file");
}

#[test]
fn a_damaged_journal_stays_refused() {
    let fixture = Fixture::recorded(OURS);
    let journal = Journal::path(&fixture.manifest());
    fs::write(&journal, b"no journal record\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fixture.assert_refused("install journal");
    assert_eq!(fs::read(&journal).unwrap(), b"no journal record\n");
}

#[test]
fn an_unfinished_journal_is_left_to_a_new_enough_installed_ck() {
    for (version, expected) in [
        (OURS, None),
        ("1.0.0", Some(Installed::Replace { unfinished: true })),
    ] {
        let fixture = Fixture::recorded(version);
        drop(Journal::create(&fixture.manifest()).unwrap());
        let expected = expected.unwrap_or_else(|| Installed::HandOver {
            sha256: files::digest(&fixture.ck()).unwrap().unwrap(),
        });
        assert_eq!(fixture.inspect().unwrap(), expected, "{version}");
        assert!(Journal::exists(&fixture.manifest()).unwrap());
    }
}

/// The new `ck` is in place, but the manifest still names the one before it.
#[test]
fn a_placed_ck_counts_with_the_version_from_its_journal() {
    let fixture = Fixture::recorded("1.0.0");
    let new = fixture.root.with_file_name("downloaded");
    fs::write(&new, b"new ck").unwrap();
    let mut journal = Journal::create(&fixture.manifest()).unwrap();
    files::bootstrap(
        &mut journal,
        &fixture.ck(),
        &new,
        "a".repeat(64),
        OURS.into(),
        None,
    )
    .unwrap();
    drop(journal);
    assert_eq!(
        fixture.inspect().unwrap(),
        Installed::HandOver {
            sha256: files::digest(&new).unwrap().unwrap()
        }
    );
}

#[cfg(unix)]
#[test]
fn a_linked_ck_stays_refused() {
    let fixture = Fixture::recorded(OURS);
    let elsewhere = fixture.root.with_file_name("elsewhere");
    fs::rename(fixture.ck(), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, fixture.ck()).unwrap();
    fixture.assert_refused("not a regular file");
    assert_eq!(fs::read(elsewhere).unwrap(), b"installed ck");
}

#[test]
fn the_record_names_the_platform_of_the_installation() {
    let root = cortexkit_test_support::ScratchDir::new("installed-platform");
    assert_eq!(recorded_platform(root.path()), None);
    let record = root.join("installer-manifest.json");
    fs::write(&record, "{").unwrap();
    assert_eq!(recorded_platform(root.path()), None);
    let inventory = Inventory::empty(record.clone(), "windows-arm64");
    fs::write(&record, inventory.serialized()).unwrap();
    assert_eq!(
        recorded_platform(root.path()).as_deref(),
        Some("windows-arm64")
    );
}
