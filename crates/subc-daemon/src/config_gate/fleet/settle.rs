//! Settling one subject: which record its row holds, and which newer record
//! waits behind it as pending. Deliveries and rechecks both settle subjects
//! this way, so a recheck promotes a pending record exactly as a delivery of
//! it would.
//!
//! A held record that doesn't apply (a waiting or refused row, or a pending
//! record) is checked against the newest device keys before it can start
//! applying: a delivery verifies it again with the delivered devices and
//! records the verdict on the row, and a check without a delivery promotes
//! only a record the last delivery verified. A record whose device was removed
//! is dropped, leaving a tombstone; one that doesn't verify is kept but not
//! promoted.

use cortexkit_fleet_records::{Record, Setting};
use sha2::{Digest as _, Sha256};
use subc_protocol::fleet_settings::FleetRecordState;

use super::decide::{own_refusal, ModuleFacts, REASON_GUARD_UNAVAILABLE, REASON_SIGNER_UNKNOWN};
use super::records::{Delivered, Standing};
use super::subject::FleetValue;
use crate::config_store::FleetSettingRow;

/// A verified record (or a held one, verified when it was admitted) that
/// competes for its subject.
#[derive(Clone)]
pub(super) struct Candidate {
    pub setting: Setting,
    pub container_b64url: String,
    pub payload_b64url: String,
    pub value: FleetValue,
    pub received_at_ms: u64,
    /// Whether the record may become the subject's row. False only for a held
    /// record that doesn't apply and couldn't be checked against the newest
    /// key book; it stays held (as the row it already is, or as pending).
    pub promotable: bool,
    /// Ranks equal generations and ids by the record's canonical bytes.
    digest: [u8; 32],
}

impl Candidate {
    pub fn new(
        setting: Setting,
        container_b64url: String,
        payload_b64url: String,
        value: FleetValue,
        received_at_ms: u64,
    ) -> Self {
        Self {
            digest: record_digest(&setting),
            setting,
            container_b64url,
            payload_b64url,
            value,
            received_at_ms,
            promotable: true,
        }
    }

    /// The full rank: generation, then id, then canonical bytes.
    pub fn rank(&self) -> (u64, &str, [u8; 32]) {
        (self.setting.generation, &self.setting.id, self.digest)
    }

    /// The rank stored rows and tombstones keep: generation, then id.
    pub fn short_rank(&self) -> (u64, &str) {
        (self.setting.generation, &self.setting.id)
    }

    /// A held row (or its pending record) as a candidate again, from its
    /// decoded container.
    fn from_decoded(row: &FleetSettingRow, decoded: Delivered) -> Self {
        Self::new(
            decoded.record,
            row.container_b64url.clone(),
            row.payload_b64url.clone(),
            match &row.value {
                Some(value) => FleetValue::Set(value.clone()),
                None => FleetValue::Clear,
            },
            row.received_at_ms,
        )
    }

    pub fn to_row(&self, state: FleetRecordState, reason: Option<&str>) -> FleetSettingRow {
        FleetSettingRow {
            module_id: self.setting.subject.guard.clone(),
            pointer: self.setting.subject.key.clone(),
            record_id: self.setting.id.clone(),
            generation: self.setting.generation,
            container_b64url: self.container_b64url.clone(),
            payload_b64url: self.payload_b64url.clone(),
            value: self.value.clone().into_value(),
            state,
            reason: reason.map(str::to_owned),
            received_at_ms: self.received_at_ms,
            pending: None,
            verified: self.promotable,
            signer_removed: false,
        }
    }
}

/// A held subject: its row and pending record, after checking those that
/// don't apply against the newest key book.
pub(super) struct HeldSubject {
    /// The held row, or `None` when there is none or its signer was removed.
    pub prior: Option<FleetSettingRow>,
    /// The held records that decode and stay, as candidates.
    pub candidates: Vec<Candidate>,
    /// The held records whose signer was removed: `(generation, record id,
    /// container)`. They are dropped, each leaving a tombstone.
    pub removed: Vec<(u64, String, String)>,
}

/// Check the held `row` and its pending record. `standing` judges a record
/// that doesn't apply; a row that applies is never checked again, because a
/// later signer removal doesn't undo a value that applied.
pub(super) fn held_subject(
    row: &FleetSettingRow,
    standing: &dyn Fn(&FleetSettingRow, &Delivered) -> Standing,
) -> HeldSubject {
    let mut held = HeldSubject {
        prior: Some(row.clone()),
        candidates: Vec::new(),
        removed: Vec::new(),
    };
    for (is_row, stored) in
        std::iter::once((true, row)).chain(row.pending.as_deref().map(|p| (false, p)))
    {
        let Ok(decoded) = Delivered::decode(&stored.container_b64url, &stored.payload_b64url)
        else {
            // An undecodable row still sets the floor through `prior`.
            continue;
        };
        let verdict = if is_row && stored.applies() {
            Standing::Good
        } else if stored.signer_removed {
            // A delivery found its device removed while it couldn't change.
            Standing::Removed
        } else {
            standing(stored, &decoded)
        };
        if verdict == Standing::Removed {
            held.removed.push((
                stored.generation,
                stored.record_id.clone(),
                stored.container_b64url.clone(),
            ));
            if is_row {
                held.prior = None;
            }
            continue;
        }
        let mut candidate = Candidate::from_decoded(stored, decoded);
        candidate.promotable = verdict == Standing::Good;
        held.candidates.push(candidate);
    }
    if let Some(prior) = held.prior.as_mut() {
        prior.pending = None;
    }
    held
}

fn record_digest(setting: &Setting) -> [u8; 32] {
    Record::Setting(setting.clone())
        .canonical_bytes()
        .map(|bytes| Sha256::digest(bytes).into())
        .unwrap_or_default()
}

/// A candidate's own check: `None` when its module couldn't be checked here,
/// `Some(None)` when it passed, `Some(Some(reason))` when it was refused.
pub(super) type Check = Option<Option<&'static str>>;

pub(super) struct Settled {
    /// The row the subject holds now, with its pending record.
    pub row: FleetSettingRow,
    /// Each candidate's own check, in candidate order.
    pub checks: Vec<Check>,
}

/// Settle one subject of `module` at `pointer`.
///
/// `candidates` are sorted newest first and include the held row and its
/// pending record when they decode. `held` is the row held before. A record
/// whose rank is below the held row's never takes its place, so an old signed
/// record can't roll a setting back.
///
/// With the module's facts, the newest promotable record that passes its own
/// check is held as `applied`; when none passes, the newest promotable record
/// is held as `refused`. Without them nothing can be checked: a held value
/// that applies stays, and otherwise the newest promotable record is held as
/// `waiting`. A record that isn't promotable never becomes the row; when no
/// promotable record is eligible the held row stays. Either way, a newer
/// record than the one held becomes the subject's pending record, so a later
/// check can promote it and a plan chains past it. `None` only when there is
/// neither a held row nor a promotable candidate.
pub(super) fn settle(
    module: &str,
    pointer: &str,
    candidates: &[Candidate],
    held: Option<&FleetSettingRow>,
    facts: Option<&ModuleFacts>,
) -> Option<Settled> {
    let checks: Vec<Check> = candidates
        .iter()
        .map(|candidate| {
            facts.map(|facts| own_refusal(module, &facts.schema, pointer, &candidate.value))
        })
        .collect();
    let floor = held.map(FleetSettingRow::rank);
    let eligible = candidates
        .iter()
        .take_while(|candidate| floor.is_none_or(|floor| candidate.short_rank() >= floor))
        .count();
    // The eligible records that may become the row, newest first.
    let usable: Vec<usize> = (0..eligible)
        .filter(|index| candidates[*index].promotable)
        .collect();
    let mut row = match usable.first() {
        None => held.cloned(),
        Some(&newest) if facts.is_some() => Some(
            match usable.iter().find(|index| checks[**index] == Some(None)) {
                Some(&first) => candidates[first].to_row(FleetRecordState::Applied, None),
                None => {
                    candidates[newest].to_row(FleetRecordState::Refused, checks[newest].flatten())
                }
            },
        ),
        Some(&newest) => {
            if held.is_some_and(|held| {
                held.applies() || held.container_b64url == candidates[newest].container_b64url
            }) {
                held.cloned()
            } else {
                Some(
                    candidates[newest]
                        .to_row(FleetRecordState::Waiting, Some(REASON_GUARD_UNAVAILABLE)),
                )
            }
        }
    }?;
    row.pending = None;
    if let Some(top) = candidates.first().filter(|_| eligible > 0) {
        if top.short_rank() > row.rank() {
            let (state, reason) = match checks[0] {
                _ if !top.promotable => (FleetRecordState::Waiting, REASON_SIGNER_UNKNOWN),
                Some(Some(reason)) => (FleetRecordState::Refused, reason),
                _ => (FleetRecordState::Waiting, REASON_GUARD_UNAVAILABLE),
            };
            row.pending = Some(Box::new(top.to_row(state, Some(reason))));
        }
    }
    Some(Settled { row, checks })
}
