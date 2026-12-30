use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    files::{self, Kind, Reading},
    journal::{
        self, content, durable,
        paths::{self, error_at},
        Floor, RawSidecars,
    },
    placement,
};

const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

pub(super) fn owner_lease(
    target: &Path,
    snapshot: Option<&Path>,
) -> Result<Option<std::fs::File>, String> {
    lease_for_store(target, snapshot, false)
}

fn lease_for_store(
    target: &Path,
    snapshot: Option<&Path>,
    tolerate_damage: bool,
) -> Result<Option<std::fs::File>, String> {
    let (module, lock) = if target
        .file_name()
        .is_some_and(|name| name == "fed-state.sqlite")
    {
        (
            "federated client".into(),
            target.with_file_name("fed-state.lock"),
        )
    } else {
        let live = paths::info(target)?.is_some();
        if !live && snapshot.is_none() {
            return Ok(None);
        }
        let target = crate::setup::canonical_store_file(target)?;
        let source = if live {
            Some(target.as_path())
        } else {
            snapshot
        };
        let Some(source) = source else {
            return Ok(None);
        };
        let Some((module, namespace)) = store_owner(source, tolerate_damage)? else {
            return Ok(None);
        };
        let lock = target.with_file_name(lease_filename(&module, &namespace));
        (module, lock)
    };
    take_lease(&module, &lock)
}

fn take_lease(module: &str, lock: &Path) -> Result<Option<std::fs::File>, String> {
    let file = match crate::setup::install_journal::open_journal(lock, false) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error_at(lock, error)),
    };
    file.try_lock().map_err(|error| {
        format!("Cannot undo while {module} holds the store owner lease: {error}.")
    })?;
    Ok(Some(file))
}

fn lease_filename(module: &str, namespace: &str) -> String {
    let identity = format!("{module}\x1fsqlite\x1f{namespace}");
    let hash = identity
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("{hash:016x}.lease")
}

fn store_owner(path: &Path, tolerate_damage: bool) -> Result<Option<(String, String)>, String> {
    use rusqlite::{ErrorCode, OptionalExtension};
    let canonical = crate::setup::canonical_store_file(path)?;
    let mut file =
        subc_os::open_regular_nofollow_all(&canonical).map_err(|error| error_at(path, error))?;
    let mut header = [0; 16];
    match file.read_exact(&mut header) {
        Ok(()) if &header == b"SQLite format 3\0" => (),
        Ok(()) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error_at(path, error)),
    }
    drop(file);
    let db = match crate::setup::open_store_reader(&canonical, !tolerate_damage) {
        Ok(db) => db,
        Err(error) if tolerate_damage && error.is_damaged() => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let owner = (|| {
        let owner_exists = db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'cortexkit_owner')", [], |row| row.get::<_, bool>(0))?;
        if !owner_exists {
            return Ok(None);
        }
        db.query_row(
            "SELECT module_id, storage_namespace FROM cortexkit_owner WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
    })();
    match owner {
        Err(error)
            if tolerate_damage
                && matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) =>
        {
            Ok(None)
        }
        other => other.map_err(|error| error_at(path, error)),
    }
}

#[cfg(test)]
#[test]
fn store_owner_lease_matches_writer_and_refuses_a_held_lock() {
    let root = cortexkit_test_support::ScratchDir::new("undo-store-owner-lease");
    let db = root.join("records.db");
    let lease = root.join("30335ee1e6ccd442.lease");
    assert_eq!(
        lease_filename("worker", "default"),
        "30335ee1e6ccd442.lease"
    );
    let source = root.join("source.db");
    let writer = rusqlite::Connection::open(&source).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL; \
         CREATE TABLE cortexkit_owner (id INTEGER, module_id TEXT, storage_namespace TEXT); \
         INSERT INTO cortexkit_owner VALUES (1, 'worker', 'default'); \
         PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    drop(writer);
    std::fs::copy(&source, &db).unwrap();
    assert!(!files::suffix(&db, "-wal").exists() && !files::suffix(&db, "-shm").exists());
    assert!(owner_lease(&db, None).unwrap().is_none());
    let held = crate::setup::install_journal::open_journal(&lease, true).unwrap();
    held.try_lock().unwrap();
    let error = owner_lease(&db, None).unwrap_err();
    assert!(
        error.contains("worker holds the store owner lease"),
        "{error}"
    );
    drop(held);
    assert!(owner_lease(&db, None).unwrap().is_some());
}

pub(super) struct Store<'a> {
    pub target: &'a Path,
    pub directory: &'a Path,
    pub index: usize,
    pub sha: &'a str,
    pub floors: &'a [Floor],
    pub damaged: Option<&'a RawSidecars>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Member {
    name: PathBuf,
    sha256: String,
    mode: Option<u32>,
}

type Files = BTreeMap<PathBuf, Reading>;

struct Attempt {
    dir: PathBuf,
    members: Vec<Member>,
}

impl Store<'_> {
    fn tree(&self) -> &Path {
        self.target.parent().expect("validated store path")
    }

    fn saved(&self) -> PathBuf {
        placement::saved(self.directory, self.index)
    }

    fn attempts(&self) -> PathBuf {
        self.directory.join("aside").join(self.index.to_string())
    }

    pub(super) fn preflight(&self) -> Result<(), String> {
        if self
            .target
            .file_name()
            .is_some_and(|name| name == content::FLOOR_NAME)
        {
            return Err(error_at(
                self.target,
                "store name collides with a format-floor file",
            ));
        }
        Kind::File.snapshot(self.target)?;
        let snapshot = self.saved().join("snapshot");
        files::check_parent(&snapshot)?;
        Kind::File.verify(&snapshot, self.sha)?;
        for (suffix, sha) in self.raw_sidecars() {
            Kind::File.verify(&files::suffix(&snapshot, suffix), sha)?;
        }
        for floor in self.floors {
            let copy = self.saved().join("floors").join(&floor.path);
            files::check_parent(&copy)?;
            Kind::File.verify(&copy, &floor.sha256)?;
        }
        Ok(())
    }

    fn sidecars(&self) -> impl Iterator<Item = PathBuf> + '_ {
        SIDECARS
            .iter()
            .map(|suffix| files::suffix(self.target, suffix))
    }

    fn live(&self) -> Result<Vec<Member>, String> {
        files::check_parent(self.target)?;
        self.sidecars()
            .chain([self.target.to_owned()])
            .chain(
                content::floor_paths(self.tree())?
                    .into_iter()
                    .map(|name| self.tree().join(name)),
            )
            .map(|path| {
                let Reading { digest, mode } = Kind::File.snapshot(&path)?;
                Ok(digest.map(|sha256| Member {
                    name: self.relative(&path).to_owned(),
                    sha256,
                    mode,
                }))
            })
            .filter_map(Result::transpose)
            .collect()
    }

    fn relative<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(self.tree())
            .expect("store member in tree")
    }

    fn placed(&self) -> BTreeMap<PathBuf, &str> {
        std::iter::once((self.relative(self.target).to_owned(), self.sha))
            .chain(self.raw_sidecars().map(|(suffix, sha)| {
                (
                    self.relative(&files::suffix(self.target, suffix))
                        .to_owned(),
                    sha,
                )
            }))
            .chain(
                self.floors
                    .iter()
                    .map(|floor| (floor.path.clone(), floor.sha256.as_str())),
            )
            .collect()
    }

    fn raw_sidecars(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.damaged.into_iter().flat_map(RawSidecars::members)
    }

    fn most_recent_attempt(&self) -> Result<(u64, Option<Attempt>), String> {
        let root = self.attempts();
        if !paths::plain_dir(&root)? {
            return Ok((0, None));
        }
        files::check_parent(&root.join("entry"))?;
        let mut last = 0;
        let mut published = None;
        for path in journal::entries(&root)? {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let n = name
                .parse::<u64>()
                .map_err(|_| error_at(&path, "invalid attempt name"))?;
            if n == 0 || name != n.to_string() || !paths::plain_dir(&path)? {
                return Err(error_at(&path, "invalid attempt directory"));
            }
            last = last.max(n);
            if paths::info(&path.join("members"))?.is_some()
                && published.as_ref().is_none_or(|(old, _)| n > *old)
            {
                published = Some((n, path));
            }
        }
        let attempt = published
            .map(|(_, dir)| self.read_attempt(dir))
            .transpose()?;
        Ok((last, attempt))
    }

    fn read_attempt(&self, dir: PathBuf) -> Result<Attempt, String> {
        let manifest = dir.join("members");
        let file = subc_os::open_regular_nofollow(&manifest)
            .map_err(|error| error_at(&manifest, error))?;
        let members: Vec<Member> =
            serde_json::from_reader(file).map_err(|error| error_at(&manifest, error))?;
        let mut seen = Vec::<&Path>::new();
        for member in &members {
            let path = &member.name;
            let is_floor = path
                .file_name()
                .is_some_and(|name| name == content::FLOOR_NAME)
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)));
            let is_special = path == self.relative(self.target)
                || self
                    .sidecars()
                    .any(|sidecar| path == self.relative(&sidecar));
            if (!is_floor && !is_special)
                || seen.iter().any(|earlier| paths::same_path(earlier, path))
                || member.sha256.len() != 64
                || !member.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                || member.mode.is_some_and(|mode| mode > 0o7777)
            {
                return Err(error_at(&manifest, "invalid or duplicate store member"));
            }
            seen.push(path);
        }
        Ok(Attempt { dir, members })
    }

    fn publish(&self, n: u64, members: Vec<Member>) -> Result<Attempt, String> {
        let dir = self.attempts().join(n.to_string());
        durable::ensure_dir(self.directory, &dir)?;
        let partial = dir.join("members.partial");
        let mut file = crate::setup::install_journal::open_journal(&partial, true)
            .map_err(|error| error_at(&partial, error))?;
        serde_json::to_writer(&mut file, &members).map_err(|error| error_at(&partial, error))?;
        file.write_all(b"\n")
            .map_err(|error| error_at(&partial, error))?;
        durable::file(&partial, &file)?;
        drop(file);
        files::move_new(&partial, &dir.join("members"))?;
        Ok(Attempt { dir, members })
    }

    pub(super) fn undo(
        &self,
        integrity: impl FnOnce(&Path) -> Result<(), String>,
        checkpoint: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        files::check_parent(self.target)?;
        let snapshot = self.saved().join("snapshot");
        files::check_parent(&snapshot)?;
        let _lease = if self.damaged.is_some() {
            lease_for_store(self.target, None, true)?
        } else {
            owner_lease(self.target, Some(&snapshot))?
        };
        let live = self.live()?;
        let placed = self.placed();
        let (last, previous) = self.most_recent_attempt()?;
        let unfinished = match previous {
            Some(previous) if !previous.rolled_back(&live)? => Some(previous),
            _ => None,
        };
        let exact = |live: &[Member]| {
            live.len() == placed.len()
                && live
                    .iter()
                    .all(|member| placed.get(&member.name).copied() == Some(member.sha256.as_str()))
        };
        let attempt = if let Some(attempt) = unfinished {
            Some(attempt)
        } else if exact(&live) {
            None
        } else {
            Some(
                self.publish(
                    last.checked_add(1)
                        .ok_or("store attempt number exhausted")?,
                    live,
                )?,
            )
        };

        if let Some(attempt) = &attempt {
            self.set_aside(attempt, &placed)?;
            checkpoint("after-store-set-aside")?;
            self.place(&placed, &checkpoint)?;
        }
        checkpoint("before-store-integrity")?;
        let checked = (|| {
            if !exact(&self.live()?) {
                return Err(error_at(
                    self.target,
                    "store or floors changed before integrity_check",
                ));
            }
            if self.damaged.is_none() {
                integrity(self.target)?;
                if !exact(&self.live()?) {
                    return Err(error_at(
                        self.target,
                        "store or floors changed during integrity_check",
                    ));
                }
            }
            durable::parent(self.target)
        })();
        match (checked, attempt) {
            (Err(error), Some(attempt)) => match self.rollback(&attempt, &placed) {
                Ok(()) => Err(error),
                Err(rollback) => Err(format!("{error}; store rollback incomplete: {rollback}")),
            },
            (result, _) => result,
        }
    }

    /// Get the copy ready beside the place of the database, and check it. The
    /// present database isn't opened: it can be the damaged one that has to go.
    pub(super) fn ready(&self, aside: PathBuf) -> Result<Exchange, String> {
        self.preflight()?;
        let snapshot = self.saved().join("snapshot");
        let lease = if self.damaged.is_some() {
            lease_for_store(self.target, None, true)?
        } else if self.target.ends_with("fed-state.sqlite") {
            owner_lease(self.target, Some(&snapshot))?
        } else {
            match store_owner(&snapshot, false)? {
                Some((module, namespace)) => {
                    let lock = lease_filename(&module, &namespace);
                    take_lease(&module, &self.target.with_file_name(lock))?
                }
                None => None,
            }
        };
        let mut exchange = Exchange::away(self.target.to_owned(), aside);
        exchange.lease = lease;
        let scratch = files::scratch_directory(files::check_parent(self.target)?)?;
        let staged = exchange.staged.insert(scratch).join("restore.partial");
        durable::parent(&staged)?;
        let mode = cfg!(unix).then_some(0o600);
        Kind::File.copy(&snapshot, &staged, self.sha, mode)?;
        if self.damaged.is_some() {
            let sidecars = exchange.raw_sidecars.insert(Vec::new());
            for (suffix, sha) in self.raw_sidecars() {
                Kind::File.copy(
                    &files::suffix(&snapshot, suffix),
                    &files::suffix(&staged, suffix),
                    sha,
                    mode,
                )?;
                sidecars.push(suffix);
            }
        } else {
            integrity_check(&staged)?;
        }
        exchange.floors = Some(
            self.floors
                .iter()
                .map(|floor| {
                    let copy = self.saved().join("floors").join(&floor.path);
                    (floor.path.clone(), (copy, floor.sha256.clone()))
                })
                .collect(),
        );
        Ok(exchange)
    }

    fn recognized(
        &self,
        attempt: &Attempt,
        placed: &BTreeMap<PathBuf, &str>,
    ) -> Result<Files, String> {
        self.live()?
            .into_iter()
            .map(|member| {
                let original = attempt
                    .members
                    .iter()
                    .any(|m| m.name == member.name && m.sha256 == member.sha256);
                let restored = placed.get(&member.name).copied() == Some(member.sha256.as_str());
                if !original && !restored {
                    return Err(error_at(
                        &self.tree().join(&member.name),
                        "not an original or a restored store member",
                    ));
                }
                Ok((
                    member.name,
                    Reading {
                        digest: Some(member.sha256),
                        mode: member.mode,
                    },
                ))
            })
            .collect()
    }

    fn set_aside(&self, attempt: &Attempt, placed: &BTreeMap<PathBuf, &str>) -> Result<(), String> {
        let live = self.recognized(attempt, placed)?;
        durable::parent(&attempt.dir.join("members"))?;
        for member in &attempt.members {
            let target = self.tree().join(&member.name);
            let aside = attempt.artifact(&member.name);
            durable::ensure_dir(&attempt.dir, aside.parent().expect("artifact parent"))?;
            let current = live.get(&member.name).cloned().unwrap_or_default();
            files::require_reading(Kind::File, &target, &current)?;
            files::set_aside(Kind::File, &target, &aside, &member.sha256)?;
        }
        Ok(())
    }

    fn place(
        &self,
        placed: &BTreeMap<PathBuf, &str>,
        checkpoint: impl Fn(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        let saved = self.saved();
        let store = self.relative(self.target);
        for (name, sha) in placed {
            let target = self.tree().join(name);
            let database_member = if name == store {
                Some("")
            } else {
                self.raw_sidecars().find_map(|(suffix, _)| {
                    (target == files::suffix(self.target, suffix)).then_some(suffix)
                })
            };
            let (source, mode) = if let Some(suffix) = database_member {
                (
                    files::suffix(&saved.join("snapshot"), suffix),
                    cfg!(unix).then_some(0o600),
                )
            } else {
                (saved.join("floors").join(name), None)
            };
            self.ensure_parent(&target)?;
            let current = Kind::File.snapshot(&target)?;
            if current.digest.as_deref().is_some_and(|found| found != *sha) {
                return Err(error_at(&target, "changed before store restore"));
            }
            if current.digest.is_none() || mode.is_some() && current.mode != mode {
                files::check_parent(&source)?;
                files::restore_copy(Kind::File, &source, &target, sha, mode, &current)?;
            }
            durable::parent(&target)?;
            if database_member.is_none() {
                checkpoint("after-store-floor")?;
            }
        }
        Ok(())
    }

    fn rollback(&self, attempt: &Attempt, placed: &BTreeMap<PathBuf, &str>) -> Result<(), String> {
        let live = self.recognized(attempt, placed)?;
        // Check every archive before removing any placed file. Restoring by copy
        // keeps all attempts, even when a later retry needs a new attempt number.
        for member in &attempt.members {
            let aside = attempt.artifact(&member.name);
            files::check_parent(&aside)?;
            Kind::File.verify(&aside, &member.sha256)?;
        }
        attempt.mark_rollback()?;
        for (name, current) in &live {
            if !attempt.members.iter().any(|member| {
                member.name == *name
                    && current.digest.as_deref() == Some(&member.sha256)
                    && current.mode == member.mode
            }) {
                files::remove_checked(Kind::File, &self.tree().join(name), current)?;
            }
        }
        for member in &attempt.members {
            let target = self.tree().join(&member.name);
            self.ensure_parent(&target)?;
            let reading = Kind::File.snapshot(&target)?;
            if reading.digest.is_none() {
                files::restore_copy(
                    Kind::File,
                    &attempt.artifact(&member.name),
                    &target,
                    &member.sha256,
                    member.mode,
                    &reading,
                )?;
            } else if reading.digest.as_deref() != Some(&member.sha256)
                || reading.mode != member.mode
            {
                return Err(error_at(&target, "changed during store rollback"));
            }
        }
        if !same_bytes(&attempt.members, &self.live()?) {
            return Err(error_at(
                self.target,
                "original store members were not restored",
            ));
        }
        Ok(())
    }

    fn ensure_parent(&self, target: &Path) -> Result<(), String> {
        files::check_parent(self.target)?;
        durable::ensure_dir(self.tree(), target.parent().expect("member parent"))?;
        files::check_parent(target)?;
        Ok(())
    }
}

/// A database that the running update is about to put back.
pub(crate) struct Exchange {
    target: PathBuf,
    /// A folder beside `target` with the checked copy. Missing if the old version
    /// had no such database.
    staged: Option<PathBuf>,
    raw_sidecars: Option<Vec<&'static str>>,
    /// The format marks of the old version beside `target`, with their copies.
    floors: Option<BTreeMap<PathBuf, (PathBuf, String)>>,
    /// Takes the present files as they are.
    aside: PathBuf,
    lease: Option<std::fs::File>,
}

impl Drop for Exchange {
    fn drop(&mut self) {
        if let Some(scratch) = &self.staged {
            let _ = durable::remove_artifact(scratch);
        }
    }
}

impl Exchange {
    /// Nothing takes the place of the database at `target`.
    pub(super) fn away(target: PathBuf, aside: PathBuf) -> Self {
        Self {
            target,
            staged: None,
            raw_sidecars: None,
            floors: None,
            aside,
            lease: None,
        }
    }

    fn sidecars(&self) -> impl Iterator<Item = PathBuf> + '_ {
        SIDECARS
            .iter()
            .map(|suffix| files::suffix(&self.target, suffix))
    }

    /// Keep the present files in the folder of the update in `dir`. They stay at
    /// their place as well.
    fn keep(&self, dir: &Path) -> Result<(), String> {
        let mut logs = Vec::new();
        for path in self.sidecars() {
            if content::file_info(&path)?.is_some() {
                let kept = self.kept(dir, path.file_name().expect("log name").as_ref())?;
                content::copy_checked(&path, &kept)?;
                logs.push(kept);
            }
        }
        if self.raw_sidecars.is_none() && !logs.is_empty() && settle(&self.target) {
            for kept in logs {
                durable::remove_artifact(&kept)?;
            }
        }
        let name = self.target.file_name().expect("store name");
        self.keep_file(dir, &self.target, name.as_ref())
    }

    fn kept(&self, dir: &Path, name: &Path) -> Result<PathBuf, String> {
        let kept = self.aside.join(name);
        durable::ensure_dir(dir, kept.parent().expect("kept file has a folder"))?;
        Ok(kept)
    }

    fn keep_file(&self, dir: &Path, path: &Path, name: &Path) -> Result<(), String> {
        if content::file_info(path)?.is_none() {
            return Ok(());
        }
        let kept = self.kept(dir, name)?;
        if std::fs::hard_link(path, &kept).is_err() {
            content::copy_checked(path, &kept)?;
        }
        durable::parent(&kept)
    }

    /// Put the copy in the place of the database with one rename. An old log must
    /// never lie beside it, because SQLite would write that into the copy.
    fn swap(&self) -> Result<(), String> {
        for sidecar in self.sidecars() {
            durable::remove(&sidecar)?;
        }
        #[cfg(test)]
        crate::setup::install_journal::may_be_cut_off();
        if let Some(scratch) = &self.staged {
            let copy = scratch.join("restore.partial");
            subc_os::durable_replace(&copy, &self.target)
                .map_err(|error| error_at(&self.target, error))?;
            for suffix in self.raw_sidecars.iter().flatten() {
                let target = files::suffix(&self.target, suffix);
                subc_os::durable_replace(&files::suffix(&copy, suffix), &target)
                    .map_err(|error| error_at(&target, error))?;
            }
            durable::parent(&self.target)?;
        } else {
            durable::remove(&self.target)?;
        }
        #[cfg(test)]
        crate::setup::install_journal::may_be_cut_off();
        Ok(())
    }

    fn put_floors_back(&self, dir: &Path) -> Result<(), String> {
        let Some(floors) = &self.floors else {
            return Ok(());
        };
        let tree = files::check_parent(&self.target)?;
        for name in content::floor_paths(tree)? {
            let path = tree.join(&name);
            let digest = content::file_digest(&path)?;
            if floors.get(&name).map(|(_, sha)| sha) == digest.as_ref() {
                continue;
            }
            self.keep_file(dir, &path, &name)?;
            if !floors.contains_key(&name) {
                durable::remove(&path)?;
            }
        }
        for (name, (copy, sha)) in floors {
            let path = tree.join(name);
            durable::ensure_dir(tree, path.parent().expect("floor has a folder"))?;
            let present = Kind::File.snapshot(&path)?;
            if present.digest.as_ref() != Some(sha) {
                files::restore_copy(Kind::File, copy, &path, sha, None, &present)?;
            }
        }
        Ok(())
    }
}

/// Put databases back that are all ready. The present ones are kept in the folder
/// of the update in `dir`.
///
/// Databases that only the new version has go last: until then, that version
/// finds them if this is cut off. The format marks follow, because one that is
/// too high for the data does no harm.
pub(in crate::window) fn exchange(dir: &Path, mut ready: Vec<Exchange>) -> Result<(), String> {
    ready.sort_by_key(|store| store.staged.is_none());
    for (at, store) in ready.iter().enumerate() {
        if let Err(error) = store.keep(dir) {
            for store in &ready[..=at] {
                let _ = durable::remove_artifact(&store.aside);
            }
            return Err(error);
        }
    }
    for store in &ready {
        store.swap()?;
    }
    for store in &ready {
        store.put_floors_back(dir)?;
    }
    Ok(())
}

/// Have SQLite bring the log of a database into its file. Returns whether it
/// could: a damaged database is kept with its log.
fn settle(target: &Path) -> bool {
    use rusqlite::{Connection, OpenFlags};
    let settled = has_header(target)
        .map_err(|error| error.to_string())
        .and_then(|valid| valid.then_some(()).ok_or("not a SQLite database".into()))
        .and_then(|()| {
            Connection::open_with_flags(
                target,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .and_then(|db| {
                // The first read brings an interrupted write back.
                db.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
                db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    row.get::<_, bool>(0)
                })
            })
            .map_err(|error| error.to_string())
        });
    match settled {
        Ok(busy) => !busy,
        Err(error) => {
            crate::setup::presentation::log(format!(
                "{} is kept together with its log: {error}",
                target.display()
            ));
            false
        }
    }
}

fn has_header(path: &Path) -> std::io::Result<bool> {
    let mut header = [0_u8; 16];
    subc_os::open_regular_nofollow(path)
        .map_err(std::io::Error::other)?
        .read_exact(&mut header)?;
    Ok(&header == b"SQLite format 3\0")
}

impl Attempt {
    fn rolled_back(&self, live: &[Member]) -> Result<bool, String> {
        Ok(content::file_info(&self.dir.join("rollback"))?.is_some()
            && same_bytes(&self.members, live))
    }

    fn mark_rollback(&self) -> Result<(), String> {
        let path = self.dir.join("rollback");
        if content::file_info(&path)?.is_none() {
            let stage = self.dir.join("rollback.partial");
            durable::remove_artifact(&stage)?;
            let file = crate::setup::install_journal::open_journal(&stage, true)
                .map_err(|error| error_at(&stage, error))?;
            durable::file(&stage, &file)?;
            drop(file);
            files::move_new(&stage, &path)?;
        }
        durable::parent(&path)
    }

    fn artifact(&self, name: &Path) -> PathBuf {
        // Keep user-chosen store names separate from the attempt's metadata.
        self.dir.join("files").join(name)
    }
}

fn same_bytes(original: &[Member], live: &[Member]) -> bool {
    original.len() == live.len()
        && original.iter().all(|member| {
            live.iter()
                .any(|other| member.name == other.name && member.sha256 == other.sha256)
        })
}

pub(super) fn integrity_check(path: &Path) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags};
    // `immutable=1` is only used after checking for all recovery sidecars. It
    // checks the placed bytes without writing or creating any files beside them.
    let mut header = [0_u8; 16];
    subc_os::open_regular_nofollow(path)
        .and_then(|mut f| Ok(f.read_exact(&mut header)?))
        .map_err(|error| error_at(path, format!("integrity_check: {error}")))?;
    if &header != b"SQLite format 3\0" {
        return Err(error_at(path, "integrity_check: not a SQLite database"));
    }
    let mut uri = String::from("file:");
    for byte in path
        .to_str()
        .ok_or_else(|| error_at(path, "store path is not UTF-8"))?
        .bytes()
    {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.') {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut uri, "%{byte:02X}").expect("write to string");
        }
    }
    uri.push_str("?immutable=1");
    let error_at = |e: rusqlite::Error| error_at(path, format!("integrity_check: {e}"));
    let db = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(error_at)?;
    let mut check = db.prepare("PRAGMA integrity_check").map_err(error_at)?;
    let mut rows = check.query([]).map_err(error_at)?;
    let first = rows
        .next()
        .map_err(error_at)?
        .ok_or_else(|| format!("{}: integrity_check returned no result", path.display()))?;
    let value: String = first.get(0).map_err(error_at)?;
    if value != "ok" || rows.next().map_err(error_at)?.is_some() {
        return Err(format!("{}: integrity_check: {value}", path.display()));
    }
    Ok(())
}
