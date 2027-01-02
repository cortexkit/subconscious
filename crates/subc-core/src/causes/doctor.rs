use cortexkit_causes::{Group, StaticValueSpec, ThingOf, ValueType};

use super::Definition;
// Setup and these commands run into the same thing.
pub use super::setup::{SERVICE_NOT_RUNNING, SYSTEM_TOO_OLD};

const MODULE: &[StaticValueSpec] = &[StaticValueSpec::thing("module", ThingOf::MODULE).optional()];
const ASKED_MODULE: &[StaticValueSpec] =
    &[StaticValueSpec::new("module", ValueType::Quote).optional()];
const PROGRAM: &[StaticValueSpec] =
    &[StaticValueSpec::thing("program", ThingOf::PROGRAM).optional()];
const PORT_CONFLICT: &[StaticValueSpec] = &[
    StaticValueSpec::new("port", ValueType::Count),
    StaticValueSpec::new("program", ValueType::Name).optional(),
];
const APP: &[StaticValueSpec] = &[StaticValueSpec::new("app", ValueType::Name).optional()];
const COUNT: &[StaticValueSpec] = &[StaticValueSpec::new("count", ValueType::Count).optional()];
const SIZE: &[StaticValueSpec] = &[StaticValueSpec::new("free", ValueType::Size).optional()];
const TIME: &[StaticValueSpec] = &[StaticValueSpec::new("at", ValueType::Time).optional()];
const SOURCE: &[StaticValueSpec] = &[StaticValueSpec::new("setting", ValueType::Name).optional()];
const UPDATE: &[StaticValueSpec] = &[
    StaticValueSpec::new("parts", ValueType::Names).optional(),
    StaticValueSpec::new("at", ValueType::Time).optional(),
];
const PROGRESS: &[StaticValueSpec] = &[
    UPDATE[0],
    UPDATE[1],
    StaticValueSpec::new("step", ValueType::Count).optional(),
    StaticValueSpec::new("total", ValueType::Count).optional(),
];
const UPDATE_MODULE: &[StaticValueSpec] = &[UPDATE[0], UPDATE[1], MODULE[0]];
const PROJECT: &[StaticValueSpec] = &[
    StaticValueSpec::thing("module", ThingOf::MODULE).optional(),
    StaticValueSpec::thing("project", ThingOf::PROJECT).optional(),
];
const PROJECT_SETTING: &[StaticValueSpec] = &[
    PROJECT[0],
    PROJECT[1],
    StaticValueSpec::new("setting", ValueType::Name).optional(),
];
const MODULE_COUNT: &[StaticValueSpec] = &[
    StaticValueSpec::thing("module", ThingOf::MODULE).optional(),
    StaticValueSpec::new("count", ValueType::Count).optional(),
];

macro_rules! definitions {
    ($($constant:ident, $code:literal, $group:ident, $about:literal $(, $values:ident)?;)*) => {
        $(pub const $constant: Definition = Definition::new($code, Group::$group, $about)$(.with_values($values))?;)*
        pub(crate) const DEFINITIONS: &[Definition] = &[$($constant,)*];
    };
}

definitions! {
    ACCOUNT_DELETION_PENDING, "account_deletion_pending", WAIT, "Account deletion is scheduled. Cancel it before it takes effect if you want to keep the account.", TIME;
    APP_CHANGED, "app_changed", UPDATE, "An installed app has changed since setup. Reinstall it.", APP;
    APP_LINK_CHANGED, "app_link_changed", UPDATE, "An app points to a different program than setup installed. Reinstall it.", APP;
    APP_MISSING, "app_missing", NOT_FOUND, "An installed app can no longer be found. Reinstall it.", APP;
    APPROVED_SETTINGS_UNREADABLE, "approved_settings_unreadable", SETTINGS, "The service cannot read its approved settings. Approve the settings again.";
    CHECK_DIAGNOSTIC, "check_diagnostic", DEFECT, "The check has diagnostic details that can help support.", MODULE;
    CHECK_FAILED, "check_failed", DEFECT, "A diagnostic check could not complete. Try again or ask for help if it keeps failing.", MODULE;
    CHECK_TIMED_OUT, "check_timed_out", WAIT, "A diagnostic check exceeded its allowed time. Try again shortly.", MODULE;
    CHECK_SKIPPED, "check_skipped", OTHER, "A diagnostic check did not run to completion. Run the check again if needed.", MODULE;
    DAEMON_CONNECTION_LOST, "daemon_connection_lost", CONNECTION, "The connection to the service was lost during the check. Check the service and try again.";
    DAEMON_NOT_ANSWERING, "daemon_not_answering", CONNECTION, "The check got no answer from the service. Check whether it is running.";
    DAEMON_BUSY, "daemon_busy", WAIT, "The service was running but did not answer in time. Wait a moment and try again.";
    DAEMON_OVERRIDE_NOT_ANSWERING, "daemon_override_not_answering", CONNECTION, "The service selected for the check did not answer. Check the selected connection.";
    DISK_LOW_SPACE, "disk_low_space", DISK, "The volume used by CortexKit is low on space. Free some space.", SIZE;
    FOLDER_PERMISSIONS, "folder_permissions", PERMISSION, "A file or folder CortexKit uses does not have private permissions. Restrict its permissions.";
    INSTALL_LAYOUT_OLD, "install_layout_old", UPDATE, "The command is installed in its older location. Run setup to move to the current layout.";
    PROGRAM_CHANGED, "program_changed", UPDATE, "An installed program differs from the original installation. Reinstall it.", PROGRAM;
    PROGRAM_MISSING, "program_missing", NOT_FOUND, "An installed program can no longer be found. Reinstall it.", PROGRAM;
    PROGRAM_NOT_SIGNED, "program_signature_invalid", UPDATE, "The signature of an installed program could not be verified. Reinstall it from a trusted source.", PROGRAM;
    PROGRAMS_EMULATED, "programs_emulated", OTHER, "The installed programs are for x64, but this Windows computer has an Arm processor. Remove CortexKit, which keeps settings and data, and install it again for Arm.";
    SERVICE_STATE_UNKNOWN, "service_state_unknown", DEFECT, "The check could not determine the service state. Check the service manager.";
    SERVICE_STOPPED, "service_stopped", OTHER, "Someone stopped the service deliberately. Start it when it is needed again.";
    SERVICE_START_BLOCKED, "service_start_blocked", UPDATE, "The service is deliberately stopped and an unfinished undo blocks starting it. Resolve the undo first.";
    SERVICE_STOP_MARKER_STALE, "service_stop_marker_stale", DEFECT, "The service runs even though its stopped record remains. The diagnostic details can help support.";
    SERVICE_NOT_LOADED, "service_not_loaded", SETTINGS, "The service is not loaded by the system. Run setup to restore it.";
    SERVICE_PORT_IN_USE, "service_port_in_use", SETTINGS, "Another program is using the configured service port. Free the port or change it in settings.", PORT_CONFLICT;
    SERVICE_PROGRAMS_UNPROTECTED, "programs_unprotected", PERMISSION, "Other programs can inspect running programs on this computer, so the vault withholds its keys. Turn on program protection.";
    VERIFY_SETUP_NEEDED, "verify_setup_needed", SETTINGS, "This computer is not set up to ask for verification. Set up verification first.";
    VERIFY_UNAVAILABLE, "verify_unavailable", PERMISSION, "Verification could not be completed on this computer. Check verification setup or use another paired device.";
    VERIFY_CANCELLED, "verify_cancelled", OTHER, "Verification was cancelled before it could count. Start the action again if it is still needed.";
    VERIFY_DECLINED, "verify_declined", PERMISSION, "The person declined the verification question. Approve the question only if you want to proceed.";
    SAFETY_LEVEL_NOT_SET, "safety_level_not_set", SETTINGS, "No safety level is in force. Choose a safety level.";
    SAFETY_LEVEL_REFUSED, "safety_level_refused", PERMISSION, "The service could not verify the account for a settings change, so no safety level can be set. Ask for help.";
    SETTINGS_WAITING, "settings_waiting", PERMISSION, "Changes to settings are waiting for approval. Review those changes.", COUNT;
    SETTINGS_PROTECTION_OFF, "settings_protection_off", SETTINGS, "Settings protection is off. Review whether you want to turn it on.";
    VAULT_PASSWORD_NEEDED, "vault_password_needed", VAULT_LOCKED, "The vault needs its password before it can read saved keys. Unlock it.";
    VAULT_KEY_MISSING, "vault_key_missing", VAULT_LOCKED, "The vault cannot read its saved keys because its key is missing. Check the key store or unlock it on a device with the key.";
    VAULT_KEY_STORE_UNAVAILABLE, "vault_key_store_unavailable", VAULT_LOCKED, "The vault cannot reach its key store. Restore access to the key store.";
    VAULT_LOCKED, "vault_locked", VAULT_LOCKED, "The vault cannot read its saved keys for a reason this check does not recognize. Review the vault's status.";
    NETWORK_INSPECTED, "network_inspected", CONNECTION, "The network inspects encrypted connections, but CortexKit can still connect using this computer's certificates.";
    NETWORK_INSPECTION_BLOCKS, "network_inspection_blocks", CONNECTION, "CortexKit cannot connect because it does not recognize the certificate from network inspection. Ask the network administrator for help.";
    PROXY_NOT_ANSWERING, "proxy_not_answering", CONNECTION, "The configured proxy did not answer. Check that the proxy is reachable.", SOURCE;
    PROXY_REFUSED, "proxy_refused", CONNECTION, "The configured proxy refused the connection. Ask the network administrator whether it allows this connection.", SOURCE;
    PROXY_SIGN_IN, "proxy_sign_in", SIGN_IN, "The configured proxy requires sign-in. Check its sign-in settings.", SOURCE;
    PROXY_SIGN_IN_UNSUPPORTED, "proxy_sign_in_unsupported", SIGN_IN, "The proxy requires a sign-in method CortexKit does not use. Ask for a compatible proxy.", SOURCE;
    PROXY_FAILED, "proxy_failed", CONNECTION, "CortexKit cannot connect through the configured proxy. Check its settings.", SOURCE;
    PROXY_TERMINAL_ONLY, "proxy_terminal_only", SETTINGS, "Only this terminal uses a proxy. Set one for the service so the parts can connect too.", SOURCE;
    PROXY_SETTING_INVALID, "proxy_setting_invalid", SETTINGS, "CortexKit cannot use the saved proxy setting. Correct the setting.", SOURCE;
    PROXY_SCRIPT_UNSUPPORTED, "proxy_script_unsupported", SETTINGS, "CortexKit cannot use a script to choose a proxy and could not connect directly. Set the proxy explicitly if required.";
    PERMISSIONS_NOT_CHECKED, "permissions_not_checked", OTHER, "This version of the check does not inspect folder permissions on Windows.";
    DAEMON_CPU_HIGH, "daemon_cpu_high", WAIT, "The service used more processor time than expected. Check again if it stays busy.";
    UPDATE_INTERRUPTED, "update_interrupted", UPDATE, "An update stopped before it finished. Start the update again; it goes on where it stopped.", PROGRESS;
    UPDATE_UNDO_INTERRUPTED, "update_undo_interrupted", UPDATE, "Undoing an update stopped before it finished. Review the update and resume the undo if offered.", UPDATE;
    UPDATE_UNDO_RUNNING, "update_undo_running", WAIT, "An update is being undone. Wait for it to finish.", UPDATE;
    UPDATE_UNDO_UNCONFIRMED, "update_undo_unconfirmed", WAIT, "An undo may still be in progress. Check again before starting the service.", UPDATE;
    UPDATE_RUNNING, "update_running", WAIT, "An update is still running. Wait for it to finish.", UPDATE;
    UPDATE_RECORD_UNREADABLE, "update_record_unreadable", DEFECT, "The update record could not be read. Ask for help recovering it.";
    UPDATE_MODULE_UNHEALTHY, "update_module_unhealthy", UPDATE, "A part that previously worked started failing after an update. Restart the part, and ask for help if it keeps failing.", UPDATE_MODULE;
    UPDATE_CLOSED_LOW_SPACE, "update_closed_low_space", DISK, "Saved update data was cleaned up early to free disk space.", UPDATE;
    UPDATE_CLEANUP_BLOCKED, "update_cleanup_blocked", DISK, "Disk space is low and a saved update cannot be cleaned up yet. Free space elsewhere.", UPDATE;
    MODULES_UNAVAILABLE, "modules_unavailable", CONNECTION, "The service is unreachable, so its modules cannot be checked. Restore the service connection.";
    MODULE_STOPPED_BY_OPERATOR, "module_stopped_by_operator", OTHER, "Someone stopped the module temporarily. Start it again when needed.", MODULE;
    MODULE_CRASH_LOOP, "module_crash_loop", DEFECT, "The module crashed repeatedly within ten minutes. Check for an update or ask for help.", MODULE;
    MODULE_REFUSED, "module_refused", SETTINGS, "The module cannot start until its settings or program changes. Review why the service refused to start it.", MODULE;
    MODULE_NEEDS_APPROVAL, "module_needs_approval", PERMISSION, "The service will not start the module until its program or settings are approved. Review the change.", MODULE;
    MODULE_RELEASE_REFUSED, "module_release_refused", UPDATE, "The service will not start an older or withdrawn release of the module. Install a supported release.", MODULE;
    MODULE_RELEASE_LIST_MISSING, "module_release_list_missing", UPDATE, "The service does not have the current release list to validate this module. Check for updates.", MODULE;
    MODULE_ADMISSION_REFUSED, "module_admission_refused", DEFECT, "The service refused to admit the module. Check for an update or ask for help.", MODULE;
    MODULE_REGISTRATION_UNSUPPORTED, "module_registration_unsupported", UPDATE, "The module cannot start with settings protection because its program does not declare support. Update the module.", MODULE;
    MODULE_FAILED, "module_failed", DEFECT, "The module failed to start or stay running. Check its status and diagnostic details.", MODULE;
    MODULE_UNRESPONSIVE, "module_unresponsive", CONNECTION, "The module is not answering. Check again, or restart it if the problem persists.", MODULE;
    MODULE_STARTING, "module_starting", WAIT, "The module is starting. Wait for it to be ready.", MODULE;
    MODULE_RESTARTING, "module_restarting", WAIT, "The module is restarting. Wait for it to be ready.", MODULE;
    MODULE_DRAINING, "module_draining", WAIT, "The module is finishing its work before stopping. Wait for it to stop.", MODULE;
    MODULE_UNKNOWN_STATE, "module_unknown_state", DEFECT, "The module has a state this check does not recognize. Check for an update.", MODULE;
    MODULE_UNHEALTHY, "module_unhealthy", DEFECT, "The module reports that it is not working. Review its health details.", MODULE;
    MODULE_DEGRADED, "module_degraded", DEFECT, "The module reports that part of its work is not functioning. Review its health details.", MODULE;
    MODULE_OBSERVED_UNHEALTHY, "module_observed_unhealthy", CONNECTION, "The service observed calls to the module failing. Check the module's status.", MODULE;
    MODULE_NOT_SERVING, "module_not_serving", CONNECTION, "The module is not serving requests. Check whether it can be started.", MODULE;
    MODULE_UNRECOGNIZED, "module_unrecognized", UPDATE, "The installed module is not recognized. Reinstall it from a trusted source.", MODULE;
    MODULE_SETTING_INVALID, "module_setting_invalid", SETTINGS, "The module refuses the value of a saved setting. Correct or remove the value.", PROJECT_SETTING;
    MODULE_SETTING_UNKNOWN, "module_setting_unknown", SETTINGS, "This version of the module does not recognize a saved setting. Remove or rename it.", PROJECT_SETTING;
    MODULE_SETTINGS_REFUSED, "module_settings_refused", SETTINGS, "The saved settings do not fit this version of the module. Review the settings.", PROJECT;
    MODULE_SETTINGS_PROBLEMS_PARTIAL, "module_settings_problems_partial", SETTINGS, "Not all settings problems fit in the report. Fix the listed problems and check again.", MODULE_COUNT;
    PROJECT_SETTING_UNUSED, "project_setting_unused", SETTINGS, "This computer does not use a line of project settings. Review those settings.", PROJECT;
    PROJECT_LIMIT_UNUSED, "project_limit_unused", SETTINGS, "This computer does not apply a limit from a project's settings. Review the limit.", PROJECT;
    PROJECT_SETTINGS_UNUSED_PARTIAL, "project_settings_unused_partial", SETTINGS, "More project settings are unused than fit in the report. Review the project settings.", MODULE_COUNT;
    PROJECT_SETTINGS_SCAN_INCOMPLETE, "project_settings_scan_incomplete", WAIT, "Some project settings could not be checked. Try again when the project folders are available.";
    MESSAGE_HUB_MISSING, "message_hub_missing", CONNECTION, "Shared rooms, locations, and memory sharing are waiting for a message hub. Set up a hub.";
    MESSAGE_HUB_NOT_CHOSEN, "message_hub_not_chosen", SETTINGS, "Shared rooms, locations, and memory sharing need a hub on the paired computers. Choose which computer to use as the hub.";
    NO_MODULE_CHECKS, "no_module_checks", OTHER, "The module has no diagnostic checks that this invocation can run.", MODULE;
    UNKNOWN_MODULE, "unknown_module", NOT_FOUND, "The app asked to check a part that isn't on this computer.", ASKED_MODULE;
    MODULE_CHECKS_LOCAL_ONLY, "module_checks_local_only", OTHER, "Module program checks are skipped when the service connection is overridden. Run the check locally.";

    DOCTOR_USAGE, "doctor_usage", INPUT, "The doctor was started with incompatible or missing options. Check the invocation and try again.";
    DOCTOR_CONTEXT_REFUSED, "doctor_context_refused", INPUT, "The doctor could not use the diagnostic context supplied to it. Try again without that context.";
    DOCTOR_NESTED_FIX_REFUSED, "doctor_nested_fix_refused", PERMISSION, "The rescue agent could not start this fix. Run it from a fresh doctor check.";
    FIX_FINDING_GONE, "fix_finding_gone", OTHER, "The finding that the fix was for is no longer present. Check again if the problem remains.";
    FIX_PLAN_CHANGED, "fix_plan_changed", WAIT, "The available fix has changed. Check again and review the new plan.";
    FIX_NOT_AVAILABLE, "fix_not_available", OTHER, "The finding has no selectable fix. Review the finding's advice.";
    FIX_RISKY_NOT_ALLOWED, "fix_risky_not_allowed", PERMISSION, "The requested fix is risky and was not explicitly allowed. Review the risk before trying it.";
    FIX_PROGRAM_CHANGED, "fix_program_changed", UPDATE, "The module program changed before the repair could run. Check again before applying a fix.";
    FIX_STOP_FAILED, "fix_stop_failed", DEFECT, "The module could not be stopped for repair. Check its current state before trying again.";
    FIX_NOT_VERIFIED, "fix_not_verified", PERMISSION, "The module could not be stopped because verification did not complete. Verify again to allow the repair.";
    FIX_NOT_SAFE_TO_RUN, "fix_not_safe_to_run", DEFECT, "The repair could not run safely. Check the current state before trying again.";
    FIX_RESTART_FAILED, "fix_restart_failed", DEFECT, "The previous enabled state of the module could not be restored after repair. Check whether it needs to be started.";
    FIX_FAILED, "fix_failed", DEFECT, "The module could not apply the fix. Check its state and ask for help if needed.";
    FIX_REFUSED, "fix_refused", OTHER, "The module refused to apply the selected fix. Check again before retrying.";
    FIX_NO_RESULT, "fix_no_result", DEFECT, "The module did not return a result for the fix. Check whether it took effect before trying again.";
    FIX_APPLIED, "fix_applied", OTHER, "The module reported that it applied the selected fix.";
    AGENT_BAD_COMMAND, "agent_bad_command", INPUT, "The rescue agent cannot use this command now. Check its supported commands.";
    AGENT_BUSY, "agent_busy", WAIT, "The rescue agent is still answering. Wait for the answer or stop it.";
    AGENT_FAILED, "agent_failed", DEFECT, "The rescue agent could not continue. Start a new session if help is still needed.";
    AGENT_SETUP_FAILED, "agent_setup_failed", UPDATE, "The rescue tools could not be installed. Check the connection and try setup again.";
    AGENT_SIGN_IN_NEEDED, "agent_sign_in_needed", SIGN_IN, "The rescue agent needs a working sign-in. Sign in with an available provider.";
    AGENT_SIGN_IN_FAILED, "agent_sign_in_failed", SIGN_IN, "The rescue agent could not use the new sign-in. Check the credentials and try again.";
    AGENT_PROVIDER_FAILED, "agent_provider_failed", PROVIDER, "The provider could not answer the rescue agent's question. Check provider status before trying again.";
    ISSUE_PREVIEW_CHANGED, "issue_preview_changed", WAIT, "The report or its destination changed since preview. Open a new preview to review it again.";
    ISSUE_NO_TARGETS, "issue_no_targets", OTHER, "There are no reports that can be sent as public issues.";
    ISSUE_SIGN_IN_UNAVAILABLE, "issue_sign_in_unavailable", SIGN_IN, "The issue could not be sent because GitHub CLI sign-in is unavailable. Sign in and try again.";
    ISSUE_NOT_CONFIRMED, "issue_not_confirmed", PROVIDER, "GitHub CLI did not confirm filing the issue. Check whether it already exists before trying again.";
}
