//! The latest `iat` in any user JWT this computer's ck-bus has signed: how far back a
//! revocation has to reach.
//!
//! nats-server refuses a revoked key's JWT only if its `iat` isn't later than the time in
//! the revocation. A JWT that was signed while the clock was ahead has an `iat` that is
//! later than "now" once the clock is put right, and a revocation dated "now" would leave
//! it valid. So revocations are dated with this time while the clock is behind it.
//!
//! One time for all keys, because nothing else knows the `iat` of every JWT: the census
//! keeps no time, and a renewal signs a new `iat` without rewriting it. A cutoff later than
//! a key's own last `iat` does no harm, because a revoked key is never signed again. It
//! only stays in the account JWT until the clock is past it.

use std::{io, sync::Mutex};

use serde_json::json;

/// Writes the time to disk.
pub type Save = Box<dyn Fn(i64) -> io::Result<()> + Send + Sync>;

#[derive(Default)]
pub struct LatestIssue(Mutex<State>);

#[derive(Default)]
struct State {
    latest: i64,
    save: Option<Save>,
    /// The last write failed, and the log says so.
    unsaved: bool,
}

impl LatestIssue {
    /// Goes on from the time that an earlier process recorded, and has later ones saved.
    pub fn keep(&self, recorded: i64, save: Save) {
        let mut state = self.lock();
        state.latest = state.latest.max(recorded);
        state.save = Some(save);
    }

    /// Call it before a JWT with this `iat` is signed, so that no JWT exists whose time
    /// isn't known here.
    ///
    /// A failed write doesn't stop the signing: without new JWTs the whole bus would stop
    /// within minutes on a full disk. Until this process ends its revocations are right
    /// all the same, and each later JWT tries the write again.
    pub fn note(&self, issued_at: i64) {
        let mut state = self.lock();
        if issued_at > state.latest {
            state.latest = issued_at;
        } else if !state.unsaved {
            return;
        }
        let latest = state.latest;
        match state.save.as_ref().map_or(Ok(()), |save| save(latest)) {
            Ok(()) => state.unsaved = false,
            Err(error) if !state.unsaved => {
                state.unsaved = true;
                super::renewal::log_event(
                    "ckbus.credentials.latest_issue_unwritten",
                    json!({ "level": "WARN", "reason": error.to_string() }),
                );
            }
            Err(_) => {}
        }
    }

    /// The time to revoke a key at: it covers every JWT this computer signed so far.
    pub fn cutoff(&self, now: i64) -> i64 {
        now.max(self.lock().latest)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // Every mutation is one assignment, so a poisoned state is still whole.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[test]
    fn the_cutoff_follows_the_clock_and_never_falls_below_a_signed_time() {
        let latest = LatestIssue::default();
        assert_eq!(latest.cutoff(1_000), 1_000);
        latest.note(8_200);
        assert_eq!(latest.cutoff(1_000), 8_200, "the clock was set back");
        latest.note(1_100);
        assert_eq!(latest.cutoff(1_100), 8_200, "an earlier JWT is still out");
        assert_eq!(latest.cutoff(9_000), 9_000);
    }

    #[test]
    fn a_later_process_knows_the_time_and_a_failed_write_is_made_up_for() {
        let disk = Arc::new(Mutex::new(8_200));
        let full = Arc::new(AtomicBool::new(true));
        let latest = LatestIssue::default();
        let (saved, failing) = (disk.clone(), full.clone());
        latest.keep(
            8_200,
            Box::new(move |at| {
                if failing.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                *saved.lock().unwrap() = at;
                Ok(())
            }),
        );
        assert_eq!(latest.cutoff(1_000), 8_200);
        latest.note(9_000);
        assert_eq!(
            latest.cutoff(1_000),
            9_000,
            "known although it isn't written"
        );
        assert_eq!(*disk.lock().unwrap(), 8_200);
        full.store(false, Ordering::Relaxed);
        // The clock went back meanwhile, so this JWT alone would be no reason to write.
        latest.note(1_000);
        assert_eq!(*disk.lock().unwrap(), 9_000);
    }
}
