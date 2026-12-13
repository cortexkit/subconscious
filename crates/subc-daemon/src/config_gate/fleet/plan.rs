//! Building the unsigned setting record that `config.plan` returns for a
//! fleet edit. Planning changes nothing here: the person's device signs the
//! record and the app publishes it to the fleet.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_fleet_records::{setting_subject_key, Record, Setting, SettingSubject};
use sha2::{Digest as _, Sha256};
use subc_control::config::ConfigFleetPlan;

use super::subject::FleetValue;
use crate::config_gate::{GateError, Result};
use crate::config_store::FleetSettings;

/// Inputs for one planned setting.
pub(crate) struct PlannedSetting<'a> {
    pub fleet_id: &'a str,
    pub machine_id: &'a str,
    pub module: &'a str,
    pub pointer: &'a str,
    pub value: FleetValue,
    pub issued_at_ms: u64,
    /// A fresh random record id: 32 lowercase hex digits.
    pub id: String,
}

/// A fresh record id from 128 random bits.
pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| GateError::new("config_unavailable", "no randomness for a record id"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The record, chained to the newest setting this computer holds for the
/// subject (generation 1 when it holds none).
pub(crate) fn plan(
    planned: PlannedSetting<'_>,
    held: Option<&FleetSettings>,
) -> Result<ConfigFleetPlan> {
    let subject = SettingSubject {
        guard: planned.module.to_owned(),
        key: planned.pointer.to_owned(),
    };
    let subject_key = setting_subject_key(&subject);
    let previous = held
        .filter(|held| held.fleet_id == planned.fleet_id)
        .and_then(|held| held.rows.get(&subject_key));
    let payload = serde_jcs::to_vec(&planned.value.payload()).map_err(GateError::invalid)?;
    let record = Record::Setting(Setting {
        id: planned.id,
        fleet_id: planned.fleet_id.to_owned(),
        issuer: planned.machine_id.to_owned(),
        subject,
        value_digest: format!("{:x}", Sha256::digest(&payload)),
        supersedes: previous.map(|row| row.record_id.clone()),
        generation: previous.map_or(1, |row| row.generation.saturating_add(1)),
        issued_at_ms: planned.issued_at_ms,
    });
    let bytes = record.canonical_bytes().map_err(|refusal| {
        GateError::new(
            "value_invalid",
            format!("the setting record is invalid: {refusal}"),
        )
    })?;
    let value = serde_json::from_slice(&bytes).map_err(GateError::invalid)?;
    Ok(ConfigFleetPlan::new(
        value,
        URL_SAFE_NO_PAD.encode(&bytes),
        URL_SAFE_NO_PAD.encode(&payload),
        subject_key,
    ))
}
