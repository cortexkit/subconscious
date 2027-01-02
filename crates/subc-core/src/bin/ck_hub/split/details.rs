use serde::Serialize;
use serde_json::Value;

use super::{app_text, app_texts, is_computer_id, part_name, Blocker, Computers};

pub(in super::super) const RECOVERY: &str = "permission_recovery.blocked_modules";

#[derive(Serialize)]
pub(in super::super) struct ComputerDetail<'a> {
    pub(super) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint: Option<&'a str>,
}

impl<'a> ComputerDetail<'a> {
    pub(super) fn identified(name: &str, fingerprint: &'a str) -> Option<Self> {
        is_computer_id(fingerprint).then(|| Self {
            name: app_text(name),
            fingerprint: Some(fingerprint),
        })
    }
}

#[derive(Debug, Serialize)]
pub(in super::super) struct Part {
    id: String,
    pub(super) name: String,
}

pub(super) fn parts(modules: &Value) -> Vec<Part> {
    app_texts(modules)
        .map(|id| Part {
            name: part_name(&id).to_owned(),
            id,
        })
        .collect()
}

#[derive(Serialize)]
pub(in super::super) struct Detail<'a> {
    kind: String,
    sentence: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    computers: Vec<ComputerDetail<'a>>,
    #[serde(skip_serializing_if = "<[Part]>::is_empty")]
    modules: &'a [Part],
}

impl<'a> Detail<'a> {
    pub(super) fn blocker(blocker: &Blocker, sentence: &str, roster: &'a Computers) -> Self {
        let computers = match blocker.kind.as_str() {
            "computers_too_old" => app_texts(&blocker.computers)
                .map(|name| ComputerDetail {
                    name,
                    fingerprint: None,
                })
                .collect(),
            "member_removed_reopened" => blocker
                .removed_box_id
                .as_deref()
                .and_then(|id| {
                    let computer = roster.find(id)?;
                    ComputerDetail::identified(&roster.name(id), &computer.fingerprint)
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        Self {
            kind: app_text(&blocker.kind),
            sentence: app_text(sentence),
            computers,
            modules: &[],
        }
    }

    pub(super) fn blocked_parts(kind: &str, sentence: &str, modules: &'a [Part]) -> Self {
        Self {
            kind: kind.to_owned(),
            sentence: sentence.to_owned(),
            computers: Vec::new(),
            modules,
        }
    }
}

pub(in super::super) fn parts_sentence(parts: &[Part]) -> String {
    let names = parts
        .iter()
        .map(|part| part.name.clone())
        .collect::<Vec<_>>();
    format!("Not synced yet: {}.", super::parts_not_paused(&names))
}

pub(in super::super) fn refusal(kind: &str, sentence: &str, parts: &[Part]) -> Value {
    serde_json::json!([Detail::blocked_parts(kind, sentence, parts)])
}
