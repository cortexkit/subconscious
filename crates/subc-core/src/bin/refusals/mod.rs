use super::CkError;
use subc_core::machine::Held;
use subc_protocol::{error_codes::APPROVAL_DECLINED, ErrorBody};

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
            Ok(error) => Self::Rejected {
                message: format!("{} — {}", error.code, subc_core::refusal_text(&error)),
                code: Some(error.code),
            },
            Err(_) => Self::rejected(String::from_utf8_lossy(body).into_owned()),
        }
    }
}
