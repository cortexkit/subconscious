//! The words `ck module list` and `ck module status` show for a module's run
//! state: why it isn't running, when it retries, or that it waits for an
//! earlier instance to exit.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use subc_core::machine::Held;

use super::{
    format_exit, inline_views, modules_array, stop_for_update::local_clock_time,
    terminal_safe_string,
};

pub(super) fn enabled_drift_marker(module: &Value) -> &'static str {
    match (
        module.get("enabled").and_then(Value::as_bool),
        module.get("configured_enabled").and_then(Value::as_bool),
    ) {
        (Some(true), Some(false)) => " (config: disabled)",
        (Some(false), Some(true)) => " (config: enabled)",
        _ => "",
    }
}

pub(super) fn update_hold_until_ms(module: &Value) -> Option<u64> {
    module.get("update_hold_until_ms").and_then(Value::as_u64)
}

/// Why the service says the module isn't running. Absent for a running module,
/// for one stopped by an update (its status text says until when) and on
/// services before 0.70.0.
pub(super) fn stopped_reason(module: &Value) -> Option<subc_control::StoppedReason> {
    if update_hold_until_ms(module).is_some() {
        return None;
    }
    serde_json::from_value(module.get("stopped")?.clone()).ok()
}

/// Why the service starts no module at all, when that is so.
pub(super) fn nothing_starts(modules: &Value) -> Option<String> {
    let modules = modules_array(modules);
    if let Some(held) = Held::in_list(modules) {
        return Some(held.line().into());
    }
    modules.iter().find_map(|module| {
        let reason = stopped_reason(module)?;
        (reason.code == subc_control::stopped_codes::STORE_UNREADABLE)
            .then(|| terminal_safe_string(&reason.message))
    })
}

/// [`stopped_reason`] as a sentence for the terminal.
pub(super) fn stopped_text(module: &Value) -> Option<String> {
    stopped_reason(module).map(|reason| terminal_safe_string(&reason.message))
}

/// What `ck module status` says first: the state and the health, or for a
/// module that isn't running the state and why.
pub(super) fn headline(module: &Value, health: &str) -> String {
    let state = terminal_safe_string(&super::module_status_text(module));
    match stopped_text(module) {
        Some(why) => format!("{state}\n  {why}"),
        None => format!(
            "{state}, {}",
            terminal_safe_string(&super::health_sentence_status(health))
        ),
    }
}

pub(super) fn version_line(module: &Value) -> Option<String> {
    let version = terminal_safe_string(module.get("version")?.as_str()?);
    let mut line = format!("version: {version}");
    if let Some(installed) = module.get("installed_version").and_then(Value::as_str) {
        let installed = terminal_safe_string(installed);
        line.push_str(&format!(
            " (a newer one, {installed}, waits for its restart)"
        ));
    }
    Some(line)
}

pub(super) fn runtime_status_text(module: &Value) -> String {
    if let Some(detail) = module
        .get("waiting_for_previous_detail")
        .and_then(Value::as_str)
    {
        return terminal_safe_string(detail);
    }
    if let Some(pid) = module
        .get("waiting_for_previous_pid")
        .and_then(Value::as_u64)
    {
        return format!("waiting: a previous instance (pid {pid}) may still be running; it will start once that process exits");
    }
    if let Some(until_ms) = update_hold_until_ms(module) {
        return format!("stopped for update (until {})", local_clock_time(until_ms));
    }
    if module.get("enabled").and_then(Value::as_bool) == Some(false) {
        return "stopped".to_string();
    }
    if stopped_reason(module).is_some_and(|reason| reason.is_refusal()) {
        return "stopped".to_string();
    }
    let state = module
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    match state {
        "disabled" | "stopped" => "stopped".to_string(),
        "spawning" | "starting" => "starting".to_string(),
        "restarting" => "restarting".to_string(),
        "failed" => {
            if let Some(retry_at) = module.get("next_retry_at_ms").and_then(Value::as_u64) {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as u64)
                    .unwrap_or(0);
                let minutes = retry_at.saturating_sub(now).div_ceil(60_000);
                return format!("failed, retrying in {minutes}m");
            }
            let mut detail = Vec::new();
            if let Some(exit) = format_exit(
                module.get("last_exit_signal").and_then(Value::as_i64),
                module.get("last_exit_code").and_then(Value::as_i64),
            ) {
                detail.push(exit);
            }
            if let Some(restarts) = module.get("restart_count").and_then(Value::as_u64) {
                let noun = if restarts == 1 { "restart" } else { "restarts" };
                detail.push(format!("{restarts} {noun}"));
            }
            if detail.is_empty() {
                "failed".to_string()
            } else {
                format!("failed ({})", detail.join(", "))
            }
        }
        "running" if module.get("live").and_then(Value::as_bool) == Some(false) => {
            "starting".to_string()
        }
        other => inline_views::runtime_state_label(module, other),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{nothing_starts, version_line};

    #[test]
    fn module_status_prints_the_known_version_and_the_one_waiting_for_restart() {
        assert_eq!(version_line(&json!({"installed_version": "2.0.0"})), None);
        assert_eq!(
            version_line(&json!({"version": "1.0.0"})).as_deref(),
            Some("version: 1.0.0")
        );
        assert_eq!(
            version_line(&json!({"version": "1.0.0", "installed_version": "2.0.0"})).as_deref(),
            Some("version: 1.0.0 (a newer one, 2.0.0, waits for its restart)")
        );
    }

    #[test]
    fn the_first_page_says_why_nothing_starts() {
        let stopped = |code: &str| {
            json!({"modules": [
                {"module_id": "aft", "state": "running"},
                {"module_id": "broca", "stopped": {"code": code, "message": "Why."}},
            ]})
        };
        assert_eq!(
            nothing_starts(&stopped("store_unreadable")).as_deref(),
            Some("Why.")
        );
        assert_eq!(nothing_starts(&stopped("switched_off")), None);
    }
}
