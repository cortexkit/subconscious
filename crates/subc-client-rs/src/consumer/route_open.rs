use super::*;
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
    /// with [`NotSentCause::RouteTargetPinUnsupported`].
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
        .with_expect_target(pin);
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

#[derive(Clone, Copy, Default)]
pub(super) struct RouteOpenCapabilities {
    close_reasons: bool,
    expect_target: bool,
}

impl RouteOpenCapabilities {
    fn from_description(reply: Result<TerminalFrame, CallError>) -> Self {
        // A refused, malformed or unanswered description does not prove support.
        let Ok(TerminalFrame::Response { body, .. }) = reply else {
            return Self::default();
        };
        let Ok(ClientControlResponse::ServerDescribe { capabilities, .. }) =
            serde_json::from_slice::<ClientControlResponse>(&body)
        else {
            return Self::default();
        };
        Self {
            close_reasons: capabilities
                .iter()
                .any(|cap| cap == ROUTE_CLOSE_REASONS_CAPABILITY),
            expect_target: capabilities
                .iter()
                .any(|cap| cap == ROUTE_OPEN_EXPECT_TARGET_CAPABILITY),
        }
    }

    /// Augment the open only using the capabilities of its writer's connection.
    pub(super) fn write_extensions(
        self,
        body: &mut serde_json::Value,
        expect_target: Option<&RouteTargetPin>,
    ) -> Result<(), CallError> {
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

impl Shared {
    /// One route.open exchange, paced by [`MAX_ROUTE_OPENS_IN_FLIGHT`]. The
    /// wait for a free slot ends at `deadline` like the exchange itself.
    pub(super) async fn paced_route_open(
        self: &Arc<Self>,
        body: Vec<u8>,
        deadline: Instant,
        reverse_requests: Option<ReverseRequestRegistry>,
        expect_target: Option<&RouteTargetPin>,
    ) -> Result<TerminalFrame, CallError> {
        let _slot = match timeout_at(deadline, self.route_open_slots.acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(CallError::not_sent("consumer closed")),
            Err(_) => {
                return Err(CallError::not_sent(format!(
                    "deadline elapsed waiting for one of {MAX_ROUTE_OPENS_IN_FLIGHT} route.open slots"
                )));
            }
        };
        self.ensure_connected_for_call(deadline).await?;
        {
            let inner = self.lock_inner();
            if !daemon_version_at_least(&inner.daemon_ver, (0, 39, 0)) {
                return Err(CallError::DaemonTooOld {
                    daemon_ver: inner.daemon_ver.clone(),
                });
            }
        }
        self.describe_route_open_capabilities(deadline).await?;
        let mut request = RequestSend::control(body, deadline);
        request.retain_late_route_open = true;
        request.route_open_reverse_requests = reverse_requests;
        self.send_request_with_slot_and_identity(
            request,
            None,
            None,
            ControlRequestKind::Ordinary,
            expect_target,
        )
        .await
    }

    async fn describe_route_open_capabilities(
        self: &Arc<Self>,
        deadline: Instant,
    ) -> Result<(), CallError> {
        let _lookup = timeout_at(deadline, self.route_description.lock())
            .await
            .map_err(|_| CallError::not_sent("deadline waiting for server.describe"))?;
        loop {
            self.ensure_connected_for_call(deadline).await?;
            let generation = {
                let inner = self.lock_inner();
                if inner.route_open_capabilities.is_some() {
                    return Ok(());
                }
                inner.generation
            };
            let reply = self
                .send_request(RequestSend::control(
                    br#"{"op":"server.describe"}"#.to_vec(),
                    deadline.min(Instant::now() + CAPABILITY_PROBE_TIMEOUT),
                ))
                .await;
            let supported = RouteOpenCapabilities::from_description(reply);
            let mut inner = self.lock_inner();
            if inner.generation == generation {
                inner.route_open_capabilities = Some(supported);
                return Ok(());
            }
        }
    }
}
