//! Building unsigned setting records: the one that `config.plan` returns for
//! a fleet edit, and those of `config.fleet_renew` for values that a new key
//! signs once more. This changes nothing here: the person's device signs the
//! records and the app publishes them to the fleet.

use std::ops::Bound;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_fleet_records::{setting_subject_key, Record, Setting, SettingSubject};
use sha2::{Digest as _, Sha256};
use subc_control::config::{ConfigFleetPlan, ConfigFleetRenewal};
use subc_protocol::fleet_settings::FleetRecordState;

use super::decide::{shown_state, Modules};
use super::records::held_signer;
use super::subject::FleetValue;
use crate::config_gate::{GateError, Result};
use crate::config_store::{FleetSettingRow, FleetSettings};

// The record contract requires the issuer to name the guard that enforces settings.
pub(super) const SETTING_GUARD_ID: &str = "subc";

/// Inputs for one planned setting.
pub(crate) struct PlannedSetting<'a> {
    pub fleet_id: &'a str,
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

/// The record that sets or clears the planned value; see [`chained`].
pub(crate) fn plan(
    planned: PlannedSetting<'_>,
    held: Option<&FleetSettings>,
) -> Result<ConfigFleetPlan> {
    let payload = serde_jcs::to_vec(&planned.value.payload()).map_err(GateError::invalid)?;
    let subject = SettingSubject {
        guard: planned.module.to_owned(),
        key: planned.pointer.to_owned(),
    };
    chained(
        planned.fleet_id,
        subject,
        &payload,
        planned.issued_at_ms,
        planned.id,
        held,
    )
}

/// The record for `payload`, chained to the newest setting this computer knows
/// for the subject: the held record, its pending record, or the tombstone of a
/// row it dropped (generation 1 when there is none).
fn chained(
    fleet_id: &str,
    subject: SettingSubject,
    payload: &[u8],
    issued_at_ms: u64,
    id: String,
    held: Option<&FleetSettings>,
) -> Result<ConfigFleetPlan> {
    let subject_key = setting_subject_key(&subject);
    let held = held.filter(|held| held.fleet_id == fleet_id);
    let row_rank = held
        .and_then(|held| held.rows.get(&subject_key))
        .map(|row| row.top_rank());
    let tomb_rank = held
        .and_then(|held| held.tombstone(fleet_id, &subject_key))
        .map(|tomb| (tomb.generation, tomb.record_id.as_str()));
    let previous = row_rank.max(tomb_rank);
    let record = Record::Setting(Setting {
        id,
        fleet_id: fleet_id.to_owned(),
        issuer: SETTING_GUARD_ID.to_owned(),
        subject,
        value_digest: format!("{:x}", Sha256::digest(payload)),
        supersedes: previous.map(|(_, id)| id.to_owned()),
        generation: match previous {
            Some((generation, _)) => generation.checked_add(1).ok_or_else(|| {
                GateError::new(
                    "value_invalid",
                    "the held setting's generation can't be followed",
                )
            })?,
            None => 1,
        },
        issued_at_ms,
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
        URL_SAFE_NO_PAD.encode(payload),
        subject_key,
    ))
}

/// The most renewals in one reply.
pub(crate) const MAX_RENEWALS: usize = 64;
/// The most bytes of one reply. A payload has at most 64 KiB, so a renewal
/// always fits.
pub(crate) const MAX_RENEWAL_BYTES: usize = 2 * 1024 * 1024;
/// Room for a reply without its renewals.
const RENEWAL_REPLY_BYTES: usize = 256;

#[cfg(test)]
thread_local! {
    /// A lower number of renewals in one reply, for a short sample.
    pub(crate) static RENEWALS_FOR_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// [`MAX_RENEWALS`], or a test's lower limit.
fn max_renewals() -> usize {
    #[cfg(test)]
    if let Some(limit) = RENEWALS_FOR_TEST.with(std::cell::Cell::get) {
        return limit;
    }
    MAX_RENEWALS
}

/// A record id for a renewal. Of two records with the same generation the one
/// with the higher id counts, so the zeros make a renewal lose against an edit
/// that the person made at the same time.
fn renewal_id() -> Result<String> {
    Ok(format!("00000000{}", &random_id()?[8..]))
}

/// Whether `row` holds a value that applies here, signed by `signer`, with no
/// newer record waiting behind it.
fn renewable(row: &FleetSettingRow, modules: &Modules, signer: &str) -> bool {
    row.value.is_some()
        && row.pending.is_none()
        && matches!(
            shown_state(row, modules),
            FleetRecordState::Applied | FleetRecordState::AppliedOverridden
        )
        && held_signer(row).as_deref() == Some(signer)
}

/// The values of `held` that apply here and that `signer` signed, as unsigned
/// records with the same payload bytes, in subject-key order after `after`.
/// Also the last subject key of the reply when more follow.
pub(crate) fn renewals(
    held: &FleetSettings,
    modules: &Modules,
    signer: &str,
    after: Option<&str>,
    issued_at_ms: u64,
) -> Result<(Vec<ConfigFleetRenewal>, Option<String>)> {
    let start = after.map_or(Bound::Unbounded, Bound::Excluded);
    let mut renewals: Vec<ConfigFleetRenewal> = Vec::new();
    let mut bytes = RENEWAL_REPLY_BYTES;
    for row in held
        .rows
        .range::<str, _>((start, Bound::Unbounded))
        .map(|(_, row)| row)
        .filter(|row| renewable(row, modules, signer))
    {
        let renewal = renewal(held, row, issued_at_ms).map_err(|error| {
            GateError::new(
                "config_unavailable",
                format!(
                    "{}: {} can't be renewed: {}",
                    row.module_id, row.pointer, error.detail
                ),
            )
        })?;
        bytes += serde_json::to_vec(&renewal)
            .map_err(GateError::invalid)?
            .len()
            + 1;
        if let Some(last) = renewals.last() {
            if renewals.len() >= max_renewals() || bytes > MAX_RENEWAL_BYTES {
                let next = last.plan.subject_key.clone();
                return Ok((renewals, Some(next)));
            }
        }
        renewals.push(renewal);
    }
    Ok((renewals, None))
}

fn renewal(
    held: &FleetSettings,
    row: &FleetSettingRow,
    issued_at_ms: u64,
) -> Result<ConfigFleetRenewal> {
    let payload = URL_SAFE_NO_PAD
        .decode(&row.payload_b64url)
        .map_err(GateError::invalid)?;
    let subject = SettingSubject {
        guard: row.module_id.clone(),
        key: row.pointer.clone(),
    };
    let record = chained(
        &held.fleet_id,
        subject,
        &payload,
        issued_at_ms,
        renewal_id()?,
        Some(held),
    )?;
    Ok(ConfigFleetRenewal::new(
        row.module_id.clone(),
        row.pointer.clone(),
        record,
    ))
}
