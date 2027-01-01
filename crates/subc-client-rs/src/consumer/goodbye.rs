use super::*;

const ROUTE_GOODBYE_GRACE: Duration = Duration::from_millis(250);
const ROUTE_GOODBYE_MESSAGE: &str = "route closed by subc";

fn decode_error(body: &[u8]) -> ErrorBody {
    serde_json::from_slice(body).unwrap_or_else(|err| ErrorBody {
        code: "invalid_error_body".to_string(),
        message: err.to_string(),
        detail: None,
    })
}

pub(super) fn pending_error(frame: &Frame) -> PendingTerminal {
    PendingTerminal::Error {
        body: decode_error(&frame.body),
        flags: frame.header.flags,
    }
}

impl Shared {
    pub(super) fn receive_route_goodbye(self: &Arc<Self>, handle: RouteHandle) {
        let close_reason = self.lock_inner().route_end(handle.channel);
        self.invalidate_routes_for_handle(handle);
        let expiry = Instant::now() + ROUTE_GOODBYE_GRACE;
        let (immediate, waiting) = {
            let mut inner = self.lock_inner();
            let mut immediate = Vec::new();
            let mut waiting = Vec::new();
            for (key, entry) in &mut inner.pending {
                if !key.is_on(handle) {
                    continue;
                }
                // Drain GOODBYEs and relayed module GOODBYEs both arrive without
                // an origin bit. Close the route now; only wait on requests the
                // writer accepted and for which the module has not answered yet.
                if entry.accepted && !entry.answered && !entry.cancellation_requested() {
                    entry.goodbye = Some((expiry, close_reason.clone()));
                    waiting.push(*key);
                } else {
                    immediate.push(*key);
                }
            }
            let immediate = immediate
                .iter()
                .filter_map(|key| inner.remove_pending(key))
                .collect();
            (immediate, waiting)
        };
        settle_route_pending_entries(immediate, ROUTE_GOODBYE_MESSAGE.to_string(), close_reason);
        if !waiting.is_empty() {
            let shared = Arc::downgrade(self);
            tokio::spawn(async move {
                sleep_until(expiry).await;
                if let Some(shared) = shared.upgrade() {
                    for key in waiting {
                        shared.finish_goodbye_wait(key);
                    }
                }
            });
        }
    }

    pub(super) fn finish_goodbye_wait(&self, key: PendingKey) {
        let (entry, reason) = {
            let mut inner = self.lock_inner();
            let Some(entry) = inner.pending.get(&key) else {
                return;
            };
            let Some((expiry, reason)) = &entry.goodbye else {
                return;
            };
            if entry
                .reply_deadline
                .is_some_and(|deadline| deadline <= *expiry && deadline <= Instant::now())
            {
                return; // The request's own deadline takes precedence.
            }
            let reason = reason.clone();
            (inner.remove_pending(&key).unwrap(), reason)
        };
        settle_route_pending_entries(vec![entry], ROUTE_GOODBYE_MESSAGE.to_string(), reason);
    }

    pub(super) fn settle_after_goodbye(&self, key: PendingKey, frame: Frame) -> bool {
        if !self
            .lock_inner()
            .pending
            .get(&key)
            .is_some_and(|entry| entry.goodbye.is_some())
        {
            return false;
        }
        let flags = frame.header.flags;
        let terminal = match frame.header.ty {
            FrameType::Response => PendingTerminal::Response {
                generation: key.generation,
                flags,
                body: frame.body,
            },
            FrameType::StreamEnd => PendingTerminal::StreamEnd,
            FrameType::Error => pending_error(&frame),
            _ => return false,
        };
        let entry = {
            let mut inner = self.lock_inner();
            let now = Instant::now();
            if !inner.pending.get(&key).is_some_and(|entry| {
                entry
                    .goodbye
                    .as_ref()
                    .is_some_and(|(expiry, _)| now < *expiry)
                    && entry.reply_deadline.is_none_or(|deadline| now < deadline)
                    && !entry.cancellation_requested()
            }) {
                return false;
            }
            if let PendingTerminal::Error { body, .. } = &terminal {
                // Older daemons can trigger an open route's compatibility retry
                // without the origin bit. Never use that shortcut on a closed route.
                let retryable = error_codes::is_established_route_dead(flags, &body.code)
                    || is_data_plane_drain_refusal(&body.code);
                if body.code == error_codes::ROUTE_BUSY
                    || (retryable
                        && !is_daemon_refusal_before_forward(
                            inner.daemon_origin_trusted,
                            flags,
                            &body.code,
                        ))
                {
                    return false;
                }
            }
            inner.remove_pending(&key).unwrap()
        };
        entry.settle_terminal(key, terminal);
        true
    }
}

impl PendingEntry {
    fn cancellation_requested(&self) -> bool {
        self.cancel
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|cancel| cancel.requested())
    }
}
