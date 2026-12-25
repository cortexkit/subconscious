//! The places for children that may exist at one time.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore};

/// A child keeps its place until its process is gone. A place is free, taken, or
/// about to become free because its child is being ended.
pub(super) struct Room {
    places: Arc<Semaphore>,
    ending: AtomicUsize,
    changed: Notify,
    /// Held while a start makes room, so that two starts never end two idle
    /// children for the same place.
    turn: Mutex<()>,
}

impl Room {
    pub(super) fn new(places: usize) -> Self {
        Self {
            places: Arc::new(Semaphore::new(places)),
            ending: AtomicUsize::new(0),
            changed: Notify::new(),
            turn: Mutex::new(()),
        }
    }

    /// A place, if one is free right now.
    pub(super) fn try_reserve(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.places).try_acquire_owned().ok()
    }

    /// Takes a free place, or waits for one that is about to become free.
    /// Otherwise `end_an_idle_child` must make room. If it finds no idle child,
    /// every place is in use and the answer is `None`.
    pub(super) async fn reserve(
        &self,
        end_an_idle_child: impl Fn() -> bool,
    ) -> Option<OwnedSemaphorePermit> {
        let _turn = self.turn.lock().await;
        loop {
            // Registered before looking, so no change can be missed.
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            let ending = self.ending.load(Ordering::SeqCst);
            if let Some(place) = self.try_reserve() {
                return Some(place);
            }
            if ending == 0 && !end_an_idle_child() {
                return None;
            }
            changed.await;
        }
    }

    pub(super) fn begin_ending(&self) {
        self.ending.fetch_add(1, Ordering::SeqCst);
    }

    /// The child is gone. Its place is free now, unless `place` was handed on.
    pub(super) fn finish_ending(&self, place: Option<OwnedSemaphorePermit>) {
        drop(place);
        self.ending.fetch_sub(1, Ordering::SeqCst);
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        future::{poll_fn, Future},
        pin::pin,
        task::Poll,
    };

    use super::Room;

    #[tokio::test]
    async fn a_start_waits_for_a_child_that_is_ending_and_ends_no_other() {
        let room = Room::new(1);
        let taken = room.try_reserve();
        assert!(taken.is_some());
        assert!(
            room.reserve(|| false).await.is_none(),
            "every place is used"
        );

        room.begin_ending();
        let mut waiting = pin!(room.reserve(|| panic!("a place is about to be free")));
        let first = poll_fn(|context| Poll::Ready(waiting.as_mut().poll(context))).await;
        assert!(first.is_pending());
        room.finish_ending(taken);
        assert!(waiting.await.is_some());
    }

    #[tokio::test]
    async fn a_place_that_is_handed_on_is_not_waited_for() {
        let room = Room::new(1);
        let _heir = room.try_reserve();
        room.begin_ending();
        let asked = Cell::new(false);
        let mut waiting = pin!(room.reserve(|| {
            asked.set(true);
            false
        }));
        let first = poll_fn(|context| Poll::Ready(waiting.as_mut().poll(context))).await;
        assert!(first.is_pending());
        room.finish_ending(None);
        assert!(waiting.await.is_none());
        assert!(asked.get());
    }
}
