use super::*;
use crate::permission_setup::decode;
use crate::{
    PermissionSetupError, PermissionSetupInventoryReply, PermissionSetupInventoryRequest,
    PermissionSetupResolveReply, PermissionSetupResolveRequest, PermissionSetupWatchRequest,
    PermissionSetupWatchSnapshot,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

impl SubcConsumer {
    /// Read the supported permission setup rows for the current target.
    pub async fn setup_inventory(
        &self,
    ) -> Result<PermissionSetupInventoryReply, PermissionSetupError> {
        self.setup_read(
            PermissionSetupInventoryRequest::OP,
            PermissionSetupInventoryRequest::new(),
        )
        .await
    }

    /// Resolve a current inventory row to fresh, verified installation evidence.
    pub async fn setup_resolve(
        &self,
        request: PermissionSetupResolveRequest,
    ) -> Result<PermissionSetupResolveReply, PermissionSetupError> {
        self.setup_read(PermissionSetupResolveRequest::OP, request)
            .await
    }

    /// Open a watch tied to this Desktop connection. Read the initial full
    /// snapshot with [`PermissionSetupSubscription::next`]. After a disconnect,
    /// open a new watch explicitly; the SDK never resumes this one.
    pub async fn setup_watch(&self) -> Result<PermissionSetupSubscription, PermissionSetupError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let generation = self
            .shared
            .setup_generation(PermissionSetupWatchRequest::OP, deadline)
            .await?;
        let permit = Arc::new(Semaphore::new(1))
            .try_acquire_owned()
            .expect("a new subscription semaphore has capacity");
        let inner = self
            .shared
            .send_subscription_kind(
                SubscriptionSend {
                    expected_handle: None,
                    channel: 0,
                    epoch: 0,
                    body: encode(&PermissionSetupWatchRequest::new())?,
                    priority: Priority::Interactive,
                    admission_class: AdmissionClass::Normal,
                    event_buffer: DEFAULT_SUBSCRIPTION_EVENT_BUFFER,
                    deadline,
                    permit: RoutePermit::legacy(permit),
                },
                operator_review::SubscriptionKind::SetupWatch(generation),
            )
            .await
            .map_err(setup_call_error)?;
        Ok(PermissionSetupSubscription {
            inner,
            generation,
            error: None,
        })
    }

    async fn setup_read<T: DeserializeOwned>(
        &self,
        op: &'static str,
        request: impl Serialize,
    ) -> Result<T, PermissionSetupError> {
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        let generation = self.shared.setup_generation(op, deadline).await?;
        let reply = self
            .shared
            .exchange_on_generation(encode(&request)?, deadline, generation)
            .await
            .map_err(setup_call_error)?;
        match reply {
            TerminalFrame::Response { body, .. } => decode(&body),
            TerminalFrame::Error { body, .. } => Err(PermissionSetupError::refused(body)),
            TerminalFrame::StreamEnd => Err(PermissionSetupError::Protocol),
        }
    }
}

/// A held `permission.setup_watch` request. Dropping it cancels only the watch.
pub struct PermissionSetupSubscription {
    inner: Subscription,
    generation: u64,
    error: Option<PermissionSetupError>,
}

impl PermissionSetupSubscription {
    /// Read the next full snapshot, which replaces all previously displayed
    /// requests. An error ends the watch: discard its state, even if it had
    /// previously returned a valid snapshot. A lost watch is not an empty one.
    pub async fn next(&mut self) -> Result<PermissionSetupWatchSnapshot, PermissionSetupError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let body = self.inner.events().recv().await;
        if let Some(body) = body {
            if self
                .inner
                .cancel
                .shared
                .generation_is_current(self.generation)
                && self.inner.ended.borrow().is_none()
            {
                let snapshot = decode(&body);
                if let Err(error) = &snapshot {
                    let _ = self.inner.unsubscribe();
                    self.error = Some(error.clone());
                }
                return snapshot;
            }
        }
        // Discard buffered snapshots from an ended watch. In particular, do
        // not show any requests from a generation that was just replaced.
        let error = match self.inner.closed().await {
            Ok(()) => PermissionSetupError::Protocol,
            Err(error) => setup_call_error(error),
        };
        self.error = Some(error.clone());
        Err(error)
    }

    /// Cancel this watch without withdrawing any pending request.
    pub fn unsubscribe(self) -> Result<(), PermissionSetupError> {
        self.inner.unsubscribe().map_err(setup_call_error)
    }
}

impl fmt::Debug for PermissionSetupSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermissionSetupSubscription")
            .finish_non_exhaustive()
    }
}

impl Shared {
    async fn setup_generation(
        self: &Arc<Self>,
        op: &'static str,
        deadline: Instant,
    ) -> Result<u64, PermissionSetupError> {
        let _lookup = timeout_at(deadline, self.route_description.lock())
            .await
            .map_err(|_| PermissionSetupError::NotSent)?;
        self.ensure_connected_for_call(deadline)
            .await
            .map_err(|_| PermissionSetupError::NotSent)?;
        let (generation, cached) = {
            let inner = self.lock_inner();
            if inner.closed || inner.writer.is_none() {
                return Err(PermissionSetupError::NotSent);
            }
            let cached = inner
                .setup_ops
                .as_ref()
                .filter(|(at, _)| *at == inner.generation)
                .map(|(_, ops)| ops.iter().any(|advertised| advertised == op));
            (inner.generation, cached)
        };
        let advertised = match cached {
            Some(advertised) => advertised,
            None => {
                #[derive(Deserialize)]
                struct Description {
                    op: String,
                    subc_ops: Vec<String>,
                }
                let terminal = self
                    .exchange_on_generation(
                        br#"{"op":"server.describe"}"#.to_vec(),
                        deadline.min(Instant::now() + CAPABILITY_PROBE_TIMEOUT),
                        generation,
                    )
                    .await
                    .map_err(|_| PermissionSetupError::NotSent)?;
                let TerminalFrame::Response { body, .. } = terminal else {
                    return Err(PermissionSetupError::Protocol);
                };
                let description: Description = decode(&body)?;
                if description.op != "server.describe" {
                    return Err(PermissionSetupError::Protocol);
                }
                let advertised = description
                    .subc_ops
                    .iter()
                    .any(|advertised| advertised == op);
                let mut inner = self.lock_inner();
                if inner.closed || inner.generation != generation || inner.writer.is_none() {
                    return Err(PermissionSetupError::NotSent);
                }
                inner.setup_ops = Some((generation, description.subc_ops));
                advertised
            }
        };
        if !advertised {
            return Err(PermissionSetupError::Unsupported);
        }
        #[cfg(test)]
        crate::permission_setup::advertisement_test_hook::run(op);
        Ok(generation)
    }

    /// Send one control request on the connection that `generation` names. If
    /// that connection is gone, nothing is sent and no new one is made.
    pub(super) async fn exchange_on_generation(
        self: &Arc<Self>,
        body: Vec<u8>,
        deadline: Instant,
        generation: u64,
    ) -> Result<TerminalFrame, CallError> {
        self.send_request_with_slot_and_identity(
            RequestSend::control(body, deadline),
            None,
            None,
            ControlRequestKind::OnGeneration(generation),
            None,
        )
        .await
    }
}

pub(super) fn check_generation(expected: u64, actual: u64) -> Result<(), CallError> {
    if expected != actual {
        return Err(CallError::not_sent(
            "the connection this request belongs to is gone",
        ));
    }
    Ok(())
}

fn encode(body: &impl Serialize) -> Result<Vec<u8>, PermissionSetupError> {
    serde_json::to_vec(body).map_err(|_| PermissionSetupError::NotSent)
}

fn setup_call_error(error: CallError) -> PermissionSetupError {
    match error {
        CallError::Module(body) => PermissionSetupError::refused(body),
        CallError::RouteDead(body) => PermissionSetupError::refused(*body),
        CallError::OutcomeUnknown(_) | CallError::SubscriptionBackpressure(_) => {
            PermissionSetupError::OutcomeUnknown
        }
        _ if error.never_forwarded() == Some(true) => PermissionSetupError::NotSent,
        _ => PermissionSetupError::Protocol,
    }
}

#[cfg(test)]
mod tests;
