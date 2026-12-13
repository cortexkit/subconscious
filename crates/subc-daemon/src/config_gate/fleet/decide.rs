//! Deciding what one `config.fleet_deliver` call does: which record holds
//! each subject and what every delivered record answers. Pure: the caller
//! supplies the held rows and what it knows about each module, and publishes
//! the returned rows.

use std::collections::BTreeMap;

use cortexkit_fleet_records::{setting_subject_key, Record, Refusal, Setting};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use subc_config::{Layer, LayerValue, Schema, ValidationContext};
use subc_protocol::fleet_settings::{
    FleetDeliverRequest, FleetDeliverResult, FleetRecordState, FLEET_DELIVER_MAX_RECORDS,
};

use super::records::{Delivered, DeviceBook, Undelivered};
use super::subject::{self, FleetValue};
use crate::config_gate::GateError;
use crate::config_store::{FleetSettingRow, FleetSettings};

/// Reasons this guard adds to the record format's refusal codes.
pub(crate) const REASON_VALUE_INVALID: &str = "value_invalid";
pub(crate) const REASON_NOT_FLEET_SETTING: &str = "not_fleet_setting";
pub(crate) const REASON_SIGNER_UNKNOWN: &str = "signer_unknown";
pub(crate) const REASON_GUARD_UNAVAILABLE: &str = "guard_unavailable";
pub(crate) const REASON_GENERATION_CONFLICT: &str = "generation_conflict";

/// What this computer currently knows about a module that settings name.
pub(crate) struct ModuleFacts {
    pub schema: Schema,
    /// The module's own user settings document, when it has one.
    pub user: Option<Value>,
    /// Effective-value sources of the module's current user view.
    pub sources: BTreeMap<String, Layer>,
}

/// Facts per module id. A module missing here is not installed, or has not
/// declared its settings yet.
pub(crate) type Modules = BTreeMap<String, ModuleFacts>;

pub(crate) struct Decision {
    pub rows: FleetSettings,
    pub results: Vec<FleetDeliverResult>,
}

#[derive(Clone)]
struct Candidate {
    setting: Setting,
    container_b64url: String,
    payload_b64url: String,
    value: FleetValue,
    received_at_ms: u64,
    /// Ranks equal generations and ids by the record's canonical bytes.
    digest: [u8; 32],
}

impl Candidate {
    fn rank(&self) -> (u64, &str, [u8; 32]) {
        (self.setting.generation, &self.setting.id, self.digest)
    }

    fn from_row(row: &FleetSettingRow, setting: Setting) -> Self {
        Self {
            digest: record_digest(&setting),
            setting,
            container_b64url: row.container_b64url.clone(),
            payload_b64url: row.payload_b64url.clone(),
            value: match &row.value {
                Some(value) => FleetValue::Set(value.clone()),
                None => FleetValue::Clear,
            },
            received_at_ms: row.received_at_ms,
        }
    }
}

fn record_digest(setting: &Setting) -> [u8; 32] {
    Record::Setting(setting.clone())
        .canonical_bytes()
        .map(|bytes| Sha256::digest(bytes).into())
        .unwrap_or_default()
}

fn answer(record_id: &str, state: FleetRecordState, reason: Option<&str>) -> FleetDeliverResult {
    FleetDeliverResult::new(record_id, state, reason.map(str::to_owned))
}

fn refused(record_id: &str, reason: &str) -> FleetDeliverResult {
    answer(record_id, FleetRecordState::Refused, Some(reason))
}

/// The subject check of one verified record, or of a held row: the module is
/// known here, its schema marks the pointer, and a value validates with this
/// computer's own settings above it. No signature is involved.
fn subject_state(
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
    module: &str,
    pointer: &str,
    value: &FleetValue,
) -> (FleetRecordState, Option<&'static str>) {
    if reserved(module) || subject::pointer_keys(pointer).is_none() {
        return (FleetRecordState::Refused, Some(REASON_NOT_FLEET_SETTING));
    }
    let Some(facts) = modules.get(module) else {
        return (FleetRecordState::Waiting, Some(REASON_GUARD_UNAVAILABLE));
    };
    if !subject::marked(&facts.schema, pointer) {
        return (FleetRecordState::Refused, Some(REASON_NOT_FLEET_SETTING));
    }
    let FleetValue::Set(value) = value else {
        return (FleetRecordState::Applied, None);
    };
    if !subject::value_valid(&facts.schema, module, pointer, value) {
        return (FleetRecordState::Refused, Some(REASON_VALUE_INVALID));
    }
    // The value must also hold with this computer's own settings above it.
    if let (Some(user), Some(fleet)) = (&facts.user, subject::single_document(pointer, value)) {
        let layers = [
            LayerValue::new(Layer::Fleet, fleet),
            LayerValue::new(Layer::User, user.clone()),
        ];
        if facts
            .schema
            .review_tuple(&layers, &ValidationContext::new(module, None))
            .is_err()
        {
            return (FleetRecordState::Refused, Some(REASON_VALUE_INVALID));
        }
    }
    if subject::overridden(&facts.sources, pointer).is_empty() {
        (FleetRecordState::Applied, None)
    } else {
        (FleetRecordState::AppliedOverridden, None)
    }
}

/// Check the held rows of `module` again without a delivery, as `decide`
/// checks a held row: its signature is not verified again, only its subject.
/// Call it when the module's settings declaration becomes known or changes,
/// so a `waiting` row applies once its module is installed.
pub(crate) fn recheck_module(
    held: &FleetSettings,
    module: &str,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
) -> FleetSettings {
    let mut rows = held.clone();
    for row in rows.rows.values_mut().filter(|row| row.module_id == module) {
        let value = match &row.value {
            Some(value) => FleetValue::Set(value.clone()),
            None => FleetValue::Clear,
        };
        let (state, reason) =
            subject_state(modules, reserved, &row.module_id, &row.pointer, &value);
        row.state = state;
        row.reason = reason.map(str::to_owned);
    }
    rows
}

/// Decide a delivery. `reserved` names module ids that never take fleet
/// settings. A held record that is delivered again byte for byte is not
/// verified again: the removal of its signer after it was admitted doesn't
/// undo it. Its subject is checked again, so it can move between `waiting`,
/// `applied` and `applied_overridden` as modules are installed and settings change.
pub(crate) fn decide(
    request: &FleetDeliverRequest,
    held: Option<&FleetSettings>,
    machine_id: &str,
    now_ms: u64,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
) -> Result<Decision, GateError> {
    if request.records.len() > FLEET_DELIVER_MAX_RECORDS {
        return Err(GateError::new(
            "invalid_control_body",
            format!("at most {FLEET_DELIVER_MAX_RECORDS} records per delivery"),
        ));
    }
    if request.fleet_id.is_empty() {
        return Err(GateError::new("invalid_control_body", "fleet_id is empty"));
    }
    let keys = DeviceBook::new(&request.devices)?;
    // Rows of another fleet stop applying as soon as a delivery names a new one.
    let mut rows = held
        .filter(|held| held.fleet_id == request.fleet_id)
        .map(|held| held.rows.clone())
        .unwrap_or_default();

    let mut results: Vec<Option<FleetDeliverResult>> = vec![None; request.records.len()];
    let mut subjects: BTreeMap<String, Vec<(Option<usize>, Candidate)>> = BTreeMap::new();
    for (index, delivered) in request.records.iter().enumerate() {
        let decoded =
            match Delivered::decode(&delivered.container_b64url, &delivered.payload_b64url) {
                Ok(decoded) => decoded,
                Err(Undelivered::Unnamed) => continue,
                Err(Undelivered::Refused { record_id, reason }) => {
                    results[index] = Some(refused(&record_id, reason.code()));
                    continue;
                }
            };
        let key = setting_subject_key(&decoded.record.subject);
        let record_id = decoded.record.id.clone();
        let held_row = rows.get(&key).filter(|row| {
            row.record_id == record_id
                && row.container_b64url == delivered.container_b64url
                && row.payload_b64url == delivered.payload_b64url
        });
        let candidate = if let Some(row) = held_row {
            Candidate::from_row(row, decoded.record)
        } else {
            let payload = match decoded.verify(&request.fleet_id, machine_id, now_ms, &keys) {
                Ok(payload) => payload,
                Err(Refusal::SignerUnknown) => {
                    results[index] = Some(answer(
                        &record_id,
                        FleetRecordState::Waiting,
                        Some(REASON_SIGNER_UNKNOWN),
                    ));
                    continue;
                }
                Err(reason) => {
                    results[index] = Some(refused(&record_id, reason.code()));
                    continue;
                }
            };
            let Some(value) = FleetValue::from_payload(&payload) else {
                results[index] = Some(refused(&record_id, REASON_VALUE_INVALID));
                continue;
            };
            Candidate {
                digest: record_digest(&decoded.record),
                setting: decoded.record,
                container_b64url: delivered.container_b64url.clone(),
                payload_b64url: delivered.payload_b64url.clone(),
                value,
                received_at_ms: now_ms,
            }
        };
        subjects
            .entry(key)
            .or_default()
            .push((Some(index), candidate));
    }

    // A held row that this call didn't deliver still competes for its subject.
    for (key, row) in &rows {
        let delivered = subjects.get(key).is_some_and(|candidates| {
            candidates
                .iter()
                .any(|(_, candidate)| candidate.container_b64url == row.container_b64url)
        });
        if delivered {
            continue;
        }
        let setting = Delivered::decode(&row.container_b64url, &row.payload_b64url)
            .ok()
            .map(|decoded| decoded.record);
        if let Some(setting) = setting {
            subjects
                .entry(key.clone())
                .or_default()
                .push((None, Candidate::from_row(row, setting)));
        }
    }

    for (key, candidates) in subjects {
        let mut survivors = Vec::new();
        for (index, candidate) in candidates {
            let (state, reason) = subject_state(
                modules,
                reserved,
                &candidate.setting.subject.guard,
                &candidate.setting.subject.key,
                &candidate.value,
            );
            if state == FleetRecordState::Refused {
                if let Some(index) = index {
                    results[index] = Some(answer(&candidate.setting.id, state, reason));
                } else if let Some(row) = rows.get_mut(&key) {
                    // The held value no longer passes on this computer.
                    row.state = state;
                    row.reason = reason.map(str::to_owned);
                }
                continue;
            }
            survivors.push((index, candidate, state, reason));
        }
        let Some(winner) = survivors
            .iter()
            .max_by(|a, b| a.1.rank().cmp(&b.1.rank()))
            .map(|(_, candidate, state, reason)| (candidate.clone(), *state, *reason))
        else {
            continue;
        };
        let (winner, state, reason) = winner;
        for (index, candidate, _, _) in &survivors {
            let Some(index) = index else { continue };
            results[*index] = Some(if candidate.rank() == winner.rank() {
                // The winner itself, or a byte-identical replay of it.
                answer(&candidate.setting.id, state, reason)
            } else if candidate.setting.generation == winner.setting.generation {
                answer(
                    &candidate.setting.id,
                    FleetRecordState::Superseded,
                    Some(REASON_GENERATION_CONFLICT),
                )
            } else {
                answer(&candidate.setting.id, FleetRecordState::Superseded, None)
            });
        }
        rows.insert(
            key,
            FleetSettingRow {
                module_id: winner.setting.subject.guard.clone(),
                pointer: winner.setting.subject.key.clone(),
                record_id: winner.setting.id.clone(),
                generation: winner.setting.generation,
                container_b64url: winner.container_b64url,
                payload_b64url: winner.payload_b64url,
                value: winner.value.into_value(),
                state,
                reason: reason.map(str::to_owned),
                received_at_ms: winner.received_at_ms,
            },
        );
    }

    Ok(Decision {
        rows: FleetSettings {
            fleet_id: request.fleet_id.clone(),
            rows,
        },
        results: results.into_iter().flatten().collect(),
    })
}
