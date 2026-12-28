//! Every release list that `ck` keeps on this computer, read for one check of
//! a program file. With settings approval on, these lists decide both what may
//! start (`config_gate/release_rule.rs`) and which spawns run a release
//! ([`KeptLists::release`]).

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use cortexkit_release_index::{
    current_target,
    kept::{self, KeptPairWithNext, ReadError},
    ReleaseIndex,
};
use semver::Version;

use super::unstamped::{
    self, before_evidence_read, listed_component, Listed, ReleaseEvidence, ReleaseLookup,
    ReleaseMatch,
};
use crate::{release_trust, spawn_authority::CapturedProgram};

/// How far after this computer's clock a list may be dated before its date
/// stops counting.
const CLOCK_TOLERANCE_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a checked list stays in memory after its last use. That covers the
/// start of all modules; later starts are rare.
const KEEP_CHECKED: Duration = Duration::from_secs(60);

/// A list whose signature was checked.
struct Checked {
    keys: Vec<[u8; 32]>,
    digest: [u8; 32],
    next_signature: Option<String>,
    list: Arc<ReleaseIndex>,
    used: Instant,
}

/// When all modules start, each start reads the same lists. To check and parse
/// a list takes much longer than to read it, so that is done once for the same
/// bytes. The files are read each time: a list that changed or is gone counts
/// at once, and nothing about dates or withdrawn versions is remembered here.
static CHECKED: Mutex<Vec<Checked>> = Mutex::new(Vec::new());

#[cfg(test)]
static SIGNATURE_CHECKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The list in `pair`, or `None` when its signature or content is wrong.
fn checked(
    digest: [u8; 32],
    pair: &KeptPairWithNext,
    keys: &[[u8; 32]],
) -> Option<Arc<ReleaseIndex>> {
    // Held during the check, so that starts at the same time share it.
    let mut checked = CHECKED.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(known) = checked.iter_mut().find(|known| {
        known.digest == digest && known.keys == keys && known.next_signature == pair.next_signature
    }) {
        known.used = Instant::now();
        return Some(known.list.clone());
    }
    #[cfg(test)]
    SIGNATURE_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let list = Arc::new(release_trust::verify_kept(pair, keys).ok()?);
    checked.push(Checked {
        keys: keys.to_vec(),
        digest,
        next_signature: pair.next_signature.clone(),
        list: list.clone(),
        used: Instant::now(),
    });
    Some(list)
}

/// Free the memory of the lists that no start has used for a while.
pub(crate) fn forget_unused(now: Instant) {
    CHECKED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|checked| now.saturating_duration_since(checked.used) < KEEP_CHECKED);
}

/// The signed lists on this computer. A list whose signature or content is
/// wrong isn't here.
#[derive(Default)]
pub(crate) struct KeptLists {
    /// Newest first, by the time in the signed content. The name of a folder
    /// or the `current` pointer can be changed without our key; that time
    /// can't.
    lists: Vec<Arc<ReleaseIndex>>,
    /// The folder and the digest of the newest list.
    newest: Option<(std::path::PathBuf, [u8; 32])>,
    /// The folder that has the lists, and beside them the installed programs.
    data: Option<std::path::PathBuf>,
    /// The first list that couldn't be read just now. It may be a good one.
    unread: Option<ReadError>,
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
        let mut unread = None;
        let mut note_failure = |error| {
            if matches!(error, ReadError::Transient(_)) {
                unread.get_or_insert(error);
            }
        };
        let names = kept::generation_names(root).unwrap_or_else(|error| {
            note_failure(error);
            Vec::new()
        });
        let keys = if names.is_empty() {
            Vec::new()
        } else {
            release_trust::keys_for_kept(root)
        };
        let mut pairs: Vec<_> = names
            .iter()
            .filter_map(|name| {
                before_evidence_read(&root.join(name), "a kept release index pair read");
                let pair = kept::read_generation_with_next(root, name)
                    .map_err(&mut note_failure)
                    .ok()?;
                let digest =
                    kept::pair_digest(&pair.primary.bytes, pair.primary.signature.as_bytes());
                Some((name, digest, checked(digest, &pair, &keys)?))
            })
            .collect();
        pairs.sort_by_key(|(_, _, list)| std::cmp::Reverse(list.generated_at_ms));
        let newest = pairs
            .first()
            .map(|(name, digest, _)| ((*name).clone(), *digest));
        Self {
            newest,
            unread,
            data: root.parent().map(Path::to_owned),
            ..Self::of(pairs.into_iter().map(|(_, _, list)| list).collect())
        }
    }

    /// These lists and `list`, whose signature the caller has checked. Only for
    /// a question about what may start, because `list` lies in no folder yet.
    pub(crate) fn with(self, list: ReleaseIndex) -> Self {
        let mut lists = self.lists;
        lists.push(Arc::new(list));
        Self {
            data: self.data,
            ..Self::of(lists)
        }
    }

    fn of(mut lists: Vec<Arc<ReleaseIndex>>) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        lists.sort_by_key(|index| std::cmp::Reverse(index.generated_at_ms));
        let ahead = lists
            .iter()
            .take_while(|index| index.generated_at_ms > now.saturating_add(CLOCK_TOLERANCE_MS))
            .count();
        Self {
            lists,
            newest: None,
            unread: None,
            data: None,
            ahead,
        }
    }

    /// The folder that has `bin/` and `apps/`. `None` without a folder for the
    /// lists.
    pub(crate) fn data(&self) -> Option<&Path> {
        self.data.as_deref()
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

    /// Restore declarations belong to just one release. Don't use older lists
    /// to attach a newer release's declarations to a different executable.
    pub(crate) fn restore_index(&self, seen_ms: u64) -> Option<&ReleaseIndex> {
        self.lists
            .first()
            .map(Arc::as_ref)
            .filter(|index| index.generated_at_ms >= seen_ms)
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
            .map(|(position, index)| (position, &**index))
            .filter(|(_, index)| index.generated_at_ms >= seen_ms)
            .collect();
        (!current.is_empty()).then_some(CurrentLists(current))
    }

    /// Whether a list gives a checksum for the program with the name of
    /// `path` on this kind of computer, whatever the file holds now.
    pub(crate) fn can_check(&self, path: &Path) -> bool {
        let binary = super::unstamped::binary_name(path);
        let Some((target, binary)) = current_target().zip(binary) else {
            return false;
        };
        self.lists.iter().any(|list| {
            !matches!(
                listed_component(list, target, binary, |_| true),
                Listed::None
            )
        })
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
    /// The release that the file at `path` with this SHA-256 is, if the current
    /// lists allow it. `seen_ms` is the newest date this computer has seen.
    /// An older version counts too, as long as it isn't withdrawn.
    pub(crate) fn release(&self, seen_ms: u64, path: &Path, sha256: &str) -> Option<ListedProgram> {
        let current = self.current(seen_ms)?;
        let listed = self.find(path, sha256)?;
        match &listed.version {
            Some(version) => current.admit(&listed.component, version),
            None => current.name(&listed),
        }
        .then_some(listed)
    }

    /// Whether a running program is still the release that `matched` described
    /// at its start. An error means that a list that couldn't be read just now
    /// may say so.
    pub(crate) fn still_qualifies(
        &self,
        seen_ms: u64,
        program: &CapturedProgram,
        matched: &ReleaseMatch,
    ) -> Result<bool, &ReadError> {
        let qualifies = self
            .release(seen_ms, &program.resolved, &program.hex_digest())
            .is_some_and(|listed| listed.component == matched.component);
        match &self.unread {
            Some(error) if !qualifies => Err(error),
            _ => Ok(qualifies),
        }
    }
}

/// Which rule decides whether a running program is a CortexKit release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseRule {
    /// Without settings approval, the list that `current` points to.
    Pointer,
    /// With settings approval, every kept list, unless all of them are older
    /// than `seen_ms`, the newest date the approved store remembers.
    Lists { seen_ms: u64 },
}

/// What the kept lists say about the program of a launch.
pub(crate) fn look_up(rule: ReleaseRule, root: &Path, program: &CapturedProgram) -> ReleaseLookup {
    let ReleaseRule::Lists { seen_ms } = rule else {
        return unstamped::look_up_release(root, program);
    };
    let Some(binary) = unstamped::binary_name(&program.resolved) else {
        return ReleaseLookup::NoMatch;
    };
    // Lists that appear while these are read must count as newer.
    let read_sequence = unstamped::next_origin_read_sequence();
    let lists = KeptLists::read(root);
    let listed = lists.release(seen_ms, &program.resolved, &program.hex_digest());
    match (listed, lists.newest) {
        (Some(listed), Some((current_generation, current_pair_sha256))) => {
            ReleaseLookup::Match(ReleaseEvidence {
                matched: ReleaseMatch {
                    component: listed.component,
                    binary: binary.to_owned(),
                    version: listed.version,
                },
                current_generation,
                current_pair_sha256,
                read_sequence,
            })
        }
        (_, None) => match unstamped::look_up_release(root, program) {
            ReleaseLookup::NoList => ReleaseLookup::NoList,
            _ => ReleaseLookup::NoMatch,
        },
        _ => ReleaseLookup::NoMatch,
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
