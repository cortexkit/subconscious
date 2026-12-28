//! An approved snapshot as the store keeps it, and what is read from it.
//!
//! Every generation holds a snapshot of all approved inputs. Nothing changes it
//! after the commit, so its copies share one value and it is parsed only once.
//! The parsed form belongs to this one value: another snapshot is another value
//! with a parse of its own, so a reader can't get an outdated one.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::Snapshot;
use crate::config_gate::{GateError, GateSnapshot};

#[derive(Clone, Default)]
pub struct StoredSnapshot(Arc<Inner>);

#[derive(Default)]
struct Inner {
    raw: Snapshot,
    parsed: OnceLock<Result<ParsedSnapshot, GateError>>,
}

/// A parsed snapshot, whole and by module.
pub(crate) struct ParsedSnapshot {
    pub(crate) whole: Arc<GateSnapshot>,
    modules: BTreeMap<String, Arc<GateSnapshot>>,
}

impl ParsedSnapshot {
    fn new(raw: &Snapshot) -> Result<Self, GateError> {
        let whole = GateSnapshot::from_store(raw)?;
        let mut modules = BTreeMap::<String, GateSnapshot>::new();
        for (key, input) in &whole.inputs {
            if let Some(module) = key.module() {
                modules
                    .entry(module.to_owned())
                    .or_default()
                    .inputs
                    .insert(key.clone(), input.clone());
            }
        }
        Ok(Self {
            whole: Arc::new(whole),
            modules: modules
                .into_iter()
                .map(|(module, inputs)| (module, Arc::new(inputs)))
                .collect(),
        })
    }

    /// The inputs that belong to `module`, without those of the service.
    pub(crate) fn module(&self, module: &str) -> Arc<GateSnapshot> {
        self.modules.get(module).cloned().unwrap_or_default()
    }

    pub(crate) fn modules(&self) -> impl Iterator<Item = &String> {
        self.modules.keys()
    }
}

impl StoredSnapshot {
    pub(crate) fn parsed(&self) -> Result<&ParsedSnapshot, GateError> {
        self.0
            .parsed
            .get_or_init(|| ParsedSnapshot::new(&self.0.raw))
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Use the value of `other` if it is the same, instead of a copy of it.
    pub(super) fn share_with(&mut self, other: &Self) -> bool {
        if Arc::ptr_eq(&self.0, &other.0) {
            return true;
        }
        if self == other && super::shared::same_wire(self, other) {
            self.0 = other.0.clone();
            return true;
        }
        false
    }

    // Only the Unix tests need it.
    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn shares(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::ops::Deref for StoredSnapshot {
    type Target = Snapshot;
    fn deref(&self) -> &Snapshot {
        &self.0.raw
    }
}

impl From<Snapshot> for StoredSnapshot {
    fn from(raw: Snapshot) -> Self {
        Self(Arc::new(Inner {
            raw,
            parsed: OnceLock::new(),
        }))
    }
}

impl PartialEq for StoredSnapshot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.raw == other.0.raw
    }
}

impl std::fmt::Debug for StoredSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.raw.fmt(formatter)
    }
}

impl Serialize for StoredSnapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StoredSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Snapshot::deserialize(deserializer).map(Self::from)
    }
}
