use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use subc_client_rs::{
    CallOptions, ConfigModulesResponse, ConnectionState, ConsumerOptions, SubcConsumer,
    SupervisorListResponse,
};
use subc_control::{
    CatalogEntry, StderrTail, SupervisorHealthProbeReply, SupervisorHealthReport, TerminalHistory,
};
use subc_daemon::daemon_config;
use subc_os::{host::DiskSpace, ResourceUsage};
use subc_protocol::{BindIdentity, RouteTarget};
use subc_transport::connection_file;
use tokio::{
    runtime::Handle,
    sync::{oneshot, Notify},
};

use crate::{
    setup::{
        self,
        inspected_network::Obstacle,
        runtime::{self, RuntimePlatform, SystemCommandRunner},
    },
    stack::{self, manager::Job, named_port::PortConflict, MarkerState},
    window::{
        journal,
        sweep::{SweepReport, PROBE_BUDGET},
        update::UpdateMetadata,
        RevertResult, Windows,
    },
};

use super::{
    report::LogTailRecord,
    stack_checks::Binary,
    window_checks::{WindowRow, WindowScan},
    ProcessEntry,
};

#[derive(Default)]
pub(crate) struct DescribeOutcome {
    pub(crate) answered: bool,
    pub(crate) connection_pid_hint: Option<u32>,
    pub(crate) override_path: Option<PathBuf>,
}

pub(crate) trait DoctorHost: Send + Sync + 'static {
    fn binaries(&self) -> Result<[Binary; 2], String>;
    fn binary_present(&self, path: &Path) -> Result<bool, String>;
    fn versions(&self) -> Result<BTreeMap<String, String>, String>;
    /// Installed programs for local MCP servers that are missing or changed.
    fn damaged_programs(&self) -> Result<Vec<setup::DamagedProgram>, String> {
        Ok(Vec::new())
    }
    fn manager(&self) -> (Result<Job, String>, MarkerState);
    /// Why the stopped service can't start: see `stack::named_port::conflict`.
    fn port_in_use(&self) -> Option<PortConflict> {
        None
    }
    fn message_bus_port_in_use(&self) -> Option<(u16, Option<String>)> {
        None
    }
    fn process_entry(&self, pid: u32) -> Option<ProcessEntry>;
    fn process_start_time_ms(&self, pid: u32) -> Option<u64>;
    fn process_start_time(&self, pid: u32) -> Option<u64>;
    fn resource_usage(&self, pid: u32) -> Option<ResourceUsage>;
    fn wait_for_cpu_sample(&self) {
        thread::sleep(Duration::from_secs(3));
    }
    fn data_directory(&self) -> Result<PathBuf, String>;
    /// Reads one supervised module's own log files for the private report.
    /// Runs on dedicated local workers, never on the module RPC workers.
    fn module_log_tail(&self, module_id: &str, deadline: Instant) -> LogTailRecord {
        super::module_log::read(self.data_directory(), module_id, deadline)
    }
    fn settings_directory(&self) -> Option<PathBuf>;
    fn local_connection_file(&self) -> Result<Option<PathBuf>, String>;
    fn disk_space(&self, path: &Path) -> Option<DiskSpace>;
    fn platform(&self) -> setup::runtime::RuntimePlatform {
        setup::runtime::RuntimePlatform::current()
    }
    /// What keeps "Verify it's you" from being asked on this computer, if anything.
    fn operator_prompt(&self) -> Option<setup::operator_prompt::Missing> {
        None
    }
    /// Whether other programs may look into a running one here, although Linux could
    /// keep them from it: `Some(true)` when Alfonso, which needs that, is installed.
    fn programs_unprotected(&self) -> Option<bool> {
        None
    }
    /// Unix milliseconds when a pending account deletion executes, read from
    /// the installed `ck-account` before `deadline`. `None` in every other case.
    fn pending_account_deletion(&self, _deadline: Instant) -> Option<u64> {
        None
    }
    /// Whether settings protection is on, or why not. It turns nothing on.
    fn settings_protection(
        &self,
        _connection: Option<&Path>,
    ) -> setup::settings_protection::Standing {
        setup::settings_protection::Standing::Unknown
    }
    fn macos_too_old(&self) -> Option<setup::MacosTooOld> {
        None
    }
    /// Whether the installed programs are for x64 and the processor is an Arm one.
    fn programs_emulated(&self) -> bool {
        false
    }
    /// What stands between CortexKit and the internet here, if anything.
    fn network(&self) -> Option<Obstacle> {
        None
    }
    /// The sentence about a proxy in CortexKit's settings that can't be used.
    fn unusable_proxy_setting(&self) -> Option<String> {
        None
    }
    /// The proxy that this terminal has and CortexKit's parts don't.
    fn proxy_only_here(&self) -> Option<setup::proxy::OfTerminal> {
        None
    }
    fn sweep_windows(&self) -> Result<SweepReport, String>;
    fn windows(&self) -> WindowScan;
    fn configured_modules(&self) -> Result<Vec<String>, String>;
    /// The program that the settings name for `module`, if they give its full path.
    /// Installed modules whose app is missing or was changed.
    fn damaged_apps(&self) -> Result<Vec<setup::DamagedApp>, String> {
        Ok(Vec::new())
    }
    fn module_program(&self, _module: &str) -> Option<PathBuf> {
        None
    }
    fn describe(
        &self,
        path: Option<&Path>,
        deadline: Instant,
        hint: &dyn Fn(u32),
    ) -> RpcResult<Arc<dyn DoctorDaemon>>;
    fn undo_update(&self, id: &str) -> RevertResult;
}

pub(crate) type RpcResult<T> = Result<T, RpcError>;

#[derive(Debug)]
pub(crate) enum RpcError {
    Failed(String),
    Refused(String, cortexkit_causes::Causes),
    TimedOut,
    ConnectionLost,
}

impl From<subc_client_rs::CallError> for RpcError {
    fn from(error: subc_client_rs::CallError) -> Self {
        if let subc_client_rs::CallError::Module(body) = &error {
            if let Some(causes) = body
                .detail
                .as_ref()
                .and_then(cortexkit_causes::Causes::from_detail)
            {
                return Self::Refused(error.to_string(), causes);
            }
        }
        Self::Failed(error.to_string())
    }
}

impl From<String> for RpcError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<std::convert::Infallible> for RpcError {
    fn from(error: std::convert::Infallible) -> Self {
        match error {}
    }
}

/// Whether the settings match a safety level, or the person has approved values
/// of their own.
#[doc(hidden)]
pub fn safety_level_is_in_force(levels: &subc_client_rs::ConfigSafetyLevelsResponse) -> bool {
    levels.stamped || levels.matches.is_some() || levels.entries.is_empty()
}

/// What the service says about its safety level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SafetyLevelState {
    /// The settings match a level, or the person has approved values of their own,
    /// which only another approval can change.
    #[default]
    InForce,
    /// Nobody has set one, and the settings match none.
    NeverSet,
    /// The service answers no question about settings from this account.
    Refused,
}

pub(crate) enum SetEnabledError {
    Reply(String, Option<cortexkit_causes::Causes>),
    /// The daemon could ask nobody whether it's them. The sentence says why.
    NotAsked(&'static str, Option<cortexkit_causes::Causes>),
    Rpc(RpcError),
}

pub(super) fn set_enabled_refusal(body: subc_protocol::ErrorBody) -> SetEnabledError {
    let presence = subc_protocol::error_codes::OPERATOR_PRESENCE_UNAVAILABLE;
    let not_asked = (body.code == presence)
        .then(|| subc_control::operator_prompt::refusal_sentence_in(body.detail.as_ref()))
        .flatten();
    let causes = body
        .detail
        .as_ref()
        .and_then(cortexkit_causes::Causes::from_detail);
    match not_asked {
        Some(why) => SetEnabledError::NotAsked(why, causes),
        None => SetEnabledError::Reply(body.code, causes),
    }
}

pub(crate) type SettingNotes =
    std::collections::BTreeMap<String, Vec<subc_control::config::ConfigSettingNote>>;

pub(crate) trait DoctorDaemon: Send + Sync + 'static {
    fn list(&self, deadline: Instant) -> RpcResult<SupervisorListResponse>;
    fn doctor_capabilities(&self, deadline: Instant) -> RpcResult<BTreeSet<String>>;
    fn health(&self, deadline: Instant) -> RpcResult<Vec<SupervisorHealthReport>>;
    fn config_modules(&self, _deadline: Instant) -> RpcResult<ConfigModulesResponse> {
        Err(RpcError::Failed("unsupported".into()))
    }
    fn mcp_settings(&self, _deadline: Instant) -> RpcResult<serde_json::Value> {
        Err(RpcError::Failed("unsupported".into()))
    }
    /// `setting_notes` of `config.status`, by module.
    fn setting_notes(&self, _deadline: Instant) -> RpcResult<SettingNotes> {
        Ok(SettingNotes::new())
    }
    fn safety_level(&self, _deadline: Instant) -> RpcResult<SafetyLevelState> {
        Err(RpcError::Failed("unsupported".into()))
    }
    /// The module catalog. It carries the names modules declare for people and
    /// whether the daemon recognises each running program.
    fn catalog(&self, _deadline: Instant) -> RpcResult<Vec<CatalogEntry>> {
        Ok(Vec::new())
    }
    fn callosum_devices(&self, deadline: Instant) -> RpcResult<serde_json::Value>;
    fn hub_reconcile_status(&self, _deadline: Instant) -> RpcResult<serde_json::Value> {
        Err(RpcError::Failed("unsupported".into()))
    }
    fn terminals(&self, module: &str, deadline: Instant) -> RpcResult<TerminalHistory>;
    fn stderr_tail(
        &self,
        module: &str,
        max_lines: u32,
        max_bytes: u32,
        deadline: Instant,
    ) -> RpcResult<StderrTail>;

    fn set_enabled(
        &self,
        _module: &str,
        _enabled: bool,
        _deadline: Instant,
    ) -> Result<bool, SetEnabledError> {
        Err(SetEnabledError::Rpc(RpcError::Failed("unsupported".into())))
    }
}

pub(super) struct SystemHost {
    pub(super) call_timeout: Duration,
}

impl Default for SystemHost {
    fn default() -> Self {
        Self {
            call_timeout: Duration::from_secs(4),
        }
    }
}

impl DoctorHost for SystemHost {
    fn binaries(&self) -> Result<[Binary; 2], String> {
        let root = setup::data_directory()?;
        let binary_home = root.join("bin");
        let platform = RuntimePlatform::current();
        let daemon = runtime::runtime_paths(platform, &binary_home, &setup::user_home()?).daemon;
        let sign = platform == RuntimePlatform::Macos;
        let bundle = sign.then(|| daemon.ancestors().nth(3).unwrap_or(&daemon).to_path_buf());
        Ok([
            Binary {
                name: "ck-subc",
                signature: bundle,
                path: daemon,
                legacy_path: None,
            },
            Binary::ck(&root, sign),
        ])
    }

    fn binary_present(&self, path: &Path) -> Result<bool, String> {
        match fs::metadata(path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    fn versions(&self) -> Result<BTreeMap<String, String>, String> {
        Ok(setup::dashboard_installed_binaries()?
            .into_iter()
            .map(|(binary, info)| (binary, info.version))
            .collect())
    }

    fn damaged_programs(&self) -> Result<Vec<setup::DamagedProgram>, String> {
        setup::damaged_programs()
    }

    fn damaged_apps(&self) -> Result<Vec<setup::DamagedApp>, String> {
        setup::damaged_apps()
    }

    fn manager(&self) -> (Result<Job, String>, MarkerState) {
        match setup::data_directory() {
            Ok(root) => stack::observe_manager_and_marker(
                RuntimePlatform::current(),
                &mut SystemCommandRunner,
                &root,
            ),
            Err(error) => (Err(error), MarkerState::Unknown),
        }
    }

    fn port_in_use(&self) -> Option<PortConflict> {
        stack::named_port::conflict(&daemon_config::default_config_path())
    }

    fn message_bus_port_in_use(&self) -> Option<(u16, Option<String>)> {
        setup::occupied_message_bus_port(&self.data_directory().ok()?)
    }

    fn process_entry(&self, pid: u32) -> Option<ProcessEntry> {
        subc_os::Process::open(pid)
            .ok()
            .flatten()
            .map(|_| ProcessEntry {
                pid,
                start_time_ms: subc_os::process_start_time_ms(pid),
            })
    }

    fn process_start_time_ms(&self, pid: u32) -> Option<u64> {
        subc_os::process_start_time_ms(pid)
    }

    fn process_start_time(&self, pid: u32) -> Option<u64> {
        subc_os::start_time(pid)
    }

    fn resource_usage(&self, pid: u32) -> Option<ResourceUsage> {
        subc_os::resource_usage(pid)
    }

    fn data_directory(&self) -> Result<PathBuf, String> {
        setup::data_directory()
    }

    fn settings_directory(&self) -> Option<PathBuf> {
        daemon_config::default_config_path()
            .parent()
            .map(Path::to_owned)
    }

    fn local_connection_file(&self) -> Result<Option<PathBuf>, String> {
        for path in connection_file::discovery_candidates(None, None) {
            match fs::symlink_metadata(&path) {
                Ok(_) => return Ok(Some(path)),
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(format!("{}: {error}", path.display())),
            }
        }
        Ok(None)
    }

    fn disk_space(&self, path: &Path) -> Option<DiskSpace> {
        subc_os::host::disk_space(path)
    }

    fn operator_prompt(&self) -> Option<setup::operator_prompt::Missing> {
        setup::operator_prompt::missing_for_doctor()
    }

    fn programs_unprotected(&self) -> Option<bool> {
        use setup::app_protection::{app_is_installed, read, Protection};
        (read() == Protection::Off).then(app_is_installed)
    }

    fn pending_account_deletion(&self, deadline: Instant) -> Option<u64> {
        super::account_checks::pending_deletion(deadline)
    }

    fn settings_protection(
        &self,
        connection: Option<&Path>,
    ) -> setup::settings_protection::Standing {
        setup::settings_protection::standing(connection)
    }

    fn macos_too_old(&self) -> Option<setup::MacosTooOld> {
        setup::macos_too_old()
    }

    fn programs_emulated(&self) -> bool {
        setup::programs_emulated()
    }

    fn network(&self) -> Option<Obstacle> {
        setup::inspected_network::find()
    }

    fn unusable_proxy_setting(&self) -> Option<String> {
        setup::proxy::unusable_setting()
    }

    fn proxy_only_here(&self) -> Option<setup::proxy::OfTerminal> {
        setup::proxy::only_of_terminal()
    }

    fn sweep_windows(&self) -> Result<SweepReport, String> {
        let root = self.data_directory()?;
        if !root
            .try_exists()
            .map_err(|error| format!("{}: {error}", root.display()))?
        {
            return Ok(SweepReport::default());
        }
        Windows::at(&root, None)
            .map_err(|error| error.message)?
            .sweep(PROBE_BUDGET, false)
    }

    fn windows(&self) -> WindowScan {
        let mut scan = WindowScan::default();
        scan.rows = read_windows(self.data_directory(), || {
            let windows = Windows::discover(None).map_err(|error| error.message)?;
            scan.intentionally_stopped = windows.root().join("stack-stopped").exists();
            Ok(windows
                .disk_rows()
                .into_iter()
                .map(|row| {
                    let mut liveness = row.owner_liveness;
                    let snapshot = row.row.and_then(|snapshot| {
                        let id = &snapshot.id;
                        let sidecar = journal::dir(windows.root(), id)
                            .and_then(|directory| UpdateMetadata::read(&directory))
                            .map_err(|error| (id.clone(), error))?;
                        if let Some(meta) = sidecar {
                            if liveness.is_none() && meta.finished_ms.is_none() {
                                liveness = meta.owner.as_ref().map(journal::Owner::liveness);
                            }
                            scan.metadata.insert(id.clone(), meta);
                        }
                        Ok(snapshot)
                    });
                    (snapshot, liveness)
                })
                .collect())
        });
        scan
    }

    fn configured_modules(&self) -> Result<Vec<String>, String> {
        Ok(daemon_config::load(daemon_config::default_config_path())
            .map_err(|error| error.to_string())?
            .into_iter()
            .flat_map(|config| config.modules)
            .map(|module| module.module_id)
            .collect())
    }

    fn module_program(&self, module: &str) -> Option<PathBuf> {
        daemon_config::load(daemon_config::default_config_path())
            .ok()??
            .modules
            .into_iter()
            .find(|entry| entry.module_id == module)
            .map(|entry| entry.program)
            .filter(|program| program.is_absolute())
    }

    fn describe(
        &self,
        path: Option<&Path>,
        deadline: Instant,
        hint: &dyn Fn(u32),
    ) -> RpcResult<Arc<dyn DoctorDaemon>> {
        match connection_file::discover(path) {
            Ok(found) => {
                hint(found.info.pid);
                SystemDaemon::connect(found.path, deadline, self.call_timeout)
                    .map(|daemon| daemon as Arc<dyn DoctorDaemon>)
            }
            Err(error) => {
                // Even a file with an unsupported wire version can supply a PID hint.
                for candidate in connection_file::discovery_candidates(path, None) {
                    if Instant::now() >= deadline {
                        break;
                    }
                    if let Ok(info) = connection_file::read(candidate) {
                        hint(info.pid);
                        break;
                    }
                }
                Err(RpcError::Failed(error.to_string()))
            }
        }
    }

    fn undo_update(&self, id: &str) -> RevertResult {
        // Undo makes synchronous daemon queries that run their own Tokio runtime.
        thread::scope(|scope| {
            scope
                .spawn(|| match Windows::discover(None) {
                    Ok(windows) => windows.undo_offered_update(id),
                    Err(error) => RevertResult::undo_refusal(error.message),
                })
                .join()
                .expect("update undo worker panicked")
        })
    }
}

pub(super) fn read_windows(
    data: Result<PathBuf, String>,
    discover: impl FnOnce() -> Result<Vec<WindowRow>, String>,
) -> Vec<WindowRow> {
    let rows = data.and_then(|path| match path.try_exists() {
        Ok(false) => Ok(Vec::new()),
        Ok(true) => discover(),
        Err(error) => Err(format!("{}: {error}", path.display())),
    });
    rows.unwrap_or_else(|error| vec![(Err(("windows".into(), error)), None)])
}

#[derive(Default)]
pub(super) struct ConnectionFence {
    dropped: AtomicBool,
    notify: Notify,
}

impl ConnectionFence {
    pub(super) fn drop_observed(&self) {
        self.dropped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn lost(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    pub(super) async fn read<T, E: Into<RpcError>>(
        &self,
        deadline: Instant,
        read: impl Future<Output = Result<T, E>>,
    ) -> RpcResult<T> {
        let dropped = self.notify.notified();
        tokio::pin!(dropped);
        dropped.as_mut().enable();
        if self.lost() {
            return Err(RpcError::ConnectionLost);
        }
        if Instant::now() >= deadline {
            return Err(RpcError::TimedOut);
        }
        let result = tokio::select! {
            biased;
            () = &mut dropped => return Err(RpcError::ConnectionLost),
            result = tokio::time::timeout_at(deadline.into(), read) => result,
        };
        if self.lost() {
            return Err(RpcError::ConnectionLost);
        }
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(RpcError::TimedOut),
        }
    }
}

struct SystemDaemon {
    consumer: Arc<SubcConsumer>,
    connection_file: PathBuf,
    consumer_options: ConsumerOptions,
    fence: Arc<ConnectionFence>,
    runtime: Handle,
    _stay_open: oneshot::Sender<()>,
}

impl SystemDaemon {
    fn connect(path: PathBuf, deadline: Instant, call_timeout: Duration) -> RpcResult<Arc<Self>> {
        let (reply, result) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = reply.send(Err(RpcError::Failed(error.to_string())));
                    return;
                }
            };
            runtime.block_on(async move {
                let daemon = Self::open(&path, deadline, call_timeout).await;
                match daemon {
                    Ok((connection, lifetime)) => {
                        if reply.send(Ok(Arc::new(connection))).is_ok() {
                            let _ = lifetime.await;
                        }
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            });
        });
        receive_rpc(result, deadline)
    }

    async fn open(
        path: &Path,
        deadline: Instant,
        call_timeout: Duration,
    ) -> RpcResult<(Self, oneshot::Receiver<()>)> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RpcError::TimedOut);
        }
        let opts = ConsumerOptions {
            handshake_timeout: Duration::from_secs(2),
            call_timeout,
            ..ConsumerOptions::default()
        };
        // The SDK uses the same timeout for all calls on a connection. Give the
        // initial describe the diagnostic budget; each later read is still
        // bounded by its own deadline in doctor.
        let diagnostic_opts = ConsumerOptions {
            handshake_timeout: remaining,
            call_timeout: call_timeout.max(remaining),
            ..opts.clone()
        };
        let consumer = tokio::time::timeout_at(
            deadline.into(),
            SubcConsumer::connect(path, diagnostic_opts),
        )
        .await
        .map_err(|_| RpcError::TimedOut)?
        .map_err(|error| RpcError::Failed(error.to_string()))?;
        let fence = Arc::new(ConnectionFence::default());
        let observed = Arc::clone(&fence);
        // The SDK may reconnect in the background. This pass never uses that
        // connection, and dropping the consumer ends any reconnect attempt.
        consumer.on_connection_state(move |state| {
            if matches!(state, ConnectionState::Dropped) {
                observed.drop_observed();
            }
        });
        fence.read(deadline, consumer.server_describe()).await?;
        let (stay_open, lifetime) = oneshot::channel();
        Ok((
            Self {
                consumer: Arc::new(consumer),
                connection_file: path.to_owned(),
                consumer_options: opts,
                fence,
                runtime: Handle::current(),
                _stay_open: stay_open,
            },
            lifetime,
        ))
    }

    fn request<T, F, E>(
        &self,
        deadline: Instant,
        call: impl FnOnce(Arc<SubcConsumer>) -> F + Send + 'static,
    ) -> RpcResult<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, E>> + Send + 'static,
        E: Into<RpcError>,
    {
        let (reply, result) = mpsc::sync_channel(1);
        let consumer = Arc::clone(&self.consumer);
        let fence = Arc::clone(&self.fence);
        self.runtime.spawn(async move {
            let result = fence
                .read(deadline, async move { call(consumer).await })
                .await;
            let _ = reply.send(result);
        });
        receive_rpc(result, deadline)
    }

    /// A call that reads settings. The service answers those only to the user
    /// it runs as, and it knows a caller's user on the local socket or pipe,
    /// not on doctor's usual TCP connection.
    fn settings_read<T, F>(
        &self,
        deadline: Instant,
        call: impl FnOnce(SubcConsumer) -> F + Send + 'static,
    ) -> RpcResult<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        let path = self.connection_file.clone();
        let opts = self.consumer_options.clone();
        self.request(deadline, move |_| async move {
            let local = SubcConsumer::connect_local(&path, opts)
                .await
                .map_err(|error| error.to_string())?;
            call(local).await
        })
    }
}

impl DoctorDaemon for SystemDaemon {
    fn mcp_settings(&self, deadline: Instant) -> RpcResult<serde_json::Value> {
        self.settings_read(deadline, |local| async move {
            local
                .config_show(crate::mcp_apps::SETTINGS_MODULE, None, None)
                .await
                .map(|view| view.effective)
                .map_err(|error| error.to_string())
        })
    }

    fn list(&self, deadline: Instant) -> RpcResult<SupervisorListResponse> {
        self.request(deadline, |consumer| async move {
            consumer.supervisor_list().await
        })
    }

    fn doctor_capabilities(&self, deadline: Instant) -> RpcResult<BTreeSet<String>> {
        self.request(deadline, |consumer| async move {
            let catalog = consumer.catalog_list().await?;
            Ok::<_, subc_client_rs::CallError>(
                catalog
                    .modules
                    .into_iter()
                    .filter(declares_doctor)
                    .map(|entry| entry.module_id)
                    .collect(),
            )
        })
    }

    fn health(&self, deadline: Instant) -> RpcResult<Vec<SupervisorHealthReport>> {
        self.request(deadline, move |consumer| async move {
            let cached = consumer.supervisor_health_reports().await?.into_modules();
            // The answers can be half a minute old, and a part that has just started
            // looks fine until it's asked again.
            let limit = deadline.saturating_duration_since(Instant::now()) / 2;
            let ask = |id: String| {
                let consumer = Arc::clone(&consumer);
                async move { consumer.supervisor_health_probe_reply(id).await.ok() }
            };
            Ok::<_, subc_client_rs::CallError>(asked_now(cached, limit, ask).await)
        })
    }

    fn config_modules(&self, deadline: Instant) -> RpcResult<ConfigModulesResponse> {
        self.settings_read(deadline, |local| async move {
            local
                .config_modules()
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn setting_notes(&self, deadline: Instant) -> RpcResult<SettingNotes> {
        self.settings_read(deadline, |local| async move {
            local
                .config_status()
                .await
                .map(|status| status.setting_notes)
                .map_err(|error| error.to_string())
        })
    }

    fn safety_level(&self, deadline: Instant) -> RpcResult<SafetyLevelState> {
        self.settings_read(deadline, |local| async move {
            match local.config_safety_levels().await {
                Ok(levels) if safety_level_is_in_force(&levels) => Ok(SafetyLevelState::InForce),
                Ok(_) => Ok(SafetyLevelState::NeverSet),
                Err(subc_client_rs::CallError::Module(body)) if body.code == "owner_required" => {
                    Ok(SafetyLevelState::Refused)
                }
                Err(error) => Err(error.to_string()),
            }
        })
    }

    fn catalog(&self, deadline: Instant) -> RpcResult<Vec<CatalogEntry>> {
        self.request(deadline, |consumer| async move {
            consumer.catalog_list().await.map(|catalog| catalog.modules)
        })
    }

    fn callosum_devices(&self, deadline: Instant) -> RpcResult<serde_json::Value> {
        self.request(deadline, move |consumer| async move {
            let reply = consumer
                .call(
                    RouteTarget::ManagementSurface {
                        module_id: setup::callosum::MODULE.into(),
                    },
                    BindIdentity::new("ck", "doctor"),
                    serde_json::to_vec(
                        &serde_json::json!({"method": setup::callosum::DEVICES_READ, "params": {}}),
                    )
                    .expect("the Callosum request encodes"),
                    CallOptions {
                        timeout: deadline.saturating_duration_since(Instant::now()),
                        ..CallOptions::default()
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            serde_json::from_slice(&reply).map_err(|error| error.to_string())
        })
    }

    fn hub_reconcile_status(&self, deadline: Instant) -> RpcResult<serde_json::Value> {
        self.request(deadline, move |consumer| async move {
            let reply = consumer
                .call(
                    RouteTarget::ManagementSurface {
                        module_id: "entorhinal".into(),
                    },
                    BindIdentity::new("ck", "doctor"),
                    br#"{"method":"hub.reconcile_status","params":{}}"#.to_vec(),
                    CallOptions {
                        timeout: deadline.saturating_duration_since(Instant::now()),
                        ..CallOptions::default()
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            serde_json::from_slice(&reply).map_err(|error| error.to_string())
        })
    }

    fn terminals(&self, module: &str, deadline: Instant) -> RpcResult<TerminalHistory> {
        let module = module.to_owned();
        self.request(deadline, move |consumer| async move {
            consumer.supervisor_terminals(module).await
        })
    }

    fn stderr_tail(
        &self,
        module: &str,
        max_lines: u32,
        max_bytes: u32,
        deadline: Instant,
    ) -> RpcResult<StderrTail> {
        let module = module.to_owned();
        self.request(deadline, move |consumer| async move {
            consumer
                .supervisor_stderr_tail(module, Some(max_lines), Some(max_bytes))
                .await
                .map(|response| response.tail)
        })
    }

    fn set_enabled(
        &self,
        module: &str,
        enabled: bool,
        deadline: Instant,
    ) -> Result<bool, SetEnabledError> {
        let module = module.to_owned();
        // Keep an actual daemon Error frame separate from a locally failed call:
        // only the former proves the daemon is done handling the request.
        let result = self
            .request(deadline, move |consumer| async move {
                Ok::<_, std::convert::Infallible>(
                    consumer.supervisor_set_enabled(module, enabled).await,
                )
            })
            .map_err(SetEnabledError::Rpc)?;
        match result {
            Ok(ack) => Ok(ack.applied),
            Err(subc_client_rs::CallError::Module(body)) => Err(set_enabled_refusal(body)),
            Err(error)
                if matches!(
                    error.outcome_cause(),
                    Some(subc_client_rs::OutcomeUnknownCause::ConnectionFailed)
                ) =>
            {
                Err(SetEnabledError::Rpc(RpcError::ConnectionLost))
            }
            Err(error)
                if matches!(
                    error.outcome_cause(),
                    Some(subc_client_rs::OutcomeUnknownCause::Deadline)
                ) =>
            {
                Err(SetEnabledError::Rpc(RpcError::TimedOut))
            }
            Err(_) => Err(SetEnabledError::Rpc(RpcError::Failed(
                "set_enabled failed without an error reply".into(),
            ))),
        }
    }
}

pub(super) fn declares_doctor(entry: &CatalogEntry) -> bool {
    entry.capabilities.as_ref().is_some_and(|capabilities| {
        capabilities
            .provides
            .iter()
            .any(|name| name == subc_protocol::manifest::DOCTOR_CAPABILITY)
    })
}

/// The reports with what each running part answers within `limit`. One that
/// doesn't answer in time keeps the report that the service has.
async fn asked_now<F>(
    mut reports: Vec<SupervisorHealthReport>,
    limit: Duration,
    ask: impl Fn(String) -> F,
) -> Vec<SupervisorHealthReport>
where
    F: Future<Output = Option<SupervisorHealthProbeReply>> + Send + 'static,
{
    let mut asked = tokio::task::JoinSet::new();
    for (index, report) in reports.iter().enumerate() {
        if report.stopped().is_none() {
            let answer = tokio::time::timeout(limit, ask(report.entry().module_id.clone()));
            asked.spawn(async move { (index, answer.await.ok().flatten()) });
        }
    }
    while let Some(done) = asked.join_next().await {
        if let Ok((index, Some(reply))) = done {
            reports[index] = reports[index].clone().answered(reply);
        }
    }
    reports
}

fn receive_rpc<T>(result: mpsc::Receiver<RpcResult<T>>, deadline: Instant) -> RpcResult<T> {
    match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(RpcError::TimedOut),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(RpcError::Failed("daemon worker did not finish".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_control::{StoppedReason, SupervisorHealthEntry, SupervisorHealthStatus};
    use subc_protocol::session::{HealthReport, HealthStatus};

    fn cached(id: &str) -> SupervisorHealthReport {
        let entry: SupervisorHealthEntry = serde_json::from_value(serde_json::json!({
            "module_id": id, "status": "ok", "consecutive_failures": 0,
        }))
        .unwrap();
        SupervisorHealthReport::new(entry, None)
    }

    #[tokio::test(start_paused = true)]
    async fn doctor_asks_every_running_part_for_its_health_now() {
        let stopped: StoppedReason =
            serde_json::from_value(serde_json::json!({"code": "operator", "message": "off"}))
                .unwrap();
        let reports = vec![
            cached("changed"),
            cached("silent"),
            cached("off").with_stopped(Some(stopped)),
        ];
        let now = asked_now(reports, Duration::from_secs(1), |id| async move {
            match id.as_str() {
                "changed" => Some(SupervisorHealthProbeReply::new(
                    id,
                    HealthReport {
                        status: HealthStatus::Failing,
                        detail: None,
                        metrics: None,
                        summary: Some("The database is damaged.".into()),
                    },
                )),
                "silent" => std::future::pending().await,
                other => panic!("{other} is stopped, so nobody asks it"),
            }
        })
        .await;
        let seen: Vec<_> = now
            .iter()
            .map(|report| (report.entry().status, report.entry().summary.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                (
                    SupervisorHealthStatus::Failing,
                    Some("The database is damaged.")
                ),
                (SupervisorHealthStatus::Ok, None),
                (SupervisorHealthStatus::Ok, None),
            ]
        );
    }
}
