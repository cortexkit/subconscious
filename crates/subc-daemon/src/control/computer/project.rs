use serde_json::{json, Map, Value};
use subc_control::{
    computer::{ComputerPart, UpdateFromHere},
    ChildResourceUsage, SupervisorEntry, SupervisorHealthStatus, UpdateRun, UpdateRunState,
    UpdatesStatus, UpgradeCheckIndexState,
};

use crate::supervise::ModuleHealthStatus;

/// Project the portable fields by name. Serializing the supervisor row itself
/// would also send launch and process diagnostics.
pub(super) fn part(
    entry: SupervisorEntry,
    name: String,
    reported: ModuleHealthStatus,
    causes: Vec<Value>,
    does_not_report: bool,
) -> ComputerPart {
    let not_reported = does_not_report
        && reported.last_probe_ms.is_none()
        && entry.health == SupervisorHealthStatus::Unknown;
    let health = if not_reported {
        "not_reported"
    } else {
        match entry.health {
            SupervisorHealthStatus::Ok => "ok",
            SupervisorHealthStatus::Degraded => "degraded",
            SupervisorHealthStatus::Failing => "failing",
            SupervisorHealthStatus::Unresponsive => "unresponsive",
            SupervisorHealthStatus::Unknown => "unknown",
        }
    };
    let drain = entry.drain.map(|mut drain| {
        if let Some(waiting) = &mut drain.waiting {
            waiting.retain_mut(|work| {
                if work.phase.as_deref().is_some_and(has_path) {
                    work.phase = None;
                }
                !has_path(&work.kind)
            });
        }
        drain
    });
    ComputerPart {
        module_id: entry.module_id,
        name,
        state: entry.state,
        enabled: entry.enabled,
        live: entry.live,
        version: entry.version,
        installed_version: entry.installed_version,
        comes_with: entry.comes_with,
        stopped: entry.stopped.map(|mut stopped| {
            if has_path(&stopped.message) {
                stopped.message = "This part isn't running.".into();
            }
            stopped
        }),
        next_retry_at_ms: entry.next_retry_at_ms,
        waits_for_previous: entry.waiting_for_previous_pid.is_some().then_some(true),
        accepting_drain: entry.accepting_drain,
        drain,
        health: health.into(),
        health_line: reported
            .summary
            .filter(|line| !has_path(line))
            .unwrap_or_else(|| entry.health.plain_line().into()),
        causes: causes.into_iter().filter(portable_cause).collect(),
        checked_at_ms: reported.last_probe_ms,
        resources: resources(entry.resources),
        cpu_last_hour: entry.cpu_last_hour,
    }
}

pub(super) fn resources(resources: Option<ChildResourceUsage>) -> Option<ChildResourceUsage> {
    // Unknown future variants may contain an opaque diagnostic body.
    resources.filter(|reading| !matches!(reading, ChildResourceUsage::Unknown { .. }))
}

/// The sentences can stand on another computer's screen, so none says "this computer".
pub(super) fn update_from_here(status: &UpdatesStatus, asks_there: bool) -> UpdateFromHere {
    let run: Option<UpdateRun> = status
        .apply
        .clone()
        .and_then(|run| serde_json::from_value(run).ok());
    let report = status.report.as_ref();
    let refusal = if run
        .as_ref()
        .is_some_and(|run| run.state == UpdateRunState::Running)
    {
        Some(("update_running", "An update is running already."))
    } else if run
        .as_ref()
        .is_some_and(|run| run.state == UpdateRunState::Interrupted)
        || report
            .and_then(|report| report.index.reason.as_ref())
            .is_some_and(|reason| reason.code == "recovery_needed")
    {
        Some((
            "unfinished",
            "An interrupted update or Setup has to be finished on the computer itself first.",
        ))
    } else if let Some(report) =
        report.filter(|report| report.index.state == UpgradeCheckIndexState::Ok)
    {
        if report.updates.is_empty() {
            Some(("nothing_to_update", "Everything is up to date."))
        } else if asks_there {
            Some((
                "asks_there",
                "The computer itself asks \"Verify it's you\" before an update. Start the update there.",
            ))
        } else if report.extra.get("backup_fits").and_then(Value::as_bool) == Some(false) {
            Some((
                "no_room",
                "There isn't enough room on the computer to back up before the update.",
            ))
        } else {
            None
        }
    } else {
        Some((
            "not_checked_yet",
            "The check for updates isn't finished yet.",
        ))
    };
    UpdateFromHere {
        possible: refusal.is_none(),
        code: refusal.map(|(code, _)| code.into()),
        sentence: refusal.map(|(_, sentence)| sentence.into()),
        accepted: None,
    }
}

/// Updates reports retain opaque fields for local readers. Only the known
/// portable fields can be forwarded to the person's other computers.
pub(super) fn updates(status: &UpdatesStatus) -> Value {
    let mut report = status.report.as_ref().map(|report| {
        let rows: Vec<_> = report.updates.iter().map(|row| {
            let mut public = json!({
                "id": row.id, "name": row.name, "from": row.from, "to": row.to, "finish": row.finish,
            });
            if let Some(changelog_in) = row.changelog_in().filter(|reference| !has_path(reference)) {
                public["changelog_in"] = changelog_in.into();
            }
            public
        }).collect();
        let held: Vec<_> = report.held.iter().map(|row| json!({
            "id": row.id, "name": row.name, "code": row.code,
        })).collect();
        let unmanaged: Vec<_> = report.unmanaged.iter().map(|row| json!({
            "id": row.id, "name": row.name, "version": row.version,
        })).collect();
        let app = report.app.as_ref().map(|app| json!({
            "installed": app.installed, "restart_needed": app.restart_needed,
            "staged": app.staged.as_ref().map(|staged| json!({
                "version": staged.version, "sha256": staged.sha256, "verified_at_ms": staged.verified_at_ms,
            })),
        }));
        let mut value = json!({
            "schema": report.schema, "checked_at_ms": report.checked_at_ms,
            "index": {"state": report.index.state, "reason": report.index.reason.as_ref().map(|reason| json!({"code": reason.code}))},
            "plan_digest": report.plan_digest, "updates": rows, "held": held, "app": app,
            "unmanaged": unmanaged,
        });
        if let Some(notes) = report.extra.get("still_to_do").and_then(Value::as_array) {
            value["still_to_do"] = Value::Array(notes.iter().map(|note| {
                fields(note, &["code", "module_id", "name", "fix", "part", "sentence"])
            }).collect());
        }
        value
    });
    let apply = status.apply.as_ref().map(|run| {
        let mut public = fields(
            run,
            &[
                "run_id",
                "state",
                "can_stop",
                "result",
                "reason",
                "plan_digest",
                "by",
                "issued_at_ms",
                "started_at_ms",
                "finished_at_ms",
                "sentence",
            ],
        );
        public["error"] = nullable_fields(&run["error"], &["code", "sentence"]);
        if let Some(worse) = run.get("worse").and_then(Value::as_array) {
            let ids = worse.iter().filter_map(Value::as_str);
            public["worse"] = ids.filter(|id| !has_path(id)).collect();
        }
        if let Some(progress) = run.get("progress").filter(|value| value.is_object()) {
            public["progress"] = fields(
                progress,
                &["phase", "part", "done", "of", "done_bytes", "total_bytes"],
            );
        }
        public
    });
    let app_placement = status.app_placement.as_ref().map(|placement| {
        let mut public = fields(placement, &["state", "version", "reason", "sentence"]);
        public["error"] = nullable_fields(&placement["error"], &["code", "sentence"]);
        public
    });
    if let Some(report) = &mut report {
        if let Some(apply) = &apply {
            report["apply"] = apply.clone();
        }
        if let Some(app_placement) = &app_placement {
            report["app_placement"] = app_placement.clone();
        }
    }
    json!({"report": report, "refreshing": status.refreshing, "apply": apply,
        "app_placement": app_placement, "undo": null})
}

fn nullable_fields(value: &Value, keys: &[&str]) -> Value {
    if value.is_null() {
        Value::Null
    } else {
        fields(value, keys)
    }
}

fn fields(value: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&key| {
                let value = value.get(key)?;
                // All projected members at this boundary are scalar. Unknown nested
                // values must not turn a future extension into a diagnostic export.
                if value.is_array() || value.is_object() || value.as_str().is_some_and(has_path) {
                    return None;
                }
                Some((key.into(), value.clone()))
            })
            .collect::<Map<_, _>>(),
    )
}

fn portable_cause(value: &Value) -> bool {
    match value {
        Value::String(text) => !has_path(text),
        Value::Array(values) => values.iter().all(portable_cause),
        Value::Object(values) => values.iter().all(|(key, value)| {
            !matches!(
                key.as_str(),
                "detail" | "path" | "pid" | "exit_code" | "launch_line"
            ) && !has_path(key)
                && portable_cause(value)
        }),
        _ => true,
    }
}

fn has_path(text: &str) -> bool {
    if text.to_ascii_lowercase().contains("file:") || text.contains("~/") || text.contains("~\\") {
        return true;
    }
    text.split(|c: char| c.is_whitespace() || "\"'`([{<=,;".contains(c))
        .any(|token| {
            let bytes = token.as_bytes();
            token.starts_with(['/', '\\'])
                || matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
        })
}
