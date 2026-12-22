//! When the daemon's list of live processes can be incomplete because the daemon was
//! upgraded in place.
//!
//! An in-place upgrade replaces the daemon while ck-bus and the modules it carries keep
//! running. The new daemon publishes its connection file before it has taken over every
//! carried module, so for a while its spawn snapshot can lack a module whose process, and
//! whose credential, are perfectly alive. Read as "gone", that absence would revoke the
//! credential of a running module.
//!
//! The daemon takes over each carried module before the deadline it announced in
//! `module.upgrading`, or ends it. Until that deadline has passed, a module the snapshot
//! does not list is unknown, not gone. A module it does list is live as usual: a carried
//! process keeps its spawn generation.

use std::{
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use tokio::time::Instant;

/// How long past the announced deadline the snapshot is still treated as incomplete. The
/// daemon and ck-bus each turn the wall-clock deadline into their own timer, and the
/// daemon lists a module only after it has finished installing it.
pub const SETTLE_MARGIN: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
struct State {
    announced: u64,
    settles_at: Option<Instant>,
}

/// Shared by the handler that receives the daemon's notice and by every reader of the
/// spawn snapshot.
#[derive(Debug, Default)]
pub struct UpgradeWindow {
    state: Mutex<State>,
}

impl UpgradeWindow {
    /// Records the daemon's upgrade notice. `deadline` is when carried modules must have
    /// reconnected.
    pub fn announce(&self, deadline: Instant) {
        let mut state = self.state();
        state.announced += 1;
        state.settles_at = Some(deadline + SETTLE_MARGIN);
    }

    /// Whether a module missing from the spawn snapshot may still be running.
    pub fn is_open(&self) -> bool {
        self.state()
            .settles_at
            .is_some_and(|settles_at| Instant::now() < settles_at)
    }

    /// How many upgrades have been announced to this process. A spawn stream opened at a
    /// lower count belongs to a daemon that has been replaced since.
    pub fn announced(&self) -> u64 {
        self.state().announced
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_window_opens_at_the_notice_and_closes_after_the_deadline_and_margin() {
        let window = UpgradeWindow::default();
        assert!(!window.is_open());
        assert_eq!(window.announced(), 0);

        window.announce(Instant::now() + Duration::from_secs(30));
        assert_eq!(window.announced(), 1);
        tokio::time::advance(Duration::from_secs(30) + SETTLE_MARGIN - Duration::from_millis(1))
            .await;
        assert!(window.is_open());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!window.is_open());

        // A second upgrade opens it again.
        window.announce(Instant::now() + Duration::from_secs(30));
        assert_eq!(window.announced(), 2);
        assert!(window.is_open());
    }
}
