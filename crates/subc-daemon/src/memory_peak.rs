//! When the service gives freed memory back to the system.
//!
//! On Linux the standard allocator keeps what the service freed, for each
//! thread in a pool of its own. A plan of all settings works on many threads,
//! and every one of them kept what it needed at its peak: hundreds of megabytes
//! that nothing used.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::time::Duration;
use tokio::sync::Notify;

/// The descriptions of all modules arrive in the first minute after a start.
const AFTER_START: Duration = Duration::from_secs(60);
const REGULAR: Duration = Duration::from_secs(600);
/// Peaks come in groups, such as a plan and its approval. This also leaves time
/// to send the answer, which is a part of the peak.
const AFTER_PEAK: Duration = Duration::from_secs(1);
/// `release_free_memory` does nothing if it did its work less than five seconds
/// ago.
const BETWEEN: Duration = Duration::from_millis(5_100);

static PEAK: Notify = Notify::const_new();

/// Hold this while something needs much memory. The memory goes back soon after
/// it is dropped.
pub(crate) struct Peak;

impl Drop for Peak {
    fn drop(&mut self) {
        PEAK.notify_one();
    }
}

/// Gives memory back after each peak, and from time to time. Never ends.
#[cfg(target_os = "linux")]
pub(crate) async fn give_back() {
    give_back_after(&PEAK, || async {
        // A large process needs some milliseconds for this.
        let _ = tokio::task::spawn_blocking(subc_os::release_free_memory).await;
    })
    .await;
}

#[cfg(any(target_os = "linux", test))]
async fn give_back_after<F: std::future::Future<Output = ()>>(
    peak: &Notify,
    release: impl Fn() -> F,
) {
    let mut wait = AFTER_START;
    loop {
        if tokio::time::timeout(wait, peak.notified()).await.is_ok() {
            tokio::time::sleep(AFTER_PEAK).await;
        }
        release().await;
        tokio::time::sleep(BETWEEN).await;
        wait = REGULAR;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tokio::time::{sleep, Instant};

    #[tokio::test(start_paused = true)]
    async fn memory_goes_back_after_a_peak_and_again_after_the_next_one() {
        let began = Instant::now();
        let released = RefCell::new(Vec::new());
        let peak = Notify::new();
        let task = give_back_after(&peak, || async {
            released.borrow_mut().push(began.elapsed().as_secs());
        });
        let peaks = async {
            sleep(Duration::from_secs(10)).await;
            peak.notify_one();
            // During the pause after it. Another release must follow.
            sleep(Duration::from_secs(3)).await;
            peak.notify_one();
            peak.notify_one();
            sleep(Duration::from_secs(700)).await;
        };
        tokio::select! { () = task => {}, () = peaks => {} }
        assert_eq!(*released.borrow(), [11, 17, 622]);
    }
}
