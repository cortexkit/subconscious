//! What a person reads when the service refuses a request.

use subc_control::operator_prompt::{self, NOT_AUTHENTICATED};
use subc_protocol::{error_codes, ErrorBody};

/// The refusal in words, without its code.
pub fn refusal_text(error: &ErrorBody) -> String {
    let reason = error
        .detail
        .as_ref()
        .and_then(|detail| detail["reason"].as_str());
    match error.code.as_str() {
        error_codes::OPERATOR_DECLINED
        | error_codes::OPERATOR_PRESENCE_UNAVAILABLE
        | error_codes::APPROVAL_DECLINED
            if reason == Some("backoff") =>
        {
            nobody_asked(error)
        }
        error_codes::OPERATOR_DECLINED => match reason {
            Some("person") => "declined at the Verify it's you prompt",
            Some(NOT_AUTHENTICATED) => "The password was wrong, or the question was closed.",
            _ => "Nothing was done. Verifying it's you didn't complete.",
        }
        .into(),
        error_codes::OPERATOR_PRESENCE_UNAVAILABLE => match reason {
            Some("timeout") => "Nothing was done. Verifying it's you didn't complete in time.",
            Some("queue_wait") => {
                "refused without asking: waited too long behind other Verify it's you requests"
            }
            Some("queue_full") => {
                "refused without asking: too many Verify it's you requests are waiting"
            }
            Some("module_limit") => "refused without asking: too many pending operator requests",
            other => other
                .and_then(operator_prompt::refusal_sentence)
                .unwrap_or(operator_prompt::NO_PRESENCE_REFUSAL),
        }
        .into(),
        _ => error.message.clone(),
    }
}

fn nobody_asked(error: &ErrorBody) -> String {
    let base = "refused without asking: too many recent declines";
    match error
        .detail
        .as_ref()
        .and_then(|detail| detail["retry_after_ms"].as_u64())
    {
        Some(ms) => format!("{base} · try again in {} s", ms.div_ceil(1000)),
        None => base.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn text(code: &str, detail: Value) -> String {
        refusal_text(&ErrorBody::new(code, "the service's words").with_detail(detail))
    }

    #[test]
    fn a_refusal_without_a_question_says_when_to_try_again() {
        for code in ["operator_declined", "approval_declined"] {
            assert_eq!(
                text(
                    code,
                    json!({"reason": "backoff", "retry_after_ms": 599_001})
                ),
                "refused without asking: too many recent declines · try again in 600 s"
            );
        }
    }

    #[test]
    fn a_wrong_password_is_not_called_a_decline() {
        assert_eq!(
            text("operator_declined", json!({"reason": "not_authenticated"})),
            "The password was wrong, or the question was closed."
        );
        assert_eq!(
            text("approval_declined", json!({"reason": "not_authenticated"})),
            "the service's words"
        );
    }
}
