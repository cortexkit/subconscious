use super::{
    pinned::PinnedRequestMode, CallError, CallOptions, CallReply, CancelHandle, PendingKey,
    PushEvent, RouteHandle, Shared, SubcConsumer,
};
use std::{
    future::Future,
    sync::{atomic::Ordering, Arc, Mutex},
};
use tokio::{sync::mpsc, time::Instant};

const PROGRESS_BUFFER: usize = 64;

/// PUSH bodies received while one request is pending.
/// Dropping this stream neither cancels the request nor redirects its PUSHes.
pub struct CallProgress {
    events: mpsc::Receiver<Vec<u8>>,
    last_frame_at: Arc<Mutex<Option<Instant>>>,
}

impl CallProgress {
    /// Read the next buffered PUSH body in arrival order. Once the call settles
    /// and the buffer is empty, returns `None`. Polling this does not drive the
    /// request; poll the reply future as well.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        self.events.recv().await
    }

    /// Time of the most recent PUSH, including one dropped because the buffer
    /// was full, or `None` if the call has not received a PUSH.
    pub fn last_frame_at(&self) -> Option<Instant> {
        *self.last_frame_at.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(super) struct ProgressSender {
    events: mpsc::Sender<Vec<u8>>,
    last_frame_at: Arc<Mutex<Option<Instant>>>,
}

impl ProgressSender {
    fn new() -> (Self, CallProgress) {
        let (tx, rx) = mpsc::channel(PROGRESS_BUFFER);
        let last_frame_at = Arc::new(Mutex::new(None));
        let sender = Self {
            events: tx,
            last_frame_at: Arc::clone(&last_frame_at),
        };
        let progress = CallProgress {
            events: rx,
            last_frame_at,
        };
        (sender, progress)
    }

    pub(super) fn push(&self, body: Vec<u8>) {
        *self.last_frame_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        // A slow or absent reader must not delay the connection's other calls.
        let _ = self.events.try_send(body);
    }
}

enum DroppedPush {
    Delivered,
    NoReceiver,
    ReceiverFull,
}

impl Shared {
    pub(super) fn route_push(&self, key: PendingKey, body: Vec<u8>) {
        let handle = RouteHandle::new(key.channel, key.epoch, key.generation);
        let should_count_drop = {
            let mut inner = self.lock_inner();
            if inner.closed
                || inner.generation != handle.connection_token()
                || inner.route_epochs.get(&handle.channel) != Some(&handle)
            {
                // The receiver counters measure delivery loss on live routes only.
                return;
            }
            if let Some(entry) = inner.pending.get_mut(&key) {
                entry.answered = true;
                if let Some(progress) = &entry.progress {
                    progress.push(body);
                    return;
                }
            }
            match inner.push_event_receivers.get(&handle) {
                None => DroppedPush::NoReceiver,
                Some(events) => match events.try_send(PushEvent { handle, body }) {
                    Ok(()) => DroppedPush::Delivered,
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        inner.push_event_receivers.remove(&handle);
                        DroppedPush::NoReceiver
                    }
                    // Dropping one wake-up costs a poll cycle; removing a full
                    // receiver would also lose all subsequent wake-ups.
                    Err(mpsc::error::TrySendError::Full(_)) => DroppedPush::ReceiverFull,
                },
            }
        };
        match should_count_drop {
            DroppedPush::Delivered => {}
            DroppedPush::NoReceiver => {
                self.pushes_dropped_no_receiver
                    .fetch_add(1, Ordering::Relaxed);
            }
            DroppedPush::ReceiverFull => {
                self.pushes_dropped_receiver_full
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl SubcConsumer {
    /// Like [`Self::request_cancellable_with_reply`], with PUSHes for this call
    /// delivered to its own [`CallProgress`] rather than the route receiver.
    /// The buffer holds 64 bodies and drops new ones when full. Cancellation is
    /// advisory: PUSHes can still arrive until the call settles.
    ///
    /// Keep a hard call deadline and use a separate silence timer for a provider
    /// that sends keepalives. Reset the silence timer on progress; if it expires,
    /// ask the provider to stop and keep waiting for the terminal reply.
    ///
    /// ```no_run
    /// # use subc_client_rs::{CallError, CallOptions, CallReply, RouteHandle, SubcConsumer};
    /// # use std::time::Duration;
    /// # use tokio::time::{sleep, Instant};
    /// # async fn run(consumer: &SubcConsumer, route: &RouteHandle) -> Result<CallReply, CallError> {
    /// let opts = CallOptions {
    ///     timeout: Duration::from_secs(600), // Hard deadline, never extended.
    ///     ..CallOptions::default()
    /// };
    /// let (cancel, mut progress, reply) =
    ///     consumer.request_cancellable_with_progress(route, b"work".to_vec(), false, opts);
    /// let silence_limit = Duration::from_secs(45);
    /// let silence = sleep(silence_limit);
    /// tokio::pin!(reply, silence);
    /// loop {
    ///     tokio::select! {
    ///         biased;
    ///         result = &mut reply => return result,
    ///         Some(_) = progress.next() => {
    ///             let last_frame = progress.last_frame_at().unwrap_or_else(Instant::now);
    ///             silence.as_mut().reset(last_frame + silence_limit);
    ///         }
    ///         () = &mut silence => {
    ///             cancel.cancel().await;
    ///             return reply.await;
    ///         }
    ///     }
    /// }
    /// # }
    /// ```
    pub fn request_cancellable_with_progress(
        &self,
        handle: &RouteHandle,
        body: Vec<u8>,
        binary: bool,
        opts: CallOptions,
    ) -> (
        CancelHandle,
        CallProgress,
        impl Future<Output = Result<CallReply, CallError>> + Send + '_,
    ) {
        let (sender, progress) = ProgressSender::new();
        let (cancel, reply) = self.request_cancellable_inner(
            handle,
            body,
            binary,
            opts,
            PinnedRequestMode::OnceWithProgress(sender),
        );
        (cancel, progress, reply)
    }
}
