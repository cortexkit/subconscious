use super::{
    control_error_body_frame, control_error_frame, control_response_body_frame, ControlHandler,
    RouteCtx, RouterError,
};
use crate::{
    daemon_config::ScreenReaderActions,
    operator_apps::COMPILED_APP,
    operator_confirm::{
        review::ReviewPromptRefused, DeclineKey, OperatorOsErrorKind, Outcome, ProviderResult,
        Reason,
    },
    privileged_prompt::Question,
    prompt_words::service_phrase,
};
use cortexkit_causes::Value;
use subc_config::safety_line_forbidden;
use subc_control::{
    operator_prompt::{ACCOUNT_WITHOUT_PASSWORD, NOT_AUTHENTICATED},
    ops, AppConfirmAction, AppConfirmReply, AppConfirmRequest, AppConfirmTargets,
};
use subc_protocol::{error_codes, ErrorBody, Frame};

const MAX_SUMMARY_CHARS: usize = 200;
const SCREEN_READER_WINDOW_MS: u64 = 15 * 60 * 1000;

impl ControlHandler {
    pub(super) async fn handle_app_confirm(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
    ) -> Result<Vec<Frame>, RouterError> {
        let refusal = || {
            control_error_frame(
                &frame,
                error_codes::OPERATOR_CARRIER_REQUIRED,
                "Only a trusted Alfonso Desktop connection can request app confirmation.",
            )
        };
        if !self.has_app_confirm_mark(ctx).await
            || self
                .forwarding
                .module_endpoint_for_connection(ctx.connection_id)
                .map_err(RouterError::Forwarding)?
                .is_some()
        {
            return Ok(vec![refusal()?]);
        }
        let Ok(request) = serde_json::from_slice::<AppConfirmRequest>(&frame.body) else {
            return Ok(vec![invalid_action(&frame)?]);
        };
        let details = self.question_details();
        let (mut text, screen_reader_reuse, words) = match request.action {
            AppConfirmAction::ApproveReview {
                computer,
                check_code,
            } if valid_prompt_value(&computer, 64) && valid_check_code(&check_code) => {
                // The person compares the check code with the one on the other
                // computer, so no setting hides it.
                let text = format!("Approve the review from {computer}. Check code {check_code}.\nRequested by: Alfonso");
                let words = if details {
                    None
                } else {
                    service_phrase("ask_approve_review").map(|phrase| {
                        phrase
                            .with_value("computer", Value::thing_named(&computer, &computer))
                            .with_value("code", Value::name(check_code))
                    })
                };
                // This path neither enters the confirmation queue nor audits the prompt.
                if let Err(reason) = self.approve_paired_review(ctx, text, words).await {
                    return Ok(vec![Outcome::unavailable(reason).frame(&frame)]);
                }
                if !self.has_app_confirm_mark(ctx).await {
                    return Ok(vec![refusal()?]);
                }
                return Ok(vec![control_response_body_frame(
                    &frame,
                    &AppConfirmReply::confirmed(),
                    ops::APP_CONFIRM,
                )?]);
            }
            AppConfirmAction::DeleteAccount => (
                "Delete your CortexKit account.".to_owned(),
                None,
                if details {
                    None
                } else {
                    service_phrase("ask_delete_account")
                },
            ),
            AppConfirmAction::ApproveForComputer { computer, summary }
                if valid_prompt_value(&computer, 64)
                    && valid_prompt_value(&summary, MAX_SUMMARY_CHARS) =>
            {
                (
                    format!("Approve a request from {computer}: {summary}"),
                    None,
                    None,
                )
            }
            AppConfirmAction::ApproveGrant { targets, summary } => {
                match grant_prompt(&targets, &summary) {
                    Ok(text) => (text, None, None),
                    Err(refusal) => return Ok(vec![refusal.frame(&frame)?]),
                }
            }
            AppConfirmAction::ScreenReader { summary, reuse } => {
                if !valid_prompt_text(&summary) {
                    return Ok(vec![invalid_action(&frame)?]);
                }
                if let Err(refusal) = check_summary_length(&summary) {
                    return Ok(vec![refusal.frame(&frame)?]);
                }
                (summary, Some(reuse), None)
            }
            _ => return Ok(vec![invalid_action(&frame)?]),
        };
        let caller = self.resolve_caller(ctx.connection_id).await;
        // A build can be untrusted while caller identity is being resolved.
        if !self.has_app_confirm_mark(ctx).await {
            return Ok(vec![refusal()?]);
        }
        let offer_window = screen_reader_reuse == Some(true) && self.screen_reader_window_allowed();
        if offer_window {
            text.push_str(", and allow screen-reader actions in Alfonso for 15 minutes");
        }
        let outcome = self
            .forwarding
            .operator_confirms()
            .approve_app_confirm(
                ctx,
                &frame,
                Question::from(format!("{text}\nRequested by: Alfonso")).with_words(words),
                caller.description(),
                DeclineKey::for_caller(&caller, ctx.connection_id),
            )
            .await;
        if outcome.code != "confirmed" {
            return Ok(vec![outcome.frame(&frame)]);
        }
        // Nothing tells this request that an app on Linux ended or came under a
        // tracer while the person answered, so look again. Elsewhere a revoked
        // mark closes the connection, and that takes the question back.
        if cfg!(target_os = "linux") && !self.has_app_confirm_mark(ctx).await {
            return Ok(vec![refusal()?]);
        }
        let reply = if screen_reader_reuse.is_some() {
            // Tightening the live setting while the prompt is open cancels the offer.
            let window_ms = if offer_window && self.screen_reader_window_allowed() {
                SCREEN_READER_WINDOW_MS
            } else {
                0
            };
            AppConfirmReply::confirmed_with_window(window_ms)
        } else {
            AppConfirmReply::confirmed()
        };
        Ok(vec![control_response_body_frame(
            &frame,
            &reply,
            ops::APP_CONFIRM,
        )?])
    }

    async fn approve_paired_review(
        &self,
        ctx: &RouteCtx,
        text: String,
        words: Option<cortexkit_causes::Phrase>,
    ) -> Result<(), Reason> {
        let prompt = self
            .forwarding
            .operator_confirms()
            .reserve_review_prompt(ctx.connection_id)
            .map_err(|error| match error {
                ReviewPromptRefused::Busy => Reason::Busy,
                ReviewPromptRefused::ProviderStuck => Reason::ProviderStuck,
            })?;
        // When Alfonso closes or takes the question back, the window goes, too.
        let _asking = prompt.cancel_on_drop();
        match prompt.run_with_words(text, words).await {
            Ok(ProviderResult::Approved) => Ok(()),
            Ok(
                ProviderResult::Declined
                | ProviderResult::LocalAuthenticationError {
                    failure: OperatorOsErrorKind::Declined,
                    ..
                }
                | ProviderResult::ProviderError {
                    reason: NOT_AUTHENTICATED,
                },
            ) => Err(Reason::CheckFailed),
            Ok(
                ProviderResult::NoPresence
                | ProviderResult::LocalAuthenticationError {
                    failure: OperatorOsErrorKind::NoPresence,
                    ..
                },
            ) => Err(Reason::NoPresence),
            Ok(ProviderResult::UnsupportedPlatform) => Err(Reason::UnsupportedPlatform),
            Ok(ProviderResult::ProviderError {
                reason: ACCOUNT_WITHOUT_PASSWORD,
            }) => Err(Reason::AccountWithoutPassword),
            _ => Err(Reason::ProviderError),
        }
    }

    fn screen_reader_window_allowed(&self) -> bool {
        self.config_runtime
            .as_ref()
            .map(|owner| owner.active_screen_reader_actions())
            .unwrap_or_default()
            == ScreenReaderActions::OneCheckPerWindow
    }

    async fn has_app_confirm_mark(&self, ctx: &RouteCtx) -> bool {
        self.operator_app_now(ctx.connection_id)
            .await
            .is_some_and(|mark| COMPILED_APP.id == Some(mark.app.as_str()))
    }
}

fn valid_check_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    bytes.len() == 7
        && bytes[3] == b'-'
        && [bytes[..3].iter(), bytes[4..].iter()]
            .into_iter()
            .flatten()
            .all(|&b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

fn valid_prompt_value(value: &str, max_chars: usize) -> bool {
    valid_prompt_text(value) && value.chars().count() <= max_chars
}

fn valid_prompt_text(value: &str) -> bool {
    !value.is_empty() && value.trim() == value && !value.chars().any(safety_line_forbidden)
}

fn grant_prompt(targets: &AppConfirmTargets, summary: &str) -> Result<String, PromptRefusal> {
    if !valid_prompt_text(summary) {
        return Err(PromptRefusal::Malformed);
    }
    let target_text = match targets {
        AppConfirmTargets::ThisComputer => "this computer".into(),
        AppConfirmTargets::EveryComputer => "every computer".into(),
        AppConfirmTargets::Names(names) => {
            let Some((last, first)) = names.split_last() else {
                return Err(PromptRefusal::Malformed);
            };
            if names.iter().any(|name| !valid_prompt_text(name)) {
                return Err(PromptRefusal::Malformed);
            }
            if names.len() > 6 {
                return Err(PromptRefusal::TooManyTargets);
            }
            if names.iter().any(|name| name.chars().count() > 64) {
                return Err(PromptRefusal::TargetTooLong);
            }
            if first.is_empty() {
                last.clone()
            } else {
                format!("{} and {last}", first.join(", "))
            }
        }
        AppConfirmTargets::Count {
            count: count @ 7..=64,
        } => {
            format!("the {count} computers listed in the app")
        }
        AppConfirmTargets::Count { count: 65.. } => return Err(PromptRefusal::TooManyTargets),
        _ => return Err(PromptRefusal::Malformed),
    };
    check_summary_length(summary)?;
    Ok(format!("Approve on {target_text}: {summary}"))
}

fn check_summary_length(summary: &str) -> Result<(), PromptRefusal> {
    if summary.chars().count() > MAX_SUMMARY_CHARS {
        return Err(PromptRefusal::SummaryTooLong);
    }
    Ok(())
}

enum PromptRefusal {
    Malformed,
    TooManyTargets,
    TargetTooLong,
    SummaryTooLong,
}

impl PromptRefusal {
    fn frame(self, frame: &Frame) -> Result<Frame, RouterError> {
        let (reason, message) = match self {
            Self::Malformed => return invalid_action(frame),
            Self::TooManyTargets => (
                "too_many_targets",
                "Too many computers for app confirmation.",
            ),
            Self::TargetTooLong => ("target_too_long", "A computer name is too long."),
            Self::SummaryTooLong => ("summary_too_long", "The summary is too long."),
        };
        control_error_body_frame(
            frame,
            ErrorBody {
                code: error_codes::INVALID_REQUEST.into(),
                message: message.into(),
                detail: Some(serde_json::json!({"reason": reason})),
            },
        )
    }
}

fn invalid_action(frame: &Frame) -> Result<Frame, RouterError> {
    control_error_frame(
        frame,
        "invalid_control_body",
        "app.confirm requires a supported action.",
    )
}
