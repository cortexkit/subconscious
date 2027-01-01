//! One run of `ck upgrade` as `updates.status` and `ck --json upgrade --last`
//! show it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{upgrade_check::required_option, UpgradeCheckReport};

open_string_enum! {
    /// Where a run is. A reader that wants to know what came out of a finished
    /// run looks at `result` and `reason` first.
    #[non_exhaustive]
    UpdateRunState {
        Running => "running",
        /// Everything in the plan is updated, or there was nothing to update.
        Succeeded => "succeeded",
        /// Something in the plan isn't updated, also when the person said no.
        Failed => "failed",
        /// The run ended without a last word. The next `ck` command finishes or
        /// undoes what it left.
        Interrupted => "interrupted",
    }
}

open_string_enum! {
    /// What a finished run changed.
    #[non_exhaustive]
    UpdateRunResult {
        Updated => "updated",
        /// Some parts are updated and others aren't.
        Partly => "partly",
        NothingChanged => "nothing_changed",
        /// The person stopped the run before it made any changes.
        Stopped => "stopped",
        Failed => "failed",
    }
}

/// Why a run didn't do what it was started for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UpdateRunError {
    /// Open string: newer writers can explain new causes.
    pub code: String,
    /// One line for the person.
    pub sentence: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl UpdateRunError {
    pub fn new(code: impl Into<String>, sentence: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            sentence: sentence.into(),
            extra: BTreeMap::new(),
        }
    }
}

/// One run of `ck upgrade`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UpdateRun {
    /// Later runs have greater ids, also when the clock was set back.
    pub run_id: String,
    pub state: UpdateRunState,
    /// Whether a running update still accepts a stop request.
    #[serde(default)]
    pub can_stop: bool,
    /// Null until the run is finished, and for an interrupted one.
    #[serde(deserialize_with = "required_option")]
    pub result: Option<UpdateRunResult>,
    /// Why nothing changed: `up_to_date`, `not_approved`, `stopped`, or
    /// `app_needs_newer_system` if the only update was a version of the app
    /// that can't run on this computer. Null otherwise.
    #[serde(deserialize_with = "required_option")]
    pub reason: Option<String>,
    #[serde(deserialize_with = "required_option")]
    pub plan_digest: Option<String>,
    /// Wall-clock times, which can jump. Don't compute with them.
    #[serde(deserialize_with = "required_option")]
    pub started_at_ms: Option<u64>,
    #[serde(deserialize_with = "required_option")]
    pub finished_at_ms: Option<u64>,
    #[serde(deserialize_with = "required_option")]
    pub error: Option<UpdateRunError>,
    /// Parts that ran well before this update and don't at its end, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worse: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl UpdateRun {
    /// A run that goes on and about which nothing else is known yet.
    pub fn running(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            state: UpdateRunState::Running,
            can_stop: false,
            result: None,
            reason: None,
            plan_digest: None,
            started_at_ms: None,
            finished_at_ms: None,
            error: None,
            worse: None,
            extra: BTreeMap::new(),
        }
    }

    /// Progress of a running update, if the writer recorded a phase and plan.
    pub fn progress(&self) -> Option<UpdateProgress> {
        serde_json::from_value(self.extra.get("progress")?.clone()).ok()
    }

    pub fn set_progress(&mut self, progress: UpdateProgress) {
        if let Ok(value) = serde_json::to_value(progress) {
            self.extra.insert("progress".into(), value);
        }
    }
}

/// Work recorded in the update journal. Phase is an open string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProgress {
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    pub done: usize,
    pub of: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
}

const APPLY: &str = "apply";

impl UpgradeCheckReport {
    /// The report's optional `apply` member, as it was written.
    pub fn apply_value(&self) -> Option<&Value> {
        self.extra.get(APPLY).filter(|value| !value.is_null())
    }

    /// The newest run of `ck upgrade`. `None` when there is none or when a newer
    /// writer changed its shape.
    pub fn apply(&self) -> Option<UpdateRun> {
        serde_json::from_value(self.apply_value()?.clone()).ok()
    }

    /// Set or remove the report's `apply` member.
    pub fn set_apply(&mut self, run: Option<Value>) {
        match run {
            Some(run) => self.extra.insert(APPLY.into(), run),
            None => self.extra.remove(APPLY),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_run_has_every_member_and_keeps_what_newer_writers_add() {
        let running = json!({"run_id": "20261222T160000Z-4f9a", "state": "running",
            "result": null, "reason": null, "plan_digest": null, "started_at_ms": null,
            "finished_at_ms": null, "error": null, "can_stop": false});
        let run = UpdateRun::running("20261222T160000Z-4f9a");
        assert_eq!(serde_json::to_value(&run).unwrap(), running);
        assert_eq!(
            serde_json::from_value::<UpdateRun>(running.clone()).unwrap(),
            run
        );
        let mut later = running;
        later["state"] = json!("paused");
        later["result"] = json!("partly");
        later["error"] = json!({"code": "new", "sentence": "New.", "detail": 1});
        later["speed"] = json!(3);
        let run: UpdateRun = serde_json::from_value(later.clone()).unwrap();
        assert_eq!(run.state, UpdateRunState::Unknown("paused".into()));
        assert_eq!(serde_json::to_value(run).unwrap(), later);
        for member in ["result", "reason", "plan_digest", "started_at_ms", "error"] {
            let mut missing = later.clone();
            missing.as_object_mut().unwrap().remove(member);
            assert!(
                serde_json::from_value::<UpdateRun>(missing).is_err(),
                "{member}"
            );
        }
    }

    #[test]
    fn older_runs_cannot_be_stopped_and_stopped_is_a_known_result() {
        let mut old = serde_json::to_value(UpdateRun::running("old")).unwrap();
        old.as_object_mut().unwrap().remove("can_stop");
        assert!(!serde_json::from_value::<UpdateRun>(old).unwrap().can_stop);
        assert_eq!(
            serde_json::from_value::<UpdateRunResult>(json!("stopped")).unwrap(),
            UpdateRunResult::Stopped,
        );
    }

    #[test]
    fn a_run_distinguishes_worse_from_an_unknown_health_baseline() {
        let run = UpdateRun::running("example");
        let wire = serde_json::to_value(&run).unwrap();
        assert!(wire.get("worse").is_none());
        assert_eq!(
            serde_json::from_value::<UpdateRun>(wire.clone())
                .unwrap()
                .worse,
            None
        );
        for ids in [vec![], vec!["broca".to_owned()]] {
            let mut wire = wire.clone();
            wire["worse"] = json!(ids);
            let read: UpdateRun = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(read.worse, Some(ids));
            assert_eq!(serde_json::to_value(read).unwrap(), wire);
        }
    }
}
