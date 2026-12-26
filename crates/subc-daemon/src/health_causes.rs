use serde::{de::IgnoredAny, Deserialize};
use serde_json::value::RawValue;
use subc_protocol::session::{Causes, HealthAnswer, HEALTH_CAUSES_MAX_BYTES};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DropCounts {
    received: usize,
    dropped: usize,
}

impl DropCounts {
    pub(crate) fn warn(self, module_id: &str) {
        tracing::warn!(
            module_id,
            received = self.received,
            dropped = self.dropped,
            "dropped entries from a module's health causes; the rest of its health answer still counts"
        );
    }
}

pub(crate) fn decode(body: &[u8]) -> serde_json::Result<(HealthAnswer, usize)> {
    #[derive(Deserialize)]
    struct WireCauses<'a> {
        #[serde(borrow)]
        causes: Option<&'a RawValue>,
    }

    let answer = serde_json::from_slice(body)?;
    // The lenient reader skips entries it cannot decode. Count the input
    // separately so even those omissions can be reported without their values.
    let WireCauses { causes } = serde_json::from_slice(body)?;
    let received = causes.map_or(0, |raw| {
        serde_json::from_str::<Vec<IgnoredAny>>(raw.get()).map_or(1, |entries| entries.len())
    });
    Ok((answer, received))
}

pub(crate) fn relay(
    module_id: &str,
    answer: HealthAnswer,
    received: usize,
) -> (HealthAnswer, Option<DropCounts>) {
    let (report, causes) = answer.into_parts();
    let mut entries = causes.map(Causes::into_vec).unwrap_or_default();
    entries.retain_mut(|entry| {
        if entry.module.is_none() {
            entry.module = Some(module_id.to_owned());
        }
        entry.check().is_ok()
    });
    // The byte budget applies to the actual JSON array, including its
    // punctuation and escaped values, after filling in module attribution.
    while !entries.is_empty()
        && serde_json::to_vec(&entries).map_or(true, |wire| wire.len() > HEALTH_CAUSES_MAX_BYTES)
    {
        entries.pop();
    }

    let dropped = received.saturating_sub(entries.len());
    let counts = (dropped != 0).then_some(DropCounts { received, dropped });
    (
        HealthAnswer::new(report).with_causes(Causes::new(entries).ok()),
        counts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn relay_entries(module: &str, entries: Value) -> (HealthAnswer, Option<DropCounts>) {
        let body =
            serde_json::to_vec(&json!({"op":"health.check","status":"degraded","causes": entries}))
                .unwrap();
        let (answer, received) = decode(&body).unwrap();
        relay(module, answer, received)
    }

    #[test]
    fn health_causes_drop_invalid_entries_and_fill_only_missing_attribution() {
        let (reply, counts) = relay_entries(
            "worker",
            json!([
                {"code":"queue_growing","group":"wait"},
                {"code":"INVALID","group":"wait"},
                {"code":"bad_values","group":"disk","values":{"path":false}},
                {"code":"remote_paused","group":"provider","module":"remote"}
            ]),
        );
        assert_eq!(
            counts,
            Some(DropCounts {
                received: 4,
                dropped: 2
            })
        );
        let wire = serde_json::to_value(reply).unwrap();
        assert_eq!(
            wire["causes"],
            json!([
                {"code":"queue_growing","group":"wait","module":"worker"},
                {"code":"remote_paused","group":"provider","module":"remote"}
            ])
        );

        let (reply, counts) = relay_entries(
            "worker_legacy",
            json!([
                {"code":"queue_growing","group":"wait"},
                {"code":"remote_paused","group":"provider","module":"remote"}
            ]),
        );
        assert_eq!(
            counts,
            Some(DropCounts {
                received: 2,
                dropped: 1
            })
        );
        assert_eq!(reply.causes().unwrap().first().code, "remote_paused");
        assert_eq!(reply.causes().unwrap().len(), 1);
    }

    #[test]
    fn health_causes_enforce_json_byte_budget_from_the_end() {
        let name = "雨".repeat(400);
        let first = json!({"code":"first","group":"disk","module":"worker","values":{"path":name}});
        let second =
            json!({"code":"second","group":"disk","module":"worker","values":{"path":name}});
        let third =
            json!({"code":"third","group":"disk","module":"worker","values":{"a":name,"b":name}});
        let last = json!({"code":"last","group":"disk","module":"worker"});
        let (reply, counts) = relay_entries("worker", json!([first, second, third, last]));
        assert_eq!(
            counts,
            Some(DropCounts {
                received: 4,
                dropped: 2
            })
        );
        assert_eq!(
            serde_json::to_value(reply).unwrap()["causes"],
            json!([first, second])
        );
        let (empty, counts) = relay_entries(
            "worker",
            json!([{
                "code":"too_big","group":"disk","values":{"a":name,"b":name,"c":name,"d":name}
            }]),
        );
        assert_eq!(
            counts,
            Some(DropCounts {
                received: 1,
                dropped: 1
            })
        );
        assert!(serde_json::to_value(empty).unwrap().get("causes").is_none());

        let mut boundary = json!([{
            "code":"boundary","group":"disk","module":"worker",
            "values":{"a":name,"b":name,"c":name,"d":"x","e":"x"}
        }]);
        let filler = 1 + 4_096 - boundary.to_string().len();
        boundary[0]["values"]["d"] = json!("x".repeat(filler));
        assert_eq!(boundary.to_string().len(), 4_096);
        let (reply, counts) = relay_entries("worker", boundary.clone());
        assert!(counts.is_none());
        assert_eq!(serde_json::to_value(reply).unwrap()["causes"], boundary);
        boundary[0]["values"]["d"] = json!("x".repeat(filler + 1));
        let (reply, counts) = relay_entries("worker", boundary);
        assert_eq!(counts.unwrap().dropped, 1);
        assert!(reply.causes().is_none());
    }

    #[test]
    fn health_causes_warning_is_shared_by_probes_and_reconnects_of_one_spawn() {
        use crate::forwarding::{ModuleControlRpcCompletion, ModuleControlRpcOutcome};
        use crate::{ConnectionId, ForwardingTable, FrameSink};
        use subc_protocol::manifest::Concurrency;
        use tokio::time::Instant;

        let forwarding = ForwardingTable::default();
        let module = "sample-worker";
        let first = crate::spawn_authority::SpawnAuthorityRecord::new("sample", 1, module);
        let next = crate::spawn_authority::SpawnAuthorityRecord::new("sample", 2, module);
        for (number, spawn, expected) in [(1, &first, true), (2, &first, false), (3, &next, true)] {
            let connection = ConnectionId::new(number);
            let (send, _recv) = tokio::sync::mpsc::channel(1);
            forwarding
                .register_module_connection(
                    connection,
                    module.into(),
                    subc_protocol::PROTOCOL_VERSION,
                    Concurrency::ModuleManaged,
                    FrameSink::new(send),
                )
                .unwrap();
            forwarding
                .bind_target_authority(connection, spawn.clone(), None)
                .unwrap();
            let now = Instant::now();
            let deadline = now + std::time::Duration::from_secs(60);
            let fresh = forwarding
                .begin_module_control_rpc_for(module, "health.check", deadline)
                .unwrap();
            let scheduled = forwarding
                .begin_health_probe_rpc_for(module, "health.check", now, deadline)
                .unwrap();
            for (rpc, warn) in [(fresh, expected), (scheduled, false)] {
                let (answer, counts) =
                    relay_entries(module, json!([{"code":"Not valid","group":"wait"}]));
                let completion = forwarding
                    .complete_module_control_rpc(
                        connection,
                        rpc.corr,
                        Some("health.check"),
                        ModuleControlRpcOutcome::Health(answer, counts),
                    )
                    .unwrap();
                assert_eq!(
                    matches!(
                        completion,
                        ModuleControlRpcCompletion::HealthCausesDropped { .. }
                    ),
                    warn
                );
                assert!(matches!(
                    rpc.receiver.blocking_recv().unwrap(),
                    ModuleControlRpcOutcome::Health(..)
                ));
            }
            forwarding.cleanup_connection(connection).unwrap();
        }
    }

    #[test]
    fn health_causes_v1_vectors() {
        use subc_control::{SupervisorHealthEntry, SupervisorHealthReport};
        use subc_protocol::session::{HealthReport, HealthStatus, ModuleControlResponse};

        let report = HealthReport {
            status: HealthStatus::Degraded,
            detail: Some("queue 3".into()),
            metrics: None,
            summary: Some("Replies are slow.".into()),
        };
        let facts = json!({"causes":[
            {"code":"queue_growing","group":"wait","values":{"queued":3}},
            {"code":"backup_delayed","group":"provider","module":"backup"}
        ]});
        let answer = HealthAnswer::new(report.clone()).with_causes(Causes::from_object(&facts));
        let module_wire = serde_json::to_vec(&answer).unwrap();
        let (decoded, received) = decode(&module_wire).unwrap();
        let (relayed, counts) = relay("reader", decoded, received);
        assert!(counts.is_none());

        let cached = |answer: HealthAnswer| {
            let (report, causes) = answer.into_parts();
            serde_json::to_vec(
                &SupervisorHealthReport::new(
                    SupervisorHealthEntry {
                        module_id: "reader".into(),
                        status: subc_control::SupervisorHealthStatus::Degraded,
                        detail: report.detail,
                        summary: report.summary,
                        metrics: report.metrics,
                        consecutive_failures: 0,
                        late_answer_count: 0,
                        last_late_answer_latency_ms: None,
                        last_action: None,
                        last_action_ms: None,
                        last_probe_ms: Some(1_700_000_000_000),
                    },
                    None,
                )
                .with_causes(causes),
            )
            .unwrap()
        };
        let mut with_invalid: Value = serde_json::from_slice(&module_wire).unwrap();
        with_invalid["causes"][1]["started"] = json!("somewhat");
        let (decoded, received) = decode(&serde_json::to_vec(&with_invalid).unwrap()).unwrap();
        let (pruned, counts) = relay("reader", decoded, received);
        assert_eq!(
            counts,
            Some(DropCounts {
                received: 2,
                dropped: 1
            })
        );

        let legacy = serde_json::to_vec(&HealthAnswer::new(report.clone())).unwrap();
        assert_eq!(
            legacy,
            serde_json::to_vec(&ModuleControlResponse::from(report)).unwrap()
        );

        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/health-causes-v1");
        for (name, bytes) in [
            ("health-check.json", module_wire),
            ("supervisor-health-entry.json", cached(relayed)),
            ("invalid-entry-left-out.json", cached(pruned)),
            ("without-causes.json", legacy),
        ] {
            let path = root.join(name);
            if std::env::var_os("UPDATE_HEALTH_CAUSES_VECTORS").is_some() {
                std::fs::write(path, bytes).unwrap();
            } else {
                assert_eq!(std::fs::read(path).unwrap(), bytes, "{name}");
            }
        }
    }
}
