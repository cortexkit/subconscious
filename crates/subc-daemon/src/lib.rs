//! subc daemon core.
//!
//! This crate owns the loopback TCP transport and the thin splice-router core:
//! routing decisions are made from the 21-byte envelope header, while message
//! bodies are carried as opaque bytes and are never deserialized by the router.

#![forbid(unsafe_code)]

/// Version of the daemon library linked into the executable.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether the service and `ck` offer to bring a computer's backup back. Released
/// programs don't yet: the service would ask the person and stop modules for a
/// restore that no released `ck` carries out. The tests run it as it will be.
pub const RESTORES_OFFERED: bool = cfg!(any(test, feature = "test-support"));

/// Whether a computer whose place another one took may be used again. Released
/// programs refuse it: Fonsos and Projects up to 0.1.186 then marks every Fonso
/// there as deleted, and Agent Coordination up to 0.1.10 has their chats deleted
/// for good. Whoever switches this on has to require newer versions of both.
pub const USE_AGAIN_OFFERED: bool = cfg!(any(test, feature = "test-support"));
/// How the service refuses it, on `machine.begin` and `machine.finish`.
pub const MACHINE_USE_AGAIN_NOT_YET: &str = "machine_use_again_not_yet";

#[cfg(target_os = "linux")]
mod accept_fence;
/// Only Linux numbers the connections it accepts.
#[cfg(not(target_os = "linux"))]
mod accept_fence {
    pub(crate) type AcceptedPeer = subc_os::local_peer::CapturedPeer;
}
mod activity;
/// `app.open` starts a known operator app from its installed location. See
/// the module for the ordered decision, the launch table, and the platform
/// launchers.
pub mod app_open;
mod bind_compat;
pub mod bootstrap;
pub mod caller_identity;
mod caller_placement;
pub(crate) mod capability_requirements;
mod catalog_manifest_store;
mod causes;
#[cfg(target_os = "linux")]
mod cgroup_recovery;
mod child_output;
mod child_resources;
mod child_roster;
mod clock;
#[cfg(any(test, target_os = "macos"))]
mod code_signer;
pub mod config_gate;
pub mod config_store;
pub mod control;
pub mod cortexkit_modules;
pub mod daemon_config;
mod disk_monitor;
pub mod fleet_lint;
pub mod forwarding;
#[cfg(unix)]
mod group_recovery;
mod health_causes;
mod health_summary;
#[doc(hidden)]
pub mod hub_join_later;
pub mod identity;
mod line_file;
mod live_children;
pub mod local_listener;
#[doc(hidden)]
pub mod log_reader;
mod machine_copy;
pub use machine_copy::machine_copy_state;
pub mod machine_id;
mod memory_peak;
mod module_versions;
pub mod observability;
pub mod operator_apps;
pub mod operator_confirm;
pub mod operator_prompt;
#[cfg(any(target_os = "macos", test))]
mod peer_identity_lane;
#[cfg(any(test, target_os = "macos"))]
mod permission_setup;
mod privileged_prompt;
mod program_digests;
pub(crate) mod program_origin;
mod program_place;
pub mod prompt_words;
#[allow(dead_code)]
mod provenance;
pub mod proxy_setting;
#[cfg(test)]
mod registration_cost;
pub mod registry;
#[doc(hidden)]
pub mod release_trust;
mod resource_history;
mod resource_totals;
mod restore;
#[cfg(feature = "test-support")]
pub mod restore_cut;
mod resume_tombstone;
mod route_outage;
pub mod router;
mod run_dir_lock;
mod scopes;
pub mod server;
#[cfg(target_os = "linux")]
mod session_end;
pub(crate) mod spawn_authority;
mod stall_witness;
pub mod stderr_tail;
mod subtree_resources;
pub mod supervise;
mod systemd_kill_mode;
mod terminal_journal;
pub mod terminal_ring;
#[cfg(test)]
pub(crate) mod test_logs;
#[doc(hidden)]
pub mod update_runs;
mod updates;
pub mod waiting_app;
pub mod watchdog;

#[cfg(feature = "bench-harness")]
pub mod bench_harness;

pub use causes::CAUSES_JSON;
pub use control::{ControlHandler, MIN_SUPPORTED_VERSION};
pub use forwarding::{ForwardingError, ForwardingTable, ModuleEndpointId};
// The frame codec now lives in its natural homes: the `Frame` data type in
// subc-protocol (pure, with the envelope it accompanies) and the async I/O loop
// in subc-transport (with the authenticated stream). Re-exported here for
// callers that use the daemon library to build and exchange frames.
pub use control::{
    DEFAULT_ROUTE_BIND_BREAKER_COOLDOWN, DEFAULT_ROUTE_BIND_BREAKER_THRESHOLD,
    DEFAULT_ROUTE_BIND_RELAY_TIMEOUT,
};
pub use identity::{IdentityError, ProjectRootId, RequestIdentity, SessionId};
pub use live_children::{
    quarantine_block as live_children_quarantine_reason, read_live_children_roster,
    ContainerIdentity, ExecutableIdentity, LiveChild, LiveChildrenRoster, RecordReadError,
    RetainedReason,
};
pub use observability::{ConnectedClients, DaemonCounters};
pub use registry::{ChannelState, ConnectionId, ModuleRegistration, Registry, RegistryError};
pub use router::{
    Backend, EchoBackend, ForwardBackend, FrameSink, RouteCtx, Router, RouterConnection,
    RouterError,
};
pub use server::{
    handle_connection, serve_listener, serve_listeners, serve_local_listener, ConnectionError,
    ServerAuth, ServerError, DEFAULT_AUTH_DEADLINE, DEFAULT_MAX_UNAUTHENTICATED_CONNECTIONS,
};
pub use subc_protocol::{Frame, FrameBuildError};
pub use subc_transport::{read_frame, write_frame, FrameIoError, ReadStage};
pub use supervise::{
    ExitKind, ExitReport, HealthAction, HealthConfig, ModuleHealthStatus, ModuleOverlap,
    ModuleProcessLiveness, ModuleSpec, ModuleState, ModuleStatus, RestartPolicy, ScriptEntry,
    ScriptRuntime, SuperviseError, SupervisedModule, Supervisor, SupervisorHandle,
    SupervisorProcessLiveness, SwapFailureArm, SwapRefusal, DEFAULT_ACCEPTING_DRAIN_TIMEOUT,
    DEFAULT_DRAIN_TIMEOUT, DEFAULT_SWAP_READY_TIMEOUT, SPAWN_ROLE_SWAP_CANDIDATE, SUBC_ARG,
    SUBC_SPAWN_ROLE_ENV,
};
pub use watchdog::{
    DaemonSelfWatchdog, DaemonSelfWatchdogConfig, WatchdogStage, WatchdogTickError,
    DEFAULT_SELF_WATCHDOG_DEADLINE, DEFAULT_SELF_WATCHDOG_INTERVAL,
};
