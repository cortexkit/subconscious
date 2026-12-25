//! Notes about who changed a settings file, and the way from them to names.
//!
//! The service sees that a file changed and not who did it. The module that runs
//! the agents' tools tells it with `config.edit_note`. Nothing here approves
//! anything: the names stand beside a plan for a person to read.

use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
};

use subc_config::Digest;
use subc_protocol::{consent::ConfigPlanAuthor, session::ConfigEditNote};

/// More changes than that between two approvals of one file are rare. The oldest
/// note goes first, and a change without its note counts as somebody else's.
const NOTES_FOR_A_FILE: usize = 64;

/// In characters. A description is one sentence on a small card.
const DESCRIPTION_LIMIT: usize = 300;

/// The bytes of a file as their SHA-256, or `None` where there is no file.
pub(super) type FileBytes = Option<Digest>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Note {
    pub(super) before: FileBytes,
    pub(super) after: FileBytes,
    pub(super) author: ConfigPlanAuthor,
}

/// The last notes about each file. They live in memory only: after a restart
/// nobody can say which notes are missing.
#[derive(Default)]
pub(super) struct EditNotes(BTreeMap<PathBuf, VecDeque<Note>>);

impl EditNotes {
    /// Keep a note about a file that the service watches. Other files must not
    /// get here, because nothing else limits how many there are.
    pub(super) fn record(&mut self, note: ConfigEditNote) {
        let mut author = ConfigPlanAuthor::new(note.by);
        author.agent_id = note.agent_id;
        author.worker = note.worker;
        author.description = note.description.as_deref().and_then(one_line);
        let notes = self.0.entry(PathBuf::from(note.path)).or_default();
        let note = Note {
            before: note.before,
            after: note.after,
            author,
        };
        // A repeated note says nothing new and must not push another one out.
        notes.retain(|known| *known != note);
        notes.push_back(note);
        if notes.len() > NOTES_FOR_A_FILE {
            notes.pop_front();
        }
    }

    /// Who brought this file from the approved bytes to those of the plan.
    pub(super) fn who_changed(&self, path: &Path, approved: &FileBytes, now: &FileBytes) -> Who {
        let notes: Vec<_> = self.0.get(path).into_iter().flatten().collect();
        who_changed(approved, now, &notes)
    }
}

/// An agent's description as one line for a card. It comes from outside and can
/// say anything, so it must not break the line, hide text or reverse it.
fn one_line(text: &str) -> Option<String> {
    let visible: String = text
        .chars()
        .filter_map(|char| match char {
            char if char.is_whitespace() => Some(' '),
            // Control characters, and those that can't be seen or that turn the
            // direction of the text around them.
            char => (!subc_config::safety_line_forbidden(char)).then_some(char),
        })
        .collect();
    let words = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = words.chars().take(DESCRIPTION_LIMIT).collect();
    let cut = cut.trim_end();
    (!cut.is_empty()).then(|| cut.to_owned())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Who {
    /// Each author once, the one of the earliest change first.
    pub(super) authors: Vec<ConfigPlanAuthor>,
    /// Whether a person, a program or somebody unknown changed the file, too.
    pub(super) others: bool,
}

/// Follow the notes from the approved bytes to those that lie there now.
///
/// If they lead there, everybody whose note is on such a way changed the file,
/// and nobody else did. If they don't, a change without a note lies in between.
/// Then the notes that lead to the bytes of now name their authors, and somebody
/// else changed the file, too.
fn who_changed(approved: &FileBytes, now: &FileBytes, notes: &[&Note]) -> Who {
    let to_now = distances(now, notes, |note| (&note.after, &note.before));
    let others = !to_now.contains_key(approved);
    let mut on_the_way: Vec<(usize, &Note)> = if others {
        let farthest = to_now.values().max().copied().unwrap_or_default();
        notes
            .iter()
            .filter_map(|note| Some((farthest - to_now.get(&note.after)?, *note)))
            .collect()
    } else {
        let from_approved = distances(approved, notes, |note| (&note.before, &note.after));
        notes
            .iter()
            .filter(|note| to_now.contains_key(&note.after))
            .filter_map(|note| Some((*from_approved.get(&note.before)?, *note)))
            .collect()
    };
    // Notes can arrive late, so only the way says which change came first.
    on_the_way.sort_by_key(|(steps, _)| *steps);
    let mut authors: Vec<ConfigPlanAuthor> = Vec::new();
    for (_, note) in on_the_way {
        if !authors.contains(&note.author) {
            authors.push(note.author.clone());
        }
    }
    Who { authors, others }
}

/// All bytes that can be reached from `start` over the notes, each with the
/// fewest notes to it. Every step only adds bytes that weren't reached before,
/// so notes that lead in a circle end, too.
fn distances<'a>(
    start: &'a FileBytes,
    notes: &[&'a Note],
    step: impl Fn(&'a Note) -> (&'a FileBytes, &'a FileBytes),
) -> BTreeMap<&'a FileBytes, usize> {
    let mut reached = BTreeMap::from([(start, 0)]);
    let mut last = vec![start];
    for steps in 1.. {
        let mut next = Vec::new();
        for (from, to) in notes.iter().map(|note| step(note)) {
            if last.contains(&from) && !reached.contains_key(to) {
                reached.insert(to, steps);
                next.push(to);
            }
        }
        if next.is_empty() {
            break;
        }
        last = next;
    }
    reached
}

#[cfg(test)]
#[path = "edit_notes_tests.rs"]
mod tests;
