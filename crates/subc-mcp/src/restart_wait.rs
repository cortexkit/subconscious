//! What a tool call does while CortexKit restarts.
//!
//! The gateway usually outlives such a restart, but its connection to the
//! service doesn't. A call that wasn't sent waits for the next connection and
//! then goes out. It has one minute for that, counted from when it reached the
//! shim (or the gateway without a shim): the search and retries take from the same
//! minute. A call that was sent is never repeated: it ends with its connection,
//! and its error says that it may have run.
//!
//! Once the service is back, its modules come back one after another, and with
//! them their tools. So a tool that isn't listed yet is waited for, too, but
//! only while the service itself says that modules are still missing or starting.
//!

use super::*;
use conversation_routes::RouteUse;
use subc_control::CatalogState;

/// Longest time that a call which wasn't sent waits for the service.
pub(super) const SERVICE_WAIT: Duration = Duration::from_secs(60);
/// Internal MCP metadata on the shim-to-gateway hop. A gateway that predates
/// this key ignores it; a shim that predates it sends no value.
pub(super) const SHIM_WAIT_META_KEY: &str = "cortexkit/shim-tool-wait-ms/v1";
/// How often a call looks for a tool whose module is still starting.
const TOOL_LOOK_PAUSE: Duration = Duration::from_millis(250);

macro_rules! try_again_once {
    ($beginning:literal) => {
        concat!(
            $beginning,
            " This tool call was not sent. Try again once later; CortexKit may still be starting. If it still doesn't answer, ask the person using this computer to check it with `ck doctor`."
        )
    };
}
/// The two sentences that the TypeScript client uses as well.
pub(super) const NO_ANSWER_MESSAGE: &str =
    try_again_once!("CortexKit isn't answering on this computer.");
pub(super) const NO_ANSWER_FOR_A_MINUTE_MESSAGE: &str =
    try_again_once!("CortexKit hasn't answered on this computer for a minute.");

/// A request refused before its bytes left this process. `Unavailable` means
/// that no connection to the service replaced the closed one in time.
/// `Transient` also covers stale route handles, which must be discarded before
/// opening new routes on the replacement connection.
#[derive(Debug)]
pub(super) enum RelayNotSent {
    Transient(String),
    /// The module or the gateway closed the route before the request left.
    RouteClosed,
    Unavailable {
        waited_a_minute: bool,
    },
}

impl std::fmt::Display for RelayNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(reason) => write!(f, "subc request not sent: {reason}"),
            Self::RouteClosed => {
                f.write_str("subc request not sent: the route closed before the request was sent")
            }
            Self::Unavailable { waited_a_minute } => f.write_str(if *waited_a_minute {
                NO_ANSWER_FOR_A_MINUTE_MESSAGE
            } else {
                NO_ANSWER_MESSAGE
            }),
        }
    }
}

impl std::error::Error for RelayNotSent {}

/// Tells an attempt that never left this process, which can be made again, from
/// every other failure.
pub(super) fn unsent_attempt<T>(
    error: BoxError,
) -> std::result::Result<std::result::Result<T, RelayNotSent>, ErrorData> {
    match error.downcast::<RelayNotSent>() {
        Ok(not_sent) => Ok(Err(*not_sent)),
        Err(error) => Err(relay_error_to_mcp(error)),
    }
}

impl SubcClient {
    /// The current connection once it is open, waiting up to
    /// `SUBC_RESPONSE_TIMEOUT` for a replacement while it is down.
    pub(super) async fn live_connection(&self) -> Result<Arc<SubcConnection>> {
        time::timeout(SUBC_RESPONSE_TIMEOUT, self.open_connection())
            .await
            .map_err(|_elapsed| {
                RelayNotSent::Unavailable {
                    waited_a_minute: false,
                }
                .into()
            })
    }

    /// Whether a tool that isn't listed may only be missing yet, for a call that
    /// `began` then. That is so while the service hasn't listed all modules, or
    /// hasn't sent its list on this connection. A module that is listed but starts can be an ordinary restart
    /// of that module, so it counts only for calls that began soon after the
    /// service came back.
    fn tools_may_be_missing(&self, began: time::Instant) -> bool {
        let connection = self.connection();
        let Some(catalog) = self.catalog_on_current_connection() else {
            return true;
        };
        catalog.complete == Some(false)
            || (began < connection.opened + SERVICE_WAIT && catalog.modules_are_starting())
    }

    fn catalog_on_current_connection(&self) -> Option<Arc<CatalogSnapshot>> {
        // A catalog from before the restart says nothing about this connection.
        self.catalog_feed
            .latest()
            .filter(|catalog| catalog.version.connection_token == self.connection_token())
    }
}

impl CatalogSnapshot {
    fn modules_are_starting(&self) -> bool {
        self.modules.iter().any(|module| {
            matches!(
                module.state,
                Some(CatalogState::Starting | CatalogState::Restarting)
            )
        })
    }

    /// The owner's old tool may still come back. A restarting module's
    /// installed catalog entry need not have its live list of tools yet.
    pub(super) fn may_restore_tool(&self, owner: &ProviderTool, config: &GatewayConfig) -> bool {
        let Some(module) = self
            .modules
            .iter()
            .find(|module| module.module_id == owner.module_id)
        else {
            return self.complete == Some(false);
        };
        if module.configured_enabled == Some(false)
            || !config.host_tool_allowed(module, &owner.bare_name)
        {
            return false;
        }
        match module.state {
            Some(CatalogState::Disabled | CatalogState::Stopped | CatalogState::Failed) => false,
            Some(CatalogState::Starting | CatalogState::Restarting) => true,
            _ => module.roles.iter().any(|role| {
                matches!(role, ProviderRole::ToolProvider { tools, .. } if tools.iter().any(|tool| tool.name == owner.bare_name))
            }),
        }
    }

    pub(super) fn host_tool_allowed(&self, owner: &ProviderTool, config: &GatewayConfig) -> bool {
        self.modules
            .iter()
            .find(|module| module.module_id == owner.module_id)
            .is_none_or(|module| config.host_tool_allowed(module, &owner.bare_name))
    }
}

/// A tool call and how long it may go on unsent. The time runs from the call's
/// beginning, through everything that comes before it is sent and every attempt
/// that never left this process.
#[derive(Clone)]
pub(super) struct CallContext {
    context: RequestContext<RoleServer>,
    began: time::Instant,
    pub(super) until: time::Instant,
    /// The shim spent the whole minute. Work already ready can still go out,
    /// but the first step that would wait ends the attempt.
    ready_only: bool,
}

impl std::ops::Deref for CallContext {
    type Target = RequestContext<RoleServer>;

    fn deref(&self) -> &Self::Target {
        &self.context
    }
}

impl CallContext {
    pub(super) fn expired_error() -> ErrorData {
        relay_error_to_mcp(
            RelayNotSent::Unavailable {
                waited_a_minute: true,
            }
            .into(),
        )
    }

    async fn deadline(&self) {
        if time::Instant::now() < self.until {
            time::sleep_until(self.until).await;
        }
    }

    /// Waits for `work` until the call is cancelled or its time is over.
    pub(super) async fn wait_for<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> std::result::Result<T, ErrorData> {
        tokio::select! {
            biased;
            _ = self.ct.cancelled() => Err(tool_call_cancelled_error()),
            () = self.deadline(), if !self.ready_only => Err(Self::expired_error()),
            done = work => Ok(done),
            () = std::future::ready(()), if self.ready_only => Err(Self::expired_error()),
        }
    }

    /// Like `wait_for`, but the work goes on when the wait ends early: the session
    /// needs it for its next call, and half of it could leave a route open that
    /// nobody knows.
    pub(super) async fn wait_for_task<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> std::result::Result<T, ErrorData> {
        let mut work = Box::pin(work);
        if self.ready_only {
            // A spawned task needs a scheduling turn even if its work is
            // already ready. Check once here, but leave pending cleanup alive.
            let first = std::future::poll_fn(|cx| std::task::Poll::Ready(work.as_mut().poll(cx)));
            if let std::task::Poll::Ready(done) = self.wait_for(first).await? {
                return Ok(done);
            }
            tokio::spawn(work);
            return Err(Self::expired_error());
        }
        self.wait_for(async { tokio::spawn(work).await })
            .await?
            .map_err(mcp_internal_error)
    }

    /// Hands the call to the writer. Nothing is sent if this wait expires:
    /// admission and returning the reply queue happen in the same poll.
    pub(super) async fn send(
        &self,
        subc: &SubcClient,
        route: RouteHandle,
        frame: SubcFrame,
    ) -> std::result::Result<Result<mpsc::Receiver<SubcReply>>, ErrorData> {
        self.wait_for(subc.request_route_frames(route, frame)).await
    }
}

fn shim_wait(value: Option<&serde_json::Value>) -> Duration {
    value
        .and_then(serde_json::Value::as_u64)
        .map(Duration::from_millis)
        .filter(|left| *left <= SERVICE_WAIT)
        .unwrap_or(SERVICE_WAIT)
}

impl SubcMcpServer {
    /// The beginning of a tool call: from here on its time runs.
    pub(super) async fn begin_call(
        &self,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallContext, ErrorData> {
        let began = time::Instant::now();
        let left = shim_wait(context.meta.get(SHIM_WAIT_META_KEY)).min(self.outage_wait.budget);
        let call = CallContext {
            context,
            began,
            until: began + left,
            ready_only: left.is_zero(),
        };
        self.prepare_call(&call).await?;
        Ok(call)
    }

    /// Gets the session ready for a call: the connection to the service, the
    /// settings and routes that belong to it. Starts over when the connection
    /// ends meanwhile, because the call wasn't sent yet.
    async fn prepare_call(&self, call: &CallContext) -> std::result::Result<(), ErrorData> {
        loop {
            let connection = call.wait_for(self.subc.open_connection()).await?;
            let (server, context) = (self.clone(), call.context.clone());
            let ready = call
                .wait_for_task(async move {
                    server.start_inline_session(&context).await;
                    server.refresh_policy_if_needed(&context.peer).await?;
                    server.reopen_stale_routes_if_needed(&context.peer).await
                })
                .await?;
            if ready.is_ok() || !connection.is_closed() {
                return ready;
            }
        }
    }

    /// The binding a call names, also if its module is only just coming back.
    /// `None` is a tool that doesn't exist. While the service hasn't listed all
    /// modules, that isn't known, so a call that runs out of time then says
    /// that it wasn't sent.
    pub(super) async fn find_binding(
        &self,
        lookup: &BindingLookup,
        call: &CallContext,
        mut pinned: Option<ProviderTool>,
    ) -> std::result::Result<Option<ToolBinding>, ErrorData> {
        loop {
            let (found, displaced) = self.state.bindings_for_call(lookup);
            let catalog = self.subc.catalog_on_current_connection();
            let still_expected = |owner: &ProviderTool| {
                let config = self.state.read_config();
                let config = &config.effective;
                owner.permitted(lookup.name(), config)
                    && (!matches!(
                        (lookup, config.surface_mode),
                        (BindingLookup::Direct(_), SurfaceMode::Search)
                    ) || config.tool_upfront(&owner.module_id, &owner.bare_name))
                    && catalog
                        .as_ref()
                        .is_none_or(|catalog| catalog.may_restore_tool(owner, config))
            };
            let was_known = displaced.is_some();
            // Until the service says otherwise, a name from the old tool list
            // still belongs to its original owner, even if a new provider claims it.
            if pinned.is_none() {
                pinned = displaced.filter(&still_expected);
            }
            if let Some(owner) = pinned.as_ref() {
                if !still_expected(owner) {
                    return Ok(None);
                }
                if matches!(&found, Some(ToolBinding::Forward(binding)) if owner.matches(binding)) {
                    return Ok(found);
                }
            } else if found.is_some() || was_known || !self.subc.tools_may_be_missing(call.began) {
                return Ok(found);
            }
            call.wait_for(time::sleep(TOOL_LOOK_PAUSE)).await?;
        }
    }

    /// The route for one attempt at the call, as `use_route_for_call` finds it.
    pub(super) async fn route_for_attempt(
        &self,
        binding: &ForwardBinding,
        call: &CallContext,
    ) -> std::result::Result<std::result::Result<RouteUse, ConversationRouteRefusal>, ErrorData>
    {
        let (router, binding) = (Arc::clone(&self.conversation), binding.clone());
        let meta = call.meta.clone();
        let until = call.until;
        let route = async move {
            let tool_use_id = claude_code_tool_use_id(&meta);
            router
                .use_route_for_call(&binding, tool_use_id, until)
                .await
        };
        call.wait_for_task(route).await
    }

    /// One attempt at the call, as `send_bound_call` makes it. An attempt that
    /// never left this process, because the connection ended or was replaced
    /// just then, is made again on the next connection while there is time.
    pub(super) async fn send_call(
        &self,
        lookup: &BindingLookup,
        binding: &ForwardBinding,
        arguments: &JsonObject,
        call: &CallContext,
        retrying: bool,
    ) -> std::result::Result<CallAttempt, ErrorData> {
        let mut binding = binding.clone();
        loop {
            let not_sent = match self
                .send_bound_call(&binding, arguments.clone(), call, retrying)
                .await?
            {
                Ok(attempt) => return Ok(attempt),
                Err(not_sent) => not_sent,
            };
            if matches!(not_sent, RelayNotSent::RouteClosed) {
                return Err(relay_error_to_mcp(not_sent.into()));
            }
            tracing::info!(
                "tool call to '{}' goes out on the next connection: {not_sent}",
                binding.module_id
            );
            call.wait_for(time::sleep(SUBC_RECONNECT_BACKOFF_INITIAL))
                .await?;
            self.prepare_call(call).await?;
            match self
                .find_binding(lookup, call, Some(ProviderTool::of(&binding)))
                .await?
            {
                Some(ToolBinding::Forward(forward)) => binding = forward,
                Some(ToolBinding::AckOnly { .. }) | None => {
                    return Err(relay_error_to_mcp(not_sent.into()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_shim_budget_is_optional_and_bounded() {
        assert_eq!(shim_wait(None), SERVICE_WAIT);
        for unknown in [
            json!(-1),
            json!(60_001),
            json!("9000"),
            json!({}),
            json!(null),
        ] {
            assert_eq!(shim_wait(Some(&unknown)), SERVICE_WAIT);
        }
        for ms in [0, 9_000, 60_000] {
            assert_eq!(shim_wait(Some(&json!(ms))), Duration::from_millis(ms));
        }
    }
}
