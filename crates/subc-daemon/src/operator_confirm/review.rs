//! Admission and settlement of reviews. A delivery leg can carry the review
//! and report a result, but cannot settle the module request on its own.

use super::*;
use crate::{activity::ActivityLedger, forwarding::ChannelFlow, ForwardingTable};
use serde_json::value::RawValue;
use std::{
    sync::Weak,
    time::{SystemTime, UNIX_EPOCH},
};
use subc_control::{ActivityActor, ActivityRecordRequest};
use subc_protocol::{
    operator_review::{
        CanonicalOperatorReview, CanonicalReviewError, OperatorReview, OperatorReviewHeader,
        OperatorReviewInvalid, OperatorReviewInvalidReason,
    },
    session::{OperatorConfirmKind, OperatorReviewAnsweredOn},
};
use tokio::sync::mpsc;

const WINDOW: Duration = Duration::from_secs(290);

/// No Debug implementation and no owned copy of the input. Raw JSON members
/// let us classify a request without deserializing its summary or review.
pub(crate) struct SensitiveReview<'a>(HashMap<String, &'a RawValue>);

impl<'a> SensitiveReview<'a> {
    pub(crate) fn classify(body: &'a [u8]) -> Option<Self> {
        let fields: HashMap<String, &RawValue> = serde_json::from_slice(body).ok()?;
        fields.contains_key("review").then_some(Self(fields))
    }

    fn field<T: serde::Deserialize<'a>>(&self, key: &str) -> Option<T> {
        serde_json::from_str(self.0.get(key)?.get()).ok()
    }

    pub(crate) fn route(&self) -> Option<(u16, u32)> {
        Some((self.field("route_channel")?, self.field("route_epoch")?))
    }

    pub(crate) fn operation(&self) -> Option<String> {
        matches!(self.field("kind"), Some(OperatorConfirmKind::Operation))
            .then(|| self.field("operation"))
            .flatten()
    }
}

fn wall_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .expect("wall clock fits in u64 milliseconds")
}

/// Enough to recheck the exact route with the forwarding lock held, without
/// keeping a route or forwarding table alive after it has closed.
#[derive(Clone)]
struct ReviewRoute {
    forwarding: Weak<ForwardingTable>,
    key: ModuleRouteKey,
    epoch: u32,
    flow: Weak<ChannelFlow>,
}

impl ReviewRoute {
    fn with_live<T>(&self, f: impl FnOnce(bool) -> T) -> Option<T> {
        self.forwarding
            .upgrade()?
            .with_operator_route(
                self.key.endpoint.connection_id,
                self.key.channel,
                self.epoch,
                |binding| {
                    f(binding.is_some_and(|binding| {
                        self.key.endpoint == binding.module_endpoint
                            && self.flow.as_ptr() == Arc::as_ptr(&binding.flow)
                    }))
                },
            )
            .ok()
    }
}

struct OpenReview {
    serial: u64,
    route: ReviewRoute,
    ctx: RouteCtx,
    /// Only the version and correlation are used to address the module reply.
    reply_to: Frame,
    module: String,
    principal: String,
    ledger: Option<ActivityLedger>,
    desktop_received: bool,
    legs: HashMap<ReviewSurface, ReviewLeg>,
    data: FrozenReview,
    expiry: Option<tokio::task::AbortHandle>,
}

pub(crate) struct FrozenReview {
    request_id: String,
    pub(crate) summary: String,
    pub(crate) deadline: Instant,
    pub(crate) expires_at_ms: u64,
    pub(crate) canonical: CanonicalOperatorReview,
    pub(crate) check_code: String,
    pub(crate) asked_by: String,
    pub(crate) opened_by: String,
    pub(crate) computer_name: String,
    pub(crate) route: ReviewTarget,
    sections: usize,
    entries: usize,
}

pub(crate) enum ReviewTarget {
    Local,
    Device { fingerprint: Option<String> },
}

#[derive(Default)]
pub(super) struct Reviews {
    open: HashMap<String, OpenReview>,
    surfaces: HashMap<ReviewSurface, mpsc::UnboundedSender<ReviewEvent>>,
    #[cfg(test)]
    wall_now_ms: Option<u64>,
    #[cfg(test)]
    fixture: Option<ReviewFixtureInputs>,
}

#[cfg(test)]
struct ReviewFixtureInputs {
    request_id: String,
    computer_name: String,
    expires_at_ms: u64,
    watch_generation: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ReviewSurface {
    Desktop {
        connection: ConnectionId,
        watch: u64,
    },
    Paired {
        connection: ConnectionId,
        local: bool,
        device: bool,
    },
}

impl ReviewSurface {
    fn desktop(self) -> bool {
        matches!(self, Self::Desktop { .. })
    }

    fn accepts(self, target: &ReviewTarget) -> bool {
        match target {
            ReviewTarget::Local => {
                self.desktop() || matches!(self, Self::Paired { local: true, .. })
            }
            ReviewTarget::Device { fingerprint } => {
                fingerprint.is_some() && matches!(self, Self::Paired { device: true, .. })
            }
        }
    }

    fn connection(self) -> ConnectionId {
        match self {
            Self::Desktop { connection, .. } | Self::Paired { connection, .. } => connection,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReviewEnded {
    Answered,
    Expired,
    Withdrawn,
    Unavailable,
}

pub(crate) enum ReviewEvent {
    Open {
        request_id: String,
    },
    Ended {
        request_id: String,
        reason: ReviewEnded,
    },
}

struct ReviewLeg {
    live: bool,
    delivered: bool,
    attempt: Option<Attempt>,
    paired_cancel: Option<oneshot::Sender<()>>,
}

impl Default for ReviewLeg {
    fn default() -> Self {
        Self {
            live: true,
            delivered: false,
            attempt: None,
            paired_cancel: None,
        }
    }
}

struct Attempt {
    serial: u64,
    prompt: Option<Arc<PromptControl>>,
}

impl Attempt {
    fn invalidate(self) {
        if let Some(prompt) = self.prompt {
            prompt.cancel();
        }
    }
}

struct Decision {
    approve: bool,
    answered_on: OperatorReviewAnsweredOn,
    device: Option<String>,
}

enum End {
    Decision(Decision),
    Expired,
    Withdrawn(&'static str),
    Unavailable,
}

fn review_error(frame: &Frame, invalid: OperatorReviewInvalid) -> Frame {
    let error = ErrorBody::new(
        error_codes::OPERATOR_REVIEW_INVALID,
        "operator review refused",
    )
    .with_detail(serde_json::to_value(invalid).expect("serializable review refusal"));
    Frame::build_with_version(
        frame.header.ver,
        FrameType::Error,
        crate::router::daemon_error_flags(),
        0,
        0,
        frame.header.corr,
        serde_json::to_vec(&error).expect("serializable review error"),
    )
    .expect("bounded review refusal")
}

impl OperatorConfirms {
    /// The caller holds the forwarding lock and has rechecked any trusted
    /// opener evidence against this exact binding. No review text is logged.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn admit_review(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        request: SensitiveReview<'_>,
        module: &str,
        nonce_proven: bool,
        binding: Option<&RouteBinding>,
        terminal_refused: bool,
        names: PromptNames<'_>,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<crate::Registry>,
        ledger: Option<&ActivityLedger>,
    ) -> Vec<Frame> {
        let Some(binding) =
            binding.filter(|b| nonce_proven && !matches!(b.principal, Principal::Unverified))
        else {
            return vec![
                Outcome::refusal(error_codes::OPERATOR_REQUEST_NOT_PERMITTED).frame(frame),
            ];
        };
        if terminal_refused {
            return vec![Outcome::refusal("dangerous_from_terminal").frame(frame)];
        }
        let content = match request.field("review").map(OperatorReview::parse_shape) {
            Some(Ok(content)) => content,
            Some(Err(invalid)) => return vec![review_error(frame, invalid)],
            None => {
                return vec![review_error(
                    frame,
                    OperatorReviewInvalid {
                        reason: OperatorReviewInvalidReason::TypeInvalid,
                        path: "review".into(),
                    },
                )]
            }
        };
        if let Err(invalid) = content.validate_format() {
            return vec![review_error(frame, invalid)];
        }
        let Some(summary) = request
            .field::<String>("summary")
            .filter(|s| valid_summary(s))
        else {
            return vec![Outcome::refusal(error_codes::OPERATOR_SUMMARY_INVALID).frame(frame)];
        };
        if let Err(invalid) = content.validate_content(&summary) {
            return vec![review_error(frame, invalid)];
        }

        let mut state = self.lock();
        let now = Instant::now();
        let principal = principal_label(&binding.principal);
        state.backoff.retain(|_, until| *until > now);
        let refusal =
            if let Some(until) = state.backoff.get(&(module.to_owned(), principal.clone())) {
                Some(Outcome::declined("backoff").with_retry_after_ms(retry_after_ms(*until - now)))
            } else if state.modules.contains_key(module) {
                Some(Outcome::unavailable("module_limit"))
            } else if pending_queue_count(&state) >= 4 {
                Some(Outcome::unavailable("queue_full"))
            } else {
                None
            };
        if let Some(refusal) = refusal {
            return vec![refusal.frame(frame)];
        }
        #[cfg(not(test))]
        let request_id = phone::presence_request_id();
        #[cfg(test)]
        let fixture = state.reviews.fixture.take();
        #[cfg(test)]
        let request_id = fixture
            .as_ref()
            .map(|fixture| fixture.request_id.clone())
            .or_else(phone::presence_request_id);
        let Some(request_id) = request_id else {
            return vec![Outcome::unavailable("provider_error").frame(frame)];
        };
        let data = match FrozenReview::new(
            request_id,
            summary,
            content,
            binding,
            names,
            now,
            #[cfg(test)]
            fixture,
        ) {
            Ok(data) => data,
            Err(CanonicalReviewError::Invalid(invalid)) => {
                return vec![review_error(frame, invalid)]
            }
            Err(_) => return vec![Outcome::unavailable("provider_error").frame(frame)],
        };
        let request_id = data.request_id.clone();
        let route = ReviewRoute {
            forwarding: Arc::downgrade(forwarding),
            key: ModuleRouteKey {
                endpoint: binding.module_endpoint,
                channel: binding.module_channel,
            },
            epoch: binding.module_epoch,
            flow: Arc::downgrade(&binding.flow),
        };
        state.next_id += 1;
        let serial = state.next_id;
        state.modules.insert(module.to_owned(), serial);
        let mut legs: HashMap<_, _> = state
            .reviews
            .surfaces
            .iter()
            .filter_map(|(&surface, send)| {
                (surface.accepts(&data.route)
                    && send
                        .send(ReviewEvent::Open {
                            request_id: request_id.clone(),
                        })
                        .is_ok())
                .then_some((surface, ReviewLeg::default()))
            })
            .collect();
        if let Some((surface, cancel)) =
            review_devices::start(self, forwarding, registry, &request_id, &data)
        {
            legs.insert(
                surface,
                ReviewLeg {
                    paired_cancel: Some(cancel),
                    ..ReviewLeg::default()
                },
            );
        }
        let mut review = OpenReview {
            serial,
            route,
            ctx: ctx.clone(),
            reply_to: Frame {
                header: subc_protocol::EnvelopeHeader {
                    len: 0,
                    ..frame.header
                },
                body: Vec::new(),
            },
            module: module.to_owned(),
            principal,
            ledger: ledger.cloned(),
            desktop_received: false,
            legs,
            data,
            expiry: None,
        };
        let unavailable = review.legs.is_empty();
        if !unavailable {
            let confirms = Arc::clone(self);
            let id = request_id.clone();
            review.expiry =
                Some(tokio::spawn(async move { confirms.expire_review(id).await }).abort_handle());
        }
        state.reviews.open.insert(request_id.clone(), review);
        if unavailable {
            self.end_review(&mut state, &request_id, End::Unavailable, true);
        }
        Vec::new()
    }
}

pub(super) fn pending_queue_count(state: &State) -> usize {
    state.queue.len() + state.reviews.open.len()
}

impl FrozenReview {
    fn new(
        request_id: String,
        summary: String,
        content: OperatorReview,
        binding: &RouteBinding,
        names: PromptNames<'_>,
        now: Instant,
        #[cfg(test)] fixture: Option<ReviewFixtureInputs>,
    ) -> Result<Self, CanonicalReviewError> {
        let (route, opened_by) = if PhoneContext::is_device_route(binding) {
            let name = if binding.harness.starts_with("fed-phone:") {
                "your paired phone"
            } else {
                "your paired Desktop"
            };
            (
                ReviewTarget::Device {
                    fingerprint: PhoneContext::fingerprint(binding).map(str::to_owned),
                },
                name,
            )
        } else {
            let name = binding
                .operator_app
                .as_ref()
                .filter(|stamp| stamp.app.app == "alfonso-desktop")
                .map_or_else(
                    || match &binding.principal {
                        Principal::Direct => "a program on this computer",
                        Principal::Reserved { module_id } => {
                            module_prompt_name(module_id, names.opener_display_name)
                                .unwrap_or(GENERIC_MODULE_PROMPT_NAME)
                        }
                        Principal::Unverified => unreachable!("permission checked"),
                    },
                    |_| "Alfonso Desktop",
                );
            (ReviewTarget::Local, name)
        };
        let sections = content.sections.len();
        let entries = content
            .sections
            .iter()
            .map(|section| section.entries.len())
            .sum();
        let computer_name =
            any_device::computer_name().unwrap_or_else(|| "Unnamed computer".into());
        let asked_by = names.asked_by().to_owned();
        let expires_at_ms = wall_ms() + WINDOW.as_millis() as u64;
        #[cfg(test)]
        let (computer_name, expires_at_ms) = fixture
            .map(|fixture| (fixture.computer_name, fixture.expires_at_ms))
            .unwrap_or((computer_name, expires_at_ms));
        let canonical = OperatorReviewHeader::new(
            computer_name.clone(),
            asked_by.clone(),
            opened_by.to_owned(),
            request_id.clone(),
            expires_at_ms,
            summary.clone(),
            content,
        )
        .freeze()?;
        Ok(Self {
            request_id,
            summary,
            deadline: now + WINDOW,
            expires_at_ms,
            check_code: canonical.check_code(),
            canonical,
            asked_by,
            opened_by: opened_by.to_owned(),
            computer_name,
            route,
            sections,
            entries,
        })
    }

    fn expired(&self, wall_now_ms: u64) -> bool {
        Instant::now() >= self.deadline || wall_now_ms >= self.expires_at_ms
    }
}

impl Reviews {
    fn wall_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = self.wall_now_ms {
            return now;
        }
        wall_ms()
    }
}

impl OperatorConfirms {
    /// Only this removal consumes an open review. Effects use terminal metadata
    /// only; no task started here retains the raw request or frozen document.
    fn end_review(&self, state: &mut State, id: &str, end: End, route_live: bool) {
        let Some(mut review) = state.reviews.open.remove(id) else {
            return;
        };
        if let Some(expiry) = review.expiry.take() {
            expiry.abort();
        }
        if state.modules.get(&review.module) == Some(&review.serial) {
            state.modules.remove(&review.module);
        }

        let (reason, outcome, decision) = match &end {
            End::Decision(decision) => {
                if !decision.approve {
                    state.backoff.insert(
                        (review.module.clone(), review.principal.clone()),
                        Instant::now() + Duration::from_secs(30),
                    );
                }
                (
                    ReviewEnded::Answered,
                    if decision.approve {
                        "approved"
                    } else {
                        "declined"
                    },
                    Some(decision),
                )
            }
            End::Expired => (ReviewEnded::Expired, "expired", None),
            End::Withdrawn(_) => (ReviewEnded::Withdrawn, "withdrawn", None),
            End::Unavailable => (ReviewEnded::Unavailable, "unavailable", None),
        };
        for (surface, mut leg) in review.legs.drain() {
            if let Some(attempt) = leg.attempt.take() {
                attempt.invalidate();
            }
            if let Some(send) = state.reviews.surfaces.get(&surface) {
                let _ = send.send(ReviewEvent::Ended {
                    request_id: id.to_owned(),
                    reason,
                });
            }
        }

        let digest = review.data.canonical.digest();
        if route_live {
            let frame = match &end {
                End::Decision(decision) if decision.approve => {
                    let reply = OperatorConfirmReply::confirmed_review(
                        id.to_owned(),
                        digest.to_owned(),
                        decision.answered_on,
                        decision.device.clone(),
                    );
                    Frame::build_with_version(
                        review.reply_to.header.ver,
                        FrameType::Response,
                        Flags::new(false, Priority::Passive, false),
                        0,
                        0,
                        review.reply_to.header.corr,
                        serde_json::to_vec(&reply).expect("serializable review reply"),
                    )
                    .expect("bounded review reply")
                }
                End::Decision(_) => Outcome::declined("person").frame(&review.reply_to),
                End::Expired => Outcome::unavailable("timeout").frame(&review.reply_to),
                End::Withdrawn(reason) => Outcome::declined(reason).frame(&review.reply_to),
                End::Unavailable => {
                    Outcome::unavailable("review_unsupported").frame(&review.reply_to)
                }
            };
            let egress = review.ctx.egress;
            let timeout = state.limits.delivery_budget();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(timeout, egress.send(frame)).await;
            });
        }
        if let Some(ledger) = review.ledger {
            let mut details = serde_json::json!({
                "request_id": id,
                "asked_by": review.module,
                "outcome": outcome,
                "review_digest": digest,
                "sections": review.data.sections,
                "entries": review.data.entries,
            });
            if let Some(decision) = decision {
                details["answered_on"] = serde_json::json!(decision.answered_on);
                if let Some(device) = &decision.device {
                    details["device"] = serde_json::json!(device);
                }
            }
            let record = ActivityRecordRequest {
                kind: "operator_confirm_outcome".into(),
                summary: "Operator review ended".into(),
                subject: None,
                details: details.as_object_mut().map(std::mem::take),
                on: None,
            };
            tokio::spawn(async move {
                let result = ledger
                    .record(
                        "subc".into(),
                        record,
                        ActivityActor {
                            principal: Principal::Direct,
                            scope_owner: None,
                            agent_id: None,
                            run_id: None,
                            flow_id: None,
                            project_root: None,
                            workdir: None,
                            project_id: None,
                        },
                        wall_ms(),
                    )
                    .await;
                if let Err(reason) = result {
                    tracing::warn!(target: "subc_daemon::operator_confirm", reason, "activity ledger did not record operator review outcome");
                }
            });
        }
    }

    fn with_open_review<T>(&self, id: &str, act: impl FnOnce(&mut State) -> T) -> Option<T> {
        // The first lookup copies only identity. Never wait for forwarding
        // while holding the confirm lock, including from the expiry task.
        let (serial, route) = {
            let state = self.lock();
            let review = state.reviews.open.get(id)?;
            (review.serial, review.route.clone())
        };
        route
            .with_live(|live| {
                let mut state = self.lock();
                let review = state.reviews.open.get(id).filter(|r| r.serial == serial)?;
                if !live {
                    self.end_review(&mut state, id, End::Withdrawn("route_closed"), false);
                } else if review.data.expired(state.reviews.wall_ms()) {
                    self.end_review(&mut state, id, End::Expired, true);
                } else {
                    return Some(act(&mut state));
                }
                None
            })
            .flatten()
    }

    async fn expire_review(&self, id: String) {
        loop {
            let Some(deadline) =
                self.with_open_review(&id, |state| state.reviews.open[&id].data.deadline)
            else {
                return;
            };
            // A monotonic sleep alone would miss a wall-clock jump while no
            // surface is answering. Recheck the absolute deadline periodically.
            tokio::time::sleep_until(deadline.min(Instant::now() + Duration::from_secs(1))).await;
        }
    }

    #[cfg(test)]
    pub(super) fn set_review_wall_ms_for_test(&self, now: u64) {
        self.lock().reviews.wall_now_ms = Some(now);
    }

    // Keep golden inputs local to one daemon so parallel tests keep their own clocks and IDs.
    #[cfg(test)]
    pub(super) fn set_review_fixture_inputs_for_test(
        &self,
        request_id: String,
        computer_name: String,
        expires_at_ms: u64,
        watch_generation: Option<u64>,
    ) {
        let mut state = self.lock();
        state.reviews.wall_now_ms = Some(expires_at_ms - WINDOW.as_millis() as u64);
        state.reviews.fixture = Some(ReviewFixtureInputs {
            request_id,
            computer_name,
            expires_at_ms,
            watch_generation,
        });
    }

    #[cfg(test)]
    pub(super) fn take_review_watch_generation_for_test(&self) -> Option<u64> {
        self.lock()
            .reviews
            .fixture
            .as_mut()?
            .watch_generation
            .take()
    }

    /// The caller already holds the forwarding write lock and is removing
    /// this route or endpoint. It must not be looked up again from here.
    pub(super) fn withdraw_review_routes(
        &self,
        matches: impl Fn(ModuleRouteKey) -> bool,
        reason: &'static str,
    ) {
        let mut state = self.lock();
        let ids: Vec<_> = state
            .reviews
            .open
            .iter()
            .filter(|(_, review)| matches(review.route.key))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.end_review(&mut state, &id, End::Withdrawn(reason), false);
        }
    }

    pub(super) fn cancel_review(&self, connection: ConnectionId, corr: u64) -> bool {
        let id = self
            .lock()
            .reviews
            .open
            .iter()
            .find(|(_, r)| r.ctx.connection_id == connection && r.reply_to.header.corr == corr)
            .map(|(id, _)| id.clone());
        if let Some(id) = id {
            self.with_open_review(&id, |state| {
                self.end_review(state, &id, End::Withdrawn("caller_cancelled"), true)
            });
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewPress {
    NotOpen,
    DigestMismatch,
    Busy,
    LocalUnavailable,
}

impl OperatorConfirms {
    /// Register a transport after its authority/capabilities are checked. Only
    /// Desktop watches get a snapshot. All events carry IDs, not review text.
    pub(crate) fn register_review_surface(
        &self,
        surface: ReviewSurface,
        events: mpsc::UnboundedSender<ReviewEvent>,
    ) -> Option<Vec<String>> {
        let mut state = self.lock();
        if state.reviews.surfaces.keys().any(|existing| {
            if surface.desktop() {
                existing.desktop() && existing.connection() == surface.connection()
            } else {
                !existing.desktop()
            }
        }) {
            return None;
        }
        state.reviews.surfaces.insert(surface, events);
        let snapshot = state
            .reviews
            .open
            .iter_mut()
            .filter_map(|(id, review)| {
                (surface.desktop() && surface.accepts(&review.data.route)).then(|| {
                    review.legs.insert(surface, ReviewLeg::default());
                    id.clone()
                })
            })
            .collect();
        Some(snapshot)
    }

    /// The callback may serialize and try to enqueue one offer, but must not
    /// wait or call back into forwarding/confirm. Report success only when
    /// delivery was queued. Never capture the document in a task.
    pub(crate) fn offer_review(
        &self,
        surface: ReviewSurface,
        id: &str,
        deliver: impl FnOnce(&FrozenReview, Option<u64>) -> bool,
    ) -> bool {
        self.with_open_review(id, |state| {
            let registered = state.reviews.surfaces.contains_key(&surface);
            let review = state.reviews.open.get_mut(id).expect("open review checked");
            let Some(leg) = review.legs.get_mut(&surface).filter(|leg| {
                leg.live && !leg.delivered && (registered || leg.paired_cancel.is_some())
            }) else {
                return false;
            };
            let serial = (!surface.desktop()).then(|| {
                state.next_id += 1;
                state.next_id
            });
            if deliver(&review.data, serial) {
                leg.delivered = true;
                leg.attempt = serial.map(|serial| Attempt {
                    serial,
                    prompt: None,
                });
                review.desktop_received |= surface.desktop();
                true
            } else {
                self.fail_review_leg_locked(state, id, surface);
                false
            }
        })
        .unwrap_or(false)
    }

    fn fail_review_leg_locked(&self, state: &mut State, id: &str, surface: ReviewSurface) {
        let review = state.reviews.open.get_mut(id).expect("open review checked");
        let Some(leg) = review.legs.get_mut(&surface).filter(|leg| leg.live) else {
            return;
        };
        leg.live = false;
        drop(leg.paired_cancel.take());
        if let Some(attempt) = leg.attempt.take() {
            attempt.invalidate();
        }
        if !review.desktop_received && !review.legs.values().any(|leg| leg.live) {
            self.end_review(state, id, End::Unavailable, true);
        }
    }

    /// Closing a surface invalidates its attempt before withdrawing the prompt.
    /// It does not undo delivery to a Desktop watch that has seen a review.
    pub(crate) fn close_review_surface(&self, surface: ReviewSurface) {
        let ids = {
            let mut state = self.lock();
            state.reviews.surfaces.remove(&surface);
            state
                .reviews
                .open
                .iter()
                .filter(|(_, review)| review.legs.contains_key(&surface))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        };
        for id in ids {
            self.with_open_review(&id, |state| {
                self.fail_review_leg_locked(state, &id, surface);
                if let Some(review) = state.reviews.open.get_mut(&id) {
                    review.legs.remove(&surface);
                }
            });
        }
    }

    pub(super) fn review_surfaces_closed(&self, connection: ConnectionId) {
        let surfaces: Vec<_> = self
            .lock()
            .reviews
            .surfaces
            .keys()
            .filter(|s| s.connection() == connection)
            .copied()
            .collect();
        for surface in surfaces {
            self.close_review_surface(surface);
        }
    }

    fn review_leg<'a>(
        state: &'a State,
        surface: ReviewSurface,
        id: &str,
    ) -> Option<(&'a OpenReview, &'a ReviewLeg)> {
        let review = state.reviews.open.get(id)?;
        let leg = review.legs.get(&surface).filter(|leg| {
            leg.live
                && leg.delivered
                && (state.reviews.surfaces.contains_key(&surface) || leg.paired_cancel.is_some())
        })?;
        Some((review, leg))
    }

    fn review_lookup(
        state: &State,
        surface: ReviewSurface,
        id: &str,
        digest: &str,
    ) -> Result<(), ReviewPress> {
        let (review, _) = Self::review_leg(state, surface, id).ok_or(ReviewPress::NotOpen)?;
        if review.data.canonical.digest() != digest {
            return Err(ReviewPress::DigestMismatch);
        }
        Ok(())
    }

    /// A malformed/legacy/unavailable paired result is a failed leg, not a
    /// person's decision. Use the ID of the offer to end that same leg even
    /// when the peer sent a different ID. Returns true only for a decision.
    pub(crate) fn finish_paired_review(
        &self,
        surface: ReviewSurface,
        id: &str,
        attempt: u64,
        answer: Option<PairedReviewDecision<'_>>,
    ) -> bool {
        self.with_open_review(id, |state| {
            let Some((review, leg)) =
                Self::review_leg(state, surface, id).filter(|_| !surface.desktop())
            else {
                return false;
            };
            if !leg
                .attempt
                .as_ref()
                .is_some_and(|active| active.serial == attempt)
            {
                return false;
            }
            let decision = answer
                .filter(|answer| {
                    answer.request_id == id
                        && answer.digest == review.data.canonical.digest()
                        && phone::valid_fingerprint(answer.device)
                })
                .and_then(|answer| {
                    let answered_on = match &review.data.route {
                        ReviewTarget::Local => OperatorReviewAnsweredOn::PairedDevice,
                        ReviewTarget::Device { fingerprint }
                            if fingerprint.as_deref() == Some(answer.device) =>
                        {
                            OperatorReviewAnsweredOn::ThisDevice
                        }
                        ReviewTarget::Device { .. } => return None,
                    };
                    Some(Decision {
                        approve: answer.approve,
                        answered_on,
                        device: Some(answer.device.to_owned()),
                    })
                });
            if let Some(decision) = decision {
                self.end_review(state, id, End::Decision(decision), true);
                true
            } else {
                self.fail_review_leg_locked(state, id, surface);
                false
            }
        })
        .unwrap_or(false)
    }

    pub(crate) fn decline_desktop_review(
        &self,
        surface: ReviewSurface,
        id: &str,
        digest: &str,
    ) -> Result<(), ReviewPress> {
        self.with_open_review(id, |state| {
            if !surface.desktop() {
                return Err(ReviewPress::NotOpen);
            }
            Self::review_lookup(state, surface, id, digest)?;
            self.end_review(
                state,
                id,
                End::Decision(Decision {
                    approve: false,
                    answered_on: OperatorReviewAnsweredOn::Desktop,
                    device: None,
                }),
                true,
            );
            Ok(())
        })
        .unwrap_or(Err(ReviewPress::NotOpen))
    }

    pub(crate) fn begin_desktop_review(
        self: &Arc<Self>,
        surface: ReviewSurface,
        id: &str,
        digest: &str,
    ) -> Result<DesktopReviewPress, ReviewPress> {
        self.with_open_review(id, |state| {
            if !surface.desktop() {
                return Err(ReviewPress::NotOpen);
            }
            Self::review_lookup(state, surface, id, digest)?;
            let prompt = self
                .reserve_review_prompt_locked(state)
                .map_err(|error| match error {
                    ReviewPromptRefused::Busy => ReviewPress::Busy,
                    ReviewPromptRefused::ProviderStuck => ReviewPress::LocalUnavailable,
                })?;
            state.next_id += 1;
            let attempt = state.next_id;
            let review = state.reviews.open.get_mut(id).expect("open review checked");
            let leg = review.legs.get_mut(&surface).expect("desktop leg checked");
            if let Some(previous) = leg.attempt.take() {
                previous.invalidate();
            }
            leg.attempt = Some(Attempt {
                serial: attempt,
                prompt: Some(prompt.control.clone()),
            });
            let text = format!(
                "Approve the review shown in Alfonso. Check code {}.",
                review.data.check_code
            );
            Ok(DesktopReviewPress {
                attempt,
                prompt,
                text,
            })
        })
        .unwrap_or(Err(ReviewPress::NotOpen))
    }

    /// The transport rechecks its mark before it submits the provider result.
    /// `false` consumes a failed or cancelled attempt without declining.
    pub(crate) fn finish_desktop_review(
        &self,
        surface: ReviewSurface,
        id: &str,
        digest: &str,
        attempt: u64,
        approved: bool,
    ) -> Result<(), ReviewPress> {
        self.with_open_review(id, |state| {
            if !surface.desktop() {
                return Err(ReviewPress::NotOpen);
            }
            Self::review_lookup(state, surface, id, digest)?;
            let leg = state
                .reviews
                .open
                .get_mut(id)
                .and_then(|r| r.legs.get_mut(&surface))
                .expect("desktop leg checked");
            let Some(active) = leg.attempt.take_if(|active| active.serial == attempt) else {
                return Err(ReviewPress::NotOpen);
            };
            if approved {
                self.end_review(
                    state,
                    id,
                    End::Decision(Decision {
                        approve: true,
                        answered_on: OperatorReviewAnsweredOn::Desktop,
                        device: None,
                    }),
                    true,
                );
            } else {
                active.invalidate();
            }
            Ok(())
        })
        .unwrap_or(Err(ReviewPress::NotOpen))
    }
}

pub(crate) struct PairedReviewDecision<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) digest: &'a str,
    pub(crate) device: &'a str,
    pub(crate) approve: bool,
}

pub(crate) struct DesktopReviewPress {
    pub(crate) attempt: u64,
    pub(crate) prompt: ReviewPrompt,
    pub(crate) text: String,
}

#[derive(Default)]
struct PromptControl(Mutex<PromptStatus>, Arc<Notify>);

#[derive(Default)]
struct PromptStatus {
    cancelled: bool,
    handle: Option<Arc<dyn OperatorWithdraw>>,
}

impl PromptControl {
    fn publish(&self, handle: Arc<dyn OperatorWithdraw>) {
        let mut status = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if status.cancelled {
            tokio::task::spawn_blocking(move || handle.withdraw("review_closed"));
        } else {
            status.handle = Some(handle);
        }
    }

    fn cancel(&self) {
        let mut status = self.0.lock().unwrap_or_else(|p| p.into_inner());
        status.cancelled = true;
        self.1.notify_one();
        if let Some(handle) = status.handle.take() {
            tokio::task::spawn_blocking(move || handle.withdraw("review_closed"));
        }
    }
}

pub(crate) struct ReviewPrompt {
    confirms: Arc<OperatorConfirms>,
    provider: Arc<dyn OperatorProvider>,
    control: Arc<PromptControl>,
}

impl ReviewPrompt {
    /// Wake the answer waiter even if the blocking provider ignores withdrawal.
    pub(super) fn invalidation(&self) -> Arc<Notify> {
        self.control.1.clone()
    }

    /// Keep the reservation in the blocking task, not the async answer waiter.
    /// Aborting the waiter must not release a slot still used by the provider.
    pub(crate) fn run(self, text: String) -> tokio::task::JoinHandle<ProviderResult> {
        tokio::task::spawn_blocking(move || {
            let prompt = self;
            let control = prompt.control.clone();
            if control
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .cancelled
            {
                return ProviderResult::Unavailable;
            }
            prompt
                .provider
                .prompt_gate(&text, Box::new(move |handle| control.publish(handle)))
        })
    }
}

impl Drop for ReviewPrompt {
    fn drop(&mut self) {
        self.confirms.lock().review_prompt_busy = false;
        self.confirms.wake.notify_one();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewPromptRefused {
    Busy,
    ProviderStuck,
}

impl OperatorConfirms {
    /// The standalone app.confirm review check uses the same slot as a
    /// Desktop press; neither joins the summary prompt queue.
    pub(crate) fn reserve_review_prompt(
        self: &Arc<Self>,
    ) -> Result<ReviewPrompt, ReviewPromptRefused> {
        self.reserve_review_prompt_locked(&mut self.lock())
    }

    fn reserve_review_prompt_locked(
        self: &Arc<Self>,
        state: &mut State,
    ) -> Result<ReviewPrompt, ReviewPromptRefused> {
        if state.stuck {
            return Err(ReviewPromptRefused::ProviderStuck);
        }
        if state.review_prompt_busy
            || state
                .prompt
                .as_ref()
                .is_some_and(|active| !active.local_finished())
        {
            return Err(ReviewPromptRefused::Busy);
        }
        state.review_prompt_busy = true;
        Ok(ReviewPrompt {
            confirms: self.clone(),
            provider: state.provider.clone(),
            control: Arc::new(PromptControl::default()),
        })
    }
}
