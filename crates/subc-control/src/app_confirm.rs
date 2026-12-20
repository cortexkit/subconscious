//! Standalone channel-0 bodies for asking the person at this computer to
//! confirm an action from trusted Alfonso Desktop.

use serde::{de, Deserialize, Deserializer, Serialize};

/// A daemon-defined action. The daemon owns the corresponding prompt text.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AppConfirmAction {
    /// Delete the person's CortexKit account.
    DeleteAccount,
    /// Approve a request from another computer.
    ApproveForComputer { computer: String, summary: String },
    /// Approve signing a fleet grant or setting.
    ApproveGrant {
        targets: AppConfirmTargets,
        summary: String,
    },
    /// Confirm a screen-reader action in Alfonso Desktop.
    ScreenReader {
        summary: String,
        /// Ask whether the check can also cover subsequent screen-reader actions.
        #[serde(default, skip_serializing_if = "is_false")]
        reuse: bool,
    },
    /// Verify local presence before approving a review from another computer.
    /// Kept last so existing variants keep their discriminants.
    ApproveReview {
        computer: String,
        check_code: String,
    },
}

fn is_false(value: &bool) -> bool {
    !value
}

/// The scope of an approval requested with `AppConfirmAction::ApproveGrant`.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppConfirmTargets {
    ThisComputer,
    EveryComputer,
    /// A fixed list of one to six computer names.
    #[serde(untagged)]
    Names(Vec<String>),
    /// A fixed list of seven to 64 computers whose names are shown in the app.
    #[serde(untagged)]
    Count {
        count: u64,
    },
}

impl<'de> Deserialize<'de> for AppConfirmTargets {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TargetsVisitor;

        impl<'de> de::Visitor<'de> for TargetsVisitor {
            type Value = AppConfirmTargets;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a computer scope, a list of names, or an object with a count")
            }

            fn visit_str<E: de::Error>(self, scope: &str) -> Result<Self::Value, E> {
                match scope {
                    "this_computer" => Ok(AppConfirmTargets::ThisComputer),
                    "every_computer" => Ok(AppConfirmTargets::EveryComputer),
                    _ => Err(E::unknown_variant(
                        scope,
                        &["this_computer", "every_computer"],
                    )),
                }
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                Vec::deserialize(de::value::SeqAccessDeserializer::new(seq))
                    .map(AppConfirmTargets::Names)
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Count {
                    count: u64,
                }

                let Count { count } =
                    Count::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(AppConfirmTargets::Count { count })
            }
        }

        deserializer.deserialize_any(TargetsVisitor)
    }
}

/// Request local interactive presence. Wait up to 290 seconds for the reply.
/// Closing the connection or cancelling this request withdraws its prompt.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfirmRequest {
    op: AppConfirmOp,
    #[serde(flatten)]
    pub action: AppConfirmAction,
}

impl AppConfirmRequest {
    pub fn new(action: AppConfirmAction) -> Self {
        Self {
            op: AppConfirmOp::Confirm,
            action,
        }
    }
}

open_string_enum! {
    /// Only `Confirmed` is affirmative. Treat every other value as not confirmed.
    AppConfirmReplyOutcome {
        Confirmed => "confirmed",
    }
}

/// A normal reply from `app.confirm`. Refusals arrive as daemon-origin errors,
/// not as this body. Proceed only on `Confirmed`; no reply carries a token.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfirmReply {
    op: AppConfirmOp,
    pub outcome: AppConfirmReplyOutcome,
    /// Present only for `screen_reader`; zero means the confirmation is single-use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<u64>,
}

impl AppConfirmReply {
    pub fn confirmed() -> Self {
        Self {
            op: AppConfirmOp::Confirm,
            outcome: AppConfirmReplyOutcome::Confirmed,
            window_ms: None,
        }
    }

    pub fn confirmed_with_window(window_ms: u64) -> Self {
        Self {
            window_ms: Some(window_ms),
            ..Self::confirmed()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum AppConfirmOp {
    #[serde(rename = "app.confirm")]
    Confirm,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_confirm_screen_reader_reuse_defaults_to_false() {
        for (request, reuse) in [
            (
                r#"{"op":"app.confirm","action":"screen_reader","summary":"Send a message"}"#,
                false,
            ),
            (
                r#"{"op":"app.confirm","action":"screen_reader","summary":"Send a message","reuse":false}"#,
                false,
            ),
            (
                r#"{"op":"app.confirm","action":"screen_reader","summary":"Send a message","reuse":true}"#,
                true,
            ),
        ] {
            let request: AppConfirmRequest = serde_json::from_str(request).unwrap();
            assert_eq!(
                request.action,
                AppConfirmAction::ScreenReader {
                    summary: "Send a message".into(),
                    reuse,
                }
            );
        }
    }

    #[test]
    fn app_confirm_reply_distinguishes_zero_window_from_absence() {
        for (reply, wire) in [
            (
                AppConfirmReply::confirmed(),
                r#"{"op":"app.confirm","outcome":"confirmed"}"#,
            ),
            (
                AppConfirmReply::confirmed_with_window(0),
                r#"{"op":"app.confirm","outcome":"confirmed","window_ms":0}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&reply).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<AppConfirmReply>(wire).unwrap(),
                reply
            );
        }
    }
}
