//! Deciding what one `config.fleet_deliver` call does: which record holds
//! each subject and what every delivered record answers. Pure: the caller
//! supplies the held rows and what it knows about each module, and publishes
//! the returned rows.
//!
//! A fleet value is merged as one unit per marked setting (see subc-config's
//! fleet module), so whether a value can be kept depends only on the
//! setting's own schema. This computer's own settings never refuse a fleet
//! value; when they set anything inside the setting, the fleet value is not
//! used there and the record is reported `applied_overridden`.

use std::collections::{BTreeMap, BTreeSet};

use cortexkit_fleet_records::{setting_subject_key, Refusal};
use serde_json::Value;
use subc_config::{Schema, ValidationContext};
use subc_protocol::fleet_settings::{
    FleetDeliverRequest, FleetDeliverResult, FleetRecordState, FLEET_DELIVER_MAX_RECORDS,
};

use super::records::Standing;
use super::records::{Delivered, DeviceBook, Undelivered};
use super::settle::{held_subject, settle, Candidate, Check, HeldSubject};
use super::subject::{self, FleetValue};
use crate::config_gate::GateError;
use crate::config_store::{FleetSettingRow, FleetSettings, MAX_TOMBSTONE_BYTES};

/// Reasons this guard adds to the record format's refusal codes.
pub(crate) const REASON_VALUE_INVALID: &str = "value_invalid";
pub(crate) const REASON_NOT_FLEET_SETTING: &str = "not_fleet_setting";
pub(crate) const REASON_SIGNER_UNKNOWN: &str = "signer_unknown";
pub(crate) const REASON_GUARD_UNAVAILABLE: &str = "guard_unavailable";
pub(crate) const REASON_GENERATION_CONFLICT: &str = "generation_conflict";
/// This computer already holds [`MAX_HELD_ROWS`] subjects or
/// [`MAX_FLEET_BYTES`] of rows for the fleet, or [`MAX_MODULE_ROWS`] subjects
/// for the module, and nothing could make room.
pub(crate) const REASON_FLEET_ROWS_FULL: &str = "fleet_rows_full";
/// The detached value is larger than [`MAX_PAYLOAD_BYTES`].
pub(crate) const REASON_PAYLOAD_TOO_LARGE: &str = "payload_too_large";
/// The signed container is larger than [`MAX_CONTAINER_B64URL_BYTES`].
pub(crate) const REASON_RECORD_TOO_LARGE: &str = "record_too_large";
/// The generation jumps more than [`MAX_GENERATION_STEP`] past the held one.
pub(crate) const REASON_GENERATION_OUT_OF_RANGE: &str = "generation_out_of_range";
/// Status only: the module's approved schema can't be parsed by this daemon,
/// so its views keep the fleet values they had, which may be an earlier
/// fleet's.
pub(crate) const REASON_SCHEMA_DAMAGED: &str = "schema_damaged";

/// The most subjects this computer keeps for one fleet. Rows live in the
/// configuration store, so the bound keeps fleet records from crowding out
/// the person's own approval history.
pub(crate) const MAX_HELD_ROWS: usize = 1024;
/// The most subjects this computer keeps for one module, so records for one
/// module (or for a module id that doesn't exist) can't take every row.
pub(crate) const MAX_MODULE_ROWS: usize = 128;
/// The most bytes of rows this computer keeps for one fleet, well under the
/// configuration store's own limit so the person's approval history keeps
/// its room.
pub(crate) const MAX_FLEET_BYTES: usize = 8 * 1024 * 1024;
/// The largest detached value accepted for one record.
pub(crate) const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
/// The largest signed container accepted for one record, as delivered
/// (base64url). A container may carry its value inline, but only a small one:
/// the row stores the container and the detached value side by side.
pub(crate) const MAX_CONTAINER_B64URL_BYTES: usize = 8 * 1024;
/// How far one record's generation may move past the held record for its
/// subject (or past 0 when none is held). Held records aren't verified again,
/// so without a bound a single signature with a huge generation could pin a
/// subject for good.
pub(crate) const MAX_GENERATION_STEP: u64 = 1 << 32;
const MAX_FLEET_ID_LEN: usize = 128;

/// A fleet id is 1 to 128 printable ASCII characters without spaces.
pub(crate) fn valid_fleet_id(fleet_id: &str) -> bool {
    (1..=MAX_FLEET_ID_LEN).contains(&fleet_id.len())
        && fleet_id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// What this computer knows about a module that settings name: its schema,
/// and its own user settings, read without any fleet value in them. The user
/// settings never decide whether a value is kept; they only say whether a
/// kept value is shown as `applied_overridden`.
pub(crate) struct ModuleFacts {
    pub schema: Schema,
    pub user: Option<Value>,
}

impl ModuleFacts {
    /// The pointers at or inside the marked setting `pointer` that this
    /// computer's user settings set. When there are any, the setting is the
    /// person's own and the fleet value is not used for it.
    pub(crate) fn overridden(&self, pointer: &str) -> Vec<String> {
        self.user
            .as_ref()
            .map(|user| self.schema.set_pointers_within(user, pointer))
            .unwrap_or_default()
    }
}

/// What this computer knows about the modules that settings name. A module
/// in neither set is not installed here, or has not declared its settings.
#[derive(Default)]
pub(crate) struct Modules {
    pub facts: BTreeMap<String, ModuleFacts>,
    /// Modules that are installed but whose settings can't be read right
    /// now. Their held rows stay exactly as they are.
    pub unreadable: BTreeSet<String>,
    /// The unreadable modules whose approved schema this daemon can't parse.
    /// `config.fleet_status` reports their subjects as `schema_damaged`.
    pub damaged: BTreeSet<String>,
}

impl From<BTreeMap<String, ModuleFacts>> for Modules {
    fn from(facts: BTreeMap<String, ModuleFacts>) -> Self {
        Self {
            facts,
            ..Self::default()
        }
    }
}

impl Modules {
    pub(crate) fn get(&self, module: &str) -> Option<&ModuleFacts> {
        self.facts.get(module)
    }
}

/// The state this computer reports for a held row: a kept value whose
/// setting the person's own settings set is `applied_overridden`. Rows store
/// only `applied`, so the report follows the person's settings as they change
/// without any new record.
pub(crate) fn shown_state(row: &FleetSettingRow, modules: &Modules) -> FleetRecordState {
    if !row.applies() {
        return row.state;
    }
    match modules.get(&row.module_id) {
        Some(facts) if row.value.is_some() && !facts.overridden(&row.pointer).is_empty() => {
            FleetRecordState::AppliedOverridden
        }
        _ => FleetRecordState::Applied,
    }
}

pub(crate) struct Decision {
    pub rows: FleetSettings,
    /// Answers in request order, leaving out records whose id couldn't be read.
    pub results: Vec<FleetDeliverResult>,
}

fn answer(record_id: &str, state: FleetRecordState, reason: Option<&str>) -> FleetDeliverResult {
    FleetDeliverResult::new(record_id, state, reason.map(str::to_owned))
}

fn refused(record_id: &str, reason: &str) -> FleetDeliverResult {
    answer(record_id, FleetRecordState::Refused, Some(reason))
}

/// Why a value can't be kept for `pointer` on this computer: the pointer
/// isn't a marked setting of the module's schema, or the value isn't valid
/// for the setting on its own. Nothing else this computer has is consulted:
/// a fleet value is merged as one unit, so its validity is its own.
pub(crate) fn own_refusal(
    module: &str,
    schema: &Schema,
    pointer: &str,
    value: &FleetValue,
) -> Option<&'static str> {
    if !subject::marked(schema, pointer) {
        return Some(REASON_NOT_FLEET_SETTING);
    }
    match value {
        FleetValue::Set(value)
            if schema
                .review_fleet_value(pointer, value, &ValidationContext::new(module, None))
                .is_err() =>
        {
            Some(REASON_VALUE_INVALID)
        }
        _ => None,
    }
}

/// Check the held rows of `module` again without a delivery, after its
/// settings declaration changed: at declare, or once an approval approves its
/// declaration. Each row and its pending record are settled as a delivery of
/// them would settle them (see [`settle`]), so a pending record that now
/// passes takes the row's place. There are no device keys here: a held record
/// that doesn't apply is promoted only when the last delivery verified it
/// (`verified`). This computer's settings are never consulted. A module that
/// isn't known or can't be read leaves its rows untouched; rows of a module
/// that is now reserved are dropped, leaving a tombstone. Subjects in `frozen`
/// (a project write in flight was checked against their records) are left
/// exactly as they are. `None` when nothing changes.
///
/// Counting whether `held` is within the caps encodes every row. With
/// `held_fits` the caller says that an earlier check of the same rows found
/// that it is, and learns whether this one did.
pub(crate) fn recheck_module(
    held: &FleetSettings,
    module: &str,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
    frozen: &BTreeSet<String>,
    held_fits: &mut bool,
) -> Option<FleetSettings> {
    if *held_fits && !reserved(module) && modules.get(module).is_none() {
        return None;
    }
    let mut rows = held.clone();
    // What the caps may roll back to: the held rows without the records this
    // check drops.
    let mut kept = held.rows.clone();
    let keys: Vec<String> = held
        .rows
        .iter()
        .filter(|(key, row)| row.module_id == module && !frozen.contains(*key))
        .map(|(key, _)| key.clone())
        .collect();
    if reserved(module) {
        for key in keys {
            if let Some(row) = rows.rows.remove(&key) {
                rows.bury(&held.fleet_id, &key, &row);
            }
        }
    } else if let Some(facts) = modules.get(module) {
        let standing = marked_standing;
        for key in keys {
            let row = &held.rows[&key];
            let mut subject = held_subject(row, &standing);
            for (generation, record_id, container) in &subject.removed {
                rows.bury_rank(&held.fleet_id, &key, *generation, record_id);
                match kept.get_mut(&key) {
                    Some(kept_row) if kept_row.container_b64url == *container => {
                        kept.remove(&key);
                    }
                    Some(kept_row)
                        if kept_row
                            .pending
                            .as_ref()
                            .is_some_and(|pending| pending.container_b64url == *container) =>
                    {
                        kept_row.pending = None;
                    }
                    _ => {}
                }
            }
            subject.candidates.sort_by(|a, b| b.rank().cmp(&a.rank()));
            match settle(
                module,
                &row.pointer,
                &subject.candidates,
                subject.prior.as_ref(),
                Some(facts),
            ) {
                Some(settled) => {
                    rows.rows.insert(key, settled.row);
                }
                None => {
                    // As in a delivery: the row's signer was removed (its
                    // tombstone is above) and the records left can't be
                    // promoted. They leave the rows without a tombstone: their
                    // own signers were only left out, so they may come back.
                    rows.rows.remove(&key);
                    kept.remove(&key);
                }
            }
        }
    }
    if !*held_fits || rows != *held {
        let caps = fit_caps(&mut rows, &kept, frozen, &BTreeSet::new(), modules);
        *held_fits = caps.fitted && rows == *held;
    }
    (rows != *held).then_some(rows)
}

/// An upper bound on a row's share of the serialized fleet rows: its key and
/// the row (with its pending record) encoded with the longest state and a
/// reason at least as long as any this guard stores, plus a separating comma.
/// Settling only changes states and reasons, so the bound holds whatever
/// state the row ends in.
fn row_bound(key: &str, row: &FleetSettingRow) -> usize {
    #[cfg(test)]
    ROW_BOUNDS_FOR_TEST.with(|count| count.set(count.get() + 1));
    let widen = |row: &mut FleetSettingRow| {
        row.state = FleetRecordState::AppliedOverridden;
        let reason = row.reason.as_deref().map_or(0, str::len).max(REASON_BOUND);
        row.reason = Some("x".repeat(reason));
    };
    let mut widest = row.clone();
    widen(&mut widest);
    if let Some(pending) = widest.pending.as_deref_mut() {
        widen(pending);
    }
    // A row that can't be encoded can't be stored either; count it as too
    // large to fit.
    let encoded =
        |bytes: serde_json::Result<Vec<u8>>| bytes.map_or(MAX_FLEET_BYTES, |bytes| bytes.len());
    encoded(serde_json::to_vec(key)) + 1 + encoded(serde_json::to_vec(&widest)) + 1
}

/// The longest reason this guard or the record format stores, rounded up.
const REASON_BOUND: usize = 48;

#[cfg(test)]
thread_local! {
    /// A lower row byte limit for tests, which can't easily fill 8 MiB.
    pub(crate) static FLEET_BYTES_FOR_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// How many rows were encoded to count their size.
    pub(crate) static ROW_BOUNDS_FOR_TEST: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// [`MAX_FLEET_BYTES`], or a test's lower limit.
fn max_fleet_bytes() -> usize {
    #[cfg(test)]
    if let Some(limit) = FLEET_BYTES_FOR_TEST.with(std::cell::Cell::get) {
        return limit;
    }
    MAX_FLEET_BYTES
}

/// The exact size of `rows` as the store encodes them.
pub(crate) fn encoded_bytes(rows: &FleetSettings) -> usize {
    serde_json::to_vec(rows).map_or(usize::MAX, |bytes| bytes.len())
}

/// What keeping the rows within the caps did.
#[derive(Default)]
struct Caps {
    /// Whether the rows were within the caps as they came.
    fitted: bool,
    /// Subjects whose new record was refused `fleet_rows_full`.
    full: BTreeSet<String>,
}

/// What the caps count, kept up to date while rows come and go.
struct Tally {
    /// Each row's [`row_bound`], and their sum.
    bounds: BTreeMap<String, usize>,
    bytes: usize,
    by_module: BTreeMap<String, usize>,
}

impl Tally {
    fn add(&mut self, key: &str, row: &FleetSettingRow) {
        let bound = row_bound(key, row);
        self.bounds.insert(key.to_owned(), bound);
        self.bytes += bound;
        match self.by_module.get_mut(&row.module_id) {
            Some(count) => *count += 1,
            None => {
                self.by_module.insert(row.module_id.clone(), 1);
            }
        }
    }

    fn remove(&mut self, key: &str, row: &FleetSettingRow) {
        self.bytes -= self.bounds.remove(key).unwrap_or_default();
        if let Some(count) = self.by_module.get_mut(&row.module_id) {
            *count -= 1;
        }
    }
}

/// Keep the final rows within the caps: [`MAX_MODULE_ROWS`] per module,
/// [`MAX_HELD_ROWS`] and [`MAX_FLEET_BYTES`] (counted by [`row_bound`]) per
/// fleet, with room kept for the tombstones. While the byte cap is broken, the
/// daemon first drops pending records this call added (each leaving a
/// tombstone, so a plan still chains past it). Then, while any cap is broken,
/// it turns away a record that arrived in this call and doesn't apply, putting
/// back the subject's held row. Then,
/// for an arrival that applies, it drops the oldest row that doesn't apply and
/// that this call didn't name (see [`victim`]), and only when there is none
/// turns that arrival away. Last, for rows stored before these caps, it drops
/// the oldest row this call didn't name, whatever its state. Every dropped
/// row leaves a tombstone.
fn fit_caps(
    rows: &mut FleetSettings,
    held: &BTreeMap<String, FleetSettingRow>,
    named: &BTreeSet<String>,
    arrived: &BTreeSet<String>,
    modules: &Modules,
) -> Caps {
    // Tombstones grow as rows are dropped, so their whole allowance is kept.
    let base = encoded_bytes(&FleetSettings {
        fleet_id: rows.fleet_id.clone(),
        ..FleetSettings::default()
    }) + MAX_TOMBSTONE_BYTES;
    let mut tally = Tally {
        bounds: BTreeMap::new(),
        bytes: base,
        by_module: BTreeMap::new(),
    };
    for (key, row) in &rows.rows {
        tally.add(key, row);
    }
    let mut arrivals: Vec<String> = arrived.iter().cloned().collect();
    let mut caps = Caps {
        fitted: true,
        ..Caps::default()
    };
    loop {
        let crowded = tally
            .by_module
            .iter()
            .find(|(_, count)| **count > MAX_MODULE_ROWS)
            .map(|(module, _)| module.clone());
        let bytes = tally.bytes;
        let scope = match crowded {
            Some(module) => Some(module),
            None if rows.rows.len() > MAX_HELD_ROWS || bytes > max_fleet_bytes() => None,
            None => break,
        };
        caps.fitted = false;
        if bytes > max_fleet_bytes() {
            // A pending record this call added is the first to go.
            let added = rows.rows.iter().find_map(|(key, row)| {
                let before = held.get(key).and_then(|held| held.pending.as_deref());
                let now = row.pending.as_deref();
                (now.is_some()
                    && now.map(|p| &p.container_b64url) != before.map(|p| &p.container_b64url))
                .then(|| key.clone())
            });
            if let Some(key) = added {
                let fleet_id = rows.fleet_id.clone();
                let row = rows.rows.get_mut(&key).expect("found above");
                tally.remove(&key, row);
                let dropped = row.pending.take().expect("found above");
                row.pending = held
                    .get(&key)
                    .filter(|held| held.container_b64url == row.container_b64url)
                    .and_then(|held| held.pending.clone());
                tally.add(&key, row);
                // Plans chain past the dropped record, and it can't come back.
                rows.bury_rank(&fleet_id, &key, dropped.generation, &dropped.record_id);
                continue;
            }
        }
        let in_scope = |row: &FleetSettingRow| {
            scope
                .as_deref()
                .is_none_or(|module| row.module_id == module)
        };
        // The arrival in scope to turn away next: the one with the latest
        // subject key among those that apply as `applying` says.
        let turnable = |applying: bool| {
            arrivals.iter().rposition(|key| {
                rows.rows
                    .get(key)
                    .is_some_and(|row| in_scope(row) && row.applies() == applying)
            })
        };
        // A record that wouldn't apply never makes room for itself; then old
        // rows that don't apply make room for one that does.
        let turned = turnable(false).or_else(|| {
            victim(rows, named, modules, &in_scope)
                .is_none()
                .then(|| turnable(true))
                .flatten()
        });
        if let Some(index) = turned {
            let key = arrivals.remove(index);
            if let Some(turned) = rows.rows.remove(&key) {
                tally.remove(&key, &turned);
            }
            if let Some(prior) = held.get(&key) {
                tally.add(&key, prior);
                rows.rows.insert(key.clone(), prior.clone());
            }
            caps.full.insert(key);
            continue;
        }
        let dropped = victim(rows, named, modules, &in_scope).or_else(|| {
            // Rows stored before these caps: drop the oldest this call didn't name.
            rows.rows
                .iter()
                .filter(|(key, row)| !named.contains(*key) && in_scope(row))
                .min_by_key(|(key, row)| (row.received_at_ms, (*key).clone()))
                .map(|(key, _)| key.clone())
        });
        let Some(key) = dropped else {
            break;
        };
        if let Some(row) = rows.rows.remove(&key) {
            let fleet_id = rows.fleet_id.clone();
            rows.bury(&fleet_id, &key, &row);
            tally.remove(&key, &row);
        }
    }
    caps
}

/// The oldest row in scope that doesn't apply and that this call didn't
/// name: a waiting row of a module not installed here, then a refused row,
/// then a clear.
fn victim(
    rows: &FleetSettings,
    named: &BTreeSet<String>,
    modules: &Modules,
    in_scope: &dyn Fn(&FleetSettingRow) -> bool,
) -> Option<String> {
    rows.rows
        .iter()
        .filter(|(key, row)| !named.contains(*key) && in_scope(row))
        .filter_map(|(key, row)| {
            let class = if row.state == FleetRecordState::Waiting
                && modules.get(&row.module_id).is_none()
                && !modules.unreadable.contains(&row.module_id)
            {
                0
            } else if row.state == FleetRecordState::Refused {
                1
            } else if row.applies() && row.value.is_none() {
                2
            } else {
                return None;
            };
            Some(((class, row.received_at_ms), key.clone()))
        })
        .min()
        .map(|(_, key)| key)
}

/// A held record's standing from the verdict the last delivery wrote on it
/// ([`mark_verdict`]): a check without a delivery has no device keys of its
/// own, and a delivery marks every held record before settling.
fn marked_standing(stored: &FleetSettingRow, _: &Delivered) -> Standing {
    if stored.signer_removed {
        Standing::Removed
    } else if stored.verified {
        Standing::Good
    } else {
        Standing::Unknown
    }
}

/// Record on a held record how `standing` judges it, without changing what
/// the subject holds: `verified` only for a record that
/// verifies, and `signer_removed` for one whose device was removed. A row that
/// applies is never checked again, as in [`held_subject`].
fn mark_verdict(
    stored: &mut FleetSettingRow,
    is_row: bool,
    standing: &dyn Fn(&FleetSettingRow, &Delivered) -> Standing,
) {
    if is_row && stored.applies() {
        return;
    }
    let Ok(decoded) = Delivered::decode(&stored.container_b64url, &stored.payload_b64url) else {
        return;
    };
    match standing(stored, &decoded) {
        Standing::Good => stored.verified = !stored.signer_removed,
        Standing::Unknown => stored.verified = false,
        Standing::Removed => {
            stored.verified = false;
            stored.signer_removed = true;
        }
    }
}

/// One delivered record that became a candidate for its subject, with its own
/// check.
struct Delivery {
    index: usize,
    record_id: String,
    generation: u64,
    container_b64url: String,
    check: Check,
}

/// Decide a delivery. `reserved` names module ids that never take fleet
/// settings.
///
/// Each subject is settled from its held row, the row's pending record and
/// the delivered records ([`settle`]): the newest record that passes its own
/// check ([`own_refusal`]) is held, never one older than the held row, and a
/// newer record that can't be taken yet becomes the pending record. A held
/// record delivered again byte for byte is not verified again, only checked.
/// A record at or below the tombstone of a dropped row is answered
/// `superseded`. Every answer is read from the final rows.
///
/// Subjects in `frozen` (a project write in flight was checked against their
/// records) stay exactly as held: their delivered records are answered
/// `waiting` (`guard_unavailable`) and not kept, and they count toward the
/// caps but are never dropped. `frozen` must be empty when the delivery names
/// another fleet.
pub(crate) fn decide(
    request: &FleetDeliverRequest,
    held: Option<&FleetSettings>,
    machine_id: &str,
    now_ms: u64,
    modules: &Modules,
    reserved: &dyn Fn(&str) -> bool,
    frozen: &BTreeSet<String>,
) -> Result<Decision, GateError> {
    if request.records.len() > FLEET_DELIVER_MAX_RECORDS {
        return Err(GateError::new(
            "invalid_control_body",
            format!("at most {FLEET_DELIVER_MAX_RECORDS} records per delivery"),
        ));
    }
    if !valid_fleet_id(&request.fleet_id) {
        return Err(GateError::new(
            "invalid_control_body",
            "fleet_id must be 1 to 128 printable ASCII characters without spaces",
        ));
    }
    let keys = DeviceBook::new(&request.devices)?;
    let mut rows = FleetSettings {
        fleet_id: request.fleet_id.clone(),
        ..FleetSettings::default()
    };
    match held {
        Some(held) if held.fleet_id == request.fleet_id => rows = held.clone(),
        Some(held) => {
            // Rows of another fleet stop applying as soon as a delivery names
            // a new one; their tombstones keep that fleet's old records out
            // if it comes back. Only this fleet's and the previous one's
            // tombstones are kept, so switching can't use up the allowance.
            rows.tombstones.clone_from(&held.tombstones);
            rows.keep_tombstones_of(&request.fleet_id, &held.fleet_id);
            for (key, row) in &held.rows {
                rows.bury(&held.fleet_id, key, row);
            }
        }
        None => {}
    }
    // Every held record that doesn't apply is verified again with this
    // delivery's device keys before it can be promoted, and the verdict is
    // kept on the row for checks without a delivery. One whose device was
    // removed is dropped, leaving a tombstone.
    let verify_held = |_: &FleetSettingRow, decoded: &Delivered| match decoded.verify(
        &request.fleet_id,
        machine_id,
        now_ms,
        &keys,
    ) {
        Ok(_) => Standing::Good,
        Err(Refusal::SignerRemoved) => Standing::Removed,
        Err(_) => Standing::Unknown,
    };
    // This delivery's verdict is written on every held record first, so
    // whatever the caps put back below carries it, not an earlier one's. A
    // frozen subject keeps what it holds, but its verdicts are kept too, and a
    // removed signer is marked so the record is dropped once the subject can
    // change again.
    for row in rows.rows.values_mut() {
        mark_verdict(row, true, &verify_held);
        if let Some(pending) = row.pending.as_deref_mut() {
            mark_verdict(pending, false, &verify_held);
        }
    }
    let mut held_subjects: BTreeMap<String, HeldSubject> = rows
        .rows
        .iter()
        .filter(|(key, _)| !frozen.contains(*key))
        .map(|(key, row)| (key.clone(), held_subject(row, &marked_standing)))
        .collect();
    let mut removed_containers = BTreeSet::new();
    for (key, subject) in &held_subjects {
        if subject.removed.is_empty() {
            continue;
        }
        for (generation, record_id, container) in &subject.removed {
            rows.bury_rank(&request.fleet_id, key, *generation, record_id);
            removed_containers.insert(container.clone());
        }
        // The dropped records leave the rows before anything can roll back to
        // them (the caps put back held rows).
        match &subject.prior {
            None => {
                rows.rows.remove(key);
            }
            Some(_) => {
                if let Some(row) = rows.rows.get_mut(key) {
                    if row.pending.as_ref().is_some_and(|pending| {
                        removed_containers.contains(&pending.container_b64url)
                    }) {
                        row.pending = None;
                    }
                }
            }
        }
    }
    let held_rows = rows.rows.clone();

    let mut results: Vec<Option<FleetDeliverResult>> = vec![None; request.records.len()];
    // Every subject a readable record names, refused or not, and every frozen
    // subject: eviction never drops a row this call names.
    let mut named = frozen.clone();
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
        named.insert(key.clone());
        let record_id = decoded.record.id.clone();
        if frozen.contains(&key) {
            results[index] = Some(answer(
                &record_id,
                FleetRecordState::Waiting,
                Some(REASON_GUARD_UNAVAILABLE),
            ));
            continue;
        }
        if removed_containers.contains(&delivered.container_b64url) {
            results[index] = Some(refused(&record_id, Refusal::SignerRemoved.code()));
            continue;
        }
        let held_copy = held_subjects.get(&key).and_then(|subject| {
            subject.candidates.iter().find(|held| {
                held.setting.id == record_id
                    && held.container_b64url == delivered.container_b64url
                    && held.payload_b64url == delivered.payload_b64url
            })
        });
        let held_row = held_rows.get(&key).is_some_and(|row| {
            std::iter::once(row)
                .chain(row.pending.as_deref())
                .any(|row| {
                    row.record_id == record_id
                        && row.container_b64url == delivered.container_b64url
                        && row.payload_b64url == delivered.payload_b64url
                })
        });
        let candidate = if let Some(held) = held_copy {
            held.clone()
        } else if held_row {
            // A held record whose stored container no longer decodes.
            continue;
        } else {
            if let Some(tomb) = rows.tombstone(&request.fleet_id, &key) {
                if (decoded.record.generation, record_id.as_str())
                    <= (tomb.generation, tomb.record_id.as_str())
                {
                    let reason = (decoded.record.generation == tomb.generation)
                        .then_some(REASON_GENERATION_CONFLICT);
                    results[index] = Some(answer(&record_id, FleetRecordState::Superseded, reason));
                    continue;
                }
            }
            if delivered.container_b64url.len() > MAX_CONTAINER_B64URL_BYTES {
                results[index] = Some(refused(&record_id, REASON_RECORD_TOO_LARGE));
                continue;
            }
            if delivered.payload_b64url.len() * 3 / 4 > MAX_PAYLOAD_BYTES {
                results[index] = Some(refused(&record_id, REASON_PAYLOAD_TOO_LARGE));
                continue;
            }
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
            let held_generation = held_rows.get(&key).map_or(0, |row| row.generation);
            if decoded.record.generation > held_generation.saturating_add(MAX_GENERATION_STEP) {
                results[index] = Some(refused(&record_id, REASON_GENERATION_OUT_OF_RANGE));
                continue;
            }
            Candidate::new(
                decoded.record,
                delivered.container_b64url.clone(),
                delivered.payload_b64url.clone(),
                value,
                now_ms,
            )
        };
        subjects
            .entry(key)
            .or_default()
            .push((Some(index), candidate));
    }

    // A held row and its pending record that this call didn't deliver still
    // compete for their subject. A held row whose container no longer decodes
    // keeps its place by rank: `settle` never lets a lower record replace it.
    for (key, subject) in &mut held_subjects {
        let candidates = subjects.entry(key.clone()).or_default();
        for stored in std::mem::take(&mut subject.candidates) {
            let delivered = candidates
                .iter()
                .any(|(_, candidate)| candidate.container_b64url == stored.container_b64url);
            if !delivered {
                candidates.push((None, stored));
            }
        }
    }

    // The row each subject stages before the caps, and every delivered
    // candidate to answer.
    let mut staged: BTreeMap<String, String> = BTreeMap::new();
    let mut deliveries: BTreeMap<String, Vec<Delivery>> = BTreeMap::new();
    let mut arrived = BTreeSet::new();
    for (key, mut candidates) in subjects {
        candidates.sort_by(|(_, a), (_, b)| b.rank().cmp(&a.rank()));
        let Some((_, top)) = candidates.first() else {
            // Nothing decodes: the held row stays unless its signer was removed.
            if held_subjects
                .get(&key)
                .is_some_and(|subject| subject.prior.is_none())
            {
                rows.rows.remove(&key);
            }
            continue;
        };
        let module = top.setting.subject.guard.clone();
        let pointer = top.setting.subject.key.clone();
        let prior = held_subjects
            .get(&key)
            .and_then(|subject| subject.prior.as_ref());
        // Reserved modules and malformed pointers never hold fleet rows.
        if reserved(&module) || subject::pointer_keys(&pointer).is_none() {
            for (index, candidate) in &candidates {
                if let Some(index) = index {
                    results[*index] =
                        Some(refused(&candidate.setting.id, REASON_NOT_FLEET_SETTING));
                }
            }
            if let Some(row) = rows.rows.remove(&key) {
                rows.bury(&request.fleet_id, &key, &row);
            }
            continue;
        }
        let only: Vec<Candidate> = candidates
            .iter()
            .map(|(_, candidate)| candidate.clone())
            .collect();
        let Some(settled) = settle(&module, &pointer, &only, prior, modules.get(&module)) else {
            // Nothing can hold the subject: its row's signer was removed (that
            // row's tombstone is above) and the held records left can't be
            // promoted. They leave the rows without a tombstone, because only
            // a record whose own signer was removed is buried: one whose
            // signer this book merely left out may be delivered again.
            rows.rows.remove(&key);
            continue;
        };
        if prior.is_none_or(|prior| prior.container_b64url != settled.row.container_b64url) {
            arrived.insert(key.clone());
        }
        staged.insert(key.clone(), settled.row.container_b64url.clone());
        rows.rows.insert(key.clone(), settled.row);
        let delivered = candidates
            .iter()
            .zip(settled.checks)
            .filter_map(|((index, candidate), check)| {
                Some(Delivery {
                    index: (*index)?,
                    record_id: candidate.setting.id.clone(),
                    generation: candidate.setting.generation,
                    container_b64url: candidate.container_b64url.clone(),
                    check,
                })
            })
            .collect();
        deliveries.insert(key, delivered);
    }

    let caps = fit_caps(&mut rows, &held_rows, &named, &arrived, modules);

    // Answer every delivered candidate from the final rows.
    for (key, delivered) in &deliveries {
        let row = rows.rows.get(key);
        let pending = row.and_then(|row| row.pending.as_deref());
        let rank = row.map(FleetSettingRow::rank);
        for delivery in delivered {
            let is = |row: Option<&FleetSettingRow>| {
                row.is_some_and(|row| row.container_b64url == delivery.container_b64url)
            };
            let result = if is(row) {
                let row = row.expect("matched");
                answer(
                    &delivery.record_id,
                    shown_state(row, modules),
                    row.reason.as_deref(),
                )
            } else if caps.full.contains(key) && staged.get(key) == Some(&delivery.container_b64url)
            {
                refused(&delivery.record_id, REASON_FLEET_ROWS_FULL)
            } else if is(pending) {
                let pending = pending.expect("matched");
                answer(
                    &delivery.record_id,
                    pending.state,
                    pending.reason.as_deref(),
                )
            } else if let Some(Some(reason)) = delivery.check {
                refused(&delivery.record_id, reason)
            } else if delivery.check.is_none()
                && rank.is_none_or(|rank| (delivery.generation, delivery.record_id.as_str()) > rank)
            {
                answer(
                    &delivery.record_id,
                    FleetRecordState::Waiting,
                    Some(REASON_GUARD_UNAVAILABLE),
                )
            } else {
                let reason = (rank.map(|(generation, _)| generation) == Some(delivery.generation))
                    .then_some(REASON_GENERATION_CONFLICT);
                answer(&delivery.record_id, FleetRecordState::Superseded, reason)
            };
            results[delivery.index] = Some(result);
        }
    }
    Ok(Decision {
        rows,
        results: results.into_iter().flatten().collect(),
    })
}
