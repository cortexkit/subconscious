//! Binding a settings plan to the fleet values it was made against.
//!
//! A local edit inside a fleet-marked setting takes the whole setting from
//! the fleet (see subc-config's one-unit merge), so an app that edits one
//! field writes a copy of the shared value with the edit. If the fleet value
//! changes while that plan waits for approval, applying the copy would put an
//! old shared value back without anyone seeing it. So a plan records the held
//! fleet record of every setting marked `x-ck-fleet` that its user, workspace
//! or project edits touch,
//! under `fleet_records` in the plan's apply plan (part of what the plan's
//! digest covers, so it can't be changed after review), and applying it
//! refuses `plan_stale` when any of them changed.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use subc_config::Schema;

use crate::config_gate::{GateError, Result};
use crate::config_store::FleetSettings;

/// The key the bindings use in a plan's apply plan.
pub(crate) const APPLY_PLAN_KEY: &str = "fleet_records";

/// The fleet record a plan saw for one marked setting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FleetBinding {
    pub module_id: String,
    pub pointer: String,
    /// The fleet this computer held records of, or `None` when it held none.
    pub fleet_id: Option<String>,
    /// The held record, or `None` when this computer held none.
    pub record_id: Option<String>,
    pub generation: Option<u64>,
    /// SHA-256 (hex) of the held record's container as delivered. Two records
    /// can share a generation and id; the container tells them apart.
    pub record_digest: Option<String>,
    /// Whether the held record's value applied.
    pub applies: bool,
}

/// Whether an edit at `path` touches the marked setting `marked`: it edits
/// the setting, something inside it, or an object that holds it.
fn touches(path: &str, marked: &str) -> bool {
    path == marked
        || path
            .strip_prefix(marked)
            .is_some_and(|rest| rest.starts_with('/'))
        || marked
            .strip_prefix(path)
            .is_some_and(|rest| path.is_empty() || rest.starts_with('/'))
}

fn binding(module: &str, pointer: &str, held: Option<&FleetSettings>) -> FleetBinding {
    let row = held.and_then(|held| {
        held.rows
            .values()
            .find(|row| row.module_id == module && row.pointer == pointer)
    });
    FleetBinding {
        module_id: module.to_owned(),
        pointer: pointer.to_owned(),
        fleet_id: held.map(|held| held.fleet_id.clone()),
        record_id: row.map(|row| row.record_id.clone()),
        generation: row.map(|row| row.generation),
        record_digest: row
            .map(|row| format!("{:x}", Sha256::digest(row.container_b64url.as_bytes()))),
        applies: row.is_some_and(|row| row.applies()),
    }
}

/// The bindings for one edit of `module` at `path`.
pub(crate) fn for_edit(
    schema: &Schema,
    module: &str,
    path: &str,
    held: Option<&FleetSettings>,
) -> Vec<FleetBinding> {
    schema
        .fleet_settings()
        .into_iter()
        .filter(|marked| touches(path, marked))
        .map(|marked| binding(module, &marked, held))
        .collect()
}

/// The bindings an apply plan records.
pub(crate) fn of_plan(apply_plan: &Value) -> Result<Vec<FleetBinding>> {
    apply_plan
        .get(APPLY_PLAN_KEY)
        .map(|bound| serde_json::from_value(bound.clone()).map_err(GateError::invalid))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// The bindings of project writes that passed [`check`] and are still in
/// flight on the registry-root I/O pool. A write runs after the owner lock is
/// released, so until it ends a fleet publication must not change a record
/// one of them was checked against.
#[derive(Clone, Default)]
pub(crate) struct BoundWrites(Arc<Mutex<BoundState>>);

#[derive(Default)]
struct BoundState {
    next: u64,
    writes: BTreeMap<u64, Vec<FleetBinding>>,
}

/// Holds one write's bindings until it is dropped. The write's job owns it,
/// so it is dropped when the job ends, however it ends (done, failed, timed
/// out in the queue, or panicked), even after its caller stopped waiting.
/// Dropping it runs its release action, which checks the held modules again:
/// a check made while the write held them left those subjects as they were.
pub(crate) struct BoundWrite {
    writes: BoundWrites,
    token: u64,
    deadline: Instant,
    on_release: Option<Box<dyn FnOnce() + Send>>,
}

/// What a project write asks to hold: the bindings it was checked against and
/// what to do once it ends.
pub(crate) struct HoldRequest {
    pub writes: BoundWrites,
    pub bindings: Vec<FleetBinding>,
    pub on_release: Box<dyn FnOnce() + Send>,
}

impl BoundWrites {
    /// Hold `bindings` until the returned value is dropped. `deadline` is when
    /// the write's caller stops waiting; a write that ends later is logged.
    pub(crate) fn hold(
        &self,
        bindings: Vec<FleetBinding>,
        deadline: Instant,
        on_release: Box<dyn FnOnce() + Send>,
    ) -> BoundWrite {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.next += 1;
        let token = state.next;
        if !bindings.is_empty() {
            state.writes.insert(token, bindings);
        }
        BoundWrite {
            writes: self.clone(),
            token,
            deadline,
            on_release: Some(on_release),
        }
    }

    /// The subject keys a write in flight was checked against. Fleet
    /// deliveries and checks leave these subjects exactly as they are.
    pub(crate) fn subjects(&self) -> BTreeSet<String> {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .writes
            .values()
            .flatten()
            .map(|bound| {
                cortexkit_fleet_records::setting_subject_key(
                    &cortexkit_fleet_records::SettingSubject {
                        guard: bound.module_id.clone(),
                        key: bound.pointer.clone(),
                    },
                )
            })
            .collect()
    }
}

impl Drop for BoundWrite {
    fn drop(&mut self) {
        let mut state = self
            .writes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.writes.remove(&self.token).is_some() && Instant::now() > self.deadline {
            tracing::warn!(
                "a project settings write bound to fleet records ended after its caller stopped waiting"
            );
        }
        drop(state);
        if let Some(on_release) = self.on_release.take() {
            on_release();
        }
    }
}

/// Refuse `plan_stale` when a fleet record the plan was bound to changed.
pub(crate) fn check(apply_plan: &Value, held: Option<&FleetSettings>) -> Result<()> {
    let bound = of_plan(apply_plan)?;
    if bound
        .iter()
        .any(|binding| self::binding(&binding.module_id, &binding.pointer, held) != *binding)
    {
        return Err(GateError::new(
            "plan_stale",
            "a fleet setting the plan edits changed; plan again",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{binding, check, touches, APPLY_PLAN_KEY};
    use crate::config_store::{FleetSettingRow, FleetSettings};
    use subc_protocol::fleet_settings::FleetRecordState;

    fn held(fleet: &str, container: &str) -> FleetSettings {
        let row = FleetSettingRow {
            module_id: "m".into(),
            pointer: "/limit".into(),
            record_id: "a".repeat(32),
            generation: 2,
            container_b64url: container.into(),
            payload_b64url: String::new(),
            value: Some(serde_json::json!(7)),
            state: FleetRecordState::Applied,
            reason: None,
            received_at_ms: 0,
            pending: None,
            verified: true,
            signer_removed: false,
        };
        FleetSettings {
            fleet_id: fleet.into(),
            rows: [("key".to_owned(), row)].into(),
            ..FleetSettings::default()
        }
    }

    #[test]
    fn fleet_binding_goes_stale_on_another_fleet_or_other_record_bytes() {
        let before = held("one", "container");
        let plan = serde_json::json!({
            APPLY_PLAN_KEY: [binding("m", "/limit", Some(&before))]
        });
        check(&plan, Some(&before)).unwrap();
        // The same generation and id in another fleet.
        assert_eq!(
            check(&plan, Some(&held("two", "container")))
                .unwrap_err()
                .code,
            "plan_stale"
        );
        // The same generation and id with other bytes (a record that ranks
        // above it by digest).
        assert_eq!(
            check(&plan, Some(&held("one", "another container")))
                .unwrap_err()
                .code,
            "plan_stale"
        );
    }

    #[test]
    fn fleet_binding_touches_the_setting_its_members_and_its_holders() {
        assert!(touches("/spend", "/spend"));
        assert!(touches("/spend/daily", "/spend"));
        assert!(touches("/group", "/group/spend"));
        assert!(touches("", "/spend"));
        assert!(!touches("/spending", "/spend"));
        assert!(!touches("/spend", "/spending"));
        assert!(!touches("/other", "/spend"));
    }
}
