use super::*;
use serde::Deserialize;
use std::sync::Weak;
use subc_control::{
    AppBuildEntry, AppConfirmAction, AppConfirmReply, AppConfirmReplyOutcome, AppConfirmRequest,
    AppLaunchCheck, AppTrustReply, AppTrustRequest, AppTrustedReply, AppTrustedRequest,
    ConnectionDescribeRequest, ConnectionDevBuild,
};

mod trust_keys;

/// How long `app.trust` waits for its answer. The service itself waits up to
/// `OPERATOR_RESPONSE_BUDGET` for the person. The 10 seconds on top let its own
/// answer arrive first, so a question that times out there isn't reported as an
/// unknown outcome here. `ck app trust` waits equally long.
pub(super) const APP_TRUST_TIMEOUT: Duration =
    OPERATOR_RESPONSE_BUDGET.saturating_add(Duration::from_secs(10));

/// Failure to ask the daemon to open an installed operator app.
#[non_exhaustive]
#[derive(Debug)]
pub enum AppOpenError {
    /// A daemon error frame. Codes are open strings so future refusals survive.
    /// The current checks, in order, are `app_open_not_used`,
    /// `app_open_disabled`, `app_unknown`, `app_updating`,
    /// `app_not_installed`, and `app_verification_failed` (see `subc_control::APP_OPEN_ERROR_CODES`).
    /// An already-running app succeeds between the unknown and installed checks.
    Refused { code: String, message: String },
    /// A transport or protocol failure rather than a daemon refusal.
    Call(CallError),
}

impl fmt::Display for AppOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { code, message } => write!(f, "{code}: {message}"),
            Self::Call(err) => err.fmt(f),
        }
    }
}

impl Error for AppOpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Call(err) => Some(err),
            Self::Refused { .. } => None,
        }
    }
}

impl From<CallError> for AppOpenError {
    fn from(err: CallError) -> Self {
        Self::Call(err)
    }
}

/// One connection to the CortexKit service, with what the service said about it.
///
/// Get it from [`SubcConsumer::app_trust_connection`], show the person the build
/// that it names, and give the same value to [`SubcConsumer::app_trust`]. It
/// stays tied to that one connection. After a reconnect, get a new one.
#[derive(Debug, Clone)]
pub struct AppTrustConnection {
    facts: ConnectionFacts,
    offered: bool,
    consumer: Weak<Shared>,
    generation: u64,
}

impl AppTrustConnection {
    /// What the service knows about this connection. If it runs from a
    /// development build that nobody trusted yet, `dev_build()` is
    /// `ConnectionDevBuild::Untrusted` with the code hash to show.
    pub fn facts(&self) -> &ConnectionFacts {
        &self.facts
    }

    /// Whether the service on this connection can trust exactly the build that
    /// the person sees: it lists both the operation `app.trust` and the
    /// capability `app-trust-expected-cdhash/v1`. Don't offer the choice if not.
    pub fn offers_app_trust(&self) -> bool {
        self.offered
    }
}

/// Why [`SubcConsumer::app_trust`] returned no trusted build.
#[non_exhaustive]
#[derive(Debug)]
pub enum AppTrustError {
    /// The service or the person refused. Codes are open strings: show the
    /// message for a code you don't know. `detail` depends on the code, for
    /// example the hash that was found for `build_changed`.
    Refused {
        code: String,
        message: String,
        detail: Option<serde_json::Value>,
    },
    /// The service can't compare the code hash, so nothing was sent. An older
    /// service ignores the hash and would trust whatever build is at the path.
    Unsupported,
    /// `CallError::NotSent` means that the request never left, for example
    /// because its connection is gone. `CallError::OutcomeUnknown` means that it
    /// was sent and no usable answer came, so the build may be trusted or not.
    Call(CallError),
}

impl fmt::Display for AppTrustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { code, message, .. } => write!(f, "{code}: {message}"),
            Self::Unsupported => {
                f.write_str("this CortexKit service can't check a build's code hash")
            }
            Self::Call(err) => err.fmt(f),
        }
    }
}

impl Error for AppTrustError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Call(err) => Some(err),
            Self::Refused { .. } | Self::Unsupported => None,
        }
    }
}

impl From<CallError> for AppTrustError {
    fn from(err: CallError) -> Self {
        Self::Call(err)
    }
}

/// The person's answer to an `app.confirm` request. Proceed only on `Confirmed`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppConfirmOutcome {
    Confirmed,
    Declined {
        reason: String,
        retry_after_ms: Option<u64>,
    },
    Unavailable {
        reason: String,
    },
}

/// The person's answer to an `app.confirm` request for a screen-reader action.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppConfirmScreenReaderOutcome {
    Confirmed {
        /// How long the app may reuse the check in memory. Zero means no reuse.
        window_ms: u64,
    },
    Declined {
        reason: String,
        retry_after_ms: Option<u64>,
    },
    Unavailable {
        reason: String,
    },
}

pub(super) enum ControlRequestKind {
    Ordinary,
    ManagedRouteOpen(Arc<Mutex<Option<PendingKey>>>),
    ActivityRead,
    AppConfirm,
    AppTrust(u64),
    ReviewAnswer(operator_review::ReviewAnswerFence),
    OnGeneration(u64),
}

impl ControlRequestKind {
    pub(super) fn check_connection(&self, generation: u64) -> Result<(), CallError> {
        match self {
            Self::ReviewAnswer(fence) => fence.check(generation),
            Self::OnGeneration(expected) | Self::AppTrust(expected) => {
                super::permission_setup::check_generation(*expected, generation)
            }
            _ => Ok(()),
        }
    }

    pub(super) fn withdraw_on_drop(&self) -> Option<tokio::runtime::Handle> {
        matches!(
            self,
            Self::AppConfirm | Self::AppTrust(_) | Self::ReviewAnswer(_)
        )
        .then(tokio::runtime::Handle::current)
    }
}

impl RequestSend {
    pub(super) fn control(body: Vec<u8>, deadline: impl Into<Option<Instant>>) -> Self {
        Self {
            binary: false,
            expected_handle: None,
            channel: 0,
            epoch: 0,
            body,
            priority: Priority::Interactive,
            admission_class: AdmissionClass::Normal,
            deadline: deadline.into(),
            retain_late_route_open: false,
            route_open_reverse_requests: None,
        }
    }
}

impl SubcConsumer {
    /// Ask the daemon for an advisory check of its operator app's launch
    /// readiness. The daemon requires an owner-local connection for this call.
    /// The check does not launch the app, change trust, or prompt the user. Even
    /// a ready result does not identify or authorize the current connection,
    /// and launch still requires its own checks.
    ///
    /// Returns only the check, not the trusted-build list. `None` means the
    /// daemon omitted the check or returned `unknown_control_op`; other errors
    /// are reported to the caller.
    pub async fn app_launch_check(&self) -> Result<Option<AppLaunchCheck>, CallError> {
        let body = serde_json::to_vec(&AppTrustedRequest::new().with_launch_check())
            .map_err(|err| CallError::not_sent(format!("failed to encode app.trusted: {err}")))?;
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        match self.shared.control_call(body, deadline).await? {
            TerminalFrame::Response { body, .. } => {
                let reply: AppTrustedReply<AppBuildEntry> =
                    serde_json::from_slice(&body).map_err(|err| {
                        CallError::invalid_response(format!("failed to decode app.trusted: {err}"))
                    })?;
                Ok(reply.launch_check)
            }
            TerminalFrame::Error { body, .. } if body.code == "unknown_control_op" => Ok(None),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "app.trusted returned StreamEnd",
            )),
        }
    }

    /// Describe this connection for [`Self::app_trust`]: which build it runs
    /// from, and whether the service can trust exactly that build.
    ///
    /// It asks `connection.describe` and `server.describe` on one connection,
    /// connecting first if there is none. It asks the person nothing and grants
    /// nothing. `None` means that the service is too old for
    /// `connection.describe`. If the connection ends between the two questions,
    /// it fails, and you can call it again.
    pub async fn app_trust_connection(&self) -> Result<Option<AppTrustConnection>, CallError> {
        let body = serde_json::to_vec(&ConnectionDescribeRequest::new()).map_err(|err| {
            CallError::not_sent(format!("failed to encode connection.describe: {err}"))
        })?;
        let deadline = Instant::now() + self.shared.opts.call_timeout;
        self.shared.ensure_connected_for_call(deadline).await?;
        let generation = self.shared.lock_inner().generation;
        let described = self
            .shared
            .exchange_on_generation(body, deadline, generation)
            .await?;
        let Some(facts) = ConnectionFacts::from_terminal(described)? else {
            return Ok(None);
        };
        let offered = self.shared.offers_app_trust(deadline, generation).await?;
        Ok(Some(AppTrustConnection {
            facts,
            offered,
            consumer: Arc::downgrade(&self.shared),
            generation,
        }))
    }

    /// Trust the development build that `connection` runs from, after the person
    /// verified it's them. `path` is the absolute path of its `.app`.
    ///
    /// The request names the code hash that the service reported on
    /// `connection`, so a different build at `path` is refused with
    /// `build_changed`. Call this only for a press of the person who saw that
    /// build. The returned entry is the one that is trusted now. This connection
    /// stays unrecognised: call [`Self::reconnect`] afterwards.
    ///
    /// The request goes over that one connection, at most once. If the
    /// connection is gone, the call fails with `CallError::NotSent` and makes no
    /// new one. It never sends again by itself, also not when the service
    /// answers `module_reloading` ("busy, try again"), because each request can
    /// ask the person anew. If the connection ends after the send, the call fails
    /// with `CallError::OutcomeUnknown`: reconnect and describe the new
    /// connection to see whether the build is trusted.
    ///
    /// It waits up to 300 seconds, independent of `call_timeout`. Dropping the
    /// future withdraws the question.
    pub async fn app_trust(
        &self,
        connection: &AppTrustConnection,
        path: &str,
    ) -> Result<AppBuildEntry, AppTrustError> {
        if !connection.consumer.ptr_eq(&Arc::downgrade(&self.shared)) {
            return Err(CallError::not_sent("the connection belongs to another consumer").into());
        }
        if !connection.offered {
            return Err(AppTrustError::Unsupported);
        }
        let Some(ConnectionDevBuild::Untrusted { cdhash }) = connection.facts.dev_build() else {
            return Err(
                CallError::not_sent("the service named no untrusted build to trust").into(),
            );
        };
        let request = AppTrustRequest::new(path.into()).with_expected_cdhash(cdhash.clone());
        let body = serde_json::to_vec(&request)
            .map_err(|err| CallError::not_sent(format!("failed to encode app.trust: {err}")))?;
        // No `ensure_connected_for_call` here: it would connect anew, and the
        // person saw the hash of the old connection.
        let reply = self
            .shared
            .send_request_with_slot_and_identity(
                RequestSend::control(body, Instant::now() + APP_TRUST_TIMEOUT),
                None,
                None,
                ControlRequestKind::AppTrust(connection.generation),
                None,
            )
            .await?;
        // The service answered, but an unreadable answer doesn't say whether it
        // stored the build. That is an unknown outcome, never "not sent".
        let unreadable = |reason: String| {
            CallError::outcome_unknown(reason, OutcomeUnknownCause::CompletionFailed)
        };
        match reply {
            TerminalFrame::Response { body, .. } => {
                let reply: AppTrustReply<AppBuildEntry> = serde_json::from_slice(&body)
                    .map_err(|err| unreadable(format!("failed to decode app.trust: {err}")))?;
                Ok(reply.entry)
            }
            TerminalFrame::Error { body, .. } => Err(AppTrustError::Refused {
                code: body.code,
                message: body.message,
                detail: body.detail,
            }),
            TerminalFrame::StreamEnd => {
                Err(unreadable("app.trust returned StreamEnd".into()).into())
            }
        }
    }

    /// Ask the daemon to open a known installed app. Starting it grants nothing.
    /// Future success statuses and refusal codes are preserved for the caller.
    ///
    /// This waits up to 295 seconds, independent of `call_timeout`: a new version
    /// that waits is put in place first, and a test build asks a person.
    pub async fn app_open(&self, app: &str) -> Result<subc_control::AppOpenReply, AppOpenError> {
        self.app_open_request(subc_control::AppOpenRequest::new(app))
            .await
    }

    /// Ask Alfonso to display a page after opening. A daemon without
    /// `app-open-show/v1` can open Alfonso but omit `show` from its reply.
    pub async fn app_open_with_show(
        &self,
        app: &str,
        show: subc_control::AppShow,
    ) -> Result<subc_control::AppOpenReply, AppOpenError> {
        self.app_open_request(subc_control::AppOpenRequest::new(app).with_show(show))
            .await
    }

    /// Open an installed app, deferring the open if this process is the copy the
    /// daemon launched and is still running. In that case
    /// [`subc_control::AppOpenReply::opens_after_exit`] identifies the immediate
    /// acknowledgement, not a promise that the next launch succeeds. The daemon
    /// waits at most 20 seconds for this copy to exit.
    ///
    /// An older daemon ignores the request member and answers as for [`Self::app_open`].
    pub async fn app_open_after_exit(
        &self,
        app: &str,
    ) -> Result<subc_control::AppOpenReply, AppOpenError> {
        self.app_open_request(subc_control::AppOpenRequest::new(app).with_after_exit())
            .await
    }

    async fn app_open_request(
        &self,
        request: subc_control::AppOpenRequest,
    ) -> Result<subc_control::AppOpenReply, AppOpenError> {
        let body = serde_json::to_vec(&request)
            .map_err(|err| CallError::not_sent(format!("failed to encode app.open: {err}")))?;
        let deadline = Instant::now() + crate::OPERATOR_CONFIRM_TIMEOUT;
        match self.shared.control_call(body, deadline).await? {
            TerminalFrame::Response { body, .. } => serde_json::from_slice(&body).map_err(|err| {
                CallError::invalid_response(format!("failed to decode app.open: {err}")).into()
            }),
            TerminalFrame::Error { body, .. } => Err(AppOpenError::Refused {
                code: body.code,
                message: body.message,
            }),
            TerminalFrame::StreamEnd => {
                Err(CallError::invalid_response("app.open returned StreamEnd").into())
            }
        }
    }

    /// Ask the person at this computer to confirm an action from trusted Alfonso
    /// Desktop. This waits up to 295 seconds, independent of `call_timeout`.
    /// Use `AppConfirmAction::ApproveForComputer` before each approval signature
    /// for a summary request from another computer, `AppConfirmAction::ApproveReview`
    /// for a full review from another computer, or `AppConfirmAction::ApproveGrant`
    /// before signing a fleet grant or setting. Use `app_confirm_screen_reader`
    /// for actions invoked through the computer's accessibility interface.
    /// Dropping the future or closing the connection withdraws a pending prompt.
    /// An error or any outcome other than `Confirmed` is not approval.
    pub async fn app_confirm(
        &self,
        action: AppConfirmAction,
    ) -> Result<AppConfirmOutcome, CallError> {
        if matches!(action, AppConfirmAction::ScreenReader { .. }) {
            return Err(CallError::not_sent(
                "use app_confirm_screen_reader for screen-reader actions",
            ));
        }
        self.app_confirm_request(action)
            .await
            .map(|(outcome, _)| outcome)
    }

    /// Ask for a local check for a screen-reader action. With `reuse`, the app
    /// asks the person to also allow a short period of screen-reader actions.
    /// This has the same timeout and cancellation behavior as `app_confirm`.
    pub async fn app_confirm_screen_reader(
        &self,
        summary: &str,
        reuse: bool,
    ) -> Result<AppConfirmScreenReaderOutcome, CallError> {
        let (outcome, window_ms) = self
            .app_confirm_request(AppConfirmAction::ScreenReader {
                summary: summary.into(),
                reuse,
            })
            .await?;
        use AppConfirmScreenReaderOutcome as ScreenReader;
        Ok(match outcome {
            AppConfirmOutcome::Confirmed => ScreenReader::Confirmed {
                window_ms: window_ms.ok_or_else(|| {
                    CallError::invalid_response("screen_reader confirmation has no window_ms")
                })?,
            },
            AppConfirmOutcome::Declined {
                reason,
                retry_after_ms,
            } => ScreenReader::Declined {
                reason,
                retry_after_ms,
            },
            AppConfirmOutcome::Unavailable { reason } => ScreenReader::Unavailable { reason },
        })
    }

    async fn app_confirm_request(
        &self,
        action: AppConfirmAction,
    ) -> Result<(AppConfirmOutcome, Option<u64>), CallError> {
        let body = serde_json::to_vec(&AppConfirmRequest::new(action))
            .map_err(|err| CallError::not_sent(format!("failed to encode app.confirm: {err}")))?;
        let deadline = Instant::now() + crate::OPERATOR_CONFIRM_TIMEOUT;
        self.shared.ensure_connected_for_call(deadline).await?;
        match self
            .shared
            .send_request_with_slot_and_identity(
                RequestSend::control(body, deadline),
                None,
                None,
                ControlRequestKind::AppConfirm,
                None,
            )
            .await?
        {
            TerminalFrame::Response { body, .. } => {
                let reply: AppConfirmReply = serde_json::from_slice(&body).map_err(|err| {
                    CallError::invalid_response(format!("failed to decode app.confirm: {err}"))
                })?;
                match reply.outcome {
                    AppConfirmReplyOutcome::Confirmed => {
                        Ok((AppConfirmOutcome::Confirmed, reply.window_ms))
                    }
                    _ => Err(CallError::invalid_response("app.confirm was not confirmed")),
                }
            }
            TerminalFrame::Error { body, .. } => match body.code.as_str() {
                error_codes::OPERATOR_DECLINED | error_codes::OPERATOR_PRESENCE_UNAVAILABLE => {
                    let Some(detail) = body.detail.as_ref() else {
                        return Err(CallError::Module(body));
                    };
                    let Some(reason) = detail["reason"].as_str() else {
                        return Err(CallError::Module(body));
                    };
                    let reason = reason.to_owned();
                    if body.code == error_codes::OPERATOR_DECLINED {
                        Ok((
                            AppConfirmOutcome::Declined {
                                reason,
                                retry_after_ms: detail["retry_after_ms"].as_u64(),
                            },
                            None,
                        ))
                    } else {
                        Ok((AppConfirmOutcome::Unavailable { reason }, None))
                    }
                }
                _ => Err(CallError::Module(body)),
            },
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "app.confirm returned StreamEnd",
            )),
        }
    }
}

impl Shared {
    /// Ask the service on this one connection whether it can trust an app build
    /// by its code hash.
    async fn offers_app_trust(
        self: &Arc<Self>,
        deadline: Instant,
        generation: u64,
    ) -> Result<bool, CallError> {
        // Only the two lists are read, so a newer service can change the rest.
        #[derive(Deserialize)]
        struct Description {
            op: String,
            #[serde(default)]
            subc_ops: Vec<String>,
            #[serde(default)]
            capabilities: Vec<String>,
        }
        let body = br#"{"op":"server.describe"}"#.to_vec();
        match self
            .exchange_on_generation(body, deadline, generation)
            .await?
        {
            TerminalFrame::Response { body, .. } => {
                let described: Description = serde_json::from_slice(&body).map_err(|err| {
                    CallError::invalid_response(format!("failed to decode server.describe: {err}"))
                })?;
                if described.op != "server.describe" {
                    return Err(CallError::invalid_response(
                        "server.describe got the answer to another request",
                    ));
                }
                let lists =
                    |names: &[String], name: &str| names.iter().any(|listed| listed == name);
                Ok(lists(&described.subc_ops, subc_control::ops::APP_TRUST)
                    && lists(
                        &described.capabilities,
                        subc_control::APP_TRUST_EXPECTED_CDHASH_CAPABILITY,
                    ))
            }
            TerminalFrame::Error { body, .. } if body.code == "unknown_control_op" => Ok(false),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "server.describe returned StreamEnd",
            )),
        }
    }

    pub(super) fn withdraw_app_confirm(&self, key: PendingKey, runtime: &tokio::runtime::Handle) {
        let writer = {
            let inner = self.lock_inner();
            if inner.closed || inner.generation != key.generation {
                return;
            }
            inner.writer.clone()
        };
        let Some(writer) = writer else { return };
        let command = WriteCommand {
            frame: Frame::build(
                FrameType::Cancel,
                Flags::new(false, Priority::Interactive, false),
                key.channel,
                key.epoch,
                key.corr,
                Vec::new(),
            )
            .expect("a header-only CANCEL on channel 0 is valid"),
            pending: None,
        };
        // A full writer queue must not turn a withdrawal into a stray prompt.
        // This sender belongs to the original connection even after reconnect.
        if let Err(mpsc::error::TrySendError::Full(command)) = writer.try_send(command) {
            runtime.spawn(async move {
                let _ = writer.send(command).await;
            });
        }
    }
}
