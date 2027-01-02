use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
    sync::OnceLock,
};

use super::{
    bus_monitoring::{BusMonitoring, BusTarget},
    release_stores::StoreFormats,
};

/// The selectable pieces of an alpha CortexKit installation.
///
/// Core owns the daemon and MCP bridge. Selecting a component also selects
/// its needs; declaration order puts each need before its dependents.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Component {
    Core,
    Aft,
    Mc,
    Insula,
    Claustrum,
    Account,
    Synapse,
    Fusiform,
    Cingulate,
    Entorhinal,
    Astrocyte,
    Striatum,
    Broca,
    Cerebellum,
    Plexus,
    Basal,
    Callosum,
    Thalamus,
    Prefrontal,
    Occipital,
    Colliculus,
    Engram,
    Motor,
    Wernicke,
    AlfonsoDesktop,
}

impl Component {
    pub const ALL: [Self; 25] = [
        Self::Core,
        Self::Aft,
        Self::Mc,
        Self::Insula,
        Self::Claustrum,
        Self::Account,
        Self::Synapse,
        Self::Fusiform,
        Self::Cingulate,
        Self::Entorhinal,
        Self::Astrocyte,
        Self::Striatum,
        Self::Broca,
        Self::Cerebellum,
        Self::Plexus,
        Self::Basal,
        Self::Callosum,
        Self::Thalamus,
        Self::Prefrontal,
        Self::Occipital,
        Self::Colliculus,
        Self::Engram,
        Self::Motor,
        Self::Wernicke,
        Self::AlfonsoDesktop,
    ];

    /// An optional part is installed only when the person chooses it.
    pub(super) const fn is_optional(self) -> bool {
        matches!(self, Self::Motor | Self::Wernicke)
    }

    pub(super) fn default_components() -> impl Iterator<Item = Self> {
        Self::ALL.into_iter().filter(|part| !part.is_optional())
    }

    pub(super) const fn checklist_description(self) -> Option<&'static str> {
        match self {
            Self::Motor => Some(crate::causes::setup::REMOTE_BUILDS_DESCRIPTION),
            Self::Wernicke => Some(crate::causes::setup::CHAT_BOTS_DESCRIPTION),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Aft => "aft",
            Self::Mc => "mc",
            Self::Insula => "insula",
            Self::Claustrum => "claustrum",
            Self::Account => "account",
            Self::Synapse => "synapse",
            Self::Fusiform => "fusiform",
            Self::Cingulate => "cingulate",
            Self::Entorhinal => "entorhinal",
            Self::Astrocyte => "astrocyte",
            Self::Striatum => "striatum",
            Self::Broca => "broca",
            Self::Cerebellum => "cerebellum",
            Self::Plexus => "plexus",
            Self::Basal => "basal",
            Self::Callosum => "callosum",
            Self::Thalamus => "thalamus",
            Self::Prefrontal => "prefrontal",
            Self::Occipital => "occipital",
            Self::Colliculus => "colliculus",
            Self::Engram => "engram",
            Self::Motor => "motor",
            Self::Wernicke => "wernicke",
            Self::AlfonsoDesktop => "alfonso-desktop",
        }
    }

    pub const fn module_id(self) -> Option<&'static str> {
        match self {
            Self::Core | Self::Account | Self::AlfonsoDesktop => None,
            Self::Mc => Some("magic-context"),
            Self::Thalamus => Some("thalamus-harness"),
            _ => Some(self.label()),
        }
    }

    /// Whether setup's module program alone shows that this component is installed,
    /// so that updates complete and update it. Of the others every program has to
    /// be there. A new component is one of the first kind.
    pub(super) const fn is_installed_by_module_program(self) -> bool {
        match self {
            Self::Core
            | Self::Aft
            | Self::Mc
            | Self::Insula
            | Self::Claustrum
            | Self::Account
            | Self::Synapse
            | Self::AlfonsoDesktop => false,
            Self::Fusiform
            | Self::Cingulate
            | Self::Entorhinal
            | Self::Astrocyte
            | Self::Striatum
            | Self::Broca
            | Self::Cerebellum
            | Self::Plexus
            | Self::Basal
            | Self::Callosum
            | Self::Thalamus
            | Self::Prefrontal
            | Self::Occipital
            | Self::Colliculus
            | Self::Engram
            | Self::Motor
            | Self::Wernicke => true,
        }
    }

    /// The name that a plan shows beside the component's own, only for people.
    pub const fn plain_name(self) -> Option<&'static str> {
        match self {
            Self::Core | Self::Aft | Self::Mc | Self::Insula | Self::Claustrum | Self::Synapse => {
                None
            }
            _ => self.built_in_name(),
        }
    }

    /// Name for display to people.
    pub const fn display_name(self) -> Option<&'static str> {
        match self {
            Self::Core => Some("CortexKit"),
            Self::Account => Some("CortexKit account"),
            Self::AlfonsoDesktop => Some("Alfonso"),
            _ => self.built_in_name(),
        }
    }

    const fn built_in_name(self) -> Option<&'static str> {
        match self.module_id() {
            Some(id) => subc_daemon::cortexkit_modules::display_name(id),
            None => None,
        }
    }

    /// ck's built-in name for a daemon-supervised module, including modules
    /// that cannot be selected individually in setup. This is only the
    /// fallback for a module that doesn't declare `display_name` in its
    /// manifest yet; see [`Self::module_name`]. Each name here is the one that
    /// module id is expected to declare, so `ck` and the apps agree.
    pub fn module_display_name(id: &str) -> Option<&'static str> {
        subc_daemon::cortexkit_modules::display_name(id)
    }

    /// The `ck setup` name of the component that installs `module`, when setup installs it.
    pub fn setup_name(module: &str) -> Option<&'static str> {
        // Service Connections installs the module that runs local MCP servers.
        if module == "mcp-stdio-adapter" {
            return Some(Self::Plexus.label());
        }
        Self::ALL
            .into_iter()
            .find(|component| component.module_id() == Some(module))
            .map(Self::label)
    }

    /// The name to show people for module `id`: the `display_name` it
    /// declares in the module catalog, else ck's built-in name, else the id.
    pub fn module_name<'a>(declared: Option<&'a str>, id: &'a str) -> &'a str {
        declared
            .filter(|name| !name.trim().is_empty())
            .or_else(|| Self::module_display_name(id))
            .unwrap_or(id)
    }

    /// The name of any component in a sentence for people, CortexKit's own
    /// programs included.
    pub(super) fn person_name(self) -> &'static str {
        match self {
            Self::Core => "CortexKit",
            _ => self.display_name().unwrap_or_else(|| self.repair_name()),
        }
    }

    pub(super) fn repair_name(self) -> &'static str {
        Self::module_name(None, self.module_id().unwrap_or(self.label()))
    }

    pub(super) const fn stops_before_upgrade(self) -> bool {
        matches!(self, Self::Basal | Self::Cerebellum)
    }

    pub(super) const fn stops_before_upgrade_on(self, target: AlphaTarget) -> bool {
        self.stops_before_upgrade()
            || (matches!(self, Self::Synapse)
                && matches!(target, AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64))
    }

    /// Model Runner and Third-Party Harnesses can finish work for up to 10 and
    /// 30 minutes before restarting. Upgrade the other parts before that wait.
    pub(super) const fn can_take_long_to_restart(self) -> bool {
        matches!(self, Self::Broca | Self::Thalamus)
    }

    pub fn plan_name(self) -> String {
        self.plain_name()
            .map_or_else(|| self.to_string(), |name| format!("{self} ({name})"))
    }
}

impl fmt::Display for Component {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The release-index and journal id stays `core`; operator text does not.
        match self {
            Self::Core => formatter.write_str("CortexKit"),
            Self::Account | Self::AlfonsoDesktop => {
                formatter.write_str(self.display_name().unwrap())
            }
            _ => formatter.write_str(self.label()),
        }
    }
}

/// A numeric release version used for compatibility and downgrade comparisons.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct CoreVersion(u64, u64, u64);

impl CoreVersion {
    /// Floors compare the numeric release triplet, not release-channel suffixes.
    /// Keep the floor decoder strict while accepting suffixes on observed builds.
    pub fn from_release(value: &str) -> Result<Self, ()> {
        let (without_build, build) = value
            .split_once('+')
            .map_or((value, None), |(a, b)| (a, Some(b)));
        let (triplet, prerelease) = without_build
            .split_once('-')
            .map_or((without_build, None), |(a, b)| (a, Some(b)));
        for suffix in [build, prerelease].into_iter().flatten() {
            if suffix.split('.').any(|part| {
                part.is_empty()
                    || !part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            }) {
                return Err(());
            }
        }
        triplet.parse()
    }
}

impl fmt::Display for CoreVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl FromStr for CoreVersion {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut parts = value.split('.');
        let mut number = || {
            let part = parts.next().ok_or(())?;
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(());
            }
            part.parse::<u64>().map_err(|_| ())
        };
        let version = Self(number()?, number()?, number()?);
        if parts.next().is_some() {
            return Err(());
        }
        Ok(version)
    }
}

/// The fixed alpha host tuples. Other hosts are refused before release lookup,
/// so an absent archive cannot be misreported as an unsupported platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlphaTarget {
    DarwinArm64,
    DarwinX64,
    LinuxX64,
    LinuxArm64,
    WindowsX64,
    WindowsArm64,
}

impl AlphaTarget {
    pub const fn label(self) -> &'static str {
        match self {
            Self::DarwinArm64 => "darwin-arm64",
            Self::DarwinX64 => "darwin-x64",
            Self::LinuxX64 => "linux-x64",
            Self::LinuxArm64 => "linux-arm64",
            Self::WindowsX64 => "windows-x64",
            Self::WindowsArm64 => "windows-arm64",
        }
    }

    /// Every alpha tuple, for tables that must cover all of them.
    pub const ALL: [Self; 6] = [
        Self::DarwinArm64,
        Self::DarwinX64,
        Self::LinuxX64,
        Self::LinuxArm64,
        Self::WindowsX64,
        Self::WindowsArm64,
    ];

    pub const fn is_macos(self) -> bool {
        matches!(self, Self::DarwinArm64 | Self::DarwinX64)
    }

    pub fn from_parts(os: &str, arch: &str) -> Option<Self> {
        match (os, arch) {
            ("macos" | "darwin", "aarch64" | "arm64") => Some(Self::DarwinArm64),
            ("macos" | "darwin", "x86_64" | "x64") => Some(Self::DarwinX64),
            ("linux", "x86_64" | "x64") => Some(Self::LinuxX64),
            ("linux", "aarch64" | "arm64") => Some(Self::LinuxArm64),
            ("windows", "x86_64" | "x64") => Some(Self::WindowsX64),
            ("windows", "aarch64" | "arm64") => Some(Self::WindowsArm64),
            _ => None,
        }
    }
}

impl fmt::Display for AlphaTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostTarget {
    pub os: String,
    pub arch: String,
}

impl HostTarget {
    pub fn current() -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        }
    }
}

impl fmt::Display for HostTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}-{}", self.os, self.arch)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlatformObservation {
    Supported(AlphaTarget),
    Unsupported(HostTarget),
}

/// The platform of a first installation that this process makes, when it isn't
/// the one this program was built for.
static FIRST_INSTALL: OnceLock<AlphaTarget> = OnceLock::new();

/// Whether these are the x64 programs, on a Windows computer with an Arm processor.
pub fn programs_emulated() -> bool {
    cfg!(target_arch = "x86_64") && subc_os::windows_on_arm()
}

/// Let a first installation get the programs for the computer's own processor.
/// The `ck` inside the x64 Alfonso Setup runs on a Windows Arm computer, too,
/// but the x64 programs it would install are only emulated there, and some of
/// them don't work. An installation that exists keeps its platform.
pub(super) fn install_for_the_computers_processor() {
    if programs_emulated() {
        let _ = FIRST_INSTALL.set(AlphaTarget::WindowsArm64);
    }
}

impl PlatformObservation {
    pub fn current() -> Self {
        if let Some(target) = FIRST_INSTALL.get() {
            return Self::Supported(*target);
        }
        cortexkit_release_index::current_target()
            .and_then(|label| {
                AlphaTarget::ALL
                    .into_iter()
                    .find(|target| target.label() == label)
            })
            .map(Self::Supported)
            .unwrap_or_else(|| Self::Unsupported(HostTarget::current()))
    }
}

impl fmt::Display for PlatformObservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Supported(target) => target.fmt(formatter),
            Self::Unsupported(target) => target.fmt(formatter),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComponentState {
    Missing,
    /// The managed binaries and configuration agree, but a live daemon has not
    /// registered and enabled this module yet.
    Configured,
    Correct,
}

/// Release resolution stays explicit so a missing archive is never reported as
/// a broken installation or as a permanently unsupported host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleaseAvailability {
    Available,
    DeclaredUnavailable {
        message: String,
    },
    Incomplete {
        missing_asset: String,
    },
    NotYetPublished {
        release_tag: String,
        missing_asset: String,
    },
    /// The release host could not be asked (rate limit, network, 5xx). This is
    /// a fact about the request, never about the owner's release: rendering it
    /// as "not yet published" would turn a transient 403 into a false claim
    /// that the owner has not shipped.
    Unresolvable {
        reason: String,
    },
    /// A component can be intentionally unavailable on a host without querying
    /// its release repository.
    NotRequired,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeState {
    Missing,
    Correct,
    Outdated { restart: bool },
    Unowned { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PartialInstall {
    pub missing_commands: Vec<&'static str>,
    pub module_matches_release: bool,
    /// State of the owned module without considering its missing commands.
    pub module_state: ComponentState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ProgramFiles {
    Match {
        version: String,
    },
    NeedRepair {
        version: String,
        problems: Vec<String>,
        download_bytes: u64,
    },
    Refused(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnownedBinary {
    pub path: std::path::PathBuf,
    pub version: Option<String>,
    pub release_version: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupObserved {
    pub platform: PlatformObservation,
    pub components: BTreeMap<Component, ComponentState>,
    pub releases: BTreeMap<Component, ReleaseAvailability>,
    /// Existing destinations that setup did not install. Equal versions still
    /// require a byte comparison during apply before ownership can be adopted.
    pub unowned_binaries: BTreeMap<Component, Vec<UnownedBinary>>,
    pub available_core_version: Option<String>,
    pub(super) release_versions: BTreeMap<Component, String>,
    pub(super) installed_versions: BTreeMap<Component, String>,
    pub(super) listed_synapse_is_known_unsupported: bool,
    /// The index's Claustrum release tag and parsed version, if listed.
    pub(crate) claustrum_release: Option<(String, Option<CoreVersion>)>,
    /// Whether both vault binaries are already present and owned.
    pub(crate) claustrum_binaries_owned: bool,
    /// `Some(Err(()))` means an owned ck-auth exists but did not report a version.
    pub(crate) owned_auth_version: Option<Result<CoreVersion, ()>>,
    /// True when an app-specific directory or inventory-owned file exceeds
    /// setup's permission ceilings.
    pub permissions_need_tightening: bool,
    /// Module daemon floors copied from the signed release index.
    pub requires_core: BTreeMap<Component, String>,
    /// Store formats from the signed index, or a refusal for just that module.
    pub stores: BTreeMap<Component, Result<StoreFormats, String>>,
    /// The subc-core release reported by the installed ck-subc binary, absent
    /// when its version cannot be read. The daemon library has a separate version.
    pub installed_core_version: Option<String>,
    /// A daemon binary or live daemon already exists, even if its configuration
    /// needs repair. Setup does not replace existing managed binaries.
    pub core_binary_present: bool,
    pub runtime: RuntimeState,
    /// A refusal to read or to change this component's daemon configuration.
    pub configuration_refusals: BTreeMap<Component, String>,
    pub module_steps: BTreeMap<Component, Vec<SetupOperation>>,
    pub module_notes: BTreeMap<Component, Vec<String>>,
    pub partial_installs: BTreeMap<Component, PartialInstall>,
    pub(super) program_files: Option<(Component, ProgramFiles)>,
    /// The adapter and launcher that run local MCP servers, observed when
    /// Service Connections is selected.
    pub(super) local_mcp: super::local_mcp::Status,
    pub(super) daemon_running: bool,
    /// The bootstrap installer owns the running `ck` placement but setup has
    /// not yet recorded its managed-binary identity.
    pub running_ck_adoption: Option<std::path::PathBuf>,
    /// The `ckni` path beside the running `ck` and what is there, when that
    /// `ck` is one the installer manifest owns or setup is about to adopt.
    /// `None` for any other `ck` (a build folder, a package manager), which
    /// setup never puts `ckni` beside.
    pub ckni: Option<super::ckni::CkniObservation>,
    /// Sections a live daemon reported that rescan cannot apply. Empty when
    /// the runtime is not live or the preview returned none. The daemon keeps
    /// the config it loaded at start for some sections; setup must restart it
    /// before a later rescan/enable can honour the new file.
    pub restart_required: Vec<String>,
    /// Files the installer manifest still owns on this host, regardless of
    /// whether the components they belong to detect as installed. An
    /// uninstall that failed partway leaves exactly this: the daemon rows
    /// gone, so no component detects, and the binaries still on disk.
    pub inventory_owned_paths: usize,
    /// A managed bus already has health settings; only legacy installs need monitoring.
    pub(crate) has_bus_trust: bool,
    pub bus_monitoring: BusMonitoring,
}

impl SetupObserved {
    /// The release list Setup already read names a newer service than the one
    /// on disk. Repairing another part doesn't update an installed service.
    #[doc(hidden)]
    pub fn core_update_available(&self) -> bool {
        match (&self.available_core_version, &self.installed_core_version) {
            (Some(available), Some(installed)) => {
                super::planner::version_is_newer(available, installed)
            }
            _ => false,
        }
    }

    /// A safe host snapshot for the command surface before the installation
    /// backend supplies manifest and filesystem probes. It reads host facts
    /// but assumes no managed state rather than inferring ownership from user data.
    pub fn unconfigured_current_host() -> Self {
        let mut components = BTreeMap::new();
        let mut releases = BTreeMap::new();
        for component in Component::ALL {
            components.insert(component, ComponentState::Missing);
            releases.insert(component, ReleaseAvailability::Available);
        }
        Self {
            platform: PlatformObservation::current(),
            components,
            releases,
            unowned_binaries: BTreeMap::new(),
            available_core_version: None,
            release_versions: BTreeMap::new(),
            installed_versions: BTreeMap::new(),
            listed_synapse_is_known_unsupported: false,
            claustrum_release: None,
            claustrum_binaries_owned: false,
            owned_auth_version: None,
            permissions_need_tightening: false,
            requires_core: BTreeMap::new(),
            stores: BTreeMap::new(),
            installed_core_version: None,
            core_binary_present: false,
            runtime: RuntimeState::Missing,
            configuration_refusals: BTreeMap::new(),
            module_steps: BTreeMap::new(),
            module_notes: BTreeMap::new(),
            partial_installs: BTreeMap::new(),
            program_files: None,
            local_mcp: Default::default(),
            daemon_running: false,
            running_ck_adoption: None,
            ckni: None,
            restart_required: Vec::new(),
            inventory_owned_paths: 0,
            has_bus_trust: false,
            bus_monitoring: BusMonitoring::NotDeclared,
        }
    }

    pub fn component_state(&self, component: Component) -> ComponentState {
        self.components
            .get(&component)
            .copied()
            .unwrap_or(ComponentState::Missing)
    }

    pub fn release(&self, component: Component) -> ReleaseAvailability {
        self.releases
            .get(&component)
            .cloned()
            .unwrap_or(ReleaseAvailability::Available)
    }

    pub(super) fn is_installed_for_selection(&self, component: Component) -> bool {
        self.component_state(component) != ComponentState::Missing
            || self.partial_installs.contains_key(&component)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupRequest {
    pub optional_components: Vec<Component>,
    #[doc(hidden)]
    pub use_for: Option<super::installation_use::UseFor>,
    #[doc(hidden)]
    pub installation_parts: Option<super::installation_use::InstallationParts>,
    /// The small downloaded Alfonso started this first install, so a bare
    /// request also installs the regular app.
    pub first_install: bool,
    /// The person wants the Alfonso app from a bare request, too.
    pub with_app: bool,
    /// The positional `ck setup <module>` form without another setup mode.
    pub check_installed_program_files: bool,
    pub choose: bool,
    pub uninstall: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub yes: bool,
    pub computer: Option<SetupComputer>,
    /// Only AFT supports explicit conversion.
    pub convert: Option<Component>,
    pub conversion_confirmed: bool,
    /// The one key-file answer used for both claustrum bootstrap and daemon env.
    pub claustrum_key_path: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetupComputer {
    First,
    Additional,
}

impl SetupRequest {
    pub(super) fn program_check_component(&self) -> Option<Component> {
        match self.optional_components.as_slice() {
            [component]
                if self.check_installed_program_files
                    && !self.choose
                    && !self.uninstall
                    && self.convert.is_none() =>
            {
                component.module_id().map(|_| *component)
            }
            _ => None,
        }
    }

    pub fn install(optional_components: Vec<Component>) -> Self {
        Self {
            optional_components,
            first_install: false,
            use_for: None,
            installation_parts: None,
            with_app: false,
            check_installed_program_files: false,
            choose: false,
            uninstall: false,
            dry_run: false,
            verbose: false,
            yes: false,
            computer: None,
            convert: None,
            conversion_confirmed: false,
            claustrum_key_path: None,
        }
    }

    pub fn needs_claustrum(&self) -> bool {
        super::conversion::selected_components(self).contains(&Component::Claustrum)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanOutcome {
    UnsupportedPlatform {
        target: HostTarget,
    },
    ReleaseIncomplete {
        component: Component,
        release_tag: String,
        missing_asset: String,
    },
    /// The release host refused or failed the resolution request. Blocks
    /// execution for that component like an incomplete release, but says
    /// what happened instead of what the owner did not do.
    ReleaseUnresolvable {
        component: Component,
        reason: String,
    },
    DeclaredUnavailable {
        component: Component,
        message: String,
    },
    LeftOut {
        component: Component,
        reason: String,
    },
    SetupNote {
        message: String,
    },
    Refusal {
        reason: String,
    },
    /// A target the planner omits while compatible siblings proceed. This is
    /// non-blocking because the refused target has no executable operations.
    TargetRefused {
        component: Component,
        reason: String,
    },
    Noop {
        scope: String,
    },
    /// A live daemon did not reconcile an otherwise managed module from its
    /// configuration, so setup will request the existing control operations.
    ConfiguredNotRegistered {
        component: Component,
    },
    UpgradeAvailable {
        target: UpgradeTarget,
        from: String,
        to: String,
        reason: Option<String>,
    },
    /// A live daemon cannot apply the core configuration change by rescan.
    CoreRestartRequired {
        sections: Vec<String>,
    },
    /// A module target is not currently supervised on this host.
    UnsupervisedModule {
        target: UpgradeTarget,
    },
}

impl PlanOutcome {
    pub fn is_default_setup_note(&self) -> bool {
        matches!(self, Self::LeftOut { .. } | Self::SetupNote { .. })
    }

    pub fn blocks_execution(&self) -> bool {
        matches!(
            self,
            Self::UnsupportedPlatform { .. }
                | Self::ReleaseIncomplete { .. }
                | Self::ReleaseUnresolvable { .. }
                | Self::Refusal { .. }
        )
    }
}

impl fmt::Display for PlanOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform { target } => {
                // Name the tuples that would have worked: an operator on an
                // unlisted host should not have to guess whether the refusal
                // is about the OS, the architecture, or a typo in either.
                let supported: Vec<&str> = AlphaTarget::ALL.iter().map(|t| t.label()).collect();
                write!(
                    formatter,
                    "unsupported-platform: {target} (alpha supports: {})",
                    supported.join(", ")
                )
            }
            Self::ReleaseIncomplete {
                component,
                release_tag,
                missing_asset,
            } => write!(
                formatter,
                "{component}: no {missing_asset} asset in {release_tag} yet — the module's owner has not published this platform"
            ),
            Self::ReleaseUnresolvable { component, reason } => write!(
                formatter,
                "{component}: could not resolve the release: {reason} — retry later; nothing was installed"
            ),
            Self::DeclaredUnavailable { message, .. } => formatter.write_str(message),
            Self::LeftOut { component, reason } => {
                write!(formatter, "{}: left out — {reason}", component.plan_name())
            }
            Self::SetupNote { message } => formatter.write_str(message),
            Self::Refusal { reason } | Self::TargetRefused { reason, .. } => {
                write!(formatter, "refusal: {reason}")
            }
            Self::Noop { scope } => write!(formatter, "no-op: {scope}"),
            Self::ConfiguredNotRegistered { component } => {
                write!(formatter, "{component}: configured but not registered; registering")
            }
            Self::UpgradeAvailable {
                target,
                from,
                to,
                reason,
            } => {
                formatter.write_str(&version_transition(&target.to_string(), from, to))?;
                if let Some(reason) = reason {
                    write!(formatter, "; {reason}")?;
                }
                Ok(())
            }
            Self::CoreRestartRequired { sections } => write!(
                formatter,
                "CortexKit: configuration change requires a service restart ({})",
                sections.join(", ")
            ),
            Self::UnsupervisedModule { target } => write!(
                formatter,
                "{target}: module is not supervised on this host; restart omitted, verified by binary version only"
            ),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetupOperation {
    ObservePlatform,
    ConfirmConversion {
        component: Component,
    },
    InstallComponent {
        component: Component,
    },
    CheckProgramFiles {
        component: Component,
    },
    RepairProgramFiles {
        component: Component,
        version: String,
        download_bytes: u64,
    },
    ConfigureComponent {
        component: Component,
    },
    /// Bootstrap idempotence is provided by the vault owner's CLI: exit zero
    /// means a key exists, and setup does not infer safe reuse from other codes.
    BootstrapClaustrum {
        key_path: Option<std::path::PathBuf>,
    },
    GrantMessageKeys,
    ConfigureMessageBus,
    WriteModuleSettings {
        component: Component,
        path: std::path::PathBuf,
    },
    EnsureBrocaKey {
        path: std::path::PathBuf,
        observation: String,
    },
    GrantComponentVault {
        component: Component,
    },
    RegisterCerebellumNativeHost,
    EnsureCerebellumExtension {
        path: std::path::PathBuf,
        url: String,
        sha256: String,
    },
    EnsurePlexusCatalog {
        path: std::path::PathBuf,
        url: String,
        sha256: String,
    },
    ConfigureMessageHub,
    AdoptRunningCk {
        path: std::path::PathBuf,
    },
    /// Put `ckni` at `link` beside the managed `ck`, or bring an existing
    /// one setup installed back in line with it.
    LinkCkni {
        ck: std::path::PathBuf,
        link: std::path::PathBuf,
    },
    RescanComponent {
        component: Component,
    },
    EnableComponent {
        component: Component,
    },
    /// Restart the live daemon so it reloads sections rescan cannot apply.
    RestartRuntime {
        sections: Vec<String>,
    },
    RegisterRuntime,
    UpdateRuntimeDefinition {
        restart: bool,
    },
    StartRuntime,
    Validate {
        instrument: &'static str,
    },
    DeregisterRuntime,
    RemoveComponent {
        component: Component,
    },
    RemoveManagedComponent {
        component: Component,
    },
    RetainUserData,
    /// Add the loopback monitoring listener to an existing nats-server's
    /// `server.conf` (through ck-bus), then, only once that succeeded, the
    /// nats-server health check to the daemon configuration.
    MonitorNatsServer {
        target: BusTarget,
    },
    /// Install or replace the programs that run local MCP servers. Runs after
    /// Service Connections is healthy, and a failure rolls back only this step.
    InstallLocalMcp,
}

impl SetupOperation {
    pub(super) const NO_DEPLOYMENT_KEYS: &str = "found no active keys;";

    /// What observation already knows, without checking grants or writing a key.
    #[doc(hidden)]
    pub fn creates_deployment_key(&self) -> bool {
        matches!(self, Self::EnsureBrocaKey { observation, .. } if observation.starts_with(Self::NO_DEPLOYMENT_KEYS))
    }

    pub(super) const fn is_module_ensure(&self) -> bool {
        matches!(
            self,
            Self::WriteModuleSettings { .. }
                | Self::EnsureBrocaKey { .. }
                | Self::GrantComponentVault { .. }
                | Self::RegisterCerebellumNativeHost
                | Self::EnsureCerebellumExtension { .. }
                | Self::EnsurePlexusCatalog { .. }
        )
    }

    pub const fn mutates(&self) -> bool {
        self.is_module_ensure()
            || matches!(
                self,
                Self::InstallComponent { .. }
                    | Self::RepairProgramFiles { .. }
                    | Self::ConfigureComponent { .. }
                    | Self::BootstrapClaustrum { .. }
                    | Self::GrantMessageKeys
                    | Self::ConfigureMessageBus
                    | Self::ConfigureMessageHub
                    | Self::AdoptRunningCk { .. }
                    | Self::LinkCkni { .. }
                    | Self::RescanComponent { .. }
                    | Self::EnableComponent { .. }
                    | Self::RestartRuntime { .. }
                    | Self::RegisterRuntime
                    | Self::UpdateRuntimeDefinition { .. }
                    | Self::StartRuntime
                    | Self::DeregisterRuntime
                    | Self::RemoveComponent { .. }
                    | Self::RemoveManagedComponent { .. }
                    | Self::MonitorNatsServer { .. }
                    | Self::InstallLocalMcp
            )
    }

    /// Identifies the component whose completed setup steps must be removed if
    /// a later operation for that same component refuses.
    pub const fn component(&self) -> Option<Component> {
        match self {
            Self::InstallComponent { component }
            | Self::CheckProgramFiles { component }
            | Self::RepairProgramFiles { component, .. }
            | Self::ConfigureComponent { component }
            | Self::RescanComponent { component }
            | Self::WriteModuleSettings { component, .. }
            | Self::GrantComponentVault { component }
            | Self::EnableComponent { component }
            | Self::RemoveComponent { component } => Some(*component),
            Self::EnsureBrocaKey { .. } => Some(Component::Broca),
            Self::RegisterCerebellumNativeHost | Self::EnsureCerebellumExtension { .. } => {
                Some(Component::Cerebellum)
            }
            Self::EnsurePlexusCatalog { .. } | Self::InstallLocalMcp => Some(Component::Plexus),
            Self::BootstrapClaustrum { .. } => Some(Component::Claustrum),
            Self::ConfigureMessageHub => Some(Component::Core),
            Self::ObservePlatform
            | Self::ConfirmConversion { .. }
            | Self::AdoptRunningCk { .. }
            | Self::LinkCkni { .. }
            | Self::GrantMessageKeys
            | Self::ConfigureMessageBus
            | Self::RestartRuntime { .. }
            | Self::RegisterRuntime
            | Self::UpdateRuntimeDefinition { .. }
            | Self::StartRuntime
            | Self::Validate { .. }
            | Self::DeregisterRuntime
            | Self::RemoveManagedComponent { .. }
            | Self::RetainUserData
            | Self::MonitorNatsServer { .. } => None,
        }
    }
}

impl fmt::Display for SetupOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ObservePlatform => formatter.write_str("observe alpha platform support"),
            Self::ConfirmConversion { component } => {
                write!(formatter, "confirm explicit {component} conversion")
            }
            Self::InstallComponent { component: Component::Insula } => formatter.write_str(
                "install insula — file/API providers; cookies only from vault deposits on every OS, never browser stores",
            ),
            Self::InstallComponent { component: Component::Synapse } => formatter.write_str(
                "install synapse — healthy immediately with an empty catalog; inference remains typed-refused until model.load arrives",
            ),
            Self::InstallComponent { component } => write!(formatter, "install {}", component.plan_name()),
            Self::CheckProgramFiles { component } => {
                write!(formatter, "check {} program files", component.repair_name())
            }
            Self::RepairProgramFiles { component, version, .. } => {
                write!(formatter, "put back {} {version} program files", component.repair_name())
            }
            Self::ConfigureComponent { component } => write!(formatter, "configure {component}"),
            Self::BootstrapClaustrum {
                key_path: Some(key_path),
                ..
            } => write!(
                formatter,
                "bootstrap claustrum with ck auth bootstrap --key-path {}",
                key_path.display()
            ),
            Self::BootstrapClaustrum { key_path: None, .. } => {
                formatter.write_str("bootstrap claustrum with ck auth bootstrap")
            }
            Self::GrantMessageKeys => formatter.write_str(super::message_plane::GRANT_STEP),
            Self::ConfigureMessageBus => formatter.write_str("message bus: checked after the vault is live"),
            Self::WriteModuleSettings { path, .. } => write!(formatter, "write {}", path.display()),
            Self::EnsureBrocaKey { observation, .. } => write!(formatter, "ensure Broca deployment key: {observation}"),
            Self::GrantComponentVault { component: Component::Prefrontal } => {
                write!(formatter, "ensure prefrontal vault grants and their keys")
            }
            Self::GrantComponentVault { component } => write!(formatter, "ensure {component} vault grants"),
            Self::RegisterCerebellumNativeHost => formatter.write_str("ensure Chrome native messaging with ck-cerebellum-native-host --register"),
            Self::EnsureCerebellumExtension { path, .. } => write!(formatter, "extract Chrome extension to {}; load that folder in chrome://extensions with Developer mode on{}", path.display(), super::apply::mac_permissions(cfg!(target_os = "macos"))),
            Self::EnsurePlexusCatalog { path, .. } => write!(formatter, "verify and replace the Plexus catalog at {}", path.display()),
            Self::ConfigureMessageHub => formatter.write_str(super::message_plane::HUB_STEP),
            Self::AdoptRunningCk { path } => {
                write!(formatter, "adopt running ck binary at {}", path.display())
            }
            Self::LinkCkni { link, .. } => {
                write!(
                    formatter,
                    "{} at {}",
                    super::ckni::Mechanism::CURRENT.plan_verb(),
                    link.display()
                )
            }
            Self::RescanComponent { component } => {
                write!(formatter, "rescan {component} module entry")
            }
            Self::EnableComponent { component } => write!(formatter, "enable {component} module"),
            Self::RestartRuntime { sections } => write!(
                formatter,
                "restart the service: config sections changed that rescan cannot apply: {}",
                sections.join(", ")
            ),
            Self::RegisterRuntime => formatter.write_str("register the per-user service runtime"),
            Self::UpdateRuntimeDefinition { restart } => {
                formatter.write_str(
                    "update the service definition (includes restart after a crash)",
                )?;
                if *restart {
                    formatter
                        .write_str("; reload LaunchAgent: restarts the service and every module")?;
                } else {
                    formatter.write_str("; update in place without stopping the running service")?;
                }
                Ok(())
            }
            Self::StartRuntime => formatter.write_str("start the per-user service runtime"),
            Self::Validate { instrument } => write!(formatter, "validate with {instrument}"),
            Self::DeregisterRuntime => {
                formatter.write_str("deregister the managed per-user runtime")
            }
            Self::RemoveComponent { component } => write!(formatter, "remove {}", super::presentation::part_name(*component)),
            Self::RemoveManagedComponent { component } => {
                write!(
                    formatter,
                    "remove manifest-owned {component} binaries and links"
                )
            }
            Self::RetainUserData => {
                formatter.write_str("retain user configuration and component stores")
            }
            Self::InstallLocalMcp => formatter.write_str(super::local_mcp::STEP),
            Self::MonitorNatsServer { target } => write!(
                formatter,
                "add nats-server's monitoring listener to {}, then its health check",
                target.nats_dir.join("server.conf").display()
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UpgradeTarget {
    pub component: Component,
    pub binary: &'static str,
    pub module_id: Option<&'static str>,
}

impl UpgradeTarget {
    pub const fn label(self) -> &'static str {
        self.binary
    }

    /// Returns the module identifier used by the daemon supervisor, if this target
    /// is supervised as a module. Restart and verification RPCs take this id,
    /// while `label()` names the binary shown to operators.
    pub const fn module_id(self) -> Option<&'static str> {
        self.module_id
    }

    pub fn is_daemon(self) -> bool {
        self.component == Component::Core && self.binary == "ck-subc"
    }

    pub fn is_self_replacing(self) -> bool {
        self.component == Component::Core && self.binary == "ck"
    }

    pub(super) fn is_plexus_admin(self) -> bool {
        self.component == Component::Plexus && self.binary == "ck-plexus-admin"
    }

    /// One of the programs that run local MCP servers. They are upgraded as a
    /// pair of their own, apart from the other programs of Service Connections.
    pub(super) fn is_local_mcp(self) -> bool {
        super::local_mcp::is_program(self.component, self.binary)
    }

    pub(crate) fn is_plexus_catalog(self) -> bool {
        self.component == Component::Plexus && self.binary == super::plexus_catalog::ASSET
    }

    /// These two existing targets historically accepted their own reported
    /// versions rather than the component release version. Keep that narrow
    /// compatibility rule without extending it to newly discovered binaries.
    pub fn accepts_reported_version(self) -> bool {
        matches!(self.binary, "ck-subc-mcp" | "ck-aft")
    }
}

impl fmt::Display for UpgradeTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

// Version discovery arrives with the release backend; the planner still owns
// the update-available state so ordering never depends on that backend's output.
#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpgradeState {
    NotInstalled,
    FirstPlacement {
        to: String,
    },
    Current,
    UpdateAvailable {
        from: String,
        to: String,
        /// Missing placement digests require one replacement to establish the
        /// future currency proof without treating display versions as authority.
        reason: Option<String>,
    },
}

impl UpgradeState {
    pub(super) fn pending_change(self) -> Option<(String, String, Option<String>)> {
        match self {
            Self::FirstPlacement { to } => {
                Some((String::new(), to, Some("first placement".into())))
            }
            Self::UpdateAvailable { from, to, reason } => Some((from, to, reason)),
            Self::NotInstalled | Self::Current => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpgradeObserved {
    pub platform: PlatformObservation,
    pub roster: Vec<UpgradeTarget>,
    pub targets: BTreeMap<String, UpgradeState>,
    pub releases: BTreeMap<String, ReleaseAvailability>,
    /// Module daemon floors copied from the signed release index.
    pub requires_core: BTreeMap<Component, String>,
    /// Store formats from the signed index, or a refusal for just that module.
    pub stores: BTreeMap<Component, Result<StoreFormats, String>>,
    /// Core version in the signed index, used only when the daemon is upgraded.
    pub available_core_version: Option<String>,
    /// Installed ck-subc release, observed before planning.
    pub installed_core_version: Option<String>,
    /// Each omitted target and the installed program whose version was unknown.
    pub(super) skipped_for_unknown_version: BTreeMap<UpgradeTarget, UpgradeTarget>,
    pub(super) registration_channels_to_add: BTreeSet<UpgradeTarget>,
    pub(super) desktop_repair: bool,
    /// What the person reads when the listed version of the app was refused
    /// before and still can't run on this computer.
    pub app_needs_newer_system: Option<String>,
    pub supervised_modules: BTreeSet<String>,
    pub daemon_unreachable_reason: Option<String>,
}

impl UpgradeObserved {
    pub fn for_roster(roster: Vec<UpgradeTarget>) -> Self {
        let mut targets = BTreeMap::new();
        let mut releases = BTreeMap::new();
        for target in &roster {
            targets.insert(target.label().to_string(), UpgradeState::Current);
            releases.insert(target.label().to_string(), ReleaseAvailability::Available);
        }
        Self {
            platform: PlatformObservation::current(),
            roster,
            targets,
            releases,
            requires_core: BTreeMap::new(),
            stores: BTreeMap::new(),
            available_core_version: None,
            installed_core_version: None,
            skipped_for_unknown_version: BTreeMap::new(),
            registration_channels_to_add: BTreeSet::new(),
            desktop_repair: false,
            app_needs_newer_system: None,
            supervised_modules: BTreeSet::new(),
            daemon_unreachable_reason: None,
        }
    }

    pub fn is_module_supervised(&self, target: UpgradeTarget) -> bool {
        target
            .module_id()
            .is_some_and(|id| self.supervised_modules.contains(id))
    }

    pub fn target_state(&self, target: UpgradeTarget) -> UpgradeState {
        self.targets
            .get(target.label())
            .cloned()
            .unwrap_or(UpgradeState::NotInstalled)
    }

    pub fn release(&self, target: UpgradeTarget) -> ReleaseAvailability {
        self.releases
            .get(target.label())
            .cloned()
            .unwrap_or(ReleaseAvailability::Available)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpgradeOperation {
    ObservePlatform,
    ConfigureMessageHub {
        target: UpgradeTarget,
    },
    AddRegistrationChannel {
        target: UpgradeTarget,
    },
    RepairDesktop {
        target: UpgradeTarget,
    },
    GrantMessageKeys {
        target: UpgradeTarget,
    },
    ConfigureMessageBus {
        target: UpgradeTarget,
    },
    DownloadAndVerify {
        target: UpgradeTarget,
    },
    CreateRollbackCopy {
        target: UpgradeTarget,
    },
    StopModule {
        target: UpgradeTarget,
    },
    ReplaceDestination {
        target: UpgradeTarget,
    },
    WarmExecute {
        target: UpgradeTarget,
    },
    RefreshPlexusCatalog {
        target: UpgradeTarget,
    },
    InitiateModuleRestart {
        target: UpgradeTarget,
    },
    StartModule {
        target: UpgradeTarget,
    },
    PollModuleRestartCompletion {
        target: UpgradeTarget,
    },
    RestartDaemonViaServiceManager {
        target: UpgradeTarget,
    },
    PollDaemonServiceReady {
        target: UpgradeTarget,
    },
    PostVerify {
        target: UpgradeTarget,
    },
    /// Replace the adapter and launcher for local MCP servers together. The
    /// target is the adapter.
    InstallLocalMcp {
        target: UpgradeTarget,
    },
    /// Download and verify a new version of the desktop app and keep it until
    /// the app is closed. The app's own files don't change.
    KeepApp {
        target: UpgradeTarget,
    },
}

impl UpgradeOperation {
    pub(super) const fn target(&self) -> Option<UpgradeTarget> {
        match self {
            Self::ObservePlatform => None,
            Self::ConfigureMessageHub { target }
            | Self::AddRegistrationChannel { target }
            | Self::RepairDesktop { target }
            | Self::GrantMessageKeys { target }
            | Self::ConfigureMessageBus { target }
            | Self::DownloadAndVerify { target }
            | Self::CreateRollbackCopy { target }
            | Self::StopModule { target }
            | Self::ReplaceDestination { target }
            | Self::WarmExecute { target }
            | Self::RefreshPlexusCatalog { target }
            | Self::InitiateModuleRestart { target }
            | Self::StartModule { target }
            | Self::PollModuleRestartCompletion { target }
            | Self::RestartDaemonViaServiceManager { target }
            | Self::PollDaemonServiceReady { target }
            | Self::PostVerify { target }
            | Self::InstallLocalMcp { target }
            | Self::KeepApp { target } => Some(*target),
        }
    }

    pub const fn mutates(&self) -> bool {
        !matches!(self, Self::ObservePlatform)
    }
}

impl fmt::Display for UpgradeOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ObservePlatform => formatter.write_str("observe alpha platform support"),
            Self::ConfigureMessageHub { .. } => formatter.write_str(super::message_plane::HUB_STEP),
            Self::AddRegistrationChannel { target } => write!(
                formatter,
                "let only the program that CortexKit starts register as {}",
                target.module_id().unwrap_or(target.label())
            ),
            Self::RepairDesktop { .. } => {
                formatter.write_str("repair Alfonso's launcher and signed index")
            }
            Self::GrantMessageKeys { .. } => formatter.write_str(super::message_plane::GRANT_STEP),
            Self::ConfigureMessageBus { .. } => {
                formatter.write_str("message bus: checked after the vault is live")
            }
            Self::DownloadAndVerify { target } => {
                write!(
                    formatter,
                    "download and verify {target} archive and sidecar"
                )
            }
            Self::CreateRollbackCopy { target } => {
                write!(formatter, "create {target} rollback copy")
            }
            Self::StopModule { target } => write!(
                formatter,
                "if enabled, stop {target} and wait for it to exit"
            ),
            Self::ReplaceDestination { target } => {
                write!(formatter, "replace {target} destination")
            }
            Self::WarmExecute { target } => write!(formatter, "warm-execute {target} destination"),
            Self::RefreshPlexusCatalog { .. } => {
                formatter.write_str("download, verify and replace the Plexus catalog")
            }
            Self::InitiateModuleRestart { target } => {
                write!(formatter, "initiate supervised restart for {target}")
            }
            Self::StartModule { target } => write!(
                formatter,
                "start {target} if it was stopped for the upgrade"
            ),
            Self::PollModuleRestartCompletion { target } => {
                write!(formatter, "poll supervised restart completion for {target}")
            }
            Self::RestartDaemonViaServiceManager { target } => {
                write!(
                    formatter,
                    "restart {target} through the platform service manager"
                )
            }
            Self::PollDaemonServiceReady { target } => {
                write!(formatter, "poll {target} service-manager completion")
            }
            Self::PostVerify { target } => write!(formatter, "post-verify {target}"),
            Self::InstallLocalMcp { .. } => formatter.write_str(super::local_mcp::STEP),
            Self::KeepApp { .. } => formatter
                .write_str("download and verify Alfonso and install it as soon as it is closed"),
        }
    }
}

/// One spelling for "this binary moves to that release". With a known
/// installed version: `ck-subc 0.17.33 → 0.17.34`. Without one — the binary
/// prints its own crate version, so the release axis has no `from` — the
/// release is named alone: `ck-subc-mcp → release 0.17.34`.
pub fn version_transition(target: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        format!("{target} → release {to}")
    } else {
        format!("{target} {from} → {to}")
    }
}

#[cfg(test)]
mod tests {
    use super::{Component, CoreVersion};

    /// A built-in name is a fallback that can go once a module declares its own.
    /// What an update does with an installed component must not depend on it.
    #[test]
    fn which_components_count_as_installed_by_their_module_program() {
        let by_every_program: Vec<_> = Component::ALL
            .into_iter()
            .filter(|component| !component.is_installed_by_module_program())
            .map(Component::label)
            .collect();
        assert_eq!(
            by_every_program,
            [
                "core",
                "aft",
                "mc",
                "insula",
                "claustrum",
                "account",
                "synapse",
                "alfonso-desktop"
            ]
        );
        for component in Component::ALL {
            assert!(
                !component.is_installed_by_module_program()
                    || crate::setup::components::module_program(component).is_some(),
                "{component} has no module program that could show it"
            );
        }
    }

    #[test]
    fn core_display_is_cortexkit_without_changing_its_release_label() {
        assert_eq!(Component::Core.to_string(), "CortexKit");
        assert_eq!(Component::Core.label(), "core");
    }

    #[test]
    fn module_name_prefers_the_declared_name_then_the_built_in_one_then_the_id() {
        assert_eq!(
            Component::module_name(Some("Example Vault"), "claustrum"),
            "Example Vault"
        );
        assert_eq!(
            Component::module_name(None, "claustrum"),
            "Credential Vault"
        );
        assert_eq!(
            Component::module_name(Some("  "), "claustrum"),
            "Credential Vault"
        );
        assert_eq!(Component::module_name(Some("Sample"), "sample"), "Sample");
        assert_eq!(Component::module_name(None, "sample"), "sample");
    }

    #[test]
    fn every_component_has_a_name_for_people() {
        use super::Component;
        for component in Component::ALL {
            let name = component.display_name().unwrap_or(component.label());
            assert_ne!(name, component.label());
        }
    }

    #[test]
    fn built_in_module_names_match_the_names_modules_are_expected_to_declare() {
        use super::Component;
        for (id, name) in [
            ("aft", "Agent Foundational Toolkit"),
            ("astrocyte", "Spending Tracker"),
            ("basal", "Automations"),
            ("broca", "Model Runner"),
            ("callosum", "Connected Devices"),
            ("cerebellum", "Browser and Computer Use"),
            ("cingulate", "Approvals"),
            ("ckbus", "Message Bus"),
            ("claustrum", "Credential Vault"),
            ("colliculus", "Voice and Media"),
            ("engram", "Backup and Restore"),
            ("entorhinal", "Fonsos and Projects"),
            ("fusiform", "Model Catalog"),
            ("inspect", "Process Inspector"),
            ("insula", "Usage Limits"),
            ("magic-context", "Context and Memory Manager"),
            ("mcp-stdio-adapter", "Local MCP Servers"),
            ("motor", "Remote Builds"),
            ("nats-hub", "Message Bus Hub"),
            ("nats-server", "Message Bus Server"),
            ("occipital", "Chat Views"),
            ("plexus", "Service Connections"),
            ("prefrontal", "Agent Coordination"),
            ("striatum", "AI Model Routing"),
            ("subc-mcp", "MCP Gateway"),
            ("synapse", "Local AI Engine"),
            ("thalamus-harness", "Third-Party Harnesses"),
            ("wernicke", "Chat Bots"),
        ] {
            assert_eq!(Component::module_display_name(id), Some(name), "{id}");
        }
    }

    #[test]
    fn core_version_orders_numeric_triplets_and_rejects_other_spellings() {
        let versions = ["0.17.20", "0.17.34", "0.18.0", "1.0.0"]
            .map(|version| version.parse::<CoreVersion>().expect("numeric triplet"));
        assert!(versions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!("0.17".parse::<CoreVersion>().is_err());
        assert!("v0.17.20".parse::<CoreVersion>().is_err());
    }
}
