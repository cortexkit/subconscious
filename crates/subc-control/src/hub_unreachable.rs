//! Why a computer isn't connected to the person's main computer, in a word for
//! programs and a sentence for people. The Message Bus and `ck` both say it, so
//! the sentences are here.

/// Why the main computer, which keeps the shared projects, can't be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HubUnreachableReason {
    /// This computer isn't signed in to the person's CortexKit account.
    SignedOut,
    /// The other computer can't be reached now.
    PeerAway,
}

impl HubUnreachableReason {
    /// Reads the member `reason` of `value`. The set of words is open, and an
    /// older sender leaves the member out. Both read as [`Self::PeerAway`],
    /// whose sentence is true whatever the cause.
    pub fn read(value: Option<&serde_json::Value>) -> Self {
        match value.and_then(|value| value["reason"].as_str()) {
            Some("signed_out") => Self::SignedOut,
            _ => Self::PeerAway,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SignedOut => "signed_out",
            Self::PeerAway => "peer_away",
        }
    }

    /// The sentence for a person. `main_computer` is the name they gave the
    /// main computer, or `None` when the caller doesn't know it.
    pub fn sentence(self, main_computer: Option<&str>) -> String {
        let name = main_computer
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("your main computer");
        let rest = match self {
            Self::SignedOut => "This computer is signed out of CortexKit, so it only reaches computers on the same network. To sign in, run ck account login.",
            Self::PeerAway => {
                "Projects shared with it don't change here until it can be reached again."
            }
        };
        format!("Not connected to {name}. {rest}")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use subc_protocol::session::HEALTH_SUMMARY_MAX_CHARS;

    use super::HubUnreachableReason::{self, PeerAway, SignedOut};

    #[test]
    fn a_missing_or_unknown_word_reads_as_a_computer_that_is_away() {
        for (value, reason) in [
            (json!({"reason": "signed_out"}), SignedOut),
            (json!({"reason": "peer_away"}), PeerAway),
            (json!({"reason": "a_word_from_a_later_version"}), PeerAway),
            (json!({"reason": 7}), PeerAway),
            (json!({}), PeerAway),
            (json!("signed_out"), PeerAway),
        ] {
            assert_eq!(HubUnreachableReason::read(Some(&value)), reason, "{value}");
        }
        assert_eq!(HubUnreachableReason::read(None), PeerAway);
        for reason in [SignedOut, PeerAway] {
            let value = json!({"reason": reason.as_str()});
            assert_eq!(HubUnreachableReason::read(Some(&value)), reason);
        }
    }

    #[test]
    fn each_reason_has_its_sentence_with_the_name_or_without() {
        assert_eq!(
            SignedOut.sentence(Some("Studio")),
            "Not connected to Studio. This computer is signed out of CortexKit, so it only reaches computers on the same network. To sign in, run ck account login."
        );
        assert_eq!(
            PeerAway.sentence(Some("Studio")),
            "Not connected to Studio. Projects shared with it don't change here until it can be reached again."
        );
        for unnamed in [None, Some(" ")] {
            for reason in [SignedOut, PeerAway] {
                let sentence = reason.sentence(unnamed);
                assert!(
                    sentence.starts_with("Not connected to your main computer. "),
                    "{sentence}"
                );
                // The service drops a longer health summary.
                assert!(sentence.chars().count() <= HEALTH_SUMMARY_MAX_CHARS);
            }
        }
    }
}
