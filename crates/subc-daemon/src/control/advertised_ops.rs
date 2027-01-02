use super::*;

pub(super) const MACHINE_CLIENT_OPS: &[&str] = &[
    subc_control::machine::STATUS,
    subc_control::machine::BEGIN,
    subc_control::machine::FINISH,
    subc_control::machine::DROP,
];

pub(super) const MACHINE_MODULE_OPS: &[&str] = &[
    subc_control::machine::STATUS,
    subc_control::machine::ACCOUNT_TOLD,
    subc_control::machine::REPLACED,
];

pub(super) const APPROVER_MODULE_OPS: &[&str] = &[
    subc_protocol::approver::TAKE_OVER_OP,
    subc_protocol::approver::OFFER_OP,
    subc_protocol::approver::PLACE_OP,
    subc_protocol::approver::END_OP,
    subc_protocol::approver::READ_OP,
    subc_protocol::approver::ANNOUNCED_OP,
];

pub(super) const UPDATE_CONSENT_MODULE_OPS: &[&str] = &[
    subc_protocol::update_consent::ACCEPT_OP,
    subc_protocol::update_consent::START_OP,
    subc_protocol::update_consent::WITHDRAW_OP,
];

pub(super) const APPROVER_CLIENT_OPS: &[&str] = &[
    subc_control::approver::LIST,
    subc_control::approver::DECIDE,
    subc_control::approver::START_ANEW,
];

pub(super) const SUBC_CONTROL_OPS: &[&str] = &[
    "claim.mint",
    "claim.present",
    ops::DAEMON_SHUTDOWN_INTENT,
    ops::DAEMON_UPGRADE_IN_PLACE,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ops::DAEMON_PREPARE_UPGRADE,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ops::DAEMON_COMMIT_UPGRADE,
    ops::ACTIVITY_RECORD,
    ops::ACTIVITY_QUERY,
    ops::ACTIVITY_SUBSCRIBE,
    ops::SERVER_DESCRIBE,
    ops::CATALOG_LIST,
    ops::CATALOG_WATCH,
    ops::UPDATES_STATUS,
    ops::UPDATES_WATCH,
    ops::COMPUTER_READ,
    ops::COMPUTER_WATCH,
    ops::COMPUTER_NOTES,
    ops::ROUTE_OPEN,
    ops::ROUTE_POLL,
    ops::ROUTE_CLOSING,
    ops::ROUTE_CLOSED,
    ops::SUPERVISOR_LIST,
    ops::SUPERVISOR_RESTART,
    ops::SUPERVISOR_DRAIN_NOW,
    ops::SUPERVISOR_SWAP,
    ops::SUPERVISOR_RELOAD,
    ops::SUPERVISOR_RESCAN,
    ops::SUPERVISOR_RELEASE_RESERVED,
    ops::SUPERVISOR_SET_ENABLED,
    ops::SUPERVISOR_STOP_FOR_UPDATE,
    ops::SUPERVISOR_HEALTH_PROBE,
    ops::SUPERVISOR_HEALTH,
    ops::SUPERVISOR_STDERR_TAIL,
    ops::SUPERVISOR_PROCESSES,
    ops::SUPERVISOR_LOGS,
    ops::SUPERVISOR_LOGS_SUBSCRIBE,
    ops::SUPERVISOR_TERMINALS,
    ops::SUPERVISOR_ROUTES,
    ops::SUPERVISOR_PROVENANCE,
    ops::SUPERVISOR_SPAWN_SNAPSHOT,
    ops::SUPERVISOR_SPAWN_SUBSCRIBE,
    "config.revert",
    "config.plan_program",
    "config.safety_question",
    "config.safety_asked",
    ops::APP_CONFIRM,
    ops::APP_SHOW_WATCH,
    ops::OPERATOR_REVIEW_WATCH,
    ops::OPERATOR_REVIEW_ANSWER,
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    ops::APP_TRUST,
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    ops::APP_TRUSTED,
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    ops::APP_UNTRUST,
];

pub(super) const SETUP_OPS: &[&str] = &[
    ops::PERMISSION_SETUP_SHOW,
    ops::PERMISSION_SETUP_WITHDRAW,
    ops::PERMISSION_SETUP_INVENTORY,
    ops::PERMISSION_SETUP_RESOLVE,
    ops::PERMISSION_SETUP_WATCH,
];

pub(super) fn setup_advertisement() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        SETUP_OPS
    } else {
        &[]
    }
}

pub(super) const SUBC_HELLO_CAPABILITIES: &[&str] = &[
    subc_protocol::session::OPERATOR_CONFIRM_REVIEW_CAPABILITY,
    ops::APP_CONFIRM_APPROVE_REVIEW,
];

/// Client ops omitted from `subc_ops` advertise via their own capability.
/// A malformed body still receives `invalid_control_body`, not an unknown op.
pub(super) const SUBC_UNADVERTISED_CONTROL_OPS: &[&str] = &[
    ops::SUPERVISOR_RESCAN_CHECKED,
    ops::SUPERVISOR_AUTHORIZE_MODULE_CONTROL,
    "config.modules",
    "config.schema",
    "config.show",
    "config.fleet_status",
    "config.fleet_renew",
    "config.watch",
    "config.status",
    "config.safety_levels",
    "config.plan",
    "config.plan_level",
    "config.plan_level_all",
    "config.plan_get",
    "config.plan_discard",
    "config.apply",
    "config.stamp",
    "config.unstamp",
    "config.history",
    "config.rollback",
    "config.program_check",
];

pub(super) const MODULE_TO_SUBC_CONTROL_OPS: &[&str] = &[
    subc_protocol::update_consent::ACCEPT_OP,
    subc_protocol::update_consent::START_OP,
    subc_protocol::update_consent::WITHDRAW_OP,
    "claim.mint",
    "claim.present",
    MODULE_TO_SUBC_OP_CATALOG_UPDATE,
    MODULE_TO_SUBC_OP_CATALOG_UPDATE_ROLE_DECLARATIONS,
    subc_protocol::session::MODULE_DRAIN_READY_OP,
    subc_protocol::session::MODULE_DRAIN_WAITING_OP,
    subc_protocol::session::MODULE_RESTART_SELF_OP,
    "supervisor.live_roots",
    "supervisor.agent_commands",
    SCOPE_SYNC_OP,
    SCOPE_APPLY_OP,
    SCOPE_DESCRIBE_OP,
    ops::SCOPE_WATCH,
    subc_protocol::scope::ROUTE_AUTHORIZE_OP,
    ops::OPERATOR_REVIEW_READY,
    "operator.confirm",
    #[cfg(windows)]
    subc_protocol::session::APP_LAUNCH_SUSPENDED_OP,
    #[cfg(windows)]
    subc_protocol::session::APP_LAUNCH_SETTLED_OP,
    subc_protocol::fleet_settings::FLEET_DELIVER_OP,
    subc_protocol::session::CONFIG_EDIT_NOTE_OP,
    subc_protocol::session::TRUST_KEYS_GET_OP,
];

#[cfg(test)]
#[path = "advertised_ops_tests.rs"]
mod tests;
