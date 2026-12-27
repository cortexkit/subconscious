use std::{
    collections::BTreeMap,
    env,
    error::Error,
    ffi::OsString,
    fmt, fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    process,
    time::Duration,
};

use fs4::{FileExt, TryLockError};
use subc_protocol::PROTOCOL_VERSION;
pub use subc_transport::user_connection_token;
use subc_transport::{
    authenticate_client, connection_file, generate_daemon_id, generate_key,
    write_atomic_with_local_endpoint, AuthError, ConnectionFileError, ConnectionInfo, Endpoint,
    LocalEndpoint, SCHEMA_VERSION,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinError,
    time::{sleep, timeout},
};
use tracing::{error, info, warn};

use crate::{
    daemon_config::{self, ConfiguredModule, DaemonConfigError},
    local_listener::{self, BoundLocalListener, LocalListenerConfig},
    server::{serve_local_listener, serve_shared_listeners, ServerAuth, ServerError},
    supervise::HealthConfig,
    ConnectedClients, ControlHandler, DaemonSelfWatchdog, DaemonSelfWatchdogConfig,
    ForwardingTable, Registry, RestartPolicy, Router, Supervisor, SupervisorHandle,
    SupervisorProcessLiveness,
};
use std::sync::Arc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::control::upgrade_in_place::UpgradeStartup;

mod abort_on_drop;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod resume;
#[cfg(windows)]
mod windows_connection_copy;
use abort_on_drop::AbortOnDrop;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use resume::{ResumeBootstrap, HANDOVER_VERSIONS};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const HANDOVER_VERSIONS: &[u32] = &[];

/// The usual port. Every account on a computer shares the loopback ports, so
/// another account's service may hold it; see [`bind_loopback_or_free_port`].
pub const DEFAULT_SUBC_PORT: u16 = 8757;
pub const SUBC_PORT_ENV: &str = "SUBC_PORT";
use subc_transport::CONNECTION_FILE_NAME;
const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_AUTH_DEADLINE: Duration = Duration::from_secs(2);
const START_LOCK_RETRIES: usize = 40;
const START_LOCK_RETRY_DELAY: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionFileSource {
    XdgRuntimeDir,
    DaemonRunDir,
    TempDirFallback,
    Explicit,
}

impl ConnectionFileSource {
    fn reason(self) -> &'static str {
        match self {
            Self::XdgRuntimeDir => "XDG_RUNTIME_DIR set and non-empty",
            Self::DaemonRunDir => "XDG_RUNTIME_DIR unset or empty",
            Self::TempDirFallback if cfg!(unix) => {
                "XDG_RUNTIME_DIR unset or empty and daemon run directory could not be resolved"
            }
            Self::TempDirFallback => "XDG_RUNTIME_DIR unset or empty",
            Self::Explicit => "configured path",
        }
    }
}

impl fmt::Display for ConnectionFileSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::XdgRuntimeDir => "xdg_runtime_dir",
            Self::DaemonRunDir => "daemon_run_dir",
            Self::TempDirFallback => "temp_dir_fallback",
            Self::Explicit => "explicit",
        })
    }
}

/// Runtime bootstrap configuration. Production uses the default fixed port and
/// optional daemon-config override; tests pass port 0 to let the OS assign a free
/// loopback port and discover it from the connection file.
#[derive(Debug, Clone, Default)]
struct AdmissionFactsConfig {
    carrier_module_id: Option<String>,
    targets: Option<Vec<String>>,
}

/// Controls where module cgroups are prepared.
///
/// In-process daemons default to [`Self::Disabled`] so they never derive a
/// production location from the host process. The shipped daemon explicitly uses
/// [`Self::Current`]. The `ck-subc` binary accepts
/// `SUBC_CGROUP_PLACEMENT=disabled` for isolated test processes; an unset
/// variable retains `Current`, and every other value is rejected at startup.
/// Tests that exercise placement can own a [`Self::Root`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CgroupPlacementConfig {
    #[default]
    Disabled,
    Current,
    Root(PathBuf),
}

/// Supplies the exact UTF-8 envelope for modules and clients to verify themselves.
/// The daemon calls this source on blocking workers, not its async I/O threads.
#[cfg(feature = "key-list")]
pub trait KeyListSource: std::fmt::Debug + Send + Sync + 'static {
    /// `Ok(None)` means no list has been stored, not that it could not be read.
    fn local(&self) -> Result<Option<String>, KeyListReadError>;
    /// Several callers can ask at once. The source makes one request for all of
    /// them and limits how often it asks; the daemon passes every call on.
    fn refresh(&self) -> (Option<String>, subc_protocol::session::TrustKeysRefresh);
}

#[cfg(feature = "key-list")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyListReadError {
    /// The store lock could not be acquired within its wait budget.
    Busy,
    /// The stored list could not be read and verified.
    LocalStateDamaged,
}

#[derive(Debug, Clone)]
pub struct BootstrapConfig {
    pub(crate) prompt_words: Option<Arc<dyn crate::prompt_words::PromptWords>>,
    #[cfg(feature = "key-list")]
    key_list_source: Option<Arc<dyn KeyListSource>>,
    #[cfg(feature = "test-support")]
    shutdown_intent_window: Duration,
    pub operator_queue_wait: Duration,
    pub operator_timeout: Duration,
    pub operator_stuck_grace: Duration,
    #[cfg(feature = "test-support")]
    pub operator_script: Option<PathBuf>,
    #[cfg(feature = "test-support")]
    pub operator_events: Option<PathBuf>,
    #[cfg(feature = "test-support")]
    test_operator_app_harness: Option<Arc<str>>,
    pub connection_file_path: PathBuf,
    pub port: u16,
    /// Neither `SUBC_PORT` nor `port` in the settings named a port, so `port` is
    /// only the usual one, and another free port may replace it.
    port_is_unnamed: bool,
    pub daemon_ver: String,
    configured_modules: Vec<ConfiguredModule>,
    /// The approved configuration couldn't be read, so `configured_modules` is
    /// empty without saying that no module is configured.
    configuration_unavailable: bool,
    storage_config: Option<daemon_config::StorageConfig>,
    admission_facts: AdmissionFactsConfig,
    /// Module ids whose scopes may carry the attributes that grant authority.
    scope_authority_owners: Vec<String>,
    flow_scope_authority_owners: Vec<String>,
    federated_scope_owner: String,
    privileged_operator_prompt: daemon_config::PrivilegedOperatorPrompt,
    activity_config: daemon_config::ActivityConfig,
    daemon_config_path: Option<PathBuf>,
    /// Only a service-definition argument may name this authority store. An
    /// embedded daemon with no explicit root never opens an installation store.
    config_store_root: Option<PathBuf>,
    defer_file_load: bool,
    // Test-only stand-in for an additional field supplied by the file loader.
    // Authority selection must carry it without knowing its name.
    #[cfg(test)]
    file_derived_test_probe: Option<Vec<String>>,
    #[cfg(all(test, feature = "test-support"))]
    test_store_factory:
        Option<fn(crate::config_store::StoreRoot) -> crate::config_store::ConfigStore>,
    #[cfg(all(test, feature = "test-support"))]
    test_control: Option<fn(ControlHandler) -> ControlHandler>,
    #[cfg(all(test, feature = "test-support"))]
    test_listener_bind: Option<fn(&mut BootstrapConfig)>,
    #[cfg(all(test, unix))]
    pub(crate) test_updates_ck: Option<PathBuf>,
    configured_port: Option<u16>,
    /// Daemon-wide route.bind relay budget in milliseconds (the fallback for
    /// any module without a per-module override). `None` = built-in default
    /// (12s — see `control::DEFAULT_ROUTE_BIND_RELAY_TIMEOUT`).
    route_bind_relay_default_ms: Option<u64>,
    reserved_capabilities: BTreeMap<String, String>,
    watchdog_config: DaemonSelfWatchdogConfig,
    connection_file_source: ConnectionFileSource,
    #[cfg(all(test, windows))]
    profile_override: Option<PathBuf>,
    /// Where module cgroups are prepared. Disabled unless a caller explicitly
    /// opts in, because `Current` derives a host location from `/proc/self/cgroup`.
    cgroup_placement: CgroupPlacementConfig,
    /// Directory the supervisor writes per-module stdout/stderr capture files
    /// into. `None` disables capture; the shipped binary supplies its real run
    /// directory explicitly.
    capture_logs_dir: Option<PathBuf>,
    /// File the supervisor appends every module's terminal exits to, so exit
    /// history survives a daemon restart. `None` keeps terminal history in
    /// memory only (each module's ring). Absent by default for the same reason
    /// as `capture_logs_dir`: an in-process daemon booted by a test must not
    /// append its exits to the operator's real `terminals.jsonl`, where they
    /// would show up in `ck module terminals`. The shipped binary supplies
    /// `<run dir>/terminals.jsonl` explicitly.
    terminal_journal_path: Option<PathBuf>,
    /// Where the machine id is read from, or minted into when absent. `None`
    /// serves no machine id. Absent by default for the same reason as
    /// `capture_logs_dir`: an in-process daemon booted by a test must never
    /// derive the operator's real data home and mint into it. The shipped binary
    /// supplies `<data home>/cortexkit/machine-id` explicitly.
    machine_id_path: Option<PathBuf>,
    #[cfg(feature = "test-support")]
    test_system_id: Option<String>,

    /// Where this daemon's same-user local listener lives (a Unix-domain socket
    /// on macOS and Linux; nothing on Windows, where the pipe name is minted per
    /// start). The default serves no local endpoint, so an in-process daemon
    /// never touches the operator's run directory. The shipped binary names its
    /// run directory; [`BootstrapConfig::with_local_listener_socket_dir`] names
    /// any other, and an in-process daemon that wants the endpoint names one.
    local_listener: LocalListenerConfig,
    /// The live-children record: every supervised process this daemon has
    /// running, kept so the next daemon can end the ones a crash left behind.
    /// At startup, before any module is spawned, the previous daemon's record
    /// here is swept. `None` keeps no record and sweeps nothing, for the same
    /// reason as `capture_logs_dir`: an in-process daemon booted by a test
    /// must never signal processes listed in the operator's real run
    /// directory. The shipped binary supplies `<run dir>/live-children.json`.
    live_children_path: Option<PathBuf>,
    privacy_trampoline: Option<PathBuf>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    upgrade_binary: Option<UpgradeBinary>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone)]
struct UpgradeBinary {
    image: Result<Arc<fs::File>, Arc<io::Error>>,
    core_version: String,
    build_git_sha: Option<String>,
    #[cfg(feature = "test-support")]
    test_hooks: bool,
}

impl BootstrapConfig {
    /// Supply the catalog for native operator questions. Without one, the daemon keeps its English prompts.
    pub fn with_prompt_words(mut self, words: Arc<dyn crate::prompt_words::PromptWords>) -> Self {
        self.prompt_words = Some(words);
        self
    }
    /// Enable `trust.keys_get` for registered modules.
    #[cfg(feature = "key-list")]
    pub fn with_key_list_source(mut self, source: Arc<dyn KeyListSource>) -> Self {
        self.key_list_source = Some(source);
        self
    }

    /// Register the service executable's build identity and an image handle
    /// opened at process entry, before an upgrade can replace its pathname.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_upgrade_binary(
        mut self,
        image: io::Result<fs::File>,
        core_version: &str,
        build_git_sha: Option<&str>,
    ) -> Self {
        self.upgrade_binary = Some(UpgradeBinary {
            image: image.map(Arc::new).map_err(Arc::new),
            core_version: core_version.into(),
            build_git_sha: build_git_sha.map(str::to_owned),
            #[cfg(feature = "test-support")]
            test_hooks: false,
        });
        self
    }

    #[doc(hidden)]
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    pub fn with_upgrade_test_hooks(mut self) -> Self {
        if let Some(binary) = &mut self.upgrade_binary {
            binary.test_hooks = true;
        }
        self
    }
    /// The service-configured store root, if any.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn config_store_root(&self) -> Option<&Path> {
        self.config_store_root.as_deref()
    }

    pub fn with_config_store_root(mut self, root: PathBuf) -> Result<Self, BootstrapError> {
        crate::config_store::StoreRoot::from_service_definition(root.clone())
            .map_err(|e| BootstrapError::ConfigStore(e.to_string()))?;
        let parent = root.parent().ok_or_else(|| {
            BootstrapError::ConfigStore("config store root needs a parent directory".into())
        })?;
        std::fs::read_dir(parent).map_err(|e| {
            BootstrapError::ConfigStore(format!("config store parent is unreadable: {e}"))
        })?;
        self.config_store_root = Some(root);
        Ok(self)
    }
    /// Shorten restart intent validity in daemon integration fixtures.
    #[cfg(feature = "test-support")]
    pub fn with_shutdown_intent_window(mut self, window: Duration) -> Self {
        self.shutdown_intent_window = window;
        self
    }

    pub fn new(connection_file_path: impl Into<PathBuf>, port: u16) -> Self {
        Self {
            #[cfg(feature = "key-list")]
            key_list_source: None,
            prompt_words: None,
            #[cfg(feature = "test-support")]
            shutdown_intent_window: Duration::from_secs(120),
            connection_file_path: connection_file_path.into(),
            operator_queue_wait: Duration::from_secs(150),
            operator_timeout: Duration::from_secs(120),
            operator_stuck_grace: Duration::from_secs(10),
            #[cfg(feature = "test-support")]
            operator_script: None,
            #[cfg(feature = "test-support")]
            operator_events: None,
            #[cfg(feature = "test-support")]
            test_operator_app_harness: None,
            port,
            port_is_unnamed: false,
            daemon_ver: DAEMON_VERSION.to_owned(),
            configured_modules: Vec::new(),
            configuration_unavailable: false,
            storage_config: None,
            admission_facts: AdmissionFactsConfig::default(),
            scope_authority_owners: daemon_config::default_scope_authority_owners(),
            flow_scope_authority_owners: daemon_config::default_flow_scope_authority_owners(),
            federated_scope_owner: daemon_config::default_federated_scope_owner(),
            privileged_operator_prompt: daemon_config::PrivilegedOperatorPrompt::default(),
            activity_config: daemon_config::ActivityConfig::default(),
            daemon_config_path: None,
            config_store_root: None,
            defer_file_load: false,
            #[cfg(test)]
            file_derived_test_probe: None,
            #[cfg(all(test, feature = "test-support"))]
            test_store_factory: None,
            #[cfg(all(test, feature = "test-support"))]
            test_control: None,
            #[cfg(all(test, feature = "test-support"))]
            test_listener_bind: None,
            #[cfg(all(test, unix))]
            test_updates_ck: None,
            configured_port: None,
            route_bind_relay_default_ms: None,
            reserved_capabilities: BTreeMap::new(),
            watchdog_config: DaemonSelfWatchdogConfig::default(),
            connection_file_source: ConnectionFileSource::Explicit,
            #[cfg(all(test, windows))]
            profile_override: None,
            cgroup_placement: CgroupPlacementConfig::default(),
            capture_logs_dir: None,
            terminal_journal_path: None,
            machine_id_path: None,
            #[cfg(feature = "test-support")]
            test_system_id: None,
            local_listener: LocalListenerConfig { socket_dir: None },
            live_children_path: None,
            privacy_trampoline: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            upgrade_binary: None,
        }
    }

    fn with_optional_port(connection_file_path: impl Into<PathBuf>, named: Option<u16>) -> Self {
        match named {
            Some(port) => Self::new(connection_file_path, port),
            None => Self::new(connection_file_path, DEFAULT_SUBC_PORT)
                .with_usual_port(DEFAULT_SUBC_PORT),
        }
    }

    /// Use `port` as the usual port of a service whose settings name none: when
    /// it is in use, the service takes any free one.
    fn with_usual_port(mut self, port: u16) -> Self {
        self.port = port;
        self.port_is_unnamed = true;
        self
    }

    /// Keep the local listener's socket in `dir`. Embedding daemons and tests
    /// pass a path inside their own fixture tree.
    pub fn with_local_listener_socket_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.local_listener = LocalListenerConfig::in_socket_dir(dir);
        self
    }

    /// Set where the local listener lives, as [`LocalListenerConfig`] describes.
    pub fn with_local_listener(mut self, config: LocalListenerConfig) -> Self {
        self.local_listener = config;
        self
    }

    /// Keep the live-children record at `path`, and at startup end the
    /// processes a previous daemon recorded there that are still running.
    /// Embedding daemons and tests pass a path inside their own fixture tree.
    pub fn with_live_children_record(mut self, path: impl Into<PathBuf>) -> Self {
        self.live_children_path = Some(path.into());
        self
    }

    /// macOS module launches require an explicit executable implementing the
    /// subc-os trampoline entry point. Other systems ignore this setting.
    pub fn with_privacy_trampoline(mut self, path: impl Into<PathBuf>) -> Self {
        self.privacy_trampoline = Some(path.into());
        self
    }

    /// Serve the machine id stored at `path`, minting it there at startup when
    /// the file is absent. Embedding daemons and tests pass a path inside their
    /// own fixture tree.
    pub fn with_machine_id_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.machine_id_path = Some(path.into());
        self
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn with_test_system_id(mut self, system_id: impl Into<String>) -> Self {
        self.test_system_id = Some(system_id.into());
        self
    }

    /// Selects module cgroup placement. The default is disabled.
    pub fn with_cgroup_placement(mut self, placement: CgroupPlacementConfig) -> Self {
        self.cgroup_placement = placement;
        self
    }

    /// Redirects per-module stdout/stderr capture files out of the real run
    /// directory. Tests that start an in-process daemon must call this with a
    /// path inside their fixture tree.
    pub fn with_capture_logs_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.capture_logs_dir = Some(dir.into());
        self
    }

    /// Redirects the daemon-private journal, allowing embedded daemons and tests
    /// to keep their observations out of the operator's live run directory.
    pub fn with_terminal_journal_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.terminal_journal_path = Some(path.into());
        self
    }

    pub fn from_env() -> Result<Self, BootstrapError> {
        Self::from_env_with_daemon_config_path(daemon_config::default_config_path())
    }

    /// The SHIPPED BINARY's config, which is the only caller that should capture
    /// child output into the operator's real run directory.
    ///
    /// Kept separate from `from_env` deliberately: see `capture_logs_dir` and
    /// `terminal_journal_path` on this struct for why an absent value must mean
    /// NO CAPTURE and NO JOURNAL rather than the operator's real run directory.
    /// A run directory that cannot be resolved (a relative data home) refuses
    /// startup instead of landing under the working directory.
    pub fn from_env_for_daemon_binary() -> Result<Self, BootstrapError> {
        let run_dir = daemon_config::daemon_run_dir().map_err(BootstrapError::RunDir)?;
        let machine_id_path =
            crate::machine_id::default_machine_id_path().map_err(BootstrapError::MachineId)?;
        // The service supplies its store root after constructing this value.
        // Do not parse live files until that store has selected recovery mode.
        let (connection_file, source) = connection_file_path_with_source(
            env::var_os("XDG_RUNTIME_DIR"),
            || Ok(run_dir.clone()),
        );
        let mut config = Self::new(connection_file, DEFAULT_SUBC_PORT)
            .with_usual_port(DEFAULT_SUBC_PORT)
            .with_connection_file_source(source)
            .with_daemon_config_source(daemon_config::default_config_path(), None)
            .with_local_listener(LocalListenerConfig::in_socket_dir(&run_dir))
            .with_capture_logs_dir(run_dir.join("logs"))
            .with_terminal_journal_path(run_dir.join("terminals.jsonl"))
            .with_live_children_record(crate::live_children::record_path(&run_dir))
            .with_machine_id_path(machine_id_path);
        config.defer_file_load = true;
        #[cfg(feature = "test-support")]
        let config = {
            let mut config = config;
            config.operator_script =
                std::env::var_os("SUBC_TEST_OPERATOR_SCRIPT").map(PathBuf::from);
            config.operator_events =
                std::env::var_os("SUBC_TEST_OPERATOR_EVENTS").map(PathBuf::from);
            for (name, value) in [
                (
                    "SUBC_TEST_OPERATOR_QUEUE_WAIT_MS",
                    &mut config.operator_queue_wait,
                ),
                (
                    "SUBC_TEST_OPERATOR_TIMEOUT_MS",
                    &mut config.operator_timeout,
                ),
                (
                    "SUBC_TEST_OPERATOR_STUCK_MS",
                    &mut config.operator_stuck_grace,
                ),
            ] {
                if let Ok(ms) = std::env::var(name) {
                    if let Ok(ms) = ms.parse::<u64>() {
                        *value = Duration::from_millis(ms);
                    }
                }
            }
            config
        };
        Ok(config)
    }

    /// Only the `ck-subc-under-test` entry point opts in, and only a `ckdev-`
    /// copy of that executable can read the startup switch.
    #[doc(hidden)]
    #[cfg(feature = "test-support")]
    pub fn with_test_operator_app_harness_from_env(mut self) -> Self {
        use crate::operator_confirm::test_provider::is_ckdev_executable;

        if std::env::current_exe().is_ok_and(|exe| is_ckdev_executable(&exe)) {
            self.test_operator_app_harness = std::env::var("SUBC_TEST_OPERATOR_APP_HARNESS")
                .ok()
                .filter(|harness| !harness.is_empty())
                .map(Arc::from);
            self.test_system_id = std::env::var("SUBC_TEST_SYSTEM_ID").ok();
        }
        self
    }

    /// Load live-file values for an unstamped embedder. If a store root is
    /// attached later, these values are provisional and replaced at run time.
    /// An invalid live file can still fail this eager constructor; the binary
    /// defers loading until store authority has been selected instead.
    pub fn from_env_with_daemon_config_path(
        daemon_config_path: impl AsRef<Path>,
    ) -> Result<Self, BootstrapError> {
        let daemon_config_path = daemon_config_path.as_ref().to_path_buf();
        let (daemon_config, activity_config) =
            daemon_config::load_with_activity(&daemon_config_path)
                .map_err(BootstrapError::DaemonConfig)?
                .map(|(config, activity)| (Some(config), activity))
                .unwrap_or_default();
        let config_port = daemon_config.as_ref().and_then(|config| config.port);
        let storage_config = daemon_config
            .as_ref()
            .and_then(|config| config.storage.clone());
        let admission_facts_carrier_module_id = daemon_config
            .as_ref()
            .and_then(|config| config.admission_facts_carrier_module_id.clone());
        let admission_facts_targets = daemon_config
            .as_ref()
            .and_then(|config| config.admission_facts_targets.clone());
        let scope_authority_owners = daemon_config
            .as_ref()
            .map(|config| config.scope_authority_owners.clone())
            .unwrap_or_else(daemon_config::default_scope_authority_owners);
        let flow_scope_authority_owners = daemon_config
            .as_ref()
            .map(|config| config.flow_scope_authority_owners.clone())
            .unwrap_or_else(daemon_config::default_flow_scope_authority_owners);
        let federated_scope_owner = daemon_config
            .as_ref()
            .map(|config| config.federated_scope_owner.clone())
            .unwrap_or_else(daemon_config::default_federated_scope_owner);
        let privileged_operator_prompt = daemon_config
            .as_ref()
            .map(|config| config.privileged_operator_prompt)
            .unwrap_or_default();
        let route_bind_relay_default_ms = daemon_config
            .as_ref()
            .and_then(|config| config.route_bind_relay_timeout_ms);
        let reserved_capabilities = daemon_config
            .as_ref()
            .map(|config| config.reserved_capabilities.clone())
            .unwrap_or_default();
        let configured_modules = daemon_config
            .map(|config| config.modules)
            .unwrap_or_default();

        let named_port = match env::var(SUBC_PORT_ENV) {
            Ok(raw) if !raw.trim().is_empty() => {
                let port = raw
                    .parse::<u16>()
                    .map_err(|source| BootstrapError::InvalidPort { raw, source })?;
                if let Some(config_port) = config_port {
                    info!(
                        env = SUBC_PORT_ENV,
                        env_port = port,
                        config_port,
                        "SUBC_PORT overrides daemon config port"
                    );
                }
                Some(port)
            }
            Ok(_) | Err(_) => config_port,
        };

        let (connection_file_path, connection_file_source) = default_connection_file();
        let config = Self::with_optional_port(connection_file_path, named_port)
            .with_configured_modules(configured_modules)
            .with_storage_config(storage_config)
            .with_admission_facts_config(admission_facts_carrier_module_id, admission_facts_targets)
            .with_scope_authority_owners(scope_authority_owners)
            .with_flow_scope_authority_owners(flow_scope_authority_owners)
            .with_federated_scope_owner(federated_scope_owner)
            .with_privileged_operator_prompt(privileged_operator_prompt)
            .with_activity_config(activity_config)
            .with_route_bind_relay_default_ms(route_bind_relay_default_ms)
            .with_reserved_capabilities(reserved_capabilities)
            .with_daemon_config_source(daemon_config_path, config_port)
            .with_connection_file_source(connection_file_source);
        #[cfg(test)]
        let config = {
            let mut config = config;
            config.file_derived_test_probe = Some(config.scope_authority_owners.clone());
            config
        };
        Ok(config)
    }

    /// Load live-file values unless a store root is already attached. Attaching
    /// a root later makes eager values provisional: run time replaces them with
    /// approved authority. An invalid live file can fail the eager constructor;
    /// the binary's deferred path does not parse it before selecting authority.
    pub fn with_daemon_config_path(
        mut self,
        daemon_config_path: impl AsRef<Path>,
    ) -> Result<Self, BootstrapError> {
        let daemon_config_path = daemon_config_path.as_ref().to_path_buf();
        if self.config_store_root.is_some() {
            self.defer_file_load = true;
            return Ok(self.with_daemon_config_source(daemon_config_path, None));
        }
        let (daemon_config, activity_config) =
            daemon_config::load_with_activity(&daemon_config_path)
                .map_err(BootstrapError::DaemonConfig)?
                .map(|(config, activity)| (Some(config), activity))
                .unwrap_or_default();
        let configured_port = daemon_config.as_ref().and_then(|config| config.port);
        Ok(self
            .with_parsed_daemon_config(daemon_config, activity_config)
            .with_daemon_config_source(daemon_config_path, configured_port))
    }

    fn with_parsed_daemon_config(
        self,
        daemon_config: Option<daemon_config::DaemonConfig>,
        activity_config: daemon_config::ActivityConfig,
    ) -> Self {
        let storage_config = daemon_config
            .as_ref()
            .and_then(|config| config.storage.clone());
        let admission_facts_carrier_module_id = daemon_config
            .as_ref()
            .and_then(|config| config.admission_facts_carrier_module_id.clone());
        let admission_facts_targets = daemon_config
            .as_ref()
            .and_then(|config| config.admission_facts_targets.clone());
        let scope_authority_owners = daemon_config
            .as_ref()
            .map(|config| config.scope_authority_owners.clone())
            .unwrap_or_else(daemon_config::default_scope_authority_owners);
        let flow_scope_authority_owners = daemon_config
            .as_ref()
            .map(|config| config.flow_scope_authority_owners.clone())
            .unwrap_or_else(daemon_config::default_flow_scope_authority_owners);
        let federated_scope_owner = daemon_config
            .as_ref()
            .map(|config| config.federated_scope_owner.clone())
            .unwrap_or_else(daemon_config::default_federated_scope_owner);
        let privileged_operator_prompt = daemon_config
            .as_ref()
            .map(|config| config.privileged_operator_prompt)
            .unwrap_or_default();
        let route_bind_relay_default_ms = daemon_config
            .as_ref()
            .and_then(|config| config.route_bind_relay_timeout_ms);
        let reserved_capabilities = daemon_config
            .as_ref()
            .map(|config| config.reserved_capabilities.clone())
            .unwrap_or_default();
        let configured_modules = daemon_config
            .map(|config| config.modules)
            .unwrap_or_default();
        self.with_configured_modules(configured_modules)
            .with_storage_config(storage_config)
            .with_admission_facts_config(admission_facts_carrier_module_id, admission_facts_targets)
            .with_scope_authority_owners(scope_authority_owners)
            .with_flow_scope_authority_owners(flow_scope_authority_owners)
            .with_federated_scope_owner(federated_scope_owner)
            .with_privileged_operator_prompt(privileged_operator_prompt)
            .with_activity_config(activity_config)
            .with_route_bind_relay_default_ms(route_bind_relay_default_ms)
            .with_reserved_capabilities(reserved_capabilities)
    }

    pub fn with_configured_modules(
        mut self,
        modules: impl IntoIterator<Item = ConfiguredModule>,
    ) -> Self {
        self.configured_modules = modules.into_iter().collect();
        self.configured_modules
            .sort_by(|left, right| left.module_id.cmp(&right.module_id));
        self
    }

    pub fn with_storage_config(
        mut self,
        storage_config: Option<daemon_config::StorageConfig>,
    ) -> Self {
        self.storage_config = storage_config;
        self
    }

    pub fn with_admission_facts_config(
        mut self,
        carrier_module_id: Option<String>,
        targets: Option<Vec<String>>,
    ) -> Self {
        self.admission_facts = AdmissionFactsConfig {
            carrier_module_id,
            targets,
        };
        self
    }

    /// Set the module ids whose scopes may carry `agent_id` and `delegates`.
    /// Absent from a config, this is `daemon_config::default_scope_authority_owners`.
    pub fn with_scope_authority_owners(mut self, owners: Vec<String>) -> Self {
        self.scope_authority_owners = owners;
        self
    }

    /// Set the module ids whose head and ephemeral flow scopes may carry the
    /// flow identity and its optional author Fonso id and delegation.
    pub fn with_flow_scope_authority_owners(mut self, owners: Vec<String>) -> Self {
        self.flow_scope_authority_owners = owners;
        self
    }

    pub fn with_federated_scope_owner(mut self, owner: String) -> Self {
        self.federated_scope_owner = owner;
        self
    }

    /// Choose the privileged-operation policy for the daemon's entire lifetime.
    pub fn with_privileged_operator_prompt(
        mut self,
        mode: daemon_config::PrivilegedOperatorPrompt,
    ) -> Self {
        self.privileged_operator_prompt = mode;
        self
    }

    pub fn with_activity_config(mut self, config: daemon_config::ActivityConfig) -> Self {
        self.activity_config = config;
        self
    }

    /// Set the daemon-wide route.bind relay default (the fallback for any
    /// module without a per-module override). `None` preserves the built-in
    /// default (12s). `serve_bound_daemon` reads this at startup and threads
    /// it into the control handler's daemon-wide field.
    pub fn with_route_bind_relay_default_ms(mut self, ms: Option<u64>) -> Self {
        self.route_bind_relay_default_ms = ms;
        self
    }

    pub fn with_reserved_capabilities(
        mut self,
        reserved_capabilities: BTreeMap<String, String>,
    ) -> Self {
        self.reserved_capabilities = reserved_capabilities;
        self
    }

    fn with_daemon_config_source(
        mut self,
        daemon_config_path: PathBuf,
        configured_port: Option<u16>,
    ) -> Self {
        self.daemon_config_path = Some(daemon_config_path);
        self.configured_port = configured_port;
        self
    }

    fn with_connection_file_source(mut self, source: ConnectionFileSource) -> Self {
        self.connection_file_source = source;
        self
    }

    pub fn with_watchdog_config(mut self, watchdog_config: DaemonSelfWatchdogConfig) -> Self {
        self.watchdog_config = watchdog_config;
        self
    }
}

/// Result of singleton discovery.
// Built once per daemon start and immediately matched, so the size gap between
// the variants costs nothing worth a box on the public shape.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Outcome {
    /// A live daemon authenticated from the connection file; this invocation should exit 0.
    AlreadyRunning,
    /// This process won the singleton race, owns bound loopback listener(s), and
    /// has published a fresh connection file.
    Bound(BoundDaemon),
}

#[derive(Debug)]
pub struct BoundDaemon {
    pub listeners: Vec<TcpListener>,
    /// The same-user local listener, bound and not yet served. `None` when
    /// binding it failed, in which case `local_endpoint` is `None` and
    /// `local_endpoint_unavailable` says why.
    pub local_listener: Option<BoundLocalListener>,
    /// Why the daemon serves no local endpoint, when binding it failed. Reported
    /// by `server.describe` so an operator can see it.
    pub local_endpoint_unavailable: Option<String>,
    /// What the connection file publishes under `local_endpoint`, so a client can
    /// find the local listener without knowing how it was bound.
    pub local_endpoint: Option<LocalEndpoint>,
    pub connection_info: ConnectionInfo,
    pub connection_file_path: PathBuf,
    pub connection_file_source: ConnectionFileSource,
    #[cfg(windows)]
    connection_file_copy: Option<PathBuf>,
    /// The machine id this daemon serves, established before any connection is
    /// accepted. `None` when the config named no machine id path.
    pub machine_id: Option<crate::machine_id::MachineId>,
    machine_copy: Option<Arc<crate::machine_copy::MachineCopy>>,
    /// Ownership of the run directory, held until the daemon exits so no other
    /// daemon sweeps or writes this one's run state. `None` when the config
    /// keeps no live-children record, and so has no run directory to own.
    run_dir_lock: Option<crate::run_dir_lock::RunDirLock>,
    /// The singleton start lock, kept when binding deferred publishing the
    /// connection file. The service keeps this advisory lock until it exits or
    /// passes the same locked descriptor to a replacement image. `None` when
    /// the low-level binding API already wrote the connection file.
    publication_lock: Option<StartLock>,
}

/// Resolve subc's per-user TCP connection-file path.
///
/// `$XDG_RUNTIME_DIR/subc-connection.json` is preferred because the runtime
/// directory is already per-user on Unix desktops. Without it, Unix uses the
/// daemon run directory so system temporary-file cleanup cannot remove the
/// connection file. If that directory cannot be resolved, or on Windows with
/// no runtime directory, the fallback is a per-user file in the system temp dir.
pub fn connection_file_path() -> PathBuf {
    default_connection_file().0
}

fn default_connection_file() -> (PathBuf, ConnectionFileSource) {
    connection_file_path_with_source(
        env::var_os("XDG_RUNTIME_DIR"),
        daemon_config::daemon_run_dir,
    )
}

fn connection_file_path_with_source(
    runtime_dir: Option<OsString>,
    resolve_run_dir: impl FnOnce() -> Result<PathBuf, daemon_config::DaemonRunDirError>,
) -> (PathBuf, ConnectionFileSource) {
    if let Some(runtime_dir) = runtime_dir.filter(|value| !value.is_empty()) {
        return (
            PathBuf::from(runtime_dir).join(CONNECTION_FILE_NAME),
            ConnectionFileSource::XdgRuntimeDir,
        );
    }

    #[cfg(unix)]
    if let Ok(run_dir) = resolve_run_dir() {
        return (
            run_dir.join(CONNECTION_FILE_NAME),
            ConnectionFileSource::DaemonRunDir,
        );
    }
    #[cfg(not(unix))]
    let _ = resolve_run_dir;

    (
        env::temp_dir().join(format!("subc-{}.connection.json", user_connection_token())),
        ConnectionFileSource::TempDirFallback,
    )
}

/// Resolve, claim, and serve the per-user daemon singleton.
///
/// A second invocation is successful: if a live daemon authenticates from the
/// existing connection file, this returns `Ok(())` after logging and the caller
/// exits with status 0.
pub async fn run() -> Result<(), BootstrapError> {
    // `run` is a binary entry point, so it opts into the production cgroup and
    // child-log locations. In-process callers keep both features disabled by default.
    run_with_config(
        BootstrapConfig::from_env_for_daemon_binary()?
            .with_cgroup_placement(CgroupPlacementConfig::Current),
    )
    .await
}

#[cfg(feature = "test-support")]
mod config_test_seam {
    #[cfg(not(test))]
    use super::BootstrapError;

    pub(super) fn enabled() -> bool {
        std::env::var_os("SUBC_TEST_CONFIG_GATE").as_deref() == Some(std::ffi::OsStr::new("1"))
            && std::env::current_exe().ok().is_some_and(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("ckdev-"))
            })
    }

    #[cfg(not(test))]
    pub(super) fn open(
        root: crate::config_store::StoreRoot,
    ) -> Result<crate::config_store::ConfigStore, BootstrapError> {
        if !enabled() {
            return Ok(crate::config_store::ConfigStore::open(root));
        }
        // The service's isolated store root contains every seam artifact, so a
        // test cannot accidentally open the operator's keychain or anchor.
        crate::config_store::testing::TestSupport::new(
            root.path().to_path_buf(),
            Some(root.path().join("test-key")),
        )
        .and_then(|hooks| {
            hooks
                .with_anchor_failure_file(root.path().join("fail-anchor"))
                .open()
        })
        .map_err(|error| BootstrapError::ConfigStore(error.to_string()))
    }
}

/// Serve a daemon from an explicit config. This is the entry point the twelve
/// sibling repos use to boot an in-process daemon in their integration tests.
///
/// # THIS INSTALLS NO TRACING SUBSCRIBER, SO THE DAEMON IS SILENT BY DEFAULT
///
/// The daemon's own diagnostics go through `tracing`, and `tracing` DISCARDS
/// every event when no subscriber is installed. The shipped binary installs one
/// in `main` (`init_tracing`); this function deliberately does not, because a
/// library that installs a global subscriber fights with whatever the host
/// process already set up.
///
/// The consequence for a test harness is not "less verbose": it is that the
/// daemon has NOTHING TO SAY about any failure, and a missing instrument reads
/// exactly like a clean one. PLEX found this on 2026-09-18 while trying to
/// capture daemon logs beside an intermittent bind failure, and discovered the
/// daemon had been silent in every conformance run that repo had ever done --
/// so the one client-side error string was all the evidence that could exist,
/// and they had spent a real investigation on a failure whose second source was
/// never being recorded.
///
/// Install one in the harness before calling this, and assert it did something
/// (they measured 236 daemon lines with the subscriber installed, 0 with the
/// call commented out) -- otherwise the fix is itself unverified.
pub async fn run_with_config(config: BootstrapConfig) -> Result<(), BootstrapError> {
    run_with_config_inner(
        config,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        None,
    )
    .await
}

async fn run_with_config_inner(
    config: BootstrapConfig,
    #[cfg(any(target_os = "linux", target_os = "macos"))] inherited: Option<resume::Inherited>,
) -> Result<(), BootstrapError> {
    // A resumed upgrade starts a new daemon image, even though exec keeps the pid.
    let daemon_start_clock = crate::clock::StartClock::capture();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (inherited_start, inherited_run, inherited_store, inherited_tcp, resume) = inherited
        .map(|boot| {
            (
                Some(boot.start),
                Some(boot.run),
                boot.store,
                boot.tcp_listeners,
                Some(boot.resume),
            )
        })
        .unwrap_or_default();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (inherited_start, inherited_run, inherited_store) = (None, None, None);
    let start_lock = match inherited_start {
        Some(lock) => lock,
        None => {
            let Some(lock) = singleton_start_lock(&config).await? else {
                info!("subc daemon already running");
                return Ok(());
            };
            lock
        }
    };
    let (config, opened_store, start_lock) = tokio::task::spawn_blocking(move || {
        let mut opened_store = config
            .config_store_root
            .as_ref()
            .map(|root| {
                let (root, lock) = match inherited_store {
                    Some(inherited) => inherited,
                    None => crate::config_store::StoreWriterLock::acquire(root)
                        .map_err(|e| BootstrapError::ConfigStore(e.to_string()))?,
                };
                #[cfg(all(test, feature = "test-support"))]
                let store = if let Some(factory) = config.test_store_factory {
                    crate::config_store::testing::TestSupport::new(root.path().to_path_buf(), None)
                        .map_err(|e| BootstrapError::ConfigStore(e.to_string()))?;
                    factory(root)
                } else {
                    crate::config_store::ConfigStore::open(root)
                };
                #[cfg(all(feature = "test-support", not(test)))]
                let store = config_test_seam::open(root)?;
                #[cfg(not(feature = "test-support"))]
                let store = crate::config_store::ConfigStore::open(root);
                Ok::<_, BootstrapError>((store, lock))
            })
            .transpose()?;
        let config =
            load_bootstrap_authority(config, opened_store.as_mut().map(|(store, _)| store))?;
        #[cfg(all(test, feature = "test-support"))]
        let config = {
            let mut config = config;
            if let Some(bind) = config.test_listener_bind {
                // Tests observe authority's port selection but change only the
                // bind, so they never take a running daemon's production port.
                bind(&mut config);
            }
            config
        };
        Ok::<_, BootstrapError>((config, opened_store, start_lock))
    })
    .await
    .map_err(|e| BootstrapError::ConfigStore(e.to_string()))??;
    #[cfg(feature = "test-support")]
    let shutdown_intent_window = config.shutdown_intent_window;
    #[cfg(feature = "test-support")]
    let test_operator_app_harness = config.test_operator_app_harness.clone();
    let forwarding = Arc::new(ForwardingTable::default());
    forwarding.operator_confirms().configure_bootstrap(&config);
    let configured_modules = config.configured_modules.clone();
    let configuration_unavailable = config.configuration_unavailable;
    let storage_config = config.storage_config.clone();
    let admission_facts = config.admission_facts.clone();
    let scope_authority_owners = config.scope_authority_owners.clone();
    let flow_scope_authority_owners = config.flow_scope_authority_owners.clone();
    let federated_scope_owner = config.federated_scope_owner.clone();
    let privileged_operator_prompt = config.privileged_operator_prompt;
    let activity_config = config.activity_config;
    let daemon_config_path = config.daemon_config_path.clone();
    let configured_port = config.configured_port;
    let route_bind_relay_default_ms = config.route_bind_relay_default_ms;
    let reserved_capabilities = config.reserved_capabilities.clone();
    let watchdog_config = config.watchdog_config.clone();
    let cgroup_placement_config = config.cgroup_placement.clone();
    let capture_logs_dir = config.capture_logs_dir.clone();
    let terminal_journal_path = config.terminal_journal_path.clone();
    let privacy_trampoline = config.privacy_trampoline.clone();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let upgrade =
        if let (Some(binary), Some(executable)) = (&config.upgrade_binary, &privacy_trampoline) {
            match &binary.image {
                Ok(image) => {
                    #[cfg(feature = "test-support")]
                    let hooks = if binary.test_hooks {
                        crate::control::upgrade_in_place::Hooks::for_test_binary()
                    } else {
                        Default::default()
                    };
                    #[cfg(not(feature = "test-support"))]
                    let hooks = Default::default();
                    let boot = crate::control::upgrade_in_place::BootImage::capture(
                        executable.clone(),
                        image.clone(),
                        binary.core_version.clone(),
                        binary.build_git_sha.clone(),
                        resume.as_ref().map(resume::Resume::measured_digest),
                        &hooks,
                    )
                    .await;
                    Some(UpgradeStartup {
                        boot,
                        required: crate::supervise::handover::required_lock_roles(&config),
                        hooks,
                        release_chain: resume.as_ref().map(resume::Resume::release_chain),
                    })
                }
                Err(error) => {
                    warn!(%error, "in-place upgrade disabled: could not open running executable");
                    None
                }
            }
        } else {
            None
        };
    #[cfg(all(test, feature = "test-support"))]
    let test_control = config.test_control;
    let updates_ck = env::current_exe()
        .map(|daemon| crate::updates::ck_places(&daemon))
        .unwrap_or_default();
    #[cfg(all(test, unix))]
    let updates_ck = config
        .test_updates_ck
        .clone()
        .map_or(updates_ck, |ck| vec![ck]);
    #[cfg(feature = "key-list")]
    let key_list_source = config.key_list_source.clone();
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    if let Some(gate) = upgrade.as_ref().and_then(|startup| {
        inherited_run.as_ref()?;
        startup.hooks.resume_bind_gate.as_deref()
    }) {
        crate::control::upgrade_in_place::wait_at_gate(gate, 1)
            .await
            .map_err(BootstrapError::Resume)?;
    }
    let outcome = match inherited_run {
        Some(run_dir) => {
            bind_under_locks(
                config,
                false,
                start_lock,
                Some(run_dir),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                inherited_tcp,
            )
            .await?
        }
        None => ensure_singleton_with_start_lock(config, false, start_lock).await?,
    };
    match outcome {
        Outcome::AlreadyRunning => {
            info!("subc daemon already running");
            Ok(())
        }
        Outcome::Bound(bound) => {
            #[cfg(target_os = "linux")]
            let cgroup_placement = prepare_cgroup_placement(&cgroup_placement_config);
            #[cfg(not(target_os = "linux"))]
            let _ = cgroup_placement_config;
            serve_bound_daemon(
                bound,
                daemon_start_clock,
                forwarding,
                configured_modules,
                configuration_unavailable,
                storage_config,
                admission_facts,
                scope_authority_owners,
                flow_scope_authority_owners,
                federated_scope_owner,
                privileged_operator_prompt,
                activity_config,
                daemon_config_path,
                opened_store,
                configured_port,
                route_bind_relay_default_ms,
                reserved_capabilities,
                watchdog_config,
                capture_logs_dir,
                terminal_journal_path,
                privacy_trampoline,
                updates_ck,
                #[cfg(feature = "key-list")]
                key_list_source,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                upgrade,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                resume,
                #[cfg(all(test, feature = "test-support"))]
                test_control,
                #[cfg(feature = "test-support")]
                shutdown_intent_window,
                #[cfg(feature = "test-support")]
                test_operator_app_harness,
                #[cfg(target_os = "linux")]
                cgroup_placement,
            )
            .await
        }
    }
}

// Keep authority selection before binding listeners or constructing control
// authorization. Recovery must remain reachable even with invalid live files.
fn load_bootstrap_authority(
    config: BootstrapConfig,
    mut store: Option<&mut crate::config_store::ConfigStore>,
) -> Result<BootstrapConfig, BootstrapError> {
    let status = store.as_mut().map(|store| store.status());
    let store_state = status.as_ref().map(|status| status.state);
    let recovery = matches!(
        store_state,
        Some(
            crate::config_store::StoreState::StoreUnverified
                | crate::config_store::StoreState::StoreMissing
        )
    );
    let in_recovery = || BootstrapConfig {
        configuration_unavailable: true,
        ..BootstrapConfig::with_optional_port(&config.connection_file_path, None)
    };
    let authority = if recovery {
        let reason = status.map(|status| status.warnings.join("; "));
        tracing::error!(
            reason = reason.unwrap_or_default(),
            "the approved settings can't be verified; starting without modules"
        );
        in_recovery()
    } else if store_state == Some(crate::config_store::StoreState::Stamped) {
        let store = store.expect("stamped store was just checked");
        match stamped_authority(&config.connection_file_path, store) {
            Ok(authority) => authority,
            Err(reason) => {
                // A stamped daemon never falls back to files, and exiting would
                // leave the operator no way to reach recovery.
                tracing::error!(%reason, "approved configuration unusable; starting in recovery");
                store.enter_recovery(&reason);
                in_recovery()
            }
        }
    } else if config.defer_file_load {
        BootstrapConfig::from_env_with_daemon_config_path(
            config
                .daemon_config_path
                .as_ref()
                .expect("binary config path"),
        )?
    } else {
        return Ok(config);
    };
    // Only installation paths and explicit binary arguments override authority.
    // New file-derived fields are inherited whole from the selected authority.
    Ok(BootstrapConfig {
        connection_file_path: config.connection_file_path,
        connection_file_source: config.connection_file_source,
        daemon_ver: config.daemon_ver,
        daemon_config_path: config.daemon_config_path,
        config_store_root: config.config_store_root,
        defer_file_load: config.defer_file_load,
        operator_queue_wait: config.operator_queue_wait,
        operator_timeout: config.operator_timeout,
        operator_stuck_grace: config.operator_stuck_grace,
        watchdog_config: config.watchdog_config,
        cgroup_placement: config.cgroup_placement,
        capture_logs_dir: config.capture_logs_dir,
        terminal_journal_path: config.terminal_journal_path,
        machine_id_path: config.machine_id_path,
        #[cfg(feature = "test-support")]
        test_system_id: config.test_system_id,
        local_listener: config.local_listener,
        live_children_path: config.live_children_path,
        privacy_trampoline: config.privacy_trampoline,
        prompt_words: config.prompt_words,
        #[cfg(feature = "key-list")]
        key_list_source: config.key_list_source,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        upgrade_binary: config.upgrade_binary,
        #[cfg(feature = "test-support")]
        shutdown_intent_window: config.shutdown_intent_window,
        #[cfg(feature = "test-support")]
        operator_script: config.operator_script,
        #[cfg(feature = "test-support")]
        operator_events: config.operator_events,
        #[cfg(feature = "test-support")]
        test_operator_app_harness: config.test_operator_app_harness,
        #[cfg(all(test, windows))]
        profile_override: config.profile_override,
        #[cfg(all(test, feature = "test-support"))]
        test_store_factory: config.test_store_factory,
        #[cfg(all(test, feature = "test-support"))]
        test_control: config.test_control,
        #[cfg(all(test, feature = "test-support"))]
        test_listener_bind: config.test_listener_bind,
        #[cfg(all(test, unix))]
        test_updates_ck: config.test_updates_ck,
        ..authority
    })
}

/// Authority from the approved daemon generation the store selects for this
/// start. Every failure is a reason to enter recovery, never to exit.
fn stamped_authority(
    connection_file_path: &Path,
    store: &mut crate::config_store::ConfigStore,
) -> Result<BootstrapConfig, String> {
    let generation = store
        .select_boot_generation()
        .map_err(|error| error.to_string())?;
    let body = store.body().map_err(|error| error.to_string())?;
    let layer = body
        .generations
        .get(&generation)
        .and_then(|entry| entry.delivery.as_ref())
        .and_then(|delivery| delivery.daemon.as_ref())
        .ok_or("approved daemon snapshot is absent")?;
    let bytes = layer
        .bytes
        .as_deref()
        .ok_or("approved daemon bytes are absent")?;
    let path = layer
        .path
        .as_deref()
        .ok_or("approved daemon path is absent")?;
    let doc = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
    let (daemon, activity) = daemon_config::parse_with_activity(doc, Path::new(path))
        .map_err(|error| format!("approved daemon configuration is invalid: {error}"))?;
    let port = daemon.port;
    Ok(
        BootstrapConfig::with_optional_port(connection_file_path, port)
            .with_parsed_daemon_config(Some(daemon), activity)
            .with_daemon_config_source(PathBuf::from(path), port),
    )
}

#[cfg(target_os = "linux")]
fn prepare_cgroup_placement(config: &CgroupPlacementConfig) -> Option<subc_cgroup::Placement> {
    let result = match config {
        CgroupPlacementConfig::Disabled => return None,
        CgroupPlacementConfig::Current => subc_cgroup::prepare_current(),
        CgroupPlacementConfig::Root(root) => subc_cgroup::prepare_at(root),
    };

    match result {
        Ok(Some(placement)) => Some(placement),
        Ok(None) => {
            warn!(
                placement = ?config,
                "module cgroup placement is disabled: configured cgroup root is not delegated"
            );
            None
        }
        Err(error) => {
            warn!(
                placement = ?config,
                error = %error,
                "module cgroup placement is disabled by an unexpected cgroup probe error"
            );
            None
        }
    }
}

/// Target soft limit for open file descriptors, applied to the daemon before any
/// module is spawned so children inherit it. Multi-root modules (one process
/// aggregating every project root's sqlite stores, index caches, watchers, and
/// LSP pipes) trivially exceed the macOS default soft limit of 256; a launchd
/// user agent does not pass login-shell ulimits through, so the raise must
/// happen in-process.
#[cfg(unix)]
const NOFILE_TARGET: u64 = 65536;

/// Raise RLIMIT_NOFILE to `NOFILE_TARGET` (clamped to the hard limit).
/// Best-effort: failure is logged and never fatal, since the daemon can run
/// under the inherited limit — modules with few roots just have less headroom.
#[cfg(unix)]
fn raise_nofile_limit() {
    #[cfg(target_os = "macos")]
    let ceiling = subc_os::child_spawn::output(
        std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.maxfilesperproc"]),
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .and_then(|value| value.trim().parse::<u64>().ok())
    .filter(|value| *value > 0);
    #[cfg(not(target_os = "macos"))]
    let ceiling = None;
    raise_nofile_limit_with_ceiling(ceiling);
}

#[cfg(unix)]
fn raise_nofile_limit_with_ceiling(kernel_ceiling: Option<u64>) {
    match rlimit::Resource::NOFILE.get() {
        Ok((soft, hard)) => {
            // On XNU an infinite hard limit does not remove the separate
            // per-process kernel ceiling. Exceeding it makes setrlimit fail
            // without raising the inherited (often 256) soft limit at all.
            let target = NOFILE_TARGET
                .min(hard)
                .min(kernel_ceiling.unwrap_or(u64::MAX));
            if soft >= target {
                return;
            }
            match rlimit::Resource::NOFILE.set(target, hard) {
                Ok(()) => info!(
                    previous_soft = soft,
                    new_soft = target,
                    hard,
                    "raised open-file soft limit for daemon and module children"
                ),
                Err(err) => warn!(
                    soft,
                    hard,
                    error = %err,
                    "could not raise open-file soft limit; multi-root modules may exhaust descriptors"
                ),
            }
        }
        Err(err) => warn!(error = %err, "could not read open-file limit"),
    }
}

/// CRT stdio-stream target on Windows (the `_setmaxstdio` maximum). Win32
/// HANDLEs — what Rust `File`, tokio sockets, and SQLite's Win32 VFS actually
/// consume — have a per-process quota in the millions and need no raise; the
/// C-runtime stream table (default 512) is the only low ceiling, and it is
/// per-process rather than inherited, so supervised modules linking the CRT
/// must raise their own. Raising it here covers the daemon itself.
#[cfg(windows)]
fn raise_nofile_limit() {
    const MAXSTDIO_TARGET: u32 = 8192;
    let current = rlimit::getmaxstdio();
    if current >= MAXSTDIO_TARGET {
        return;
    }
    match rlimit::setmaxstdio(MAXSTDIO_TARGET) {
        Ok(new_max) => info!(
            previous = current,
            new_max, "raised CRT stdio-stream limit for daemon"
        ),
        Err(err) => warn!(
            current,
            error = %err,
            "could not raise CRT stdio-stream limit"
        ),
    }
}

#[cfg(not(any(unix, windows)))]
fn raise_nofile_limit() {}

pub async fn run_with_daemon_config_path(
    config: BootstrapConfig,
    daemon_config_path: impl AsRef<Path>,
) -> Result<(), BootstrapError> {
    run_with_config(config.with_daemon_config_path(daemon_config_path)?).await
}

#[allow(clippy::too_many_arguments)]
async fn serve_bound_daemon(
    mut bound: BoundDaemon,
    daemon_start_clock: crate::clock::StartClock,
    forwarding: Arc<ForwardingTable>,
    configured_modules: Vec<ConfiguredModule>,
    configuration_unavailable: bool,
    storage_config: Option<daemon_config::StorageConfig>,
    admission_facts: AdmissionFactsConfig,
    scope_authority_owners: Vec<String>,
    flow_scope_authority_owners: Vec<String>,
    federated_scope_owner: String,
    privileged_operator_prompt: daemon_config::PrivilegedOperatorPrompt,
    activity_config: daemon_config::ActivityConfig,
    daemon_config_path: Option<PathBuf>,
    opened_store: Option<(
        crate::config_store::ConfigStore,
        crate::config_store::StoreWriterLock,
    )>,
    configured_port: Option<u16>,
    route_bind_relay_default_ms: Option<u64>,
    reserved_capabilities: BTreeMap<String, String>,
    watchdog_config: DaemonSelfWatchdogConfig,
    capture_logs_dir: Option<PathBuf>,
    terminal_journal_path: Option<PathBuf>,
    privacy_trampoline: Option<PathBuf>,
    updates_ck: Vec<PathBuf>,
    #[cfg(feature = "key-list")] key_list_source: Option<Arc<dyn KeyListSource>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))] upgrade: Option<UpgradeStartup>,
    #[cfg(any(target_os = "linux", target_os = "macos"))] resume: Option<resume::Resume>,
    #[cfg(all(test, feature = "test-support"))] test_control: Option<
        fn(ControlHandler) -> ControlHandler,
    >,
    #[cfg(feature = "test-support")] shutdown_intent_window: Duration,
    #[cfg(feature = "test-support")] test_operator_app_harness: Option<Arc<str>>,
    #[cfg(target_os = "linux")] cgroup_placement: Option<subc_cgroup::Placement>,
) -> Result<(), BootstrapError> {
    let _stall_witness = crate::stall_witness::Witness::start_if_daemon_logging();
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(BootstrapError::Signal)?;
    // Windows has no SIGTERM. Ctrl-C is a different event, not an equivalent
    // service-stop contract, so this shutdown handler is intentionally Unix-only.
    raise_nofile_limit();
    #[cfg(windows)]
    if let Err(error) = subc_jobobject::ensure_root_job() {
        // Keep the control plane available. The root-job API caches setup
        // failures, so later module spawns refuse instead of running unprotected.
        warn!(%error, "module launches disabled: Windows root job setup failed");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let resuming = resume.is_some();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let resuming = false;
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    let local_listener_gate = upgrade
        .as_ref()
        .filter(|startup| resuming && startup.hooks.pause_local_listener)
        .map(|_| {
            bound
                .connection_file_path
                .with_file_name("resume-local-listener.test.sock")
        });
    info!(
        connection_file = %bound.connection_file_path.display(),
        connection_file_source = %bound.connection_file_source,
        connection_file_source_reason = bound.connection_file_source.reason(),
        endpoints = ?bound.connection_info.endpoints,
        configured_modules = configured_modules.len(),
        machine_id = bound.machine_id.as_ref().map(|id| id.as_str()).unwrap_or("none"),
        "{}",
        if resuming { "subc daemon resuming" } else { "subc daemon starting" }
    );

    // Before anything can spawn a module (the configured modules below, or a
    // client's start request once the listeners are served): a previous daemon
    // that died without its shutdown stop may have left children running, and
    // a fresh copy beside one would fight it for its port and stores. The
    // record is not a running daemon's because this daemon holds the lock on
    // the run directory the record lives in, and a running daemon holds that
    // lock for its whole life. (Claiming the singleton is not enough: it is
    // keyed on the connection file, which can live in a different runtime
    // directory from the run directory.) An in-flight record write keeps the
    // lock even if shutdown reaches its deadline and this function returns.
    let run_dir_lock = bound.run_dir_lock.take();
    let updates = crate::updates::Updates::new(
        updates_ck,
        run_dir_lock
            .as_ref()
            .and_then(|owner| owner.live_children_record().parent())
            .map(Path::to_path_buf),
        crate::clock::wall_now_ms,
    );
    if let Some(install) = crate::waiting_app::install_root() {
        updates.read_app_records_in(install);
    }
    let mut publication_lock = bound.publication_lock.take();
    let machine_copy = bound.machine_copy.take();
    let machine_startup = match machine_copy.as_ref() {
        Some(copy) => Some(copy.operation.lock().await),
        None => None,
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let machine_held = machine_copy
        .as_ref()
        .is_some_and(|copy| copy.hold().is_some());
    // Before anything in this image writes the record.
    if let Some(owner) = &run_dir_lock {
        crate::live_children::remove_leftover_temporaries(owner);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let adoption = resume
        .map(|resume| {
            if bound.local_listener.is_none() {
                return Err(BootstrapError::Resume(io::Error::other(
                    "resume requires a local listener",
                )));
            }
            let mut plan = resume.reconcile(
                run_dir_lock.as_ref().expect("resume holds the run lock"),
                #[cfg(target_os = "linux")]
                cgroup_placement.as_ref(),
            )?;
            if machine_held {
                plan.leave_carried_children_for_the_sweep();
            }
            Ok(plan)
        })
        .transpose()?;
    let no_protected = crate::live_children::AdoptedPids::none();
    // A cold boot can follow a resume that adopted carried children and then
    // failed before publishing. Its record names those children so they are
    // held, not ended, while they notice the refused resume and exit.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let cold_hold = match (&adoption, &run_dir_lock) {
        (None, Some(owner)) if !machine_held => crate::resume_tombstone::ColdHold::load(owner),
        _ => None,
    };
    // A resumed image removes the attempt's record once it has published.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let resumed_tombstone = match (&adoption, &run_dir_lock) {
        (Some(_), Some(owner)) => Some(crate::resume_tombstone::path_beside(
            owner.live_children_record(),
        )),
        _ => None,
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let cold_protected = cold_hold
        .as_ref()
        .map(crate::resume_tombstone::ColdHold::protected);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let protected = match (&adoption, &cold_protected) {
        (Some(adoption), _) => &adoption.protected,
        (None, Some(held)) => held,
        (None, None) => &no_protected,
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let protected = &no_protected;
    if let Some(owner) = &run_dir_lock {
        #[cfg(target_os = "linux")]
        crate::live_children::sweep_orphans_with_placement(
            owner,
            protected,
            crate::live_children::SweepBounds::default(),
            cgroup_placement.as_ref(),
        )
        .await;
        #[cfg(not(target_os = "linux"))]
        crate::live_children::sweep_orphans(
            owner,
            protected,
            crate::live_children::SweepBounds::default(),
        )
        .await;
    }

    let registry = Arc::new(Registry::default());
    // In recovery the module list is empty because the approved configuration
    // can't be read, so the catalog stays incomplete until it can.
    if !configuration_unavailable {
        registry.catalog_configured(
            configured_modules
                .iter()
                .map(|module| (module.module_id.clone(), module.protocol, module.enabled)),
        );
    }
    let process_liveness = Arc::new(SupervisorProcessLiveness::new());
    let mut supervisor_handle = SupervisorHandle::new();
    supervisor_handle.machine_copy = machine_copy.clone();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(adoption) = &adoption {
        adoption.begin_report(&supervisor_handle);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(hold) = &cold_hold {
        hold.log_start();
        supervisor_handle.record_unfinished_resume(hold.report());
    }
    let _host_health_task = AbortOnDrop::new(supervisor_handle.spawn_host_health_monitor());
    let (disk_status, disk_monitor_task) =
        crate::disk_monitor::spawn(daemon_config::default_data_home().join("cortexkit"));
    let _disk_monitor_task = AbortOnDrop::new(disk_monitor_task);
    #[cfg(target_os = "linux")]
    let _free_memory_task = AbortOnDrop::new(tokio::spawn(crate::memory_peak::give_back()));
    #[cfg(feature = "test-support")]
    supervisor_handle.set_shutdown_intent_window(shutdown_intent_window);
    let connected_clients = ConnectedClients::new();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let store_writer = opened_store.as_ref().and_then(|(_, lock)| {
        crate::control::upgrade_in_place::witness(
            crate::supervise::handover::LockRole::StoreWriter,
            lock.file(),
        )
        .ok()
    });
    let daemon_incarnation = format!(
        "{:032x}",
        u128::from_be_bytes(bound.connection_info.daemon_id)
    );
    let config_runtime = if let Some((store, writer_lock)) = opened_store {
        let path = daemon_config_path.clone().ok_or_else(|| {
            BootstrapError::ConfigStore(
                "an explicit daemon config path is required with a config store".into(),
            )
        })?;
        let config_home = daemon_config::default_config_home();
        let incarnation = daemon_incarnation.clone();
        let projects = Arc::new(
            crate::config_gate::project_registry::EntorhinalProjectRegistry::new(
                registry.clone(),
                forwarding.clone(),
            ),
        );
        Some(Arc::new(
            tokio::task::spawn_blocking(move || {
                crate::config_gate::runtime::RuntimeOwner::new(
                    incarnation,
                    store,
                    crate::config_gate::capture::ConfigCapturer {
                        fleet: Default::default(),
                        daemon_path: path,
                        config_home,
                        projects,
                    },
                )
                .with_installation(crate::config_gate::standard::Installation::of_this_user())
                .with_settings_recovery_data(daemon_config::default_data_home().join("cortexkit"))
                .enable_project_settings()
                .retain_writer_lock(writer_lock)
                .map_err(io::Error::other)
            })
            .await
            .map_err(|e| BootstrapError::ConfigStore(e.to_string()))?
            .map_err(|e| BootstrapError::ConfigStore(e.to_string()))?,
        ))
    } else {
        None
    };
    let _config_plan_sweep = config_runtime.as_ref().map(|runtime| {
        let runtime = Arc::downgrade(runtime);
        AbortOnDrop::new(tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(crate::config_gate::runtime::PLAN_SWEEP_INTERVAL);
            loop {
                interval.tick().await;
                let Some(runtime) = runtime.upgrade() else {
                    break;
                };
                match tokio::task::spawn_blocking(move || runtime.sweep_expired()).await {
                    Ok(Ok(())) => {}
                    result => tracing::warn!(?result, "configuration plan expiry sweep failed"),
                }
            }
        }))
    });
    let supervisor = Supervisor::new(Arc::clone(&registry), RestartPolicy::default())
        .with_process_liveness(process_liveness.clone())
        .with_forwarding(Arc::clone(&forwarding))
        .with_handle(supervisor_handle.clone())
        .with_connection_file_path(bound.connection_file_path.clone())
        .with_daemon_incarnation(daemon_incarnation.clone());
    let supervisor = match &config_runtime {
        Some(owner) => supervisor.with_config_runtime(owner.clone()),
        None => supervisor,
    };
    let supervisor = match privacy_trampoline {
        Some(path) => supervisor.with_privacy_trampoline(path),
        None => supervisor,
    };
    // ABSENT MEANS NO CAPTURE AND NO JOURNAL, NOT "THE REAL RUN DIRECTORY", and
    // the difference is a production-corruption hazard rather than a preference.
    // Both fields below follow the same rule: `None` for `capture_logs_dir`
    // means supervised output is not captured, and `None` for
    // `terminal_journal_path` means terminal history lives only in each
    // module's in-memory ring (`supervisor.terminals` still answers, with the
    // journal counters at zero).
    //
    // The terminal journal used to fall back to
    // `daemon_run_dir().join("terminals.jsonl")`, so an in-process test daemon
    // appended its fixture exits to the operator's journal, where they then
    // appeared in `ck module terminals`.
    //
    // The capture line used to be `unwrap_or_else(|| daemon_run_dir().join("logs"))`,
    // so ANY caller that did not set the field captured supervised children into
    // the operator's live `~/.local/share/cortexkit/run/logs/`. That is twelve
    // sibling repos whose integration tests boot an in-process daemon through
    // `run_with_config` -- none of which asked for it, and none of which can see
    // it from their side.
    //
    // Harmless while fixture module ids are fixture-shaped: this host carries 20
    // zero-byte files from subc's own tests (good-aft, missing-aft,
    // preview-consumer...). THE HAZARD IS A COLLISION. A fixture named "broca"
    // or "aft" appends to a PRODUCTION capture file that operators read
    // forensically and that placement gates count lines in -- with no residue to
    // notice, because the file legitimately exists and legitimately grows.
    //
    // Found by BROCA (2026-09-19) from the other side: their rigs spawn the
    // SHIPPED ck-subc and set XDG_CONFIG_HOME + XDG_RUNTIME_DIR but not
    // XDG_DATA_HOME, so every local rig run supervised a module named "broca"
    // and captured it into production's broca.stderr.log -- the same file I
    // count seal lines in before and after placing their binaries.
    //
    // The supervisor already treats `None` as no-capture and no-journal, so
    // this only removes invented defaults. The binary keeps capturing and
    // journaling via `BootstrapConfig::from_env_for_daemon_binary`.

    // Keep both ledgers in the explicitly selected run directory. An embedded
    // daemon without a journal path must not write to the operator's live ledger.
    let activity_run_dir = terminal_journal_path
        .as_ref()
        .and_then(|path| path.parent())
        .map(Path::to_path_buf);
    if let Some(run_dir) = &activity_run_dir {
        let (records, writer) =
            crate::catalog_manifest_store::open(run_dir.join("catalog-manifests.json")).await;
        if let Err(error) = registry.set_catalog_store(
            records,
            writer,
            configured_modules
                .iter()
                .map(|module| (module.module_id.clone(), module.protocol)),
        ) {
            warn!(%error, "could not initialize catalog manifests");
        }
    }
    let supervisor = match terminal_journal_path {
        Some(path) => supervisor.with_terminal_journal(path, daemon_incarnation.clone()),
        None => supervisor,
    };
    let supervisor = match capture_logs_dir {
        Some(dir) => supervisor.with_capture_logs_dir(dir),
        None => supervisor,
    };
    let supervisor = match &run_dir_lock {
        Some(owner) => supervisor.with_owned_live_children_record(owner, protected),
        None => supervisor,
    };
    #[cfg(target_os = "linux")]
    let supervisor = supervisor.with_cgroup_placement(cgroup_placement);
    // The hold settles its rows through the roster seeded just above, so the
    // module actors see each release as their previous instance going away.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _cold_hold_task = cold_hold.map(|hold| {
        AbortOnDrop::new(tokio::spawn(hold.run(
            supervisor.roster(),
            crate::live_children::SweepBounds::default(),
        )))
    });
    #[cfg(target_os = "linux")]
    // Discover probe fences under the trusted placement before publishing
    // a listener or registering any configured module with the supervisor.
    supervisor
        .recover_catalog_probes()
        .await
        .map_err(BootstrapError::ManifestProbeRecovery)?;
    // Collect per-module route.bind relay overrides BEFORE handing the
    // `configured_modules` vector to the supervisor (which only needs each
    // module's `drain_timeout_ms`). Each entry was filled in by parse-time
    // resolution (per-module > daemon-wide > absent), so modules with no
    // override are absent from this map and the daemon-wide default applies.
    let route_bind_relay_timeouts = configured_modules
        .iter()
        .filter_map(|module| {
            module
                .route_bind_relay_timeout_ms
                .map(|ms| (module.module_id.clone(), Duration::from_millis(ms)))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    #[cfg(windows)]
    let app_launch_storage = storage_config.clone();
    let mut control = ControlHandler::with_forwarding(Arc::clone(&registry), forwarding)
        .with_daemon_version(bound.connection_info.daemon_ver.clone())
        .with_updates(Arc::clone(&updates))
        .with_process_liveness(process_liveness)
        .with_supervisor(supervisor_handle.clone())
        // The same flag `begin_daemon_shutdown` sets below, so requirement
        // changes while modules exit during the shutdown log at INFO.
        .with_daemon_shutdown_flag(supervisor.daemon_shutdown_flag())
        .with_connected_clients(connected_clients.clone())
        .with_disk_status(disk_status)
        .with_local_endpoint_unavailable(bound.local_endpoint_unavailable.clone())
        .with_storage_config(storage_config)
        .with_machine_id(bound.machine_id.clone())
        .with_admission_facts_config(admission_facts.carrier_module_id, admission_facts.targets)
        .with_scope_authority_owners(scope_authority_owners)
        .with_flow_scope_authority_owners(flow_scope_authority_owners)
        .with_federated_scope_owner(federated_scope_owner)
        .with_privileged_operator_prompt(privileged_operator_prompt)
        .with_route_bind_relay_timeouts(route_bind_relay_timeouts)
        .with_daemon_provenance(
            bound.connection_info.pid,
            daemon_start_clock.started_at_ms(),
            std::env::current_exe().ok(),
            normalized_build_provenance(env!("SUBC_BUILD_GIT_SHA")),
            normalized_build_provenance(env!("SUBC_BUILD_LOCK_DIGEST")),
        )
        .with_daemon_start_clock(daemon_start_clock)
        .with_capability_config(
            configured_modules
                .iter()
                .map(|module| (module.module_id.clone(), module.enabled)),
            reserved_capabilities,
        );
    #[cfg(feature = "key-list")]
    {
        control.key_list_source = key_list_source;
    }
    #[cfg(windows)]
    {
        let config = daemon_config_path.clone();
        let pending = tokio::task::spawn_blocking(move || {
            crate::control::module_app_launch::PendingLaunches::at_startup(
                app_launch_storage.as_ref(),
                config.as_deref(),
            )
        })
        .await;
        match pending {
            Ok(Ok(manager)) => control.pending_app_launches = Some(Arc::new(manager)),
            Ok(Err(error)) => {
                warn!(%error, "app launches disabled: pending record could not be opened")
            }
            Err(error) => warn!(%error, "app launches disabled: startup sweep failed"),
        }
    }
    if let Some(run_dir) = activity_run_dir {
        control =
            control.with_activity_ledger_config(&run_dir, daemon_incarnation, activity_config);
    }
    let daemon_ready_runtime = config_runtime.clone();
    if let Some(runtime) = config_runtime {
        control = control.with_explicit_config_store(runtime);
    }
    #[cfg(feature = "test-support")]
    if config_test_seam::enabled() {
        control = control.with_config_os_prompt_policy_for_tests();
    }
    #[cfg(feature = "test-support")]
    if let Some(harness) = test_operator_app_harness {
        warn!(%harness, "test operator-app route stamp active");
        control.test_operator_app_harness = Some(harness);
    }
    if let Some(ms) = route_bind_relay_default_ms {
        // A daemon-wide config value overrides the built-in default; a
        // `None` here leaves the ControlHandler's 12s default in place.
        control = control.with_route_bind_relay_timeout(Duration::from_millis(ms));
    }
    if configuration_unavailable {
        control = control.with_start_in_recovery();
    }
    if let Some(config_path) = daemon_config_path {
        control = control.with_supervisor_rescan(supervisor.clone(), config_path, configured_port);
        control = control.with_supervisor_rescan_entries(&configured_modules);
    }
    #[cfg(all(test, feature = "test-support"))]
    let control = if let Some(adapt) = test_control {
        // A test hook is not a substitute for the executable-name guard.
        let executable =
            std::env::current_exe().map_err(|e| BootstrapError::ConfigStore(e.to_string()))?;
        if !executable
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("ckdev-"))
        {
            return Err(BootstrapError::ConfigStore(
                "test control requires a ckdev executable".into(),
            ));
        }
        adapt(control)
    } else {
        control
    };
    let tcp_listeners: Vec<_> = bound.listeners.into_iter().map(Arc::new).collect();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (control, upgrade_runtime, _run_dir_lock) = match (upgrade, run_dir_lock) {
        (Some(startup), Some(run_dir)) if bound.local_listener.is_some() => {
            let mut control = control;
            let runtime = Arc::new(
                crate::control::upgrade_in_place::Runtime::new(
                    startup.boot,
                    startup.required,
                    run_dir,
                    store_writer,
                    supervisor.retained_children(),
                    startup.hooks,
                )
                .with_listeners(&tcp_listeners)
                .with_releases(crate::control::upgrade_in_place::Releases::new(
                    control.newest_release_list(),
                    startup.release_chain,
                )),
            );
            control.upgrade = Some(runtime.clone());
            (control, Some(runtime), None)
        }
        (_, run_dir_lock) => (control, None, run_dir_lock),
    };
    let control = Arc::new(control);
    let _observed_health_task = AbortOnDrop::new(control.spawn_observed_health_monitor());
    let router = Arc::new(Router::with_control_handler(Arc::clone(&control)));
    let auth = ServerAuth::new(
        bound.connection_info.key.clone(),
        bound.connection_info.daemon_id,
        bound.connection_info.daemon_ver.clone(),
    )
    .with_connected_clients(connected_clients);

    // Discovery must expose every accepted configured module, including disabled
    // ones. Registration creates status handles but neither starts monitors
    // nor launches processes: children need the published file for `--subc`.
    let mut registered_modules = Vec::with_capacity(configured_modules.len());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut registered_cohort = BTreeMap::new();
    for configured in configured_modules {
        let enabled = configured.enabled;
        let health = configured.health.clone();
        let module_id = configured.module_id.clone();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let cohort_enabled = adoption
            .as_ref()
            .and_then(|plan| plan.enabled(&module_id, enabled));
        let registered = match supervisor.register_configured_with_health(
            configured.module_spec(),
            enabled,
            health.clone(),
            configured.drain_timeout_ms,
            configured.restart,
            configured.register_timeout,
        ) {
            Ok(registered) => registered,
            Err(err) => {
                error!(module_id = %module_id, error = %err, "failed to supervise configured module; continuing daemon startup");
                continue;
            }
        };
        // A relaxed threshold can silently outlive the temporary allowance
        // that required it, so report the extra tolerance on every boot.
        let default_threshold = HealthConfig::default().failure_threshold;
        if enabled && health.failure_threshold > default_threshold {
            warn!(
                module_id = %module_id,
                failure_threshold = health.failure_threshold,
                default_threshold,
                tolerance_secs = health.cadence.as_secs() * u64::from(health.failure_threshold),
                "health failure threshold is relaxed above the default; a wedged module stays unflagged for longer"
            );
        }
        info!(module_id = %module_id, enabled, "configured module registered");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(effective) = cohort_enabled {
            registered_cohort.insert(module_id, (registered, effective));
            continue;
        }
        registered_modules.push(registered);
    }
    control.refresh_capability_requirements();

    let publish = |lock| {
        publish_connection_file(
            &bound.connection_file_path,
            #[cfg(windows)]
            bound.connection_file_copy.as_deref(),
            &bound.connection_info,
            bound.local_endpoint.as_ref(),
            lock,
        )
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let preparations = adoption
        .as_ref()
        .map(|plan| plan.stage_preparations(&supervisor_handle, &registered_cohort))
        .unwrap_or_default();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (resumed_listener, local_ready) = adoption
        .as_ref()
        .map(|plan| {
            let (ready, wait) = tokio::sync::oneshot::channel();
            (Some((plan.monotonic_ns, ready)), Some(wait))
        })
        .unwrap_or_default();

    // The local endpoint is served beside TCP and answers the same handshake.
    // Only a carried child with a valid resume HELLO can register on it.
    let local_serve_task = bound.local_listener.map(|listener| {
        let router = router.clone();
        let auth = auth.clone();
        AbortOnDrop::new(tokio::spawn(async move {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some((sample, ready)) = resumed_listener {
                #[cfg(feature = "test-support")]
                if let Some(path) = local_listener_gate {
                    if let Err(error) =
                        crate::control::upgrade_in_place::wait_at_gate(&path, 1).await
                    {
                        warn!(%error, "could not wait at the resume local listener test gate");
                    }
                }
                return crate::server::serve_resumed_local_listener(
                    listener,
                    router,
                    auth,
                    move || {
                        resume::log_accept(sample);
                        let _ = ready.send(());
                    },
                )
                .await;
            }
            serve_local_listener(listener, router, auth).await
        }))
    });
    let mut serve_task = AbortOnDrop::new(tokio::spawn(serve_shared_listeners(
        tcp_listeners,
        router,
        auth,
    )));
    // The connection file promises clients can authenticate immediately, even
    // while individual modules are still preparing to resume.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let resume_deadline = adoption
        .as_ref()
        .map(|plan| tokio::time::Instant::from_std(plan.deadline()));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let resume_deadline: Option<tokio::time::Instant> = None;
    match resume_deadline {
        // A resumed image has already adopted carried children, and every
        // client the old image disconnected may be reconnecting to the
        // inherited TCP listener at this moment. One failed probe must not
        // end the resume (and with it those children): first wait for the
        // local socket's accept loop, which carried children reconnect to,
        // then retry the TCP probe until the children's reconnect deadline.
        Some(deadline) => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(ready) = local_ready {
                match tokio::time::timeout_at(deadline, ready).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        warn!("the resumed local listener stopped before it started accepting");
                        return Err(BootstrapError::StartupNotServing);
                    }
                    Err(_) => {
                        warn!("the resumed local listener did not start accepting before the resume deadline");
                        return Err(BootstrapError::StartupNotServing);
                    }
                }
            }
            retry_until_serving(deadline, || verify_serving(&bound.connection_info)).await?;
        }
        None => verify_serving(&bound.connection_info).await?,
    }
    let (published, lock) = publish(publication_lock.take()).await;
    published?;
    publication_lock = lock.flatten();
    // Published: from here a failure is this daemon's own, and a cold boot
    // after it must not hold the children it has now taken over.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(path) = &resumed_tombstone {
        crate::resume_tombstone::remove(path);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let planned = if let Some(adoption) = adoption {
        if let Some(runtime) = &upgrade_runtime {
            if let Some(lock) = publication_lock.take() {
                runtime.retain_publication(lock);
            }
        }
        // A child being adopted may exit during installation and need a
        // replacement. Do not start these preparations before publishing.
        adoption
            .install(&supervisor, registered_cohort, preparations)
            .await?
    } else {
        Vec::new()
    };
    // Serving and discoverable: a daemon booted from a restart intent records
    // readiness, which makes that generation the daemon's active one. Without
    // this record the next start treats the warm-up as failed.
    if let Some(owner) = daemon_ready_runtime {
        if let Err(error) = owner.on_blocking(|owner| owner.record_daemon_ready()).await {
            warn!(%error, "daemon readiness was not recorded in the approved store");
        }
    }
    #[cfg(test)]
    startup_publication_hook::run(&bound.connection_file_path).await;
    let (running_checks, _restore_task) = control.start_checks(bound.connection_file_path.clone());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    drop(publication_lock);
    let _clock_step_task = AbortOnDrop::new(crate::watchdog::spawn_clock_step_monitor());
    let _stalled_cancel_task =
        AbortOnDrop::new(control.forwarding().spawn_stalled_cancel_monitor());
    // Off the startup path: it runs `systemctl`, and only ever logs.
    #[cfg(target_os = "linux")]
    let _kill_mode_check = AbortOnDrop::new(tokio::spawn(
        crate::systemd_kill_mode::warn_if_kill_mode_defeats_ordered_shutdown(),
    ));
    let _watchdog_task = AbortOnDrop::new(
        DaemonSelfWatchdog::new(
            bound.connection_info.clone(),
            bound.connection_file_path.clone(),
        )
        .with_config(watchdog_config)
        .spawn(),
    );

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    for (module, registered, enabled) in planned {
        if let Err(error) = supervisor
            .start_planned_after_upgrade(&module, registered, enabled)
            .await
        {
            error!(module_id = %module, %error, "failed to start a planned upgrade replacement");
        }
    }
    for registered in registered_modules {
        match supervisor
            .start_registered_configured_async(registered, None, true)
            .await
        {
            Ok(module) => {
                info!(module_id = %module.module_id(), "configured module supervised");
            }
            Err(err) => {
                error!(error = %err, "failed to start configured module; continuing daemon startup");
            }
        }
    }
    drop(machine_startup);

    control.refresh_capability_requirements();
    Arc::clone(&control).spawn_capability_deadline_loop();
    Arc::clone(&control).spawn_scope_expiry_loop();
    let _config_delivery_task = control.spawn_config_delivery_worker().map(AbortOnDrop::new);
    let _pending_settings_task = control
        .spawn_pending_settings_worker()
        .map(AbortOnDrop::new);
    let _project_settings_task = control
        .spawn_project_settings_worker()
        .map(AbortOnDrop::new);
    control.spawn_resource_sampler();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(runtime) = &upgrade_runtime {
        if let Some(lock) = publication_lock.take() {
            runtime.retain_publication(lock);
        }
    }

    #[cfg(unix)]
    {
        tokio::select! {
            result = serve_task.join() => {
                if let Some(checks) = running_checks {
                    checks.shutdown().await;
                }
                supervisor.finish_catalog_probes().await;
                let _ = timeout(Duration::from_secs(1), registry.catalog_flush()).await;
                return result.map_err(BootstrapError::ServeJoin)?.map_err(BootstrapError::Serve);
            }
            _ = terminate.recv() => {}
        }
        if let Some(checks) = running_checks {
            checks.shutdown().await;
        }
        // Cancel probes before waiting on any in-place upgrade to unwind: a
        // probing actor holds a background-work lease until its child is gone.
        supervisor.cancel_catalog_probes();
        let second_sigterm = async {
            terminate.recv().await;
            std::time::Instant::now()
        };
        tokio::pin!(second_sigterm);
        let mut escalation_started = None;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(runtime) = &upgrade_runtime {
            tokio::select! {
                biased;
                _ = runtime.shutdown() => {},
                at = second_sigterm.as_mut() => escalation_started = Some(at),
            }
        }
        // First, before the notice, the drain, or any connection close: from
        // here on a module exit is recorded as `daemon_shutdown` and never
        // respawned. Also before allowing a second signal to cut the bounded
        // wait short, so the journal marker is queued first.
        supervisor.begin_daemon_shutdown();
        let stop_accepting_connections = || {
            // Stop the watchdog before closing the listeners so a planned
            // shutdown is not reported as a wedged daemon.
            drop(_watchdog_task);
            // Established connections keep running on their detached tasks.
            drop(serve_task);
            drop(local_serve_task);
        };
        // Keep the drain's start even if a second SIGTERM cancels the future.
        let drain_started = tokio::time::Instant::now();
        if escalation_started.is_some() {
            stop_accepting_connections();
        } else {
            escalation_started = tokio::select! {
            biased;
            at = second_sigterm.as_mut() => {
                info!("second SIGTERM: abandoning daemon shutdown wait");
                Some(at)
            }
            result = supervisor.drain_for_daemon_shutdown(stop_accepting_connections) => {
                if let Err(error) = result {
                    warn!(%error, "daemon shutdown drain failed; exiting anyway");
                }
                None
            }
            };
        }
        // Supervised modules lead their own process groups, so a service
        // manager's kill of this process's group does not reach them. (A
        // systemd unit with KillMode=control-group kills by cgroup instead and
        // does reach them; see `systemd_kill_mode`.) The daemon ends them
        // itself: EOF (or SIGTERM for a protocol none child) first, then
        // signals at each child's own drain deadline.
        let already_escalated = escalation_started.is_some();
        supervisor
            .end_children_for_daemon_shutdown(Some(drain_started), already_escalated, async {
                if already_escalated {
                    std::future::pending::<()>().await;
                } else {
                    escalation_started = Some(second_sigterm.await);
                }
            })
            .await;
        if let Some(at) = escalation_started {
            info!(
                second_sigterm_elapsed_ms = at.elapsed().as_millis() as u64,
                "daemon shutdown wait ended after second SIGTERM"
            );
        }
        let _ = timeout(Duration::from_secs(1), registry.catalog_flush()).await;
        info!("daemon exiting: SIGTERM shutdown complete");
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let served = tokio::select! {
            served = serve_task.join() => Some(served),
            () = supervisor_handle.end_requested() => None,
        };
        if let Some(checks) = running_checks {
            checks.shutdown().await;
        }
        if served.is_none() {
            let stop_accepting_connections = || {
                drop((_watchdog_task, serve_task, local_serve_task));
            };
            supervisor
                .finish_requested_end(stop_accepting_connections)
                .await;
        }
        #[cfg(windows)]
        if let Some(manager) = &control.pending_app_launches {
            let manager = Arc::clone(manager);
            if let Err(error) = tokio::task::spawn_blocking(move || manager.shutdown()).await {
                warn!(%error, "could not reconcile pending apps during graceful shutdown");
            }
        }
        supervisor.finish_catalog_probes().await;
        let _ = timeout(Duration::from_secs(1), registry.catalog_flush()).await;
        let Some(result) = served else {
            info!("daemon exiting: requested shutdown complete");
            return Ok(());
        };
        result
            .map_err(BootstrapError::ServeJoin)?
            .map_err(BootstrapError::Serve)
    }
}

fn normalized_build_provenance(value: &str) -> Option<String> {
    match value.trim() {
        "" | "unavailable" => None,
        value => Some(value.to_string()),
    }
}

/// Find an existing daemon or atomically bind loopback TCP for this daemon.
///
/// The algorithm is intentionally connect-first: an endpoint from the connection
/// file is treated as live only after the TCP+key server-proof authenticates for
/// that file's key and daemon_id. Stale or foreign connection files are reclaimed
/// only while holding the per-user start lock; the TCP port is never the
/// singleton primitive.
pub async fn ensure_singleton(
    connection_file_path: impl AsRef<Path>,
    port: u16,
) -> Result<Outcome, BootstrapError> {
    ensure_singleton_with_config(BootstrapConfig::new(connection_file_path.as_ref(), port)).await
}

pub async fn ensure_singleton_with_config(
    config: BootstrapConfig,
) -> Result<Outcome, BootstrapError> {
    ensure_singleton_inner(config, true).await
}

async fn ensure_singleton_inner(
    config: BootstrapConfig,
    publish: bool,
) -> Result<Outcome, BootstrapError> {
    let Some(lock) = singleton_start_lock(&config).await? else {
        return Ok(Outcome::AlreadyRunning);
    };
    ensure_singleton_with_start_lock(config, publish, lock).await
}

async fn singleton_start_lock(
    config: &BootstrapConfig,
) -> Result<Option<StartLock>, BootstrapError> {
    let path = &config.connection_file_path;
    if stable_peer(path).await? {
        return Ok(None);
    }

    #[cfg(unix)]
    if config.connection_file_source == ConnectionFileSource::DaemonRunDir {
        // The binary prepares the run directory for logging first. Embedded
        // daemons can reach the start lock before anything creates its parent.
        if let Some(parent) = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty() && !p.exists())
        {
            daemon_config::ensure_directory_private(parent).map_err(|source| {
                BootstrapError::StartLockCreate {
                    path: start_lock_path(path),
                    source,
                }
            })?;
        }
    }
    let lock = match StartLock::acquire(path).await {
        Err(BootstrapError::StartLockBusy { .. }) if stable_peer(path).await? => return Ok(None),
        result => result?,
    };

    // Re-probe after acquiring the start lock so a peer that won the race between
    // our first failed probe and the lock acquisition is observed instead of
    // overwritten.
    if stable_peer(path).await? {
        return Ok(None);
    }
    Ok(Some(lock))
}

async fn ensure_singleton_with_start_lock(
    config: BootstrapConfig,
    publish: bool,
    lock: StartLock,
) -> Result<Outcome, BootstrapError> {
    // The held start lock and its peer check only rule out a daemon using this
    // connection file. A daemon started with another runtime directory but
    // the same data home shares the run directory while passing both, so the
    // run directory needs its own owner: refuse at once if a live daemon holds
    // it, before anything below reads or writes run or data-home state.
    let run_dir_lock = config
        .live_children_path
        .as_deref()
        .map(crate::run_dir_lock::RunDirLock::acquire)
        .transpose()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(owner) = &run_dir_lock {
        resume::discard_leftover(owner);
    }
    bind_under_locks(
        config,
        publish,
        lock,
        run_dir_lock,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        None,
    )
    .await
}

async fn bind_under_locks(
    config: BootstrapConfig,
    publish: bool,
    lock: StartLock,
    run_dir_lock: Option<crate::run_dir_lock::RunDirLock>,
    #[cfg(any(target_os = "linux", target_os = "macos"))] inherited_tcp: Option<
        Vec<std::net::TcpListener>,
    >,
) -> Result<Outcome, BootstrapError> {
    #[cfg(windows)]
    let copy_path = windows_connection_copy::resolve(&config);
    let path = config.connection_file_path;
    #[cfg(unix)]
    if config.connection_file_source == ConnectionFileSource::TempDirFallback {
        warn!(
            connection_file = %path.display(),
            reason = config.connection_file_source.reason(),
            "using the system temporary directory for the daemon connection file"
        );
    }
    remove_stale_connection_file_if_present(&path)?;
    #[cfg(windows)]
    let copy_path = windows_connection_copy::reclaim(&path, copy_path).await;

    // Established under the start lock, and under the run-directory lock when
    // there is one, and before binding: a corrupt file stops boot before
    // anything is published, and two daemons racing to start cannot both mint.
    //
    // Minting a new machine id fsyncs its file, so loading or minting runs on
    // tokio's blocking pool. Both locks travel with that work, so neither is
    // released while a mint is in flight.
    let (machine_id, machine_copy, lock, run_dir_lock) = match config.machine_id_path {
        None => (None, None, lock, run_dir_lock),
        Some(machine_id_path) => {
            let task_path = machine_id_path.clone();
            #[cfg(feature = "test-support")]
            let test_system_id = config.test_system_id;
            match run_blocking_holding((lock, run_dir_lock), move || {
                let id = crate::machine_id::load_or_mint(&task_path)?;
                let path = task_path.with_file_name(crate::machine_copy::FILE_NAME);
                #[cfg(feature = "test-support")]
                if let Some(value) = test_system_id {
                    let current = (!value.is_empty()).then_some(value.as_str());
                    return Ok((
                        id.clone(),
                        crate::machine_copy::MachineCopy::load(path, id, Ok(current)),
                    ));
                }
                let detected = subc_os::system_id::current();
                let current = detected
                    .as_ref()
                    .map(|id| id.as_ref().map(subc_os::system_id::SystemId::as_str))
                    .map_err(|error| io::Error::from(error.kind()));
                Ok((
                    id.clone(),
                    crate::machine_copy::MachineCopy::load(path, id, current),
                ))
            })
            .await
            {
                Ok((Ok((id, copy)), (lock, run_dir_lock))) => {
                    (Some(id), Some(Arc::new(copy)), lock, run_dir_lock)
                }
                Ok((Err(error), _locks)) => return Err(BootstrapError::MachineId(error)),
                Err(join_error) => {
                    return Err(BootstrapError::MachineId(
                        crate::machine_id::MachineIdFileError::Write {
                            path: machine_id_path,
                            source: io::Error::other(describe_blocking_task_failure(
                                "loading or minting the machine id",
                                &join_error,
                            )),
                        },
                    ))
                }
            }
        }
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (listeners, endpoints) =
        bind_loopback_or_free_port(config.port, config.port_is_unnamed).await?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (listeners, endpoints) = match inherited_tcp {
        None => bind_loopback_or_free_port(config.port, config.port_is_unnamed).await?,
        Some(inherited) => {
            let mut listeners = Vec::with_capacity(inherited.len());
            let mut endpoints = Vec::with_capacity(inherited.len());
            for listener in inherited {
                let address = listener.local_addr().map_err(BootstrapError::Resume)?;
                listeners.push(TcpListener::from_std(listener).map_err(BootstrapError::Resume)?);
                endpoints.push(Endpoint {
                    host: address.ip().to_string(),
                    port: address.port(),
                });
            }
            (listeners, endpoints)
        }
    };
    // The local endpoint is an addition to the daemon, not a condition for it:
    // a bind failure leaves clients on TCP only, with the connection file naming
    // no local endpoint, and the reason reported by `server.describe`. A daemon
    // that refused to start would take every module down for a feature nothing
    // has to use yet.
    let (local_listener, local_endpoint, local_endpoint_unavailable) =
        if config.local_listener.configured_dir().is_some() {
            match local_listener::bind(&config.local_listener, &path) {
                Ok(local_listener) => {
                    let endpoint = local_listener.endpoint();
                    (Some(local_listener), Some(endpoint), None)
                }
                Err(error) => {
                    let reason = error.to_string();
                    warn!(
                        error = %reason,
                        "the local endpoint is unavailable; serving loopback TCP only"
                    );
                    (None, None, Some(reason))
                }
            }
        } else {
            (None, None, None)
        };
    let connection_info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(PROTOCOL_VERSION),
        endpoints,
        key: generate_key().map_err(BootstrapError::GenerateConnectionFile)?,
        daemon_id: generate_daemon_id().map_err(BootstrapError::GenerateConnectionFile)?,
        pid: process::id(),
        daemon_ver: config.daemon_ver,
    };

    // The low-level binding API historically publishes for callers that serve
    // these listeners themselves. The daemon entry point defers publication
    // until its own authentication server is running.
    let publication_lock = if publish {
        let (published, lock) = publish_connection_file(
            &path,
            #[cfg(windows)]
            copy_path.as_deref(),
            &connection_info,
            local_endpoint.as_ref(),
            lock,
        )
        .await;
        if let Err(error) = published {
            if let Some(local_listener) = local_listener.as_ref() {
                local_listener::release(local_listener);
            }
            drop(listeners);
            return Err(error);
        }
        drop(lock);
        None
    } else {
        Some(lock)
    };

    Ok(Outcome::Bound(BoundDaemon {
        listeners,
        local_listener,
        local_endpoint,
        local_endpoint_unavailable,
        connection_info,
        connection_file_path: path,
        connection_file_source: config.connection_file_source,
        #[cfg(windows)]
        connection_file_copy: copy_path,
        machine_id,
        machine_copy,
        run_dir_lock,
        publication_lock,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Live,
    StaleOrAbsent,
}

async fn stable_peer(path: &Path) -> Result<bool, BootstrapError> {
    if !matches!(probe_existing(path).await?, Probe::Live) {
        return Ok(false);
    }
    // A terminating peer can still authenticate while its listeners drain.
    // Require another proof after a short settling interval before reporting
    // a successful duplicate start. If the peer left, proceed with startup;
    // any remaining bind/ownership conflict is an error, not exit 0 (which
    // would suppress launchd's restart-on-failure policy).
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(matches!(probe_existing(path).await?, Probe::Live))
}

async fn probe_existing(path: &Path) -> Result<Probe, BootstrapError> {
    let info = match connection_file::read(path) {
        Ok(info) => info,
        Err(source) if is_absent_or_stale_connection_file(&source) => {
            return Ok(Probe::StaleOrAbsent)
        }
        Err(source) => {
            return Err(BootstrapError::ConnectionFileRead {
                path: path.to_path_buf(),
                source,
            })
        }
    };

    for endpoint in &info.endpoints {
        if probe_endpoint(&info, endpoint).await.is_ok() {
            return Ok(Probe::Live);
        }
    }

    Ok(Probe::StaleOrAbsent)
}

/// Why one authenticated probe of a daemon endpoint did not succeed. Every
/// variant means the endpoint is not proven live; the variants only exist so
/// a failed readiness check can say which step failed.
#[derive(Debug)]
enum ProbeFailure {
    /// The endpoint's host is not a loopback IP address.
    NotLoopback,
    Connect(io::Error),
    ConnectTimeout,
    Auth(AuthError),
}

impl ProbeFailure {
    /// A short, stable name for the failed step and error, for log fields.
    fn kind(&self) -> String {
        match self {
            Self::NotLoopback => "not_loopback".into(),
            Self::Connect(error) => format!("connect: {:?}", error.kind()),
            Self::ConnectTimeout => "connect: timed out".into(),
            Self::Auth(error) => {
                let variant = match error {
                    AuthError::Io { .. } => "Io",
                    AuthError::Timeout { .. } => "Timeout",
                    AuthError::UnexpectedEof { .. } => "UnexpectedEof",
                    AuthError::MessageTooLarge { .. } => "MessageTooLarge",
                    AuthError::JsonEncode { .. } => "JsonEncode",
                    AuthError::JsonDecode { .. } => "JsonDecode",
                    AuthError::Random(_) => "Random",
                    AuthError::KeyTooShort { .. } => "KeyTooShort",
                    AuthError::InvalidServerProof => "InvalidServerProof",
                    AuthError::DaemonIdMismatch => "DaemonIdMismatch",
                    AuthError::InvalidClientAuth => "InvalidClientAuth",
                };
                format!("auth: {variant}")
            }
        }
    }
}

async fn probe_endpoint(info: &ConnectionInfo, endpoint: &Endpoint) -> Result<(), ProbeFailure> {
    let Ok(ip) = endpoint.host.parse::<IpAddr>() else {
        return Err(ProbeFailure::NotLoopback);
    };
    if !ip.is_loopback() {
        return Err(ProbeFailure::NotLoopback);
    }
    let addr = SocketAddr::new(ip, endpoint.port);

    let mut stream = match timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return Err(ProbeFailure::Connect(error)),
        Err(_) => return Err(ProbeFailure::ConnectTimeout),
    };

    authenticate_client(&mut stream, info, PROBE_AUTH_DEADLINE)
        .await
        .map_err(ProbeFailure::Auth)
}

async fn verify_serving(info: &ConnectionInfo) -> Result<(), BootstrapError> {
    // Scheduling a server task is not a readiness barrier. Authenticate once
    // against the mandatory IPv4 listener before exposing discovery to peers.
    // This uses the normal probe deadline, with no retries or widened budget.
    let Some(endpoint) = info.endpoints.first() else {
        warn!("daemon readiness probe failed: the connection info names no endpoint");
        return Err(BootstrapError::StartupNotServing);
    };
    let started = std::time::Instant::now();
    match probe_endpoint(info, endpoint).await {
        Ok(()) => Ok(()),
        Err(failure) => {
            // Without this line a failed startup check leaves no trace of
            // which step failed or how quickly.
            warn!(
                endpoint = %format_args!("{}:{}", endpoint.host, endpoint.port),
                error_kind = %failure.kind(),
                error = ?failure,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "daemon readiness probe failed"
            );
            Err(BootstrapError::StartupNotServing)
        }
    }
}

/// The first pause between readiness probes of a resumed daemon. Each retry
/// doubles it up to [`RESUME_PROBE_MAX_RETRY`], so a backlog of reconnecting
/// clients on the inherited listener has time to drain.
const RESUME_PROBE_FIRST_RETRY: Duration = Duration::from_millis(50);
const RESUME_PROBE_MAX_RETRY: Duration = Duration::from_secs(1);

/// Run `probe` until it succeeds or `deadline` passes, pausing with a short,
/// growing backoff between attempts. An attempt still running at the deadline
/// is abandoned. Only a resumed daemon uses this: a cold start keeps its single
/// probe.
async fn retry_until_serving<F, Fut>(
    deadline: tokio::time::Instant,
    mut probe: F,
) -> Result<(), BootstrapError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), BootstrapError>>,
{
    let started = std::time::Instant::now();
    let mut delay = RESUME_PROBE_FIRST_RETRY;
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match tokio::time::timeout_at(deadline, probe()).await {
            Ok(Ok(())) => {
                if attempts > 1 {
                    info!(
                        attempts,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "resumed daemon passed its readiness probe after retrying"
                    );
                }
                return Ok(());
            }
            Ok(Err(_)) => {}
            Err(_) => break,
        }
        let next = tokio::time::Instant::now() + delay;
        if next >= deadline {
            break;
        }
        tokio::time::sleep_until(next).await;
        delay = (delay * 2).min(RESUME_PROBE_MAX_RETRY);
    }
    warn!(
        attempts,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "resumed daemon did not pass its readiness probe before the resume deadline"
    );
    Err(BootstrapError::StartupNotServing)
}

/// Run blocking filesystem work (an fsync, a rename) on tokio's blocking-thread
/// pool rather than on the async worker thread that awaits it. On a slow or
/// busy disk an fsync can take seconds, and a runtime has few worker threads
/// (an in-process test daemon may share two with everything else), so doing it
/// inline stalls unrelated tasks for that long.
///
/// `guards` (lock handles) move into the blocking task and are handed back
/// with the work's result. If the awaiting future is dropped first, the work
/// still runs to completion on its thread and the guards are released only
/// after it ends, so a lock is never given up while the work it protects is
/// still writing.
///
/// `Err` means the task panicked, or was cancelled before it started because
/// the runtime is shutting down; the guards have then been released already.
async fn run_blocking_holding<G, T>(
    guards: G,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<(T, G), JoinError>
where
    G: Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let output = work();
        (output, guards)
    })
    .await
}

/// Explain, for a startup error, why blocking work produced no result.
fn describe_blocking_task_failure(work: &str, join_error: &JoinError) -> String {
    if join_error.is_panic() {
        format!("the background thread {work} panicked before finishing: {join_error}")
    } else {
        format!(
            "the background thread {work} was cancelled before finishing, because the async runtime is shutting down: {join_error}"
        )
    }
}

/// Publish the connection file: owner-only permissions, written to a temporary
/// file, fsynced and renamed over `path` (all done by `write_atomic`). The
/// write runs on tokio's blocking pool through [`run_blocking_holding`], so the
/// fsync never holds an async worker thread.
///
/// `guard` is the singleton start lock (or whatever the caller must keep held
/// across publication); it is returned with the result. It comes back `None`
/// only when the write task panicked or was cancelled, in which case the
/// result is an error and the file must be treated as not published.
///
/// On Windows, `copy_path` asks for the profile copy as well. Its start lock is
/// taken before the primary write. Once `path` is written, an error returned
/// while preparing or writing the copy only logs a warning, and the result is
/// still success. The two writes share one blocking task but aren't one atomic
/// step, and a panic or cancellation of that task is still a publication
/// error.
async fn publish_connection_file<G: Send + 'static>(
    path: &Path,
    #[cfg(windows)] copy_path: Option<&Path>,
    info: &ConnectionInfo,
    local_endpoint: Option<&LocalEndpoint>,
    guard: G,
) -> (Result<(), BootstrapError>, Option<G>) {
    let task_path = path.to_path_buf();
    let task_info = info.clone();
    let task_endpoint = local_endpoint.cloned();
    #[cfg(windows)]
    let copy = windows_connection_copy::claim_for_publication(path, copy_path, info).await;
    let outcome = run_blocking_holding(guard, move || {
        write_connection_file(&task_path, &task_info, task_endpoint.as_ref())?;
        #[cfg(windows)]
        if let Some((copy_path, _lock)) = copy {
            if let Err(error) =
                write_connection_file(&copy_path, &task_info, task_endpoint.as_ref())
            {
                windows_connection_copy::warn_unavailable(&task_path, Some(&copy_path), &error);
            }
        }
        Ok(())
    })
    .await;
    match outcome {
        Ok((Ok(()), guard)) => (Ok(()), Some(guard)),
        Ok((Err(source), guard)) => (
            Err(BootstrapError::ConnectionFileWrite {
                path: path.to_path_buf(),
                source,
            }),
            Some(guard),
        ),
        Err(join_error) => (
            Err(BootstrapError::ConnectionFileWrite {
                path: path.to_path_buf(),
                source: ConnectionFileError::Io {
                    op: "write",
                    path: path.to_path_buf(),
                    source: io::Error::other(describe_blocking_task_failure(
                        "writing the connection file",
                        &join_error,
                    )),
                },
            }),
            None,
        ),
    }
}

/// The synchronous connection-file write, including its fsync. Call it only
/// through [`publish_connection_file`], which keeps it off the async workers.
///
/// `local_endpoint` is written through subc-transport's endpoint-aware writer,
/// so the file carries `local_endpoint` when there is a local listener and is
/// byte-identical to before when there is none.
fn write_connection_file(
    path: &Path,
    info: &ConnectionInfo,
    local_endpoint: Option<&LocalEndpoint>,
) -> Result<(), ConnectionFileError> {
    #[cfg(test)]
    connection_file_write_hook::run(path);
    write_atomic_with_local_endpoint(path, info, local_endpoint)
}

/// Lets a test run code inside the connection-file write, on whichever thread
/// performs it, for example to block there and check what else can still run.
#[cfg(test)]
pub(crate) mod connection_file_write_hook {
    use std::{
        path::{Path, PathBuf},
        sync::{Mutex, PoisonError},
    };

    type Hook = Box<dyn FnOnce() + Send>;

    /// Keyed by connection-file path, so a hook fires only for the test that
    /// installed it while other tests publish their own files in parallel.
    static HOOKS: Mutex<Vec<(PathBuf, Hook)>> = Mutex::new(Vec::new());

    /// Run `hook` once, at the start of the next write of `path`.
    pub(crate) fn install(path: &Path, hook: impl FnOnce() + Send + 'static) {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((path.to_path_buf(), Box::new(hook)));
    }

    pub(super) fn run(path: &Path) {
        let hook = {
            let mut hooks = HOOKS.lock().unwrap_or_else(PoisonError::into_inner);
            hooks
                .iter()
                .position(|(hooked, _)| hooked == path)
                .map(|index| hooks.swap_remove(index).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A path-scoped barrier after publication and before any configured activation.
/// The async wait leaves the listeners free to answer discovery-time requests.
#[cfg(test)]
mod startup_publication_hook {
    use std::{
        path::{Path, PathBuf},
        sync::{Mutex, PoisonError},
    };
    use tokio::sync::oneshot;

    type Barrier = (oneshot::Sender<()>, oneshot::Receiver<()>);
    static BARRIERS: Mutex<Vec<(PathBuf, Barrier)>> = Mutex::new(Vec::new());

    pub(super) fn install(path: &Path) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        BARRIERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((path.to_path_buf(), (entered_tx, release_rx)));
        (entered_rx, release_tx)
    }

    pub(super) async fn run(path: &Path) {
        let barrier = {
            let mut barriers = BARRIERS.lock().unwrap_or_else(PoisonError::into_inner);
            barriers
                .iter()
                .position(|(hooked, _)| hooked == path)
                .map(|index| barriers.swap_remove(index).1)
        };
        if let Some((entered, release)) = barrier {
            let _ = entered.send(());
            let _ = release.await;
        }
    }
}

fn is_absent_or_stale_connection_file(err: &ConnectionFileError) -> bool {
    match err {
        ConnectionFileError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => true,
        ConnectionFileError::JsonRead { .. }
        | ConnectionFileError::UnsupportedSchema { .. }
        | ConnectionFileError::Invalid { .. }
        | ConnectionFileError::KeyTooShort { .. }
        // A live daemon always publishes the file owner-only (0600), so a file
        // with insecure permissions is never a daemon we should defer to: treat it
        // as stale and take over (which republishes a correct 0600 file).
        | ConnectionFileError::InsecurePermissions { .. } => true,
        ConnectionFileError::MissingParent { .. }
        | ConnectionFileError::MissingFileName { .. }
        // A writable ancestor is an operator misconfiguration, never evidence
        // about whether a daemon is live. Reclaiming the file would republish key
        // material into the same directory the refusal is about.
        | ConnectionFileError::InsecureParentDirectory { .. }
        | ConnectionFileError::Io { .. }
        | ConnectionFileError::JsonWrite { .. }
        | ConnectionFileError::Random(_)
        // A wire mismatch may identify a newer live daemon, so never reclaim its
        // connection file merely because this binary cannot speak its envelope.
        | ConnectionFileError::WireVersionMismatch { .. } => false,
    }
}

fn remove_stale_connection_file_if_present(path: &Path) -> Result<(), BootstrapError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(BootstrapError::RemoveStale {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Bind `port`, or any free port when it is in use and nobody named it.
///
/// Callers hold this account's locks, so whoever has the port is not this
/// account's own service. Clients read the port from the connection file.
async fn bind_loopback_or_free_port(
    port: u16,
    unnamed: bool,
) -> Result<(Vec<TcpListener>, Vec<Endpoint>), BootstrapError> {
    match bind_loopback(port).await {
        Err(BootstrapError::Bind { source, .. }) if unnamed && port_is_taken(&source) => {
            let (listeners, endpoints) = bind_loopback(0).await?;
            info!(
                usual_port = port,
                port = endpoints[0].port,
                reason = %source,
                "the usual port is in use, probably by another account; using a free one"
            );
            Ok((listeners, endpoints))
        }
        result => result,
    }
}

fn port_is_taken(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::AddrInUse
        // Windows refuses a port that another account holds exclusively, or
        // that the system reserved, with "access denied".
        || (cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied)
}

async fn bind_loopback(port: u16) -> Result<(Vec<TcpListener>, Vec<Endpoint>), BootstrapError> {
    bind_loopback_with(port, |port| TcpListener::bind((Ipv6Addr::LOCALHOST, port))).await
}

async fn bind_loopback_with<F, Fut>(
    port: u16,
    mut bind_v6: F,
) -> Result<(Vec<TcpListener>, Vec<Endpoint>), BootstrapError>
where
    F: FnMut(u16) -> Fut,
    Fut: std::future::Future<Output = io::Result<TcpListener>>,
{
    let v4_host = Ipv4Addr::LOCALHOST;
    let v4 = TcpListener::bind((v4_host, port))
        .await
        .map_err(|source| BootstrapError::Bind {
            host: v4_host.to_string(),
            port,
            source,
        })?;
    let actual_port = v4
        .local_addr()
        .map_err(|source| BootstrapError::LocalAddr {
            host: v4_host.to_string(),
            source,
        })?
        .port();

    let mut listeners = vec![v4];
    let mut endpoints = vec![Endpoint {
        host: v4_host.to_string(),
        port: actual_port,
    }];

    let v6_host = Ipv6Addr::LOCALHOST;
    match bind_v6(actual_port).await {
        Ok(v6) => {
            listeners.push(v6);
            endpoints.push(Endpoint {
                host: v6_host.to_string(),
                port: actual_port,
            });
        }
        Err(err)
            if ipv6_loopback_unavailable(&err)
                || (port == 0 && err.kind() == io::ErrorKind::AddrInUse) =>
        {
            warn!(
                port = actual_port,
                error = %err,
                "IPv6 loopback unavailable; serving only IPv4 loopback"
            );
        }
        Err(source) => {
            drop(listeners);
            return Err(BootstrapError::Bind {
                host: v6_host.to_string(),
                port: actual_port,
                source,
            });
        }
    }

    Ok((listeners, endpoints))
}

fn ipv6_loopback_unavailable(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
    ) || matches!(err.raw_os_error(), Some(47) | Some(49) | Some(97))
}

#[derive(Debug)]
pub(crate) struct StartLock {
    // Service boots keep the file holding the startup lock open for handover.
    _file: fs::File,
}

impl Drop for StartLock {
    fn drop(&mut self) {
        // Closing alone leaves the lock held if a concurrent fork inherited
        // the open file description and has not exec'd yet. Unlock explicitly
        // so another daemon can start as soon as this owner releases the lock.
        if let Err(error) = FileExt::unlock(&self._file) {
            tracing::warn!(%error, "failed to release the singleton start lock");
        }
    }
}

impl StartLock {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn file(&self) -> &fs::File {
        &self._file
    }
    async fn acquire(connection_file_path: &Path) -> Result<Self, BootstrapError> {
        let path = start_lock_path(connection_file_path);
        for _ in 0..START_LOCK_RETRIES {
            let file = match open_owner_only_lock(&path) {
                Ok(file) => file,
                Err(source) => return Err(BootstrapError::StartLockCreate { path, source }),
            };
            match FileExt::try_lock(&file) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(TryLockError::WouldBlock) => sleep(START_LOCK_RETRY_DELAY).await,
                Err(TryLockError::Error(source)) => {
                    return Err(BootstrapError::StartLockCreate { path, source });
                }
            }
        }

        Err(BootstrapError::StartLockBusy {
            path,
            attempts: START_LOCK_RETRIES,
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) async fn upgrade_runtime_for_test(
    root: &Path,
    supervisor: &Supervisor,
    executable: PathBuf,
) -> Arc<crate::control::upgrade_in_place::Runtime> {
    let (runtime, publication) =
        starting_upgrade_runtime_for_test(root, supervisor, executable).await;
    runtime.retain_publication(publication);
    runtime
}

/// The upgrade part of a service that clients can reach already, but that hasn't
/// given it the lock on the connection file yet.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) async fn starting_upgrade_runtime_for_test(
    root: &Path,
    supervisor: &Supervisor,
    executable: PathBuf,
) -> (Arc<crate::control::upgrade_in_place::Runtime>, StartLock) {
    use crate::control::upgrade_in_place::{BootImage, Runtime};

    let config = BootstrapConfig::new(root.join("connection.json"), 0);
    let run = crate::run_dir_lock::RunDirLock::acquire(&root.join("live-children.json")).unwrap();
    let publication = StartLock::acquire(&config.connection_file_path)
        .await
        .unwrap();
    #[cfg(target_os = "linux")]
    let image = fs::File::open("/proc/self/exe").unwrap();
    #[cfg(target_os = "macos")]
    let image = fs::File::open(&executable).unwrap();
    let boot = BootImage::capture(
        executable,
        Arc::new(image),
        "test".into(),
        None,
        None,
        &Default::default(),
    )
    .await
    .with_fixture_probe(root.join("must-not-exec"));
    // The service gives up after a moment, but a test program is large and the
    // computer that tests it is busy.
    tokio::time::timeout(Duration::from_secs(120), async {
        while boot.wait_for_digest().await.is_none() {}
    })
    .await
    .expect("fixture image hash");
    let runtime = Arc::new(Runtime::for_settings_cutover_test(
        boot,
        crate::supervise::handover::required_lock_roles(&config),
        run,
        supervisor.retained_children(),
    ));
    (runtime, publication)
}

pub(crate) fn open_owner_only_lock(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn start_lock_path(connection_file_path: &Path) -> PathBuf {
    let file_name = connection_file_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| CONNECTION_FILE_NAME.into());
    let lock_name = format!("{file_name}.start-lock");
    connection_file_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(lock_name)
}

/// Bootstrap-layer errors are deliberately typed so startup never panics for
/// ordinary daemon-discovery races or stale filesystem state.
#[derive(Debug)]
#[non_exhaustive]
pub enum BootstrapError {
    ConfigStore(String),
    #[cfg(target_os = "linux")]
    ManifestProbeRecovery(io::Error),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Resume(io::Error),
    /// The bound server could not authenticate its own readiness probe.
    StartupNotServing,
    #[cfg(unix)]
    Signal(io::Error),
    InvalidPort {
        raw: String,
        source: std::num::ParseIntError,
    },
    ConnectionFileRead {
        path: PathBuf,
        source: ConnectionFileError,
    },
    ConnectionFileWrite {
        path: PathBuf,
        source: ConnectionFileError,
    },
    GenerateConnectionFile(ConnectionFileError),
    StartLockCreate {
        path: PathBuf,
        source: io::Error,
    },
    StartLockBusy {
        path: PathBuf,
        attempts: usize,
    },
    /// The run-directory lock file could not be created, opened or locked.
    RunDirLockCreate {
        path: PathBuf,
        source: io::Error,
    },
    /// Another live process, almost certainly a daemon started with a
    /// different runtime directory over the same data home, owns the run
    /// directory. The daemon does not start. `holder_pid` is read from the
    /// lock file when possible and is informational only.
    RunDirBusy {
        path: PathBuf,
        holder_pid: Option<u32>,
    },
    RemoveStale {
        path: PathBuf,
        source: io::Error,
    },
    Bind {
        host: String,
        port: u16,
        source: io::Error,
    },
    LocalAddr {
        host: String,
        source: io::Error,
    },
    DaemonConfig(DaemonConfigError),
    /// The machine id could not be established: its file is corrupt, unreadable
    /// or unwritable, or the data home is relative. The daemon does not start.
    MachineId(crate::machine_id::MachineIdFileError),
    /// The daemon run directory could not be resolved because the data home is
    /// relative. The daemon does not start.
    RunDir(daemon_config::DaemonRunDirError),
    Serve(ServerError),
    ServeJoin(tokio::task::JoinError),
}

impl From<ServerError> for BootstrapError {
    fn from(error: ServerError) -> Self {
        Self::Serve(error)
    }
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigStore(error) => write!(f, "configuration store startup refused: {error}"),
            #[cfg(target_os = "linux")]
            Self::ManifestProbeRecovery(error) => write!(f, "manifest probe cgroup recovery failed: {error}"),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Resume(error) => write!(f, "daemon handover refused: {error}"),
            Self::StartupNotServing => write!(f, "bound daemon did not authenticate its readiness probe; connection file was not published"),
            #[cfg(unix)]
            Self::Signal(error) => write!(f, "failed to register SIGTERM handler: {error}"),
            Self::InvalidPort { raw, source } => {
                write!(f, "invalid {SUBC_PORT_ENV} value '{raw}': {source}")
            }
            Self::ConnectionFileRead { path, source } => write!(
                f,
                "failed to read connection file {}: {source}",
                path.display()
            ),
            Self::ConnectionFileWrite { path, source } => write!(
                f,
                "failed to publish connection file {}: {source}",
                path.display()
            ),
            Self::GenerateConnectionFile(err) => {
                write!(f, "failed to generate connection-file auth material: {err}")
            }
            Self::StartLockCreate { path, source } => {
                write!(
                    f,
                    "failed to create start lock {}: {source}",
                    path.display()
                )
            }
            Self::StartLockBusy { path, attempts } => write!(
                f,
                "start lock {} remained busy after {attempts} attempts",
                path.display()
            ),
            Self::RunDirLockCreate { path, source } => write!(
                f,
                "refusing to start: failed to lock run directory via {}: {source}",
                path.display()
            ),
            Self::RunDirBusy { path, holder_pid } => {
                write!(
                    f,
                    "refusing to start: run directory lock {} is held by another daemon",
                    path.display()
                )?;
                if let Some(pid) = holder_pid {
                    write!(f, " (pid {pid})")?;
                }
                write!(
                    f,
                    "; a live daemon owns this data home's run state (typically one started with a different XDG_RUNTIME_DIR)"
                )
            }
            Self::RemoveStale { path, source } => write!(
                f,
                "failed to remove stale connection file {}: {source}",
                path.display()
            ),
            Self::Bind { host, port, source } if source.kind() == io::ErrorKind::AddrInUse => {
                write!(
                    f,
                    "port {port} in use on loopback {host}: {source}; set the port in config"
                )
            }
            Self::Bind { host, port, source } => {
                write!(f, "failed to bind loopback TCP {host}:{port}: {source}")
            }
            Self::LocalAddr { host, source } => {
                write!(f, "failed to read local address for {host}: {source}")
            }
            Self::DaemonConfig(err) => write!(f, "failed to load daemon config: {err}"),
            Self::MachineId(err) => write!(f, "refusing to start: {err}"),
            Self::RunDir(err) => write!(f, "refusing to start: {err}"),
            Self::Serve(err) => write!(f, "daemon server failed: {err}"),
            Self::ServeJoin(err) => write!(f, "daemon server task failed: {err}"),
        }
    }
}

impl Error for BootstrapError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConfigStore(_) => None,
            #[cfg(target_os = "linux")]
            Self::ManifestProbeRecovery(error) => Some(error),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Resume(source) => Some(source),
            Self::StartupNotServing => None,
            #[cfg(unix)]
            Self::Signal(source) => Some(source),
            Self::InvalidPort { source, .. } => Some(source),
            Self::ConnectionFileRead { source, .. }
            | Self::ConnectionFileWrite { source, .. }
            | Self::GenerateConnectionFile(source) => Some(source),
            Self::StartLockCreate { source, .. }
            | Self::RunDirLockCreate { source, .. }
            | Self::RemoveStale { source, .. }
            | Self::Bind { source, .. }
            | Self::LocalAddr { source, .. } => Some(source),
            Self::DaemonConfig(err) => Some(err),
            Self::MachineId(err) => Some(err),
            Self::RunDir(err) => Some(err),
            Self::Serve(err) => Some(err),
            Self::ServeJoin(err) => Some(err),
            Self::StartLockBusy { .. } | Self::RunDirBusy { .. } => None,
        }
    }
}

#[cfg(all(test, feature = "test-support", unix))]
#[path = "bootstrap_recovery_tests.rs"]
mod recovery_tests;

#[cfg(all(
    test,
    target_os = "linux",
    feature = "test-support",
    feature = "dev-placement"
))]
#[path = "fleet_placement_tests.rs"]
mod fleet_placement_tests;

#[cfg(test)]
mod tests {
    mod activity {
        include!("activity_bootstrap_tests.rs");
    }
    mod startup_order {
        include!("startup_order_tests.rs");
    }
    use super::*;
    use crate::server::ServerAuth;
    use cortexkit_test_support::ScratchDir;
    #[cfg(target_os = "linux")]
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    #[cfg(target_os = "linux")]
    use subc_control::ModuleProtocol;
    use subc_transport::{write_atomic, MIN_KEY_LEN};
    use tokio::io::AsyncReadExt;
    use tokio::task::JoinHandle;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn normalized_build_provenance_preserves_real_values() {
        assert_eq!(normalized_build_provenance("abc"), Some("abc".to_string()));
    }

    #[test]
    fn config_recovery_bootstrap_preserves_all_loaded_fields_and_only_argument_overrides() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let scratch = unique_temp_dir("bootstrap-loaded-fields");
        let file = scratch.join("subc.jsonc");
        std::fs::write(
            &file,
            br#"{"version":1,"modules":{},"scope_authority_owners":["file-owner"],"flow_scope_authority_owners":["flow-owner"]}"#,
        )
        .unwrap();
        let mut config = BootstrapConfig::new(scratch.join("connection.json"), 0)
            .with_daemon_config_source(file.clone(), None);
        let words: Arc<dyn crate::prompt_words::PromptWords> =
            Arc::new(crate::prompt_words::tests::Catalog);
        config = config.with_prompt_words(words.clone());
        config.defer_file_load = true;
        config.operator_timeout = Duration::from_secs(7);
        let selected = load_bootstrap_authority(config, None).unwrap();
        assert!(Arc::ptr_eq(selected.prompt_words.as_ref().unwrap(), &words));
        assert_eq!(
            selected.file_derived_test_probe,
            Some(vec!["file-owner".into()])
        );
        assert_eq!(selected.flow_scope_authority_owners, ["flow-owner"]);
        assert_eq!(selected.operator_timeout, Duration::from_secs(7));
        assert_eq!(selected.daemon_config_path, Some(file));
        assert_eq!(
            selected.connection_file_path,
            scratch.join("connection.json")
        );
    }

    /// A new computer has no settings file until setup writes one.
    #[test]
    fn a_missing_settings_file_keeps_the_default_authority_owners() {
        let scratch = unique_temp_dir("bootstrap-no-settings-file");
        let connection = scratch.join("connection.json");
        let config = BootstrapConfig::new(&connection, 0)
            .with_flow_scope_authority_owners(Vec::new())
            .with_parsed_daemon_config(None, Default::default());
        assert_eq!(
            config.flow_scope_authority_owners,
            daemon_config::default_flow_scope_authority_owners()
        );
    }

    #[test]
    fn config_recovery_bootstrap_ignores_invalid_live_file_and_poisoned_settings() {
        let scratch = unique_temp_dir("recovery-bootstrap");
        let root = scratch.join("store");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(crate::config_store::STORE_FILE),
            br#"{"format_version":999}"#,
        )
        .unwrap();
        let mut store = crate::config_store::ConfigStore::open_digest_only_for_tests(
            crate::config_store::StoreRoot::from_service_definition(root).unwrap(),
        );
        assert_eq!(
            store.status().state,
            crate::config_store::StoreState::StoreUnverified
        );
        let file = scratch.join("subc.jsonc");
        std::fs::write(&file, b"invalid live config").unwrap();
        let mut config = BootstrapConfig::new(scratch.join("connection.json"), 1)
            .with_daemon_config_source(file, Some(1))
            .with_scope_authority_owners(vec!["untrusted".into()])
            .with_reserved_capabilities(BTreeMap::from([("untrusted".into(), "untrusted".into())]));
        config.defer_file_load = true;
        config.file_derived_test_probe = Some(vec!["untrusted".into()]);
        let config = load_bootstrap_authority(config, Some(&mut store)).unwrap();
        assert_eq!(config.file_derived_test_probe, None);
        assert_eq!(config.port, DEFAULT_SUBC_PORT);
        assert!(config.configured_modules.is_empty());
        assert_eq!(
            config.scope_authority_owners,
            daemon_config::default_scope_authority_owners()
        );
        assert_eq!(
            config.flow_scope_authority_owners,
            daemon_config::default_flow_scope_authority_owners()
        );
        assert!(config.reserved_capabilities.is_empty());
        assert_eq!(
            config.privileged_operator_prompt,
            daemon_config::PrivilegedOperatorPrompt::default()
        );
    }

    /// An approved generation whose daemon bytes listen on `port`. Changing
    /// the port is a setting only bootstrap reads, so it waits for a restart.
    fn approved_port_entry(
        kind: crate::config_store::CommitKind,
        port: u16,
    ) -> crate::config_store::HistoryEntry {
        use subc_protocol::config::{ConfigLayer, ConfigLayerSnapshot};
        crate::config_store::HistoryEntry {
            generation: subc_config::Generation::new(
                0,
                subc_config::ApprovalChannel::OsPrompt,
                subc_config::raw_digest(b"approved-plan"),
                subc_config::InputVector::default(),
                subc_config::Changeset::new(),
            ),
            kind,
            approval_id: "approval".into(),
            outcome: "approved".into(),
            tuples: Default::default(),
            project_outcomes: Default::default(),
            configuration: Default::default(),
            delivery: Some(crate::config_store::DeliverySnapshot {
                daemon: Some(ConfigLayerSnapshot::file(
                    "subc",
                    ConfigLayer::User,
                    "/approved/subc.jsonc",
                    Some(format!(r#"{{"version":1,"port":{port},"modules":{{}}}}"#).into_bytes()),
                )),
                ..crate::config_store::DeliverySnapshot::default()
            }),
        }
    }

    fn approve_port(
        store: &mut crate::config_store::ConfigStore,
        kind: crate::config_store::CommitKind,
        port: u16,
    ) {
        store
            .commit_generation(
                approved_port_entry(kind, port),
                crate::config_store::Snapshot::default(),
                crate::config_store::Snapshot::default(),
                1,
            )
            .unwrap();
    }

    fn stamped_boot(
        scratch: &Path,
        store: &mut crate::config_store::ConfigStore,
    ) -> BootstrapConfig {
        let mut config = BootstrapConfig::new(scratch.join("connection.json"), 1)
            .with_daemon_config_source(scratch.join("subc.jsonc"), Some(1));
        config.defer_file_load = true;
        load_bootstrap_authority(config, Some(store)).unwrap()
    }

    #[test]
    fn config_stamped_boot_uses_last_active_generation_until_restart_intent() {
        use crate::config_store::{CommitKind, ConfigStore, StoreRoot};
        let scratch = unique_temp_dir("stamped-boot-selection");
        let root = scratch.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let open = || {
            ConfigStore::open_digest_only_for_tests(
                StoreRoot::from_service_definition(root.clone()).unwrap(),
            )
        };
        let mut store = open();
        approve_port(&mut store, CommitKind::Stamp, 41001);
        approve_port(&mut store, CommitKind::Approved, 41002);
        drop(store);
        let mut store = open();
        assert_eq!(
            stamped_boot(&scratch, &mut store).port,
            41001,
            "an ordinary start must not boot an approval still waiting for a daemon restart"
        );
        assert_eq!(store.assign_daemon_restart().unwrap(), Some(2));
        drop(store);
        let mut store = open();
        let config = stamped_boot(&scratch, &mut store);
        assert_eq!(config.port, 41002);
        assert!(!config.configuration_unavailable);
    }

    #[test]
    fn config_stamped_boot_goes_on_when_anchor_retry_fails_at_start() {
        use crate::config_store::{CommitKind, ConfigStore, StoreRoot, StoreState, TestStoreKey};
        let scratch = unique_temp_dir("stamped-boot-anchor-pending");
        let root = scratch.join("store");
        std::fs::create_dir_all(&root).unwrap();
        let key = TestStoreKey::default();
        let open = || {
            ConfigStore::open_sealed_for_tests(
                StoreRoot::from_service_definition(root.clone()).unwrap(),
                key.clone(),
            )
        };
        let mut store = open();
        approve_port(&mut store, CommitKind::Stamp, 41001);
        // Crash between publication and anchor: the bytes are renamed into
        // place but the anchor never catches up, and keeps failing at start.
        // The store is proven all the same, so its settings count.
        key.fail_anchor(true);
        assert!(store
            .commit_generation(
                approved_port_entry(CommitKind::Approved, 41001),
                crate::config_store::Snapshot::default(),
                crate::config_store::Snapshot::default(),
                2,
            )
            .is_err());
        drop(store);
        let mut store = open();
        let status = store.status();
        assert_eq!(status.state, StoreState::Stamped);
        assert!(status.anchor_pending);
        let config = stamped_boot(&scratch, &mut store);
        assert_eq!(config.port, 41001);
        assert!(!config.configuration_unavailable);
        let status = store.status();
        assert_eq!(status.state, StoreState::Stamped);
        assert!(status.anchor_pending);
    }

    #[test]
    fn normalized_build_provenance_omits_unavailable_and_empty_values() {
        assert_eq!(normalized_build_provenance("unavailable"), None);
        assert_eq!(normalized_build_provenance(""), None);
    }

    #[cfg(target_os = "linux")]
    fn current_cgroup_path_for_test() -> io::Result<PathBuf> {
        let cgroups = fs::read_to_string("/proc/self/cgroup")?;
        let relative = cgroups
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "cgroup v2 is unavailable")
            })?;
        Ok(Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/')))
    }

    #[cfg(target_os = "linux")]
    fn module_cgroup_directories() -> io::Result<BTreeSet<OsString>> {
        let modules = current_cgroup_path_for_test()?.join("subc-modules");
        let entries = match fs::read_dir(modules) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(error) => return Err(error),
        };
        let mut directories = BTreeSet::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                directories.insert(entry.file_name());
            }
        }
        Ok(directories)
    }

    #[cfg(target_os = "linux")]
    async fn wait_for_path(path: &Path, task: &JoinHandle<Result<(), BootstrapError>>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !path.exists() && tokio::time::Instant::now() < deadline {
            assert!(
                !task.is_finished(),
                "daemon exited before creating {}",
                path.display()
            );
            sleep(Duration::from_millis(10)).await;
        }
        assert!(path.exists(), "daemon did not create {}", path.display());
    }

    /// An in-process daemon with the default (disabled) cgroup placement must
    /// leave the host's live module cgroup tree exactly as it found it.
    /// Red-checking this test (making it fail) creates a
    /// `cgroup-isolation-probe-*` directory in the live cgroup tree, which must be removed by hand.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_with_config_does_not_reconcile_the_ambient_cgroup_by_default() {
        let temp = unique_temp_dir("bootstrap-cgroup-default-disabled");
        let module_id = format!("cgroup-isolation-probe-{}", process::id());
        let before = module_cgroup_directories().expect("read ambient module cgroups before boot");
        assert!(
            !before.contains(&OsString::from(&module_id)),
            "isolation probe cgroup already exists before this daemon starts"
        );
        let capture = temp.join("logs").join(format!("{module_id}.stderr.log"));
        let module = ConfiguredModule {
            script: None,
            carry_containment: false,
            module_id,
            program: PathBuf::from("sh"),
            args: vec!["-c".to_string(), "sleep 30".to_string()],
            env: Vec::new(),
            log: None,
            enabled: true,
            registration_channel: false,
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: ModuleProtocol::None,
            overlap: Default::default(),
            health: HealthConfig::default(),
            drain_timeout_ms: None,
            register_timeout: crate::supervise::DEFAULT_REGISTER_TIMEOUT,
            route_bind_relay_timeout_ms: None,
            restart: RestartPolicy::default(),
        };
        let config = config_with_a_short_socket(BootstrapConfig::new(temp.join("c"), 0))
            .with_configured_modules([module])
            .with_capture_logs_dir(temp.join("logs"))
            .with_terminal_journal_path(temp.join("terminals.jsonl"));
        let task = tokio::spawn(run_with_config(config));

        wait_for_path(&capture, &task).await;
        let after = module_cgroup_directories().expect("read ambient module cgroups after boot");

        task.abort();
        assert!(task
            .await
            .expect_err("aborted daemon task must cancel")
            .is_cancelled());
        assert_eq!(
            before, after,
            "an in-process daemon must not create or reconcile ambient module cgroups"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_cgroup_root_is_prepared_inside_the_fixture_tree() {
        let temp = unique_temp_dir("bootstrap-cgroup-explicit-root");
        let cgroup_root = temp.join("cgroup");
        fs::create_dir(&cgroup_root).expect("create scratch cgroup root");
        fs::write(cgroup_root.join("cgroup.procs"), b"").expect("write scratch cgroup marker");
        let modules = cgroup_root.join("subc-modules");
        let config = config_with_a_short_socket(BootstrapConfig::new(temp.join("c"), 0))
            .with_cgroup_placement(CgroupPlacementConfig::Root(cgroup_root))
            .with_terminal_journal_path(temp.join("terminals.jsonl"));
        let task = tokio::spawn(run_with_config(config));

        wait_for_path(&modules, &task).await;

        task.abort();
        assert!(task
            .await
            .expect_err("aborted daemon task must cancel")
            .is_cancelled());
        assert!(
            fs::read_dir(&modules)
                .expect("read prepared modules directory")
                .next()
                .is_none(),
            "the delegation probe must clean up after itself"
        );
    }

    struct EnvGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &Path) -> Self {
            let previous = env::var_os(key);
            env::set_var(key, value);
            Self { key, previous }
        }

        fn set_str(key: &'static str, value: &str) -> Self {
            let previous = env::var_os(key);
            env::set_var(key, value);
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = env::var_os(key);
            env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => env::set_var(self.key, value),
                None => env::remove_var(self.key),
            }
        }
    }

    fn unique_temp_dir(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    fn temp_connection_file_path(name: &str) -> (ScratchDir, PathBuf) {
        let dir = unique_temp_dir(name);
        let path = dir.join("conn.json");
        (dir, path)
    }

    fn auth_for(info: &ConnectionInfo) -> ServerAuth {
        ServerAuth::new(info.key.clone(), info.daemon_id, info.daemon_ver.clone())
    }

    fn start_server(bound: BoundDaemon) -> JoinHandle<Result<(), ServerError>> {
        let auth = auth_for(&bound.connection_info);
        tokio::spawn(crate::server::serve_listeners(
            bound.listeners,
            Arc::new(Router::with_default_self_handler()),
            auth,
        ))
    }

    fn expect_bound(outcome: Outcome) -> BoundDaemon {
        match outcome {
            Outcome::Bound(bound) => bound,
            Outcome::AlreadyRunning => panic!("fresh connection file unexpectedly had a daemon"),
        }
    }

    async fn connect_from_info(conn: &ConnectionInfo) -> io::Result<TcpStream> {
        let endpoint = conn
            .endpoints
            .first()
            .expect("test connection file should have an endpoint");
        let ip: IpAddr = endpoint.host.parse().unwrap();
        TcpStream::connect(SocketAddr::new(ip, endpoint.port)).await
    }

    fn make_connection_info(port: u16) -> ConnectionInfo {
        ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".to_owned(),
                port,
            }],
            key: generate_key().unwrap(),
            daemon_id: generate_daemon_id().unwrap(),
            pid: process::id(),
            daemon_ver: "test-subc".to_owned(),
        }
    }

    fn write_raw_owner_only_connection_file(path: &Path, contents: &[u8]) {
        fs::write(path, contents).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn assert_owner_only_connection_file(path: &Path) {
        // `path` is only inspected on Unix (mode bits); on Windows the owner-only
        // guarantee comes from the inherited %TEMP% ACL, nothing to assert here.
        #[cfg(unix)]
        {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    #[test]
    fn connection_file_path_source_is_xdg_runtime_dir_when_set() {
        let runtime_dir = OsString::from("/run/user/1000");

        let (path, source) = connection_file_path_with_source(Some(runtime_dir), || {
            panic!("an explicit runtime directory needs no daemon run directory")
        });

        assert_eq!(
            path,
            PathBuf::from("/run/user/1000").join(CONNECTION_FILE_NAME)
        );
        assert_eq!(source, ConnectionFileSource::XdgRuntimeDir);
    }

    #[cfg(unix)]
    #[test]
    fn connection_file_path_uses_daemon_run_dir_without_xdg_runtime_dir() {
        for runtime_dir in [None, Some(OsString::new())] {
            let (path, source) = connection_file_path_with_source(runtime_dir, || {
                daemon_config::daemon_run_dir_from(PathBuf::from("/data/home"))
            });

            assert_eq!(
                path,
                PathBuf::from("/data/home/cortexkit/run/subc-connection.json")
            );
            assert_eq!(source, ConnectionFileSource::DaemonRunDir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn connection_file_path_uses_temp_dir_with_relative_data_home() {
        let (path, source) = connection_file_path_with_source(None, || {
            daemon_config::daemon_run_dir_from(PathBuf::from("relative-data-home"))
        });

        assert_eq!(
            path,
            env::temp_dir().join(format!("subc-{}.connection.json", user_connection_token()))
        );
        assert_eq!(source, ConnectionFileSource::TempDirFallback);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connection_file_path_creates_private_run_dir_before_start_lock() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_temp_dir("connection-run-dir");
        let (path, source) = connection_file_path_with_source(None, || {
            daemon_config::daemon_run_dir_from(root.join("data"))
        });
        let parent = path.parent().unwrap();
        assert!(!parent.exists());

        let config = BootstrapConfig::new(&path, 0).with_connection_file_source(source);
        let outcome = ensure_singleton_with_config(config).await.unwrap();

        assert!(matches!(outcome, Outcome::Bound(_)));
        assert!(path.is_file());
        assert_eq!(
            fs::metadata(parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    /// Concurrent callers must derive one token. The former temp-file uid probe
    /// could fail transiently (same-tick name collision, fd exhaustion) and send
    /// the loser down the env-derived fallback with a different identity for the
    /// same user; this fence keeps identity independent of filesystem luck.
    #[test]
    fn user_connection_token_is_stable_under_concurrent_callers() {
        let expected = user_connection_token();
        let workers: Vec<_> = (0..32)
            .map(|_| {
                std::thread::spawn(|| (0..40).map(|_| user_connection_token()).collect::<Vec<_>>())
            })
            .collect();
        for worker in workers {
            for token in worker.join().expect("probe thread") {
                assert_eq!(token, expected, "token diverged under concurrent probes");
            }
        }
    }

    #[cfg(not(unix))]
    #[test]
    fn connection_file_path_source_is_temp_dir_when_xdg_unset_or_empty() {
        for runtime_dir in [None, Some(OsString::new())] {
            let (path, source) = connection_file_path_with_source(runtime_dir, || {
                panic!("the daemon run directory is only checked on Unix")
            });

            assert_eq!(
                path,
                env::temp_dir().join(format!("subc-{}.connection.json", user_connection_token()))
            );
            assert_eq!(source, ConnectionFileSource::TempDirFallback);
        }
    }

    /// The shipped binary is the only caller that journals terminal exits into
    /// the real run directory, so its constructor must supply that path itself;
    /// the in-process default leaves it unset.
    #[test]
    fn daemon_binary_config_journals_and_captures_into_the_run_dir() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let root = unique_temp_dir("daemon-binary-config");
        let data_home = root.join("data");
        let _data = EnvGuard::set("XDG_DATA_HOME", &data_home);
        let _config = EnvGuard::set("XDG_CONFIG_HOME", &root.join("config"));
        let _port = EnvGuard::unset(SUBC_PORT_ENV);

        let config = BootstrapConfig::from_env_for_daemon_binary().unwrap();

        let run_dir = data_home.join("cortexkit").join("run");
        assert_eq!(
            config.terminal_journal_path,
            Some(run_dir.join("terminals.jsonl"))
        );
        assert_eq!(config.capture_logs_dir, Some(run_dir.join("logs")));
        assert_eq!(
            BootstrapConfig::new(root.join("connection.json"), 0).terminal_journal_path,
            None,
            "an in-process config must not journal anywhere unless asked to"
        );
    }

    #[test]
    fn daemon_binary_config_refuses_a_relative_data_home() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let root = unique_temp_dir("daemon-binary-relative-data");
        let _data = EnvGuard::set_str("XDG_DATA_HOME", "relative-data-home");
        let _config = EnvGuard::set("XDG_CONFIG_HOME", &root.join("config"));
        let _port = EnvGuard::unset(SUBC_PORT_ENV);

        let error = BootstrapConfig::from_env_for_daemon_binary()
            .expect_err("a relative data home must refuse the daemon binary's config");
        assert!(
            matches!(error, BootstrapError::RunDir(_)),
            "expected a run-directory refusal, got {error}"
        );
        assert!(error.to_string().contains("XDG_DATA_HOME"), "{error}");
    }

    #[test]
    fn privileged_operator_prompt_is_loaded_by_both_bootstrap_config_paths() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let _port = EnvGuard::unset(SUBC_PORT_ENV);
        let (_dir, conn_path) = temp_connection_file_path("privileged-operator-prompt");
        let config_path = conn_path.with_file_name("subc.jsonc");
        for (doc, expected) in [
            (None, daemon_config::PrivilegedOperatorPrompt::Log),
            (
                Some(r#"{"version":1}"#),
                daemon_config::PrivilegedOperatorPrompt::Log,
            ),
            (
                Some(r#"{"version":1,"privileged_operator_prompt":"log"}"#),
                daemon_config::PrivilegedOperatorPrompt::Log,
            ),
            (
                Some(r#"{"version":1,"privileged_operator_prompt":"enforce"}"#),
                daemon_config::PrivilegedOperatorPrompt::Enforce,
            ),
        ] {
            if let Some(doc) = doc {
                fs::write(&config_path, doc).unwrap();
            }
            assert_eq!(
                BootstrapConfig::from_env_with_daemon_config_path(&config_path)
                    .unwrap()
                    .privileged_operator_prompt,
                expected
            );
            assert_eq!(
                BootstrapConfig::new(&conn_path, 0)
                    .with_daemon_config_path(&config_path)
                    .unwrap()
                    .privileged_operator_prompt,
                expected
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn privileged_operator_prompt_is_snapshotted_by_running_daemon() {
        let dir = unique_temp_dir("privileged-operator-prompt-bootstrap");
        let connection_path = dir.join("connection.json");
        let config_path = dir.join("subc.jsonc");
        fs::write(
            &config_path,
            r#"{"version":1,"privileged_operator_prompt":"enforce"}"#,
        )
        .unwrap();
        let config = config_with_a_short_socket(BootstrapConfig::new(&connection_path, 0))
            .with_daemon_config_path(&config_path)
            .unwrap();
        let connection_path = config.connection_file_path.clone();
        let daemon = AbortOnDrop::new(tokio::spawn(run_with_config(config)));
        // A cold Windows runner can take several seconds to publish, and a busy yield loop
        // competes with the daemon's own startup tasks on this two-thread runtime.
        tokio::time::timeout(Duration::from_secs(30), async {
            while !connection_path.exists() {
                assert!(
                    !daemon.handle.is_finished(),
                    "daemon exited before publishing"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let info = connection_file::read(&connection_path).unwrap();
        let mut client = connect_from_info(&info).await.unwrap();
        authenticate_client(&mut client, &info, Duration::from_secs(5))
            .await
            .unwrap();
        for (correlation, mode, expected) in [
            (1, "enforce", Vec::new()),
            (2, "log", vec!["privileged_operator_prompt"]),
            (3, "log", vec!["privileged_operator_prompt"]),
        ] {
            fs::write(
                &config_path,
                serde_json::json!({"version":1,"privileged_operator_prompt":mode}).to_string(),
            )
            .unwrap();
            let frame = crate::Frame::build(
                subc_protocol::FrameType::Request,
                subc_protocol::Flags::new(false, subc_protocol::Priority::Interactive, false),
                0,
                0,
                correlation,
                serde_json::to_vec(&subc_control::ClientControlRequest::SupervisorRescan {
                    preview: true,
                })
                .unwrap(),
            )
            .unwrap();
            crate::write_frame(&mut client, &frame).await.unwrap();
            let reply =
                tokio::time::timeout(Duration::from_secs(5), crate::read_frame(&mut client))
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
            assert_eq!(reply.header.ty, subc_protocol::FrameType::Response);
            assert_eq!(reply.header.corr, correlation);
            let subc_control::ClientControlResponse::SupervisorRescan { result } =
                serde_json::from_slice(&reply.body).unwrap()
            else {
                panic!("expected a rescan response");
            };
            assert_eq!(result.restart_required, expected);
        }
    }

    #[test]
    fn configured_port_uses_default_config_and_env_override() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let (_dir, conn_path) = temp_connection_file_path("daemon-config-port");
        let config_path = conn_path.with_file_name("subc.jsonc");

        let _port = EnvGuard::unset(SUBC_PORT_ENV);
        assert_eq!(
            BootstrapConfig::from_env_with_daemon_config_path(&config_path)
                .unwrap()
                .port,
            DEFAULT_SUBC_PORT
        );

        fs::write(&config_path, r#"{ "version": 1, "port": 8123 }"#).unwrap();
        assert_eq!(
            BootstrapConfig::from_env_with_daemon_config_path(&config_path)
                .unwrap()
                .port,
            8123
        );

        let _port = EnvGuard::set_str(SUBC_PORT_ENV, "9012");
        assert_eq!(
            BootstrapConfig::from_env_with_daemon_config_path(&config_path)
                .unwrap()
                .port,
            9012
        );
    }

    #[tokio::test]
    async fn singleton_does_not_accept_a_peer_that_answers_once_then_exits() {
        let (_dir, path) = temp_connection_file_path("departing-peer");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = make_connection_info(listener.local_addr().unwrap().port());
        write_connection_file(&path, &info, None).unwrap();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            subc_transport::authenticate_server(
                &mut stream,
                &info.key,
                &info.daemon_id,
                &info.daemon_ver,
                PROBE_AUTH_DEADLINE,
            )
            .await
            .unwrap();
        });
        let outcome = ensure_singleton(&path, 0).await.unwrap();
        peer.await.unwrap();
        assert!(
            matches!(outcome, Outcome::Bound(_)),
            "a departing peer is not AlreadyRunning"
        );
    }

    #[tokio::test]
    async fn second_singleton_probe_against_served_tcp_daemon_reports_already_running() {
        let (_dir, path) = temp_connection_file_path("already-running");

        let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());
        let server = start_server(bound);

        let second = ensure_singleton(&path, 0).await.unwrap();
        assert!(matches!(second, Outcome::AlreadyRunning));

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn held_publication_lock_with_live_daemon_is_already_running() {
        let (_dir, path) = temp_connection_file_path("live-publication-lock");
        let config = BootstrapConfig::new(&path, 0);
        let mut bound = expect_bound(ensure_singleton_inner(config.clone(), false).await.unwrap());
        let publication = bound.publication_lock.take().unwrap();
        let info = bound.connection_info.clone();
        let server = start_server(bound);

        // The peer was not yet published at the contender's first probe. It
        // must find the live peer after losing the lock to the first boot.
        let (contender, ()) = tokio::join!(ensure_singleton_inner(config, false), async {
            sleep(START_LOCK_RETRY_DELAY * 2).await;
            write_atomic(&path, &info).unwrap();
        });
        assert!(matches!(contender.unwrap(), Outcome::AlreadyRunning));
        assert!(matches!(
            FileExt::try_lock(&open_owner_only_lock(&start_lock_path(&path)).unwrap()),
            Err(TryLockError::WouldBlock)
        ));
        drop(publication);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn daemon_connection_file_publishes_protocol_wire_version() {
        let (_dir, path) = temp_connection_file_path("wire-version");
        let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());
        assert_eq!(bound.connection_info.wire_version, Some(PROTOCOL_VERSION));
        assert_eq!(
            connection_file::read(&path).unwrap().wire_version,
            Some(PROTOCOL_VERSION)
        );

        drop(bound.listeners);
    }

    #[tokio::test]
    async fn stale_unbound_connection_file_is_reclaimed() {
        let (_dir, path) = temp_connection_file_path("stale-reclaim");
        let stale = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let stale_port = stale.local_addr().unwrap().port();
        drop(stale);
        let stale_info = make_connection_info(stale_port);
        write_atomic(&path, &stale_info).unwrap();

        let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());
        assert_ne!(bound.connection_info.key, stale_info.key);
        drop(bound.listeners);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_singleton_reclaims_insecure_connection_file() {
        let (_dir, path) = temp_connection_file_path("insecure-reclaim");
        let stale = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let stale_port = stale.local_addr().unwrap().port();
        drop(stale);
        let stale_info = make_connection_info(stale_port);
        write_atomic(&path, &stale_info).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());
        assert_ne!(bound.connection_info.key, stale_info.key);
        assert_ne!(bound.connection_info.daemon_id, stale_info.daemon_id);
        assert_owner_only_connection_file(&path);

        drop(bound.listeners);
    }

    #[tokio::test]
    async fn ensure_singleton_reclaims_non_loopback_connection_file() {
        let (_dir, path) = temp_connection_file_path("non-loopback-reclaim");
        let mut stale_info = make_connection_info(8757);
        stale_info.endpoints = vec![Endpoint {
            host: "192.0.2.10".to_owned(),
            port: 8757,
        }];
        write_atomic(&path, &stale_info).unwrap();

        let config = config_with_a_short_socket(BootstrapConfig::new(&path, 0));
        let bound = expect_bound(ensure_singleton_with_config(config).await.unwrap());
        assert_ne!(bound.connection_info.key, stale_info.key);
        assert_ne!(bound.connection_info.daemon_id, stale_info.daemon_id);
        assert!(bound
            .connection_info
            .endpoints
            .iter()
            .all(|endpoint| endpoint.host.parse::<IpAddr>().unwrap().is_loopback()));
        assert_owner_only_connection_file(&path);

        drop(bound.listeners);
    }

    #[tokio::test]
    async fn ensure_singleton_reclaims_invalid_connection_file_shapes() {
        let mut unsupported_schema = make_connection_info(8757);
        unsupported_schema.schema = SCHEMA_VERSION + 1;

        let mut empty_endpoints = make_connection_info(8757);
        empty_endpoints.endpoints.clear();

        let mut short_key = make_connection_info(8757);
        short_key.key = vec![0x5A; MIN_KEY_LEN - 1];

        let cases = vec![
            (
                "unsupported-schema",
                serde_json::to_vec(&unsupported_schema).unwrap(),
                Some(unsupported_schema),
            ),
            (
                "empty-endpoints",
                serde_json::to_vec(&empty_endpoints).unwrap(),
                Some(empty_endpoints),
            ),
            (
                "short-key",
                serde_json::to_vec(&short_key).unwrap(),
                Some(short_key),
            ),
            ("invalid-json", b"{not valid connection json".to_vec(), None),
        ];

        for (label, contents, old_info) in cases {
            let (_dir, path) = temp_connection_file_path(label);
            write_raw_owner_only_connection_file(&path, &contents);

            let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());
            if let Some(old_info) = old_info {
                assert_ne!(bound.connection_info.key, old_info.key, "{label}");
                assert_ne!(
                    bound.connection_info.daemon_id, old_info.daemon_id,
                    "{label}"
                );
            }
            assert!(bound.connection_info.key.len() >= MIN_KEY_LEN, "{label}");
            assert_ne!(bound.connection_info.daemon_id, [0u8; 16], "{label}");
            assert_owner_only_connection_file(&path);

            drop(bound.listeners);
        }
    }

    #[tokio::test]
    async fn foreign_reused_port_connection_file_is_reclaimed_after_auth_probe_fails() {
        let (_dir, path) = temp_connection_file_path("foreign-reclaim");
        let foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let foreign_port = foreign.local_addr().unwrap().port();
        write_atomic(&path, &make_connection_info(foreign_port)).unwrap();
        let foreign_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = foreign.accept().await {
                let mut buf = [0u8; 64];
                let _ = stream.read(&mut buf).await;
            }
        });

        let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());
        assert!(bound
            .connection_info
            .endpoints
            .iter()
            .all(|endpoint| endpoint.port != foreign_port));

        drop(bound.listeners);
        let _ = foreign_task.await;
    }

    #[tokio::test]
    async fn stale_start_lock_file_is_reclaimable() {
        let (_dir, path) = temp_connection_file_path("start-lock-stale-file");
        let lock_path = start_lock_path(&path);
        drop(open_owner_only_lock(&lock_path).unwrap());
        assert!(lock_path.is_file());

        let lock = StartLock::acquire(&path).await.unwrap();
        assert!(lock_path.is_file());

        drop(lock);
        assert!(lock_path.is_file());
    }

    #[tokio::test]
    async fn held_start_lock_blocks_second_acquire_until_release() {
        let (_dir, path) = temp_connection_file_path("start-lock-held");
        let lock_path = start_lock_path(&path);
        let first = StartLock::acquire(&path).await.unwrap();

        let err = match StartLock::acquire(&path).await {
            Ok(_) => panic!("second acquire while held must stay busy"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            BootstrapError::StartLockBusy {
                ref path,
                attempts: START_LOCK_RETRIES,
            } if path == &lock_path
        ));

        drop(first);

        let second = StartLock::acquire(&path)
            .await
            .expect("released advisory lock should be reclaimable");
        drop(second);
    }

    #[tokio::test]
    async fn bind_conflict_on_fixed_port_fails_loud_without_reselecting() {
        let (_dir, path) = temp_connection_file_path("bind-conflict");
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let occupied_port = occupied.local_addr().unwrap().port();

        let err = ensure_singleton(&path, occupied_port).await.unwrap_err();
        assert!(matches!(
            err,
            BootstrapError::Bind { ref source, .. } if source.kind() == io::ErrorKind::AddrInUse
        ));
        assert!(err.to_string().contains("set the port in config"));

        drop(occupied);
    }

    async fn authenticated_daemon_id(path: &Path) -> [u8; 16] {
        let info = connection_file::read(path).unwrap();
        let mut stream = connect_from_info(&info).await.unwrap();
        authenticate_client(&mut stream, &info, PROBE_AUTH_DEADLINE)
            .await
            .unwrap();
        info.daemon_id
    }

    #[tokio::test]
    async fn another_accounts_hold_on_the_usual_port_moves_the_service_to_a_free_one() {
        let (_dir, path) = temp_connection_file_path("usual-port-taken");
        let record = path.with_file_name("live-children.json");
        let other_account = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let usual = other_account.local_addr().unwrap().port();
        let config = |path: &Path| {
            BootstrapConfig::new(path, 0)
                .with_live_children_record(&record)
                .with_usual_port(usual)
        };

        let mut service = AbortOnDrop::new(tokio::spawn(run_with_config(config(&path))));
        timeout(Duration::from_secs(20), async {
            while !path.exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let info = connection_file::read(&path).unwrap();
        assert!(info.endpoints.iter().all(|endpoint| endpoint.port != usual));
        let first = authenticated_daemon_id(&path).await;

        // A free port is always available now, so only the locks and the
        // connection file keep this account to one service.
        assert!(matches!(
            ensure_singleton_with_config(config(&path)).await.unwrap(),
            Outcome::AlreadyRunning
        ));
        let other_runtime_dir = path.with_file_name("other-connection.json");
        assert!(matches!(
            ensure_singleton_with_config(config(&other_runtime_dir))
                .await
                .unwrap_err(),
            BootstrapError::RunDirBusy { .. }
        ));
        assert!(!other_runtime_dir.exists());
        assert_eq!(authenticated_daemon_id(&path).await, first);

        service.handle.abort();
        let _ = service.join().await;
    }

    #[tokio::test]
    async fn a_port_named_in_the_settings_or_environment_is_never_replaced() {
        let (_dir, path) = temp_connection_file_path("named-port-taken");
        let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = occupied.local_addr().unwrap().port();
        let settings = path.with_file_name("subc.jsonc");
        let configs = {
            let _env_lock = ENV_LOCK.lock().unwrap();
            let _port = EnvGuard::unset(SUBC_PORT_ENV);
            fs::write(&settings, r#"{ "version": 1 }"#).unwrap();
            assert!(
                BootstrapConfig::from_env_with_daemon_config_path(&settings)
                    .unwrap()
                    .port_is_unnamed
            );
            fs::write(&settings, format!(r#"{{ "version": 1, "port": {port} }}"#)).unwrap();
            let from_settings =
                BootstrapConfig::from_env_with_daemon_config_path(&settings).unwrap();
            fs::write(&settings, r#"{ "version": 1 }"#).unwrap();
            let _port = EnvGuard::set_str(SUBC_PORT_ENV, &port.to_string());
            let from_environment =
                BootstrapConfig::from_env_with_daemon_config_path(&settings).unwrap();
            [from_settings, from_environment]
        };

        for mut config in configs {
            config.connection_file_path = path.clone();
            let error = ensure_singleton_with_config(config).await.unwrap_err();
            assert!(
                matches!(&error, BootstrapError::Bind { port: refused, source, .. }
                    if *refused == port && source.kind() == io::ErrorKind::AddrInUse),
                "{error}"
            );
            assert!(!path.exists());
        }
    }

    #[tokio::test]
    async fn ephemeral_ipv6_collision_still_serves_ipv4() {
        let (listeners, endpoints) = bind_loopback_with(0, |port| async move {
            let occupied = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await?;
            let result = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await;
            drop(occupied);
            result
        })
        .await
        .expect("an incidental IPv6 collision must not prevent an ephemeral daemon from starting");
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].host, "127.0.0.1");
        TcpStream::connect((Ipv4Addr::LOCALHOST, endpoints[0].port))
            .await
            .unwrap();
        drop(listeners);
    }

    #[tokio::test]
    async fn unpublished_boot_holds_singleton_lock_until_publication() {
        let dir = ScratchDir::new("ul");
        let path = dir.join("c");
        let config = config_with_a_short_socket(BootstrapConfig::new(&path, 0));
        let bound = expect_bound(ensure_singleton_inner(config, false).await.unwrap());
        assert!(!path.exists());
        let contender = open_owner_only_lock(&start_lock_path(&path)).unwrap();
        assert!(
            matches!(FileExt::try_lock(&contender), Err(TryLockError::WouldBlock)),
            "an unpublished boot must keep its singleton claim"
        );
        drop(bound);
        FileExt::try_lock(&contender).unwrap();
    }

    #[tokio::test]
    async fn start_lock_drop_releases_claim_with_a_shared_file_description() {
        let dir = ScratchDir::new("sl");
        let path = dir.join("c");
        let config = config_with_a_short_socket(BootstrapConfig::new(&path, 0));
        let bound = expect_bound(ensure_singleton_inner(config, false).await.unwrap());
        // try_clone shares the open file description just as fork does,
        // without relying on the timing of another test's child spawn.
        let inherited = bound
            .publication_lock
            .as_ref()
            .unwrap()
            ._file
            .try_clone()
            .unwrap();
        let contender = open_owner_only_lock(&start_lock_path(&path)).unwrap();
        assert!(matches!(
            FileExt::try_lock(&contender),
            Err(TryLockError::WouldBlock)
        ));
        drop(bound);
        FileExt::try_lock(&contender).expect("dropping bootstrap releases even an inherited lock");
        drop(inherited);
    }

    #[tokio::test]
    async fn readiness_probe_requires_an_authenticating_server() {
        let dir = ScratchDir::new("unserved-readiness");
        let bound = expect_bound(
            ensure_singleton_inner(BootstrapConfig::new(dir.join("connection.json"), 0), false)
                .await
                .unwrap(),
        );
        assert!(matches!(
            verify_serving(&bound.connection_info).await,
            Err(BootstrapError::StartupNotServing)
        ));
    }

    /// A resumed daemon must survive readiness probes that fail at first, as
    /// they do while reconnecting clients crowd the inherited listener.
    #[tokio::test]
    async fn resumed_readiness_retries_failed_probes_until_one_succeeds() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let result = retry_until_serving(deadline, || {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if call < 3 {
                    Err(BootstrapError::StartupNotServing)
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "a later successful probe lets the resume continue"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn resumed_readiness_gives_up_at_the_resume_deadline() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(400);
        let result = retry_until_serving(deadline, || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Err(BootstrapError::StartupNotServing) }
        })
        .await;
        assert!(matches!(result, Err(BootstrapError::StartupNotServing)));
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        assert!(started.elapsed() < Duration::from_secs(2));

        // An attempt still running at the deadline is abandoned.
        let started = tokio::time::Instant::now();
        let result = retry_until_serving(started + Duration::from_millis(200), || {
            std::future::pending::<Result<(), BootstrapError>>()
        })
        .await;
        assert!(matches!(result, Err(BootstrapError::StartupNotServing)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn orphan_sweep_finishes_before_connection_file_publication() {
        use crate::live_children::{ExecutableIdentity, LiveChild};
        let dir = ScratchDir::new("pas");
        // A one-letter connection file name, and no long socket path: the sweep
        // this test covers runs before the local endpoint is bound, so a longer
        // name would only add a way for the test to fail on something else.
        let path = dir.join("c");
        let record = dir.join("live-children.json");
        let ready = dir.join("ready");
        let mut child = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "trap '' TERM; : > \"$0\"; read -r _",
                ready.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .env("XDG_DATA_HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .spawn()
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let observed = subc_os::Process::open(child.id())
            .unwrap()
            .unwrap()
            .observe()
            .unwrap();
        crate::live_children::write_record(
            &record,
            &[LiveChild {
                container: None,
                module_id: "old-sleep".into(),
                pid: child.id(),
                protocol: subc_control::ModuleProtocol::None,
                start_time: Some(observed.start_time),
                executable: observed.executable.map(ExecutableIdentity::from),
                cgroup_name: None,
            }],
        )
        .unwrap();
        let config = config_with_a_short_socket(BootstrapConfig::new(&path, 0))
            .with_live_children_record(&record);
        let daemon = tokio::spawn(run_with_config(config));
        timeout(Duration::from_secs(5), async {
            while !path.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(path.exists());
        let ended = child.try_wait().unwrap().is_some();
        if !ended {
            child.kill().unwrap();
        }
        child.wait().unwrap();
        if ended {
            assert!(matches!(probe_existing(&path).await.unwrap(), Probe::Live));
        }
        daemon.abort();
        let _ = daemon.await;
        assert!(
            ended,
            "the published daemon must not still owe its orphan sweep"
        );
    }

    /// Publishing the connection file fsyncs, which can take seconds on a busy
    /// disk, so the daemon must do it off the async worker thread. The hook
    /// blocks inside the write until another task on the same single-threaded
    /// runtime has run. Writing on the worker thread would starve that task: the
    /// hook then gives up after its deadline and the test fails, as it does if
    /// startup publishes without going through the hooked write at all.
    #[tokio::test(flavor = "current_thread")]
    async fn connection_file_publication_leaves_the_async_runtime_free() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_dir, path) = temp_connection_file_path("publish-off-runtime");
        let write_started = Arc::new(AtomicBool::new(false));
        let (progress_tx, progress_rx) = std::sync::mpsc::channel::<()>();
        let (verdict_tx, verdict_rx) = std::sync::mpsc::channel::<bool>();
        let hook_started = Arc::clone(&write_started);
        connection_file_write_hook::install(&path, move || {
            hook_started.store(true, Ordering::SeqCst);
            let progressed = progress_rx.recv_timeout(Duration::from_secs(5)).is_ok();
            let _ = verdict_tx.send(progressed);
        });
        // Signals only after the write has started, so a message can only come
        // from this task running while the write is still blocked.
        let ticker = tokio::spawn(async move {
            loop {
                if write_started.load(Ordering::SeqCst) {
                    let _ = progress_tx.send(());
                    return;
                }
                sleep(Duration::from_millis(5)).await;
            }
        });

        let daemon = tokio::spawn(run_with_config(BootstrapConfig::new(&path, 0)));
        let published = timeout(Duration::from_secs(15), async {
            while !path.exists() && !daemon.is_finished() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let daemon_exited = daemon.is_finished();
        daemon.abort();
        let daemon_result = daemon.await;
        ticker.abort();

        assert!(
            published.is_ok() && !daemon_exited,
            "the daemon must start and publish its connection file: {daemon_result:?}"
        );
        match verdict_rx.try_recv() {
            Ok(true) => {}
            Ok(false) => panic!(
                "no other task on the runtime ran while the connection file was being written: the write is blocking the async worker thread"
            ),
            Err(_) => panic!("startup published the connection file without the hooked write"),
        }
    }

    /// A write that never reports back must stop startup with an error naming
    /// the connection file, never be taken as published.
    #[tokio::test]
    async fn a_panicking_connection_file_write_fails_startup() {
        let (_dir, path) = temp_connection_file_path("publish-panics");
        connection_file_write_hook::install(&path, || {
            panic!("deliberate panic inside the connection-file write")
        });

        let error = timeout(
            Duration::from_secs(15),
            run_with_config(BootstrapConfig::new(&path, 0)),
        )
        .await
        .expect("startup must end once the write task fails")
        .expect_err("startup must fail when the connection-file write panics");

        assert!(
            matches!(&error, BootstrapError::ConnectionFileWrite { path: failed, .. } if failed == &path),
            "expected a connection-file write error, got {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(message.contains("panicked"), "{message}");
        assert!(!path.exists(), "no connection file may be published");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn nofile_raise_worker() {
        let Some(path) = std::env::var_os("SUBC_NOFILE_TEST_FILE") else {
            return;
        };
        let (_, hard) = rlimit::Resource::NOFILE.get().unwrap();
        rlimit::Resource::NOFILE.set(256, hard).unwrap();
        raise_nofile_limit_with_ceiling(Some(10240));
        std::fs::write(path, rlimit::Resource::NOFILE.get().unwrap().0.to_string()).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_nofile_raise_clamps_to_kernel_ceiling() {
        let dir = ScratchDir::new("nofile-ceiling");
        let result = dir.join("soft");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "bootstrap::tests::nofile_raise_worker"])
            .env("SUBC_NOFILE_TEST_FILE", &result)
            .env("XDG_DATA_HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let soft: u64 = std::fs::read_to_string(result).unwrap().parse().unwrap();
        assert!(
            soft > 256 && soft <= 10240,
            "the inherited limit must be raised within the kernel ceiling; got {soft}"
        );
    }

    #[tokio::test]
    async fn key_rotation_republishes_new_material_and_old_file_fails_auth() {
        let (_dir, path) = temp_connection_file_path("key-rotation");
        let first = expect_bound(ensure_singleton(&path, 0).await.unwrap());
        let old_info = first.connection_info.clone();
        let fixed_port = old_info.endpoints[0].port;
        drop(first.listeners);

        let second = expect_bound(ensure_singleton(&path, fixed_port).await.unwrap());
        let new_info = second.connection_info.clone();
        assert_ne!(old_info.key, new_info.key);
        assert_ne!(old_info.daemon_id, new_info.daemon_id);
        let server = start_server(second);

        let mut old_stream = connect_from_info(&old_info).await.unwrap();
        let old_auth = authenticate_client(&mut old_stream, &old_info, PROBE_AUTH_DEADLINE).await;
        assert!(
            old_auth.is_err(),
            "old key must not authenticate after restart"
        );

        let reread = connection_file::read(&path).unwrap();
        let mut new_stream = connect_from_info(&reread).await.unwrap();
        authenticate_client(&mut new_stream, &reread, PROBE_AUTH_DEADLINE)
            .await
            .unwrap();

        server.abort();
        let _ = server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn published_connection_file_permissions_are_owner_only() {
        let (_dir, path) = temp_connection_file_path("permissions");
        let bound = expect_bound(ensure_singleton(&path, 0).await.unwrap());

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        drop(bound.listeners);
    }

    /// A config with the socket in `dir`'s own short subdirectory.
    ///
    /// A Unix socket path is limited to just over a hundred bytes, and this
    /// harness's temporary directories use nearly all of that, so a test that
    /// boots a real daemon passes a short directory and a one-letter connection
    /// file name; anything longer makes the bind refuse. On Windows there is no
    /// socket path to keep short, so the config is returned unchanged.
    fn config_with_a_short_socket(config: BootstrapConfig) -> BootstrapConfig {
        let dir = config
            .connection_file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        #[cfg(unix)]
        let config = BootstrapConfig {
            connection_file_path: dir.join("c"),
            local_listener: LocalListenerConfig::in_socket_dir(dir.join("s")),
            ..config
        };
        #[cfg(not(unix))]
        let _ = dir;
        config
    }

    /// The shipped binary puts the socket in its own run directory. The file is
    /// named from the connection file's path, so a restart finds it again.
    #[cfg(unix)]
    #[test]
    fn the_daemon_binary_puts_its_socket_in_the_run_directory() {
        let _env_lock = ENV_LOCK.lock().unwrap();
        let root = ScratchDir::new("binary-local-socket");
        let data_home = root.join("data");
        let _data = EnvGuard::set("XDG_DATA_HOME", &data_home);
        let _config = EnvGuard::set("XDG_CONFIG_HOME", &root.join("config"));
        let _port = EnvGuard::unset(SUBC_PORT_ENV);

        let config = BootstrapConfig::from_env_for_daemon_binary().unwrap();

        let run_dir = data_home.join("cortexkit").join("run");
        assert_eq!(
            config.local_listener.configured_dir(),
            Some(run_dir.as_path()),
            "the binary serves from its run directory"
        );
        let socket = local_listener::socket_path_for(Some(&run_dir), &config.connection_file_path)
            .expect("the binary config names a directory");
        assert_eq!(socket.parent().unwrap(), run_dir);
        assert_eq!(
            socket.file_name().unwrap().to_string_lossy(),
            "subc.sock",
            "a fixed name: the run directory belongs to one data home"
        );
    }

    /// An in-process daemon that names no directory serves TCP only: it publishes
    /// no local endpoint, creates nothing under the data home, and says nothing is
    /// unavailable, because nothing was asked for.
    /// The environment lock covers only the setup: the daemon under test reads
    /// its data home from the process environment while it boots, and holding
    /// the lock across that await would block every other test that sets one.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_in_process_daemon_without_a_configured_directory_serves_no_local_endpoint() {
        let root = ScratchDir::new("in-process-no-local-socket");
        let data_home = root.join("data");
        fs::create_dir_all(&data_home).unwrap();
        let connection_path = root.join("c");
        let _data;
        let _config;
        let _port;
        {
            let _env_lock = ENV_LOCK.lock().unwrap();
            _data = EnvGuard::set("XDG_DATA_HOME", &data_home);
            _config = EnvGuard::set("XDG_CONFIG_HOME", &root.join("config"));
            _port = EnvGuard::unset(SUBC_PORT_ENV);
        }

        let bound = expect_bound(ensure_singleton(&connection_path, 0).await.unwrap());

        assert!(bound.local_endpoint.is_none());
        assert!(bound.local_endpoint_unavailable.is_none());
        let published = connection_file::read_with_local_endpoint(&connection_path).unwrap();
        assert!(published.local_endpoint.is_none());
        assert!(
            local_listener::socket_path_for(None, &connection_path).is_none(),
            "no configured directory, no socket"
        );
        let mut leftovers = Vec::new();
        let mut pending = vec![data_home.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(path.clone());
                }
                if entry.file_name().to_string_lossy().ends_with(".sock") {
                    leftovers.push(path);
                }
            }
        }
        assert!(
            leftovers.is_empty(),
            "an in-process daemon must not create a socket in the data home: {leftovers:?}"
        );
    }

    /// A local endpoint that cannot be bound does not stop the daemon: it keeps
    /// serving TCP, publishes no local endpoint, and reports the reason where an
    /// operator reads daemon facts. Every module stays up for a feature nothing
    /// has to use.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_whose_socket_path_is_too_long_still_serves_tcp() {
        let dir = ScratchDir::new("tcp-only");
        let canonical = std::fs::canonicalize(&dir).unwrap();
        let connection_path = canonical.join("c");
        // The socket directory is deep enough that the socket's path is over the
        // Unix socket limit, so binding it must fail.
        let deep = canonical.join("x".repeat(80));
        fs::create_dir(&deep).unwrap();
        fs::set_permissions(&deep, fs::Permissions::from_mode(0o700)).unwrap();
        let config =
            BootstrapConfig::new(&connection_path, 0).with_local_listener_socket_dir(&deep);
        let bound = expect_bound(ensure_singleton_with_config(config).await.unwrap());
        assert!(
            bound.local_endpoint.is_none(),
            "a socket that cannot be bound is not published"
        );
        assert!(
            bound
                .local_endpoint_unavailable
                .as_deref()
                .is_some_and(|reason| reason.contains("too long")),
            "{:?}",
            bound.local_endpoint_unavailable
        );
        let published = connection_file::read_with_local_endpoint(&connection_path).unwrap();
        assert!(published.local_endpoint.is_none());
        assert!(
            !published.info.endpoints.is_empty(),
            "TCP is still published"
        );

        // The daemon serves TCP as usual.
        let server = start_server(bound);
        let info = connection_file::read(&connection_path).unwrap();
        let mut client = connect_from_info(&info).await.unwrap();
        authenticate_client(&mut client, &info, PROBE_AUTH_DEADLINE)
            .await
            .expect("a TCP client still completes the handshake");
        server.abort();
        let _ = server.await;
    }

    /// The published file names the local endpoint the daemon actually serves,
    /// and a client that trusts the file completes the handshake over it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn published_connection_file_names_the_served_local_endpoint() {
        let (_dir, path) = temp_connection_file_path("local-endpoint");
        // The socket goes in the system temporary directory rather than inside
        // the harness's own directory, whose long lockdown-sandbox path leaves
        // no room inside the Unix socket path limit.
        let short_socket_dir = std::env::temp_dir().join(format!("subc-bt-{}", std::process::id()));
        let config =
            BootstrapConfig::new(&path, 0).with_local_listener_socket_dir(&short_socket_dir);
        let bound = expect_bound(ensure_singleton_with_config(config).await.unwrap());
        let endpoint = connection_file::read_with_local_endpoint(&path)
            .unwrap()
            .local_endpoint
            .expect("the daemon serves a local endpoint, so the file names it");
        assert_eq!(Some(&endpoint), bound.local_endpoint.as_ref());
        let LocalEndpoint::Unix { path: socket_path } = &endpoint else {
            panic!("a Unix daemon publishes a socket path");
        };
        assert_eq!(socket_path.parent().unwrap(), short_socket_dir);
        assert_eq!(
            fs::metadata(socket_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let router = Arc::new(Router::with_default_self_handler());
        let auth = auth_for(&bound.connection_info);
        let server = tokio::spawn(serve_local_listener(
            bound.local_listener.expect("the local listener is bound"),
            router,
            auth,
        ));
        let mut client = tokio::net::UnixStream::connect(socket_path).await.unwrap();
        authenticate_client(&mut client, &bound.connection_info, Duration::from_secs(5))
            .await
            .expect("a socket client completes the same handshake as a TCP client");

        server.abort();
        drop(bound.listeners);
    }

    /// A configured directory that is not a directory refuses at bind rather
    /// than publishing an endpoint nothing serves.
    #[cfg(unix)]
    #[test]
    fn a_socket_directory_that_is_a_file_refuses() {
        let dir = ScratchDir::new("local-listener-file-as-dir");
        let file = dir.join("not-a-directory");
        fs::write(&file, b"x").unwrap();
        let error = local_listener::bind(
            &LocalListenerConfig::in_socket_dir(file),
            &dir.join("connection.json"),
        )
        .expect_err("a path that is not a directory cannot hold the socket");
        assert!(matches!(error, ServerError::LocalAccept { .. }), "{error}");
    }

    /// The socket sits directly in the configured directory under one fixed
    /// name, and a directory that would put the path over the platform limit is
    /// refused rather than shortened around.
    #[cfg(unix)]
    #[test]
    fn the_socket_path_stays_within_the_unix_limit() {
        let run_dir = PathBuf::from("/tmp/short-run");
        assert!(
            local_listener::socket_path_for(None, &run_dir.join("one.json")).is_none(),
            "no configured directory means no socket"
        );
        let socket = local_listener::socket_path_for(Some(&run_dir), &run_dir.join("one.json"))
            .expect("a configured directory gets a socket");
        assert_eq!(socket, run_dir.join("subc.sock"));
        assert_eq!(
            socket,
            local_listener::socket_path_for(Some(&run_dir), &run_dir.join("two.json")).unwrap(),
            "the name does not come from the connection file"
        );

        let deep = PathBuf::from(format!("/tmp/{}", "x".repeat(60)));
        let long = local_listener::socket_path_for(Some(&deep), &deep.join("conn.json"))
            .expect("a configured directory gets a socket");
        assert!(
            long.as_os_str().len() < 104,
            "{} is {} bytes",
            long.display(),
            long.as_os_str().len()
        );
    }
}
