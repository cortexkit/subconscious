//! What a tool call does while CortexKit restarts.
//!
//! The gateway usually outlives such a restart, but its connection to the
//! service doesn't. A call that wasn't sent waits for the next connection and
//! then goes out. It has one minute for that, counted from when it reached the
//! gateway: the search for its tool and further attempts take from the same
//! minute. A call that was sent is never repeated: it ends with its connection,
//! and its error says that it may have run.
//!
//! Once the service is back, its modules come back one after another, and with
//! them their tools. So a tool that isn't listed yet is waited for, too, but
//! only while the service itself says that modules are still missing or starting.
//!
//! A provider that refuses a call over a live connection is another matter. Its
//! refusal starts the longer wait of `call_bound_tool`.

use super::*;
use conversation_routes::RouteUse;
use subc_control::CatalogState;

/// Longest time that a call which wasn't sent waits for the service.
pub(super) const SERVICE_WAIT: Duration = Duration::from_secs(60);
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
        // A catalog from before the restart says nothing about it.
        let Some(catalog) = self
            .catalog_feed
            .latest()
            .filter(|catalog| catalog.version.connection_token == connection.connection_token)
        else {
            return true;
        };
        catalog.complete == Some(false)
            || (began < connection.opened + SERVICE_WAIT && catalog.modules_are_starting())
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
}

/// A tool call and how long it may go on unsent. The time runs from the call's
/// beginning, through everything that comes before it is sent and every attempt
/// that never left this process.
#[derive(Clone)]
pub(super) struct CallContext {
    context: RequestContext<RoleServer>,
    began: time::Instant,
    /// Set anew only when a provider has refused the call over a live
    /// connection: then the time for waiting out that provider counts.
    pub(super) until: time::Instant,
}

impl std::ops::Deref for CallContext {
    type Target = RequestContext<RoleServer>;

    fn deref(&self) -> &Self::Target {
        &self.context
    }
}

impl CallContext {
    fn out_of_time() -> RelayNotSent {
        RelayNotSent::Unavailable {
            waited_a_minute: true,
        }
    }

    /// Waits for `work` until the call is cancelled or its time is over.
    async fn wait_for<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> std::result::Result<T, ErrorData> {
        tokio::select! {
            biased;
            _ = self.ct.cancelled() => Err(tool_call_cancelled_error()),
            done = work => Ok(done),
            () = time::sleep_until(self.until) => Err(relay_error_to_mcp(Self::out_of_time().into())),
        }
    }

    /// Like `wait_for`, but the work goes on when the wait ends early: the session
    /// needs it for its next call, and half of it could leave a route open that
    /// nobody knows.
    async fn wait_for_task<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> std::result::Result<T, ErrorData> {
        self.wait_for(tokio::spawn(work))
            .await?
            .map_err(mcp_internal_error)
    }

    /// Hands the call to the writer. Until this returns the replies, nothing was
    /// sent. A call that waits out its provider (`retrying`) may make its last
    /// attempt when its time is over, so there only the writer's own limit holds.
    pub(super) async fn send(
        &self,
        subc: &SubcClient,
        route: RouteHandle,
        frame: SubcFrame,
        retrying: bool,
    ) -> Result<mpsc::Receiver<SubcReply>> {
        tokio::select! {
            biased;
            _ = self.ct.cancelled() => Err(other_error(tool_call_cancelled_error().message)),
            sent = subc.request_route_frames(route, frame) => sent,
            () = time::sleep_until(self.until), if !retrying => Err(Self::out_of_time().into()),
        }
    }
}

impl SubcMcpServer {
    /// The beginning of a tool call: from here on its time runs.
    pub(super) async fn begin_call(
        &self,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallContext, ErrorData> {
        let began = time::Instant::now();
        let call = CallContext {
            context,
            began,
            until: began + SERVICE_WAIT,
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
    ) -> std::result::Result<Option<ToolBinding>, ErrorData> {
        loop {
            let found = match lookup {
                BindingLookup::Direct(name) => self.state.direct_binding(name),
                BindingLookup::Private(name) => self.state.private_binding(name),
            };
            if found.is_some() || !self.subc.tools_may_be_missing(call.began) {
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
        retrying: bool,
    ) -> std::result::Result<std::result::Result<RouteUse, ConversationRouteRefusal>, ErrorData>
    {
        let (router, binding) = (Arc::clone(&self.conversation), binding.clone());
        let meta = call.meta.clone();
        let route = async move {
            let tool_use_id = claude_code_tool_use_id(&meta);
            router.use_route_for_call(&binding, tool_use_id).await
        };
        // The last attempt of a call that waits out its provider begins when its
        // time is over.
        if retrying {
            return Ok(route.await);
        }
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
            match self.find_binding(lookup, call).await? {
                Some(ToolBinding::Forward(forward)) => binding = forward,
                Some(ToolBinding::AckOnly { .. }) | None => {
                    return Err(relay_error_to_mcp(not_sent.into()));
                }
            }
        }
    }
}
