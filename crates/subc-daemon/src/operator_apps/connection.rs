//! Connection-bound peer evidence. Initial recognition is shared by every
//! caller on a connection; revalidation checks a snapshot without holding locks.

use super::*;
#[cfg(target_os = "macos")]
use crate::operator_apps::RecognitionProgress;
use crate::operator_apps::{Admission, OperatorAppStamp, EVIDENCE_BUDGET};
use std::time::Instant;
use subc_os::local_peer::CapturedPeer;
use tokio::sync::watch;

#[derive(Debug)]
pub(super) struct PeerCapture {
    peer: CapturedPeer,
    #[cfg(target_os = "macos")]
    opened: crate::operator_apps::dev_builds::ConnectionOpened,
    recognized: Mutex<Option<Recognition>>,
    #[cfg(target_os = "macos")]
    revoked: std::sync::OnceLock<String>,
    #[cfg(target_os = "macos")]
    last_running_warning: Mutex<Option<Instant>>,
}

impl PeerCapture {
    pub(super) fn observed_pid(&self) -> Option<u32> {
        match self.peer.observation() {
            subc_os::local_peer::ObservedPeer::Observed(peer) => Some(peer.pid),
            subc_os::local_peer::ObservedPeer::Unobserved => None,
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn local_caller(&self) -> Option<subc_os::socket_peer::SocketPeer> {
        Some(subc_os::socket_peer::SocketPeer {
            pid: self.observed_pid()?,
            executable: self.peer.running_executable()?,
        })
    }
}

#[derive(Clone, Debug)]
struct Recognition {
    deadline: Instant,
    verdict: watch::Receiver<RecognitionVerdict>,
    #[cfg(target_os = "macos")]
    progress: Arc<RecognitionProgress>,
}

impl Recognition {
    fn fresh_stamp(
        &self,
        arrived: Instant,
        stamp: &Option<OperatorAppStamp>,
    ) -> Option<OperatorAppStamp> {
        #[cfg(not(target_os = "macos"))]
        let _ = arrived;
        #[cfg(target_os = "macos")]
        if !self.progress.returned_after(arrived) {
            return None;
        }
        stamp.clone()
    }
}

#[derive(Debug)]
enum RecognitionVerdict {
    Pending,
    AdmissionRefused,
    Retry(Option<subc_control::ConnectionDevBuild>),
    Complete {
        stamp: Option<OperatorAppStamp>,
        dev_build: Option<subc_control::ConnectionDevBuild>,
    },
}

#[derive(Default)]
struct RecognizedPeer {
    fresh: Option<OperatorAppStamp>,
    dev_build: Option<subc_control::ConnectionDevBuild>,
    #[cfg(target_os = "macos")]
    check_running: Option<Arc<PeerCapture>>,
}

pub(super) struct RouteOperatorApp {
    stamp: OperatorAppStamp,
    #[cfg(target_os = "macos")]
    revocation_revision: u64,
}

impl RouteOperatorApp {
    pub(super) fn into_current_stamp(self) -> Option<OperatorAppStamp> {
        #[cfg(target_os = "macos")]
        if self
            .stamp
            .dev_revocation_revision()
            .is_some_and(|current| current != self.revocation_revision)
        {
            return None;
        }
        Some(self.stamp)
    }
}

impl From<CapturedPeer> for PeerCapture {
    fn from(peer: CapturedPeer) -> Self {
        Self {
            peer,
            #[cfg(target_os = "macos")]
            opened: crate::operator_apps::dev_builds::ConnectionOpened::now(),
            recognized: Default::default(),
            #[cfg(target_os = "macos")]
            revoked: Default::default(),
            #[cfg(target_os = "macos")]
            last_running_warning: Default::default(),
        }
    }
}

type StampMap = Mutex<HashMap<ConnectionId, OperatorAppStamp>>;

#[cfg(all(test, target_os = "macos"))]
#[path = "route_stamp_tests.rs"]
mod operator_apps_route_stamp_tests;

impl ControlHandler {
    pub(crate) fn record_captured_peer(&self, connection: ConnectionId, peer: CapturedPeer) {
        self.record_observed_peer(connection, peer.observation().clone());
        #[cfg(windows)]
        {
            if let Some(identity) = self.config_windows_launch_identity(&peer) {
                // Keep the connect-time incarnation; looking it up later from
                // a numeric pipe-client PID could match a replacement process.
                self.config_desktop_stamps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(connection, identity);
            }
            if let Some(stamp) = self.stamp_windows_launch(&peer) {
                self.operator_apps
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(connection, stamp);
            }
        }
        self.captured_peers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(connection, Arc::new(peer.into()));
    }

    /// A caller joining the initial verification can use that fresh verdict
    /// without submitting a second native check.
    async fn recognize_peer(
        &self,
        connection: ConnectionId,
        admission: Admission,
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
        let mut retry_deadline = None;
        loop {
            let recognition = {
                let mut slot = capture.recognized.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                let pending = if let Some(active) = slot.as_ref() {
                    // A timed-out waiter is not evidence that Security.framework
                    // returned. Resubmitting here could hang the other worker.
                    #[cfg(target_os = "macos")]
                    if now >= active.deadline && active.progress.is_running() {
                        return RecognizedPeer {
                            check_running: Some(capture.clone()),
                            ..Default::default()
                        };
                    }
                    match &*active.verdict.borrow() {
                        RecognitionVerdict::Complete { stamp, dev_build } => {
                            return RecognizedPeer {
                                fresh: if retry_deadline == Some(active.deadline)
                                    && Instant::now() < active.deadline
                                {
                                    active.fresh_stamp(arrived, stamp)
                                } else {
                                    None
                                },
                                dev_build: dev_build.clone(),
                                #[cfg(target_os = "macos")]
                                check_running: None,
                            };
                        }
                        RecognitionVerdict::Pending if now < active.deadline => {
                            Some(active.clone())
                        }
                        RecognitionVerdict::AdmissionRefused
                            if admission == Admission::Wait && now < active.deadline =>
                        {
                            retry_deadline.get_or_insert(active.deadline);
                            None
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(active) = pending {
                    active
                } else {
                    let deadline = retry_deadline.unwrap_or(now + EVIDENCE_BUDGET);
                    if now >= deadline {
                        return RecognizedPeer::default();
                    }
                    let (tx, verdict) = watch::channel(RecognitionVerdict::Pending);
                    let active = Recognition {
                        deadline,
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
                        if evidence.is_err() {
                            tx.send_replace(RecognitionVerdict::AdmissionRefused);
                            return;
                        }
                        if let Ok(Some(evidence)) = evidence {
                            let captures = handler
                                .captured_peers
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if Instant::now() < deadline
                                && captures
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
                                    verified = Some(stamp.clone());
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
                                        handler
                                            .operator_apps
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .insert(connection, stamp);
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
            let deadline = retry_deadline.map_or(recognition.deadline, |retry| {
                retry.min(recognition.deadline)
            });
            let waiting = matches!(*verdict.borrow_and_update(), RecognitionVerdict::Pending);
            if (waiting
                && !matches!(
                    tokio::time::timeout_at(deadline.into(), verdict.changed()).await,
                    Ok(Ok(()))
                ))
                || Instant::now() >= deadline
            {
                return RecognizedPeer::default();
            }
            let result = match &*verdict.borrow() {
                RecognitionVerdict::Complete { stamp, dev_build } => RecognizedPeer {
                    fresh: recognition.fresh_stamp(arrived, stamp),
                    dev_build: dev_build.clone(),
                    #[cfg(target_os = "macos")]
                    check_running: None,
                },
                RecognitionVerdict::Retry(dev_build) => RecognizedPeer {
                    fresh: None,
                    dev_build: dev_build.clone(),
                    #[cfg(target_os = "macos")]
                    check_running: None,
                },
                RecognitionVerdict::AdmissionRefused
                    if admission == Admission::Wait && Instant::now() < deadline =>
                {
                    // A describe request can start recognition with immediate
                    // admission. A bind that shares that attempt can still wait
                    // for capacity, but only for the remainder of its budget.
                    retry_deadline = Some(deadline);
                    #[cfg(all(test, target_os = "macos"))]
                    if let Some(lane) = &self.operator_app_policy.test_lane {
                        lane.probe_check(
                            crate::peer_identity_lane::CheckPoint::RecognitionRetrying,
                        );
                    }
                    continue;
                }
                RecognitionVerdict::Pending | RecognitionVerdict::AdmissionRefused => {
                    RecognizedPeer::default()
                }
            };
            return result;
        }
    }

    async fn recognize_operator_peer(
        &self,
        connection: ConnectionId,
        admission: Admission,
    ) -> RecognizedPeer {
        if self.operator_app_policy.macos_enabled {
            self.recognize_peer(connection, admission).await
        } else {
            RecognizedPeer::default()
        }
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
            self.forwarding.request_connection_close(
                *connection,
                CloseReason::new("app_untrusted", "The desktop build's trust was removed."),
            );
            false
        });
    }

    async fn current_stamp(
        &self,
        stamps: &StampMap,
        connection: ConnectionId,
        delivery_required: bool,
    ) -> Option<OperatorAppStamp> {
        let fresh = if delivery_required {
            self.recognize_operator_peer(connection, Admission::Immediate)
                .await
                .fresh
        } else {
            self.recognize_peer(connection, Admission::Immediate)
                .await
                .fresh
        };
        let stamp = Self::cached_stamp(stamps, connection)?;
        if delivery_required && !stamp.delivery_enabled(&self.operator_app_policy) {
            return None;
        }
        let freshly_verified = fresh.is_some_and(|fresh| fresh.same_generation(&stamp));
        if !freshly_verified && !stamp.revalidate_with_launches(&self.launch_table).await {
            return None;
        }
        Self::cached_stamp(stamps, connection).filter(|current| stamp.same_generation(current))
    }

    #[cfg(not(feature = "dev-desktop-approval"))]
    pub(super) async fn has_current_config_desktop_stamp(&self, connection: ConnectionId) -> bool {
        self.current_stamp(&self.config_desktop_stamps, connection, false)
            .await
            .is_some()
    }

    pub(super) async fn operator_shortcut_stamp(
        &self,
        connection: ConnectionId,
    ) -> Option<OperatorAppStamp> {
        self.current_stamp(&self.operator_apps, connection, true)
            .await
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
            #[cfg(target_os = "macos")]
            let revocation_revision = self
                .operator_app_policy
                .trusted_builds
                .revocation_revision();
            let recognized = self
                .recognize_operator_peer(connection, Admission::Wait)
                .await;
            #[cfg(target_os = "macos")]
            if let Some(capture) = recognized.check_running {
                let warn = {
                    let mut last = capture
                        .last_running_warning
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if last.is_none_or(|previous| previous.elapsed() >= Duration::from_secs(60)) {
                        *last = Some(Instant::now());
                        true
                    } else {
                        false
                    }
                };
                if warn {
                    warn!(
                        connection_id = connection.get(),
                        module_id = target_module_id,
                        reason = "check_running",
                        "route.bind operator app recognition is still running"
                    );
                }
                return None;
            }
            let stamp = self
                .deliverable_stamp(connection, recognized.fresh, Some(target_module_id))
                .await;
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

    async fn deliverable_stamp(
        &self,
        connection: ConnectionId,
        fresh: Option<OperatorAppStamp>,
        target_module_id: Option<&str>,
    ) -> Option<OperatorAppStamp> {
        let stamp = Self::cached_stamp(&self.operator_apps, connection)?;
        if !stamp.delivery_enabled(&self.operator_app_policy) {
            return None;
        }
        #[cfg(all(test, target_os = "macos"))]
        if stamp.delivery_fixture {
            return Some(stamp);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (fresh, target_module_id);
        #[cfg(target_os = "macos")]
        {
            if !fresh.is_some_and(|fresh| fresh.same_generation(&stamp)) {
                if let Some(module_id) = target_module_id {
                    match stamp.revalidate_route(&self.operator_app_policy).await {
                        Ok(true) => {}
                        Ok(false) => return None,
                        Err(failure) => {
                            if stamp.should_warn_route_check(failure) {
                                warn!(
                                    connection_id = connection.get(),
                                    module_id,
                                    reason = failure.reason(),
                                    "route.bind operator app stamp could not be revalidated"
                                );
                            }
                            return None;
                        }
                    }
                } else if !stamp.revalidate_with_launches(&self.launch_table).await {
                    return None;
                }
            }
            return Self::cached_stamp(&self.operator_apps, connection)
                .filter(|current| stamp.same_generation(current));
        }
        #[cfg(not(target_os = "macos"))]
        Some(stamp)
    }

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
        let recognized = self
            .recognize_operator_peer(ctx.connection_id, Admission::Immediate)
            .await;
        let stamp = self
            .deliverable_stamp(ctx.connection_id, recognized.fresh, None)
            .await;
        let operator_app = self.connection_operator_app(stamp.as_ref());
        let mut reply = subc_control::ConnectionDescribeReply::new(local, operator_app);
        if reply.operator_app.is_none() {
            reply.dev_build = recognized.dev_build;
            #[cfg(target_os = "macos")]
            {
                if reply.dev_build.is_none() {
                    if let Some(stamp) = Self::cached_stamp(&self.operator_apps, ctx.connection_id)
                        .filter(OperatorAppStamp::is_dev_build)
                    {
                        reply.dev_build = crate::peer_identity_lane::PeerIdentityLane::native()
                            .run(move || stamp.dev_store_diagnostic())
                            .await
                            .flatten();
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

impl ControlHandler {
    pub(super) async fn handle_operator_confirm(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        use crate::operator_confirm::{audit, Outcome, ShortcutContext};
        let registration = self
            .registry
            .get_module_by_connection(ctx.connection_id)
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?;
        let Some(registration) = registration else {
            let outcome = Outcome::refusal("not_registered");
            audit("", "", "", &outcome, Duration::ZERO, Duration::ZERO, false);
            return Ok(vec![outcome.frame(&frame)]);
        };
        let request = match serde_json::from_slice::<OperatorConfirmRequest>(&frame.body) {
            Ok(request) => request,
            Err(_) => {
                let outcome = Outcome::refusal("invalid_control_body");
                audit("", "", "", &outcome, Duration::ZERO, Duration::ZERO, false);
                return Ok(vec![outcome.frame(&frame)]);
            }
        };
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
        let candidate = if nonce_proven
            && crate::operator_confirm::valid_summary(&request.summary)
            && declared
        {
            self.forwarding
                .with_operator_route(ctx.connection_id, route.0, route.1, |binding| {
                    binding.map(|binding| {
                        (
                            binding.flow.clone(),
                            binding.client_connection_id,
                            ShortcutContext::phone_fingerprint(&self.operator_app_policy, binding),
                        )
                    })
                })
                .map_err(RouterError::Forwarding)?
        } else {
            None
        };
        let shortcut = if let Some((flow, opener, phone)) = candidate {
            let stamp = if phone.is_none() {
                self.operator_shortcut_stamp(opener).await
            } else {
                None
            };
            (phone.is_some() || stamp.is_some()).then(|| {
                (
                    flow,
                    self.shortcut_context(stamp, phone, Some(route), opener),
                )
            })
        } else {
            None
        };
        let confirms = self.forwarding.operator_confirms();
        self.forwarding
            .with_operator_route(ctx.connection_id, route.0, route.1, |binding| {
                let shortcut = shortcut.and_then(|(flow, context)| {
                    binding
                        .filter(|current| {
                            Arc::ptr_eq(&current.flow, &flow)
                                && context.stamp.as_ref().is_none_or(|stamp| {
                                    current
                                        .operator_app
                                        .as_ref()
                                        .map_or(stamp.launch_incarnation.is_none(), |bound| {
                                            bound.same_generation(stamp)
                                        })
                                })
                        })
                        .map(|_| context)
                });
                confirms.admit_with_shortcut(
                    ctx,
                    frame,
                    module_id,
                    nonce_proven,
                    request,
                    binding,
                    shortcut,
                )
            })
            .map_err(RouterError::Forwarding)
    }

    pub(super) fn shortcut_context(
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
            #[cfg(test)]
            hooks: Default::default(),
        }
    }
}
