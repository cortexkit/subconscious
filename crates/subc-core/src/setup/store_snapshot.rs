use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{value::to_raw_value, Value};

use super::{
    install_journal::is_reparse_point,
    release_stores::{decode, resolve_store_path, StoreFormats},
};
use crate::window::update::StoreAnchor;

#[cfg(test)]
thread_local! {
    pub(super) static SQLITE_READS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[derive(Clone, Debug)]
pub(super) struct StorePlan {
    data_folder: PathBuf,
    candidates: Vec<Candidate>,
    pub(super) backup_bytes: u64,
}

#[derive(Clone, Debug)]
struct Candidate {
    relative: String,
    format_unchanged: bool,
}

#[derive(Debug)]
pub(super) struct CapturedStore {
    pub(super) target: PathBuf,
    pub(super) relative: String,
    pub(super) captured_ms: u64,
    /// `None` means the declared store did not exist at capture time.
    pub(super) snapshot: Option<PathBuf>,
    pub(super) damaged: bool,
}

#[derive(Debug)]
pub(super) struct CapturedStores {
    staging: Option<PathBuf>,
    pub(super) stores: Vec<CapturedStore>,
    /// The checked capture proved damage but could not save a SQLite copy.
    pub(super) damaged: BTreeSet<String>,
}

#[derive(Debug)]
pub(super) struct RefreshCopies {
    pub(super) folder: PathBuf,
    pub(super) capture: CapturedStores,
    pub(super) absent: Vec<Option<StoreAnchor>>,
}

impl RefreshCopies {
    fn new(folder: &Path, capture: CapturedStores) -> Result<Self, String> {
        let absent = capture
            .stores
            .iter()
            .map(|store| {
                if store.snapshot.is_none() {
                    StoreAnchor::capture(&store.target).map(Some)
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            folder: folder.to_owned(),
            capture,
            absent,
        })
    }

    pub(super) fn check(&self) -> Result<(), String> {
        for copy in self
            .capture
            .stores
            .iter()
            .filter(|store| !store.damaged)
            .filter_map(|store| store.snapshot.as_deref())
        {
            finish_stopped_store(copy)?;
        }
        Ok(())
    }
}

impl Drop for CapturedStores {
    fn drop(&mut self) {
        if let Some(staging) = &self.staging {
            let _ = fs::remove_dir_all(staging);
        }
    }
}

/// Missing or unreadable formats in the installed row are not evidence of a
/// match with the new release.
pub(super) fn installed_formats(row: &Value) -> StoreFormats {
    row.get("stores")
        .and_then(|value| to_raw_value(value).ok())
        .and_then(|raw| decode(&raw).ok())
        .unwrap_or_default()
}

/// Estimate snapshot bytes without opening SQLite or writing to disk.
pub(super) fn plan(
    data_folder: &Path,
    installed: &StoreFormats,
    declared: &StoreFormats,
) -> Result<StorePlan, String> {
    let mut plan = StorePlan {
        data_folder: data_folder.to_path_buf(),
        candidates: Vec::new(),
        backup_bytes: 0,
    };
    for (relative, format) in declared {
        let candidate = Candidate {
            relative: relative.clone(),
            format_unchanged: installed.get(relative) == Some(format),
        };
        let store = inspect_store(data_folder, relative)?;
        if !candidate.format_unchanged {
            plan.backup_bytes = plan.backup_bytes.saturating_add(store.bytes.unwrap_or(0));
        }
        plan.candidates.push(candidate);
    }
    Ok(plan)
}

impl StorePlan {
    pub(super) fn data_folder(&self) -> &Path {
        &self.data_folder
    }

    /// The same databases in another data folder.
    pub(super) fn in_folder(mut self, data_folder: PathBuf) -> Self {
        self.data_folder = data_folder;
        self
    }

    /// Whether the new version changes the format of a database, or brings one.
    pub(super) fn changes_a_format(&self) -> bool {
        self.candidates
            .iter()
            .any(|candidate| !candidate.format_unchanged)
    }

    /// Capture only the files of stores whose writers have all stopped. If a
    /// clone is unavailable and ordinary copying would take too much space,
    /// return `None` so the caller can release its first copies before retrying.
    pub(super) fn capture_stopped(
        &self,
        staging: &Path,
        damaged: &BTreeSet<String>,
        allow_copy: impl FnOnce(u64) -> bool,
    ) -> Result<Option<RefreshCopies>, String> {
        let captured_ms = super::upgrade_backup::now_ms();
        let inspected = self
            .candidates
            .iter()
            .map(|candidate| {
                inspect_store(&self.data_folder, &candidate.relative)
                    .map(|store| (candidate, store))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let bytes = inspected
            .iter()
            .filter(|(candidate, _)| !candidate.format_unchanged)
            .fold(0_u64, |total, (_, store)| {
                total.saturating_add(store.bytes.unwrap_or(0))
            });
        let allow_copy = allow_copy(bytes);
        let directory = canonical_store_file(staging)?;
        subc_os::create_private_directory_exclusive(&directory)
            .map_err(|error| at(&directory, error))?;
        let mut capture = CapturedStores {
            staging: Some(directory.clone()),
            stores: Vec::new(),
            damaged: BTreeSet::new(),
        };
        let parent = subc_os::open_directory_nofollow_all(&directory)
            .map_err(|error| at(&directory, error))?;
        for (index, (candidate, store)) in inspected.into_iter().enumerate() {
            let snapshot = match store.bytes {
                None => None,
                Some(_) if candidate.format_unchanged => continue,
                Some(_) => {
                    let output = directory.join(format!("{index}.db"));
                    for suffix in ["", "-wal", "-journal"] {
                        let source = sidecar(&store.path, suffix);
                        if !suffix.is_empty() && file_size(&source)?.is_none() {
                            continue;
                        }
                        let leaf = sidecar(&output, suffix);
                        if !subc_os::clone_or_copy_private_at(
                            &source,
                            &parent,
                            leaf.file_name().expect("snapshot leaf"),
                            allow_copy,
                        )
                        .map_err(|error| at(&source, error))?
                        {
                            return Ok(None);
                        }
                    }
                    Some(output)
                }
            };
            capture.stores.push(CapturedStore {
                target: store.path,
                relative: candidate.relative.clone(),
                captured_ms,
                snapshot,
                damaged: damaged.contains(&candidate.relative),
            });
        }
        RefreshCopies::new(&self.data_folder, capture).map(Some)
    }

    /// The supervisor cannot always prove the writers have stopped. Use
    /// SQLite's transactional copy in that case, even if no writer is visible.
    pub(super) fn capture_checked(&self, staging: &Path) -> Result<RefreshCopies, String> {
        RefreshCopies::new(&self.data_folder, self.capture_for_run(staging, None)?)
    }

    /// Capture after backup is accepted and before changing the install. Pass
    /// an unused staging path on the journal's filesystem so the copies can
    /// be moved into the journal. Dropping the result removes any copies not moved.
    #[cfg(test)]
    pub(super) fn capture(&self, staging: &Path) -> Result<CapturedStores, String> {
        self.capture_for_run(staging, None)
    }

    pub(super) fn capture_for_run(
        &self,
        staging: &Path,
        run: Option<&super::update_run::UpdateRun>,
    ) -> Result<CapturedStores, String> {
        let staging = std::path::absolute(staging).map_err(|error| at(staging, error))?;
        let mut captured = CapturedStores {
            staging: None,
            stores: Vec::new(),
            damaged: BTreeSet::new(),
        };
        let mut preparations = Vec::new();
        for candidate in &self.candidates {
            if let Some(run) = run {
                run.check_stop()?;
            }
            let captured_ms = super::upgrade_backup::now_ms();
            let store = inspect_store(&self.data_folder, &candidate.relative)?;
            if store.bytes.is_none() {
                preparations.push((candidate.relative.clone(), store.path, None, captured_ms));
                continue;
            }
            if !candidate.format_unchanged {
                let db = match store.open(true) {
                    Ok(db) => db,
                    Err(SnapshotError::Damaged(_)) => {
                        captured.damaged.insert(candidate.relative.clone());
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                preparations.push((
                    candidate.relative.clone(),
                    store.path,
                    Some(db),
                    captured_ms,
                ));
            }
        }

        for (index, (relative, target, reader, captured_ms)) in preparations.into_iter().enumerate()
        {
            let snapshot = if let Some(mut reader) = reader {
                let directory = match &captured.staging {
                    Some(directory) => directory,
                    None => {
                        // The SQLite connection rejects symlinks, including
                        // ancestors of a VACUUM INTO destination. Resolve the
                        // staging parent, then create the output privately.
                        let directory = canonical_store_file(&staging)?;
                        subc_os::create_private_directory_exclusive(&directory)
                            .map_err(|error| at(&directory, error))?;
                        captured.staging.insert(directory)
                    }
                };
                let output = directory.join(format!("{index}.db"));
                match vacuum_into(&target, &mut reader, &output, run) {
                    Ok(()) => (),
                    Err(SnapshotError::Damaged(_)) => {
                        captured.damaged.insert(relative);
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                Some(output)
            } else {
                None
            };
            captured.stores.push(CapturedStore {
                target,
                relative,
                snapshot,
                damaged: false,
                captured_ms,
            });
        }
        Ok(captured)
    }
}

/// A live probe never falls back to a read-write connection. SQLite reads the
/// WAL with its normal locks; an unavailable or busy store proves nothing.
pub(super) fn damaged_live(data_folder: &Path, relative: &str) -> bool {
    let result = (|| {
        let store = inspect_store(data_folder, relative)?;
        if store.bytes.is_none() {
            return Ok(());
        }
        let db = store.open(false)?;
        check_connection(&store.path, &db)
    })();
    matches!(result, Err(SnapshotError::Damaged(_)))
}

#[derive(Debug)]
pub(crate) enum SnapshotError {
    Damaged(String),
    Other(String),
}

impl SnapshotError {
    pub(crate) fn is_damaged(&self) -> bool {
        matches!(self, Self::Damaged(_))
    }

    fn sqlite(path: &Path, context: &str, error: rusqlite::Error) -> Self {
        let message = at(path, format!("{context}{error}"));
        if matches!(error, rusqlite::Error::SqliteFailure(failure, _)
            if matches!(failure.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
        {
            Self::Damaged(message)
        } else {
            Self::Other(message)
        }
    }
}

impl From<String> for SnapshotError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<SnapshotError> for String {
    fn from(error: SnapshotError) -> Self {
        match error {
            SnapshotError::Damaged(message) | SnapshotError::Other(message) => message,
        }
    }
}

struct Store {
    path: PathBuf,
    /// Main file plus WAL and rollback journal, if the main file exists.
    bytes: Option<u64>,
}

fn inspect_store(data_folder: &Path, relative: &str) -> Result<Store, String> {
    let path = resolve_store_path(data_folder, relative)?;
    let wal = file_size(&sidecar(&path, "-wal"))?;
    let journal = file_size(&sidecar(&path, "-journal"))?;
    // SQLite's read-only WAL reader can open the shared-memory sidecar too.
    let shm = file_size(&sidecar(&path, "-shm"))?;
    let bytes = file_size(&path)?.map(|bytes| {
        bytes
            .saturating_add(wal.unwrap_or(0))
            .saturating_add(journal.unwrap_or(0))
    });
    if bytes.is_none() && (wal.is_some() || journal.is_some() || shm.is_some()) {
        return Err(at(&path, "SQLite sidecar exists without the main database"));
    }
    Ok(Store { path, bytes })
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn file_size(path: &Path) -> Result<Option<u64>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !is_reparse_point(&meta) => Ok(Some(meta.len())),
        Ok(_) => Err(at(
            path,
            "expected a regular file, not a link or reparse point",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(at(path, error)),
    }
}

impl Store {
    fn open(&self, allow_read_write: bool) -> Result<Connection, SnapshotError> {
        let db = open_store_reader(&self.path, allow_read_write)?;
        let pages = db
            .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
            .map_err(|error| SnapshotError::sqlite(&self.path, "", error))?;
        // SQLite treats a zero-length file as a new database. It is not a
        // store we can restore, and must not be turned into one by VACUUM.
        if pages == 0 {
            return Err(at(&self.path, "not a SQLite database").into());
        }
        Ok(db)
    }
}

pub(crate) fn canonical_store_file(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| at(path, "store has no parent"))?;
    let name = path
        .file_name()
        .ok_or_else(|| at(path, "store has no name"))?;
    let parent = fs::canonicalize(parent).map_err(|error| at(parent, error))?;
    Ok(parent.join(name))
}

pub(crate) fn open_store_reader(
    path: &Path,
    allow_read_write: bool,
) -> Result<Connection, SnapshotError> {
    #[cfg(test)]
    SQLITE_READS.with(|count| {
        let (opens, checks) = count.get();
        count.set((opens + 1, checks));
    });
    let target = canonical_store_file(path)?;
    let anchor = StoreAnchor::capture(&target)?;
    let mut uri = String::from("file:");
    for byte in path_text(&target)?.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.') {
            uri.push(char::from(byte));
        } else {
            write!(&mut uri, "%{byte:02X}").expect("write to String");
        }
    }
    let open_and_probe = |mode, flags| {
        let reader = Connection::open_with_flags(
            format!("{uri}?mode={mode}"),
            flags
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        if !allow_read_write {
            reader.busy_timeout(std::time::Duration::ZERO)?;
        }
        // SQLite can defer opening the WAL until the first read transaction.
        reader.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
            row.get::<_, i64>(0)
        })?;
        Ok::<_, rusqlite::Error>(reader)
    };
    anchor.verify(&canonical_store_file(path)?)?;
    match open_and_probe("ro", OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(reader) => Ok(reader),
        Err(error) => {
            let could_not_open_wal = matches!(&error, rusqlite::Error::SqliteFailure(failure, _)
                if matches!(failure.code, ErrorCode::CannotOpen | ErrorCode::ReadOnly));
            if !allow_read_write || !could_not_open_wal || !has_wal_header(&target)? {
                return Err(SnapshotError::sqlite(path, "mode=ro: ", error));
            }
            anchor.verify(&canonical_store_file(path)?)?;
            for suffix in ["-wal", "-shm", "-journal"] {
                file_size(&sidecar(&target, suffix))?;
            }
            // A stopped WAL store may have no shared-memory file. Opening the
            // existing DB read-write lets SQLite manage its WAL and locks. The
            // reader is used only for reads or VACUUM INTO a private destination,
            // not to write application data or remove the source's sidecars.
            open_and_probe("rw", OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|error| SnapshotError::sqlite(path, "mode=rw: ", error))
        }
    }
}

fn has_wal_header(path: &Path) -> Result<bool, String> {
    use std::io::Read;
    let mut file = subc_os::open_regular_nofollow_all(path).map_err(|error| at(path, error))?;
    let mut header = [0_u8; 20];
    match file.read_exact(&mut header) {
        // SQLite file format read/write version bytes are both 2 for WAL.
        Ok(()) => Ok(&header[..16] == b"SQLite format 3\0" && header[18..] == [2, 2]),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(at(path, error)),
    }
}

fn path_text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| at(path, "expected a UTF-8 path"))
}

fn interrupt_on_stop(
    reader: &mut Connection,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<(), String> {
    if let Some(run) = run {
        run.check_stop()?;
        let run = run.clone();
        let mut next = std::time::Instant::now();
        reader
            .progress_handler(
                2000,
                Some(move || {
                    let now = std::time::Instant::now();
                    if now < next {
                        return false;
                    }
                    next = now + std::time::Duration::from_millis(50);
                    run.stop_requested()
                }),
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn vacuum_into(
    source: &Path,
    reader: &mut Connection,
    output: &Path,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<(), SnapshotError> {
    // SQLite accepts a pre-created empty output, preserving its permissions.
    let file = create_private_file(output).map_err(|error| at(output, error))?;
    // The Windows creation handle has DELETE access, which SQLite's open
    // does not share. Closing the handle leaves the owner's DACL in place.
    #[cfg(windows)]
    drop(file);
    interrupt_on_stop(reader, run)?;
    reader
        .execute("VACUUM INTO ?1", [path_text(output)?])
        .map_err(|error| {
            SnapshotError::sqlite(
                source,
                &format!("could not snapshot to {}: ", output.display()),
                error,
            )
        })?;
    #[cfg(windows)]
    let file = fs::OpenOptions::new()
        .write(true)
        .open(output)
        .map_err(|error| at(output, error))?;
    if file.metadata().map_err(|error| at(output, error))?.len() == 0 {
        return Err(at(output, "VACUUM INTO left the output empty").into());
    }
    quick_check(output, run)?;
    Ok(file.sync_all().map_err(|error| at(output, error))?)
}

fn quick_check(
    path: &Path,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<(), SnapshotError> {
    let mut db = open_store_reader(path, true)?;
    interrupt_on_stop(&mut db, run)?;
    check_connection(path, &db)
}

fn finish_stopped_store(path: &Path) -> Result<(), String> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| at(path, error))?;
    let pages: i64 = db
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(|error| at(path, error))?;
    if pages == 0 {
        return Err(at(path, "not a SQLite database"));
    }
    let busy: i64 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|error| at(path, error))?;
    let mode: String = db
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|error| at(path, error))?;
    if busy != 0 || mode != "delete" {
        return Err(at(
            path,
            "could not make the snapshot independent of its SQLite sidecars",
        ));
    }
    check_connection(path, &db)?;
    db.close().map_err(|(_, error)| at(path, error))?;
    for suffix in ["-wal", "-shm"] {
        if file_size(&sidecar(path, suffix))?.is_some() {
            return Err(at(path, format!("SQLite left a {suffix} sidecar")));
        }
    }
    // SQLite has already read and checked the database in DELETE mode. It
    // no longer needs a rollback journal left behind (for example by PERSIST).
    let journal = sidecar(path, "-journal");
    if file_size(&journal)?.is_some() {
        fs::remove_file(&journal).map_err(|error| at(&journal, error))?;
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| at(path, error))?;
    file.sync_all().map_err(|error| at(path, error))
}

fn check_connection(path: &Path, db: &Connection) -> Result<(), SnapshotError> {
    #[cfg(test)]
    SQLITE_READS.with(|count| {
        let (opens, checks) = count.get();
        count.set((opens, checks + 1));
    });
    let check_error = |error| SnapshotError::sqlite(path, "quick_check: ", error);
    let mut check = db.prepare("PRAGMA quick_check").map_err(check_error)?;
    let mut rows = check.query([]).map_err(check_error)?;
    let first = rows
        .next()
        .map_err(check_error)?
        .ok_or_else(|| at(path, "quick_check returned no result"))?;
    let value: String = first.get(0).map_err(check_error)?;
    if value != "ok" || rows.next().map_err(check_error)?.is_some() {
        return Err(SnapshotError::Damaged(at(
            path,
            format!("quick_check: {value}"),
        )));
    }
    Ok(())
}

fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_file(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

fn at(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests;
