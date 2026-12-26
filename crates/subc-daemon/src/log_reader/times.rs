//! From when to when the lines of a log file are, so that a page needn't read a
//! file that can't have a line of it. A file's lines can be in any order, so
//! this is about the whole file, never about a part of it.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime},
};

/// The first two members of the order of a page: undated lines come last.
pub(super) type LineTime = (bool, Option<SystemTime>);

/// The oldest and the newest line of a file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FileTimes {
    pub(super) oldest: LineTime,
    pub(super) newest: LineTime,
}

impl FileTimes {
    pub(super) fn include(times: &mut Option<Self>, line: LineTime) {
        let times = times.get_or_insert(Self {
            oldest: line,
            newest: line,
        });
        times.oldest = times.oldest.min(line);
        times.newest = times.newest.max(line);
    }
}

/// Every write to a log file adds to it, and shows in these.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FileState {
    pub(super) length: u64,
    created: Option<SystemTime>,
    modified: SystemTime,
}

impl FileState {
    /// `None` for a file that was written just now: a second write can fall into
    /// the same tick of the file system's clock.
    pub(super) fn settled(path: &Path) -> Option<Self> {
        const SETTLED: Duration = Duration::from_secs(2);
        let metadata = fs::metadata(path).ok()?;
        let modified = metadata.modified().ok()?;
        modified
            .elapsed()
            .is_ok_and(|age| age >= SETTLED)
            .then(|| Self {
                length: metadata.len(),
                created: metadata.created().ok(),
                modified,
            })
    }
}

const MOST_FILES: usize = 512;
static KNOWN: Mutex<BTreeMap<PathBuf, (FileState, FileTimes)>> = Mutex::new(BTreeMap::new());

pub(super) fn known(path: &Path, state: &FileState) -> Option<FileTimes> {
    let known = KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    known
        .get(path)
        .filter(|(before, _)| before == state)
        .map(|(_, times)| *times)
}

/// Keep what a read of the whole file found, if nobody wrote to it since
/// `state` was taken.
pub(super) fn remember(path: &Path, state: FileState, times: FileTimes) {
    if FileState::settled(path).as_ref() != Some(&state) {
        return;
    }
    let mut known = KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    if known.len() >= MOST_FILES && !known.contains_key(path) {
        known.pop_first();
    }
    known.insert(path.to_owned(), (state, times));
}
