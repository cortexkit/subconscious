pub const SERVER: &str = "server.";
pub const CATALOG: &str = "catalog.";
pub const ROUTE: &str = "route.";
pub const SUPERVISOR: &str = "supervisor.";
pub const CONFIG: &str = "config.";

pub const SERVER_DESCRIBE: &str = "server.describe";
pub const DAEMON_SHUTDOWN_INTENT: &str = "daemon.shutdown_intent";
pub const DAEMON_UPGRADE_IN_PLACE: &str = "daemon.upgrade_in_place";
pub const DAEMON_PREPARE_UPGRADE: &str = "daemon.prepare_upgrade";
pub const DAEMON_COMMIT_UPGRADE: &str = "daemon.commit_upgrade";
pub const CATALOG_LIST: &str = "catalog.list";
pub const CATALOG_WATCH: &str = "catalog.watch";
pub const SCOPE_WATCH: &str = "scope.watch";
pub const ROUTE_OPEN: &str = "route.open";
pub const ROUTE_POLL: &str = "route.poll";
pub const ROUTE_CLOSING: &str = "route.closing";
pub const ROUTE_CLOSED: &str = "route.closed";
pub const SUPERVISOR_LIST: &str = "supervisor.list";
pub const SUPERVISOR_AUTHORIZE_MODULE_CONTROL: &str = "supervisor.authorize_module_control";
pub const SUPERVISOR_RESTART: &str = "supervisor.restart";
pub const SUPERVISOR_DRAIN_NOW: &str = "supervisor.drain_now";
pub const SUPERVISOR_SWAP: &str = "supervisor.swap";
pub const SUPERVISOR_RELOAD: &str = "supervisor.reload";
pub const SUPERVISOR_RESCAN: &str = "supervisor.rescan";
pub const SUPERVISOR_RESCAN_CHECKED: &str = "supervisor.rescan_checked";
pub const SUPERVISOR_RELEASE_RESERVED: &str = "supervisor.release_reserved";
pub const SUPERVISOR_SET_ENABLED: &str = "supervisor.set_enabled";
pub const SUPERVISOR_STOP_FOR_UPDATE: &str = "supervisor.stop_for_update";
pub const SUPERVISOR_HEALTH_PROBE: &str = "supervisor.health_probe";
pub const SUPERVISOR_HEALTH: &str = "supervisor.health";
pub const SUPERVISOR_STDERR_TAIL: &str = "supervisor.stderr_tail";
pub const SUPERVISOR_PROCESSES: &str = "supervisor.processes";
pub const SUPERVISOR_LOGS: &str = "supervisor.logs";
pub const SUPERVISOR_LOGS_SUBSCRIBE: &str = "supervisor.logs_subscribe";
pub const SUPERVISOR_TERMINALS: &str = "supervisor.terminals";
pub const SUPERVISOR_ROUTES: &str = "supervisor.routes";
pub const SUPERVISOR_PROVENANCE: &str = "supervisor.provenance";
pub const SUPERVISOR_SPAWN_SNAPSHOT: &str = "supervisor.spawn_snapshot";
pub const SUPERVISOR_SPAWN_SUBSCRIBE: &str = "supervisor.spawn_subscribe";
pub const ACTIVITY_RECORD: &str = "activity.record";
pub const ACTIVITY_QUERY: &str = "activity.query";
pub const ACTIVITY_SUBSCRIBE: &str = "activity.subscribe";
pub const APP_CONFIRM: &str = "app.confirm";
/// Capability advertised for the `approve_review` action of `app.confirm`.
pub const APP_CONFIRM_APPROVE_REVIEW: &str = "app.confirm.approve_review";
pub const APP_OPEN: &str = "app.open";
pub const APP_SHOW_WATCH: &str = "app.show_watch";
pub const APP_TRUST: &str = "app.trust";
pub const APP_TRUSTED: &str = "app.trusted";
pub const APP_UNTRUST: &str = "app.untrust";
pub const CONNECTION_DESCRIBE: &str = "connection.describe";
pub const OPERATOR_REVIEW_WATCH: &str = "operator.review_watch";
pub const OPERATOR_REVIEW_ANSWER: &str = "operator.review_answer";
pub const OPERATOR_REVIEW_READY: &str = "operator.review_ready";
pub const PERMISSION_SETUP_SHOW: &str = "permission.setup_show";
pub const PERMISSION_SETUP_WITHDRAW: &str = "permission.setup_withdraw";
pub const PERMISSION_SETUP_INVENTORY: &str = "permission.setup_inventory";
pub const PERMISSION_SETUP_RESOLVE: &str = "permission.setup_resolve";
pub const PERMISSION_SETUP_WATCH: &str = "permission.setup_watch";
pub const UPDATES_STATUS: &str = "updates.status";
pub const UPDATES_WATCH: &str = "updates.watch";
pub const COMPUTER_READ: &str = "computer.read";
pub const COMPUTER_WATCH: &str = "computer.watch";
pub const COMPUTER_NOTES: &str = "computer.notes";
pub use crate::restore::{
    RESTORE_ACTIVE, RESTORE_BACKUP_READY, RESTORE_BEGIN, RESTORE_DISMISS, RESTORE_DONE,
    RESTORE_DRIVE, RESTORE_FORMATS, RESTORE_NEXT, RESTORE_PREPARED, RESTORE_PROGRESS,
    RESTORE_RESUME, RESTORE_RUN, RESTORE_STATUS, RESTORE_STOP, RESTORE_TODO, RESTORE_TODO_ADD,
    RESTORE_UNDO, RESTORE_WATCH,
};
