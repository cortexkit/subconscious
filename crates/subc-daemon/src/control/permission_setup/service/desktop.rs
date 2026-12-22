#[cfg(target_os = "macos")]
use std::time::Instant;

use subc_control::PermissionSetupWatchRequest;

use crate::{
    forwarding::CloseReason, operator_apps::OperatorAppStamp, permission_setup::SetupWatch,
};

use super::{
    control_flags, monotonic_now, response_version, setup_error, writer_marker, CallLease, Code,
    ControlHandler, Frame, FrameType, RouteCtx, SetupOp, SetupWatchEnd, State, DENIED, INVALID,
};

pub(super) struct Desktop {
    pub(super) stamp: OperatorAppStamp,
    pub(super) revision: Option<u64>,
}

impl ControlHandler {
    pub(super) fn setup_desktop_carrier(&self, ctx: &RouteCtx) -> bool {
        !ctx.egress.ingress_terminal()
            && !ctx.egress.egress_terminal()
            && self
                .local_connections
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&ctx.connection_id)
            && self.claims.binding(ctx.connection_id).is_none()
            && self
                .forwarding
                .module_endpoint_for_connection(ctx.connection_id)
                .is_ok_and(|endpoint| endpoint.is_none())
    }

    fn setup_stamp(&self, ctx: &RouteCtx) -> Option<OperatorAppStamp> {
        self.operator_apps
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&ctx.connection_id)
            .filter(|stamp| self.is_setup_stamp(stamp))
            .cloned()
    }

    fn is_setup_stamp(&self, stamp: &OperatorAppStamp) -> bool {
        #[cfg(test)]
        if self
            .setup
            .as_ref()
            .is_some_and(|service| service.test.is_some())
        {
            return stamp.app.app == "alfonso-desktop";
        }
        stamp.app.app == "alfonso-desktop" && stamp.delivery_enabled(&self.operator_app_policy)
    }

    async fn admit_setup_desktop(&self, ctx: &RouteCtx) -> Option<Desktop> {
        #[cfg(target_os = "macos")]
        if self.setup_stamp(ctx).is_none() {
            self.recognize_setup_peer(ctx.connection_id).await;
        }
        let stamp = self.setup_stamp(ctx)?;
        self.revalidate_setup_desktop(ctx, &stamp).await
    }

    pub(super) async fn revalidate_setup_desktop(
        &self,
        ctx: &RouteCtx,
        stamp: &OperatorAppStamp,
    ) -> Option<Desktop> {
        #[cfg(test)]
        if let Some(test) = self
            .setup
            .as_ref()
            .and_then(|service| service.test.as_ref())
        {
            let revision = test.revision();
            if test.revalidate(ctx.connection_id).await {
                return Some(Desktop {
                    stamp: stamp.clone(),
                    revision: Some(revision),
                });
            }
            self.reject_setup_stamp(ctx, stamp);
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            let revision = stamp.dev_revocation_revision();
            if matches!(
                stamp
                    .revalidate_route(
                        &self.operator_app_policy,
                        Instant::now() + crate::operator_apps::BIND_EVIDENCE_BUDGET
                    )
                    .await,
                Ok(true)
            ) {
                return Some(Desktop {
                    stamp: stamp.clone(),
                    revision,
                });
            }
            self.reject_setup_stamp(ctx, stamp);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = stamp;
        None
    }

    fn reject_setup_stamp(&self, ctx: &RouteCtx, stamp: &OperatorAppStamp) {
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        if stamps
            .get(&ctx.connection_id)
            .is_some_and(|current| current.same_generation(stamp))
        {
            if let Some(setup) = &self.setup {
                setup.revoke(ctx.connection_id);
            }
        }
    }

    // Desktop revocation takes the stamps lock before the setup lock, too.
    // Native checks never run under either lock. A writer turn is a one-shot
    // handoff, not a socket write, so it is safe to consume in the commit.
    pub(super) fn with_current_desktop<T>(
        &self,
        call: &CallLease,
        ctx: &RouteCtx,
        desktop: &Desktop,
        commit: impl FnOnce(&mut State) -> Result<T, Code>,
    ) -> Result<T, Code> {
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = call.service.lock();
        if call.current(&mut state).is_none()
            || call.end.borrow().is_some()
            || !self.setup_desktop_carrier(ctx)
            || !stamps.get(&ctx.connection_id).is_some_and(|current| {
                current.same_generation(&desktop.stamp) && self.is_setup_stamp(current)
            })
        {
            return Err(DENIED);
        }
        #[cfg(test)]
        if let Some(test) = &call.service.test {
            return if desktop.revision == Some(test.revision()) {
                commit(&mut state)
            } else {
                Err(DENIED)
            };
        }
        #[cfg(target_os = "macos")]
        return desktop
            .stamp
            .with_setup_revision(desktop.revision, || commit(&mut state))
            .ok_or(DENIED)?;
        #[cfg(not(target_os = "macos"))]
        Err(DENIED)
    }

    pub(super) async fn run_setup_desktop(
        &self,
        call: CallLease,
        ctx: RouteCtx,
        frame: Frame,
        op: SetupOp,
    ) {
        let desktop = tokio::select! {
            biased;
            end = call.ended() => {
                if end == SetupWatchEnd::Revoked { self.send_setup_error(&call, &ctx, &frame, DENIED).await; }
                return;
            }
            desktop = self.admit_setup_desktop(&ctx) => desktop,
        };
        let Some(desktop) = desktop else {
            self.send_setup_error(&call, &ctx, &frame, DENIED).await;
            return;
        };
        let result = if matches!(op, SetupOp::Watch) {
            self.run_setup_watch(&call, &ctx, &frame, desktop).await
        } else {
            self.run_setup_read(&call, &ctx, &frame, desktop, op).await
        };
        if let Err(code) = result {
            self.send_setup_error(&call, &ctx, &frame, code).await;
        }
    }

    async fn send_setup_error(
        &self,
        call: &CallLease,
        ctx: &RouteCtx,
        request: &Frame,
        code: Code,
    ) {
        if ctx.egress.egress_terminal() {
            return;
        }
        // A terminal error does not hold a service slot. If the socket is
        // backpressured, cancellation or disconnect can still stop the send.
        let permit = tokio::select! {
            biased;
            _ = call.cancelled() => return,
            permit = ctx.egress.reserve_owned() => permit,
        };
        let Ok(permit) = permit else {
            self.setup_writer_lost(ctx);
            return;
        };
        let mut state = call.service.lock();
        if let Some(entry) = call
            .current(&mut state)
            .filter(|entry| !entry.terminal_claimed)
        {
            entry.terminal_claimed = true;
            let code = if *entry.end.borrow() == Some(SetupWatchEnd::Revoked) {
                DENIED
            } else {
                code
            };
            if let Ok(frame) = setup_error(request, code) {
                permit.send(frame);
            }
        }
    }

    async fn run_setup_watch(
        &self,
        call: &CallLease,
        ctx: &RouteCtx,
        frame: &Frame,
        desktop: Desktop,
    ) -> Result<(), Code> {
        let mut watch = self.with_current_desktop(call, ctx, &desktop, |state| {
            if !frame.header.flags.is_subscription()
                || serde_json::from_slice::<PermissionSetupWatchRequest>(&frame.body).is_err()
            {
                return Err(INVALID);
            }
            let watch = state
                .requests
                .open_watch(ctx.connection_id)
                .map_err(|error| error.code())?;
            call.current(state).expect("current setup watch call").watch = Some(watch.key);
            Ok(watch)
        })?;
        let end = self
            .deliver_setup_watch(call, ctx, frame, &desktop, &mut watch)
            .await;
        {
            let mut state = call.service.lock();
            state.requests.close_watch(watch.key, end);
            if let Some(entry) = call.current(&mut state) {
                entry.watch = None;
            }
        }
        if end == SetupWatchEnd::Revoked {
            Err(DENIED)
        } else {
            Ok(())
        }
    }

    async fn deliver_setup_watch(
        &self,
        call: &CallLease,
        ctx: &RouteCtx,
        request: &Frame,
        admitted: &Desktop,
        watch: &mut SetupWatch,
    ) -> SetupWatchEnd {
        loop {
            if let Err(end) = watch.wait_for_snapshot().await {
                return end;
            }
            let turn = tokio::select! {
                biased;
                end = watch.wait_for_end() => return end,
                turn = ctx.egress.reserve_writer_turn(writer_marker(request)) => turn,
            };
            let Some(turn) = turn else {
                return self.setup_writer_lost(ctx);
            };
            let desktop = tokio::select! {
                biased;
                end = watch.wait_for_end() => return end,
                desktop = self.revalidate_setup_desktop(ctx, &admitted.stamp) => desktop,
            };
            let Some(desktop) = desktop else {
                return SetupWatchEnd::Revoked;
            };
            let finished = self.with_current_desktop(call, ctx, &desktop, |state| {
                if call.current(state).and_then(|call| call.watch) != Some(watch.key) {
                    return Err(DENIED);
                }
                self.prune_setup_requests(state);
                state
                    .requests
                    .publish_snapshot(watch.key, monotonic_now(), |snapshot| {
                        let body = serde_json::to_vec(&snapshot)
                            .expect("bounded setup snapshot serializes");
                        let push = Frame::build_with_version(
                            response_version(request),
                            FrameType::Push,
                            control_flags(),
                            0,
                            0,
                            request.header.corr,
                            body,
                        )
                        .expect("bounded setup snapshot fits");
                        turn.publish(push)
                    })
                    .ok_or(DENIED)
            });
            match finished {
                Ok(Some(finished)) => tokio::select! {
                    biased;
                    end = watch.wait_for_end() => return end,
                    result = finished => if result.is_err() { return self.setup_writer_lost(ctx); },
                },
                Ok(None) => return self.setup_writer_lost(ctx),
                Err(_) => return SetupWatchEnd::Revoked,
            }
        }
    }

    pub(super) fn setup_writer_lost(&self, ctx: &RouteCtx) -> SetupWatchEnd {
        if !ctx.egress.egress_terminal() {
            self.forwarding.request_connection_close(
                ctx.connection_id,
                CloseReason::new(
                    "writer_unavailable",
                    "Permission setup writer is unavailable.",
                ),
            );
        }
        SetupWatchEnd::Closed
    }
}
