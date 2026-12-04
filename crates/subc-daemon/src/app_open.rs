//! `app.open`: start a known operator app from its installed location.
//!
//! The decision order is fixed and checked top to bottom: `app_open_not_used`
//! on macOS (which never launches through the daemon) and on platforms without
//! a launcher, `app_open_disabled` when the platform switch is off,
//! `app_unknown` for an app the compiled table does not name,
//! `already_running` while a launch entry is live, `app_not_installed` when
//! the installed file is missing, and only then verification and launch.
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
//! stamped connection. (A Windows stamp records the live entry's incarnation
//! at connection time; nothing revalidates it yet.) So `app.open` is classified
//! `None` in the privileged-operation classifier and neither prompts in
//! `enforce` mode nor logs in `log` mode.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, MutexGuard,
    },
};

/// Filesystem paths only exist on platforms with a launcher; the decision and
/// table code below names locations through `PathBuf` alone.
#[cfg(any(windows, target_os = "linux"))]
use std::path::Path;

use semver::Version;

use crate::{
    control::ControlHandler,
    operator_apps::{AppOpenPlatform, OperatorAppPolicy},
    router::{RouteCtx, RouterError},
    Frame,
};

/// One live-or-recently-live launch slot. At most one entry per app exists.
pub(crate) struct LaunchEntry {
    incarnation: u64,
    pid: u32,
    process: LaunchProcess,
}

enum LaunchProcess {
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

enum LaunchSlot {
    Live(LaunchEntry),
    #[cfg(target_os = "linux")]
    Pending {
        pid: Option<u32>,
        outcome: tokio::sync::watch::Sender<LinuxLaunchPhase>,
    },
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinuxLaunchPhase {
    Pending,
    Live(LiveLaunch),
    Failed,
}

impl LaunchEntry {
    /// Whether the retained handle still reports this exact process alive.
    /// The stored start time must match the current observation, so a pid the
    /// kernel has since handed to another process reads as dead even on
    /// platforms whose handle cannot pin the incarnation by itself.
    fn is_live(&self) -> bool {
        match &self.process {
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
            LaunchProcess::Platform {
                child: Some(mut child),
                ..
            } => {
                let _ = child.try_wait();
            }
            LaunchProcess::Platform { child: None, .. } => {}
            #[cfg(target_os = "linux")]
            LaunchProcess::Linux { outcome, .. } => {
                outcome.send_replace(LinuxLaunchPhase::Failed);
            }
        }
    }

    /// Stop a launch that failed after the child existed but before it could
    /// run: kill the process the daemon still holds, then release it. Used
    /// only on paths that refuse the launch, never on a running app.
    #[cfg(windows)]
    fn stop_rejected(self) {
        let LaunchProcess::Platform { child, .. } = self.process;
        if let Some(mut child) = child {
            let _ = child.kill();
            while matches!(child.try_wait(), Ok(None)) {
                std::thread::yield_now();
            }
        }
        // Dropping `process` closes the retained handle; a suspended child
        // killed above is already gone, and killing an exited child is a
        // harmless error.
    }
}

/// The pid and incarnation of a live launch entry, for replies and stamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LiveLaunch {
    pub incarnation: u64,
    pub pid: u32,
}

/// One launch table for the daemon, behind one leaf lock. No other lock is
/// taken while it is held.
pub(crate) struct LaunchTable {
    inner: Mutex<HashMap<String, LaunchSlot>>,
    next_incarnation: AtomicU64,
}

/// The methods run per platform and in tests: `publish` and friends launch
/// on Windows and Linux, while other builds only exercise them under test.
/// (Check builds without test code would otherwise call the idle ones dead.)
#[allow(dead_code)]
impl LaunchTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            next_incarnation: AtomicU64::new(1),
        }
    }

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
    pub fn match_live_pid(&self, app: &str, pid: u32) -> Option<u64> {
        let live = self.live_entry(app)?;
        (live.pid == pid).then_some(live.incarnation)
    }

    /// Whether `incarnation` is still the live entry for `app`. A later entry
    /// for the same app never revalidates an older stamp.
    pub fn is_live_incarnation(&self, app: &str, incarnation: u64) -> bool {
        self.with_live_incarnation(app, incarnation, || ())
            .is_some()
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
        (entry.incarnation == incarnation).then(commit)
    }

    /// Publish a launch entry, replacing any entry for the app. Callers retire
    /// dead entries through the liveness check first, so a replaced entry was
    /// already retired and its handles are closed here.
    pub fn publish(
        &self,
        app: &str,
        pid: u32,
        process: subc_os::Process,
        child: Option<std::process::Child>,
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
    pub fn retire(&self, app: &str) {
        Self::retire_locked(&mut self.lock(), app);
    }

    /// Subscribe to this app/pid's launch phase, or return None for an
    /// unrelated pid. Pending is visible before releasing the child. Copy
    /// `*receiver.borrow_and_update()` (without retaining the watch guard)
    /// before awaiting `changed()` with the calling operation's timeout. A
    /// failed handoff publishes Failed; a live phase identifies the launch
    /// incarnation, not the socket peer. Verify the peer independently and
    /// use `is_live_incarnation` for the final liveness check.
    #[cfg(target_os = "linux")]
    pub(crate) fn observe_linux_launch(
        &self,
        app: &str,
        pid: u32,
    ) -> Option<tokio::sync::watch::Receiver<LinuxLaunchPhase>> {
        let inner = self.lock();
        match inner.get(app)? {
            LaunchSlot::Pending {
                pid: Some(candidate),
                outcome,
            } if *candidate == pid => Some(outcome.subscribe()),
            LaunchSlot::Live(LaunchEntry {
                pid: candidate,
                process: LaunchProcess::Linux { outcome, .. },
                ..
            }) if *candidate == pid => Some(outcome.subscribe()),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    fn reserve_linux<'a>(&'a self, app: &'a str) -> PendingLaunch<'a> {
        let (outcome, _) = tokio::sync::watch::channel(LinuxLaunchPhase::Pending);
        let mut inner = self.lock();
        debug_assert!(!inner.contains_key(app));
        inner.insert(app.to_owned(), LaunchSlot::Pending { pid: None, outcome });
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

    fn publish(mut self, child: subc_os::linux_app_child::AppChild) -> u32 {
        let mut inner = self.table.lock();
        let slot = inner.get_mut(self.app).expect("launch reservation exists");
        let LaunchSlot::Pending { outcome, .. } = slot else {
            unreachable!("launch reservation is still pending");
        };
        let pid = child.pid();
        let incarnation = self.table.next_incarnation.fetch_add(1, Ordering::Relaxed);
        outcome.send_replace(LinuxLaunchPhase::Live(LiveLaunch { incarnation, pid }));
        *slot = LaunchSlot::Live(LaunchEntry {
            incarnation,
            pid,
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

    pub fn not_installed(message: impl Into<String>) -> Self {
        Self {
            code: subc_control::APP_NOT_INSTALLED,
            message: message.into(),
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
}

/// What the ordered checks decided, before any verification or process starts.
pub(crate) enum AppOpenDecision {
    Refuse(AppOpenRefusal),
    AlreadyRunning { pid: u32 },
    Launch { path: PathBuf },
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
            "this platform never launches apps through the daemon",
        ));
    }
    if !policy.switch_enabled(platform) {
        return AppOpenDecision::Refuse(AppOpenRefusal::disabled(
            "app.open is switched off on this platform",
        ));
    }
    if policy.app_id().is_none_or(|id| id != app) {
        return AppOpenDecision::Refuse(AppOpenRefusal::unknown(format!(
            "no compiled app named {app:?} on this platform"
        )));
    }
    if let Some(live) = table.live_entry(app) {
        // A live entry answers `already_running` even when the installed file
        // has since vanished: the running process is what the caller asked
        // about, and the next call after its exit relaunches and re-checks
        // the install. The daemon starts nothing and relays nothing here.
        return AppOpenDecision::AlreadyRunning { pid: live.pid };
    }
    let Some(path) = policy.installed_path(platform) else {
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
        return AppOpenDecision::Refuse(AppOpenRefusal::not_installed(format!(
            "{} is not installed at {}",
            app,
            path.display()
        )));
    }
    AppOpenDecision::Launch { path }
}
impl ControlHandler {
    /// Serve one `app.open` call: run the ordered checks, then verify and
    /// launch, or report the already-running pid. Like `operator.confirm`
    /// this is probed before the module branch, so any connection can ask;
    /// the launch itself grants nothing, and a shortcut still needs a stamped
    /// connection.
    pub(crate) async fn handle_app_open(
        &self,
        _ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        // One launch at a time per handler: the liveness check in the
        // decision and the later publish must not interleave across
        // concurrent calls, or two calls could both launch and the second
        // publish would orphan the first process. The guard covers the
        // whole call; `app.open` is rare, so refusals sharing it cost
        // nothing.
        let _launch_guard = self.app_open_launch_lock.lock().await;
        let request = match serde_json::from_slice::<subc_control::AppOpenRequest>(&frame.body) {
            Ok(request) => request,
            Err(_) => {
                return Ok(vec![crate::control::control_error_frame(
                    &frame,
                    "invalid_control_body",
                    "malformed app.open body",
                )?]);
            }
        };
        let app = request.app.clone();
        let platform = AppOpenPlatform::current();
        #[cfg(test)]
        let platform = self.app_open_test_platform.unwrap_or(platform);
        match decide_app_open(
            &self.operator_app_policy,
            &self.launch_table,
            platform,
            &app,
        ) {
            AppOpenDecision::Refuse(refusal) => Ok(vec![crate::control::control_error_frame(
                &frame,
                refusal.code,
                refusal.message,
            )?]),
            AppOpenDecision::AlreadyRunning { pid } => {
                // `already_running` starts nothing and relays nothing: on
                // Windows it calls the optional attention hook (production
                // only logs), and nothing at all happens on Linux.
                #[cfg(windows)]
                self.flash_running_app(pid);
                Ok(vec![crate::control::control_response_body_frame(
                    &frame,
                    &subc_control::AppOpenReply::already_running(pid),
                    "app.open",
                )?])
            }
            AppOpenDecision::Launch { path } => {
                let outcome = self.launch_app(&app, &path).await;
                match outcome {
                    Ok(pid) => Ok(vec![crate::control::control_response_body_frame(
                        &frame,
                        &subc_control::AppOpenReply::launched(pid),
                        "app.open",
                    )?]),
                    Err(refusal) => Ok(vec![crate::control::control_error_frame(
                        &frame,
                        refusal.code,
                        refusal.message,
                    )?]),
                }
            }
        }
    }

    async fn launch_app(&self, app: &str, path: &std::path::Path) -> Result<u32, AppOpenRefusal> {
        #[cfg(test)]
        if let Some(launch) = self.app_open_test_launch {
            return launch();
        }
        #[cfg(windows)]
        {
            self.windows_launch_app(app, path).await
        }
        #[cfg(target_os = "linux")]
        {
            self.linux_launch_app(app, path).await
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            // The ordered platform check refuses before launching on these hosts.
            let _ = (app, path);
            Err(AppOpenRefusal::not_used(
                "this platform has no app launcher",
            ))
        }
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug)]
enum LinuxLaunchRefusal {
    IndexMissing,
    IndexSignatureInvalid,
    AssetMissing,
    DigestMissing,
    BelowFloor,
    InstallUnreadable,
    DigestMismatch,
    MemfdExecDenied,
}

#[cfg(any(target_os = "linux", test))]
impl LinuxLaunchRefusal {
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
            Self::BelowFloor => "below_floor: app version does not meet the Linux release floor",
            Self::InstallUnreadable => {
                "install_unreadable: installed app is not a readable regular file"
            }
            Self::DigestMismatch => {
                "digest_mismatch: installed app does not match the signed executable digest"
            }
            Self::MemfdExecDenied => {
                "memfd_exec_denied: could not execute a sealed copy of the app"
            }
        };
        AppOpenRefusal::verification_failed(message)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::{CString, OsString},
        fs::File,
        io::{self, Read, Seek, Write},
        os::{
            fd::AsFd,
            unix::{
                ffi::{OsStrExt, OsStringExt},
                fs::{FileTypeExt, MetadataExt},
            },
        },
        process::{Child, Stdio},
        time::Duration,
    };

    use cortexkit_release_index::{
        linux::{meets_linux_release_floor, read_kept_pair},
        verify_and_parse,
    };
    use rustix::fs::{fcntl_add_seals, memfd_create, open, MemfdFlags, Mode, OFlags, SealFlags};
    use sha2::{Digest, Sha256};
    use subc_os::linux_app_child::PendingAppChild;

    use super::{AppOpenRefusal, ControlHandler, LinuxLaunchRefusal, OperatorAppPolicy, Path};
    use LinuxLaunchRefusal::*;

    const SCOPE_BUDGET: Duration = Duration::from_secs(2);
    const EXEC_STATUS_BUDGET: Duration = Duration::from_secs(3);

    impl ControlHandler {
        pub(super) async fn linux_launch_app(
            &self,
            app: &str,
            path: &Path,
        ) -> Result<u32, AppOpenRefusal> {
            let policy = &self.operator_app_policy;
            let image = verified_image(policy, path).map_err(LinuxLaunchRefusal::refusal)?;
            #[cfg(feature = "test-support")]
            if std::env::var_os("SUBC_TEST_LINUX_WRITE_AFTER_SEAL")
                .is_some_and(|value| value == "1")
            {
                let flags = OFlags::WRONLY
                    | OFlags::APPEND
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC
                    | OFlags::NONBLOCK;
                let fd = open(path, flags, Mode::empty())
                    .map_err(|error| handoff_error(error.into()))?;
                File::from(fd).write_all(b"!").map_err(handoff_error)?;
            }
            let argv = [CString::new(app).map_err(|error| handoff_error(error.into()))?];
            let envp = app_environment(std::env::vars_os()).map_err(handoff_error)?;
            let reservation = self.launch_table.reserve_linux(app);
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

            let live = child.into_live().map_err(handoff_error)?;
            Ok(reservation.publish(live))
        }
    }

    fn handoff_error(error: io::Error) -> AppOpenRefusal {
        tracing::debug!(%error, "Linux app handoff failed");
        MemfdExecDenied.refusal()
    }

    fn verified_image(policy: &OperatorAppPolicy, path: &Path) -> Result<File, LinuxLaunchRefusal> {
        let root = policy
            .linux_release_index_dir
            .as_ref()
            .ok_or(IndexMissing)?;
        let pair = read_kept_pair(root).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => IndexMissing,
            _ => IndexSignatureInvalid,
        })?;
        let verify = || {
            #[cfg(test)]
            if let Some(key) = &policy.linux_test_key {
                return cortexkit_release_index::verify_and_parse_with_key(
                    &pair.bytes,
                    &pair.signature,
                    key,
                );
            }
            verify_and_parse(&pair.bytes, &pair.signature)
        };
        let index = verify().map_err(|_| IndexSignatureInvalid)?;
        let id = policy.linux_release_index_identity().ok_or(AssetMissing)?;
        let target = match std::env::consts::ARCH {
            "x86_64" => "linux-x64",
            "aarch64" => "linux-arm64",
            _ => return Err(AssetMissing),
        };
        let component = index.components.get(id).ok_or(AssetMissing)?;
        let asset = component
            .assets
            .get(target)
            .and_then(|assets| assets.get(id))
            .ok_or(AssetMissing)?;
        let digest = asset.executable_sha256.as_deref().ok_or(DigestMissing)?;
        if !meets_linux_release_floor(component.version.as_deref(), &policy.linux_floor) {
            return Err(BelowFloor);
        }
        sealed_copy(path, digest)
    }

    fn sealed_copy(path: &Path, digest: &str) -> Result<File, LinuxLaunchRefusal> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let mut installed =
            File::from(open(path, flags, Mode::empty()).map_err(|_| InstallUnreadable)?);
        if !installed
            .metadata()
            .map_err(|_| InstallUnreadable)?
            .is_file()
        {
            return Err(InstallUnreadable);
        }

        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let fd = match memfd_create(c"alfonso-desktop", flags | MemfdFlags::EXEC) {
            Err(rustix::io::Errno::INVAL) => memfd_create(c"alfonso-desktop", flags),
            result => result,
        }
        .map_err(|_| MemfdExecDenied)?;
        let mut image = File::from(fd);
        let mut buf = [0; 32 * 1024];
        loop {
            let len = match installed.read(&mut buf) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result.map_err(|_| InstallUnreadable)?,
            };
            if len == 0 {
                break;
            }
            image.write_all(&buf[..len]).map_err(|_| MemfdExecDenied)?;
        }
        fcntl_add_seals(
            &image,
            SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
        )
        .map_err(|_| MemfdExecDenied)?;
        image.rewind().map_err(|_| MemfdExecDenied)?;
        let mut hash = Sha256::new();
        io::copy(&mut image, &mut hash).map_err(|_| MemfdExecDenied)?;
        if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(digest) {
            return Err(DigestMismatch);
        }
        Ok(image)
    }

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
                    );
                allowed.then(|| {
                    let mut assignment = name.into_vec();
                    assignment.push(b'=');
                    assignment.extend(value.into_vec());
                    CString::new(assignment).map_err(io::Error::from)
                })
            })
            .collect()
    }

    pub(super) fn trusted_busctl(paths: &[&Path]) -> Option<std::path::PathBuf> {
        paths.iter().find_map(|path| {
            let resolved = path.canonicalize().ok()?;
            // Validate from the root down: a writable parent could otherwise
            // replace a child after that child's ownership was checked.
            let chain = resolved.ancestors().collect::<Vec<_>>();
            for entry in chain.into_iter().rev() {
                let metadata = entry.symlink_metadata().ok()?;
                if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                    return None;
                }
                if entry == resolved {
                    if !metadata.is_file() || metadata.mode() & 0o111 == 0 {
                        return None;
                    }
                } else if !metadata.is_dir() {
                    return None;
                }
            }
            Some(resolved)
        })
    }

    pub(super) fn scope_command(busctl: &Path, unit: &str, pid: u32) -> std::process::Command {
        let mut command = std::process::Command::new(busctl);
        command
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .args([
                "--user",
                "--timeout=2s",
                "call",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartTransientUnit",
                "ssa(sv)a(sa(sv))",
                unit,
                "fail",
                "1",
                "PIDs",
                "au",
                "1",
                &pid.to_string(),
                "0",
            ]);
        command
    }

    async fn place_in_scope(pid: u32) -> io::Result<()> {
        let bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
        let runtime = std::env::var_os("XDG_RUNTIME_DIR");
        // An explicitly isolated runtime directory must not fall through to
        // a real bus under /run/user when the test or session has no bus.
        if bus.is_none()
            && runtime.as_ref().is_some_and(|path| {
                !Path::new(path)
                    .join("bus")
                    .metadata()
                    .is_ok_and(|info| info.file_type().is_socket())
            })
        {
            return Ok(());
        }
        let Some(busctl) =
            trusted_busctl(&[Path::new("/usr/bin/busctl"), Path::new("/bin/busctl")])
        else {
            return Ok(());
        };
        let unit = format!("cortexkit-alfonso-desktop-{pid}.scope");
        let mut command = scope_command(&busctl, &unit, pid);
        if let Some(address) = bus {
            command.env("DBUS_SESSION_BUS_ADDRESS", address);
        }
        if let Some(path) = runtime {
            command.env("XDG_RUNTIME_DIR", path);
        }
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
        let cgroup = format!("/proc/{pid}/cgroup");
        loop {
            if std::fs::read_to_string(&cgroup)?
                .lines()
                .any(|line| line.rsplit('/').next() == Some(&unit))
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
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

/// The request passed to the injected Windows check, beside the held
/// capture: the publisher the file's signature must name, the floor its
/// signed version must meet, and the installed path. The check receives the
/// held capture and must read that, never reopen `path`, which is for
/// messages only. Production carries no verifier yet and fails closed.
///
/// Public like `crate::operator_apps::TestOperatorAppPolicy`: it crosses
/// the test-support boundary in `with_test_windows_verifier`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct WindowsVerifyRequest {
    pub app: String,
    pub publisher: Option<String>,
    pub floor: Version,
    pub path: PathBuf,
}

/// The Windows signature check, injected in tests. It answers the verified
/// version string or the reason verification failed; the daemon enforces the
/// floor itself on the returned version, so a below-floor binary is refused
/// even when the checker passes it through. The check runs on the held
/// capture; the test hook may ignore the handle. Production builds carry no
/// checker: with the publisher unset, the production table never reaches
/// verification, so an unverified binary never launches.
#[allow(dead_code)]
#[cfg(windows)]
pub type WindowsVerifyFn = std::sync::Arc<
    dyn Fn(&subc_os::ExecutableCapture, &WindowsVerifyRequest) -> Result<String, String>
        + Send
        + Sync,
>;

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

    /// Verify the held file's signature and floor. With no checker configured
    /// verification fails closed: an unverified binary never launches, so a
    /// substitution, a wrong publisher, an unsigned binary and a below-floor
    /// binary are all refused with `app_verification_failed` and stamp
    /// nothing. The check runs on the held capture; production carries no
    /// checker and fails closed here.
    fn verify_windows_image(
        &self,
        capture: &subc_os::ExecutableCapture,
        request: WindowsVerifyRequest,
    ) -> Result<String, AppOpenRefusal> {
        #[cfg(windows)]
        if let Some(verify) = self.windows_verify.as_ref() {
            let version = verify(capture, &request).map_err(AppOpenRefusal::verification_failed)?;
            if !crate::operator_apps::meets_release_floor(Some(&version), &request.floor) {
                return Err(AppOpenRefusal::verification_failed(format!(
                    "verified version {version} is below the release floor"
                )));
            }
            return Ok(version);
        }
        Err(AppOpenRefusal::verification_failed(format!(
            "this build carries no Authenticode verifier for {}",
            request.app
        )))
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

    /// Verify, launch suspended outside the daemon's root job, compare the image
    /// identity, and resume or refuse. Every failure after the child exists
    /// stops it and refuses, and a failure before that refuses with no child
    /// to stop: no process is ever left running unverified, and
    /// a substitution of the path or a parent directory between verification
    /// and process creation fails the image comparison and stamps nothing.
    async fn windows_launch_app(&self, app: &str, path: &Path) -> Result<u32, AppOpenRefusal> {
        use std::os::windows::process::CommandExt as _;

        // Pin the installed file with read sharing only: no write or delete
        // sharing, so the name cannot be renamed or replaced while held. The
        // canonicalization plus double open inside rejects a swapped leaf
        // before anything runs.
        let capture = subc_os::ExecutableCapture::open(path).map_err(|error| {
            AppOpenRefusal::not_installed(format!(
                "installed file {} cannot be opened: {error}",
                path.display()
            ))
        })?;
        let request = WindowsVerifyRequest {
            app: app.to_owned(),
            publisher: self
                .operator_app_policy
                .windows_publisher()
                .map(str::to_owned),
            floor: self.operator_app_policy.release_floor().clone(),
            path: path.to_path_buf(),
        };
        // The signature and floor are checked on the held capture, before
        // any process exists.
        let _verified_version = self.verify_windows_image(&capture, request)?;
        let mut command = std::process::Command::new(capture.path());
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // `creation_flags` replaces the whole mask; the composition lives
        // in `windows_creation_flags` so tests can pin every bit.
        command.creation_flags(windows_creation_flags(
            self.operator_app_policy.windows_breakaway,
        ));
        // `app.open` sends no launch arguments: the wire carries only the app id.
        #[cfg(test)]
        self.windows_spawn_attempts.fetch_add(1, Ordering::Relaxed);
        let mut child = subc_os::child_spawn::spawn(&mut command).map_err(|error| {
            AppOpenRefusal::verification_failed(format!(
                "installed file {} could not be started: {error}",
                path.display()
            ))
        })?;
        let pid = child.id();
        // Bind the spawn handle while the child is still suspended: the file
        // stays pinned across process creation, and the capture's identity is
        // tied to the process handle returned by spawn, never a reopened pid.
        let image = match capture.bind(&child) {
            Ok(image) => image,
            Err(error) => {
                stop_rejected_child(&mut child);
                return Err(AppOpenRefusal::verification_failed(format!(
                    "launched process {pid} could not be bound to its image: {error}"
                )));
            }
        };
        // Compare the new process's image with the held handle. The disk
        // identity must still name the verified file object, checked while
        // the child is suspended and pinned to its start time on both sides,
        // so a pid reused after exit can never pass. A mismatch stops the
        // child and refuses: the replacement is never resumed and never
        // stamped.
        if !matches!(
            image.agreement(image.start_time()),
            subc_os::ImageAgreement::Match(_)
        ) {
            stop_rejected_child(&mut child);
            return Err(AppOpenRefusal::verification_failed(format!(
                "launched process {pid} does not match its verified image"
            )));
        }
        let process = match self.track_launched_process(pid) {
            Ok(Some(process)) => process,
            Ok(None) => {
                stop_rejected_child(&mut child);
                return Err(AppOpenRefusal::verification_failed(format!(
                    "launched process {pid} exited before it could be tracked"
                )));
            }
            Err(error) => {
                stop_rejected_child(&mut child);
                return Err(AppOpenRefusal::verification_failed(format!(
                    "launched process {pid} cannot be tracked: {error}"
                )));
            }
        };
        // Published before the image runs, so a child that connects at once
        // is matched against this entry.
        self.launch_table.publish(app, pid, process, Some(child));
        // Resume the verified child. A child that cannot resume is stopped and
        // its published entry retired, so it never matches: nothing unverified
        // ever runs.
        if let Err(error) = subc_jobobject::resume_main_thread(pid) {
            if let Some(entry) = self.launch_table.take(app) {
                entry.stop_rejected();
            }
            return Err(AppOpenRefusal::verification_failed(format!(
                "launched process {pid} could not be resumed and was stopped: {error}"
            )));
        }
        Ok(pid)
    }

    /// A pipe client is eligible only when its pid is that of a live launch
    /// entry. The stamp records the entry's incarnation at connection time.
    pub(crate) fn stamp_windows_launch(
        &self,
        peer: &subc_os::local_peer::CapturedPeer,
    ) -> Option<crate::operator_apps::OperatorAppStamp> {
        if !self.operator_app_policy.windows_enabled {
            return None;
        }
        self.config_windows_launch_identity(peer)
    }

    /// Review identity is independent of the shortcut-delivery switch. The
    /// retained verified launch incarnation must still match the pipe client.
    #[cfg(windows)]
    pub(crate) fn config_windows_launch_identity(
        &self,
        peer: &subc_os::local_peer::CapturedPeer,
    ) -> Option<crate::operator_apps::OperatorAppStamp> {
        use subc_os::local_peer::ObservedPeer as OsPeer;
        let app = self.operator_app_policy.app_id()?;
        let OsPeer::Observed(observation) = peer.observation() else {
            return None;
        };
        let incarnation = self.launch_table.match_live_pid(app, observation.pid)?;
        Some(crate::operator_apps::OperatorAppStamp::launch_stamp(
            subc_protocol::peer::OperatorApp::new(app, observation.pid),
            peer.clone(),
            incarnation,
        ))
    }
}

/// Stop a rejected Windows child synchronously: a suspended or freshly bound
/// child that failed verification must not run, and relying on drop to reap
/// it would report a failure while the process still exists.
#[cfg(windows)]
fn stop_rejected_child(child: &mut std::process::Child) {
    let _ = child.kill();
    while matches!(child.try_wait(), Ok(None)) {
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests;
