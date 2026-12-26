//! The Ping that separates a slow reply from a dead connection.

use std::{
    future::Future,
    pin::Pin,
    sync::{atomic::Ordering, Arc},
};

use futures_util::FutureExt as _;
use subc_protocol::{Flags, Frame, FrameType, Priority};
use tokio::{
    sync::mpsc,
    time::{sleep_until, timeout_at, Instant},
};

use super::{ReconnectState, Shared, WriteCommand};

impl Shared {
    /// Probe a connection retained after an accepted request reaches its reply deadline.
    ///
    /// Deadline timeouts deliberately keep a connection because scheduler pressure can delay
    /// an otherwise healthy reply. A channel-0 Ping plus any later inbound frame separates that
    /// case from a half-open socket, which would otherwise pin every subsequent request.
    pub(super) fn spawn_liveness_probe(self: &Arc<Self>) {
        if self.liveness_probe_running.swap(true, Ordering::AcqRel) {
            return;
        }

        let started = {
            let mut inner = self.lock_inner();
            // The service answers a Ping in the loop that reads the connection's
            // frames one after another. A control request it handles in that loop
            // can hold the Ping up for seconds, so silence proves nothing while one
            // is waiting. The next deadline tries again.
            let ping_may_wait = inner.pending.iter().any(|(key, entry)| {
                key.generation == inner.generation && key.channel == 0 && entry.may_hold_reader
            });
            if inner.closed || ping_may_wait || !matches!(&inner.reconnect, ReconnectState::Idle) {
                None
            } else {
                match (inner.next_corr, inner.writer.clone()) {
                    (Some(corr), Some(writer)) => {
                        inner.next_corr = corr.checked_add(1);
                        // Frames are counted under this lock too, so a later one
                        // answers, or came after, this Ping.
                        let heard = self.inbound_frames.load(Ordering::Acquire);
                        // Every request is registered under this lock before it is
                        // queued, so one that isn't pending yet is written after the
                        // Ping and can't hold it up.
                        Some((inner.generation, heard, queue(writer, corr)))
                    }
                    (None, _) | (_, None) => None,
                }
            }
        };
        let Some((generation, heard, waiting_send)) = started else {
            self.liveness_probe_running.store(false, Ordering::Release);
            return;
        };

        let window = self.opts.liveness_probe_window;
        let shared = Arc::clone(self);
        tokio::spawn(async move {
            let window_end = Instant::now() + window;
            // A write failure proves nothing in the healthy direction: it may be the
            // first sign of the same broken transport. Let the inbound window decide.
            if let Some(send) = waiting_send {
                let _ = timeout_at(window_end, send).await;
            }
            sleep_until(window_end).await;

            if !shared.close_token.is_cancelled()
                && shared.generation_is_current(generation)
                && shared.inbound_frames.load(Ordering::Acquire) == heard
            {
                shared.handle_generation_drop(
                    generation,
                    format!(
                        "liveness probe convicted a half-open socket: no inbound frame for {}ms after a channel-0 Ping",
                        window.as_millis()
                    ),
                );
            }
            shared
                .liveness_probe_running
                .store(false, Ordering::Release);
        });
    }
}

/// Put a Ping into the writer's queue. When the queue is full, the Ping has its place in
/// line already, and the returned future ends once it is queued.
fn queue(
    writer: mpsc::Sender<WriteCommand>,
    corr: u64,
) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
    let frame = Frame::build(
        FrameType::Ping,
        Flags::new(false, Priority::Interactive, false),
        0,
        0,
        corr,
        Vec::new(),
    )
    .expect("header-only PING is valid");
    let mut send = Box::pin(tokio::task::unconstrained(async move {
        let command = WriteCommand {
            frame,
            pending: None,
        };
        // A writer that is gone is a dead connection, which the silence shows.
        let _ = writer.send(command).await;
    }));
    // The first poll takes the place in the queue, or in line for it.
    let queued = send.as_mut().now_or_never().is_some();
    (!queued).then_some(send as Pin<Box<dyn Future<Output = ()> + Send>>)
}
