//! Which releases of the service itself may replace the running one without a
//! question. The lists and the withdrawal rule are those of
//! [`release_rule`](super::release_rule); only the floor differs, because no
//! approved generation names the service: it is the version that runs.

use super::*;
use crate::program_origin::kept_lists::KeptLists;
use std::sync::atomic::Ordering;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    crate::program_origin::kept_lists::ReleaseRule, semver::Version, std::path::Path,
    subc_control::upgrade_in_place::release_refusals as refusals,
};

/// The part and the program of the service in a release list.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const COMPONENT: &str = "core";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const PROGRAM: &str = "ck-subc";

impl RuntimeOwner {
    /// Remember the newest list that this service has seen. Without settings
    /// approval no store on disk does. Somebody who deletes that list can't
    /// bring back an older one while the service runs.
    pub(super) fn note_newest_list(&self, lists: &KeptLists) -> u64 {
        let newest = lists.newest_ms().unwrap_or(0);
        self.newest_list_ms
            .fetch_max(newest, Ordering::Relaxed)
            .max(newest)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RuntimeOwner {
    /// Whether the file with this digest is a release that may replace the
    /// service, which has the version `running`. `comes_back` says that it is
    /// the program that handed over to this one. `Ok` names the release.
    pub(crate) fn service_release(
        &self,
        sha256: &str,
        running: &str,
        comes_back: bool,
    ) -> std::result::Result<String, &'static str> {
        let lists = release_rule::kept_lists();
        let stored = match self.release_rule() {
            ReleaseRule::Pointer => 0,
            ReleaseRule::Lists { seen_ms } => seen_ms,
        };
        judge(
            &lists,
            stored.max(self.note_newest_list(&lists)),
            sha256,
            running,
            comes_back,
        )
        .map(|version| format!("{COMPONENT} {version}"))
    }

    pub(crate) fn newest_list_ms(&self) -> &std::sync::Arc<std::sync::atomic::AtomicU64> {
        &self.newest_list_ms
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn judge(
    lists: &KeptLists,
    seen_ms: u64,
    sha256: &str,
    running: &str,
    comes_back: bool,
) -> std::result::Result<Version, &'static str> {
    let current = lists.current(seen_ms).ok_or(refusals::NO_CURRENT_LIST)?;
    // By the name in the list, not by the name at the startup path: whoever
    // starts a service from a renamed file would choose it otherwise.
    let version = lists
        .find(Path::new(PROGRAM), sha256)
        .filter(|listed| listed.component == COMPONENT)
        .and_then(|listed| listed.version)
        .ok_or(refusals::NOT_LISTED)?;
    if !current.admit(COMPONENT, &version) {
        return Err(refusals::WITHDRAWN);
    }
    // The same version doesn't count as newer. Going from a release to itself
    // again and again would be endless tries at swapping the file.
    let newer =
        Version::parse(running).is_ok_and(|running| version.cmp_precedence(&running).is_gt());
    if !newer && !comes_back {
        return Err(refusals::NOT_NEWER);
    }
    Ok(version)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "service_release_tests.rs"]
mod tests;
