use super::*;
use subc_control::{
    AppBuildEntry, AppConfirmAction, AppConfirmReply, AppConfirmReplyOutcome, AppConfirmRequest,
    AppLaunchCheck, AppTrustedReply, AppTrustedRequest,
};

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
    ReviewAnswer(operator_review::ReviewAnswerFence),
    OnGeneration(u64),
}

impl ControlRequestKind {
    pub(super) fn check_connection(&self, generation: u64) -> Result<(), CallError> {
        match self {
            Self::ReviewAnswer(fence) => fence.check(generation),
            Self::OnGeneration(expected) => {
                super::permission_setup::check_generation(*expected, generation)
            }
            _ => Ok(()),
        }
    }

    pub(super) fn withdraw_on_drop(&self) -> Option<tokio::runtime::Handle> {
        matches!(self, Self::AppConfirm | Self::ReviewAnswer(_))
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

    /// Ask the daemon to open a known installed app. Starting it grants nothing.
    /// Future success statuses and refusal codes are preserved for the caller.
    pub async fn app_open(&self, app: &str) -> Result<subc_control::AppOpenReply, AppOpenError> {
        let body = serde_json::to_vec(&subc_control::AppOpenRequest::new(app))
            .map_err(|err| CallError::not_sent(format!("failed to encode app.open: {err}")))?;
        let deadline = Instant::now() + self.shared.opts.call_timeout;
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
    /// Desktop. This waits up to 290 seconds, independent of `call_timeout`.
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
