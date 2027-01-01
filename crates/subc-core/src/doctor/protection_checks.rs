//! Settings protection: why it's off, and what waits for the person when it's on.

use serde_json::json;

use crate::setup::settings_protection::{first_two, where_to_turn_on, Standing};

use super::report::{Finding, Layer, Severity};

pub(super) const OFF: &str = "service.settings_protection_off";
pub(super) const WAITING: &str = "service.settings_waiting";
pub(super) const UNREADABLE: &str = "service.approved_settings_unreadable";

/// `None` when there is nothing to say: protection works, the person turned it
/// off, or the service is too old to tell.
pub(super) fn finding(standing: Standing) -> Option<Finding> {
    finding_for(standing, crate::setup::presentation::alfonso_is_installed())
}

fn finding_for(standing: Standing, alfonso: bool) -> Option<Finding> {
    let waiting = match &standing {
        Standing::On { waiting } => Some(*waiting),
        _ => None,
    };
    let (id, severity, summary, remedy, reasons) = match standing {
        Standing::On { waiting: 0 } | Standing::TurnedOff | Standing::Unknown => return None,
        Standing::On { waiting } => (
            WAITING,
            Severity::Warning,
            format!(
                "{} for your approval. Look at {} with ck config plan, which also says how to approve {}. If this computer can't ask you about the whole change, {}.",
                if waiting == 1 {
                    "1 change to CortexKit's settings waits".to_owned()
                } else {
                    format!("{waiting} changes to CortexKit's settings wait")
                },
                if waiting == 1 { "it" } else { "them" },
                if waiting == 1 { "it" } else { "them" },
                subc_control::config::WITHOUT_A_QUESTION_HERE,
            ),
            None,
            Vec::new(),
        ),
        Standing::Unreadable => (
            UNREADABLE,
            Severity::Error,
            subc_control::StoppedReason::store_unreadable().message,
            Some("ck config protect off".to_owned()),
            Vec::new(),
        ),
        Standing::Ready => (
            OFF,
            Severity::Info,
            "Settings protection is off. ck setup turns it on.".into(),
            Some("ck setup".to_owned()),
            Vec::new(),
        ),
        Standing::NotStandard(reasons) => {
            let why = match reasons.as_slice() {
                [] => String::new(),
                reasons => format!(" {}", first_two(reasons)),
            };
            (
                OFF,
                Severity::Info,
                format!(
                    "Settings protection is off.{why} {}",
                    if alfonso {
                        where_to_turn_on(&reasons)
                    } else {
                        "Turn it on with ck config protect on."
                    }
                ),
                None,
                reasons,
            )
        }
        Standing::NobodyToAsk(what_helps) => (
            OFF,
            Severity::Info,
            format!("Settings protection is off for now. {what_helps}"),
            None,
            vec![what_helps],
        ),
    };
    let finding = Finding::new(
        id,
        Layer::Service,
        severity,
        summary,
        json!({"remedy": remedy, "reasons": reasons}),
    );
    Some(match waiting {
        Some(waiting) => finding.with_fact("count", cortexkit_causes::Value::count(waiting)),
        None => finding,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(standing: Standing) -> String {
        finding_for(standing, true).unwrap().summary
    }

    #[test]
    fn doctor_says_why_settings_protection_is_off_and_what_turns_it_on() {
        assert_eq!(
            summary(Standing::NotStandard(vec![
                "First.".into(),
                "Second.".into(),
                "Third.".into()
            ])),
            "Settings protection is off. First. Second. There is 1 more. Turn it on in Alfonso: Settings, Settings protection."
        );
        let proxy = subc_daemon::proxy_setting::UNCONFIRMED;
        assert_eq!(
            summary(Standing::NotStandard(vec![proxy.into()])),
            "Settings protection is off. This computer uses a proxy for CortexKit that nobody has confirmed yet. Turn it on with ck config protect on."
        );
        assert!(
            summary(Standing::NotStandard(vec![proxy.into(), "Second.".into()]))
                .contains("in Alfonso")
        );
        assert!(summary(Standing::Ready).contains("ck setup turns it on"));
        assert!(summary(Standing::NobodyToAsk("Do this.".into())).ends_with("Do this."));
    }

    #[test]
    fn doctor_names_the_terminal_way_to_turn_on_settings_protection() {
        let standing = Standing::NotStandard(vec!["First.".into()]);
        assert_eq!(
            finding_for(standing, false).unwrap().summary,
            "Settings protection is off. First. Turn it on with ck config protect on."
        );
    }

    #[test]
    fn doctor_counts_the_changes_that_wait() {
        assert_eq!(
            summary(Standing::On { waiting: 1 }),
            "1 change to CortexKit's settings waits for your approval. Look at it with ck config plan, which also says how to approve it. If this computer can't ask you about the whole change, make the change on the part's page in Alfonso, approve it on a paired phone, change fewer settings at a time, or take it back with ck config revert."
        );
        assert!(summary(Standing::On { waiting: 3 }).starts_with("3 changes"));
    }

    #[test]
    fn doctor_says_why_no_module_runs() {
        let finding = finding(Standing::Unreadable).unwrap();
        assert_eq!(finding.severity, Severity::Error);
        assert!(finding.summary.contains("so it starts no modules"));
    }

    #[test]
    fn doctor_leaves_a_person_alone_who_turned_it_off() {
        for quiet in [
            Standing::TurnedOff,
            Standing::On { waiting: 0 },
            Standing::Unknown,
        ] {
            assert!(finding(quiet).is_none());
        }
    }
}
