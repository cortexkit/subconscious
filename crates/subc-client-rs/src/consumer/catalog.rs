use super::*;
use subc_control::{CatalogListRequest, CatalogState, CatalogWatchRequest, CatalogWatchResponse};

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

    /// Who offers `capability` on this computer, whether or not it runs now.
    ///
    /// Use this instead of [`Self::resolve_provider`] when "nobody has it here"
    /// leads to another decision than "it is away for a moment", for example to
    /// go on without it. `resolve_provider` answers `CapabilityUnprovided` in
    /// both cases, also in the seconds in which an update restarts the provider.
    ///
    /// Several running providers are an error, as for `resolve_provider`.
    pub async fn find_provider(&self, capability: &str) -> Result<CapabilityProvider, CallError> {
        validate_capability_for_resolution(capability)?;
        let offered = self.catalog_providing(capability).await?;
        if let Some(provider) = running_provider(&offered.modules, capability)? {
            return Ok(provider);
        }
        let away = offering_modules(&offered.modules, capability);
        if !away.is_empty() {
            return Ok(CapabilityProvider::Away(away));
        }
        // The narrowed list leaves out a module whose declaration nobody knows
        // yet, and it could be the one. Only the whole list shows it.
        let all: subc_control::CatalogListReply =
            self.catalog_reply(&CatalogListRequest::all()).await?;
        provider_when_none_is_listed(&all, capability)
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
        let inner = self.control_subscribe(&CatalogWatchRequest::new()).await?;
        Ok(CatalogSubscription {
            inner,
            finished: false,
        })
    }

    /// Open a subscription on channel 0, again only while it wasn't sent.
    pub(super) async fn control_subscribe(
        &self,
        request: &impl serde::Serialize,
    ) -> Result<Subscription, CallError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let body =
            serde_json::to_vec(request).map_err(|err| CallError::not_sent(err.to_string()))?;
        loop {
            self.shared.ensure_connected_for_call(deadline).await?;
            let permit = Arc::new(Semaphore::new(1))
                .acquire_owned()
                .await
                .map_err(|_| CallError::not_sent("subscription permit closed"))?;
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
                Ok(inner) => return Ok(inner),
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

/// The answer of [`SubcConsumer::find_provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CapabilityProvider {
    /// This module offers it and runs. It can still be warming up.
    Running(String),
    /// These installed modules offer it, and none runs now: it restarts, was
    /// stopped or has failed. Waiting can help, for example with
    /// [`SubcConsumer::catalog_watch`].
    Away(Vec<(String, CatalogState)>),
    /// No installed module offers it, or the ones that do are switched off in the settings.
    NotOffered,
    /// The service can't say at the moment: it is still adding or removing
    /// modules, or one that starts now hasn't said yet what it offers. Ask again,
    /// for example after the next event of [`SubcConsumer::catalog_watch`]. Don't
    /// take this for [`Self::NotOffered`]. A module that never said it and has
    /// failed or was stopped doesn't count.
    Unknown,
    /// Nobody who runs offers it, and this older service lists only what runs. It
    /// never says more, so waiting for its answer doesn't help. Until 0.52.37
    /// this was [`Self::Unknown`], too.
    OlderService,
}

/// The modules that offer `capability`, don't run and aren't switched off.
fn offering_modules(modules: &[CatalogEntry], capability: &str) -> Vec<(String, CatalogState)> {
    let mut away = modules
        .iter()
        .filter(|module| module.configured_enabled != Some(false))
        .filter(|module| {
            module
                .capabilities
                .as_ref()
                .is_some_and(|declared| declared.provides.iter().any(|claim| claim == capability))
        })
        .filter_map(|module| Some((module.module_id.clone(), module.state.clone()?)))
        .filter(|(_, state)| *state != CatalogState::Running)
        .collect::<Vec<_>>();
    away.sort_by(|a, b| a.0.cmp(&b.0));
    away
}

fn running_provider(
    modules: &[CatalogEntry],
    capability: &str,
) -> Result<Option<CapabilityProvider>, CallError> {
    let mut running = capability_claimants(modules, capability);
    match running.len() {
        0 => Ok(None),
        1 => Ok(Some(CapabilityProvider::Running(running.remove(0)))),
        _ => Err(CallError::CapabilityAmbiguous {
            capability: capability.to_string(),
            claimants: running,
        }),
    }
}

/// A provider can start after the narrowed lookup, so classify running
/// providers again before deciding whether the capability is offered.
fn provider_when_none_is_listed(
    all: &subc_control::CatalogListReply,
    capability: &str,
) -> Result<CapabilityProvider, CallError> {
    if let Some(provider) = running_provider(&all.modules, capability)? {
        return Ok(provider);
    }
    let away = offering_modules(&all.modules, capability);
    if !away.is_empty() {
        return Ok(CapabilityProvider::Away(away));
    }
    // Only a module that is on its way up can still turn out to offer it. One that
    // failed or stands still would keep the question open for good.
    let undeclared = all.modules.iter().any(|module| {
        matches!(
            module.state,
            Some(CatalogState::Starting | CatalogState::Restarting)
        ) && module.configured_enabled != Some(false)
            && module.capabilities.is_none()
    });
    Ok(match all.catalog_complete {
        None => CapabilityProvider::OlderService,
        Some(true) if !undeclared => CapabilityProvider::NotOffered,
        Some(_) => CapabilityProvider::Unknown,
    })
}

#[cfg(test)]
#[path = "find_provider_tests.rs"]
mod find_provider_tests;
