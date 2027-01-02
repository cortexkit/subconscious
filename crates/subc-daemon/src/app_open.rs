//! `app.open`: start a verified release or an explicitly approved test build.
//!
//! The decision order is fixed and checked top to bottom: `app_open_not_used`
//! on macOS (which never launches through the daemon) and on platforms without
//! a launcher, `app_open_disabled` when release launch is off and no test build is approved,
//! `app_unknown` for an app the compiled table does not name,
//! `already_running` while a launch entry is live, `app_updating` while a new
//! version is being put in place, `app_not_installed` when the installed file
//! is missing, and only then verification and launch.
//!
//! Launch entries live in one table behind one lock. The lock is a leaf: take
//! no other lock while holding it. An entry holds the daemon-generated incarnation id, the launched
//! pid, and the platform liveness handle: a pidfd on Linux, the owned process
//! handle on Windows. Liveness is read from that handle, never by reopening
//! the numeric pid, so a reused pid confers nothing. On Windows the entry is
//! published before the image is resumed, so a child that connects at once
//! is matched. On Linux a pending entry is visible before exec and becomes
//! live only after the exec status pipe confirms the handoff. Entries retire
//! when no longer live. The table is memory-only: a daemon or installed-service
//! restart drops it, and a relaunched daemon never mistakes an older process
//! for its own launch. Connections from such a process are plain `direct`.
//!
//! Starting the app grants nothing by itself: a shortcut still needs a
//! stamped connection. A stamp must still name a live, approved incarnation.
//! `app.open` is not itself a privileged operation. The launch's test-build
//! presence check is independent of the daemon's privileged-operation mode.

use std::path::PathBuf;
#[cfg(any(windows, target_os = "linux", test))]
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, MutexGuard,
    },
};

/// Filesystem paths only exist on platforms with a launcher; the decision and
/// table code below names locations through `PathBuf` alone.
#[cfg(any(windows, target_os = "linux"))]
use std::{path::Path, time::Instant};

#[cfg(any(windows, target_os = "linux"))]
use crate::operator_apps::checksum_builds::{
    Candidate, LaunchAdmission, LaunchPrompt, LaunchVerdict, PromptWork,
};

#[cfg(target_os = "linux")]
use crate::accept_fence::{AcceptFence, FenceNumber};
use crate::{
    control::ControlHandler,
    operator_apps::{AppOpenPlatform, OperatorAppPolicy},
    router::{RouteCtx, RouterError},
    Frame,
};

/// One live-or-recently-live launch slot. At most one entry per app exists.
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) struct LaunchEntry {
    incarnation: u64,
    pid: u32,
    #[cfg(target_os = "linux")]
    fence: Option<FenceNumber>,
    process: LaunchProcess,
    trust: LaunchTrust,
}

/// Release launch and mark delivery use the platform's switches. For a test
/// build, the person's explicit approval is the switch, and remains revocable.
#[cfg(any(windows, target_os = "linux", test))]
enum LaunchTrust {
    Release,
    #[cfg(any(windows, target_os = "linux"))]
    Test(Candidate),
}

#[cfg(any(windows, target_os = "linux", test))]
impl LaunchTrust {
    #[cfg(any(windows, target_os = "linux"))]
    fn is_test(&self) -> bool {
        match self {
            Self::Release => false,
            Self::Test(_) => true,
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn is_current(&self) -> bool {
        match self {
            Self::Release => true,
            Self::Test(candidate) => candidate.approval.is_current(),
        }
    }

    fn allows_mark(&self) -> bool {
        match self {
            Self::Release => true,
            #[cfg(any(windows, target_os = "linux"))]
            Self::Test(candidate) => candidate.approval.allows_mark(),
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn begin_presence(&self, arrived: Instant) -> Option<LaunchPresence> {
        match self {
            Self::Release => None,
            Self::Test(candidate) => {
                let (answer, work) = candidate.approval.begin(arrived)?;
                Some(LaunchPresence {
                    answer,
                    work: work.map(|work| (candidate.clone(), work)),
                })
            }
        }
    }
}

#[cfg(any(windows, target_os = "linux", test))]
enum LaunchProcess {
    #[cfg(any(windows, test))]
    Platform {
        start_time: Option<u64>,
        process: subc_os::Process,
        child: Option<std::process::Child>,
    },
    #[cfg(target_os = "linux")]
    Linux {
        child: subc_os::linux_app_child::AppChild,
        outcome: tokio::sync::watch::Sender<LinuxLaunchPhase>,
    },
}

#[cfg(any(windows, target_os = "linux", test))]
enum LaunchSlot {
    Live(LaunchEntry),
    #[cfg(target_os = "linux")]
    Pending {
        pid: Option<u32>,
        outcome: tokio::sync::watch::Sender<LinuxLaunchPhase>,
        admission: LaunchAdmission,
    },
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinuxLaunchPhase {
    Pending,
    Live(LiveLaunch),
    Failed,
}

#[cfg(any(windows, target_os = "linux", test))]
impl LaunchEntry {
    /// Whether the retained handle still reports this exact process alive.
    /// The stored start time must match the current observation, so a pid the
    /// kernel has since handed to another process reads as dead even on
    /// platforms whose handle cannot pin the incarnation by itself.
    fn is_live(&self) -> bool {
        match &self.process {
            #[cfg(any(windows, test))]
            LaunchProcess::Platform {
                start_time,
                process,
                ..
            } => process
                .observe()
                .is_some_and(|observed| Some(observed.start_time) == *start_time),
            #[cfg(target_os = "linux")]
            LaunchProcess::Linux { child, .. } => child.is_alive(),
        }
    }

    /// Release a retired entry's handles without signalling anything:
    /// dropping the entry never stops a live child, and an exited direct
    /// child is reaped so it never lingers as a zombie. The daemon never signals here: liveness-triggered retirement
    /// follows an observed exit, and `retire` or a `publish` replacement only
    /// drops the handles and reaps what already exited.
    fn reap(self) {
        match self.process {
            #[cfg(any(windows, test))]
            LaunchProcess::Platform {
                child: Some(mut child),
                ..
            } => {
                let _ = child.try_wait();
            }
            #[cfg(any(windows, test))]
            LaunchProcess::Platform { child: None, .. } => {}
            #[cfg(target_os = "linux")]
            LaunchProcess::Linux { outcome, .. } => {
                outcome.send_replace(LinuxLaunchPhase::Failed);
            }
        }
    }
}

/// The pid and incarnation of a live launch entry, for replies and stamps.
#[cfg(any(windows, target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveLaunch {
    pub incarnation: u64,
    pub pid: u32,
    /// The number the local socket's connections had reached when the process
    /// existed but could not connect yet. `None` where the kernel names a
    /// connection's process itself.
    #[cfg(target_os = "linux")]
    pub fence: Option<FenceNumber>,
    #[cfg(any(windows, target_os = "linux"))]
    pub test_build: bool,
}

/// One launch table for the daemon, behind one leaf lock. No other lock is
/// taken while it is held.
pub(crate) struct LaunchTable {
    #[cfg(any(windows, target_os = "linux", test))]
    inner: Mutex<HashMap<String, LaunchSlot>>,
    #[cfg(any(windows, target_os = "linux", test))]
    next_incarnation: AtomicU64,
    #[cfg(target_os = "linux")]
    pub(crate) accept_fence: AcceptFence,
}

impl LaunchTable {
    pub fn new() -> Self {
        Self {
            #[cfg(any(windows, target_os = "linux", test))]
            inner: Mutex::new(HashMap::new()),
            #[cfg(any(windows, target_os = "linux", test))]
            next_incarnation: AtomicU64::new(1),
            #[cfg(target_os = "linux")]
            accept_fence: AcceptFence::new(),
        }
    }

    /// A table on a kernel with or without `SO_PEERPIDFD`, whichever one runs.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn on_kernel(handle_unsupported: bool) -> Self {
        Self {
            accept_fence: AcceptFence::on_kernel(handle_unsupported),
            ..Self::new()
        }
    }

    /// Whether `incarnation` is still the live entry for `app`. A later launch
    /// never makes an earlier incarnation live again.
    pub fn is_live_incarnation(&self, app: &str, incarnation: u64) -> bool {
        self.with_live_incarnation(app, incarnation, || ())
            .is_some()
    }

    #[cfg(not(any(windows, target_os = "linux", test)))]
    pub(crate) fn with_live_incarnation<T>(
        &self,
        _app: &str,
        _incarnation: u64,
        _commit: impl FnOnce() -> T,
    ) -> Option<T> {
        // Without a launcher, no incarnation can be live.
        None
    }
}

#[cfg(any(windows, target_os = "linux", test))]
impl LaunchTable {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, LaunchSlot>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn retire_locked(inner: &mut HashMap<String, LaunchSlot>, app: &str) {
        match inner.remove(app) {
            Some(LaunchSlot::Live(entry)) => entry.reap(),
            #[cfg(target_os = "linux")]
            Some(LaunchSlot::Pending { outcome, .. }) => {
                outcome.send_replace(LinuxLaunchPhase::Failed);
            }
            None => {}
        }
    }

    /// The live entry for `app`, retiring it first when its handle reports
    /// exit. A dead entry never matches again, even through an inherited
    /// socket or pipe handle, and even after `app.open` launches a
    /// replacement with a new incarnation.
    pub fn live_entry(&self, app: &str) -> Option<LiveLaunch> {
        let mut inner = self.lock();
        let entry = Self::current_live(&mut inner, app)?;
        Some(LiveLaunch {
            incarnation: entry.incarnation,
            pid: entry.pid,
            #[cfg(target_os = "linux")]
            fence: entry.fence,
            #[cfg(any(windows, target_os = "linux"))]
            test_build: entry.trust.is_test(),
        })
    }

    fn current_live<'a>(
        inner: &'a mut HashMap<String, LaunchSlot>,
        app: &str,
    ) -> Option<&'a LaunchEntry> {
        let live = match inner.get(app)? {
            LaunchSlot::Live(entry) => entry.is_live(),
            #[cfg(target_os = "linux")]
            LaunchSlot::Pending { .. } => return None,
        };
        if !live {
            Self::retire_locked(inner, app);
            return None;
        }
        match inner.get(app)? {
            LaunchSlot::Live(entry) => Some(entry),
            #[cfg(target_os = "linux")]
            LaunchSlot::Pending { .. } => None,
        }
    }

    /// The incarnation whose entry is live for `pid`: a pipe client is
    /// eligible only when its pid is that of a live launch entry.
    #[cfg(any(windows, test))]
    pub fn match_live_pid(&self, app: &str, pid: u32) -> Option<u64> {
        self.match_verified_pid(app, pid)
            .map(|launch| launch.incarnation)
    }

    #[cfg(any(windows, test))]
    pub fn match_verified_pid(&self, app: &str, pid: u32) -> Option<LiveLaunch> {
        let mut inner = self.lock();
        let entry = Self::current_live(&mut inner, app)?;
        (entry.pid == pid && entry.trust.allows_mark()).then_some(LiveLaunch {
            incarnation: entry.incarnation,
            pid,
            #[cfg(target_os = "linux")]
            fence: entry.fence,
            #[cfg(any(windows, target_os = "linux"))]
            test_build: entry.trust.is_test(),
        })
    }

    /// The live launch a Windows pipe client is, matched by pid and by the
    /// process creation time captured when its connection was accepted. A
    /// different process that reused the pid has a different creation time,
    /// and an unknown creation time never matches.
    #[cfg(windows)]
    pub(crate) fn match_windows_launch(
        &self,
        app: &str,
        pid: u32,
        start_time: Option<u64>,
    ) -> Option<(LiveLaunch, Option<Candidate>)> {
        let mut inner = self.lock();
        let entry = Self::current_live(&mut inner, app)?;
        let LaunchProcess::Platform {
            start_time: launched,
            ..
        } = &entry.process;
        (entry.pid == pid
            && start_time.is_some()
            && *launched == start_time
            && entry.trust.is_current())
        .then(|| {
            let candidate = match &entry.trust {
                LaunchTrust::Release => None,
                LaunchTrust::Test(candidate) => Some(candidate.clone()),
            };
            (
                LiveLaunch {
                    incarnation: entry.incarnation,
                    pid,
                    test_build: entry.trust.is_test(),
                },
                candidate,
            )
        })
    }

    /// Keep retirement and replacement excluded until the caller commits its
    /// decision. The caller already holds every other lock it needs.
    pub(crate) fn with_live_incarnation<T>(
        &self,
        app: &str,
        incarnation: u64,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut inner = self.lock();
        let entry = Self::current_live(&mut inner, app)?;
        (entry.incarnation == incarnation && entry.trust.allows_mark()).then(commit)
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn is_current_test_record(&self, app: &str, incarnation: u64) -> bool {
        let mut inner = self.lock();
        Self::current_live(&mut inner, app)
            .is_some_and(|entry| entry.incarnation == incarnation && entry.trust.is_current())
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn test_candidate(&self, app: &str, pid: u32) -> Option<Candidate> {
        let mut inner = self.lock();
        let entry = Self::current_live(&mut inner, app)?;
        if entry.pid != pid {
            return None;
        }
        match &entry.trust {
            LaunchTrust::Test(candidate) => Some(candidate.clone()),
            LaunchTrust::Release => None,
        }
    }

    /// Publish a launch entry, replacing any entry for the app. Callers retire
    /// dead entries through the liveness check first, so a replaced entry was
    /// already retired and its handles are closed here.
    #[cfg(test)]
    pub fn publish(
        &self,
        app: &str,
        pid: u32,
        process: subc_os::Process,
        child: Option<std::process::Child>,
    ) -> u64 {
        self.publish_verified(app, pid, process, child, LaunchTrust::Release)
    }

    #[cfg(any(windows, test))]
    fn publish_verified(
        &self,
        app: &str,
        pid: u32,
        process: subc_os::Process,
        child: Option<std::process::Child>,
        trust: LaunchTrust,
    ) -> u64 {
        let incarnation = self.next_incarnation.fetch_add(1, Ordering::Relaxed);
        let start_time = process.observe().map(|observed| observed.start_time);
        let mut inner = self.lock();
        Self::retire_locked(&mut inner, app);
        inner.insert(
            app.to_owned(),
            LaunchSlot::Live(LaunchEntry {
                incarnation,
                pid,
                #[cfg(target_os = "linux")]
                fence: None,
                trust,
                process: LaunchProcess::Platform {
                    start_time,
                    process,
                    child,
                },
            }),
        );
        incarnation
    }

    /// Forget the entry without signalling the process: the launched app
    /// survives a daemon or installed-service restart by design.
    #[cfg(any(target_os = "linux", test))]
    pub fn retire(&self, app: &str) {
        Self::retire_locked(&mut self.lock(), app);
    }

    /// The pids of live launches whose test-build approval was withdrawn.
    /// Taking the table lock also waits for any commit running inside
    /// `with_live_incarnation`, so a decision made under the old approval
    /// has finished before the caller acts on the revocation.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn revoked_test_pids(&self) -> Vec<u32> {
        let inner = self.lock();
        inner
            .values()
            .filter_map(|slot| match slot {
                LaunchSlot::Live(entry)
                    if entry.trust.is_test() && !entry.trust.is_current() && entry.is_live() =>
                {
                    Some(entry.pid)
                }
                _ => None,
            })
            .collect()
    }

    /// Publish a live entry launched as an approved test build, for tests
    /// that need a revocable launch without starting a process.
    #[cfg(all(test, any(windows, target_os = "linux")))]
    pub(crate) fn publish_test_build(
        &self,
        app: &str,
        pid: u32,
        process: subc_os::Process,
        candidate: Candidate,
    ) -> u64 {
        candidate.approval.approve_for_test();
        self.publish_verified(app, pid, process, None, LaunchTrust::Test(candidate))
    }

    /// Subscribe to this app/pid's launch phase, or return None for an
    /// unrelated pid. Pending is visible before releasing the child. Copy
    /// `*receiver.borrow_and_update()` (without retaining the watch guard)
    /// before awaiting `changed()` with the calling operation's timeout. A
    /// failed handoff publishes Failed; a live phase identifies the launch
    /// incarnation, not the socket peer. Verify the peer independently and
    /// use `is_live_incarnation` for the final liveness check.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn observe_linux_launch(
        &self,
        app: &str,
        pid: u32,
    ) -> Option<tokio::sync::watch::Receiver<LinuxLaunchPhase>> {
        self.linux_connection_launch(app, pid)
            .map(|launch| launch.0)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn linux_connection_launch(
        &self,
        app: &str,
        pid: u32,
    ) -> Option<(
        tokio::sync::watch::Receiver<LinuxLaunchPhase>,
        LaunchAdmission,
    )> {
        let (phase, approval) = {
            let inner = self.lock();
            match inner.get(app)? {
                LaunchSlot::Pending {
                    pid: Some(candidate),
                    outcome,
                    admission,
                } if *candidate == pid => return Some((outcome.subscribe(), admission.clone())),
                LaunchSlot::Live(LaunchEntry {
                    pid: candidate,
                    process: LaunchProcess::Linux { outcome, .. },
                    trust,
                    ..
                }) if *candidate == pid => (
                    outcome.subscribe(),
                    match trust {
                        LaunchTrust::Release => None,
                        LaunchTrust::Test(candidate) => Some(candidate.approval.clone()),
                    },
                ),
                _ => return None,
            }
        };
        Some((
            phase,
            approval.map_or(LaunchAdmission::Allowed, |approval| approval.admission()),
        ))
    }

    #[cfg(target_os = "linux")]
    fn reserve_linux<'a>(&'a self, app: &'a str, admission: LaunchAdmission) -> PendingLaunch<'a> {
        let (outcome, _) = tokio::sync::watch::channel(LinuxLaunchPhase::Pending);
        let mut inner = self.lock();
        debug_assert!(!inner.contains_key(app));
        inner.insert(
            app.to_owned(),
            LaunchSlot::Pending {
                pid: None,
                outcome,
                admission,
            },
        );
        PendingLaunch {
            table: self,
            app,
            pending: true,
        }
    }

    /// Take the entry for a launch that must be stopped after publishing,
    /// such as a child that cannot be resumed. The caller stops the returned
    /// entry; nothing else in the table refers to the pid afterwards.
    #[cfg(windows)]
    pub fn take(&self, app: &str) -> Option<LaunchEntry> {
        self.lock().remove(app).map(|LaunchSlot::Live(entry)| entry)
    }
}

#[cfg(target_os = "linux")]
struct PendingLaunch<'a> {
    table: &'a LaunchTable,
    app: &'a str,
    pending: bool,
}

#[cfg(target_os = "linux")]
impl PendingLaunch<'_> {
    fn set_pid(&self, pid: u32) {
        let mut inner = self.table.lock();
        let Some(LaunchSlot::Pending { pid: candidate, .. }) = inner.get_mut(self.app) else {
            unreachable!("pending launch is owned by the serialized handler");
        };
        *candidate = Some(pid);
    }

    fn publish(
        mut self,
        child: subc_os::linux_app_child::AppChild,
        fence: Option<FenceNumber>,
        trust: LaunchTrust,
    ) -> u32 {
        let mut inner = self.table.lock();
        let slot = inner.get_mut(self.app).expect("launch reservation exists");
        let LaunchSlot::Pending { outcome, .. } = slot else {
            unreachable!("launch reservation is still pending");
        };
        let pid = child.pid();
        let incarnation = self.table.next_incarnation.fetch_add(1, Ordering::Relaxed);
        outcome.send_replace(LinuxLaunchPhase::Live(LiveLaunch {
            incarnation,
            pid,
            fence,
            test_build: trust.is_test(),
        }));
        *slot = LaunchSlot::Live(LaunchEntry {
            incarnation,
            pid,
            fence,
            trust,
            process: LaunchProcess::Linux {
                child,
                outcome: outcome.clone(),
            },
        });
        self.pending = false;
        pid
    }
}

#[cfg(target_os = "linux")]
impl Drop for PendingLaunch<'_> {
    fn drop(&mut self) {
        if self.pending {
            self.table.retire(self.app);
        }
    }
}

/// Why `app.open` refused to launch.
#[derive(Debug)]
pub(crate) struct AppOpenRefusal {
    pub code: &'static str,
    pub message: String,
}

impl AppOpenRefusal {
    fn not_used(message: impl Into<String>) -> Self {
        Self {
            code: subc_control::APP_OPEN_NOT_USED,
            message: message.into(),
        }
    }

    fn disabled(message: impl Into<String>) -> Self {
        Self {
            code: subc_control::APP_OPEN_DISABLED,
            message: message.into(),
        }
    }

    fn unknown(message: impl Into<String>) -> Self {
        Self {
            code: subc_control::APP_UNKNOWN,
            message: message.into(),
        }
    }

    fn updating() -> Self {
        Self {
            code: subc_control::APP_UPDATING,
            message: "Alfonso is being updated. Try again in a moment.".into(),
        }
    }

    pub fn not_installed(message: impl Into<String>) -> Self {
        Self {
            code: subc_control::APP_NOT_INSTALLED,
            message: message.into(),
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn no_desktop() -> Self {
        Self {
            code: subc_control::APP_NO_DESKTOP,
            message: "Alfonso needs a desktop, and your account has none open on this computer. Sign in to its desktop, then open Alfonso again.".into(),
        }
    }

    /// `how` ends the app's first second, such as "exit code 1".
    #[cfg(any(target_os = "linux", test))]
    fn ended_at_start(how: &str) -> Self {
        Self {
            code: subc_control::APP_ENDED_AT_START,
            message: format!("Alfonso closed again right after it started ({how}). Open it once more. If it doesn't stay open, run `ck doctor`."),
        }
    }

    /// The app at `program` ended because a package is missing. Opening it once
    /// more changes nothing, so the message leads to the name of the package.
    #[cfg(target_os = "linux")]
    fn package_missing(program: &Path) -> Self {
        Self {
            code: subc_control::APP_ENDED_AT_START,
            message: format!(
                "Alfonso can't start on this computer yet, because a package is missing. Its own notice names it. If you don't see one, run `{} --check-start` in a terminal.",
                program.display()
            ),
        }
    }

    /// Refusal when launch verification or the verified handoff fails.
    #[cfg(any(windows, target_os = "linux", test))]
    pub fn verification_failed(message: impl Into<String>) -> Self {
        Self {
            code: subc_control::APP_VERIFICATION_FAILED,
            message: message.into(),
        }
    }

    fn shutdown() -> Self {
        Self {
            code: "daemon_shutdown",
            message: "the service is stopping".into(),
        }
    }
}

impl From<AppOpenRefusal> for subc_protocol::ErrorBody {
    fn from(refusal: AppOpenRefusal) -> Self {
        Self::new(refusal.code, refusal.message)
    }
}

/// What the ordered checks decided, before any verification or process starts.
pub(crate) enum AppOpenDecision {
    Refuse(AppOpenRefusal),
    #[cfg(any(windows, target_os = "linux", test))]
    AlreadyRunning {
        pid: u32,
    },
    Launch {
        path: PathBuf,
    },
    #[cfg(any(windows, target_os = "linux"))]
    LaunchTest,
}

impl AppOpenDecision {
    /// Whether the checks got as far as the installed app: it is not running
    /// and is either there or missing.
    fn reaches_the_installed_app(&self) -> bool {
        match self {
            Self::Launch { .. } => true,
            Self::Refuse(refusal) => refusal.code == subc_control::APP_NOT_INSTALLED,
            #[cfg(any(windows, target_os = "linux", test))]
            Self::AlreadyRunning { .. } => false,
            // A test build runs from its own folder.
            #[cfg(any(windows, target_os = "linux"))]
            Self::LaunchTest => false,
        }
    }
}

/// The fixed order: `app_open_not_used` (macOS, or a platform without a
/// launcher), `app_open_disabled` (platform switch off), `app_unknown`,
/// retire-or-`already_running`, `app_not_installed`, then launch.
pub(crate) fn decide_app_open(
    policy: &OperatorAppPolicy,
    table: &LaunchTable,
    platform: AppOpenPlatform,
    app: &str,
) -> AppOpenDecision {
    if matches!(platform, AppOpenPlatform::MacOS | AppOpenPlatform::Other) {
        return AppOpenDecision::Refuse(AppOpenRefusal::not_used(
            "this platform never launches apps through the service",
        ));
    }
    let release_enabled = policy.switch_enabled(platform);
    #[cfg(any(windows, target_os = "linux"))]
    let has_test_builds = || {
        platform == AppOpenPlatform::current()
            && policy.app_id() == Some(app)
            && policy
                .checksum_builds
                .candidates()
                .is_ok_and(|list| !list.is_empty())
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let has_test_builds = || false;
    if !release_enabled && !has_test_builds() {
        return AppOpenDecision::Refuse(AppOpenRefusal::disabled(
            "app.open is switched off for releases on this platform; no test build is trusted",
        ));
    }
    if policy.app_id().is_none_or(|id| id != app) {
        return AppOpenDecision::Refuse(AppOpenRefusal::unknown(format!(
            "no compiled app named {app:?} on this platform"
        )));
    }
    #[cfg(not(any(windows, target_os = "linux", test)))]
    let _ = table;
    #[cfg(any(windows, target_os = "linux", test))]
    if let Some(live) = table.live_entry(app) {
        #[cfg(any(windows, target_os = "linux"))]
        if live.test_build && !table.is_current_test_record(app, live.incarnation) {
            return AppOpenDecision::Refuse(AppOpenRefusal::verification_failed(
                "not_trusted: the running test build is no longer trusted; quit it before reopening the app",
            ));
        }
        // A live entry answers `already_running` even when the installed file
        // has since vanished: the running process is what the caller asked
        // about, and the next call after its exit relaunches and re-checks
        // the install. The daemon starts nothing and relays nothing here.
        return AppOpenDecision::AlreadyRunning { pid: live.pid };
    }
    #[cfg(any(windows, target_os = "linux"))]
    if !release_enabled {
        return AppOpenDecision::LaunchTest;
    }
    let Some(path) = policy.installed_path(platform) else {
        #[cfg(any(windows, target_os = "linux"))]
        if has_test_builds() {
            return AppOpenDecision::LaunchTest;
        }
        return AppOpenDecision::Refuse(AppOpenRefusal::not_installed(format!(
            "no install location is compiled in for {app:?}"
        )));
    };
    let missing = if platform == AppOpenPlatform::Linux {
        // A symlink (even dangling) or an unreadable path is not a missing
        // install. Let the ordered Linux checks reach the no-follow open.
        std::fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    } else {
        !path.exists()
    };
    if missing {
        #[cfg(any(windows, target_os = "linux"))]
        if has_test_builds() {
            return AppOpenDecision::LaunchTest;
        }
        return AppOpenDecision::Refuse(AppOpenRefusal::not_installed(format!(
            "{} is not installed at {}",
            app,
            path.display()
        )));
    }
    AppOpenDecision::Launch { path }
}
impl ControlHandler {
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn app_launch_check(&self) -> subc_control::AppLaunchCheck {
        use subc_control::AppLaunchCheck;
        let platform = AppOpenPlatform::current();
        let Some(app) = self.operator_app_policy.app_id() else {
            return AppLaunchCheck::new(
                "app_unknown",
                "This service has no compiled operator app.",
            );
        };
        let path = match decide_app_open(&self.operator_app_policy, &self.launch_table, platform, app) {
            AppOpenDecision::Refuse(refusal) => return launch_check_refusal(refusal),
            AppOpenDecision::AlreadyRunning { .. } => return AppLaunchCheck::new(
                "already_running", "The CortexKit service has a verified live launch; the app connection must also pass the platform identity checks.",
            ),
            AppOpenDecision::Launch { path } => Some(path),
            AppOpenDecision::LaunchTest => None,
        };
        #[cfg(windows)]
        let open = windows_capture;
        // A check only reads and hashes; it never makes the sealed copy a
        // launch would, so it holds no copy of the executable in memory.
        #[cfg(target_os = "linux")]
        let open = linux::capture_digest;
        match select_verified_image(&self.operator_app_policy, path.as_deref(), open) {
            Ok(verified) if verified.trust.is_test() => AppLaunchCheck::new(
                "ready_test_build",
                "A trusted test build is ready to be checked and approved at launch.",
            ),
            Ok(_) => AppLaunchCheck::new(
                "ready_release",
                "The installed release is ready to be checked at launch.",
            ),
            Err(refusal) => launch_check_refusal(refusal),
        }
    }

    /// Serve one `app.open` call and write its answer to the log. Most answers
    /// show nothing on the screen, and "nothing happened" has to be explainable.
    pub(crate) async fn handle_app_open(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        // Both at once: the caller may end as soon as it has its answer, and a
        // second open has to join the first one's question without delay.
        let (replies, caller) = tokio::join!(
            self.answer_app_open(ctx, frame),
            self.resolve_caller(ctx.connection_id),
        );
        let replies = replies?;
        let answer = replies
            .first()
            .and_then(|reply| serde_json::from_slice::<serde_json::Value>(&reply.body).ok())
            .unwrap_or_default();
        let text = |name: &str| answer[name].as_str().unwrap_or_default().to_owned();
        tracing::info!(
            status = %text("status"),
            code = %text("code"),
            pid = answer["pid"].as_u64(),
            caller = %caller.description(),
            "app.open answered"
        );
        Ok(replies)
    }

    /// Answer one `app.open` call: run the ordered checks, then verify and
    /// launch, or report the already-running pid. Like `operator.confirm`
    /// this is probed before the module branch, so any connection can ask;
    /// the launch itself grants nothing, and a shortcut still needs a stamped
    /// connection.
    async fn answer_app_open(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let request = match serde_json::from_slice::<subc_control::AppOpenRequest>(&frame.body) {
            Ok(request) => request,
            Err(_) => {
                let (code, message) = app_show_decode_error(&frame.body);
                return Ok(vec![crate::control::control_error_frame(
                    &frame, code, message,
                )?]);
            }
        };
        let show_order = if request.show.is_some() {
            let refusal = if request.app != "alfonso-desktop" {
                Some((
                    subc_control::APP_SHOW_WRONG_APP,
                    "Only Alfonso Desktop can show a page.",
                ))
            } else if request.after_exit {
                Some((
                    subc_control::APP_SHOW_AFTER_EXIT,
                    "A page request cannot be combined with after_exit.",
                ))
            } else {
                None
            };
            if let Some((code, message)) = refusal {
                return Ok(vec![crate::control::control_error_frame(
                    &frame, code, message,
                )?]);
            }
            Some(self.app_show_order())
        } else {
            None
        };
        let request = &request;
        let on_running = |_pid| async move {
            #[cfg(any(windows, target_os = "linux", test))]
            if request.after_exit {
                return self
                    .defer_app_open(&request.app, _pid, ctx.connection_id)
                    .await;
            }
            false
        };
        Ok(vec![match self
            .open_app(ctx, &frame, &request.app, false, on_running)
            .await
        {
            Ok(mut reply) => {
                if let Some((order, show)) = show_order.zip(request.show.clone()) {
                    reply.show = Some(self.offer_app_show(order, show).await);
                }
                crate::control::control_response_body_frame(&frame, &reply, "app.open")?
            }
            Err(error) => crate::control::control_error_body_frame(&frame, error)?,
        }])
    }

    async fn open_app<F: std::future::Future<Output = bool> + Send>(
        &self,
        _ctx: &RouteCtx,
        _frame: &Frame,
        app: &str,
        background: bool,
        _on_running: impl FnOnce(u32) -> F + Send,
    ) -> Result<subc_control::AppOpenReply, subc_protocol::ErrorBody> {
        // Keep the liveness check and publish together, or two concurrent opens
        // could launch twice and the second publish would orphan the first child.
        // Release the guard before asking so untrust can revoke a pending launch.
        let arrived = std::time::Instant::now();
        let launch_guard = self.app_open_launch_lock.lock().await;
        self.check_app_open_shutdown(background)?;
        let platform = AppOpenPlatform::current();
        #[cfg(test)]
        let platform = self.app_open_test_platform.unwrap_or(platform);
        let decide =
            || decide_app_open(&self.operator_app_policy, &self.launch_table, platform, app);
        let mut decision = decide();
        if decision.reaches_the_installed_app() {
            // The app is closed, so this is the moment for a version that
            // waits. The answer can change what is installed.
            decision = if self.place_waiting_app().await {
                AppOpenDecision::Refuse(AppOpenRefusal::updating())
            } else {
                decide()
            };
        }
        self.check_app_open_shutdown(background)?;
        let (reply, launched) = match decision {
            AppOpenDecision::Refuse(refusal) => return Err(refusal.into()),
            #[cfg(any(windows, target_os = "linux", test))]
            AppOpenDecision::AlreadyRunning { pid } => {
                if _on_running(pid).await {
                    return Ok(subc_control::AppOpenReply::after_exit(pid));
                }
                // `already_running` starts nothing and relays nothing: on
                // Windows it calls the optional attention hook (production
                // only logs), and nothing at all happens on Linux.
                #[cfg(windows)]
                self.flash_running_app(pid);
                let started = StartedApp::new(pid);
                #[cfg(any(windows, target_os = "linux"))]
                let started = StartedApp {
                    presence: self
                        .launch_table
                        .test_candidate(app, pid)
                        .and_then(|candidate| LaunchTrust::Test(candidate).begin_presence(arrived)),
                    ..started
                };
                (
                    Some(subc_control::AppOpenReply::already_running(pid)),
                    Ok(started),
                )
            }
            AppOpenDecision::Launch { path } => (
                None,
                self.launch_app(app, Some(&path), arrived, background).await,
            ),
            #[cfg(any(windows, target_os = "linux"))]
            AppOpenDecision::LaunchTest => {
                (None, self.launch_app(app, None, arrived, background).await)
            }
        };
        drop(launch_guard);
        let started = launched?;
        #[cfg(target_os = "linux")]
        let first_second = linux::stays_open(started.watch);
        #[cfg(not(target_os = "linux"))]
        let first_second = std::future::ready(Ok::<_, AppOpenRefusal>(()));
        let answered = async {
            #[cfg(any(windows, target_os = "linux"))]
            if let Some(presence) = started.presence {
                let verdict = self.await_launch_presence(_ctx, _frame, presence).await;
                if let LaunchVerdict::Backoff(retry_after_ms) = verdict {
                    let refusal = AppOpenRefusal {
                        code: subc_protocol::error_codes::OPERATOR_DECLINED,
                        message: "Alfonso was not recognised because approval was asked for too often. Try again after the 10-minute cooldown.".into(),
                    };
                    let detail = crate::operator_confirm::backoff_detail(retry_after_ms);
                    return Err((refusal, Some(detail)));
                }
            }
            Ok(())
        };
        // Both at once. The app already runs and asks this service who it is.
        // For a test build that answer waits for the person's, so the person
        // must be asked before the first second is over.
        let first_second = async { first_second.await.map_err(|refusal| (refusal, None)) };
        if let Err((refusal, detail)) = tokio::try_join!(first_second, answered) {
            let mut body = subc_protocol::ErrorBody::from(refusal);
            body.detail = detail;
            return Err(body);
        }
        Ok(reply.unwrap_or_else(|| subc_control::AppOpenReply::launched(started.pid)))
    }

    fn check_app_open_shutdown(&self, background: bool) -> Result<(), AppOpenRefusal> {
        if background && self.daemon_shutdown.is_set() {
            return Err(AppOpenRefusal::shutdown());
        }
        Ok(())
    }

    async fn launch_app(
        &self,
        app: &str,
        path: Option<&std::path::Path>,
        arrived: std::time::Instant,
        background: bool,
    ) -> Result<StartedApp, AppOpenRefusal> {
        #[cfg(test)]
        if let Some(launch) = self.app_open_test_launch {
            return launch().map(StartedApp::new);
        }
        #[cfg(windows)]
        {
            self.windows_launch_app(app, path, arrived, background)
                .await
        }
        #[cfg(target_os = "linux")]
        {
            self.linux_launch_app(app, path, arrived, background).await
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            // The ordered platform check refuses before launching on these hosts.
            let _ = (app, path, arrived, background);
            Err(AppOpenRefusal::not_used(
                "this platform has no app launcher",
            ))
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    async fn await_launch_presence(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        presence: LaunchPresence,
    ) -> LaunchVerdict {
        let LaunchPresence { answer, work } = presence;
        if let Some((candidate, work)) = work {
            let caller = self.app_launch_caller(ctx.connection_id).await;
            let confirms = self.forwarding().operator_confirms().clone();
            let ctx = ctx.clone();
            let frame = frame.clone();
            let revoked = answer.clone();
            let details = self.question_details();
            tokio::spawn(async move {
                let question = test_build_question(&candidate.record, details);
                // Revocation resolves the answer and drops the presence
                // request, withdrawing the OS prompt if it was already shown.
                let outcome = tokio::select! {
                    biased;
                    _ = revoked.wait() => return,
                    outcome = confirms.approve_app_launch(&ctx, &frame, question, &caller) => outcome,
                };
                let verdict = if outcome.code == "confirmed" {
                    LaunchVerdict::Approved
                } else if let Some(retry_after_ms) = outcome.backoff_ms() {
                    LaunchVerdict::Backoff(retry_after_ms)
                } else {
                    LaunchVerdict::Refused
                };
                work.finish(verdict);
            });
        }
        answer.wait().await
    }
}

fn app_show_decode_error(body: &[u8]) -> (&'static str, &'static str) {
    // The typed decoder is the only path to a launch. Inspect the rejected
    // body only to distinguish a new page kind from a broken package name.
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        match value["show"]["kind"].as_str() {
            Some("catalog_package") => {
                if value["show"]["name"]
                    .as_str()
                    .is_some_and(|name| !subc_control::CatalogPackageName::is_valid(name))
                {
                    return (
                        subc_control::APP_SHOW_INVALID_NAME,
                        "The catalog package name is invalid.",
                    );
                }
            }
            Some(_) => {
                return (
                    subc_control::APP_SHOW_UNKNOWN_KIND,
                    "The page kind is not supported.",
                )
            }
            None => {}
        }
    }
    ("invalid_control_body", "malformed app.open body")
}

/// Whether a trusted test build may act as the app. Only its path is shown,
/// unless the person wants the start of its checksum too.
#[cfg(any(windows, target_os = "linux"))]
fn test_build_question(
    record: &subc_control::ChecksumAppBuild,
    details: bool,
) -> crate::privileged_prompt::Question {
    use crate::privileged_prompt::{home_folders, path_from_home, Question};
    const ASK: &str =
        "Let this Alfonso test build act as the Alfonso app until CortexKit restarts?\nProgram: ";
    // Without line breaks that could look like another line of the question, and
    // with a Windows path as the person knows it.
    let shown = |path: &str| -> String {
        path.chars()
            .map(|c| match c {
                '\\' | '\'' | '"' => c.to_string(),
                _ => c.escape_debug().to_string(),
            })
            .collect()
    };
    Question::new(details, |details| {
        if details {
            let path = shown(&record.path);
            format!("{ASK}{path}\nSHA-256: {}", &record.sha256[..12])
        } else {
            let path = path_from_home(std::path::Path::new(&record.path), home_folders());
            format!("{ASK}{}", shown(&path.to_string_lossy()))
        }
    })
}

struct StartedApp {
    pid: u32,
    #[cfg(any(windows, target_os = "linux"))]
    presence: Option<LaunchPresence>,
    /// Tells whether an app that was just started stays open.
    #[cfg(target_os = "linux")]
    watch: Option<linux::StartWatch>,
}

#[cfg(any(windows, target_os = "linux", test))]
impl StartedApp {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            #[cfg(any(windows, target_os = "linux"))]
            presence: None,
            #[cfg(target_os = "linux")]
            watch: None,
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
struct LaunchPresence {
    answer: LaunchPrompt,
    work: Option<(Candidate, PromptWork)>,
}

#[cfg(any(windows, target_os = "linux"))]
fn launch_check_refusal(refusal: AppOpenRefusal) -> subc_control::AppLaunchCheck {
    let reason = match refusal.code {
        subc_control::APP_OPEN_DISABLED => "not_trusted",
        subc_control::APP_VERIFICATION_FAILED => refusal
            .message
            .split_once(": ")
            .map_or(refusal.code, |(reason, _)| reason),
        code => code,
    };
    subc_control::AppLaunchCheck::new(reason.to_owned(), refusal.message)
}

#[cfg(any(windows, target_os = "linux", test))]
#[derive(Clone, Copy, Debug)]
enum ImageRefusal {
    IndexMissing,
    IndexSignatureInvalid,
    AssetMissing,
    DigestMissing,
    BelowFloor,
    InstallUnreadable,
    DigestMismatch,
    #[cfg(any(windows, target_os = "linux"))]
    TooLarge,
    #[cfg(windows)]
    CopyFailed,
    #[cfg(any(target_os = "linux", test))]
    MemfdExecDenied,
}

#[cfg(any(windows, target_os = "linux", test))]
impl ImageRefusal {
    fn refusal(self) -> AppOpenRefusal {
        let message = match self {
            Self::IndexMissing => "index_missing: no kept release index pair",
            Self::IndexSignatureInvalid => {
                "index_signature_invalid: kept release index did not verify"
            }
            Self::AssetMissing => {
                "asset_missing: kept release index has no app asset for this target"
            }
            Self::DigestMissing => "digest_missing: app asset has no executable digest",
            Self::BelowFloor => "below_floor: app version does not meet the release floor",
            Self::InstallUnreadable => {
                "install_unreadable: installed app is not a readable regular file"
            }
            Self::DigestMismatch => {
                "digest_mismatch: installed app does not match the signed executable digest"
            }
            #[cfg(any(windows, target_os = "linux"))]
            Self::TooLarge => "too_large: app executable is larger than the 1 GiB launch limit",
            #[cfg(windows)]
            Self::CopyFailed => {
                "launch_copy_failed: could not make the service's private copy of the app"
            }
            #[cfg(any(target_os = "linux", test))]
            Self::MemfdExecDenied => {
                "memfd_exec_denied: could not execute a sealed copy of the app"
            }
        };
        AppOpenRefusal::verification_failed(message)
    }
}

#[cfg(any(windows, target_os = "linux", test))]
mod after_exit;
#[cfg(any(windows, target_os = "linux"))]
mod release;
mod waiting;
#[cfg(any(windows, target_os = "linux", test))]
pub(crate) use after_exit::AfterExitOpens;

#[cfg(any(windows, target_os = "linux"))]
struct VerifiedImage<T> {
    image: T,
    path: PathBuf,
    trust: LaunchTrust,
}

#[cfg(any(windows, target_os = "linux"))]
fn select_verified_image<T>(
    policy: &OperatorAppPolicy,
    installed: Option<&Path>,
    open: impl Fn(&Path) -> Result<(T, String), ImageRefusal>,
) -> Result<VerifiedImage<T>, AppOpenRefusal> {
    let release_error = if let Some(path) = installed {
        let release_image = release::CurrentRelease::read(policy).and_then(|current| {
            let (image, digest) = match open(path) {
                Ok(captured) => captured,
                Err(error) => {
                    current.check_without_image(policy)?;
                    return Err(error);
                }
            };
            release::expected_digest(policy, &current, &digest)?;
            Ok(image)
        });
        match release_image {
            Ok(image) => {
                return Ok(VerifiedImage {
                    image,
                    path: path.into(),
                    trust: LaunchTrust::Release,
                })
            }
            Err(error) => Some(error.refusal()),
        }
    } else {
        None
    };
    let records = policy.checksum_builds.candidates();
    let mut test_error = match &records {
        Ok(_) => "not_trusted: no test build is trusted",
        Err(reason) => *reason,
    };
    for candidate in records.unwrap_or_default() {
        if !candidate.approval.is_current() {
            continue;
        }
        let path = PathBuf::from(&candidate.record.path);
        match open(&path).and_then(|(image, digest)| {
            if digest.eq_ignore_ascii_case(&candidate.record.sha256) {
                Ok(image)
            } else {
                Err(ImageRefusal::DigestMismatch)
            }
        }) {
            Ok(image) => {
                return Ok(VerifiedImage {
                    image,
                    path,
                    trust: LaunchTrust::Test(candidate),
                });
            }
            Err(ImageRefusal::DigestMismatch) => {
                test_error = "digest_changed: the test executable changed since it was trusted";
            }
            _ if test_error.starts_with("not_trusted:") => {
                test_error = "test_build_unavailable: no trusted test executable could be opened";
            }
            _ => {}
        }
    }
    Err(match release_error {
        Some(mut error) => {
            error.message.push_str("; ");
            error.message.push_str(test_error);
            error
        }
        None => AppOpenRefusal::verification_failed(test_error),
    })
}

#[cfg(any(windows, target_os = "linux"))]
#[doc(hidden)]
pub struct SetupAppImage {
    pub trusted_build: bool,
    pub digest: String,
}

/// Verify the installed app's bytes as `app.open` would, without starting it or
/// making a launch copy. A trusted build at another path does not vouch for the
/// installed file.
#[cfg(any(windows, target_os = "linux"))]
#[doc(hidden)]
pub fn check_setup_app_image(path: &Path) -> Result<SetupAppImage, String> {
    check_setup_image(&OperatorAppPolicy::default(), path)
}

#[cfg(any(windows, target_os = "linux"))]
fn check_setup_image(policy: &OperatorAppPolicy, path: &Path) -> Result<SetupAppImage, String> {
    #[cfg(windows)]
    let open = windows_capture;
    #[cfg(target_os = "linux")]
    let open = linux::capture_digest;
    let verified = select_verified_image(policy, Some(path), |candidate| {
        let (_, digest) = open(candidate)?;
        Ok((digest.clone(), digest))
    })
    .map_err(|refusal| refusal.message)?;
    if verified.path != path {
        return Err("the launch check chose a trusted build at a different path".into());
    }
    Ok(SetupAppImage {
        trusted_build: verified.trust.is_test(),
        digest: verified.image,
    })
}

/// `select_verified_image` on a blocking thread: a capture reads, copies and
/// hashes up to `MAX_APP_IMAGE_BYTES`, which must not stall the async
/// executor.
#[cfg(any(windows, target_os = "linux"))]
async fn select_verified_image_blocking<T: Send + 'static>(
    policy: &OperatorAppPolicy,
    installed: Option<&Path>,
    open: impl Fn(&Path) -> Result<(T, String), ImageRefusal> + Send + 'static,
) -> Result<VerifiedImage<T>, AppOpenRefusal> {
    let policy = policy.clone();
    let installed = installed.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || select_verified_image(&policy, installed.as_deref(), open))
        .await
        .unwrap_or_else(|_| {
            Err(AppOpenRefusal::verification_failed(
                "verification_interrupted: the app check did not finish",
            ))
        })
}

#[cfg(target_os = "linux")]
mod desktop_screen;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::{CStr, CString, OsString},
        fs::File,
        io::{self, Read, Seek, Write},
        os::{
            fd::AsFd,
            unix::ffi::{OsStrExt, OsStringExt},
        },
        process::Child,
        time::{Duration, Instant},
    };

    use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags, SealFlags};
    #[cfg(feature = "test-support")]
    use rustix::fs::{open, Mode, OFlags};
    use subc_os::linux_app_child::{End, EndWatch, PendingAppChild};

    #[cfg(any(test, feature = "test-support"))]
    use super::OperatorAppPolicy;
    use super::{
        desktop_screen::{self, Environment},
        image_digest, select_verified_image_blocking, AppOpenRefusal, ControlHandler, ImageRefusal,
        LaunchAdmission, LaunchTrust, Path, PathBuf, StartedApp, VerifiedImage,
    };
    use crate::operator_apps::checksum_builds::{hash_image, open_image, MAX_APP_IMAGE_BYTES};
    use ImageRefusal::*;

    const SCOPE_BUDGET: Duration = Duration::from_secs(2);
    const EXEC_STATUS_BUDGET: Duration = Duration::from_secs(3);
    /// Local calls that take milliseconds. A service manager or display server
    /// that hangs must not hold the request.
    const SCREEN_BUDGET: Duration = Duration::from_secs(4);
    /// An app that can't show itself ends within this time after its start.
    const START_WATCH: Duration = Duration::from_secs(1);
    /// Alfonso ends with this code, and only then, when a package that it needs is
    /// missing. It says which one in a notice of its own, and again at
    /// `--check-start` (from Alfonso 0.2.1).
    const PACKAGE_MISSING_EXIT: i32 = 78;

    impl ControlHandler {
        pub(super) async fn linux_launch_app(
            &self,
            app: &str,
            installed: Option<&Path>,
            arrived: Instant,
            background: bool,
        ) -> Result<StartedApp, AppOpenRefusal> {
            let policy = &self.operator_app_policy;
            let VerifiedImage { image, path, trust } =
                select_verified_image_blocking(policy, installed, sealed_copy).await?;
            #[cfg(feature = "test-support")]
            if std::env::var_os("SUBC_TEST_LINUX_WRITE_AFTER_SEAL")
                .is_some_and(|value| value == "1")
            {
                let flags = OFlags::WRONLY
                    | OFlags::APPEND
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC
                    | OFlags::NONBLOCK;
                let fd = open(&path, flags, Mode::empty())
                    .map_err(|error| handoff_error(error.into()))?;
                File::from(fd).write_all(b"!").map_err(handoff_error)?;
            }
            let argv = [CString::new(app).map_err(|error| handoff_error(error.into()))?];
            let own = std::env::vars_os();
            let environment = if policy.linux_force_direct {
                own.collect()
            } else {
                // Before anybody is asked about a test build: without a screen
                // there is nothing to start.
                with_screen(own.collect()).await?
            };
            let envp = app_environment(environment).map_err(handoff_error)?;
            self.check_app_open_shutdown(background)?;
            let presence = trust.begin_presence(arrived);
            let admission = match &trust {
                LaunchTrust::Release => LaunchAdmission::Allowed,
                LaunchTrust::Test(candidate) => candidate.approval.admission(),
            };
            let reservation = self.launch_table.reserve_linux(app, admission);
            let mut child =
                PendingAppChild::fork(image.as_fd(), &argv, &envp).map_err(handoff_error)?;
            drop(image);
            let pid = child.pid();
            reservation.set_pid(pid);
            let status =
                tokio::io::unix::AsyncFd::new(child.take_status_reader()).map_err(handoff_error)?;

            if !policy.linux_force_direct {
                let _ = tokio::time::timeout(SCOPE_BUDGET, place_in_scope(pid)).await;
            }
            #[cfg(any(test, feature = "test-support"))]
            pause_before_release(policy, pid)
                .await
                .map_err(handoff_error)?;

            // The process exists and can't connect before its release. From
            // here on, no other program's connection can carry its PID.
            let numbers = &self.launch_table.accept_fence;
            let fence = if numbers.is_needed() {
                let raised = numbers.raise().await;
                Some(raised.ok_or_else(|| {
                    handoff_error(io::Error::other("the local socket did not answer"))
                })?)
            } else {
                None
            };

            self.check_app_open_shutdown(background)?;
            child.release().map_err(handoff_error)?;
            tokio::time::timeout(EXEC_STATUS_BUDGET, async {
                loop {
                    let mut ready = status.readable().await?;
                    if let Ok(result) =
                        ready.try_io(|fd| PendingAppChild::read_exec_status(fd.get_ref()))
                    {
                        return result?;
                    }
                }
            })
            .await
            .map_err(|_| handoff_error(io::Error::other("app exec status timed out")))?
            .map_err(handoff_error)?;

            let watch = StartWatch {
                end: child.end_watch().map_err(handoff_error)?,
                program: path,
            };
            watch.check()?;
            let live = child.into_live().map_err(handoff_error)?;
            Ok(StartedApp {
                pid: reservation.publish(live, fence, trust),
                presence,
                watch: Some(watch),
            })
        }
    }

    async fn with_screen(own: Environment) -> Result<Environment, AppOpenRefusal> {
        let search = tokio::task::spawn_blocking(|| desktop_screen::with_screen(own));
        match tokio::time::timeout(SCREEN_BUDGET, search).await {
            Ok(Ok(Some(environment))) => Ok(environment),
            other => {
                tracing::info!(found = ?other.map(|found| found.is_ok()), "no screen for the app");
                Err(AppOpenRefusal::no_desktop())
            }
        }
    }

    /// Wait until the app is over the time in which one that can't show itself
    /// ends. An app that ends without an error had its reason, for example that
    /// another one of it already runs.
    pub(super) async fn stays_open(watch: Option<StartWatch>) -> Result<(), AppOpenRefusal> {
        let Some(watch) = watch else { return Ok(()) };
        let until = tokio::time::Instant::now() + START_WATCH;
        loop {
            match watch.end.ended() {
                None if tokio::time::Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                None | Some(End::Code(0)) => return Ok(()),
                Some(end) => return Err(watch.refusal(end)),
            }
        }
    }

    /// The app that was just started, and the program that it runs.
    pub(super) struct StartWatch {
        end: EndWatch,
        program: PathBuf,
    }

    impl StartWatch {
        fn check(&self) -> Result<(), AppOpenRefusal> {
            match self.end.ended() {
                Some(end) => Err(self.refusal(end)),
                None => Ok(()),
            }
        }

        fn refusal(&self, end: End) -> AppOpenRefusal {
            AppOpenRefusal::ended_at_start(&match end {
                End::Code(PACKAGE_MISSING_EXIT) => {
                    return AppOpenRefusal::package_missing(&self.program)
                }
                End::Code(code) => format!("exit code {code}"),
                End::Signal(signal) => format!("signal {signal}"),
                End::Unknown => "unknown reason".into(),
            })
        }
    }

    fn handoff_error(error: io::Error) -> AppOpenRefusal {
        tracing::debug!(%error, "Linux app handoff failed");
        MemfdExecDenied.refusal()
    }

    /// Hash the file at `path` without copying it, for the launch check.
    pub(super) fn capture_digest(path: &Path) -> Result<((), String), ImageRefusal> {
        let file = open_image(path).map_err(|_| InstallUnreadable)?;
        Ok(((), image_digest(file)?))
    }

    pub(super) fn sealed_copy(path: &Path) -> Result<(File, String), ImageRefusal> {
        sealed_copy_limited(path, MAX_APP_IMAGE_BYTES)
    }

    /// Copy at most `limit` bytes into a sealed memfd; a longer file is
    /// refused as soon as the copy passes the limit.
    pub(super) fn sealed_copy_limited(
        path: &Path,
        limit: u64,
    ) -> Result<(File, String), ImageRefusal> {
        let mut installed = open_image(path).map_err(|_| InstallUnreadable)?;

        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let fd = match memfd_create(c"alfonso-desktop", flags | MemfdFlags::EXEC) {
            Err(rustix::io::Errno::INVAL) => memfd_create(c"alfonso-desktop", flags),
            result => result,
        }
        .map_err(|_| MemfdExecDenied)?;
        let mut image = File::from(fd);
        let mut buf = [0; 32 * 1024];
        let mut copied = 0u64;
        loop {
            let len = match installed.read(&mut buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.map_err(|_| InstallUnreadable)?,
            };
            if len == 0 {
                break;
            }
            copied += len as u64;
            if copied > limit {
                return Err(TooLarge);
            }
            image.write_all(&buf[..len]).map_err(|_| MemfdExecDenied)?;
        }
        fcntl_add_seals(
            &image,
            SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
        )
        .map_err(|_| MemfdExecDenied)?;
        image.rewind().map_err(|_| MemfdExecDenied)?;
        let digest = hash_image(&mut image).map_err(|_| MemfdExecDenied)?;
        Ok((image, digest))
    }

    /// Where the system keeps its applications. Without this, `xdg-open` looks only in
    /// `/usr/share` and finds no browser on Ubuntu, whose Firefox is a snap. The session's
    /// own value isn't passed on: the person's folders in it could name graphics drivers
    /// that the app would load.
    const DATA_DIRS: &CStr = c"XDG_DATA_DIRS=/usr/local/share:/usr/share:/var/lib/snapd/desktop:/var/lib/flatpak/exports/share:/run/current-system/sw/share";

    pub(super) fn app_environment(
        vars: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> io::Result<Vec<CString>> {
        vars.into_iter()
            .filter_map(|(name, value)| {
                let key = name.as_bytes();
                let allowed = key.starts_with(b"LC_")
                    || matches!(
                        key,
                        b"HOME"
                            | b"USER"
                            | b"LOGNAME"
                            | b"PATH"
                            | b"LANG"
                            | b"TZ"
                            | b"DISPLAY"
                            | b"XAUTHORITY"
                            | b"WAYLAND_DISPLAY"
                            | b"XDG_RUNTIME_DIR"
                            | b"XDG_DATA_HOME"
                            | b"XDG_CONFIG_HOME"
                            | b"XDG_STATE_HOME"
                            | b"XDG_CACHE_HOME"
                            | b"XDG_CURRENT_DESKTOP"
                            | b"XDG_SESSION_TYPE"
                            | b"XMODIFIERS"
                            | b"DBUS_SESSION_BUS_ADDRESS"
                            | b"RUNE_LINUX_FRAME"
                            // The app starts `ck` itself for an update. Without this, a service on
                            // another release list would show one plan and `ck` would make another.
                            // `ck` checks the list's signature whatever the address.
                            | b"CK_RELEASE_INDEX_URL"
                    );
                allowed.then(|| {
                    let mut assignment = name.into_vec();
                    assignment.push(b'=');
                    assignment.extend(value.into_vec());
                    CString::new(assignment).map_err(io::Error::from)
                })
            })
            // Defense in depth: the app starts Vulkan without the loader's
            // layers, but tell the loader not to load implicit layers from
            // the user's home folder either, whatever any library asks for.
            .chain([
                Ok(DATA_DIRS.to_owned()),
                Ok(c"VK_LOADER_LAYERS_DISABLE=~implicit~".to_owned()),
            ])
            .collect()
    }

    async fn place_in_scope(pid: u32) -> io::Result<()> {
        use subc_os::user_scope::{is_in_scope, session_scope_command};
        let unit = format!("cortexkit-alfonso-desktop-{pid}.scope");
        let Some(mut command) = session_scope_command(&unit, pid) else {
            return Ok(());
        };
        let mut starter = ScopeStarter(subc_os::child_spawn::spawn(&mut command)?);
        loop {
            if let Some(status) = starter.0.try_wait()? {
                if !status.success() {
                    return Ok(());
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // StartTransientUnit returns a job, not proof that the child's cgroup
        // has changed. Check placement before releasing it when possible.
        while !is_in_scope(pid, &unit)? {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    struct ScopeStarter(Child);

    impl Drop for ScopeStarter {
        fn drop(&mut self) {
            // Also reap the helper if the handler is cancelled during placement.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn pause_before_release(_policy: &OperatorAppPolicy, pid: u32) -> io::Result<()> {
        #[cfg(feature = "test-support")]
        let pause =
            std::env::var_os("SUBC_TEST_LINUX_PAUSE_BEFORE_RELEASE").map(std::path::PathBuf::from);
        #[cfg(not(feature = "test-support"))]
        let pause = None;
        #[cfg(test)]
        let pause = _policy.linux_test_pause.clone().or(pause);
        if let Some(path) = pause {
            // Publish the paused PID atomically. The test either allows the
            // release by creating the sibling .release file or kills us here.
            let temp = path.with_extension("pid-tmp");
            std::fs::write(&temp, pid.to_string())?;
            std::fs::rename(temp, &path)?;
            while !path.with_extension("release").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Ok(())
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn image_digest(reader: impl std::io::Read) -> Result<String, ImageRefusal> {
    crate::operator_apps::checksum_builds::hash_image(reader).map_err(|error| {
        if error.kind() == std::io::ErrorKind::FileTooLarge {
            ImageRefusal::TooLarge
        } else {
            ImageRefusal::InstallUnreadable
        }
    })
}

/// Open the executable at `path` the way a launch will (a local, regular,
/// reparse-free file held against writes) and hash it. The launch
/// check reports from this without copying anything.
#[cfg(windows)]
fn windows_capture(path: &Path) -> Result<(subc_os::ExecutableCapture, String), ImageRefusal> {
    let capture = subc_os::ExecutableCapture::open_local_immutable(path)
        .map_err(|_| ImageRefusal::InstallUnreadable)?;
    let digest = image_digest(capture.file())?;
    Ok((capture, digest))
}

/// The Windows counterpart of the Linux sealed memfd: copy the held bytes of
/// the file at `path` into a new daemon-made file under `folder` and hash
/// the copy while it is held against writes and deletion.
/// The launch then runs the copy, so what runs is exactly what was hashed,
/// whatever happens to the original path or any image cached for it.
#[cfg(windows)]
fn windows_private_copy(
    folder: Option<PathBuf>,
    anchor: Option<PathBuf>,
) -> impl Fn(&Path) -> Result<(subc_os::PrivateExecutableCopy, String), ImageRefusal> + Send + 'static
{
    move |path| {
        let folder = folder.as_deref().ok_or(ImageRefusal::CopyFailed)?;
        let anchor = anchor.as_deref().ok_or(ImageRefusal::CopyFailed)?;
        subc_os::windows_acl::create_private_dir(folder).map_err(|error| {
            tracing::debug!(%error, "app launch copy folder unavailable");
            ImageRefusal::CopyFailed
        })?;
        subc_os::remove_stale_private_copies(folder, STALE_COPY_AGE);
        let capture = subc_os::ExecutableCapture::open_local_immutable(path)
            .map_err(|_| ImageRefusal::InstallUnreadable)?;
        let copy = capture
            .copy_private(
                folder,
                anchor,
                crate::operator_apps::checksum_builds::MAX_APP_IMAGE_BYTES,
            )
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::FileTooLarge {
                    ImageRefusal::TooLarge
                } else {
                    tracing::debug!(%error, "app launch copy failed");
                    ImageRefusal::CopyFailed
                }
            })?;
        let digest = image_digest(copy.file())?;
        Ok((copy, digest))
    }
}

/// Copy folders younger than this are never cleaned up, so a launch still in
/// progress (in this daemon or another sharing the data home) keeps its copy.
#[cfg(windows)]
const STALE_COPY_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// A test-only fault hook for opening the tracking handle on a launched pid.
/// The daemon stops a launch it cannot track; the hook makes that open fail
/// so a test can prove nothing is left running.
#[allow(dead_code)]
#[cfg(windows)]
pub type WindowsTrackFn =
    std::sync::Arc<dyn Fn(u32) -> std::io::Result<Option<subc_os::Process>> + Send + Sync>;

/// The already-running attention request, injected in tests. The default only
/// logs: starting nothing and relaying nothing is the guarantee, and the
/// flash itself is best effort.
#[allow(dead_code)]
#[cfg(windows)]
pub type WindowsFlashFn = std::sync::Arc<dyn Fn(u32) + Send + Sync>;

/// What the Windows launch puts in `creation_flags`: suspended so the child
/// cannot run before it is bound, without a console window, and breaking
/// away so it never joins the daemon's root job (`winbase.h`).
/// Tests can omit the breakaway bit where the sandbox job forbids it: a test
/// handler creates no job, so a plain spawn is already outside one,
/// while production always sets it and fails closed when the job forbids it.
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

#[cfg(windows)]
pub(crate) fn windows_creation_flags(breakaway: bool) -> u32 {
    let mut flags = subc_jobobject::CONTAINMENT_CREATION_FLAGS;
    if breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    flags
}

#[cfg(windows)]
impl ControlHandler {
    /// Call the optional attention hook for an already-running app. Only
    /// Windows has one, and production only logs; Linux does nothing, and
    /// macOS never reaches `already_running`.
    fn flash_running_app(&self, pid: u32) {
        #[cfg(windows)]
        if let Some(flash) = self.windows_flash.as_ref() {
            flash(pid);
            return;
        }
        tracing::debug!(
            pid,
            "app already running; no window-flash primitive in this build"
        );
    }

    /// Open a tracking handle on the launched pid. Tests can fail this step
    /// through `with_test_windows_track` to prove a launch that cannot be
    /// tracked is stopped, never left running.
    fn track_launched_process(&self, pid: u32) -> std::io::Result<Option<subc_os::Process>> {
        #[cfg(windows)]
        if let Some(track) = self.windows_track.as_ref() {
            return track(pid);
        }
        subc_os::Process::open(pid)
    }

    /// Verify a private copy of the executable, create it suspended outside
    /// the daemon's root job with protected process and thread DACLs, check
    /// that protection and the child's mapped image, publish, and resume.
    /// Every failure after the child exists stops it and refuses, and a
    /// failure before that refuses with no child to stop: no process is ever
    /// left running unverified.
    async fn windows_launch_app(
        &self,
        app: &str,
        installed: Option<&Path>,
        arrived: Instant,
        background: bool,
    ) -> Result<StartedApp, AppOpenRefusal> {
        let copies = self.operator_app_policy.windows_launch_copies.clone();
        let anchor = self.operator_app_policy.windows_launch_anchor.clone();
        let verified = select_verified_image_blocking(
            &self.operator_app_policy,
            installed,
            windows_private_copy(copies, anchor),
        )
        .await?;
        self.check_app_open_shutdown(background)?;
        let presence = verified.trust.begin_presence(arrived);
        let pid = self.windows_start_copy(app, verified)?;
        Ok(StartedApp { pid, presence })
    }

    fn windows_start_copy(
        &self,
        app: &str,
        verified: VerifiedImage<subc_os::PrivateExecutableCopy>,
    ) -> Result<u32, AppOpenRefusal> {
        let VerifiedImage {
            image: copy,
            path,
            trust,
        } = verified;
        #[cfg(test)]
        let extra = self
            .windows_app_fixture
            .iter()
            .flat_map(|fixture| fixture.environment.clone())
            .collect::<Vec<_>>();
        #[cfg(not(test))]
        let extra = Vec::new();
        let environment = subc_os::windows_spawn::system_locations()
            .and_then(|system| windows_app_environment(std::env::vars_os(), &system, &extra))
            .map_err(|error| {
                AppOpenRefusal::verification_failed(format!(
                    "the app environment could not be prepared: {error}"
                ))
            })?;
        // `app.open` sends no launch arguments: the wire carries only the app id.
        #[cfg(test)]
        self.windows_spawn_attempts.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        let args = self
            .windows_app_fixture
            .iter()
            .flat_map(|fixture| fixture.args.clone())
            .collect::<Vec<_>>();
        #[cfg(not(test))]
        let args: [std::ffi::OsString; 0] = [];
        let mut child = subc_os::windows_spawn::spawn_app(
            copy.path(),
            args.iter().map(std::ffi::OsString::as_os_str),
            &environment,
            copy.folder(),
            windows_creation_flags(self.operator_app_policy.windows_breakaway),
        )
        .map_err(|error| {
            AppOpenRefusal::verification_failed(format!(
                "installed file {} could not be started: {error}",
                path.display()
            ))
        })?;
        let Some(pid) = child.id() else {
            stop_rejected_app(&mut child);
            return Err(AppOpenRefusal::verification_failed(
                "the launched process has no id",
            ));
        };
        // While the child is suspended: its DACLs must deny same-user
        // tampering, and the image the kernel mapped must be the held copy
        // whose digest was checked. Either failure stops it unresumed.
        if let Err(error) = child
            .verify_protection()
            .and_then(|()| child.verify_app_mitigations())
        {
            stop_rejected_app(&mut child);
            return Err(AppOpenRefusal::verification_failed(format!(
                "launched process {pid} is not protected from other programs: {error}"
            )));
        }
        if !copy.is_image_of(&child).unwrap_or(false) {
            stop_rejected_app(&mut child);
            return Err(AppOpenRefusal::verification_failed(format!(
                "launched process {pid} does not match its verified image"
            )));
        }
        let process = match self.track_launched_process(pid) {
            Ok(Some(process)) => process,
            Ok(None) => {
                stop_rejected_app(&mut child);
                return Err(AppOpenRefusal::verification_failed(format!(
                    "launched process {pid} exited before it could be tracked"
                )));
            }
            Err(error) => {
                stop_rejected_app(&mut child);
                return Err(AppOpenRefusal::verification_failed(format!(
                    "launched process {pid} cannot be tracked: {error}"
                )));
            }
        };
        // Published before the image runs, so a child that connects at once
        // is matched against this entry.
        self.launch_table
            .publish_verified(app, pid, process, None, trust);
        // Resume through the creation thread handle: the protected thread
        // DACL denies reopening it by id. A child that cannot resume is
        // stopped and its published entry retired, so it never matches.
        if let Err(error) = child.resume() {
            drop(self.launch_table.take(app));
            stop_rejected_app(&mut child);
            return Err(AppOpenRefusal::verification_failed(format!(
                "launched process {pid} could not be resumed and was stopped: {error}"
            )));
        }
        // The running app outlives this handle; the launch table keeps its
        // own tracking handle.
        child.disarm_kill_on_drop();
        Ok(pid)
    }

    /// A pipe client is eligible only when its pid is that of a live launch
    /// entry. The stamp records the entry's incarnation at connection time.
    pub(crate) fn observe_windows_launch(
        &self,
        peer: &subc_os::local_peer::CapturedPeer,
    ) -> Option<(crate::operator_apps::OperatorAppStamp, LaunchAdmission)> {
        use subc_os::local_peer::ObservedPeer as OsPeer;
        let app = self.operator_app_policy.app_id()?;
        let OsPeer::Observed(observation) = peer.observation() else {
            return None;
        };
        let (launch, candidate) = self.launch_table.match_windows_launch(
            app,
            observation.pid,
            peer.windows_start_time(),
        )?;
        Some((
            crate::operator_apps::OperatorAppStamp::launch_stamp(
                subc_protocol::peer::OperatorApp::new(app, observation.pid),
                launch,
            ),
            candidate.map_or(LaunchAdmission::Allowed, |candidate| {
                candidate.approval.admission()
            }),
        ))
    }
}

/// Stop a rejected Windows child and wait, at most `STOP_WAIT`, for it to
/// exit: a suspended child that failed verification must not run, and a
/// refusal should not be reported while it still exists. The wait is bounded
/// because the caller holds the launch lock, which untrust also needs.
#[cfg(windows)]
fn stop_rejected_app(child: &mut subc_os::windows_spawn::Child) {
    const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    let kill = child.start_kill();
    let deadline = std::time::Instant::now() + STOP_WAIT;
    while matches!(child.try_wait(), Ok(None)) {
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                pid = child.id(),
                kill = ?kill.err(),
                "a refused app launch did not exit after it was stopped"
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Test-only launch arguments and environment, added after the allowlist.
#[cfg(all(test, windows))]
#[derive(Clone, Debug, Default)]
pub(crate) struct WindowsAppFixture {
    pub args: Vec<std::ffi::OsString>,
    pub environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

/// The environment the Windows app starts with, never the daemon's whole
/// environment. From the daemon's environment it keeps only per-session and
/// per-user values (user name and profile folders, temp folders, locale and
/// processor facts). The system locations (`SystemRoot`, `windir`,
/// `SystemDrive`, `ComSpec`, the program-files and common-files folders,
/// `ProgramData`) come from `system`, which the caller reads from the system
/// (`subc_os::windows_spawn::system_locations`), and PATH names only the
/// Windows system folders under that `SystemRoot`. A per-user environment
/// override therefore cannot redirect those locations. Variables that
/// redirect code loading, such as the WebView2 browser folder, are dropped.
/// The per-user folders are still this user's to change; the app must not
/// load code from them.
#[cfg(windows)]
pub(crate) fn windows_app_environment(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    system: &[(std::ffi::OsString, std::ffi::OsString)],
    extra: &[(std::ffi::OsString, std::ffi::OsString)],
) -> std::io::Result<subc_os::windows_spawn::Environment> {
    const FROM_SESSION: &[&str] = &[
        "APPDATA",
        // The app starts `ck` itself for an update, and both must use one release list.
        // `ck` checks the list's signature whatever the address.
        "CK_RELEASE_INDEX_URL",
        "COMPUTERNAME",
        "HOMEDRIVE",
        "HOMEPATH",
        "LANG",
        "LOCALAPPDATA",
        "NUMBER_OF_PROCESSORS",
        "OS",
        "PATHEXT",
        "PROCESSOR_ARCHITECTURE",
        "TEMP",
        "TMP",
        "TZ",
        "USERDOMAIN",
        "USERNAME",
        "USERPROFILE",
    ];
    let kept = vars
        .into_iter()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                FROM_SESSION
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(name))
            })
        })
        .collect::<Vec<_>>();
    let system_root = system
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("SystemRoot"))
        .map(|(_, root)| PathBuf::from(root));
    let path = system_root
        .map(|root| {
            std::env::join_paths([
                root.join("System32"),
                root.clone(),
                root.join("System32").join("Wbem"),
                subc_os::windows_spawn::powershell_folder(&root),
            ])
            .map_err(std::io::Error::other)
        })
        .transpose()?;
    subc_os::windows_spawn::Environment::from_entries(
        kept,
        system
            .iter()
            .map(|(name, value)| (name.as_os_str(), Some(value.as_os_str())))
            .chain(
                path.as_deref()
                    .map(|path| (std::ffi::OsStr::new("PATH"), Some(path))),
            )
            .chain(
                extra
                    .iter()
                    .map(|(name, value)| (name.as_os_str(), Some(value.as_os_str()))),
            ),
    )
}

#[cfg(test)]
pub(crate) mod tests;
