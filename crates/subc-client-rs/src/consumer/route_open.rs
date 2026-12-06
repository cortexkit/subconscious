use super::*;
use subc_control::{
    RouteOpenRequestExt, ROUTE_CLOSE_REASONS_CAPABILITY, ROUTE_OPEN_EXPECT_TARGET_CAPABILITY,
};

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
        self.send_request_with_slot_and_identity(request, None, None, false, expect_target)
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
