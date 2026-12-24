//! Reuse of the operator app's static bundle-seal verdict between identity
//! checks.
//!
//! Checking a stamped macOS operator app validates the live process and then
//! its whole sealed bundle on disk, hashing every resource. The first look at
//! a connection, route binds, `connection.describe`, operator shortcuts and
//! settings review each need that check, and for a large app the static part
//! costs a large share of a core.
//! This cache keeps the static verdict of the last successful full check and
//! lets `subc_os` reuse it while the bundle's fingerprint is unchanged.
//!
//! Why reuse is safe: the fingerprint covers the device, inode, size, times
//! and link target of every entry in the bundle, including the ctime, which
//! the kernel sets on any content or metadata change and which a same-user
//! program cannot set back. `subc_os` stores a verdict only when the bundle
//! was unchanged across the whole verification and for two seconds before it,
//! and reuses one only for the same running code (cdhash). The dynamic check
//! of the live process, and the trust and floor decisions made by the caller,
//! run on every call. A verdict also expires after [`MAX_AGE`], and is keyed
//! on the rule that produced it, including the dev-build revocation revision,
//! so untrusting a build never reuses a verdict from before.

use super::{dev_builds, meets_release_floor};
use semver::Version;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use subc_os::local_peer::{BundleFingerprint, SealVerdicts, SignedAppBundle};

/// How long a kept verdict may be reused, even for an unchanged bundle.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// Kept verdicts across all connections; the oldest is evicted first.
const CAPACITY: usize = 8;

/// Everything a stamp check compares besides the disk seal itself. A verdict
/// is reused only for an equal rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SealRule {
    Release {
        requirement: &'static str,
        floor: Version,
    },
    /// Not the build's cdhash: at the first look at a connection it isn't
    /// known yet. `subc_os` reuses a verdict only for the running code it
    /// describes, and every caller asks afterwards whether that build is
    /// trusted.
    Dev {
        identifier: &'static str,
        revocation_revision: u64,
    },
}

impl SealRule {
    /// Whether the verdict passes this rule's own comparison. A release below
    /// the floor never becomes a stamp, so its verdict isn't kept.
    fn admits(&self, verdict: &SignedAppBundle) -> bool {
        match self {
            Self::Release { floor, .. } => {
                meets_release_floor(verdict.short_version.as_deref(), floor)
            }
            Self::Dev { .. } => true,
        }
    }
}

struct Entry {
    rule: SealRule,
    bundle: PathBuf,
    fingerprint: BundleFingerprint,
    verdict: SignedAppBundle,
    /// When the check that produced the verdict began.
    checked: Instant,
}

pub(crate) struct SealVerdictCache {
    entries: Mutex<VecDeque<Entry>>,
    capacity: usize,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    #[cfg(test)]
    full_checks: std::sync::atomic::AtomicUsize,
}

impl SealVerdictCache {
    fn new(capacity: usize, clock: Box<dyn Fn() -> Instant + Send + Sync>) -> Self {
        Self {
            entries: Mutex::default(),
            capacity,
            clock,
            #[cfg(test)]
            full_checks: Default::default(),
        }
    }

    /// The one cache the daemon's stamp checks share.
    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<SealVerdictCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(CAPACITY, Box::new(Instant::now)))
    }

    /// The verdict store for one check under `rule`.
    pub(super) fn lookup(&self, rule: SealRule) -> Lookup<'_> {
        Lookup {
            cache: self,
            rule,
            started: (self.clock)(),
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, VecDeque<Entry>> {
        self.entries.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(test)]
    pub(super) fn for_test(
        capacity: usize,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self::new(capacity, Box::new(clock))
    }

    /// How many full static verifications checks through this cache began.
    #[cfg(test)]
    pub(super) fn full_checks(&self) -> usize {
        self.full_checks.load(std::sync::atomic::Ordering::Relaxed)
    }
}

pub(super) struct Lookup<'a> {
    cache: &'a SealVerdictCache,
    rule: SealRule,
    started: Instant,
}

impl SealVerdicts for Lookup<'_> {
    fn reuse(&mut self, bundle: &Path, fingerprint: &BundleFingerprint) -> Option<SignedAppBundle> {
        let mut entries = self.cache.entries();
        entries.retain(|entry| self.started.saturating_duration_since(entry.checked) < MAX_AGE);
        entries
            .iter()
            .find(|entry| {
                entry.rule == self.rule
                    && entry.bundle == bundle
                    && entry.fingerprint == *fingerprint
            })
            .map(|entry| entry.verdict.clone())
    }

    fn store(&mut self, bundle: &Path, fingerprint: BundleFingerprint, verdict: &SignedAppBundle) {
        if !self.rule.admits(verdict) || self.cache.capacity == 0 {
            return;
        }
        let mut entries = self.cache.entries();
        entries.retain(|entry| entry.rule != self.rule || entry.bundle != bundle);
        while entries.len() >= self.cache.capacity {
            entries.pop_front();
        }
        entries.push_back(Entry {
            rule: self.rule.clone(),
            bundle: bundle.into(),
            fingerprint,
            verdict: verdict.clone(),
            checked: self.started,
        });
    }

    fn verifying(&mut self, bundle: &Path) {
        // A full check replaces the kept verdict for this rule and bundle: it
        // either stores a fresh one or shows the old one no longer applies.
        self.cache
            .entries()
            .retain(|entry| entry.rule != self.rule || entry.bundle != bundle);
        #[cfg(test)]
        self.cache
            .full_checks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The rule for a dev build. The revocation revision makes any untrust since
/// the verdict was kept force a full check.
pub(super) fn dev_rule(trusted_builds: &dev_builds::TrustedBuilds) -> SealRule {
    SealRule::Dev {
        identifier: dev_builds::IDENTIFIER,
        revocation_revision: trusted_builds.revocation_revision(),
    }
}

#[cfg(test)]
mod tests;
