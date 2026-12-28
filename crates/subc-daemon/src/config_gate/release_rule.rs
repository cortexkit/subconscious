//! With settings approval on, a genuine CortexKit release starts without an
//! approval of its own: the person already started the update. This decides
//! whether changed program files are such a release, and records the ones that
//! are as an approved generation. Settings, arguments, environment and folder
//! aren't looked at here, because a module only ever starts with the approved
//! ones.

use super::*;
use crate::config_gate::{reviewed_build, same_programs, CapturedInput, GateSnapshot, InputKey};
use crate::config_store::{
    program_keys, same_stored_programs, CommitKind, DueSettings, HistoryEntry, ModuleReleases,
    RecordedRelease, ReleaseRecords, ReplacedPrograms, Snapshot, StoreBody,
};
use crate::program_origin::{kept_lists::KeptLists, unstamped::release_index_root};
use crate::program_place::{Files, Installed};
use semver::Version;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{mpsc, Condvar, Mutex};
use subc_control::{config::ConfigProgramOrigin, stopped_codes as codes, StoppedReason};

pub(super) type Programs = BTreeMap<InputKey, CapturedInput>;
type Verdict = Result<std::result::Result<Admission, StoppedReason>>;

struct Waiting {
    module: String,
    base: Digest,
    approved: Programs,
    actual: Programs,
    lists: KeptLists,
    reply: mpsc::Sender<Verdict>,
}

#[derive(Default)]
pub(super) struct WaitingReleases {
    queue: Mutex<Queue>,
    changed: Condvar,
    #[cfg(all(test, unix, feature = "test-support"))]
    before_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Waiting>,
    publishing: bool,
}

impl WaitingReleases {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn take(&self) -> VecDeque<Waiting> {
        let mut queue = self.lock();
        let mut modules = BTreeSet::new();
        let mut batch = VecDeque::new();
        let mut later = VecDeque::new();
        for request in std::mem::take(&mut queue.waiting) {
            // A second capture of the same module must see the result of the
            // first before its approved base can be checked.
            if modules.insert(request.module.clone()) {
                batch.push_back(request);
            } else {
                later.push_back(request);
            }
        }
        queue.waiting = later;
        batch
    }

    #[cfg(all(test, unix, feature = "test-support"))]
    pub(super) fn wait_for_requests(&self, count: usize, timeout: std::time::Duration) -> bool {
        let (queue, _) = self
            .changed
            .wait_timeout_while(self.lock(), timeout, |queue| queue.waiting.len() < count)
            .unwrap();
        queue.waiting.len() >= count
    }

    #[cfg(all(test, unix, feature = "test-support"))]
    pub(super) fn before_write(&self, hook: impl FnOnce() + Send + 'static) {
        self.before_write.lock().unwrap().replace(Box::new(hook));
    }

    fn write_started(&self) {
        #[cfg(all(test, unix, feature = "test-support"))]
        if let Some(hook) = self.before_write.lock().unwrap().take() {
            hook();
        }
    }
}

struct Publishing<'a>(&'a WaitingReleases);

impl Drop for Publishing<'_> {
    fn drop(&mut self) {
        self.0.lock().publishing = false;
        self.0.changed.notify_all();
    }
}

/// Where `ck` keeps the release lists.
fn lists_root() -> Option<std::path::PathBuf> {
    // Tests that bring no lists of their own must not see this computer's.
    #[cfg(test)]
    std::env::var_os("CK_TEST_RELEASE_INDEX_PUBKEY")?;
    release_index_root()
}

/// Every release list on this computer, newest first.
pub(super) fn kept_lists() -> KeptLists {
    lists_root()
        .map(|root| KeptLists::read(&root))
        .unwrap_or_default()
}

/// The folders of these lists. A list never changes in place, so new names
/// mean new lists.
pub(super) fn list_names() -> Vec<std::path::PathBuf> {
    let mut names = lists_root()
        .and_then(|root| cortexkit_release_index::kept::generation_names(&root).ok())
        .unwrap_or_default();
    names.sort();
    names
}

pub(super) struct Admitted {
    /// The module's records once the programs are committed.
    records: ModuleReleases,
    /// Names the release, for the history.
    source: String,
    /// A build placed on a development computer. It overlays the approved
    /// programs instead of replacing them, so a released daemon that later
    /// opens this store doesn't accept it.
    development: bool,
}

/// Whether `actual` may start where `approved` was approved. `records` must be
/// up to date with `lists`; see [`updated_records`]. `files` says whether the
/// files of `actual` lie in their places already.
pub(super) fn judge(
    lists: &KeptLists,
    records: &ReleaseRecords,
    module: &str,
    approved: &Programs,
    actual: &Programs,
    files: Files,
) -> std::result::Result<Admitted, StoppedReason> {
    let changed =
        changed_files(lists, approved, actual, files).ok_or_else(|| needs_approval(module))?;
    let releases = records.modules.get(module).cloned().unwrap_or_default();
    match judge_release(
        lists, records, &releases, module, approved, actual, &changed,
    ) {
        #[cfg(feature = "dev-placement")]
        Err(refused) => placed_build(module, &changed)
            .map(|source| Admitted {
                records: ModuleReleases {
                    settings_due: Some(DueSettings {
                        source: source.clone(),
                        version: None,
                        restored: false,
                    }),
                    ..releases
                },
                source,
                development: true,
            })
            .ok_or(refused),
        verdict => verdict,
    }
}

fn judge_release(
    lists: &KeptLists,
    records: &ReleaseRecords,
    releases: &ModuleReleases,
    module: &str,
    approved: &Programs,
    actual: &Programs,
    changed: &[ChangedFile<'_>],
) -> std::result::Result<Admitted, StoppedReason> {
    let current = lists
        .current(records.newest_list_ms)
        .ok_or_else(|| no_current_list(module))?;
    let needs_approval = || needs_approval(module);
    let actual = stored(actual).ok_or_else(needs_approval)?;
    // The version the last update replaced may come back once.
    let restored = releases
        .previous
        .as_ref()
        .filter(|previous| same_stored_programs(&previous.programs, &actual));
    let mut floors = releases.floors.clone();
    let mut source = Vec::new();
    let mut versions = BTreeMap::new();
    for file in changed {
        let (component, version, is_current) = match lists.find(file.path, file.sha256) {
            Some(listed) => {
                let is_current = current.name(&listed);
                (listed.component, listed.version, is_current)
            }
            None => {
                let recorded = restored
                    .and_then(|previous| previous.releases.get(&file.key))
                    .ok_or_else(needs_approval)?;
                let version = match &recorded.version {
                    Some(version) => Some(Version::parse(version).map_err(|_| needs_approval())?),
                    None => None,
                };
                (recorded.component.clone(), version, false)
            }
        };
        match &version {
            Some(version) => {
                if !current.admit(&component, version) {
                    return Err(withdrawn(version));
                }
                if let Some(floor) = restored
                    .is_none()
                    .then(|| floor(&floors, &component))
                    .flatten()
                    .filter(|floor| version.cmp_precedence(floor).is_lt())
                {
                    return Err(older_version(Some(&floor)));
                }
                raise(&mut floors, &component, version);
            }
            // Without a version nothing says which of two files is older. The
            // one that the newest list names can't be.
            None if is_current || restored.is_some() => {}
            None => return Err(older_version(None)),
        }
        source.push(match &version {
            Some(version) => format!("{component} {version}"),
            None => component.clone(),
        });
        versions.insert(component, version.map(|version| version.to_string()));
    }
    source.dedup();
    let source = format!("CortexKit release: {}", source.join(", "));
    let replaced = stored(approved).ok_or_else(needs_approval)?;
    Ok(Admitted {
        records: ModuleReleases {
            settings: releases.settings.clone(),
            settings_before: releases.settings_before.clone(),
            settings_due: Some(DueSettings {
                source: source.clone(),
                version: module_version(versions),
                restored: restored.is_some(),
            }),
            floors,
            previous: restored.is_none().then(|| ReplacedPrograms {
                releases: recorded_releases(lists, &replaced),
                programs: replaced,
            }),
            admitted: Some(crate::config_store::AdmittedPrograms {
                generation: 0,
                programs: actual,
            }),
            declarations: releases.declarations.clone(),
        },
        source,
        development: false,
    })
}

/// The version a person knows the update by. A module that runs in one of
/// CortexKit's script runners can get a new runner together with its own
/// program, and then its own version counts.
fn module_version(mut versions: BTreeMap<String, Option<String>>) -> Option<String> {
    if versions.len() > 1 {
        versions.remove("core");
    }
    let mut versions = versions.into_values();
    versions.next().filter(|_| versions.next().is_none())?
}

/// The placement record of this module names exactly the changed file.
#[cfg(feature = "dev-placement")]
fn placed_build(module: &str, changed: &[ChangedFile<'_>]) -> Option<String> {
    let [file] = changed else { return None };
    // Only a release may move between `bin/` and the module's app.
    if file.moved {
        return None;
    }
    let placed = placement_record(module, file.sha256)?;
    Some(format!(
        "development placement record of {}",
        placed.record.published_commit
    ))
}

/// The placement record of this module, if it names a file with this SHA-256
/// (in hexadecimal).
#[cfg(feature = "dev-placement")]
fn placement_record(
    module: &str,
    sha256: &str,
) -> Option<crate::program_origin::dev_placement::DevelopmentEvidence> {
    let mut hash = [0; 32];
    for (byte, digits) in hash.iter_mut().zip(sha256.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
    }
    crate::program_origin::dev_placement::derive_development(module, hash)
}

/// Where a program file comes from, for a page, and its version if it's a
/// release. This doesn't say that the file may start: an old or withdrawn
/// release is still a release. [`judge`] decides about a start.
pub(super) fn origin(
    lists: &KeptLists,
    #[cfg_attr(not(feature = "dev-placement"), allow(unused_variables))] module: &str,
    path: &str,
    sha256: &str,
) -> (ConfigProgramOrigin, Option<String>) {
    if let Some(listed) = lists.find(Path::new(path), sha256) {
        let version = listed.version.map(|version| version.to_string());
        return (ConfigProgramOrigin::Release, version);
    }
    #[cfg(feature = "dev-placement")]
    if placement_record(module, sha256).is_some() {
        return (ConfigProgramOrigin::Development, None);
    }
    (ConfigProgramOrigin::Other, None)
}

/// Whether the file at `path` is a release of `module` that our lists haven't
/// withdrawn, or the build that this development computer placed for it.
pub(super) fn genuine(
    lists: &KeptLists,
    module: &crate::config_gate::standard::StandardModule,
    path: &Path,
    sha256: &str,
) -> Option<ConfigProgramOrigin> {
    let listed = lists
        .find(path, sha256)
        .filter(|listed| listed.component == module.component);
    if let Some(listed) = listed {
        let current = lists.current(0)?;
        let counts = match &listed.version {
            Some(version) => current.admit(&listed.component, version),
            None => current.name(&listed),
        };
        return counts.then_some(ConfigProgramOrigin::Release);
    }
    #[cfg(feature = "dev-placement")]
    if placement_record(module.id, sha256).is_some() {
        return Some(ConfigProgramOrigin::Development);
    }
    None
}

struct ChangedFile<'a> {
    /// The input key as the store spells it.
    key: String,
    path: &'a Path,
    /// In hexadecimal, as release lists write it.
    sha256: &'a str,
    /// `ck` moved the program into the module's app or out of it.
    #[cfg_attr(not(feature = "dev-placement"), allow(dead_code))]
    moved: bool,
}

/// The files whose content differs. `None` when anything but content differs:
/// another set of files, or a path that now leads somewhere else.
///
/// There is one exception. On macOS a module's program can lie inside a small
/// app, and `bin/<program>`, by which the module is started, is then a link to
/// it. When `ck` puts a program into the module's own app or takes it out
/// again, that counts as the same path.
///
/// This opens no way in for anybody. The caller lets a changed file start only
/// if a signed list names its checksum as a release, or if the store recorded
/// it as one, and that covers the moved file. So a person who writes into
/// `apps/` can put nothing there but what CortexKit released, and whoever may
/// write into `apps/` may write into `bin/` beside it, and could always put a
/// release there. The exception also names the whole place: this
/// module's folder, this program's name, and a link straight to it. A link to
/// another place, or through another link, still needs an approval.
fn changed_files<'a>(
    lists: &KeptLists,
    approved: &'a Programs,
    actual: &'a Programs,
    files: Files,
) -> Option<Vec<ChangedFile<'a>>> {
    if approved.len() != actual.len() {
        return None;
    }
    let mut changed = Vec::new();
    for (key, now) in actual {
        let then = approved.get(key)?;
        if then.same_program(now) {
            continue;
        }
        let path = Path::new(now.program_member("path")?);
        let before = Path::new(then.program_member("path")?);
        let moved = before != path;
        if moved
            && !installed(lists, key)
                .is_some_and(|installed| installed.moved_by_ck(before, path, files))
        {
            return None;
        }
        changed.push(ChangedFile {
            key: serde_json::to_string(key).ok()?,
            path,
            sha256: now.program_member("raw")?.strip_prefix("sha256:")?,
            moved,
        });
    }
    Some(changed)
}

/// The program that `key` names, beside the folder with the release lists.
pub(super) fn installed<'a>(lists: &'a KeptLists, key: &'a InputKey) -> Option<Installed<'a>> {
    let InputKey::Program { module, path } = key else {
        return None;
    };
    Some(Installed {
        data: lists.data()?,
        module,
        started_by: Path::new(path),
    })
}

/// Ask about an approved program by where its file is, and then by the path the
/// module is started by. For a program in an app, a caller may know only one.
pub(super) fn by_either_path<T>(
    key: &InputKey,
    path: &str,
    find: impl Fn(&Path) -> Option<T>,
) -> Option<T> {
    find(Path::new(path)).or_else(|| match key {
        InputKey::Program { path, .. } => find(Path::new(path)),
        _ => None,
    })
}

fn stored(programs: &Programs) -> Option<Snapshot> {
    GateSnapshot {
        inputs: programs.clone(),
    }
    .to_store()
    .ok()
}

fn floor(floors: &BTreeMap<String, String>, component: &str) -> Option<Version> {
    floors.get(component)?.parse().ok()
}

fn raise(floors: &mut BTreeMap<String, String>, component: &str, version: &Version) {
    if floor(floors, component).is_none_or(|floor| version.cmp_precedence(&floor).is_gt()) {
        floors.insert(component.into(), version.to_string());
    }
}

fn recorded_releases(lists: &KeptLists, programs: &Snapshot) -> BTreeMap<String, RecordedRelease> {
    listed_programs(lists, programs)
        .map(|(key, listed)| {
            (
                key.clone(),
                RecordedRelease {
                    component: listed.component,
                    version: listed.version.map(|version| version.to_string()),
                },
            )
        })
        .collect()
}

fn listed_programs<'a>(
    lists: &'a KeptLists,
    programs: &'a Snapshot,
) -> impl Iterator<Item = (&'a String, crate::program_origin::kept_lists::ListedProgram)> + 'a {
    programs.iter().filter_map(|(key, value)| {
        let (path, sha256) = file_identity(value)?;
        Some((key, lists.find(Path::new(path), sha256)?))
    })
}

/// The path and the hexadecimal SHA-256 of a stored program input.
fn file_identity(value: &subc_config::RecordedValue) -> Option<(&str, &str)> {
    let subc_config::RecordedValue::Value { value } = value else {
        return None;
    };
    // The stored form of a `CapturedInput`, read in place because this runs
    // for every program of the whole history.
    let program = value.get("value")?.get("value")?;
    Some((
        program.get("path")?.as_str()?,
        program.get("raw")?.as_str()?.strip_prefix("sha256:")?,
    ))
}

/// The store's records with everything `lists` can add: how new the newest
/// list is, the version of every program approved so far, and what the lists
/// say about the replaced one. `only` limits this to one module. Callers hold
/// the owner's lock, so each snapshot of the history is read once for all
/// modules, and each program is looked up once.
pub(super) fn updated_records(
    body: &StoreBody,
    lists: &KeptLists,
    only: Option<&str>,
) -> ReleaseRecords {
    let mut records = body.releases.clone();
    refresh_records(body, lists, only, &mut records);
    records
}

fn refresh_records(
    body: &StoreBody,
    lists: &KeptLists,
    only: Option<&str>,
    records: &mut ReleaseRecords,
) {
    if lists.is_empty() {
        return;
    }
    records.newest_list_ms = records.newest_list_ms.max(lists.newest_ms().unwrap_or(0));
    let wanted = |module: &str| only.is_none_or(|only| only == module);
    let approved: BTreeSet<String> = program_keys(&body.approved)
        .map(|(module, _)| module)
        .filter(|module| wanted(module))
        .collect();
    let mut looked_up = BTreeSet::new();
    for snapshot in body
        .generations
        .values()
        .filter(|entry| entry.kind != CommitKind::Development)
        .map(|entry| &entry.configuration)
        .chain([&body.approved])
    {
        for (module, value) in program_keys(snapshot) {
            if !approved.contains(&module) {
                continue;
            }
            let Some((path, sha256)) = file_identity(value) else {
                continue;
            };
            if !looked_up.insert((module.clone(), path.to_owned(), sha256.to_owned())) {
                continue;
            }
            let listed = lists.find(Path::new(path), sha256);
            let Some((component, version)) =
                listed.and_then(|listed| Some((listed.component, listed.version?)))
            else {
                continue;
            };
            let releases = records.modules.entry(module).or_default();
            raise(&mut releases.floors, &component, &version);
        }
    }
    for (_, releases) in records
        .modules
        .iter_mut()
        .filter(|(module, _)| wanted(module))
    {
        if let Some(previous) = &mut releases.previous {
            let listed = recorded_releases(lists, &previous.programs);
            previous.releases.extend(listed);
        }
    }
}

/// The modules that the daemon would refuse to start if an undo put saved
/// files back, with the reason. `saved` names the saved copy of an installed
/// program file, or `None` when the undo leaves that file alone. `lists` is
/// the folder with the kept release lists.
pub fn refused_after_restore(
    body: &StoreBody,
    lists: &Path,
    saved: impl Fn(&Path) -> Option<std::path::PathBuf>,
) -> Vec<(String, StoppedReason)> {
    let lists = KeptLists::read(lists);
    refused_with(body, &lists, |key, _, path| {
        Some(super::program_check::new_file(
            &lists,
            key,
            &by_either_path(key, path, &saved)?,
            path,
        ))
    })
}

/// The modules that the daemon would refuse to start if other files replaced
/// some of the approved ones, with the reason. `replace` gets an approved
/// program with its key and its path, and gives what takes its place.
pub(super) fn refused_with(
    body: &StoreBody,
    lists: &KeptLists,
    replace: impl Fn(
        &InputKey,
        &CapturedInput,
        &str,
    ) -> Option<std::result::Result<CapturedInput, StoppedReason>>,
) -> Vec<(String, StoppedReason)> {
    let Ok(approved) = body.approved.parsed() else {
        return Vec::new();
    };
    let records = updated_records(body, lists, None);
    let check = |module: &str| -> std::result::Result<(), StoppedReason> {
        let mut snapshot = approved.module(module);
        if cfg!(feature = "dev-placement") {
            placement::overlay_programs(body, module, &mut snapshot);
        }
        let approved = snapshot.programs(module);
        let mut replaced = approved.clone();
        for (key, input) in &mut replaced {
            let Some(path) = input.program_member("path").map(str::to_owned) else {
                continue;
            };
            if let Some(next) = replace(key, input, &path) {
                *input = next?;
            }
        }
        if unchanged(&approved, &replaced) {
            return Ok(());
        }
        judge(
            lists,
            &records,
            module,
            &approved,
            &replaced,
            Files::Expected,
        )
        .map(|_| ())
    };
    approved
        .modules()
        .filter_map(|module| Some((module.clone(), check(module).err()?)))
        .collect()
}

impl RuntimeOwner {
    /// Whether a start of `module` with these program files would be admitted.
    pub(super) fn check_release(
        &self,
        module: &str,
        approved: &Programs,
        actual: &Programs,
    ) -> Result<Option<StoppedReason>> {
        let lists = kept_lists();
        let state = self.lock()?;
        let records = updated_records(state.store.loaded_admission_state().1, &lists, Some(module));
        Ok(judge(&lists, &records, module, approved, actual, Files::Installed).err())
    }

    /// Admit the changed programs of `module` and record them, or say why not.
    /// `base` is the approved program they were compared with.
    pub(super) fn admit_release(
        &self,
        module: &str,
        base: &Digest,
        approved: &Programs,
        actual: &Programs,
    ) -> Verdict {
        // Verify independently before joining the queue. A slow read for one
        // part must not keep another part from reaching the store.
        let lists = kept_lists();
        let (reply, result) = mpsc::channel();
        let releases = &self.program_releases;
        let mut queue = releases.lock();
        queue.waiting.push_back(Waiting {
            module: module.to_owned(),
            base: base.clone(),
            approved: approved.clone(),
            actual: actual.clone(),
            lists,
            reply,
        });
        #[cfg(all(test, unix, feature = "test-support"))]
        releases.changed.notify_all();
        loop {
            match result.try_recv() {
                Ok(verdict) => return verdict,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(GateError::new(
                        "config_delivery_deferred",
                        "release publication stopped",
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if queue.publishing {
                queue = releases
                    .changed
                    .wait(queue)
                    .unwrap_or_else(|e| e.into_inner());
            } else {
                queue.publishing = true;
                drop(queue);
                let publishing = Publishing(releases);
                for (reply, verdict) in self.publish_waiting_releases() {
                    let _ = reply.send(verdict);
                }
                drop(publishing);
                queue = releases.lock();
            }
        }
    }

    fn publish_waiting_releases(&self) -> Vec<(mpsc::Sender<Verdict>, Verdict)> {
        let state = self.lock().and_then(|mut state| {
            Self::check_authority(&mut state, false)?;
            Ok(state)
        });
        // The first waiter starts immediately. Collect the requests that are
        // ready now; requests arriving during the write get the next turn.
        let mut waiting = self.program_releases.take();
        let mut state = match state {
            Ok(state) => state,
            Err(error) => return failed(waiting, error),
        };
        let mut replies = Vec::with_capacity(waiting.len());
        while !waiting.is_empty() {
            if let Err(error) = publish_batch(
                &mut state,
                &mut waiting,
                &mut replies,
                &self.program_releases,
            ) {
                replies.extend(failed(waiting, error));
                break;
            }
        }
        // Drop the owner guard (which publishes admission) before replying.
        replies
    }

    /// Remember what new release lists say, also while nothing starts: a list
    /// counts as seen from then on.
    pub(super) fn note_releases(&self) -> Result<()> {
        let lists = kept_lists();
        self.note_newest_list(&lists);
        let mut state = self.lock()?;
        if state.store.loaded_admission_state().0 != StoreState::Stamped {
            return Ok(());
        }
        if let Some(ahead) = lists.ahead_ms() {
            tracing::warn!(
                generated_at_ms = ahead,
                "a release list is dated more than a day after this computer's clock; its date doesn't count"
            );
        }
        let records = updated_records(state.store.body()?, &lists, None);
        Ok(state.store.record_releases(records)?)
    }
}

pub(super) use admission::ModuleAdmission as Admission;

fn failed(waiting: VecDeque<Waiting>, error: GateError) -> Vec<(mpsc::Sender<Verdict>, Verdict)> {
    waiting
        .into_iter()
        .map(|request| (request.reply, Err(error.clone())))
        .collect()
}

fn publish_batch(
    state: &mut OwnerState,
    waiting: &mut VecDeque<Waiting>,
    replies: &mut Vec<(mpsc::Sender<Verdict>, Verdict)>,
    releases: &WaitingReleases,
) -> Result<()> {
    let cache = admission::AdmissionCache::from_state(state);
    let body = state.store.body()?;
    let mut records = body.releases.clone();
    let mut judged = Vec::new();
    let mut development = false;
    while let Some(request) = waiting.front() {
        let module = &request.module;
        if !cache.is_base(module, &request.base) {
            let request = waiting.pop_front().unwrap();
            replies.push((
                request.reply,
                Err(GateError::new(
                    "config_delivery_deferred",
                    "program approval changed during capture",
                )),
            ));
            continue;
        }
        // Check the minimum accepted versions and the saved undo programs for
        // this module only. The newest list date is shared, as on separate starts.
        let mut evidence = ReleaseRecords {
            newest_list_ms: records.newest_list_ms,
            modules: records
                .modules
                .get_key_value(module)
                .map(|(key, releases)| (key.clone(), releases.clone()))
                .into_iter()
                .collect(),
        };
        refresh_records(body, &request.lists, Some(module), &mut evidence);
        let verdict = judge(
            &request.lists,
            &evidence,
            module,
            &request.approved,
            &request.actual,
            Files::Installed,
        );
        development = verdict.as_ref().is_ok_and(|admitted| admitted.development);
        // A development placement is an overlay, not an approved replacement.
        // Finish the genuine batch before processing it in its own generation.
        if development && !judged.is_empty() {
            development = false;
            break;
        }
        if let Ok(admitted) = &verdict {
            evidence
                .modules
                .insert(module.clone(), admitted.records.clone());
        }
        records.newest_list_ms = evidence.newest_list_ms;
        records.modules.extend(evidence.modules);
        judged.push((waiting.pop_front().unwrap(), verdict));
        if development {
            break;
        }
    }
    if judged.is_empty() {
        return Ok(());
    }

    let changes: BTreeMap<_, _> = judged
        .iter()
        .filter_map(|(request, verdict)| {
            let admitted = verdict.as_ref().ok()?;
            Some((
                request.module.as_str(),
                (&request.actual, admitted.source.as_str()),
            ))
        })
        .collect();
    let written = if changes.is_empty() {
        state
            .store
            .record_releases(records)
            .map_err(GateError::from)
    } else {
        releases.write_started();
        commit(&mut state.store, &changes, development, records).map(|_| ())
    };
    let cache = (written.is_ok() && !changes.is_empty())
        .then(|| admission::AdmissionCache::from_state(state));
    for (request, verdict) in judged {
        let result = match (&written, verdict) {
            (Err(error), _) => Err(error.clone()),
            (Ok(()), Err(refused)) => Ok(Err(refused)),
            (Ok(()), Ok(admitted)) => {
                tracing::info!(module_id = request.module.as_str(), source = %admitted.source, "program admitted without an approval");
                cache.as_ref().unwrap().admission(&request.module).map(Ok)
            }
        };
        replies.push((request.reply, result));
    }
    Ok(())
}

fn commit(
    store: &mut ConfigStore,
    changes: &BTreeMap<&str, (&Programs, &str)>,
    development: bool,
    records: ReleaseRecords,
) -> Result<u64> {
    let body = store.body()?;
    let approved = body.approved.clone();
    let mut before = approved.parsed()?.whole.clone();
    if development {
        for module in changes.keys() {
            placement::overlay_programs(body, module, &mut before);
        }
    }
    let mut next = (*before).clone();
    let mut observed = GateSnapshot::from_store(body.observed.as_ref().unwrap_or(&body.approved))?;
    for (module, (actual, _)) in changes {
        next.replace_programs(module, actual);
        observed.replace_programs(module, actual);
    }
    let last = body
        .generations
        .get(&placement::last_approved_generation(body))
        .ok_or_else(|| GateError::new("program_refused", "no approved generation"))?;
    let mut changeset = daemon_review(&before, &next)?;
    for module in changes.keys() {
        changeset
            .launch_manifests
            .entry((*module).into())
            .or_insert_with(|| serde_json::json!({}));
    }
    if let Some(reviewed) = last
        .generation
        .changeset
        .apply_plan
        .get(reviewed_build::REVIEWED_PROGRAMS)
    {
        // Nobody reviewed settings with the new program yet.
        changeset.apply_plan[reviewed_build::REVIEWED_PROGRAMS] = reviewed.clone();
    }
    let digest =
        subc_config::raw_digest(&serde_json::to_vec(&changeset).map_err(GateError::invalid)?);
    let mut generation = subc_config::Generation::new(
        0,
        if development {
            subc_config::ApprovalChannel::DevelopmentPlacement
        } else {
            subc_config::ApprovalChannel::Release
        },
        digest,
        next.read_set(&changes.keys().map(|module| (*module).into()).collect())?,
        changeset,
    );
    generation.development = development;
    let configuration = crate::config_store::StoredSnapshot::from(next.to_store()?);
    let entry = HistoryEntry {
        generation,
        kind: if development {
            CommitKind::Development
        } else {
            CommitKind::Approved
        },
        approval_id: if changes.len() == 1 {
            changes.values().next().unwrap().1.into()
        } else {
            let names = changes
                .iter()
                .map(|(module, (_, source))| {
                    let release = source.strip_prefix("CortexKit release: ").unwrap_or(source);
                    format!("{module} ({release})")
                })
                .collect::<Vec<_>>();
            format!("CortexKit release: {}", names.join("; "))
        },
        outcome: if development {
            "development".into()
        } else {
            "approved".into()
        },
        // The settings in force stay the ones the module has now, so there is
        // nothing to deliver. `release_settings` follows once the new version
        // has said which settings it has.
        tuples: BTreeSet::new(),
        project_outcomes: BTreeMap::new(),
        configuration: configuration.clone(),
        delivery: last.delivery.clone(),
    };
    let approved = if development { approved } else { configuration };
    let modules: Vec<_> = changes.keys().copied().collect();
    Ok(store.commit_release_batch(entry, approved, observed.to_store()?, &modules, records)?)
}

/// Whether both are the same program files, whatever approved them.
pub(super) fn unchanged(approved: &Programs, actual: &Programs) -> bool {
    same_programs(approved, actual)
}

/// None of our signed lists names the file.
pub(super) fn needs_approval(module: &str) -> StoppedReason {
    let advice = crate::cortexkit_modules::program_approval_advice(module);
    StoppedReason::new(
        codes::NEEDS_APPROVAL,
        format!("Settings protection is on, and the program file isn't a CortexKit release this computer can check. {advice}"),
    )
}

fn older_version(floor: Option<&Version>) -> StoppedReason {
    let newer = floor.map_or_else(
        || "a newer one".to_owned(),
        |version| format!("version {version}"),
    );
    StoppedReason::new(
        codes::OLDER_VERSION,
        format!("Settings protection is on, and this is an older version. This computer already had {newer}. Run ck upgrade, or approve the older version in Alfonso on the module's Settings page."),
    )
}

fn withdrawn(version: &Version) -> StoppedReason {
    StoppedReason::new(
        codes::WITHDRAWN_VERSION,
        format!("Settings protection is on, and CortexKit withdrew version {version}. To get a newer one, run ck upgrade."),
    )
}

fn no_current_list(module: &str) -> StoppedReason {
    let advice = crate::cortexkit_modules::program_approval_advice(module);
    StoppedReason::new(
        codes::RELEASE_LIST_MISSING,
        format!("Settings protection is on, and this computer has no current list of CortexKit releases to check the changed program file with. {advice}"),
    )
}
