//! When this daemon still lets a published release replace it without asking.
//!
//! A program of the same user can swap the file between the last check and the
//! exec, and each unasked upgrade is one try at that. So a try that the last
//! check caught ends unasked upgrades until a cold start, and only a few may
//! succeed in a day. The daemon passes both on when it hands over, because an
//! upgrade would otherwise reset them.

use super::{HexBytes, ReleaseChain};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use subc_control::upgrade_in_place::release_refusals;

/// How many releases may replace the daemon without a question within
/// [`WINDOW_MS`]: an update, its undo and one more.
const LIMIT: usize = 3;
const WINDOW_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Default)]
pub(crate) struct Releases {
    unasked_at_ms: Vec<u64>,
    last_check_failed: Mutex<bool>,
    /// The date of the newest release list this daemon has seen. The settings
    /// owner raises it.
    newest_list_ms: Arc<AtomicU64>,
    /// The program that handed over to this one. It is undoing the update when
    /// it comes back.
    replaced: Option<HexBytes<32>>,
}

/// The clock that counts sleep. It goes on across an exec, and setting the
/// computer's time doesn't change it.
fn now_ms() -> u64 {
    u64::try_from(subc_uptime::suspend_inclusive_now().as_millis()).unwrap_or(u64::MAX)
}

impl Releases {
    /// `handover` is what the previous daemon left: its chain, if it kept one,
    /// and the digest of its program.
    pub(crate) fn new(
        newest_list_ms: Arc<AtomicU64>,
        handover: Option<(Option<ReleaseChain>, HexBytes<32>)>,
    ) -> Self {
        let (chain, replaced) = handover.unzip();
        let chain = chain.flatten().unwrap_or_default();
        newest_list_ms.fetch_max(chain.newest_list_ms, Ordering::Relaxed);
        Self {
            unasked_at_ms: chain.unasked_at_ms,
            last_check_failed: Mutex::new(chain.last_check_failed),
            newest_list_ms,
            replaced,
        }
    }

    pub(super) fn last_check_failed(&self) {
        *self
            .last_check_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = true;
        tracing::warn!(
            "another program was at the startup path at the last check before the upgrade; releases aren't taken without a question until this service starts again"
        );
    }

    pub(crate) fn replaced(&self) -> Option<HexBytes<32>> {
        self.replaced
    }

    /// Why no release is taken now, whatever it is.
    pub(crate) fn refusal(&self) -> Option<&'static str> {
        self.refusal_at(now_ms())
    }

    fn refusal_at(&self, now_ms: u64) -> Option<&'static str> {
        if *self
            .last_check_failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return Some(release_refusals::LAST_CHECK_FAILED);
        }
        (self.recent(now_ms).count() >= LIMIT).then_some(release_refusals::TOO_MANY)
    }

    fn recent(&self, now_ms: u64) -> impl Iterator<Item = u64> + '_ {
        self.unasked_at_ms
            .iter()
            .copied()
            .filter(move |at| now_ms.saturating_sub(*at) < WINDOW_MS)
    }

    /// What the next daemon has to know, once an upgrade started now succeeds.
    pub(super) fn chain_after(&self, unasked: bool) -> ReleaseChain {
        self.chain_after_at(unasked, now_ms())
    }

    fn chain_after_at(&self, unasked: bool, now_ms: u64) -> ReleaseChain {
        ReleaseChain {
            unasked_at_ms: self
                .recent(now_ms)
                .chain(unasked.then_some(now_ms))
                .collect(),
            last_check_failed: *self
                .last_check_failed
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
            newest_list_ms: self.newest_list_ms.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon that takes over from `old` with an upgrade at `now_ms`.
    fn next(old: &Releases, unasked: bool, now_ms: u64) -> Releases {
        Releases::new(
            Arc::default(),
            Some((Some(old.chain_after_at(unasked, now_ms)), HexBytes([1; 32]))),
        )
    }

    /// An update and its undo, again and again: each step alone is allowed, and
    /// together they would be endless tries at swapping the file.
    #[test]
    fn going_back_and_forth_without_a_question_ends_after_three_upgrades_in_a_day() {
        let hour = 60 * 60 * 1000;
        let mut daemon = Releases::default();
        for step in 0..3 {
            assert_eq!(daemon.refusal_at(step * hour), None, "step {step}");
            daemon = next(&daemon, true, step * hour);
        }
        let too_many = Some(release_refusals::TOO_MANY);
        assert_eq!(daemon.refusal_at(3 * hour), too_many);
        // An upgrade that the person confirmed neither counts nor resets.
        daemon = next(&daemon, false, 4 * hour);
        assert_eq!(daemon.refusal_at(23 * hour), too_many);
        assert_eq!(daemon.refusal_at(24 * hour), None);
        assert_eq!(Releases::default().refusal_at(3 * hour), None);
    }

    #[test]
    fn a_failed_last_check_outlives_every_upgrade_until_a_cold_start() {
        let daemon = Releases::default();
        daemon.last_check_failed();
        let failed = Some(release_refusals::LAST_CHECK_FAILED);
        assert_eq!(daemon.refusal_at(0), failed);
        let daemon = next(&next(&daemon, false, 1), false, 2);
        assert_eq!(daemon.refusal_at(100 * WINDOW_MS), failed);
    }

    #[test]
    fn a_daemon_without_a_chain_of_its_predecessor_starts_at_zero_but_knows_its_program() {
        let daemon = Releases::new(Arc::default(), Some((None, HexBytes([9; 32]))));
        assert_eq!(daemon.refusal_at(0), None);
        assert_eq!(daemon.replaced(), Some(HexBytes([9; 32])));
    }
}
