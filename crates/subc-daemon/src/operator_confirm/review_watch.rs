//! Delivery and answer handling for an authorized Desktop review watch.

use std::{
    collections::{BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use subc_control::{
    OperatorReviewAnswerOutcome as Outcome, OperatorReviewAnswerRequest,
    OperatorReviewDecision as Decision, OperatorReviewEndReason as EndReason,
    OperatorReviewWatchEvent as Push,
};
use tokio::sync::{mpsc, watch};

use crate::{
    control::control_flags,
    router::{EgressPermit, FrameSink},
    ConnectionId, Frame,
};

use super::{
    attempt::{press_refusal, DesktopReviewAnswer, PendingDesktopAnswer},
    review::{ReviewEnded, ReviewEvent, ReviewSurface},
    OperatorConfirms,
};

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    Open,
    Revoked,
    Closed,
}

pub(crate) struct DesktopReviewWatch {
    confirms: Arc<OperatorConfirms>,
    surface: ReviewSurface,
    generation: u64,
    lifecycle: watch::Sender<Lifecycle>,
}

impl DesktopReviewWatch {
    /// The caller checks the current Desktop mark before opening the watch.
    /// `None` means this connection already has a Desktop watch registered.
    pub(crate) fn open(
        confirms: Arc<OperatorConfirms>,
        connection: ConnectionId,
    ) -> Option<(Arc<Self>, DesktopReviewDelivery)> {
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        let generation = confirms
            .take_review_watch_generation_for_test()
            .unwrap_or(generation);
        let surface = ReviewSurface::Desktop {
            connection,
            watch: generation,
        };
        let (tx, events) = mpsc::unbounded_channel();
        let mut snapshot = confirms.register_review_surface(surface, tx)?;
        snapshot.sort_unstable();
        let (lifecycle, lifecycle_rx) = watch::channel(Lifecycle::Open);
        let watch = Arc::new(Self {
            confirms,
            surface,
            generation,
            lifecycle,
        });
        let delivery = DesktopReviewDelivery {
            watch: watch.clone(),
            snapshot,
            events,
            lifecycle: lifecycle_rx,
            delivered: BTreeSet::new(),
        };
        Some((watch, delivery))
    }

    pub(crate) fn is_open(&self) -> bool {
        *self.lifecycle.borrow() == Lifecycle::Open
    }

    pub(crate) fn close(&self) {
        self.stop(Lifecycle::Closed);
    }

    pub(crate) fn revoke(&self) {
        self.stop(Lifecycle::Revoked);
    }

    fn stop(&self, next: Lifecycle) {
        self.lifecycle
            .send_if_modified(|current| match (*current, next) {
                (Lifecycle::Open, _) => {
                    self.confirms.close_review_surface(self.surface);
                    *current = next;
                    true
                }
                (Lifecycle::Revoked, Lifecycle::Closed) => {
                    *current = next;
                    true
                }
                _ => false,
            });
    }

    fn while_open<T>(&self, act: impl FnOnce() -> T) -> Option<T> {
        let lifecycle = self.lifecycle.borrow();
        (*lifecycle == Lifecycle::Open).then(act)
    }

    /// The caller has authorized the answer frame against the live mark and
    /// looked up this connection's current watch, serialized with revocation.
    pub(crate) fn answer(&self, request: OperatorReviewAnswerRequest) -> DesktopReviewAnswer {
        if request.watch != self.generation {
            return DesktopReviewAnswer::Immediate(Outcome::NotOpen);
        }
        self.while_open(|| match request.decision {
            Decision::Decline => DesktopReviewAnswer::Immediate(
                self.confirms
                    .decline_desktop_review(
                        self.surface,
                        &request.request_id,
                        &request.review_digest,
                    )
                    .map_or_else(press_refusal, |()| Outcome::Declined),
            ),
            Decision::Approve => match self.confirms.begin_desktop_review(
                self.surface,
                &request.request_id,
                &request.review_digest,
            ) {
                Ok(press) => DesktopReviewAnswer::Pending(PendingDesktopAnswer::start(
                    self.confirms.clone(),
                    self.surface,
                    request,
                    press,
                )),
                Err(error) => DesktopReviewAnswer::Immediate(press_refusal(error)),
            },
            _ => DesktopReviewAnswer::Immediate(Outcome::NotOpen),
        })
        .unwrap_or(DesktopReviewAnswer::Immediate(Outcome::NotOpen))
    }
}

/// A single writer for a watch correlation. Queued work holds IDs and ending
/// reasons only. An `open` is built from the live review after reserving egress.
pub(crate) struct DesktopReviewDelivery {
    watch: Arc<DesktopReviewWatch>,
    snapshot: Vec<String>,
    events: mpsc::UnboundedReceiver<ReviewEvent>,
    lifecycle: watch::Receiver<Lifecycle>,
    delivered: BTreeSet<String>,
}

struct WatchEgress {
    sink: FrameSink,
    version: u8,
    corr: u64,
}

impl WatchEgress {
    fn send(&self, permit: EgressPermit, event: Push) -> bool {
        let body = serde_json::to_vec(&event).expect("serializable review watch event");
        let frame = Frame::build_with_version(
            self.version,
            subc_protocol::FrameType::Push,
            control_flags(),
            0,
            0,
            self.corr,
            body,
        )
        .expect("bounded review watch event");
        !permit.send(frame)
    }
}

impl DesktopReviewDelivery {
    /// Pushes use the watch request's version and correlation. Closing a watch
    /// also stops delivery when the writer is backpressured.
    pub(crate) async fn run(mut self, sink: FrameSink, version: u8, corr: u64) {
        let out = WatchEgress {
            sink,
            version,
            corr,
        };
        self.deliver(&out).await;
        let revoked = *self.lifecycle.borrow() == Lifecycle::Revoked;
        if revoked {
            self.withdraw_delivered(&out).await;
        }
    }

    async fn deliver(&mut self, out: &WatchEgress) -> Option<()> {
        let watch = self.watch.generation;
        let snapshot = std::mem::take(&mut self.snapshot);
        self.push(
            out,
            Push::SnapshotBegin {
                watch,
                count: snapshot.len() as u64,
            },
        )
        .await?;
        let mut queued = VecDeque::new();
        for id in snapshot {
            if !self.offer(out, &id).await? {
                // The core sends the terminal reason to every registered leg,
                // even one that had not yet delivered its open.
                let reason = self.snapshot_ending(&mut queued, &id).await?;
                self.ended(out, id, reason).await?;
            }
        }
        self.push(out, Push::SnapshotEnd { watch }).await?;

        loop {
            let event = match queued.pop_front() {
                Some(event) => event,
                None => self.next_event().await?,
            };
            match event {
                ReviewEvent::Open { request_id } => {
                    self.offer(out, &request_id).await?;
                }
                ReviewEvent::Ended { request_id, reason } => {
                    self.ended(out, request_id, end_reason(reason)).await?;
                }
            }
        }
    }

    async fn snapshot_ending(
        &mut self,
        queued: &mut VecDeque<ReviewEvent>,
        id: &str,
    ) -> Option<EndReason> {
        if let Some(index) = queued
            .iter()
            .position(|event| ending_for(event, id).is_some())
        {
            return ending_for(&queued.remove(index)?, id);
        }
        loop {
            let event = self.next_event().await?;
            if let Some(reason) = ending_for(&event, id) {
                return Some(reason);
            }
            queued.push_back(event);
        }
    }

    async fn next_event(&mut self) -> Option<ReviewEvent> {
        tokio::select! {
            biased;
            _ = self.lifecycle.changed() => None,
            event = self.events.recv() => event,
        }
    }

    async fn reserve(&mut self, out: &WatchEgress) -> Option<EgressPermit> {
        tokio::select! {
            biased;
            _ = self.lifecycle.changed() => None,
            permit = out.sink.reserve_owned() => permit.ok(),
        }
    }

    async fn push(&mut self, out: &WatchEgress, event: Push) -> Option<()> {
        let permit = self.reserve(out).await?;
        self.watch
            .while_open(|| out.send(permit, event))?
            .then_some(())
    }

    /// `None` means delivery stopped; `Some(false)` means the review has ended.
    async fn offer(&mut self, out: &WatchEgress, id: &str) -> Option<bool> {
        let permit = self.reserve(out).await?;
        let mut writer_closed = false;
        let watch = &self.watch;
        let delivered = watch.while_open(|| {
            watch.confirms.offer_review(watch.surface, id, |review, _| {
                writer_closed = !out.send(
                    permit,
                    Push::Open {
                        watch: watch.generation,
                        request_id: id.to_owned(),
                        review_digest: review.canonical.digest().to_owned(),
                        summary: review.summary.clone(),
                        canonical: URL_SAFE_NO_PAD.encode(review.canonical.bytes()),
                        expires_at_ms: review.expires_at_ms,
                    },
                );
                !writer_closed
            })
        })?;
        if delivered {
            self.delivered.insert(id.to_owned());
        }
        (!writer_closed).then_some(delivered)
    }

    async fn ended(
        &mut self,
        out: &WatchEgress,
        request_id: String,
        reason: EndReason,
    ) -> Option<()> {
        let permit = self.reserve(out).await?;
        self.watch
            .while_open(|| {
                self.delivered.remove(&request_id);
                out.send(
                    permit,
                    Push::Ended {
                        watch: self.watch.generation,
                        request_id,
                        reason,
                    },
                )
            })?
            .then_some(())
    }

    async fn withdraw_delivered(&mut self, out: &WatchEgress) {
        for request_id in std::mem::take(&mut self.delivered) {
            let permit = tokio::select! {
                biased;
                _ = self.lifecycle.wait_for(|state| *state == Lifecycle::Closed) => return,
                permit = out.sink.reserve_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => return,
                },
            };
            let lifecycle = self.watch.lifecycle.borrow();
            if *lifecycle != Lifecycle::Revoked
                || !out.send(
                    permit,
                    Push::Ended {
                        watch: self.watch.generation,
                        request_id,
                        reason: EndReason::WithdrawnHere,
                    },
                )
            {
                return;
            }
        }
    }
}

impl Drop for DesktopReviewDelivery {
    fn drop(&mut self) {
        self.watch.close();
    }
}

fn end_reason(reason: ReviewEnded) -> EndReason {
    match reason {
        ReviewEnded::Answered => EndReason::Answered,
        ReviewEnded::Expired => EndReason::Expired,
        ReviewEnded::Withdrawn => EndReason::Withdrawn,
        ReviewEnded::Unavailable => EndReason::Unavailable,
    }
}

fn ending_for(event: &ReviewEvent, id: &str) -> Option<EndReason> {
    match event {
        ReviewEvent::Ended { request_id, reason } if request_id == id => Some(end_reason(*reason)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        activity::ActivityLedger,
        forwarding::{ForwardingTable, ModuleRouteKey, RouteBindRelayOutcome},
        operator_confirm::{
            review::{PairedReviewDecision, SensitiveReview},
            OperatorLimits, OperatorProvider, OperatorWithdraw, PromptNames, ProviderResult,
        },
        router::{OutboundFrame, RouteCtx},
    };
    use serde_json::{json, Value};
    use std::{
        future::{poll_fn, Future},
        task::Poll,
        time::Duration,
    };
    use subc_protocol::{manifest::Concurrency, FrameType, Principal, PROTOCOL_VERSION};
    use tokio::sync::oneshot;

    const SUMMARY: &str = "Review the private fixture changes";
    const DEVICE: &str = "0123456789abcdef0123456789abcdef";
    const PAIRED: ReviewSurface = ReviewSurface::Paired {
        connection: ConnectionId::new(95),
        local: true,
        device: true,
    };

    struct Fixture {
        forwarding: Arc<ForwardingTable>,
        confirms: Arc<OperatorConfirms>,
        ctx: RouteCtx,
        replies: mpsc::Receiver<OutboundFrame>,
        route: ModuleRouteKey,
        epoch: u32,
        prompts: mpsc::UnboundedReceiver<Prompt>,
        _client_rx: mpsc::Receiver<OutboundFrame>,
    }

    impl Fixture {
        fn new() -> Self {
            let forwarding = Arc::new(ForwardingTable::default());
            let confirms = forwarding.operator_confirms();
            let (prompt_tx, prompts) = mpsc::unbounded_channel();
            confirms.configure(Arc::new(Provider(prompt_tx)), OperatorLimits::default());
            let (sink, replies) = sink(8);
            let ctx = RouteCtx {
                connection_id: ConnectionId::new(50),
                egress: sink,
            };
            forwarding
                .register_module_connection(
                    ctx.connection_id,
                    "fixture".into(),
                    PROTOCOL_VERSION,
                    Concurrency::ModuleManaged,
                    ctx.egress.clone(),
                )
                .unwrap();
            let (client_tx, client_rx) = mpsc::channel(8);
            let bound = forwarding
                .begin_route_bind_relay_for_test(
                    ConnectionId::new(51),
                    FrameSink::new(client_tx),
                    1,
                    "fixture",
                )
                .unwrap();
            forwarding
                .complete_pending_relay(
                    ctx.connection_id,
                    bound.corr,
                    RouteBindRelayOutcome::Accepted,
                )
                .unwrap();
            let route = ModuleRouteKey {
                endpoint: bound.endpoint,
                channel: bound.module_channel,
            };
            forwarding.inject_operator_principal(route, Principal::Direct);
            Self {
                forwarding,
                confirms,
                ctx,
                replies,
                route,
                epoch: bound.module_epoch,
                prompts,
                _client_rx: client_rx,
            }
        }

        fn admit(&self, corr: u64) {
            self.admit_with_ledger(corr, None);
        }

        fn admit_with_ledger(&self, corr: u64, ledger: Option<&ActivityLedger>) {
            let body = json!({"summary":SUMMARY, "review":{
                "format":"operator-review/v1", "title":SUMMARY, "sections":[
                    {"heading":"Changes", "entries":[{"label":"Fixture setting"}]}
                ]
            }});
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            self.forwarding
                .with_operator_route(
                    self.ctx.connection_id,
                    self.route.channel,
                    self.epoch,
                    |binding| {
                        assert!(self
                            .confirms
                            .admit_review(
                                &self.ctx,
                                &frame,
                                SensitiveReview::classify(&frame.body).unwrap(),
                                "fixture",
                                true,
                                binding,
                                false,
                                PromptNames {
                                    requester: None,
                                    opener_display_name: None,
                                    opened_by_alfonso: false,
                                    asked_over: None,
                                },
                                &self.forwarding,
                                // No paired presence module: the fixture tests the Desktop leg only.
                                &Arc::new(crate::Registry::default()),
                                ledger,
                            )
                            .is_empty());
                    },
                )
                .unwrap();
        }

        fn paired(&self) -> mpsc::UnboundedReceiver<ReviewEvent> {
            let (tx, rx) = mpsc::unbounded_channel();
            self.confirms.register_review_surface(PAIRED, tx).unwrap();
            rx
        }

        fn watch(&self, connection: u64) -> (Arc<DesktopReviewWatch>, DesktopReviewDelivery) {
            DesktopReviewWatch::open(self.confirms.clone(), ConnectionId::new(connection)).unwrap()
        }
    }

    struct Provider(mpsc::UnboundedSender<Prompt>);

    struct Prompt {
        line: String,
        cancelled: oneshot::Receiver<()>,
        release: std::sync::mpsc::Sender<ProviderResult>,
    }

    struct Withdraw(std::sync::Mutex<Option<oneshot::Sender<()>>>);

    impl OperatorWithdraw for Withdraw {
        fn withdraw(&self, _: &str) {
            let _ = self.0.lock().unwrap().take().unwrap().send(());
        }
    }

    impl OperatorProvider for Provider {
        fn prompt(
            &self,
            text: &str,
            publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
        ) -> ProviderResult {
            let (withdraw, cancelled) = oneshot::channel();
            let (release, result) = std::sync::mpsc::channel();
            publish(Arc::new(Withdraw(std::sync::Mutex::new(Some(withdraw)))));
            self.0
                .send(Prompt {
                    line: text.to_owned(),
                    cancelled,
                    release,
                })
                .unwrap();
            result
                .recv_timeout(Duration::from_secs(8))
                .unwrap_or(ProviderResult::Unavailable)
        }
    }

    fn sink(capacity: usize) -> (FrameSink, mpsc::Receiver<OutboundFrame>) {
        let (tx, rx) = mpsc::channel(capacity);
        (FrameSink::new(tx), rx)
    }

    async fn within<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(3), future)
            .await
            .expect("test deadline")
    }

    async fn receive(rx: &mut mpsc::Receiver<OutboundFrame>) -> Frame {
        within(rx.recv()).await.unwrap().frame
    }

    async fn push(rx: &mut mpsc::Receiver<OutboundFrame>) -> Value {
        let frame = receive(rx).await;
        assert_eq!(
            (frame.header.ty, frame.header.corr, frame.header.channel),
            (FrameType::Push, 201, 0)
        );
        serde_json::from_slice(&frame.body).unwrap()
    }

    async fn paired_offer(rx: &mut mpsc::UnboundedReceiver<ReviewEvent>) -> String {
        let ReviewEvent::Open { request_id } = within(rx.recv()).await.unwrap() else {
            panic!("expected a paired review offer");
        };
        request_id
    }

    fn answer(open: &Value, decision: Decision) -> OperatorReviewAnswerRequest {
        OperatorReviewAnswerRequest::new(
            open["watch"].as_u64().unwrap(),
            open["request_id"].as_str().unwrap().to_owned(),
            open["review_digest"].as_str().unwrap().to_owned(),
            decision,
        )
    }

    fn pending(answer: DesktopReviewAnswer) -> PendingDesktopAnswer {
        match answer {
            DesktopReviewAnswer::Pending(pending) => pending,
            DesktopReviewAnswer::Immediate(outcome) => panic!("expected a prompt, got {outcome:?}"),
        }
    }

    fn immediate(answer: DesktopReviewAnswer, expected: Outcome) {
        match answer {
            DesktopReviewAnswer::Immediate(outcome) => assert_eq!(outcome, expected),
            DesktopReviewAnswer::Pending(_) => panic!("unexpected prompt"),
        }
    }

    fn spawn_watch(
        delivery: DesktopReviewDelivery,
    ) -> (tokio::task::JoinHandle<()>, mpsc::Receiver<OutboundFrame>) {
        let (tx, rx) = sink(8);
        (tokio::spawn(delivery.run(tx, PROTOCOL_VERSION, 201)), rx)
    }

    #[tokio::test]
    async fn desktop_review_watch_substitutes_ending_inside_snapshot() {
        let mut f = Fixture::new();
        let mut paired = f.paired();
        f.admit(100);
        let id = paired_offer(&mut paired).await;
        let (watch, delivery) = f.watch(70);
        let (tx, mut rx) = sink(1);
        let run = delivery.run(tx, PROTOCOL_VERSION, 201);
        tokio::pin!(run);

        // The only writer slot holds snapshot_begin, so the review is counted
        // but the daemon has not enqueued its open.
        let first = poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await;
        assert!(first.is_pending());
        assert!(f.confirms.cancel_review(f.ctx.connection_id, 100));
        let reply = receive(&mut f.replies).await;
        assert_eq!(reply.header.corr, 100);
        f.admit(101);

        let verify = async {
            let generation = watch.generation;
            assert_eq!(
                push(&mut rx).await,
                json!({"event":"snapshot_begin", "watch":generation, "count":1})
            );
            assert_eq!(
                push(&mut rx).await,
                json!({"event":"ended", "watch":generation, "request_id":id, "reason":"withdrawn"})
            );
            assert_eq!(
                push(&mut rx).await,
                json!({"event":"snapshot_end", "watch":generation})
            );
            let late = push(&mut rx).await;
            assert_eq!(late["event"], "open");
            assert_ne!(late["request_id"], id);
            watch.close();
        };
        tokio::join!(run, verify);
    }

    #[tokio::test]
    async fn desktop_review_watch_rejects_stale_unoffered_and_wrong_digest_presses() {
        let mut f = Fixture::new();
        let _paired = f.paired();
        let (old, first_delivery) = f.watch(70);
        assert!(DesktopReviewWatch::open(f.confirms.clone(), ConnectionId::new(70)).is_none());
        drop(first_delivery);
        assert!(!old.is_open());
        f.admit(100);
        let (watch, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        assert_eq!(push(&mut rx).await["count"], 1);
        let open = push(&mut rx).await;
        assert_eq!(push(&mut rx).await["event"], "snapshot_end");
        assert_eq!(open["event"], "open");
        assert_eq!(open["summary"], SUMMARY);
        let canonical = URL_SAFE_NO_PAD
            .decode(open["canonical"].as_str().unwrap())
            .unwrap();
        let header: Value = serde_json::from_slice(&canonical).unwrap();
        for field in ["request_id", "expires_at_ms", "summary"] {
            assert_eq!(open[field], header[field]);
        }

        let mut stale = answer(&open, Decision::Approve);
        stale.watch = old.generation;
        immediate(watch.answer(stale), Outcome::NotOpen);
        let mut unoffered = answer(&open, Decision::Approve);
        unoffered.request_id = "ffffffffffffffffffffffffffffffff".into();
        immediate(watch.answer(unoffered), Outcome::NotOpen);
        let mut wrong = answer(&open, Decision::Approve);
        wrong.review_digest = "f".repeat(64);
        immediate(watch.answer(wrong), Outcome::DigestMismatch);
        assert!(f.prompts.try_recv().is_err());
        assert!(f.replies.try_recv().is_err());

        immediate(
            watch.answer(answer(&open, Decision::Decline)),
            Outcome::Declined,
        );
        let reply = receive(&mut f.replies).await;
        assert_eq!(reply.header.ty, FrameType::Error);
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply["detail"]["reason"], "person");
        assert_eq!(push(&mut rx).await["reason"], "answered");
        watch.close();
        within(task).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_review_watch_does_not_offer_device_routes() {
        let mut f = Fixture::new();
        let mut paired = f.paired();
        f.forwarding
            .alter_operator_binding_for_test(f.route, |binding| {
                binding.principal = Principal::Reserved {
                    module_id: "callosum".into(),
                };
                binding.harness = format!("fed-app:{DEVICE}");
                binding.build_class = Some("production".into());
            });
        f.admit(100);
        let id = paired_offer(&mut paired).await;
        let mut digest = None;
        assert!(f.confirms.offer_review(PAIRED, &id, |review, _| {
            digest = Some(review.canonical.digest().to_owned());
            true
        }));
        let (watch, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        assert_eq!(push(&mut rx).await["count"], 0);
        assert_eq!(push(&mut rx).await["event"], "snapshot_end");
        immediate(
            watch.answer(OperatorReviewAnswerRequest::new(
                watch.generation,
                id,
                digest.unwrap(),
                Decision::Approve,
            )),
            Outcome::NotOpen,
        );
        assert!(f.prompts.try_recv().is_err());
        watch.close();
        within(task).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_review_watch_checks_without_declining_and_commits_only_success() {
        let mut f = Fixture::new();
        let (watch, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        assert_eq!(push(&mut rx).await["count"], 0);
        assert_eq!(push(&mut rx).await["event"], "snapshot_end");
        f.admit(100);
        let open = push(&mut rx).await;
        for (result, expected) in [
            (ProviderResult::Declined, Outcome::CheckFailed),
            (ProviderResult::NoPresence, Outcome::LocalUnavailable),
            (ProviderResult::Approved, Outcome::Confirmed),
        ] {
            let waiting = pending(watch.answer(answer(&open, Decision::Approve)));
            let prompt = within(f.prompts.recv()).await.unwrap();
            let digest = open["review_digest"].as_str().unwrap()[..6].to_ascii_uppercase();
            assert_eq!(
                prompt.line,
                format!(
                    "Approve the review shown in Alfonso. Check code {}-{}.",
                    &digest[..3],
                    &digest[3..]
                )
            );
            immediate(
                watch.answer(answer(&open, Decision::Approve)),
                Outcome::Busy,
            );
            assert!(f.prompts.try_recv().is_err());
            assert!(f.replies.try_recv().is_err());
            prompt.release.send(result).unwrap();
            assert_eq!(within(waiting.check()).await.finish(true), expected);
        }
        let reply = receive(&mut f.replies).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply["outcome"], "confirmed");
        assert_eq!(reply["answered_on"], "desktop");
        assert_eq!(reply["request_id"], open["request_id"]);
        assert_eq!(reply["review_digest"], open["review_digest"]);
        assert_eq!(push(&mut rx).await["reason"], "answered");
        watch.close();
        within(task).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_review_watch_revocation_wakes_answer_and_requires_fresh_press() {
        let mut f = Fixture::new();
        let (old, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        push(&mut rx).await;
        push(&mut rx).await;
        f.admit(100);
        let first = push(&mut rx).await;
        let waiting = pending(old.answer(answer(&first, Decision::Approve)));
        let prompt = within(f.prompts.recv()).await.unwrap();

        old.revoke();
        assert!(!old.is_open());
        assert_eq!(within(waiting.check()).await.finish(true), Outcome::NotOpen);
        within(prompt.cancelled).await.unwrap();
        assert_eq!(
            push(&mut rx).await,
            json!({"event":"ended", "watch":old.generation,
            "request_id": first["request_id"], "reason":"withdrawn_here"})
        );
        within(task).await.unwrap();
        assert!(rx.try_recv().is_err());

        let (new, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        assert_eq!(push(&mut rx).await["count"], 1);
        let reopened = push(&mut rx).await;
        assert_eq!(reopened["request_id"], first["request_id"]);
        assert_eq!(reopened["review_digest"], first["review_digest"]);
        assert_eq!(push(&mut rx).await["event"], "snapshot_end");
        immediate(
            new.answer(answer(&first, Decision::Approve)),
            Outcome::NotOpen,
        );
        immediate(
            new.answer(answer(&reopened, Decision::Approve)),
            Outcome::Busy,
        );
        assert!(f
            .confirms
            .reserve_review_prompt(ConnectionId::new(71))
            .is_err());
        assert!(f.prompts.try_recv().is_err());

        prompt.release.send(ProviderResult::Approved).unwrap();
        within(async {
            loop {
                if f.confirms
                    .reserve_review_prompt(ConnectionId::new(71))
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(f.replies.try_recv().is_err());
        let fresh = pending(new.answer(answer(&reopened, Decision::Approve)));
        let prompt = within(f.prompts.recv()).await.unwrap();
        prompt.release.send(ProviderResult::Approved).unwrap();
        assert_eq!(within(fresh.check()).await.finish(true), Outcome::Confirmed);
        assert_eq!(receive(&mut f.replies).await.header.ty, FrameType::Response);
        new.close();
        within(task).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_review_watch_close_discards_an_uncommitted_provider_success() {
        let mut f = Fixture::new();
        let (old, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        push(&mut rx).await;
        push(&mut rx).await;
        f.admit(100);
        let first = push(&mut rx).await;
        let waiting = pending(old.answer(answer(&first, Decision::Approve)));
        let prompt = within(f.prompts.recv()).await.unwrap();
        prompt.release.send(ProviderResult::Approved).unwrap();
        let checked = within(waiting.check()).await;

        old.close();
        // Even a result already collected from the OS cannot commit on a closed watch.
        assert_eq!(checked.finish(true), Outcome::NotOpen);
        within(task).await.unwrap();
        assert!(f.replies.try_recv().is_err());

        let (new, delivery) = f.watch(71);
        let (task, mut rx) = spawn_watch(delivery);
        assert_eq!(push(&mut rx).await["count"], 1);
        let reopened = push(&mut rx).await;
        assert_eq!(reopened["request_id"], first["request_id"]);
        assert_eq!(push(&mut rx).await["event"], "snapshot_end");
        let waiting = pending(new.answer(answer(&reopened, Decision::Approve)));
        let prompt = within(f.prompts.recv()).await.unwrap();
        prompt.release.send(ProviderResult::Approved).unwrap();
        assert_eq!(
            within(waiting.check()).await.finish(true),
            Outcome::Confirmed
        );
        assert_eq!(receive(&mut f.replies).await.header.ty, FrameType::Response);
        new.close();
        within(task).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_review_watch_requires_current_mark_at_commit() {
        let mut f = Fixture::new();
        let scratch = cortexkit_test_support::ScratchDir::new("review-mark-at-commit");
        let ledger = ActivityLedger::open(scratch.path().join("activity.jsonl"), "fixture".into());
        let (watch, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        push(&mut rx).await;
        push(&mut rx).await;
        f.admit_with_ledger(100, Some(&ledger));
        let open = push(&mut rx).await;
        let waiting = pending(watch.answer(answer(&open, Decision::Approve)));
        let prompt = within(f.prompts.recv()).await.unwrap();
        prompt.release.send(ProviderResult::Approved).unwrap();
        let checked = within(waiting.check()).await;

        // The authority check must refuse this success even before watch cleanup.
        assert!(watch.is_open());
        assert_eq!(checked.finish(false), Outcome::NotOpen);
        within(prompt.cancelled).await.unwrap();
        let query = serde_json::from_value(json!({"op":"activity.query", "limit":10})).unwrap();
        assert!(within(ledger.query(query))
            .await
            .unwrap()
            .entries
            .is_empty());
        assert!(f.replies.try_recv().is_err());
        assert!(rx.try_recv().is_err());

        // A newly authorized press still has to obtain its own provider success.
        let fresh = pending(watch.answer(answer(&open, Decision::Approve)));
        let prompt = within(f.prompts.recv()).await.unwrap();
        assert!(f.replies.try_recv().is_err());
        prompt.release.send(ProviderResult::Approved).unwrap();
        assert_eq!(within(fresh.check()).await.finish(true), Outcome::Confirmed);
        let reply = receive(&mut f.replies).await;
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply["request_id"], open["request_id"]);
        assert_eq!(push(&mut rx).await["reason"], "answered");
        watch.close();
        within(task).await.unwrap();
    }

    #[tokio::test]
    async fn desktop_review_watch_cancels_the_press_on_rpc_cancel_or_a_paired_decision() {
        let mut f = Fixture::new();
        let mut paired = f.paired();
        let (watch, delivery) = f.watch(70);
        let (task, mut rx) = spawn_watch(delivery);
        push(&mut rx).await;
        push(&mut rx).await;
        f.admit(100);
        let id = paired_offer(&mut paired).await;
        let open = push(&mut rx).await;
        let first = pending(watch.answer(answer(&open, Decision::Approve)));
        let old_cancel = first.cancellation();
        let prompt = within(f.prompts.recv()).await.unwrap();
        old_cancel.cancel();
        assert_eq!(within(first.check()).await.finish(true), Outcome::NotOpen);
        within(prompt.cancelled).await.unwrap();
        immediate(
            watch.answer(answer(&open, Decision::Approve)),
            Outcome::Busy,
        );
        prompt.release.send(ProviderResult::Approved).unwrap();
        let second = within(async {
            loop {
                match watch.answer(answer(&open, Decision::Approve)) {
                    DesktopReviewAnswer::Immediate(Outcome::Busy) => {
                        tokio::time::sleep(Duration::from_millis(1)).await
                    }
                    answer => break pending(answer),
                }
            }
        })
        .await;
        let prompt = within(f.prompts.recv()).await.unwrap();
        old_cancel.cancel();
        let mut paired_attempt = None;
        assert!(f.confirms.offer_review(PAIRED, &id, |_, attempt| {
            paired_attempt = attempt;
            true
        }));
        assert!(f.confirms.finish_paired_review(
            PAIRED,
            &id,
            paired_attempt.unwrap(),
            Some(PairedReviewDecision {
                request_id: &id,
                digest: open["review_digest"].as_str().unwrap(),
                device: DEVICE,
                approve: true,
            })
        ));
        assert_eq!(within(second.check()).await.finish(true), Outcome::NotOpen);
        within(prompt.cancelled).await.unwrap();
        let reply = receive(&mut f.replies).await;
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply["answered_on"], "paired_device");
        assert_eq!(
            push(&mut rx).await,
            json!({"event":"ended", "watch":watch.generation,
            "request_id":id, "reason":"answered"})
        );
        prompt.release.send(ProviderResult::Approved).unwrap();
        assert!(f.replies.try_recv().is_err());
        watch.close();
        within(task).await.unwrap();
    }
}
