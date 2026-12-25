//! Starts of modules and the owner's lock.
//!
//! A start needs the owner's state three times: before it reads the program,
//! before the process is made, and once more right before that. Others hold the
//! state only for moments, so a start waits for its turn instead of giving up.
//! Everybody who waits for the state is served in the order they came. A plain
//! mutex promises no order, and a start could wait for good behind others that
//! come back again and again.
//!
//! The wait is limited, and a start waits only while it holds no other lock.
//! Nothing that the holder of the state needs can then depend on the start.

use std::collections::BTreeSet;
use std::sync::{Condvar, MutexGuard, TryLockError};

use super::*;
use crate::config_gate::capture::ProgramReads;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

/// How long a start waits each time before it is put off.
const START_OWNER_WAIT: Duration = Duration::from_secs(5);
/// Whoever is first in the queue has at most callers beside it that take the
/// state without waiting, so it looks this often whether the state is free.
const LOOK: Duration = Duration::from_millis(1);
/// A start that is put off for this long says so.
const PUT_OFF_NOTICE: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(2);
/// Without a new try for this long, the next one begins a new count.
const FORGOTTEN: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct StartAttempts {
    turns: Turns,
    modules: Mutex<HashMap<String, StartAttempt>>,
    #[cfg(test)]
    prepared: AtomicUsize,
    /// Why starts were put off, in order.
    #[cfg(test)]
    reasons: Mutex<Vec<String>>,
}

/// What is kept about a module's start until it succeeds.
#[derive(Default)]
struct StartAttempt {
    reads: ProgramReads,
    put_off: Option<PutOff>,
}

struct PutOff {
    since: tokio::time::Instant,
    last: tokio::time::Instant,
    tries: u32,
    reason: String,
    logged: bool,
    /// The process was made. The service can still end it before it signs in,
    /// and start the module once more.
    made: bool,
}

/// The queue in front of the owner's state.
#[derive(Default)]
struct Turns {
    queue: Mutex<Queue>,
    moved: Condvar,
}

#[derive(Default)]
struct Queue {
    next: u64,
    waiting: BTreeSet<u64>,
}

/// The first place in the queue. The next one moves up when it's dropped, which
/// is as soon as the state is taken.
pub(super) struct Turn<'a> {
    turns: &'a Turns,
    ticket: u64,
}

impl Turns {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        // Both members are changed in one step each.
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Wait to be the first. `None` when that takes longer than until `until`.
    fn wait(&self, until: Option<Instant>) -> Option<Turn<'_>> {
        let mut queue = self.queue();
        let ticket = queue.next;
        queue.next += 1;
        queue.waiting.insert(ticket);
        // Leaves the queue also when the wait ends in vain. Declared after
        // `queue`, whose guard is given away below before this can be dropped.
        let turn = Turn {
            turns: self,
            ticket,
        };
        while queue.waiting.first() != Some(&ticket) {
            queue = match until {
                None => self
                    .moved
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        drop(queue);
                        return None;
                    }
                    self.moved
                        .wait_timeout(queue, left)
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .0
                }
            };
        }
        drop(queue);
        Some(turn)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.turns.queue().waiting.remove(&self.ticket);
        self.turns.moved.notify_all();
    }
}

impl RuntimeOwner {
    /// Called before a wait for the owner's state that isn't a start.
    pub(super) fn turn(&self) -> Turn<'_> {
        self.starts
            .turns
            .wait(None)
            .expect("a wait without an end isn't given up")
    }

    /// The owner's state for a start, or `None` when it's busy. `wait` says that
    /// the caller is on a thread that may block, and holds no other lock.
    fn state_for_start(&self, wait: bool) -> Result<Option<MutexGuard<'_, OwnerState>>> {
        crate::forwarding::assert_forwarding_unlocked("the configuration owner's state");
        let until = Instant::now() + START_OWNER_WAIT;
        let _turn = if wait {
            let Some(turn) = self.starts.turns.wait(Some(until)) else {
                return Ok(None);
            };
            Some(turn)
        } else {
            None
        };
        loop {
            match self.inner.try_lock() {
                Ok(state) => return Ok(Some(state)),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(GateError::new(
                        "config_unavailable",
                        "configuration owner is poisoned",
                    ))
                }
                Err(TryLockError::WouldBlock) if wait && Instant::now() < until => {
                    std::thread::sleep(LOOK);
                }
                Err(TryLockError::WouldBlock) => return Ok(None),
            }
        }
    }

    #[cfg_attr(test, track_caller)]
    pub(super) fn lock_for_start(&self, wait: bool) -> Result<OwnerGuard<'_>> {
        let state = self.state_for_start(wait)?.ok_or_else(|| {
            GateError::new(
                "config_delivery_deferred",
                "configuration publication is busy",
            )
        })?;
        Ok(OwnerGuard::new(state, self))
    }

    /// The full authority check and the reservation ran before. Look only
    /// whether that exact start is still the approved one. `None` when the
    /// owner is busy, with `wait` after the usual limit.
    pub(crate) fn delivery_launch_current(
        &self,
        spawn: &DeliverySpawn,
        active: bool,
        wait: bool,
    ) -> Result<Option<bool>> {
        Ok(self.state_for_start(wait)?.map(|state| {
            admission::AdmissionCache::from_state(&state)
                .spawn_generation(spawn.module())
                .is_ok_and(|generation| generation == spawn.generation())
                && state.delivery.is_next_spawn(spawn, active)
        }))
    }

    /// What earlier tries of the same start have read of the program's files.
    pub(super) fn program_reads(&self, module: &str) -> ProgramReads {
        #[cfg(test)]
        self.starts.prepared.fetch_add(1, SeqCst);
        let mut modules = lock_modules(&self.starts.modules);
        let reads = &modules.entry(module.to_owned()).or_default().reads;
        reads.begin_try();
        reads.clone()
    }

    /// A start of `module` was put off and is tried again.
    pub(crate) fn start_put_off(&self, module: &str, reason: &str) {
        #[cfg(test)]
        self.starts
            .reasons
            .lock()
            .unwrap()
            .push(format!("{module}: {reason}"));
        let now = tokio::time::Instant::now();
        let mut modules = lock_modules(&self.starts.modules);
        let attempt = modules.entry(module.to_owned()).or_default();
        let put_off = match &mut attempt.put_off {
            Some(put_off) if now.duration_since(put_off.last) < FORGOTTEN => put_off,
            put_off => put_off.insert(PutOff {
                since: now,
                last: now,
                tries: 0,
                reason: String::new(),
                logged: false,
                made: false,
            }),
        };
        put_off.made = false;
        put_off.last = now;
        put_off.tries = put_off.tries.saturating_add(1);
        reason.clone_into(&mut put_off.reason);
        let waited = now.duration_since(put_off.since);
        if waited >= PUT_OFF_NOTICE && !put_off.logged {
            put_off.logged = true;
            tracing::warn!(
                module_id = module,
                tries = put_off.tries,
                waited_ms = waited.as_millis() as u64,
                reason,
                "the module still waits for its start"
            );
        }
    }

    /// The process of `module` was made. If the service ends it soon, that counts
    /// as one more try of the same start.
    pub(crate) fn start_made(&self, module: &str) {
        let mut modules = lock_modules(&self.starts.modules);
        let Some(attempt) = modules.remove(module) else {
            return;
        };
        if let Some(mut put_off) = attempt.put_off {
            put_off.made = true;
            let attempt = StartAttempt {
                put_off: Some(put_off),
                ..StartAttempt::default()
            };
            modules.insert(module.to_owned(), attempt);
        }
    }

    /// The start failed for a reason of its own.
    pub(crate) fn start_settled(&self, module: &str) {
        lock_modules(&self.starts.modules).remove(module);
    }

    /// The pause before the next try grows.
    pub(crate) fn start_retry_delay(&self, module: &str) -> Duration {
        let tries = lock_modules(&self.starts.modules)
            .get(module)
            .and_then(|attempt| attempt.put_off.as_ref())
            .map_or(1, |put_off| put_off.tries);
        FIRST_RETRY
            .saturating_mul(1 << tries.saturating_sub(1).min(8))
            .min(LAST_RETRY)
    }

    /// Why `module` still waits for its start, once it has waited for long.
    pub(crate) fn long_put_off(&self, module: &str) -> Option<String> {
        let now = tokio::time::Instant::now();
        lock_modules(&self.starts.modules)
            .get(module)
            .and_then(|attempt| attempt.put_off.as_ref())
            .filter(|put_off| {
                !put_off.made
                    && now.duration_since(put_off.since) >= PUT_OFF_NOTICE
                    && now.duration_since(put_off.last) < FORGOTTEN
            })
            .map(|put_off| put_off.reason.clone())
    }

    /// How many starts were tried since the owner exists.
    // Only the Unix tests need it.
    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn start_tries_for_test(&self) -> usize {
        self.starts.prepared.load(SeqCst)
    }

    // Only the Unix tests need it.
    #[cfg(test)]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn put_off_reasons_for_test(&self) -> Vec<String> {
        self.starts.reasons.lock().unwrap().clone()
    }
}

// Every entry is replaced as a whole, so a panic leaves nothing half done.
fn lock_modules(
    modules: &Mutex<HashMap<String, StartAttempt>>,
) -> std::sync::MutexGuard<'_, HashMap<String, StartAttempt>> {
    modules
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
