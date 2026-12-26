use super::*;
use subc_control::{CatalogListRequest, CatalogWatchRequest, CatalogWatchResponse};

impl SubcConsumer {
    /// Target authority captured on this live route's open reply. An older
    /// daemon, an incomplete target, or a retired handle provides no target authority.
    /// Catalog entries are discovery facts, not a substitute for this value.
    pub fn route_target(&self, handle: &RouteHandle) -> Option<RouteOpenTarget> {
        let inner = self.shared.lock_inner();
        if inner.writer.is_none()
            || inner.route_epochs.get(&handle.channel) != Some(handle)
            || inner.retired_routes.contains(handle)
        {
            return None;
        }
        inner.route_targets.get(handle).cloned()
    }

    /// Fetch the daemon's module catalog over channel 0.
    /// Transport retries use the consumer's reconnect backoff and call deadline.
    ///
    /// The result doesn't say whether a module that isn't listed is missing for
    /// good. Use [`Self::catalog_snapshot`] when that matters.
    pub async fn catalog_list(&self) -> Result<CatalogList, CallError> {
        let ClientControlResponse::CatalogList {
            generation,
            modules,
            subc_ops,
        } = self.catalog_reply(&CatalogListRequest::all()).await?
        else {
            return Err(CallError::invalid_response(
                "catalog.list returned an unexpected control response",
            ));
        };
        Ok(CatalogList {
            generation,
            modules,
            subc_ops,
        })
    }

    /// Fetch the module catalog together with what it says about modules that
    /// aren't listed, optionally narrowed to one module id.
    ///
    /// For an unlisted module, read
    /// [`catalog_complete`](subc_control::CatalogListReply::catalog_complete):
    /// `Some(true)` means that the module isn't set up on this computer,
    /// `Some(false)` that the daemon is still adding or removing modules, so
    /// ask again after the next [`Self::catalog_watch`] event, and `None` that
    /// an older daemon can't tell. Never treat the last two as "not set up".
    pub async fn catalog_snapshot(
        &self,
        module_id: Option<&str>,
    ) -> Result<subc_control::CatalogListReply, CallError> {
        let request = module_id.map_or_else(CatalogListRequest::all, CatalogListRequest::of_module);
        self.catalog_reply(&request).await
    }

    /// The modules that provide `capability`. An older daemon answers with all
    /// modules, so the caller still has to look at each row.
    pub(super) async fn catalog_providing(
        &self,
        capability: &str,
    ) -> Result<subc_control::CatalogListReply, CallError> {
        self.catalog_reply(&CatalogListRequest::providing(capability))
            .await
    }

    async fn catalog_reply<T: serde::de::DeserializeOwned>(
        &self,
        request: &CatalogListRequest,
    ) -> Result<T, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(request)
            .map_err(|err| CallError::not_sent(format!("failed to encode catalog.list: {err}")))?;

        let mut attempt = 0usize;
        loop {
            attempt = attempt.saturating_add(1);
            match self.shared.control_call(body.clone(), deadline).await {
                Ok(TerminalFrame::Response { body, .. }) => {
                    return serde_json::from_slice(&body).map_err(|err| {
                        CallError::invalid_response(format!(
                            "failed to decode catalog.list response: {err}"
                        ))
                    });
                }
                Ok(TerminalFrame::Error { body, .. }) => return Err(CallError::Module(body)),
                Ok(TerminalFrame::StreamEnd) => {
                    return Err(CallError::invalid_response(
                        "catalog.list returned StreamEnd",
                    ));
                }
                Err(err)
                    if is_retryable_catalog_transport_error(&err) && Instant::now() < deadline =>
                {
                    // Connection-file and discovery failures can complete without
                    // yielding. Pace the outer retry as well as reconnect itself,
                    // so repeated immediate failures cannot monopolize the executor.
                    let delay = self.shared.jittered(
                        self.shared
                            .opts
                            .reconnect_backoff
                            .delay_after_attempt(attempt),
                    );
                    self.shared.sleep_until_retry(deadline, delay).await?;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Follow catalog generations on channel 0. The first response carries the
    /// current generation; later advances may coalesce. Reconnect ends the feed:
    /// open a new watch and refresh the catalog rather than assuming no changes.
    pub async fn catalog_watch(&self) -> Result<CatalogSubscription, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body = serde_json::to_vec(&CatalogWatchRequest::new())
            .map_err(|err| CallError::not_sent(err.to_string()))?;
        loop {
            self.shared.ensure_connected_for_call(deadline).await?;
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .map_err(|_| CallError::not_sent("catalog subscription permit closed"))?;
            match self
                .shared
                .send_subscription(SubscriptionSend {
                    expected_handle: None,
                    channel: 0,
                    epoch: 0,
                    body: body.clone(),
                    priority: Priority::Interactive,
                    admission_class: AdmissionClass::Normal,
                    event_buffer: DEFAULT_SUBSCRIPTION_EVENT_BUFFER,
                    deadline,
                    permit: RoutePermit::legacy(permit),
                })
                .await
            {
                Ok(inner) => {
                    return Ok(CatalogSubscription {
                        inner,
                        finished: false,
                    })
                }
                Err(err) if err.is_not_sent() && Instant::now() < deadline => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

/// A held catalog generation feed. Drop or unsubscribe to cancel it. Queued
/// generations are delivered before a terminal refusal or connection failure.
pub struct CatalogSubscription {
    inner: Subscription,
    finished: bool,
}

impl CatalogSubscription {
    /// Read the next generation, retaining daemon refusal codes in `CallError`.
    /// Once the feed ends, subsequent reads return `Ok(None)`.
    pub async fn next(&mut self) -> Result<Option<CatalogWatchResponse>, CallError> {
        if self.finished {
            return Ok(None);
        }
        if let Some(body) = self.inner.events().recv().await {
            return serde_json::from_slice(&body).map(Some).map_err(|err| {
                self.finished = true;
                let _ = self.inner.unsubscribe();
                CallError::invalid_response(format!("invalid catalog.watch response: {err}"))
            });
        }
        self.finished = true;
        self.inner.closed().await.map(|()| None)
    }

    pub fn unsubscribe(&self) -> Result<(), CallError> {
        self.inner.unsubscribe()
    }
}

pub(super) fn decode_route_open_response(
    body: &[u8],
) -> serde_json::Result<(ClientControlResponse, RouteOpenReplyExt)> {
    let value = serde_json::from_slice(body)?;
    let authority = RouteOpenReplyExt::read_from(&value)?;
    Ok((serde_json::from_value(value)?, authority))
}
