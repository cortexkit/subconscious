use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    ops::{Deref, DerefMut},
    sync::Arc,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A stored value that has the same JSON representation as its contents.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shared<T>(Arc<T>);

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self(Arc::new(value))
    }
}

impl<T: PartialEq + Serialize> Shared<T> {
    pub(super) fn share_with(&mut self, other: &Self) -> bool {
        if Arc::ptr_eq(&self.0, &other.0) {
            return true;
        }
        if self == other && same_wire(self, other) {
            self.0 = other.0.clone();
            return true;
        }
        false
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> AsRef<T> for Shared<T> {
    fn as_ref(&self) -> &T {
        self
    }
}

impl<T: Clone> DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(&mut self.0)
    }
}

impl<T: Serialize> Serialize for Shared<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Shared<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::from)
    }
}

// Some values compare equal but serialize differently, such as -0.0 and 0.0.
// Conversely, serialization may omit fields that only have meaning in memory.
pub(super) fn same_wire<T: Serialize>(left: &T, right: &T) -> bool {
    match (serde_json::to_vec(left), serde_json::to_vec(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Find equal payloads in a loaded body without keeping a second serialized history.
pub(super) struct SharePool<T> {
    by_wire_hash: HashMap<u64, Vec<T>>,
    hasher: RandomState,
    bytes: Vec<u8>,
    comparison: Vec<u8>,
}

impl<T: Clone + PartialEq + Serialize> SharePool<T> {
    pub(super) fn new() -> Self {
        Self {
            by_wire_hash: HashMap::new(),
            hasher: RandomState::new(),
            bytes: Vec::new(),
            comparison: Vec::new(),
        }
    }

    pub(super) fn share(&mut self, value: &mut T) {
        self.bytes.clear();
        if serde_json::to_writer(&mut self.bytes, &*value).is_err() {
            return;
        }
        let candidates = self
            .by_wire_hash
            .entry(self.hasher.hash_one(&self.bytes))
            .or_default();
        for candidate in candidates.iter() {
            self.comparison.clear();
            if candidate == value
                && serde_json::to_writer(&mut self.comparison, candidate).is_ok()
                && self.bytes == self.comparison
            {
                *value = candidate.clone();
                return;
            }
        }
        candidates.push(value.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_store::{DeliverySnapshot, Snapshot, StoredSnapshot};
    use serde_json::json;
    use subc_config::RecordedValue;
    use subc_protocol::config::{ConfigDeclarationPending, ConfigStatus, ConfigView};

    #[test]
    fn snapshot_sharing_distinguishes_signed_zero() {
        let snapshot = |number| {
            StoredSnapshot::from(Snapshot::from([(
                "setting".into(),
                RecordedValue::new(number),
            )]))
        };
        let mut positive = snapshot(json!(0.0));
        let mut negative = snapshot(json!(-0.0));
        assert_eq!(positive, negative);
        assert!(!negative.share_with(&positive));

        let mut pool = SharePool::new();
        pool.share(&mut positive);
        pool.share(&mut negative);
        assert!(!negative.shares(&positive));
        assert!(serde_json::to_string(&negative).unwrap().contains("-0.0"));
    }

    #[test]
    fn delivery_sharing_preserves_members_omitted_from_json() {
        let mut view = ConfigView::new(
            0,
            json!({}),
            Default::default(),
            Vec::new(),
            ConfigStatus::Active,
        );
        let mut delivered = DeliverySnapshot::default();
        delivered.modules.insert("part".into(), view.clone());
        view.declaration_pending = Some(ConfigDeclarationPending::default());
        let mut pending = DeliverySnapshot::default();
        pending.modules.insert("part".into(), view);
        assert!(same_wire(&delivered, &pending));
        assert!(!pending.share_with(&delivered));

        let mut pool = SharePool::new();
        pool.share(&mut delivered);
        pool.share(&mut pending);
        assert!(pending.modules["part"].declaration_pending.is_some());
    }
}
