//! Every release list that `ck` keeps on this computer, read for one check of
//! a program file. Unlike the evidence for a running spawn in
//! [`super::unstamped`], this says only what our signed lists name; the caller
//! decides what may start.

use std::path::Path;

use cortexkit_release_index::{current_target, kept, ReleaseIndex};
use semver::Version;

use super::unstamped::{before_evidence_read, listed_component, Listed};

/// How far after this computer's clock a list may be dated before its date
/// stops counting.
const CLOCK_TOLERANCE_MS: u64 = 24 * 60 * 60 * 1000;

/// The signed lists on this computer. A list whose signature or content is
/// wrong isn't here.
#[derive(Default)]
pub(crate) struct KeptLists {
    /// Newest first, by the time in the signed content. The name of a folder
    /// or the `current` pointer can be changed without our key; that time
    /// can't.
    lists: Vec<ReleaseIndex>,
    /// How many of them, from the start, are dated further ahead than
    /// [`CLOCK_TOLERANCE_MS`]. Either we signed them with a wrong clock, or
    /// this computer's clock is behind. They can be used, but their date says
    /// nothing about later lists.
    ahead: usize,
}

/// A program file that one of our signed lists names for this kind of computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedProgram {
    pub(crate) component: String,
    /// The newest version this file is part of. `None` when our list gives this component no version.
    pub(crate) version: Option<Version>,
    /// The lists that name exactly this file, as positions in [`KeptLists`].
    named_by: Vec<usize>,
}

/// The lists that say what is current: the newest one with a date that counts,
/// and every list dated ahead of the clock, because it may be newer still.
pub(crate) struct CurrentLists<'a>(Vec<(usize, &'a ReleaseIndex)>);

impl CurrentLists<'_> {
    pub(crate) fn name(&self, program: &ListedProgram) -> bool {
        self.0
            .iter()
            .any(|(position, _)| program.named_by.contains(position))
    }

    /// Whether a current list knows this version of `component`, and none of
    /// them has withdrawn it.
    pub(crate) fn admit(&self, component: &str, version: &Version) -> bool {
        let text = version.to_string();
        let withdrawn = |list: &ReleaseIndex| {
            list.components
                .get(component)
                .and_then(|entry| entry.min_version.as_deref())
                .is_some_and(|lowest| {
                    Version::parse(lowest)
                        .map_or(true, |lowest| version.cmp_precedence(&lowest).is_lt())
                })
        };
        self.0.iter().any(|(_, list)| list.admits(component, &text))
            && !self.0.iter().any(|(_, list)| withdrawn(list))
    }
}

impl KeptLists {
    pub(crate) fn read(root: &Path) -> Self {
        Self::of(
            kept::generation_names(root)
                .unwrap_or_default()
                .iter()
                .filter_map(|name| {
                    before_evidence_read(&root.join(name), "a kept release index pair read");
                    kept::read_generation(root, name).ok()
                })
                .map(|pair| pair.index)
                .collect(),
        )
    }

    /// These lists and `list`, whose signature the caller has checked.
    pub(crate) fn with(self, list: ReleaseIndex) -> Self {
        let mut lists = self.lists;
        lists.push(list);
        Self::of(lists)
    }

    fn of(mut lists: Vec<ReleaseIndex>) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        lists.sort_by_key(|index| std::cmp::Reverse(index.generated_at_ms));
        let ahead = lists
            .iter()
            .take_while(|index| index.generated_at_ms > now.saturating_add(CLOCK_TOLERANCE_MS))
            .count();
        Self { lists, ahead }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lists.is_empty()
    }

    /// The date of the newest list, leaving out dates ahead of the clock.
    pub(crate) fn newest_ms(&self) -> Option<u64> {
        self.lists
            .get(self.ahead)
            .map(|index| index.generated_at_ms)
    }

    /// The latest date ahead of the clock, if there is one.
    pub(crate) fn ahead_ms(&self) -> Option<u64> {
        (self.ahead > 0).then(|| self.lists[0].generated_at_ms)
    }

    /// The current lists, or `None` when every list here is older than
    /// `seen_ms`, the newest date this computer has seen.
    pub(crate) fn current(&self, seen_ms: u64) -> Option<CurrentLists<'_>> {
        let current: Vec<_> = self
            .lists
            .iter()
            .enumerate()
            .take(self.ahead + 1)
            .filter(|(_, index)| index.generated_at_ms >= seen_ms)
            .collect();
        (!current.is_empty()).then_some(CurrentLists(current))
    }

    /// What our lists say about the file at `path` with this SHA-256 (in
    /// hexadecimal). `None` when no list names it, or when a list names it in
    /// a way that doesn't identify one release.
    pub(crate) fn find(&self, path: &Path, sha256: &str) -> Option<ListedProgram> {
        let target = current_target()?;
        let binary = super::unstamped::binary_name(path)?;
        let mut found: Option<ListedProgram> = None;
        for (position, list) in self.lists.iter().enumerate() {
            let (component, version) =
                match listed_component(list, target, binary, |digest| digest == sha256) {
                    Listed::None => continue,
                    Listed::Several => return None,
                    Listed::One(component, entry) => (component, entry.version.as_deref()),
                };
            let version = match version {
                Some(version) => Some(Version::parse(version).ok()?),
                None => None,
            };
            match &mut found {
                None => {
                    found = Some(ListedProgram {
                        component: component.to_owned(),
                        version,
                        named_by: vec![position],
                    });
                }
                // The same file can belong to many releases of its component.
                // The newest of them counts.
                Some(known) if known.component != component => return None,
                Some(known) => {
                    known.version = known.version.take().max(version);
                    known.named_by.push(position);
                }
            }
        }
        found
    }
}
