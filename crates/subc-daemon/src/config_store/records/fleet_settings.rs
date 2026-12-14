//! Durable fleet setting rows: the newest verified setting record held for
//! each subject. They share the store's sealed publication boundary with the
//! generations they create, and they are kept when a module is uninstalled so
//! a reinstall picks its fleet values up again.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use subc_protocol::fleet_settings::FleetRecordState;

/// Rows for one fleet. Rows from an earlier fleet are dropped as a whole when
/// a delivery names another fleet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetSettings {
    pub fleet_id: String,
    /// Keyed by the record format's subject key for `{guard: module, key: pointer}`.
    pub rows: BTreeMap<String, FleetSettingRow>,
    /// The ranks of records this computer dropped (a row evicted for space,
    /// dropped by a fleet switch or because its module became reserved, a
    /// pending record dropped for space, or a record whose signer was
    /// removed), oldest first, for this fleet and the one before it only.
    /// Setting records never expire, so without these an older record
    /// delivered after its subject's row is gone would be taken as new. At
    /// most [`MAX_TOMBSTONES`] entries and [`MAX_TOMBSTONE_BYTES`] encoded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tombstones: Vec<FleetTombstone>,
}

/// The newest record of a subject whose row this computer dropped. A record
/// of the same fleet and subject at or below it is answered `superseded`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetTombstone {
    pub fleet_id: String,
    pub subject_key: String,
    pub generation: u64,
    pub record_id: String,
}

/// The most tombstones a store keeps; the oldest go first.
pub const MAX_TOMBSTONES: usize = 4096;
/// The most bytes the encoded tombstones may take; the oldest go first.
pub const MAX_TOMBSTONE_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredFleetSettingRow")]
pub struct FleetSettingRow {
    pub module_id: String,
    /// The JSON pointer of the marked setting.
    pub pointer: String,
    pub record_id: String,
    pub generation: u64,
    /// The signed container and its detached value exactly as delivered,
    /// both unpadded base64url.
    pub container_b64url: String,
    pub payload_b64url: String,
    /// The value the record sets, or `None` when the record clears the subject.
    /// It is not written to the store: reading a row derives it from
    /// `payload_b64url` again, so the store holds each value only once.
    #[serde(skip_serializing)]
    pub value: Option<serde_json::Value>,
    pub state: FleetRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub received_at_ms: u64,
    /// A newer record for the subject that this computer couldn't keep yet:
    /// its value was refused here, or its module isn't installed or can't be
    /// read while the held value applies. It is checked again with the row,
    /// and replaces the row once it passes. A newer one replaces it. Its own
    /// `pending` is always `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Box<FleetSettingRow>>,
    /// Whether the record verified against the device keys of the last
    /// delivery that saw it (on arrival, or again while it didn't apply). A
    /// check without a delivery has no device keys; it promotes a record that
    /// doesn't apply only when this is set, so a signer the last delivery
    /// removed or left out fails closed.
    #[serde(default)]
    pub verified: bool,
    /// Set when a delivery's device keys answered `signer_removed` for this
    /// record while its subject couldn't change (a project write checked
    /// against it was running). Such a record is dropped, leaving a tombstone,
    /// the next time its subject is settled, whatever the device keys say then.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signer_removed: bool,
}

/// A row as the store holds it: the decoded value isn't stored.
#[derive(Deserialize)]
struct StoredFleetSettingRow {
    module_id: String,
    pointer: String,
    record_id: String,
    generation: u64,
    container_b64url: String,
    payload_b64url: String,
    state: FleetRecordState,
    #[serde(default)]
    reason: Option<String>,
    received_at_ms: u64,
    #[serde(default)]
    pending: Option<Box<FleetSettingRow>>,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    signer_removed: bool,
}

impl From<StoredFleetSettingRow> for FleetSettingRow {
    fn from(stored: StoredFleetSettingRow) -> Self {
        Self {
            value: set_value(&stored.payload_b64url),
            module_id: stored.module_id,
            pointer: stored.pointer,
            record_id: stored.record_id,
            generation: stored.generation,
            container_b64url: stored.container_b64url,
            payload_b64url: stored.payload_b64url,
            state: stored.state,
            reason: stored.reason,
            received_at_ms: stored.received_at_ms,
            pending: stored.pending,
            verified: stored.verified,
            signer_removed: stored.signer_removed,
        }
    }
}

/// The value of a `{"set": value}` payload, or `None` for `{"clear": true}`.
/// Held payloads were verified and parsed before they were stored.
fn set_value(payload_b64url: &str) -> Option<serde_json::Value> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64url)
        .ok()?;
    match serde_json::from_slice::<serde_json::Value>(&bytes).ok()? {
        serde_json::Value::Object(mut object) => object.remove("set"),
        _ => None,
    }
}

impl FleetSettingRow {
    /// Whether this row's value belongs in the module's fleet layer. Only rows
    /// answered `applied` or `applied_overridden` take part; a clear takes part
    /// by contributing nothing.
    pub fn applies(&self) -> bool {
        matches!(
            self.state,
            FleetRecordState::Applied | FleetRecordState::AppliedOverridden
        )
    }
}

impl FleetSettingRow {
    /// The generation and record id that order records for one subject. A
    /// tie at both is broken by the canonical record bytes, which a stored
    /// row doesn't keep.
    pub fn rank(&self) -> (u64, &str) {
        (self.generation, &self.record_id)
    }

    /// The highest rank this row holds: its own, or its pending record's.
    pub fn top_rank(&self) -> (u64, &str) {
        self.pending
            .as_deref()
            .map_or(self.rank(), |pending| pending.rank().max(self.rank()))
    }
}

impl FleetSettings {
    /// Drop the tombstones of every fleet but `current` and `previous`, so
    /// switching between fleets can't use up the tombstone allowance.
    pub fn keep_tombstones_of(&mut self, current: &str, previous: &str) {
        self.tombstones
            .retain(|tomb| tomb.fleet_id == current || tomb.fleet_id == previous);
    }

    /// The tombstone for `subject_key` in `fleet_id`, if any.
    pub fn tombstone(&self, fleet_id: &str, subject_key: &str) -> Option<&FleetTombstone> {
        self.tombstones
            .iter()
            .find(|tomb| tomb.fleet_id == fleet_id && tomb.subject_key == subject_key)
    }

    /// Remember that `row` of `fleet_id` was dropped, at the highest rank it
    /// held, then keep the tombstones within their bounds, oldest first.
    pub fn bury(&mut self, fleet_id: &str, subject_key: &str, row: &FleetSettingRow) {
        let (generation, record_id) = row.top_rank();
        self.bury_rank(fleet_id, subject_key, generation, record_id);
    }

    /// Remember the rank `(generation, record_id)` for a subject of
    /// `fleet_id`; see [`Self::bury`].
    pub fn bury_rank(
        &mut self,
        fleet_id: &str,
        subject_key: &str,
        generation: u64,
        record_id: &str,
    ) {
        if self.tombstone(fleet_id, subject_key).is_some_and(|tomb| {
            (tomb.generation, tomb.record_id.as_str()) >= (generation, record_id)
        }) {
            return;
        }
        let tomb = FleetTombstone {
            fleet_id: fleet_id.to_owned(),
            subject_key: subject_key.to_owned(),
            generation,
            record_id: record_id.to_owned(),
        };
        self.tombstones
            .retain(|old| old.fleet_id != fleet_id || old.subject_key != subject_key);
        self.tombstones.push(tomb);
        let size = |tomb: &FleetTombstone| {
            serde_json::to_vec(tomb).map_or(MAX_TOMBSTONE_BYTES, |bytes| bytes.len() + 1)
        };
        let mut bytes: usize = self.tombstones.iter().map(size).sum();
        while self.tombstones.len() > MAX_TOMBSTONES || bytes > MAX_TOMBSTONE_BYTES {
            bytes -= size(&self.tombstones.remove(0));
        }
    }

    /// The applying rows of one module, in subject-key order.
    pub fn module_rows<'a>(
        &'a self,
        module: &'a str,
    ) -> impl Iterator<Item = &'a FleetSettingRow> + 'a {
        self.rows
            .values()
            .filter(move |row| row.module_id == module && row.applies())
    }
}
