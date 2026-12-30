use std::io::{Seek, SeekFrom, Write};

use cortexkit_test_support::ScratchDir;

use super::*;

#[test]
fn refuses_an_orphan_wal_instead_of_recording_absence() {
    let root = ScratchDir::new("orphan-store-sidecar");
    fs::write(root.join("store.db-wal"), b"recovery material").unwrap();
    let error = plan(
        &root,
        &StoreFormats::new(),
        &StoreFormats::from([("store.db".into(), 1)]),
    )
    .unwrap_err();
    assert!(
        error.contains("sidecar exists without the main database"),
        "{error}"
    );
}

#[test]
fn capture_respects_a_rollback_mode_writers_lock_without_sidecars() {
    let root = ScratchDir::new("rollback-mode-store-writer");
    let db = root.join("store.db");
    let writer = create_db(&db);
    writer
        .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
        .unwrap();
    assert!(!sidecar(&db, "-journal").exists());
    let plan = plan(
        &root,
        &StoreFormats::new(),
        &StoreFormats::from([("store.db".into(), 1)]),
    )
    .unwrap();
    let error = plan.capture(&root.join("saved")).unwrap_err();
    assert!(error.contains("locked"), "{error}");
}

#[cfg(unix)]
#[test]
fn captures_a_stopped_wal_store_through_a_symlinked_ancestor() {
    let root = ScratchDir::new("stopped-wal-store");
    let actual = root.join("actual");
    let module = actual.join("module");
    fs::create_dir_all(&module).unwrap();
    let alias = root.join("configured-data-home");
    std::os::unix::fs::symlink(&actual, &alias).unwrap();

    let source = module.join("source.db");
    let writer = create_db(&source);
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; INSERT INTO messages VALUES ('checkpointed WAL'); PRAGMA wal_checkpoint(TRUNCATE);",
    ).unwrap();
    drop(writer);
    // Some SQLite builds keep empty sidecars after close. Copy only the fully
    // checkpointed main file to model a clean stop that left no sidecars.
    let stopped = module.join("stopped.db");
    fs::copy(source, &stopped).unwrap();
    assert!(!sidecar(&stopped, "-wal").exists() && !sidecar(&stopped, "-shm").exists());

    let capture = plan(
        &alias.join("module"),
        &formats([]),
        &formats([("stopped.db", 2)]),
    )
    .unwrap()
    .capture(&alias.join("saved"))
    .unwrap();
    let store = &capture.stores[0];
    assert_eq!(store.target, stopped.canonicalize().unwrap());
    let saved = store.snapshot.as_ref().unwrap();
    assert_eq!(saved, &actual.canonicalize().unwrap().join("saved/0.db"));
    let snapshot = open_store_reader(saved).unwrap();
    let count = snapshot
        .query_row(
            "SELECT count(*) FROM messages WHERE body = 'checkpointed WAL'",
            [],
            |row| row.get::<_, u32>(0),
        )
        .unwrap();
    assert_eq!(count, 1);

    // Only the ancestor may be resolved. The database leaf is not followed.
    let link = module.join("redirected.db");
    std::os::unix::fs::symlink(&stopped, &link).unwrap();
    assert!(open_store_reader(&alias.join("module/redirected.db")).is_err());
}

fn formats<const N: usize>(entries: [(&str, u32); N]) -> StoreFormats {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
}

fn create_db(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE messages (body TEXT NOT NULL); INSERT INTO messages VALUES ('before');",
    )
    .unwrap();
    db
}

fn snapshot_root(scratch: &ScratchDir) -> PathBuf {
    // SQLite's no-follow opens need real paths, not a macOS temp path through
    // the /var symlink. Upgrade resolves the store and journal roots first.
    scratch.path().canonicalize().unwrap()
}

#[test]
fn reads_installed_formats_without_requiring_the_additive_field() {
    let mut row = serde_json::json!({"kind":"managed-binary", "version":"1.0.0"});
    assert_eq!(installed_formats(&row), formats([]));
    row["stores"] = serde_json::json!({"store.db":7});
    assert_eq!(installed_formats(&row), formats([("store.db", 7)]));
    row["stores"] = serde_json::json!({"store.db":0});
    assert_eq!(installed_formats(&row), formats([]));
}

#[test]
fn selects_changed_and_unknown_formats_and_records_absence() {
    let root = ScratchDir::new("store-format-selection");
    let dir = snapshot_root(&root);
    let module = dir.join("module");
    fs::create_dir(&module).unwrap();
    for file in ["changed.db", "same.db", "unknown.db", "undeclared.db"] {
        create_db(&module.join(file));
    }
    let installed = formats([("changed.db", 1), ("same.db", 2), ("absent.db", 2)]);
    let declared = formats([
        ("changed.db", 2),
        ("same.db", 2),
        ("unknown.db", 2),
        ("absent.db", 2),
    ]);
    let staged = dir.join("staging");

    let plan = plan(&module, &installed, &declared).unwrap();
    let size = |name| fs::metadata(module.join(name)).unwrap().len();
    assert_eq!(plan.backup_bytes, size("changed.db") + size("unknown.db"));
    let captured = plan.capture(&staged).unwrap();
    let entries: Vec<_> = captured
        .stores
        .iter()
        .map(|entry| {
            (
                entry.target.file_name().unwrap().to_str().unwrap(),
                entry.snapshot.is_some(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [
            ("absent.db", false),
            ("changed.db", true),
            ("unknown.db", true)
        ]
    );
    assert!(!module.join("absent.db").exists());
    drop(captured);
    assert!(!staged.exists());
}

#[test]
fn no_formats_give_no_store_steps_or_staging_directory() {
    let root = ScratchDir::new("no-declared-formats");
    let stages = root.join("unused");
    let plan = plan(root.path(), &formats([("old.db", 2)]), &formats([])).unwrap();
    assert_eq!(plan.backup_bytes, 0);
    assert!(plan.capture(&stages).unwrap().stores.is_empty());
    assert!(!stages.exists());
}

#[test]
fn captures_committed_wal_rows_with_owner_only_permissions() {
    let root = ScratchDir::new("wal-store-snapshot");
    let dir = snapshot_root(&root);
    let name = "store #%'é.db";
    let source = dir.join(name);
    let writer = create_db(&source);
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT INTO messages VALUES ('wal commit');").unwrap();
    let wal = sidecar(&source, "-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 32);
    // Prove the fixture really needs the WAL: ignoring it loses the commit.
    let no_wal = root.join("no-wal.db");
    fs::copy(&source, &no_wal).unwrap();
    let main_only = open_store_reader(&no_wal).unwrap();
    assert_eq!(
        main_only
            .query_row("SELECT count(*) FROM messages", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    drop(main_only);

    let plan = plan(&dir, &formats([]), &formats([(name, 2)])).unwrap();
    assert_eq!(
        plan.backup_bytes,
        fs::metadata(&source).unwrap().len() + fs::metadata(wal).unwrap().len()
    );
    let captured = plan.capture(&dir.join("saved space's %")).unwrap();
    let snapshot = captured.stores[0].snapshot.as_ref().unwrap();
    let saved = open_store_reader(snapshot).unwrap();
    let mut query = saved
        .prepare("SELECT body FROM messages ORDER BY rowid")
        .unwrap();
    let rows = query
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, ["before", "wal commit"]);

    let file = File::open(snapshot).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    #[cfg(windows)]
    subc_os::windows_acl::verify_owner_only(&file).unwrap();
    // Keep the live store's writer open through capture and inspection.
    drop(writer);
}

#[cfg(windows)]
#[test]
fn vacuum_writes_to_a_precreated_owner_only_windows_file() {
    let root = ScratchDir::new("store-snapshot-windows");
    // Use the same verbatim Windows path spelling as the upgrade snapshot.
    let dir = root.path().canonicalize().unwrap();
    let source = dir.join("source.db");
    let output = dir.join("snapshot.db");
    drop(create_db(&source));
    let mut reader = open_store_reader(&source).unwrap();

    vacuum_into(&source, &mut reader, &output, None).unwrap();

    subc_os::windows_acl::verify_owner_only(&File::open(&output).unwrap()).unwrap();
    let snapshot = open_store_reader(&output).unwrap();
    assert_eq!(
        snapshot
            .query_row("SELECT body FROM messages", [], |row| row
                .get::<_, String>(0))
            .unwrap(),
        "before"
    );
}

#[test]
fn recovery_journal_uses_read_only_and_does_not_fall_back() {
    let root = ScratchDir::new("locked-store-snapshot");
    let source = root.join("store.db");
    let writer = create_db(&source);
    writer.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE; INSERT INTO messages VALUES ('not committed');").unwrap();
    assert!(sidecar(&source, "-journal").is_file());
    let staging = root.join("staging");
    let plan = plan(root.path(), &formats([]), &formats([("store.db", 1)])).unwrap();
    let refusal = plan.capture(&staging).unwrap_err();
    assert!(refusal.contains("store.db: mode=ro:"), "{refusal}");
    assert!(!staging.exists());
    writer.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn non_sqlite_store_refuses_capture_even_when_its_format_is_unchanged() {
    let root = ScratchDir::new("non-sqlite-store");
    create_db(&root.join("first.db"));
    let staged = root.join("staging");
    let declared = formats([("first.db", 2), ("invalid.db", 2)]);
    let installed = formats([("invalid.db", 2)]);
    for bytes in [&b"this isn't SQLite"[..], &b""[..]] {
        fs::write(root.join("invalid.db"), bytes).unwrap();
        let plan = plan(root.path(), &installed, &declared).unwrap();
        let refusal = plan.capture(&staged).unwrap_err();
        assert!(refusal.contains("invalid.db"), "{refusal}");
        assert!(!staged.exists());
        assert_eq!(fs::read(root.join("invalid.db")).unwrap(), bytes);
    }
}

#[test]
fn failed_vacuum_removes_the_entire_staged_batch() {
    let root = ScratchDir::new("failed-vacuum-cleanup");
    let dir = snapshot_root(&root);
    create_db(&dir.join("first.db"));
    let broken = dir.join("last.db");
    let db = create_db(&broken);
    let page_size: u32 = db
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    let page: u32 = db
        .query_row(
            "SELECT rootpage FROM sqlite_schema WHERE name = 'messages'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(page > 1, "leave the schema page intact for preflight");
    drop(db);
    let mut file = fs::OpenOptions::new().write(true).open(&broken).unwrap();
    file.seek(SeekFrom::Start(u64::from(page - 1) * u64::from(page_size)))
        .unwrap();
    file.write_all(&[0]).unwrap();
    drop(file);
    let stages = dir.join("staging");
    let plan = plan(
        &dir,
        &formats([]),
        &formats([("first.db", 1), ("last.db", 1)]),
    )
    .unwrap();
    let refusal = plan.capture(&stages).unwrap_err();
    assert!(refusal.contains("last.db: could not snapshot"), "{refusal}");
    assert!(!stages.exists());
}

#[cfg(unix)]
#[test]
fn rechecks_ancestors_between_size_estimate_and_capture() {
    let root = ScratchDir::new("store-ancestor-changed");
    let declared = formats([("nested/store.db", 2)]);
    let outside = root.join("other-module");
    fs::create_dir(&outside).unwrap();
    let stages = root.join("staging");
    let estimated = plan(root.path(), &formats([]), &declared).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("nested")).unwrap();
    let estimate_refusal = plan(root.path(), &formats([]), &declared).unwrap_err();
    let capture_refusal = estimated.capture(&stages).unwrap_err();
    assert!(
        capture_refusal.ends_with("nested: symlink or reparse point"),
        "{capture_refusal}"
    );
    assert_eq!(capture_refusal, estimate_refusal);
    assert!(!stages.exists());
}
