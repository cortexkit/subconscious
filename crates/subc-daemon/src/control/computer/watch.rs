use super::*;
use std::future::Future;
use tokio::{sync::mpsc, task::AbortHandle, time};

const POLL: Duration = Duration::from_secs(2);
const MEASUREMENT_INTERVAL: Duration = Duration::from_secs(10);
const QUEUE: usize = 4;
const MAX_PER_CONNECTION: usize = 16;
const MAX_WATCHES: usize = 128;

#[derive(Clone, Default)]
pub(in crate::control) struct Watches(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    subscribers: HashMap<u64, Subscriber>,
    next_id: u64,
    producer: Option<(u64, AbortHandle)>,
    latest: Option<Arc<Sample>>,
}

struct Subscriber {
    queue: mpsc::Sender<Arc<Sample>>,
    previous: Option<(Arc<Sample>, time::Instant)>,
}

#[derive(Debug)]
struct Sample {
    snapshot: Value,
    structural: Value,
}

impl Sample {
    fn new(snapshot: Value) -> Self {
        let mut structural = snapshot.clone();
        structural
            .as_object_mut()
            .expect("snapshot object")
            .remove("read_at_ms");
        let strip = |row: &mut Value| {
            let row = row.as_object_mut().expect("snapshot row");
            row.remove("resources");
            row.remove("cpu_last_hour");
        };
        strip(&mut structural["cortexkit"]);
        for part in structural["parts"].as_array_mut().expect("part list") {
            strip(part);
        }
        Self {
            snapshot,
            structural,
        }
    }

    fn is_due(&self, previous: &Self, elapsed: Duration) -> bool {
        self.structural != previous.structural
            || (elapsed >= MEASUREMENT_INTERVAL
                && !same_measurements(&self.snapshot, &previous.snapshot))
    }
}

fn same_measurements(left: &Value, right: &Value) -> bool {
    let same = |left: &Value, right: &Value| {
        left["resources"] == right["resources"] && left["cpu_last_hour"] == right["cpu_last_hour"]
    };
    left["read_at_ms"] == right["read_at_ms"]
        && same(&left["cortexkit"], &right["cortexkit"])
        && left["parts"]
            .as_array()
            .expect("part list")
            .iter()
            .zip(right["parts"].as_array().expect("part list"))
            .all(|(left, right)| same(left, right))
}

struct Watch {
    service: Watches,
    id: u64,
    receiver: mpsc::Receiver<Arc<Sample>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut state = self.service.0.lock().unwrap_or_else(|p| p.into_inner());
        state.subscribers.remove(&self.id);
        state.stop_if_idle();
    }
}

impl State {
    fn stop_if_idle(&mut self) {
        if self.subscribers.is_empty() {
            self.latest = None;
            if let Some((_, task)) = self.producer.take() {
                task.abort();
            }
        }
    }
}

impl Watches {
    fn subscribe<F>(&self, read: impl Fn() -> F + Send + 'static) -> Option<Watch>
    where
        F: Future<Output = Option<Value>> + Send + 'static,
    {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if state.subscribers.len() >= MAX_WATCHES {
            return None;
        }
        let id = state.next_id;
        state.next_id = id.wrapping_add(1);
        let (queue, receiver) = mpsc::channel(QUEUE);
        let previous = state.latest.as_ref().map(|sample| {
            queue
                .try_send(sample.clone())
                .expect("opening slot is empty");
            (sample.clone(), time::Instant::now())
        });
        state.subscribers.insert(id, Subscriber { queue, previous });
        if state.producer.is_none() {
            let service = self.clone();
            let task = tokio::spawn(async move {
                loop {
                    if let Some(snapshot) = read().await {
                        service.publish(id, Sample::new(snapshot));
                    } else {
                        // Keep existing watches open, but do not offer a stale
                        // opening object while a new one cannot be read.
                        service.clear_latest(id);
                    }
                    time::sleep(POLL).await;
                }
            });
            state.producer = Some((id, task.abort_handle()));
        }
        Some(Watch {
            service: self.clone(),
            id,
            receiver,
        })
    }

    fn publish(&self, id: u64, sample: Sample) {
        let sample = Arc::new(sample);
        let now = time::Instant::now();
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .producer
            .as_ref()
            .is_none_or(|(owner, _)| *owner != id)
        {
            return;
        }
        state.latest = Some(sample.clone());
        state.subscribers.retain(|_, subscriber| {
            if subscriber
                .previous
                .as_ref()
                .is_some_and(|(previous, at)| !sample.is_due(previous, now - *at))
            {
                return true;
            }
            // On overflow leave the queued snapshots intact. The sender's
            // disappearance signals lag after the receiver has drained them.
            if subscriber.queue.try_send(sample.clone()).is_err() {
                return false;
            }
            subscriber.previous = Some((sample.clone(), now));
            true
        });
        state.stop_if_idle();
    }

    fn clear_latest(&self, id: u64) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .producer
            .as_ref()
            .is_some_and(|(owner, _)| *owner == id)
        {
            state.latest = None;
        }
    }
}

impl ControlHandler {
    pub(super) fn watch_computer(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let key = (ctx.connection_id, frame.header.corr);
        // The neighbouring snapshot streams already handle cancellation,
        // disconnect and duplicate correlations on this connection.
        let mut streams = self
            .updates_streams
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        streams.retain(|_, task| !task.is_finished());
        if streams.contains_key(&key) {
            return Ok(vec![control_error_frame(
                &frame,
                "duplicate_subscription",
                "This correlation id already has a watch.",
            )?]);
        }
        let busy = || {
            control_error_frame(
                &frame,
                "too_many_subscriptions",
                "Too many computer watches are open.",
            )
            .map(|frame| vec![frame])
        };
        if streams.keys().filter(|(owner, _)| *owner == key.0).count() >= MAX_PER_CONNECTION {
            return busy();
        }
        let handler = self.clone();
        let Some(mut watch) = self.computer_watches.subscribe(move || {
            let handler = handler.clone();
            async move { handler.computer_snapshot(0).await.ok().flatten() }
        }) else {
            return busy();
        };
        let sink = ctx.egress.clone();
        let work = sink.detached_control_work(frame.header.corr);
        let task = tokio::spawn(async move {
            let _work = work;
            let result = async {
                while let Some(sample) = watch.receiver.recv().await {
                    sink.send_flushed(watch_frame(&frame, &sample.snapshot)?)
                        .await?;
                }
                sink.send(control_error_frame(
                    &frame,
                    subc_control::computer::WATCH_LAGGED,
                    "computer.watch fell behind; resubscribe for the current snapshot",
                )?)
                .await
            };
            let _ = result.await;
        });
        streams.insert(key, task.abort_handle());
        Ok(Vec::new())
    }
}

fn watch_frame(request: &Frame, snapshot: &Value) -> Result<Frame, RouterError> {
    let bytes = serde_json::to_vec(&event(snapshot))
        .map_err(|error| RouterError::backend(0, request.header.corr, error.to_string()))?;
    Frame::build_with_version(
        response_version(request),
        FrameType::StreamData,
        control_flags(),
        0,
        0,
        request.header.corr,
        bytes,
    )
    .map_err(RouterError::FrameBuild)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

    fn measured(read: u64, health: u64) -> Value {
        json!({"read_at_ms":read, "cortexkit":{"resources":{"cpu_ms":read}},
            "parts":[{"module_id":"example", "health":health}]})
    }

    async fn tick() {
        time::advance(POLL).await;
        tokio::task::yield_now().await;
    }

    #[test]
    fn computer_watch_treats_the_read_time_as_a_measurement() {
        let first = Sample::new(measured(1, 0));
        let mut later = first.snapshot.clone();
        later["read_at_ms"] = json!(2);
        let later = Sample::new(later);
        assert!(!later.is_due(&first, POLL));
        assert!(later.is_due(&first, MEASUREMENT_INTERVAL));
        assert!(!first.is_due(&first, MEASUREMENT_INTERVAL));
    }

    #[tokio::test(start_paused = true)]
    async fn computer_watch_shares_a_producer_and_throttles_measurements() {
        let service = Watches::default();
        let reads = Arc::new(AtomicU64::new(0));
        let health = Arc::new(AtomicU64::new(0));
        time::advance(MEASUREMENT_INTERVAL).await;
        assert!(service.0.lock().unwrap().producer.is_none());
        let source = {
            let reads = reads.clone();
            let health = health.clone();
            move || {
                std::future::ready(Some(measured(
                    reads.fetch_add(1, SeqCst),
                    health.load(SeqCst),
                )))
            }
        };
        let mut first = service.subscribe(source.clone()).unwrap();
        assert_eq!(
            first.receiver.recv().await.unwrap().snapshot["read_at_ms"],
            0
        );
        let mut second = service.subscribe(source).unwrap();
        assert_eq!(
            second.receiver.recv().await.unwrap().snapshot["read_at_ms"],
            0
        );
        assert_eq!(reads.load(SeqCst), 1);
        for expected in 2..=5 {
            tick().await;
            assert_eq!(reads.load(SeqCst), expected);
            assert!(first.receiver.try_recv().is_err());
            assert!(second.receiver.try_recv().is_err());
        }
        tick().await;
        assert_eq!(first.receiver.try_recv().unwrap().snapshot["read_at_ms"], 5);
        assert_eq!(
            second.receiver.try_recv().unwrap().snapshot["read_at_ms"],
            5
        );
        health.store(1, SeqCst);
        tick().await;
        assert_eq!(
            first.receiver.try_recv().unwrap().snapshot["parts"][0]["health"],
            1
        );
        assert_eq!(
            second.receiver.try_recv().unwrap().snapshot["parts"][0]["health"],
            1
        );
        drop(first);
        tick().await;
        assert_eq!(reads.load(SeqCst), 8);
        drop(second);
        assert!(service.0.lock().unwrap().producer.is_none());
        time::advance(MEASUREMENT_INTERVAL).await;
        assert_eq!(reads.load(SeqCst), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn computer_watch_skips_unavailable_snapshots_and_detaches_a_lagged_receiver() {
        let service = Watches::default();
        let mut watch = service
            .subscribe({
                let count = AtomicU64::new(0);
                move || {
                    let count = count.fetch_add(1, SeqCst);
                    std::future::ready((count != 1).then(|| measured(count, count)))
                }
            })
            .unwrap();
        tokio::task::yield_now().await;
        tick().await;
        assert_eq!(watch.receiver.len(), 1);
        for _ in 0..QUEUE {
            tick().await;
        }
        assert!(service.0.lock().unwrap().producer.is_none());
        let mut sent = Vec::new();
        while let Some(sample) = watch.receiver.recv().await {
            sent.push(sample.snapshot["read_at_ms"].as_u64().unwrap());
        }
        assert_eq!(sent, [0, 2, 3, 4]);
    }
}
