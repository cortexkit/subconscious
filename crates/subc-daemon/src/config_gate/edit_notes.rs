//! Notes about who changed a settings file, and the way from them to names.
//!
//! The service sees that a file changed and not who did it. The module that runs
//! the agents' tools tells it with `config.edit_note`. Nothing here approves
//! anything: the names stand beside a plan for a person to read.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
};

use subc_config::Digest;
use subc_protocol::{consent::ConfigPlanAuthor, session::ConfigEditNote};

/// More changes than that between two approvals of one file are rare. The oldest
/// note goes first, and a change without its note counts as somebody else's.
const NOTES_FOR_A_FILE: usize = 64;

/// About how many bytes the notes of all files may take together. A usual note
/// takes some hundred.
const NOTES_LIMIT: usize = 1024 * 1024;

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

impl Note {
    /// About how much memory the note takes, with the path that it is kept for.
    fn size(&self, path: &Path) -> usize {
        let text = |text: &Option<String>| text.as_ref().map_or(0, String::len);
        std::mem::size_of::<(PathBuf, Self)>()
            + path.as_os_str().len()
            + [&self.before, &self.after]
                .into_iter()
                .flatten()
                .map(|digest| digest.as_str().len())
                .sum::<usize>()
            + text(&self.author.agent_id)
            + text(&self.author.description)
    }
}

/// The last notes, each with its file, in the order of their arrival. They live
/// in memory only: after a restart nobody can say which notes are missing.
#[derive(Default)]
pub(super) struct EditNotes {
    notes: VecDeque<(PathBuf, Note)>,
    /// Who wrote what lies in projects' files, from before the last start of the
    /// service. It counts where no note names anybody.
    remembered: BTreeMap<(PathBuf, FileBytes), Who>,
}

impl EditNotes {
    /// Keep a note about a file that the service watches. Nobody asks about any
    /// other file, and its notes would only push those out that are needed.
    pub(super) fn record(&mut self, note: ConfigEditNote) {
        let mut author = ConfigPlanAuthor::new(note.by);
        author.agent_id = note.agent_id;
        author.worker = note.worker;
        author.description = note.description.as_deref().and_then(one_line);
        let path = PathBuf::from(note.path);
        let note = Note {
            before: note.before,
            after: note.after,
            author,
        };
        // A repeated note says nothing new and must not push another one out.
        self.notes
            .retain(|(of, known)| *of != path || *known != note);
        self.notes.push_back((path.clone(), note));
        let of_the_file = |(of, _): &(PathBuf, Note)| *of == path;
        if self.notes.iter().filter(|note| of_the_file(note)).count() > NOTES_FOR_A_FILE {
            if let Some(oldest) = self.notes.iter().position(of_the_file) {
                self.notes.remove(oldest);
            }
        }
        let mut size: usize = self.notes.iter().map(|(path, note)| note.size(path)).sum();
        while size > NOTES_LIMIT {
            let Some((path, note)) = self.notes.pop_front() else {
                break;
            };
            size -= note.size(&path);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.notes.is_empty()
    }

    /// Forget the notes about all files but these.
    pub(super) fn keep(&mut self, files: impl Fn(&Path) -> bool) {
        self.notes.retain(|(path, _)| files(path));
    }

    /// Forget all notes, because no file waits for an approval any more.
    pub(super) fn clear(&mut self) {
        self.notes.clear();
        self.remembered.clear();
    }

    /// The files that there are notes about.
    pub(super) fn files(&self) -> BTreeSet<PathBuf> {
        self.notes.iter().map(|(path, _)| path.clone()).collect()
    }

    /// Whether a note names exactly these contents of the file.
    pub(super) fn name(&self, path: &Path, contents: &FileBytes) -> bool {
        self.notes
            .iter()
            .any(|(of, note)| of == path && note.after == *contents)
    }

    pub(super) fn remember(&mut self, names: BTreeMap<(PathBuf, FileBytes), Who>) {
        self.remembered = names;
    }

    /// Who brought this file from the approved bytes to those of the plan.
    pub(super) fn who_changed(&self, path: &Path, approved: &FileBytes, now: &FileBytes) -> Who {
        let notes: Vec<_> = self
            .notes
            .iter()
            .filter(|(of, _)| of == path)
            .map(|(_, note)| note)
            .collect();
        let who = who_changed(approved, now, &notes);
        if who.authors.is_empty() {
            let known = self.remembered.get(&(path.to_owned(), now.clone()));
            return known.cloned().unwrap_or(who);
        }
        who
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
/// If they lead there, everybody whose note is on such a way is named, and nobody
/// else. If they don't, a change without a note lies in between. Then the notes
/// that lead to the bytes of now name their authors, and somebody else changed the
/// file, too.
///
/// Notes know only bytes. So a name says who wrote these bytes with a tool, as far
/// as the service was told, and not that nobody wrote the same ones by hand.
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
