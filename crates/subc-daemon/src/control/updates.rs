use super::{
    control_error_frame, control_flags, control_response_body_frame, response_version,
    ConnectionId, ControlHandler, Frame, FrameType, RouteCtx, RouterError,
};
use std::sync::Arc;
use subc_control::{
    UpdatesStatus, UpdatesStatusRequest, UpdatesWatchEvent, UpdatesWatchRequest,
    UPDATES_WATCH_LAGGED,
};

#[cfg(test)]
mod tests;

impl ControlHandler {
    pub(crate) fn with_updates(mut self, updates: Arc<crate::updates::Updates>) -> Self {
        self.updates = updates;
        self
    }

    pub(super) async fn handle_updates_status(
        &self,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let Ok(request) = serde_json::from_slice::<UpdatesStatusRequest>(&frame.body) else {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "malformed updates.status",
            )?]);
        };
        Ok(vec![control_response_body_frame(
            &frame,
            &self.updates.status_with_current_run(request.refresh).await,
            UpdatesStatusRequest::OP,
        )?])
    }

    pub(super) fn handle_updates_watch(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        if serde_json::from_slice::<UpdatesWatchRequest>(&frame.body).is_err() {
            return Ok(vec![control_error_frame(
                &frame,
                "invalid_control_body",
                "malformed updates.watch",
            )?]);
        }
        let key = (ctx.connection_id, frame.header.corr);
        let mut streams = self
            .updates_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        streams.retain(|_, task| !task.is_finished());
        if streams.contains_key(&key) {
            return Ok(vec![control_error_frame(
                &frame,
                "duplicate_subscription",
                "updates.watch correlation id already in use",
            )?]);
        }
        let (opening, mut changes) = self.updates.subscribe();
        let updates = Arc::clone(&self.updates);
        let sink = ctx.egress.clone();
        let work = sink.detached_control_work(frame.header.corr);
        let task = tokio::spawn(async move {
            let _work = work;
            let result = async {
                // Wait for the writer before taking another snapshot off the
                // subscription queue, so backpressure is visible at that queue.
                sink.send_flushed(watch_frame(&frame, opening)?).await?;
                // The opening cache can predate the final journal line. Seed
                // health following even if nobody is also polling a read.
                updates.status_with_current_run(false).await;
                while let Some(status) = changes.recv().await {
                    sink.send_flushed(watch_frame(&frame, status)?).await?;
                }
                // While the service is alive, the queue closes only when
                // publication drops the subscriber's sender on overflow.
                drop(updates);
                sink.send(control_error_frame(
                    &frame,
                    UPDATES_WATCH_LAGGED,
                    "updates.watch fell behind; resubscribe for the current status",
                )?)
                .await
            };
            // A closed connection needs no further reply.
            let _ = result.await;
        });
        streams.insert(key, task.abort_handle());
        Ok(Vec::new())
    }

    pub(super) fn cancel_updates_subscription(&self, connection: ConnectionId, corr: u64) -> bool {
        let task = self
            .updates_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(connection, corr));
        if let Some(task) = task {
            task.abort();
            true
        } else {
            false
        }
    }

    pub(super) fn close_updates_subscriptions(&self, connection: ConnectionId) {
        self.updates_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(owner, _), task| {
                if *owner == connection {
                    task.abort();
                    false
                } else {
                    !task.is_finished()
                }
            });
    }
}

fn watch_frame(request: &Frame, status: Arc<UpdatesStatus>) -> Result<Frame, RouterError> {
    let body = serde_json::to_vec(&UpdatesWatchEvent::Status {
        status: Arc::unwrap_or_clone(status),
    })
    .map_err(|error| RouterError::backend(0, request.header.corr, error.to_string()))?;
    Frame::build_with_version(
        response_version(request),
        FrameType::StreamData,
        control_flags(),
        0,
        0,
        request.header.corr,
        body,
    )
    .map_err(RouterError::FrameBuild)
}
