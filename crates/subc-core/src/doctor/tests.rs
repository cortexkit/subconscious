use super::*;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use cortexkit_test_support::ScratchDir;
use serde_json::{json, Value};
use subc_client_rs::SupervisorListResponse;
use subc_control::{
    DaemonResources, StderrCaptureState, StderrTail, StderrTailEntry, SupervisorEntry,
    SupervisorHealthReport, SupervisorHealthStatus as Health, TerminalDisposition, TerminalEntry,
    TerminalExitKind, TerminalHistory,
};
use subc_os::{host::DiskSpace, MemoryKind, ResourceUsage};

use crate::{
    setup::inspected_network::{Inspected, Obstacle},
    stack::{manager::Job, named_port::PortConflict, ManagerState, MarkerState},
    window::{
        journal::{self, Action, Liveness, Locked, Owner, Record, Step},
        sweep::{LowSpaceBlocked, SweepReport},
        update::UpdateMetadata,
        RevertOutcome, RevertResult,
    },
};

use super::{
    host::{read_windows, ConnectionFence, DoctorDaemon, RpcError, RpcResult},
    module_checks,
    run::{now_ms, run_with, Budget, Check, Limits, Pass},
    stack_checks::{cpu_delta, resources, Binary},
    window_checks::{WindowRow, WindowScan},
};

mod placement;
mod plain_tests;
mod programs;
mod undo_order;

struct Fixture {
    scratch: ScratchDir,
    daemon: Arc<FakeDaemon>,
    answers: bool,
    describe_gate: Option<Arc<Gate>>,
    connects: AtomicUsize,
    replacements: Mutex<std::collections::VecDeque<RpcResult<Arc<FakeDaemon>>>>,
    manager: (Result<Job, String>, MarkerState),
    manager_gate: Option<Arc<Gate>>,
    port_in_use: Option<PortConflict>,
    process: Option<ProcessEntry>,
    start_reads: AtomicUsize,
    process_changed: bool,
    epoch_step: bool,
    sampled_cpu: std::sync::atomic::AtomicBool,
    /// The milliseconds that the service has used at each reading; the last stays.
    cpu_used: Vec<u64>,
    cpu_reads: AtomicUsize,
    cpu_gate: Option<Arc<Gate>>,
    install_gate: Option<Arc<Gate>>,
    disk_gate: Option<Arc<Gate>>,
    platform: crate::setup::runtime::RuntimePlatform,
    operator_prompt: Option<crate::setup::operator_prompt::Missing>,
    programs_unprotected: Option<bool>,
    macos_too_old: Option<crate::setup::MacosTooOld>,
    programs_emulated: bool,
    account_deletion_ms: Option<u64>,
    account_deletion_gate: Option<Arc<Gate>>,
    network: Option<Obstacle>,
    network_gate: Option<Arc<Gate>>,
    binaries: Result<[bool; 2], String>,
    legacy_ck: bool,
    damaged_programs: Vec<crate::setup::DamagedProgram>,
    binary_checks: Mutex<Vec<PathBuf>>,
    versions: BTreeMap<String, String>,
    data: PathBuf,
    free_space: Option<u64>,
    total_space: u64,
    disk_path: Mutex<Option<PathBuf>>,
    windows: Mutex<Vec<WindowRow>>,
    updates: Mutex<BTreeMap<String, UpdateMetadata>>,
    window_gate: Option<Arc<Gate>>,
    module_log_gate: Option<(String, Arc<Gate>)>,
    sweep: Option<Box<dyn Fn() -> SweepReport + Send + Sync>>,
    configured: Result<Vec<String>, String>,
    programs: BTreeMap<String, PathBuf>,
    outcome: RevertOutcome,
    reverts: Mutex<Vec<String>>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let scratch = ScratchDir::new(name);
        let data = scratch.path().join("data");
        fs::create_dir(&data).unwrap();
        Self {
            scratch,
            daemon: Arc::new(FakeDaemon::default()),
            answers: true,
            describe_gate: None,
            connects: AtomicUsize::new(0),
            replacements: Mutex::default(),
            manager: (
                Ok(Job {
                    state: ManagerState::Running,
                    pid: None,
                }),
                MarkerState::Absent,
            ),
            manager_gate: None,
            port_in_use: None,
            process: None,
            start_reads: AtomicUsize::new(0),
            process_changed: false,
            epoch_step: false,
            sampled_cpu: std::sync::atomic::AtomicBool::new(false),
            cpu_used: vec![0],
            cpu_reads: AtomicUsize::new(0),
            cpu_gate: None,
            install_gate: None,
            disk_gate: None,
            platform: crate::setup::runtime::RuntimePlatform::Linux,
            operator_prompt: None,
            programs_unprotected: None,
            macos_too_old: None,
            programs_emulated: false,
            account_deletion_ms: None,
            account_deletion_gate: None,
            network: None,
            network_gate: None,
            binaries: Ok([true, true]),
            legacy_ck: false,
            damaged_programs: Vec::new(),
            binary_checks: Mutex::new(Vec::new()),
            versions: BTreeMap::new(),
            data,
            free_space: Some(5 << 30),
            total_space: 20 << 30,
            disk_path: Mutex::new(None),
            windows: Mutex::new(Vec::new()),
            updates: Mutex::default(),
            window_gate: None,
            module_log_gate: None,
            sweep: None,
            configured: Ok(Vec::new()),
            programs: BTreeMap::new(),
            outcome: RevertOutcome::RefusedBeforeChange,
            reverts: Mutex::new(Vec::new()),
        }
    }

    fn set_daemon(&mut self, daemon: FakeDaemon) {
        self.daemon = Arc::new(daemon);
    }

    fn set_manager(&mut self, state: ManagerState, marker: MarkerState, pid: Option<u32>) {
        self.manager = (Ok(Job { state, pid }), marker);
    }

    fn add_window(&self, age_ms: u64, nonce: u16, phase: WindowPhase) -> WindowRow {
        let root = fs::canonicalize(&self.data).unwrap();
        let began = now_ms() - age_ms;
        let id = journal::id::candidate(began, nonce);
        let dir = journal::dir(&root, &id).unwrap();
        fs::create_dir_all(&dir).unwrap();
        journal::create(&dir, &id, began, None).unwrap();
        let mut journal = Locked::open(&root, &id).unwrap();
        let owner = Owner {
            pid: 42,
            start_time: 1,
            executable: Some(root.join("owner")),
            executable_identity: None,
            boot: cfg!(unix).then(|| "01234567-89ab-cdef-0123-0123456789ab".into()),
        };
        let liveness = match phase {
            WindowPhase::Empty => None,
            WindowPhase::Closed => {
                journal.append(Record::Abandoned).unwrap();
                None
            }
            WindowPhase::Revert(liveness) => {
                // The second one says that files are about to be put back.
                for _ in 0..2 {
                    let owner = owner.clone();
                    journal.append(Record::RevertStart { owner }).unwrap();
                }
                Some(liveness)
            }
            WindowPhase::BegunRevert(liveness) => {
                journal.append(Record::RevertStart { owner }).unwrap();
                Some(liveness)
            }
            WindowPhase::Idle | WindowPhase::Update(_) => {
                journal
                    .append(Record::Step {
                        step: Box::new(Step {
                            target: root.join("provider"),
                            action: Action::File {
                                before: None,
                                after: Some("0".repeat(64)),
                                mode: None,
                            },
                            owner,
                            module: None,
                            role: None,
                            config_generation: None,
                        }),
                    })
                    .unwrap();
                if let WindowPhase::Update(liveness) = phase {
                    Some(liveness)
                } else {
                    journal.append(Record::Done { index: 1 }).unwrap();
                    None
                }
            }
        };
        (Ok(journal.snapshot().clone()), liveness)
    }
}

enum WindowPhase {
    Empty,
    Closed,
    Idle,
    Update(Liveness),
    Revert(Liveness),
    /// An undo that has changed nothing yet.
    BegunRevert(Liveness),
}

impl DoctorHost for Fixture {
    fn binaries(&self) -> Result<[Binary; 2], String> {
        if let Some(gate) = &self.install_gate {
            gate.wait();
        }
        self.binaries.as_ref().map_err(Clone::clone)?;
        Ok([
            Binary {
                name: "ck-subc",
                path: self.data.join("ck-subc"),
                signature: None,
                legacy_path: None,
            },
            Binary::ck(&self.data, false),
        ])
    }

    fn damaged_programs(&self) -> Result<Vec<crate::setup::DamagedProgram>, String> {
        Ok(self.damaged_programs.clone())
    }

    fn binary_present(&self, path: &Path) -> Result<bool, String> {
        self.binary_checks.lock().unwrap().push(path.to_path_buf());
        if path.starts_with(self.data.join("bin")) {
            Ok(self.legacy_ck)
        } else {
            Ok(self.binaries.as_ref().unwrap()
                [usize::from(path.starts_with(self.data.join("cmd")))])
        }
    }

    fn versions(&self) -> Result<BTreeMap<String, String>, String> {
        Ok(self.versions.clone())
    }

    fn manager(&self) -> (Result<Job, String>, MarkerState) {
        if let Some(gate) = &self.manager_gate {
            gate.wait();
        }
        self.manager.clone()
    }

    fn port_in_use(&self) -> Option<PortConflict> {
        self.port_in_use.clone()
    }

    fn message_bus_port_in_use(&self) -> Option<(u16, Option<String>)> {
        crate::setup::occupied_message_bus_port(&self.data)
    }

    fn process_entry(&self, _: u32) -> Option<ProcessEntry> {
        self.process.clone()
    }

    fn process_start_time_ms(&self, _: u32) -> Option<u64> {
        Some(42 + 2_000 * u64::from(self.epoch_step && self.sampled_cpu.load(Ordering::Relaxed)))
    }

    fn process_start_time(&self, _: u32) -> Option<u64> {
        let read = self.start_reads.fetch_add(1, Ordering::Relaxed);
        Some(123 + u64::from(self.process_changed && read >= 2))
    }

    fn resource_usage(&self, _: u32) -> Option<ResourceUsage> {
        let read = self.cpu_reads.fetch_add(1, Ordering::Relaxed);
        let used = self.cpu_used[read.min(self.cpu_used.len() - 1)];
        Some(usage(used, 0, 8))
    }

    fn wait_for_cpu_sample(&self) {
        self.sampled_cpu.store(true, Ordering::Relaxed);
        if let Some(gate) = &self.cpu_gate {
            gate.wait();
        }
    }

    fn data_directory(&self) -> Result<PathBuf, String> {
        Ok(self.data.clone())
    }

    fn module_log_tail(&self, module_id: &str, deadline: Instant) -> LogTailRecord {
        if let Some((blocked, gate)) = &self.module_log_gate {
            if module_id == blocked {
                gate.wait();
            }
        }
        super::module_log::read(self.data_directory(), module_id, deadline)
    }

    fn settings_directory(&self) -> Option<PathBuf> {
        Some(self.scratch.path().join("settings"))
    }

    fn local_connection_file(&self) -> Result<Option<PathBuf>, String> {
        let path = self.scratch.path().join("run").join("connection.json");
        Ok(path.exists().then_some(path))
    }

    fn disk_space(&self, path: &Path) -> Option<DiskSpace> {
        if let Some(gate) = &self.disk_gate {
            gate.wait();
        }
        *self.disk_path.lock().unwrap() = Some(path.into());
        self.free_space.map(|free_bytes| DiskSpace {
            free_bytes,
            total_bytes: self.total_space,
        })
    }

    fn platform(&self) -> crate::setup::runtime::RuntimePlatform {
        self.platform
    }

    fn operator_prompt(&self) -> Option<crate::setup::operator_prompt::Missing> {
        self.operator_prompt.clone()
    }

    fn programs_unprotected(&self) -> Option<bool> {
        self.programs_unprotected
    }

    fn macos_too_old(&self) -> Option<crate::setup::MacosTooOld> {
        self.macos_too_old.clone()
    }

    fn programs_emulated(&self) -> bool {
        self.programs_emulated
    }

    fn pending_account_deletion(&self, _: Instant) -> Option<u64> {
        if let Some(gate) = &self.account_deletion_gate {
            gate.wait();
        }
        self.account_deletion_ms
    }

    fn network(&self) -> Option<Obstacle> {
        if let Some(gate) = &self.network_gate {
            gate.wait();
        }
        self.network.clone()
    }

    fn sweep_windows(&self) -> Result<SweepReport, String> {
        Ok(self
            .sweep
            .as_ref()
            .map_or_else(SweepReport::default, |sweep| sweep()))
    }

    fn windows(&self) -> WindowScan {
        if let Some(gate) = &self.window_gate {
            gate.wait();
        }
        WindowScan {
            rows: self.windows.lock().unwrap().clone(),
            metadata: self.updates.lock().unwrap().clone(),
            ..WindowScan::default()
        }
    }

    fn configured_modules(&self) -> Result<Vec<String>, String> {
        self.configured.clone()
    }

    fn module_program(&self, module: &str) -> Option<PathBuf> {
        self.programs.get(module).cloned()
    }

    fn describe(
        &self,
        _: Option<&Path>,
        _: Instant,
        hint: &dyn Fn(u32),
    ) -> RpcResult<Arc<dyn DoctorDaemon>> {
        let _attempt = self.connects.fetch_add(1, Ordering::Relaxed);
        hint(std::process::id());
        if let Some(gate) = &self.describe_gate {
            gate.wait();
        }
        if _attempt != 0 {
            if let Some(next) = self.replacements.lock().unwrap().pop_front() {
                return next.map(|daemon| daemon as Arc<dyn DoctorDaemon>);
            }
        }
        if self.answers {
            Ok(self.daemon.clone())
        } else {
            Err(RpcError::Failed("no daemon".into()))
        }
    }

    fn undo_update(&self, id: &str) -> RevertResult {
        self.reverts.lock().unwrap().push(id.into());
        if self.outcome != RevertOutcome::RefusedBeforeChange {
            self.windows.lock().unwrap().clear();
        }
        let mut result = RevertResult::default();
        result.outcome = self.outcome;
        result.report.exit = self.outcome.exit();
        result.report.window = Some(id.into());
        if self.outcome == RevertOutcome::RefusedBeforeChange {
            result.report.message = Some("Approval declined".into());
        }
        result
    }
}

#[derive(Clone, Copy, Default)]
enum Reply {
    #[default]
    Ok,
    Failed,
    TimedOut,
    Lost,
}

impl Reply {
    fn with<T>(self, value: impl FnOnce() -> T) -> RpcResult<T> {
        match self {
            Self::Ok => Ok(value()),
            Self::Failed => Err(RpcError::Failed("read failed".into())),
            Self::TimedOut => Err(RpcError::TimedOut),
            Self::Lost => Err(RpcError::ConnectionLost),
        }
    }
}

#[derive(Default)]
struct FakeDaemon {
    program_script: programs::DaemonScript,
    doctor_declarations: std::collections::BTreeSet<String>,
    catalog: Reply,
    modules: Vec<SupervisorEntry>,
    resource_row: bool,
    list: Reply,
    list_gate: Option<Arc<Gate>>,
    health: Reply,
    health_data: Vec<SupervisorHealthReport>,
    settings: Vec<subc_control::config::ConfigModule>,
    stamped: bool,
    catalog_rows: Vec<subc_control::CatalogEntry>,
    callosum_devices: Option<serde_json::Value>,
    hub_reconcile_status: Option<serde_json::Value>,
    safety_level: super::host::SafetyLevelState,
    terminal: Reply,
    exits: Vec<TerminalEntry>,
    tail: Reply,
    tail_overrides: BTreeMap<String, Reply>,
    tail_data: BTreeMap<String, StderrTail>,
    job_delay: Duration,
    calls: Mutex<Vec<(&'static str, String, Instant)>>,
    caps: Mutex<Vec<(String, u32, u32)>>,
}

impl FakeDaemon {
    fn record(&self, check: &'static str, module: &str) {
        self.calls
            .lock()
            .unwrap()
            .push((check, module.into(), Instant::now()));
    }
}

impl DoctorDaemon for FakeDaemon {
    fn list(&self, _: Instant) -> RpcResult<SupervisorListResponse> {
        self.record("list", "");
        if let Some(gate) = &self.list_gate {
            gate.wait();
        }
        if let Some(result) = self.program_script.next_list() {
            return result.map(|modules| SupervisorListResponse {
                generation: 1,
                modules,
                daemon: None,
                agent_commands: None,
            });
        }
        self.list.with(|| SupervisorListResponse {
            generation: 1,
            modules: self.modules.clone(),
            daemon: self
                .resource_row
                .then(|| DaemonResources::new(123, 42, "fixture")),
            agent_commands: None,
        })
    }

    fn health(&self, _: Instant) -> RpcResult<Vec<SupervisorHealthReport>> {
        self.record("health", "");
        self.health.with(|| self.health_data.clone())
    }

    fn config_modules(&self, _: Instant) -> RpcResult<subc_client_rs::ConfigModulesResponse> {
        Ok(subc_client_rs::ConfigModulesResponse {
            modules: self.settings.clone(),
            stamped: self.stamped,
        })
    }

    fn safety_level(&self, _: Instant) -> RpcResult<super::host::SafetyLevelState> {
        Ok(self.safety_level)
    }

    fn catalog(&self, _: Instant) -> RpcResult<Vec<subc_control::CatalogEntry>> {
        Ok(self.catalog_rows.clone())
    }

    fn doctor_capabilities(&self, _: Instant) -> RpcResult<std::collections::BTreeSet<String>> {
        self.catalog.with(|| self.doctor_declarations.clone())
    }

    fn callosum_devices(&self, _: Instant) -> RpcResult<serde_json::Value> {
        use crate::setup::callosum;
        self.record(callosum::DEVICES_READ, callosum::MODULE);
        self.callosum_devices
            .clone()
            .ok_or_else(|| RpcError::Failed("fixture has no reply".into()))
    }

    fn hub_reconcile_status(&self, _: Instant) -> RpcResult<serde_json::Value> {
        self.hub_reconcile_status
            .clone()
            .ok_or_else(|| RpcError::Failed("fixture has no reply".into()))
    }

    fn terminals(&self, module: &str, _: Instant) -> RpcResult<TerminalHistory> {
        self.record("terminals", module);
        thread::sleep(self.job_delay);
        self.terminal.with(|| TerminalHistory {
            daemon_started_at_ms: 0,
            entries: self.exits.clone(),
            dropped: 0,
            journal_skipped_lines: 0,
            journal_read_errors: 0,
            journal_write_failures: 0,
        })
    }

    fn stderr_tail(
        &self,
        module: &str,
        max_lines: u32,
        max_bytes: u32,
        _: Instant,
    ) -> RpcResult<StderrTail> {
        self.record("tail", module);
        self.caps
            .lock()
            .unwrap()
            .push((module.into(), max_lines, max_bytes));
        thread::sleep(self.job_delay);
        self.tail_overrides
            .get(module)
            .copied()
            .unwrap_or(self.tail)
            .with(|| {
                self.tail_data
                    .get(module)
                    .cloned()
                    .unwrap_or_else(|| StderrTail {
                        capture: StderrCaptureState::Captured,
                        entries: Vec::new(),
                        dropped_lines: 0,
                    })
            })
    }

    fn set_enabled(
        &self,
        module: &str,
        enabled: bool,
        deadline: Instant,
    ) -> Result<bool, super::host::SetEnabledError> {
        self.record(if enabled { "start" } else { "stop" }, module);
        self.program_script.set_enabled(module, enabled, deadline)
    }
}

#[derive(Default)]
struct FakeLogs {
    seen: Mutex<Vec<String>>,
    block_at: Option<(mpsc::Sender<()>, Arc<Gate>)>,
}

impl LogFallback for FakeLogs {
    fn tail(&self, module: &str) -> LogFallbackRead {
        self.seen.lock().unwrap().push(module.into());
        if module == "slow" {
            if let Some((entered, gate)) = &self.block_at {
                entered.send(()).unwrap();
                gate.wait();
            }
        }
        LogFallbackRead {
            tail: Ok(Some(LogTail {
                module_id: module.into(),
                entries: (0..20).map(|n| format!("line {n}")).collect(),
                truncated: true,
            })),
            run_folder_warning: Some("run folder could not be resolved".into()),
        }
    }
}

#[derive(Default)]
struct Gate(Mutex<bool>, Condvar);

impl Gate {
    fn wait(&self) {
        drop(
            self.1
                .wait_while(self.0.lock().unwrap(), |open| !*open)
                .unwrap(),
        );
    }

    fn open(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
}

const FAKE_WAIT_CAP: Duration = Duration::from_secs(30);
const RPC_TIMEOUT: Duration = Duration::from_millis(120);
const LOCAL_TIMEOUT: Duration = Duration::from_millis(200);

// Only deliberately blocked fixture stages use short deadlines. The cap makes
// a broken fake fail instead of hanging while allowing for delayed scheduling.
fn fixture_limits() -> Limits {
    Limits {
        describe: FAKE_WAIT_CAP,
        rpc: FAKE_WAIT_CAP,
        window: FAKE_WAIT_CAP,
        local: FAKE_WAIT_CAP,
        modules: FAKE_WAIT_CAP,
        ..Limits::default()
    }
}

#[test]
fn delayed_describe_launch_does_not_make_an_answering_fixture_offline() {
    let host = Arc::new(Fixture::new("doctor-delayed-launch"));
    let mut limits = fixture_limits();
    // Hold Describe until a short RPC deadline would have elapsed, as if the
    // test runner had descheduled the diagnostic pass before spawning it.
    limits.before_describe_launch = Some(|start| {
        thread::sleep((start + RPC_TIMEOUT).saturating_duration_since(Instant::now()));
    });
    let result = run_with(
        host.clone(),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &limits,
    );
    assert_eq!(host.connects.load(Ordering::Relaxed), 1);
    assert!(result.document.daemon_answered);
}

fn execute(host: Fixture) -> DoctorRun {
    execute_with_limits(host, &fixture_limits())
}

fn execute_with_limits(host: Fixture, limits: &Limits) -> DoctorRun {
    run_with(
        Arc::new(host),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        limits,
    )
}

fn ids(result: &DoctorRun) -> Vec<&str> {
    result
        .document
        .findings
        .iter()
        .map(|f| f.id.as_str())
        .collect()
}

fn finding<'a>(result: &'a DoctorRun, id: &str) -> &'a Finding {
    result
        .document
        .findings
        .iter()
        .find(|f| f.id == id)
        .unwrap_or_else(|| panic!("missing {id}: {:?}", ids(result)))
}

fn module(id: &str, state: &str) -> SupervisorEntry {
    SupervisorEntry::new(id, state, true, true, Health::Ok)
}

fn usage(user: u64, system: u64, memory_bytes: u64) -> ResourceUsage {
    ResourceUsage {
        cpu_user: Duration::from_millis(user),
        cpu_system: Duration::from_millis(system),
        memory_bytes,
        memory_kind: MemoryKind::ResidentSet,
        swap_bytes: None,
    }
}

#[test]
fn doctor_reports_declared_view_problem_with_manual_fix_and_incomplete_scan() {
    let mut host = Fixture::new("doctor-config-view-problem");
    host.set_daemon(FakeDaemon {
        modules: vec![module("sample", "running")],
        settings: vec![serde_json::from_value(json!({
            "module_id":"sample", "gated":true, "status":"active",
            "view_problems":[{"scope":"user","code":"value_invalid","pointer":"/old_key",
                "rule":"undeclared","file":"/config/cortexkit/sample.jsonc"}],
            "project_scan_incomplete":true
        }))
        .unwrap()],
        ..FakeDaemon::default()
    });
    let result = execute(host);
    let problem = finding(&result, "module.config_view_problem");
    assert_eq!(problem.owner, "sample");
    assert_eq!(problem.severity, Severity::Warning);
    assert_eq!(problem.summary, "sample: the saved user setting `/old_key` has a value this version refuses. Remove or rename `/old_key` in `/config/cortexkit/sample.jsonc`.");
    assert_eq!(problem.evidence["code"], "value_invalid");
    assert!(problem.stream_fix().is_none());
    let coverage = finding(&result, "module.config_project_scan_incomplete");
    assert_eq!(coverage.summary, "Some project settings could not be checked; check Settings again when the project folders are available.");
}

/// A lost limit is a warning, comes first, and is named also in a long list.
#[test]
fn doctor_names_what_isnt_used_of_a_projects_file() {
    let mut notes: Vec<Value> = (0..12)
        .map(|index| {
            json!({"path":format!("/later_{index}"), "project_id":"pj-1", "layer":"project",
                "code":"unknown", "message":"This version doesn't know this setting."})
        })
        .collect();
    notes.push(
        json!({"path":"/limit", "project_id":"pj-1", "layer":"project", "code":"invalid",
        "warning":true, "message":"The value doesn't fit."}),
    );
    notes.push(json!({"path":"/kept", "code":"kept", "message":"About an update."}));
    let notes = BTreeMap::from([(
        "sample".to_owned(),
        serde_json::from_value(json!(notes)).unwrap(),
    )]);
    let findings = module_checks::unused_project_settings(notes);
    assert_eq!(findings.len(), 11);
    assert_eq!(findings[0].severity, Severity::Warning);
    assert_eq!(
        findings[0].summary,
        "sample: in the settings file of project pj-1, `/limit`: The value doesn't fit."
    );
    assert_eq!(findings[0].evidence["code"], "invalid");
    assert_eq!(findings[1].severity, Severity::Info);
    assert_eq!(
        findings[1].summary,
        "sample: in the settings file of project pj-1, `/later_0`: This version doesn't know this setting."
    );
    assert_eq!(findings[10].id, "module.project_settings_unused_partial");
    assert_eq!(
        findings[10].summary,
        "sample: this computer doesn't use 3 more lines of projects' settings files. See `ck config status`."
    );
}

#[test]
fn doctor_repeated_key_view_problem_shows_detail_file_and_machine_fields() {
    let first = "/providers/google stands twice; keep one of the two (second on line 7)";
    let second = "/limit (line 3), /model (line 5) stand twice; keep one of each";
    let rows = vec![serde_json::from_value(json!({
        "module_id":"sample", "gated":true, "status":"active",
        "view_problems":[
            {"scope":"user", "code":"value_invalid", "file":"/config/cortexkit/sample.jsonc",
             "detail": first},
            {"scope":"user", "code":"value_invalid", "file":"/config/cortexkit/sample.jsonc",
             "detail": second}
        ]
    }))
    .unwrap()];
    let findings = module_checks::settings_view_problems(rows);
    assert_eq!(
        findings.len(),
        2,
        "both detailed problems are reported: {findings:?}"
    );
    assert_eq!(
        findings[0].summary,
        format!("sample: in `/config/cortexkit/sample.jsonc`, {first}.")
    );
    assert_eq!(
        findings[1].summary,
        format!("sample: in `/config/cortexkit/sample.jsonc`, {second}.")
    );
    assert_eq!(findings[0].evidence["code"], "value_invalid");
    assert_eq!(findings[0].evidence["detail"], first);
    assert_eq!(
        findings[0].evidence["file"],
        "/config/cortexkit/sample.jsonc"
    );
    assert!(findings[0].evidence.get("pointer").is_none());
    assert!(findings[0].evidence.get("rule").is_none());

    let without_file = vec![serde_json::from_value(json!({
        "module_id":"sample", "gated":true, "status":"active",
        "view_problems":[{"scope":"user", "code":"value_invalid", "detail": first}]
    }))
    .unwrap()];
    let findings = module_checks::settings_view_problems(without_file);
    assert_eq!(findings[0].summary, format!("sample: {first}."));
}

#[test]
fn doctor_reports_each_refused_setting_at_its_source_not_each_project_view() {
    let problem = |scope, project, pointer, file| {
        let mut row = json!({"scope": scope, "code": "value_invalid", "pointer": pointer,
                            "rule": "type"});
        if let Some(project) = project {
            row["project_id"] = json!(project);
        }
        if let Some(file) = file {
            row["file"] = json!(file);
        }
        row
    };
    let row = serde_json::from_value(json!({
        "module_id":"sample", "gated":true, "status":"active",
        "view_problems":[
            problem("project", Some("pj-one"), "/limit", None),
            problem("user", None, "/limit", None),
            problem("project", Some("pj-two"), "/limit", None),
            problem("project", Some("pj-one"), "/limit", Some("/one/sample.jsonc")),
            problem("project", Some("pj-two"), "/limit", Some("/two/sample.jsonc")),
            problem("project", Some("pj-two"), "/model", Some("/settings/sample.jsonc")),
            problem("user", None, "/model", Some("/settings/sample.jsonc")),
        ]
    }))
    .unwrap();
    let findings = module_checks::settings_view_problems(vec![row]);
    let sources: Vec<_> = findings
        .iter()
        .map(|finding| {
            (
                finding.evidence["scope"].as_str().unwrap(),
                finding.evidence["project_id"].as_str(),
                finding.evidence["file"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        sources,
        [
            ("user", None, None),
            ("project", Some("pj-one"), Some("/one/sample.jsonc")),
            ("project", Some("pj-two"), Some("/two/sample.jsonc")),
            ("user", None, Some("/settings/sample.jsonc")),
        ]
    );
    assert!(findings[0].summary.contains("saved user setting `/limit`"));
    assert!(!findings[0].summary.contains("project"));
}

#[test]
fn doctor_says_once_that_project_settings_could_not_be_checked() {
    let row = |id: &str, extra: serde_json::Value| {
        let mut row = json!({"module_id":id, "gated":true, "status":"active"});
        for (key, value) in extra.as_object().unwrap() {
            row[key] = value.clone();
        }
        serde_json::from_value(row).unwrap()
    };
    let findings = module_checks::settings_view_problems(vec![
        row("claustrum", json!({"project_scan_incomplete":true})),
        row(
            "aft",
            json!({"project_scan_incomplete":true, "more_view_problems":3}),
        ),
        row("insula", json!({})),
    ]);
    let shown: Vec<_> = findings
        .iter()
        .map(|finding| {
            (
                finding.id.as_str(),
                finding.owner.as_str(),
                finding.summary.as_str(),
                finding.evidence.clone(),
            )
        })
        .collect();
    assert_eq!(shown, [
        ("module.config_view_problems_partial", "aft",
            "Agent Foundational Toolkit: not all settings problems fit in the report; fix the listed problems and check again.",
            json!({"more_view_problems":3})),
        ("module.config_project_scan_incomplete", "ck",
            "Some project settings could not be checked; check Settings again when the project folders are available.",
            json!({"modules":["aft","claustrum"]})),
    ]);
}

#[test]
fn doctor_saved_settings_summaries_are_readable() {
    let rows = vec![serde_json::from_value(json!({
        "module_id":"prefrontal", "gated":true, "status":"active",
        "view_problems":[
            {"scope":"project", "project_id":"pj-123", "code":"value_invalid", "pointer":"/substrates", "file":"/project/prefrontal.jsonc"},
            {"scope":"project", "project_id":"pj-123", "code":"unknown_key", "pointer":"/old"},
            {"scope":"project", "project_id":"pj-123", "code":"other", "pointer":"/future"},
            {"scope":"project", "project_id":"pj-123", "code":"value_invalid", "file":"/project/bad.jsonc"},
            {"scope":"project", "project_id":"pj-123", "code":"unknown_key"}
        ],
        "more_view_problems": 2
    })).unwrap()];
    let findings = module_checks::settings_view_problems(rows);
    let summaries: Vec<_> = findings
        .iter()
        .map(|finding| finding.summary.as_str())
        .collect();
    assert_eq!(summaries, [
        "Agent Coordination: the saved project setting `/substrates` has a value this version refuses. Remove or rename `/substrates` in `/project/prefrontal.jsonc`.",
        "Agent Coordination: the saved project setting `/old` is no longer a setting. Check the saved settings in project pj-123.",
        "Agent Coordination: the saved project setting `/future` no longer fits this version (other). Check the saved settings in project pj-123.",
        "Agent Coordination: the saved project settings were refused because they contain a value this version refuses. Check `/project/bad.jsonc`.",
        "Agent Coordination: the saved project settings were refused because they contain a setting this version doesn't have. Check the saved settings in project pj-123.",
        "Agent Coordination: not all settings problems fit in the report; fix the listed problems and check again.",
    ]);
    assert_eq!(findings[0].owner, "prefrontal");
    assert_eq!(findings[0].evidence["project_id"], "pj-123");
    assert_eq!(findings[0].evidence["code"], "value_invalid");
}

#[test]
fn doctor_says_when_no_safety_level_is_in_force() {
    use super::host::SafetyLevelState::{InForce, NeverSet, Refused};
    for (state, expected) in [
        (InForce, None),
        (NeverSet, Some(("never_set", "ck safety set balanced"))),
        // Setting one would be refused again.
        (Refused, Some(("refused", "ck doctor --issue"))),
    ] {
        let mut host = Fixture::new("doctor-safety-level");
        host.set_daemon(FakeDaemon {
            safety_level: state,
            ..FakeDaemon::default()
        });
        let result = execute(host);
        let Some((reason, command)) = expected else {
            assert!(!ids(&result).contains(&"service.no_safety_level"));
            continue;
        };
        let row = finding(&result, "service.no_safety_level");
        assert_eq!(
            (row.severity, row.layer),
            (Severity::Warning, Layer::Service)
        );
        assert_eq!(row.evidence, json!({"reason": reason, "command": command}));
        assert!(row.summary.starts_with("No safety level"));
        assert_eq!(result.exit_code, 0);
    }
}

#[test]
fn doctor_missing_hub_suggests_the_remedy_for_the_computer_roster() {
    for (paired, remedy) in [
        (false, "ck upgrade"),
        (true, "ck callosum hub set <computer>"),
    ] {
        let mut host = Fixture::new("doctor-missing-hub");
        let mut devices = vec![
            json!({"device_class":"phone"}),
            json!({"device_class":"sim"}),
            json!({"device_class":"app"}),
        ];
        if paired {
            devices.push(json!({"device_class":"computer","trust":"suspended"}));
        }
        host.set_daemon(FakeDaemon {
            modules: vec![module("callosum", "running")],
            callosum_devices: Some(json!({"result":{"hub":null,"devices":devices}})),
            ..FakeDaemon::default()
        });
        let result = run_with(
            Arc::new(host),
            DoctorOptions::default(),
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        );
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            ids(&result)
                .into_iter()
                .filter(|id| *id == "module.hub_not_set_up")
                .count(),
            1
        );
        let finding = finding(&result, "module.hub_not_set_up");
        assert_eq!(finding.severity, Severity::Info);
        assert_eq!(finding.evidence["remedy"], remedy);
        assert!(finding
            .summary
            .contains("Shared rooms, Fonso locations, and memory sharing"));
        assert!(finding.summary.ends_with(&format!("Run {remedy}.")));
    }
}

#[test]
fn doctor_names_the_main_computer_when_its_shared_list_split() {
    for state in ["pending_review", "running", "none"] {
        let mut host = Fixture::new("doctor-split-list");
        host.set_daemon(FakeDaemon {
            modules: vec![module("callosum", "running")],
            callosum_devices: Some(json!({"result": {
                "hub":{"source":"peer", "fingerprint":"studio"},
                "devices":[{"device_class":"computer", "fingerprint":"studio", "name":"Main Studio"}]
            }})),
            hub_reconcile_status: Some(json!({"result":{"state":state}})),
            ..FakeDaemon::default()
        });
        let result = run_with(
            Arc::new(host),
            DoctorOptions::default(),
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        );
        if state == "pending_review" {
            let finding = finding(&result, "module.shared_list_split");
            assert_eq!(finding.evidence["remedy"], "ck hub join \"Main Studio\"");
            assert!(finding
                .summary
                .starts_with("This computer is out of sync with Main Studio."));
        } else {
            assert!(!ids(&result).contains(&"module.shared_list_split"));
        }
    }
}

#[test]
fn doctor_suggests_joining_this_main_computer_to_review_its_earlier_state() {
    let fingerprint = "a".repeat(32);
    for state in ["pending_review", "running", "none"] {
        let mut host = Fixture::new("doctor-earlier-state");
        host.set_daemon(FakeDaemon {
            modules: vec![module("callosum", "running")],
            callosum_devices: Some(json!({"result": {
                "self":{"fingerprint":fingerprint}, "hub":{"source":"self"}, "devices":[]
            }})),
            hub_reconcile_status: Some(json!({"result":{"state":state}})),
            ..FakeDaemon::default()
        });
        let result = run_with(
            Arc::new(host),
            DoctorOptions::default(),
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        );
        if state == "pending_review" {
            let finding = finding(&result, "module.shared_list_split");
            assert_eq!(
                finding.evidence["remedy"],
                format!("ck hub join {fingerprint}")
            );
            assert!(finding
                .summary
                .contains("out of sync with an earlier state of this computer"));
        } else {
            assert!(!ids(&result).contains(&"module.shared_list_split"));
        }
    }
}

#[test]
fn healthy_stack_uses_inventory_and_one_connection() {
    let mut host = Fixture::new("doctor-healthy");
    host.versions.insert("ck".into(), "1.2.3".into());
    let mut healthy = module("agent", "running");
    healthy.last_probe_ms = Some(42);
    host.set_daemon(FakeDaemon {
        resource_row: true,
        modules: vec![healthy],
        ..FakeDaemon::default()
    });
    let host = Arc::new(host);
    let start = Instant::now();
    let result = run_with(
        host.clone(),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &Limits::default(),
    );
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(result.exit_code, 0);
    assert!(result.document.daemon_answered);
    assert_eq!(host.connects.load(Ordering::Relaxed), 1);
    assert_eq!(
        finding(&result, "install.versions").evidence,
        json!({"binaries":{"ck":"1.2.3"}})
    );
    assert_eq!(
        finding(&result, "daemon.resources").evidence["memory_bytes"],
        8
    );
    assert!(result
        .document
        .findings
        .iter()
        .all(|f| f.severity == Severity::Info));
    assert_eq!(
        *host.daemon.caps.lock().unwrap(),
        [("agent".into(), 20, 64 * 1024)]
    );
    assert_eq!(result.log_tails[0].status, TailStatus::Captured);
    assert_eq!(
        serde_json::to_value(&result.document).unwrap()["schema"],
        "ck.doctor.report/v1"
    );
}

#[test]
fn install_prefers_command_layout() {
    for legacy_ck in [false, true] {
        let mut host = Fixture::new("doctor-command-layout");
        host.legacy_ck = legacy_ck;
        let (host, result) = check_layout(host);
        assert_eq!(result.exit_code, 0);
        assert!(!ids(&result).contains(&"install.binary_missing"));
        assert!(!ids(&result).contains(&"install.old_layout"));
        assert_layout_reads(&host, &["cmd"]);
    }
}

#[test]
fn install_reports_legacy_layout_as_info() {
    let mut host = Fixture::new("doctor-legacy-layout");
    host.binaries = Ok([true, false]);
    host.legacy_ck = true;
    let (host, result) = check_layout(host);
    assert_eq!(result.exit_code, 0);
    assert!(!ids(&result).contains(&"install.binary_missing"));
    let legacy = finding(&result, "install.old_layout");
    assert_eq!(legacy.owner, "ck");
    assert_eq!(legacy.severity, Severity::Info);
    let path = host.data.join("bin").join(ck_file_name());
    assert_eq!(legacy.evidence, json!({"path": path}));
    assert!(legacy.summary.contains(&*path.to_string_lossy()));
    assert_layout_reads(&host, &["cmd", "bin"]);
}

#[test]
fn install_reports_ck_missing_only_after_checking_both_layouts() {
    let mut host = Fixture::new("doctor-no-command-layout");
    host.binaries = Ok([true, false]);
    let (host, result) = check_layout(host);
    assert_eq!(result.exit_code, 1);
    assert!(!ids(&result).contains(&"install.old_layout"));
    let missing = result
        .document
        .findings
        .iter()
        .filter(|finding| finding.id == "install.binary_missing")
        .collect::<Vec<_>>();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].evidence["binary"], "ck");
    assert_layout_reads(&host, &["cmd", "bin"]);
}

fn check_layout(host: Fixture) -> (Arc<Fixture>, DoctorRun) {
    let host = Arc::new(host);
    let result = run_with(
        host.clone(),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &fixture_limits(),
    );
    (host, result)
}

fn ck_file_name() -> String {
    format!("ck{}", std::env::consts::EXE_SUFFIX)
}

fn assert_layout_reads(host: &Fixture, directories: &[&str]) {
    let name = ck_file_name();
    let checks = host.binary_checks.lock().unwrap();
    let checked_ck = checks
        .iter()
        .filter(|path| path.ends_with(&name))
        .cloned()
        .collect::<Vec<_>>();
    let expected = directories
        .iter()
        .map(|directory| host.data.join(directory).join(&name))
        .collect::<Vec<_>>();
    assert_eq!(checked_ck, expected);
}

#[test]
fn install_reports_missing_and_changed_programs_for_local_mcp_servers() {
    use crate::setup::{Component, DamagedProgram};

    let mut host = Fixture::new("doctor-local-mcp");
    let path = |name| host.data.join("bin").join(name);
    host.damaged_programs = vec![
        DamagedProgram {
            binary: "ck-sandbox-launch",
            component: Component::Plexus,
            path: path("ck-sandbox-launch"),
            missing: true,
        },
        DamagedProgram {
            binary: "ck-mcp-stdio-adapter",
            component: Component::Plexus,
            path: path("ck-mcp-stdio-adapter"),
            missing: false,
        },
        DamagedProgram {
            binary: "ck-synapse-worker-cuda",
            component: Component::Synapse,
            path: path("libcublas.so.13"),
            missing: true,
        },
    ];
    let result = execute(host);
    assert_eq!(result.exit_code, 1);
    for (id, binary) in [
        ("install.binary_missing", "ck-sandbox-launch"),
        ("install.binary_changed", "ck-mcp-stdio-adapter"),
    ] {
        let evidence = &finding(&result, id).evidence;
        assert_eq!(evidence["binary"], binary);
        assert_eq!(evidence["component"], "plexus");
    }
    // The component decides which setup command the person reads.
    assert!(result.document.findings.iter().any(|finding| {
        finding.id == "install.binary_missing"
            && finding.evidence["binary"] == "ck-synapse-worker-cuda"
            && finding.evidence["component"] == "synapse"
    }));
}

#[test]
fn install_missing_binaries_are_distinct_from_path_failure_and_unknown_version() {
    let mut host = Fixture::new("doctor-install-empty");
    host.binaries = Ok([false, false]);
    let result = execute(host);
    assert_eq!(result.exit_code, 1);
    assert_eq!(
        result
            .document
            .findings
            .iter()
            .filter(|f| f.id == "install.binary_missing")
            .map(|f| &f.evidence["binary"])
            .collect::<Vec<_>>(),
        [&json!("ck-subc"), &json!("ck")]
    );
    assert_eq!(
        finding(&result, "install.versions").evidence,
        json!({"binaries":{}})
    );

    let mut host = Fixture::new("doctor-install-invalid-path");
    host.binaries = Err("home is unavailable".into());
    host.versions.insert("ck".into(), "unknown".into());
    let result = execute(host);
    assert!(!ids(&result).contains(&"install.binary_missing"));
    assert_eq!(
        finding(&result, "install.check_failed").evidence["check"],
        "runtime_paths"
    );
    assert_eq!(
        finding(&result, "install.versions").evidence["binaries"]["ck"],
        "unknown"
    );
}

#[test]
fn unanswered_daemon_is_classified_without_believing_connection_pid() {
    for (state, pid, entry, id) in [
        (ManagerState::NotLoaded, None, None, "daemon.not_running"),
        (
            ManagerState::Running,
            Some(44),
            Some(ProcessEntry {
                pid: 44,
                start_time_ms: Some(5),
            }),
            "daemon.unreachable",
        ),
        (ManagerState::Running, Some(44), None, "daemon.unreachable"),
        (ManagerState::Running, None, None, "daemon.unreachable"),
    ] {
        let expected_entry = serde_json::to_value(&entry).unwrap();
        let mut host = Fixture::new("doctor-offline");
        host.answers = false;
        host.set_manager(state, MarkerState::Absent, pid);
        host.process = entry;
        let result = execute(host);
        assert_eq!(result.exit_code, 1);
        assert!(!result.document.daemon_answered);
        let evidence = &finding(&result, id).evidence;
        assert_eq!(evidence["connection_pid_hint"], std::process::id());
        assert_eq!(evidence["recorded_pid"], json!(pid));
        assert_eq!(evidence["process_entry"], expected_entry);
        assert_eq!(result.log_tails.len(), 0);
        assert_eq!(
            ids(&result)
                .iter()
                .filter(|id| **id == "module.daemon_unavailable")
                .count(),
            1
        );
    }

    let mut host = Fixture::new("doctor-manager-unknown");
    host.answers = false;
    host.manager = (Err("manager command failed".into()), MarkerState::Unknown);
    let result = execute(host);
    let unreachable = finding(&result, "daemon.unreachable");
    assert_eq!(unreachable.evidence["manager"], "unknown");
    assert_eq!(
        unreachable.evidence["manager_error"],
        "manager command failed"
    );
    assert!(!unreachable.summary.contains("prompt"));
    assert_eq!(
        finding(&result, "service.unknown").severity,
        Severity::Warning
    );
}

#[test]
fn offline_override_names_path_no_local_inference_or_logs_or_offer() {
    let mut host = Fixture::new("doctor-override");
    host.answers = false;
    host.set_manager(ManagerState::Running, MarkerState::Absent, Some(44));
    host.configured = Ok(vec!["module".into()]);
    let window = host.add_window(0, 1, WindowPhase::Update(Liveness::Gone));
    host.windows.get_mut().unwrap().push(window);
    let logs = Arc::new(FakeLogs::default());
    let path = host.scratch.path().join("named.json");
    let result = run_with(
        Arc::new(host),
        DoctorOptions {
            connection_override: Some(path.clone()),
            fix: false,
        },
        logs.clone(),
        &fixture_limits(),
    );
    let unreachable = finding(&result, "daemon.unreachable");
    assert!(unreachable.summary.contains(path.to_str().unwrap()));
    assert_eq!(unreachable.evidence["manager"], "unknown");
    assert_eq!(unreachable.evidence["recorded_pid"], Value::Null);
    assert_eq!(
        unreachable.evidence["connection_pid_hint"],
        std::process::id()
    );
    assert!(result.document.offer.is_none());
    assert!(ids(&result).contains(&"window.interrupted"));
    assert!(logs.seen.lock().unwrap().is_empty());
    assert!(result.log_tails.is_empty());
}

#[cfg(feature = "test-support")]
pub(crate) fn run_with_blocked_describe(
    observation: (Result<Job, String>, MarkerState),
) -> DoctorRun {
    let mut host = Fixture::new("doctor-describe-late");
    let gate = Arc::new(Gate::default());
    host.describe_gate = Some(gate.clone());
    host.manager = observation;
    let result = execute_with_limits(
        host,
        &Limits {
            describe: RPC_TIMEOUT,
            ..fixture_limits()
        },
    );
    // Unblock describe so its detached worker can exit.
    gate.open();
    result
}

#[test]
fn cpu_delta_uses_both_durations_and_a_strict_core_threshold() {
    for (user, system, cores, severity) in [
        (2500, 700, 1.0, None),
        (2501, 700, 3001.0 / 3000.0, Some(Severity::Warning)),
        (5500, 700, 2.0, Some(Severity::Warning)),
        (5501, 700, 6001.0 / 3000.0, Some(Severity::Error)),
    ] {
        let sample = cpu_delta(
            Some(usage(100, 100, 1)),
            Some(usage(user, system, 25)),
            Duration::from_secs(3),
        )
        .unwrap();
        let findings = resources(Ok(sample));
        assert!((findings[0].evidence["cores"].as_f64().unwrap() - cores).abs() < 1e-10);
        assert_eq!(findings[0].evidence["cpu_ms"], user + system - 200);
        assert_eq!(findings[0].evidence["elapsed_ms"], 3000);
        assert_eq!(findings[0].evidence["memory_bytes"], 25);
        assert_eq!(findings[0].evidence["memory_kind"], "resident_set");
        assert_eq!(
            findings.get(1).map(|f| (f.id.as_str(), f.severity)),
            severity.map(|s| ("daemon.cpu_high", s))
        );
    }
}

#[test]
fn cpu_does_not_measure_a_changed_pid_or_absent_row() {
    let mut host = Fixture::new("doctor-cpu-reuse");
    host.process_changed = true;
    host.set_daemon(FakeDaemon {
        resource_row: true,
        ..FakeDaemon::default()
    });
    let result = execute(host);
    assert_eq!(
        finding(&result, "daemon.resources").evidence["reason"],
        "process changed"
    );
    assert_eq!(
        finding(&result, "daemon.resources").evidence["cores"],
        Value::Null
    );
    let result = execute(Fixture::new("doctor-no-resource-row"));
    assert_eq!(
        finding(&result, "daemon.resources").evidence["reason"],
        "no resource row"
    );
}

/// The checks themselves make the service work, which is no fault of it.
#[test]
fn cpu_is_measured_again_after_the_checks_if_they_kept_the_service_busy() {
    for (cpu_used, still_busy) in [
        (vec![0, 60_000], false),
        (vec![0, 60_000, 60_000, 120_000], true),
    ] {
        let mut host = Fixture::new("doctor-cpu-again");
        host.cpu_used = cpu_used;
        host.set_daemon(FakeDaemon {
            resource_row: true,
            ..FakeDaemon::default()
        });
        let result = execute(host);
        let count = |id| {
            result
                .document
                .findings
                .iter()
                .filter(|row| row.id == id)
                .count()
        };
        assert_eq!(count("daemon.resources"), 1);
        assert_eq!(count("daemon.cpu_high"), usize::from(still_busy));
        let used = &finding(&result, "daemon.resources").evidence["cpu_ms"];
        assert_eq!(used, if still_busy { 60_000 } else { 0 });
    }
}

#[test]
fn cpu_measures_the_same_birth_after_an_epoch_step() {
    let mut host = Fixture::new("doctor-cpu-clock-step");
    host.epoch_step = true;
    host.set_daemon(FakeDaemon {
        resource_row: true,
        ..FakeDaemon::default()
    });
    let result = execute(host);
    let evidence = &finding(&result, "daemon.resources").evidence;
    assert_eq!(evidence["reason"], Value::Null);
    assert_eq!(evidence["cpu_ms"], 0);
}

#[test]
fn disk_uses_existing_ancestor_and_strict_space_limits() {
    const GIB: u64 = 1 << 30;
    for (total, free, severity) in [
        (20 * GIB, 5 * GIB, None),
        (20 * GIB, 5 * GIB - 1, Some(Severity::Warning)),
        (20 * GIB, 2 * GIB, Some(Severity::Warning)),
        (20 * GIB, 2 * GIB - 1, Some(Severity::Error)),
        (600 * GIB, 6 * GIB, None),
        (600 * GIB, 6 * GIB - 1, Some(Severity::Error)),
    ] {
        let mut host = Fixture::new("doctor-disk-space");
        let parent = host.data.clone();
        host.data = parent.join("absent/nested");
        host.free_space = Some(free);
        host.total_space = total;
        let host = Arc::new(host);
        let run = run_with(
            host.clone(),
            DoctorOptions::default(),
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        );
        assert_eq!(host.disk_path.lock().unwrap().as_ref(), Some(&parent));
        assert!(!host.data.exists());
        assert_eq!(
            run.document
                .findings
                .iter()
                .find(|f| f.id == "disk.low_space")
                .map(|f| f.severity),
            severity,
            "{free} bytes free on a {total} byte volume"
        );
    }
    let mut host = Fixture::new("doctor-disk-no-space-reading");
    host.free_space = None;
    assert_eq!(
        finding(&execute(host), "disk.check_failed").evidence["check"],
        "disk_space"
    );
}

#[test]
fn doctor_operator_prompt_names_both_fixes_in_the_default_report() {
    use subc_control::operator_prompt::OperatorPrompt;
    let mut host = Fixture::new("doctor-operator-prompt");
    host.operator_prompt = Some(crate::setup::operator_prompt::Missing {
        rule: true,
        outdated: false,
        password_unknown: false,
        prompt: OperatorPrompt::password_missing("ada"),
    });
    let run = execute(host);
    let ids = ["account.password_missing", "service.operator_prompt"];
    let rows: Vec<_> = run
        .document
        .findings
        .iter()
        .filter(|finding| ids.contains(&finding.id.as_str()))
        .collect();
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ids
    );
    let summary = "This computer can't ask \"Verify it's you\" yet, so it can't approve changes.";
    for (row, command) in rows
        .into_iter()
        .zip(["sudo passwd ada", "ck setup operator-prompt"])
    {
        assert_eq!(row.severity, Severity::Info);
        assert_eq!(row.summary, summary);
        assert_eq!(row.evidence["command"], command);
    }
    let plain = plain_tests::render(&run.document, None, false);
    let plain = String::from_utf8_lossy(&plain);
    let password = plain
        .find("Run: sudo passwd ada")
        .expect("password command");
    let setup = plain
        .find("Run: ck setup operator-prompt")
        .expect("rule command");
    assert!(password < setup, "{plain}");
    assert_eq!(plain.matches(summary).count(), 2, "{plain}");
}

#[test]
fn doctor_operator_prompt_leaves_an_unreadable_password_state_alone() {
    use subc_control::operator_prompt::OperatorPrompt;
    let mut host = Fixture::new("doctor-operator-prompt-password-unknown");
    host.operator_prompt = Some(crate::setup::operator_prompt::Missing {
        rule: true,
        outdated: false,
        password_unknown: true,
        prompt: OperatorPrompt::rule_missing(),
    });
    let run = execute(host);
    assert_eq!(
        finding(&run, "service.operator_prompt").evidence["command"],
        "ck setup operator-prompt"
    );
    assert!(!ids(&run).contains(&"account.password_missing"));

    let run = execute(Fixture::new("doctor-operator-prompt-ready"));
    assert!(!ids(&run).contains(&"service.operator_prompt"));
    assert!(!ids(&run).contains(&"account.password_missing"));
}

#[test]
fn doctor_operator_prompt_is_quiet_if_it_cannot_finish_the_check() {
    let run = execute_with_limits(
        Fixture::new("doctor-operator-prompt-deadline"),
        &Limits {
            local: Duration::ZERO,
            ..fixture_limits()
        },
    );
    assert!(run.document.findings.iter().all(|finding| {
        !matches!(
            finding.id.as_str(),
            "service.operator_prompt" | "account.password_missing"
        ) && finding.evidence["check"] != "operator_prompt"
    }));
}

#[test]
fn doctor_operator_prompt_is_only_checked_on_linux() {
    use crate::setup::runtime::RuntimePlatform;
    use subc_control::operator_prompt::OperatorPrompt;
    for platform in [RuntimePlatform::Macos, RuntimePlatform::Windows] {
        let mut host = Fixture::new("doctor-operator-prompt-native");
        host.platform = platform;
        host.operator_prompt = Some(crate::setup::operator_prompt::Missing {
            rule: true,
            outdated: false,
            password_unknown: false,
            prompt: OperatorPrompt::password_missing("ada"),
        });
        let run = execute(host);
        assert!(
            !ids(&run).contains(&"service.operator_prompt"),
            "{platform:?}"
        );
        assert!(
            !ids(&run).contains(&"account.password_missing"),
            "{platform:?}"
        );
    }
}

#[test]
fn doctor_operator_prompt_still_warns_when_polkit_is_not_running() {
    let prompt = subc_control::operator_prompt::OperatorPrompt::no_polkit();
    let mut host = Fixture::new("doctor-operator-prompt-no-polkit");
    host.operator_prompt = Some(crate::setup::operator_prompt::Missing {
        rule: false,
        outdated: false,
        password_unknown: false,
        prompt: prompt.clone(),
    });
    let run = execute(host);
    let row = finding(&run, "service.operator_prompt");
    assert_eq!(row.severity, Severity::Warning);
    assert_eq!(row.summary, prompt.message);
    assert!(row.evidence["command"].is_null());
}

#[test]
fn programs_that_may_look_into_each_other_are_a_warning_with_or_without_alfonso() {
    for alfonso in [false, true] {
        let mut host = Fixture::new("doctor-program-protection");
        host.programs_unprotected = Some(alfonso);
        let run = execute(host);
        let finding = finding(&run, "service.program_protection");
        assert_eq!(finding.severity, Severity::Warning);
        assert_eq!(finding.layer, Layer::Service);
        assert!(finding.summary.contains("can't use your saved keys"));
        assert_eq!(finding.summary.contains("Alfonso's window"), alfonso);
        assert_eq!(
            finding.evidence,
            json!({"alfonso": alfonso, "command": "ck setup operator-prompt"})
        );
    }
    let run = execute(Fixture::new("doctor-programs-protected"));
    assert!(!ids(&run).contains(&"service.program_protection"));
}

#[cfg(unix)]
#[test]
fn unix_permissions_find_only_access_that_matters_without_repairing() {
    use std::os::unix::fs::PermissionsExt;
    let host = Arc::new(Fixture::new("doctor-modes"));
    let run = host.scratch.path().join("run");
    let settings = host.scratch.path().join("settings");
    let file = run.join("connection.json");
    fs::create_dir(&run).unwrap();
    fs::create_dir(&settings).unwrap();
    fs::write(&file, "test").unwrap();
    for (path, mode) in [
        (&run, 0o770),
        (&file, 0o640),
        (&host.data, 0o775),
        (&settings, 0o772),
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    let pass = || {
        run_with(
            host.clone(),
            DoctorOptions::default(),
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        )
    };
    let result = pass();
    let permissions = result
        .document
        .findings
        .iter()
        .filter(|f| f.id == "disk.folder_permissions")
        .collect::<Vec<_>>();
    assert_eq!(
        permissions.iter().map(|f| f.severity).collect::<Vec<_>>(),
        [
            Severity::Error,
            Severity::Error,
            Severity::Warning,
            Severity::Warning
        ]
    );
    assert_eq!(
        permissions
            .iter()
            .map(|f| f.evidence["mode"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [0o770, 0o640, 0o775, 0o772]
    );
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o640
    );
    fs::set_permissions(&run, fs::Permissions::from_mode(0o1777)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let result = pass();
    assert_eq!(
        result
            .document
            .findings
            .iter()
            .filter(|f| f.id == "disk.folder_permissions")
            .count(),
        2
    );
    assert_eq!(
        fs::metadata(run).unwrap().permissions().mode() & 0o7777,
        0o1777
    );
}

#[cfg(windows)]
#[test]
fn windows_permissions_find_broad_grants_without_repairing() {
    use subc_os::windows_acl::{
        create_private_dir, create_private_file, test_support::grant_everyone_read,
        verify_private_dir,
    };

    let host = Arc::new(Fixture::new("doctor-windows-permissions"));
    let run = host.scratch.join("run");
    let settings = host.scratch.join("settings");
    let file = run.join("connection.json");
    for path in [&host.data, &settings, &run] {
        create_private_dir(path).unwrap();
    }
    drop(create_private_file(&file).unwrap());
    let pass = || {
        run_with(
            host.clone(),
            DoctorOptions::default(),
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        )
        .document
        .findings
        .into_iter()
        .filter(|f| f.layer == Layer::Disk)
        .collect::<Vec<_>>()
    };
    assert!(pass().is_empty(), "owner-only ACLs must not be flagged");
    for path in [&host.data, &settings, &run, &file] {
        grant_everyone_read(path);
    }
    let findings = pass();
    assert_eq!(findings.len(), 4, "{findings:?}");
    for (path, severity) in [
        (&host.data, Severity::Warning),
        (&settings, Severity::Warning),
        (&run, Severity::Error),
        (&file, Severity::Error),
    ] {
        let row = findings
            .iter()
            .find(|row| row.evidence["path"] == path.to_string_lossy().as_ref())
            .unwrap();
        assert_eq!(row.id, "disk.folder_permissions");
        assert_eq!(row.severity, severity);
        assert!(row.evidence["reason"]
            .as_str()
            .unwrap()
            .contains("another user or group"));
    }
    assert!(
        verify_private_dir(&run).is_err(),
        "checking must not narrow the ACL"
    );
}

#[test]
fn sweep_findings_report_failing_modules_for_older_updates_and_expire_space_notes() {
    use crate::window::{
        journal,
        sweep::DAY_MS,
        update::{Health, Observation, UpdateMetadata},
    };

    let host = Fixture::new("doctor-swept-updates");
    let now = now_ms();
    let newest = host.add_window(0, 1, WindowPhase::Idle);
    let next = host.add_window(1000, 2, WindowPhase::Idle);
    let older = host.add_window(2000, 3, WindowPhase::Idle);
    let closed = host.add_window(0, 4, WindowPhase::Empty);
    let id = |row: &WindowRow| row.0.as_ref().unwrap().id.clone();
    let root = host.data.canonicalize().unwrap();
    let mut record = Locked::open(&root, &id(&closed)).unwrap();
    record.append(journal::Record::Kept).unwrap();
    let closed = (Ok(record.snapshot().clone()), None);
    let mut a = UpdateMetadata::new("An older upgrade".into(), None);
    a.finished_ms = Some(now - DAY_MS);
    a.modules.push("daemon".into());
    let mut sample = Observation::first(Health::Unhealthy, now);
    sample.first_unhealthy_ms = Some(now - 1000);
    sample.failing = true;
    a.health.insert("provider".into(), sample);
    a.down_before = Some(Default::default());
    let old_record = serde_json::to_value(a).unwrap();
    assert!(old_record.get("parts").is_none());
    let a: UpdateMetadata = serde_json::from_value(old_record).unwrap();
    let mut b = UpdateMetadata::new("Latest upgrade".into(), None);
    b.finished_ms = Some(now);
    let mut next_meta = UpdateMetadata::new("Middle upgrade".into(), None);
    next_meta.finished_ms = Some(now - 1000);
    let mut c = UpdateMetadata::new("Space-saving upgrade".into(), None);
    c.parts.push("core".into());
    c.finished_ms = Some(now - 1000);
    c.close_reason = Some("low-space".into());
    c.closed_ms = Some(now);
    let make_scan = |rows| WindowScan {
        metadata: BTreeMap::from([
            (id(&newest), b.clone()),
            (id(&next), next_meta.clone()),
            (id(&older), a.clone()),
            (id(&closed), c.clone()),
        ]),
        rows,
        ..WindowScan::default()
    };
    let all_rows = || vec![closed.clone(), newest.clone(), next.clone(), older.clone()];
    let classify = |rows, time| {
        super::window_checks::classify(
            make_scan(rows),
            Check::Finished(Ok(SweepReport::default())),
            time,
        )
    };
    let found = classify(all_rows(), now + DAY_MS - 1);
    assert!(
        found.offer.is_none(),
        "undo must not target an older update"
    );
    assert_eq!(found.findings.len(), 2, "{:?}", found.findings);
    let warning = found
        .findings
        .iter()
        .find(|item| item.id == "window.unhealthy_update")
        .unwrap();
    assert_eq!(warning.severity, Severity::Warning);
    assert_eq!(warning.evidence["window_id"], id(&older));
    assert_eq!(warning.evidence["first_unhealthy_ms"], now - 1000);
    assert_eq!(warning.evidence["title"], "An older upgrade");
    let cause = warning.causes.as_ref().unwrap().first().to_json_value();
    assert_eq!(cause["code"], "update_module_unhealthy");
    assert_eq!(
        cause["values"],
        json!({"at": now - DAY_MS, "module": {"id":"provider"}})
    );
    assert!(warning.summary.contains("provider"));
    assert!(warning.summary.contains("An older upgrade"));
    assert!(!warning.summary.contains("Undo"), "{}", warning.summary);
    assert!(!warning.summary.contains("Space-saving upgrade"));
    let note = found
        .findings
        .iter()
        .find(|item| item.id == "window.closed_low_space")
        .unwrap();
    assert_eq!(note.severity, Severity::Info);
    assert_eq!(note.evidence["window_id"], id(&closed));
    let cause = note.causes.as_ref().unwrap().first().to_json_value();
    assert_eq!(cause["code"], "update_closed_low_space");
    assert_eq!(
        cause["values"],
        json!({"at": now - 1000, "parts": {"names":["CortexKit (subconscious)"], "total": 1}})
    );
    let later = classify(all_rows(), now + DAY_MS);
    assert_eq!(later.findings.len(), 1);
    assert_eq!(later.findings[0].id, "window.unhealthy_update");

    let only_open_id = id(&older);
    let found = classify(vec![closed.clone(), older.clone()], now);
    let offer = found.offer.expect("the newest open update can be undone");
    assert_eq!(offer.window_id, only_open_id);
    assert_eq!(offer.command, "ck upgrade --undo");
}

#[test]
fn unfinished_update_causes_name_known_parts_and_when_the_update_began() {
    use crate::window::update::UpdateMetadata;

    for (phase, code) in [
        (WindowPhase::Update(Liveness::Gone), "update_interrupted"),
        (WindowPhase::Update(Liveness::Alive), "update_running"),
        (
            WindowPhase::Revert(Liveness::Gone),
            "update_undo_interrupted",
        ),
        (WindowPhase::Revert(Liveness::Alive), "update_undo_running"),
        (
            WindowPhase::Revert(Liveness::Unreadable),
            "update_undo_unconfirmed",
        ),
    ] {
        let host = Fixture::new("doctor-window-cause-facts");
        let row = host.add_window(10_000, 1, phase);
        let snap = row.0.as_ref().unwrap();
        let (id, began_ms) = (snap.id.clone(), snap.began_ms);
        let mut meta = UpdateMetadata::new("Update title for people".into(), None);
        meta.parts = vec!["core".into(), "claustrum".into(), "future-part".into()];
        let found = super::window_checks::classify(
            WindowScan {
                rows: vec![row],
                metadata: BTreeMap::from([(id, meta)]),
                ..WindowScan::default()
            },
            Check::Finished(Ok(SweepReport::default())),
            now_ms(),
        );
        let [finding] = &found.findings[..] else {
            panic!("expected one window finding")
        };
        assert_eq!(finding.evidence["title"], "Update title for people");
        let cause = finding.causes.as_ref().unwrap().first().to_json_value();
        assert_eq!(cause["code"], code);
        assert_eq!(cause["values"]["at"], began_ms);
        assert_eq!(
            cause["values"]["parts"],
            json!({"names": ["CortexKit (subconscious)", "Credential Vault (claustrum)"], "total": 2})
        );
        assert!(cause["values"].get("title").is_none());
        if code == "update_interrupted" {
            assert_eq!(cause["values"]["step"], 1);
            assert_eq!(cause["values"]["total"], 1);
        }
    }
}

/// An undo restores old programs, which parts installed since may not work with. So
/// doctor advises it only where the update made a module worse.
#[test]
fn an_undo_is_advised_only_for_a_module_that_the_update_made_worse() {
    use crate::window::update::UpdateMetadata;

    let host = Fixture::new("doctor-advised-undo");
    let window = host.add_window(0, 1, WindowPhase::Idle);
    let id = window.0.as_ref().unwrap().id.clone();
    let advised = |health: &str, failing: Option<bool>, down_before: Option<&[&str]>| {
        let mut record = json!({
            "title": "Updated Credential Vault at 10:24", "finished_ms": now_ms(),
            "health": {"claustrum": {
                "status": health, "sampled_ms": now_ms(), "first_unhealthy_ms": 1,
            }},
        });
        if let Some(failing) = failing {
            record["health"]["claustrum"]["failing"] = failing.into();
        }
        if let Some(modules) = down_before {
            record["down_before"] = json!(modules);
        }
        let meta: UpdateMetadata = serde_json::from_value(record).unwrap();
        let found = super::window_checks::classify(
            WindowScan {
                rows: vec![window.clone()],
                metadata: BTreeMap::from([(id.clone(), meta)]),
                ..WindowScan::default()
            },
            Check::Finished(Ok(SweepReport::default())),
            now_ms(),
        );
        let named = found.findings.len() == 1;
        assert_eq!(named, found.offer.is_some(), "{:?}", found.findings);
        named
    };
    // It doesn't run or reports a failure since the update.
    assert!(advised("unhealthy", Some(true), Some(&[])));
    assert!(advised("unhealthy", Some(true), Some(&["broca"])));
    // Stopped after it had failed.
    assert!(advised("unknown", Some(true), Some(&[])));
    // It was so before.
    assert!(!advised("unhealthy", Some(true), Some(&["claustrum"])));
    // An older ck made the update and didn't note how the modules were. An undo
    // could cost what was saved since, and leave the module as it was before.
    assert!(!advised("unhealthy", Some(true), None));
    // Degraded, or a record of an older ck, which doesn't tell the two apart.
    assert!(!advised("unhealthy", None, Some(&[])));
    // Well again.
    assert!(!advised("healthy", None, Some(&[])));
}

/// An update that a newer one followed can't be taken back by itself, so it
/// asks for attention only while the module still has trouble.
#[test]
fn an_older_update_is_a_note_once_its_module_is_well_again() {
    let update = || {
        Finding::new(
            "window.unhealthy_update",
            Layer::Window,
            Severity::Warning,
            "indexer was unhealthy after an update (Updated Indexer at 10:24)",
            json!({"window_id": "older", "title": "Updated Indexer at 10:24", "module": "indexer"}),
        )
        .for_subject("older:indexer")
    };
    let trouble = |module: &str, severity| {
        Finding::new(
            "module.failed",
            Layer::Module,
            severity,
            "Failed",
            json!({}),
        )
        .for_module(module)
    };
    let offer = |id: &str| Offer {
        window_id: id.into(),
        command: "ck upgrade --undo".into(),
    };
    let severity = |others: Vec<Finding>, offer: Option<Offer>| {
        let mut findings = vec![update()];
        findings.extend(others);
        super::window_checks::settle_older_updates(&mut findings, offer.as_ref());
        findings[0].severity
    };
    assert_eq!(severity(vec![], None), Severity::Info);
    assert_eq!(severity(vec![], Some(offer("newer"))), Severity::Info);
    assert_eq!(
        severity(vec![trouble("mail", Severity::Error)], None),
        Severity::Info
    );
    assert_eq!(
        severity(vec![trouble("indexer", Severity::Info)], None),
        Severity::Info
    );
    assert_eq!(
        severity(vec![trouble("indexer", Severity::Warning)], None),
        Severity::Warning
    );
    assert_eq!(severity(vec![], Some(offer("older"))), Severity::Warning);
}

#[test]
fn update_findings_report_each_interrupted_or_running_state() {
    for (phase, age, id, severity, liveness, offer) in [
        (
            WindowPhase::Update(Liveness::Gone),
            0,
            "window.interrupted",
            Severity::Error,
            Some("gone"),
            true,
        ),
        (
            WindowPhase::Revert(Liveness::Gone),
            0,
            "window.revert_interrupted",
            Severity::Error,
            Some("gone"),
            true,
        ),
        (
            WindowPhase::Revert(Liveness::Alive),
            0,
            "window.reverting",
            Severity::Info,
            Some("alive"),
            false,
        ),
        (
            WindowPhase::Revert(Liveness::Unreadable),
            0,
            "window.reverting",
            Severity::Warning,
            Some("unreadable"),
            false,
        ),
        (
            WindowPhase::Update(Liveness::Alive),
            0,
            "window.update_in_progress",
            Severity::Info,
            Some("alive"),
            false,
        ),
        (
            WindowPhase::Update(Liveness::Unreadable),
            0,
            "window.update_in_progress",
            Severity::Info,
            Some("unreadable"),
            false,
        ),
    ] {
        let host = Fixture::new("doctor-window-state");
        let row = host.add_window(age, 1, phase);
        let window_id = row.0.as_ref().unwrap().id.clone();
        host.windows.lock().unwrap().push(row);
        let result = execute(host);
        let finding = finding(&result, id);
        assert_eq!(finding.owner, "ck");
        assert_eq!(finding.severity, severity);
        assert_eq!(finding.evidence["owner_liveness"], json!(liveness));
        assert_eq!(finding.evidence["window_id"], window_id);
        assert_eq!(
            result.document.offer.as_ref().map(|o| o.command.as_str()),
            offer.then_some("ck upgrade --undo")
        );
        if id == "window.interrupted" {
            assert!(finding.summary.contains("step 1 of 1"));
            assert_eq!(finding.evidence["unfinished_index"], 1);
            assert_eq!(finding.evidence["steps"][0]["action"], "file");
        }
        if id == "window.revert_interrupted" {
            assert!(finding.summary.starts_with("Undoing the update"));
            assert_eq!(finding.evidence["state"], "revert_interrupted");
        }
    }
}

#[test]
fn legacy_finished_updates_have_no_keep_findings_or_offer() {
    for (age, phase) in [
        (0, WindowPhase::Empty),
        (0, WindowPhase::Idle),
        (crate::window::sweep::DAY_MS, WindowPhase::Idle),
    ] {
        let host = Fixture::new("doctor-finished-legacy-update");
        let row = host.add_window(age, 1, phase);
        host.windows.lock().unwrap().push(row);
        let result = execute(host);
        assert!(!result
            .document
            .findings
            .iter()
            .any(|f| f.layer == Layer::Window));
        assert!(result.document.offer.is_none());
    }
}

#[test]
fn a_named_port_in_use_explains_a_stopped_service_but_not_one_that_a_person_stopped() {
    let reason = "The configured port is already in use";
    for (state, marker, id, explained) in [
        (
            ManagerState::Loaded,
            MarkerState::Absent,
            "service.not_running",
            true,
        ),
        (
            ManagerState::NotLoaded,
            MarkerState::Absent,
            "service.not_loaded",
            true,
        ),
        (
            ManagerState::Loaded,
            MarkerState::Present,
            "service.stopped",
            false,
        ),
    ] {
        let mut host = Fixture::new("doctor-port-in-use");
        host.set_manager(state, marker, None);
        host.port_in_use = Some(PortConflict {
            port: 9000,
            reason: reason.into(),
        });
        let result = execute(host);
        let service = finding(&result, id);
        assert_eq!(service.summary == reason, explained, "{service:?}");
        assert_eq!(service.evidence["port_in_use"] == reason, explained);
        let cause = service.causes.as_ref().unwrap().first().to_json_value();
        if explained {
            assert_eq!(cause["code"], "service_port_in_use");
            assert_eq!(cause["values"], json!({"port": 9000}));
        } else {
            assert_eq!(cause["code"], "service_stopped");
            assert!(cause.get("values").is_none());
        }
    }
}

#[test]
fn doctor_names_the_occupied_port_of_a_failed_message_bus() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    for (state, live) in [("failed", false), ("running", true)] {
        let mut host = Fixture::new("doctor-bus-port-in-use");
        let nats = host.data.join("nats");
        fs::create_dir(&nats).unwrap();
        fs::write(
            nats.join("server.conf"),
            format!("listen: \"127.0.0.1:{port}\"\n"),
        )
        .unwrap();
        let mut bus = module(crate::setup::NATS_SERVER_MODULE, state);
        bus.live = live;
        host.set_daemon(FakeDaemon {
            modules: vec![bus],
            ..Default::default()
        });
        let result = execute(host);
        if live {
            assert!(!ids(&result).contains(&"module.bus_port_in_use"));
        } else {
            let found = finding(&result, "module.bus_port_in_use");
            assert_eq!(found.evidence["port"], port);
            assert!(found.summary.contains(&format!("port {port}")));
        }
    }
    let named = module_checks::bus_port_in_use(port, Some("another-listener".into()));
    assert!(named
        .summary
        .contains(&format!("another-listener uses port {port}")));
}

#[test]
fn unreadable_windows_anywhere_block_start_and_withhold_offer_without_hiding_readable_rows() {
    let mut host = Fixture::new("doctor-unreadable-windows");
    host.set_manager(ManagerState::Loaded, MarkerState::Present, None);
    let candidate = host.add_window(0, 1, WindowPhase::Update(Liveness::Gone));
    *host.windows.get_mut().unwrap() = vec![
        (Err(("newest".into(), "truncated".into())), None),
        candidate,
        (Err(("older".into(), "inaccessible".into())), None),
    ];
    let result = execute(host);
    assert!(result.document.offer.is_none());
    assert_eq!(
        finding(&result, "window.interrupted").severity,
        Severity::Error
    );
    assert_eq!(
        finding(&result, "service.stopped").evidence["start_blocked_by"],
        json!({"id":"window.unreadable", "window_id":"newest"})
    );
    let failures = result
        .document
        .findings
        .iter()
        .filter(|f| f.id == "window.unreadable")
        .map(|f| &f.evidence)
        .collect::<Vec<_>>();
    assert_eq!(
        failures,
        [
            &json!({"window_id":"newest", "error":"truncated"}),
            &json!({"window_id":"older", "error":"inaccessible"})
        ]
    );
}

#[test]
fn absent_data_folder_skips_discovery_and_scan_failure_becomes_unreadable_windows_row() {
    let host = Fixture::new("doctor-scan-windows");
    assert!(read_windows(Ok(host.data.join("absent")), || panic!(
        "must not discover Windows for an absent data folder"
    ))
    .is_empty());
    *host.windows.lock().unwrap() =
        read_windows(Ok(host.data.clone()), || Err("scan failed".into()));
    let result = execute(host);
    assert_eq!(
        finding(&result, "window.unreadable").evidence,
        json!({"window_id":"windows", "error":"scan failed"})
    );
}

#[test]
fn stopped_service_points_to_revert_blockers_but_not_interrupted_updates() {
    for (phase, id) in [
        (
            WindowPhase::Revert(Liveness::Gone),
            "window.revert_interrupted",
        ),
        (WindowPhase::Revert(Liveness::Alive), "window.reverting"),
    ] {
        let mut host = Fixture::new("doctor-older-blocker");
        host.set_manager(ManagerState::Loaded, MarkerState::Present, None);
        let newer = host.add_window(0, 1, WindowPhase::Closed);
        let older = host.add_window(1000, 2, phase);
        *host.windows.get_mut().unwrap() = vec![newer, older];
        let result = execute(host);
        assert_eq!(
            result.document.offer.is_some(),
            id == "window.revert_interrupted"
        );
        assert!(ids(&result).contains(&id));
        assert_eq!(
            finding(&result, "service.stopped").evidence["start_blocked_by"]["id"],
            id
        );
    }
    let mut host = Fixture::new("doctor-start-interrupted");
    host.set_manager(ManagerState::Loaded, MarkerState::Present, None);
    let row = host.add_window(0, 1, WindowPhase::Update(Liveness::Gone));
    host.windows.get_mut().unwrap().push(row);
    let result = execute(host);
    assert!(finding(&result, "service.stopped")
        .summary
        .ends_with("`ck stack start`"));
    assert!(result.document.offer.is_some());
}

#[test]
fn an_undo_that_changed_nothing_is_no_finding_and_blocks_no_start() {
    let mut host = Fixture::new("doctor-begun-revert");
    host.set_manager(ManagerState::Loaded, MarkerState::Present, None);
    let row = host.add_window(0, 1, WindowPhase::BegunRevert(Liveness::Gone));
    host.windows.get_mut().unwrap().push(row);
    let result = execute(host);
    assert!(finding(&result, "service.stopped")
        .summary
        .ends_with("`ck stack start`"));
    assert!(!result
        .document
        .findings
        .iter()
        .any(|finding| finding.layer == Layer::Window));
    assert!(result.document.offer.is_none());
}

#[test]
fn stale_marker_is_info_and_a_marker_left_by_a_revert_blocks_start_as_needed() {
    let mut host = Fixture::new("doctor-stale-marker");
    host.set_manager(ManagerState::Running, MarkerState::Stale, Some(44));
    assert_eq!(
        finding(&execute(host), "service.stale_marker").severity,
        Severity::Info
    );

    let mut host = Fixture::new("doctor-revert-marker");
    host.answers = false;
    host.set_manager(ManagerState::NotLoaded, MarkerState::Present, None);
    let row = host.add_window(0, 1, WindowPhase::Revert(Liveness::Gone));
    host.windows.get_mut().unwrap().push(row);
    let result = execute(host);
    assert_eq!(
        finding(&result, "service.stopped").evidence["start_blocked_by"]["id"],
        "window.revert_interrupted"
    );
    assert!(ids(&result).contains(&"daemon.not_running"));
}

#[test]
fn fix_rechecks_only_after_a_revert_that_changes_something() {
    for (outcome, expected_exit, passes, outcome_text) in [
        (RevertOutcome::Reverted, 0, 2, "reverted"),
        (RevertOutcome::StoppedPartWay, 1, 2, "stopped_part_way"),
        (
            RevertOutcome::RefusedBeforeChange,
            2,
            1,
            "refused_before_change",
        ),
    ] {
        let mut host = Fixture::new("doctor-fix-outcome");
        host.outcome = outcome;
        let row = host.add_window(0, 1, WindowPhase::Update(Liveness::Gone));
        let window_id = row.0.as_ref().unwrap().id.clone();
        host.windows.get_mut().unwrap().push(row);
        let host = Arc::new(host);
        let result = run_with(
            host.clone(),
            DoctorOptions {
                fix: true,
                ..DoctorOptions::default()
            },
            Arc::new(FakeLogs::default()),
            &fixture_limits(),
        );
        assert_eq!(*host.reverts.lock().unwrap(), [window_id]);
        assert_eq!(host.connects.load(Ordering::Relaxed), passes);
        assert_eq!(result.exit_code, expected_exit);
        assert_eq!(result.document.ok, passes == 2);
        let report = serde_json::to_value(&result.document).unwrap();
        assert_eq!(report["fix"]["result"]["schema"], "ck.window.result/v1");
        assert_eq!(report["fix"]["result"]["outcome"], outcome_text);
        assert_eq!(report["fix"]["skipped"], Value::Null);
        let fix = result.document.fix.as_ref().unwrap();
        assert!(fix.result.as_ref().unwrap().human().contains(outcome_text));
        assert!(fix
            .findings_before
            .iter()
            .any(|f| f.id == "window.interrupted"));
        if passes == 1 {
            assert_eq!(report["findings"], report["fix"]["findings_before"]);
            assert_eq!(report["fix"]["result"]["message"], "Approval declined");
        }
    }
}

#[test]
fn fix_never_touches_manager_after_deadline_or_with_an_override() {
    let mut host = Fixture::new("doctor-fix-overdue");
    let manager = Arc::new(Gate::default());
    host.manager_gate = Some(manager.clone());
    let row = host.add_window(0, 1, WindowPhase::Update(Liveness::Gone));
    host.windows.get_mut().unwrap().push(row);
    let host = Arc::new(host);
    let result = run_with(
        host.clone(),
        DoctorOptions {
            fix: true,
            ..DoctorOptions::default()
        },
        Arc::new(FakeLogs::default()),
        &Limits {
            budget_override: Some((Budget::Manager, LOCAL_TIMEOUT)),
            ..fixture_limits()
        },
    );
    manager.open();
    assert!(host.reverts.lock().unwrap().is_empty());
    assert!(result.document.offer.is_some());
    assert_eq!(result.exit_code, 1);
    assert_eq!(
        finding(&result, "service.timed_out").severity,
        Severity::Error
    );
    assert_eq!(
        result.document.fix.unwrap().skipped,
        Some(FixSkip::ManagerObservationOverdue)
    );

    let result = run_with(
        host.clone(),
        DoctorOptions {
            fix: true,
            connection_override: Some("named.json".into()),
        },
        Arc::new(FakeLogs::default()),
        &fixture_limits(),
    );
    assert_eq!(host.connects.load(Ordering::Relaxed), 1);
    assert_eq!(result.exit_code, 2);
    assert!(result.document.findings.is_empty());
}

#[test]
fn fix_without_an_offer_does_not_revert_and_exits_by_findings() {
    let host = Arc::new(Fixture::new("doctor-no-fix-needed"));
    let result = run_with(
        host.clone(),
        DoctorOptions {
            fix: true,
            ..DoctorOptions::default()
        },
        Arc::new(FakeLogs::default()),
        &fixture_limits(),
    );
    assert!(host.reverts.lock().unwrap().is_empty());
    assert_eq!(result.exit_code, 0);
    assert_eq!(
        result.document.fix.unwrap().skipped,
        Some(FixSkip::NothingToFix)
    );
}

#[test]
fn blocked_window_and_cpu_workers_are_abandoned_at_their_own_deadlines() {
    let mut host = Fixture::new("doctor-blocked-host");
    let gate = Arc::new(Gate::default());
    host.window_gate = Some(gate.clone());
    host.cpu_gate = Some(gate.clone());
    host.set_daemon(FakeDaemon {
        resource_row: true,
        ..FakeDaemon::default()
    });
    let start = Instant::now();
    let result = execute_with_limits(
        host,
        &Limits {
            window: RPC_TIMEOUT,
            budget_override: Some((Budget::Cpu, LOCAL_TIMEOUT)),
            ..fixture_limits()
        },
    );
    gate.open();
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(ids(&result).contains(&"daemon.timed_out"));
    assert!(ids(&result).contains(&"window.timed_out"));
    assert_eq!(
        finding(&result, "daemon.resources").evidence["reason"],
        "CPU sample timed out"
    );
}

#[test]
fn doctor_reports_a_sweep_that_started_but_did_not_finish() {
    let mut host = Fixture::new("doctor-stalled-sweep");
    let (entered, sweep_started) = mpsc::channel();
    let gate = Arc::new(Gate::default());
    host.sweep = Some(Box::new({
        let gate = gate.clone();
        move || {
            entered.send(()).unwrap();
            gate.wait();
            SweepReport::default()
        }
    }));
    let row = host.add_window(0, 1, WindowPhase::Update(Liveness::Gone));
    host.windows.get_mut().unwrap().push(row);

    let result = execute_with_limits(
        host,
        &Limits {
            sweep: RPC_TIMEOUT,
            ..fixture_limits()
        },
    );
    gate.open();
    sweep_started
        .recv_timeout(FAKE_WAIT_CAP)
        .expect("sweep was not attempted");
    let timed_out = finding(&result, "window.sweep_timed_out");
    assert_eq!(timed_out.severity, Severity::Warning);
    assert!(timed_out
        .summary
        .contains("cleanup was attempted but did not finish"));
    assert!(result.document.offer.is_none());
    assert!(!ids(&result).contains(&"window.interrupted"));
}

#[test]
fn doctor_keeps_a_completed_sweep_result_when_the_window_read_times_out() {
    let mut host = Fixture::new("doctor-stalled-window-read");
    let gate = Arc::new(Gate::default());
    host.window_gate = Some(gate.clone());
    host.sweep = Some(Box::new(|| SweepReport {
        low_space_blocked: Some(LowSpaceBlocked {
            id: "oldest".into(),
            title: "Unverified backup".into(),
            free_bytes: 4096,
            at_ms: 1_798_000_000_000,
            parts: vec!["core".into()],
        }),
        ..SweepReport::default()
    }));

    let result = execute_with_limits(
        host,
        &Limits {
            window: RPC_TIMEOUT,
            ..fixture_limits()
        },
    );
    gate.open();
    assert_eq!(
        finding(&result, "window.timed_out").evidence["check"],
        "window read"
    );
    assert_eq!(
        finding(&result, "window.low_space_blocked").evidence["title"],
        "Unverified backup"
    );
    let blocked = finding(&result, "window.low_space_blocked");
    let cause = blocked.causes.as_ref().unwrap().first().to_json_value();
    assert_eq!(cause["code"], "update_cleanup_blocked");
    assert_eq!(
        cause["values"],
        json!({"at": 1_798_000_000_000u64, "parts": {"names":["CortexKit (subconscious)"], "total": 1}})
    );
}

#[test]
fn list_timeout_stops_module_calls_but_health_errors_do_not_erase_list_verdicts() {
    let mut host = Fixture::new("doctor-list-timeout");
    let gate = Arc::new(Gate::default());
    host.set_daemon(FakeDaemon {
        list_gate: Some(gate.clone()),
        modules: vec![module("m", "running")],
        ..FakeDaemon::default()
    });
    let daemon = host.daemon.clone();
    let result = execute_with_limits(
        host,
        &Limits {
            budget_override: Some((Budget::List, RPC_TIMEOUT)),
            ..fixture_limits()
        },
    );
    gate.open();
    let timeout = finding(&result, "module.timed_out");
    assert_eq!((&*timeout.owner, timeout.severity), ("ck", Severity::Error));
    assert_eq!(timeout.evidence["check"], "supervisor.list");
    assert_eq!(
        finding(&result, "daemon.resources").evidence["reason"],
        "supervisor.list timed out"
    );
    assert!(daemon
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|(check, _, _)| *check == "list" || *check == "health"));

    for health in [Reply::Failed, Reply::TimedOut] {
        let mut host = Fixture::new("doctor-health-failed");
        host.set_daemon(FakeDaemon {
            health,
            modules: vec![module("m", "failed")],
            ..FakeDaemon::default()
        });
        let result = execute(host);
        let failed = finding(&result, "module.check_failed");
        assert_eq!((&*failed.owner, failed.severity), ("ck", Severity::Warning));
        assert_eq!(failed.evidence["check"], "supervisor.health");
        assert_eq!(finding(&result, "module.failed").owner, "m");
    }
}

#[test]
fn module_workers_do_not_start_requests_after_the_pass_cutoff() {
    let mut host = Fixture::new("doctor-many-modules");
    host.set_daemon(FakeDaemon {
        modules: (0..27)
            .map(|n| module(&format!("module-{n:02}"), "running"))
            .collect(),
        job_delay: Duration::from_millis(550),
        ..FakeDaemon::default()
    });
    let daemon = host.daemon.clone();
    let limits = Limits {
        modules: Duration::from_secs(3),
        ..Limits::default()
    };
    let start = Instant::now();
    let result = run_with(
        Arc::new(host),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &limits,
    );
    assert!(start.elapsed() < limits.modules + Duration::from_secs(5));
    assert!(
        result
            .log_tails
            .iter()
            .filter(|tail| tail.source == TailSource::StderrTail)
            .count()
            == 27
    );
    assert_eq!(
        result
            .log_tails
            .iter()
            .filter(|tail| tail.source == TailSource::LogFile)
            .count(),
        27
    );
    let calls = daemon.calls.lock().unwrap();
    assert!(calls
        .iter()
        .all(|(_, _, began)| *began < start + limits.modules));
    let caps = daemon.caps.lock().unwrap();
    assert!(caps
        .iter()
        .all(|(_, lines, bytes)| *lines == 20 && *bytes == 64 * 1024 / 27));
    assert!(
        caps.len() < 27,
        "test load must exceed the allotted job budget"
    );
    for i in 0..27 {
        let module = format!("module-{i:02}");
        assert!(
            calls
                .iter()
                .any(|(check, id, _)| *check == "terminals" && id == &module)
                || result
                    .document
                    .findings
                    .iter()
                    .any(|f| f.owner == module && f.id == "module.timed_out")
        );
    }
}

#[tokio::test]
async fn dropped_connection_discards_in_flight_reply_and_never_runs_later_reads() {
    let fence = ConnectionFence::default();
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(matches!(
        fence.read(deadline, async { Ok::<_, String>(7) }).await,
        Ok(7)
    ));
    let in_flight = fence
        .read(deadline, async {
            fence.drop_observed();
            Ok::<_, String>(8)
        })
        .await;
    assert!(matches!(in_flight, Err(RpcError::ConnectionLost)));
    let run_next = || -> Result<u32, String> { panic!("a subsequent RPC must not be polled") };
    let next = fence.read(deadline, async { run_next() }).await;
    assert!(matches!(next, Err(RpcError::ConnectionLost)));
}

#[test]
fn lost_connection_after_describe_gets_one_error_not_a_reconnect() {
    let mut host = Fixture::new("doctor-disconnect");
    host.set_daemon(FakeDaemon {
        list: Reply::Lost,
        health: Reply::Lost,
        ..FakeDaemon::default()
    });
    let host = Arc::new(host);
    let result = run_with(
        host.clone(),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &fixture_limits(),
    );
    assert_eq!(host.connects.load(Ordering::Relaxed), 1);
    assert!(result.document.daemon_answered);
    assert_eq!(result.exit_code, 1);
    assert_eq!(
        ids(&result)
            .iter()
            .filter(|id| **id == "daemon.connection_lost")
            .count(),
        1
    );
    assert_eq!(
        finding(&result, "daemon.connection_lost").evidence,
        json!({"step":"supervisor.list"})
    );
    assert_eq!(
        ids(&result)
            .iter()
            .filter(|id| **id == "module.check_failed")
            .count(),
        2
    );
    assert!(result.log_tails.is_empty());
}

#[test]
fn all_module_states_are_mapped_without_inventing_health_for_future_states() {
    for (state, code, severity, exit) in [
        ("running", None, Severity::Info, 0),
        ("failed", Some("module.failed"), Severity::Error, 1),
        (
            "unresponsive",
            Some("module.unresponsive"),
            Severity::Error,
            1,
        ),
        ("starting", Some("module.starting"), Severity::Info, 0),
        ("restarting", Some("module.restarting"), Severity::Info, 0),
        ("draining", Some("module.draining"), Severity::Info, 0),
        ("stopped", None, Severity::Info, 0),
        ("disabled", None, Severity::Info, 0),
        (
            "future_state",
            Some("module.unknown_state"),
            Severity::Warning,
            0,
        ),
    ] {
        let mut row = module("sample", state);
        if matches!(state, "stopped" | "disabled") {
            row.enabled = false;
        }
        if state == "future_state" {
            row.health = Health::Failing;
            row.last_probe_ms = Some(42);
            row.live = false;
        }
        // Classify completed data: slow RPC workers must not affect how a state maps.
        let tail = LogTailRecord::empty("sample", TailSource::StderrTail, TailStatus::Captured);
        let mut pass = Pass::default();
        pass.findings
            .extend(module_checks::classify(&row, None, None, &tail, 0));
        let result = pass.report(None, None, None);
        assert_eq!(result.exit_code, exit, "state={state}: {:?}", ids(&result));
        let findings = &result.document.findings;
        assert_eq!(findings.len(), usize::from(code.is_some()), "state={state}");
        if let Some(code) = code {
            assert_eq!(
                (
                    &*findings[0].id,
                    findings[0].layer,
                    findings[0].severity,
                    &*findings[0].owner
                ),
                (code, Layer::Module, severity, "sample"),
                "state={state}"
            );
            assert_eq!(findings[0].evidence["state"], state, "state={state}");
            if state == "future_state" {
                assert!(
                    findings[0].summary.contains("\"future_state\""),
                    "state={state}"
                );
            }
        }
    }
}

fn exit_entry(kind: Option<TerminalExitKind>, disposition: TerminalDisposition) -> TerminalEntry {
    TerminalEntry {
        daemon_incarnation: None,
        at_ms: now_ms() - 100,
        exit_code: Some(1),
        exit_signal: None,
        disposition,
        exit_kind: kind,
        disposition_detail: None,
    }
}

fn crash_exits() -> Vec<TerminalEntry> {
    vec![
        exit_entry(
            Some(TerminalExitKind::Crash),
            TerminalDisposition::Restarting
        );
        3
    ]
}

#[test]
fn crash_loop_counts_only_recent_crashes_and_windowed_restarts_and_keeps_tail() {
    let mut module = module("m", "running");
    module.restart_count = Some(3);
    module.max_restarts = Some(3);
    module.restart_window_secs = Some(600);
    let mut host = Fixture::new("doctor-crash-loop");
    let tail = StderrTail {
        capture: StderrCaptureState::Captured,
        entries: (0..10)
            .map(|n| StderrTailEntry::Line {
                text: format!("line {n}"),
                at_ms: Some(42),
                truncated: false,
            })
            .collect(),
        dropped_lines: 3,
    };
    host.set_daemon(FakeDaemon {
        modules: vec![module.clone()],
        exits: crash_exits(),
        tail_data: BTreeMap::from([("m".into(), tail)]),
        ..FakeDaemon::default()
    });
    let result = execute(host);
    let crash = finding(&result, "module.crash_loop");
    assert_eq!((&*crash.owner, crash.severity), ("m", Severity::Error));
    assert_eq!(crash.evidence["restart_window_secs"], 600);
    assert_eq!(crash.evidence["exits"].as_array().unwrap().len(), 3);
    assert_eq!(crash.evidence["exits"][2]["kind"], "crash");
    assert_eq!(
        crash.evidence["tail"]["entries"].as_array().unwrap().len(),
        5
    );
    assert_eq!(crash.evidence["tail"]["entries"][0]["text"], "line 5");
    assert_eq!(result.log_tails[0].entries.len(), 10);

    let not_crashes = [
        exit_entry(
            Some(TerminalExitKind::Clean),
            TerminalDisposition::Restarting,
        ),
        exit_entry(
            Some(TerminalExitKind::DeliberateSeverance),
            TerminalDisposition::Failed,
        ),
        exit_entry(
            Some(TerminalExitKind::Unknown("later".into())),
            TerminalDisposition::Failed,
        ),
        exit_entry(Some(TerminalExitKind::Crash), TerminalDisposition::Stopped),
        exit_entry(Some(TerminalExitKind::Crash), TerminalDisposition::Disabled),
        exit_entry(
            Some(TerminalExitKind::Crash),
            TerminalDisposition::DaemonShutdown,
        ),
    ];
    for exit in not_crashes {
        let mut host = Fixture::new("doctor-noncrash");
        host.set_daemon(FakeDaemon {
            modules: vec![module.clone()],
            exits: vec![exit; 3],
            ..FakeDaemon::default()
        });
        assert!(!ids(&execute(host)).contains(&"module.crash_loop"));
    }

    let mut host = Fixture::new("doctor-old-crash");
    let mut exits = crash_exits();
    exits[0].at_ms = now_ms().saturating_sub(600_001);
    host.set_daemon(FakeDaemon {
        modules: vec![module.clone()],
        exits,
        ..FakeDaemon::default()
    });
    assert!(!ids(&execute(host)).contains(&"module.crash_loop"));

    let mut host = Fixture::new("doctor-lifetime-restarts");
    module.restart_window_secs = None;
    host.set_daemon(FakeDaemon {
        modules: vec![module],
        exits: crash_exits(),
        ..FakeDaemon::default()
    });
    assert!(!ids(&execute(host)).contains(&"module.crash_loop"));
}

#[test]
fn doctor_causes_keep_a_read_refusal_behind_the_check_cause() {
    let reply = subc_client_rs::CallError::Module(
        subc_protocol::ErrorBody::new("module_not_found", "The part was removed")
            .with_detail(json!({"causes":[{"code":"part_not_installed","group":"not_found"}]})),
    );
    let refused = crate::doctor::module_checks::rpc_finding(
        "supervisor.terminals",
        Some("example"),
        reply.into(),
    );
    assert_eq!(refused.id, "module.check_failed");
    let causes = refused.causes.unwrap();
    assert_eq!(causes.first().code, "check_diagnostic");
    assert_eq!(causes.as_slice()[1].code, "part_not_installed");
    assert_eq!(causes.as_slice()[1].module.as_deref(), Some("subc"));
    assert!(causes.first().started.is_none());
}

#[test]
fn doctor_causes_keep_health_owner_values_and_order() {
    let mut host = Fixture::new("doctor-health-causes");
    let mut row = module("example", "running");
    row.health = Health::Failing;
    row.last_probe_ms = Some(10);
    let mut causes =
        vec![json!({"code":"local_data_unavailable","group":"disk","values":{"count":3}})];
    causes.extend(
        (0..7).map(|i| json!({"code":format!("second_{i}"),"module":"outside","group":"wait"})),
    );
    host.set_daemon(FakeDaemon {
        modules: vec![row],
        health_data: vec![serde_json::from_value(json!({
            "module_id":"example", "status":"failing", "consecutive_failures":2,
            "causes": causes,
        }))
        .unwrap()],
        ..FakeDaemon::default()
    });
    let result = execute(host);
    let found = serde_json::to_value(finding(&result, "module.unhealthy")).unwrap();
    let causes = found["causes"].as_array().unwrap();
    assert_eq!(causes.len(), 8);
    assert_eq!(
        causes[0],
        json!({"code":"module_unhealthy","group":"defect","module":"ck","values":{"module":{"id":"example"}}})
    );
    assert_eq!(
        causes[1],
        json!({"code":"local_data_unavailable","group":"disk","module":"example","values":{"count":3}})
    );
    assert_eq!(
        causes[7],
        json!({"code":"second_5","module":"outside","group":"wait"})
    );
    assert!(found["evidence"].get("causes").is_none());
}

#[test]
fn admission_and_list_health_and_not_serving_use_the_right_inputs() {
    let mut host = Fixture::new("doctor-admission-health");
    let mut refused = module("a-refused", "failed");
    refused.admission_refused = Some("registration_channel_unsupported".into());
    let mut unhealthy = module("b-unhealthy", "running");
    unhealthy.health = Health::Failing;
    unhealthy.last_probe_ms = Some(10);
    let mut degraded = module("c-degraded", "running");
    degraded.health = Health::Degraded;
    degraded.last_probe_ms = Some(11);
    let mut unprobed = module("d-unprobed", "running");
    unprobed.health = Health::Failing;
    let mut not_serving = module("e-not-serving", "running");
    not_serving.live = false;
    not_serving.last_exit_ms = Some(30);
    not_serving.last_exit_code = Some(1);
    let health_data = [json!({"module_id":"b-unhealthy", "status":"ok", "detail":"stale cached reply", "consecutive_failures":2}),
        json!({"module_id":"d-unprobed", "status":"failing", "detail":"old failure", "consecutive_failures":5})]
        .into_iter().map(|value| serde_json::from_value(value).unwrap()).collect();
    host.set_daemon(FakeDaemon {
        modules: vec![refused, unhealthy, degraded, unprobed, not_serving],
        health_data,
        ..FakeDaemon::default()
    });
    let result = execute(host);
    assert!(finding(&result, "module.admission_refused")
        .summary
        .contains("lacks its support declaration"));
    assert!(!ids(&result).contains(&"module.failed"));
    let unhealthy = finding(&result, "module.unhealthy");
    assert_eq!(unhealthy.owner, "b-unhealthy");
    assert_eq!(unhealthy.evidence["health"], "failing");
    assert_eq!(unhealthy.evidence["detail"], "stale cached reply");
    assert_eq!(
        finding(&result, "module.degraded").severity,
        Severity::Warning
    );
    assert_eq!(
        finding(&result, "module.not_serving").evidence["last_exit"]["code"],
        1
    );
    assert!(result
        .document
        .findings
        .iter()
        .all(|f| f.owner != "d-unprobed"));
}

#[test]
fn observed_failure_is_an_error_with_evidence_even_without_a_probe() {
    let mut host = Fixture::new("doctor-observed-health");
    let mut row = module("sample", "running");
    assert!(row.last_probe_ms.is_none());
    let observed = json!({
        "state": "unhealthy", "reason": "no_replies", "since_ms": 60000,
        "detail": "no replies for 1 minute; 5 calls waiting", "module_status": "unknown",
        "counts": subc_control::ObservedReplyCounts::default(),
    });
    row.health = Health::Failing;
    host.set_daemon(FakeDaemon {
        modules: vec![row],
        health_data: vec![serde_json::from_value(json!({
            "module_id":"sample", "status":"failing", "consecutive_failures":0,
            "observed": observed,
        }))
        .unwrap()],
        ..FakeDaemon::default()
    });
    let result = execute(host);
    let found = finding(&result, "module.observed_unhealthy");
    assert_eq!(found.severity, Severity::Error);
    assert_eq!(
        found.summary,
        "sample: no replies for 1 minute; 5 calls waiting"
    );
    assert_eq!(found.evidence["observed"], observed);
    assert!(!ids(&result).contains(&"module.unhealthy"));
}

#[test]
fn intentionally_disabled_modules_ignore_stale_health_crashes_and_tail_timeouts() {
    let mut host = Fixture::new("doctor-disabled-modules");
    let disabled = |id, configured| {
        let mut row = module(id, "stopped");
        row.enabled = false;
        row.configured_enabled = Some(configured);
        row.health = Health::Degraded;
        row.last_probe_ms = Some(42);
        row.restart_count = Some(3);
        row.restart_window_secs = Some(600);
        row.observed = Some(
            serde_json::from_value(json!({
                "state": "unhealthy", "reason": "restart_loop", "since_ms": 60000,
                "detail": "restarted 2 times in 4 minutes: process crashed",
                "counts": subc_control::ObservedReplyCounts::default(),
            }))
            .unwrap(),
        );
        row
    };
    host.set_daemon(FakeDaemon {
        modules: vec![disabled("operator", true), disabled("configured", false)],
        tail: Reply::TimedOut,
        exits: crash_exits(),
        ..FakeDaemon::default()
    });
    let daemon = host.daemon.clone();
    let result = execute(host);
    let module_findings = result
        .document
        .findings
        .iter()
        .filter(|f| f.layer == Layer::Module)
        .collect::<Vec<_>>();
    assert_eq!(module_findings.len(), 1);
    assert_eq!(module_findings[0].id, "module.stopped_by_operator");
    assert_eq!(module_findings[0].owner, "operator");
    assert_eq!(module_findings[0].severity, Severity::Info);
    assert!(daemon
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|(check, _, _)| *check != "terminals"));
    let stderr_tails = result
        .log_tails
        .iter()
        .filter(|tail| tail.source == TailSource::StderrTail)
        .collect::<Vec<_>>();
    assert!(stderr_tails
        .iter()
        .all(|tail| tail.status == TailStatus::RequestTimedOut));
    assert_eq!(stderr_tails.len(), 2);
}

#[test]
fn stderr_records_distinguish_quiet_not_captured_timed_out_and_future_entries() {
    let future = serde_json::from_value(json!({
        "capture":{"state":"future_capture"}, "dropped_lines":3,
        "entries":[{"kind":"process_start"},{"kind":"future_entry","text":"not a line"},{"kind":"line","text":"hello","at_ms":42,"truncated":true}],
    })).unwrap();
    let mixed = module_checks::stderr_tail("future", future);
    assert_eq!(
        serde_json::to_value(&mixed).unwrap(),
        json!({
            "module":"future","source":"stderr_tail","status":"unknown","reason":"future_capture",
            "dropped_lines":3,"truncated":false,"entries":[{"kind":"process_start"}, {"kind":"unknown"},
                {"kind":"line","text":"hello","at_ms":42,"truncated":true}],
        })
    );
    let mut host = Fixture::new("doctor-tail-status");
    host.set_daemon(FakeDaemon {
        modules: ["quiet", "missing", "timeout", "failed"]
            .map(|id| module(id, "running"))
            .to_vec(),
        tail_overrides: BTreeMap::from([
            ("timeout".into(), Reply::TimedOut),
            ("failed".into(), Reply::Failed),
        ]),
        tail_data: BTreeMap::from([(
            "missing".into(),
            StderrTail {
                capture: StderrCaptureState::NotCaptured {
                    reason: "no reader".into(),
                },
                entries: Vec::new(),
                dropped_lines: 0,
            },
        )]),
        ..FakeDaemon::default()
    });
    let result = execute(host);
    assert!(result
        .document
        .findings
        .iter()
        .all(|f| f.layer != Layer::Module));
    let stderr_tails = result
        .log_tails
        .iter()
        .filter(|tail| tail.source == TailSource::StderrTail)
        .collect::<Vec<_>>();
    let statuses = stderr_tails
        .iter()
        .map(|tail| (tail.module.as_str(), tail.status))
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        [
            ("failed", TailStatus::RequestFailed),
            ("missing", TailStatus::NotCaptured),
            ("quiet", TailStatus::Captured),
            ("timeout", TailStatus::RequestTimedOut)
        ]
    );
    assert_eq!(stderr_tails[0].reason.as_deref(), Some("read failed"));
    assert_eq!(stderr_tails[1].reason.as_deref(), Some("no reader"));
    assert_eq!(stderr_tails[2].dropped_lines, Some(0));
    assert_eq!(stderr_tails[3].dropped_lines, None);
    assert!(stderr_tails.iter().all(|tail| tail.entries.is_empty()));
}

#[test]
fn malformed_offline_config_reports_an_error_reading_it() {
    let mut host = Fixture::new("doctor-malformed-config");
    host.answers = false;
    let config = host.data.join("subc.jsonc");
    fs::write(&config, "{ modules: [").unwrap();
    let error = subc_daemon::daemon_config::load(&config)
        .unwrap_err()
        .to_string();
    host.configured = Err(error.clone());
    let result = execute(host);
    assert_eq!(
        finding(&result, "module.check_failed").evidence["message"],
        error
    );
    assert!(result.log_tails.is_empty());
    assert_eq!(
        ids(&result)
            .iter()
            .filter(|id| **id == "module.daemon_unavailable")
            .count(),
        1
    );
}

#[test]
fn offline_preserves_truncated_reads_and_records_modules_left_by_deadline() {
    use module_checks::{offline, OfflineLogs};

    let mut host = Fixture::new("doctor-log-fallback-cutoff");
    host.configured = Ok(vec!["slow".into(), "after".into(), "z-not-started".into()]);
    let gate = Arc::new(Gate::default());
    let (entered, started) = mpsc::channel();
    let logs = Arc::new(FakeLogs {
        block_at: Some((entered, gate.clone())),
        ..FakeLogs::default()
    });
    let worker = OfflineLogs::start(Arc::new(host), logs.clone(), FAKE_WAIT_CAP);
    // When the slow read starts, the first tail is already queued for collection.
    started.recv_timeout(FAKE_WAIT_CAP).unwrap();
    let result = offline(Some(worker.limit_collection_for_test(LOCAL_TIMEOUT)));
    gate.open();
    let finding = |id| result.findings.iter().find(|row| row.id == id).unwrap();
    assert_eq!(finding("module.timed_out").owner, "ck");
    assert_eq!(result.tails.len(), 3);
    let first = &result.tails[0];
    assert_eq!(
        (&*first.module, first.source, first.status),
        ("after", TailSource::LogFile, TailStatus::Read)
    );
    assert_eq!(
        first.reason.as_deref(),
        Some("run folder could not be resolved")
    );
    assert!(first.truncated);
    assert_eq!(first.entries.len(), 20);
    assert_eq!(result.tails[1].status, TailStatus::NotRead);
    assert_eq!(result.tails[2].status, TailStatus::NotRead);
    assert_eq!(*logs.seen.lock().unwrap(), ["after", "slow"]);
    assert_eq!(
        finding("module.daemon_unavailable").evidence["tails"][0]["entries"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        serde_json::to_value(first).unwrap()["entries"][19],
        json!({"kind":"line", "text":"line 19", "truncated":false})
    );
}

#[cfg(target_os = "macos")]
#[test]
fn mac_signature_probe_kills_and_reaps_at_its_budget_and_refuses_late_launch() {
    use std::process::Command;
    let probes = stack_checks::SignatureProbes::default();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(5);
    let started = probes.clone();
    let stuck = thread::spawn(move || started.run(Command::new("/bin/sleep").arg("30"), deadline));
    let pid = wait_for_probe_pid(&probes);
    assert!(probes
        .run(&mut Command::new("/usr/bin/true"), deadline)
        .unwrap());
    assert_eq!(
        stuck.join().unwrap().unwrap_err(),
        "signature probe timed out"
    );
    assert!((Duration::from_secs(3)..Duration::from_secs(5)).contains(&start.elapsed()));
    assert!(subc_os::Process::open(pid).unwrap().is_none());
    let refused = probes
        .run(&mut Command::new("/bin/sleep"), start)
        .unwrap_err();
    assert!(refused.contains("could not start"));
    probes.close();
    assert!(probes
        .run(&mut Command::new("/usr/bin/true"), deadline)
        .is_err());

    let probes = stack_checks::SignatureProbes::default();
    let active = probes.clone();
    let worker = thread::spawn(move || {
        active.run(
            Command::new("/bin/sleep").arg("30"),
            Instant::now() + Duration::from_secs(5),
        )
    });
    let pid = wait_for_probe_pid(&probes);
    probes.close();
    assert!(worker.join().unwrap().is_err());
    assert!(subc_os::Process::open(pid).unwrap().is_none());
}

#[cfg(target_os = "macos")]
fn wait_for_probe_pid(probes: &stack_checks::SignatureProbes) -> u32 {
    (0..200)
        .find_map(|_| {
            probes.active_pid().or_else(|| {
                thread::sleep(Duration::from_millis(5));
                None
            })
        })
        .expect("the signature probe should have started")
}

#[test]
fn blocked_install_and_disk_checks_are_notes_and_do_not_fail_doctor() {
    let mut host = Fixture::new("doctor-local-deadlines");
    let gate = Arc::new(Gate::default());
    host.install_gate = Some(gate.clone());
    host.disk_gate = Some(gate.clone());
    let result = execute_with_limits(
        host,
        &Limits {
            // Long enough for the checks that aren't held, on a busy computer too.
            local: Duration::from_secs(3),
            modules: Duration::from_secs(3),
            ..fixture_limits()
        },
    );
    gate.open();
    assert_eq!(
        finding(&result, "install.timed_out").severity,
        Severity::Info
    );
    assert_eq!(finding(&result, "disk.timed_out").severity, Severity::Info);
    assert!(result.document.ok, "{:?}", result.document.findings);
    assert_eq!(result.exit_code, 0);
    assert!(ids(&result).contains(&"install.versions"));
    assert!(ids(&result).contains(&"daemon.resources"));
}

#[test]
fn install_check_can_finish_after_the_local_deadline() {
    let mut host = Fixture::new("doctor-install-budget");
    host.versions.insert("ck".into(), "1.2.3".into());
    let result = execute_with_limits(
        host,
        &Limits {
            local: Duration::ZERO,
            ..fixture_limits()
        },
    );
    assert!(!ids(&result).contains(&"install.timed_out"));
    assert_eq!(
        finding(&result, "install.versions").evidence["binaries"]["ck"],
        "1.2.3"
    );
}

#[test]
fn terminal_read_failure_or_timeout_is_module_owned_and_keeps_tail() {
    for (reply, id, severity) in [
        (Reply::Failed, "module.check_failed", Severity::Warning),
        (Reply::TimedOut, "module.timed_out", Severity::Error),
    ] {
        let mut host = Fixture::new("doctor-terminal-error");
        host.set_daemon(FakeDaemon {
            modules: vec![module("m", "running")],
            terminal: reply,
            ..FakeDaemon::default()
        });
        let result = execute(host);
        let finding = finding(&result, id);
        assert_eq!((&*finding.owner, finding.severity), ("m", severity));
        assert_eq!(finding.evidence["module"], "m");
        assert_eq!(finding.evidence["check"], "supervisor.terminals");
        assert_eq!(result.log_tails[0].status, TailStatus::Captured);
    }
}

fn own_log_line(module: &str, seconds: u64, body: &str) -> String {
    format!("2026-09-19T00:00:{seconds:02}.000Z INFO  {module}: {body}")
}

fn write_own_log(host: &Fixture, module: &str, body: &str) -> String {
    let logs = host.data.join(module).join("logs");
    fs::create_dir_all(&logs).unwrap();
    let line = own_log_line(module, 1, body);
    fs::write(
        logs.join(format!("{module}.2026-09-19.log")),
        format!("{line}\n"),
    )
    .unwrap();
    line
}

fn stderr_tail_with(text: &str) -> StderrTail {
    StderrTail {
        capture: StderrCaptureState::Captured,
        entries: vec![StderrTailEntry::Line {
            text: text.into(),
            at_ms: Some(42),
            truncated: false,
        }],
        dropped_lines: 0,
    }
}

fn tail_for<'a>(run: &'a DoctorRun, module: &str, source: TailSource) -> &'a LogTailRecord {
    let found = run
        .log_tails
        .iter()
        .filter(|tail| tail.module == module && tail.source == source)
        .collect::<Vec<_>>();
    assert_eq!(
        found.len(),
        1,
        "one {source:?} tail for {module}: {found:?}"
    );
    found[0]
}

fn tail_text(tail: &LogTailRecord) -> String {
    tail.entries
        .iter()
        .filter_map(|entry| match entry {
            TailEntry::Line { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn online_report_keeps_stderr_and_log_file_tails_separate() {
    const MODULE: &str = "sample-mod";
    // (case name, write own log, daemon stderr capture state, expected statuses)
    for case in ["both", "own log only", "stderr only", "none"] {
        let mut host = Fixture::new("doctor-online-both-sources");
        let has_own_log = matches!(case, "both" | "own log only");
        let own_line = if has_own_log {
            write_own_log(&host, MODULE, &format!("OWN_LOG_MARKER {case}"))
        } else {
            String::new()
        };
        let stderr_captured = matches!(case, "both" | "stderr only");
        let stderr_tail = if stderr_captured {
            stderr_tail_with(&format!("STDERR_MARKER {case}"))
        } else {
            StderrTail {
                capture: StderrCaptureState::NotCaptured {
                    reason: "module writes to its own log".into(),
                },
                entries: Vec::new(),
                dropped_lines: 0,
            }
        };
        host.set_daemon(FakeDaemon {
            modules: vec![module(MODULE, "failed")],
            tail_data: BTreeMap::from([(MODULE.into(), stderr_tail)]),
            ..FakeDaemon::default()
        });
        let result = execute(host);
        assert_eq!(result.log_tails.len(), 2, "case {case}");
        let stderr = tail_for(&result, MODULE, TailSource::StderrTail);
        let log_file = tail_for(&result, MODULE, TailSource::LogFile);
        assert_eq!(stderr.source, TailSource::StderrTail);
        assert_eq!(log_file.source, TailSource::LogFile);
        if stderr_captured {
            assert_eq!(stderr.status, TailStatus::Captured, "case {case}");
            assert!(tail_text(stderr).contains(&format!("STDERR_MARKER {case}")));
        } else {
            assert_eq!(stderr.status, TailStatus::NotCaptured, "case {case}");
            assert_eq!(
                stderr.reason.as_deref(),
                Some("module writes to its own log")
            );
        }
        if has_own_log {
            assert_eq!(log_file.status, TailStatus::Read, "case {case}");
            assert_eq!(tail_text(log_file), own_line);
            assert!(!log_file.truncated);
        } else {
            assert_eq!(log_file.status, TailStatus::Absent, "case {case}");
            assert!(log_file.entries.is_empty());
            assert_eq!(log_file.reason, None);
        }

        // Findings and `--json` document only ever see stderr_tail, never log_file.
        let failed = finding(&result, "module.failed");
        assert_eq!(failed.evidence["tail"]["source"], "stderr_tail");
        let document_json = serde_json::to_string(&result.document).unwrap();
        assert!(!document_json.contains("OWN_LOG_MARKER"));
        assert!(serde_json::to_value(&result.document)
            .unwrap()
            .get("log_tails")
            .is_none());
        assert_eq!(result.exit_code, 1);
    }

    // Findings and document are byte-for-byte identical with and without log files.
    let make_host = |name: &str, with_log: bool| {
        let mut host = Fixture::new(name);
        if with_log {
            write_own_log(&host, MODULE, "OWN_LOG_MARKER_ONLY_IN_FILE");
        }
        host.set_daemon(FakeDaemon {
            modules: vec![module(MODULE, "failed")],
            tail_data: BTreeMap::from([(MODULE.into(), stderr_tail_with("STDERR_MARKER_SAME"))]),
            ..FakeDaemon::default()
        });
        host
    };
    let with_log = execute(make_host("doctor-doc-with-own-log", true));
    let without_log = execute(make_host("doctor-doc-without-own-log", false));
    assert_eq!(
        serde_json::to_value(&with_log.document).unwrap(),
        serde_json::to_value(&without_log.document).unwrap()
    );
    assert_eq!(with_log.exit_code, without_log.exit_code);
    assert!(tail_text(tail_for(&with_log, MODULE, TailSource::LogFile))
        .contains("OWN_LOG_MARKER_ONLY_IN_FILE"));
    assert!(tail_for(&without_log, MODULE, TailSource::LogFile)
        .entries
        .is_empty());
}

#[test]
fn online_slow_log_file_read_never_delays_report_or_changes_findings() {
    let gate = Arc::new(Gate::default());
    let build_host = |name: &str, gated: bool| {
        let mut host = Fixture::new(name);
        write_own_log(&host, "slow", "SLOW_OWN_LOG_MARKER");
        write_own_log(&host, "fast", "FAST_OWN_LOG_MARKER");
        if gated {
            host.module_log_gate = Some(("slow".into(), gate.clone()));
        }
        host.set_daemon(FakeDaemon {
            modules: vec![module("slow", "failed"), module("fast", "failed")],
            tail_data: BTreeMap::from([
                ("slow".into(), stderr_tail_with("SLOW_STDERR_MARKER")),
                ("fast".into(), stderr_tail_with("FAST_STDERR_MARKER")),
            ]),
            ..FakeDaemon::default()
        });
        host
    };
    // Long enough for the ordinary reads on a busy computer. Only the report
    // with the held read waits for all of it.
    let limits = Limits {
        rpc: Duration::from_secs(3),
        modules: Duration::from_secs(8),
        ..fixture_limits()
    };
    let control = run_with(
        Arc::new(build_host("doctor-slow-log-control", false)),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &limits,
    );
    assert_eq!(
        tail_for(&control, "slow", TailSource::LogFile).status,
        TailStatus::Read
    );

    let started = Instant::now();
    let result = run_with(
        Arc::new(build_host("doctor-slow-log-gated", true)),
        DoctorOptions::default(),
        Arc::new(FakeLogs::default()),
        &limits,
    );
    gate.open();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(20),
        "slow log read held the report for {elapsed:?}"
    );
    let slow_log = tail_for(&result, "slow", TailSource::LogFile);
    assert_eq!(slow_log.status, TailStatus::NotRead);
    assert!(slow_log.entries.is_empty());
    assert!(slow_log.reason.is_some());
    assert!(
        tail_text(tail_for(&result, "fast", TailSource::LogFile)).contains("FAST_OWN_LOG_MARKER")
    );
    for module in ["slow", "fast"] {
        let stderr = tail_for(&result, module, TailSource::StderrTail);
        assert_eq!(stderr.status, TailStatus::Captured);
    }
    assert_eq!(
        serde_json::to_value(&result.document).unwrap(),
        serde_json::to_value(&control.document).unwrap()
    );
    assert_eq!(result.exit_code, control.exit_code);
}

#[test]
fn online_connection_override_skips_local_module_log_files() {
    let mut host = Fixture::new("doctor-online-override-logs");
    write_own_log(&host, "sample-mod", "LOCAL_OVERRIDE_SECRET_MARKER");
    host.set_daemon(FakeDaemon {
        modules: vec![module("sample-mod", "failed")],
        tail_data: BTreeMap::from([(
            "sample-mod".into(),
            stderr_tail_with("OVERRIDE_STDERR_MARKER"),
        )]),
        ..FakeDaemon::default()
    });
    let result = run_with(
        Arc::new(host),
        DoctorOptions {
            connection_override: Some(PathBuf::from("named-connection.json")),
            fix: false,
        },
        Arc::new(FakeLogs::default()),
        &fixture_limits(),
    );
    let log_file = tail_for(&result, "sample-mod", TailSource::LogFile);
    assert_eq!(log_file.status, TailStatus::NotRead);
    assert!(log_file.entries.is_empty());
    assert_eq!(
        log_file.reason.as_deref(),
        Some(super::module_log::OVERRIDE_REASON)
    );
    assert!(
        tail_text(tail_for(&result, "sample-mod", TailSource::StderrTail))
            .contains("OVERRIDE_STDERR_MARKER")
    );
    assert!(!serde_json::to_string(&result.log_tails)
        .unwrap()
        .contains("LOCAL_OVERRIDE_SECRET_MARKER"));
}

#[test]
fn doctor_account_deletion_default_host_adds_no_finding() {
    let result = execute(Fixture::new("doctor-account-default-none"));
    assert!(!ids(&result).contains(&"account.deletion_pending"));
    assert!(result.document.ok);
    assert_eq!(result.exit_code, 0);
}

#[test]
fn doctor_account_deletion_pending_is_warning_first_in_json_without_failing_pass() {
    let mut host = Fixture::new("doctor-account-deletion-warning");
    let ms = 1_800_172_800_000_u64;
    host.account_deletion_ms = Some(ms);
    let result = execute(host);
    assert_eq!(ids(&result).first(), Some(&"account.deletion_pending"));
    assert_eq!(
        ids(&result)
            .iter()
            .filter(|id| **id == "account.deletion_pending")
            .count(),
        1
    );
    let first = &result.document.findings[0];
    assert_eq!(first.severity, Severity::Warning);
    assert_eq!(first.layer, Layer::Service);
    assert_eq!(first.owner, "ck");
    assert_eq!(first.evidence["execute_after_ms"], json!(ms));
    // Warning severity counts as "needs attention", not as a failed pass.
    assert!(result.document.ok);
    assert_eq!(result.exit_code, 0);

    // Even when other layers have Error findings, the deletion still leads `findings`.
    let mut host = Fixture::new("doctor-account-deletion-over-errors");
    host.account_deletion_ms = Some(ms);
    host.binaries = Ok([false, false]);
    let result = execute(host);
    assert_eq!(ids(&result).first(), Some(&"account.deletion_pending"));
    assert!(ids(&result).contains(&"install.binary_missing"));
    assert!(!result.document.ok);
}

fn inspected(accepted: bool) -> Option<Obstacle> {
    Some(Obstacle::Inspected(Inspected {
        accepted,
        reason: "UnknownIssuer".into(),
    }))
}

#[test]
fn doctor_inspected_network_is_a_note_if_accepted_and_a_warning_if_not() {
    for (accepted, severity, summary, hint) in [
        (
            true,
            Severity::Info,
            "A program on this computer or in its network inspects encrypted connections, and CortexKit accepts it because its certificate is on this computer's list.",
            "Whoever runs that program can read what CortexKit sends to the internet, as with your browser.",
        ),
        (
            false,
            Severity::Warning,
            "A program on this computer or in its network inspects encrypted connections, but CortexKit can't find that program's certificate on this computer's list, so it can't connect to the internet.",
            "Ask the administrator to add the certificate to this computer's list, then try again.",
        ),
    ] {
        let mut host = Fixture::new("doctor-network-inspected");
        host.network = inspected(accepted);
        let result = execute(host);
        let row = finding(&result, "network.inspected");
        assert_eq!((row.severity, row.layer), (severity, Layer::Service));
        assert_eq!(row.owner, "ck");
        assert_eq!(row.summary, summary);
        assert_eq!(
            row.evidence,
            json!({"hint": hint, "reason": "UnknownIssuer"})
        );
        assert_eq!(result.exit_code, 0);
    }

    let result = execute(Fixture::new("doctor-network-direct"));
    assert!(!ids(&result).contains(&"network.inspected"));
}

#[test]
fn x64_programs_on_an_arm_computer_are_a_warning_that_says_how_to_exchange_them() {
    let result = execute(Fixture::new("doctor-own-processor"));
    assert!(!ids(&result).contains(&"install.programs_emulated"));

    let mut host = Fixture::new("doctor-programs-emulated");
    host.programs_emulated = true;
    let result = execute(host);
    let row = finding(&result, "install.programs_emulated");
    assert_eq!(
        (row.severity, row.layer),
        (Severity::Warning, Layer::Install)
    );
    let hint = row.evidence["hint"].as_str().unwrap();
    assert!(hint.contains("ck setup --uninstall"), "{hint}");
    assert!(row.fix.is_none());
    let row = serde_json::to_value(row).unwrap();
    assert_eq!(
        row["causes"],
        json!([{"code":"programs_emulated","group":"other","module":"ck"}])
    );
}

#[test]
fn a_macos_that_is_too_old_is_a_warning_without_a_repair() {
    use crate::setup::{macos_too_old, macos_version};
    for supported in ["15.0", "26.2", "not a version"] {
        let mut host = Fixture::new("doctor-macos-supported");
        host.macos_too_old = macos_version::with(supported, macos_too_old);
        assert!(!ids(&execute(host)).contains(&"install.macos_too_old"));
    }
    let mut host = Fixture::new("doctor-macos-too-old");
    host.macos_too_old = macos_version::with("14.7", macos_too_old);
    let result = execute(host);
    let row = finding(&result, "install.macos_too_old");
    assert_eq!(
        (row.severity, row.layer),
        (Severity::Warning, Layer::Install)
    );
    assert_eq!(row.owner, "ck");
    assert_eq!(
        row.summary,
        "CortexKit needs macOS 15 or newer. This Mac has macOS 14.7."
    );
    assert_eq!(
        row.evidence,
        json!({
            "version": "14.7", "oldest": "15",
            "hint": "Update macOS in System Settings, General, Software Update.",
        })
    );
    assert!(row.fix.is_none());
    let row = serde_json::to_value(row).unwrap();
    assert_eq!(
        row["causes"],
        json!([{"code":"system_too_old","group":"update","module":"ck","values":{"system":"macos","has":"14.7","needs":"15"}}])
    );
    assert_eq!(result.exit_code, 0);
}

#[test]
fn doctor_unfinished_network_probe_is_quiet() {
    let mut host = Fixture::new("doctor-network-hung");
    let gate = Arc::new(Gate::default());
    host.network = inspected(true);
    host.network_gate = Some(gate.clone());
    let limits = Limits {
        network: LOCAL_TIMEOUT,
        ..fixture_limits()
    };
    let result = execute_with_limits(host, &limits);
    gate.open();
    assert!(!ids(&result)
        .iter()
        .any(|id| id.starts_with("network.") || id.ends_with(".timed_out")));
}

/// A daemon whose vault reports `locked`, with a module that reads the vault.
fn daemon_with_vault(locked: serde_json::Value) -> FakeDaemon {
    let running = |id: &str| {
        let mut row = module(id, "running");
        row.health = Health::Degraded;
        row.last_probe_ms = Some(42);
        row
    };
    let report = |id: &str, metrics: serde_json::Value| {
        serde_json::from_value(json!({
            "module_id": id, "status": "degraded", "consecutive_failures": 0,
            "summary": "Waiting", "metrics": metrics, "last_probe_ms": 42,
        }))
        .unwrap()
    };
    FakeDaemon {
        modules: vec![running("broca"), running("claustrum")],
        health_data: vec![
            report("broca", json!({})),
            report("claustrum", json!({"locked": locked})),
        ],
        ..FakeDaemon::default()
    }
}

#[test]
fn doctor_locked_vault_comes_right_after_a_pending_account_deletion() {
    let mut host = Fixture::new("doctor-vault-locked");
    host.binaries = Ok([false, false]);
    host.account_deletion_ms = Some(1_800_172_800_000);
    host.set_daemon(daemon_with_vault(json!("password_needed")));
    let result = execute(host);
    assert_eq!(
        ids(&result)[..2],
        ["account.deletion_pending", "vault.locked"]
    );
    let row = finding(&result, "vault.locked");
    assert_eq!((row.severity, row.layer), (Severity::Error, Layer::Service));
    assert_eq!(row.owner, "ck");
    assert_eq!(
        row.summary,
        "Your vault is locked since this computer started. Enter its password: `ck auth unlock`"
    );
    assert_eq!(row.evidence["command"], "ck auth unlock");
    assert!(row.fix.is_none() && row.stream_fix().is_none());
    // The report keeps the findings of the modules that wait for the vault.
    let degraded = result
        .document
        .findings
        .iter()
        .filter(|row| row.id == "module.degraded")
        .map(|row| row.owner.as_str())
        .collect::<Vec<_>>();
    assert_eq!(degraded, ["broca", "claustrum"]);
    assert_eq!(result.exit_code, 1);
}

/// A held computer gives every module the same reason. After a replacement the
/// modules are switched off, too.
#[test]
fn doctor_has_one_finding_for_a_computer_that_waits_for_an_answer() {
    for (code, id, enabled) in [
        ("copied_computer", "service.copied_computer", true),
        ("replaced_computer", "service.replaced_computer", false),
    ] {
        let mut host = Fixture::new("doctor-held-computer");
        host.binaries = Ok([false, false]);
        let mut daemon = daemon_with_vault(json!("key_missing"));
        for row in &mut daemon.modules {
            row.state = "stopped".into();
            row.live = false;
            row.enabled = enabled;
            row.configured_enabled = Some(true);
            row.last_probe_ms = None;
            row.stopped = Some(subc_control::StoppedReason::new(code, "Why."));
        }
        host.set_daemon(daemon);
        let result = execute(host);
        assert_eq!(ids(&result)[0], id);
        assert!(!ids(&result)
            .iter()
            .any(|id| id.starts_with("module.") || *id == "vault.locked"));
        let row = finding(&result, id);
        assert_eq!((row.severity, row.layer), (Severity::Error, Layer::Service));
        assert_eq!(
            serde_json::to_value(row).unwrap()["causes"],
            json!([{"code": code, "group": "other", "module": "subc"}])
        );
        let line = match code {
            "copied_computer" => subc_control::machine::COPIED_COMPUTER_SENTENCE,
            _ => subc_control::machine::REPLACED_COMPUTER_SENTENCE,
        };
        assert_eq!(row.summary, line);
        assert_eq!(result.exit_code, 1);
    }
}

#[test]
fn doctor_reports_a_locked_vault_only_from_its_own_metric() {
    for (locked, enabled) in [(json!(null), true), (json!("password_needed"), false)] {
        let mut host = Fixture::new("doctor-vault-open");
        let mut daemon = daemon_with_vault(locked);
        daemon.modules[1].enabled = enabled;
        host.set_daemon(daemon);
        assert!(!ids(&execute(host)).contains(&"vault.locked"));
    }
}

#[test]
fn doctor_locked_vault_keeps_the_reason_and_does_not_suggest_a_password() {
    for (reason, summary) in [
        ("key_missing", Some("The vault's key is missing.")),
        (
            "key_store_unavailable",
            Some("The key store could not be opened."),
        ),
        ("other_lock", None),
    ] {
        let mut host = Fixture::new("doctor-vault-closed");
        let mut daemon = daemon_with_vault(json!(reason));
        let mut report = serde_json::to_value(&daemon.health_data[1]).unwrap();
        report["summary"] = json!(summary);
        daemon.health_data[1] = serde_json::from_value(report).unwrap();
        host.set_daemon(daemon);
        let result = execute(host);
        let row = finding(&result, "vault.locked");
        let fallback = format!("The Credential Vault is closed on this computer ({reason}).");
        assert_eq!(row.summary, summary.unwrap_or(&fallback));
        assert_eq!(row.evidence, json!({"locked": reason}));
    }
}

#[test]
fn doctor_account_deletion_hung_host_is_quiet_and_keeps_local_budget() {
    let mut host = Fixture::new("doctor-account-deletion-hung-host");
    let gate = Arc::new(Gate::default());
    host.account_deletion_ms = Some(1_800_172_800_000);
    host.account_deletion_gate = Some(gate.clone());
    let limits = Limits {
        local: Duration::from_millis(200),
        ..fixture_limits()
    };
    let start = Instant::now();
    let result = execute_with_limits(host, &limits);
    let elapsed = start.elapsed();
    gate.open();

    assert!(elapsed < Duration::from_secs(3), "pass took {elapsed:?}");
    assert!(!ids(&result).contains(&"account.deletion_pending"));
    for finding in &result.document.findings {
        assert_ne!(
            finding.evidence["check"].as_str(),
            Some("account"),
            "{finding:?}"
        );
        assert!(!finding.id.starts_with("account."), "{finding:?}");
    }
}
