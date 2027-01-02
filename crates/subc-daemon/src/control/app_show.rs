use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, MutexGuard,
    },
    time::Duration,
};

use subc_control::{ops, AppShow, AppShowDisposition, AppShowWatchEvent, AppShowWatchRequest};

use crate::{clock::monotonic_now, router::FrameSink};

use super::{
    control_error_frame, control_flags, response_version, ConnectionId, ControlHandler, Frame,
    FrameType, RouteCtx, RouterError,
};

const SHOW_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct AppShows {
    sequence: u64,
    last_offered: u64,
    waiting: Option<Waiting>,
    watches: HashMap<ConnectionId, Watch>,
    expiry_running: bool,
}

struct Waiting {
    show: AppShow,
    expires: Duration,
    given: Arc<AtomicBool>,
}

struct Watch {
    order: u64,
    request: Frame,
    sink: FrameSink,
}

impl AppShows {
    fn next_order(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    fn expire(&mut self, now: Duration) {
        if self
            .waiting
            .as_ref()
            .is_some_and(|waiting| now >= waiting.expires)
        {
            let waiting = self.waiting.take().unwrap();
            tracing::info!(
                kind = waiting.show.kind(),
                outcome = "expired",
                "app show finished"
            );
        }
    }

    fn newest(&self) -> Option<(ConnectionId, u64)> {
        self.watches
            .iter()
            .max_by_key(|(_, watch)| watch.order)
            .map(|(connection, watch)| (*connection, watch.order))
    }

    fn offer(&mut self, order: u64, show: AppShow, now: Duration) -> Option<Arc<AtomicBool>> {
        self.expire(now);
        // A launch awaiting its first-second check or a person's approval can
        // finish later than a newer request for an already-running app.
        if order < self.last_offered {
            return None;
        }
        self.last_offered = order;
        let given = Arc::new(AtomicBool::new(false));
        self.waiting = Some(Waiting {
            show,
            expires: now + SHOW_LIFETIME,
            given: given.clone(),
        });
        Some(given)
    }

    fn deliver(&mut self, connection: ConnectionId) -> Result<(), RouterError> {
        if let Some(waiting) = &self.waiting {
            let watch = &self.watches[&connection];
            let event = AppShowWatchEvent::Show {
                show: waiting.show.clone(),
            };
            if watch.push(&event)? {
                let waiting = self.waiting.take().unwrap();
                waiting.given.store(true, Ordering::Release);
                tracing::info!(
                    kind = waiting.show.kind(),
                    outcome = "given",
                    "app show finished"
                );
            } else {
                self.watches.remove(&connection);
            }
        }
        Ok(())
    }
}

impl Watch {
    fn push(&self, item: &AppShowWatchEvent) -> Result<bool, RouterError> {
        let corr = self.request.header.corr;
        let body = serde_json::to_vec(item)
            .map_err(|error| RouterError::backend(0, corr, error.to_string()))?;
        let frame = Frame::build_with_version(
            response_version(&self.request),
            FrameType::Push,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(RouterError::FrameBuild)?;
        // A terminal writer may silently drop a frame. Only consume the page
        // once a live writer has a slot for it.
        let mut queued = false;
        self.sink
            .try_send_owned(frame, || queued = true)
            .map_err(|(_, error)| error)?;
        Ok(queued)
    }

    fn revoke(&self) {
        if let Ok(frame) = carrier_required(&self.request) {
            let _ = self.sink.try_send(frame);
        }
    }
}

impl ControlHandler {
    fn lock_app_shows(&self) -> MutexGuard<'_, AppShows> {
        self.app_shows.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn app_show_order(&self) -> u64 {
        self.lock_app_shows().next_order()
    }

    pub(crate) async fn offer_app_show(&self, order: u64, show: AppShow) -> AppShowDisposition {
        let given = {
            let mut shows = self.lock_app_shows();
            let Some(given) = shows.offer(order, show, monotonic_now()) else {
                return AppShowDisposition::Waits;
            };
            if !shows.expiry_running {
                shows.expiry_running = true;
                let handler = self.clone();
                tokio::spawn(async move { handler.run_app_show_expiry().await });
            }
            given
        };
        self.deliver_app_show().await;
        if given.load(Ordering::Acquire) {
            AppShowDisposition::Given
        } else {
            AppShowDisposition::Waits
        }
    }

    async fn run_app_show_expiry(&self) {
        loop {
            let delay = {
                let mut shows = self.lock_app_shows();
                let now = monotonic_now();
                shows.expire(now);
                let Some(waiting) = &shows.waiting else {
                    shows.expiry_running = false;
                    return;
                };
                // Tokio's timer can stop across sleep; recheck the
                // suspend-inclusive deadline before every delivery.
                waiting
                    .expires
                    .saturating_sub(now)
                    .min(Duration::from_secs(1))
            };
            tokio::time::sleep(delay).await;
            self.deliver_app_show().await;
        }
    }

    async fn deliver_app_show(&self) {
        loop {
            let (connection, order) = {
                let mut shows = self.lock_app_shows();
                shows.expire(monotonic_now());
                if shows.waiting.is_none() {
                    return;
                }
                let Some(newest) = shows.newest() else { return };
                newest
            };
            let fresh = self.review_evidence(connection).await;
            // Use the same lock order as admission and revocation. No other
            // task can replace the selected watch or invalidate its mark while
            // the writer accepts the item.
            let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
            let mut shows = self.lock_app_shows();
            if shows.newest() != Some((connection, order)) {
                continue;
            }
            if !self
                .review_desktop_mark(connection, stamps.get(&connection), fresh.as_ref())
                .unwrap_or(false)
            {
                shows.watches.remove(&connection).unwrap().revoke();
                continue;
            }
            shows.expire(monotonic_now());
            // On backpressure keep the one pending page, not another queue.
            let _ = shows.deliver(connection);
            return;
        }
    }

    pub(super) async fn handle_app_show_watch(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let connection = ctx.connection_id;
        let fresh = self.review_evidence(connection).await;
        {
            let stamps = self.operator_apps.lock().unwrap_or_else(|p| p.into_inner());
            if !self.review_desktop_mark(connection, stamps.get(&connection), fresh.as_ref())? {
                self.revoke_app_show(connection);
                return Ok(vec![carrier_required(&frame)?]);
            }
            if let Some(refusal) =
                self.recovery_request_refusal(ctx, &frame, Some(ops::APP_SHOW_WATCH))?
            {
                return Ok(vec![refusal]);
            }
            if !frame.header.flags.is_subscription()
                || serde_json::from_slice::<AppShowWatchRequest>(&frame.body).is_err()
            {
                return Ok(vec![control_error_frame(
                    &frame,
                    "invalid_control_body",
                    "app.show_watch requires a subscription.",
                )?]);
            }
            let mut shows = self.lock_app_shows();
            if shows.watches.contains_key(&connection) {
                return Ok(vec![control_error_frame(
                    &frame,
                    subc_control::ALREADY_WATCHING,
                    "This connection already has a show watch.",
                )?]);
            }
            let watch = Watch {
                order: shows.next_order(),
                request: frame,
                sink: ctx.egress.clone(),
            };
            if watch.push(&AppShowWatchEvent::Ready)? {
                shows.watches.insert(connection, watch);
            }
        }
        self.deliver_app_show().await;
        Ok(Vec::new())
    }

    pub(super) fn cancel_app_show(&self, connection: ConnectionId, corr: Option<u64>) -> bool {
        let mut shows = self.lock_app_shows();
        if shows
            .watches
            .get(&connection)
            .is_some_and(|watch| corr.is_none_or(|corr| watch.request.header.corr == corr))
        {
            shows.watches.remove(&connection);
            true
        } else {
            false
        }
    }

    pub(super) fn revoke_app_show(&self, connection: ConnectionId) {
        if let Some(watch) = self.lock_app_shows().watches.remove(&connection) {
            watch.revoke();
        }
    }
}

fn carrier_required(frame: &Frame) -> Result<Frame, RouterError> {
    control_error_frame(
        frame,
        subc_protocol::error_codes::OPERATOR_CARRIER_REQUIRED,
        "Only a trusted Alfonso Desktop connection can watch for pages to show.",
    )
}

#[cfg(test)]
mod tests;
