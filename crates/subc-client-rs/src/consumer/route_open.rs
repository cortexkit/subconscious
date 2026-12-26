use super::identity::CONSUMER_IDENTITY_CONFLICT;
use super::*;
use futures_util::FutureExt as _;
use subc_control::{
    RouteOpenRequestExt, ROUTE_CLOSE_REASONS_CAPABILITY, ROUTE_OPEN_EXPECT_TARGET_CAPABILITY,
};

impl SubcConsumer {
    /// Open or reuse an unscoped managed route and return a handle tied to its
    /// current connection (stale after a reconnect).
    /// A scope in `opts` is an argument error; use [`Self::open_route_scoped`].
    pub async fn open_route(
        &self,
        target: RouteTarget,
        identity: BindIdentity,
        opts: CallOptions,
    ) -> Result<RouteHandle, CallError> {
        opts.reject_scope()?;
        self.open_managed_route(target, identity, opts, None).await
    }

    /// Open or reuse a managed route pinned to the catalog's daemon incarnation
    /// and supervised spawn. If `opts.scope` is set, open under that scope as in
    /// [`Self::open_route_scoped`]; otherwise open unscoped.
    ///
    /// The handle can be used with [`Self::request_cancellable_with_reply`] and
    /// [`Self::subscribe_route`]. Requests through it are not resent by the SDK.
    /// Pin checks and refusals are the same as in [`Self::call_with_target_pin`].
    /// A daemon too old to open routes fails locally as [`CallError::DaemonTooOld`];
    /// one missing only the pin capability fails locally as [`CallError::NotSent`]
    /// with [`NotSentCause::RouteTargetPinUnsupported`]. A daemon that has not yet
    /// said what it supports, for example because it is busy starting, also fails
    /// locally as [`CallError::NotSent`], but with [`NotSentCause::BeforeQueue`]:
    /// the next pinned open asks it again.
    pub async fn open_route_with_target_pin(
        &self,
        target: RouteTarget,
        identity: BindIdentity,
        pin: RouteTargetPin,
        opts: CallOptions,
    ) -> Result<RouteHandle, CallError> {
        self.open_managed_route(target, identity, opts, Some(pin))
            .await
    }

    async fn open_managed_route(
        &self,
        target: RouteTarget,
        identity: BindIdentity,
        opts: CallOptions,
        pin: Option<RouteTargetPin>,
    ) -> Result<RouteHandle, CallError> {
        let deadline = Instant::now() + opts.timeout;
        let consumer_capabilities = route_open_consumer_capabilities(&opts);
        let role_versions = route_open_role_versions(opts.role_versions.as_ref());
        let key = RouteKey::new(
            &target,
            &identity,
            opts.consumer_identity.as_ref(),
            consumer_capabilities.as_deref(),
        )
        .with_role_versions(role_versions.as_ref())
        .with_scope(opts.scope.as_ref())
        .with_expect_target(pin)
        .with_handlers(&opts.reverse_requests);
        let params = RouteOpenParams {
            target: &target,
            identity: &identity,
            consumer_capabilities: &consumer_capabilities,
            role_versions: &role_versions,
            reverse_requests: &opts.reverse_requests,
            scope: opts.scope.as_ref(),
        };
        self.shared
            .ensure_route(&key, &params, &opts, deadline)
            .await
            .map(|route| route.handle)
    }

    /// Open or reuse a managed route admitted under `scope`, and return a handle
    /// tied to its current connection (stale after a reconnect).
    ///
    /// This is how a carrier opens its onward route for a session. The daemon
    /// admits the open only when the opener (the consumer identity in `opts`,
    /// or the supervised module's own identity from the environment) is the
    /// scope's owner or one of its listed carriers, and it stamps the
    /// provider's bind with the scope. `scope.scope_epoch` must be set: the
    /// daemon refuses an open without it (`scope_epoch_required`).
    ///
    /// The route is cached under the whole selector (owner, ref and epoch) as
    /// well as the target and identities, so a route opened under one scope or
    /// epoch is never returned to a caller asking for another, and a scoped
    /// route is never returned by [`Self::open_route`] (nor an unscoped one
    /// here). Once the route closes, the next call with the same selector opens
    /// a fresh route under that selector. Close it early with
    /// [`Self::close_handle`].
    ///
    /// Refusals: `scope_not_synced` (the owner has not synced since the daemon
    /// started) and `scope_changed` (the scope changed while the bind was in
    /// flight) are retried within the call's deadline, like a module reload.
    /// `scope_ended`, `scope_not_live`, `scope_epoch_required` and
    /// `scope_not_carrier` end the call at once as [`CallError::NotSent`], with
    /// the daemon's code in [`CallError::route_open_refusal`].
    ///
    /// When the daemon later closes the route because its scope ended or the
    /// opener's authority under it was revoked, [`Self::control_pushes`]
    /// delivers `route.closed` with a `scope_*` reason. Its
    /// [`RouteCloseReason::disposition`] is
    /// [`RouteCloseDisposition::MustNotReopen`]: the session the route served is
    /// over, so callers should stop work for that session. The SDK does not
    /// cache a tombstone: a later explicit open or managed call with the same
    /// selector attempts a fresh open. The daemon refuses it as `scope_ended`
    /// if the ref is live at another epoch, or `scope_not_live` if the ref is gone.
    /// A selector in `opts.scope` must equal `scope`, or the call fails locally
    /// as an argument error before opening a route.
    pub async fn open_route_scoped(
        &self,
        target: RouteTarget,
        identity: BindIdentity,
        scope: ScopeSelector,
        mut opts: CallOptions,
    ) -> Result<RouteHandle, CallError> {
        if opts
            .scope
            .as_ref()
            .is_some_and(|selected| selected != &scope)
        {
            return Err(CallError::not_sent(
                "CallOptions.scope differs from open_route_scoped's explicit scope",
            ));
        }
        opts.scope = Some(scope);
        self.open_managed_route(target, identity, opts, None).await
    }
}

// Leave time after an unresponsive description for opens that do not need extensions.
pub(super) const CAPABILITY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

// After an unanswered description, opens without a pin go on without the
// optional extensions for this long, so that a daemon which stays silent does
// not delay each of them by CAPABILITY_PROBE_TIMEOUT.
pub(super) const UNANSWERED_DESCRIPTION_PAUSE: Duration = Duration::from_secs(30);

pub(super) const DAEMON_NOT_DESCRIBED: &str =
    "the daemon has not described itself yet (server.describe got no answer), so route.open \
     cannot be pinned to a target; it was not sent and the call is safe to repeat";

/// What one connection's daemon supports. The default is an answer that
/// advertises no extension.
#[derive(Clone, Copy, Default)]
pub(super) struct RouteOpenCapabilities {
    close_reasons: bool,
    expect_target: bool,
    /// When the last description ended without any answer. Silence says nothing
    /// about support, so the capabilities above are then unknown, not absent.
    /// `None` means the daemon answered, and its answer holds for the connection.
    unanswered_since: Option<Instant>,
}

impl RouteOpenCapabilities {
    fn from_description(reply: Result<TerminalFrame, CallError>) -> Self {
        let body = match reply {
            Ok(TerminalFrame::Response { body, .. }) => body,
            // An older daemon refuses the question. That is its answer.
            Ok(_) => return Self::default(),
            Err(_) => {
                return Self {
                    unanswered_since: Some(Instant::now()),
                    ..Self::default()
                };
            }
        };
        // A malformed description does not prove support, and asking the same
        // daemon again would not improve it.
        let Ok(ClientControlResponse::ServerDescribe { capabilities, .. }) =
            serde_json::from_slice::<ClientControlResponse>(&body)
        else {
            return Self::default();
        };
        let advertises = |name: &str| capabilities.iter().any(|cap| cap == name);
        Self {
            close_reasons: advertises(ROUTE_CLOSE_REASONS_CAPABILITY),
            expect_target: advertises(ROUTE_OPEN_EXPECT_TARGET_CAPABILITY),
            unanswered_since: None,
        }
    }

    /// Whether an open that began at `began` can proceed (`Ok`) or fail (`Err`)
    /// on what is already known. `None` means the daemon must be asked first.
    fn settle_open(self, pinned: bool, began: Instant) -> Option<Result<(), CallError>> {
        let Some(since) = self.unanswered_since else {
            return Some(Ok(()));
        };
        if pinned {
            // Opens that waited together for one unanswered description share
            // that result; otherwise each would wait for its own in turn.
            (since > began).then(|| Err(CallError::not_sent(DAEMON_NOT_DESCRIBED)))
        } else {
            (since.elapsed() < UNANSWERED_DESCRIPTION_PAUSE).then_some(Ok(()))
        }
    }

    /// Augment the open only using the capabilities of its writer's connection.
    pub(super) fn write_extensions(
        self,
        body: &mut serde_json::Value,
        expect_target: Option<&RouteTargetPin>,
    ) -> Result<(), CallError> {
        if expect_target.is_some() && self.unanswered_since.is_some() {
            // A pinned open gets here only after an answer, so this silence
            // belongs to a newer connection. The open's next attempt asks it.
            return Err(CallError::not_sent(
                "connection changed before route.open capability discovery",
            ));
        }
        if expect_target.is_some() && !self.expect_target {
            return Err(CallError::not_sent_with_cause(
                format!("daemon does not advertise {ROUTE_OPEN_EXPECT_TARGET_CAPABILITY}; cannot pin route.open target"),
                NotSentCause::RouteTargetPinUnsupported,
            ));
        }
        RouteOpenRequestExt::new()
            .with_accepts_close_reasons(self.close_reasons.then(|| {
                ACCEPTED_CLOSE_REASONS
                    .iter()
                    .map(|reason| (*reason).to_string())
                    .collect()
            }))
            .with_expect_target(expect_target.cloned())
            .write_to(body)
            .map_err(|err| CallError::not_sent(format!("invalid route.open: {err}")))
    }
}

/// Whether a route.open failure is final, rather than retried until the open's
/// deadline. An unanswered description is final because the caller can repeat
/// the call at once, while retrying here could hold it for the whole deadline.
pub(super) fn ends_route_open_retries(source: &NotSentSource) -> bool {
    source.message == CONSUMER_IDENTITY_CONFLICT
        || source.message == DAEMON_NOT_DESCRIBED
        || source.cause == NotSentCause::RouteTargetPinUnsupported
}

impl Shared {
    pub(super) fn join_open_attempt(
        self: &Arc<Self>,
        key: &RouteKey,
        body: &[u8],
        reverse_requests: &ReverseRequestRegistry,
        last_seen: Option<usize>,
    ) -> Result<OpenAttempt, CallError> {
        let mut inner = self.lock_inner();
        let opening = inner
            .openings
            .get_mut(key)
            .ok_or_else(|| CallError::not_sent("consumer closed"))?;
        let number = if let Some(attempt) = &opening.attempt {
            if Some(attempt.number) != last_seen {
                // New callers see the last refusal too, so they cannot bypass
                // backoff and immediately send another open for the same key.
                return Ok(attempt.clone());
            }
            attempt.number + 1
        } else {
            1
        };
        let shared = self.clone();
        let key = key.clone();
        let body = body.to_vec();
        let reverse_requests = reverse_requests.clone();
        let request = Arc::new(Mutex::new(None));
        let track_request = request.clone();
        let result = async move {
            let terminal = shared
                .route_open_exchange(
                    body,
                    None,
                    Some(reverse_requests.clone()),
                    key.expect_target.as_ref(),
                    ControlRequestKind::ManagedRouteOpen(track_request),
                )
                .await?;
            shared.apply_open_attempt(&key, reverse_requests, terminal)
        }
        .map(|result: Result<_, CallError>| result.map_err(SharedCallFailure::from))
        .boxed()
        .shared();
        let attempt = OpenAttempt {
            number,
            result,
            request,
        };
        opening.attempt = Some(attempt.clone());
        Ok(attempt)
    }

    pub(super) fn open_refusal(&self, body: ErrorBody, flags: Flags) -> OpenRefusal {
        // An older daemon passed a module's own mark on, so there it says nothing.
        let marked = self.lock_inner().daemon_origin_trusted;
        OpenRefusal {
            body,
            by_service: marked.then(|| flags.is_daemon_origin()),
        }
    }

    fn apply_open_attempt(
        self: &Arc<Self>,
        key: &RouteKey,
        reverse_requests: ReverseRequestRegistry,
        terminal: TerminalFrame,
    ) -> Result<OpenAttemptResult, CallError> {
        let (generation, body) = match terminal {
            TerminalFrame::Response {
                generation, body, ..
            } => (generation, body),
            TerminalFrame::Error { body, flags } => {
                return Ok(OpenAttemptResult::Refused(self.open_refusal(body, flags)))
            }
            TerminalFrame::StreamEnd => {
                return Err(CallError::not_sent_with_cause(
                    "route.open returned StreamEnd",
                    NotSentCause::RouteOpenAbandoned,
                ))
            }
        };
        let (response, _) = decode_route_open_response(&body).map_err(|err| {
            CallError::not_sent_with_cause(
                format!("failed to decode route.open response: {err}"),
                NotSentCause::RouteOpenAbandoned,
            )
        })?;
        let ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            request_window,
            watch_window,
            ..
        } = response
        else {
            return Err(CallError::not_sent_with_cause(
                "route.open returned an unexpected control response",
                NotSentCause::RouteOpenAbandoned,
            ));
        };
        let handle = self
            .ingress_handle(generation, route_channel, route_epoch)
            .unwrap_or_else(|| {
                RouteHandle::new_consumer(route_channel, route_epoch, generation, reverse_requests)
            });
        {
            let mut inner = self.lock_inner();
            if inner.closed {
                return Err(CallError::not_sent("consumer closed"));
            }
            if !inner
                .openings
                .get(key)
                .is_some_and(|opening| opening.closed)
            {
                if inner.generation != generation || inner.writer.is_none() {
                    return Ok(OpenAttemptResult::StaleTransport);
                }
                let route = RouteState::windows(handle, request_window, watch_window);
                return Ok(OpenAttemptResult::Opened(
                    inner.cache_route(key.clone(), route),
                ));
            }
        }
        // A concurrent close won before the channel could be cached.
        self.send_route_goodbye(handle, true);
        self.uninstall_route_handle(handle);
        Err(CallError::not_sent_with_cause(
            "route was closed before route.open completed",
            NotSentCause::RouteOpenAbandoned,
        ))
    }

    /// One route.open exchange, paced by [`MAX_ROUTE_OPENS_IN_FLIGHT`]. The
    /// wait for a free slot ends at `deadline` like the exchange itself.
    pub(super) async fn paced_route_open(
        self: &Arc<Self>,
        body: Vec<u8>,
        deadline: Instant,
        reverse_requests: Option<ReverseRequestRegistry>,
        expect_target: Option<&RouteTargetPin>,
    ) -> Result<TerminalFrame, CallError> {
        self.route_open_exchange(
            body,
            Some(deadline),
            reverse_requests,
            expect_target,
            ControlRequestKind::Ordinary,
        )
        .await
    }

    /// A managed exchange has no single caller's deadline. Callers limit how
    /// long they wait, and dropping the last waiter drops the whole exchange.
    pub(super) async fn route_open_exchange(
        self: &Arc<Self>,
        body: Vec<u8>,
        deadline: Option<Instant>,
        reverse_requests: Option<ReverseRequestRegistry>,
        expect_target: Option<&RouteTargetPin>,
        control_kind: ControlRequestKind,
    ) -> Result<TerminalFrame, CallError> {
        let began = Instant::now();
        let _slot = match until_deadline(deadline, self.route_open_slots.acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(CallError::not_sent("consumer closed")),
            Err(_) => {
                return Err(CallError::not_sent(format!(
                    "deadline elapsed waiting for one of {MAX_ROUTE_OPENS_IN_FLIGHT} route.open slots"
                )));
            }
        };
        self.ensure_connected_before(deadline).await?;
        {
            let inner = self.lock_inner();
            if !daemon_version_at_least(&inner.daemon_ver, (0, 39, 0)) {
                return Err(CallError::DaemonTooOld {
                    daemon_ver: inner.daemon_ver.clone(),
                });
            }
        }
        self.describe_route_open_capabilities(deadline, expect_target.is_some(), began)
            .await?;
        let mut request = RequestSend::control(body, deadline);
        request.retain_late_route_open = true;
        request.route_open_reverse_requests = reverse_requests;
        self.send_request_with_slot_and_identity(request, None, None, control_kind, expect_target)
            .await
    }

    /// Make sure the connection's capabilities are known well enough for an open
    /// that began at `began`, asking the daemon if they are not.
    async fn describe_route_open_capabilities(
        self: &Arc<Self>,
        deadline: Option<Instant>,
        pinned: bool,
        began: Instant,
    ) -> Result<(), CallError> {
        let mut lookup = None;
        loop {
            self.ensure_connected_before(deadline).await?;
            let generation = {
                let inner = self.lock_inner();
                if let Some(settled) = inner
                    .route_open_capabilities
                    .and_then(|known| known.settle_open(pinned, began))
                {
                    return settled;
                }
                inner.generation
            };
            if lookup.is_none() {
                let guard = until_deadline(deadline, self.route_description.lock())
                    .await
                    .map_err(|_| CallError::not_sent("deadline waiting for server.describe"))?;
                lookup = Some(guard);
                // The open that held the lock may have settled this one too.
                continue;
            }
            let probe_deadline = Instant::now() + CAPABILITY_PROBE_TIMEOUT;
            let reply = self
                .send_request(RequestSend::control(
                    br#"{"op":"server.describe"}"#.to_vec(),
                    deadline.map_or(probe_deadline, |deadline| deadline.min(probe_deadline)),
                ))
                .await;
            let described = RouteOpenCapabilities::from_description(reply);
            let mut inner = self.lock_inner();
            if inner.generation != generation {
                continue;
            }
            inner.route_open_capabilities = Some(described);
            if !pinned || described.unanswered_since.is_none() {
                return Ok(());
            }
            if inner.writer.is_some() {
                return Err(CallError::not_sent(DAEMON_NOT_DESCRIBED));
            }
            // The connection ended before it could answer. Ask on the next one.
        }
    }
}
