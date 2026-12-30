use cortexkit_causes::{Cause, Value};
use serde_json::Value as Json;

use crate::causes::{doctor::*, new};

use super::Severity;

pub(super) fn for_finding(id: &str, severity: Severity, evidence: &Json) -> Option<Cause> {
    let text = |key: &str| evidence[key].as_str();
    let definition = match id {
        "account.deletion_pending" => ACCOUNT_DELETION_PENDING,
        "install.binary_missing" => PROGRAM_MISSING,
        "install.binary_changed" => PROGRAM_CHANGED,
        "install.signature_invalid" => PROGRAM_NOT_SIGNED,
        "install.old_layout" => INSTALL_LAYOUT_OLD,
        "install.versions" | "daemon.resources" => CHECK_DIAGNOSTIC,
        "install.app_missing" => APP_MISSING,
        "install.app_changed" => APP_CHANGED,
        "install.app_link" => APP_LINK_CHANGED,
        "install.macos_too_old" => SYSTEM_TOO_OLD,
        "install.programs_emulated" => PROGRAMS_EMULATED,
        "service.unknown" => SERVICE_STATE_UNKNOWN,
        "service.stopped" if evidence.get("start_blocked_by").is_some() => SERVICE_START_BLOCKED,
        "service.stopped" => SERVICE_STOPPED,
        "service.stale_marker" => SERVICE_STOP_MARKER_STALE,
        "service.not_loaded" | "service.not_running" if evidence.get("port_in_use").is_some() => {
            SERVICE_PORT_IN_USE
        }
        "service.not_loaded" => SERVICE_NOT_LOADED,
        "service.not_running" | "daemon.not_running" => SERVICE_NOT_RUNNING,
        "service.operator_prompt" if text("state") == Some("setup_required") => VERIFY_SETUP_NEEDED,
        "service.operator_prompt" | "account.password_missing" => VERIFY_UNAVAILABLE,
        "service.program_protection" => SERVICE_PROGRAMS_UNPROTECTED,
        "service.no_safety_level" if text("reason") == Some("refused") => SAFETY_LEVEL_REFUSED,
        "service.no_safety_level" => SAFETY_LEVEL_NOT_SET,
        "service.settings_protection_off" => SETTINGS_PROTECTION_OFF,
        "service.settings_waiting" => SETTINGS_WAITING,
        "service.approved_settings_unreadable" => APPROVED_SETTINGS_UNREADABLE,
        "daemon.unreachable" if text("override_path").is_some() => DAEMON_OVERRIDE_NOT_ANSWERING,
        "daemon.unreachable" if text("manager") == Some("running") => DAEMON_BUSY,
        "daemon.unreachable" => DAEMON_NOT_ANSWERING,
        "daemon.connection_lost" => DAEMON_CONNECTION_LOST,
        "daemon.cpu_high" => DAEMON_CPU_HIGH,
        "disk.low_space" => DISK_LOW_SPACE,
        "disk.folder_permissions" => FOLDER_PERMISSIONS,
        "permissions.not_checked_on_windows" => PERMISSIONS_NOT_CHECKED,
        "vault.locked" => match text("locked") {
            Some("password_needed") => VAULT_PASSWORD_NEEDED,
            Some("key_missing") => VAULT_KEY_MISSING,
            Some("key_store_unavailable") => VAULT_KEY_STORE_UNAVAILABLE,
            _ => VAULT_LOCKED,
        },
        "network.inspected" if severity == Severity::Info => NETWORK_INSPECTED,
        "network.inspected" => NETWORK_INSPECTION_BLOCKS,
        "network.proxy_failed" => {
            match text("reason").map(|reason| reason.split(':').next().unwrap_or(reason)) {
                Some("proxy_no_answer") => PROXY_NOT_ANSWERING,
                Some("proxy_refused") => PROXY_REFUSED,
                Some("proxy_sign_in_required") => PROXY_SIGN_IN,
                Some("proxy_sign_in_unsupported") => PROXY_SIGN_IN_UNSUPPORTED,
                _ => PROXY_FAILED,
            }
        }
        "network.proxy_only_here" => PROXY_TERMINAL_ONLY,
        "network.proxy_unusable" => PROXY_SETTING_INVALID,
        "network.proxy_script" => PROXY_SCRIPT_UNSUPPORTED,
        "window.interrupted" => UPDATE_INTERRUPTED,
        "window.revert_interrupted" => UPDATE_UNDO_INTERRUPTED,
        "window.reverting" if severity == Severity::Info => UPDATE_UNDO_RUNNING,
        "window.reverting" => UPDATE_UNDO_UNCONFIRMED,
        "window.update_in_progress" => UPDATE_RUNNING,
        "window.unreadable" => UPDATE_RECORD_UNREADABLE,
        "window.unhealthy_update" => UPDATE_MODULE_UNHEALTHY,
        "window.closed_low_space" => UPDATE_CLOSED_LOW_SPACE,
        "window.low_space_blocked" => UPDATE_CLEANUP_BLOCKED,
        "window.sweep_failed" => CHECK_DIAGNOSTIC,
        "window.sweep_timed_out" => CHECK_TIMED_OUT,
        "module.hub_not_set_up" if evidence["other_computer_paired"] == true => {
            MESSAGE_HUB_NOT_CHOSEN
        }
        "module.hub_not_set_up" => MESSAGE_HUB_MISSING,
        "module.daemon_unavailable" => MODULES_UNAVAILABLE,
        "module.stopped_by_operator" => MODULE_STOPPED_BY_OPERATOR,
        "module.crash_loop" => MODULE_CRASH_LOOP,
        "module.refused" => match text("code") {
            Some("needs_approval" | "settings_not_approved") => MODULE_NEEDS_APPROVAL,
            Some("older_version" | "withdrawn_version") => MODULE_RELEASE_REFUSED,
            Some("release_list_missing") => MODULE_RELEASE_LIST_MISSING,
            Some("store_unreadable") => APPROVED_SETTINGS_UNREADABLE,
            _ => MODULE_REFUSED,
        },
        "module.admission_refused"
            if text("reason") == Some("registration_channel_unsupported") =>
        {
            MODULE_REGISTRATION_UNSUPPORTED
        }
        "module.admission_refused" => MODULE_ADMISSION_REFUSED,
        "module.failed" => MODULE_FAILED,
        "module.unresponsive" => MODULE_UNRESPONSIVE,
        "module.starting" => MODULE_STARTING,
        "module.restarting" => MODULE_RESTARTING,
        "module.draining" => MODULE_DRAINING,
        "module.unknown_state" => MODULE_UNKNOWN_STATE,
        "module.unhealthy" => MODULE_UNHEALTHY,
        "module.degraded" => MODULE_DEGRADED,
        "module.observed_unhealthy" => MODULE_OBSERVED_UNHEALTHY,
        "module.not_serving" => MODULE_NOT_SERVING,
        "module.not_recognized" => MODULE_UNRECOGNIZED,
        "module.config_view_problem" => match text("code") {
            Some("value_invalid") => MODULE_SETTING_INVALID,
            Some("unknown_key") => MODULE_SETTING_UNKNOWN,
            _ => MODULE_SETTINGS_REFUSED,
        },
        "module.config_view_problems_partial" => MODULE_SETTINGS_PROBLEMS_PARTIAL,
        "module.project_setting_unused" if severity == Severity::Warning => PROJECT_LIMIT_UNUSED,
        "module.project_setting_unused" => PROJECT_SETTING_UNUSED,
        "module.project_settings_unused_partial" => PROJECT_SETTINGS_UNUSED_PARTIAL,
        "module.config_project_scan_incomplete" => PROJECT_SETTINGS_SCAN_INCOMPLETE,
        "module_program.connection_override" => MODULE_CHECKS_LOCAL_ONLY,
        "module_program.not_started" => CHECK_SKIPPED,
        "module_program.restart_failed" => FIX_RESTART_FAILED,
        id if id.ends_with(".timed_out") => CHECK_TIMED_OUT,
        id if id.ends_with(".check_failed") || id.starts_with("module_program.") => {
            CHECK_DIAGNOSTIC
        }
        _ => return None,
    };

    // Only project the facts the catalog names. Evidence also holds paths,
    // log tails, commands and technical explanations that belong in details.
    let mut cause = new(definition);
    for spec in definition.values {
        let value = match spec.name {
            "at" => evidence["execute_after_ms"].as_u64().map(Value::time),
            "app" => text("name").map(Value::name),
            "count" => ["more_view_problems", "more_unused_lines"]
                .iter()
                .find_map(|key| evidence[*key].as_u64())
                .map(Value::count),
            "free" => evidence["free_bytes"].as_u64().map(Value::size),
            "has" => text("version").map(Value::name),
            "module" => text("module").map(Value::thing),
            "needs" => text("oldest").map(Value::name),
            "port" => evidence["port"].as_u64().map(Value::count),
            "program" if definition.code == SERVICE_PORT_IN_USE.code => {
                text("program").map(Value::name)
            }
            "program" => text("component")
                .or_else(|| text("binary"))
                .map(Value::thing),
            "project" => text("project_id").map(Value::thing),
            "setting" if id == "module.config_view_problem" => text("pointer").map(Value::name),
            // The setting of that name in `daemon.jsonc`.
            "setting" if id == "network.proxy_unusable" => Some(Value::name("proxy")),
            "setting" => text("set_in")
                .filter(|value| !matches!(*value, "cortexkit_settings" | "computer_settings"))
                .map(Value::name),
            "step" => evidence["unfinished_index"].as_u64().map(Value::count),
            "system" => Some(Value::choice("macos")),
            "total" => evidence["step_count"].as_u64().map(Value::count),
            _ => None,
        };
        if let Some(value) = value {
            set_value(&mut cause, spec.name, value);
        }
    }
    Some(cause)
}

pub(super) fn accepts_module(cause: &Cause) -> bool {
    DEFINITIONS
        .iter()
        .find(|definition| definition.code == cause.code)
        .is_some_and(|definition| definition.values.iter().any(|spec| spec.name == "module"))
}

pub(super) fn set_value(cause: &mut Cause, key: &str, value: Value) {
    let updated = cause.clone().with_value(key, value);
    if updated.check().is_ok() {
        *cause = updated;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn service_port_in_use_only_names_a_program_from_evidence() {
        let cause = for_finding(
            "service.not_running",
            Severity::Error,
            &json!({"port_in_use": "The configured port is taken", "port": 9000, "program": "Example"}),
        )
        .unwrap();
        assert_eq!(
            cause.to_json_value()["values"],
            json!({"port": 9000, "program": "Example"})
        );
    }

    #[test]
    fn an_unusable_proxy_names_its_setting() {
        let cause = for_finding(
            "network.proxy_unusable",
            Severity::Warning,
            &json!({"hint": "Correct it"}),
        )
        .unwrap()
        .to_json_value();
        assert_eq!(cause["code"], "proxy_setting_invalid");
        assert_eq!(cause["values"], json!({"setting": "proxy"}));
    }

    #[test]
    fn module_setting_causes_name_the_pointer_not_the_value() {
        for (problem, expected_code) in [
            ("value_invalid", "module_setting_invalid"),
            ("unknown_key", "module_setting_unknown"),
        ] {
            let cause = for_finding(
                "module.config_view_problem",
                Severity::Warning,
                &json!({"code": problem, "pointer": "/network_routing/a~1b", "value": "private"}),
            )
            .unwrap();
            let wire = cause.to_json_value();
            assert_eq!(wire["code"], expected_code);
            assert_eq!(wire["values"], json!({"setting": "/network_routing/a~1b"}));
        }
    }
}
