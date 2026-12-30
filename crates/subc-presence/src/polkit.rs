//! Per-user polkit policy and request text, also renderable on non-Linux hosts.

#[cfg(any(target_os = "linux", test))]
use std::collections::HashMap;

#[cfg(any(target_os = "linux", test))]
use crate::Outcome;

pub fn action_id(uid: u32) -> String {
    format!("io.cortexkit.subc.elevate.u{uid}")
}

pub fn action_path(uid: u32) -> String {
    format!("/usr/share/polkit-1/actions/{}.policy", action_id(uid))
}

/// Each operator owns only their action; authentication is never retained for
/// another request whose details might describe a different operation.
///
/// `allow_active` covers a person at the computer's own screen.
/// `allow_inactive` and `allow_any` cover everyone else, above all a person who
/// is logged in over SSH. All three ask for the account's own password.
pub fn action_xml(uid: u32) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE policyconfig PUBLIC "-//freedesktop//DTD PolicyKit Policy Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/PolicyKit/1/policyconfig.dtd">
<policyconfig>
  <action id="{}">
    <description>Confirm a CortexKit operation</description>
    <message>Verify it's you to approve a CortexKit request.</message>
    <defaults>
      <allow_any>auth_self</allow_any>
      <allow_inactive>auth_self</allow_inactive>
      <allow_active>auth_self</allow_active>
    </defaults>
    <annotate key="org.freedesktop.policykit.owner">unix-user:{uid}</annotate>
  </action>
</policyconfig>
"#,
        action_id(uid)
    )
}

/// What the rule file of an account allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleState {
    Missing,
    /// The file is there but doesn't ask for the password everywhere. Files
    /// written before 0.2.7 ask only a person at the computer's own screen.
    Outdated,
    Current,
}

/// Read the account's rule file. A file that can't be read counts as outdated,
/// because installing it again is what repairs it.
pub fn rule_state(uid: u32) -> RuleState {
    rule_state_of(
        uid,
        std::fs::read(action_path(uid))
            .map_err(|error| error.kind() == std::io::ErrorKind::NotFound),
    )
}

/// The file's bytes, or whether reading failed because there is no file. Only
/// what the rule allows counts: a later version may word its texts differently
/// without anyone having to type the administrator password again.
fn rule_state_of(uid: u32, file: Result<Vec<u8>, bool>) -> RuleState {
    let Ok(bytes) = file else {
        return match file {
            Err(true) => RuleState::Missing,
            _ => RuleState::Outdated,
        };
    };
    let xml = String::from_utf8_lossy(&bytes);
    let element = |tag: &str| {
        let (_, rest) = xml.split_once(&format!("<{tag}>"))?;
        rest.split_once(&format!("</{tag}>"))
            .map(|(value, _)| value.trim())
    };
    let current = xml.contains(&format!("<action id=\"{}\">", action_id(uid)))
        && ["allow_any", "allow_inactive", "allow_active"]
            .iter()
            .all(|tag| element(tag) == Some("auth_self"));
    if current {
        RuleState::Current
    } else {
        RuleState::Outdated
    }
}

/// The sentence as polkit gets it. Parts of it come from modules, web pages and
/// file names, and a terminal obeys control characters. So they, and characters
/// that show nothing or reorder text, become question marks. A run of blanks
/// becomes one, because enough of them would push the rest onto a line of its
/// own that could look like ours. Only our own callers write line breaks.
/// Variation selectors stay: they choose the look of an emoji.
pub fn shown_text(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        let blank = c.is_whitespace() && !hidden(c);
        if blank && shown.ends_with([' ', '\n']) {
            continue;
        }
        shown.push(match c {
            _ if blank => ' ',
            _ if c != '\n' && hidden(c) => '?',
            _ => c,
        });
    }
    shown
}

/// A window has a button for a no. polkit's agent in a terminal shows only a field for
/// the password, so the question itself has to say what to do.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn terminal_text(shown: &str) -> String {
    format!("{}\nTo say no, press Ctrl-C.", shown.trim_end())
}

fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{115f}' | '\u{1160}' |
            '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' |
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
            '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' |
            '\u{feff}' | '\u{ffa0}' |
            '\u{fff9}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}' |
            '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn details(text: &str) -> HashMap<&str, &str> {
    // polkit 126, polkitbackendinteractiveauthority.c:1990-2064 appends detail
    // values to a separate output buffer while scanning only the template.
    // Expansion is single-pass: $(...) inside the sentence stays literal.
    HashMap::from([
        ("polkit.message", "$(cortexkit.request)"),
        ("cortexkit.request", text),
    ])
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn preflight_outcome(
    authorized: bool,
    challenge: bool,
    rule: RuleState,
) -> Option<Outcome> {
    match (authorized, challenge) {
        // The generated policy's auth_self setting requires fresh authentication
        // as the subject's own user, with no retained grants. This probe did not
        // ask anyone, so an approval is an administrator's policy-rule grant.
        // Root's unconditional polkit grant is rejected before any bus call.
        (true, _) => Some(Outcome::AuthorizedWithoutPrompt),
        (false, true) => None,
        // An old rule refuses everyone away from the computer's own screen.
        // Installing the new one is what helps.
        (false, false) if rule == RuleState::Outdated => Some(Outcome::SetupRequired),
        (false, false) => Some(Outcome::NoPresence),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn outcome(authorized: bool, challenge: bool, dismissed: bool) -> Outcome {
    match (authorized, challenge) {
        _ if dismissed => Outcome::Declined,
        (true, _) => Outcome::Approved,
        (false, true) => Outcome::NoPresence,
        // polkit says it if the person closed the question. Without that, all it
        // knows is that nobody gave the right password.
        (false, false) => Outcome::ProviderErrorWithReason {
            reason: crate::NOT_AUTHENTICATED,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_user_policy_is_owned_and_never_retains_authorization() {
        let xml = action_xml(1234);
        assert!(xml.contains("id=\"io.cortexkit.subc.elevate.u1234\""));
        assert!(xml.contains("key=\"org.freedesktop.policykit.owner\">unix-user:1234<"));
        assert!(xml.contains("<allow_any>auth_self</allow_any>"));
        assert!(xml.contains("<allow_inactive>auth_self</allow_inactive>"));
        assert!(xml.contains("<allow_active>auth_self</allow_active>"));
        assert!(!xml.contains("_keep"));
        assert_ne!(action_path(1234), action_path(1235));
    }

    #[test]
    fn an_old_or_unreadable_rule_file_is_outdated() {
        let current = action_xml(1234);
        let old = current
            .replace("<allow_any>auth_self<", "<allow_any>no<")
            .replace("<allow_inactive>auth_self<", "<allow_inactive>no<");
        assert_ne!(old, current);
        for (file, state) in [
            (Ok(current.clone().into_bytes()), RuleState::Current),
            (
                Ok(current.replace("Confirm a", "Allow a").into_bytes()),
                RuleState::Current,
            ),
            (Ok(old.into_bytes()), RuleState::Outdated),
            // Another account's file doesn't speak for this one, and a rule
            // that keeps an answer must be replaced.
            (Ok(action_xml(1235).into_bytes()), RuleState::Outdated),
            (
                Ok(current.replace("auth_self", "auth_self_keep").into_bytes()),
                RuleState::Outdated,
            ),
            (Err(false), RuleState::Outdated),
            (Err(true), RuleState::Missing),
        ] {
            assert_eq!(rule_state_of(1234, file), state);
        }
    }

    #[test]
    fn request_is_a_literal_detail_not_part_of_the_template() {
        let sentence = "Approve module summary $(x) & <literal> (requested by a local program)";
        let values = details(sentence);
        assert_eq!(values.len(), 2);
        assert_eq!(values["polkit.message"], "$(cortexkit.request)");
        assert_eq!(values["cortexkit.request"], sentence);
    }

    #[test]
    fn a_question_in_a_terminal_says_how_to_say_no() {
        assert_eq!(
            terminal_text("Pair this phone?\nAsked by Alfonso.\n"),
            "Pair this phone?\nAsked by Alfonso.\nTo say no, press Ctrl-C."
        );
    }

    #[test]
    fn foreign_text_cannot_steer_a_terminal_or_forge_a_line() {
        assert_eq!(
            shown_text("pair \u{1b}[2J\u{1b}]0;x\u{7}\r\u{8}phone\u{85}\u{9b}1m"),
            "pair ?[2J?]0;x???phone??1m"
        );
        assert_eq!(
            shown_text("pair\u{2003}  \u{a0}\u{3000} Password:"),
            "pair Password:"
        );
        assert_eq!(shown_text("a\u{2028}b\u{202e}c\u{2800}d"), "a?b?c?d");
        assert_eq!(
            shown_text("one\n  Requested by: it"),
            "one\nRequested by: it"
        );
        assert_eq!(
            shown_text("Pair Ada\u{2019}s \u{1f4f1}?"),
            "Pair Ada\u{2019}s \u{1f4f1}?"
        );
    }

    #[test]
    fn only_an_authorized_result_approves() {
        assert_eq!(outcome(true, false, false), Outcome::Approved);
        assert_eq!(outcome(true, true, false), Outcome::Approved);
        assert_eq!(outcome(false, true, false), Outcome::NoPresence);
    }

    #[test]
    fn a_wrong_password_is_no_decline_and_a_closed_question_is() {
        assert_eq!(
            outcome(false, false, false),
            Outcome::ProviderErrorWithReason {
                reason: "not_authenticated"
            }
        );
        for (authorized, challenge) in [(false, false), (false, true), (true, false)] {
            assert_eq!(outcome(authorized, challenge, true), Outcome::Declined);
        }
    }

    #[test]
    fn policy_denial_without_a_challenge_is_not_a_persons_decline() {
        let preflight = |challenge, rule| preflight_outcome(false, challenge, rule);
        assert_eq!(
            preflight(false, RuleState::Current),
            Some(Outcome::NoPresence)
        );
        assert_eq!(preflight(true, RuleState::Current), None);
        // The old rule still asks at the computer's own screen.
        assert_eq!(preflight(true, RuleState::Outdated), None);
        assert_eq!(
            preflight(false, RuleState::Outdated),
            Some(Outcome::SetupRequired)
        );
    }

    #[test]
    fn preflight_authorization_without_prompt_is_distinct() {
        for challenge in [false, true] {
            assert_eq!(
                preflight_outcome(true, challenge, RuleState::Current),
                Some(Outcome::AuthorizedWithoutPrompt)
            );
        }
    }
}
