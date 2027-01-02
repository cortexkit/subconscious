//! Connection-bound peer evidence. Initial recognition is shared by every
//! caller on a connection; revalidation checks a snapshot without holding locks.

use super::*;
use crate::operator_apps::{Admission, OperatorAppStamp, BIND_EVIDENCE_BUDGET, EVIDENCE_BUDGET};
#[cfg(target_os = "macos")]
use crate::operator_apps::{RecognitionProgress, RouteStampFailure};
#[cfg(any(target_os = "macos", test))]
use crate::peer_identity_lane::{CheckDeadline, PeerIdentityError};
#[cfg(any(windows, target_os = "linux"))]
use crate::{caller_identity::CallerIdentity, operator_apps::checksum_builds::LaunchAdmission};
use std::time::Instant;
use subc_os::local_peer::CapturedPeer;
#[cfg(any(target_os = "macos", test))]
use tokio::sync::watch;

#[cfg(target_os = "linux")]
#[path = "linux_stamp.rs"]
mod linux_stamp;

#[derive(Debug)]
pub(super) struct PeerCapture {
    peer: CapturedPeer,
    /// The connection's place among the local socket's connections.
    #[cfg(target_os = "linux")]
    number: Option<crate::accept_fence::FenceNumber>,
    #[cfg(target_os = "linux")]
    linux_launch: Option<LinuxConnectionLaunch>,
    #[cfg(windows)]
    windows_pending: Option<(OperatorAppStamp, LaunchAdmission)>,
    #[cfg(target_os = "macos")]
    opened: crate::operator_apps::dev_builds::ConnectionOpened,
    #[cfg(any(target_os = "macos", test))]
    recognized: Mutex<Option<Recognition>>,
    #[cfg(target_os = "macos")]
    desktop_claim: tokio::sync::OnceCell<Option<DesktopClaim>>,
    #[cfg(target_os = "macos")]
    desktop_refusal_logged: std::sync::OnceLock<()>,
    #[cfg(target_os = "macos")]
    revoked: std::sync::OnceLock<String>,
    #[cfg(target_os = "macos")]
    route_fallbacks: Mutex<RouteFallbacks>,
}

#[cfg(target_os = "linux")]
type LinuxConnectionLaunch = (
    tokio::sync::watch::Receiver<crate::app_open::LinuxLaunchPhase>,
    LaunchAdmission,
);

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct RouteFallbacks {
    last_warning: Option<Instant>,
    count: u64,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesktopClaim {
    Release,
    Development,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
enum DesktopVerification {
    #[default]
    Unverified,
    Verified(DesktopClaim),
    Retry,
}

#[cfg(target_os = "macos")]
impl DesktopVerification {
    fn completed(stamp: Option<&OperatorAppStamp>) -> Self {
        match stamp {
            Some(stamp) if stamp.is_dev_build() => Self::Verified(DesktopClaim::Development),
            Some(_) => Self::Verified(DesktopClaim::Release),
            None => Self::Unverified,
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
enum DesktopRouteRefusal {
    Untrusted,
    Ineligible,
    ReleaseUnverified,
    VerificationUnavailable,
}

#[cfg(target_os = "macos")]
impl DesktopRouteRefusal {
    fn reason(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::Ineligible => "ineligible",
            Self::ReleaseUnverified => "release_unverified",
            Self::VerificationUnavailable => "verification_unavailable",
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn untrusted_desktop_route_body() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        subc_protocol::error_codes::OPERATOR_CARRIER_REQUIRED,
        "This Alfonso Desktop build isn't trusted on this computer. Trust it with `ck app trust`.",
    )
}

/// A released Alfonso can't be trusted by hand, so `ck app trust` is no help.
#[cfg(any(target_os = "macos", test))]
pub(super) fn unverified_release_route_body() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        subc_protocol::error_codes::OPERATOR_CARRIER_REQUIRED,
        format!(
            "CortexKit doesn't accept this copy of Alfonso: it is older than version {}, or it was changed after it was signed. Install Alfonso again with `ck setup alfonso-desktop`.",
            crate::operator_apps::effective_release_floor()
        ),
    )
}

impl PeerCapture {
    pub(super) fn confined(&self) -> subc_os::local_peer::Confinement {
        self.peer.confined()
    }

    pub(super) fn observed_pid(&self) -> Option<u32> {
        match self.peer.observation() {
            subc_os::local_peer::ObservedPeer::Observed(peer) => Some(peer.pid),
            subc_os::local_peer::ObservedPeer::Unobserved => None,
        }
    }

    /// The process that connected, also one that lets no other program look into
    /// it, as Alfonso on Linux.
    fn process_id(&self) -> Option<u32> {
        #[cfg(target_os = "linux")]
        if let Some(peer) = self.peer.linux_socket_peer() {
            return Some(peer.pid());
        }
        self.observed_pid()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn local_caller(&self) -> Option<subc_os::socket_peer::SocketPeer> {
        Some(subc_os::socket_peer::SocketPeer {
            pid: self.observed_pid()?,
            executable: self.peer.running_executable()?,
        })
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn local_caller(&self) -> Option<subc_os::socket_peer::SocketPeer> {
        use subc_os::local_peer::ObservedPeer;
        let ObservedPeer::Observed(peer) = self.peer.observation() else {
            return None;
        };
        Some(subc_os::socket_peer::SocketPeer {
            pid: peer.pid,
            executable: peer.exe.clone()?,
        })
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug)]
struct Recognition {
    deadline: CheckDeadline,
    admission: Admission,
    verdict: watch::Receiver<RecognitionVerdict>,
    #[cfg(target_os = "macos")]
    progress: Arc<RecognitionProgress>,
}

#[cfg(any(target_os = "macos", test))]
impl Recognition {
    fn fresh_stamp(
        &self,
        arrived: Instant,
        stamp: Option<&OperatorAppStamp>,
    ) -> Option<OperatorAppStamp> {
        #[cfg(not(target_os = "macos"))]
        let _ = arrived;
        #[cfg(target_os = "macos")]
        if !self.progress.returned_after(arrived) {
            return None;
        }
        stamp.cloned()
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
enum RecognitionVerdict {
    Pending,
    Failed(PeerIdentityError),
    Retry(Option<subc_control::ConnectionDevBuild>),
    Complete {
        stamp: Option<Box<OperatorAppStamp>>,
        dev_build: Option<subc_control::ConnectionDevBuild>,
    },
}

#[derive(Default)]
struct RecognizedPeer {
    fresh: Option<OperatorAppStamp>,
    dev_build: Option<subc_control::ConnectionDevBuild>,
    #[cfg(target_os = "macos")]
    desktop: DesktopVerification,
    #[cfg(target_os = "macos")]
    failure: Option<RouteStampFailure>,
}

impl RecognizedPeer {
    #[cfg(any(target_os = "macos", test))]
    fn incomplete(error: PeerIdentityError) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = error;
        Self {
            #[cfg(target_os = "macos")]
            failure: Some(error.into()),
            ..Self::default()
        }
    }

    fn check_incomplete(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.failure.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        false
    }
}

pub(super) struct RouteOperatorApp {
    stamp: OperatorAppStamp,
    #[cfg(target_os = "macos")]
    revocation_revision: u64,
}

impl RouteOperatorApp {
    /// The stamp to attach to a route, or `None` when the trust it was
    /// verified under was withdrawn since. Call it right before attaching.
    pub(super) fn into_current_stamp(
        self,
        #[cfg_attr(not(any(windows, target_os = "linux")), allow(unused_variables))]
        launches: &crate::app_open::LaunchTable,
    ) -> Option<OperatorAppStamp> {
        #[cfg(target_os = "macos")]
        if self
            .stamp
            .dev_revocation_revision()
            .is_some_and(|current| current != self.revocation_revision)
        {
            return None;
        }
        // A Windows or Linux stamp names a launch incarnation. An untrust or
        // exit between verification and attachment ends that incarnation's
        // eligibility, so the route is bound without the stamp.
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(incarnation) = self.stamp.launch_incarnation {
            if !launches.is_live_incarnation(&self.stamp.app.app, incarnation) {
                return None;
            }
        }
        Some(self.stamp)
    }

    /// A route candidate as `route_operator_app` returns it after
    /// verification, for tests that change trust before attachment.
    #[cfg(all(test, any(windows, target_os = "linux")))]
    pub(super) fn verified_for_test(stamp: OperatorAppStamp) -> Self {
        Self { stamp }
    }
}

impl From<CapturedPeer> for PeerCapture {
    fn from(peer: CapturedPeer) -> Self {
        Self {
            peer,
            #[cfg(target_os = "linux")]
            number: None,
            #[cfg(target_os = "linux")]
            linux_launch: None,
            #[cfg(windows)]
            windows_pending: None,
            #[cfg(target_os = "macos")]
            opened: crate::operator_apps::dev_builds::ConnectionOpened::now(),
            #[cfg(any(target_os = "macos", test))]
            recognized: Default::default(),
            #[cfg(target_os = "macos")]
            desktop_claim: Default::default(),
            #[cfg(target_os = "macos")]
            desktop_refusal_logged: Default::default(),
            #[cfg(target_os = "macos")]
            revoked: Default::default(),
            #[cfg(target_os = "macos")]
            route_fallbacks: Default::default(),
        }
    }
}

type StampMap = Mutex<HashMap<ConnectionId, OperatorAppStamp>>;

#[cfg(all(test, target_os = "macos"))]
#[path = "route_stamp_tests.rs"]
mod operator_apps_route_stamp_tests;

impl ControlHandler {
    /// The named-pipe opener's PID and creation time, both observed at accept.
    /// A later PID lookup cannot prove which process opened a connection.
    #[cfg(windows)]
    pub(crate) fn captured_windows_peer_birth(
        &self,
        connection: ConnectionId,
    ) -> Option<(u32, u64)> {
        let peers = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let capture = peers.get(&connection)?;
        Some((capture.observed_pid()?, capture.peer.windows_start_time()?))
    }

    pub(crate) fn record_captured_peer(
        &self,
        connection: ConnectionId,
        peer: impl Into<crate::accept_fence::AcceptedPeer>,
    ) {
        let peer = peer.into();
        #[cfg(target_os = "linux")]
        let crate::accept_fence::AcceptedPeer { peer, number } = peer;
        self.record_observed_peer(connection, peer.observation().clone());
        self.forwarding.operator_confirms().record_program(
            connection,
            crate::operator_confirm::program::ProgramEvidence::Local(peer.clone()),
        );
        let capture = PeerCapture::from(peer);
        #[cfg(any(windows, target_os = "linux"))]
        let mut capture = capture;
        #[cfg(target_os = "linux")]
        {
            capture.number = number;
            capture.linux_launch = self.operator_app_policy.app_id().and_then(|app| {
                let pid = capture.peer.linux_socket_peer()?.pid();
                self.launch_table.linux_connection_launch(app, pid)
            });
        }
        #[cfg(windows)]
        if let Some((stamp, admission)) = self.observe_windows_launch(&capture.peer) {
            // Only a release may review settings, independently of whether
            // the platform switch allows it to deliver an operator_app mark.
            if !stamp.test_launch {
                // Keep the connect-time incarnation; looking it up later from
                // a numeric pipe-client PID could match a replacement process.
                self.config_desktop_stamps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(connection, stamp.clone());
            }
            if stamp.delivery_enabled(&self.operator_app_policy) {
                match admission {
                    LaunchAdmission::Allowed => {
                        self.operator_apps
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(connection, stamp);
                    }
                    LaunchAdmission::Pending(_) => {
                        capture.windows_pending = Some((stamp, admission))
                    }
                    LaunchAdmission::Refused => {}
                }
            }
        }
        self.captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(connection, Arc::new(capture));
    }

    /// The account that opened a local connection, from the socket's own
    /// credentials (`SO_PEERCRED`). Only on a kernel that can't give out a handle
    /// for the peer's process (`SO_PEERPIDFD`), where no other observation exists.
    #[cfg(target_os = "linux")]
    pub(super) fn peer_uid_without_handle(&self, connection: ConnectionId) -> Option<u32> {
        let captures = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let peer = captures.get(&connection)?.peer.linux_socket_peer()?;
        peer.handle_unsupported().then(|| peer.uid())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn accepted_numbers(
        &self,
    ) -> Vec<(ConnectionId, Option<crate::accept_fence::FenceNumber>)> {
        let captures = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        captures
            .iter()
            .map(|(connection, capture)| (*connection, capture.number))
            .collect()
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) async fn app_launch_caller(&self, connection: ConnectionId) -> CallerIdentity {
        let local = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()
            .and_then(|capture| capture.local_caller());
        match local {
            Some(caller) => CallerIdentity::from_lookup_result(Some(caller)),
            None => self.resolve_caller(connection).await,
        }
    }

    /// `None` means this connection has no local socket or pipe capture. An
    /// unsuccessful capture must not fall back to a later numeric PID lookup.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn captured_app_open_caller_matches(
        &self,
        connection: ConnectionId,
        app: &str,
        launch: crate::app_open::LiveLaunch,
    ) -> Option<bool> {
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()?;
        #[cfg(windows)]
        let matches = capture.observed_pid().is_some_and(|pid| {
            self.launch_table
                .match_windows_launch(app, pid, capture.peer.windows_start_time())
                .is_some_and(|(current, _)| current == launch)
        });
        #[cfg(target_os = "linux")]
        let matches = {
            let _ = app;
            capture
                .peer
                .linux_socket_peer()
                .is_some_and(|peer| linux_stamp::peer_names_launch(peer, capture.number, launch))
        };
        Some(matches)
    }

    #[cfg(windows)]
    async fn pending_windows_stamp(&self, connection: ConnectionId) -> Option<OperatorAppStamp> {
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()?;
        let (stamp, admission) = capture.windows_pending.as_ref()?;
        if !admission.allows_mark().await {
            return None;
        }
        let captures = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !captures
            .get(&connection)
            .is_some_and(|current| Arc::ptr_eq(current, &capture))
        {
            return None;
        }
        let mut stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        // Approval without a prompt checks that the connection still owns
        // this stamp. Cache it only while the launch is live and approved.
        self.launch_table
            .with_live_incarnation(&stamp.app.app, stamp.launch_incarnation?, || {
                stamps.insert(connection, stamp.clone());
                stamp.clone()
            })
    }

    /// A caller joining the initial verification can use that fresh verdict
    /// without submitting a second native check.
    #[cfg(any(target_os = "macos", test))]
    async fn recognize_peer(
        &self,
        connection: ConnectionId,
        admission: Admission,
        waiter_deadline: Instant,
    ) -> RecognizedPeer {
        let arrived = Instant::now();
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned();
        let Some(capture) =
            capture.filter(|capture| self.operator_app_policy.may_recognize(&capture.peer))
        else {
            return RecognizedPeer::default();
        };
        let mut retrying = false;
        loop {
            let recognition = {
                let mut slot = capture.recognized.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                if now >= waiter_deadline {
                    return RecognizedPeer::incomplete(PeerIdentityError::Deadline);
                }
                let pending = if let Some(active) = slot.as_ref() {
                    match &*active.verdict.borrow() {
                        RecognitionVerdict::Complete { stamp, dev_build } => {
                            return RecognizedPeer {
                                fresh: if retrying && Instant::now() < active.deadline.current() {
                                    active.fresh_stamp(arrived, stamp.as_deref())
                                } else {
                                    None
                                },
                                dev_build: dev_build.clone(),
                                #[cfg(target_os = "macos")]
                                desktop: DesktopVerification::completed(stamp.as_deref()),
                                #[cfg(target_os = "macos")]
                                failure: None,
                            };
                        }
                        RecognitionVerdict::Pending if active.deadline.join(waiter_deadline) => {
                            Some(active.clone())
                        }
                        _ => {
                            // A timed-out waiter is not evidence that the native
                            // call returned. Resubmission could hang both workers.
                            #[cfg(target_os = "macos")]
                            if active.progress.is_running() {
                                return RecognizedPeer {
                                    failure: Some(RouteStampFailure::CheckRunning),
                                    ..Default::default()
                                };
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some(active) = pending {
                    active
                } else {
                    #[cfg(target_os = "macos")]
                    let deadline =
                        CheckDeadline::shared(waiter_deadline, now + BIND_EVIDENCE_BUDGET);
                    #[cfg(not(target_os = "macos"))]
                    let deadline = CheckDeadline::Fixed(waiter_deadline);
                    let (tx, verdict) = watch::channel(RecognitionVerdict::Pending);
                    let active = Recognition {
                        deadline: deadline.clone(),
                        admission,
                        verdict,
                        #[cfg(target_os = "macos")]
                        progress: Arc::default(),
                    };
                    #[cfg(target_os = "macos")]
                    let progress = active.progress.clone();
                    let handler = self.clone();
                    let capture = capture.clone();
                    // A cancelled caller must not allow the next caller to resubmit
                    // the same native job. The single attempt owns its publication.
                    tokio::spawn(async move {
                        #[cfg(target_os = "macos")]
                        let revision = handler
                            .operator_app_policy
                            .trusted_builds
                            .revocation_revision();
                        let mut verified = None;
                        let mut dev_build = None;
                        let mut complete = false;
                        let evidence = handler
                            .operator_app_policy
                            .recognize(
                                capture.peer.clone(),
                                deadline,
                                admission,
                                #[cfg(target_os = "macos")]
                                capture.opened,
                                #[cfg(target_os = "macos")]
                                progress,
                            )
                            .await;
                        let evidence = match evidence {
                            Ok(evidence) => evidence,
                            Err(error) => {
                                tx.send_replace(RecognitionVerdict::Failed(error));
                                return;
                            }
                        };
                        if let Some(evidence) = evidence {
                            let captures = handler
                                .captured_peers
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if captures
                                .get(&connection)
                                .is_some_and(|live| Arc::ptr_eq(live, &capture))
                            {
                                #[cfg(target_os = "macos")]
                                if evidence
                                    .stamp
                                    .as_ref()
                                    .is_some_and(|(stamp, _)| stamp.is_dev_build())
                                    && revision
                                        != handler
                                            .operator_app_policy
                                            .trusted_builds
                                            .revocation_revision()
                                {
                                    tx.send_replace(RecognitionVerdict::Retry(None));
                                    return;
                                }
                                dev_build = evidence.dev_build;
                                complete = !matches!(
                                    dev_build,
                                    Some(subc_control::ConnectionDevBuild::Unavailable { .. })
                                );
                                if let Some((stamp, observed)) = evidence.stamp {
                                    handler.record_observed_peer(connection, observed);
                                    verified = Some(Box::new(stamp.clone()));
                                    // Only a release build may review daemon settings
                                    // through the trusted desktop approval channel.
                                    #[cfg(target_os = "macos")]
                                    if !stamp.is_dev_build() {
                                        handler
                                            .config_desktop_stamps
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .insert(connection, stamp.clone());
                                    }
                                    if stamp.delivery_enabled(&handler.operator_app_policy) {
                                        let mut stamps = handler
                                            .operator_apps
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner());
                                        if stamps
                                            .get(&connection)
                                            .is_some_and(|current| !current.same_generation(&stamp))
                                        {
                                            if let Some(setup) = &handler.setup {
                                                setup.revoke(connection);
                                            }
                                        }
                                        stamps.insert(connection, stamp);
                                    }
                                }
                            }
                        }
                        tx.send_replace(if complete {
                            RecognitionVerdict::Complete {
                                stamp: verified,
                                dev_build,
                            }
                        } else {
                            RecognitionVerdict::Retry(dev_build)
                        });
                    });
                    *slot = Some(active.clone());
                    active
                }
            };
            let mut verdict = recognition.verdict.clone();
            let deadline = waiter_deadline.min(recognition.deadline.current());
            let waiting = matches!(*verdict.borrow_and_update(), RecognitionVerdict::Pending);
            if (waiting
                && !matches!(
                    tokio::time::timeout_at(deadline.into(), verdict.changed()).await,
                    Ok(Ok(()))
                ))
                || Instant::now() >= deadline
            {
                return RecognizedPeer::incomplete(PeerIdentityError::Deadline);
            }
            let result = match &*verdict.borrow() {
                RecognitionVerdict::Complete { stamp, dev_build } => RecognizedPeer {
                    fresh: recognition.fresh_stamp(arrived, stamp.as_deref()),
                    dev_build: dev_build.clone(),
                    #[cfg(target_os = "macos")]
                    desktop: DesktopVerification::completed(stamp.as_deref()),
                    #[cfg(target_os = "macos")]
                    failure: None,
                },
                RecognitionVerdict::Retry(dev_build) => RecognizedPeer {
                    fresh: None,
                    dev_build: dev_build.clone(),
                    #[cfg(target_os = "macos")]
                    desktop: DesktopVerification::Retry,
                    #[cfg(target_os = "macos")]
                    failure: None,
                },
                RecognitionVerdict::Failed(PeerIdentityError::Busy)
                    if recognition.admission == Admission::Immediate
                        && admission == Admission::Wait
                        && Instant::now() < deadline =>
                {
                    // A describe request can start recognition with immediate
                    // admission. A bind that shares that attempt can still wait
                    // for capacity, but only for the remainder of its budget.
                    retrying = true;
                    #[cfg(all(test, target_os = "macos"))]
                    if let Some(lane) = &self.operator_app_policy.test_lane {
                        lane.probe_check(
                            crate::peer_identity_lane::CheckPoint::RecognitionRetrying,
                        );
                    }
                    continue;
                }
                RecognitionVerdict::Failed(error) => RecognizedPeer::incomplete(*error),
                RecognitionVerdict::Pending => RecognizedPeer::default(),
            };
            return result;
        }
    }

    #[cfg(not(any(target_os = "macos", test)))]
    async fn recognize_peer(&self, _: ConnectionId, _: Admission, _: Instant) -> RecognizedPeer {
        RecognizedPeer::default()
    }

    async fn recognize_operator_peer(
        &self,
        connection: ConnectionId,
        admission: Admission,
        deadline: Instant,
    ) -> RecognizedPeer {
        if self.operator_app_policy.macos_enabled {
            self.recognize_peer(connection, admission, deadline).await
        } else {
            RecognizedPeer::default()
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn recognize_setup_peer(&self, connection: ConnectionId) {
        self.recognize_operator_peer(
            connection,
            Admission::Wait,
            Instant::now() + BIND_EVIDENCE_BUDGET,
        )
        .await;
    }

    #[cfg(target_os = "macos")]
    fn revoked_build_diagnostic(
        &self,
        connection: ConnectionId,
    ) -> Option<subc_control::ConnectionDevBuild> {
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()?;
        Some(subc_control::ConnectionDevBuild::Untrusted {
            cdhash: capture.revoked.get()?.clone(),
        })
    }

    fn cached_stamp(stamps: &StampMap, connection: ConnectionId) -> Option<OperatorAppStamp> {
        stamps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn close_revoked_app_connections(&self, cdhash: &str) {
        let captures = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        stamps.retain(|connection, stamp| {
            if stamp.dev_hash().as_deref() != Some(cdhash) {
                return true;
            }
            if let Some(capture) = captures.get(connection) {
                let _ = capture.revoked.set(cdhash.into());
            }
            // Invalidate the press before closing the connection. The close ends
            // the watch and pending answer if the final frames cannot get out.
            self.revoke_review_watch(*connection);
            if let Some(setup) = &self.setup {
                setup.revoke_before_close(*connection);
            }
            self.forwarding.request_connection_close(
                *connection,
                CloseReason::new("app_untrusted", "The desktop build's trust was removed."),
            );
            false
        });
    }

    /// Close every connection from a live launch whose test-build approval
    /// was withdrawn, which also ends the routes bound on it, as macOS does
    /// for a revoked development build. Matching is by the launch pid, so a
    /// connection that was never stamped from that process closes too.
    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn close_untrusted_launch_connections(&self) {
        let pids = self.launch_table.revoked_test_pids();
        if pids.is_empty() {
            return;
        }
        let captures = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        let mut reviewers = self
            .config_desktop_stamps
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (connection, capture) in captures.iter() {
            // A Linux kernel without `SO_PEERPIDFD` observes no peer, but the
            // connection still has the PID it was made with.
            #[cfg(target_os = "linux")]
            let pid = match capture.peer.linux_socket_peer() {
                Some(peer) => Some(peer.pid()),
                None => capture.observed_pid(),
            };
            #[cfg(windows)]
            let pid = capture.observed_pid();
            if !pid.is_some_and(|pid| pids.contains(&pid)) {
                continue;
            }
            self.revoke_review_watch(*connection);
            stamps.remove(connection);
            reviewers.remove(connection);
            self.forwarding.request_connection_close(
                *connection,
                CloseReason::new("app_untrusted", "The desktop build's trust was removed."),
            );
        }
    }

    async fn current_stamp(
        &self,
        stamps: &StampMap,
        connection: ConnectionId,
        delivery_required: bool,
    ) -> Option<OperatorAppStamp> {
        // Linux keeps no mark in `stamps`, so the look at the launch is the
        // whole answer there. Only unit fixtures put marks into the map.
        #[cfg(target_os = "linux")]
        {
            let live = self.live_app_stamp(connection).await;
            if live.is_some() || !cfg!(test) {
                return live;
            }
        }
        let deadline = Instant::now() + EVIDENCE_BUDGET;
        let recognized = if delivery_required {
            self.recognize_operator_peer(connection, Admission::Immediate, deadline)
                .await
        } else {
            self.recognize_peer(connection, Admission::Immediate, deadline)
                .await
        };
        if recognized.check_incomplete() {
            return None;
        }
        let stamp = Self::cached_stamp(stamps, connection);
        #[cfg(windows)]
        if stamp.is_none() && delivery_required {
            return self.pending_windows_stamp(connection).await;
        }
        let stamp = stamp?;
        if delivery_required && !stamp.delivery_enabled(&self.operator_app_policy) {
            return None;
        }
        let freshly_verified = recognized
            .fresh
            .is_some_and(|fresh| fresh.same_generation(&stamp));
        if !freshly_verified {
            #[cfg(all(test, target_os = "macos"))]
            if let Some(lane) = &self.operator_app_policy.test_lane {
                lane.probe_check(crate::peer_identity_lane::CheckPoint::RevalidationStarted);
            }
            if !stamp.revalidate_for_approval(&self.launch_table).await {
                return None;
            }
        }
        Self::cached_stamp(stamps, connection).filter(|current| stamp.same_generation(current))
    }

    #[cfg(not(feature = "dev-desktop-approval"))]
    pub(crate) async fn has_current_config_desktop_stamp(&self, connection: ConnectionId) -> bool {
        self.current_stamp(&self.config_desktop_stamps, connection, false)
            .await
            // Checked again at use, so a test-build stamp can never review
            // settings even if one reached the map.
            .is_some_and(|stamp| stamp.may_review_config())
    }

    /// Advisory only: never substitute this for approval-time revalidation.
    /// macOS and Windows answer from the stored mark, because status is asked
    /// often and a macOS check reads the whole app. Linux stores no mark, and
    /// its look at the launch is cheap.
    #[cfg(not(feature = "dev-desktop-approval"))]
    pub(crate) async fn has_config_desktop_stamp_for_status(
        &self,
        connection: ConnectionId,
    ) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(live) = self.live_app_stamp(connection).await {
            return live.may_review_config();
        }
        Self::cached_stamp(&self.config_desktop_stamps, connection).is_some_and(|stamp| {
            stamp.may_review_config()
                && stamp
                    .launch_incarnation
                    .is_none_or(|id| self.launch_table.is_live_incarnation(&stamp.app.app, id))
                && Self::cached_stamp(&self.config_desktop_stamps, connection)
                    .is_some_and(|current| stamp.same_generation(&current))
        })
    }

    pub(crate) async fn operator_shortcut_stamp(
        &self,
        connection: ConnectionId,
    ) -> Option<OperatorAppStamp> {
        self.current_stamp(&self.operator_apps, connection, true)
            .await
    }

    /// For the words of a question or a refusal only. It approves nothing.
    pub(crate) async fn is_alfonso(&self, connection: ConnectionId) -> bool {
        self.operator_shortcut_stamp(connection)
            .await
            .is_some_and(|stamp| stamp.is_alfonso())
    }

    /// Whether Alfonso started the program on this connection, as it starts `ck`
    /// to add a computer. The person pressed a button in Alfonso, so that is who
    /// asked. For the words of a question only. It approves nothing.
    async fn started_by_alfonso(&self, connection: ConnectionId) -> bool {
        let captured = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .and_then(|capture| capture.process_id());
        // Over TCP, only the tables of the system tell which program it is.
        let pid = match captured {
            Some(pid) => pid,
            None => match self.resolve_caller(connection).await.pid() {
                Some(pid) => pid,
                None => return false,
            },
        };
        let parent = tokio::task::spawn_blocking(move || subc_os::parent_pid(pid)).await;
        let Ok(Some(parent)) = parent else {
            return false;
        };
        let of_parent: Vec<_> = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(_, capture)| capture.process_id() == Some(parent))
            .map(|(connection, _)| *connection)
            .collect();
        for connection in of_parent {
            if self.is_alfonso(connection).await {
                return true;
            }
        }
        false
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn desktop_route_refusal(
        &self,
        connection: ConnectionId,
    ) -> Option<subc_protocol::ErrorBody> {
        use crate::operator_apps::{dev_builds, COMPILED_APP};
        use subc_control::ConnectionDevBuild;

        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned()
            .filter(|capture| capture.peer.has_audit_token())?;
        let claim = capture
            .desktop_claim
            .get_or_init(|| async {
                let peer = capture.peer.clone();
                let identifier =
                    tokio::task::spawn_blocking(move || peer.advisory_bundle_identifier())
                        .await
                        .ok()
                        .flatten();
                match identifier.as_deref() {
                    Some(id) if id == COMPILED_APP.macos_bundle_id => Some(DesktopClaim::Release),
                    Some(dev_builds::IDENTIFIER) => Some(DesktopClaim::Development),
                    _ => None,
                }
            })
            .await
            .as_ref()?;

        let recognized = self
            .recognize_operator_peer(
                connection,
                Admission::Wait,
                Instant::now() + BIND_EVIDENCE_BUDGET,
            )
            .await;
        let refusal = if capture.revoked.get().is_some() {
            DesktopRouteRefusal::Untrusted
        } else if matches!(recognized.desktop, DesktopVerification::Verified(kind) if kind == *claim)
        {
            return None;
        } else if recognized.check_incomplete()
            || matches!(recognized.desktop, DesktopVerification::Retry)
        {
            DesktopRouteRefusal::VerificationUnavailable
        } else {
            match (claim, recognized.dev_build) {
                (DesktopClaim::Release, _) => DesktopRouteRefusal::ReleaseUnverified,
                (DesktopClaim::Development, Some(ConnectionDevBuild::Untrusted { .. })) => {
                    DesktopRouteRefusal::Untrusted
                }
                (DesktopClaim::Development, _) => DesktopRouteRefusal::Ineligible,
            }
        };
        capture.desktop_refusal_logged.get_or_init(|| {
            if let Some(pid) = capture.observed_pid() {
                info!(
                    pid,
                    reason = refusal.reason(),
                    "Alfonso Desktop module routes refused"
                );
            }
        });
        Some(match refusal {
            DesktopRouteRefusal::VerificationUnavailable => subc_protocol::ErrorBody::new(
                subc_protocol::error_codes::OPERATOR_VERIFICATION_UNAVAILABLE,
                "Alfonso Desktop build verification isn't available yet. Try again shortly.",
            ),
            DesktopRouteRefusal::ReleaseUnverified => unverified_release_route_body(),
            DesktopRouteRefusal::Untrusted | DesktopRouteRefusal::Ineligible => {
                untrusted_desktop_route_body()
            }
        })
    }

    pub(super) async fn route_operator_app(
        &self,
        connection: ConnectionId,
        capabilities: Option<&CapabilityDeclarations>,
        target_module_id: &str,
        harness: &str,
    ) -> Option<RouteOperatorApp> {
        #[cfg(not(feature = "test-support"))]
        let _ = harness;
        if capabilities.is_some_and(|caps| {
            caps.provides
                .iter()
                .any(|cap| cap == OPERATOR_APP_CAPABILITY)
        }) {
            let deadline = Instant::now() + BIND_EVIDENCE_BUDGET;
            #[cfg(target_os = "macos")]
            let revocation_revision = self
                .operator_app_policy
                .trusted_builds
                .revocation_revision();
            #[cfg(target_os = "macos")]
            let skip_recognition = {
                let captures = self
                    .captured_peers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                captures
                    .get(&connection)
                    .is_some_and(|capture| matches!(capture.desktop_claim.get(), Some(None)))
            };
            #[cfg(not(target_os = "macos"))]
            let skip_recognition = false;
            #[cfg(all(test, target_os = "macos"))]
            let skip_recognition =
                skip_recognition && !self.operator_app_policy.uses_test_release_identity();
            let recognized = if skip_recognition {
                RecognizedPeer::default()
            } else {
                self.recognize_operator_peer(connection, Admission::Wait, deadline)
                    .await
            };
            #[cfg(target_os = "macos")]
            if let Some(failure) = recognized.failure {
                self.warn_route_fallback(connection, target_module_id, failure);
                return None;
            }
            #[cfg(not(target_os = "linux"))]
            let stamp = self
                .deliverable_stamp(
                    connection,
                    recognized.fresh,
                    Some(target_module_id),
                    deadline,
                )
                .await
                .ok()
                .flatten();
            #[cfg(target_os = "linux")]
            let stamp = {
                let _ = (target_module_id, recognized);
                self.deliverable_stamp(connection, deadline)
                    .await
                    .into_stamp()
            };
            #[cfg(feature = "test-support")]
            let stamp =
                if stamp.is_none() && self.test_operator_app_harness.as_deref() == Some(harness) {
                    // Keep the fixture on this bind only, out of the connection's
                    // recognition cache and operator confirmation shortcuts.
                    let pid = self
                        .captured_peers
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&connection)
                        .and_then(|capture| capture.observed_pid())
                        .unwrap_or(0);
                    Some(OperatorAppStamp::fixture("alfonso-desktop", pid))
                } else {
                    stamp
                };
            return stamp.map(|stamp| RouteOperatorApp {
                stamp,
                #[cfg(target_os = "macos")]
                revocation_revision,
            });
        }
        None
    }

    #[cfg(target_os = "macos")]
    fn warn_route_fallback(
        &self,
        connection: ConnectionId,
        module_id: &str,
        failure: RouteStampFailure,
    ) {
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned();
        let Some(capture) =
            capture.filter(|capture| self.operator_app_policy.may_recognize(&capture.peer))
        else {
            return;
        };
        let count = {
            let mut fallbacks = capture
                .route_fallbacks
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            fallbacks.count = fallbacks.count.saturating_add(1);
            let now = Instant::now();
            if fallbacks
                .last_warning
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
            {
                return;
            }
            fallbacks.last_warning = Some(now);
            std::mem::take(&mut fallbacks.count)
        };
        warn!(
            connection_id = connection.get(),
            module_id,
            reason = failure.reason(),
            unstamped_binds = count,
            "route.bind operator app stamp could not be revalidated"
        );
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn linux_review_stamp(
        &self,
        connection: ConnectionId,
    ) -> Option<OperatorAppStamp> {
        self.deliverable_stamp(connection, Instant::now() + EVIDENCE_BUDGET)
            .await
            .into_stamp()
    }

    /// The mark that this connection has earned right now, for a request that
    /// can't wait: a test build whose launch question is still open has none.
    #[cfg(target_os = "linux")]
    async fn live_app_stamp(&self, connection: ConnectionId) -> Option<OperatorAppStamp> {
        let deadline = Instant::now() + EVIDENCE_BUDGET;
        tokio::time::timeout_at(
            deadline.into(),
            self.deliverable_stamp(connection, deadline),
        )
        .await
        .ok()?
        .into_stamp()
    }

    /// The app that this connection is recognised as at this moment. Ask again
    /// after every wait that a decision spans, such as a question to the person.
    pub(super) async fn operator_app_now(
        &self,
        connection: ConnectionId,
    ) -> Option<subc_protocol::peer::OperatorApp> {
        #[cfg(target_os = "linux")]
        let live = self.live_app_stamp(connection).await;
        #[cfg(not(target_os = "linux"))]
        let live = None;
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        self.recognised_app(stamps.get(&connection), live.as_ref())
    }

    /// Decide between the stored mark and `live`, what a look at the connection
    /// found just now. Call it under the lock of `operator_apps`, which a
    /// revocation takes, too.
    pub(super) fn recognised_app(
        &self,
        stored: Option<&OperatorAppStamp>,
        live: Option<&OperatorAppStamp>,
    ) -> Option<subc_protocol::peer::OperatorApp> {
        // Only unit fixtures store marks on Linux; the native handlers never
        // substitute a stored mark for per-use evidence there.
        let stamp = if cfg!(target_os = "linux") && (live.is_some() || !cfg!(test)) {
            // Linux proves the connection's launch again each time. The launch
            // can end or lose its trust between that look and this lock.
            live.filter(|stamp| {
                stamp
                    .launch_incarnation
                    .is_some_and(|id| self.launch_table.is_live_incarnation(&stamp.app.app, id))
            })
        } else {
            stored
        };
        self.connection_operator_app(stamp)
    }

    #[cfg(target_os = "linux")]
    async fn deliverable_stamp(
        &self,
        connection: ConnectionId,
        deadline: Instant,
    ) -> linux_stamp::StampDecision {
        use linux_stamp::StampDecision;

        let Some(app) = self.operator_app_policy.app_id() else {
            return StampDecision::NotCandidate;
        };
        let capture = self
            .captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            .cloned();
        let Some(capture) = capture else {
            return StampDecision::NotCandidate;
        };
        let (Some(peer), Some((phase, admission))) =
            (capture.peer.linux_socket_peer(), &capture.linux_launch)
        else {
            return StampDecision::NotCandidate;
        };
        if !admission.allows_mark().await {
            return StampDecision::Unstamped(linux_stamp::StampRefusal::NotTrusted);
        }
        match linux_stamp::stamp_peer(
            &self.launch_table,
            app,
            peer,
            capture.number,
            phase.clone(),
            deadline,
        )
        .await
        {
            StampDecision::Stamped(stamp) if !stamp.delivery_enabled(&self.operator_app_policy) => {
                StampDecision::NotCandidate
            }
            decision => decision,
        }
    }

    #[cfg(not(target_os = "linux"))]
    async fn deliverable_stamp(
        &self,
        connection: ConnectionId,
        fresh: Option<OperatorAppStamp>,
        route: Option<&str>,
        deadline: Instant,
    ) -> Result<Option<OperatorAppStamp>, ()> {
        let Some(stamp) = Self::cached_stamp(&self.operator_apps, connection) else {
            #[cfg(windows)]
            {
                let stamp = self.pending_windows_stamp(connection);
                return if route.is_some() {
                    Ok(stamp.await)
                } else {
                    tokio::time::timeout_at(deadline.into(), stamp)
                        .await
                        .map_err(|_| ())
                };
            }
            #[cfg(not(windows))]
            return Ok(None);
        };
        if !stamp.delivery_enabled(&self.operator_app_policy) {
            return Ok(None);
        }
        // A newly launched process can reuse the PID, but not the connection's incarnation.
        #[cfg(windows)]
        if stamp.launch_incarnation.is_some_and(|incarnation| {
            self.launch_table
                .match_live_pid(&stamp.app.app, stamp.app.pid)
                != Some(incarnation)
        }) {
            return Ok(None);
        }
        #[cfg(all(test, target_os = "macos"))]
        if stamp.delivery_fixture {
            return Ok(Some(stamp));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (fresh, route, deadline);
        #[cfg(target_os = "macos")]
        {
            if !fresh.is_some_and(|fresh| fresh.same_generation(&stamp)) {
                if let Some(module_id) = route {
                    match stamp
                        .revalidate_route(&self.operator_app_policy, deadline)
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => return Ok(None),
                        Err(failure) => {
                            self.warn_route_fallback(connection, module_id, failure);
                            return Ok(None);
                        }
                    }
                } else if !stamp.revalidate_until(deadline).await.ok_or(())? {
                    return Ok(None);
                }
            }
            Ok(Self::cached_stamp(&self.operator_apps, connection)
                .filter(|current| stamp.same_generation(current)))
        }
        #[cfg(not(target_os = "macos"))]
        Ok(Some(stamp))
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn handle_connection_describe(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        self.describe_linux_connection(ctx, frame, |deadline| {
            self.deliverable_stamp(ctx.connection_id, deadline)
        })
        .await
    }

    #[cfg(target_os = "linux")]
    async fn describe_linux_connection<
        F: std::future::Future<Output = linux_stamp::StampDecision>,
    >(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        stamp: impl FnOnce(Instant) -> F,
    ) -> Result<Vec<Frame>, RouterError> {
        use linux_stamp::{StampDecision, StampRefusal};

        if serde_json::from_slice::<subc_control::ConnectionDescribeRequest>(&frame.body).is_err() {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "malformed connection.describe body",
            )?]);
        }
        let local = self
            .local_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&ctx.connection_id);
        let deadline = Instant::now() + EVIDENCE_BUDGET;
        let recognized = self
            .recognize_operator_peer(ctx.connection_id, Admission::Immediate, deadline)
            .await;
        let decision = tokio::time::timeout_at(deadline.into(), stamp(deadline))
            .await
            .unwrap_or(StampDecision::Unstamped(StampRefusal::CheckIncomplete));
        let check_incomplete = matches!(
            decision,
            StampDecision::Unstamped(StampRefusal::CheckIncomplete)
        );
        let (stamp, linux_app) = match decision {
            StampDecision::NotCandidate => (None, None),
            StampDecision::Stamped(stamp) => (Some(stamp), None),
            StampDecision::Unstamped(refusal) => (
                None,
                Some(subc_control::ConnectionLinuxApp::Unstamped {
                    reason: refusal.reason().into(),
                }),
            ),
        };
        let mut reply = subc_control::ConnectionDescribeReply::new(
            local,
            self.connection_operator_app(stamp.as_ref()),
        );
        operator_review::describe_review_capability(&mut reply);
        reply.linux_app = linux_app;
        reply.check_incomplete = check_incomplete;
        if reply.operator_app.is_none() {
            reply.dev_build = recognized.dev_build;
        }
        Ok(vec![control_response_body_frame(
            &frame,
            &reply,
            ops::CONNECTION_DESCRIBE,
        )?])
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) async fn handle_connection_describe(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        if serde_json::from_slice::<subc_control::ConnectionDescribeRequest>(&frame.body).is_err() {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "malformed connection.describe body",
            )?]);
        }
        let local = self
            .local_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&ctx.connection_id);
        let deadline = Instant::now() + EVIDENCE_BUDGET;
        let recognized = self
            .recognize_operator_peer(ctx.connection_id, Admission::Immediate, deadline)
            .await;
        // A bind can publish its result after this caller's deadline, before
        // describe gets to inspect the cache. That result is for later calls.
        let stamp = if recognized.check_incomplete() {
            Err(())
        } else {
            self.deliverable_stamp(ctx.connection_id, recognized.fresh, None, deadline)
                .await
        };
        let operator_app =
            self.connection_operator_app(stamp.as_ref().ok().and_then(Option::as_ref));
        let mut reply = subc_control::ConnectionDescribeReply::new(local, operator_app);
        reply.check_incomplete = stamp.is_err();
        operator_review::describe_review_capability(&mut reply);
        if reply.operator_app.is_none() {
            reply.dev_build = recognized.dev_build;
            #[cfg(target_os = "macos")]
            {
                if !reply.check_incomplete && reply.dev_build.is_none() {
                    if let Some(stamp) = Self::cached_stamp(&self.operator_apps, ctx.connection_id)
                        .filter(OperatorAppStamp::is_dev_build)
                    {
                        match crate::peer_identity_lane::PeerIdentityLane::native()
                            .run_until(deadline, move || stamp.dev_store_diagnostic())
                            .await
                        {
                            Some(diagnostic) => reply.dev_build = diagnostic,
                            None => reply.check_incomplete = true,
                        }
                    }
                }
                if let Some(revoked) = self.revoked_build_diagnostic(ctx.connection_id) {
                    reply.dev_build = Some(revoked);
                }
            }
        }
        Ok(vec![control_response_body_frame(
            &frame,
            &reply,
            ops::CONNECTION_DESCRIBE,
        )?])
    }
}

struct NamedProgramCandidate {
    flow: Arc<crate::forwarding::ChannelFlow>,
    connection: ConnectionId,
    unnamed: bool,
}

impl NamedProgramCandidate {
    fn from_binding(binding: &crate::forwarding::RouteBinding) -> Self {
        Self {
            flow: Arc::clone(&binding.flow),
            connection: binding.client_connection_id,
            unnamed: binding.operator_app.is_none(),
        }
    }
}

struct NamedProgramEvidence {
    candidate: NamedProgramCandidate,
    stamp: Option<OperatorAppStamp>,
    opened_by_alfonso: bool,
}

impl NamedProgramEvidence {
    fn recheck(
        &self,
        binding: &crate::forwarding::RouteBinding,
        restrict: bool,
    ) -> Option<crate::operator_confirm::AskedOverPrompt> {
        if !Arc::ptr_eq(&self.candidate.flow, &binding.flow) {
            return None;
        }
        let trusted = self.stamp.as_ref().is_some_and(|stamp| {
            binding
                .operator_app
                .as_ref()
                .map_or(stamp.launch_incarnation.is_none(), |bound| {
                    bound.same_generation(stamp)
                })
        });
        Some(crate::operator_confirm::AskedOverPrompt {
            route: crate::forwarding::ModuleRouteKey {
                endpoint: binding.module_endpoint,
                channel: binding.module_channel,
            },
            program: binding.client_connection_id,
            opened_by_alfonso: binding
                .operator_app
                .as_ref()
                .map_or(self.opened_by_alfonso, OperatorAppStamp::is_alfonso),
            terminal_refused: restrict && !trusted,
        })
    }
}

impl ControlHandler {
    async fn named_program_evidence(
        &self,
        candidate: Option<NamedProgramCandidate>,
        restrict: bool,
    ) -> Option<NamedProgramEvidence> {
        let candidate = candidate?;
        // Peer recognition can await the OS. Recheck the route after it returns
        // so neither the name nor the terminal decision carries onto a new bind.
        let stamp = if restrict {
            self.operator_shortcut_stamp(candidate.connection).await
        } else {
            None
        };
        let opened_by_alfonso = if !candidate.unnamed {
            false
        } else if let Some(stamp) = &stamp {
            stamp.is_alfonso()
        } else {
            self.is_alfonso(candidate.connection).await
                || self.started_by_alfonso(candidate.connection).await
        };
        Some(NamedProgramEvidence {
            candidate,
            stamp,
            opened_by_alfonso,
        })
    }

    pub(super) async fn handle_operator_confirm(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        use crate::operator_confirm::{
            audit, AnyDeviceContext, Outcome, PhoneContext, PromptNames, ShortcutContext,
        };
        use crate::{
            config_store::approvers::{valid_fingerprint, valid_pairing},
            control::approver_ops,
        };
        use subc_protocol::{approver::ApproverListChange, session::OperatorConfirmAnswerAt};
        let connection = ctx.connection_id;
        let review = crate::operator_confirm::review::SensitiveReview::classify(&frame.body);
        let registration = self
            .registry
            .get_module_by_connection(ctx.connection_id)
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?;
        let Some(registration) = registration else {
            if review.is_some() {
                return Ok(vec![Outcome::refusal(
                    subc_protocol::error_codes::OPERATOR_REQUEST_NOT_PERMITTED,
                )
                .frame(&frame)]);
            }
            let outcome = Outcome::refusal("not_registered");
            audit(
                "",
                "",
                "",
                &outcome,
                Duration::ZERO,
                Duration::ZERO,
                false,
                None,
            );
            return Ok(vec![outcome.frame(&frame)]);
        };
        // Malformed members are refused before anybody is asked. The audit line
        // names nothing from the request, because none of it was understood.
        let malformed = |frame: &Frame| {
            let outcome = Outcome::refusal("invalid_control_body");
            audit(
                "",
                "",
                "",
                &outcome,
                Duration::ZERO,
                Duration::ZERO,
                false,
                None,
            );
            Ok(vec![outcome.frame(frame)])
        };
        if let Some(review) = review {
            let review = if self.question_details() {
                review.without_words()
            } else {
                review
            };
            if review.names_answer_at() || review.names_approver() {
                return malformed(&frame);
            }
            let not_permitted = || {
                vec![
                    Outcome::refusal(subc_protocol::error_codes::OPERATOR_REQUEST_NOT_PERMITTED)
                        .frame(&frame),
                ]
            };
            let Some(route) = review.route() else {
                return Ok(not_permitted());
            };
            let module_id = &registration.manifest.module_id;
            let nonce = self
                .hello_launch_nonces
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nonce(ctx.connection_id)
                .map(str::to_owned);
            let nonce_proven = self
                .confirm_channel_proven(ctx.connection_id, module_id)
                .unwrap_or_else(|| {
                    nonce.as_deref().is_some_and(|nonce| {
                        self.supervisor
                            .spawned_consumer_authorized(module_id, nonce)
                    })
                });
            if !nonce_proven {
                return Ok(not_permitted());
            }
            let declared = review.operation().is_some_and(|operation| {
                registration
                    .manifest
                    .confirm_operations
                    .as_ref()
                    .is_some_and(|operations| operations.contains(&operation))
            });
            let restrict = !declared
                && self
                    .active_daemon_settings()
                    .is_some_and(|settings| settings.refuse_dangerous_from_terminal);
            let asked_over = review.asked_over();
            let (route_facts, named) = self
                .forwarding
                .with_operator_routes(connection, route, asked_over, |binding, named| {
                    let asking = binding
                        .filter(|b| !matches!(b.principal, Principal::Unverified))
                        .map(|binding| {
                            let opener_module = match &binding.principal {
                                Principal::Reserved { module_id } => Some(module_id.clone()),
                                _ => None,
                            };
                            let device = PhoneContext::fingerprint(binding).is_some();
                            let unnamed = !device
                                && matches!(binding.principal, Principal::Direct)
                                && binding.operator_app.is_none();
                            (
                                Arc::clone(&binding.flow),
                                binding.client_connection_id,
                                opener_module,
                                device,
                                unnamed,
                            )
                        });
                    (asking, named.map(NamedProgramCandidate::from_binding))
                })
                .map_err(RouterError::Forwarding)?;
            let Some((flow, opener, opener_module, device, unnamed)) = route_facts else {
                return Ok(not_permitted());
            };
            let opener_display = opener_module.and_then(|id| {
                self.registry
                    .get_module(&id)
                    .ok()
                    .flatten()?
                    .manifest
                    .display_name
            });
            let stamp = if (restrict && !device) || unnamed {
                self.operator_shortcut_stamp(opener).await
            } else {
                None
            };
            let evidence = self.named_program_evidence(named, restrict).await;
            let confirms = self.forwarding.operator_confirms();
            return self
                .forwarding
                .with_operator_routes(connection, route, asked_over, |binding, named| {
                    let binding = binding.filter(|binding| Arc::ptr_eq(&flow, &binding.flow));
                    let named = binding
                        .and(named)
                        .and_then(|binding| evidence.as_ref()?.recheck(binding, restrict));
                    let trusted = device
                        || stamp.as_ref().is_some_and(|stamp| {
                            binding.is_some_and(|binding| {
                                binding
                                    .operator_app
                                    .as_ref()
                                    .map_or(stamp.launch_incarnation.is_none(), |bound| {
                                        bound.same_generation(stamp)
                                    })
                            })
                        });
                    confirms.admit_review(
                        ctx,
                        &frame,
                        review,
                        module_id,
                        nonce_proven,
                        binding,
                        (restrict && !trusted) || named.is_some_and(|named| named.terminal_refused),
                        PromptNames::new(
                            module_id,
                            registration.manifest.display_name.as_deref(),
                            opener_display.as_deref(),
                        )
                        .opened_by_alfonso(
                            unnamed
                                && binding.is_some()
                                && stamp.as_ref().is_some_and(OperatorAppStamp::is_alfonso),
                        )
                        .asked_over(named),
                        &self.forwarding,
                        &self.registry,
                        self.activity.as_ref(),
                    )
                })
                .map_err(RouterError::Forwarding);
        }
        let mut request = match serde_json::from_slice::<OperatorConfirmRequest>(&frame.body) {
            Ok(request) => request,
            Err(_) => return malformed(&frame),
        };
        // To ask everywhere instead would let a yes come from a place that the
        // module ruled out.
        if !matches!(
            request.answer_at,
            None | Some(OperatorConfirmAnswerAt::ThisComputer)
        ) {
            return malformed(&frame);
        }
        let question = match (
            request.approver_pairing.take(),
            request.approver_key.take(),
            request.approver_list.take(),
        ) {
            (None, None, None) => None,
            (Some(pairing), None, None) if valid_pairing(&pairing.device_key, &pairing.may_add) => {
                Some(approver_ops::Question::Pairing(pairing))
            }
            (None, Some(key), None) if valid_fingerprint(&key) => {
                Some(approver_ops::Question::OwnKey(key))
            }
            (None, None, Some(ApproverListChange::StartAnew)) => {
                // The yes empties the list of this computer, so only a person here can
                // give it: no paired device is asked and no shortcut applies.
                request.answer_at = Some(OperatorConfirmAnswerAt::ThisComputer);
                Some(approver_ops::Question::StartAnew)
            }
            (None, None, Some(ApproverListChange::PlaceAdder)) => {
                // The same holds for a yes that lets another computer answer for this one.
                request.answer_at = Some(OperatorConfirmAnswerAt::ThisComputer);
                Some(approver_ops::Question::PlaceAdder)
            }
            _ => return malformed(&frame),
        };
        if question.is_some() && !self.approver_sender_allowed(ctx.connection_id) {
            return malformed(&frame);
        }
        let approver_confirmation =
            question.map(|question| Box::new(self.approver_confirmation(question)));
        let declared = matches!(
            request.kind,
            Some(subc_protocol::session::OperatorConfirmKind::Operation)
        ) && request.operation.as_ref().is_some_and(|operation| {
            registration
                .manifest
                .confirm_operations
                .as_ref()
                .is_some_and(|operations| operations.contains(operation))
        });
        let settings = self.active_daemon_settings();
        let routine_actions =
            settings.map_or(RoutineActions::AppOnly, |settings| settings.routine_actions);
        let routine_direct = declared
            && routine_actions == RoutineActions::NoPrompt
            && request.operation.as_ref().is_some_and(|operation| {
                registration
                    .manifest
                    .routine_operations
                    .as_ref()
                    .is_some_and(|operations| operations.contains(operation))
            });
        // Enrollment never skips presence. When terminal requests are refused,
        // only a rechecked desktop app or a production phone can ask for it.
        let restrict_undeclared =
            !declared && settings.is_some_and(|settings| settings.refuse_dangerous_from_terminal);
        let allow_shortcut = declared && routine_actions != RoutineActions::Prompt;
        let module_id = registration.manifest.module_id;
        // Read launch state before taking the forwarding lock. A registration
        // channel proves its own spawn; otherwise, use the launch nonce.
        let nonce = self
            .hello_launch_nonces
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .nonce(ctx.connection_id)
            .map(str::to_owned);
        let nonce_proven = self
            .confirm_channel_proven(ctx.connection_id, &module_id)
            .unwrap_or_else(|| {
                nonce.as_deref().is_some_and(|nonce| {
                    self.supervisor
                        .spawned_consumer_authorized(&module_id, nonce)
                })
            });
        let route = (request.route_channel, request.route_epoch);
        let asked_over = request.asked_over;
        let (route_facts, named) =
            if nonce_proven && crate::operator_confirm::valid_summary(&request.summary) {
                self.forwarding
                    .with_operator_routes(connection, route, asked_over, |binding, named| {
                        let asking = binding.map(|binding| {
                            let opener_module = match &binding.principal {
                                Principal::Reserved { module_id } => Some(module_id.clone()),
                                _ => None,
                            };
                            let opener = ((allow_shortcut || restrict_undeclared)
                                && (self.operator_app_policy.phone_enabled
                                    || PhoneContext::fingerprint(binding).is_none()))
                            .then(|| {
                                (
                                    binding.client_connection_id,
                                    ShortcutContext::phone_fingerprint(
                                        &self.operator_app_policy,
                                        binding,
                                    ),
                                    matches!(binding.principal, Principal::Direct),
                                )
                            });
                            let unnamed = (matches!(binding.principal, Principal::Direct)
                                && binding.operator_app.is_none()
                                && PhoneContext::fingerprint(binding).is_none())
                            .then_some(binding.client_connection_id);
                            (binding.flow.clone(), opener_module, opener, unnamed)
                        });
                        (asking, named.map(NamedProgramCandidate::from_binding))
                    })
                    .map_err(RouterError::Forwarding)?
            } else {
                (None, None)
            };
        // Keep registry lookups outside the forwarding lock used for admission.
        let (flow, opener_display_name, opener, opened_by_alfonso) =
            if let Some((flow, opener_module, candidate, unnamed)) = route_facts {
                let opener_display_name = opener_module.and_then(|id| {
                    self.registry
                        .get_module(&id)
                        .ok()
                        .flatten()?
                        .manifest
                        .display_name
                });
                let opener = if let Some((opener, phone, direct)) = candidate {
                    let stamp = if phone.is_none() {
                        self.operator_shortcut_stamp(opener).await
                    } else {
                        None
                    };
                    Some((opener, phone, direct, stamp))
                } else {
                    None
                };
                let opened_by_alfonso = match (&opener, unnamed) {
                    (_, None) => false,
                    (Some((_, _, _, Some(stamp))), Some(_)) => stamp.is_alfonso(),
                    (_, Some(connection)) => {
                        self.is_alfonso(connection).await
                            || self.started_by_alfonso(connection).await
                    }
                };
                (Some(flow), opener_display_name, opener, opened_by_alfonso)
            } else {
                (None, None, None, false)
            };
        // Registry publication takes the forwarding lock, so sample relay readiness first.
        let relay_ready = flow.is_some() && AnyDeviceContext::relay_ready(&self.registry);
        let evidence = self
            .named_program_evidence(named, restrict_undeclared)
            .await;
        let confirms = self.forwarding.operator_confirms();
        self.forwarding
            .with_operator_routes(connection, route, asked_over, |binding, named| {
                let same_binding = binding.filter(|current| {
                    flow.as_ref()
                        .is_some_and(|flow| Arc::ptr_eq(&current.flow, flow))
                });
                let mut trusted_opener = false;
                let shortcut = opener.and_then(|(opener, phone, direct, stamp)| {
                    let current = same_binding?;
                    let matching_stamp = stamp.as_ref().is_some_and(|stamp| {
                        current
                            .operator_app
                            .as_ref()
                            .map_or(stamp.launch_incarnation.is_none(), |bound| {
                                bound.same_generation(stamp)
                            })
                    });
                    trusted_opener = matching_stamp || phone.is_some();
                    (allow_shortcut
                        && (trusted_opener || (routine_direct && direct && stamp.is_none())))
                    .then(|| self.shortcut_context(stamp, phone, Some(route), opener))
                });
                let names =
                    PromptNames::new(
                        &module_id,
                        registration.manifest.display_name.as_deref(),
                        opener_display_name
                            .as_deref()
                            .filter(|_| same_binding.is_some()),
                    )
                    .opened_by_alfonso(opened_by_alfonso && same_binding.is_some())
                    .asked_over(same_binding.and(named).and_then(|binding| {
                        evidence.as_ref()?.recheck(binding, restrict_undeclared)
                    }));
                let asked_by = names.asked_by();
                let phone = binding.and_then(|binding| {
                    PhoneContext::from_route(binding, asked_by, &self.forwarding, &self.registry)
                });
                let any_device = binding.and_then(|binding| {
                    AnyDeviceContext::for_operator_confirm(
                        binding,
                        asked_by,
                        &self.forwarding,
                        &self.registry,
                        self.activity.as_ref(),
                        relay_ready,
                    )
                });
                confirms.admit_with_shortcut(
                    ctx,
                    frame,
                    &module_id,
                    nonce_proven,
                    request,
                    binding,
                    names,
                    shortcut,
                    phone,
                    any_device,
                    restrict_undeclared && !trusted_opener,
                    self.question_details(),
                    approver_confirmation,
                )
            })
            .map_err(RouterError::Forwarding)
    }

    pub(crate) fn shortcut_context(
        &self,
        stamp: Option<OperatorAppStamp>,
        phone_fingerprint: Option<String>,
        route: Option<(u16, u32)>,
        stamp_owner: ConnectionId,
    ) -> crate::operator_confirm::ShortcutContext {
        crate::operator_confirm::ShortcutContext {
            ledger: self.activity.clone(),
            forwarding: self.forwarding.clone(),
            launches: self.launch_table.clone(),
            stamp,
            phone_fingerprint,
            route,
            connections: self.operator_apps.clone(),
            stamp_owner: Some(stamp_owner),
            #[cfg(target_os = "linux")]
            handler: Some(self.clone()),
            #[cfg(test)]
            hooks: Default::default(),
        }
    }
}
