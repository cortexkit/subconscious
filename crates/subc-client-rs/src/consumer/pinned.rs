use super::*;

pub(super) enum PinnedRequestMode {
    RetryBusy,
    Once,
    OnceWithProgress(ProgressSender),
}

impl SubcConsumer {
    pub(super) fn request_cancellable_inner(
        &self,
        handle: &RouteHandle,
        body: Vec<u8>,
        binary: bool,
        opts: CallOptions,
        mode: PinnedRequestMode,
    ) -> (
        CancelHandle,
        impl Future<Output = Result<CallReply, CallError>> + Send + '_,
    ) {
        let handle = *handle;
        let (cancel, registration) = CancelRegistration::new(Arc::clone(&self.shared));
        let future = async move {
            let guard = registration;
            self.request_inner(
                &handle,
                body,
                binary,
                opts,
                Some(Arc::clone(&guard.state)),
                mode,
            )
            .await
        };
        (cancel, future)
    }

    pub(super) async fn request_inner(
        &self,
        handle: &RouteHandle,
        mut body: Vec<u8>,
        binary: bool,
        opts: CallOptions,
        cancel: Option<Arc<UnaryCancel>>,
        mode: PinnedRequestMode,
    ) -> Result<CallReply, CallError> {
        opts.reject_scope()?;
        let deadline = Instant::now() + opts.timeout;
        let route = self.shared.route_state(*handle)?;
        let trusted = self.shared.trusts_origin_of(handle);
        let permit = route.acquire(false, deadline, cancel.as_ref()).await?;
        let (retry_body, mut progress) = match mode {
            PinnedRequestMode::RetryBusy => (Some(body.clone()), None),
            PinnedRequestMode::Once => (None, None),
            PinnedRequestMode::OnceWithProgress(sender) => (None, Some(sender)),
        };
        let mut busy_delay = Duration::from_millis(25);
        loop {
            let result = self
                .shared
                .send_request_with_slot(
                    RequestSend {
                        binary,
                        expected_handle: Some(*handle),
                        channel: handle.channel,
                        epoch: handle.epoch,
                        body,
                        priority: opts.priority,
                        admission_class: opts.admission_class,
                        deadline: Some(deadline),
                        retain_late_route_open: false,
                        route_open_reverse_requests: None,
                    },
                    cancel.clone(),
                    Some(Arc::clone(&permit)),
                    progress.take(),
                )
                .await;
            match result? {
                TerminalFrame::Error { body: error, flags }
                    if error_codes::is_route_busy_retryable(flags, &error.code, route.opted_in) =>
                {
                    let Some(retry_body) = &retry_body else {
                        return Err(busy_error(&error));
                    };
                    if !self
                        .shared
                        .busy_backoff(deadline, busy_delay, cancel.as_ref())
                        .await
                    {
                        return Err(busy_error(&error));
                    }
                    busy_delay = (busy_delay * 2).min(Duration::from_secs(1));
                    self.shared.validate_current_handle(*handle)?;
                    body = retry_body.clone();
                }
                terminal => return terminal.into_pinned_reply(route.opted_in, trusted),
            }
        }
    }
}

impl Shared {
    /// Whether the service of the connection that `route` belongs to marks its own errors.
    /// Ask before waiting for a reply: after a reconnect this is about another service.
    pub(super) fn trusts_origin_of(&self, route: &RouteHandle) -> bool {
        let inner = self.lock_inner();
        inner.generation == route.connection_token() && inner.daemon_origin_trusted
    }
}

impl TerminalFrame {
    pub(super) fn into_pinned_reply(
        self,
        opted_in: bool,
        daemon_origin_trusted: bool,
    ) -> Result<CallReply, CallError> {
        match self {
            Self::Response { body, flags, .. } => Ok(CallReply {
                body,
                binary: flags.is_binary(),
            }),
            Self::StreamEnd => Ok(CallReply {
                body: Vec::new(),
                binary: false,
            }),
            Self::Error { body, flags }
                if error_codes::is_route_busy_retryable(flags, &body.code, opted_in) =>
            {
                Err(busy_error(&body))
            }
            // The other codes that prove this also end the held route. They stay
            // `RouteDead`, which tells the caller to open a new one.
            Self::Error { body, flags }
                if body.code == error_codes::MODULE_RELOADING
                    && is_daemon_refusal_before_forward(
                        daemon_origin_trusted,
                        flags,
                        &body.code,
                    ) =>
            {
                Err(CallError::daemon_refused_before_forward(body))
            }
            Self::Error { body, flags } => {
                Err(CallError::from_established_route_error(flags, body))
            }
        }
    }
}
