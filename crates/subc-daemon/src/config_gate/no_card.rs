//! Why changed settings wait without an approval card: a sentence for a person, and a code
//! that an app can put into its own words.

pub(crate) const TOO_LARGE: &str = "too many changes for the phone card";
pub(crate) const NO_APPROVING_DEVICE: &str = "no approving device to send the card to";
pub(crate) const ON_THIS_COMPUTER: &str = "approve this change in Alfonso on this computer";

pub(crate) fn code(reason: &str) -> Option<&'static str> {
    match reason {
        TOO_LARGE => Some("too_many_changes"),
        NO_APPROVING_DEVICE => Some("no_approving_device"),
        ON_THIS_COMPUTER => Some("only_this_computer"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_every_reason_without_a_card_has_the_recorded_code() {
        let recorded: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../vectors/config-settings-v1/settings-card-not-sent.json"
        ))
        .unwrap();
        let ours: Vec<_> = [NO_APPROVING_DEVICE, ON_THIS_COMPUTER, TOO_LARGE]
            .map(|reason| {
                serde_json::json!({
                    "pending_settings_card_code": code(reason).unwrap(),
                    "pending_settings_card_reason": reason,
                })
            })
            .into();
        assert_eq!(recorded, serde_json::Value::Array(ours));
        assert_eq!(code("a sentence of a later version"), None);
    }
}
