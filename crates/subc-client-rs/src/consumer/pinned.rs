use super::*;

impl SubcConsumer {
    pub(super) fn request_cancellable_inner(
        &self,
        handle: &RouteHandle,
        body: Vec<u8>,
        binary: bool,
        opts: CallOptions,
        retry_route_busy: bool,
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
                retry_route_busy,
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
        retry_route_busy: bool,
    ) -> Result<CallReply, CallError> {
        opts.reject_scope()?;
        let deadline = Instant::now() + opts.timeout;
        let route = self.shared.route_state(*handle)?;
        let permit = route.acquire(false, deadline, cancel.as_ref()).await?;
        let retry_body = retry_route_busy.then(|| body.clone());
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
                terminal => return terminal.into_pinned_reply(route.opted_in),
            }
        }
    }
}

impl TerminalFrame {
    pub(super) fn into_pinned_reply(self, opted_in: bool) -> Result<CallReply, CallError> {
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
            Self::Error { body, flags } => {
                Err(CallError::from_established_route_error(flags, body))
            }
        }
    }
}
