//! Compiled operator-app policy. Configuration and caller-provided peer facts
//! cannot enable shortcuts or establish an app's identity.

#[cfg(all(test, target_os = "macos"))]
use crate::peer_identity_lane::CheckPoint;
#[cfg(target_os = "macos")]
use crate::peer_identity_lane::PeerIdentityLane;
#[cfg(any(target_os = "macos", test))]
use crate::peer_identity_lane::{CheckDeadline, PeerIdentityError};
use semver::Version;
#[cfg(target_os = "macos")]
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};
#[cfg(any(target_os = "macos", test))]
use subc_os::local_peer::CapturedPeer;
#[cfg(any(target_os = "macos", test))]
use subc_os::local_peer::ObservedPeer;
use subc_protocol::peer::OperatorApp;
#[cfg(target_os = "macos")]
use tokio::sync::watch;

#[cfg(target_os = "macos")]
pub(crate) mod dev_builds;
#[cfg(target_os = "macos")]
mod seal_verdicts;

#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod checksum_builds;

pub const MACOS_OPERATOR_APP_ENABLED: bool = true;
/// On Windows and Linux only an app that the daemon opened itself is recognised.
pub const WINDOWS_OPERATOR_APP_ENABLED: bool = true;
pub const LINUX_OPERATOR_APP_ENABLED: bool = true;
/// Lets a request from a phone skip "Verify it's you" on this computer.
pub const PHONE_OPERATOR_ENABLED: bool = false;
/// Sends changes of settings that wait to the person as a card, through
/// Connected Devices. Saying yes to it needs the check of the device in use.
pub const SETTINGS_CARDS_ENABLED: bool = true;
pub(crate) const EVIDENCE_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);
pub(crate) const BIND_EVIDENCE_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// This floor admits no release at all.
pub const RESERVED_RELEASE_FLOOR: Version = cortexkit_release_index::RESERVED_RELEASE_FLOOR;

/// The oldest Alfonso release this daemon trusts, on every system. The value
/// lives in the release index crate, which Linux setup checks also read.
pub const RELEASE_FLOOR: Version = cortexkit_release_index::RELEASE_FLOOR;

/// What this build recognises, for `ck-subc --build-info`. The release workflow
/// refuses to publish a build that recognises no released Alfonso.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReleaseRecognition {
    /// The oldest accepted version on the system this program is built for.
    /// `None` is the reserved floor, which accepts nothing.
    pub oldest_version: Option<Version>,
    pub macos: bool,
    pub windows: bool,
    pub linux: bool,
}

pub fn release_recognition() -> ReleaseRecognition {
    #[cfg(target_os = "linux")]
    let floor = cortexkit_release_index::linux::linux_release_floor();
    #[cfg(any(target_os = "macos", windows))]
    let floor = effective_release_floor();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let floor = RELEASE_FLOOR;
    ReleaseRecognition {
        oldest_version: (floor != RESERVED_RELEASE_FLOOR).then_some(floor),
        macos: MACOS_OPERATOR_APP_ENABLED,
        windows: WINDOWS_OPERATOR_APP_ENABLED,
        linux: LINUX_OPERATOR_APP_ENABLED,
    }
}

#[cfg(any(target_os = "macos", windows, test, feature = "dev-desktop-approval"))]
pub(crate) fn effective_release_floor() -> Version {
    #[cfg(feature = "dev-desktop-approval")]
    {
        option_env!("SUBC_DEV_OPERATOR_APP_FLOOR")
            .and_then(|floor| Version::parse(floor).ok())
            .unwrap_or(RELEASE_FLOOR)
    }
    #[cfg(not(feature = "dev-desktop-approval"))]
    {
        RELEASE_FLOOR
    }
}

#[cfg(feature = "dev-desktop-approval")]
pub(crate) fn development_floor_diagnostic() -> Option<String> {
    option_env!("SUBC_DEV_OPERATOR_APP_FLOOR")
        .map(|_| format!("SUBC_DEV_OPERATOR_APP_FLOOR={}", effective_release_floor()))
}

/// Hardened runtime is checked separately in the native verifier because it is
/// a signed CodeDirectory flag, not a code-requirement language predicate.
pub const MACOS_REQUIREMENT: &str = concat!(
    "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists ",
    "and certificate leaf[field.1.2.840.113635.100.6.1.13] exists ",
    "and certificate leaf[subject.OU] = \"5R5846NBPW\" ",
    "and identifier \"io.cortexkit.alfonso.desktop\" ",
    "and entitlement[\"com.apple.security.get-task-allow\"] absent ",
    "and entitlement[\"com.apple.security.cs.disable-library-validation\"] absent ",
    "and entitlement[\"com.apple.security.cs.allow-dyld-environment-variables\"] absent"
);

#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct CompiledApp {
    pub id: Option<&'static str>,
    pub macos_bundle_id: &'static str,
    pub macos_executable: &'static str,
    pub macos_bundle: &'static str,
    pub windows_executable: &'static str,
    pub linux_executable: &'static str,
    pub windows_path: Option<&'static str>,
    pub linux_path: Option<&'static str>,
    pub linux_release_index_identity: Option<&'static str>,
}

pub const COMPILED_APP: CompiledApp = CompiledApp {
    id: Some("alfonso-desktop"),
    macos_bundle_id: "io.cortexkit.alfonso.desktop",
    macos_executable: "Alfonso",
    macos_bundle: "Alfonso.app",
    windows_executable: "Alfonso.exe",
    linux_executable: "alfonso-desktop",
    windows_path: None,
    linux_path: None,
    linux_release_index_identity: Some("alfonso-desktop"),
};

pub fn meets_release_floor(version: Option<&str>, floor: &Version) -> bool {
    cortexkit_release_index::meets_release_floor(version, floor)
}

/// Checks an installed Alfonso bundle that isn't running, with the rule a
/// connected Alfonso must meet: signature, team, identifier and release floor.
#[cfg(target_os = "macos")]
pub fn check_installed_release(bundle: &std::path::Path) -> Result<(), String> {
    check_installed_bundle(bundle, MACOS_REQUIREMENT, &effective_release_floor())
}

/// [`check_installed_release`] with another rule, for a bundle signed by a test.
#[cfg(target_os = "macos")]
pub fn check_installed_bundle(
    bundle: &std::path::Path,
    requirement: &str,
    floor: &Version,
) -> Result<(), String> {
    let code = subc_os::local_peer::check_app_bundle(bundle, requirement)
        .map_err(subc_os::local_peer::AppBundleError::message)?;
    if !meets_release_floor(code.short_version.as_deref(), floor) {
        return Err("this version is below the lowest one the service trusts".into());
    }
    Ok(())
}

/// The platform an `app.open` decision runs for. macOS never launches through
/// the daemon; any other platform without a launcher falls back the same way.
///
/// Every variant is constructed: one per build in `AppOpenPlatform::current`,
/// and the rest in tests, which drive every platform on every host. (Check
/// builds without test code would otherwise call the idle variants dead.)
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppOpenPlatform {
    MacOS,
    Windows,
    Linux,
    Other,
}

impl AppOpenPlatform {
    pub fn current() -> Self {
        #[cfg(target_os = "macos")]
        return Self::MacOS;
        #[cfg(windows)]
        return Self::Windows;
        #[cfg(target_os = "linux")]
        return Self::Linux;
        #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
        return Self::Other;
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OperatorAppStamp {
    pub app: OperatorApp,
    #[cfg(target_os = "macos")]
    peer: CapturedPeer,
    #[cfg(target_os = "macos")]
    macos_rule: MacStampRule,
    generation: std::sync::Arc<StampGeneration>,
    #[cfg(all(test, target_os = "macos"))]
    pub(crate) delivery_fixture: bool,
    /// The launch entry incarnation this stamp matched, present only for
    /// stamps derived from a live Windows or Linux launch entry. macOS stamps carry
    /// `None` and check the captured audit token instead.
    pub(crate) launch_incarnation: Option<u64>,
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) test_launch: bool,
    #[cfg(target_os = "linux")]
    linux_launch: bool,
}

#[derive(Debug, Default)]
struct StampGeneration {
    #[cfg(target_os = "macos")]
    flight: Mutex<Option<RouteStampCheck>>,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
pub(crate) enum RouteStampFailure {
    LaneBusy,
    Deadline,
    CheckFailed,
    CheckRunning,
}

#[cfg(target_os = "macos")]
impl RouteStampFailure {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::LaneBusy => "lane_busy",
            Self::Deadline => "deadline",
            Self::CheckFailed => "check_failed",
            Self::CheckRunning => "check_running",
        }
    }
}

#[cfg(target_os = "macos")]
impl From<PeerIdentityError> for RouteStampFailure {
    fn from(error: PeerIdentityError) -> Self {
        match error {
            PeerIdentityError::Busy => Self::LaneBusy,
            PeerIdentityError::Deadline => Self::Deadline,
            PeerIdentityError::CheckFailed => Self::CheckFailed,
        }
    }
}

#[cfg(target_os = "macos")]
type RouteStampResult = Result<bool, RouteStampFailure>;

#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
struct RouteStampCheck {
    deadline: CheckDeadline,
    revocation_revision: Option<u64>,
    result: watch::Receiver<Option<RouteStampResult>>,
    running: bool,
}

#[cfg(target_os = "macos")]
struct RouteStampFlight {
    generation: Arc<StampGeneration>,
    result: watch::Receiver<Option<RouteStampResult>>,
}

#[cfg(target_os = "macos")]
impl RouteStampFlight {
    fn start_native(&self) -> Result<NativeStampCheck<'_>, RouteStampFailure> {
        let mut flight = self
            .generation
            .flight
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let current = flight
            .as_mut()
            .filter(|current| current.result.same_channel(&self.result))
            .filter(|current| Instant::now() < current.deadline.current())
            .ok_or(RouteStampFailure::Deadline)?;
        current.running = true;
        Ok(NativeStampCheck(self))
    }

    fn clear(&self, native_finished: bool) {
        let mut flight = self
            .generation
            .flight
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if flight.as_ref().is_some_and(|current| {
            current.result.same_channel(&self.result) && (native_finished || !current.running)
        }) {
            *flight = None;
        }
    }
}

#[cfg(target_os = "macos")]
struct NativeStampCheck<'a>(&'a RouteStampFlight);

#[cfg(target_os = "macos")]
impl Drop for NativeStampCheck<'_> {
    fn drop(&mut self) {
        self.0.clear(true);
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
enum MacStampRule {
    Release {
        requirement: &'static str,
        floor: Version,
    },
    Dev {
        cdhash: [u8; 20],
        opened: dev_builds::ConnectionOpened,
        trusted_builds: std::sync::Arc<dev_builds::TrustedBuilds>,
    },
}

impl OperatorAppStamp {
    pub(crate) fn is_alfonso(&self) -> bool {
        self.app.app == "alfonso-desktop"
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fixture(app: &str, pid: u32) -> Self {
        Self {
            app: OperatorApp::new(app, pid),
            #[cfg(target_os = "macos")]
            peer: ObservedPeer::Unobserved.into(),
            #[cfg(target_os = "macos")]
            macos_rule: MacStampRule::Release {
                requirement: MACOS_REQUIREMENT,
                floor: RELEASE_FLOOR,
            },
            generation: Default::default(),
            #[cfg(all(test, target_os = "macos"))]
            delivery_fixture: false,
            launch_incarnation: None,
            #[cfg(any(windows, target_os = "linux"))]
            test_launch: false,
            #[cfg(target_os = "linux")]
            linux_launch: false,
        }
    }

    /// A stamp for a pipe client whose pid matches a live Windows launch entry.
    #[cfg(windows)]
    pub(crate) fn launch_stamp(app: OperatorApp, launch: crate::app_open::LiveLaunch) -> Self {
        Self {
            app,
            generation: Default::default(),
            launch_incarnation: Some(launch.incarnation),
            test_launch: launch.test_build,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_launch_stamp(
        app: OperatorApp,
        launch: crate::app_open::LiveLaunch,
    ) -> Self {
        Self {
            app,
            generation: Default::default(),
            launch_incarnation: Some(launch.incarnation),
            test_launch: launch.test_build,
            linux_launch: true,
        }
    }

    /// Whether this stamp comes from a look at a live launch. No map keeps such
    /// a stamp, so a later decision has to look again.
    #[cfg(target_os = "linux")]
    pub(crate) fn is_linux_launch(&self) -> bool {
        self.linux_launch
    }

    /// Which platform switch gates delivering this stamp on `route.bind`.
    /// The switch is checked at delivery without dropping connections.
    pub(crate) fn delivery_enabled(&self, policy: &OperatorAppPolicy) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        if self.test_launch {
            return true;
        }
        #[cfg(target_os = "linux")]
        if self.linux_launch {
            return policy.linux_enabled;
        }
        if self.launch_incarnation.is_some() {
            policy.windows_enabled
        } else {
            policy.macos_enabled
        }
    }

    /// A bind-time stamp is not authority: Windows must still name its own live
    /// launch entry, while macOS checks the captured process token again.
    #[cfg(test)]
    pub(crate) async fn revalidate_with_launches(
        &self,
        launches: &crate::app_open::LaunchTable,
    ) -> bool {
        self.revalidate_with_budget(launches, EVIDENCE_BUDGET).await
    }

    /// Validating a macOS app's code signature scans its resources and nested code.
    /// Give desktop settings approvals and operator shortcuts the same time
    /// for that check as route admission.
    pub(crate) async fn revalidate_for_approval(
        &self,
        launches: &crate::app_open::LaunchTable,
    ) -> bool {
        self.revalidate_with_budget(launches, BIND_EVIDENCE_BUDGET)
            .await
    }

    async fn revalidate_with_budget(
        &self,
        launches: &crate::app_open::LaunchTable,
        budget: std::time::Duration,
    ) -> bool {
        if let Some(incarnation) = self.launch_incarnation {
            return launches.is_live_incarnation(&self.app.app, incarnation);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = budget;
        #[cfg(target_os = "macos")]
        return self
            .revalidate_until(Instant::now() + budget)
            .await
            .unwrap_or(false);
        #[cfg(not(target_os = "macos"))]
        false
    }

    /// `None` means the daemon could not finish revalidation, not a negative verdict.
    #[cfg(target_os = "macos")]
    pub(crate) async fn revalidate_until(&self, deadline: Instant) -> Option<bool> {
        if !self.peer.has_audit_token() {
            return Some(false);
        }
        let stamp = self.clone();
        PeerIdentityLane::native()
            .run_until(deadline, move || stamp.check_requirement().ok())
            .await
            .flatten()
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn revalidate(&self) -> bool {
        matches!(self.check_requirement(), Ok(true))
    }

    /// Whether both stamps of one connection stand for the same recognition.
    /// Linux makes a new stamp at every look, so there the launch decides.
    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        #[cfg(target_os = "linux")]
        if self.linux_launch && other.linux_launch {
            return self.app == other.app && self.launch_incarnation == other.launch_incarnation;
        }
        std::sync::Arc::ptr_eq(&self.generation, &other.generation)
    }

    /// Whether this stamp may act as the trusted desktop reviewer for daemon
    /// settings. Only a release build may: a macOS development build or a
    /// Windows or Linux test build carries operator_app at most.
    #[cfg_attr(feature = "dev-desktop-approval", allow(dead_code))]
    pub(crate) fn may_review_config(&self) -> bool {
        #[cfg(target_os = "macos")]
        return !self.is_dev_build();
        #[cfg(any(windows, target_os = "linux"))]
        return !self.test_launch;
        #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
        return true;
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn is_dev_build(&self) -> bool {
        matches!(self.macos_rule, MacStampRule::Dev { .. })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn dev_revocation_revision(&self) -> Option<u64> {
        match &self.macos_rule {
            MacStampRule::Dev { trusted_builds, .. } => Some(trusted_builds.revocation_revision()),
            MacStampRule::Release { .. } => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn with_setup_revision<T>(
        &self,
        revision: Option<u64>,
        publish: impl FnOnce() -> T,
    ) -> Option<T> {
        match (&self.macos_rule, revision) {
            (MacStampRule::Dev { trusted_builds, .. }, Some(revision)) => {
                trusted_builds.with_revocation_revision(revision, publish)
            }
            (MacStampRule::Release { .. }, None) => Some(publish()),
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn dev_hash(&self) -> Option<String> {
        match self.macos_rule {
            MacStampRule::Dev { cdhash, .. } => Some(dev_builds::format_hash(cdhash)),
            MacStampRule::Release { .. } => None,
        }
    }

    /// A previously verified build can lose keychain access. Report that as
    /// unavailable instead of treating the failed read as absence of trust.
    #[cfg(target_os = "macos")]
    pub(crate) fn dev_store_diagnostic(&self) -> Option<subc_control::ConnectionDevBuild> {
        let MacStampRule::Dev {
            cdhash,
            opened,
            trusted_builds,
        } = &self.macos_rule
        else {
            return None;
        };
        let cdhash = dev_builds::format_hash(*cdhash);
        match trusted_builds.was_trusted_at(&cdhash, *opened) {
            Err(reason) => Some(subc_control::ConnectionDevBuild::Unavailable {
                reason: reason.into(),
            }),
            Ok(false) => Some(subc_control::ConnectionDevBuild::Untrusted { cdhash }),
            Ok(true) => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn revalidate_route(
        &self,
        policy: &OperatorAppPolicy,
        waiter_deadline: Instant,
    ) -> RouteStampResult {
        if !self.peer.has_audit_token() {
            return Err(RouteStampFailure::CheckFailed);
        }
        let stamp = self.clone();
        #[cfg(test)]
        let lane = policy.test_lane.clone();
        self.share_route_check(policy, waiter_deadline, move || {
            #[cfg(test)]
            if let Some(lane) = &lane {
                lane.probe_check(CheckPoint::RevalidationStarted);
            }
            let result = stamp.check_requirement();
            #[cfg(test)]
            if let Some(lane) = &lane {
                lane.probe_check(CheckPoint::RevalidationChecked);
            }
            result
        })
        .await
    }

    #[cfg(target_os = "macos")]
    async fn share_route_check(
        &self,
        policy: &OperatorAppPolicy,
        waiter_deadline: Instant,
        work: impl FnOnce() -> RouteStampResult + Send + 'static,
    ) -> RouteStampResult {
        let revocation_revision = self.dev_revocation_revision();
        let mut check = {
            let mut flight = self
                .generation
                .flight
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            if now >= waiter_deadline {
                return Err(RouteStampFailure::Deadline);
            }
            if let Some(active) = flight
                .as_ref()
                .filter(|active| now < active.deadline.current())
            {
                // A bind starting after a revocation must not reuse a check
                // that already read the old trust list.
                if active.revocation_revision != revocation_revision {
                    return Ok(false);
                }
                if !active.deadline.join(waiter_deadline) {
                    return Err(RouteStampFailure::Deadline);
                }
                active.clone()
            } else {
                if flight.as_ref().is_some_and(|expired| expired.running) {
                    return Err(RouteStampFailure::CheckRunning);
                }
                let deadline = CheckDeadline::shared(waiter_deadline, now + BIND_EVIDENCE_BUDGET);
                let (publish, result) = watch::channel(None);
                let check = RouteStampCheck {
                    deadline: deadline.clone(),
                    revocation_revision,
                    result,
                    running: false,
                };
                *flight = Some(check.clone());
                let flight = Arc::new(RouteStampFlight {
                    generation: self.generation.clone(),
                    result: check.result.clone(),
                });
                let policy = policy.clone();
                // Let the check outlive any one bind. Once native work starts,
                // only its return can release the slot, even past the deadline.
                tokio::spawn(async move {
                    let native = flight.clone();
                    let result = policy
                        .peer_identity_lane()
                        .run_check(deadline, Admission::Wait, move || {
                            let _running = native.start_native()?;
                            work()
                        })
                        .await
                        .map_err(RouteStampFailure::from)
                        .and_then(|result| result);
                    flight.clear(false);
                    publish.send_replace(Some(result));
                });
                check
            }
        };
        let deadline = waiter_deadline.min(check.deadline.current());
        let result =
            tokio::time::timeout_at(deadline.into(), check.result.wait_for(Option::is_some))
                .await
                .map_err(|_| RouteStampFailure::Deadline)?
                .map_err(|_| RouteStampFailure::CheckFailed)?;
        if Instant::now() >= deadline {
            return Err(RouteStampFailure::Deadline);
        }
        if self.dev_revocation_revision() != revocation_revision {
            return Ok(false);
        }
        result.expect("only a completed check wakes the waiter")
    }

    #[cfg(target_os = "macos")]
    fn check_requirement(&self) -> RouteStampResult {
        self.check_requirement_with(seal_verdicts::SealVerdictCache::shared())
    }

    /// Check the live process and, unless `cache` holds a verdict for its
    /// unchanged bundle under the same rule, the bundle's seal on disk.
    #[cfg(target_os = "macos")]
    fn check_requirement_with(&self, cache: &seal_verdicts::SealVerdictCache) -> RouteStampResult {
        use subc_os::local_peer::AppBundleError::VerifierUnavailable;
        match self.macos_rule {
            MacStampRule::Release {
                requirement,
                ref floor,
            } => {
                let mut verdicts = cache.lookup(seal_verdicts::SealRule::Release {
                    requirement,
                    floor: floor.clone(),
                });
                match self
                    .peer
                    .check_sealed_app_reusing(requirement, &mut verdicts)
                {
                    Ok(code) => Ok(meets_release_floor(code.short_version.as_deref(), floor)),
                    Err(VerifierUnavailable) => Err(RouteStampFailure::CheckFailed),
                    Err(_) => Ok(false),
                }
            }
            MacStampRule::Dev {
                cdhash,
                opened,
                ref trusted_builds,
            } => {
                let mut verdicts = cache.lookup(seal_verdicts::dev_rule(trusted_builds));
                match self
                    .peer
                    .check_dev_app_reusing(dev_builds::IDENTIFIER, &mut verdicts)
                {
                    Some(Err(VerifierUnavailable)) => Err(RouteStampFailure::CheckFailed),
                    Some(Ok(code)) if code.cdhash == cdhash => trusted_builds
                        .was_trusted_at(&dev_builds::format_hash(cdhash), opened)
                        .map_err(|_| RouteStampFailure::CheckFailed),
                    _ => Ok(false),
                }
            }
        }
    }
}

/// Where setup keeps Alfonso on Windows.
#[cfg(windows)]
fn installed_windows_app() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .filter(|local| local.is_absolute())
        .map(|local| {
            local
                .join("Programs")
                .join("Alfonso")
                .join(COMPILED_APP.windows_executable)
        })
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
pub(crate) struct RecognitionEvidence {
    pub stamp: Option<(OperatorAppStamp, ObservedPeer)>,
    pub dev_build: Option<subc_control::ConnectionDevBuild>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Immediate,
    Wait,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
enum RecognitionPhase {
    #[default]
    Queued,
    Running,
    Returned(Instant),
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
pub(crate) struct RecognitionProgress {
    phase: Mutex<RecognitionPhase>,
}

#[cfg(target_os = "macos")]
impl RecognitionProgress {
    fn start(&self, deadline: &CheckDeadline) -> Option<RunningRecognition<'_>> {
        let mut phase = self.phase.lock().unwrap_or_else(|p| p.into_inner());
        if Instant::now() >= deadline.current() {
            return None;
        }
        *phase = RecognitionPhase::Running;
        Some(RunningRecognition(self))
    }

    pub(crate) fn is_running(&self) -> bool {
        matches!(
            *self.phase.lock().unwrap_or_else(|p| p.into_inner()),
            RecognitionPhase::Running
        )
    }

    pub(crate) fn returned_after(&self, arrived: Instant) -> bool {
        matches!(*self.phase.lock().unwrap_or_else(|p| p.into_inner()), RecognitionPhase::Returned(at) if arrived <= at)
    }

    #[cfg(test)]
    pub(crate) fn complete_for_test(&self, deadline: Instant) {
        drop(
            self.start(&CheckDeadline::Fixed(deadline))
                .expect("staged check must finish before its deadline"),
        );
    }
}

#[cfg(target_os = "macos")]
struct RunningRecognition<'a>(&'a RecognitionProgress);

#[cfg(target_os = "macos")]
impl Drop for RunningRecognition<'_> {
    fn drop(&mut self) {
        let returned = Instant::now();
        *self.0.phase.lock().unwrap_or_else(|p| p.into_inner()) =
            RecognitionPhase::Returned(returned);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct OperatorAppPolicy {
    pub macos_enabled: bool,
    pub windows_enabled: bool,
    pub linux_enabled: bool,
    pub phone_enabled: bool,
    pub settings_cards: bool,
    app: CompiledApp,
    #[cfg(target_os = "macos")]
    requirement: &'static str,
    #[cfg(target_os = "macos")]
    pub(crate) trusted_builds: std::sync::Arc<dev_builds::TrustedBuilds>,
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) checksum_builds: std::sync::Arc<checksum_builds::ChecksumBuilds>,
    #[cfg(any(target_os = "macos", windows, test))]
    floor: Version,
    #[cfg(all(test, target_os = "macos"))]
    requirement_checks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pub(crate) test_lane: Option<std::sync::Arc<crate::peer_identity_lane::PeerIdentityLane>>,
    /// Where the installed app lives, resolved from the person's folders when
    /// the daemon starts.
    pub windows_path: Option<std::path::PathBuf>,
    pub linux_path: Option<std::path::PathBuf>,
    #[cfg(target_os = "linux")]
    pub(crate) linux_release_index_dir: Option<std::path::PathBuf>,
    #[cfg(windows)]
    pub(crate) windows_release_index_dir: Option<std::path::PathBuf>,
    /// The daemon-private folder that holds the copies Windows launches run
    /// from. Each launch copies the verified executable into its own
    /// owner-only subfolder here and starts that copy.
    #[cfg(windows)]
    pub(crate) windows_launch_copies: Option<std::path::PathBuf>,
    /// The highest folder a launch holds against renaming while its copy is
    /// in use: the data home (normally `AppData\Local`) that contains the
    /// copies folder.
    #[cfg(windows)]
    pub(crate) windows_launch_anchor: Option<std::path::PathBuf>,
    #[cfg(target_os = "linux")]
    pub(crate) linux_floor: Version,
    #[cfg(all(target_os = "linux", test))]
    pub(crate) release_index_test_key: Option<[u8; 32]>,
    #[cfg(all(target_os = "linux", test))]
    pub(crate) linux_test_pause: Option<std::path::PathBuf>,
    /// Whether the Windows spawn sets `CREATE_BREAKAWAY_FROM_JOB`.
    /// Production always breaks away and fails closed when the job forbids
    /// it. Tests can omit the bit where the job running them forbids it: a
    /// test handler creates no module job, so a plain spawn is already
    /// outside one. Read only by the Windows launcher.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub windows_breakaway: bool,
    /// Tests force the direct-spawn path so a Linux launch test never depends
    /// on the build machine running a user manager. Production always prefers
    /// a transient scope when one is available. Only the Linux launcher reads
    /// it, so other platforms silence the idle field.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub linux_force_direct: bool,
}

impl Default for OperatorAppPolicy {
    fn default() -> Self {
        #[cfg(target_os = "linux")]
        let paths = cortexkit_release_index::linux::LinuxPaths::from_env().ok();
        // A test can run in a job that forbids breaking away.
        #[cfg(all(windows, feature = "test-support"))]
        let windows_breakaway = std::env::var_os("SUBC_TEST_WINDOWS_APP_KEEP_JOB").is_none();
        #[cfg(not(all(windows, feature = "test-support")))]
        let windows_breakaway = true;
        Self {
            macos_enabled: MACOS_OPERATOR_APP_ENABLED,
            windows_enabled: WINDOWS_OPERATOR_APP_ENABLED,
            linux_enabled: LINUX_OPERATOR_APP_ENABLED,
            phone_enabled: PHONE_OPERATOR_ENABLED,
            settings_cards: SETTINGS_CARDS_ENABLED,
            app: COMPILED_APP,
            #[cfg(target_os = "macos")]
            requirement: MACOS_REQUIREMENT,
            #[cfg(target_os = "macos")]
            trusted_builds: Default::default(),
            #[cfg(any(windows, target_os = "linux"))]
            checksum_builds: Default::default(),
            #[cfg(any(target_os = "macos", windows, test))]
            floor: effective_release_floor(),
            #[cfg(all(test, target_os = "macos"))]
            requirement_checks: Default::default(),
            #[cfg(test)]
            test_lane: None,
            #[cfg(windows)]
            windows_path: installed_windows_app(),
            #[cfg(not(windows))]
            windows_path: COMPILED_APP.windows_path.map(std::path::PathBuf::from),
            #[cfg(target_os = "linux")]
            linux_path: paths.as_ref().map(|paths| paths.app_install_path()),
            #[cfg(not(target_os = "linux"))]
            linux_path: COMPILED_APP.linux_path.map(std::path::PathBuf::from),
            #[cfg(target_os = "linux")]
            linux_release_index_dir: paths.map(|paths| paths.release_index_dir()),
            #[cfg(windows)]
            windows_release_index_dir: crate::program_origin::unstamped::release_index_root()
                .filter(|root| root.is_absolute()),
            #[cfg(windows)]
            windows_launch_copies: {
                let home = crate::daemon_config::default_data_home();
                home.is_absolute()
                    .then(|| home.join("cortexkit/app-launch"))
            },
            #[cfg(windows)]
            windows_launch_anchor: {
                let home = crate::daemon_config::default_data_home();
                home.is_absolute().then_some(home)
            },
            #[cfg(target_os = "linux")]
            linux_floor: cortexkit_release_index::linux::linux_release_floor(),
            #[cfg(all(target_os = "linux", test))]
            release_index_test_key: None,
            #[cfg(all(target_os = "linux", test))]
            linux_test_pause: None,
            windows_breakaway,
            linux_force_direct: false,
        }
    }
}

impl OperatorAppPolicy {
    /// The cross-platform app id this policy launches and stamps.
    /// With the platform switch on, a `None` id answers
    /// `app_unknown` on Windows and Linux; with every switch off, the daemon
    /// answers `app_open_disabled` first. macOS answers `app_open_not_used`
    /// before reaching it.
    pub(crate) fn app_id(&self) -> Option<&'static str> {
        self.app.id
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn release_index_identity(&self) -> Option<&'static str> {
        self.app.linux_release_index_identity
    }

    #[cfg(windows)]
    pub(crate) fn release_floor(&self) -> &Version {
        &self.floor
    }

    pub(crate) fn installed_path(&self, platform: AppOpenPlatform) -> Option<std::path::PathBuf> {
        match platform {
            AppOpenPlatform::Windows => self.windows_path.clone(),
            AppOpenPlatform::Linux => self.linux_path.clone(),
            AppOpenPlatform::MacOS | AppOpenPlatform::Other => None,
        }
    }

    pub(crate) fn switch_enabled(&self, platform: AppOpenPlatform) -> bool {
        match platform {
            AppOpenPlatform::MacOS => self.macos_enabled,
            AppOpenPlatform::Windows => self.windows_enabled,
            AppOpenPlatform::Linux => self.linux_enabled,
            AppOpenPlatform::Other => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn stamp(&self, peer: CapturedPeer) -> Option<OperatorAppStamp> {
        #[cfg(target_os = "macos")]
        if !self.macos_enabled {
            return None;
        }
        #[cfg(target_os = "macos")]
        return self.config_identity(peer);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = peer;
            None
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn config_identity(&self, peer: CapturedPeer) -> Option<OperatorAppStamp> {
        self.config_identity_with(peer, seal_verdicts::SealVerdictCache::shared())
    }

    #[cfg(target_os = "macos")]
    fn config_identity_with(
        &self,
        peer: CapturedPeer,
        cache: &seal_verdicts::SealVerdictCache,
    ) -> Option<OperatorAppStamp> {
        if self.floor == RESERVED_RELEASE_FLOOR {
            return None;
        }
        let app = self.app.id?;
        let ObservedPeer::Observed(observation) = peer.observation() else {
            return None;
        };
        let pid = observation.pid;
        #[cfg(test)]
        self.requirement_checks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut verdicts = cache.lookup(seal_verdicts::SealRule::Release {
            requirement: self.requirement,
            floor: self.floor.clone(),
        });
        let code = peer
            .check_sealed_app_reusing(self.requirement, &mut verdicts)
            .ok()?;
        if !meets_release_floor(code.short_version.as_deref(), &self.floor) {
            return None;
        }
        Some(OperatorAppStamp {
            app: OperatorApp::new(app, pid),
            peer,
            macos_rule: MacStampRule::Release {
                requirement: self.requirement,
                floor: self.floor.clone(),
            },
            generation: Default::default(),
            #[cfg(test)]
            delivery_fixture: false,
            launch_incarnation: None,
        })
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn may_recognize(&self, peer: &CapturedPeer) -> bool {
        #[cfg(test)]
        if self.test_lane.is_some() {
            return true;
        }
        (self.macos_enabled || self.floor != RESERVED_RELEASE_FLOOR)
            && self.app.id.is_some()
            && peer.has_audit_token()
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn uses_test_release_identity(&self) -> bool {
        self.requirement != MACOS_REQUIREMENT
    }

    #[cfg(target_os = "macos")]
    fn recognize_code(
        &self,
        peer: CapturedPeer,
        opened: dev_builds::ConnectionOpened,
    ) -> Option<RecognitionEvidence> {
        self.recognize_code_with(peer, opened, seal_verdicts::SealVerdictCache::shared())
    }

    /// The first look at a connection. Alfonso opens several at its start, and
    /// each one is looked at. With a full check of the app's files for each,
    /// the looks wait for each other for longer than a route bind waits.
    #[cfg(target_os = "macos")]
    fn recognize_code_with(
        &self,
        peer: CapturedPeer,
        opened: dev_builds::ConnectionOpened,
        cache: &seal_verdicts::SealVerdictCache,
    ) -> Option<RecognitionEvidence> {
        use subc_control::ConnectionDevBuild;

        if let Some(stamp) = self.config_identity_with(peer.clone(), cache) {
            return Some(RecognitionEvidence {
                stamp: Some((stamp, peer.observe_code())),
                dev_build: None,
            });
        }
        if !self.macos_enabled {
            return None;
        }
        let app = self.app.id?;
        let ObservedPeer::Observed(observation) = peer.observation() else {
            return None;
        };
        let mut verdicts = cache.lookup(seal_verdicts::dev_rule(&self.trusted_builds));
        let checked = peer.check_dev_app_reusing(dev_builds::IDENTIFIER, &mut verdicts)?;
        let dev_build = match checked {
            Err(error) => ConnectionDevBuild::Ineligible {
                reason: error.message(),
            },
            Ok(code) => {
                let cdhash = dev_builds::format_hash(code.cdhash);
                if let Err(reason) = dev_builds::version(&code) {
                    ConnectionDevBuild::Ineligible {
                        reason: reason.into(),
                    }
                } else {
                    match self.trusted_builds.was_trusted_at(&cdhash, opened) {
                        Err(reason) => ConnectionDevBuild::Unavailable {
                            reason: reason.into(),
                        },
                        Ok(false) => ConnectionDevBuild::Untrusted { cdhash },
                        Ok(true) => {
                            let stamp = OperatorAppStamp {
                                app: OperatorApp::new(app, observation.pid),
                                peer: peer.clone(),
                                macos_rule: MacStampRule::Dev {
                                    cdhash: code.cdhash,
                                    opened,
                                    trusted_builds: self.trusted_builds.clone(),
                                },
                                generation: Default::default(),
                                #[cfg(test)]
                                delivery_fixture: false,
                                launch_incarnation: None,
                            };
                            return Some(RecognitionEvidence {
                                stamp: Some((stamp, peer.observe_code())),
                                dev_build: None,
                            });
                        }
                    }
                }
            }
        };
        Some(RecognitionEvidence {
            stamp: None,
            dev_build: Some(dev_build),
        })
    }

    #[cfg(target_os = "macos")]
    fn peer_identity_lane(&self) -> &PeerIdentityLane {
        #[cfg(test)]
        if let Some(lane) = &self.test_lane {
            return lane;
        }
        PeerIdentityLane::native()
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) async fn recognize(
        &self,
        peer: CapturedPeer,
        deadline: CheckDeadline,
        admission: Admission,
        #[cfg(target_os = "macos")] opened: dev_builds::ConnectionOpened,
        #[cfg(target_os = "macos")] progress: Arc<RecognitionProgress>,
    ) -> Result<Option<RecognitionEvidence>, PeerIdentityError> {
        #[cfg(not(target_os = "macos"))]
        let _ = &peer;
        #[cfg(all(test, not(target_os = "macos")))]
        {
            match &self.test_lane {
                Some(lane) => {
                    lane.run_check(deadline, admission, || Some(RecognitionEvidence::default()))
                        .await
                }
                None => Ok(None),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let policy = self.clone();
            let native_deadline = deadline.clone();
            self.peer_identity_lane()
                .run_check(deadline, admission, move || {
                    #[cfg(test)]
                    if !peer.has_audit_token() {
                        return Some(RecognitionEvidence::default());
                    }
                    let result = {
                        let _running = progress.start(&native_deadline)?;
                        #[cfg(test)]
                        policy
                            .peer_identity_lane()
                            .probe_check(CheckPoint::RecognitionStarted);
                        policy.recognize_code(peer, opened).unwrap_or_default()
                    };
                    #[cfg(test)]
                    policy
                        .peer_identity_lane()
                        .probe_check(CheckPoint::RecognitionReturned);
                    Some(result)
                })
                .await
        }
    }
}

/// Explicit per-handler fixture policy, compiled only for unit tests or builds
/// with the `test-support` feature, and only in effect when a test passes it to
/// a handler. No environment variable or daemon configuration key can select it.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug)]
pub struct TestOperatorAppPolicy {
    pub macos_enabled: bool,
    pub windows_enabled: bool,
    pub linux_enabled: bool,
    pub app: &'static str,
    pub requirement: &'static str,
    pub floor: Version,
    pub windows_path: Option<std::path::PathBuf>,
    pub linux_path: Option<std::path::PathBuf>,
    pub windows_breakaway: bool,
    pub linux_force_direct: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl From<TestOperatorAppPolicy> for OperatorAppPolicy {
    fn from(test: TestOperatorAppPolicy) -> Self {
        Self {
            macos_enabled: test.macos_enabled,
            windows_enabled: test.windows_enabled,
            linux_enabled: test.linux_enabled,
            phone_enabled: PHONE_OPERATOR_ENABLED,
            settings_cards: SETTINGS_CARDS_ENABLED,
            app: CompiledApp {
                id: Some(test.app),
                ..COMPILED_APP
            },
            #[cfg(target_os = "macos")]
            requirement: test.requirement,
            #[cfg(target_os = "macos")]
            trusted_builds: Default::default(),
            #[cfg(any(windows, target_os = "linux"))]
            checksum_builds: std::sync::Arc::new({
                #[cfg(test)]
                {
                    checksum_builds::ChecksumBuilds::memory(Vec::new())
                }
                #[cfg(not(test))]
                {
                    checksum_builds::ChecksumBuilds::new(None)
                }
            }),
            #[cfg(target_os = "linux")]
            linux_floor: test.floor.clone(),
            #[cfg(any(target_os = "macos", windows, test))]
            floor: test.floor,
            #[cfg(all(test, target_os = "macos"))]
            requirement_checks: Default::default(),
            #[cfg(test)]
            test_lane: None,
            windows_path: test.windows_path,
            linux_path: test.linux_path,
            #[cfg(target_os = "linux")]
            linux_release_index_dir: None,
            #[cfg(windows)]
            windows_release_index_dir: None,
            #[cfg(windows)]
            windows_launch_copies: Some(
                std::env::temp_dir()
                    .join(format!("subc-app-launch-{}", std::process::id()))
                    .join("cortexkit/app-launch"),
            ),
            #[cfg(windows)]
            windows_launch_anchor: Some(
                std::env::temp_dir().join(format!("subc-app-launch-{}", std::process::id())),
            ),
            #[cfg(all(target_os = "linux", test))]
            release_index_test_key: None,
            #[cfg(all(target_os = "linux", test))]
            linux_test_pause: None,
            windows_breakaway: test.windows_breakaway,
            linux_force_direct: test.linux_force_direct,
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn add_large_sealed_resource_for_test(
    app: &subc_os::local_peer::fixture::SignedAppFixture,
    identifier: &str,
) {
    // A sparse file needs little disk space, but validating the seal must hash
    // all its bytes, as with a large desktop build.
    std::fs::File::create(app.bundle().join("Contents/Resources/payload"))
        .unwrap()
        .set_len(768 * 1024 * 1024)
        .unwrap();
    let output = subc_os::child_spawn::output(
        std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--options",
                "runtime",
                "--identifier",
                identifier,
            ])
            .arg(app.bundle()),
    )
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
