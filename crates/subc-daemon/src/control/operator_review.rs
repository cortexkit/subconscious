use std::{collections::HashMap, sync::Arc};

use subc_control::{
    ops, ConnectionDescribeReply, ConnectionOperatorReview, OperatorReviewAnswerOutcome,
    OperatorReviewAnswerReply, OperatorReviewAnswerRequest, OperatorReviewWatchRequest,
    ALREADY_WATCHING,
};
use subc_protocol::{
    error_codes,
    peer::OperatorApp,
    session::{OperatorReviewReadyReply, ANY_DEVICE_PRESENCE_CAPABILITY},
};

use crate::{
    operator_apps::OperatorAppStamp,
    operator_confirm::{
        attempt::{CheckedDesktopAnswer, DesktopAnswerCancellation, DesktopReviewAnswer},
        review_devices,
        review_watch::DesktopReviewWatch,
    },
};

use super::{
    control_error_frame, control_response_body_frame, response_version, ConnectionId,
    ControlHandler, Frame, RouteCtx, RouterError,
};

#[derive(Default)]
pub(super) struct ReviewConnections {
    watches: HashMap<ConnectionId, RegisteredWatch>,
    answers: HashMap<(ConnectionId, u64), Arc<DesktopAnswerCancellation>>,
}

struct RegisteredWatch {
    corr: u64,
    watch: Arc<DesktopReviewWatch>,
}

impl ControlHandler {
    pub(super) async fn handle_review_watch(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let fresh = self.review_evidence(ctx.connection_id).await;
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        if !self.review_desktop_mark(
            ctx.connection_id,
            stamps.get(&ctx.connection_id),
            fresh.as_ref(),
        )? {
            self.revoke_review_watch(ctx.connection_id);
            return carrier_required(&frame);
        }
        if let Some(refusal) =
            self.recovery_request_refusal(ctx, &frame, Some(ops::OPERATOR_REVIEW_WATCH))?
        {
            return Ok(vec![refusal]);
        }
        if !frame.header.flags.is_subscription()
            || serde_json::from_slice::<OperatorReviewWatchRequest>(&frame.body).is_err()
        {
            return invalid_review_body(&frame, "operator.review_watch requires a subscription.");
        }

        let mut reviews = self
            .review_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some((watch, delivery)) =
            DesktopReviewWatch::open(self.forwarding.operator_confirms(), ctx.connection_id)
        else {
            return Ok(vec![control_error_frame(
                &frame,
                ALREADY_WATCHING,
                "This connection already has a review watch.",
            )?]);
        };
        let corr = frame.header.corr;
        if let Some(previous) = reviews
            .watches
            .insert(ctx.connection_id, RegisteredWatch { corr, watch })
        {
            previous.watch.close();
        }
        let sink = ctx.egress.clone();
        let version = response_version(&frame);
        let work = sink.detached_control_work(corr);
        tokio::spawn(async move {
            let _work = work;
            delivery.run(sink, version, corr).await;
        });
        Ok(Vec::new())
    }

    pub(super) async fn handle_review_answer(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let connection = ctx.connection_id;
        let fresh = self.review_evidence(connection).await;
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        if !self.review_desktop_mark(connection, stamps.get(&connection), fresh.as_ref())? {
            self.revoke_review_watch(connection);
            return carrier_required(&frame);
        }
        if let Some(refusal) =
            self.recovery_request_refusal(ctx, &frame, Some(ops::OPERATOR_REVIEW_ANSWER))?
        {
            return Ok(vec![refusal]);
        }
        let Ok(request) = serde_json::from_slice::<OperatorReviewAnswerRequest>(&frame.body) else {
            return invalid_review_body(&frame, "Malformed operator.review_answer body.");
        };

        let mut reviews = self
            .review_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let key = (connection, frame.header.corr);
        // A retransmission on the still-pending correlation is not a new press.
        if reviews.answers.contains_key(&key) {
            return Ok(Vec::new());
        }
        let Some(watch) = reviews.watches.get(&connection) else {
            return Ok(vec![answer_reply(
                &frame,
                OperatorReviewAnswerOutcome::NotOpen,
            )?]);
        };
        let watch = watch.watch.clone();
        let pending = match watch.answer(request) {
            DesktopReviewAnswer::Immediate(outcome) => {
                return Ok(vec![answer_reply(&frame, outcome)?])
            }
            DesktopReviewAnswer::Pending(pending) => pending,
        };
        let cancel = Arc::new(pending.cancellation());
        reviews.answers.insert(key, cancel.clone());
        let handler = self.clone();
        let sink = ctx.egress.clone();
        let work = sink.detached_control_work(frame.header.corr);
        tokio::spawn(async move {
            let _work = work;
            let checked = pending.check().await;
            if let Some(outcome) = handler
                .finish_review_answer(key, &watch, &cancel, checked)
                .await
            {
                if let Ok(reply) = answer_reply(&frame, outcome) {
                    let _ = sink.send(reply).await;
                }
            }
        });
        Ok(Vec::new())
    }

    async fn finish_review_answer(
        &self,
        key: (ConnectionId, u64),
        watch: &DesktopReviewWatch,
        cancel: &Arc<DesktopAnswerCancellation>,
        checked: CheckedDesktopAnswer,
    ) -> Option<OperatorReviewAnswerOutcome> {
        let fresh = self.review_evidence(key.0).await;
        // Hold the mark through the transition so revocation cannot land between
        // the authority check and the core's attempt/route/deadline checks.
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        let current = self
            .review_desktop_mark(key.0, stamps.get(&key.0), fresh.as_ref())
            .unwrap_or(false);
        let mut reviews = self
            .review_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if reviews
            .answers
            .get(&key)
            .is_some_and(|active| Arc::ptr_eq(active, cancel))
        {
            reviews.answers.remove(&key);
            if !current {
                watch.revoke();
            }
            Some(checked.finish(current))
        } else {
            None
        }
    }

    async fn review_evidence(&self, _connection: ConnectionId) -> Option<OperatorAppStamp> {
        #[cfg(target_os = "linux")]
        return self.linux_review_stamp(_connection).await;
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Whether the service recognises this connection as the desktop app's now.
    /// macOS and Windows keep the answer per connection. An app that hasn't sent
    /// `connection.describe` or opened a route has none yet, so look first.
    #[cfg(feature = "key-list")]
    pub(super) async fn is_desktop_connection(
        &self,
        connection: ConnectionId,
    ) -> Result<bool, RouterError> {
        let fresh = self.review_evidence(connection).await;
        #[cfg(target_os = "macos")]
        self.recognize_setup_peer(connection).await;
        #[cfg(windows)]
        let _ = self.operator_shortcut_stamp(connection).await;
        let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
        self.review_desktop_mark(connection, stamps.get(&connection), fresh.as_ref())
    }

    fn review_desktop_mark(
        &self,
        connection: ConnectionId,
        cached: Option<&OperatorAppStamp>,
        fresh: Option<&OperatorAppStamp>,
    ) -> Result<bool, RouterError> {
        // Only unit fixtures use cached marks on Linux; the native handlers
        // never substitute a cached mark for per-use evidence there.
        let stamp = if cfg!(target_os = "linux") && (fresh.is_some() || !cfg!(test)) {
            // Linux proves the connection's launch again each time. Recheck
            // its incarnation after awaiting evidence, under the revocation lock.
            fresh.filter(|stamp| {
                stamp
                    .launch_incarnation
                    .is_some_and(|id| self.launch_table.is_live_incarnation(&stamp.app.app, id))
            })
        } else {
            cached
        };
        Ok(self
            .connection_operator_app(stamp)
            .as_ref()
            .is_some_and(is_review_desktop)
            && self
                .forwarding
                .module_endpoint_for_connection(connection)
                .map_err(RouterError::Forwarding)?
                .is_none())
    }

    pub(super) async fn handle_review_ready(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        if self
            .registry
            .get_module_by_connection(ctx.connection_id)
            .map_err(|err| RouterError::backend(0, frame.header.corr, err.to_string()))?
            .is_none()
        {
            return Ok(vec![control_error_frame(
                &frame,
                "not_registered",
                "operator.review_ready requires a module connection.",
            )?]);
        }
        let candidates = {
            let reviews = self
                .review_connections
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            reviews
                .watches
                .iter()
                .filter(|(_, registered)| registered.watch.is_open())
                .map(|(connection, registered)| (*connection, registered.watch.clone()))
                .collect::<Vec<_>>()
        };
        let mut desktop = false;
        for (connection, watch) in candidates {
            let fresh = self.review_evidence(connection).await;
            let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
            if !watch.is_open() {
                continue;
            }
            if self.review_desktop_mark(connection, stamps.get(&connection), fresh.as_ref())? {
                desktop = true;
                break;
            }
            watch.revoke();
        }
        let paired_devices =
            review_devices::ready_connection(&self.registry, ANY_DEVICE_PRESENCE_CAPABILITY)
                .is_some();
        Ok(vec![control_response_body_frame(
            &frame,
            &OperatorReviewReadyReply::new(desktop, paired_devices),
            ops::OPERATOR_REVIEW_READY,
        )?])
    }

    pub(super) fn cancel_review_control(&self, connection: ConnectionId, corr: u64) -> bool {
        let mut reviews = self
            .review_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(answer) = reviews.answers.remove(&(connection, corr)) {
            answer.cancel();
            return true;
        }
        if reviews
            .watches
            .get(&connection)
            .is_some_and(|watch| watch.corr == corr)
        {
            reviews.watches.remove(&connection).unwrap().watch.close();
            return true;
        }
        false
    }

    pub(super) fn close_review_control(&self, connection: ConnectionId) {
        let mut reviews = self
            .review_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(watch) = reviews.watches.remove(&connection) {
            watch.watch.close();
        }
        reviews.answers.retain(|(owner, _), _| *owner != connection);
    }

    /// Called while holding the operator-app stamps lock. Leave the answer RPC
    /// registered so revocation (unlike CANCEL) can reply `not_open`.
    pub(super) fn revoke_review_watch(&self, connection: ConnectionId) {
        let reviews = self
            .review_connections
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(watch) = reviews.watches.get(&connection) {
            watch.watch.revoke();
        }
    }
}

fn is_review_desktop(app: &OperatorApp) -> bool {
    app.app == "alfonso-desktop"
}

pub(super) fn describe_review_capability(reply: &mut ConnectionDescribeReply) {
    reply.operator_review = reply
        .operator_app
        .as_ref()
        .filter(|app| is_review_desktop(app))
        .map(|_| ConnectionOperatorReview::new(true, true));
}

fn carrier_required(frame: &Frame) -> Result<Vec<Frame>, RouterError> {
    Ok(vec![control_error_frame(
        frame,
        error_codes::OPERATOR_CARRIER_REQUIRED,
        "Only a trusted Alfonso Desktop connection can watch or answer operator reviews.",
    )?])
}

fn invalid_review_body(frame: &Frame, message: &str) -> Result<Vec<Frame>, RouterError> {
    Ok(vec![control_error_frame(
        frame,
        "invalid_control_body",
        message,
    )?])
}

fn answer_reply(frame: &Frame, outcome: OperatorReviewAnswerOutcome) -> Result<Frame, RouterError> {
    control_response_body_frame(
        frame,
        &OperatorReviewAnswerReply::new(outcome),
        ops::OPERATOR_REVIEW_ANSWER,
    )
}

#[cfg(test)]
mod tests;
