//! What a finished move left in Magic Context's old database: the numbers for a
//! program, and a sentence for each reason.

use std::collections::BTreeMap;

use serde::Serialize;

use super::{
    pages::{self, Presentation},
    protocol::{self, Movement, OwnAppsParts, ReportRow},
};

#[cfg(test)]
mod tests;

/// The kinds that the report names, in the order in which the person reads them.
const KINDS: &[(&str, &str, &str)] = &[
    ("chat", "chat", "chats"),
    ("summary", "summary", "summaries"),
    ("memory", "memory", "memories"),
    ("note", "note", "notes"),
    ("primer", "primer", "primers"),
];
const OTHER: (&str, &str) = ("other item", "other items");
/// This reason has its own sentence: the item is in CortexKit, too, with another text.
const BOTH_SIDES: &str = "changed_in_both";

/// How many of one kind stayed for one reason, in Magic Context's own words.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LeftBehind {
    pub kind: String,
    /// Missing when only the number is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub count: u64,
}

#[derive(Default)]
pub(super) struct Left {
    pub(super) rows: Vec<LeftBehind>,
    /// A line with its title for each chat that the person may miss.
    chats: Vec<String>,
    missed_chats: u64,
}

/// A name from Magic Context goes into the answer for a program only if it looks like
/// one of its codes. Anything else could be a person's text.
fn code(text: &str) -> String {
    let plain = !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if plain { text } else { "unknown" }.into()
}

/// Look what stayed, if the finished move says that something did.
pub(super) async fn look(parts: &mut impl OwnAppsParts, id: &str, status: &Movement) -> Left {
    let counts = counts(status);
    if counts.is_empty() {
        return Left::default();
    }
    // Without the whole report the numbers would be too small, so the ones of the
    // finished move are told instead.
    match report(parts, id).await {
        Some(rows) if !rows.is_empty() => Left::from_report(rows),
        _ => Left {
            rows: counts,
            ..Left::default()
        },
    }
}

fn counts(status: &Movement) -> Vec<LeftBehind> {
    let row = |kind: &str, count| LeftBehind {
        kind: code(kind),
        reason: None,
        count,
    };
    let rows = match &status.account {
        Some(rows) => rows.iter().map(|kind| row(&kind.kind, kind.left)).collect(),
        None => vec![row(
            "chat",
            status.chats.and_then(|chats| chats.left).unwrap_or(0),
        )],
    };
    rows.into_iter().filter(|row| row.count > 0).collect()
}

/// Every page of the report, or `None` if one of them can't be read.
async fn report(parts: &mut impl OwnAppsParts, id: &str) -> Option<Vec<ReportRow>> {
    let mut next = None;
    let mut rows = Vec::new();
    // Keep a finite bound even if a provider keeps producing new pages.
    for _ in 0..10_000 {
        let page = protocol::report(parts, id, next.clone()).await.ok()?;
        rows.extend(page.left);
        if page.next.is_none() {
            return Some(rows);
        }
        if page.next == next {
            return None;
        }
        next = page.next;
    }
    None
}

impl Left {
    fn from_report(report: Vec<ReportRow>) -> Self {
        let mut left = Self::default();
        let mut counts = BTreeMap::<_, u64>::new();
        for row in report {
            let count = counts
                .entry((code(&row.kind), code(&row.reason)))
                .or_default();
            *count = count.saturating_add(row.count);
            if let Some(line) = row.missed_chat() {
                left.missed_chats = left.missed_chats.saturating_add(row.count);
                left.chats.push(line);
            }
        }
        left.rows = counts
            .into_iter()
            .map(|((kind, reason), count)| LeftBehind {
                kind,
                reason: Some(reason),
                count,
            })
            .collect();
        left
    }

    /// Show what stayed on the last page. Only a terminal gets the titles of chats.
    pub(super) fn tell(&self, ui: &impl Presentation, apps: &str) {
        let titles = ui.show_chat_report() && !self.chats.is_empty();
        if titles {
            let noun = noun("chat", self.missed_chats);
            pages::notice(
                ui,
                format!("{} {noun} of {apps} couldn't be moved.", self.missed_chats),
            );
            for line in &self.chats {
                pages::notice(ui, line.clone());
            }
        }
        for line in sentences(self.rows.iter().filter(|row| !titles || row.kind != "chat")) {
            pages::notice(ui, line);
        }
    }
}

fn noun(kind: &str, count: u64) -> &'static str {
    let (one, many) = KINDS
        .iter()
        .find(|(name, ..)| *name == kind)
        .map_or(OTHER, |(_, one, many)| (*one, *many));
    if count == 1 {
        one
    } else {
        many
    }
}

/// One sentence for each kind and reason. Kinds and reasons that only a newer Magic
/// Context knows are counted together, without a reason.
fn sentences<'a>(rows: impl Iterator<Item = &'a LeftBehind>) -> Vec<String> {
    let mut counts = BTreeMap::<_, u64>::new();
    for row in rows {
        let reason = row.reason.as_deref().unwrap_or_default();
        // The chats of subagents and of an app that wasn't moved don't belong to this
        // move, and their summaries stay with them.
        if matches!(row.kind.as_str(), "chat" | "summary")
            && matches!(reason, "subagent" | "other_app")
        {
            continue;
        }
        let place = KINDS.iter().position(|(name, ..)| *name == row.kind);
        let known = place
            .filter(|_| reason == BOTH_SIDES || why(&row.kind, reason, true).is_some())
            .map(|_| reason);
        let count = counts
            .entry((place.unwrap_or(KINDS.len()), known))
            .or_default();
        *count = count.saturating_add(row.count);
    }
    counts
        .into_iter()
        .map(|((place, reason), count)| {
            let kind = KINDS.get(place).map_or("", |(name, ..)| *name);
            match reason {
                Some(BOTH_SIDES) => changed_in_both(kind, count),
                _ => {
                    let why = reason
                        .and_then(|reason| why(kind, reason, count == 1))
                        .map_or_else(String::new, |why| format!(", because {why}"));
                    format!(
                        "{count} {} stayed in Magic Context's old database{why}.",
                        noun(kind, count)
                    )
                }
            }
        })
        .collect()
}

pub(super) fn changed_in_both(kind: &str, count: u64) -> String {
    let was = if count == 1 { "was" } else { "were" };
    format!("{count} {} {was} changed on both sides. CortexKit keeps its own text; the old one stays in the old database.", noun(kind, count))
}

/// The end of the sentence, for one or for more. `None` for an unknown reason.
fn why(kind: &str, reason: &str, one: bool) -> Option<&'static str> {
    let (single, several) = match reason {
        "folder_not_found" => (
            "its folder no longer exists",
            "their folders no longer exist",
        ),
        "not_in_app" if kind == "chat" => (
            "it wasn't found in the app",
            "they weren't found in the app",
        ),
        "not_in_app" => (
            "its chat wasn't found in the app",
            "their chats weren't found in the app",
        ),
        "cannot_read" => ("it couldn't be read", "they couldn't be read"),
        "no_project" => (
            "no project was found for it",
            "no project was found for them",
        ),
        "not_in_chat" => (
            "it wasn't found in the chat",
            "they weren't found in the chat",
        ),
        "already_there" => ("CortexKit already has it", "CortexKit already has them"),
        "subagent" => (
            "it belongs to a subagent's chat",
            "they belong to subagents' chats",
        ),
        "other_app" => ("it belongs to another app", "they belong to another app"),
        _ => return None,
    };
    Some(if one { single } else { several })
}
