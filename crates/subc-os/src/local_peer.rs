//! Who is at the other end of an accepted local-endpoint connection: a
//! Unix-domain socket on macOS and Linux, a named-pipe client on Windows.
//!
//! Unlike [`crate::socket_peer`], which searches process tables for the holder
//! of a loopback TCP socket, peer identity comes from kernel primitives tied
//! to the accepted connection. Optional code metadata is derived from that
//! captured identity:
//!
//! - macOS: the `LOCAL_PEERTOKEN` audit token. `uid` is the token's effective
//!   uid. The guest code for the token (`SecCodeCopyGuestWithAttributes`)
//!   gives `exe`, its path, and `signing_id`, its signing identifier, which is
//!   reported only when `SecCodeCheckValidity` with no requirement passes.
//! - Linux: `SO_PEERPIDFD` (kernel 6.5 and later) and the `SO_PEERCRED` uid
//!   and pid. `exe` is read from `/proc/<pid>/exe` while the pidfd is held, and
//!   kept only if the pidfd still reports the process alive after the read, so
//!   a pid reused after the peer exited cannot lend its executable. Without
//!   `SO_PEERPIDFD` the peer is [`ObservedPeer::Unobserved`]: the credentials
//!   alone cannot pin the process the pid names. A caller that launched the
//!   process itself can still use [`LinuxSocketPeer`]'s credentials; see
//!   [`LinuxSocketPeer::handle_unsupported`]. There is no `signing_id`.
//! - Windows: `GetNamedPipeClientProcessId` on a local pipe client, then a
//!   handle on that pid opened with `PROCESS_QUERY_LIMITED_INFORMATION`: `sid`
//!   is the user SID of its token and `exe` comes from
//!   `QueryFullProcessImageNameW`. A client on another machine is never
//!   observed. There is no `signing_id`.
//!
//! If the user (uid or SID) cannot be read, the peer is unobserved. If only
//! `exe` or `signing_id` cannot be read, that value alone is absent.
//!
//! An observation describes the peer; it is not an authorization decision.

use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::pidfd_alive;
#[cfg(target_os = "linux")]
pub use linux::{peer_handle_unsupported, socket_peer};
mod confinement;
#[cfg(target_os = "macos")]
mod macos;
pub use confinement::{loopback_peer_confined, Confinement};
#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests;

#[cfg(all(target_os = "macos", feature = "test-support"))]
pub mod fixture;

/// The result of observing the peer of an accepted local connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObservedPeer {
    /// The platform lacks the primitive, or the peer's user could not be read.
    Unobserved,
    /// The kernel named the peer process and its user.
    Observed(PeerObservation),
}

/// What the kernel reported about an observed peer process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerObservation {
    /// The peer's user: a uid on macOS and Linux, a SID on Windows.
    pub user: PeerUser,
    /// The peer's process id as the kernel recorded it for this connection.
    pub pid: u32,
    /// The peer's executable path, absent when it could not be read.
    pub exe: Option<PathBuf>,
    /// The peer's code-signing identifier (macOS only), present only when its
    /// signature passed `SecCodeCheckValidity`.
    pub signing_id: Option<String>,
}

/// The user a peer runs as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerUser {
    /// Effective uid (macOS, from the audit token) or uid (Linux, from
    /// `SO_PEERCRED`).
    Uid(u32),
    /// The user SID of the peer process's token, in `S-1-…` string form.
    Sid(String),
}

/// An accept-time observation that may carry a private audit token for macOS
/// code verification. Advisory fields alone cannot create that token.
#[derive(Clone)]
#[non_exhaustive]
pub struct CapturedPeer {
    observation: ObservedPeer,
    #[cfg(target_os = "macos")]
    token: Option<macos::AuditToken>,
    #[cfg(target_os = "linux")]
    linux_peer: Option<std::sync::Arc<LinuxSocketPeer>>,
    /// The creation time of the process that opened the pipe, read at
    /// accept through the handle used to observe it, and only when that
    /// process already existed when the connection was accepted.
    #[cfg(windows)]
    windows_start_time: Option<u64>,
}

/// Linux socket credentials and the kernel handle for the process that connected.
/// A numeric PID is only a lookup key: by itself it cannot authenticate a peer,
/// because a process that ended leaves its PID to another one.
#[cfg(target_os = "linux")]
pub struct LinuxSocketPeer {
    pid: u32,
    uid: u32,
    pidfd: Option<std::os::fd::OwnedFd>,
    /// The kernel answered that it has no `SO_PEERPIDFD`, as before Linux 6.5.
    handle_unsupported: bool,
    /// Only without `SO_PEERPIDFD`: a handle opened from the recorded pid when
    /// the connection was accepted, and the start time that process had.
    opened_at_accept: Option<(std::os::fd::OwnedFd, u64)>,
}

#[cfg(target_os = "linux")]
impl LinuxSocketPeer {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// The retained `SO_PEERPIDFD`, if available. Never opened from the PID.
    pub fn pidfd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        self.pidfd.as_ref().map(AsFd::as_fd)
    }

    /// Whether there is no [`Self::pidfd`] because the kernel has no such
    /// option (`ENOPROTOOPT`), and not because reading it failed. Only then may
    /// a caller fall back to the credentials, and it must prove by itself that
    /// the PID still named the same process when the connection was made.
    pub fn handle_unsupported(&self) -> bool {
        self.handle_unsupported
    }

    /// A handle of the process that connected, for asking the system about it:
    /// the kernel's own, or else the one opened at accept with the start time
    /// to compare. The second kind recognizes no app; use [`Self::pidfd`] there.
    pub(crate) fn process_handle(&self) -> Option<(std::os::fd::BorrowedFd<'_>, Option<u64>)> {
        use std::os::fd::AsFd;
        if let Some(pidfd) = self.pidfd() {
            return Some((pidfd, None));
        }
        let (pidfd, start_time) = self.opened_at_accept.as_ref()?;
        Some((pidfd.as_fd(), Some(*start_time)))
    }
}

impl std::fmt::Debug for CapturedPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedPeer")
            .field("observation", &self.observation)
            .finish_non_exhaustive()
    }
}

impl From<ObservedPeer> for CapturedPeer {
    fn from(observation: ObservedPeer) -> Self {
        Self {
            observation,
            #[cfg(target_os = "macos")]
            token: None,
            #[cfg(target_os = "linux")]
            linux_peer: None,
            #[cfg(windows)]
            windows_start_time: None,
        }
    }
}

/// A signature check's closed result. Only `Satisfied` is affirmative;
/// missing primitives, invalid requirements and read errors fail closed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodeRequirementOutcome {
    /// The running code satisfies the requirement and uses hardened runtime.
    Satisfied(VerifiedCode),
    /// The code or its signature does not meet the policy.
    NotSatisfied,
    /// The platform could not establish the claim.
    Unverifiable(CodeVerificationError),
}

/// Metadata copied from the signature-validated code, never a reopened path.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerifiedCode {
    /// `CFBundleShortVersionString` from the validated signing information.
    pub short_version: Option<String>,
}

/// Why verification could not establish a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodeVerificationError {
    UnsupportedPlatform,
    MissingAuditToken,
    FrameworkUnavailable,
    InvalidRequirement,
    GuestUnavailable,
    SigningInformationUnavailable,
    ValidityCheckFailed(i32),
}

impl CapturedPeer {
    pub fn observation(&self) -> &ObservedPeer {
        &self.observation
    }

    /// The pipe opener's process creation time captured at accept, if it
    /// could be read and the process predates the connection. A later
    /// process that reused the pid has a different creation time.
    #[cfg(windows)]
    pub fn windows_start_time(&self) -> Option<u64> {
        self.windows_start_time
    }

    /// Set the captured creation time, for tests that build a capture from
    /// an observation.
    #[cfg(all(windows, feature = "test-support"))]
    pub fn with_windows_start_time(mut self, start_time: Option<u64>) -> Self {
        self.windows_start_time = start_time;
        self
    }

    /// Kernel socket evidence, separate from the advisory observation. On an
    /// older kernel the credentials can be present without a pidfd.
    #[cfg(target_os = "linux")]
    pub fn linux_socket_peer(&self) -> Option<&LinuxSocketPeer> {
        self.linux_peer.as_deref()
    }

    /// A Linux peer with these credentials and no handle, for tests about
    /// accounts that the test can't become.
    #[cfg(all(target_os = "linux", feature = "test-support"))]
    pub fn with_linux_credentials(pid: u32, uid: u32, handle_unsupported: bool) -> Self {
        Self {
            linux_peer: Some(std::sync::Arc::new(LinuxSocketPeer {
                pid,
                uid,
                pidfd: None,
                handle_unsupported,
                opened_at_accept: None,
            })),
            ..ObservedPeer::Unobserved.into()
        }
    }

    /// Whether this capture can be submitted for macOS code verification.
    pub fn has_audit_token(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self.token.is_some();
        #[cfg(not(target_os = "macos"))]
        false
    }

    /// Resolve the advisory path and signing identifier from the captured
    /// audit token. This may access disk or block in Security.framework; do
    /// not call it inline in a listener or on an async runtime worker.
    #[cfg(target_os = "macos")]
    pub fn observe_code(&self) -> ObservedPeer {
        macos::observe_code(self, ForcedFailures::default())
    }

    /// Evaluate a code-signing requirement against the captured peer token.
    /// Hardened runtime is also required. Repeating this check revalidates the
    /// same process incarnation; neither a pid nor a path is accepted as proof.
    pub fn check_code_requirement(&self, requirement: &str) -> CodeRequirementOutcome {
        #[cfg(target_os = "macos")]
        return macos::check_requirement(self.token, requirement);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = requirement;
            CodeRequirementOutcome::Unverifiable(CodeVerificationError::UnsupportedPlatform)
        }
    }

    /// Proves that the process named by the captured audit token satisfies the
    /// requirement and runtime rules, and that its matching on-disk app bundle
    /// passes strict resource and nested-code validation at the time of check.
    #[cfg(target_os = "macos")]
    pub fn check_sealed_app(&self, requirement: &str) -> Result<SignedAppBundle, AppBundleError> {
        macos::check_sealed_app(self.token, requirement, None)
    }

    /// Checks the running process named by the captured audit token, not the
    /// current occupant of a PID. A successful result pins its running slice
    /// and verifies the runtime rules and matching on-disk bundle seal.
    /// `None` means the verifier did not identify the process as this dev app.
    #[cfg(target_os = "macos")]
    pub fn check_dev_app(
        &self,
        identifier: &str,
    ) -> Option<Result<SignedAppBundle, AppBundleError>> {
        macos::check_dev_app(self.token, identifier, None)
    }

    /// [`Self::check_sealed_app`], reusing a static bundle-seal verdict that
    /// `verdicts` kept from an earlier check of the same unchanged bundle.
    /// The running process is still validated against the requirement on
    /// every call; see [`SealVerdicts`] for what may be reused.
    #[cfg(target_os = "macos")]
    pub fn check_sealed_app_reusing(
        &self,
        requirement: &str,
        verdicts: &mut dyn SealVerdicts,
    ) -> Result<SignedAppBundle, AppBundleError> {
        macos::check_sealed_app(self.token, requirement, Some(verdicts))
    }

    /// [`Self::check_dev_app`], reusing a static bundle-seal verdict as
    /// [`Self::check_sealed_app_reusing`] does.
    #[cfg(target_os = "macos")]
    pub fn check_dev_app_reusing(
        &self,
        identifier: &str,
        verdicts: &mut dyn SealVerdicts,
    ) -> Option<Result<SignedAppBundle, AppBundleError>> {
        macos::check_dev_app(self.token, identifier, Some(verdicts))
    }

    /// Resolve the executable of the process named by the captured audit
    /// token. This is descriptive prompt text, not an authorization decision.
    #[cfg(target_os = "macos")]
    pub fn running_executable(&self) -> Option<std::path::PathBuf> {
        macos::running_executable(self.token?)
    }

    /// Bundle ID claimed by the local peer's enclosing app, read from its
    /// on-disk Info.plist without validating any signature. This metadata
    /// may be spoofed or change on disk. Use it only to select additional
    /// verification, never to grant access or attach an identity. The plist
    /// read can block; call this from a blocking context.
    #[cfg(target_os = "macos")]
    pub fn advisory_bundle_identifier(&self) -> Option<String> {
        macos::advisory_bundle_identifier(self.token?)
    }
}

/// Signing metadata copied from the verified app, not from a separately
/// opened Info.plist. A cdhash identifies one architecture's CodeDirectory.
#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignedAppBundle {
    pub cdhash: [u8; 20],
    pub short_version: Option<String>,
    pub build_time: Option<String>,
}

/// Successful static bundle-seal verdicts that a caller keeps between checks
/// of a running app, so an unchanged bundle is not hashed again on every
/// check.
///
/// A check of a running app has two parts. The dynamic part validates the
/// live process named by the audit token against the requirement and ties
/// its kernel-recorded code hash (cdhash) to the code on disk; it is cheap and
/// runs on every call. The static part validates the whole bundle on disk:
/// every sealed resource, nested code, hardened runtime and entitlements. It
/// hashes every file, and is the only part a verdict can stand in for.
///
/// The checker passes the bundle path and a [`BundleFingerprint`] taken
/// before the static part. It reuses a verdict only when the implementation
/// returns one for that path and fingerprint and the verdict's cdhash equals
/// the running code's. It offers a verdict to [`Self::store`] only when the
/// bundle had no change in the two seconds before verification began (see
/// [`BundleFingerprint::changed_since`]) and a second fingerprint taken after
/// verification equals the first. Failed checks are never offered.
///
/// The implementation must key verdicts on everything else its caller
/// compares, such as the requirement, and should bound their age.
#[cfg(target_os = "macos")]
pub trait SealVerdicts {
    /// A verdict previously stored for `bundle` with exactly this fingerprint.
    fn reuse(
        &mut self,
        bundle: &std::path::Path,
        fingerprint: &BundleFingerprint,
    ) -> Option<SignedAppBundle>;

    /// Keep a verdict from a full static verification of an unchanged bundle.
    fn store(
        &mut self,
        bundle: &std::path::Path,
        fingerprint: BundleFingerprint,
        verdict: &SignedAppBundle,
    );

    /// Called just before a full static verification of `bundle` starts.
    fn verifying(&mut self, bundle: &std::path::Path) {
        let _ = bundle;
    }
}

#[cfg(target_os = "macos")]
pub use crate::bundle_fingerprint::BundleFingerprint;

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AppBundleError {
    VerifierUnavailable,
    NotAppBundle,
    WrongIdentifier,
    InvalidSignature,
    HardenedRuntimeRequired,
    ForbiddenEntitlement(&'static str),
    InvalidBundleSeal,
    InvalidNestedSeal,
    UnpinnedNestedLayout {
        item: String,
        count: usize,
        kind: &'static str,
    },
}

#[cfg(target_os = "macos")]
impl AppBundleError {
    pub fn message(self) -> String {
        match self {
            Self::VerifierUnavailable => "macOS could not verify the code signature.".into(),
            Self::NotAppBundle => "Select a macOS .app bundle.".into(),
            Self::WrongIdentifier => "The code signature has the wrong signing identifier.".into(),
            Self::InvalidSignature => "The app does not have a valid code signature.".into(),
            Self::HardenedRuntimeRequired => "The app must be signed with hardened runtime.".into(),
            Self::ForbiddenEntitlement(name) => {
                format!("The app's signature must not include {name}.")
            }
            Self::InvalidBundleSeal => {
                "The app's signed bundle seal is invalid; check its resources and nested code."
                    .into()
            }
            Self::InvalidNestedSeal => {
                "Nested code does not match the exact hash recorded in the signed bundle seal."
                    .into()
            }
            Self::UnpinnedNestedLayout { item, count, kind } => {
                format!("Nested code {item} has {count} {kind}; the seal pins only one.")
            }
        }
    }
}

/// Proves the current on-disk .app has a valid signature for `identifier`,
/// meets the runtime rules, and matches its resource and nested-code seal.
/// This checks no running process; callers must pin the returned hash, not
/// authorize whatever happens to occupy the path later.
#[cfg(target_os = "macos")]
pub fn check_dev_app_bundle(
    path: &std::path::Path,
    identifier: &str,
) -> Result<SignedAppBundle, AppBundleError> {
    macos::check_dev_app_bundle(path, identifier)
}

/// Proves the current on-disk .app satisfies `requirement` and the runtime
/// rules, and that none of its programs or other files changed since it was
/// signed: the checks a connected app gets, for one that isn't running. The
/// files can change after this returns, so check right before using them.
#[cfg(target_os = "macos")]
pub fn check_app_bundle(
    path: &std::path::Path,
    requirement: &str,
) -> Result<SignedAppBundle, AppBundleError> {
    macos::check_app_bundle(path, requirement)
}

/// Capture peer facts at accept and, on macOS, retain the private audit token
/// for later code verification.
#[cfg(unix)]
pub fn capture_unix_peer(socket: &impl std::os::fd::AsFd) -> CapturedPeer {
    #[cfg(target_os = "macos")]
    return macos::capture(socket.as_fd(), ForcedFailures::default());
    #[cfg(target_os = "linux")]
    return linux::capture(socket.as_fd(), ForcedFailures::default()).0;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    observe_unix_peer(socket).into()
}

/// Capture kernel peer facts without consulting macOS Security.framework.
/// On macOS only the audit-token uid and pid are observed at this point.
#[cfg(unix)]
pub fn capture_unix_peer_credentials(socket: &impl std::os::fd::AsFd) -> CapturedPeer {
    #[cfg(target_os = "macos")]
    return macos::capture_credentials(socket.as_fd(), ForcedFailures::default());
    #[cfg(not(target_os = "macos"))]
    capture_unix_peer(socket)
}

/// Capture the authorization peer and, separately, the kernel PID for route
/// diagnostics. The diagnostic PID alone must not be used to recognize an
/// operator app or make any trust decision.
#[cfg(unix)]
pub fn capture_unix_peer_with_diagnostic_pid(
    socket: &impl std::os::fd::AsFd,
) -> (CapturedPeer, Option<u32>) {
    #[cfg(target_os = "linux")]
    return linux::capture(socket.as_fd(), ForcedFailures::default());
    #[cfg(not(target_os = "linux"))]
    {
        use std::os::fd::AsRawFd;
        (
            capture_unix_peer_credentials(socket),
            unix_peer_pid(socket.as_fd().as_raw_fd()),
        )
    }
}

#[cfg(unix)]
pub(crate) fn unix_peer_pid(socket: std::os::fd::RawFd) -> Option<u32> {
    #[cfg(target_os = "linux")]
    return linux::peer_pid(socket);
    #[cfg(target_os = "macos")]
    return macos::peer_pid(socket);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = socket;
        None
    }
}

/// Diagnostic identity for the process that opened a local endpoint. The
/// PID and name are advisory and must never be used for authorization.
#[derive(Debug, Clone)]
pub struct DiagnosticProcess {
    pid: u32,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    start: Option<u64>,
    #[cfg(windows)]
    process: Option<std::sync::Arc<std::os::windows::io::OwnedHandle>>,
}

impl DiagnosticProcess {
    /// Capture process identity at accept so a later name lookup can reject
    /// a process that reused the opener's PID.
    pub fn capture(pid: u32) -> Self {
        Self {
            pid,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            start: crate::start_time(pid),
            #[cfg(windows)]
            process: windows::open_diagnostic_process(pid).map(std::sync::Arc::new),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// When the captured process started, in the unit of [`crate::start_time`].
    /// Together with the number it tells the process from a later one that got
    /// the same number. `None` if it couldn't be read.
    pub fn start_time(&self) -> Option<u64> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self.start;
        #[cfg(windows)]
        {
            // The open handle keeps the number from being used again.
            self.process.as_ref()?;
            crate::start_time(self.pid)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        None
    }

    /// Read the path of the program it runs, if the opener is still alive and
    /// its program is readable.
    pub fn executable(&self) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        let path = std::fs::read_link(format!("/proc/{}/exe", self.pid)).ok()?;
        #[cfg(target_os = "macos")]
        let path = crate::socket_peer::program_path(i32::try_from(self.pid).ok()?)?;

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return (self.start? == crate::start_time(self.pid)?).then_some(path);
        #[cfg(windows)]
        return windows::program_path(self.process.as_deref()?);
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        None
    }

    /// Read the current short name, if the opener is still alive and readable.
    pub fn short_name(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        let name = {
            let bytes = std::fs::read(format!("/proc/{}/comm", self.pid)).ok()?;
            String::from_utf8_lossy(bytes.strip_suffix(b"\n").unwrap_or(&bytes)).into_owned()
        };
        #[cfg(target_os = "macos")]
        let name = crate::process_tree::program_name(self.pid);

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return (!name.is_empty() && self.start? == crate::start_time(self.pid)?).then_some(name);
        #[cfg(windows)]
        return windows::process_name(self.process.as_deref()?);
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        None
    }
}

/// Read failures a test can force, to show how each one shapes the result
/// without needing a platform that actually fails that read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForcedFailures {
    /// The uid or SID read fails: the peer is unobserved.
    pub user: bool,
    /// The executable read fails: only `exe` is absent.
    pub exe: bool,
    /// macOS: `SecCodeCheckValidity` fails, as for a broken signature: only
    /// `signing_id` is absent.
    pub signing_id: bool,
    /// Linux: the kernel does not support `SO_PEERPIDFD`: the peer is
    /// unobserved.
    pub peer_pidfd: bool,
}

/// [`capture_unix_peer_with_diagnostic_pid`] with read failures forced, for tests.
#[cfg(all(target_os = "linux", feature = "test-support"))]
pub fn capture_unix_peer_forcing(
    socket: &impl std::os::fd::AsFd,
    forced: ForcedFailures,
) -> (CapturedPeer, Option<u32>) {
    linux::capture(socket.as_fd(), forced)
}

/// Observe the peer of an accepted Unix-domain stream socket. Call it when the
/// connection is accepted. On a Unix other than macOS and Linux the peer is
/// unobserved.
#[cfg(unix)]
pub fn observe_unix_peer(socket: &impl std::os::fd::AsFd) -> ObservedPeer {
    unix_peer(socket.as_fd(), ForcedFailures::default())
}

/// [`observe_unix_peer`] with read failures forced, for tests.
#[cfg(all(unix, feature = "test-support"))]
pub fn observe_unix_peer_forcing(
    socket: &impl std::os::fd::AsFd,
    forced: ForcedFailures,
) -> ObservedPeer {
    unix_peer(socket.as_fd(), forced)
}

#[cfg(unix)]
fn unix_peer(socket: std::os::fd::BorrowedFd<'_>, forced: ForcedFailures) -> ObservedPeer {
    #[cfg(target_os = "macos")]
    return macos::observe(socket, forced);
    #[cfg(target_os = "linux")]
    return linux::observe(socket, forced);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (socket, forced);
        ObservedPeer::Unobserved
    }
}

/// Observe the client of a connected named-pipe server instance. Call it when
/// the client has connected. A client on another machine is unobserved.
#[cfg(windows)]
pub fn observe_pipe_client(pipe: &impl std::os::windows::io::AsHandle) -> ObservedPeer {
    windows::observe(pipe.as_handle(), ForcedFailures::default())
}

/// Refuse non-local clients before observing the peer of a connected pipe.
/// The returned diagnostic PID must not be used to recognize an operator app
/// or make any trust decision.
#[cfg(windows)]
pub fn capture_pipe_client_with_diagnostic_pid(
    pipe: &impl std::os::windows::io::AsRawHandle,
) -> std::io::Result<(CapturedPeer, u32)> {
    // Taken before the pid is read: a process created after this moment
    // cannot be the one that opened the pipe, only one that reused its pid.
    let accepted = windows::now();
    let pid = crate::named_pipe::local_client_pid(pipe.as_raw_handle())?;
    let (observed, started) =
        windows::observe_local_process_started(pid, ForcedFailures::default());
    let mut peer = CapturedPeer::from(observed);
    peer.windows_start_time = started.filter(|started| *started <= accepted);
    Ok((peer, pid))
}

/// [`observe_pipe_client`] with read failures forced, for tests.
#[cfg(all(windows, feature = "test-support"))]
pub fn observe_pipe_client_forcing(
    pipe: &impl std::os::windows::io::AsHandle,
    forced: ForcedFailures,
) -> ObservedPeer {
    windows::observe(pipe.as_handle(), forced)
}
