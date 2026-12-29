use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde_json::{json, Map, Value};

use super::file_modes;
use super::install_journal::{transaction::Transaction, JournalKind, Recovery};
use super::{components::OWNED_BINARY_KINDS, install_lock::InstallLock};

const SCHEMA_VERSION: u64 = 1;

/// The installer manifest is the sole authority for removal. Its entries retain
/// installer-written fields verbatim while setup appends only its own mutations.
#[derive(Debug)]
pub struct Inventory {
    path: PathBuf,
    document: Value,
    changed: bool,
    windows_separators: bool,
    /// Held from before the load until this inventory is dropped, when it
    /// was loaded by a command that changes the install.
    _lock: Option<InstallLock>,
    /// Loaded without the install lock to look, never to save: a save from
    /// such a copy could write back rows another, locked, command has since
    /// replaced.
    snapshot: bool,
    active: Option<(Transaction, Value)>,
    #[cfg(test)]
    opened_transaction: bool,
}

#[cfg(test)]
#[test]
fn an_unconfirmed_or_failed_undo_cannot_leak_inventory_rows() {
    use super::install_journal::bootstrap::FileRecovery;
    for unconfirmed in [false, true] {
        let root = cortexkit_test_support::ScratchDir::new("journal-inventory-state");
        let manifest = root.join("installer-manifest.json");
        let target = root.join("managed");
        let mut inventory = Inventory::read(manifest.clone(), "test").unwrap();
        inventory.start_transaction().unwrap();
        inventory
            .transaction()
            .unwrap()
            .write(&target, b"new", 0o600)
            .unwrap();
        inventory.record("managed-binary", &target, Map::new());
        if unconfirmed {
            inventory.leave_transaction_unconfirmed().unwrap();
        } else {
            fs::write(&target, "unexpected bytes").unwrap();
            assert!(inventory.undo_transaction(&mut FileRecovery).is_err());
        }
        assert!(!inventory.owns_path("managed-binary", &target));
        assert!(!inventory.has_changes());
        assert!(inventory.save().unwrap_err().contains("journal commit"));
        assert!(!manifest.exists());
    }
}

impl Inventory {
    /// Retention uses committed rows, not a transaction's working copy. A
    /// missing manifest is not evidence that no binaries are installed.
    pub(super) fn read_managed_digests(path: &Path) -> Result<HashSet<String>, String> {
        let contents = fs::read_to_string(path)
            .map_err(|error| format!("could not read inventory {}: {error}", path.display()))?;
        let document = Self::parse_document(path, &contents)?;
        Ok(document["mutations"]
            .as_array()
            .expect("parse_document checked mutations")
            .iter()
            .filter(|row| row["kind"] == "managed-binary")
            .filter_map(|row| row["sha256"].as_str().map(str::to_owned))
            .collect())
    }

    /// Loads the inventory for a command that changes the install: first
    /// waits up to `wait` for any other installer command on this install
    /// root to finish (see [`InstallLock`]), then reads the manifest it left,
    /// and keeps the lock until this inventory is dropped.
    pub fn load_locked(
        path: impl Into<PathBuf>,
        platform: &str,
        command: &str,
        wait: std::time::Duration,
    ) -> Result<Self, String> {
        let path = path.into();
        let lock = InstallLock::acquire_within(&path, command, wait)?;
        let mut inventory = Self::read(path, platform)?;
        inventory._lock = Some(lock);
        super::install_journal::bootstrap::refuse_legacy(&inventory.path, &inventory)?;
        Ok(inventory)
    }

    /// A read-only snapshot for discovery, previews and the dashboard.
    pub fn load_snapshot(path: impl Into<PathBuf>, platform: &str) -> Result<Self, String> {
        let mut inventory = Self::read(path.into(), platform)?;
        inventory.snapshot = true;
        Ok(inventory)
    }

    pub(super) fn archive_cache(&self) -> Option<super::archive_cache::ArchiveCache<'_>> {
        self._lock.as_ref().map(InstallLock::archive_cache)
    }

    /// A writable load without the lock, for tests that stand in for one
    /// installer command; production writers use [`load_locked`](Self::load_locked).
    #[cfg(test)]
    pub fn load(path: impl Into<PathBuf>, platform: &str) -> Result<Self, String> {
        Self::read(path.into(), platform)
    }

    pub(super) fn read(path: PathBuf, platform: &str) -> Result<Self, String> {
        let document = match fs::read_to_string(&path) {
            Ok(contents) => Self::parse_document(&path, &contents)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::empty(path, platform))
            }
            Err(error) => {
                return Err(format!(
                    "could not read inventory {}: {error}",
                    path.display()
                ))
            }
        };
        Ok(Self::from_document(path, platform, document))
    }

    pub(super) fn empty(path: PathBuf, platform: &str) -> Self {
        Self::from_document(
            path,
            platform,
            json!({
                "schema_version": SCHEMA_VERSION,
                "platform": platform,
                "mutations": [],
            }),
        )
    }

    fn from_document(path: PathBuf, platform: &str, document: Value) -> Self {
        Self {
            path,
            document,
            changed: false,
            windows_separators: matches!(platform, "windows-x64" | "windows-arm64"),
            _lock: None,
            snapshot: false,
            active: None,
            #[cfg(test)]
            opened_transaction: false,
        }
    }

    fn parse_document(path: &Path, contents: &str) -> Result<Value, String> {
        let document: Value = serde_json::from_str(contents)
            .map_err(|error| format!("inventory {} is invalid JSON: {error}", path.display()))?;
        if !document.is_object() {
            return Err(format!(
                "inventory {} must be a JSON object",
                path.display()
            ));
        }
        if !document.get("mutations").is_some_and(Value::is_array) {
            return Err(format!(
                "inventory {} has no mutations array",
                path.display()
            ));
        }
        Ok(document)
    }

    pub fn owns_path(&self, kind: &str, path: &Path) -> bool {
        self.entry_for_path(kind, path).is_some()
    }

    pub fn paths_for_kind(&self, kind: &str) -> Vec<PathBuf> {
        self.mutations()
            .filter(|entry| entry.get("kind").and_then(Value::as_str) == Some(kind))
            .filter_map(|entry| entry.get("path").and_then(Value::as_str))
            .map(PathBuf::from)
            .collect()
    }

    pub fn entry_for_path(&self, kind: &str, path: &Path) -> Option<&Value> {
        self.mutations().find(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some(kind)
                && entry_has_path(entry, &path.to_string_lossy(), self.windows_separators)
        })
    }

    /// Records a row for `path`. Among the binary-ownership kinds a path has
    /// ONE owner: recording setup's `managed-binary` over the bootstrap
    /// installer's `binary-placement` (or the reverse) transfers ownership
    /// rather than adding a sibling, because both rows answer the same
    /// question — who placed these bytes — and disagree the moment one
    /// writer replaces the file: the other row keeps a stale digest and
    /// version, and whichever reader finds it first believes it. Kinds that
    /// answer different questions about one path (`runtime-definition` and
    /// `runtime-registration` on the unit file) coexist. Re-recording under
    /// the same kind is a no-op so callers passing empty fields do not erase
    /// digests written by `update_owned_string`.
    pub fn record(&mut self, kind: &str, path: &Path, fields: Map<String, Value>) {
        if self.owns_path(kind, path) {
            return;
        }
        self.transfer_binary_ownership(kind, path);
        self.mutations_mut().push(row(kind, path, fields));
        self.changed = true;
    }

    /// When `kind` is a binary-ownership kind, drops the rows the OTHER
    /// binary-ownership kinds hold for `path`. See `record`.
    fn transfer_binary_ownership(&mut self, kind: &str, path: &Path) {
        if !OWNED_BINARY_KINDS.contains(&kind) {
            return;
        }
        for other in OWNED_BINARY_KINDS
            .into_iter()
            .filter(|other| *other != kind)
        {
            self.remove_owned_path(other, path);
        }
    }

    pub fn remove_owned_path(&mut self, kind: &str, path: &Path) {
        let path = path.to_string_lossy();
        self.changed |= update_rows(
            &mut self.document,
            kind,
            &path,
            self.windows_separators,
            None,
        );
    }

    /// Saves a row that must survive a failed or interrupted install. The
    /// ordinary transaction may still update or remove the row at commit.
    #[allow(
        dead_code,
        reason = "used by setup steps that retain progress across runs"
    )]
    pub(super) fn persist_retained(
        &mut self,
        kind: &str,
        path: &Path,
        fields: Map<String, Value>,
    ) -> Result<(), String> {
        self.update_retained(kind, path, Some(row(kind, path, fields)))
    }

    /// Removes a retained row immediately, including from the rollback state.
    #[allow(
        dead_code,
        reason = "used by setup steps that retain progress across runs"
    )]
    pub(super) fn drop_retained(&mut self, kind: &str, path: &Path) -> Result<(), String> {
        self.update_retained(kind, path, None)
    }

    fn update_retained(
        &mut self,
        kind: &str,
        path: &Path,
        replacement: Option<Value>,
    ) -> Result<(), String> {
        if self._lock.is_none() {
            return Err(format!(
                "refusal: cannot change retained rows in inventory {} without the install lock",
                self.path.display()
            ));
        }

        // The loaded document and the rollback snapshot can both contain
        // unsaved rows. Only the on-disk document is safe to publish here.
        let (mut disk, mode) = self.read_for_retained_update()?;
        let path = path.to_string_lossy();
        let windows_separators = self.windows_separators;
        let apply = |document: &mut Value| {
            update_rows(
                document,
                kind,
                &path,
                windows_separators,
                replacement.clone(),
            )
        };

        let publication = if apply(&mut disk) {
            // Retained rows describe progress and files left in place by rollback.
            // Rewinding just the row would leave those files without an owner.
            let bytes = serialize_document(&disk);
            file_modes::SyncedTemporary::write(&self.path, bytes.as_bytes(), mode)?
                .replace(&self.path)
        } else {
            Ok(())
        };
        if publication
            .as_ref()
            .err()
            .is_none_or(|error| error.renamed())
        {
            // The change can already be visible even if the final sync failed.
            // An undo must then leave the in-memory row aligned with disk.
            apply(&mut self.document);
            if let Some((_, prior)) = self.active.as_mut() {
                apply(prior);
            }
        }
        publication.map_err(|error| {
            format!(
                "could not publish inventory {}: {error}",
                self.path.display()
            )
        })
    }

    fn read_for_retained_update(&self) -> Result<(Value, u32), String> {
        let describe = |error| format!("could not read inventory {}: {error}", self.path.display());
        match subc_os::open_regular_nofollow(&self.path) {
            Ok(mut file) => {
                let mut contents = String::new();
                file.read_to_string(&mut contents).map_err(describe)?;
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    file.metadata().map_err(describe)?.permissions().mode() & 0o644
                };
                #[cfg(not(unix))]
                let mode = 0o644;
                Ok((Self::parse_document(&self.path, &contents)?, mode))
            }
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                // Only the rows are mutable; keep the metadata of a new
                // manifest while excluding every staged row.
                let mut disk = self.document.clone();
                mutations_mut(&mut disk).clear();
                Ok((disk, 0o644))
            }
            Err(error) => Err(format!(
                "could not read inventory {}: {error}",
                self.path.display()
            )),
        }
    }

    /// Keep the ownership digest aligned with a managed replacement. Without
    /// this update, uninstall would correctly see a changed file but would
    /// mistake the upgrade's own replacement for a user modification.
    pub fn update_owned_string(
        &mut self,
        kind: &str,
        path: &Path,
        key: &str,
        value: String,
    ) -> Result<(), String> {
        self.update_owned_field(kind, path, key, Some(Value::String(value)))
    }

    /// Drop a field from an owned entry. Used when a rollback restores a row
    /// that never recorded an archive digest.
    pub fn remove_owned_string(
        &mut self,
        kind: &str,
        path: &Path,
        key: &str,
    ) -> Result<(), String> {
        self.update_owned_field(kind, path, key, None)
    }

    pub(super) fn update_owned_field(
        &mut self,
        kind: &str,
        path: &Path,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), String> {
        let path_text = path.to_string_lossy();
        let windows_separators = self.windows_separators;
        let entry = self.mutations_mut().iter_mut().find(|entry| {
            entry.get("kind").and_then(Value::as_str) == Some(kind)
                && entry_has_path(entry, path_text.as_ref(), windows_separators)
        });
        let Some(entry) = entry else {
            return Err(format!(
                "inventory has no {kind} entry for managed path {}",
                path.display()
            ));
        };
        let object = entry
            .as_object_mut()
            .expect("inventory mutation entries are objects written by record");
        self.changed |= match value {
            Some(value) => {
                object.insert(key.to_string(), value);
                true
            }
            None => object.remove(key).is_some(),
        };
        Ok(())
    }

    #[cfg(test)]
    pub fn save(&mut self) -> Result<(), String> {
        if self.opened_transaction {
            return Err(format!(
                "refusal: {} must be saved at journal commit after opening an install transaction",
                self.path.display()
            ));
        }
        if !self.changed {
            return Ok(());
        }
        if self.snapshot {
            return Err(format!(
                "refusal: inventory {} was read without the install lock and cannot be saved",
                self.path.display()
            ));
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| format!("inventory {} has no parent directory", self.path.display()))?;
        file_modes::ensure_owned_directory(parent, 0o700)?;
        let serialized = self.serialized();
        file_modes::write_atomic(&self.path, serialized.as_bytes(), 0o644, 0o644)?;
        self.changed = false;
        Ok(())
    }

    pub(super) fn serialized(&self) -> String {
        serialize_document(&self.document)
    }

    pub(super) fn has_changes(&self) -> bool {
        self.changed
    }

    pub(super) fn has_rows(&self) -> bool {
        self.mutations().next().is_some()
    }

    pub(super) fn manifest(&self) -> &Path {
        &self.path
    }

    pub(super) fn start_transaction(&mut self) -> Result<(), String> {
        self.start_transaction_with_kind(JournalKind::Install)
    }

    pub(super) fn start_transaction_with_kind(&mut self, kind: JournalKind) -> Result<(), String> {
        if self.snapshot || self.active.is_some() {
            return Err(format!(
                "refusal: cannot start a new install transaction for {}",
                self.path.display()
            ));
        }
        self.active = Some((
            Transaction::begin_with_kind(&self.path, kind)?,
            self.document.clone(),
        ));
        #[cfg(test)]
        {
            self.opened_transaction = true;
        }
        Ok(())
    }

    pub(super) fn transaction(&mut self) -> Option<&mut Transaction> {
        self.active.as_mut().map(|(transaction, _)| transaction)
    }

    pub(super) fn transaction_is_open(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn release_lock(&mut self) {
        self._lock.take();
    }

    pub(super) fn suspend_transaction(&mut self) -> Option<Value> {
        self.active.take().map(|(_, prior)| prior)
    }

    pub(super) fn resume_transaction(&mut self, prior: Value) -> Result<(), String> {
        self.active = Some((Transaction::resume(&self.path)?, prior));
        Ok(())
    }

    pub(super) fn commit_transaction(
        &mut self,
        recovery: &mut impl Recovery,
    ) -> Result<(), String> {
        let recording = self.record_upgrade_inventory();
        if let Err(error) = &recording {
            if self
                .active
                .as_ref()
                .is_some_and(|(tx, _)| tx.has_desktop_steps())
            {
                if let Err(undo) = self.undo_transaction(recovery) {
                    return Err(format!("{error}; install recovery stopped: {undo}"));
                }
            }
        }
        recording?;
        if let Some((transaction, _prior)) = self.active.take() {
            let desktop = transaction.has_desktop_steps();
            let result = transaction.commit(self, recovery);
            if result.is_err() && desktop {
                // Commit might have failed after the ownership file was
                // published, or while cleaning up a committed journal.
                // Read whichever version recovery left on disk.
                self.document = Self::read(
                    self.path.clone(),
                    self.document["platform"].as_str().unwrap_or("linux"),
                )
                .map_or(_prior, |inventory| inventory.document);
                self.changed = false;
            }
            result?;
            self.changed = false;
        }
        Ok(())
    }

    pub(super) fn undo_transaction(&mut self, recovery: &mut impl Recovery) -> Result<(), String> {
        if let Some((transaction, prior)) = self.active.take() {
            self.document = prior;
            self.changed = false;
            transaction.undo(recovery)?;
        }
        Ok(())
    }

    /// Have recovery finish the open transaction with this ownership record.
    /// `program` are the steps that place the main program, if they aren't on
    /// record yet.
    pub(super) fn keep_new_version(&mut self, program: Vec<usize>) -> Result<(), String> {
        self.record_upgrade_inventory()?;
        let next = self.serialized();
        match self.transaction() {
            Some(transaction) => transaction.keep_new(next, program),
            None => Ok(()),
        }
    }

    /// The same with the ownership record as `change` makes it, for files that
    /// aren't in their place yet. This inventory itself stays as it is.
    pub(super) fn keep_new_version_as(
        &mut self,
        program: Vec<usize>,
        change: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        let (document, changed) = (self.document.clone(), self.changed);
        let kept = change(self).and_then(|()| self.keep_new_version(program));
        self.document = document;
        self.changed = changed;
        kept
    }

    /// Leave the open transaction to the next command, which can find out whether
    /// the new version runs.
    pub(super) fn leave_transaction_unconfirmed(&mut self) -> Result<(), String> {
        self.record_upgrade_inventory()?;
        if let Some((transaction, prior)) = self.active.take() {
            let result = transaction.leave_unconfirmed(self);
            self.document = prior;
            self.changed = false;
            result?;
        }
        Ok(())
    }

    fn record_upgrade_inventory(&self) -> Result<(), String> {
        match &self.active {
            Some((transaction, prior)) => record_rows(transaction.id(), prior, &self.document),
            None => Ok(()),
        }
    }

    pub(super) fn mutations(&self) -> impl Iterator<Item = &Value> {
        self.document
            .get("mutations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    }

    fn mutations_mut(&mut self) -> &mut Vec<Value> {
        mutations_mut(&mut self.document)
    }
}

/// Recovery is about to publish `next` as the ownership record at `path`. The
/// interrupted command may have noted other rows for the undo of the update.
pub(super) fn record_next(transaction: &str, path: &Path, next: &str) -> Result<(), String> {
    let read = |text: &str| {
        serde_json::from_str(text).map_err(|error| format!("{}: {error}", path.display()))
    };
    let prior = match std::fs::read_to_string(path) {
        Ok(text) => read(&text)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    record_rows(transaction, &prior, &read(next)?)
}

/// Note for the undo of an update which rows `transaction` changes.
fn record_rows(transaction: &str, prior: &Value, next: &Value) -> Result<(), String> {
    use crate::window::{update::ChangeAction, upgrade_recording};
    upgrade_recording::record(|recording| {
        recording.forget_inventory(transaction);
        let rows = |document: &Value| {
            document["mutations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| {
                    Some((
                        (
                            row.get("kind")?.as_str()?.to_owned(),
                            row.get("path")?.as_str()?.to_owned(),
                        ),
                        row.clone(),
                    ))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = rows(prior);
        let after = rows(next);
        let keys = before
            .keys()
            .chain(after.keys())
            .collect::<std::collections::BTreeSet<_>>();
        for (kind, path) in keys {
            if kind == super::desktop::LAUNCHER_KIND {
                continue;
            }
            let key = (kind.clone(), path.clone());
            let before = before.get(&key);
            let after = after.get(&key);
            if before != after {
                recording.add(
                    Some(transaction),
                    ChangeAction::Inventory {
                        row_kind: kind.clone(),
                        path: path.into(),
                        before: before.cloned(),
                        after: after.cloned(),
                    },
                )?;
            }
        }
        Ok(())
    })
}

fn serialize_document(document: &Value) -> String {
    // Sorted keys, so the build's serde_json features do not affect the bytes.
    format!("{}\n", subc_jsonc::to_string_pretty_sorted(document))
}

pub(crate) struct UndoRow<'a> {
    pub kind: &'a str,
    pub path: &'a Path,
    pub before: Option<&'a Value>,
    pub after: Option<&'a Value>,
}

/// Publish only the rows changed by this update. The stack guard holds the
/// install lock, so no installer can race the read, check and publication.
pub(crate) fn undo_rows(
    manifest: &Path,
    rows: &[UndoRow<'_>],
    allow_restored: bool,
    publish: bool,
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let platform = if cfg!(windows) {
        "windows-x64"
    } else {
        "native"
    };
    let inventory = Inventory::load_snapshot(manifest, platform)?;
    let (mut disk, mode) = inventory.read_for_retained_update()?;
    let mut changed = false;
    for row in rows {
        let current = disk["mutations"]
            .as_array()
            .expect("validated rows")
            .iter()
            .find(|value| {
                value.get("kind").and_then(Value::as_str) == Some(row.kind)
                    && entry_has_path(
                        value,
                        &row.path.to_string_lossy(),
                        inventory.windows_separators,
                    )
            });
        if current != row.after && !(allow_restored && current == row.before) {
            return Err(format!(
                "{}: inventory row {} changed since the update",
                row.path.display(),
                row.kind
            ));
        }
        if current != row.before {
            changed |= update_rows(
                &mut disk,
                row.kind,
                &row.path.to_string_lossy(),
                inventory.windows_separators,
                row.before.cloned(),
            );
        }
    }
    if publish {
        if changed {
            file_modes::SyncedTemporary::write(
                manifest,
                serialize_document(&disk).as_bytes(),
                mode,
            )?
            .replace(manifest)
            .map_err(|error| {
                format!(
                    "could not publish inventory {}: {error}",
                    manifest.display()
                )
            })?;
        } else {
            super::install_journal::sync_parent(manifest)?;
        }
    }
    Ok(())
}

fn mutations_mut(document: &mut Value) -> &mut Vec<Value> {
    document["mutations"]
        .as_array_mut()
        .expect("validated mutations array")
}

fn row(kind: &str, path: &Path, mut fields: Map<String, Value>) -> Value {
    fields.insert("kind".to_string(), Value::String(kind.to_string()));
    fields.insert(
        "path".to_string(),
        Value::String(path.to_string_lossy().into_owned()),
    );
    Value::Object(fields)
}

fn update_rows(
    document: &mut Value,
    kind: &str,
    path: &str,
    windows_separators: bool,
    mut replacement: Option<Value>,
) -> bool {
    let mutations = mutations_mut(document);
    let before = mutations.len();
    let replacing = replacement.is_some();
    mutations.retain_mut(|entry| {
        if entry.get("kind").and_then(Value::as_str) != Some(kind)
            || !entry_has_path(entry, path, windows_separators)
        {
            return true;
        }
        // Keep the original position so setting and clearing a recovery flag
        // restores the same inventory bytes. Discard any duplicate matches.
        if let Some(value) = replacement.take() {
            *entry = value;
            true
        } else {
            false
        }
    });
    mutations.extend(replacement);
    replacing || mutations.len() != before
}

/// The ordinary spelling of `\\?\C:\…`. Windows gives this verbatim form when a
/// program asks for its own canonical path, so setup knows the running `ck`
/// by it and everything else by the ordinary one. Other verbatim and device
/// paths stay as they are: there `/`, `.` and `..` are names like any other.
fn ordinary_drive_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\?\")?;
    let mut parts = rest.split('\\');
    let drive = parts.next()?.as_bytes();
    let ordinary = |part: &str| {
        !part.contains('/') && !part.is_empty() && !part.ends_with('.') && !part.ends_with(' ')
    };
    (matches!(drive, [letter, b':'] if letter.is_ascii_alphabetic()) && parts.all(ordinary))
        .then_some(rest)
}

/// A path for a person to read: in Windows' ordinary spelling, and without
/// characters that could steer a terminal.
pub(crate) fn path_for_people(path: &Path) -> String {
    let path = path.display().to_string();
    let path = ordinary_drive_path(&path).unwrap_or(&path);
    path.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Ordinary Windows paths accept either separator. Do not rewrite recorded
/// strings, fold case, resolve symlinks or normalize device paths.
fn entry_has_path(entry: &Value, path: &str, windows_separators: bool) -> bool {
    entry
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|recorded| same_path(recorded, path, windows_separators))
}

/// Whether both texts name one path. The service names a program on Windows by
/// its verbatim path, and setup by the ordinary one.
pub(super) fn same_path(recorded: &str, path: &str, windows_separators: bool) -> bool {
    if !windows_separators {
        return recorded == path;
    }
    let recorded = ordinary_drive_path(recorded).unwrap_or(recorded);
    let path = ordinary_drive_path(path).unwrap_or(path);
    let exact_prefix = |path: &str| path.starts_with(r"\\?\") || path.starts_with(r"\\.\");
    if exact_prefix(recorded) || exact_prefix(path) {
        return recorded == path;
    }
    let separator = |byte| if byte == b'/' { b'\\' } else { byte };
    recorded
        .bytes()
        .map(separator)
        .eq(path.bytes().map(separator))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::install_journal::{bootstrap::FileRecovery, Journal};
    use cortexkit_test_support::ScratchDir;
    use std::time::Duration;

    const PLATFORM: &str = if cfg!(windows) {
        "windows-x64"
    } else {
        "linux-x64"
    };

    fn fixture_path(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    #[test]
    fn pre_upgrade_readers_accept_a_backed_upgrade_and_its_inventory() {
        use crate::window::{journal::State, update::UpdateMetadata, upgrade_recording, Windows};
        use sha2::{Digest, Sha256};

        let root = fixture_path("backed-upgrade-read-compat");
        let windows = Windows::at(&root, None).unwrap();
        let root = windows.root();
        let binary = root.join("worker");
        let manifest = root.join("installer-manifest.json");
        let mut inventory =
            Inventory::load_locked(&manifest, PLATFORM, "test", Duration::ZERO).unwrap();
        fs::write(&binary, b"version one").unwrap();
        let before = format!("{:x}", Sha256::digest(b"version one"));
        let after = format!("{:x}", Sha256::digest(b"version two"));
        inventory.record(
            "managed-binary",
            &binary,
            json_fields(json!({"version": "1", "sha256": before})),
        );
        inventory.save().unwrap();

        let set = windows.clone().lock_updates().unwrap();
        let staging = set
            .stage("Updated Worker".into(), 1_700_000_000_000)
            .unwrap();
        let recording = staging.publish().unwrap();
        inventory.start_transaction().unwrap();
        let transaction = inventory.transaction().unwrap().id().to_owned();
        let ((), mut recording) = upgrade_recording::record_during(recording, || {
            upgrade_recording::record(|recording| {
                recording.begin_transaction(&transaction)?;
                recording.prepare_file(&transaction, &binary, Some(&before), Some(&after), false)
            })
            .unwrap();
            fs::write(&binary, b"version two").unwrap();
            inventory
                .update_owned_string("managed-binary", &binary, "version", "2".into())
                .unwrap();
            inventory
                .update_owned_string("managed-binary", &binary, "sha256", after.clone())
                .unwrap();
            inventory
                .update_owned_field(
                    "managed-binary",
                    &binary,
                    "stores",
                    Some(json!({"state.db": 2})),
                )
                .unwrap();
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        });
        recording
            .complete_transaction(&transaction, true, true)
            .unwrap();
        assert_eq!(
            recording.finish(1_700_000_000_001).unwrap(),
            Some(1_700_000_000_001)
        );
        assert!(!Journal::exists(&manifest).unwrap());

        // The old list and snapshot readers look at the JSONL journal, not the sidecar.
        let list = windows.list().unwrap();
        let [row] = list.windows.as_slice() else {
            panic!("expected one window: {list:?}");
        };
        assert_eq!(row.state, State::Open);
        assert_eq!(row.error, None);
        let dir = root.join("windows").join(&row.id);
        let metadata = UpdateMetadata::read(&dir).unwrap().unwrap();
        assert_eq!(metadata.finished_ms, Some(1_700_000_000_001));
        assert_eq!(fs::read(dir.join("saved/1")).unwrap(), b"version one");
        let snapshot = windows.snapshot(&row.id).unwrap();
        assert_eq!(snapshot.steps.len(), 1);
        assert!(snapshot.steps[0].done);
        assert_eq!(snapshot.steps[0].step.target, binary);

        let read = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
        let row = read.entry_for_path("managed-binary", &binary).unwrap();
        assert_eq!(row["version"], "2");
        assert_eq!(row["sha256"], after);
        assert_eq!(row["stores"], json!({"state.db": 2}));
    }

    #[test]
    fn retained_inventory_round_trip_preserves_canonical_bytes() {
        let root = fixture_path("retained-inventory-round-trip");
        let manifest = root.join("installer-manifest.json");
        let trust_path = Path::new("nats");
        let fields =
            |pending| json_fields(json!({"state": "applied", "activation_pending": pending}));
        let mut inventory =
            Inventory::load_locked(&manifest, "linux-x64", "test", Duration::ZERO).unwrap();
        inventory.start_transaction().unwrap();
        inventory.record("bus-trust", trust_path, fields(false));
        inventory.record("managed-binary", Path::new("ck-bus"), Map::new());
        inventory.commit_transaction(&mut FileRecovery).unwrap();

        let canonical = r#"{
  "mutations": [
    {
      "activation_pending": false,
      "kind": "bus-trust",
      "path": "nats",
      "state": "applied"
    },
    {
      "kind": "managed-binary",
      "path": "ck-bus"
    }
  ],
  "platform": "linux-x64",
  "schema_version": 1
}
"#;
        assert_eq!(fs::read_to_string(&manifest).unwrap(), canonical);

        inventory
            .persist_retained("bus-trust", trust_path, fields(true))
            .unwrap();
        let pending = Inventory::load_snapshot(&manifest, "linux-x64").unwrap();
        assert_eq!(
            pending.entry_for_path("bus-trust", trust_path).unwrap()["activation_pending"],
            true
        );
        inventory
            .persist_retained("bus-trust", trust_path, fields(false))
            .unwrap();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), canonical);
    }

    #[test]
    fn retained_replacement_survives_commit_and_undo_without_publishing_staged_rows() {
        for commit in [false, true] {
            let root = fixture_path("retained-replacement");
            let manifest = root.join("installer-manifest.json");
            let settings = root.join("settings.jsonc");
            let mut inventory =
                Inventory::load_locked(&manifest, PLATFORM, "test", Duration::ZERO).unwrap();
            inventory
                .persist_retained(
                    "key-intent",
                    &settings,
                    json_fields(json!({"id": 2, "old": true})),
                )
                .unwrap();
            inventory.start_transaction().unwrap();
            inventory.record("settings-receipt", &settings, Map::new());
            inventory
                .persist_retained("key-intent", &settings, json_fields(json!({"id": 3})))
                .unwrap();
            let expected = json!({"kind": "key-intent", "path": settings, "id": 3});
            assert!(inventory.owns_path("settings-receipt", &settings));
            assert_eq!(
                inventory.entry_for_path("key-intent", &settings),
                Some(&expected)
            );
            let disk = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
            assert_eq!(
                disk.paths_for_kind("key-intent").as_slice(),
                std::slice::from_ref(&settings)
            );
            assert_eq!(
                disk.entry_for_path("key-intent", &settings),
                Some(&expected)
            );
            assert!(!disk.owns_path("settings-receipt", &settings));

            finish(&mut inventory, commit);
            let disk = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
            for view in [&inventory, &disk] {
                assert_eq!(
                    view.entry_for_path("key-intent", &settings),
                    Some(&expected)
                );
                assert_eq!(view.owns_path("settings-receipt", &settings), commit);
            }
        }
    }

    #[test]
    fn retained_removal_survives_commit_and_undo_without_publishing_staged_rows() {
        for commit in [false, true] {
            let root = fixture_path("retained-removal");
            let manifest = root.join("installer-manifest.json");
            let settings = root.join("settings.jsonc");
            let other = root.join("other.jsonc");
            let mut inventory =
                Inventory::load_locked(&manifest, PLATFORM, "test", Duration::ZERO).unwrap();
            for path in [&settings, &other] {
                inventory
                    .persist_retained("key-intent", path, Map::new())
                    .unwrap();
            }
            inventory.start_transaction().unwrap();
            inventory.record("settings-receipt", &settings, Map::new());
            inventory.drop_retained("key-intent", &settings).unwrap();
            assert!(!inventory.owns_path("key-intent", &settings));
            assert!(inventory.owns_path("settings-receipt", &settings));
            let disk = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
            assert_eq!(
                disk.paths_for_kind("key-intent").as_slice(),
                std::slice::from_ref(&other)
            );
            assert!(!disk.owns_path("settings-receipt", &settings));

            finish(&mut inventory, commit);
            let disk = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
            for view in [&inventory, &disk] {
                assert!(!view.owns_path("key-intent", &settings));
                assert!(view.owns_path("key-intent", &other));
                assert_eq!(view.owns_path("settings-receipt", &settings), commit);
            }
        }
    }

    #[test]
    fn a_retained_row_survives_recovery_even_before_first_inventory_commit() {
        let root = fixture_path("retained-recovery");
        let manifest = root.join("installer-manifest.json");
        let settings = root.join("settings.jsonc");
        let binary = root.join("managed");
        let mut inventory =
            Inventory::load_locked(&manifest, PLATFORM, "test", Duration::ZERO).unwrap();
        // Staged before the transaction opened: publishing its snapshot
        // rather than reading disk would mistakenly make the receipt durable.
        inventory.record("settings-receipt", &settings, Map::new());
        inventory.start_transaction().unwrap();
        inventory
            .transaction()
            .unwrap()
            .write(&binary, b"new", 0o600)
            .unwrap();
        inventory
            .persist_retained("key-intent", &settings, Map::new())
            .unwrap();
        drop(inventory);

        let _lock = InstallLock::acquire_within(&manifest, "recovery", Duration::ZERO).unwrap();
        Journal::open(&manifest)
            .unwrap()
            .unwrap()
            .recover(&mut FileRecovery)
            .unwrap();
        let disk = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
        assert!(disk.owns_path("key-intent", &settings));
        assert!(!disk.owns_path("settings-receipt", &settings));
        assert!(!binary.exists());
    }

    #[test]
    fn retained_changes_cannot_publish_without_the_install_lock() {
        let root = fixture_path("retained-lock");
        let manifest = root.join("installer-manifest.json");
        let settings = root.join("settings.jsonc");
        let mut locked =
            Inventory::load_locked(&manifest, PLATFORM, "test", Duration::ZERO).unwrap();
        locked
            .persist_retained("key-intent", &settings, Map::new())
            .unwrap();
        locked.release_lock();
        let snapshot = Inventory::load_snapshot(&manifest, PLATFORM).unwrap();
        let bytes = fs::read(&manifest).unwrap();
        for mut unlocked in [locked, snapshot] {
            for error in [
                unlocked
                    .persist_retained("settings-receipt", &settings, Map::new())
                    .unwrap_err(),
                unlocked.drop_retained("key-intent", &settings).unwrap_err(),
            ] {
                assert!(error.contains("without the install lock"), "{error}");
            }
            assert!(unlocked.owns_path("key-intent", &settings));
            assert!(!unlocked.owns_path("settings-receipt", &settings));
        }
        assert_eq!(fs::read(&manifest).unwrap(), bytes);
    }

    fn json_fields(fields: Value) -> Map<String, Value> {
        fields.as_object().unwrap().clone()
    }

    fn finish(inventory: &mut Inventory, commit: bool) {
        if commit {
            inventory.commit_transaction(&mut FileRecovery).unwrap();
        } else {
            inventory.undo_transaction(&mut FileRecovery).unwrap();
        }
    }

    #[test]
    fn people_read_windows_paths_in_their_ordinary_spelling() {
        for (path, shown) in [
            (r"\\?\C:\Users\alex\store.db", r"C:\Users\alex\store.db"),
            (r"\\?\UNC\server\share\a", r"\\?\UNC\server\share\a"),
            ("/home/alex/a\u{1b}[2Jb", "/home/alex/a?[2Jb"),
            ("/home/alex/Müll \\ x", "/home/alex/Müll \\ x"),
        ] {
            assert_eq!(path_for_people(Path::new(path)), shown);
        }
    }

    #[test]
    fn windows_mixed_separator_paths_find_the_same_owned_entry() {
        let root = fixture_path("inventory-windows-separators");
        let recorded = Path::new(r"C:\Users\alex\.local/share/cortexkit\bin\ck-subc.exe");
        let scanned = Path::new(r"C:\Users\alex\.local/share\cortexkit\bin\ck-subc.exe");
        assert_ne!(recorded.to_string_lossy(), scanned.to_string_lossy());
        for platform in ["windows-x64", "windows-arm64"] {
            let mut inventory =
                Inventory::load(root.join(format!("{platform}.json")), platform).unwrap();
            inventory.record("managed-binary", recorded, Map::new());
            assert!(
                inventory.owns_path("managed-binary", scanned),
                "{platform}: recorded={recorded:?}, scanned={scanned:?}"
            );
            assert!(inventory
                .entry_for_path("managed-binary", scanned)
                .is_some());
            inventory.record("managed-binary", scanned, Map::new());
            let paths = inventory.paths_for_kind("managed-binary");
            assert_eq!(paths.len(), 1);
            assert_eq!(paths[0].to_string_lossy(), recorded.to_string_lossy());
            inventory
                .update_owned_string(
                    "managed-binary",
                    scanned,
                    "archive_sha256",
                    "verified".into(),
                )
                .unwrap();
            assert_eq!(
                inventory
                    .entry_for_path("managed-binary", recorded)
                    .unwrap()["archive_sha256"],
                "verified"
            );
            inventory
                .remove_owned_string("managed-binary", scanned, "archive_sha256")
                .unwrap();
            assert!(inventory
                .entry_for_path("managed-binary", recorded)
                .unwrap()
                .get("archive_sha256")
                .is_none());
            inventory.record("binary-placement", scanned, Map::new());
            assert!(!inventory.owns_path("managed-binary", recorded));
            assert!(inventory.owns_path("binary-placement", recorded));
            inventory.remove_owned_path("binary-placement", recorded);
            assert!(inventory.paths_for_kind("binary-placement").is_empty());
        }
    }

    #[test]
    fn a_path_and_its_verbatim_spelling_are_one_path_on_windows() {
        let root = fixture_path("inventory-verbatim-path");
        let ordinary = Path::new(r"C:\Users\alex\AppData/Local\cortexkit\cmd\ckni.exe");
        let verbatim = Path::new(r"\\?\C:\Users\alex\AppData\Local\cortexkit\cmd\ckni.exe");
        for platform in ["windows-x64", "windows-arm64"] {
            for (recorded, asked) in [(verbatim, ordinary), (ordinary, verbatim)] {
                let mut inventory =
                    Inventory::load(root.join(format!("{platform}.json")), platform).unwrap();
                inventory.record("managed-link", recorded, Map::new());
                assert!(inventory.owns_path("managed-link", asked));
                inventory.record("managed-link", asked, Map::new());
                assert_eq!(inventory.paths_for_kind("managed-link"), [recorded]);
                inventory.remove_owned_path("managed-link", asked);
                assert!(inventory.paths_for_kind("managed-link").is_empty());
            }
            for other in [
                r"\\?\C:\cmd\..\ck.exe",
                r"\\?\C:\cmd\ck.exe ",
                r"\\?\UNC\C:\cmd\ck.exe",
                r"\\.\C:\cmd\ck.exe",
            ] {
                assert_eq!(ordinary_drive_path(other), None, "{other}");
            }
        }
    }

    #[test]
    fn separator_matching_does_not_grant_other_paths_ownership() {
        let root = fixture_path("inventory-path-boundaries");
        let recorded = Path::new(r"C:\Users\alex\.local/share/cortexkit\bin\ck-subc.exe");
        for platform in ["windows-x64", "windows-arm64"] {
            let mut inventory =
                Inventory::load(root.join(format!("{platform}.json")), platform).unwrap();
            inventory.record("managed-binary", recorded, Map::new());
            for other in [
                r"C:\Users\alex\.local/share\cortexkit\bin\ck-subc",
                r"C:\Users\alex\.local/share\cortexkit\bin\CK-SUBC.exe",
                r"C:\Users\alex\.local/share\other\bin\ck-subc.exe",
                r"C:\Users\alex\.local/share\cortexkit\bin\ck-auth.exe",
                r"C:\Users\alex\.local/share\cortexkit\bin\..\bin\ck-subc.exe",
            ] {
                assert!(
                    !inventory.owns_path("managed-binary", Path::new(other)),
                    "{other}"
                );
            }
            assert!(!inventory.owns_path("binary-placement", recorded));
            let verbatim = Path::new(r"\\?\C:\Users\alex\bin\ck.exe");
            inventory.record("managed-binary", verbatim, Map::new());
            assert!(inventory.owns_path("managed-binary", verbatim));
            assert!(
                !inventory.owns_path("managed-binary", Path::new(r"\\?\C:\Users\alex/bin/ck.exe"))
            );
        }
        for platform in ["linux-x64", "darwin-arm64"] {
            let mut inventory =
                Inventory::load(root.join(format!("{platform}.json")), platform).unwrap();
            let verbatim = Path::new(r"\\?\C:\bin\ck.exe");
            inventory.record("managed-binary", verbatim, Map::new());
            assert!(!inventory.owns_path("managed-binary", Path::new(r"C:\bin\ck.exe")));
            inventory.record("managed-binary", Path::new(r"bin\ck-subc"), Map::new());
            assert!(inventory.owns_path("managed-binary", Path::new(r"bin\ck-subc")));
            assert!(!inventory.owns_path("managed-binary", Path::new("bin/ck-subc")));
        }
    }

    #[test]
    fn replacement_digest_updates_an_existing_managed_entry() {
        let root = fixture_path("replacement-digest");
        let manifest = root.join("installer-manifest.json");
        let binary = root.join("ck-aft");
        let mut inventory = Inventory::load(&manifest, "linux-x64").expect("load inventory");
        let mut fields = Map::new();
        fields.insert("sha256".to_string(), Value::String("before".to_string()));
        inventory.record("managed-binary", &binary, fields);
        inventory
            .update_owned_string("managed-binary", &binary, "sha256", "after".to_string())
            .expect("update digest");
        inventory.save().expect("save inventory");

        let reloaded = Inventory::load(&manifest, "linux-x64").expect("reload inventory");
        assert_eq!(
            reloaded
                .entry_for_path("managed-binary", &binary)
                .and_then(|entry| entry.get("sha256"))
                .and_then(Value::as_str),
            Some("after")
        );
    }

    // Same rule for a live writer: setup recording a path the bootstrap
    // installer owns takes the row over instead of adding a second one.
    #[test]
    fn recording_a_path_under_another_kind_transfers_ownership() {
        let root = fixture_path("record-transfers-ownership");
        let manifest = root.join("installer-manifest.json");
        let mut inventory = Inventory::load(&manifest, "linux-x64").expect("fresh");
        let ck = Path::new("/managed/ck");
        let mut fields = Map::new();
        fields.insert("archive_sha256".to_string(), Value::String("boot".into()));
        inventory.record("binary-placement", ck, fields);
        let mut fields = Map::new();
        fields.insert("archive_sha256".to_string(), Value::String("setup".into()));
        inventory.record("managed-binary", ck, fields);

        let rows_for_ck = inventory
            .mutations()
            .filter(|entry| entry.get("path").and_then(Value::as_str) == Some("/managed/ck"))
            .count();
        assert_eq!(rows_for_ck, 1);
        assert!(!inventory.owns_path("binary-placement", ck));
        assert_eq!(
            inventory
                .entry_for_path("managed-binary", ck)
                .and_then(|entry| entry.get("archive_sha256"))
                .and_then(Value::as_str),
            Some("setup")
        );

        // Kinds that answer different questions about one path still coexist.
        let unit = Path::new("/units/cortexkit-subc.service");
        inventory.record("runtime-definition", unit, Map::new());
        inventory.record("runtime-registration", unit, Map::new());
        assert!(inventory.owns_path("runtime-definition", unit));
        assert!(inventory.owns_path("runtime-registration", unit));
    }

    #[test]
    fn setup_entries_extend_installer_inventory_without_losing_installer_ownership() {
        let root = fixture_path("inventory");
        let manifest = root.join("installer-manifest.json");
        fs::write(
            &manifest,
            r#"{"schema_version":1,"mutations":[{"kind":"binary-placement","path":"/managed/ck","sha256":"abc"}]}"#,
        )
        .expect("installer inventory");

        let runtime = root.join("cortexkit-subc.service");
        let mut inventory = Inventory::load(&manifest, "linux-x64").expect("load inventory");
        inventory.record("runtime-definition", &runtime, Map::new());
        inventory.save().expect("save inventory");

        let inventory = Inventory::load(&manifest, "linux-x64").expect("reload inventory");
        assert!(inventory.owns_path("binary-placement", Path::new("/managed/ck")));
        assert!(inventory.owns_path("runtime-definition", &runtime));
    }

    /// A snapshot writes nothing and cannot save over a later locked writer.
    #[test]
    fn a_snapshot_read_writes_nothing_and_cannot_overwrite_a_locked_writer() {
        let root = fixture_path("snapshot-read");
        let manifest = root.join("installer-manifest.json");
        let mut seeded = Inventory::load(&manifest, "linux-x64").unwrap();
        seeded.record("managed-binary", Path::new("/managed/ck-subc"), Map::new());
        seeded.save().unwrap();
        let before = fs::read(&manifest).unwrap();

        let mut snapshot = Inventory::load_snapshot(&manifest, "linux-x64").unwrap();

        assert_eq!(
            fs::read(&manifest).unwrap(),
            before,
            "a snapshot wrote the manifest"
        );

        let mut locked = Inventory::load_locked(
            &manifest,
            "linux-x64",
            "ck setup",
            std::time::Duration::ZERO,
        )
        .unwrap();
        locked.record(
            "managed-binary",
            Path::new("/managed/ck-subc-mcp"),
            Map::new(),
        );
        locked.save().unwrap();
        drop(locked);

        snapshot.record("managed-binary", Path::new("/managed/stale"), Map::new());
        let error = snapshot.save().expect_err("a snapshot cannot save");
        assert!(error.contains("without the install lock"), "{error}");
        let reloaded = Inventory::load(&manifest, "linux-x64").unwrap();
        for path in ["/managed/ck-subc", "/managed/ck-subc-mcp"] {
            assert!(
                reloaded.owns_path("managed-binary", Path::new(path)),
                "missing {path}"
            );
        }
        assert!(!reloaded.owns_path("managed-binary", Path::new("/managed/stale")));
    }
}
