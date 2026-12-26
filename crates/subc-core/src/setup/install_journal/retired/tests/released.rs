//! How `ck` 0.25.46 reads an install journal. 0.25.45 does it the same way.
//!
//! This is a copy of its records and of the rules by which it accepts them. Don't
//! keep it in step with today's: what a released `ck` can read doesn't change.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf};

const VERSION: u32 = 1;

/// What the sweep of retired journals needs.
#[derive(Debug, PartialEq)]
pub(super) struct Read {
    pub id: String,
    pub committed: Option<bool>,
    pub cleanup: Vec<(usize, PathBuf)>,
}

pub(super) fn read(bytes: &[u8]) -> Result<Read, String> {
    let mut state = State::default();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        let record = serde_json::from_slice(line).map_err(|error| error.to_string())?;
        state.add(record)?;
    }
    Ok(Read {
        id: state.id.ok_or("no transaction")?,
        committed: state.outcome.map(|outcome| outcome == Outcome::Committed),
        cleanup: state
            .cleanup
            .into_iter()
            .map(|(index, (path, _))| (index, path))
            .collect(),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Intent {
    Module { enabled: bool },
    Daemon { registered: bool },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Step {
    target: PathBuf,
    action: Action,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Action {
    File(FileStep),
    Bundle(FileStep),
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
        before_intent: Option<Intent>,
    },
    Registration {
        before: Registration,
        after: Registration,
    },
    UserPath {
        before: Option<UserPath>,
        after: Option<UserPath>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct UserPath {
    expandable: bool,
    units: Vec<u16>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    registered: bool,
    definition: PathBuf,
    definition_sha256: Option<String>,
    program: PathBuf,
    arguments: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Live {
    identity: String,
    build: Build,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "proof", rename_all = "kebab-case", deny_unknown_fields)]
enum Build {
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
struct FileStep {
    before: Option<String>,
    after: Option<String>,
    previous: Option<PathBuf>,
    staged: Option<PathBuf>,
    staging_directory: PathBuf,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Undo {
    Quiesce,
    Restore,
    Reactivate,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    Committed,
    Undone,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum JournalKind {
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
    /// The previous files must not come back, because a program among the new
    /// ones has updated its data and nothing has a copy of it.
    KeepNew {},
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

#[derive(Clone, Debug)]
struct State {
    id: Option<String>,
    kind: JournalKind,
    plan_digest: Option<String>,
    steps: Vec<Step>,
    done: Vec<bool>,
    end: End,
    untrusted_seal: bool,
    keep_new: bool,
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
            keep_new: false,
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
            Record::KeepNew {} if self.undo.is_none() => self.keep_new = true,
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

fn valid_id(id: &str) -> bool {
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
    fn file(&self) -> Option<&FileStep> {
        match self {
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
