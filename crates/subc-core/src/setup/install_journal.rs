//! Write-ahead log held under the install lock. A completed step is only a
//! hint: recovery also checks steps that may have acted before their done mark.

use crate::setup::bootstrap_error::BootstrapError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const NAME: &str = "installer.journal";
pub(crate) const VERSION: u32 = 1;

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_REMOVAL_CLOSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Step {
    pub target: PathBuf,
    pub action: Action,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Action {
    File(FileStep),
    Bundle(FileStep),
    #[cfg(target_os = "macos")]
    DesktopBundle {
        file: FileStep,
        moved_from: Option<PathBuf>,
        new_folder: bool,
    },
    Directory(FileStep),
    Symlink(FileStep),
    /// The program of a module at `bin/<program>`, where a plain file and the
    /// link to the program in an app can replace each other.
    Program(FileStep),
    ReleaseIndex {
        before: Option<PathBuf>,
        after: Option<PathBuf>,
    },
    Inventory {
        file: FileStep,
        contents: String,
        mode: u32,
    },
    Bootstrap {
        file: FileStep,
        archive_sha256: String,
        version: String,
    },
    Activation {
        module: Option<String>,
        before: Option<Live>,
        after: Option<Build>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_intent: Option<activation::Intent>,
    },
    Registration {
        before: Registration,
        after: Registration,
    },
    UserPath {
        before: Option<UserPath>,
        after: Option<UserPath>,
    },
    #[cfg(windows)]
    DesktopUrl {
        command: String,
        remove: bool,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UserPath {
    pub expandable: bool,
    pub units: Vec<u16>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Registration {
    pub registered: bool,
    pub definition: PathBuf,
    pub definition_sha256: Option<String>,
    pub program: PathBuf,
    pub arguments: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Live {
    pub identity: String,
    pub build: Build,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "proof", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Build {
    Declared {
        git_sha: String,
        lock_digest: String,
    },
    Image {
        sha256: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileStep {
    pub before: Option<String>,
    pub after: Option<String>,
    pub previous: Option<PathBuf>,
    pub staged: Option<PathBuf>,
    pub staging_directory: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Undo {
    Quiesce,
    Restore,
    Reactivate,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Outcome {
    Committed,
    Undone,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum JournalKind {
    #[default]
    Install,
    Removal,
}

impl JournalKind {
    fn is_install(&self) -> bool {
        *self == Self::Install
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Seal {
    count: usize,
    sha256: String,
}

/// What an undo has to respect about modules. It is written down before the undo
/// stops the first one: after that, nobody can tell who had stopped it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UndoPlan {
    /// The person has these switched off, so they don't start.
    left_stopped: BTreeSet<String>,
}

/// The ownership record as it is once the new files stay.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NextManifest {
    path: PathBuf,
    contents: String,
}

/// One line of the journal.
///
/// An older `ck` may have to read what this one writes: `ck upgrade --undo`
/// brings it back, and it refuses a journal with a record or a member that it
/// doesn't know. So whoever adds one has to answer two questions:
///
/// - Can it still be there after an undo? An undo refuses to begin while a
///   journal is open, but a closed one can wait in `installer.retired` for a
///   program to end. `retired::readable_by_older` leaves the new record out, and
///   it has to stay so. A new kind of [`Action`] or a new member of a step can't
///   be left out there: write those only where an older `ck` never comes back.
/// - Can it get into the journal that replaces `ck` itself? When this `ck` takes
///   such an update back and is cut off after the older `ck` is at its place, that
///   one has to go on. `Journal::plan_undo` does without its record there.
///
/// [`VERSION`] doesn't help: an older `ck` refuses another number as well.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "record", rename_all = "kebab-case", deny_unknown_fields)]
enum Record {
    Begin {
        version: u32,
        id: String,
        #[serde(default, skip_serializing_if = "JournalKind::is_install")]
        kind: JournalKind,
        /// The plan that the update follows. Only an update has one: a `ck` that
        /// doesn't know this member can't read the journal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_digest: Option<String>,
    },
    Step {
        step: Step,
    },
    Handover {
        step: Step,
        seal: Seal,
    },
    Seal {
        step: Step,
        seal: Seal,
    },
    Done {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reported_build: Option<Build>,
    },
    /// Recovery finishes this update. The service starts a new program from its
    /// place, so nobody knows afterwards what it has done with the data.
    ///
    /// In an undo that hasn't put the main program back yet, this ends the undo.
    KeepNew {
        /// Recovery seals the journal with this. An older `ck` wrote the seal in
        /// a second step, so it can be missing if that command was cut off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<NextManifest>,
        /// The steps that place the main program of the module.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        program: Vec<usize>,
    },
    /// Whether `module` is stopped because this command asked for it, or is about
    /// to be. Otherwise a module that is off was switched off by the person.
    UpdateStop {
        module: String,
        by_update: bool,
    },
    UndoPlan {
        plan: UndoPlan,
    },
    Undo {
        phase: Undo,
    },
    Undone {
        phase: Undo,
        index: usize,
    },
    Close {
        outcome: Outcome,
    },
    Cleanup {
        index: usize,
        path: PathBuf,
        identity: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum End {
    Open,
    Handover,
    Sealed,
}

/// What an unfinished journal says about itself.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct Active {
    /// Missing if the command ended while it created the journal.
    pub id: Option<String>,
    pub plan_digest: Option<String>,
    /// The installer has placed `ck`, and Setup hasn't begun its own work.
    pub handed_over: bool,
}

thread_local! {
    static PLAN_DIGEST: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Write `digest` into every journal that `apply` begins, so that the update can
/// be finished if it is cut off.
#[doc(hidden)]
pub fn with_plan_digest<T>(digest: Option<&str>, apply: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PLAN_DIGEST.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(PLAN_DIGEST.with(|slot| slot.replace(digest.map(str::to_owned))));
    apply()
}

pub(super) enum Status {
    Open,
    NeedsCleanup,
    Retired,
}

#[derive(Clone, Debug)]
struct State {
    id: Option<String>,
    kind: JournalKind,
    plan_digest: Option<String>,
    steps: Vec<Step>,
    done: Vec<bool>,
    end: End,
    untrusted_seal: bool,
    /// The number of steps that came before the newest record that the new files
    /// stay, if there is one. `next_manifest` describes the installation with
    /// exactly those.
    kept_steps: Option<usize>,
    next_manifest: Option<NextManifest>,
    /// The steps that place the main program of the module.
    program: Vec<usize>,
    update_stops: BTreeMap<String, bool>,
    undo_plan: Option<UndoPlan>,
    undo: Option<Undo>,
    undo_done: Vec<bool>,
    outcome: Option<Outcome>,
    cleanup: BTreeMap<usize, (PathBuf, String)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            id: None,
            kind: JournalKind::Install,
            plan_digest: None,
            steps: Vec::new(),
            done: Vec::new(),
            end: End::Open,
            untrusted_seal: false,
            kept_steps: None,
            next_manifest: None,
            program: Vec::new(),
            update_stops: BTreeMap::new(),
            undo_plan: None,
            undo: None,
            undo_done: Vec::new(),
            outcome: None,
            cleanup: BTreeMap::new(),
        }
    }
}

impl State {
    fn add(&mut self, record: Record) -> Result<(), String> {
        if self.outcome.is_some() {
            if let Record::Cleanup {
                index,
                path,
                identity,
            } = record
            {
                if self
                    .steps
                    .get(index)
                    .and_then(|step| step.action.file())
                    .is_some_and(|file| file.staging_directory == path)
                    && !self.cleanup.contains_key(&index)
                {
                    self.cleanup.insert(index, (path, identity));
                    return Ok(());
                }
            }
            return Err("record after transaction close".into());
        }
        if self.id.is_none() && !matches!(record, Record::Begin { .. }) {
            return Err("missing transaction id".into());
        }
        match record {
            Record::Begin { version, .. } if version != VERSION => {
                return Err(format!(
                    "unsupported journal format {version}; this ck supports format {VERSION}"
                ));
            }
            Record::Begin {
                id,
                kind,
                plan_digest,
                ..
            } if self.id.is_none() && valid_id(&id) => {
                self.id = Some(id);
                self.kind = kind;
                self.plan_digest = plan_digest;
            }
            Record::Step { step }
                if self.end == End::Open
                    && !self.untrusted_seal
                    && self.undo.is_none()
                    && !matches!(
                        step.action,
                        Action::Bootstrap { .. } | Action::Inventory { .. }
                    ) =>
            {
                self.push(step)?;
            }
            Record::Handover { step, seal }
                if self.steps.is_empty()
                    && self.undo.is_none()
                    && matches!(step.action, Action::Bootstrap { .. }) =>
            {
                self.push(step)?;
                self.check_seal(seal, End::Handover)?;
            }
            Record::Seal { step, seal }
                if self.end != End::Sealed
                    && !self.untrusted_seal
                    && self.undo.is_none()
                    && matches!(step.action, Action::Inventory { .. }) =>
            {
                self.push(step)?;
                self.check_seal(seal, End::Sealed)?;
            }
            Record::Done { index, .. } if self.undo.is_none() => {
                let done = self
                    .done
                    .get_mut(index)
                    .ok_or("done mark for unknown step")?;
                *done = true;
            }
            Record::KeepNew { manifest, program } if self.undo.is_none() => {
                self.kept_steps = Some(self.steps.len());
                self.next_manifest = manifest.or(self.next_manifest.take());
                if !program.is_empty() {
                    self.program = program;
                }
            }
            Record::KeepNew { .. }
                if self.kept_steps.is_some() && self.undo != Some(Undo::Reactivate) =>
            {
                self.undo = None;
                self.undo_done.clear();
                // The undo may have put a file back already.
                self.done.fill(false);
                // It has stopped every module that it would have started again.
                let plan = self.undo_plan.take().unwrap_or_default();
                for step in &self.steps {
                    if let Action::Activation {
                        module: Some(module),
                        ..
                    } = &step.action
                    {
                        self.update_stops
                            .insert(module.clone(), !plan.left_stopped.contains(module));
                    }
                }
            }
            Record::UpdateStop { module, by_update } if self.undo.is_none() => {
                self.update_stops.insert(module, by_update);
            }
            Record::UndoPlan { plan } if self.undo.is_none() => {
                self.undo_plan = Some(plan);
            }
            Record::Undo { phase } if next_undo(self.undo) == Some(phase) => {
                if self.undo.is_some() && self.undo_done.contains(&false) {
                    return Err("undo phase started before the previous phase finished".into());
                }
                self.undo = Some(phase);
                self.undo_done = vec![false; self.steps.len()];
            }
            Record::Undone { phase, index } if self.undo == Some(phase) => {
                let done = self
                    .undo_done
                    .get_mut(index)
                    .ok_or("undo mark for unknown step")?;
                *done = true;
            }
            Record::Close {
                outcome: Outcome::Committed,
            } if (self.end == End::Sealed || self.index_only()) && self.undo.is_none() => {
                self.outcome = Some(Outcome::Committed);
            }
            Record::Close {
                outcome: Outcome::Undone,
            } if self.undo == Some(Undo::Reactivate) && !self.undo_done.contains(&false) => {
                self.outcome = Some(Outcome::Undone);
            }
            _ => return Err("unexpected record for the transaction state".into()),
        }
        Ok(())
    }

    fn push(&mut self, step: Step) -> Result<(), String> {
        if let Some(previous) = self
            .steps
            .iter()
            .rev()
            .find(|previous| previous.same_target(&step))
        {
            if !previous.followed_by(&step) {
                return Err(format!(
                    "state chain for {} does not match the previous write",
                    step.target.display()
                ));
            }
        }
        self.steps.push(step);
        self.done.push(false);
        Ok(())
    }

    fn check_seal(&mut self, seal: Seal, end: End) -> Result<(), String> {
        let actual = make_seal(&self.steps, None)?;
        if actual.count == seal.count && actual.sha256 == seal.sha256 {
            self.end = end;
        } else {
            self.end = End::Open;
            self.untrusted_seal = true;
        }
        Ok(())
    }

    fn index_only(&self) -> bool {
        self.steps.len() == 1
            && matches!(self.steps[0].action, Action::ReleaseIndex { .. })
            && self.done == [true]
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

impl Step {
    fn same_target(&self, other: &Self) -> bool {
        if self.target != other.target {
            return false;
        }
        match (&self.action, &other.action) {
            (Action::Activation { module: left, .. }, Action::Activation { module: right, .. }) => {
                left == right
            }
            (Action::Registration { .. }, Action::Registration { .. }) => true,
            (Action::UserPath { .. }, Action::UserPath { .. }) => true,
            (Action::ReleaseIndex { .. }, Action::ReleaseIndex { .. }) => true,
            (left, right) => left.file().is_some() && right.file().is_some(),
        }
    }

    fn followed_by(&self, other: &Self) -> bool {
        match (&self.action, &other.action) {
            (Action::Activation { after, .. }, Action::Activation { before, .. }) => {
                after.as_ref() == before.as_ref().map(|live| &live.build)
            }
            (Action::Registration { after, .. }, Action::Registration { before, .. }) => {
                after == before
            }
            (Action::UserPath { after, .. }, Action::UserPath { before, .. }) => after == before,
            (Action::ReleaseIndex { after, .. }, Action::ReleaseIndex { before, .. }) => {
                after == before
            }
            (left, right) => left
                .file()
                .zip(right.file())
                .is_some_and(|(left, right)| left.after == right.before),
        }
    }
}

impl Action {
    pub fn file(&self) -> Option<&FileStep> {
        match self {
            #[cfg(target_os = "macos")]
            Self::DesktopBundle { file, .. } => Some(file),
            Self::File(file)
            | Self::Bundle(file)
            | Self::Directory(file)
            | Self::Symlink(file)
            | Self::Program(file)
            | Self::Inventory { file, .. }
            | Self::Bootstrap { file, .. } => Some(file),
            _ => None,
        }
    }

    fn stages_directory(&self) -> bool {
        #[cfg(target_os = "macos")]
        if matches!(self, Self::DesktopBundle { .. }) {
            return true;
        }
        matches!(self, Self::Bundle(_) | Self::Directory(_))
    }
}

fn make_seal(steps: &[Step], last: Option<&Step>) -> Result<Seal, String> {
    let mut hash = Sha256::new();
    for step in steps.iter().chain(last) {
        let bytes = serde_json::to_vec(step).map_err(|error| error.to_string())?;
        hash.update(bytes);
        hash.update(b"\n");
    }
    Ok(Seal {
        count: steps.len() + usize::from(last.is_some()),
        sha256: format!("{:x}", hash.finalize()),
    })
}

fn next_undo(current: Option<Undo>) -> Option<Undo> {
    match current {
        None => Some(Undo::Quiesce),
        Some(Undo::Quiesce) => Some(Undo::Restore),
        Some(Undo::Restore) => Some(Undo::Reactivate),
        Some(Undo::Reactivate) => None,
    }
}

/// The caller holds the install lock for the lifetime of this handle.
#[derive(Debug)]
pub(crate) struct Journal {
    path: PathBuf,
    file: File,
    state: State,
    poisoned: bool,
}

impl Journal {
    pub fn path(manifest: &Path) -> PathBuf {
        manifest.with_file_name(NAME)
    }

    pub fn exists(manifest: &Path) -> Result<bool, String> {
        let path = Self::path(manifest);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !is_reparse_point(&metadata) => Ok(true),
            Ok(_) => Err(format!(
                "refusal: {} is not a plain journal file",
                path.display()
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(journal_error(&path, error)),
        }
    }

    pub fn create(manifest: &Path) -> Result<Self, String> {
        Self::create_bootstrap(manifest).map_err(String::from)
    }

    /// The desktop bootstrap retains I/O causes until it classifies its stream error.
    pub(super) fn create_bootstrap(manifest: &Path) -> Result<Self, BootstrapError> {
        Self::create_with_kind(manifest, JournalKind::Install)
    }

    fn create_with_kind(manifest: &Path, kind: JournalKind) -> Result<Self, BootstrapError> {
        let path = Self::path(manifest);
        let file = open_journal(&path, true).map_err(|error| journal_io_error(&path, &error))?;
        file.sync_all()
            .map_err(|error| journal_io_error(&path, &error))?;
        sync_parent_bootstrap(&path)?;
        #[cfg(feature = "test-support")]
        crash_hook("journal-before-begin");
        let mut journal = Self {
            path,
            file,
            state: State::default(),
            poisoned: false,
        };
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| BootstrapError::local(journal_error(&journal.path, error)))?
            .as_nanos();
        journal.append_bootstrap(Record::Begin {
            version: VERSION,
            id: format!("{:x}-{timestamp:x}", std::process::id()),
            kind,
            plan_digest: PLAN_DIGEST.with(|digest| digest.borrow().clone()),
        })?;
        crate::window::upgrade_recording::record(|recording| {
            recording.begin_transaction(journal.id())
        })
        .map_err(BootstrapError::local)?;
        Ok(journal)
    }

    pub(super) fn active_id(manifest: &Path) -> Result<Option<String>, String> {
        Ok(Self::active(manifest)?.and_then(|active| active.id))
    }

    /// Look at the journal without changing it. `None` means that there is none.
    pub(super) fn active(manifest: &Path) -> Result<Option<Active>, String> {
        let path = Self::path(manifest);
        let mut file = match subc_os::open_regular_nofollow(&path) {
            Ok(file) => file,
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None)
            }
            Err(error) => return Err(journal_error(&path, error)),
        };
        verify_journal_owner(&file).map_err(|error| journal_error(&path, error))?;
        let (state, _) = read_state(&mut file, &path)?;
        Ok(Some(Active {
            handed_over: state.end == End::Handover
                && state.undo.is_none()
                && state.outcome.is_none(),
            id: state.id,
            plan_digest: state.plan_digest,
        }))
    }

    pub fn open(manifest: &Path) -> Result<Option<Self>, String> {
        if !Self::exists(manifest)? {
            return Ok(None);
        }
        let path = Self::path(manifest);
        Self::open_path(path).map(Some)
    }

    fn open_path(path: PathBuf) -> Result<Self, String> {
        let mut file = open_journal(&path, false).map_err(|error| journal_error(&path, error))?;
        let metadata = file
            .metadata()
            .map_err(|error| journal_error(&path, error))?;
        if !metadata.is_file() || is_reparse_point(&metadata) {
            return Err(journal_error(&path, "journal is not a plain file"));
        }
        verify_journal_owner(&file).map_err(|error| journal_error(&path, error))?;
        let (state, torn) = read_state(&mut file, &path)?;
        if let Some(end) = torn {
            // A partial final record could not have authorized any operation.
            file.set_len(end as u64)
                .map_err(|error| journal_error(&path, error))?;
            file.sync_all()
                .map_err(|error| journal_error(&path, error))?;
        }
        Ok(Self {
            path,
            file,
            state,
            poisoned: false,
        })
    }

    pub(super) fn status(manifest: &Path) -> Result<Option<Status>, String> {
        let Some(state) = Self::read_only_state(manifest)? else {
            return Ok((!retired::entries(manifest)?.is_empty()).then_some(Status::Retired));
        };
        Ok(Some(if state.outcome.is_some() {
            Status::NeedsCleanup
        } else {
            Status::Open
        }))
    }

    fn read_only_state(manifest: &Path) -> Result<Option<State>, String> {
        let path = Self::path(manifest);
        let mut file = match subc_os::open_regular_nofollow(&path) {
            Ok(file) => file,
            Err(subc_os::OpenRegularError::Io(error))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(None)
            }
            Err(error) => return Err(journal_error(&path, error)),
        };
        verify_journal_owner(&file).map_err(|error| journal_error(&path, error))?;
        let (state, _) = read_state(&mut file, &path)?;
        Ok(Some(state))
    }

    #[cfg(windows)]
    pub fn retained_removals(manifest: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
        let mut removals = Vec::new();
        for path in retired::entries(manifest)? {
            let (journal, outcome) = retired::open(path)?;
            if outcome != Outcome::Committed {
                continue;
            }
            removals.extend(journal.state.steps.iter().filter_map(|step| {
                let Action::File(file) = &step.action else {
                    return None;
                };
                let image = file.previous.as_ref()?;
                (file.after.is_none() && image.exists())
                    .then(|| (image.clone(), file.staging_directory.clone()))
            }));
        }
        Ok(removals)
    }

    pub(super) fn prepare(&mut self, step: Step) -> Result<usize, String> {
        self.prepare_bootstrap(step).map_err(String::from)
    }

    pub(super) fn prepare_bootstrap(&mut self, step: Step) -> Result<usize, BootstrapError> {
        crate::window::upgrade_recording::record(|recording| match &step.action {
            #[cfg(target_os = "macos")]
            Action::DesktopBundle {
                file, moved_from, ..
            } => {
                if let Some(old) = moved_from {
                    let digest = bundle::tree_digest(old)?;
                    recording.prepare_file(self.id(), old, digest.as_deref(), None, true)?;
                }
                recording.prepare_file(
                    self.id(),
                    &step.target,
                    moved_from
                        .is_none()
                        .then_some(file.before.as_deref())
                        .flatten(),
                    file.after.as_deref(),
                    true,
                )
            }
            Action::File(file) | Action::Bundle(file) => recording.prepare_file(
                self.id(),
                &step.target,
                file.before.as_deref(),
                file.after.as_deref(),
                matches!(step.action, Action::Bundle(_)),
            ),
            Action::Activation { module, .. } => recording.add(
                Some(self.id()),
                crate::window::update::ChangeAction::Restart {
                    module: module.clone().unwrap_or_else(|| "daemon".into()),
                },
            ),
            _ => Ok(()),
        })
        .map_err(BootstrapError::local)?;
        self.prepare_local_bootstrap(step)
    }

    /// Record a step for transaction recovery, not for a later upgrade undo.
    pub(super) fn prepare_local(&mut self, step: Step) -> Result<usize, String> {
        self.prepare_local_bootstrap(step).map_err(String::from)
    }

    fn prepare_local_bootstrap(&mut self, step: Step) -> Result<usize, BootstrapError> {
        let index = self.state.steps.len();
        let record = match step.action {
            Action::Bootstrap { .. } => Record::Handover {
                seal: make_seal(&self.state.steps, Some(&step)).map_err(BootstrapError::local)?,
                step,
            },
            Action::Inventory { .. } => Record::Seal {
                seal: make_seal(&self.state.steps, Some(&step)).map_err(BootstrapError::local)?,
                step,
            },
            _ => Record::Step { step },
        };
        self.append_bootstrap(record)?;
        Ok(index)
    }

    pub(super) fn step(&self, index: usize) -> &Step {
        &self.state.steps[index]
    }

    // Discard only the last, unapplied optional write, before recording any
    // more work. This leaves an ordinary journal that older versions can read.
    fn drop_optional_step(&mut self, index: usize, offset: u64) -> Result<(), String> {
        assert_eq!(self.next_index(), index + 1);
        assert!(!self.state.done[index]);
        self.truncate_optional_tail(offset)?;
        self.state.steps.pop();
        self.state.done.pop();
        Ok(())
    }

    fn truncate_optional_tail(&mut self, offset: u64) -> Result<(), String> {
        self.poisoned = true;
        self.file
            .set_len(offset)
            .and_then(|()| self.file.sync_all())
            .map_err(|error| journal_error(&self.path, error))?;
        self.poisoned = false;
        Ok(())
    }

    pub fn id(&self) -> &str {
        self.state
            .id
            .as_deref()
            .expect("only a started journal can write ahead")
    }

    /// Whether a step changes something in `folder`.
    pub(super) fn touches(&self, folder: &Path) -> bool {
        self.state.steps.iter().any(|step| {
            #[cfg(target_os = "macos")]
            if let Action::DesktopBundle {
                moved_from: Some(from),
                ..
            } = &step.action
            {
                if from.starts_with(folder) {
                    return true;
                }
            }
            step.target.starts_with(folder)
        })
    }

    pub fn next_index(&self) -> usize {
        self.state.steps.len()
    }

    pub(super) fn handover(&self) -> Option<&Step> {
        (self.state.end == End::Handover && self.state.undo.is_none()).then(|| &self.state.steps[0])
    }

    pub fn done(&mut self, index: usize) -> Result<(), String> {
        self.done_bootstrap(index).map_err(String::from)
    }

    pub(super) fn done_bootstrap(&mut self, index: usize) -> Result<(), BootstrapError> {
        self.done_with_build_bootstrap(index, None)
    }

    pub(super) fn done_with_build(
        &mut self,
        index: usize,
        reported_build: Option<Build>,
    ) -> Result<(), String> {
        self.done_with_build_bootstrap(index, reported_build)
            .map_err(String::from)
    }

    fn done_with_build_bootstrap(
        &mut self,
        index: usize,
        reported_build: Option<Build>,
    ) -> Result<(), BootstrapError> {
        let done = Record::Done {
            index,
            reported_build,
        };
        #[cfg(test)]
        if self
            .state
            .steps
            .get(index)
            .is_some_and(|step| matches!(step.action, Action::Bootstrap { .. }))
            && (bootstrap::desktop::tests::failing(bootstrap::desktop::tests::Fault::BootstrapDone)
                || bootstrap::desktop::tests::failing(
                    bootstrap::desktop::tests::Fault::JournalDiskFull,
                ))
        {
            return self.inject_bootstrap_append_failure(done);
        }
        self.append_bootstrap(done)
    }

    pub(super) fn recover(self, backend: &mut impl Recovery) -> Result<Outcome, String> {
        self.recover_with(backend, false)
    }

    /// `force_undo` is for a command that has decided about its own transaction.
    /// Otherwise the records say whether it goes forward or back.
    fn recover_with(
        mut self,
        backend: &mut impl Recovery,
        force_undo: bool,
    ) -> Result<Outcome, String> {
        self.require_usable()?;
        if self.state.id.is_none() {
            // Creation does not authorize a change until the header is synced.
            return self.discard(backend, Outcome::Undone).map_err(String::from);
        }
        if let Some(outcome) = self.state.outcome {
            return self.discard(backend, outcome).map_err(String::from);
        }
        let install = !force_undo && self.state.kind != JournalKind::Removal;
        let forward = install && self.state.undo.is_none();
        // Nobody knows what happened since the command ended. A new program that is
        // at its place may have worked for days. An old one that is back found the
        // data that it knows.
        if install
            && self.state.kept_steps.is_some()
            && (forward || self.new_program_is_there(backend)?)
        {
            if let Some(why) = self.why_new_cannot_stay(backend)? {
                return Err(self.stays_unfinished(&why));
            }
            if !forward {
                self.append(Record::KeepNew {
                    manifest: None,
                    program: Vec::new(),
                })?;
            }
            self.finish_new(backend)?;
            return self.commit(backend);
        }
        // A removal can be sealed while publishing its inventory. Until Close
        // records the commit, an interruption must still restore the modules.
        if forward && self.state.end == End::Sealed && self.finish_forward(backend)? {
            return self.commit(backend);
        }
        // Plan before quiescing: a module stopped by this recovery must not be
        // mistaken for one that was already switched off, also not by a later
        // command that goes on with this undo.
        let left_stopped = match (&self.state.undo, &self.state.undo_plan) {
            (Some(_), Some(plan)) => plan.left_stopped.clone(),
            (Some(_), None) => self.modules_left_stopped(backend),
            (None, _) => self.plan_undo(backend)?,
        };
        let mut phase = self.state.undo.or(Some(Undo::Quiesce));
        while let Some(current) = phase {
            if self.state.undo != Some(current) {
                if current == Undo::Reactivate && self.state.kind == JournalKind::Removal {
                    // The preceding phase put the config and images back. An
                    // interrupted rescan is retried only for missing modules.
                    backend.restore_removed_modules(&self.state.steps)?;
                }
                self.append(Record::Undo { phase: current })?;
                #[cfg(feature = "test-support")]
                if current == Undo::Quiesce {
                    crash_hook("journal-after-first-undo");
                }
            }
            let mut indices = (0..self.state.steps.len()).collect::<Vec<_>>();
            if current == Undo::Reactivate {
                // Restore registration before restarting the daemon, then
                // bring back its supervised modules through the control plane.
                indices.sort_by_key(|&index| match self.state.steps[index].action {
                    Action::Registration { .. } => 0,
                    Action::Activation { module: None, .. } => 1,
                    _ => 2,
                });
            } else {
                indices.reverse();
                indices.sort_by_key(|&index| match current {
                    Undo::Quiesce => {
                        !matches!(self.state.steps[index].action, Action::Activation { .. })
                    }
                    // As long as the new main program is at its place, everything
                    // else of the new version is, too.
                    _ => !self.state.program.contains(&index),
                });
            }
            for index in indices {
                if self.state.undo_done[index] {
                    continue;
                }
                let step = &self.state.steps[index];
                // Only the newest activation needs quiescing and only the
                // original activation state should be restored.
                let activation_handled_elsewhere = matches!(step.action, Action::Activation { .. })
                    && match current {
                        Undo::Quiesce => self.state.steps[index + 1..]
                            .iter()
                            .any(|later| step.same_target(later)),
                        Undo::Reactivate => self.state.steps[..index]
                            .iter()
                            .any(|earlier| step.same_target(earlier)),
                        Undo::Restore => false,
                    };
                let keep_stopped = matches!(&step.action, Action::Activation { module: Some(module), .. }
                    if left_stopped.contains(module));
                if !activation_handled_elsewhere && !keep_stopped {
                    backend.undo(self.id(), current, step)?;
                    if current == Undo::Reactivate && self.is_stopped_by_update(step) {
                        backend.start_if_draining(step);
                    }
                }
                self.append(Record::Undone {
                    phase: current,
                    index,
                })?;
            }
            phase = next_undo(phase);
        }
        self.append(Record::Close {
            outcome: Outcome::Undone,
        })?;
        for module in left_stopped {
            super::messages::notice(format!("{module} was left stopped."));
        }
        self.discard(backend, Outcome::Undone).map_err(String::from)
    }

    /// Decide what this undo has to respect, and write it down.
    fn plan_undo(&mut self, backend: &mut impl Recovery) -> Result<BTreeSet<String>, String> {
        let left_stopped = self.modules_left_stopped(backend);
        let has_modules = self.state.steps.iter().any(|step| {
            matches!(
                step.action,
                Action::Activation {
                    module: Some(_),
                    ..
                }
            )
        });
        // An older `ck` can't read this record, so a journal without modules,
        // such as the one that replaces `ck` itself, does without it.
        if has_modules {
            self.append(Record::UndoPlan {
                plan: UndoPlan {
                    left_stopped: left_stopped.clone(),
                },
            })?;
        }
        Ok(left_stopped)
    }

    fn modules_left_stopped(&self, backend: &mut impl Recovery) -> BTreeSet<String> {
        self.state
            .steps
            .iter()
            .filter_map(|step| self.left_stopped(backend, step))
            .collect()
    }

    /// The module of `step`, if the person has switched it off.
    fn left_stopped(&self, backend: &mut impl Recovery, step: &Step) -> Option<String> {
        let Action::Activation {
            module: Some(module),
            ..
        } = &step.action
        else {
            return None;
        };
        let by_update = self.state.update_stops.get(module).copied();
        (by_update != Some(true) && backend.module_is_switched_off(step, by_update.is_some()))
            .then(|| module.clone())
    }

    fn is_stopped_by_update(&self, step: &Step) -> bool {
        matches!(&step.action, Action::Activation { module: Some(module), .. }
            if self.stopped_by_update(module))
    }

    /// The step at `index`, unless a later one has the same target: only the last
    /// state of a target counts.
    fn last_step(&self, index: usize) -> Option<&Step> {
        let step = &self.state.steps[index];
        (!self.state.steps[index + 1..]
            .iter()
            .any(|later| step.same_target(later)))
        .then_some(step)
    }

    fn finish_forward(&mut self, backend: &mut impl Recovery) -> Result<bool, String> {
        let mut replay = Vec::new();
        for index in 0..self.state.steps.len() {
            let Some(step) = self.last_step(index) else {
                continue;
            };
            if backend.is_applied_with_mark(step, self.state.done[index])? {
                continue;
            }
            if self.state.done[index]
                || self.left_stopped(backend, step).is_some()
                || !backend.can_replay(self.id(), step)?
            {
                return Ok(false);
            }
            // Replaying a chain is only safe from its verified before-state;
            // earlier revisions are already reflected in that before-state.
            replay.push(index);
        }
        for index in replay {
            let step = &self.state.steps[index];
            let replayed = match self.left_stopped(backend, step) {
                Some(module) => Err(format!("{module} is off; it will be left stopped")),
                None => backend.replay(self.id(), step),
            };
            if let Err(error) = replayed {
                super::messages::warning(format!(
                    "could not finish install step at {}: {error}; undoing the transaction",
                    step.target.display()
                ));
                return Ok(false);
            }
            if !backend.is_applied_with_mark(step, true)? {
                return Ok(false);
            }
            self.done(index)?;
        }
        Ok(true)
    }

    /// Why the new files can't become a complete installation, if they can't.
    /// Changes nothing.
    fn why_new_cannot_stay(&self, backend: &mut impl Recovery) -> Result<Option<String>, String> {
        if self.state.end != End::Sealed
            && (self.state.untrusted_seal || self.state.next_manifest.is_none())
        {
            return Ok(Some("its record is incomplete".into()));
        }
        for index in self.kept() {
            // What was done after the decision is put back first.
            let Some(step) = self.last_step(index) else {
                continue;
            };
            if matches!(step.action, Action::Activation { .. })
                || backend.is_applied_with_mark(step, self.state.done[index])?
            {
                continue;
            }
            let was_there = self.state.done[index] && self.state.undo.is_none();
            if was_there || !backend.can_replay(self.id(), step)? {
                return Ok(Some(format!(
                    "{} has changed since it was installed",
                    step.target.display()
                )));
            }
        }
        Ok(None)
    }

    /// The steps that belong to the decision that the new files stay.
    fn kept(&self) -> std::ops::Range<usize> {
        0..self.state.kept_steps.unwrap_or(0)
    }

    /// The update can neither go on nor back. Everything stays as it is, because
    /// the old version could lose what the new one has saved.
    fn stays_unfinished(&self, why: &str) -> String {
        let name = self
            .state
            .steps
            .iter()
            .find_map(|step| match &step.action {
                Action::Activation {
                    module: Some(module),
                    ..
                } => Some(super::Component::module_name(None, module)),
                _ => None,
            })
            .unwrap_or("A part of CortexKit");
        format!(
            "The last update was cut off. {name} may already have changed its data for the new version, so the old version can't come back. The update can't be finished either: {why}. Nothing was changed now. Run `ck upgrade` again. If you read this again, write to help@cortexkit.io."
        )
    }

    /// Bring every step to its new state. A program that still doesn't start
    /// stays anyway, so that a repaired release can replace it.
    fn finish_new(&mut self, backend: &mut impl Recovery) -> Result<(), String> {
        // The ownership record that goes with the decision knows nothing of what
        // came after it, such as a helper program that was removed since. That
        // is put back, so that the record and the files agree.
        for index in (self.kept().end..self.state.steps.len()).rev() {
            let step = &self.state.steps[index];
            if step.action.file().is_none() || matches!(step.action, Action::Inventory { .. }) {
                continue;
            }
            let applied = backend.is_applied(step)?;
            match backend.undo(self.id(), Undo::Restore, step) {
                Err(error) if applied => return Err(error),
                // Somebody else has changed it, or it never began.
                Err(error) => super::presentation::log(format!(
                    "{} stays as it is: {error}",
                    step.target.display()
                )),
                Ok(()) => crate::window::upgrade_recording::record(|recording| {
                    recording.forget_step(self.id(), &step.target)
                })?,
            }
        }
        if self.state.end == End::Open {
            let next = self
                .state
                .next_manifest
                .take()
                .ok_or("internal: no ownership record for the new files")?;
            super::inventory::record_next(self.id(), &next.path, &next.contents)?;
            files::prepare(
                self,
                &next.path,
                files::Kind::Inventory,
                &files::Content::Bytes(next.contents.as_bytes(), 0o644),
            )?;
        }
        // A module starts only when all of its files are there.
        let (starts, files): (Vec<_>, Vec<_>) = self
            .kept()
            .chain((self.kept().end..self.state.steps.len()).filter(|&index| {
                matches!(self.state.steps[index].action, Action::Inventory { .. })
            }))
            .partition(|&index| {
                matches!(self.state.steps[index].action, Action::Activation { .. })
            });
        for index in files.into_iter().chain(starts) {
            let step = &self.state.steps[index];
            if self.state.steps[index + 1..self.kept().end.max(index + 1)]
                .iter()
                .any(|later| step.same_target(later))
            {
                continue;
            }
            if let Action::Activation { .. } = step.action {
                if self.left_stopped(backend, step).is_none() {
                    backend.start_new_again(step)?;
                }
                continue;
            }
            if backend.is_applied_with_mark(step, self.state.done[index])? {
                continue;
            }
            backend.replay(self.id(), step)?;
            self.done(index)?;
        }
        Ok(())
    }

    /// Whether the new main program is at its place, so that it may have used the
    /// data. That program is what an undo puts back first.
    pub(super) fn new_program_is_there(&self, backend: &mut impl Recovery) -> Result<bool, String> {
        if self.state.undo == Some(Undo::Reactivate) {
            return Ok(false);
        }
        let steps = || self.state.program.iter().map(|&at| &self.state.steps[at]);
        // A program in an app has a step for the app, too. The program's own step
        // says which app is used.
        let program = steps()
            .find(|step| matches!(step.action, Action::Program(_)))
            .or_else(|| steps().next());
        match program {
            // The same program may be placed once more.
            Some(step)
                if step
                    .action
                    .file()
                    .is_some_and(|file| file.before != file.after) =>
            {
                backend.is_applied(step)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn stopped_by_update(&self, module: &str) -> bool {
        self.state.update_stops.get(module) == Some(&true)
    }

    /// Write down who has stopped `module`, or is about to: this command or not.
    pub(super) fn note_update_stop(&mut self, module: &str, by_update: bool) -> Result<(), String> {
        if self.state.update_stops.get(module) == Some(&by_update) {
            return Ok(());
        }
        self.append(Record::UpdateStop {
            module: module.into(),
            by_update,
        })
    }

    pub(super) fn commit(mut self, backend: &mut impl Recovery) -> Result<Outcome, String> {
        self.close_committed()?;
        self.cleanup_committed(backend)
    }

    fn close_committed(&mut self) -> Result<(), String> {
        let close = Record::Close {
            outcome: Outcome::Committed,
        };
        #[cfg(test)]
        if self
            .state
            .steps
            .first()
            .is_some_and(|step| matches!(step.action, Action::Bootstrap { .. }))
            && bootstrap::desktop::tests::failing(bootstrap::desktop::tests::Fault::Commit)
        {
            return Ok(self.inject_bootstrap_append_failure(close)?);
        }
        #[cfg(test)]
        if self.state.kind == JournalKind::Removal && FAIL_REMOVAL_CLOSE.replace(false) {
            self.append_with(close, |file, bytes| {
                file.write_all(&bytes[..3])?;
                Err(io::Error::other("injected removal commit write failure"))
            })?;
            unreachable!("injected write failure must be returned");
        }
        self.append(close)
    }

    #[cfg(test)]
    #[cfg(test)]
    fn inject_bootstrap_append_failure(&mut self, record: Record) -> Result<(), BootstrapError> {
        self.append_with_bootstrap(record, |file, bytes| {
            file.write_all(&bytes[..3])?;
            if bootstrap::desktop::tests::failing(bootstrap::desktop::tests::Fault::JournalDiskFull)
            {
                Err(crate::setup::bootstrap_error::disk_full_error())
            } else {
                Err(io::Error::other("injected bootstrap journal write failure"))
            }
        })
    }

    fn cleanup_committed(self, backend: &mut impl Recovery) -> Result<Outcome, String> {
        self.discard(backend, Outcome::Committed)
            .map_err(CleanupRefusal::after_commit)
    }

    fn discard(
        mut self,
        backend: &mut impl Recovery,
        outcome: Outcome,
    ) -> Result<Outcome, CleanupRefusal> {
        let mut busy = Vec::new();
        for index in 0..self.state.steps.len() {
            if !self.state.cleanup.contains_key(&index) {
                let step = &self.state.steps[index];
                let stage = step.action.file().map(|file| &file.staging_directory);
                if let Some(identity) = backend
                    .prepare_discard(self.id(), step, outcome)
                    .map_err(|error| CleanupRefusal::at(stage.unwrap_or(&step.target), error))?
                {
                    let path = stage
                        .ok_or_else(|| {
                            CleanupRefusal::at(&step.target, "staging cleanup without a file step")
                        })?
                        .clone();
                    self.append(Record::Cleanup {
                        index,
                        path,
                        identity,
                    })
                    .map_err(|error| CleanupRefusal::at(&self.path, error))?;
                }
            }
            if let Some((path, identity)) = self.state.cleanup.get(&index) {
                busy.extend(backend.discard(
                    self.id(),
                    &self.state.steps[index],
                    path,
                    identity,
                )?);
            }
            #[cfg(target_os = "macos")]
            desktop_bundle::cleanup_folder(&self.state.steps[index], outcome);
        }
        let mut recording_update = false;
        if let Some(id) = self.state.id.as_deref() {
            crate::window::upgrade_recording::record(|recording| {
                recording_update = true;
                recording.complete_transaction(
                    id,
                    outcome == Outcome::Committed,
                    // Refreshing the release list alone must not replace an older undo.
                    self.state
                        .steps
                        .iter()
                        .any(|step| !matches!(step.action, Action::ReleaseIndex { .. })),
                )
            })
            .map_err(|error| CleanupRefusal::at(&self.path, error))?;
        }
        // Upgrade undo needs the original parent in order to restore a removed file.
        if !recording_update || outcome == Outcome::Undone {
            let root = self.path.parent().expect("journal is beside the manifest");
            for step in &self.state.steps {
                match step.action {
                    Action::File(_) => {
                        super::release_notices::prune_for_path(root, &step.target);
                    }
                    Action::Bundle(_) => super::app_bundle::remove_empty_home(&step.target),
                    _ => {}
                }
            }
        }
        if !busy.is_empty() {
            let path = self.path.clone();
            retired::leave(self, &busy).map_err(|error| CleanupRefusal::at(&path, error))?;
            return Ok(outcome);
        }
        #[cfg(not(target_os = "macos"))]
        if outcome == Outcome::Committed {
            for step in &self.state.steps {
                if matches!(&step.action, Action::File(file) if file.after.is_none()) {
                    // The icon's removal stage had to stay until the commit.
                    // Only now can the icon's folder be empty.
                    super::desktop::prune_removed_icon_parent(&step.target);
                }
            }
        }
        #[cfg(target_os = "linux")]
        for step in &self.state.steps {
            if let Action::File(file) = &step.action {
                super::desktop::finish_theme_icon(
                    &step.target,
                    outcome == Outcome::Undone && file.before.is_none(),
                );
            }
        }
        drop(self.file);
        fs::remove_file(&self.path).map_err(|error| CleanupRefusal::at(&self.path, error))?;
        sync_parent(&self.path).map_err(|error| CleanupRefusal::at(&self.path, error))?;
        Ok(outcome)
    }

    fn append(&mut self, record: Record) -> Result<(), String> {
        self.append_bootstrap(record).map_err(String::from)
    }

    fn append_bootstrap(&mut self, record: Record) -> Result<(), BootstrapError> {
        self.append_with_bootstrap(record, |file, bytes| {
            file.write_all(bytes).and_then(|()| file.sync_all())
        })
    }

    #[cfg(test)]
    fn append_with(
        &mut self,
        record: Record,
        persist: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> Result<(), String> {
        self.append_with_bootstrap(record, persist)
            .map_err(String::from)
    }

    fn append_with_bootstrap(
        &mut self,
        record: Record,
        persist: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> Result<(), BootstrapError> {
        self.require_usable().map_err(BootstrapError::local)?;
        let mut bytes = serde_json::to_vec(&record)
            .map_err(|error| BootstrapError::local(journal_error(&self.path, error)))?;
        let mut next = self.state.clone();
        next.add(record)
            .map_err(|error| BootstrapError::local(journal_error(&self.path, error)))?;
        bytes.push(b'\n');
        let previous = self
            .file
            .seek(SeekFrom::End(0))
            .map_err(|error| journal_io_error(&self.path, &error))?;
        if let Err(error) = persist(&mut self.file, &bytes) {
            self.poisoned = true;
            if let Err(reset) = self
                .file
                .set_len(previous)
                .and_then(|()| self.file.sync_all())
            {
                return Err(BootstrapError::from_io(
                    journal_error(
                        &self.path,
                        format!("{error}; could not restore the previous journal length: {reset}"),
                    ),
                    &error,
                ));
            }
            return Err(journal_io_error(&self.path, &error));
        }
        self.state = next;
        #[cfg(test)]
        may_be_cut_off();
        Ok(())
    }

    fn require_usable(&self) -> Result<(), String> {
        if self.poisoned {
            return Err(journal_error(
                &self.path,
                "previous append failed; reopen the journal before recovering",
            ));
        }
        Ok(())
    }
}

pub(super) trait Recovery {
    /// Whether the module of `step` is off. `known` says that the journal knows
    /// about every stop by the command that wrote it.
    fn module_is_switched_off(&mut self, _step: &Step, _known: bool) -> bool {
        false
    }
    /// A module that this update had told to end may still be finishing its work.
    /// Have it started again after that.
    fn start_if_draining(&mut self, _step: &Step) {}

    fn is_applied(&mut self, step: &Step) -> Result<bool, String>;
    fn is_applied_with_mark(&mut self, step: &Step, _done: bool) -> Result<bool, String> {
        self.is_applied(step)
    }
    /// Check the recorded old state and that the new state can be replayed.
    fn can_replay(&mut self, id: &str, step: &Step) -> Result<bool, String>;
    fn replay(&mut self, id: &str, step: &Step) -> Result<(), String>;
    /// Start the new program of an activation once more and wait until it works
    /// or its time is over. It stays in both cases.
    fn start_new_again(&mut self, _step: &Step) -> Result<(), String> {
        Ok(())
    }
    fn undo(&mut self, id: &str, phase: Undo, step: &Step) -> Result<(), String>;
    fn restore_removed_modules(&mut self, _steps: &[Step]) -> Result<(), String> {
        Err("refusal: module control is required to undo setup removals; rerun ck setup".into())
    }
    fn prepare_discard(
        &mut self,
        id: &str,
        step: &Step,
        _outcome: Outcome,
    ) -> Result<Option<String>, String> {
        files::prepare_discard(id, step)
    }
    fn discard(
        &mut self,
        id: &str,
        step: &Step,
        path: &Path,
        identity: &str,
    ) -> Result<Vec<PathBuf>, CleanupRefusal> {
        files::discard(id, step, path, identity)
    }
}

#[derive(Debug)]
pub(super) struct CleanupRefusal {
    path: PathBuf,
    detail: String,
}

impl CleanupRefusal {
    fn at(path: &Path, detail: impl std::fmt::Display) -> Self {
        Self {
            path: path.to_owned(),
            detail: detail.to_string(),
        }
    }

    fn after_commit(self) -> String {
        format!("installed and recorded, but cleanup of {} was refused: {}; inspect or remove that file, then rerun", self.path.display(), self.detail)
    }
}

impl From<CleanupRefusal> for String {
    fn from(refusal: CleanupRefusal) -> Self {
        format!(
            "refusal: install journal cleanup {}: {}",
            refusal.path.display(),
            refusal.detail
        )
    }
}

fn journal_error(path: &Path, error: impl std::fmt::Display) -> String {
    format!("refusal: install journal {}: {error}", path.display())
}

fn journal_io_error(path: &Path, error: &io::Error) -> BootstrapError {
    BootstrapError::from_io(journal_error(path, error), error)
}

fn read_state(file: &mut File, path: &Path) -> Result<(State, Option<usize>), String> {
    let mut bytes = Vec::new();
    io::Read::read_to_end(file, &mut bytes).map_err(|error| journal_error(path, error))?;
    let end = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let mut state = State::default();
    for line in bytes[..end].split_inclusive(|byte| *byte == b'\n') {
        let record = serde_json::from_slice(line).map_err(|error| journal_error(path, error))?;
        state
            .add(record)
            .map_err(|error| journal_error(path, error))?;
    }
    Ok((state, (end != bytes.len()).then_some(end)))
}

#[cfg(unix)]
pub(crate) fn open_journal(path: &Path, create: bool) -> io::Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    let mut flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if create {
        flags |= OFlags::CREATE | OFlags::EXCL;
    }
    Ok(File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?))
}

#[cfg(windows)]
pub(crate) fn open_journal(path: &Path, create: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    if create {
        return subc_os::windows_acl::create_private_file(path);
    }
    // FILE_FLAG_OPEN_REPARSE_POINT; a link must not redirect the journal.
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0x0020_0000)
        .open(path)
}

#[cfg(unix)]
pub(crate) fn verify_journal_owner(file: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    if info.uid() != rustix::process::geteuid().as_raw()
        || info.mode() & 0o077 != 0
        || info.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "journal must be owner-only with exactly one name",
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn verify_journal_owner(file: &File) -> io::Result<()> {
    subc_os::windows_acl::verify_owner_only(file)
}

pub(crate) fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[cfg(test)]
mod tests;

pub(super) mod activation;
pub(super) mod bootstrap;
#[cfg(unix)]
pub(crate) mod bundle;
#[cfg(target_os = "macos")]
pub(in crate::setup) mod desktop_bundle;
pub(super) mod directory;
pub(super) mod files;
pub(crate) use files::{move_install_image, moves_mapped_image};
pub(crate) use retired::sweep as sweep_retired;
#[cfg(test)]
pub(crate) use retired::tests::left_by_an_update;
mod legacy;
#[cfg(unix)]
pub(super) mod profile;
#[cfg(unix)]
pub(super) mod program;
pub(super) mod registration;
pub(super) mod retired;
#[cfg(unix)]
pub(super) mod symlink;
pub(super) mod system;
pub(super) mod transaction;
#[cfg(windows)]
pub(super) mod user_path;
pub use bootstrap::entry as bootstrap_entry;

pub(crate) fn sync_parent(path: &Path) -> Result<(), String> {
    sync_parent_bootstrap(path).map_err(String::from)
}

fn sync_parent_bootstrap(path: &Path) -> Result<(), BootstrapError> {
    sync_parent_io(path).map_err(|error| journal_io_error(path, &error))
}

pub(in crate::setup) fn sync_parent_io(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The number of changes on the disk after which this thread's command ends.
    pub(crate) static CUT_OFF_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// A test ends a command here as if the computer had lost its power.
#[cfg(test)]
pub(crate) fn may_be_cut_off() {
    if let Some(left) = CUT_OFF_AFTER.get() {
        CUT_OFF_AFTER.set(left.checked_sub(1));
        if left == 0 {
            // Without the message of a panic.
            std::panic::resume_unwind(Box::new("cut off"));
        }
    }
}

#[cfg(feature = "test-support")]
pub(crate) fn crash_hook(point: &str) {
    if std::env::var("CK_TEST_INSTALL_CRASH_POINT").as_deref() != Ok(point) {
        return;
    }
    if let Some(marker) = std::env::var_os("CK_TEST_INSTALL_CRASH_MARKER") {
        // Tests poll for the marker and read it as soon as it exists, then
        // kill this process. Write it under another name and rename it into
        // place, so the marker never exists without its contents.
        let marker = std::path::PathBuf::from(marker);
        let partial = marker.with_extension("partial");
        fs::write(&partial, point).expect("write installer crash marker");
        fs::rename(&partial, &marker).expect("publish installer crash marker");
        // On Windows `ck` doesn't let other processes end it. A test that isn't
        // its parent asks for the end with this file. No destructor runs then.
        let end = marker.with_extension("end");
        while !end.exists() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::process::exit(137);
    }
}
