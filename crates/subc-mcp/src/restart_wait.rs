//! What a tool call does while CortexKit restarts.
//!
//! The gateway usually outlives such a restart, but its connection to the
//! service doesn't. A call that wasn't sent waits for the next connection, for
//! up to a minute from when it finds that there is none, and then goes out. A
//! call that was sent is never repeated: it ends with its connection, and its
//! error says that it may have run.
//!
//! Once the service is back, its modules come back one after another, and with
//! them their tools. So a tool that isn't listed yet is waited for, too, but
//! only while the service itself says that modules are still starting.

use super::*;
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
        self.connection_by(time::Instant::now() + SUBC_RESPONSE_TIMEOUT)
            .await
            .ok_or_else(|| {
                RelayNotSent::Unavailable {
                    waited_a_minute: false,
                }
                .into()
            })
    }

    async fn connection_by(&self, deadline: time::Instant) -> Option<Arc<SubcConnection>> {
        time::timeout_at(deadline, self.open_connection())
            .await
            .ok()
    }

    /// Whether tools may still be missing because modules start: the service
    /// came back less than a minute ago and says that it is not done yet.
    fn modules_are_starting(&self) -> bool {
        let connection = self.connection();
        if connection.opened.elapsed() >= SERVICE_WAIT {
            return false;
        }
        // A catalog from before the restart says nothing about it.
        self.catalog_feed
            .latest()
            .filter(|catalog| catalog.version.connection_token == connection.connection_token)
            .is_none_or(|catalog| catalog.modules_are_starting())
    }
}

impl CatalogSnapshot {
    fn modules_are_starting(&self) -> bool {
        self.complete == Some(false)
            || self.modules.iter().any(|module| {
                matches!(
                    module.state,
                    Some(CatalogState::Starting | CatalogState::Restarting)
                )
            })
    }
}

impl SubcMcpServer {
    /// Gets the session ready for a call: the connection to the service, the
    /// settings and routes that belong to it. Starts over when the connection
    /// ends meanwhile, because the call wasn't sent yet.
    pub(super) async fn prepare_call(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let deadline = time::Instant::now() + SERVICE_WAIT;
        loop {
            let connection = tokio::select! {
                _ = context.ct.cancelled() => return Err(tool_call_cancelled_error()),
                connection = self.subc.connection_by(deadline) => connection,
            };
            let Some(connection) = connection else {
                let error = RelayNotSent::Unavailable {
                    waited_a_minute: true,
                };
                return Err(relay_error_to_mcp(error.into()));
            };
            self.start_inline_session(context).await;
            let mut ready = self.refresh_policy_if_needed(&context.peer).await;
            if ready.is_ok() {
                ready = self.reopen_stale_routes_if_needed(&context.peer).await;
            }
            if ready.is_ok() || !connection.is_closed() {
                return ready;
            }
        }
    }

    /// The binding a call names, also if its module is only just coming back.
    pub(super) async fn find_binding(
        &self,
        lookup: &BindingLookup,
        context: &RequestContext<RoleServer>,
    ) -> Option<ToolBinding> {
        loop {
            let found = match lookup {
                BindingLookup::Direct(name) => self.state.direct_binding(name),
                BindingLookup::Private(name) => self.state.private_binding(name),
            };
            if found.is_some() || context.ct.is_cancelled() || !self.subc.modules_are_starting() {
                return found;
            }
            time::sleep(TOOL_LOOK_PAUSE).await;
        }
    }

    /// One attempt at the call, as `send_bound_call` makes it. An attempt that
    /// never left this process, because the connection ended or was replaced
    /// just then, is made again on the next connection.
    pub(super) async fn send_call(
        &self,
        lookup: &BindingLookup,
        binding: &ForwardBinding,
        arguments: &JsonObject,
        context: &RequestContext<RoleServer>,
        retrying: bool,
    ) -> std::result::Result<CallAttempt, ErrorData> {
        let deadline = time::Instant::now() + SERVICE_WAIT;
        let mut binding = binding.clone();
        loop {
            let not_sent = match self
                .send_bound_call(&binding, arguments.clone(), context, retrying)
                .await?
            {
                Ok(attempt) => return Ok(attempt),
                Err(not_sent) => not_sent,
            };
            if matches!(not_sent, RelayNotSent::RouteClosed) || time::Instant::now() >= deadline {
                return Err(relay_error_to_mcp(not_sent.into()));
            }
            tracing::info!(
                "tool call to '{}' goes out on the next connection: {not_sent}",
                binding.module_id
            );
            time::sleep(SUBC_RECONNECT_BACKOFF_INITIAL).await;
            self.prepare_call(context).await?;
            match self.find_binding(lookup, context).await {
                Some(ToolBinding::Forward(forward)) => binding = forward,
                Some(ToolBinding::AckOnly { .. }) | None => {
                    return Err(relay_error_to_mcp(not_sent.into()));
                }
            }
        }
    }
}
