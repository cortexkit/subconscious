use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use subc_config::{InputState, InputVector, RecordedValue};

use super::{GateError, Result};
use crate::config_store::Snapshot;

/// Semantic roles are supplied by the daemon's file capturer, never by a client.
/// Each module entry is also retained separately from the whole daemon document
/// so launch-policy changes participate in that module's read set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum InputKey {
    Daemon,
    Entry(String),
    Layer {
        module: String,
        path: String,
    },
    /// A project's read witness, including absent locations. The capturer binds
    /// the workspace/project locations, identities and byte digests (no raw bytes).
    ProjectTuple {
        module: String,
        project: String,
    },
    /// One physical workspace or project file, irrespective of which role reads it.
    ProjectFile {
        module: String,
        path: String,
    },
    Declaration(String),
    Program {
        module: String,
        path: String,
    },
}

impl InputKey {
    pub(super) fn is_legacy_daemon_authority(&self) -> bool {
        (matches!(
            self,
            Self::Declaration(_) | Self::Entry(_) | Self::Program { .. }
        )) && self.module() == Some(super::daemon_settings::DAEMON_SETTINGS_MODULE)
    }

    pub fn module(&self) -> Option<&str> {
        match self {
            Self::Daemon => None,
            Self::Entry(module) | Self::Declaration(module) => Some(module),
            Self::Layer { module, .. }
            | Self::ProjectTuple { module, .. }
            | Self::ProjectFile { module, .. }
            | Self::Program { module, .. } => Some(module),
        }
    }
    pub(crate) fn is_program(&self) -> bool {
        matches!(self, Self::Program { .. })
    }

    pub(super) fn is_project(&self) -> bool {
        matches!(self, Self::ProjectTuple { .. } | Self::ProjectFile { .. })
    }
}

/// `state` binds raw bytes AND retained file identity, including an absent-file
/// marker. `value` is the parsed, secret-redacted view used in plans and history.
/// This diagnostic capture never contains a credential or vault reference in
/// plaintext. Separate approved delivery bytes may contain reference strings;
/// literal secret values are refused before a plan or generation is retained.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapturedInput {
    pub state: InputState,
    pub value: RecordedValue,
}

/// Records where a program file lies on its disk. It protects only the moment
/// between the check of a file and its start, so it isn't part of what makes
/// two files the same program.
pub(crate) const FILE_OBJECT: &str = "file";

impl CapturedInput {
    /// What identifies a program: path, length, SHA-256 and, on macOS, the
    /// signature. A copy with the same bytes at the same path is the same
    /// program.
    pub(crate) fn program_content(&self) -> serde_json::Value {
        match &self.value {
            RecordedValue::Value { value } => {
                let mut content = value.clone();
                if let Some(content) = content.as_object_mut() {
                    content.remove(FILE_OBJECT);
                }
                content
            }
            other => serde_json::to_value(other).expect("recorded value is serializable"),
        }
    }

    /// A text member of a recorded program, such as its `path` after links are
    /// followed or its checksum in `raw`.
    pub(crate) fn program_member(&self, name: &str) -> Option<&str> {
        match &self.value {
            RecordedValue::Value { value } => value.get(name)?.as_str(),
            _ => None,
        }
    }

    /// The same program at another place.
    pub(super) fn with_program_path(mut self, path: &str) -> Self {
        if let RecordedValue::Value { value } = &mut self.value {
            value["path"] = path.into();
        }
        self
    }

    /// The program with the content that a release list names. Its length and
    /// signature aren't known, so this serves only a look at the lists.
    pub(super) fn with_listed_content(mut self, sha256: &str) -> Self {
        if let RecordedValue::Value { value } = &mut self.value {
            value["raw"] = format!("sha256:{sha256}").into();
        }
        self
    }

    pub(crate) fn same_program(&self, other: &Self) -> bool {
        self == other || self.program_content() == other.program_content()
    }
}

/// Whether `old` and `new` are the same set of program files.
pub(crate) fn same_programs(
    old: &BTreeMap<InputKey, CapturedInput>,
    new: &BTreeMap<InputKey, CapturedInput>,
) -> bool {
    old.len() == new.len()
        && old.iter().all(|(key, input)| {
            new.get(key)
                .is_some_and(|current| same_input(key, Some(input), Some(current)))
        })
}

fn same_input(key: &InputKey, old: Option<&CapturedInput>, new: Option<&CapturedInput>) -> bool {
    match (old, new) {
        (Some(old), Some(new)) if key.is_program() => old.same_program(new),
        _ => old == new,
    }
}

/// [`same_input`] for two values as the approved store holds them.
pub(crate) fn same_stored_input(
    key: &str,
    old: Option<&RecordedValue>,
    new: Option<&RecordedValue>,
) -> bool {
    let read = |value: Option<&RecordedValue>| match value {
        Some(RecordedValue::Value { value }) => {
            serde_json::from_value::<CapturedInput>(value.clone()).ok()
        }
        _ => None,
    };
    old == new
        || serde_json::from_str::<InputKey>(key).is_ok_and(|key| {
            key.is_program()
                && read(old)
                    .zip(read(new))
                    .is_some_and(|(old, new)| old.same_program(&new))
        })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GateSnapshot {
    pub inputs: BTreeMap<InputKey, CapturedInput>,
}

impl GateSnapshot {
    pub(super) fn strip_daemon_authority(&mut self) {
        self.inputs
            .retain(|key, _| !key.is_legacy_daemon_authority());
    }

    pub fn to_store(&self) -> Result<Snapshot> {
        self.inputs
            .iter()
            .map(|(key, input)| {
                Ok((
                    serde_json::to_string(key).map_err(GateError::invalid)?,
                    RecordedValue::new(serde_json::to_value(input).map_err(GateError::invalid)?),
                ))
            })
            .collect()
    }

    pub fn from_store(snapshot: &Snapshot) -> Result<Self> {
        let inputs = snapshot
            .iter()
            .map(|(key, value)| {
                let RecordedValue::Value { value } = value else {
                    return Err(GateError::invalid("invalid gate snapshot envelope"));
                };
                Ok((
                    serde_json::from_str(key).map_err(GateError::invalid)?,
                    serde_json::from_value(value.clone()).map_err(GateError::invalid)?,
                ))
            })
            .collect::<Result<_>>()?;
        Ok(Self { inputs })
    }

    pub(crate) fn modules(&self) -> BTreeSet<String> {
        self.inputs
            .keys()
            .filter_map(|key| key.module().map(str::to_owned))
            .collect()
    }

    pub(super) fn changed_keys<'a>(&'a self, other: &'a Self) -> BTreeSet<&'a InputKey> {
        self.inputs
            .keys()
            .chain(other.inputs.keys())
            .filter(|key| !same_input(key, self.inputs.get(key), other.inputs.get(key)))
            .collect()
    }

    /// This snapshot with other program files for `module`.
    pub(super) fn with_programs(
        &self,
        module: &str,
        programs: &BTreeMap<InputKey, CapturedInput>,
    ) -> Self {
        let mut next = self.clone();
        next.replace_programs(module, programs);
        next
    }

    pub(super) fn replace_programs(
        &mut self,
        module: &str,
        programs: &BTreeMap<InputKey, CapturedInput>,
    ) {
        self.inputs
            .retain(|key, _| !(key.is_program() && key.module() == Some(module)));
        self.inputs.extend(programs.clone());
    }

    /// The approved program files of `module`.
    pub(super) fn programs(&self, module: &str) -> BTreeMap<InputKey, CapturedInput> {
        self.inputs
            .iter()
            .filter(|(key, _)| key.is_program() && key.module() == Some(module))
            .map(|(key, input)| (key.clone(), input.clone()))
            .collect()
    }

    pub(super) fn carry_project_inputs(&mut self, previous: &Self) {
        for (key, input) in &previous.inputs {
            if key.is_project() {
                self.inputs
                    .entry(key.clone())
                    .or_insert_with(|| input.clone());
            }
        }
    }

    /// Aggregate the whole module inventory, not just paths that changed. This
    /// detects newly seen project layers and replaced covered files as well as
    /// edits to an unchanged project layer used by a bound check.
    pub fn read_set(&self, modules: &BTreeSet<String>) -> Result<InputVector> {
        let daemon = self
            .inputs
            .get(&InputKey::Daemon)
            .ok_or_else(|| GateError::invalid("snapshot has no subc.jsonc input"))?;
        let mut inputs = BTreeMap::from([("subc.jsonc".into(), daemon.state.clone())]);
        for module in modules {
            inputs.insert(
                format!(
                    "module:{}",
                    serde_json::to_string(module).expect("module id")
                ),
                self.module_witness(module)?,
            );
        }
        for (key, value) in &self.inputs {
            if let InputKey::ProjectTuple { module, project } = key {
                if modules.contains(module) {
                    let key = super::targets::project_input_key(module, project);
                    inputs.insert(
                        key,
                        InputState::Present {
                            digest: subc_config::raw_digest(
                                &serde_json::to_vec(value).map_err(GateError::invalid)?,
                            ),
                        },
                    );
                }
            }
        }
        Ok(InputVector::new(inputs))
    }

    pub(super) fn module_witness(&self, module: &str) -> Result<InputState> {
        let inventory: BTreeMap<_, _> = self
            .inputs
            .iter()
            .filter(|(key, _)| key.module() == Some(module) && !key.is_legacy_daemon_authority())
            .map(|(key, value)| (serde_json::to_string(key).expect("input key"), value))
            .collect();
        Ok(InputState::Present {
            digest: subc_config::raw_digest(
                &serde_json::to_vec(&inventory).map_err(GateError::invalid)?,
            ),
        })
    }

    pub(super) fn restore_programs_from(&mut self, current: &Self) -> Result<()> {
        for (key, identity) in self.inputs.iter_mut().filter(|(key, _)| key.is_program()) {
            *identity = current.inputs.get(key).cloned().ok_or_else(|| {
                GateError::new(
                    "program_missing",
                    "restored program path has no current captured identity",
                )
            })?;
        }
        Ok(())
    }
}
