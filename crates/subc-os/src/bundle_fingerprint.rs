//! A cheap change detector for a directory tree such as a macOS `.app` bundle.
//!
//! Verifying a signed bundle's seal hashes every resource it contains, which
//! is expensive for a large app. A caller that already verified the bundle can
//! instead compare a [`BundleFingerprint`] taken now with one taken around the
//! earlier verification, and repeat the full verification only when they
//! differ.
//!
//! The fingerprint walks the tree without following symbolic links and hashes,
//! for every entry: its path relative to the root, mode (file type and
//! permissions), device, inode, size, modification time and status-change
//! time (ctime), both with nanoseconds, and a symbolic link's target. Entries
//! are visited in byte order of their names, so the same tree always gives the
//! same fingerprint.
//!
//! Why this detects every change to the files: the kernel sets an inode's
//! ctime to the current time whenever its contents or metadata change, and
//! unlike the modification time no system call lets an unprivileged program
//! set it back. Replacing a file by rename gives a different inode, and adding,
//! removing or renaming an entry changes the set of paths and the parent
//! directory's times. The remaining gap is timestamp granularity: two changes
//! within one tick of the filesystem clock can leave the same ctime. A caller
//! must therefore not trust a fingerprint whose newest ctime is close to the
//! time it began verifying (see [`BundleFingerprint::changed_since`]), the same
//! rule git applies to its index ("racy clean" entries).
//!
//! One more gap: a write through a shared memory mapping may update an
//! inode's times only when its dirty pages are written back to the file, so
//! such a change can go unseen until then. Callers bound how long a kept
//! verdict is trusted for this reason.
//!
//! The walk is bounded: a tree with more than [`MAX_ENTRIES`] entries, deeper
//! than [`MAX_DEPTH`] directories, or one that changes shape while being read
//! yields no fingerprint, and the caller must fall back to a full check.

use rustix::fs::{
    fstat, openat, readlinkat, statat, AtFlags, Dir, FileType, Mode, OFlags, Stat, CWD,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    os::fd::OwnedFd,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// The most entries (files, directories, links) a fingerprint walks.
pub const MAX_ENTRIES: usize = 50_000;

/// The most nested directory levels a fingerprint walks.
pub const MAX_DEPTH: usize = 64;

/// A hash of the metadata of every entry in a directory tree.
///
/// Two fingerprints of the same tree are equal only if no entry was added,
/// removed, renamed, replaced or changed between them (up to the timestamp
/// granularity described in the module documentation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleFingerprint {
    digest: [u8; 32],
    entries: usize,
    /// The newest ctime among all entries, as (seconds, nanoseconds) since the
    /// Unix epoch.
    newest_change: (i128, i128),
}

impl BundleFingerprint {
    /// Fingerprint the directory at `root`, which must be a directory itself,
    /// not a symbolic link to one. `None` when the tree exceeds the bounds, an
    /// entry cannot be read, or the tree changes shape during the walk.
    pub fn take(root: &Path) -> Option<Self> {
        Self::take_bounded(root, MAX_ENTRIES)
    }

    /// [`Self::take`] with a smaller entry bound.
    pub fn take_bounded(root: &Path, max_entries: usize) -> Option<Self> {
        let root_stat = statat(CWD, root, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        if FileType::from_raw_mode(root_stat.st_mode) != FileType::Directory {
            return None;
        }
        let directory = open_directory(CWD, root, &root_stat)?;
        let mut walk = Walk {
            hasher: Sha256::new(),
            entries: 0,
            max_entries,
            newest_change: (i128::MIN, i128::MIN),
        };
        walk.record(b"", &root_stat, None);
        walk.directory(&directory, &mut Vec::new(), 0)?;
        if walk.entries > max_entries {
            return None;
        }
        Some(Self {
            digest: walk.hasher.finalize().into(),
            entries: walk.entries,
            newest_change: walk.newest_change,
        })
    }

    /// Whether any entry's ctime is at or after `instant`. A caller that began
    /// verifying at time `t` must not keep the result for a fingerprint that
    /// changed since `t` minus the filesystem's timestamp granularity: a
    /// further change within the same tick could leave every time unchanged.
    pub fn changed_since(&self, instant: SystemTime) -> bool {
        let (seconds, nanoseconds) = match instant.duration_since(UNIX_EPOCH) {
            Ok(since) => (
                i128::from(since.as_secs()),
                i128::from(since.subsec_nanos()),
            ),
            Err(before) => {
                let before = before.duration();
                (
                    -i128::from(before.as_secs()),
                    -i128::from(before.subsec_nanos()),
                )
            }
        };
        let since = seconds * 1_000_000_000 + nanoseconds;
        let (newest_seconds, newest_nanoseconds) = self.newest_change;
        newest_seconds
            .saturating_mul(1_000_000_000)
            .saturating_add(newest_nanoseconds)
            >= since
    }

    /// How many entries, the root included, the fingerprint covers.
    pub fn entries(&self) -> usize {
        self.entries
    }
}

struct Walk {
    hasher: Sha256,
    entries: usize,
    max_entries: usize,
    newest_change: (i128, i128),
}

impl Walk {
    fn record(&mut self, path: &[u8], stat: &Stat, link_target: Option<&[u8]>) {
        // Every variable-length field is length-prefixed, so two different
        // trees can't produce the same byte stream.
        self.hasher.update((path.len() as u64).to_le_bytes());
        self.hasher.update(path);
        for value in [
            i128::from(stat.st_mode),
            i128::from(stat.st_dev),
            i128::from(stat.st_ino),
            i128::from(stat.st_size),
            i128::from(stat.st_mtime),
            i128::from(stat.st_mtime_nsec),
            i128::from(stat.st_ctime),
            i128::from(stat.st_ctime_nsec),
        ] {
            self.hasher.update(value.to_le_bytes());
        }
        match link_target {
            Some(target) => {
                self.hasher.update([1]);
                self.hasher.update((target.len() as u64).to_le_bytes());
                self.hasher.update(target);
            }
            None => self.hasher.update([0]),
        }
        let changed = (i128::from(stat.st_ctime), i128::from(stat.st_ctime_nsec));
        self.newest_change = self.newest_change.max(changed);
        self.entries += 1;
    }

    /// Hash the entries of an opened directory, then recurse into its
    /// subdirectories. `path` holds the directory's path relative to the root.
    fn directory(&mut self, directory: &OwnedFd, path: &mut Vec<u8>, depth: usize) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let mut names: Vec<CString> = Vec::new();
        let mut listing = Dir::read_from(directory).ok()?;
        while let Some(entry) = listing.read() {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if name == c"." || name == c".." {
                continue;
            }
            // Stop listing early once this directory alone must exceed the
            // bound; the total is checked again after the walk.
            if self.entries + names.len() >= self.max_entries {
                return None;
            }
            names.push(name.to_owned());
        }
        drop(listing);
        names.sort_unstable_by(|a, b| a.to_bytes().cmp(b.to_bytes()));
        for name in names {
            let stat = statat(directory, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW).ok()?;
            let length = path.len();
            if length > 0 {
                path.push(b'/');
            }
            path.extend_from_slice(name.to_bytes());
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Symlink => {
                    let target = readlinkat(directory, name.as_c_str(), Vec::new()).ok()?;
                    self.record(path, &stat, Some(target.to_bytes()));
                }
                FileType::Directory => {
                    self.record(path, &stat, None);
                    let child = open_directory(directory, name.as_c_str(), &stat)?;
                    self.directory(&child, path, depth + 1)?;
                }
                _ => self.record(path, &stat, None),
            }
            path.truncate(length);
        }
        Some(())
    }
}

/// Open a directory without following a symbolic link in its last component,
/// and confirm it is the same directory `expected` describes. A directory
/// replaced between the two reads would otherwise let the walk read a tree
/// other than the one whose metadata it recorded.
fn open_directory(
    parent: impl std::os::fd::AsFd,
    name: impl rustix::path::Arg,
    expected: &Stat,
) -> Option<OwnedFd> {
    let directory = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let opened = fstat(&directory).ok()?;
    (opened.st_dev == expected.st_dev && opened.st_ino == expected.st_ino).then_some(directory)
}

#[cfg(test)]
mod tests;
