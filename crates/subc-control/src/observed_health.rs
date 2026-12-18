use super::{Deserialize, Serialize, SupervisorHealthEntry, SupervisorHealthStatus};

open_string_enum! {
    /// What the daemon has observed, independently of the module's health probe.
    ObservedHealthState {
        Ok => "ok",
        Unhealthy => "unhealthy",
    }
}

open_string_enum! {
    /// The condition that made the daemon mark the module unhealthy.
    ObservedHealthReason {
        NotReady => "not_ready",
        CallsFailing => "calls_failing",
        NoReplies => "no_replies",
        RestartLoop => "restart_loop",
    }
}

impl ObservedHealthReason {
    pub fn as_str(&self) -> &str {
        self.wire_name()
    }
}

/// Reply counts measured by the daemon, not reported by the module.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct ObservedReplyCounts {
    pub window_replies: u64,
    pub window_errors: u64,
    /// Distinct bind identities that received an error in the reply window.
    pub distinct_callers: usize,
    /// Fraction between 0 and 1, excluding the current reply window; zero
    /// when there are no older replies in the trailing six hours.
    pub usual_error_share: f64,
    /// Whether a high error share is allowed to make the module unhealthy.
    pub enforced: bool,
    pub exceeds_threshold: bool,
}

/// The daemon's independent assessment of how well calls to the module work.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ObservedHealth {
    pub state: ObservedHealthState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ObservedHealthReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Unix milliseconds when this reported state began.
    pub since_ms: u64,
    pub counts: ObservedReplyCounts,
    /// The module's original probe status, present only when overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_status: Option<SupervisorHealthStatus>,
}

impl ObservedHealth {
    /// Returns the worse of the probe status and the daemon's observation. The
    /// original probe status travels alongside the effective status if changed.
    pub fn effective_status(&mut self, reported: SupervisorHealthStatus) -> SupervisorHealthStatus {
        use SupervisorHealthStatus::{Failing, Unresponsive};
        if self.state == ObservedHealthState::Unhealthy
            && !matches!(reported, Failing | Unresponsive)
        {
            self.module_status = Some(reported);
            Failing
        } else {
            self.module_status = None;
            reported
        }
    }
}

impl SupervisorHealthEntry {
    /// The health line to show a person: the module's `summary` when it sent
    /// one, otherwise the fixed line for `status`. Never `detail`, which is
    /// operator text.
    pub fn readable_line(&self) -> &str {
        self.summary
            .as_deref()
            .unwrap_or_else(|| self.status.plain_line())
    }
}

/// A cached health entry, with the daemon's observation when available.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct SupervisorHealthReport {
    #[serde(flatten)]
    entry: SupervisorHealthEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed: Option<ObservedHealth>,
    /// Present while the module is stopped for an update: the Unix
    /// milliseconds at which the update window ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    update_hold_until_ms: Option<u64>,
}

impl SupervisorHealthReport {
    pub fn new(entry: SupervisorHealthEntry, observed: Option<ObservedHealth>) -> Self {
        Self {
            entry,
            observed,
            update_hold_until_ms: None,
        }
    }

    /// Set or clear the end of the module's update window.
    #[must_use]
    pub fn with_update_hold_until_ms(mut self, until_ms: Option<u64>) -> Self {
        self.update_hold_until_ms = until_ms;
        self
    }

    /// When the module's update window ends, in Unix milliseconds, while it
    /// is stopped for an update.
    pub fn update_hold_until_ms(&self) -> Option<u64> {
        self.update_hold_until_ms
    }

    pub fn entry(&self) -> &SupervisorHealthEntry {
        &self.entry
    }

    pub fn into_entry(self) -> SupervisorHealthEntry {
        self.entry
    }

    pub fn observed(&self) -> Option<&ObservedHealth> {
        self.observed.as_ref()
    }

    /// The module's own summary or a fixed line for its original status.
    pub fn readable_line(&self) -> &str {
        self.entry.summary.as_deref().unwrap_or_else(|| {
            self.observed
                .as_ref()
                .and_then(|observed| observed.module_status)
                .unwrap_or(self.entry.status)
                .plain_line()
        })
    }
}

/// The `supervisor.health` reply for callers that read daemon observations.
/// The existing `ClientControlResponse::SupervisorHealth` decoder still
/// accepts the same reply and reads only the original fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct SupervisorHealthReports {
    op: HealthReportOp,
    generation: u64,
    modules: Vec<SupervisorHealthReport>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum HealthReportOp {
    #[serde(rename = "supervisor.health")]
    Health,
}

impl SupervisorHealthReports {
    pub fn new(generation: u64, modules: Vec<SupervisorHealthReport>) -> Self {
        Self {
            op: HealthReportOp::Health,
            generation,
            modules,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn modules(&self) -> &[SupervisorHealthReport] {
        &self.modules
    }

    pub fn into_modules(self) -> Vec<SupervisorHealthReport> {
        self.modules
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientControlResponse, SupervisorEntry};
    use serde_json::json;

    #[test]
    fn observed_health_is_optional_and_accepts_future_states_and_reasons() {
        let mut rows = [
            json!({"op":"supervisor.health", "generation":7, "modules":[{"module_id":"example", "status":"ok", "consecutive_failures":0}]}),
            json!({"op":"supervisor.list", "generation":7, "modules":[SupervisorEntry::new("example", "running", true, true, SupervisorHealthStatus::Ok)]}),
        ];
        for reply in &mut rows {
            let list_observation = |response| match response {
                ClientControlResponse::SupervisorList { modules, .. } => {
                    modules.into_iter().next().unwrap().observed
                }
                _ => panic!("expected a supervisor list reply"),
            };
            let observation = |reply: &serde_json::Value| {
                if reply["op"] == "supervisor.health" {
                    serde_json::from_value::<SupervisorHealthReports>(reply.clone())
                        .unwrap()
                        .into_modules()
                        .pop()
                        .unwrap()
                        .observed
                } else {
                    list_observation(
                        serde_json::from_value::<ClientControlResponse>(reply.clone()).unwrap(),
                    )
                }
            };
            assert!(observation(reply).is_none());
            reply["modules"][0]["future_member"] = json!(true);
            reply["modules"][0]["observed"] = json!({
                "state":"future_state", "reason":"future_reason", "since_ms":123,
                "counts":ObservedReplyCounts::default(), "future_detail": "new evidence"
            });
            let observed = observation(reply).unwrap();
            assert_eq!(
                observed.state,
                ObservedHealthState::Unknown("future_state".into())
            );
            assert_eq!(
                observed.reason,
                Some(ObservedHealthReason::Unknown("future_reason".into()))
            );
        }
    }

    #[test]
    fn observed_health_reports_keep_the_flat_wire_shape_and_legacy_decoder() {
        let legacy = json!({
            "module_id":"example", "status":"failing", "consecutive_failures":0,
            "late_answer_count":0,"last_action":null,"last_action_ms":null
        });
        let entry: SupervisorHealthEntry = serde_json::from_value(legacy.clone()).unwrap();
        let observation = json!({
            "state":"unhealthy", "reason":"not_ready", "detail":"not ready for 3 minutes",
            "since_ms":123, "counts":ObservedReplyCounts::default(), "module_status":"ok"
        });
        let report = SupervisorHealthReport::new(
            entry.clone(),
            Some(serde_json::from_value(observation.clone()).unwrap()),
        );
        let encoded = serde_json::to_value(SupervisorHealthReports::new(7, vec![report])).unwrap();
        let mut extended = legacy;
        extended["observed"] = observation;
        assert_eq!(
            encoded,
            json!({"op":"supervisor.health", "generation":7, "modules":[extended]})
        );
        let old_reply = serde_json::from_value::<ClientControlResponse>(encoded.clone()).unwrap();
        assert_eq!(
            old_reply,
            ClientControlResponse::SupervisorHealth {
                generation: 7,
                modules: vec![entry]
            }
        );
        let new_reply = serde_json::from_value::<SupervisorHealthReports>(encoded).unwrap();
        assert_eq!(new_reply.generation(), 7);
        assert_eq!(new_reply.modules()[0].readable_line(), "Running normally");
        assert_eq!(
            new_reply.modules()[0].entry().readable_line(),
            "Not working"
        );
    }

    #[test]
    fn observed_health_preserves_the_original_status_only_if_it_overrides_it() {
        use SupervisorHealthStatus::*;
        let mut observed = ObservedHealth {
            state: ObservedHealthState::Unhealthy,
            reason: Some(ObservedHealthReason::NoReplies),
            detail: Some("no replies for 1 minute; 5 calls waiting".into()),
            since_ms: 60_000,
            counts: ObservedReplyCounts::default(),
            module_status: None,
        };
        for status in [Ok, Unknown, Degraded] {
            assert_eq!(observed.effective_status(status), Failing);
            assert_eq!(observed.module_status, Some(status));
        }
        for status in [Failing, Unresponsive] {
            assert_eq!(observed.effective_status(status), status);
            assert_eq!(observed.module_status, None);
        }
        observed.state = ObservedHealthState::Ok;
        assert_eq!(observed.effective_status(Degraded), Degraded);
    }
}
