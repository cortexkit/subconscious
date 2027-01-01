use super::CkError;
use subc_control::operator_prompt::refusal_sentence_in;
use subc_core::machine::Held;
use subc_protocol::{
    error_codes::{APPROVAL_DECLINED, APPROVAL_SURFACE_UNAVAILABLE, OPERATOR_PRESENCE_UNAVAILABLE},
    ErrorBody,
};

impl CkError {
    pub(super) fn rejected_frame(body: &[u8]) -> Self {
        match serde_json::from_slice::<ErrorBody>(body) {
            Ok(error)
                if error.code == APPROVAL_DECLINED
                    && error
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail["reason"] == "timeout") =>
            {
                Self::ApprovalTimedOut
            }
            Ok(error) if Held::in_refusal(&error).is_some() => Self::Rejected {
                message: Held::in_refusal(&error)
                    .map_or_else(String::new, |held| held.line().into()),
                code: Some(error.code),
            },
            // This computer couldn't ask, and the reason says what to do.
            Ok(error)
                if error.code == APPROVAL_SURFACE_UNAVAILABLE
                    && refusal_sentence_in(error.detail.as_ref()).is_some() =>
            {
                Self::Rejected {
                    message: format!(
                        "Nobody could be asked: {}.",
                        refusal_sentence_in(error.detail.as_ref()).unwrap_or_default()
                    ),
                    code: Some(OPERATOR_PRESENCE_UNAVAILABLE.into()),
                }
            }
            Ok(error) => Self::Rejected {
                message: format!("{} — {}", error.code, subc_core::refusal_text(&error)),
                code: Some(error.code),
            },
            Err(_) => Self::rejected(String::from_utf8_lossy(body).into_owned()),
        }
    }
}
