use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{json, Value};

use super::{app_text, Blocker, Choices, ComputerDetail, Preview, Recovery};

pub(super) const MOVED_FILES: &str = "Your files and folders on this computer stay untouched.";
pub(super) const EARLIER: &str = "an earlier state of this computer";

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cause {
    HubLogGap,
    ListsParted,
    #[serde(other)]
    Other,
}

impl Cause {
    fn code(self) -> &'static str {
        match self {
            Self::HubLogGap => "hub_log_gap",
            Self::ListsParted => "lists_parted",
            Self::Other => "unknown",
        }
    }

    pub(super) fn sentence(self, earlier: bool) -> &'static str {
        if earlier {
            return match self {
                Self::HubLogGap => "This computer lost its last changes, probably in a power cut.",
                Self::ListsParted => "This computer is out of sync with an earlier state of this computer, because both were changed separately.",
                Self::Other => "This computer is out of sync with an earlier state of this computer. Look at the differences before syncing.",
            };
        }
        match self {
            Self::HubLogGap => "Your main computer lost its last changes, probably in a power cut.",
            Self::ListsParted => {
                "This computer is out of sync with your main computer, because both were changed separately."
            }
            Self::Other => "This computer is out of sync with your main computer. Look at the differences before syncing.",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Category {
    OwnChange,
    OwnDestructive,
    OtherComputerChange,
    #[default]
    #[serde(other)]
    Review,
}

#[derive(Deserialize)]
pub(super) struct Subject {
    kind: String,
    pub(super) name: Option<String>,
}

impl Subject {
    pub(super) fn kind(&self) -> &str {
        match self.kind.as_str() {
            "project" => "Project",
            "fonso" => "Fonso",
            "computer" => "Computer",
            _ => "Item",
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Item {
    pub(super) entry_id: String,
    pub(super) subject: Subject,
    pub(super) action: String,
    op: String,
    writer: Option<String>,
    writer_name: Option<String>,
    pub(super) renamed_to: Option<String>,
    #[serde(default)]
    pub(super) category: Category,
    #[serde(default)]
    choices: Vec<String>,
    default_action: Option<String>,
    #[serde(skip)]
    raw: Value,
}

impl Item {
    pub(super) fn writer(&self, origin: &str) -> Option<&str> {
        self.writer_name
            .as_deref()
            .filter(|_| self.writer.as_deref() != Some(origin))
    }

    pub(super) fn required(&self) -> bool {
        matches!(self.category, Category::OwnDestructive | Category::Review)
            || (self.category == Category::OwnChange && self.default().is_none())
    }

    pub(super) fn interactive(&self) -> bool {
        self.category != Category::OtherComputerChange
    }

    pub(super) fn choices(&self) -> impl Iterator<Item = &str> {
        self.choices
            .iter()
            .map(|choice| ui_choice(choice).unwrap_or(choice))
    }

    pub(super) fn selection(&self, choice: &str) -> Option<&str> {
        self.interactive().then_some(())?;
        self.choices
            .iter()
            .find_map(|wire| (ui_choice(wire) == Some(choice)).then_some(wire.as_str()))
    }

    fn default(&self) -> Option<&str> {
        match self.category {
            Category::OwnChange => self
                .default_action
                .as_deref()
                .and_then(ui_choice)
                .filter(|choice| self.selection(choice).is_some()),
            Category::OtherComputerChange => Some("leave"),
            Category::OwnDestructive | Category::Review => None,
        }
    }

    pub(super) fn destructive_question(&self, subject: &str) -> String {
        match self.op.as_str() {
            "agent.dispose" => format!(
                "Retire {subject} on all your computers? Its chats are deleted for good. [yes/no]"
            ),
            "agent.merge" => format!(
                "Merge {subject} on all your computers? Its chats are deleted for good. [yes/no]"
            ),
            _ => format!("Remove {subject} on all your computers? [yes/no]"),
        }
    }

    fn event(&self, origin: &str, include_default: bool, earlier: bool) -> Value {
        let from = self.writer(origin).or(earlier.then_some(EARLIER));
        let mut row = json!({
            "item": self.entry_id,
            "kind": app_text(&self.subject.kind),
            "name": self.subject.name.as_deref().map(app_text),
            "action": app_text(&self.action),
            "from": from.map(app_text),
            "renamed_to": self.renamed_to.as_deref().map(app_text),
            "choices": self.choices().collect::<Vec<_>>(),
        });
        if include_default {
            row["default"] = json!(self.default());
        }
        if let Some(computer) = from
            .and(self.writer_name.as_deref())
            .zip(self.writer.as_deref())
            .and_then(|(name, fingerprint)| ComputerDetail::identified(name, fingerprint))
        {
            row["from_computer"] = json!(computer);
        }
        row
    }
}

fn ui_choice(wire: &str) -> Option<&'static str> {
    match wire {
        "carry" => Some("keep"),
        "drop" | "leave_untouched" => Some("leave"),
        "apply_again" => Some("apply_again"),
        _ => None,
    }
}

#[derive(Deserialize)]
pub(super) struct Added {
    #[serde(deserialize_with = "items")]
    pub(super) items: Vec<Item>,
    pub(super) more: usize,
}

/// What the service found out about the two lists. Its `automatic` rows settle
/// themselves, so they are deliberately not read here: nobody has to look at
/// them or decide anything about them, and they never hold up a join.
#[derive(Deserialize)]
pub(in super::super) struct Report {
    pub(super) cause: Cause,
    pub(super) report_digest: String,
    pub(super) incident_id: String,
    pub(super) origin: String,
    pub(super) blockers: Vec<Blocker>,
    #[serde(deserialize_with = "items")]
    pub(super) items: Vec<Item>,
    pub(super) hub_added: Added,
    pub(super) permission_recovery: Option<Recovery>,
    pub(super) permission_witnesses_note: Option<String>,
}

fn items<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<Item>, D::Error> {
    let rows = Vec::<Value>::deserialize(input)?;
    let mut ids = BTreeSet::new();
    rows.into_iter()
        .map(|raw| {
            let mut item: Item =
                serde_json::from_value(raw.clone()).map_err(serde::de::Error::custom)?;
            if !ids.insert(item.entry_id.clone()) {
                return Err(serde::de::Error::custom("a repeated split report item"));
            }
            item.raw = raw;
            Ok(item)
        })
        .collect()
}

fn unchanged(item: &Item, previous: &[Item]) -> bool {
    previous
        .iter()
        .any(|old| old.entry_id == item.entry_id && old.raw == item.raw)
}

impl Report {
    pub(super) fn retain_choices(&self, previous: &Report, choices: &mut Choices) {
        choices.retain(|id, _| {
            self.items
                .iter()
                .any(|item| item.entry_id == *id && unchanged(item, &previous.items))
        });
    }

    pub(super) fn visible<'a>(
        &'a self,
        previous: Option<&'a Report>,
        category: Category,
    ) -> impl Iterator<Item = &'a Item> {
        let previous = previous.map(|report| report.items.as_slice());
        self.items.iter().filter(move |item| {
            item.category == category && previous.is_none_or(|old| !unchanged(item, old))
        })
    }

    pub(super) fn added<'a>(
        &'a self,
        previous: Option<&'a Report>,
    ) -> impl Iterator<Item = &'a Item> {
        let previous = previous.map(|report| report.hub_added.items.as_slice());
        self.hub_added
            .items
            .iter()
            .filter(move |item| previous.is_none_or(|old| !unchanged(item, old)))
    }

    pub(super) fn added_more(&self, previous: Option<&Report>) -> usize {
        if previous.is_some_and(|old| old.hub_added.more == self.hub_added.more) {
            0
        } else {
            self.hub_added.more
        }
    }

    pub(super) fn event(&self, view: Preview<'_>) -> Value {
        let Preview {
            previous,
            blockers,
            blocker_details,
            offline,
            earlier,
            ..
        } = view;
        let group = |category| {
            self.visible(previous, category)
                .map(|row| row.event(&self.origin, category != Category::Review, false))
                .collect::<Vec<_>>()
        };
        let withdrawn = previous.map(|old| {
            let current: BTreeSet<_> = self
                .items
                .iter()
                .chain(&self.hub_added.items)
                .map(|row| row.entry_id.as_str())
                .collect();
            old.items
                .iter()
                .chain(&old.hub_added.items)
                .map(|row| row.entry_id.as_str())
                .filter(|id| !current.contains(id))
                .collect::<Vec<_>>()
        });
        json!({
            "cause": self.cause.code(),
            "text": if previous.is_some() { super::CHANGED } else { self.cause.sentence(earlier) },
            "blockers": blockers.iter().map(|text| app_text(text)).collect::<Vec<_>>(),
            "blocker_details": blocker_details,
            "keep": group(Category::OwnChange),
            "removals": group(Category::OwnDestructive),
            "not_kept": group(Category::OtherComputerChange),
            "review": group(Category::Review),
            "added": self.added(previous).map(|row| row.event(&self.origin, true, earlier)).collect::<Vec<_>>(),
            "added_more": self.added_more(previous),
            "permissions_note": self.permission_witnesses_note.as_deref().map(app_text),
            "offline": offline.iter().map(|name| app_text(name)).collect::<Vec<_>>(),
            "changed": previous.map(|_| true),
            "withdrawn": withdrawn,
        })
    }

    pub(super) fn needs_unknown_choice(&self) -> bool {
        self.items.iter().any(|item| {
            item.required()
                && !item
                    .choices()
                    .any(|choice| item.selection(choice).is_some())
        })
    }

    pub(super) fn wire_choices(&self, answers: &Choices) -> Option<Choices> {
        let mut wire = BTreeMap::new();
        for (id, choice) in answers {
            let item = self.items.iter().find(|item| item.entry_id == *id)?;
            wire.insert(id.clone(), item.selection(choice)?.to_owned());
        }
        self.items
            .iter()
            .all(|item| !item.required() || answers.contains_key(&item.entry_id))
            .then_some(wire)
    }
}
