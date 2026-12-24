//! Connection-local ownership of staged upgrades and channel-zero correlations.

use super::{control_error_body_frame, ControlHandler, Frame, FrameType, RouteCtx, RouterError};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use subc_control::upgrade_in_place::UPGRADE_NOT_PREPARED;
use subc_control::{
    upgrade_in_place::{UPGRADE_BUSY, UPGRADE_IN_PLACE_UNSUPPORTED},
    DaemonCommitUpgradeRequest, DaemonPrepareUpgradeRequest,
};
use subc_protocol::ErrorBody;
use tokio::sync::watch;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod delivery;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod release;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod review;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) mod tests;

#[derive(Debug, Default, Clone)]
pub(crate) struct Ownership(
    Arc<Mutex<State>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))] Arc<tokio::sync::Notify>,
);

#[derive(Debug, Default)]
struct State {
    slot: Option<Slot>,
    closed: bool,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    image_check: bool,
    // Ordinary requests may already share correlations. Count their producers
    // independently and enforce exclusivity only for staged operations.
    work: HashMap<u64, Work>,
}

#[derive(Debug, Default)]
struct Work {
    count: usize,
    staged_commit: bool,
}

#[derive(Debug)]
struct Slot {
    corr: u64,
    revoked: Arc<watch::Sender<bool>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    approved: Option<delivery::Approved>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.revoked.send_replace(true);
    }
}

pub(crate) struct ControlWork {
    owner: Ownership,
    corr: u64,
}

impl Drop for ControlWork {
    fn drop(&mut self) {
        let mut state = self.owner.lock();
        if let std::collections::hash_map::Entry::Occupied(mut work) = state.work.entry(self.corr) {
            work.get_mut().count -= 1;
            if work.get().count == 0 {
                work.remove();
            }
        }
    }
}

/// A callback may outlive its prepare task. Its identity never matches a
/// later reservation, even when both were assigned the same wire correlation.
#[derive(Clone, Debug)]
struct Reservation {
    owner: Ownership,
    revoked: Arc<watch::Sender<bool>>,
}

pub(crate) struct PrepareTask(Reservation);

impl PrepareTask {
    pub(crate) async fn revoked(&self) {
        let _ = self
            .0
            .revoked
            .subscribe()
            .wait_for(|revoked| *revoked)
            .await;
    }
}

impl Drop for PrepareTask {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Reservation {
    fn owns(&self, state: &State) -> bool {
        state
            .slot
            .as_ref()
            .is_some_and(|slot| Arc::ptr_eq(&slot.revoked, &self.revoked))
    }

    fn release(&self) {
        let mut state = self.owner.lock();
        if self.owns(&state) {
            state.slot = None;
        }
    }
}

#[must_use]
pub(crate) struct ReaderLifetime(Ownership);

impl Drop for ReaderLifetime {
    fn drop(&mut self) {
        self.0.close();
    }
}

pub(crate) struct TakenCommit {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    approved: Option<delivery::Approved>,
    collision: bool,
}

impl Ownership {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn reader_lifetime(&self) -> ReaderLifetime {
        ReaderLifetime(self.clone())
    }

    pub(crate) fn revoke(&self) {
        self.lock().slot = None;
    }

    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.slot = None;
    }

    pub(crate) async fn approval_write_failed(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.1.notified().await;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        std::future::pending::<()>().await;
    }

    pub(crate) fn cancel(&self, corr: u64) -> bool {
        let mut state = self.lock();
        state.expire();
        if state.slot.as_ref().is_some_and(|slot| slot.corr == corr) {
            state.slot = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn start_prepare(&self, corr: u64) -> Result<PrepareTask, ErrorBody> {
        let mut state = self.lock();
        // A terminal fence can beat a reader that has already accepted the
        // frame but has not yet reserved the slot.
        if state.closed {
            return Err(busy("connection_closing"));
        }
        state.expire();
        if state.work.contains_key(&corr) {
            return Err(busy("correlation"));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if state.image_check {
            return Err(busy("prepare_image_check"));
        }
        if state.slot.is_some() {
            return Err(busy("prepare"));
        }
        let revoked = Arc::new(watch::Sender::new(false));
        state.slot = Some(Slot {
            corr,
            revoked: revoked.clone(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            approved: None,
        });
        Ok(PrepareTask(Reservation {
            owner: self.clone(),
            revoked,
        }))
    }

    pub(crate) fn take_commit(&self, corr: u64) -> TakenCommit {
        let mut state = self.lock();
        state.expire();
        let slot = state.slot.take();
        let collision =
            slot.as_ref().is_some_and(|slot| slot.corr == corr) || state.work.contains_key(&corr);
        TakenCommit {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            approved: slot.and_then(|mut slot| slot.approved.take()),
            collision,
        }
    }

    pub(crate) fn start_ordinary(&self, frame: &Frame) -> Result<Option<ControlWork>, ErrorBody> {
        // Other channel-zero requests that emit correlated replies can also
        // collide with a staged reservation. CANCEL is handled separately.
        if frame.header.channel != 0
            || !matches!(
                frame.header.ty,
                FrameType::Request | FrameType::Hello | FrameType::Ping
            )
        {
            return Ok(None);
        }
        let mut state = self.lock();
        state.expire();
        let corr = frame.header.corr;
        if state.slot.as_ref().is_some_and(|slot| slot.corr == corr)
            || state.work.get(&corr).is_some_and(|work| work.staged_commit)
        {
            return Err(busy("correlation"));
        }
        Ok(Some(self.add_work(&mut state, corr, false)))
    }

    pub(crate) fn detached_work(&self, corr: u64) -> ControlWork {
        self.add_work(&mut self.lock(), corr, false)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn detached_commit_work(&self, corr: u64) -> ControlWork {
        // The reader has already checked for collisions and cannot handle
        // another frame until commit admission hands off the reply producer.
        self.add_work(&mut self.lock(), corr, true)
    }

    fn add_work(&self, state: &mut State, corr: u64, staged_commit: bool) -> ControlWork {
        let work = state.work.entry(corr).or_default();
        work.count += 1;
        work.staged_commit |= staged_commit;
        ControlWork {
            owner: self.clone(),
            corr,
        }
    }
}

impl State {
    fn expire(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self
            .slot
            .as_ref()
            .and_then(|slot| slot.approved.as_ref())
            .is_some_and(|grant| !grant.is_live())
        {
            self.slot = None;
        }
    }
}

fn busy(reason: &str) -> ErrorBody {
    ErrorBody::new(UPGRADE_BUSY, "daemon upgrade is busy")
        .with_detail(serde_json::json!({"reason": reason}))
}

fn unsupported() -> ErrorBody {
    ErrorBody::new(
        UPGRADE_IN_PLACE_UNSUPPORTED,
        "staged daemon upgrade runtime is unavailable",
    )
}

fn invalid(err: serde_json::Error) -> ErrorBody {
    ErrorBody::new(
        "invalid_control_body",
        format!("malformed staged daemon upgrade body: {err}"),
    )
}

pub(super) fn with_attempt_id(mut refusal: ErrorBody, attempt_id: &str) -> ErrorBody {
    let mut detail = match refusal.detail.take() {
        Some(serde_json::Value::Object(detail)) => detail,
        _ => serde_json::Map::new(),
    };
    detail.insert("attempt_id".into(), attempt_id.into());
    refusal.detail = Some(detail.into());
    refusal
}

impl ControlHandler {
    fn staged_refusal(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        op: &str,
    ) -> Result<Option<ErrorBody>, RouterError> {
        let connection = ctx.connection_id;
        if self.claims.binding(connection).is_some()
            || self.supervisor.registration_spawn(connection).is_some()
            || self
                .forwarding
                .module_endpoint_for_connection(connection)
                .map_err(RouterError::Forwarding)?
                .is_some()
            || !matches!(
                self.supervisor_requester(ctx, frame.header.corr)?,
                super::Principal::Direct
            )
        {
            return Ok(Some(ErrorBody::new(
                "unsupported_control_frame",
                "staged daemon upgrade requires a Direct connection",
            )));
        }
        if let Some(refusal) = self.recovery_request_refusal(ctx, frame, Some(op))? {
            return serde_json::from_slice(&refusal.body)
                .map(Some)
                .map_err(|error| {
                    RouterError::backend(
                        0,
                        frame.header.corr,
                        format!("invalid recovery refusal: {error}"),
                    )
                });
        }
        if self.forwarding.upgrade_admission.phase().fenced() {
            return Ok(Some(busy("upgrade")));
        }
        Ok(None)
    }

    pub(crate) async fn prepare_staged(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        task: PrepareTask,
    ) -> Result<(), RouterError> {
        // Keep the task owner outside the cancellable future: a CANCEL can win
        // before this task is polled, during review, or while handing off a reply.
        tokio::select! {
            biased;
            () = task.revoked() => Ok(()),
            result = self.prepare_staged_inner(ctx, frame, &task) => result,
        }
    }

    fn check_staged_prepare(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
    ) -> Result<Result<DaemonPrepareUpgradeRequest, ErrorBody>, RouterError> {
        let request = match serde_json::from_slice::<DaemonPrepareUpgradeRequest>(&frame.body) {
            Ok(request) => request,
            Err(error) => return Ok(Err(invalid(error))),
        };
        self.record_control_usage(ctx.connection_id, DaemonPrepareUpgradeRequest::OP);
        if let Some(refusal) = self.staged_refusal(ctx, frame, DaemonPrepareUpgradeRequest::OP)? {
            return Ok(Err(refusal));
        }
        Ok(Ok(request))
    }

    async fn prepare_staged_inner(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        _task: &PrepareTask,
    ) -> Result<(), RouterError> {
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        if let Some(hook) = &self.staged_prepare_test_hook {
            return match self.check_staged_prepare(ctx, &frame)? {
                Ok(_) => hook.prepare(ctx, frame, _task).await,
                Err(refusal) => {
                    ctx.egress
                        .send(control_error_body_frame(&frame, refusal)?)
                        .await
                }
            };
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return self
            .review_and_deliver_staged_prepare(ctx, frame, _task)
            .await;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        ctx.egress
            .send(control_error_body_frame(
                &frame,
                self.check_staged_prepare(ctx, &frame)?
                    .err()
                    .unwrap_or_else(unsupported),
            )?)
            .await
    }

    pub(crate) fn commit_staged(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        taken: TakenCommit,
    ) -> Result<Option<Frame>, RouterError> {
        let request = match serde_json::from_slice::<DaemonCommitUpgradeRequest>(&frame.body) {
            Ok(request) => request,
            Err(error) => return control_error_body_frame(&frame, invalid(error)).map(Some),
        };
        self.record_control_usage(ctx.connection_id, DaemonCommitUpgradeRequest::OP);
        let refusal = if taken.collision {
            busy("correlation")
        } else if let Some(refusal) =
            self.staged_refusal(ctx, &frame, DaemonCommitUpgradeRequest::OP)?
        {
            refusal
        } else {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                match (taken.approved, &self.upgrade) {
                    (Some(grant), Some(runtime))
                        if grant.matches(&request) && runtime.matches_prepare_boot(&grant.boot) =>
                    {
                        let id = crate::supervise::handover::HexBytes::from_hex(
                            request.attempt_id().as_bytes(),
                        )
                        .expect("commit body validated the attempt id");
                        return runtime.start(
                            self,
                            ctx,
                            frame,
                            request.executable_sha256(),
                            Some(id),
                            grant.unasked,
                        );
                    }
                    (Some(grant), None) if grant.matches(&request) => unsupported(),
                    _ => ErrorBody::new(
                        UPGRADE_NOT_PREPARED,
                        "no matching prepared daemon upgrade on this connection",
                    ),
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            unsupported()
        };
        control_error_body_frame(&frame, with_attempt_id(refusal, request.attempt_id())).map(Some)
    }
}
