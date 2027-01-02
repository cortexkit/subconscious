//! Admission and settlement of reviews. A delivery leg can carry the review
//! and report a result, but cannot settle the module request on its own.

use super::*;
use crate::{
    activity::ActivityLedger, forwarding::ChannelFlow, privileged_prompt::program_on,
    ForwardingTable,
};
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
    session::{OperatorConfirmAskedOver, OperatorConfirmKind, OperatorReviewAnsweredOn},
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

    /// A review has its own rules about where it is answered, so the request
    /// must not name a place itself. The value doesn't matter.
    pub(crate) fn names_answer_at(&self) -> bool {
        self.0.contains_key("answer_at")
    }

    pub(crate) fn names_approver(&self) -> bool {
        crate::control::approver_ops::CONFIRM_MEMBERS
            .iter()
            .any(|name| self.0.contains_key(*name))
    }

    fn field<T: serde::Deserialize<'a>>(&self, key: &str) -> Option<T> {
        serde_json::from_str(self.0.get(key)?.get()).ok()
    }

    fn words(&self) -> Option<serde_json::Value> {
        // An unreadable value is still a supplied field, so it gets the warning.
        self.0
            .get("words")
            .map(|raw| serde_json::from_str(raw.get()).unwrap_or_default())
    }

    pub(crate) fn without_words(mut self) -> Self {
        self.0.remove("words");
        self
    }

    pub(crate) fn route(&self) -> Option<(u16, u32)> {
        Some((self.field("route_channel")?, self.field("route_epoch")?))
    }

    pub(crate) fn asked_over(&self) -> Option<OperatorConfirmAskedOver> {
        let raw = self.0.get("asked_over")?.get();
        if !raw.trim_start().starts_with('{') {
            return None;
        }
        serde_json::from_str(raw).ok()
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
    proof_refusal: Option<super::proof::Judgement>,
    serial: u64,
    requester: ReviewRequester,
    ledger: Option<ActivityLedger>,
    desktop_received: bool,
    legs: HashMap<ReviewSurface, ReviewLeg>,
    data: FrozenReview,
    expiry: Option<tokio::task::AbortHandle>,
}

impl OpenReview {
    fn expired(&self, wall_now_ms: u64) -> bool {
        // A service prompt with nobody to show the review to is still just
        // the legacy OS prompt, which runs on a monotonic timer.
        if matches!(
            self.requester,
            ReviewRequester::Service {
                local: ServiceLocal::Prompt,
                ..
            }
        ) && !self.desktop_received
            && !self.legs.values().any(|leg| leg.live)
        {
            Instant::now() >= self.data.deadline
        } else {
            self.data.expired(wall_now_ms)
        }
    }
}

enum ReviewRequester {
    Module {
        route: ReviewRoute,
        asked_over: Option<AskedOverPrompt>,
        ctx: RouteCtx,
        /// Only the version and correlation are used to address the module reply.
        reply_to: Frame,
        module: String,
        principal: String,
    },
    Service {
        request: Arc<Request>,
        started: Instant,
        shown: bool,
        local: ServiceLocal,
    },
}

enum ServiceLocal {
    Prompt,
    Failed(Outcome),
    Desktop,
}

pub(crate) struct ServiceReview {
    pub(crate) document: OperatorReview,
    pub(crate) opened_by: String,
    pub(crate) forwarding: Weak<ForwardingTable>,
    pub(crate) registry: Arc<crate::Registry>,
    pub(crate) ledger: Option<ActivityLedger>,
}

pub(crate) struct FrozenReview {
    request_id: String,
    pub(crate) summary: String,
    pub(super) words: Option<serde_json::Value>,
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

pub(super) struct PairedProofQuestion {
    scope: cortexkit_approval_statement::presence::Scope,
    device: Option<String>,
    digest: String,
    expires_at_ms: u64,
}

impl PairedProofQuestion {
    pub(super) fn new(data: &FrozenReview) -> Self {
        use cortexkit_approval_statement::presence::Scope;
        let (scope, device) = match &data.route {
            ReviewTarget::Local => (Scope::Any, None),
            ReviewTarget::Device { fingerprint } => (Scope::Device, fingerprint.clone()),
        };
        Self {
            scope,
            device,
            digest: data.canonical.digest().to_owned(),
            expires_at_ms: data.expires_at_ms,
        }
    }

    pub(super) fn for_yes<'a>(
        &'a self,
        id: &'a str,
        answering_device: &'a str,
    ) -> super::proof::PresenceQuestion<'a> {
        super::proof::PresenceQuestion {
            question: cortexkit_approval_statement::presence::Question::Review {
                scope: self.scope,
                review_digest: &self.digest,
            },
            device: self
                .device
                .as_deref()
                .map_or(Some(answering_device), |expected| {
                    (expected == answering_device).then_some(expected)
                }),
            kind: None,
            request_id: id,
            expires_at_ms: self.expires_at_ms,
        }
    }

    pub(super) fn answer_device<'a>(
        &'a self,
        id: &str,
        answer: &PairedReviewDecision<'a>,
    ) -> Option<&'a str> {
        if answer.request_id != id || answer.digest != self.digest {
            return None;
        }
        match self.device.as_deref() {
            Some(device) if device == answer.device => Some(device),
            None => Some(answer.device),
            _ => None,
        }
    }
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
    Local(Outcome),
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
                Some(backoff(*until - now))
            } else if state.modules.contains_key(module) {
                Some(Outcome::unavailable(Reason::ModuleLimit))
            } else if pending_queue_count(&state) >= 4 {
                Some(Outcome::unavailable(Reason::QueueFull))
            } else {
                None
            };
        if let Some(refusal) = refusal {
            return vec![refusal.frame(frame)];
        }
        let Some(request_id) = state.reviews.next_request_id() else {
            return vec![Outcome::unavailable(Reason::ProviderError).frame(frame)];
        };
        let words = state.words.as_ref().and_then(|catalog| {
            let raw = request.words()?;
            let phrase = crate::prompt_words::module_phrase(&**catalog, module, &summary, &raw)?;
            crate::prompt_words::presence_words(Some(&phrase), module)
        });
        let asked_over = names.asked_over;
        let mut data = match FrozenReview::new(
            request_id,
            summary,
            content,
            binding,
            names,
            now,
            #[cfg(test)]
            state.reviews.fixture.take(),
        ) {
            Ok(data) => data,
            Err(CanonicalReviewError::Invalid(invalid)) => {
                return vec![review_error(frame, invalid)]
            }
            Err(_) => return vec![Outcome::unavailable(Reason::ProviderError).frame(frame)],
        };
        data.words = words;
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
        let legs = self.open_review_legs(&state, forwarding, registry, &data);
        let mut review = OpenReview {
            proof_refusal: None,
            serial,
            requester: ReviewRequester::Module {
                route,
                asked_over,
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
            },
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

    fn open_review_legs(
        self: &Arc<Self>,
        state: &State,
        forwarding: &Arc<ForwardingTable>,
        registry: &Arc<crate::Registry>,
        data: &FrozenReview,
    ) -> HashMap<ReviewSurface, ReviewLeg> {
        let mut legs: HashMap<_, _> = state
            .reviews
            .surfaces
            .iter()
            .filter_map(|(&surface, send)| {
                (surface.accepts(&data.route)
                    && send
                        .send(ReviewEvent::Open {
                            request_id: data.request_id.clone(),
                        })
                        .is_ok())
                .then_some((surface, ReviewLeg::default()))
            })
            .collect();
        if let Some((surface, cancel)) =
            review_devices::start(self, forwarding, registry, &data.request_id, data)
        {
            legs.insert(
                surface,
                ReviewLeg {
                    paired_cancel: Some(cancel),
                    ..ReviewLeg::default()
                },
            );
        }
        legs
    }

    pub(super) fn open_service_review(
        self: &Arc<Self>,
        state: &mut State,
        request: &Arc<Request>,
        started: Instant,
    ) {
        let Some(service) = request
            .review
            .as_ref()
            .and_then(|input| input.lock().unwrap_or_else(|p| p.into_inner()).take())
        else {
            return;
        };
        let Some(forwarding) = service.forwarding.upgrade() else {
            return;
        };
        let Some(id) = state.reviews.next_request_id() else {
            return;
        };
        if !valid_summary(&service.document.title)
            || service
                .document
                .validate_content(&service.document.title)
                .is_err()
        {
            return;
        }
        let deadline = request.question_deadline;
        let Ok(mut data) = FrozenReview::freeze(
            id.clone(),
            service.document.title.clone(),
            service.document,
            crate::cortexkit_modules::SERVICE_DISPLAY_NAME,
            service.opened_by,
            ReviewTarget::Local,
            deadline,
            deadline.saturating_duration_since(started),
            #[cfg(test)]
            state.reviews.fixture.take(),
        ) else {
            return;
        };
        data.words.clone_from(&request.presence_words);
        let legs = self.open_review_legs(state, &forwarding, &service.registry, &data);
        let confirms = Arc::clone(self);
        let expiry_id = id.clone();
        let expiry = tokio::spawn(async move { confirms.expire_review(expiry_id).await });
        state.reviews.open.insert(
            id,
            OpenReview {
                proof_refusal: None,
                serial: request.id,
                requester: ReviewRequester::Service {
                    request: Arc::clone(request),
                    started,
                    shown: false,
                    local: ServiceLocal::Prompt,
                },
                ledger: service.ledger,
                desktop_received: false,
                legs,
                data,
                expiry: Some(expiry.abort_handle()),
            },
        );
    }
}

pub(super) fn pending_queue_count(state: &State) -> usize {
    state.queue.len()
        + state
            .reviews
            .open
            .values()
            .filter(|review| {
                !matches!(
                    review.requester,
                    ReviewRequester::Service {
                        local: ServiceLocal::Prompt,
                        ..
                    }
                )
            })
            .count()
}

/// The name of this computer in a review's title. Paired devices show the same
/// review, so its other sentences use this name as well, never "this computer".
fn review_computer_name(#[cfg(test)] fixture: Option<&ReviewFixtureInputs>) -> String {
    #[cfg(test)]
    if let Some(fixture) = fixture {
        return fixture.computer_name.clone();
    }
    any_device::computer_name().unwrap_or_else(|| "Unnamed computer".into())
}

impl OperatorConfirms {
    pub(crate) fn review_computer_name(&self) -> String {
        review_computer_name(
            #[cfg(test)]
            self.lock().reviews.fixture.as_ref(),
        )
    }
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
                name.to_owned(),
            )
        } else {
            let name = match (names.asked_over, &binding.principal) {
                (Some(named), _) if named.opened_by_alfonso => "Alfonso Desktop".to_owned(),
                (None, Principal::Direct) if names.is_alfonso(binding) => {
                    "Alfonso Desktop".to_owned()
                }
                (Some(_), _) | (None, Principal::Direct) => program_on(&review_computer_name(
                    #[cfg(test)]
                    fixture.as_ref(),
                )),
                (None, Principal::Reserved { module_id }) => {
                    module_prompt_name(module_id, names.opener_display_name)
                        .unwrap_or(GENERIC_MODULE_PROMPT_NAME)
                        .to_owned()
                }
                (None, Principal::Unverified) => unreachable!("permission checked"),
            };
            (ReviewTarget::Local, name)
        };
        Self::freeze(
            request_id,
            summary,
            content,
            names.asked_by(),
            opened_by,
            route,
            now + WINDOW,
            WINDOW,
            #[cfg(test)]
            fixture,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn freeze(
        request_id: String,
        summary: String,
        content: OperatorReview,
        asked_by: &str,
        opened_by: String,
        route: ReviewTarget,
        deadline: Instant,
        remaining: Duration,
        #[cfg(test)] fixture: Option<ReviewFixtureInputs>,
    ) -> Result<Self, CanonicalReviewError> {
        let sections = content.sections.len();
        let entries = content
            .sections
            .iter()
            .map(|section| section.entries.len())
            .sum();
        let computer_name = review_computer_name(
            #[cfg(test)]
            fixture.as_ref(),
        );
        let asked_by = asked_by.to_owned();
        let expires_at_ms = wall_ms().saturating_add(remaining.as_millis() as u64);
        #[cfg(test)]
        let expires_at_ms = fixture.map_or(expires_at_ms, |fixture| fixture.expires_at_ms);
        let canonical = OperatorReviewHeader::new(
            computer_name.clone(),
            asked_by.clone(),
            opened_by.clone(),
            request_id.clone(),
            expires_at_ms,
            summary.clone(),
            content,
        )
        .freeze()?;
        Ok(Self {
            request_id,
            summary,
            words: None,
            deadline,
            expires_at_ms,
            check_code: canonical.check_code(),
            canonical,
            asked_by,
            opened_by,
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
    fn next_request_id(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return Some(fixture.request_id.clone());
        }
        phone::presence_request_id()
    }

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
    fn end_review(self: &Arc<Self>, state: &mut State, id: &str, end: End, route_live: bool) {
        let Some(mut review) = state.reviews.open.remove(id) else {
            return;
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let staged_expires_at = match (&end, &review.requester) {
            (End::Decision(decision), ReviewRequester::Service { request, .. })
                if decision.approve =>
            {
                request.staged_expiry()
            }
            _ => None,
        };
        if let Some(expiry) = review.expiry.take() {
            expiry.abort();
        }
        let (reason, outcome, answered_on, device) = match &end {
            End::Decision(decision) => (
                ReviewEnded::Answered,
                if decision.approve {
                    "approved"
                } else {
                    "declined"
                },
                Some(match decision.answered_on {
                    OperatorReviewAnsweredOn::Desktop => "desktop",
                    OperatorReviewAnsweredOn::PairedDevice => "paired_device",
                    OperatorReviewAnsweredOn::ThisDevice => "this_device",
                    _ => "paired_device",
                }),
                decision.device.as_deref(),
            ),
            End::Expired => (ReviewEnded::Expired, "expired", None, None),
            End::Withdrawn(_) => (ReviewEnded::Withdrawn, "withdrawn", None, None),
            End::Unavailable => (ReviewEnded::Unavailable, "unavailable", None, None),
            End::Local(outcome) if outcome.code == "confirmed" => (
                ReviewEnded::Answered,
                "approved",
                Some("local_prompt"),
                None,
            ),
            End::Local(outcome) if outcome.presence_answer().is_some() => (
                ReviewEnded::Answered,
                "declined",
                Some("local_prompt"),
                None,
            ),
            End::Local(outcome) if outcome.reason() == Some("timeout") => {
                (ReviewEnded::Expired, "expired", None, None)
            }
            End::Local(outcome) if outcome.code == error_codes::OPERATOR_DECLINED => {
                (ReviewEnded::Withdrawn, "withdrawn", None, None)
            }
            End::Local(_) => (ReviewEnded::Unavailable, "unavailable", None, None),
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
        let (asked_by, asked_for) = match review.requester {
            ReviewRequester::Module {
                module,
                principal,
                ctx,
                reply_to,
                asked_over,
                ..
            } => {
                if state.modules.get(&module) == Some(&review.serial) {
                    state.modules.remove(&module);
                }
                if matches!(&end, End::Decision(decision) if !decision.approve) {
                    state.backoff.insert(
                        (module.clone(), principal),
                        Instant::now() + Duration::from_secs(30),
                    );
                }
                if route_live {
                    self.send_module_review_reply(
                        state,
                        id,
                        digest,
                        &end,
                        review.proof_refusal,
                        ctx,
                        &reply_to,
                    );
                }
                (module, asked_over.map(|named| named.program.get()))
            }
            ReviewRequester::Service {
                request,
                started,
                mut shown,
                local,
            } => {
                if !matches!(end, End::Local(_)) {
                    if let Some(active) = state
                        .prompt
                        .as_mut()
                        .filter(|active| active.request.id == request.id)
                    {
                        shown |= active.handle.is_some();
                        drop(active.release_for_desktop.take());
                        if !active.committed {
                            active.committed = true;
                            active
                                .withdrawn
                                .get_or_insert((Instant::now(), "review_closed"));
                            self.wake.notify_one();
                        }
                    }
                    if let Some(stuck) = state.stuck.as_mut().filter(|s| s.id == request.id) {
                        shown |= stuck.shown;
                        // The review ended, so the waiting Desktop check must
                        // release its reservation without waiting for the OS call.
                        drop(stuck.release_for_desktop.take());
                    }
                    let mut result = match &end {
                        End::Decision(decision) if decision.approve => {
                            Outcome::from_provider(ProviderResult::Approved)
                        }
                        End::Decision(_) => Outcome::declined(Reason::Person),
                        End::Expired => Outcome::unavailable(Reason::Timeout),
                        End::Withdrawn(reason) => Outcome::declined(Reason::Withdrawn(reason)),
                        End::Unavailable => match local {
                            ServiceLocal::Failed(outcome) => outcome,
                            _ => Outcome::unavailable(Reason::ReviewUnsupported),
                        },
                        End::Local(_) => unreachable!(),
                    };
                    if matches!(end, End::Expired | End::Unavailable) {
                        if let Some(judgement) = review.proof_refusal {
                            result = Outcome::unavailable(Reason::ApprovalProof(judgement));
                        }
                    }
                    result.service_answered_on = answered_on;
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        result.staged_expires_at = staged_expires_at;
                    }
                    self.commit(state, request, result, Some(started), shown);
                }
                (crate::cortexkit_modules::SERVICE_DISPLAY_NAME.into(), None)
            }
        };
        if let Some(ledger) = review.ledger {
            let mut details = serde_json::json!({
                "request_id": id,
                "asked_by": asked_by,
                "outcome": outcome,
                "review_digest": digest,
                "sections": review.data.sections,
                "entries": review.data.entries,
            });
            if let Some(answered_on) = answered_on {
                details["answered_on"] = serde_json::json!(answered_on);
            }
            if let Some(device) = device {
                details["device"] = serde_json::json!(device);
            }
            if let Some(asked_for) = asked_for {
                details["asked_for_connection"] = serde_json::json!(asked_for);
            }
            record_review_outcome(ledger, details);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_module_review_reply(
        &self,
        state: &State,
        id: &str,
        digest: &str,
        end: &End,
        proof_refusal: Option<super::proof::Judgement>,
        ctx: RouteCtx,
        reply_to: &Frame,
    ) {
        let frame = match end {
            End::Decision(decision) if decision.approve => {
                let reply = OperatorConfirmReply::confirmed_review(
                    id.to_owned(),
                    digest.to_owned(),
                    decision.answered_on,
                    decision.device.clone(),
                );
                Frame::build_with_version(
                    reply_to.header.ver,
                    FrameType::Response,
                    Flags::new(false, Priority::Passive, false),
                    0,
                    0,
                    reply_to.header.corr,
                    serde_json::to_vec(&reply).expect("serializable review reply"),
                )
                .expect("bounded review reply")
            }
            End::Decision(_) => Outcome::declined(Reason::Person).frame(reply_to),
            End::Expired => {
                Outcome::unavailable(proof_refusal.map_or(Reason::Timeout, Reason::ApprovalProof))
                    .frame(reply_to)
            }
            End::Withdrawn(reason) => Outcome::declined(Reason::Withdrawn(reason)).frame(reply_to),
            End::Unavailable => Outcome::unavailable(
                proof_refusal.map_or(Reason::ReviewUnsupported, Reason::ApprovalProof),
            )
            .frame(reply_to),
            End::Local(_) => unreachable!(),
        };
        let egress = ctx.egress;
        let timeout = state.limits.delivery_budget();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(timeout, egress.send(frame)).await;
        });
    }
}

fn record_review_outcome(ledger: ActivityLedger, mut details: serde_json::Value) {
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

impl OperatorConfirms {
    fn service_review_key(state: &State, serial: u64) -> Option<&str> {
        state.reviews.open.iter().find_map(|(id, review)| {
            (review.serial == serial && matches!(review.requester, ReviewRequester::Service { .. }))
                .then_some(id.as_str())
        })
    }

    pub(super) fn service_review_expired(&self, state: &State, serial: u64) -> bool {
        Self::service_review_key(state, serial)
            .is_some_and(|id| state.reviews.open[id].expired(state.reviews.wall_ms()))
    }

    pub(super) fn settle_local_service_review(
        self: &Arc<Self>,
        state: &mut State,
        serial: u64,
        outcome: &Outcome,
    ) {
        if let Some(id) = Self::service_review_key(state, serial).map(str::to_owned) {
            self.end_review(state, &id, End::Local(outcome.clone()), true);
        }
    }

    pub(super) fn hold_for_service_review(
        &self,
        state: &mut State,
        serial: u64,
        prompt_shown: bool,
        outcome: &Outcome,
    ) -> bool {
        let Some(id) = Self::service_review_key(state, serial).map(str::to_owned) else {
            return false;
        };
        let review = state
            .reviews
            .open
            .get_mut(&id)
            .expect("service review checked");
        if !review.desktop_received && !review.legs.values().any(|leg| leg.live) {
            return false;
        }
        if let ReviewRequester::Service { local, shown, .. } = &mut review.requester {
            *shown = prompt_shown;
            *local = ServiceLocal::Failed(outcome.clone());
        }
        true
    }

    pub(super) fn withdraw_service_reviews(
        self: &Arc<Self>,
        state: &mut State,
        predicate: impl Fn(&Request) -> bool,
        reason: &'static str,
    ) -> bool {
        let ids: Vec<_> = state.reviews.open.iter().filter(|(_, review)| {
            matches!(&review.requester, ReviewRequester::Service { request, .. } if predicate(request))
        }).map(|(id, _)| id.clone()).collect();
        for id in &ids {
            self.end_review(state, id, End::Withdrawn(reason), true);
        }
        !ids.is_empty()
    }

    fn with_open_review<T>(
        self: &Arc<Self>,
        id: &str,
        act: impl FnOnce(&mut State) -> T,
    ) -> Option<T> {
        // The first lookup copies only identity. Never wait for forwarding
        // while holding the confirm lock, including from the expiry task.
        let (serial, route) = {
            let mut state = self.lock();
            let review = state.reviews.open.get(id)?;
            match &review.requester {
                ReviewRequester::Module { route, .. } => (review.serial, route.clone()),
                ReviewRequester::Service { .. } => {
                    if review.expired(state.reviews.wall_ms()) {
                        self.end_review(&mut state, id, End::Expired, true);
                        return None;
                    }
                    return Some(act(&mut state));
                }
            }
        };
        route
            .with_live(|live| {
                let mut state = self.lock();
                let review = state.reviews.open.get(id).filter(|r| r.serial == serial)?;
                if !live {
                    self.end_review(&mut state, id, End::Withdrawn("route_closed"), false);
                } else if review.expired(state.reviews.wall_ms()) {
                    self.end_review(&mut state, id, End::Expired, true);
                } else {
                    return Some(act(&mut state));
                }
                None
            })
            .flatten()
    }

    async fn expire_review(self: &Arc<Self>, id: String) {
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

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(super) fn clear_review_wall_ms_for_test(&self) {
        self.lock().reviews.wall_now_ms = None;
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
        self: &Arc<Self>,
        matches: impl Fn(ModuleRouteKey) -> bool,
        reason: &'static str,
    ) {
        let mut state = self.lock();
        let ids: Vec<_> = state
            .reviews
            .open
            .iter()
            .filter_map(|(id, review)| match &review.requester {
                ReviewRequester::Module { route, .. } if matches(route.key) => {
                    Some((id.clone(), false))
                }
                ReviewRequester::Module {
                    asked_over: Some(named),
                    ..
                } if matches(named.route) => Some((id.clone(), true)),
                _ => None,
            })
            .collect();
        for (id, asking_route_live) in ids {
            self.end_review(&mut state, &id, End::Withdrawn(reason), asking_route_live);
        }
    }

    pub(super) fn cancel_review(self: &Arc<Self>, connection: ConnectionId, corr: u64) -> bool {
        let id = self
            .lock()
            .reviews
            .open
            .iter()
            .find(|(_, r)| matches!(&r.requester, ReviewRequester::Module { ctx, reply_to, .. } if ctx.connection_id == connection && reply_to.header.corr == corr))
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
        self: &Arc<Self>,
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

    fn fail_review_leg_locked(
        self: &Arc<Self>,
        state: &mut State,
        id: &str,
        surface: ReviewSurface,
    ) {
        let review = state.reviews.open.get_mut(id).expect("open review checked");
        let Some(leg) = review.legs.get_mut(&surface).filter(|leg| leg.live) else {
            return;
        };
        leg.live = false;
        drop(leg.paired_cancel.take());
        if let Some(attempt) = leg.attempt.take() {
            attempt.invalidate();
        }
        let local_still_possible = matches!(
            review.requester,
            ReviewRequester::Service {
                local: ServiceLocal::Prompt | ServiceLocal::Desktop,
                ..
            }
        );
        if !local_still_possible
            && !review.desktop_received
            && !review.legs.values().any(|leg| leg.live)
        {
            self.end_review(state, id, End::Unavailable, true);
        }
    }

    /// Closing a surface invalidates its attempt before withdrawing the prompt.
    /// It does not undo delivery to a Desktop watch that has seen a review.
    pub(crate) fn close_review_surface(self: &Arc<Self>, surface: ReviewSurface) {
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

    pub(super) fn review_surfaces_closed(self: &Arc<Self>, connection: ConnectionId) {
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
    #[cfg(test)]
    pub(crate) fn finish_paired_review(
        self: &Arc<Self>,
        surface: ReviewSurface,
        id: &str,
        attempt: u64,
        answer: Option<PairedReviewDecision<'_>>,
    ) -> bool {
        self.finish_paired_review_checked(surface, id, attempt, answer, || Ok(()))
    }

    pub(super) fn finish_paired_review_checked(
        self: &Arc<Self>,
        surface: ReviewSurface,
        id: &str,
        attempt: u64,
        answer: Option<PairedReviewDecision<'_>>,
        proof: impl FnOnce() -> Result<(), super::proof::Judgement>,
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
            let decision = decision.filter(|decision| {
                if decision.approve {
                    if let Err(judgement) = proof() {
                        state
                            .reviews
                            .open
                            .get_mut(id)
                            .expect("review is open")
                            .proof_refusal = Some(judgement);
                        return false;
                    }
                }
                true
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
        self: &Arc<Self>,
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
            let own_prompt = match &state.reviews.open[id].requester {
                ReviewRequester::Service {
                    request,
                    local: ServiceLocal::Prompt,
                    ..
                } => Some(request.id),
                _ => None,
            };
            let prompt = if own_prompt.is_some_and(|id| {
                state
                    .prompt
                    .as_ref()
                    .is_some_and(|active| active.request.id == id && !active.committed)
            }) {
                let (released, wait) = oneshot::channel();
                // Invalidate only the service prompt for this review. Keep the
                // fresh check's reservation across the handoff so the queue
                // cannot run another provider before the check.
                let prompt = self
                    .reserve_review_prompt_after(state, surface.connection(), Some(wait))
                    .map_err(ReviewPress::from_prompt_refusal)?;
                let active = state.prompt.as_mut().expect("own service prompt checked");
                active.committed = true;
                active.withdrawn = Some((Instant::now(), "desktop_review"));
                active.release_for_desktop = Some(released);
                let review = state.reviews.open.get_mut(id).expect("open review checked");
                if let ReviewRequester::Service { local, shown, .. } = &mut review.requester {
                    *local = ServiceLocal::Desktop;
                    *shown = active.handle.is_some();
                }
                self.wake.notify_one();
                prompt
            } else {
                self.reserve_review_prompt_locked(state, surface.connection())
                    .map_err(ReviewPress::from_prompt_refusal)?
            };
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
        self: &Arc<Self>,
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
pub(crate) struct PromptControl {
    status: Mutex<PromptStatus>,
    /// Wakes the one waiter for the answer.
    answer: Arc<Notify>,
    cancel: Notify,
}

#[derive(Default)]
struct PromptStatus {
    cancelled: bool,
    handle: Option<Arc<dyn OperatorWithdraw>>,
}

impl PromptControl {
    fn publish(&self, handle: Arc<dyn OperatorWithdraw>) {
        let mut status = self.status();
        if status.cancelled {
            tokio::task::spawn_blocking(move || handle.withdraw("review_closed"));
        } else {
            status.handle = Some(handle);
        }
    }

    fn status(&self) -> std::sync::MutexGuard<'_, PromptStatus> {
        self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn cancelled(&self) {
        loop {
            let cancel = self.cancel.notified();
            if self.status().cancelled {
                return;
            }
            cancel.await;
        }
    }

    fn cancel(&self) {
        let mut status = self.status();
        status.cancelled = true;
        self.answer.notify_one();
        self.cancel.notify_waiters();
        if let Some(handle) = status.handle.take() {
            tokio::task::spawn_blocking(move || handle.withdraw("review_closed"));
        }
    }
}

/// Takes the question back when the one who asked no longer waits for the answer.
pub(crate) struct CancelOnDrop(Arc<PromptControl>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(crate) struct ReviewPrompt {
    id: u64,
    stuck_grace: Duration,
    confirms: Arc<OperatorConfirms>,
    provider: Arc<dyn OperatorProvider>,
    control: Arc<PromptControl>,
    after: Option<oneshot::Receiver<()>>,
    /// The connection of the app in which the person pressed the button.
    program_of: ConnectionId,
}

impl ReviewPrompt {
    /// Wake the answer waiter even if the blocking provider ignores withdrawal.
    pub(super) fn invalidation(&self) -> Arc<Notify> {
        self.control.answer.clone()
    }

    pub(crate) fn cancel_on_drop(&self) -> CancelOnDrop {
        CancelOnDrop(self.control.clone())
    }

    /// Keep the reservation in the blocking task, not the async answer waiter.
    /// Aborting the waiter must not release a slot still used by the provider.
    /// A window that doesn't close after its question was taken back no longer
    /// holds the slot: then the next questions go to paired devices.
    pub(crate) fn run(self, text: String) -> tokio::task::JoinHandle<ProviderResult> {
        self.run_with_words(text, None)
    }

    pub(crate) fn run_with_words(
        mut self,
        text: String,
        words: Option<cortexkit_causes::Phrase>,
    ) -> tokio::task::JoinHandle<ProviderResult> {
        tokio::spawn(async move {
            if let Some(after) = self.after.take() {
                if after.await.is_err() {
                    return ProviderResult::Unavailable;
                }
            }
            let confirms = Arc::clone(&self.confirms);
            if let Some(refused) = confirms.refused_before_asking(&*self.provider).await {
                return refused;
            }
            let (id, grace, asked) = (self.id, self.stuck_grace, self.control.clone());
            let mut window =
                tokio::task::spawn_blocking(move || {
                    let prompt = self;
                    let control = prompt.control.clone();
                    if control.status().cancelled {
                        return ProviderResult::Unavailable;
                    }
                    let program = prompt.confirms.program(Some(prompt.program_of));
                    let words = crate::prompt_words::NativeWords {
                        phrase: words,
                        ..Default::default()
                    };
                    let window = prompt.confirms.window_text("subc", &words, &text);
                    let publish = Box::new(move |handle| control.publish(handle));
                    match window {
                        crate::prompt_words::WindowText::Legacy(text) => prompt
                            .provider
                            .prompt_for(text, program.as_ref(), true, publish),
                        crate::prompt_words::WindowText::Catalog(text) => {
                            prompt
                                .provider
                                .ask_catalog(&text, program.as_ref(), true, publish)
                                .result
                        }
                    }
                });
            let hangs = async {
                asked.cancelled().await;
                tokio::time::sleep(grace).await;
            };
            tokio::select! {
                result = &mut window => return result.unwrap_or(ProviderResult::Unavailable),
                () = hangs => confirms.review_prompt_hangs(id),
            }
            window.await.unwrap_or(ProviderResult::Unavailable)
        })
    }
}

impl Drop for ReviewPrompt {
    fn drop(&mut self) {
        let mut state = self.confirms.lock();
        state.review_prompt.take_if(|id| *id == self.id);
        state.stuck.take_if(|stuck| stuck.id == self.id);
        drop(state);
        self.confirms.wake.notify_one();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewPromptRefused {
    Busy,
    ProviderStuck,
}

impl ReviewPress {
    fn from_prompt_refusal(error: ReviewPromptRefused) -> Self {
        match error {
            ReviewPromptRefused::Busy => Self::Busy,
            ReviewPromptRefused::ProviderStuck => Self::LocalUnavailable,
        }
    }
}

impl OperatorConfirms {
    /// The standalone app.confirm review check uses the same slot as a
    /// Desktop press; neither joins the summary prompt queue.
    pub(crate) fn reserve_review_prompt(
        self: &Arc<Self>,
        program_of: ConnectionId,
    ) -> Result<ReviewPrompt, ReviewPromptRefused> {
        self.reserve_review_prompt_locked(&mut self.lock(), program_of)
    }

    fn reserve_review_prompt_locked(
        self: &Arc<Self>,
        state: &mut State,
        program_of: ConnectionId,
    ) -> Result<ReviewPrompt, ReviewPromptRefused> {
        if state
            .prompt
            .as_ref()
            .is_some_and(|active| !active.local_finished())
            && state.stuck.is_none()
        {
            return Err(ReviewPromptRefused::Busy);
        }
        self.reserve_review_prompt_after(state, program_of, None)
    }

    fn review_prompt_hangs(self: &Arc<Self>, id: u64) {
        let mut state = self.lock();
        if state.review_prompt.take_if(|open| *open == id).is_some() {
            let stuck = StuckPrompt {
                id,
                reason: "review_closed",
                shown: true,
                release_for_desktop: None,
            };
            self.became_stuck(&mut state, stuck);
            self.wake.notify_one();
        }
    }

    fn reserve_review_prompt_after(
        self: &Arc<Self>,
        state: &mut State,
        program_of: ConnectionId,
        after: Option<oneshot::Receiver<()>>,
    ) -> Result<ReviewPrompt, ReviewPromptRefused> {
        if state.stuck.is_some() {
            return Err(ReviewPromptRefused::ProviderStuck);
        }
        if state.review_prompt.is_some() {
            return Err(ReviewPromptRefused::Busy);
        }
        state.next_id += 1;
        state.review_prompt = Some(state.next_id);
        Ok(ReviewPrompt {
            id: state.next_id,
            stuck_grace: state.limits.stuck_grace,
            confirms: self.clone(),
            provider: state.provider.clone(),
            control: Arc::new(PromptControl::default()),
            after,
            program_of,
        })
    }
}
