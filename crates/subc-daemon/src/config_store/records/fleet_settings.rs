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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    pub value: Option<serde_json::Value>,
    pub state: FleetRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub received_at_ms: u64,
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

impl FleetSettings {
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
