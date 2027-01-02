//! The shared phrase catalog used by the shipped daemon.

use cortexkit_causes::Phrase;
use sentences::Language;
use subc_daemon::prompt_words::{PromptForm, PromptWords};

#[derive(Debug)]
pub struct Catalog;

/// Render a ck sentence using the operator's locale, falling back while its
/// translation is not yet available in the shared catalog.
pub(crate) fn ck_phrase(phrase: Phrase, english: impl FnOnce() -> String) -> String {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|var| std::env::var(var).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "en".into());
    let locale = locale
        .split(['.', '@'])
        .next()
        .unwrap_or("en")
        .replace('_', "-");
    Catalog
        .language(&locale)
        .and_then(|language| Catalog.render(&phrase, "ck", language, PromptForm::Reason))
        .unwrap_or_else(english)
}

/// What the first cause of `module` that has words of its own says, in English
/// like the rest of `ck`. `None` when the catalog knows none of them: the
/// general sentence of a group says less than the fixed line for the status.
pub fn cause_line(module: &str, causes: &[cortexkit_causes::Cause]) -> Option<String> {
    let asked = cause_words::Asked {
        module,
        changes: false,
        same_again: false,
        on: cause_words::Where::Here,
    };
    let reader = cause_words::Reader {
        language: Language::English,
        names: &(),
    };
    cause_words::tell(causes, &asked, &reader)
        .into_iter()
        .find(|told| told.is_known)
        .map(|told| {
            // `sentences::text` writes a time or a duration as a bare number.
            let now = chrono::Local::now();
            let zone = sentences::EnglishZone {
                offset: *now.offset(),
                now: now.timestamp_millis(),
            };
            sentences::english(&told.says, zone)
        })
}

impl PromptWords for Catalog {
    fn language(&self, locale: &str) -> Option<&'static str> {
        Language::from_tag(locale).map(Language::tag)
    }

    fn render(
        &self,
        phrase: &Phrase,
        owner: &str,
        language: &str,
        form: PromptForm,
    ) -> Option<String> {
        if owner == "subc" && language == "en" {
            if let Some(text) = approver_question(phrase, form) {
                return Some(text);
            }
        }
        let reader = cause_words::Reader {
            language: Language::from_tag(language)?,
            names: &(),
        };
        let sentence = match form {
            PromptForm::Reason => cause_words::system_reason(phrase, owner, &reader),
            PromptForm::Question => cause_words::system_question(phrase, owner, &reader),
        };
        // A module's question is one whole sentence in the list, with the same words on every system.
        let sentence = sentence.or_else(|| {
            cause_words::phrase(phrase, owner, Some(&cause_words::Where::Here), &reader).ok()
        })?;
        Some(sentences::text(&sentence))
    }
}

fn approver_question(phrase: &Phrase, form: PromptForm) -> Option<String> {
    use cortexkit_causes::Value;

    match phrase.code.as_str() {
        "ask_reset_approvers" => Some(match form {
            PromptForm::Reason => "start a new list of approving devices because this computer has a new identity in your account",
            PromptForm::Question => "This computer has a new identity in your account. Start its list of approving devices anew?",
        }.into()),
        "note_approvers_start_anew" => {
            Some("Your devices can't approve here until you allow them again.".into())
        }
        "note_approvers_place_adder" => Some(
            "Whoever adds it with this code can then also approve what this computer asks for.".into(),
        ),
        "ask_approver_device" | "ask_approver_key" => {
            let Value::Quote { text: name, .. } = phrase.values.get("device")? else { return None };
            let Value::String(kind) = phrase.values.get("kind")? else { return None };
            let kind = kind.replace('_', " ");
            let Value::String(fingerprint) = phrase.values.get("fingerprint")? else { return None };
            // macOS puts a full stop of its own after the reason.
            let tail = " If you did not expect this, don’t approve it";
            Some(match form {
                PromptForm::Reason => format!("allow “{name}” ({kind}, {fingerprint}) to approve on this computer.{tail}"),
                PromptForm::Question => format!("Allow “{name}” ({kind}, {fingerprint}) to approve on this computer?{tail}."),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_causes::{CauseList, Value};

    #[test]
    fn cause_line_is_the_first_cause_with_words_of_its_own() {
        let cause = |code: &str| {
            serde_json::from_value::<cortexkit_causes::Cause>(serde_json::json!({
                "code": code, "group": "connection", "module": "plexus", "values": {"for": 3_600_000}
            }))
            .unwrap()
        };
        assert_eq!(
            cause_line("plexus", &[cause("newer_than_this_list"), cause("hub_unreachable")])
                .as_deref(),
            Some("Notices from GitHub haven’t been able to reach this computer for 1 hour. They come later.")
        );
        assert_eq!(cause_line("plexus", &[cause("newer_than_this_list")]), None);
        assert_eq!(cause_line("plexus", &[]), None);
    }

    /// A module's question is one whole sentence, and the window shows it as it stands.
    #[test]
    fn prompt_words_know_a_modules_whole_question() {
        let phrase = Phrase::new("allow_alfonso_to_answer_approvals")
            .with_value("target", Value::name("Example desk"));
        let show = |language, form| Catalog.render(&phrase, "callosum", language, form);
        let english = show("en", PromptForm::Reason).unwrap();
        assert!(
            english.contains("Example desk") && english.contains('?'),
            "{english}"
        );
        assert_eq!(show("en", PromptForm::Question), Some(english.clone()));
        let german = show("de", PromptForm::Question).unwrap();
        assert!(
            german.contains("Example desk") && german != english,
            "{german}"
        );
        assert_eq!(
            Catalog.render(
                &Phrase::new("not_in_the_list"),
                "callosum",
                "en",
                PromptForm::Reason
            ),
            None
        );
    }

    #[test]
    fn prompt_words_english_catalog_has_both_exact_forms_for_each_service_question() {
        // The text before the requester can be different in the two forms.
        let cases = [
            ("ask_add_parts", "add “Usage Limits” to CortexKit.", "Add “Usage Limits” to CortexKit?"),
            ("ask_approve_review", "approve the request from Ada’s laptop. First check that Ada’s laptop shows the same code: ABC-DEF", "Approve the request from Ada’s laptop? First check that Ada’s laptop shows the same code: ABC-DEF"),
            ("ask_approver_device", "allow “Example Phone” (paired computer, 01234567) to approve on this computer. If you did not expect this, don’t approve it", "Allow “Example Phone” (paired computer, 01234567) to approve on this computer? If you did not expect this, don’t approve it."),
            ("ask_approver_key", "allow “Example Phone” (phone, 01234567) to approve on this computer. If you did not expect this, don’t approve it", "Allow “Example Phone” (phone, 01234567) to approve on this computer? If you did not expect this, don’t approve it."),
            ("ask_change_level", "change the safety level from “Open” to “Balanced”. 3 settings change.", "Change the safety level from “Open” to “Balanced”? 3 settings change."),
            ("ask_control_parts", "allow up to 30 min: stop, start and replace parts of CortexKit and apply changed settings.", "Allow up to 30 min: stop, start and replace parts of CortexKit and apply changed settings?"),
            ("ask_delete_account", "delete your CortexKit account. Once the deletion starts, it can’t be undone", "Delete your CortexKit account? Once the deletion starts, it can’t be undone."),
            ("ask_keep_level", "keep the safety level as it is, also after updates. No setting changes now.", "Keep the safety level as it is, also after updates? No setting changes now."),
            ("ask_prepare_update", "prepare an update of the CortexKit service. It’s checked before it starts.", "Prepare an update of the CortexKit service? It’s checked before it starts."),
            ("ask_protection_off", "turn off Settings protection. Any program you run can then change CortexKit’s settings.", "Turn off Settings protection? Any program you run can then change CortexKit’s settings."),
            ("ask_protection_on", "turn on Settings protection. A changed setting then waits for your approval.", "Turn on Settings protection? A changed setting then waits for your approval."),
            ("ask_release_name", "give up the name reserved for Usage Limits, so that another program can use it.", "Give up the name reserved for Usage Limits, so that another program can use it?"),
            ("ask_reload", "restart Usage Limits so that it reads its settings again.", "Restart Usage Limits so that it reads its settings again?"),
            ("ask_remove_parts", "remove “Usage Limits” from CortexKit. The data stays on this computer.", "Remove “Usage Limits” from CortexKit? The data stays on this computer."),
            ("ask_repair_parts", "repair the entries for “Usage Limits” in CortexKit’s settings.", "Repair the entries for “Usage Limits” in CortexKit’s settings?"),
            ("ask_rescan", "apply what the CortexKit service’s settings file says at the moment you confirm.", "Apply what the CortexKit service’s settings file says at the moment you confirm?"),
            ("ask_reset_approvers", "start a new list of approving devices because this computer has a new identity in your account", "This computer has a new identity in your account. Start its list of approving devices anew?"),
            ("ask_restart", "restart Usage Limits.", "Restart Usage Limits?"),
            ("ask_start", "start Usage Limits, which was stopped.", "Start Usage Limits, which was stopped?"),
            ("ask_stop", "stop Usage Limits. It won’t run until somebody starts it.", "Stop Usage Limits? It won’t run until somebody starts it."),
            ("ask_swap", "replace the running copy of Usage Limits with a new one, without a pause.", "Replace the running copy of Usage Limits with a new one, without a pause?"),
            ("ask_update_service", "update the CortexKit service without restarting it.", "Update the CortexKit service without restarting it?"),
            // A whole sentence after a module's question, the same in both forms.
            ("note_approvers_start_anew", "Your devices can't approve here until you allow them again.", "Your devices can't approve here until you allow them again."),
            ("note_approvers_place_adder", "Whoever adds it with this code can then also approve what this computer asks for.", "Whoever adds it with this code can then also approve what this computer asks for."),
        ];
        let list = CauseList::parse(subc_daemon::CAUSES_JSON).unwrap();
        assert_eq!(list.phrases.len(), cases.len());
        for (code, reason, question) in cases {
            let mut phrase = Phrase::new(code).with_module("subc");
            match code {
                "ask_approve_review" => {
                    phrase = phrase
                        .with_value("computer", Value::thing_named("here-1", "Ada’s laptop"))
                        .with_value("code", Value::name("ABC-DEF"));
                }
                "ask_approver_device" => {
                    phrase = phrase
                        .with_value("device", Value::quote("Example Phone"))
                        .with_value("kind", Value::choice("paired_computer"))
                        .with_value("fingerprint", Value::name("01234567"));
                }
                "ask_approver_key" => {
                    phrase = phrase
                        .with_value("device", Value::quote("Example Phone"))
                        .with_value("kind", Value::name("phone"))
                        .with_value("fingerprint", Value::name("01234567"));
                }
                "ask_add_parts" | "ask_remove_parts" | "ask_repair_parts" => {
                    phrase = phrase.with_value("parts", Value::choices(["insula"], 1));
                }
                "ask_change_level" => {
                    phrase = phrase
                        .with_value("from", Value::choice("open"))
                        .with_value("to", Value::choice("balanced"))
                        .with_value("count", Value::count(3));
                }
                "ask_release_name" | "ask_restart" | "ask_reload" | "ask_start" | "ask_stop"
                | "ask_swap" => {
                    phrase =
                        phrase.with_value("module", Value::thing_named("insula", "Usage Limits"));
                }
                _ => {}
            }
            let requesters: &[(&str, &str)] = match code {
                "ask_approve_review"
                | "ask_approver_device"
                | "ask_approver_key"
                | "ask_delete_account"
                | "ask_reset_approvers"
                | "note_approvers_start_anew"
                | "note_approvers_place_adder" => &[("", "")],
                "ask_control_parts" | "ask_protection_off" => &[
                    ("alfonso", "Requested by Alfonso"),
                    ("program", "Requested by the program “/opt/bin/ck”"),
                    ("unknown", "Warning: unknown program"),
                ],
                _ => &[
                    ("alfonso", "Requested by Alfonso"),
                    ("program", "Requested by the program “/opt/bin/ck”"),
                    ("unknown", "Warning: an unknown program wants this"),
                ],
            };
            for &(who, suffix) in requesters {
                let mut phrase = phrase.clone();
                if !who.is_empty() {
                    phrase = phrase.with_value("who", Value::choice(who));
                }
                if who == "program" {
                    phrase = phrase.with_value("program", Value::quote("/opt/bin/ck"));
                }
                list.allows_phrase(&phrase)
                    .unwrap_or_else(|error| panic!("{code}: {error}"));
                let expected_reason = if suffix.is_empty() {
                    reason.to_owned()
                } else {
                    format!("{reason} {suffix}")
                };
                let expected_question = if suffix.is_empty() {
                    question.to_owned()
                } else {
                    format!("{question} {suffix}.")
                };
                assert_eq!(
                    Catalog.render(&phrase, "subc", "en", PromptForm::Reason),
                    Some(expected_reason),
                    "{code} ({who})"
                );
                assert_eq!(
                    Catalog.render(&phrase, "subc", "en", PromptForm::Question),
                    Some(expected_question),
                    "{code} ({who})"
                );
            }
        }
    }
}
