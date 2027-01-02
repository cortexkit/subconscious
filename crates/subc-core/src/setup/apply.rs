use std::{
    collections::{BTreeMap, BTreeSet},
    env, fmt, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use crate::cli_output::println;
use serde_json::{Map, Value};

use super::{
    bus,
    bus_monitoring::{self, BusMonitoring},
    ckni,
    components::{self, ReleaseArtifactSource},
    config,
    conversion::selected_components,
    file_modes,
    fresh_start::{self, FreshStart},
    inventory::Inventory,
    model::{
        Component, ComponentState, CoreVersion, PartialInstall, PlanOutcome, PlatformObservation,
        ReleaseAvailability, SetupObserved, SetupOperation, SetupRequest,
    },
    planner::{SetupExecutor, SetupPlan},
    runtime::{self, CommandRunner, RuntimePlatform, RuntimeStatus, SystemCommandRunner},
    text, uninstall,
    validation::{self, Validator},
    vault_password::{self, BootstrapCheck, Helps, PasswordPrompt, QuestionPrompt},
};

type RescanPreview = fn() -> Result<Vec<String>, String>;

pub(super) mod app_offer;
mod approved;
mod bootstrap_expectation;
pub(super) mod broca;
pub(in crate::setup) mod extension;
pub(super) mod failure;
pub(super) mod joining;
mod journal;
mod kept_parts;
pub(in crate::setup) mod module_steps;
pub(super) use module_steps::mac_permissions;
#[cfg(test)]
mod module_steps_tests;
mod proxy_setting;
mod release_recheck;
mod repair;
mod settings;
pub(super) use broca::keep_named_key as keep_named_broca_key;
pub(super) mod share_keys;
#[cfg(all(test, unix))]
mod synapse_tests;
pub(super) mod vault;

pub struct SetupBackend {
    executable: PathBuf,
    paths: SetupPaths,
    platform: RuntimePlatform,
    inventory: Inventory,
    runner: Box<dyn CommandRunner>,
    bus_control: Box<dyn bus::BusControl>,
    module_control: Option<super::ModuleControl>,
    artifacts: ReleaseArtifactSource,
    runtime_status: RuntimeStatus,
    uninstall_report: Option<uninstall::UninstallReport>,
    /// Completed changes from this invocation, partitioned so a failure in one
    /// module never rewinds another module or the daemon runtime.
    component_steps: BTreeMap<Component, ComponentSteps>,
    rescan_preview: Option<RescanPreview>,
    render_rescan: Option<fn(&Value)>,
    presentation_limits: BTreeMap<Component, (String, Option<&'static str>)>,
    kept_vault_key_notice: Option<String>,
    active_part: Option<Component>,
    /// The download of an app placed in a first install, until its own
    /// transaction has committed.
    placed_app: Option<components::FetchedCandidate>,
    app_placed: bool,
    desktop_placement: (bool, bool),
    installed_app: Option<super::first_app::InstalledApp>,
    /// Why an app of another release was left as it is, and the download of the
    /// listed version, until a transaction of its own has kept that.
    left_app: Option<(
        Option<components::FetchedCandidate>,
        super::waiting_app::StillWaiting,
    )>,
    /// Why the listed app can't run on this computer, for the person.
    app_needs_newer_system: Option<(String, cortexkit_causes::Cause)>,
    /// The small Alfonso started this setup on an existing installation, so
    /// the person continues in the regular app also if it was already placed.
    continues_first_install: bool,
    /// Asks the person at the terminal for the vault's password. Without it,
    /// a vault that needs one fails.
    password_prompt: Option<PasswordPrompt>,
    /// Asks whether to start again with an empty vault. Only a run that gives
    /// the new vault everything that the old one had from setup gets this.
    question_prompt: Option<QuestionPrompt>,
    /// This run replaced a vault that was never used.
    vault_replaced: Arc<AtomicBool>,
    vault_data_existed: Arc<AtomicBool>,
    /// The person starts from the beginning, so this run ends without a failure
    /// to talk about.
    fresh_start: Option<FreshStart>,
    /// This run created the vault's key, so the last page says where it is.
    created_vault_key: bool,
    /// Something of this run didn't work, even if setup itself succeeds.
    unfinished: bool,
    /// The person has read already why this run stopped.
    told: bool,
}

#[derive(Debug)]
pub enum SetupApplyError {
    Blocked(PlanOutcome),
    Step(String),
    Interrupted,
}

impl fmt::Display for SetupApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked(outcome) => f.write_str(&text::human_blocking_outcome(outcome)),
            Self::Step(error) => f.write_str(error),
            Self::Interrupted => f.write_str("setup was stopped"),
        }
    }
}

struct ChoiceApply<'a> {
    stopping: &'a dyn Fn() -> bool,
    installed: BTreeSet<Component>,
}

impl ChoiceApply<'_> {
    fn note_remaining_gaps(&self) {
        use super::presentation::{part_name, summary_note};

        for &component in &self.installed {
            for &need in components::component_needs(component) {
                if !self.installed.contains(&need) {
                    summary_note(format!(
                        "{} still needs {}, which isn't installed.",
                        part_name(component),
                        part_name(need),
                    ));
                }
            }
        }
    }
}

#[derive(Default)]
struct ComponentSteps {
    app_kept: bool,
    install_failed: bool,
    start_failed: bool,
    message_hub_change: Option<config::ConfigChange>,
    message_grants_changed: bool,
    component_grants_changed: bool,
    message_bus_changed: bool,
    plexus_maintenance_changed: bool,
    nats_migration: Option<super::nats_migration::Migration>,
    failed_bootstrap_directory: Option<BootstrapDirectory>,
    module_step_failed: bool,
    synapse_backend: Option<super::SynapseBackendCheck>,
    added_module: bool,
    rescan_activation: Option<usize>,
    installed_programs: Option<components::InstalledPrograms>,
    start_observed_at: Option<std::time::Instant>,
    health_problem: Option<validation::HealthProblem>,
}

struct BootstrapDirectory {
    path: PathBuf,
    existed_before: bool,
    /// The folder with the vault's own key, if this attempt can have created it.
    new_key_path: Option<PathBuf>,
}

impl BootstrapDirectory {
    fn capture(data_dir: &Path) -> Result<Self, String> {
        let path = config::claustrum_data_dir(data_dir);
        let existed_before = match fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("could not inspect {}: {error}", path.display())),
        };
        let key_path = config::claustrum_key_dir(data_dir);
        let new_key_path = fs::symlink_metadata(&key_path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            .then_some(key_path);
        Ok(Self {
            path,
            existed_before,
            new_key_path,
        })
    }

    fn rollback(self) -> Result<String, String> {
        // A failed bootstrap may have opened store.db before refusing a key.
        // Only a directory absent before that attempt belongs to this rollback.
        if self.existed_before {
            return Ok(format!(
                "setup left existing vault directory in place: {}",
                self.path.display()
            ));
        }
        // The key of a vault that never came to be must not stay behind.
        for path in std::iter::once(&self.path).chain(&self.new_key_path) {
            match fs::remove_dir_all(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("could not roll back {}: {error}", path.display()))
                }
            }
        }
        Ok(format!("rolled back: {}", self.path.display()))
    }
}

struct SetupPaths {
    data_dir: PathBuf,
    binary_home: PathBuf,
    config_path: PathBuf,
    claustrum_key_path: Option<PathBuf>,
    runtime_paths: runtime::RuntimePaths,
}

/// How this setup was started.
enum Start<'a> {
    Ordinary,
    /// The small Alfonso has just placed this `ck`.
    Placed(BootstrapHandoff<'a>),
    /// The small Alfonso found an existing installation.
    Continued,
}

struct BootstrapHandoff<'a> {
    archive: &'a str,
    stream: &'a super::presentation::SetupStream,
    allow_test_source: bool,
}

/// Setup downloads with the system's program. That can succeed also where the
/// modules it has just installed can't connect, so its last page says which of
/// the two it is.
fn note_network() {
    use super::{inspected_network, presentation};

    if let Some(obstacle) = inspected_network::find() {
        presentation::log(obstacle.reason());
        let (sentence, hint) = obstacle.message();
        presentation::summary_note(format!("{sentence} {hint}"));
    }
}

fn check_choice_prerequisites(
    paths: &SetupPaths,
    inventory: &Inventory,
    daemon_live: impl FnOnce() -> Result<bool, String>,
) -> Result<(), String> {
    let required = [Component::Core, Component::Claustrum];
    if required
        .iter()
        .any(|&component| !components::is_installed(component, &paths.binary_home, inventory))
    {
        return Err(SetupBackend::CHOICE_NOT_INSTALLED.into());
    }
    if !daemon_live()? {
        return Err(SetupBackend::CHOICE_DAEMON_DOWN.into());
    }
    if required.iter().any(|&component| {
        !config::inspect_component_config(
            &paths.config_path,
            component,
            &paths.binary_home,
            paths.claustrum_key_path.as_deref(),
            Some(&paths.data_dir),
            true,
        )
        .is_ok_and(|status| configuration_matches(&status.pending_keys))
    }) || legacy_nats_migration(paths, inventory)?
        .is_some_and(|migration| migration.needs_rewrite())
    {
        return Err(SetupBackend::CHOICE_NEEDS_REPAIR.into());
    }
    Ok(())
}

fn configuration_matches(pending_keys: &[String]) -> bool {
    // A module that an earlier version installed may lack a declaration. Setup
    // and upgrades add it, and until then the module counts as installed.
    pending_keys
        .iter()
        .all(|key| config::is_module_declaration(key))
}

impl SetupBackend {
    #[doc(hidden)]
    pub const CHOICE_NOT_INSTALLED: &str = "Run ck setup first.";
    #[doc(hidden)]
    pub const CHOICE_DAEMON_DOWN: &str =
        "The CortexKit service isn't running. Run ck doctor for help.";
    #[doc(hidden)]
    pub const CHOICE_NEEDS_REPAIR: &str = "Run ck setup to repair CortexKit, then try again.";

    #[doc(hidden)]
    pub const BOOTSTRAP_EXPECTATION_REFUSAL: &str = bootstrap_expectation::REFUSAL_PREFIX;

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn apply_desktop_fixture(
        &mut self,
        artifacts: ReleaseArtifactSource,
    ) -> Result<(), String> {
        self.artifacts = artifacts;
        let plan = SetupPlan {
            operations: vec![SetupOperation::InstallComponent {
                component: Component::AlfonsoDesktop,
            }],
            outcomes: Vec::new(),
            validation: Vec::new(),
            permission_repair: false,
        };
        self.execute_transactions(&plan, false)
    }

    pub fn current(executable: impl Into<PathBuf>) -> Result<Self, String> {
        Self::current_with_preview(executable, false)
    }

    #[doc(hidden)]
    pub fn current_for_request(
        executable: impl Into<PathBuf>,
        request: &SetupRequest,
        connection: Option<&Path>,
    ) -> Result<Self, String> {
        Self::current_for_request_with_index(executable, request, connection, None)
    }

    #[doc(hidden)]
    pub fn current_for_request_with_index(
        executable: impl Into<PathBuf>,
        request: &SetupRequest,
        connection: Option<&Path>,
        checked_index: Option<&super::SignedIndex>,
    ) -> Result<Self, String> {
        // Opening the inventory can create lock files or recover an install.
        // Check the desktop session before either can happen.
        if RuntimePlatform::current() == RuntimePlatform::Macos
            && !request.uninstall
            && !request.choose
            && !stubbed_runtime_preflight()
        {
            runtime::preflight_macos(&mut SystemCommandRunner)?;
        }
        let mut backend = Self::current_with_connection(
            executable,
            request.dry_run,
            !request.uninstall,
            request.choose,
            connection,
            request.program_check_component(),
            if request.first_install {
                Start::Continued
            } else {
                Start::Ordinary
            },
        )?;
        if let Some(index) = checked_index {
            backend.artifacts = backend.artifacts.with_setup_index(index.clone());
        }
        Ok(backend)
    }

    #[doc(hidden)]
    pub fn current_for_bootstrap_handoff(
        executable: &Path,
        archive: &str,
        stream: &super::presentation::SetupStream,
        allow_test_source: bool,
    ) -> Result<Self, String> {
        Self::current_with_connection(
            executable,
            false,
            true,
            false,
            None,
            None,
            Start::Placed(BootstrapHandoff {
                archive,
                stream,
                allow_test_source,
            }),
        )
    }

    #[doc(hidden)]
    pub fn current_with_preview(
        executable: impl Into<PathBuf>,
        preview: bool,
    ) -> Result<Self, String> {
        Self::current_with_connection(
            executable,
            preview,
            true,
            false,
            None,
            None,
            Start::Ordinary,
        )
    }

    fn current_with_connection(
        executable: impl Into<PathBuf>,
        preview: bool,
        authorize: bool,
        choose: bool,
        connection: Option<&Path>,
        program_check: Option<Component>,
        start: Start<'_>,
    ) -> Result<Self, String> {
        let (handoff, continues_first_install) = match start {
            Start::Ordinary => (None, false),
            Start::Placed(handoff) => (Some(handoff), false),
            Start::Continued => (None, true),
        };
        let executable = executable.into();
        let platform = RuntimePlatform::current();
        let data_dir = data_directory()?;
        let binary_home = data_dir.join("bin");
        let runtime_home = user_home()?;
        let runtime_paths = runtime::session_runtime_paths(platform, &binary_home, &runtime_home)?;
        runtime::refuse_other_folders(&runtime_paths.definition)?;
        let manifest = data_dir.join("installer-manifest.json");
        let platform_label = PlatformObservation::current().to_string();
        let checking_installed = if let (Some(component), PlatformObservation::Supported(target)) =
            (program_check, PlatformObservation::current())
        {
            let snapshot = Inventory::load_snapshot(&manifest, &platform_label)?;
            repair::has_release_receipt(component, &binary_home, &snapshot, target)
        } else {
            false
        };
        let mut paths = SetupPaths {
            data_dir,
            binary_home,
            config_path: subc_daemon::daemon_config::default_config_path(),
            // The vault chooses its own OS key store and refuses a key file
            // inside its data folder. Only an operator may select a file.
            claustrum_key_path: default_claustrum_key_path()?,
            runtime_paths,
        };
        let preflight = handoff
            .as_ref()
            .map(|handoff| {
                bootstrap_expectation::Preflight::new(handoff, &manifest, &executable, &paths)
            })
            .transpose()?;
        let checked_lock = || match &preflight {
            Some(preflight) => preflight.retake(&manifest, &executable),
            None => super::install_lock::InstallHold::take(
                &manifest,
                "ck setup",
                super::install_lock::WAIT,
            ),
        };
        if handoff.is_some() && platform == RuntimePlatform::Macos && !stubbed_runtime_preflight() {
            runtime::preflight_macos(&mut SystemCommandRunner)?;
        }
        // Check the installed files under the same lock used for observation,
        // before opening module control or probing releases.
        let _choice_hold = if choose {
            let hold = super::install_lock::InstallHold::take(
                &manifest,
                "ck setup",
                super::install_lock::WAIT,
            )?;
            let inventory = Inventory::load_snapshot(&manifest, &platform_label)?;
            check_choice_prerequisites(&paths, &inventory, || {
                observe_runtime_status(platform, &mut SystemCommandRunner).map(|status| status.live)
            })?;
            Some(hold)
        } else {
            None
        };
        let module_control = if !preview && authorize {
            let control = super::ModuleControl::new(connection, "ck setup")?;
            if !choose && !checking_installed {
                setup_authorization_preflight(
                    &control,
                    platform,
                    &paths,
                    &manifest,
                    &platform_label,
                    checked_lock,
                    handoff.is_some(),
                )?;
            }
            Some(control)
        } else {
            None
        };
        // Loads during recovery share this process's lock instead of waiting
        // on it. The inventory then keeps it held through planning.
        let mut app_placed = false;
        let inventory = if preview {
            match super::install_journal::Journal::status(&manifest)? {
                Some(super::install_journal::Status::Open)
                    if super::install_journal::Journal::active(&manifest)?
                        .is_some_and(|active| active.handed_over) => {}
                Some(super::install_journal::Status::Open) => {
                    super::presentation::important(format!(
                        "An unfinished install transaction is recorded at {}.",
                        super::install_journal::Journal::path(&manifest).display()
                    ))
                }
                Some(super::install_journal::Status::NeedsCleanup) => {
                    super::presentation::important(format!(
                        "A completed install transaction has leftovers listed in {}.",
                        super::install_journal::Journal::path(&manifest).display()
                    ))
                }
                Some(super::install_journal::Status::Retired) => {
                    super::messages::log_only(super::install_journal::retired::notice(&manifest))
                }
                None => {}
            }
            if choose {
                Inventory::load_locked(
                    manifest,
                    &platform_label,
                    "ck setup",
                    super::install_lock::WAIT,
                )?
            } else {
                Inventory::load_snapshot(manifest, &platform_label)?
            }
        } else {
            let _hold = checked_lock()?;
            if let Some(handoff) = handoff {
                handoff.stream.enable_log()?;
            }
            let root = manifest
                .parent()
                .ok_or("installer manifest has no parent")?;
            super::upgrade_backup::recover(root, || {
                super::install_journal::system::recover_with_module_control(
                    &manifest,
                    &executable,
                    || {
                        module_control
                            .as_ref()
                            .and_then(super::ModuleControl::connection)
                    },
                    &paths.runtime_paths,
                    &mut SystemCommandRunner,
                    module_control.clone(),
                    None,
                )
                .map(drop)
            })?;
            // A continued first install may still have the right download. It
            // is replaced only when the app has been checked.
            if !continues_first_install {
                super::first_app::discard(root);
            }
            if !checking_installed {
                app_placed = super::waiting_app::place_first(root);
            }
            let current = Inventory::read(manifest.clone(), &platform_label)?;
            super::install_journal::bootstrap::refuse_legacy(&manifest, &current)?;
            if !checking_installed {
                #[cfg(unix)]
                super::install_journal::profile::from_bootstrap(&manifest, &executable)?;
                #[cfg(windows)]
                super::install_journal::user_path::from_bootstrap(&manifest, &executable)?;
            }
            Inventory::load_locked(
                manifest,
                &platform_label,
                "ck setup",
                super::install_lock::WAIT,
            )?
        };
        if platform == RuntimePlatform::Windows && !preview {
            // Recovery can remove a just-created task or restore its inventory records.
            paths.runtime_paths =
                runtime::session_runtime_paths(platform, &paths.binary_home, &runtime_home)?;
        }
        Ok(Self {
            bus_control: super::bus_control_for_setup(
                &executable,
                connection,
                module_control.clone(),
            ),
            module_control,
            executable,
            paths,
            platform,
            inventory,
            runner: Box::new(SystemCommandRunner),
            artifacts: preflight.map_or_else(ReleaseArtifactSource::current, |preflight| {
                preflight.artifacts
            }),
            runtime_status: RuntimeStatus::default(),
            uninstall_report: None,
            component_steps: BTreeMap::new(),
            rescan_preview: None,
            render_rescan: None,
            presentation_limits: BTreeMap::new(),
            kept_vault_key_notice: None,
            active_part: None,
            placed_app: None,
            app_placed,
            desktop_placement: (false, false),
            installed_app: None,
            left_app: None,
            app_needs_newer_system: None,
            continues_first_install,
            password_prompt: None,
            question_prompt: None,
            vault_replaced: Arc::default(),
            vault_data_existed: Arc::default(),
            created_vault_key: false,
            unfinished: false,
            fresh_start: None,
            told: false,
        })
    }

    /// Lets this run ask for a password when the vault needs one. Only for a run
    /// with a person at the terminal.
    #[doc(hidden)]
    pub fn set_password_prompt(&mut self, prompt: PasswordPrompt) {
        self.password_prompt = Some(prompt);
    }

    /// Lets this run offer to start again with an empty vault. Only for a run
    /// where [`super::renews_vault`] is true.
    pub fn set_question_prompt(&mut self, prompt: QuestionPrompt) {
        self.question_prompt = Some(prompt);
    }

    /// Whether the run ended because the person starts from the beginning. The
    /// caller does that once this backend is gone.
    #[doc(hidden)]
    pub fn take_fresh_start(&mut self) -> Option<FreshStart> {
        self.fresh_start.take()
    }

    /// Becomes true when this run replaces a vault that was never used. The
    /// caller can still read it while the plan is applied.
    pub fn vault_replaced(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.vault_replaced)
    }

    #[doc(hidden)]
    pub fn vault_data_existed(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.vault_data_existed)
    }

    /// The app this run placed, in a first install that the small Alfonso
    /// started. A continued one also names an app that was already in place.
    #[doc(hidden)]
    pub fn installed_app(&self) -> Option<&super::first_app::InstalledApp> {
        self.installed_app.as_ref()
    }

    #[doc(hidden)]
    pub fn allow_desktop_placement_prompt(&mut self, may_ask: bool, retry: bool) {
        self.desktop_placement = (may_ask, retry);
    }

    #[doc(hidden)]
    pub fn app_placed(&self) -> bool {
        self.app_placed && !self.part_install_failed(Component::AlfonsoDesktop)
    }

    /// Use the caller's authenticated client for previews, without spawning a
    /// second CLI process that could connect to a different daemon.
    pub fn set_rescan_preview(&mut self, preview: RescanPreview) {
        self.rescan_preview = Some(preview);
    }

    #[doc(hidden)]
    pub fn set_rescan_renderer(&mut self, render: fn(&Value)) {
        self.render_rescan = Some(render);
    }

    pub fn observe(&mut self, request: &SetupRequest) -> Result<SetupObserved, String> {
        self.observe_with_selection(request, selected_components(request))
    }

    #[doc(hidden)]
    pub fn read_use(&self) -> Result<Option<super::installation_use::UseFile>, String> {
        super::installation_use::UseFile::read(&self.paths.data_dir)
    }

    #[doc(hidden)]
    pub fn save_use(&self, file: &super::installation_use::UseFile) -> Result<(), String> {
        file.write(&self.paths.data_dir)
    }

    #[doc(hidden)]
    pub fn installation_parts(
        &self,
        file: Option<&super::installation_use::UseFile>,
    ) -> super::installation_use::InstallationParts {
        super::installation_use::installation_parts(file, &self.inventory)
    }

    #[doc(hidden)]
    pub fn use_question_version(&mut self) -> Result<Option<String>, String> {
        self.artifacts.ensure_index()?;
        let index = self.artifacts.cloned_index()?;
        Ok(index
            .components
            .get("core")
            .and_then(|entry| entry.version.clone()))
    }

    /// Gather installed state and release availability without probing optional
    /// binaries, partial installations, vault access, or module-specific setup
    /// steps. An ordinary empty request would probe for a bare setup run.
    pub fn observe_checklist(&mut self) -> Result<SetupObserved, String> {
        self.observe_with_selection(&SetupRequest::install(Vec::new()), BTreeSet::new())
    }

    fn observe_with_selection(
        &mut self,
        request: &SetupRequest,
        selected: BTreeSet<Component>,
    ) -> Result<SetupObserved, String> {
        if !request.uninstall && !stubbed_runtime_preflight() {
            runtime::preflight(self.platform, &mut self.runner)?;
        }

        self.runtime_status = observe_runtime_status(self.platform, &mut self.runner)?;
        self.artifacts.set_download_context(
            request
                .optional_components
                .first()
                .copied()
                .or(request.convert)
                .unwrap_or(Component::Core),
            request.verbose,
        );
        if let Some(component) = request.program_check_component() {
            if let Some(observed) = self.observe_installed_module(component, request)? {
                return Ok(observed);
            }
        }
        let claustrum_key_path = request
            .claustrum_key_path
            .as_deref()
            .or(self.paths.claustrum_key_path.as_deref());
        let registered_modules = self.live_enabled_modules()?;
        let mut components = BTreeMap::new();
        let mut releases = BTreeMap::new();
        let mut unowned_binaries = BTreeMap::new();
        let mut configuration_refusals = BTreeMap::new();
        let mut partial_installs = BTreeMap::new();
        self.kept_vault_key_notice = None;
        // A failed index is about the document, not a single component: setup
        // must not plan any installation from it.
        self.artifacts.ensure_index()?;
        let release_index = self.artifacts.cloned_index()?;
        let requires_core = Component::ALL
            .into_iter()
            .filter_map(|component| {
                release_index
                    .components
                    .get(component.label())
                    .and_then(|entry| entry.requires_core.clone())
                    .map(|floor| (component, floor))
            })
            .collect::<BTreeMap<_, _>>();
        let nats_pending = !request.uninstall
            && self
                .legacy_nats_migration()?
                .is_some_and(|m| m.needs_rewrite());
        for component in Component::ALL {
            let config_ok = match config::inspect_component_config(
                &self.paths.config_path,
                component,
                &self.paths.binary_home,
                claustrum_key_path,
                (!request.uninstall).then_some(self.paths.data_dir.as_path()),
                components::is_installed(component, &self.paths.binary_home, &self.inventory),
            ) {
                Ok(status) => {
                    if component == Component::Claustrum && selected.contains(&component) {
                        self.kept_vault_key_notice = status.kept_key_notice;
                    }
                    configuration_matches(&status.pending_keys)
                }
                Err(conflict) => {
                    if selected.contains(&component) {
                        configuration_refusals.insert(
                            component,
                            if conflict.key == self.paths.config_path.display().to_string() {
                                format!(
                                    "could not check configuration at {}",
                                    self.paths.config_path.display()
                                )
                            } else {
                                format!(
                                    "user-owned configuration conflicts at key '{}' in {}. Setup writes this entry itself: remove yours from the file, then run ck setup again",
                                    conflict.key,
                                    self.paths.config_path.display()
                                )
                            },
                        );
                    }
                    false
                }
            } && !(component == Component::Core && nats_pending);
            let binary_ok = if request.uninstall {
                components::is_installed(component, &self.paths.binary_home, &self.inventory)
            } else {
                components::is_setup_installed(component, &self.paths.binary_home, &self.inventory)
            };
            if !request.uninstall && selected.contains(&component) {
                let registered = registered_modules
                    .as_ref()
                    .is_some_and(|modules| modules.contains(component.label()));
                if !binary_ok
                    && components::is_half_a_pair(
                        component,
                        &self.paths.binary_home,
                        registered,
                        &self.inventory,
                    )
                {
                    // Setup only installs a new pair. Adding one binary from
                    // a newer release could break the module already on disk.
                    configuration_refusals.insert(component, format!("{component} has an incomplete managed installation; restore both binaries from its original release before upgrading"));
                }
                if let PlatformObservation::Supported(target) = PlatformObservation::current() {
                    let partial = components::partial_install(
                        component,
                        &self.paths.binary_home,
                        &self.inventory,
                        &release_index,
                        target,
                    );
                    let observe_unowned = !binary_ok || partial.is_some();
                    if let Some((missing_commands, module_matches_release)) = partial {
                        partial_installs.insert(
                            component,
                            PartialInstall {
                                missing_commands,
                                module_matches_release,
                                module_state: observed_component_state(
                                    component,
                                    config_ok,
                                    true,
                                    registered_modules.as_ref(),
                                ),
                            },
                        );
                    }
                    if observe_unowned {
                        unowned_binaries.insert(
                            component,
                            components::observe_unowned_binaries(
                                component,
                                &self.paths.binary_home,
                                &self.inventory,
                                &release_index,
                                target,
                            ),
                        );
                    }
                }
            }
            components.insert(
                component,
                observed_component_state(
                    component,
                    config_ok,
                    binary_ok,
                    registered_modules.as_ref(),
                ),
            );
            // A component the index does not list is a fact about that
            // component, never about the plan: one unpublished module must not
            // abort installing everything else.
            let availability = match self.artifacts.release_availability(component) {
                Ok(availability) => availability,
                Err(reason) => ReleaseAvailability::Unresolvable { reason },
            };
            releases.insert(component, availability);
        }
        let mut observed = SetupObserved::unconfigured_current_host();
        observed.components = components;
        observed.releases = releases;
        observed.unowned_binaries = unowned_binaries;
        observed.release_versions = Component::ALL
            .into_iter()
            .filter_map(|component| {
                let entry = release_index.components.get(component.label())?;
                Some((component, entry.version.clone()?))
            })
            .collect();
        observed.listed_synapse_is_known_unsupported = observed
            .release_versions
            .get(&Component::Synapse)
            .is_some_and(|version| super::synapse::known_unsupported(&self.inventory, version))
            && !components::is_installed(
                Component::Synapse,
                &self.paths.binary_home,
                &self.inventory,
            );
        if let PlatformObservation::Supported(target) = observed.platform {
            for component in Component::ALL {
                let Some(binary) =
                    components::component_binaries_for_target(component, target).first()
                else {
                    continue;
                };
                let path = components::installed_binary_path(
                    &self.paths.binary_home,
                    binary,
                    &self.inventory,
                );
                if path.is_file() {
                    if let Some(version) = components::OWNED_BINARY_KINDS.iter().find_map(|kind| {
                        self.inventory
                            .entry_for_path(kind, &path)?
                            .get("version")?
                            .as_str()
                    }) {
                        observed
                            .installed_versions
                            .insert(component, version.to_owned());
                    }
                }
            }
        }
        for (&component, binaries) in &observed.unowned_binaries {
            if let Some(version) = binaries.iter().find_map(|binary| binary.version.clone()) {
                observed.installed_versions.insert(component, version);
            }
        }
        observed.available_core_version = release_index
            .components
            .get("core")
            .and_then(|entry| entry.version.clone());
        if !request.uninstall && selected.contains(&Component::Claustrum) {
            observed.claustrum_release = release_index.components.get("claustrum").map(|entry| {
                let version = entry.version.as_deref().and_then(|version| {
                    CoreVersion::from_release(version.trim_start_matches('v')).ok()
                });
                (entry.release.clone(), version)
            });
            observed.claustrum_binaries_owned = components::is_installed(
                Component::Claustrum,
                &self.paths.binary_home,
                &self.inventory,
            );
            let auth = self.auth_path();
            if auth.is_file() && owns_binary(&self.inventory, &auth) {
                observed.owned_auth_version = Some(
                    super::upgrade::binary_version(&auth)
                        .map_err(|_| ())
                        .and_then(|version| CoreVersion::from_release(&version)),
                );
            }
        }
        observed.requires_core = requires_core;
        observed.stores = super::release_index::ReleaseIndexStores::store_formats(&release_index);
        observed.core_binary_present =
            self.paths.runtime_paths.daemon.is_file() || self.runtime_status.live;
        if observed.core_binary_present && !request.uninstall {
            observed.installed_core_version = self.observed_core_version();
            if let Some(version) = observed.installed_core_version.clone() {
                observed.installed_versions.insert(Component::Core, version);
            }
        }
        observed.runtime = runtime::definition_state(
            self.platform,
            &self.paths.runtime_paths,
            self.runtime_status,
            &mut self.runner,
            &self.inventory,
        )?;
        observed.configuration_refusals = configuration_refusals;
        observed.partial_installs = partial_installs;
        observed.running_ck_adoption = self.running_ck_adoption();
        observed.ckni = self.ckni_observation(observed.running_ck_adoption.is_some());
        observed.has_bus_trust = self.has_bus_trust();
        if !request.uninstall && !observed.has_bus_trust {
            observed.bus_monitoring = bus_monitoring::observe(
                &self.paths.config_path,
                &mut OwnedBusMonitor(&self.inventory),
            );
            if let BusMonitoring::Skipped { .. } = &observed.bus_monitoring {
                println!("{}", observed.bus_monitoring);
            }
        }
        // Dry-run cannot ask the live daemon: the new section is not on disk
        // yet, so a preview rescan always answers empty. Intersect the keys
        // core would write with the sections rescan cannot apply. The apply
        // path still previews after the write, when the file is the authority.
        let pending_keys = config::inspect_component_config(
            &self.paths.config_path,
            Component::Core,
            &self.paths.binary_home,
            claustrum_key_path,
            None,
            components::is_installed(Component::Core, &self.paths.binary_home, &self.inventory),
        )
        .map(|status| status.pending_keys)
        .unwrap_or_default();
        observed.restart_required =
            config::restart_required_from_pending_keys(self.runtime_status.live, &pending_keys);
        if nats_pending && self.runtime_status.live {
            observed.restart_required.push("modules.nats-server".into());
        }
        observed.inventory_owned_paths = [
            "runtime-registration",
            "runtime-definition",
            "managed-link",
            "managed-binary",
            "binary-placement",
            extension::KIND,
        ]
        .iter()
        .map(|kind| self.inventory.paths_for_kind(kind).len())
        .sum::<usize>()
            + super::callosum::owned_profiles(&self.inventory).count()
            + super::path_entries::recorded(&self.inventory).count();
        observed.permissions_need_tightening = self.permissions_need_tightening()?;
        if !selected.is_empty() {
            self.observe_module_steps(request, &release_index, &mut observed);
        }
        if !request.uninstall && selected.contains(&Component::Plexus) {
            self.observe_local_mcp(&release_index, &mut observed);
        }
        Ok(observed)
    }

    /// Build the event stream's initial view from this same observed plan.
    pub fn presentation_start(
        &mut self,
        observed: &SetupObserved,
        plan: &SetupPlan,
        request: &SetupRequest,
    ) -> super::presentation::SetupEvent {
        let mut downloads = BTreeMap::<Component, u64>::new();
        for operation in &plan.operations {
            match operation {
                SetupOperation::InstallComponent { component } => {
                    if let Some(bytes) = self.install_download_bytes(*component) {
                        *downloads.entry(*component).or_default() += bytes;
                    }
                }
                SetupOperation::EnsureCerebellumExtension { url, sha256, .. }
                | SetupOperation::EnsurePlexusCatalog { url, sha256, .. } => {
                    let component = operation.component().unwrap_or(Component::Core);
                    match self.artifacts.asset_bytes(component, sha256) {
                        Ok(Some(bytes)) => *downloads.entry(component).or_default() += bytes,
                        Ok(None) => super::presentation::log(format!(
                            "download size is unavailable for {url}"
                        )),
                        Err(error) => super::presentation::log(error),
                    }
                }
                SetupOperation::RepairProgramFiles {
                    component,
                    download_bytes,
                    ..
                } => {
                    *downloads.entry(*component).or_default() += download_bytes;
                }
                SetupOperation::InstallLocalMcp => {
                    let target = self.artifacts.target();
                    if let Ok(index) = self.artifacts.loaded_index() {
                        *downloads.entry(Component::Plexus).or_default() +=
                            super::local_mcp::download_bytes(index, target);
                    }
                }
                _ => {}
            }
        }
        let parts = super::presentation::parts(observed, plan, request, &downloads);
        let total_download_bytes = parts
            .iter()
            .filter(|part| part.action != "remove")
            .map(|part| part.download_bytes)
            .sum();
        self.presentation_limits = parts
            .iter()
            .filter_map(|part| {
                super::presentation::limitation(observed, part.component)
                    .map(|limit| (part.component, limit))
            })
            .collect();
        super::presentation::SetupEvent::Started {
            parts,
            total_download_bytes,
            dry_run: request.dry_run,
            removing: request.uninstall,
        }
    }

    /// Estimate the binary downloads for a part before running the selected
    /// install probes that determine any auxiliary downloads.
    #[doc(hidden)]
    pub fn install_download_bytes(&mut self, component: Component) -> Option<u64> {
        let release = match self.artifacts.release_summary(component) {
            Ok(release) => release,
            Err(error) => {
                super::presentation::log(error);
                return None;
            }
        };
        Some(
            release
                .assets
                .into_iter()
                .filter_map(|(binary, bytes)| {
                    let destination =
                        components::desired_binary_path(&self.paths.binary_home, binary);
                    // The app checks whether it can be opened before it decides
                    // to keep a file. Other parts keep the files Setup owns.
                    let kept = component != Component::AlfonsoDesktop
                        && destination.is_file()
                        && owns_binary(&self.inventory, &destination);
                    // A run that was interrupted has fetched it already.
                    let mut fetched = || {
                        let root = self.inventory.manifest().parent();
                        let digest = self.artifacts.archive_digest(component, binary);
                        root.zip(digest).is_some_and(|(root, digest)| {
                            super::archive_cache::holds(root, &digest, bytes)
                        })
                    };
                    (!kept && !fetched()).then_some(bytes)
                })
                .sum(),
        )
    }

    #[doc(hidden)]
    pub fn show_plan(&mut self, event: super::presentation::SetupEvent) {
        use super::presentation::{emit_with_stream, SetupEvent};
        let mut app = event.clone();
        if let SetupEvent::Started { parts, .. } = &mut app {
            for part in parts {
                if let Some((_, Some(limit))) = self.presentation_limits.get(&part.component) {
                    part.limit = Some((*limit).into());
                }
            }
        }
        emit_with_stream(event, app);
        self.show_kept_key_notice();
    }

    #[doc(hidden)]
    pub fn show_kept_key_notice(&mut self) {
        if let Some(notice) = self.kept_vault_key_notice.take() {
            super::presentation::emit_with_stream(
                super::presentation::SetupEvent::Notice { line: notice },
                super::presentation::SetupEvent::Notice {
                    line: "The vault kept its existing key file. If the vault doesn't start, see the log.".into(),
                },
            );
        }
    }

    fn show_limit(&self, component: Component) -> bool {
        use super::presentation::{self, PartState, SetupEvent};
        let Some((terminal, app)) = self.presentation_limits.get(&component) else {
            return false;
        };
        let event = |reason| SetupEvent::Part {
            component,
            state: PartState::Limited { reason },
        };
        if let Some(app) = app {
            presentation::emit_with_stream(event(terminal.clone()), event((*app).into()));
        } else {
            presentation::limited(component, terminal.clone());
        }
        true
    }

    fn complete_part(&mut self, component: Component, operations: &[SetupOperation]) {
        if let Some(report) = &self.uninstall_report {
            super::presentation::done(component, report.part_result(component));
        } else if !self.show_health_problem(component) && !self.show_limit(component) {
            super::presentation::log(format!("{}: finished the setup steps.", component.label()));
            super::presentation::done(
                component,
                super::presentation::done_phrase(component, operations),
            );
        }
        self.active_part = None;
    }

    #[doc(hidden)]
    pub fn complete_unchanged_part(&mut self, component: Component) {
        if !self.show_health_problem(component) && !self.show_limit(component) {
            super::presentation::log(format!(
                "{}: checked and kept the existing part.",
                component.label()
            ));
            super::presentation::done(component, super::presentation::ALREADY_CURRENT);
        }
        self.active_part = None;
    }

    fn show_health_problem(&self, component: Component) -> bool {
        let Some(problem) = self
            .component_steps
            .get(&component)
            .and_then(|steps| steps.health_problem.as_ref())
        else {
            return false;
        };
        super::presentation::emit(super::presentation::SetupEvent::Part {
            component,
            state: problem.state(component),
        });
        true
    }

    #[doc(hidden)]
    pub fn complete_checked_programs(&mut self, component: Component) {
        if !self.show_health_problem(component) {
            super::presentation::done(component, "matches the installed release");
        }
        self.active_part = None;
    }

    #[doc(hidden)]
    pub fn part_has_health_problem(&self, component: Component) -> bool {
        self.component_steps
            .get(&component)
            .is_some_and(|steps| steps.health_problem.is_some() || steps.start_failed)
    }

    /// Adding a module places its program and writes a new entry in `subc.jsonc`.
    /// Repairing either half of an existing installation is not an addition.
    #[doc(hidden)]
    pub fn newly_added_module_is_ready(&self, component: Component, plan: &SetupPlan) -> bool {
        plan.validation.contains(&component)
            && self.component_steps.get(&component).is_some_and(|steps| {
                steps.added_module && steps.installed_programs.is_some() && !steps.install_failed
            })
            && !self.part_has_health_problem(component)
    }

    #[doc(hidden)]
    pub fn add_computer_parts_installed(&self) -> bool {
        [
            Component::Claustrum,
            Component::Callosum,
            Component::Account,
        ]
        .into_iter()
        .all(|part| {
            !self.part_install_failed(part)
                && !self.part_has_health_problem(part)
                && components::is_installed(part, &self.paths.binary_home, &self.inventory)
        })
    }

    pub fn unmanaged_uninstall_notes(&self) -> Vec<String> {
        uninstall::unmanaged_uninstall_notes(self.platform, &self.inventory)
    }

    #[doc(hidden)]
    pub fn show_uninstall_data_summary(&self) {
        super::presentation::emit(super::presentation::SetupEvent::UninstallSummary {
            lines: self.kept_folder_lines(),
        });
    }

    fn kept_folder_lines(&self) -> Vec<String> {
        let log_dir = super::presentation::SetupLog::directory().ok();
        uninstall::kept_folder_lines(
            &self.paths.data_dir,
            self.paths.config_path.parent(),
            log_dir.as_deref().and_then(Path::parent),
        )
    }

    pub fn print_dry_run(&mut self, plan: &SetupPlan) -> Result<(), String> {
        for operation in &plan.operations {
            if let SetupOperation::InstallComponent { component } = operation {
                if *component == Component::AlfonsoDesktop {
                    continue;
                }
                let release = self.artifacts.release_summary(*component)?;
                println!(
                    "Installing {} ({}, {})",
                    if component.plain_name().is_some() {
                        component.plan_name()
                    } else {
                        component
                            .module_id()
                            .map_or_else(|| component.to_string(), str::to_owned)
                    },
                    release.release,
                    release.target
                );
            }
        }

        let mut steps = Vec::new();
        if plan.permission_repair {
            steps.push("would tighten permissions on existing CortexKit paths".to_string());
        }
        let registering_runtime = plan
            .operations
            .iter()
            .any(|operation| matches!(operation, SetupOperation::RegisterRuntime));
        for operation in &plan.operations {
            match operation {
                SetupOperation::InstallComponent {
                    component: Component::AlfonsoDesktop,
                } => {
                    steps.push(
                        "would install or repair Alfonso and save the matching signed index"
                            .to_string(),
                    );
                }
                SetupOperation::InstallComponent { component } => {
                    let release = self.artifacts.release_summary(*component)?;
                    for (binary, bytes) in release.assets {
                        let destination = self.paths.binary_home.join(if cfg!(windows) {
                            format!("{binary}.exe")
                        } else {
                            binary.to_string()
                        });
                        if (*component == Component::Synapse
                            || components::is_new_component_module(*component, binary))
                            && destination.is_file()
                            && components::OWNED_BINARY_KINDS
                                .iter()
                                .any(|kind| self.inventory.owns_path(kind, &destination))
                        {
                            continue;
                        }
                        steps.push(format!(
                            "would download and verify {binary} ({})",
                            components::format_mebibytes(bytes)
                        ));
                        steps.push(format!(
                            "would place {}",
                            components::display_home_path(&destination)
                        ));
                    }
                }
                operation @ SetupOperation::RepairProgramFiles { .. } => {
                    steps.push(format!(
                        "would {operation} together, preserving data and settings"
                    ));
                    steps.push(
                        "would stop, start and check health if enabled; otherwise would leave it stopped"
                            .into(),
                    );
                }
                SetupOperation::ConfigureComponent { component } => steps.push(format!(
                    "would configure {} in {}",
                    component.module_id().unwrap_or(component.label()),
                    components::display_home_path(&self.paths.config_path)
                )),
                SetupOperation::BootstrapClaustrum { .. } => {
                    steps.push("would initialize claustrum credentials".to_string())
                }
                operation @ SetupOperation::ConfigureMessageBus => {
                    steps.push(operation.to_string())
                }
                operation @ (SetupOperation::GrantMessageKeys
                | SetupOperation::ConfigureMessageHub
                | SetupOperation::WriteModuleSettings { .. }
                | SetupOperation::EnsureBrocaKey { .. }
                | SetupOperation::GrantComponentVault { .. }
                | SetupOperation::RegisterCerebellumNativeHost
                | SetupOperation::EnsureCerebellumExtension { .. }
                | SetupOperation::EnsurePlexusCatalog { .. }) => {
                    steps.push(format!("would {operation}"));
                }
                SetupOperation::AdoptRunningCk { path } => steps.push(format!(
                    "would adopt {} as the managed ck binary",
                    components::display_home_path(path)
                )),
                SetupOperation::LinkCkni { link, .. } => steps.push(format!(
                    "would {} at {}",
                    ckni::Mechanism::CURRENT.plan_verb(),
                    components::display_home_path(link)
                )),
                SetupOperation::EnableComponent { component } => steps.push(format!(
                    "would register {} with the service and check its health",
                    component.module_id().unwrap_or(component.label())
                )),
                SetupOperation::RestartRuntime { sections } => steps.push(format!(
                    "would restart the service to apply {}",
                    sections.join(", ")
                )),
                SetupOperation::RegisterRuntime => {
                    steps.push("would register and start the service".to_string())
                }
                operation @ SetupOperation::UpdateRuntimeDefinition { .. } => {
                    steps.push(format!("would {operation}"));
                }
                SetupOperation::StartRuntime if !registering_runtime => {
                    steps.push("would start the service".to_string())
                }
                SetupOperation::DeregisterRuntime => {
                    steps.push("would stop and deregister the service".to_string())
                }
                operation @ SetupOperation::RemoveComponent { .. } => {
                    steps.push(format!("would {operation}"));
                }
                SetupOperation::RemoveManagedComponent { component } => steps.push(format!(
                    "would remove managed {component} binaries and links"
                )),
                SetupOperation::RetainUserData => {
                    steps.push("would retain configuration and component stores".to_string())
                }
                SetupOperation::MonitorNatsServer { target } => {
                    steps.push(format!(
                        "would add nats-server's loopback monitoring listener to {} (ck-bus install-apply --conf-only)",
                        components::display_home_path(&target.nats_dir.join("server.conf"))
                    ));
                    steps.push(format!(
                        "would then add the nats-server health check to {}, unless one is already set",
                        components::display_home_path(&self.paths.config_path)
                    ));
                }
                operation @ SetupOperation::InstallLocalMcp => {
                    steps.push(format!("would {operation}"));
                    for path in
                        super::local_mcp::paths(&self.paths.binary_home, self.artifacts.target())
                    {
                        steps.push(format!(
                            "would place {}",
                            components::display_home_path(&path)
                        ));
                    }
                    steps.push(format!(
                        "would add {} to {}, unless it is already there, and check its health",
                        super::local_mcp::MODULE,
                        components::display_home_path(&self.paths.config_path)
                    ));
                }
                SetupOperation::ObservePlatform
                | SetupOperation::CheckProgramFiles { .. }
                | SetupOperation::ConfirmConversion { .. }
                | SetupOperation::RescanComponent { .. }
                | SetupOperation::StartRuntime
                | SetupOperation::Validate { .. } => {}
            }
        }
        for (index, step) in steps.iter().enumerate() {
            println!("  {}. {step}", index + 1);
        }
        Ok(())
    }

    pub fn print_proposed_diffs(
        &self,
        plan: &SetupPlan,
        request: &SetupRequest,
    ) -> Result<(), String> {
        if !request.dry_run {
            return Ok(());
        }
        for operation in &plan.operations {
            let SetupOperation::ConfigureComponent { component } = operation else {
                continue;
            };
            let config_plan = config::plan_component_config(
                &self.paths.config_path,
                *component,
                &self.paths.binary_home,
                request
                    .claustrum_key_path
                    .as_deref()
                    .or(self.paths.claustrum_key_path.as_deref()),
                Some(&self.paths.data_dir),
                components::is_installed(*component, &self.paths.binary_home, &self.inventory),
            )
            .map_err(|conflict| {
                format!(
                    "refusal: conflicting user-owned configuration key '{}'",
                    conflict.key
                )
            })?;
            if let Some(change) = config_plan.change {
                println!("proposed configuration diff:\n{}", change.render_diff());
            }
        }
        // A preview doesn't ask the service whether protection is on.
        for change in self.entry_completions(plan, request) {
            println!(
                "proposed configuration diff, if Settings protection is off:\n{}",
                change.render_diff()
            );
        }
        Ok(())
    }

    /// What [`Self::complete_module_entries`] would write after this plan, besides
    /// the entries that the plan itself configures.
    fn entry_completions(
        &self,
        plan: &SetupPlan,
        request: &SetupRequest,
    ) -> Vec<config::ConfigChange> {
        if request.uninstall || request.choose || plan.checks_program_files() {
            return Vec::new();
        }
        let changes = || -> Result<Vec<_>, String> {
            let mut changes = Vec::new();
            for (component, module, program) in self.incomplete_module_entries()? {
                if plan
                    .operations
                    .contains(&SetupOperation::ConfigureComponent { component })
                {
                    continue;
                }
                changes.extend(config::plan_registration_channel(
                    &self.paths.config_path,
                    module,
                    &program,
                )?);
            }
            Ok(changes)
        };
        changes().unwrap_or_else(|error| {
            super::presentation::log(&error);
            Vec::new()
        })
    }

    pub fn apply_plan(&mut self, plan: &SetupPlan, request: &SetupRequest) -> Result<(), String> {
        self.apply_plan_with_vault_ready(plan, request, || Ok(()))
            .map_err(|error| error.to_string())
    }

    #[doc(hidden)]
    pub fn apply_plan_with_vault_ready(
        &mut self,
        plan: &SetupPlan,
        request: &SetupRequest,
        vault_ready: impl FnMut() -> Result<(), String>,
    ) -> Result<(), SetupApplyError> {
        if plan.checks_program_files() {
            self.start_download_cache();
            self.apply_program_repair_plan(plan, request)
                .map_err(SetupApplyError::Step)?;
            self.finish_download_cache(false);
            return Ok(());
        }
        if let Some(outcome) = self.removal_preflight(plan) {
            return Err(SetupApplyError::Blocked(outcome));
        }
        self.apply_authorized_plan(plan, request, vault_ready, None)?;
        self.finish_apply(plan, request)
            .map_err(SetupApplyError::Step)?;
        self.finish_download_cache(request.uninstall);
        Ok(())
    }

    /// Apply a confirmed module selection against the observation that produced the plan.
    /// `stopping` must stay true once a stop is requested. The caller must wait for
    /// this method to return before exiting, and must not show a summary on `Interrupted`.
    #[doc(hidden)]
    pub fn apply_choice_plan(
        &mut self,
        plan: &SetupPlan,
        request: &SetupRequest,
        observed: &SetupObserved,
        stopping: &dyn Fn() -> bool,
    ) -> Result<(), SetupApplyError> {
        if stopping() {
            return Err(SetupApplyError::Interrupted);
        }
        let blocked = plan
            .blocking_outcome()
            .cloned()
            .or_else(|| self.removal_preflight(plan));
        if stopping() {
            return Err(SetupApplyError::Interrupted);
        }
        if let Some(outcome) = blocked {
            return Err(SetupApplyError::Blocked(outcome));
        }
        if let Some(control) = &self.module_control {
            // Unlike ordinary setup, a selection run must not start a daemon
            // to get authorization. Ask the running daemon before any changes.
            if !(cfg!(feature = "test-support")
                && env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some())
            {
                let result = control.authorize_after_first_start();
                if stopping() {
                    return Err(SetupApplyError::Interrupted);
                }
                result
                    .map_err(|reason| SetupApplyError::Blocked(PlanOutcome::Refusal { reason }))?;
            }
        }
        let installed = Component::ALL
            .into_iter()
            .filter(|&component| observed.component_state(component) != ComponentState::Missing)
            .collect();
        self.apply_authorized_plan(
            plan,
            request,
            || Ok(()),
            Some(ChoiceApply {
                stopping,
                installed,
            }),
        )?;
        self.finish_download_cache(false);
        Ok(())
    }

    fn start_download_cache(&mut self) {
        if let Some(cache) = self.inventory.archive_cache() {
            cache.prune();
            self.artifacts.use_archive_cache(self.inventory.manifest());
        }
    }

    fn finish_download_cache(&self, uninstall: bool) {
        if let Some(cache) = self.inventory.archive_cache() {
            if uninstall || self.finished_everything() {
                cache.remove();
            }
        }
    }

    fn apply_authorized_plan(
        &mut self,
        plan: &SetupPlan,
        request: &SetupRequest,
        vault_ready: impl FnMut() -> Result<(), String>,
        mut choice: Option<ChoiceApply<'_>>,
    ) -> Result<(), SetupApplyError> {
        if !request.uninstall {
            self.start_download_cache();
        }
        if let Some(key_path) = &request.claustrum_key_path {
            self.paths.claustrum_key_path = Some(key_path.clone());
        }
        let mut removal_notes = Vec::new();
        let applied = (|| {
            if !request.uninstall
                && choice.is_none()
                && plan.is_authorized()
                && !plan.operations.iter().any(|op| {
                    matches!(
                        op,
                        SetupOperation::RegisterRuntime
                            | SetupOperation::UpdateRuntimeDefinition { .. }
                            | SetupOperation::RestartRuntime { .. }
                    )
                })
            {
                self.confirm_live_setup_start()?;
            }
            self.execute_transactions_with_vault_ready(
                plan,
                request.uninstall,
                &mut removal_notes,
                vault_ready,
                choice.as_mut(),
            )
        })();
        if choice.as_ref().is_some_and(|choice| (choice.stopping)()) {
            if let Err(error) = &applied {
                super::presentation::log(error);
            }
            self.active_part = None;
            return Err(SetupApplyError::Interrupted);
        }
        if let Some(error) = applied.as_ref().err().filter(|_| !self.told) {
            let active = self.active_part.take();
            let component = active.unwrap_or(Component::Core);
            if active.is_none() {
                super::presentation::working(component, "finishing");
            }
            super::presentation::failed(component, error);
        }
        removal_notes
            .into_iter()
            .for_each(super::presentation::summary_note);
        if applied.is_ok()
            && !request.choose
            && !request.first_install
            && super::planner::kept_account(plan)
        {
            self.complete_unchanged_part(Component::Account);
        }
        if !request.uninstall {
            self.note_vault_key();
        }
        if let Some(choice) = &choice {
            choice.note_remaining_gaps();
        }
        applied.map_err(SetupApplyError::Step)
    }

    /// Setup leaves a module alone that is current already. An earlier version wrote
    /// its entry without the lines that keep other programs out, and Settings
    /// protection doesn't go on by itself before every module has them.
    /// Returns whether anything was missing.
    fn complete_module_entries(&mut self) -> Result<bool, String> {
        let incomplete = self.incomplete_module_entries()?;
        // A line that is written while protection is on waits for the person's approval.
        if incomplete.is_empty()
            || self.module_control.as_ref().is_some_and(|control| {
                control.protection() == Some(super::settings_protection::Protection::On)
            })
        {
            return Ok(false);
        }
        for (_, module, program) in incomplete {
            if let Some(change) =
                config::plan_registration_channel(&self.paths.config_path, module, &program)?
            {
                config::apply_recorded(&change, &mut self.inventory)?;
                println!("  {}", config::only_our_program(module));
            }
        }
        Ok(true)
    }

    fn incomplete_module_entries(&self) -> Result<Vec<(Component, &'static str, PathBuf)>, String> {
        let mut incomplete = Vec::new();
        let Some((_, document)) = config::read_registration_config(&self.paths.config_path)? else {
            return Ok(incomplete);
        };
        for component in Component::ALL {
            let Some((module, program)) = component
                .module_id()
                .zip(components::module_program(component))
            else {
                continue;
            };
            let program = components::desired_binary_path(&self.paths.binary_home, program);
            if config::missing_registration_channel(&document, module, &program)
                && components::is_installed(component, &self.paths.binary_home, &self.inventory)
            {
                incomplete.push((component, module, program));
            }
        }
        Ok(incomplete)
    }

    fn finish_apply(&mut self, plan: &SetupPlan, request: &SetupRequest) -> Result<(), String> {
        if request.uninstall {
            let report = match self.uninstall_report.take() {
                Some(report) => report,
                None => uninstall::uninstall_user_data(
                    self.platform,
                    &mut self.inventory,
                    &self.paths.config_path,
                    &uninstall::kept_data(&self.paths.data_dir),
                )?,
            };
            let mut lines = self.kept_folder_lines();
            lines.extend(report.kept_app_lines());
            lines.extend(super::path_entries::after_uninstall(&mut self.inventory));
            super::presentation::emit(super::presentation::SetupEvent::UninstallSummary { lines });
            // Still list individual files in the terminal transcript.
            super::presentation::important("retained after uninstall:");
            for retained in report.retained {
                super::presentation::important(format!("  {retained}"));
            }
            #[cfg(windows)]
            match super::install_journal::Journal::retained_removals(self.inventory.manifest()) {
                Ok(images) => {
                    for (image, stage) in images {
                        super::presentation::important(format!("  image: {}", image.display()));
                        super::presentation::important(format!(
                            "  staging directory: {} (cleaned on the next installer run)",
                            stage.display()
                        ));
                    }
                }
                Err(error) => super::presentation::diagnostic(format!(
                    "warning: could not list retained uninstall files: {error}"
                )),
            }
            return Ok(());
        }
        let completed = self.complete_module_entries().unwrap_or_else(|error| {
            // The modules work without these lines, and `ck upgrade` adds them, too.
            super::presentation::log(&error);
            false
        });
        for operation in &plan.operations {
            if let SetupOperation::EnableComponent { component } = operation {
                if self.part_install_failed(*component)
                    || self.part_has_health_problem(*component)
                    || *component == Component::Synapse && self.synapse_backend_skipped()
                {
                    continue;
                }
                let module_id = component
                    .module_id()
                    .expect("setup enables only daemon modules");
                println!("  registered with the service; {module_id} ok");
            }
        }
        let maintenance_only = !plan.permission_repair
            && plan.operations.iter().filter(|op| op.mutates()).all(|op| {
                matches!(
                    op,
                    SetupOperation::GrantMessageKeys
                        | SetupOperation::ConfigureMessageBus
                        | SetupOperation::ConfigureMessageHub
                        | SetupOperation::GrantComponentVault {
                            component: Component::Plexus
                        }
                )
            });
        let maintenance_changed = self.component_steps.values().any(|steps| {
            steps.message_hub_change.is_some()
                || steps.message_grants_changed
                || steps.message_bus_changed
                || steps.plexus_maintenance_changed
        });
        let changed = !maintenance_only || maintenance_changed || completed;
        if !self.unfinished {
            println!("{}", if changed { "Done." } else { "Nothing changed." });
        }
        let removal_only = plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::RemoveComponent { .. }))
            && plan
                .operations
                .iter()
                .filter(|op| op.mutates())
                .all(|op| matches!(op, SetupOperation::RemoveComponent { .. }));
        if removal_only {
            return Ok(());
        }
        super::menu_lifecycle::setup(&self.paths.binary_home, &self.inventory);
        #[cfg(target_os = "linux")]
        let graphical = subc_os::login_session::has_graphical_session(subc_os::effective_uid());
        #[cfg(not(target_os = "linux"))]
        let graphical = true;
        if let Some(hint) = runtime::linger_hint(self.platform, graphical, &mut self.runner) {
            super::presentation::summary_note(hint.into());
        }
        if changed {
            note_network();
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn synapse_backend_skipped(&self) -> bool {
        self.observed_synapse_backend()
            .is_some_and(|check| check.skip_reason().is_some())
    }

    fn remember_skipped_synapse(
        &mut self,
        check: &super::SynapseBackendCheck,
    ) -> Result<(), String> {
        // A fresh inconclusive check takes precedence over an old definite no.
        if *check == super::SynapseBackendCheck::Unsupported {
            if let Some(version) = self
                .artifacts
                .loaded_index()?
                .components
                .get(Component::Synapse.label())
                .and_then(|entry| entry.version.as_deref())
            {
                return super::synapse::remember_unsupported(&mut self.inventory, version);
            }
        }
        super::synapse::forget_unsupported_on_disk(&mut self.inventory)
    }

    fn observed_synapse_backend(&self) -> Option<super::SynapseBackendCheck> {
        self.component_steps
            .get(&Component::Synapse)
            .and_then(|steps| steps.synapse_backend.clone())
    }

    #[doc(hidden)]
    pub fn synapse_backend_check(&self) -> super::SynapseBackendCheck {
        self.observed_synapse_backend()
            .unwrap_or_else(|| super::synapse::check_backend(&self.paths.binary_home))
    }

    /// Before downloads, use an installed engine's own probe or a definite
    /// result retained for this release. A missing probe says nothing.
    #[doc(hidden)]
    pub fn engine_known_unusable(&mut self) -> bool {
        use super::SynapseBackendCheck::{Blocked, Unsupported};
        if components::is_installed(Component::Synapse, &self.paths.binary_home, &self.inventory) {
            return matches!(self.synapse_backend_check(), Unsupported | Blocked(_));
        }
        self.artifacts
            .loaded_index()
            .ok()
            .and_then(|index| index.components.get(Component::Synapse.label()))
            .and_then(|entry| entry.version.as_deref())
            .is_some_and(|version| super::synapse::known_unsupported(&self.inventory, version))
    }

    #[doc(hidden)]
    pub fn part_install_failed(&self, component: Component) -> bool {
        self.component_steps
            .get(&component)
            .is_some_and(|steps| steps.install_failed)
    }

    fn apply_rescan(&self) -> Result<(), String> {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(());
        }
        if let Some(control) = &self.module_control {
            let result = control.rescan();
            if super::presentation::is_listening() {
                super::presentation::log(format!("$ {} module rescan", self.executable.display()));
                match &result {
                    Ok(reply) => {
                        if let Some(render) = self.render_rescan {
                            render(reply);
                        }
                    }
                    Err(error) => super::presentation::log(&error.text),
                }
            }
            return result
                .map(|_| ())
                .map_err(|error| error.failed("module rescan"));
        }
        #[cfg(not(test))]
        return Err("setup has no module-control session".into());
        #[cfg(test)]
        self.fixture_rescan()
    }

    fn preview_removal_rescan(&mut self, removals: &BTreeSet<Component>) -> Result<bool, String> {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(false);
        }
        let preview = if let Some(control) = &self.module_control {
            control.preview_rescan()?
        } else {
            #[cfg(not(test))]
            return Err("setup has no module-control session".into());
            #[cfg(test)]
            self.fixture_rescan_preview()?
        };
        let retires_modules = preview["removed"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty());
        super::check_removal_rescan_preview(preview, removals)?;
        Ok(retires_modules)
    }

    #[cfg(test)]
    fn fixture_rescan_preview(&mut self) -> Result<Value, String> {
        let result = self.runner.run(
            &self.executable.to_string_lossy(),
            &["--json", "module", "rescan", "--dry-run"].map(str::to_owned),
        )?;
        if !result.success {
            return Err(result.stderr);
        }
        serde_json::from_str(&result.stdout).map_err(|error| error.to_string())
    }

    #[cfg(test)]
    fn fixture_rescan(&self) -> Result<(), String> {
        let args = ["module", "rescan"];
        let output = Command::new(&self.executable)
            .args(args)
            .output()
            .map_err(|error| format!("could not run ck {}: {error}", args.join(" ")))?;
        super::presentation::command_output(
            &self.executable.to_string_lossy(),
            &args
                .iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>(),
            &output,
        );
        if output.status.success() {
            Ok(())
        } else {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if detail.is_empty() {
                format!("ck {} failed with {}", args.join(" "), output.status)
            } else {
                format!("ck {} failed: {detail}", args.join(" "))
            })
        }
    }

    fn auth_path(&self) -> PathBuf {
        self.paths
            .binary_home
            .join(components::platform_binary("ck-auth"))
    }

    fn has_bus_trust(&self) -> bool {
        !self.inventory.paths_for_kind(bus::BUS_TRUST).is_empty()
    }

    fn legacy_nats_migration(&self) -> Result<Option<super::nats_migration::Migration>, String> {
        legacy_nats_migration(&self.paths, &self.inventory)
    }

    fn configure_message_bus(&mut self) -> Result<(), String> {
        let paths = bus::BusPaths {
            nats_dir: &self.paths.data_dir.join("nats"),
            config_path: &self.paths.config_path,
            ck_bus: &self
                .paths
                .binary_home
                .join(components::platform_binary("ck-bus")),
            ck_auth: &self.auth_path(),
        };
        let changed = bus::configure(
            &paths,
            &self
                .paths
                .binary_home
                .join(components::platform_binary("ck-nats-server")),
            &subc_daemon::bootstrap::connection_file_path(),
            &mut self.inventory,
            &mut *self.runner,
            &mut *self.bus_control,
            std::thread::sleep,
        )
        .inspect_err(|error| self.message_bus_failed(error))?;
        self.note_bus_outcome(changed);
        Ok(())
    }

    fn message_bus_failed(&mut self, detail: &str) {
        use super::presentation::{self, SetupEvent};

        self.active_part = None;
        self.told = true;
        self.unfinished = true;
        presentation::log(detail);
        presentation::summary_note(bus::failure_sentence(detail).into());
        presentation::emit(SetupEvent::Unfinished);
    }

    fn note_bus_outcome(&mut self, outcome: bus::BusOutcome) {
        match outcome {
            bus::BusOutcome::Configured(changed) => {
                self.component_steps
                    .entry(Component::Core)
                    .or_default()
                    .message_bus_changed |= changed;
            }
            bus::BusOutcome::HandMade(message) => {
                println!("  {message}");
            }
        }
    }

    fn observed_core_version(&self) -> Option<String> {
        // The connection file's daemon_ver identifies the subc-daemon library,
        // not the subc-core release that setup's index and module floors name.
        components::observed_binary_version(&self.paths.runtime_paths.daemon)
    }

    /// Returns enabled module ids only when the daemon is live. A stopped daemon
    /// has no observable registry and will load the managed configuration on start.
    fn live_enabled_modules(&self) -> Result<Option<BTreeSet<String>>, String> {
        if !self.runtime_status.live {
            return Ok(None);
        }
        #[cfg(feature = "test-support")]
        if let Some(modules) = env::var_os("CK_TEST_SETUP_MODULES") {
            return Ok(Some(
                modules
                    .to_string_lossy()
                    .split(',')
                    .filter(|module| !module.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
            ));
        }
        let output = Command::new(&self.executable)
            .args(["--json", "module", "list"])
            .output()
            .map_err(|error| format!("could not run ck module list --json: {error}"))?;
        super::presentation::command_output(
            &self.executable.to_string_lossy(),
            &["--json".into(), "module".into(), "list".into()],
            &output,
        );
        if !output.status.success() {
            return Err(format!(
                "ck module list --json failed with {}",
                output.status
            ));
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("ck module list --json returned invalid JSON: {error}"))?;
        let entries = value
            .get("modules")
            .and_then(Value::as_array)
            .or_else(|| value.as_array())
            .ok_or_else(|| "ck module list --json omitted modules".to_string())?;
        Ok(Some(
            entries
                .iter()
                .filter(|entry| entry.get("enabled").and_then(Value::as_bool) == Some(true))
                .filter_map(|entry| entry.get("module_id").and_then(Value::as_str))
                .map(ToOwned::to_owned)
                .collect(),
        ))
    }

    fn running_ck_adoption(&self) -> Option<PathBuf> {
        let binary_home = fs::canonicalize(&self.paths.binary_home)
            .unwrap_or_else(|_| self.paths.binary_home.clone());
        // The installer keeps the operator command in cmd/ while setup owns
        // daemon and module binaries in bin/; both bootstrap locations may
        // contain an unowned ck that setup must adopt.
        let command_home = self.paths.data_dir.join("cmd");
        let command_home = fs::canonicalize(&command_home).unwrap_or(command_home);
        // Resolve the executable the same way as the two folders, so a symlink in
        // the data folder's path (macOS reaches its temp and some home folders
        // through /var -> /private/var) cannot make a bootstrap ck look foreign.
        let executable =
            fs::canonicalize(&self.executable).unwrap_or_else(|_| self.executable.clone());
        let is_bootstrap_ck =
            executable.starts_with(&binary_home) || executable.starts_with(&command_home);
        is_bootstrap_ck
            .then(|| self.executable.clone())
            .filter(|path| path.is_file())
            .filter(|path| !self.inventory.owns_path("managed-binary", path))
    }

    /// The `ckni` beside the running `ck`, read only when that `ck` is one
    /// the manifest owns or this run adopts; setup never puts `ckni` beside
    /// a `ck` it doesn't manage.
    fn ckni_observation(&self, adopting: bool) -> Option<ckni::CkniObservation> {
        (adopting || ckni::ck_is_owned(&self.executable, &self.inventory))
            .then(|| ckni::observe(&self.executable, &self.inventory, ckni::Mechanism::CURRENT))
    }

    fn adopt_running_ck(&mut self, path: &Path) -> Result<(), String> {
        if path != self.executable || self.running_ck_adoption().as_deref() != Some(path) {
            return Err(format!(
                "refusal: running ck at {} is not an unowned bootstrap placement",
                path.display()
            ));
        }
        let mut fields = Map::new();
        fields.insert(
            "component".to_string(),
            Value::String(Component::Core.label().to_string()),
        );
        fields.insert(
            "sha256".to_string(),
            Value::String(components::digest_file(path)?),
        );
        // Bootstrap installers hash the extracted ck into `sha256` (ownership).
        // Currency needs the zip digest, recorded as `archive_sha256` when the
        // installer has started writing that field. Copy it when present; leave
        // it absent otherwise so the next upgrade establishes it once.
        if let Some(archive) = self
            .inventory
            .entry_for_path("binary-placement", path)
            .and_then(|entry| entry.get("archive_sha256"))
            .and_then(Value::as_str)
        {
            fields.insert(
                "archive_sha256".to_string(),
                Value::String(archive.to_string()),
            );
        }
        fields.insert(
            "version".to_string(),
            Value::String(super::upgrade::binary_version(path)?),
        );
        self.inventory.record("managed-binary", path, fields);
        #[cfg(test)]
        if !self.inventory.transaction_is_open() {
            self.inventory.save()?;
        }
        println!(
            "  adopted {} from the bootstrap installer",
            components::display_home_path(path)
        );
        Ok(())
    }

    /// Whether the daemon reports the claustrum module live right now. A
    /// live claustrum holds the vault's single-writer lease, which is also
    /// the proof its credentials exist: bootstrap is an offline verb that
    /// refuses under the lease, so running it here would fail a setup whose
    /// only defect was a lost ownership record. Unreadable status is "not
    /// live" and bootstrap proceeds as before.
    fn claustrum_module_is_live(&self) -> bool {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return false;
        }
        let Ok(output) = Command::new(&self.executable)
            .args(["--json", "module", "status", "claustrum"])
            .output()
        else {
            return false;
        };
        super::presentation::command_output(
            &self.executable.to_string_lossy(),
            &[
                "--json".into(),
                "module".into(),
                "status".into(),
                "claustrum".into(),
            ],
            &output,
        );
        if !output.status.success() {
            return false;
        }
        serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .ok()
            .and_then(|value| {
                value
                    .get("module")
                    .and_then(|module| module.get("live"))
                    .and_then(serde_json::Value::as_bool)
            })
            .unwrap_or(false)
    }

    fn bootstrap_claustrum(&mut self, key_path: Option<&Path>) -> Result<(), String> {
        if self.claustrum_module_is_live() {
            println!("  claustrum credentials already initialized (module is running)");
            return Ok(());
        }
        let auth = self.paths.binary_home.join(if cfg!(windows) {
            "ck-auth.exe"
        } else {
            "ck-auth"
        });
        let directory = BootstrapDirectory::capture(&self.paths.data_dir)?;
        // Only Linux has vaults with a password.
        let check = (key_path.is_none() && self.platform == RuntimePlatform::Linux)
            .then(|| self.ask_vault(&auth, &["bootstrap", "--check", "--json"]))
            .flatten()
            .and_then(|answer| BootstrapCheck::read(&answer));
        // `None` stands for a vault that didn't say.
        let existing = check.as_ref().map(|check| check.existing);
        let with_password = check.is_some_and(|check| check.is_password());
        let result = if with_password && existing == Some(false) {
            self.bootstrap_with_password(&auth)
        } else if with_password && self.vault_is_locked(&auth) {
            self.unlock_kept_vault(&auth)
        } else {
            match self.bootstrap_without_password(&auth, key_path) {
                Err((Some(vault_password::NEEDS_PASSWORD), _)) if existing == Some(false) => {
                    self.bootstrap_with_password(&auth)
                }
                // A new password could lock the person out of a vault that is there.
                Err((Some(vault_password::NEEDS_PASSWORD), _))
                    if self.platform == RuntimePlatform::Linux =>
                {
                    Err(vault_password::KEPT_VAULT_LOCKED.to_owned())
                }
                Err((_, error)) => Err(error),
                Ok(()) => Ok(()),
            }
        };
        if let Err(error) = result {
            self.component_steps
                .entry(Component::Claustrum)
                .or_default()
                .failed_bootstrap_directory = Some(directory);
            return Err(error);
        }
        let data_existed = existing.unwrap_or(directory.existed_before);
        self.vault_data_existed
            .store(data_existed, Ordering::Relaxed);
        self.created_vault_key = self.vault_replaced.load(Ordering::Relaxed) || !data_existed;
        println!("  initialized claustrum credentials");
        Ok(())
    }

    /// The output of a question to `ck auth` that changes nothing.
    fn ask_vault(&mut self, auth: &Path, args: &[&str]) -> Option<String> {
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        self.runner
            .run(&auth.to_string_lossy(), &args)
            .ok()
            .filter(|result| result.success)
            .map(|result| result.stdout)
    }

    fn vault_key_status(&mut self, auth: &Path) -> Option<Value> {
        let answer = self.ask_vault(auth, &["key", "status", "--json"])?;
        serde_json::from_str(&answer).ok()
    }

    fn vault_is_locked(&mut self, auth: &Path) -> bool {
        self.vault_key_status(auth)
            .is_some_and(|status| status["open"] == false)
    }

    /// Runs the plain `ck auth bootstrap`. An error has its exit code, if it ran.
    fn bootstrap_without_password(
        &self,
        auth: &Path,
        key_path: Option<&Path>,
    ) -> Result<(), (Option<i32>, String)> {
        let mut code = None;
        let mut said = String::new();
        run_auth_bootstrap(auth, key_path, &self.paths.data_dir, |mut command| {
            // The vault creates its key in the system key store without asking
            // on the terminal, so the bootstrap's own lines go to the setup log
            // like every other child's output. A run without the setup screen
            // keeps the terminal, as before.
            let status = if super::presentation::is_listening() {
                let output = command
                    .output()
                    .map_err(|error| format!("could not run ck auth bootstrap: {error}"))?;
                super::presentation::command_output(
                    &auth.to_string_lossy(),
                    &["bootstrap".into()],
                    &output,
                );
                said = String::from_utf8_lossy(&output.stderr).into_owned();
                output.status
            } else {
                command
                    .status()
                    .map_err(|error| format!("could not run ck auth bootstrap: {error}"))?
            };
            code = status.code();
            bootstrap_result(status)
        })
        .map_err(|error| match key_path {
            Some(key_path) => (
                code,
                super::vault_key_file::refusal(key_path, code, &said, error),
            ),
            None => (code, error),
        })
    }

    /// Lets the person choose the vault's password and creates the vault with it.
    fn bootstrap_with_password(&mut self, auth: &Path) -> Result<(), String> {
        use ck_ui::setup::{PasswordForm, PASSWORD_TOO_SHORT};

        let mut form = PasswordForm::choose_for_vault();
        loop {
            let Some(password) = self.password_prompt.as_ref().and_then(|ask| ask(form)) else {
                return Err(vault_password::NEW_VAULT_NEEDS_PASSWORD.to_owned());
            };
            let mut code = None;
            let result = run_auth_bootstrap(auth, None, &self.paths.data_dir, |mut command| {
                command.arg(vault_password::PASSWORD_ARG);
                super::presentation::log(format!(
                    "$ {} bootstrap {}",
                    auth.display(),
                    vault_password::PASSWORD_ARG
                ));
                let status = vault_password::run_with_password(&mut command, &password)
                    .map_err(|error| format!("could not run ck auth bootstrap: {error}"))?;
                code = status.code();
                bootstrap_result(status)
            });
            if code != Some(vault_password::TOO_SHORT) {
                return result;
            }
            // The question has the same rule, so this comes only from a vault
            // that counts differently.
            form = PasswordForm::choose_for_vault().with_status(PASSWORD_TOO_SHORT);
        }
    }

    /// Asks for the password of a vault that an earlier installation left, until
    /// it opens or the person leaves the field empty. The vault needn't run yet:
    /// it finds its key open when it starts.
    fn unlock_kept_vault(&mut self, auth: &Path) -> Result<(), String> {
        use ck_ui::setup::{PasswordForm, PASSWORD_WRONG};

        let still_locked = || vault_password::KEPT_VAULT_LOCKED.to_owned();
        let mut form = PasswordForm::unlock_kept_vault();
        let mut holds_something = false;
        loop {
            let password = self
                .password_prompt
                .as_ref()
                .and_then(|ask| ask(form))
                .ok_or_else(still_locked)?;
            // The person can recover or unlock the vault in another terminal
            // meanwhile.
            if password.is_empty() {
                let key_status = self.vault_key_status(auth);
                return if vault_password::is_open(key_status.as_ref()) {
                    Ok(())
                } else {
                    Err(still_locked())
                };
            }
            let mut command = Command::new(auth);
            command.args(["unlock", vault_password::PASSWORD_ARG]);
            super::presentation::log(format!(
                "$ {} unlock {}",
                auth.display(),
                vault_password::PASSWORD_ARG
            ));
            let status = vault_password::run_with_password(&mut command, &password)
                .map_err(|error| format!("could not run ck auth unlock: {error}"))?;
            if status.success() {
                return Ok(());
            }
            let key_status = self.vault_key_status(auth);
            if vault_password::is_open(key_status.as_ref()) {
                return Ok(());
            }
            if status.code() != Some(vault_password::WRONG_PASSWORD) {
                super::presentation::log(format!("ck auth unlock failed with {status}"));
                return Err(still_locked());
            }
            form = PasswordForm::unlock_kept_vault();
            let never_used = !holds_something && vault_password::never_used(key_status.as_ref());
            if !never_used {
                let ask = self.question_prompt.as_ref();
                let Some(ask) = ask.filter(|_| fresh_start::AVAILABLE) else {
                    let mut note = self.recovery_while_waiting();
                    note.push(vault_password::FRESH_START_IN_SETUP.to_owned());
                    form = form.with_status(PASSWORD_WRONG).with_note(&note);
                    continue;
                };
                match vault_password::what_helps(ask, FreshStart::plan) {
                    Helps::EnterAgain => {}
                    Helps::RecoveryKey => {
                        form = form.with_note(&self.recovery_while_waiting());
                    }
                    Helps::FreshStart(fresh_start) => {
                        self.fresh_start = Some(fresh_start);
                        self.told = true;
                        return Err(still_locked());
                    }
                }
                continue;
            }
            let Some(ask) = &self.question_prompt else {
                form = form
                    .with_status(PASSWORD_WRONG)
                    .with_note(&[vault_password::START_AGAIN_IN_SETUP.to_owned()]);
                continue;
            };
            if vault_password::offer_to_start_again(ask) {
                if self.replace_kept_vault(auth)? {
                    return Ok(());
                }
                holds_something = true;
                form = form.with_note(&self.recovery_while_waiting());
            }
        }
    }

    fn recovery_while_waiting(&self) -> Vec<String> {
        vault_password::recovery_while_setup_waits(&config::claustrum_data_dir(
            &self.paths.data_dir,
        ))
    }

    /// Makes a new vault with a new password in place of one that was never
    /// used. False when the vault holds something after all, and then nothing
    /// was changed.
    fn replace_kept_vault(&mut self, auth: &Path) -> Result<bool, String> {
        use ck_ui::setup::{PasswordForm, PASSWORD_TOO_SHORT};
        use vault_password::Replaced;

        let mut form = PasswordForm::choose_for_vault();
        loop {
            let password = self
                .password_prompt
                .as_ref()
                .and_then(|ask| ask(form))
                .ok_or_else(|| vault_password::KEPT_VAULT_LOCKED.to_owned())?;
            match vault_password::replace_empty(auth, &password)? {
                Replaced::Yes => {
                    self.vault_replaced.store(true, Ordering::Relaxed);
                    return Ok(true);
                }
                Replaced::HoldsSomething => return Ok(false),
                Replaced::TooShort => {
                    form = PasswordForm::choose_for_vault().with_status(PASSWORD_TOO_SHORT);
                }
            }
        }
    }

    /// Remind the person if the vault needs its password after a restart.
    /// A new system credential is worth mentioning only when setup created it.
    #[doc(hidden)]
    pub fn note_vault_key(&mut self) {
        let created = std::mem::take(&mut self.created_vault_key);
        let auth = self.auth_path();
        if !created && !owns_binary(&self.inventory, &auth) {
            return;
        }
        let status = self.vault_key_status(&auth);
        let line = match status
            .as_ref()
            .and_then(|status| status["key_source"].as_str())
        {
            Some("system-credential") if created && self.platform == RuntimePlatform::Linux => {
                "Your vault's key is encrypted for this computer."
            }
            Some("password") if created => super::presentation::UNLOCK_AFTER_RESTART,
            Some("password") => {
                super::presentation::emit(super::presentation::SetupEvent::UnlockAfterRestart);
                return;
            }
            _ => return,
        };
        super::presentation::summary_note(line.into());
    }

    /// What the checks put back, even though no change was known at the start.
    #[doc(hidden)]
    pub fn note_repairs_found(&self) {
        let permissions = self
            .component_steps
            .values()
            .any(|steps| steps.component_grants_changed || steps.message_grants_changed);
        let messaging = self
            .component_steps
            .values()
            .any(|steps| steps.message_hub_change.is_some() || steps.message_bus_changed);
        let line = match (permissions, messaging) {
            (true, true) => {
                "Setup restored permissions to use the vault and repaired messaging between parts."
            }
            (true, false) => "Setup restored permissions to use the vault.",
            (false, true) => "Setup repaired messaging between parts.",
            (false, false) => return,
        };
        super::presentation::emit(super::presentation::SetupEvent::RepairsFound { line });
    }

    fn tighten_existing_permissions(&self) -> Result<(), String> {
        let config_directory = self
            .paths
            .config_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.data_dir.clone());
        for (path, ceiling) in [
            (self.paths.data_dir.clone(), 0o700),
            (self.paths.binary_home.clone(), 0o755),
            (config_directory, 0o700),
            (self.paths.data_dir.join("cmd"), 0o755),
            (self.paths.data_dir.join("claustrum"), 0o700),
            (self.paths.data_dir.join("stores"), 0o700),
        ] {
            file_modes::tighten_owned_directory(&path, ceiling)?;
        }

        if self
            .inventory
            .owns_path("runtime-definition", &self.paths.runtime_paths.definition)
            || self
                .inventory
                .owns_path("runtime-registration", &self.paths.runtime_paths.definition)
        {
            if let Some(parent) = self.paths.runtime_paths.definition.parent() {
                file_modes::tighten_owned_directory(parent, 0o755)?;
            }
        }

        let inventory_path = self.paths.data_dir.join("installer-manifest.json");
        file_modes::tighten_owned_file(&inventory_path, 0o644)?;
        file_modes::tighten_inventory_files(&self.inventory)?;
        if let Some(key_path) = &self.paths.claustrum_key_path {
            file_modes::tighten_owned_file(key_path, 0o600)?;
        }
        Ok(())
    }

    fn permissions_need_tightening(&self) -> Result<bool, String> {
        let config_directory = self
            .paths
            .config_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.data_dir.clone());
        for (path, ceiling) in [
            (self.paths.data_dir.clone(), 0o700),
            (self.paths.binary_home.clone(), 0o755),
            (config_directory, 0o700),
            (self.paths.data_dir.join("cmd"), 0o755),
            (self.paths.data_dir.join("claustrum"), 0o700),
            (self.paths.data_dir.join("stores"), 0o700),
        ] {
            if file_modes::directory_needs_tightening(&path, ceiling)? {
                return Ok(true);
            }
        }

        if self
            .inventory
            .owns_path("runtime-definition", &self.paths.runtime_paths.definition)
            || self
                .inventory
                .owns_path("runtime-registration", &self.paths.runtime_paths.definition)
        {
            if let Some(parent) = self.paths.runtime_paths.definition.parent() {
                if file_modes::directory_needs_tightening(parent, 0o755)? {
                    return Ok(true);
                }
            }
        }

        if file_modes::file_needs_tightening(
            &self.paths.data_dir.join("installer-manifest.json"),
            0o644,
        )? {
            return Ok(true);
        }
        for kind in ["managed-binary", "binary-placement"] {
            for path in self.inventory.paths_for_kind(kind) {
                if file_modes::file_needs_tightening(&path, 0o755)? {
                    return Ok(true);
                }
            }
        }
        for path in self.inventory.paths_for_kind("configuration") {
            if file_modes::file_needs_tightening(&path, 0o600)? {
                return Ok(true);
            }
        }
        for kind in ["runtime-definition", "runtime-registration"] {
            for path in self.inventory.paths_for_kind(kind) {
                if file_modes::file_needs_tightening(&path, 0o644)? {
                    return Ok(true);
                }
            }
        }
        if let Some(key_path) = &self.paths.claustrum_key_path {
            if file_modes::file_needs_tightening(key_path, 0o600)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Runs `ck-auth bootstrap` through `run`, which executes the command and
/// reports whether it succeeded. ck-auth refuses a key path whose folder does
/// not exist, so any missing folders on the key path are created first, on
/// every platform. New folders are owner-only on Unix and Windows. Windows
/// leaves existing folders' ACLs untouched. On Unix, an existing key folder
/// inside the CortexKit data folder is also narrowed to owner-only, and the
/// command runs under umask 077 so the key it writes is private from the start.
fn run_auth_bootstrap(
    auth: &Path,
    key_path: Option<&Path>,
    data_dir: &Path,
    run: impl FnOnce(Command) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(key_path) = key_path {
        if let Some(parent) = key_path.parent() {
            if key_path.starts_with(data_dir) {
                file_modes::ensure_owned_directory(parent, 0o700)?;
            } else {
                file_modes::ensure_private_parents(parent)?;
            }
        }
    }
    let mut command = auth_bootstrap_command(auth);
    if let Some(key_path) = key_path {
        command.arg("--key-path").arg(key_path);
    }
    run(command)?;
    if let Some(key_path) = key_path {
        #[cfg(unix)]
        if !fs::symlink_metadata(key_path).is_ok_and(|metadata| metadata.file_type().is_file()) {
            return Err(format!(
                "claustrum key {} is not a regular file",
                key_path.display()
            ));
        }
        file_modes::tighten_owned_file(key_path, 0o600)?;
    }
    Ok(())
}

/// `ck auth bootstrap`, which makes only files that nobody else can read.
pub(super) fn auth_bootstrap_command(auth: &Path) -> Command {
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "umask 077; exec \"$@\"", "ck-auth-bootstrap"])
            .arg(auth);
        command
    };
    #[cfg(not(unix))]
    let mut command = Command::new(auth);
    command.arg("bootstrap");
    command
}

fn bootstrap_result(status: std::process::ExitStatus) -> Result<(), String> {
    if status.success() {
        Ok(())
    } else {
        Err(format!("ck auth bootstrap failed with {status}"))
    }
}

const COMPONENT_REMOVAL_REQUIRES_TRANSACTION: &str =
    "Module removal must use the shared removal transaction.";

impl SetupBackend {
    fn install_app(&mut self) -> Result<(), String> {
        use super::{
            desktop::{self, Installed, Want},
            first_app,
        };

        let kept = if self.continues_first_install {
            let app = first_app::installed_app(self.artifacts.loaded_index()?)?;
            let archive = self.artifacts.lookup_app_asset()?.sha256;
            first_app::is_kept(&self.paths.data_dir, &app, &archive).then_some(app)
        } else {
            None
        };
        let want = match (self.continues_first_install, &kept) {
            (false, _) => Want::Intact,
            (true, Some(_)) => Want::Listed,
            (true, None) => Want::ListedAndDownload,
        };
        let (may_ask, retry) = self.desktop_placement;
        match desktop::install(
            &mut self.artifacts,
            &mut self.inventory,
            want,
            may_ask,
            retry,
        )? {
            Installed::Kept(damaged_companion) => {
                self.component_steps
                    .entry(Component::AlfonsoDesktop)
                    .or_default()
                    .app_kept = true;
                if let Some(companion) = damaged_companion {
                    self.presentation_limits.insert(Component::AlfonsoDesktop, (
                        format!("Alfonso was kept, but {companion} is missing or changed. Run ck upgrade to install a complete version."),
                        Some("Alfonso was kept, but one of its companion programs is missing or changed. Update CortexKit in Alfonso to install a complete version."),
                    ));
                }
            }
            Installed::InPlace { download, changed } => {
                self.app_placed |= changed;
                if download.is_none() {
                    self.installed_app = kept;
                } else if want != Want::Intact
                    || self.artifacts.expected_bootstrap_archive().is_some()
                {
                    self.placed_app = download;
                }
            }
            Installed::Left(download, why) => self.left_app = Some((download, why)),
            Installed::NeedsNewerSystem(sentence, cause) => {
                self.app_needs_newer_system = Some((sentence, cause))
            }
        }
        Ok(())
    }

    fn prepare_install_apply(&self, plan: &SetupPlan) -> Result<(), String> {
        if plan
            .operations
            .iter()
            .any(|operation| matches!(operation, SetupOperation::RemoveManagedComponent { .. }))
        {
            return Ok(());
        }
        self.tighten_existing_permissions()?;
        let has_mutating_operation = plan.operations.iter().any(|op| {
            op.mutates()
                && !matches!(
                    op,
                    SetupOperation::GrantMessageKeys
                        | SetupOperation::ConfigureMessageBus
                        | SetupOperation::ConfigureMessageHub
                )
        });
        if plan.permission_repair && !has_mutating_operation {
            println!("  tightened permissions on existing CortexKit paths");
        }
        Ok(())
    }
}

impl SetupExecutor for SetupBackend {
    type Error = String;

    fn prepare_apply(&mut self, plan: &SetupPlan) -> Result<(), Self::Error> {
        if plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::RemoveComponent { .. }))
        {
            return Err(COMPONENT_REMOVAL_REQUIRES_TRANSACTION.into());
        }
        self.prepare_install_apply(plan)
    }

    fn apply(&mut self, operation: &SetupOperation) -> Result<(), Self::Error> {
        match operation {
            SetupOperation::CheckProgramFiles { .. }
            | SetupOperation::RepairProgramFiles { .. } => {
                Err("Module program files must use the repair transaction.".into())
            }
            SetupOperation::InstallComponent { component } => {
                if *component == Component::AlfonsoDesktop {
                    return self.install_app();
                }
                let release = self.artifacts.release_summary(*component)?;
                println!(
                    "Installing {} ({}, {})",
                    component
                        .module_id()
                        .map_or_else(|| component.to_string(), str::to_owned),
                    release.release,
                    release.target
                );
                let programs = components::install_component_for_target(
                    *component,
                    self.artifacts.target(),
                    &self.paths.binary_home,
                    &mut self.inventory,
                    &mut self.artifacts,
                )?;
                self.component_steps
                    .entry(*component)
                    .or_default()
                    .installed_programs = programs;
                Ok(())
            }
            SetupOperation::ConfigureComponent { component } => {
                let mut nats = if *component == Component::Core {
                    self.legacy_nats_migration()?
                } else {
                    None
                };
                let change = components::configure_component(
                    *component,
                    &self.paths.config_path,
                    &self.paths.binary_home,
                    self.paths.claustrum_key_path.as_deref(),
                    &self.paths.data_dir,
                    &mut self.inventory,
                )?;
                if let (Some(module), Some(change)) = (component.module_id(), change) {
                    self.component_steps
                        .entry(*component)
                        .or_default()
                        .added_module = !change.had_module(module)?;
                }
                if let Some(migration) = nats.as_mut() {
                    migration.apply_recorded(&mut self.inventory)?;
                    self.component_steps
                        .entry(*component)
                        .or_default()
                        .nats_migration = nats;
                }
                Ok(())
            }
            SetupOperation::BootstrapClaustrum { key_path } => {
                self.bootstrap_claustrum(key_path.as_deref())
            }
            operation @ (SetupOperation::WriteModuleSettings { .. }
            | SetupOperation::EnsureBrocaKey { .. }
            | SetupOperation::GrantComponentVault { .. }
            | SetupOperation::RegisterCerebellumNativeHost
            | SetupOperation::EnsureCerebellumExtension { .. }
            | SetupOperation::EnsurePlexusCatalog { .. }) => {
                let result = self.apply_module_step(operation);
                if result.is_err() {
                    let component = operation.component().expect("module ensure component");
                    self.component_steps
                        .entry(component)
                        .or_default()
                        .module_step_failed = true;
                }
                result
            }
            SetupOperation::GrantMessageKeys => {
                println!("{}", super::message_plane::GRANT_STEP);
                let auth = self.auth_path();
                if !owns_binary(&self.inventory, &auth) {
                    return Err(super::text::unowned_binary_refusal(&auth));
                }
                super::message_plane::wait_for_vault(
                    &self.executable,
                    None,
                    &mut *self.runner,
                    super::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
                )?;
                let (changed, detail) = super::message_plane::grant_keys(&auth, &mut *self.runner)?;
                self.component_steps
                    .entry(Component::Claustrum)
                    .or_default()
                    .message_grants_changed |= changed;
                println!("  {detail}");
                Ok(())
            }
            SetupOperation::ConfigureMessageBus => self.configure_message_bus(),
            SetupOperation::ConfigureMessageHub => {
                println!("{}", super::message_plane::HUB_STEP);
                if let Some(change) = super::message_plane::plan_hub(
                    &self.paths.config_path,
                    &self.paths.binary_home,
                    &self.paths.data_dir,
                    &subc_daemon::bootstrap::connection_file_path(),
                )? {
                    let repaired = change.had_module("nats-hub")?;
                    config::apply_recorded(&change, &mut self.inventory)?;
                    self.component_steps
                        .entry(Component::Core)
                        .or_default()
                        .message_hub_change = Some(change);
                    if repaired {
                        println!("  The connection between your computers uses its settings in the Local folder now");
                    } else {
                        println!("  Prepared the connection between your computers");
                    }
                } else {
                    println!("  Connection between your computers: nothing changed");
                }
                Ok(())
            }
            SetupOperation::AdoptRunningCk { path } => self.adopt_running_ck(path),
            SetupOperation::LinkCkni { ck, .. } => {
                if let Some(detail) = ckni::install(
                    ck,
                    &mut self.inventory,
                    ckni::Mechanism::CURRENT,
                    super::text::unowned_binary_refusal,
                )? {
                    println!("  {detail}");
                }
                Ok(())
            }
            SetupOperation::RescanComponent { component } => {
                self.rescan_transactional_component(*component)
            }
            SetupOperation::EnableComponent { component } => {
                self.enable_transactional_module(*component)
            }
            SetupOperation::RestartRuntime { .. } => {
                self.write_runtime_transaction(false)?;
                println!("  restarted the service");
                Ok(())
            }
            SetupOperation::RegisterRuntime => {
                self.write_runtime_transaction(true)?;
                println!("  registered and started the service");
                Ok(())
            }
            SetupOperation::UpdateRuntimeDefinition { restart } => {
                if self.platform == RuntimePlatform::Macos
                    && !restart
                    && runtime::observe(self.platform, &mut self.runner)?.live
                {
                    return Err("refusal: the service became live after planning; re-run ck setup to confirm a LaunchAgent reload".into());
                }
                self.write_runtime_transaction(true)?;
                println!("  updated the service definition");
                Ok(())
            }
            // separate operation remains in the plan so its current-liveness
            // requirement is visible before execution.
            SetupOperation::StartRuntime => Ok(()),
            SetupOperation::MonitorNatsServer { .. } => Ok(()),
            // Runs in its own transaction after every other step.
            SetupOperation::InstallLocalMcp => Ok(()),
            SetupOperation::DeregisterRuntime => Ok(()),
            SetupOperation::RemoveComponent { .. } => {
                Err(COMPONENT_REMOVAL_REQUIRES_TRANSACTION.into())
            }
            SetupOperation::RemoveManagedComponent { .. } if self.uninstall_report.is_none() => {
                // The daemon's own connection file names the pid to stop on a
                // platform whose task deletion does not stop it; absent or
                // unreadable means no daemon to stop.
                let daemon_pid = subc_transport::connection_file::discover(None)
                    .ok()
                    .map(|found| found.info.pid);
                let report = uninstall::uninstall(
                    self.platform,
                    &self.paths.runtime_paths,
                    daemon_pid,
                    &mut self.runner,
                    &mut self.inventory,
                    &self.paths.config_path,
                    &uninstall::kept_data(&self.paths.data_dir),
                )?;
                self.uninstall_report = Some(report);
                Ok(())
            }
            SetupOperation::RemoveManagedComponent { .. }
            | SetupOperation::ObservePlatform
            | SetupOperation::ConfirmConversion { .. }
            | SetupOperation::Validate { .. }
            | SetupOperation::RetainUserData => Ok(()),
        }
    }

    fn runtime_was_live(&self) -> bool {
        self.runtime_status.live
    }

    fn preview_restart_required(&mut self) -> Result<Vec<String>, Self::Error> {
        // The faked-live runtime has no daemon to ask; the sections come from
        // the test instead, empty unless it names some.
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            return Ok(env::var("CK_TEST_SETUP_RESTART_REQUIRED")
                .ok()
                .map(|sections| {
                    sections
                        .split(',')
                        .filter(|section| !section.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default());
        }
        let preview = self
            .rescan_preview
            .ok_or_else(|| "no authenticated rescan preview client was supplied".to_string())?;
        preview()
    }
}

fn owns_binary(inventory: &Inventory, path: &Path) -> bool {
    components::OWNED_BINARY_KINDS
        .iter()
        .any(|kind| inventory.owns_path(kind, path))
}

struct OwnedBusMonitor<'a>(&'a Inventory);

impl bus_monitoring::ConfTool for OwnedBusMonitor<'_> {
    fn conf_only(
        &mut self,
        target: &bus_monitoring::BusTarget,
        dry_run: bool,
    ) -> Result<bus_monitoring::ConfReport, String> {
        check_monitor_ownership(self.0, target)?;
        bus_monitoring::CkBusCommand.conf_only(target, dry_run)
    }
}

fn check_monitor_ownership(
    inventory: &Inventory,
    target: &bus_monitoring::BusTarget,
) -> Result<(), String> {
    if !owns_binary(inventory, &target.ckbus) {
        return Err(format!(
            "{} is not owned by setup; it was not run",
            target.ckbus.display()
        ));
    }
    Ok(())
}

fn observed_component_state(
    component: Component,
    config_ok: bool,
    binary_ok: bool,
    registered_modules: Option<&BTreeSet<String>>,
) -> ComponentState {
    if !config_ok || !binary_ok {
        return ComponentState::Missing;
    }
    if let (Some(module_id), Some(registered)) = (component.module_id(), registered_modules) {
        return if registered.contains(module_id) {
            ComponentState::Correct
        } else {
            ComponentState::Configured
        };
    }
    // A daemon that is not live cannot report its in-memory module registry.
    // Starting it will reconcile the already-correct file.
    ComponentState::Correct
}

fn legacy_nats_migration(
    paths: &SetupPaths,
    inventory: &Inventory,
) -> Result<Option<super::nats_migration::Migration>, String> {
    // The message-bus step repairs and verifies the managed wrapper after Core commits.
    if !inventory.paths_for_kind(bus::BUS_TRUST).is_empty() {
        return Ok(None);
    }
    super::nats_migration::Migration::capture(
        &paths.config_path,
        &paths.binary_home,
        &subc_daemon::bootstrap::connection_file_path(),
        inventory,
    )
}

fn setup_authorization_preflight(
    control: &super::ModuleControl,
    platform: RuntimePlatform,
    paths: &SetupPaths,
    manifest: &Path,
    platform_label: &str,
    take_lock: impl FnOnce() -> Result<super::install_lock::InstallHold, String>,
    bootstrap_handoff: bool,
) -> Result<(), String> {
    let runtime_paths = &paths.runtime_paths;
    let mut preflight_error = None;
    control.preflight_with(
        &runtime_paths.daemon,
        &runtime_paths.config_store_root,
        &subc_daemon::daemon_config::default_config_home().join("cortexkit/daemon.jsonc"),
        || {
            // Hold the installer lock only for the manager changes, not while asking for approval.
            let _hold = take_lock().inspect_err(|error| {
                if bootstrap_handoff {
                    preflight_error = Some(error.clone());
                }
            })?;
            let runner = &mut SystemCommandRunner;
            let decision =
                super::protected::Decision::read(&paths.data_dir, platform, runtime_paths, runner)?;
            if decision.person_stopped() {
                return Err(
                    "The CortexKit service will be started by the confirmed setup plan.".into(),
                );
            }
            let status = runtime::observe(platform, runner)?;
            if status.live {
                return Ok(());
            }
            let inventory = Inventory::load_snapshot(manifest, platform_label)?;
            if !status.registered
                || !runtime_paths.definition.is_file()
                || matches!(
                    runtime::definition_state(platform, runtime_paths, status, runner, &inventory)?,
                    super::model::RuntimeState::Unowned { .. }
                )
            {
                return Err(
                    "The installed service could not be verified before authorization.".into(),
                );
            }
            if bootstrap_handoff
                && !bootstrap_expectation::owns_daemon(&inventory, &runtime_paths.daemon)
            {
                let error = bootstrap_expectation::refusal(
                    "the installed service could not be verified before authorization",
                );
                preflight_error = Some(error.clone());
                return Err(error);
            }
            if let Err(error) = runtime::enable_for_setup(platform, runtime_paths, runner) {
                preflight_error = Some(error.clone());
                return Err(error);
            }
            runtime::start_installed(platform, runtime_paths, runner)
        },
    )?;
    // A daemon that cannot answer is allowed during preflight. Failure to
    // validate the handoff or to update login-start settings must stop setup.
    preflight_error.map_or(Ok(()), Err)
}

fn observe_runtime_status(
    platform: RuntimePlatform,
    runner: &mut impl CommandRunner,
) -> Result<RuntimeStatus, String> {
    // Tests can supply the service state without calling the real platform.
    #[cfg(feature = "test-support")]
    if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
        return Ok(if env::var_os("CK_TEST_SETUP_RUNTIME_MISSING").is_some() {
            RuntimeStatus::default()
        } else {
            RuntimeStatus {
                registered: true,
                live: true,
            }
        });
    }
    runtime::observe(platform, runner)
}

struct CkValidator<'a> {
    executable: &'a Path,
    connection: Option<&'a Path>,
}

impl Validator for CkValidator<'_> {
    fn run(
        &mut self,
        label: &str,
        args: &[String],
    ) -> Result<validation::ValidationResult, String> {
        #[cfg(feature = "test-support")]
        if env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
            if let Some(down) = env::var_os("CK_TEST_SETUP_DOWN_PART") {
                if matches!(args, [json, health, module] if json == "--json" && health == "health" && module == &down.to_string_lossy())
                {
                    return Ok(validation::ValidationResult::failed(
                        "module did not answer",
                    ));
                }
                if matches!(args, [json, module, status, id] if json == "--json" && module == "module" && status == "status" && id == &down.to_string_lossy())
                {
                    return Ok(validation::ValidationResult {
                        success: true,
                        output: r#"{"module":{"state":"restarting","live":false,"restart_count":3,"last_exit_code":7}}"#.into(),
                    });
                }
            }
            return Ok(validation::ValidationResult {
                success: true,
                output: r#"{"status":"healthy"}"#.into(),
            });
        }
        let mut command = Command::new(self.executable);
        if let Some(connection) = self.connection {
            command.arg("--subc").arg(connection);
        }
        let output = command
            .args(args)
            .output()
            .map_err(|error| format!("could not run {label} {}: {error}", args.join(" ")))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        super::presentation::command_output(label, args, &output);
        Ok(if output.status.success() {
            validation::ValidationResult {
                success: true,
                output: stdout,
            }
        } else {
            let captured = match (stdout.is_empty(), stderr.is_empty()) {
                (true, _) => stderr,
                (false, true) => stdout,
                (false, false) => format!("{stdout}\n{stderr}"),
            };
            validation::ValidationResult::failed(captured)
        })
    }
}

pub fn default_claustrum_key_path() -> Result<Option<PathBuf>, String> {
    Ok(None)
}

/// The installed daemon service as the service manager sees it, for the
/// app's daemon-down screen.
pub fn installed_service_facts() -> Result<runtime::ServiceFacts, String> {
    let platform = RuntimePlatform::current();
    let paths =
        runtime::session_runtime_paths(platform, &data_directory()?.join("bin"), &user_home()?)?;
    Ok(runtime::service_facts(
        platform,
        &paths,
        &mut SystemCommandRunner,
    ))
}

/// Starts the installed daemon service through the service manager, the
/// way setup starts it, without changing the installed definition.
pub fn start_installed_service() -> Result<(), String> {
    let platform = RuntimePlatform::current();
    let paths =
        runtime::session_runtime_paths(platform, &data_directory()?.join("bin"), &user_home()?)?;
    runtime::start_installed(platform, &paths, &mut SystemCommandRunner)
}

fn stubbed_runtime_preflight() -> bool {
    // Tests without a session manager can skip just preflight and exercise the
    // remaining setup steps with their own service-manager fixtures.
    cfg!(feature = "test-support")
        && (env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some()
            || env::var_os("CK_TEST_SETUP_PREFLIGHT_OK").is_some())
}

pub fn data_directory() -> Result<PathBuf, String> {
    if cfg!(windows) {
        return env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .map(|path| path.join("cortexkit"))
            .ok_or_else(|| "LOCALAPPDATA is unavailable for user-scoped setup".to_string());
    }
    if let Some(data_home) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(data_home).join("cortexkit"));
    }
    Ok(user_home()?.join(".local").join("share").join("cortexkit"))
}

pub(crate) fn user_home() -> Result<PathBuf, String> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "the user home directory is unavailable for setup".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    include!("apply/nats_tests.rs");

    #[cfg(unix)]
    #[test]
    fn legacy_monitoring_probes_only_an_inventory_owned_ck_bus() {
        let root = ScratchDir::new("setup-legacy-monitoring-owner");
        let config = root.join("subc.jsonc");
        let server_conf = root.join("server.conf");
        let bus = root.join("external-ck-bus");
        let sentinel = root.join("monitor-probe-ran");
        fs::write(&server_conf, b"operator-owned NATS configuration").unwrap();
        let before = serde_json::json!({"modules": {
            "nats-server": {"protocol": "none", "args": ["-c", server_conf]},
            "ckbus": {"program": bus},
        }})
        .to_string();
        fs::write(&config, &before).unwrap();
        super::super::test_exec::write_executable(&bus, format!(
            "#!/bin/sh\ntouch '{}'\nprintf '%s\\n' '{{\"status\":\"would apply\",\"health_url\":\"http://127.0.0.1:18222/healthz\"}}'\n",
            sentinel.display()
        ).as_bytes());
        let mut inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();

        let observed = bus_monitoring::observe(&config, &mut OwnedBusMonitor(&inventory));
        assert!(
            matches!(observed, BusMonitoring::Skipped { reason } if reason.contains("not owned by setup; it was not run"))
        );
        assert!(!sentinel.exists());

        inventory.record("binary-placement", &bus, Map::new());
        let observed = bus_monitoring::observe(&config, &mut OwnedBusMonitor(&inventory));
        assert!(matches!(observed, BusMonitoring::Observed(target) if target.needs_change()));
        assert!(sentinel.is_file());
        assert_eq!(fs::read_to_string(config).unwrap(), before);
        assert_eq!(
            fs::read(server_conf).unwrap(),
            b"operator-owned NATS configuration"
        );
    }

    struct UnavailableUserManager;

    impl CommandRunner for UnavailableUserManager {
        fn run(
            &mut self,
            program: &str,
            args: &[String],
        ) -> Result<runtime::CommandResult, String> {
            Ok(runtime::CommandResult {
                success: program == "systemctl" && args == ["show-environment"],
                exit_code: Some(if program == "systemctl" && args == ["show-environment"] {
                    0
                } else {
                    1
                }),
                stdout: String::new(),
                stderr: format!("{program} {}: user manager unavailable", args.join(" ")),
            })
        }
    }
    #[cfg(unix)]
    #[test]
    fn failed_bootstrap_rolls_back_only_a_new_vault_directory() {
        use super::super::test_exec::write_executable;
        for existed_before in [false, true] {
            let root = ScratchDir::new("setup-bootstrap-rollback");
            let mut backend = backend_without_user_manager(&root);
            let vault = backend.paths.data_dir.join("claustrum");
            let key = backend.paths.data_dir.join("claustrum-key");
            if existed_before {
                fs::create_dir_all(vault.join("nested")).unwrap();
                fs::write(vault.join("store.db"), b"existing encrypted vault").unwrap();
                fs::write(vault.join("nested/operator-file"), b"keep me").unwrap();
            }
            fs::create_dir_all(&backend.paths.binary_home).unwrap();
            let quoted_vault = vault.to_string_lossy().replace('\'', "'\\''");
            let quoted_key = key.to_string_lossy().replace('\'', "'\\''");
            write_executable(
                &backend.paths.binary_home.join("ck-auth"),
                format!("#!/bin/sh\nmkdir -p '{quoted_vault}' '{quoted_key}'\ntouch '{quoted_vault}/store.db' '{quoted_key}/password'\necho 'keyring refused' >&2\nexit 4\n").as_bytes(),
            );

            let error = backend.bootstrap_claustrum(None).unwrap_err();
            assert_eq!(error, "ck auth bootstrap failed with exit status: 4");
            assert!(vault.join("store.db").exists());
            let snapshot = backend.component_steps[&Component::Claustrum]
                .failed_bootstrap_directory
                .as_ref()
                .unwrap();
            assert_eq!(snapshot.existed_before, existed_before);
            backend
                .component_steps
                .get_mut(&Component::Claustrum)
                .unwrap()
                .failed_bootstrap_directory
                .take()
                .unwrap()
                .rollback()
                .unwrap();
            if existed_before {
                assert_eq!(
                    fs::read(vault.join("store.db")).unwrap(),
                    b"existing encrypted vault"
                );
                assert_eq!(
                    fs::read(vault.join("nested/operator-file")).unwrap(),
                    b"keep me"
                );
                assert!(key.join("password").exists(), "the vault keeps its key");
            } else {
                assert!(
                    !vault.exists() && !key.exists(),
                    "failed bootstrap must not leave a partial vault"
                );
            }
        }
    }

    /// A person can have moved only the vault's data away.
    #[test]
    fn bootstrap_rollback_leaves_a_key_that_was_there_before() {
        let root = ScratchDir::new("setup-bootstrap-rollback-key");
        let key = config::claustrum_key_dir(root.path());
        fs::create_dir_all(&key).unwrap();
        fs::write(key.join("password"), b"wrapped key").unwrap();
        let directory = BootstrapDirectory::capture(root.path()).unwrap();
        fs::create_dir(&directory.path).unwrap();
        directory.rollback().unwrap();
        assert_eq!(fs::read(key.join("password")).unwrap(), b"wrapped key");
    }

    #[test]
    fn bootstrap_rollback_names_the_removed_or_preserved_directory() {
        let root = ScratchDir::new("setup-bootstrap-rollback-message");
        let directory = BootstrapDirectory::capture(root.path()).unwrap();
        fs::create_dir(&directory.path).unwrap();
        let path = directory.path.clone();
        assert_eq!(
            directory.rollback().unwrap(),
            format!("rolled back: {}", path.display())
        );
        fs::create_dir(&path).unwrap();
        let directory = BootstrapDirectory::capture(root.path()).unwrap();
        assert_eq!(
            directory.rollback().unwrap(),
            format!(
                "setup left existing vault directory in place: {}",
                path.display()
            )
        );
        assert!(path.exists());
    }

    #[test]
    fn auth_bootstrap_default_passes_no_key_path_and_keeps_the_refusal() {
        let root = ScratchDir::new("setup-auth-default");
        let error = run_auth_bootstrap(
            &root.join("ck-auth"),
            default_claustrum_key_path().unwrap().as_deref(),
            root.path(),
            |command| {
                assert!(!command.get_args().any(|arg| arg == "--key-path"));
                Err("Secret Service unavailable".to_string())
            },
        )
        .unwrap_err();
        // A key in plain text on the disk is never suggested.
        assert_eq!(error, "Secret Service unavailable");
        assert!(!root.join("claustrum/master.key").exists());
    }

    /// A vault that takes only a password. It writes its arguments, environment
    /// and input down, and also prints the input as a careless program might.
    #[cfg(unix)]
    fn password_vault(backend: &SetupBackend, root: &ScratchDir, without_password: i32) {
        fs::create_dir_all(&backend.paths.binary_home).unwrap();
        super::super::test_exec::write_executable(
            &backend.paths.binary_home.join("ck-auth"),
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> '{root}/arguments'\n\
                 env >> '{root}/environment'\n\
                 case \"$*\" in\n\
                 'bootstrap --check --json') cat '{root}/check' ;;\n\
                 'unlock --password-stdin')\n\
                   cat >> '{root}/entered'\n\
                   [ \"$(tail -n 1 '{root}/entered')\" = 'the old password' ] || exit 52 ;;\n\
                 bootstrap) echo 'This vault needs a password.' >&2; exit {without_password} ;;\n\
                 'bootstrap --password-stdin')\n\
                   cat > '{root}/input'\n\
                   cat '{root}/input'; cat '{root}/input' >&2\n\
                   [ \"$(wc -m < '{root}/input')\" -gt 12 ] || exit 51 ;;\n\
                 'bootstrap --replace-empty --password-stdin')\n\
                   cat > '{root}/input'\n\
                   cat '{root}/input'; cat '{root}/input' >&2\n\
                   [ \"$(wc -m < '{root}/input')\" -gt 12 ] || exit 51\n\
                   [ ! -e '{root}/holds-something' ] || exit 53\n\
                   echo 'The empty vault that was here is now in `/srv/aside`.' >&2 ;;\n\
                 'key status --json') cat '{root}/key-status' ;;\n\
                 *) exit 2 ;;\n\
                 esac\n",
                root = root.path().display(),
            )
            .as_bytes(),
        );
    }

    #[cfg(unix)]
    const NO_VAULT_YET: &str =
        r#"{"key_source":"password","existing":false,"why":"No keyring is open."}"#;
    #[cfg(unix)]
    const KEPT_VAULT: &str =
        r#"{"key_source":"password","existing":true,"why":"No keyring is open."}"#;

    /// Answers every question for a password with the next of `answers`.
    #[cfg(unix)]
    fn answering(
        answers: &'static [&'static str],
    ) -> (
        PasswordPrompt,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&asked);
        let prompt: PasswordPrompt = std::sync::Arc::new(move |mut form| {
            let mut asked = seen.lock().unwrap();
            let answer = answers.get(asked.len())?;
            let page = form.page();
            asked.push(format!("{}|{}", page.title, page.status));
            form.paste(answer);
            Some(form.into_password())
        });
        (prompt, asked)
    }

    #[cfg(unix)]
    fn setup_log_of(root: &ScratchDir, run: impl FnOnce()) -> (String, Vec<String>) {
        use super::super::presentation::{self, SetupEvent};
        let log = root.join("setup.log");
        let renderer =
            std::sync::Arc::new(std::sync::Mutex::new(presentation::ScreenRenderer::new(
                presentation::SetupLog::at(log.clone()).unwrap(),
                true,
            )));
        let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (seen, screen) = (notes.clone(), renderer.clone());
        presentation::with_test_listener(
            std::sync::Arc::new(move |event| {
                if let SetupEvent::SummaryNote { line } = &event {
                    seen.lock().unwrap().push(line.clone());
                }
                screen.lock().unwrap().handle(event);
            }),
            run,
        );
        renderer.lock().unwrap().ensure_finished();
        let notes = notes.lock().unwrap().clone();
        (fs::read_to_string(log).unwrap(), notes)
    }

    #[cfg(unix)]
    #[test]
    fn a_vault_that_needs_a_password_gets_it_only_through_the_pipe() {
        let root = ScratchDir::new("setup-vault-password");
        let mut backend = backend_without_user_manager(&root);
        backend.platform = RuntimePlatform::Linux;
        backend.runner = Box::new(SystemCommandRunner);
        password_vault(&backend, &root, 50);
        fs::write(root.join("check"), NO_VAULT_YET).unwrap();
        let (prompt, asked) = answering(&["too short", "correct horse battery"]);
        backend.set_password_prompt(prompt);
        let (log, _) = setup_log_of(&root, || backend.bootstrap_claustrum(None).unwrap());

        assert_eq!(
            *asked.lock().unwrap(),
            [
                "Choose a password for your vault|",
                "Choose a password for your vault|Use at least 12 characters."
            ]
        );
        assert_eq!(
            fs::read_to_string(root.join("input")).unwrap(),
            "correct horse battery\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("arguments")).unwrap(),
            "bootstrap --check --json\nbootstrap --password-stdin\nbootstrap --password-stdin\n"
        );
        assert!(log.contains("bootstrap --password-stdin"), "{log}");
        let environment = fs::read_to_string(root.join("environment")).unwrap();
        for text in [&log, &environment] {
            assert!(!text.contains("correct horse"), "{text}");
            assert!(!text.contains("too short"), "{text}");
        }
        assert!(backend.created_vault_key);
    }

    #[cfg(unix)]
    #[test]
    fn only_a_vault_that_needs_a_password_is_asked_about_one() {
        // An older vault without an open keyring, and a vault on another system.
        for (code, platform) in [(4, RuntimePlatform::Linux), (50, RuntimePlatform::Macos)] {
            let root = ScratchDir::new("setup-vault-no-password");
            let mut backend = backend_without_user_manager(&root);
            backend.platform = platform;
            password_vault(&backend, &root, code);
            let (prompt, asked) = answering(&["correct horse battery"]);
            backend.set_password_prompt(prompt);
            let error = backend.bootstrap_claustrum(None).unwrap_err();
            assert_eq!(
                error,
                format!("ck auth bootstrap failed with exit status: {code}")
            );
            assert!(asked.lock().unwrap().is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn without_a_person_a_vault_that_needs_a_password_fails_and_leaves_nothing() {
        let root = ScratchDir::new("setup-vault-password-nobody");
        let mut backend = backend_without_user_manager(&root);
        backend.platform = RuntimePlatform::Linux;
        backend.runner = Box::new(SystemCommandRunner);
        password_vault(&backend, &root, 50);
        fs::write(root.join("check"), NO_VAULT_YET).unwrap();
        let error = backend.bootstrap_claustrum(None).unwrap_err();
        assert_eq!(error, vault_password::NEW_VAULT_NEEDS_PASSWORD);
        assert_eq!(
            fs::read_to_string(root.join("arguments")).unwrap(),
            "bootstrap --check --json\n"
        );
        assert!(!backend.created_vault_key);
    }

    /// One run of the vault's step. `check` and `status` are the vault's answers,
    /// and `bootstrap` is the exit code of the plain `ck auth bootstrap`. Returns
    /// the result, the calls and the questions.
    #[cfg(unix)]
    fn vault_step(
        check: &str,
        status: &str,
        bootstrap: i32,
        answers: &'static [&'static str],
    ) -> (Result<(), String>, Vec<String>, Vec<String>) {
        let root = ScratchDir::new("setup-vault-step");
        let mut backend = backend_without_user_manager(&root);
        backend.platform = RuntimePlatform::Linux;
        backend.runner = Box::new(SystemCommandRunner);
        password_vault(&backend, &root, bootstrap);
        fs::write(root.join("check"), check).unwrap();
        fs::write(root.join("key-status"), status).unwrap();
        let (prompt, asked) = answering(answers);
        backend.set_password_prompt(prompt);
        let mut result = Ok(());
        let (log, _) = setup_log_of(&root, || result = backend.bootstrap_claustrum(None));
        assert!(!log.contains("old password"), "{log}");
        let calls = fs::read_to_string(root.join("arguments")).unwrap();
        let asked = asked.lock().unwrap().clone();
        (result, calls.lines().map(str::to_owned).collect(), asked)
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_vault_is_asked_for_its_own_password_and_never_gets_a_new_one() {
        const CHECK: &str = "bootstrap --check --json";
        const STATUS: &str = "key status --json";
        const UNLOCK: &str = "unlock --password-stdin";
        let locked = r#"{"key_source":"password","open":false}"#;
        let open = r#"{"key_source":"password","open":true}"#;
        let title = "Your vault is still here|";
        let refusal = Err(vault_password::KEPT_VAULT_LOCKED.to_owned());

        // As many tries as the person wants.
        let (result, calls, asked) = vault_step(
            KEPT_VAULT,
            locked,
            0,
            &["one", "two", "three", "four", "the old password"],
        );
        assert_eq!(result, Ok(()));
        assert_eq!(calls[..2], [CHECK, STATUS]);
        // After each wrong one, setup looks for what can help.
        let (last, wrong) = calls[2..].split_last().unwrap();
        assert_eq!(last, UNLOCK);
        assert_eq!(wrong, [UNLOCK, STATUS].repeat(4));
        assert_eq!(asked[0], title);
        assert_eq!(asked.len(), 5);
        for question in &asked[1..] {
            assert_eq!(*question, format!("{title}That's not the password."));
        }

        // An empty field leaves it locked.
        let (result, calls, asked) = vault_step(KEPT_VAULT, locked, 0, &["wrong", ""]);
        assert_eq!(result, refusal);
        assert_eq!(calls, [CHECK, STATUS, UNLOCK, STATUS, STATUS]);
        assert_eq!(asked.len(), 2);

        // It is open already.
        let (result, calls, asked) = vault_step(KEPT_VAULT, open, 0, &[]);
        assert_eq!(result, Ok(()));
        assert_eq!(calls, [CHECK, STATUS, "bootstrap"]);
        assert!(asked.is_empty());
    }

    /// The step for a kept vault whose password the person doesn't know.
    #[cfg(unix)]
    struct Forgotten {
        root: ScratchDir,
        backend: SetupBackend,
        result: Result<(), String>,
        calls: Vec<String>,
        /// What the questions for a password said below their usual text.
        notes: Vec<Vec<String>>,
        offers: usize,
        log: String,
    }

    /// `offer` is the answer to the offer to start again, or `None` for a run
    /// that may not offer it.
    #[cfg(unix)]
    fn forgotten(
        never_used: Option<bool>,
        holds_something: bool,
        offer: Option<Option<usize>>,
        answers: &'static [&'static str],
    ) -> Forgotten {
        use std::sync::Mutex;

        let offers = Arc::new(Mutex::new(0));
        let counted = Arc::clone(&offers);
        let ask = offer.map(|answer| -> QuestionPrompt {
            Arc::new(move |_| {
                *counted.lock().unwrap() += 1;
                answer
            })
        });
        let mut run = forgotten_asking(never_used, holds_something, ask, answers);
        run.offers = *offers.lock().unwrap();
        run
    }

    /// The same with what answers the questions between the passwords.
    #[cfg(unix)]
    fn forgotten_asking(
        never_used: Option<bool>,
        holds_something: bool,
        ask: Option<QuestionPrompt>,
        answers: &'static [&'static str],
    ) -> Forgotten {
        use std::sync::Mutex;

        let root = ScratchDir::new("setup-vault-forgotten");
        let mut backend = backend_without_user_manager(&root);
        backend.platform = RuntimePlatform::Linux;
        backend.runner = Box::new(SystemCommandRunner);
        password_vault(&backend, &root, 0);
        fs::write(root.join("check"), KEPT_VAULT).unwrap();
        let mut status = serde_json::json!({"key_source": "password", "open": false});
        if let Some(never_used) = never_used {
            status["never_used"] = never_used.into();
        }
        fs::write(root.join("key-status"), status.to_string()).unwrap();
        if holds_something {
            fs::write(root.join("holds-something"), "").unwrap();
        }
        let notes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&notes);
        backend.set_password_prompt(Arc::new(move |mut form| {
            use ck_ui::setup::PasswordForm;
            let mut notes = seen.lock().unwrap();
            let answer = answers.get(notes.len())?;
            let body = form.page().body;
            let usual = if form.page().fields.len() == 2 {
                PasswordForm::choose_for_vault()
            } else {
                PasswordForm::unlock_kept_vault()
            };
            notes.push(body[usual.page().body.len()..].to_vec());
            form.paste(answer);
            Some(form.into_password())
        }));
        if let Some(ask) = ask {
            backend.set_question_prompt(ask);
        }
        let mut result = Ok(());
        let (log, _) = setup_log_of(&root, || result = backend.bootstrap_claustrum(None));
        let calls = fs::read_to_string(root.join("arguments")).unwrap();
        let notes = notes.lock().unwrap().clone();
        Forgotten {
            root,
            backend,
            result,
            calls: calls.lines().map(str::to_owned).collect(),
            notes,
            offers: 0,
            log,
        }
    }

    #[cfg(unix)]
    impl Forgotten {
        fn replacements(&self) -> usize {
            self.calls
                .iter()
                .filter(|call| *call == "bootstrap --replace-empty --password-stdin")
                .count()
        }

        fn assert_says_that_the_recovery_key_is_needed(&self, question: usize) {
            let vault = self.backend.paths.data_dir.join("claustrum");
            assert_eq!(
                self.notes[question],
                [
                    String::new(),
                    "Forgot it? You need your recovery key. Run this in another terminal while Setup waits here:".to_owned(),
                    format!(
                        "  ck auth recover --data-dir {}",
                        components::display_home_path(&vault)
                    ),
                ]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_vault_that_was_never_used_is_replaced_after_a_yes() {
        let run = forgotten(
            Some(true),
            false,
            Some(Some(1)),
            &["wrong", "too short", "correct horse battery"],
        );
        assert_eq!(run.result, Ok(()));
        assert_eq!(run.offers, 1);
        assert_eq!(run.replacements(), 2, "{:?}", run.calls);
        assert_eq!(
            fs::read_to_string(run.root.join("input")).unwrap(),
            "correct horse battery\n"
        );
        // The rest of the run treats it as a new vault.
        assert!(run.backend.vault_replaced().load(Ordering::Relaxed));
        assert!(run.backend.created_vault_key);
        assert!(
            run.log
                .contains("The empty vault that was here is now in `/srv/aside`."),
            "{}",
            run.log
        );
        let environment = fs::read_to_string(run.root.join("environment")).unwrap();
        for text in [&run.log, &environment, &run.calls.join("\n")] {
            for secret in ["correct horse", "too short"] {
                assert!(!text.contains(secret), "{text}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn without_a_yes_a_vault_that_was_never_used_stays() {
        for answer in [Some(0), None] {
            let run = forgotten(Some(true), false, Some(answer), &["wrong", ""]);
            assert_eq!(
                run.result,
                Err(vault_password::KEPT_VAULT_LOCKED.to_owned())
            );
            assert_eq!((run.offers, run.replacements()), (1, 0));
            assert!(!run.backend.vault_replaced().load(Ordering::Relaxed));
            assert!(run.notes[1].is_empty());
        }
        // This run would leave a new vault without the modules' permissions.
        let run = forgotten(Some(true), false, None, &["wrong", ""]);
        assert_eq!(run.replacements(), 0);
        assert_eq!(
            run.notes[1],
            [
                "",
                "Forgot it? Run `ck setup`. There you can start again with an empty vault."
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_vault_that_does_not_say_never_used_is_never_replaced() {
        for never_used in [Some(false), None] {
            // For a vault that was never used this answer is a yes. Here it asks
            // for the way with the recovery key.
            let run = forgotten(never_used, false, Some(Some(1)), &["wrong", "wrong", ""]);
            assert_eq!(
                run.result,
                Err(vault_password::KEPT_VAULT_LOCKED.to_owned())
            );
            assert_eq!((run.offers, run.replacements()), (2, 0));
            run.assert_says_that_the_recovery_key_is_needed(1);
            run.assert_says_that_the_recovery_key_is_needed(2);
        }
    }

    /// A run that can't offer a fresh start names the one that does.
    #[cfg(unix)]
    #[test]
    fn a_run_for_single_modules_points_to_setup_for_a_used_vault() {
        let run = forgotten(Some(false), false, None, &["wrong", ""]);
        assert!(run.result.is_err());
        assert_eq!(
            run.notes[1].last().unwrap(),
            "No recovery key? Run `ck setup` in a terminal. There you can start from the beginning."
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_start_ends_the_run_without_a_failure_to_read() {
        use std::sync::Mutex;
        for (answers, wanted) in [(vec![2, 1], true), (vec![2, 0, 0], false)] {
            let answers = Mutex::new(answers);
            let ask: QuestionPrompt = Arc::new(move |question| {
                assert_eq!(question.selected, 0);
                Some(answers.lock().unwrap().remove(0))
            });
            let mut run = forgotten_asking(Some(false), false, Some(ask), &["wrong", ""]);
            assert!(run.result.is_err(), "the vault's part is taken back");
            assert_eq!(run.backend.told, wanted);
            assert_eq!(run.backend.take_fresh_start().is_some(), wanted);
            assert_eq!(run.notes.len(), if wanted { 1 } else { 2 });
            assert_eq!(run.replacements(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_vault_that_holds_something_after_all_stays_and_is_not_offered_again() {
        let run = forgotten(
            Some(true),
            true,
            Some(Some(1)),
            &["wrong", "correct horse battery", "wrong", ""],
        );
        assert_eq!(
            run.result,
            Err(vault_password::KEPT_VAULT_LOCKED.to_owned())
        );
        // The second page is the one about the recovery key.
        assert_eq!((run.offers, run.replacements()), (2, 1));
        run.assert_says_that_the_recovery_key_is_needed(2);
        run.assert_says_that_the_recovery_key_is_needed(3);
        assert!(!run.backend.vault_replaced().load(Ordering::Relaxed));
        assert!(!run.backend.created_vault_key);
    }

    /// `ck auth recover` in another terminal opens the vault while setup waits.
    #[cfg(unix)]
    #[test]
    fn a_vault_opened_in_another_terminal_is_enough_whatever_is_typed() {
        for answer in ["anything", ""] {
            let root = ScratchDir::new("setup-vault-opened-elsewhere");
            let mut backend = backend_without_user_manager(&root);
            backend.platform = RuntimePlatform::Linux;
            backend.runner = Box::new(SystemCommandRunner);
            password_vault(&backend, &root, 0);
            fs::write(root.join("check"), KEPT_VAULT).unwrap();
            let status = root.join("key-status");
            fs::write(&status, r#"{"key_source":"password","open":false}"#).unwrap();
            backend.set_password_prompt(Arc::new(move |mut form| {
                fs::write(&status, r#"{"key_source":"password","open":true}"#).unwrap();
                form.paste(answer);
                Some(form.into_password())
            }));
            assert_eq!(backend.bootstrap_claustrum(None), Ok(()));
            assert!(!backend.created_vault_key);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_password_needs_a_clear_answer_that_there_is_no_vault() {
        let refusal = Err(vault_password::KEPT_VAULT_LOCKED.to_owned());
        let new = &["correct horse battery"];
        for (check, bootstrap, expected, questions) in [
            // A way that turned out not to work.
            (
                r#"{"key_source":"secret-service","existing":false}"#,
                50,
                Ok(()),
                1,
            ),
            (
                r#"{"key_source":"something-new","existing":false}"#,
                50,
                Ok(()),
                1,
            ),
            (
                r#"{"key_source":"something-new","existing":true}"#,
                50,
                refusal.clone(),
                0,
            ),
            ("an older vault", 50, refusal.clone(), 0),
            (
                r#"{"key_source":"something-new","existing":false}"#,
                0,
                Ok(()),
                0,
            ),
            ("an older vault", 0, Ok(()), 0),
        ] {
            let (result, calls, asked) = vault_step(check, "", bootstrap, new);
            assert_eq!(result, expected, "{check}");
            assert_eq!(asked.len(), questions, "{check}");
            assert_eq!(calls[1], "bootstrap");
            assert_eq!(
                calls
                    .iter()
                    .any(|call| call == "bootstrap --password-stdin"),
                questions == 1,
                "{check}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_last_page_says_where_a_new_vaults_key_is() {
        for (status, existing, expected) in [
            (r#"{"key_source":"system-credential","open":true}"#, false, Some("Your vault's key is encrypted for this computer.")),
            (r#"{"key_source":"password","open":true}"#, false, Some("After a restart of this computer, run `ck auth unlock` and enter your vault's password.")),
            (r#"{"key_source":"secret-service","open":true}"#, false, None),
            (r#"{"key_source":"something-new","open":true}"#, false, None),
            ("an older vault", false, None),
            // Setup only repaired this one.
            (r#"{"key_source":"system-credential","open":true}"#, true, None),
        ] {
            let root = ScratchDir::new("setup-vault-key-note");
            let mut backend = backend_without_user_manager(&root);
            backend.platform = RuntimePlatform::Linux;
            backend.runner = Box::new(SystemCommandRunner);
            password_vault(&backend, &root, 0);
            fs::write(root.join("key-status"), status).unwrap();
            fs::write(root.join("check"), r#"{"key_source":"secret-service"}"#).unwrap();
            if existing {
                fs::create_dir_all(backend.paths.data_dir.join("claustrum")).unwrap();
                backend.inventory.record("managed-binary", &backend.auth_path(), Map::new());
            }
            let (_, notes) = setup_log_of(&root, || {
                backend.bootstrap_claustrum(None).unwrap();
                backend.note_vault_key();
            });
            assert_eq!(notes, expected.into_iter().collect::<Vec<_>>(), "{status}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_kept_password_vault_still_needs_unlocking_after_restart() {
        let root = ScratchDir::new("setup-kept-vault-key-note");
        let mut backend = backend_without_user_manager(&root);
        backend.platform = RuntimePlatform::Linux;
        backend.runner = Box::new(SystemCommandRunner);
        password_vault(&backend, &root, 0);
        backend
            .inventory
            .record("managed-binary", &backend.auth_path(), Map::new());
        fs::write(
            root.join("key-status"),
            r#"{"key_source":"password","open":true}"#,
        )
        .unwrap();

        let (log, _) = setup_log_of(&root, || backend.note_vault_key());
        assert!(log.contains("After a restart of this computer, run `ck auth unlock` and enter your vault's password."));
    }

    #[test]
    fn auth_bootstrap_explicit_key_failure_does_not_suggest_a_different_path() {
        let root = ScratchDir::new("setup-auth-explicit-failure");
        let error = run_auth_bootstrap(
            &root.join("ck-auth"),
            Some(&root.join("secrets/master.key")),
            &root.join("data"),
            |_| Err("operator key refused".to_string()),
        )
        .unwrap_err();
        assert_eq!(error, "operator key refused");
    }

    #[test]
    fn live_daemon_missing_an_otherwise_correct_module_is_configured() {
        let registered = BTreeSet::new();

        assert_eq!(
            observed_component_state(Component::Aft, true, true, Some(&registered)),
            ComponentState::Configured
        );
        assert_eq!(
            observed_component_state(Component::Aft, true, true, None),
            ComponentState::Correct,
            "a stopped daemon cannot expose its registry"
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_checklist_observes_installed_state_without_bare_setup_probes() {
        use crate::setup::{
            release_index::{fixture_component, IndexAsset, ReleaseIndex},
            test_exec::write_executable,
            SetupChecklist,
        };

        struct StoppedRuntime;
        impl CommandRunner for StoppedRuntime {
            fn run(
                &mut self,
                program: &str,
                args: &[String],
            ) -> Result<runtime::CommandResult, String> {
                assert_eq!(program, "systemctl");
                let success = args == ["--user", "show-environment"];
                Ok(runtime::CommandResult {
                    success,
                    exit_code: Some(i32::from(!success)),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }

        let root = ScratchDir::new("setup-checklist-observe");
        let mut backend = backend_without_user_manager(&root);
        backend.runner = Box::new(StoppedRuntime);
        let target = components::host_alpha_target();
        let releases = [Component::Cingulate, Component::Engram].map(|component| {
            let assets = components::component_binaries_for_target(component, target)
                .iter()
                .map(|name| {
                    (
                        name.to_string(),
                        IndexAsset {
                            url: "file:///unused".into(),
                            source_url: None,
                            sha256: "0".repeat(64),
                            bytes: 42,
                            reports: None,
                            executable_sha256: None,
                        },
                    )
                })
                .collect();
            (
                component.label().into(),
                fixture_component(
                    "v1.0.0",
                    "1.0.0",
                    BTreeMap::from([(target.label().into(), assets)]),
                ),
            )
        });
        backend.artifacts = ReleaseArtifactSource::from_index(
            ReleaseIndex {
                schema: 1,
                channel: "alpha".into(),
                generated_at_ms: 0,
                components: BTreeMap::from(releases),
            },
            target,
        );

        for component in [
            Component::Core,
            Component::Claustrum,
            Component::Aft,
            Component::Cingulate,
        ] {
            let change = config::plan_component(
                &backend.paths.config_path,
                component,
                &backend.paths.binary_home,
            )
            .unwrap()
            .unwrap();
            fs::write(&change.path, change.after).unwrap();
            let menu = (component == Component::Core).then(|| {
                components::desired_binary_path(&backend.paths.binary_home, components::MENU_BINARY)
            });
            for path in components::installation_binary_paths(component, &backend.paths.binary_home)
                .into_iter()
                .chain(menu)
            {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                write_executable(&path, b"#!/bin/sh\nprintf 'v99.0.0\\n'\n");
                backend
                    .inventory
                    .record("managed-binary", &path, Map::new());
            }
        }
        let account = components::desired_binary_path(&backend.paths.binary_home, "ck-account");
        fs::write(&account, "account fixture").unwrap();
        backend
            .inventory
            .record("managed-binary", &account, Map::new());
        let contents = fs::read_to_string(&backend.paths.config_path).unwrap();
        let mut config: Value =
            serde_json::from_str(&subc_jsonc::jsonc_to_json(&contents).unwrap()).unwrap();
        // As an earlier version wrote the entry.
        let aft = config["modules"]["aft"].as_object_mut().unwrap();
        for declaration in ["registration_channel", "reserved"] {
            aft.remove(declaration).expect("setup writes both now");
        }
        config["modules"]["cingulate"]["program"] = serde_json::json!("/elsewhere/ck-cingulate");
        fs::write(&backend.paths.config_path, config.to_string()).unwrap();

        let observed = backend.observe_checklist().unwrap();
        assert!(observed.unowned_binaries.is_empty());
        assert!(observed.partial_installs.is_empty());
        assert!(observed.module_steps.is_empty());
        assert!(observed.configuration_refusals.is_empty());
        let checklist = SetupChecklist::from_observed(&observed);
        let row = |part| {
            checklist
                .rows()
                .iter()
                .find(|row| row.component == part)
                .unwrap()
        };
        assert!(row(Component::Aft).installed && row(Component::Aft).ticked);
        assert!(!row(Component::Cingulate).installed && !row(Component::Cingulate).ticked);

        let bare = backend.observe(&SetupRequest::install(Vec::new())).unwrap();
        assert!(bare.unowned_binaries.contains_key(&Component::Engram));
        // An Intel Mac refuses a plan while parts have no download for it, and this list has only two parts.
        if target != crate::setup::model::AlphaTarget::DarwinX64 {
            assert_eq!(
                bare.module_steps.get(&Component::Engram).map(Vec::as_slice),
                Some(
                    &[SetupOperation::GrantComponentVault {
                        component: Component::Engram
                    }][..]
                )
            );
        }

        let locked = BTreeSet::from([Component::Core, Component::Claustrum, Component::Account]);
        assert_eq!(
            checklist.plan(&observed, &locked).unwrap().operations,
            [SetupOperation::RemoveComponent {
                component: Component::Aft
            }]
        );
        let mut chosen = locked;
        chosen.insert(Component::Cingulate);
        let request = checklist.request(&chosen);
        let after = backend.observe(&request).unwrap();
        let ordinary = crate::setup::plan_setup(&after, &request);
        let reason = format!(
            "user-owned configuration conflicts at key 'modules.cingulate' in {}. Setup writes this entry itself: remove yours from the file, then run ck setup again",
            backend.paths.config_path.display()
        );
        let plan = checklist.plan(&after, &chosen).unwrap();
        assert_eq!(ordinary.blocking_outcome(), plan.blocking_outcome());
        assert_eq!(
            plan.blocking_outcome(),
            Some(&super::super::PlanOutcome::Refusal { reason })
        );
        assert!(!plan
            .operations
            .iter()
            .any(|op| matches!(op, SetupOperation::RemoveComponent { .. })));
        let config_before = fs::read(&backend.paths.config_path).unwrap();
        assert!(
            matches!(backend.apply_choice_plan(&plan, &request, &after, &|| false),
            Err(SetupApplyError::Blocked(outcome)) if Some(&outcome) == ordinary.blocking_outcome())
        );
        assert_eq!(fs::read(&backend.paths.config_path).unwrap(), config_before);
        assert!(components::is_installed(
            Component::Aft,
            &backend.paths.binary_home,
            &backend.inventory
        ));
    }

    /// Setup over an installation that an earlier version made leaves its current
    /// modules alone, and Settings protection needs these lines.
    #[test]
    fn a_finished_setup_completes_the_entries_of_an_earlier_version() {
        let root = ScratchDir::new("setup-completes-entries");
        let mut backend = backend_without_user_manager(&root);
        for component in [Component::Core, Component::Aft, Component::Insula] {
            for path in components::installation_binary_paths(component, &backend.paths.binary_home)
            {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "a program").unwrap();
                backend
                    .inventory
                    .record("managed-binary", &path, Map::new());
            }
        }
        let program = |name| components::desired_binary_path(&backend.paths.binary_home, name);
        let entry = |path: PathBuf| serde_json::json!({"program": path});
        let before = format!(
            "// my own words\n{}\n",
            serde_json::json!({"modules": {
                "aft": entry(program("ck-aft")),
                // Another program than the one that setup installed.
                "insula": entry(root.join("my-insula")),
                // Setup didn't install this one.
                "fusiform": entry(program("ck-fusiform")),
            }})
        );
        let read = |path: &Path| {
            let text = fs::read_to_string(path).unwrap();
            assert!(text.starts_with("// my own words\n"), "{text}");
            serde_json::from_str::<Value>(&subc_jsonc::jsonc_to_json(&text).unwrap()).unwrap()
        };
        fs::write(&backend.paths.config_path, &before).unwrap();
        let mut expected = read(&backend.paths.config_path);
        for line in ["registration_channel", "reserved"] {
            expected["modules"]["aft"][line] = Value::Bool(true);
        }

        // The preview shows the same change and writes nothing.
        let request = SetupRequest::install(vec![]);
        let mut plan = SetupPlan {
            operations: Vec::new(),
            outcomes: Vec::new(),
            validation: Vec::new(),
            permission_repair: false,
        };
        let preview = backend.entry_completions(&plan, &request);
        let [change] = preview.as_slice() else {
            panic!("one entry is incomplete: {preview:?}");
        };
        assert!(change.render_diff().contains("\"reserved\": true"));
        assert_eq!(
            fs::read_to_string(&backend.paths.config_path).unwrap(),
            before
        );
        plan.operations = vec![SetupOperation::ConfigureComponent {
            component: Component::Aft,
        }];
        assert!(
            backend.entry_completions(&plan, &request).is_empty(),
            "the plan's own diff has these lines"
        );
        plan.operations.clear();

        assert!(backend.complete_module_entries().unwrap());
        assert_eq!(read(&backend.paths.config_path), expected);
        assert_eq!(
            fs::read_to_string(&backend.paths.config_path).unwrap(),
            change.after
        );
        assert!(backend.entry_completions(&plan, &request).is_empty());
        assert!(!backend.complete_module_entries().unwrap());
        assert_eq!(read(&backend.paths.config_path), expected);
    }

    #[test]
    fn setup_choose_prechecks_owned_parts_then_daemon_then_configuration() {
        let root = ScratchDir::new("setup-choose-prechecks");
        let mut backend = backend_without_user_manager(&root);
        let parts = [Component::Core, Component::Claustrum];
        for part in parts {
            for path in components::installation_binary_paths(part, &backend.paths.binary_home) {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "fixture").unwrap();
                if part == Component::Core {
                    backend
                        .inventory
                        .record("managed-binary", &path, Map::new());
                }
            }
        }
        let check = |backend: &SetupBackend, running| {
            check_choice_prerequisites(&backend.paths, &backend.inventory, || Ok(running))
        };
        assert_eq!(
            check_choice_prerequisites(&backend.paths, &backend.inventory, || {
                panic!("the daemon must not be queried until both parts are installed")
            })
            .unwrap_err(),
            SetupBackend::CHOICE_NOT_INSTALLED
        );
        for path in
            components::installation_binary_paths(Component::Claustrum, &backend.paths.binary_home)
        {
            backend
                .inventory
                .record("managed-binary", &path, Map::new());
        }
        assert_eq!(
            check(&backend, false).unwrap_err(),
            SetupBackend::CHOICE_DAEMON_DOWN
        );
        assert_eq!(
            check(&backend, true).unwrap_err(),
            SetupBackend::CHOICE_NEEDS_REPAIR
        );
        for part in parts {
            let change = config::plan_component(
                &backend.paths.config_path,
                part,
                &backend.paths.binary_home,
            )
            .unwrap()
            .unwrap();
            fs::write(&change.path, change.after).unwrap();
        }
        assert_eq!(check(&backend, true), Ok(()));
    }

    #[test]
    fn setup_checklist_backend_refuses_removal_outside_the_shared_transaction() {
        let root = ScratchDir::new("setup-checklist-removal-needs-transaction");
        let mut backend = backend_without_user_manager(&root);
        let remove = SetupOperation::RemoveComponent {
            component: Component::Insula,
        };
        let plan = SetupPlan {
            operations: vec![
                SetupOperation::InstallComponent {
                    component: Component::Aft,
                },
                remove.clone(),
            ],
            outcomes: Vec::new(),
            validation: Vec::new(),
            permission_repair: false,
        };
        let reason = COMPONENT_REMOVAL_REQUIRES_TRANSACTION;
        assert_eq!(backend.prepare_apply(&plan).unwrap_err(), reason);
        assert_eq!(
            SetupExecutor::apply(&mut backend, &remove).unwrap_err(),
            reason
        );
        assert!(!backend.paths.binary_home.exists());
        assert!(!backend.paths.config_path.exists());
    }

    #[test]
    fn setup_refuses_without_writing_when_the_user_manager_is_unavailable() {
        let root = ScratchDir::new("setup-user-manager-preflight");
        let mut backend = backend_without_user_manager(&root);

        let error = backend
            .observe(&SetupRequest::install(Vec::new()))
            .unwrap_err();

        assert!(
            error.contains("systemd-user-manager-unavailable"),
            "{error}"
        );
        assert!(error.contains("loginctl enable-linger $USER"), "{error}");
        assert!(
            !root.join("installer-manifest.json").exists(),
            "setup must not save its inventory"
        );
        assert!(
            !backend.paths.binary_home.exists(),
            "setup must not create the binary directory"
        );
        assert!(
            !backend.paths.config_path.exists(),
            "setup must not write configuration"
        );
        assert!(
            !backend.paths.runtime_paths.definition.exists(),
            "setup must not write a service definition"
        );
    }

    #[test]
    fn setup_uninstall_does_not_refuse_when_the_user_manager_is_unavailable() {
        let root = ScratchDir::new("setup-uninstall-without-user-manager");
        let mut backend = backend_without_user_manager(&root);
        let mut request = SetupRequest::install(Vec::new());
        request.uninstall = true;

        if let Err(error) = backend.observe(&request) {
            assert!(
                !error.contains("systemd-user-manager-unavailable"),
                "{error}"
            );
            assert!(!error.contains("systemd-unavailable"), "{error}");
        }
    }

    pub(super) fn backend_without_user_manager(root: &ScratchDir) -> SetupBackend {
        let binary_home = root.join("bin");
        let inventory_path = root.join("installer-manifest.json");
        let platform = RuntimePlatform::Linux;
        let inventory = Inventory::load(&inventory_path, "linux-x64").unwrap();
        SetupBackend {
            bus_control: crate::setup::bus_control(&binary_home.join("ck")),
            module_control: None,
            executable: binary_home.join("ck"),
            paths: SetupPaths {
                data_dir: root.join("data"),
                binary_home: binary_home.clone(),
                config_path: root.join("subc.jsonc"),
                claustrum_key_path: None,
                runtime_paths: runtime::runtime_paths(platform, &binary_home, root.path()),
            },
            platform,
            inventory,
            runner: Box::new(UnavailableUserManager),
            artifacts: ReleaseArtifactSource::from_index(
                super::super::release_index::ReleaseIndex {
                    schema: 1,
                    channel: "alpha".to_string(),
                    generated_at_ms: 0,
                    components: BTreeMap::new(),
                },
                super::super::model::AlphaTarget::LinuxX64,
            ),
            runtime_status: RuntimeStatus::default(),
            uninstall_report: None,
            component_steps: BTreeMap::new(),
            rescan_preview: None,
            render_rescan: None,
            presentation_limits: BTreeMap::new(),
            kept_vault_key_notice: None,
            active_part: None,
            placed_app: None,
            app_placed: false,
            desktop_placement: (false, false),
            installed_app: None,
            left_app: None,
            app_needs_newer_system: None,
            continues_first_install: false,
            password_prompt: None,
            question_prompt: None,
            vault_replaced: Arc::default(),
            vault_data_existed: Arc::default(),
            created_vault_key: false,
            unfinished: false,
            fresh_start: None,
            told: false,
        }
    }

    #[test]
    fn rescan_preview_uses_the_injected_client_and_preserves_its_result() {
        let root = ScratchDir::new("setup-injected-preview");
        let mut backend = backend_without_user_manager(&root);
        assert_eq!(
            backend.preview_restart_required().unwrap_err(),
            "no authenticated rescan preview client was supplied"
        );
        backend.set_rescan_preview(|| Ok(vec!["modules".into()]));
        assert_eq!(backend.preview_restart_required().unwrap(), ["modules"]);
        backend.set_rescan_preview(|| Err("preview refused".into()));
        assert_eq!(
            backend.preview_restart_required().unwrap_err(),
            "preview refused"
        );
    }

    /// ck-auth refuses a key path whose directory is missing, so the directory
    /// must exist by the time the command runs, wherever the operator put it.
    #[test]
    fn auth_bootstrap_creates_the_key_directory_before_ck_auth_runs() {
        let root = ScratchDir::new("setup-auth-key-directory");
        let data_dir = root.join("cortexkit");
        fs::create_dir(&data_dir).unwrap();
        let auth = data_dir.join("bin").join("ck-auth");
        for key_path in [
            data_dir.join("operator-secrets").join("master.key"),
            root.join("custom").join("keys").join("master.key"),
        ] {
            let mut directory_existed = None;
            let result = run_auth_bootstrap(&auth, Some(&key_path), &data_dir, |command| {
                let args = command.get_args().collect::<Vec<_>>();
                let flag = args
                    .iter()
                    .position(|arg| *arg == "--key-path")
                    .expect("the command names the key path");
                let commanded = Path::new(args[flag + 1]);
                directory_existed = Some(commanded.parent().unwrap().is_dir());
                // Stand in for ck-auth: write the key it was asked for, and
                // refuse a key path whose directory is missing, as it does.
                fs::write(commanded, "secret").map_err(|error| error.to_string())
            });
            assert_eq!(
                directory_existed,
                Some(true),
                "{} must exist when ck-auth runs",
                key_path.parent().unwrap().display()
            );
            result.unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(data_dir.join("operator-secrets")), 0o700);
            assert_eq!(mode(root.join("custom")), 0o700);
            assert_eq!(mode(root.join("custom").join("keys")), 0o700);
        }
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[path = "apply/real_auth_tests.rs"]
mod real_auth_tests;

#[cfg(all(test, unix))]
mod adoption_tests {
    use super::*;
    use crate::setup::test_exec::write_executable;
    use cortexkit_test_support::ScratchDir;

    /// Rollback after a later refusal must delete only what this run wrote.
    #[test]
    fn bootstrap_placed_ck_is_adopted_as_managed_binary() {
        let root = ScratchDir::new("setup-adopt-running-ck");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).unwrap();
        let placed = binary_home.join("ck");
        write_executable(&placed, b"#!/bin/sh\necho 'ck 0.16.2'\n");
        let executable = fs::canonicalize(&placed).unwrap();
        let platform = RuntimePlatform::current();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        inventory.record("binary-placement", &executable, Map::new());
        let mut backend = SetupBackend {
            bus_control: crate::setup::bus_control(&executable),
            module_control: None,
            executable: executable.clone(),
            paths: SetupPaths {
                data_dir: root.join("data"),
                binary_home: binary_home.clone(),
                config_path: root.join("subc.jsonc"),
                claustrum_key_path: None,
                runtime_paths: runtime::runtime_paths(platform, &binary_home, &root),
            },
            platform,
            inventory,
            runner: Box::new(SystemCommandRunner),
            artifacts: ReleaseArtifactSource::from_index(
                super::super::release_index::ReleaseIndex {
                    schema: 1,
                    channel: "alpha".to_string(),
                    generated_at_ms: 0,
                    components: BTreeMap::new(),
                },
                super::super::model::AlphaTarget::LinuxX64,
            ),
            runtime_status: RuntimeStatus::default(),
            uninstall_report: None,
            component_steps: BTreeMap::new(),
            rescan_preview: None,
            render_rescan: None,
            presentation_limits: BTreeMap::new(),
            kept_vault_key_notice: None,
            active_part: None,
            placed_app: None,
            app_placed: false,
            desktop_placement: (false, false),
            installed_app: None,
            left_app: None,
            app_needs_newer_system: None,
            continues_first_install: false,
            password_prompt: None,
            question_prompt: None,
            vault_replaced: Arc::default(),
            vault_data_existed: Arc::default(),
            created_vault_key: false,
            unfinished: false,
            fresh_start: None,
            told: false,
        };

        backend.adopt_running_ck(&executable).unwrap();

        assert!(backend.inventory.owns_path("managed-binary", &executable));
        assert!(
            !backend.inventory.owns_path("binary-placement", &executable),
            "adoption transfers the row; two ownership rows for one path let a stale digest win later"
        );
        assert_eq!(
            backend
                .inventory
                .entry_for_path("managed-binary", &executable)
                .and_then(|entry| entry.get("version"))
                .and_then(Value::as_str),
            Some("0.16.2")
        );
        assert!(
            backend
                .inventory
                .entry_for_path("managed-binary", &executable)
                .and_then(|entry| entry.get("archive_sha256"))
                .is_none(),
            "bootstrap row without archive_sha256 must not invent one"
        );
    }
    #[test]
    fn adoption_copies_bootstrap_archive_digest_when_present() {
        let root = ScratchDir::new("setup-adopt-archive-digest");
        let binary_home = root.join("bin");
        fs::create_dir_all(&binary_home).unwrap();
        let placed = binary_home.join("ck");
        write_executable(&placed, b"#!/bin/sh\necho 'ck 0.16.2'\n");
        let executable = fs::canonicalize(&placed).unwrap();
        let platform = RuntimePlatform::current();
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        let archive_digest = "cd".repeat(32);
        let mut bootstrap = Map::new();
        bootstrap.insert(
            "archive_sha256".to_string(),
            Value::String(archive_digest.clone()),
        );
        inventory.record("binary-placement", &executable, bootstrap);
        let mut backend = SetupBackend {
            bus_control: crate::setup::bus_control(&executable),
            module_control: None,
            executable: executable.clone(),
            paths: SetupPaths {
                data_dir: root.join("data"),
                binary_home: binary_home.clone(),
                config_path: root.join("subc.jsonc"),
                claustrum_key_path: None,
                runtime_paths: runtime::runtime_paths(platform, &binary_home, &root),
            },
            platform,
            inventory,
            runner: Box::new(SystemCommandRunner),
            artifacts: ReleaseArtifactSource::from_index(
                super::super::release_index::ReleaseIndex {
                    schema: 1,
                    channel: "alpha".to_string(),
                    generated_at_ms: 0,
                    components: BTreeMap::new(),
                },
                super::super::model::AlphaTarget::LinuxX64,
            ),
            runtime_status: RuntimeStatus::default(),
            uninstall_report: None,
            component_steps: BTreeMap::new(),
            rescan_preview: None,
            render_rescan: None,
            presentation_limits: BTreeMap::new(),
            kept_vault_key_notice: None,
            active_part: None,
            placed_app: None,
            app_placed: false,
            desktop_placement: (false, false),
            installed_app: None,
            left_app: None,
            app_needs_newer_system: None,
            continues_first_install: false,
            password_prompt: None,
            question_prompt: None,
            vault_replaced: Arc::default(),
            vault_data_existed: Arc::default(),
            created_vault_key: false,
            unfinished: false,
            fresh_start: None,
            told: false,
        };

        backend.adopt_running_ck(&executable).unwrap();

        let adopted = backend
            .inventory
            .entry_for_path("managed-binary", &executable)
            .expect("adopted row");
        assert_eq!(
            adopted.get("archive_sha256").and_then(Value::as_str),
            Some(archive_digest.as_str())
        );
        let binary_digest = components::digest_file(&executable).unwrap();
        assert_eq!(
            adopted.get("sha256").and_then(Value::as_str),
            Some(binary_digest.as_str())
        );
        assert_ne!(binary_digest, archive_digest);
    }
}
