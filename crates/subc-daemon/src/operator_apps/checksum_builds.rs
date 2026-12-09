//! Operator-approved executable digests for daemon-launched development builds.

use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subc_control::ChecksumAppBuild;

use crate::config_store::disk;

const MAX_BUILDS: usize = 64;
const UNAVAILABLE: &str = "The trusted-build store is unavailable or invalid.";
const FULL: &str = "The trusted-build store is full (64 builds); untrust one first.";

#[derive(Clone, Debug)]
pub(crate) struct Approval(Arc<AtomicBool>);

impl Approval {
    pub(crate) fn is_current(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub record: ChecksumAppBuild,
    pub approval: Approval,
}

impl Candidate {
    fn new(record: ChecksumAppBuild) -> Self {
        Self {
            record,
            approval: Approval(Arc::new(AtomicBool::new(true))),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ChecksumBuilds {
    path: Option<PathBuf>,
    records: Mutex<Option<Vec<Candidate>>>,
    pub approval: tokio::sync::Mutex<()>,
    /// Bounds how many diagnostic launch checks read and hash candidate
    /// executables at once; each can read up to `MAX_APP_IMAGE_BYTES`.
    pub launch_checks: Arc<tokio::sync::Semaphore>,
}

const CONCURRENT_LAUNCH_CHECKS: usize = 2;

#[derive(Serialize, Deserialize)]
struct Envelope {
    digest: String,
    records: Vec<ChecksumAppBuild>,
}

impl Default for ChecksumBuilds {
    fn default() -> Self {
        let home = crate::daemon_config::default_data_home();
        Self::new(
            home.is_absolute()
                .then(|| home.join("cortexkit/app-trust/trusted-builds.json")),
        )
    }
}

impl ChecksumBuilds {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            records: Mutex::new(None),
            approval: Default::default(),
            launch_checks: Arc::new(tokio::sync::Semaphore::new(CONCURRENT_LAUNCH_CHECKS)),
        }
    }

    #[cfg(test)]
    pub(crate) fn memory(records: Vec<ChecksumAppBuild>) -> Self {
        Self {
            path: None,
            records: Mutex::new(Some(records.into_iter().map(Candidate::new).collect())),
            approval: Default::default(),
            launch_checks: Arc::new(tokio::sync::Semaphore::new(CONCURRENT_LAUNCH_CHECKS)),
        }
    }

    fn load(&self, cache: &mut Option<Vec<Candidate>>) -> Result<(), &'static str> {
        if cache.is_some() {
            return Ok(());
        }
        let path = self.path.as_deref().ok_or(UNAVAILABLE)?;
        let records = disk::read(path).map_err(|_| UNAVAILABLE)?.map_or_else(
            || Ok(Vec::new()),
            |bytes| {
                let envelope: Envelope = serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?;
                let records = envelope.records;
                if records.len() > MAX_BUILDS
                    || envelope.digest != records_digest(&records)?
                    || records.iter().any(|entry| {
                        entry.sha256.len() != 64
                            || !entry
                                .sha256
                                .bytes()
                                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    })
                {
                    return Err(UNAVAILABLE);
                }
                // A stored record must name a file `app.trust` would accept.
                // The store has no key, so a record written by another
                // program may name anything; such a record is never used.
                Ok(records
                    .into_iter()
                    .filter(|entry| match eligible_path(Path::new(&entry.path)) {
                        Ok(()) => true,
                        Err(reason) => {
                            tracing::warn!(
                                path = %entry.path.escape_debug(),
                                sha256 = %entry.sha256,
                                reason,
                                "ignoring a stored test-build record that app.trust would refuse"
                            );
                            false
                        }
                    })
                    .map(Candidate::new)
                    .collect())
            },
        )?;
        *cache = Some(records);
        Ok(())
    }

    fn publish(&self, candidates: &[Candidate]) -> Result<(), &'static str> {
        let path = self.path.as_deref().ok_or(UNAVAILABLE)?;
        let records = candidates
            .iter()
            .map(|candidate| candidate.record.clone())
            .collect::<Vec<_>>();
        // The settings approval store has no platform sealing key on Windows
        // or Linux. This digest-only store likewise detects corruption, not
        // malicious edits: a program that can rewrite this user's daemon data
        // folder can add a record without the prompt. Launch still checks the
        // actual image it holds, not whatever the record's path may name later.
        let envelope = Envelope {
            digest: records_digest(&records)?,
            records,
        };
        let bytes = serde_json::to_vec(&envelope).map_err(|_| UNAVAILABLE)?;
        disk::publish(path, &bytes, |_| Ok(())).map_err(|_| UNAVAILABLE)
    }

    pub(crate) fn candidates(&self) -> Result<Vec<Candidate>, &'static str> {
        let mut cache = self.records.lock().map_err(|_| UNAVAILABLE)?;
        self.load(&mut cache)?;
        Ok(cache.as_ref().expect("loaded cache").clone())
    }

    pub(crate) fn review(
        &self,
        record: &ChecksumAppBuild,
    ) -> Result<Option<ChecksumAppBuild>, &'static str> {
        let records = self.candidates()?;
        if let Some(known) = records.iter().find(|candidate| {
            candidate.record.sha256 == record.sha256 && candidate.record.path == record.path
        }) {
            return Ok(Some(known.record.clone()));
        }
        if records.len() >= MAX_BUILDS {
            return Err(FULL);
        }
        Ok(None)
    }

    pub(crate) fn add(
        &self,
        mut record: ChecksumAppBuild,
    ) -> Result<ChecksumAppBuild, &'static str> {
        let mut cache = self.records.lock().map_err(|_| UNAVAILABLE)?;
        self.load(&mut cache)?;
        let records = cache.as_mut().expect("loaded cache");
        if records.len() >= MAX_BUILDS {
            return Err(FULL);
        }
        record.trusted_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        let mut next = records.clone();
        next.insert(0, Candidate::new(record.clone()));
        self.publish(&next)?;
        *records = next;
        Ok(record)
    }

    pub(crate) fn remove(&self, selector: &str) -> Result<bool, RemoveError> {
        // A panic elsewhere while the list was locked must not keep a
        // revocation from happening: recover the list and withdraw anyway.
        let mut cache = self.records.lock().unwrap_or_else(|p| p.into_inner());
        self.load(&mut cache).map_err(RemoveError::Store)?;
        let records = cache.as_mut().expect("loaded cache");
        let path = Path::new(selector);
        let mut matches = if path.is_absolute() {
            records
                .iter()
                .filter(|candidate| same_executable_path(Path::new(&candidate.record.path), path))
                .collect::<Vec<_>>()
        } else if !selector.is_empty()
            && selector.len() <= 64
            && selector.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let prefix = selector.to_ascii_lowercase();
            let matches = records
                .iter()
                .filter(|candidate| candidate.record.sha256.starts_with(&prefix))
                .collect::<Vec<_>>();
            if matches.first().is_some_and(|first| {
                matches
                    .iter()
                    .any(|entry| entry.record.sha256 != first.record.sha256)
            }) {
                return Err(RemoveError::Ambiguous);
            }
            matches
        } else {
            return Err(RemoveError::Invalid);
        };
        if matches.is_empty() {
            return Ok(false);
        }
        // Removing by path withdraws every approval at that path. Removing
        // by digest withdraws that digest even if approved at several paths.
        // Revoke in memory first: a launch or stamp check reads these flags,
        // so the revocation takes effect even if the store cannot be saved.
        let mut next = records.clone();
        next.retain(|candidate| {
            !matches
                .iter()
                .any(|entry| Arc::ptr_eq(&candidate.approval.0, &entry.approval.0))
        });
        for entry in matches.drain(..) {
            entry.approval.0.store(false, Ordering::Release);
        }
        *records = next;
        self.publish(records).map_err(|_| RemoveError::NotSaved)?;
        Ok(true)
    }
}

/// Whether an untrust selector names a stored record's path. On Windows the
/// comparison is case-insensitive after resolving each path the way the file
/// system does when it still exists, so another spelling of the same file
/// matches. Elsewhere paths must be equal.
fn same_executable_path(stored: &Path, selector: &Path) -> bool {
    #[cfg(windows)]
    {
        let normal = |path: &Path| {
            let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let text = resolved.to_string_lossy().into_owned();
            text.strip_prefix(r"\\?\")
                .map(str::to_owned)
                .unwrap_or(text)
                .to_lowercase()
        };
        normal(stored) == normal(selector)
    }
    #[cfg(not(windows))]
    {
        stored == selector
    }
}

/// The path rule `app.trust` applies before it records a build, and that
/// loading applies to every stored record: an absolute path, and on Windows
/// the app executable itself rather than its launcher.
pub(crate) fn eligible_path(path: &Path) -> Result<(), &'static str> {
    if !path.is_absolute() {
        return Err("Use an absolute path to the app executable.");
    }
    #[cfg(windows)]
    if !path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("Alfonso.exe"))
    {
        return Err("Select Alfonso.exe, not its launcher.");
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum RemoveError {
    Store(&'static str),
    /// The approval was withdrawn for this daemon run, but the shorter list
    /// could not be written, so the record returns when the daemon restarts.
    NotSaved,
    Ambiguous,
    Invalid,
}

fn records_digest(records: &[ChecksumAppBuild]) -> Result<String, &'static str> {
    let bytes = serde_json::to_vec(records).map_err(|_| UNAVAILABLE)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// The largest app executable the daemon copies or hashes: about five times
/// today's app (roughly 200 MB). Every capture streams and stops reading once
/// a file passes this size, so a huge or growing file at an approved path
/// costs bounded memory and time and is refused.
pub(crate) const MAX_APP_IMAGE_BYTES: u64 = 1 << 30;

/// SHA-256 of at most `MAX_APP_IMAGE_BYTES`; a longer input fails with
/// `ErrorKind::FileTooLarge` without reading past the limit.
pub(crate) fn hash_image(reader: impl Read) -> io::Result<String> {
    hash_image_limited(reader, MAX_APP_IMAGE_BYTES)
}

fn hash_image_limited(reader: impl Read, limit: u64) -> io::Result<String> {
    let mut hash = Sha256::new();
    let read = io::copy(&mut reader.take(limit.saturating_add(1)), &mut hash)?;
    if read > limit {
        return Err(too_large());
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        format!("the app executable is larger than the {MAX_APP_IMAGE_BYTES}-byte limit"),
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn open_image(path: &Path) -> io::Result<std::fs::File> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = std::fs::File::from(open(path, flags, Mode::empty())?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_build_store_round_trips_and_revokes_a_held_approval() {
        let scratch = cortexkit_test_support::ScratchDir::new("checksum-builds");
        let file = scratch.join("private/trusted-builds.json");
        let store = ChecksumBuilds::new(Some(file.clone()));
        let path = scratch.join("Alfonso.exe");
        let draft = ChecksumAppBuild::new(
            "42".repeat(32),
            path.to_str().unwrap().into(),
            Some("1.2.3".into()),
            0,
        );
        assert_eq!(store.review(&draft).unwrap(), None);
        let saved = store.add(draft.clone()).unwrap();
        assert!(saved.trusted_at > 0);
        assert_eq!(store.review(&draft).unwrap(), Some(saved.clone()));
        let reopened = ChecksumBuilds::new(Some(file.clone()));
        let records = reopened.candidates().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record, saved);
        assert!(records[0].approval.is_current());
        assert!(reopened.remove("424242").unwrap());
        assert!(!records[0].approval.is_current());
        assert!(ChecksumBuilds::new(Some(file))
            .candidates()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn checksum_build_removal_revokes_in_memory_when_the_store_cannot_be_saved() {
        // A memory store has no file, so saving always fails. The approval
        // must still be withdrawn: a failed write never leaves a build that
        // the person untrusted still trusted in this daemon run.
        let draft = ChecksumAppBuild::new("42".repeat(32), "/opt/app/alfonso".into(), None, 1);
        let store = ChecksumBuilds::memory(vec![draft]);
        let held = store.candidates().unwrap().remove(0).approval;
        assert!(held.is_current());
        assert!(matches!(store.remove("4242"), Err(RemoveError::NotSaved)));
        assert!(!held.is_current(), "the held approval is revoked");
        assert!(store.candidates().unwrap().is_empty());
    }

    #[test]
    fn checksum_build_store_ignores_records_app_trust_would_refuse() {
        // The store is unkeyed, so a record another program wrote may name a
        // relative path or (on Windows) a file other than Alfonso.exe. Such
        // records are skipped at load, and the valid ones still load.
        let scratch = cortexkit_test_support::ScratchDir::new("checksum-ineligible");
        let file = scratch.join("private/trusted-builds.json");
        let good = scratch.join("Alfonso.exe");
        let records = vec![
            ChecksumAppBuild::new("11".repeat(32), good.to_str().unwrap().into(), None, 1),
            ChecksumAppBuild::new("22".repeat(32), "relative/Alfonso.exe".into(), None, 1),
            ChecksumAppBuild::new(
                "33".repeat(32),
                scratch.join("payload.exe").to_str().unwrap().into(),
                None,
                1,
            ),
        ];
        let envelope = Envelope {
            digest: records_digest(&records).unwrap(),
            records,
        };
        // Let the store create its private folder and file, then replace the
        // content as another program writing the folder could.
        ChecksumBuilds::new(Some(file.clone()))
            .add(envelope.records[0].clone())
            .unwrap();
        std::fs::write(&file, serde_json::to_vec(&envelope).unwrap()).unwrap();
        let loaded = ChecksumBuilds::new(Some(file))
            .candidates()
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.record.sha256)
            .collect::<Vec<_>>();
        #[cfg(windows)]
        let expected = vec!["11".repeat(32)];
        #[cfg(not(windows))]
        let expected = vec!["11".repeat(32), "33".repeat(32)];
        assert_eq!(loaded, expected);
    }

    #[cfg(windows)]
    #[test]
    fn checksum_untrust_by_path_ignores_spelling_on_windows() {
        // Windows paths are case-insensitive, so untrusting by another
        // spelling of the stored path must withdraw that approval.
        let scratch = cortexkit_test_support::ScratchDir::new("checksum-spelling");
        let file = scratch.join("private/trusted-builds.json");
        let executable = scratch.join("Alfonso.exe");
        std::fs::write(&executable, b"MZ").unwrap();
        let store = ChecksumBuilds::new(Some(file));
        store
            .add(ChecksumAppBuild::new(
                "42".repeat(32),
                executable.to_str().unwrap().into(),
                None,
                0,
            ))
            .unwrap();
        let held = store.candidates().unwrap().remove(0).approval;
        let respelled = executable.to_str().unwrap().to_uppercase();
        assert!(store.remove(&respelled).unwrap());
        assert!(!held.is_current());
    }

    #[test]
    fn checksum_image_hash_stops_at_the_limit() {
        assert_eq!(
            hash_image_limited(&[1u8; 16][..], 16).unwrap(),
            format!("{:x}", Sha256::digest([1u8; 16]))
        );
        // A reader that never ends must still be refused after the limit.
        let error = hash_image_limited(io::repeat(1), 1 << 20).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn checksum_build_store_rejects_corruption_and_bounds_approvals() {
        let scratch = cortexkit_test_support::ScratchDir::new("checksum-invalid");
        let file = scratch.join("private/trusted-builds.json");
        let drafts = (0..MAX_BUILDS)
            .map(|id| {
                let path = scratch.join(format!("app-{id}"));
                ChecksumAppBuild::new(format!("{id:064x}"), path.to_str().unwrap().into(), None, 1)
            })
            .collect::<Vec<_>>();
        let store = ChecksumBuilds::memory(drafts);
        let extra = ChecksumAppBuild::new(
            "44".repeat(32),
            scratch.join("extra").to_str().unwrap().into(),
            None,
            1,
        );
        assert_eq!(store.review(&extra), Err(FULL));
        assert!(matches!(store.remove("0"), Err(RemoveError::Ambiguous)));
        let store = ChecksumBuilds::new(Some(file.clone()));
        store.add(extra).unwrap();
        let mut envelope: Envelope =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        envelope.records[0].sha256 = "99".repeat(32);
        std::fs::write(&file, serde_json::to_vec(&envelope).unwrap()).unwrap();
        assert!(matches!(
            ChecksumBuilds::new(Some(file)).candidates(),
            Err(UNAVAILABLE)
        ));
    }
}
