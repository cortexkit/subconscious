//! The slots a connection takes until it has proven the connection key.
//!
//! A pool has a fixed number of slots. A connection that finds none free waits
//! in line, first come, first served. When someone is in line and the oldest
//! holder has kept its slot for [`EVICTABLE_AFTER`] without finishing its
//! handshake, that holder loses the slot to the connection at the head of the
//! line. With nobody in line, no holder is ever disturbed.
//!
//! The pool only does the bookkeeping. Each connection's own task watches
//! [`HandshakeSlot::evicted`] and closes its stream, so nothing here waits while
//! the lock is held.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{sleep_until, Instant},
};

/// How long a connection keeps its slot undisturbed. Programs that all start at
/// once finish their handshakes well within it, even on a busy computer.
pub(super) const EVICTABLE_AFTER: Duration = Duration::from_millis(500);

/// One pool of handshake slots.
pub(super) struct HandshakeSlots {
    limit: usize,
    state: Mutex<State>,
}

/// Ids rise with arrival, and slots are granted in arrival order, so the first
/// entry of each map is its oldest. Every operation on them is O(log n).
#[derive(Default)]
struct State {
    next_id: u64,
    holders: BTreeMap<u64, Holder>,
    line: BTreeMap<u64, Arc<Signals>>,
    /// The connection last told that it is at the head of the line. Only the
    /// head runs a timer, so a long line costs no more wake-ups than a short one.
    head: Option<u64>,
}

struct Holder {
    since: Instant,
    signals: Arc<Signals>,
}

/// Each `Notify` keeps a notification that arrives before anyone waits for it.
#[derive(Default)]
struct Signals {
    /// The connection got its slot or came to the head of the line.
    moved: Notify,
    evicted: Notify,
}

enum Position {
    /// The connection has, or had, its slot.
    Granted,
    /// Next in line. The oldest holder can be evicted at the given time.
    Head(Instant),
    Behind,
}

impl HandshakeSlots {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: limit.max(1),
            state: Mutex::default(),
        })
    }

    /// Take a slot, or a place in line for one. Dropping the result gives back
    /// whichever of the two the connection still has.
    pub(super) fn enter(self: &Arc<Self>) -> HandshakeSlot {
        let signals = Arc::new(Signals::default());
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        state.line.insert(id, Arc::clone(&signals));
        state.settle(self.limit);
        drop(state);
        HandshakeSlot {
            pool: Arc::clone(self),
            id,
            signals,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl State {
    /// Give slots to the line for as long as one is free or can be taken from
    /// the oldest holder.
    ///
    /// A slot passes from the evicted holder to the head of the line in this one
    /// step. So each eviction serves exactly one waiting connection, and what
    /// the evicted connection does afterwards can't change who holds a slot.
    fn settle(&mut self, limit: usize) {
        let now = Instant::now();
        while let Some(head) = self.line.first_entry() {
            if self.holders.len() >= limit {
                let Some(oldest) = self
                    .holders
                    .first_entry()
                    .filter(|holder| now >= holder.get().since + EVICTABLE_AFTER)
                else {
                    break;
                };
                oldest.remove().signals.evicted.notify_one();
            }
            let (id, signals) = head.remove_entry();
            signals.moved.notify_one();
            self.holders.insert(
                id,
                Holder {
                    since: now,
                    signals,
                },
            );
        }
        let head = self.line.first_key_value();
        let head_id = head.map(|(id, _)| *id);
        if self.head != head_id {
            self.head = head_id;
            if let Some((_, signals)) = head {
                signals.moved.notify_one();
            }
        }
    }
}

/// One connection's slot, or its place in line for one.
pub(super) struct HandshakeSlot {
    pool: Arc<HandshakeSlots>,
    id: u64,
    signals: Arc<Signals>,
}

impl HandshakeSlot {
    /// Wait until this connection has its slot.
    pub(super) async fn granted(&self) {
        loop {
            match self.position() {
                Position::Granted => return,
                Position::Head(evictable_at) => {
                    tokio::select! {
                        _ = self.signals.moved.notified() => {}
                        _ = sleep_until(evictable_at) => {}
                    }
                }
                Position::Behind => self.signals.moved.notified().await,
            }
        }
    }

    /// Wait until this connection's slot has gone to another connection. Never
    /// returns for a connection that keeps its slot.
    pub(super) async fn evicted(&self) {
        self.signals.evicted.notified().await;
    }

    fn position(&self) -> Position {
        let mut state = self.pool.lock();
        state.settle(self.pool.limit);
        if !state.line.contains_key(&self.id) {
            return Position::Granted;
        }
        if state.head != Some(self.id) {
            return Position::Behind;
        }
        // A line exists only while every slot is taken, so there is an oldest
        // holder. It stays the oldest until this connection gets its slot.
        state
            .holders
            .first_key_value()
            .map_or(Position::Behind, |(_, holder)| {
                Position::Head(holder.since + EVICTABLE_AFTER)
            })
    }
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut state = self.pool.lock();
        // An evicted connection is in neither map: its slot already belongs to
        // someone else and must not be given out a second time.
        state.holders.remove(&self.id);
        state.line.remove(&self.id);
        state.settle(self.pool.limit);
    }
}

#[cfg(test)]
impl HandshakeSlots {
    /// How many connections hold a slot, and how many are in line.
    pub(super) fn occupancy(&self) -> (usize, usize) {
        let state = self.lock();
        (state.holders.len(), state.line.len())
    }
}
