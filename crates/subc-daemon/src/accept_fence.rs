//! Orders the local socket's connections against app launches, for kernels
//! that can't name a connection's process with a handle (`SO_PEERPIDFD`, Linux
//! 6.5).
//!
//! Such a kernel gives only the PID that a program had when it connected. The
//! daemon starts the app itself and stays its parent, so that PID belongs to
//! nobody else as long as the app isn't reaped. That leaves one gap: a program
//! had the same PID *before* the launch, connected, handed the open connection
//! to somebody else and ended. The app then gets its PID, and the old
//! connection seems to be the app's.
//!
//! A number closes the gap. The accept loop gives every connection the number
//! that is current when it is accepted. A launch asks for a new number once its
//! process exists. The accept loop then accepts until the kernel says that no
//! connection waits, and only then raises the number. Every connection made
//! before the process existed was waiting or accepted by then, because the
//! kernel records a connection's PID and queues it before `connect` returns. So
//! a connection with the launch's number or a later one was made after the
//! process existed, when its PID could name no other program.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use subc_os::local_peer::CapturedPeer;
use tokio::sync::watch;

/// How long a launch waits for the accept loop. The loop answers at once
/// unless the local socket is paused, as during an in-place upgrade.
pub(crate) const FENCE_BUDGET: Duration = Duration::from_secs(3);

/// A connection's place in the order. Only [`AcceptFence`] makes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FenceNumber(u64);

/// An accepted connection's peer and, when the local socket's accept loop
/// accepted it, its place in the order.
#[derive(Clone, Debug)]
pub(crate) struct AcceptedPeer {
    pub(crate) peer: CapturedPeer,
    pub(crate) number: Option<FenceNumber>,
}

impl From<CapturedPeer> for AcceptedPeer {
    fn from(peer: CapturedPeer) -> Self {
        Self { peer, number: None }
    }
}

#[derive(Debug)]
pub(crate) struct AcceptFence {
    /// The highest number that a launch asked for.
    requested: watch::Sender<u64>,
    /// The number that a connection accepted now gets.
    raised: watch::Sender<u64>,
    /// Two accept loops would each empty only their own queue.
    accepting: AtomicBool,
    handle_unsupported: bool,
}

impl AcceptFence {
    pub(crate) fn new() -> Self {
        Self::on_kernel(peer_handle_unsupported())
    }

    pub(crate) fn on_kernel(handle_unsupported: bool) -> Self {
        Self {
            requested: watch::Sender::new(0),
            raised: watch::Sender::new(0),
            accepting: AtomicBool::new(false),
            handle_unsupported,
        }
    }

    /// Whether launches need a number, because this kernel has no
    /// `SO_PEERPIDFD`. With it, the numbers decide nothing.
    pub(crate) fn is_needed(&self) -> bool {
        self.handle_unsupported
    }

    /// Get a new number for a process that exists and can't connect yet. `None`
    /// when the accept loop didn't answer in time: the launch then has no
    /// number, and must not go on without one.
    pub(crate) async fn raise(&self) -> Option<FenceNumber> {
        let mut number = 0;
        self.requested.send_modify(|requested| {
            *requested += 1;
            number = *requested;
        });
        let mut raised = self.raised.subscribe();
        let answered = raised.wait_for(|raised| *raised >= number);
        let answer = tokio::time::timeout(FENCE_BUDGET, answered).await;
        matches!(answer, Ok(Ok(_))).then_some(FenceNumber(number))
    }

    /// Start numbering connections. `None` when nobody needs the numbers, or
    /// when another accept loop already gives them; this one's connections
    /// then get none.
    pub(crate) fn start_accepting(&self) -> Option<Numbering<'_>> {
        (self.handle_unsupported && !self.accepting.swap(true, Ordering::AcqRel))
            .then_some(Numbering(self))
    }

    /// Read who connected, in the accept loop that owns `numbering`.
    pub(crate) fn capture(
        &self,
        numbering: Option<&Numbering<'_>>,
        stream: &impl std::os::fd::AsFd,
    ) -> (AcceptedPeer, Option<u32>) {
        #[cfg(any(test, feature = "test-support"))]
        let (peer, pid) = subc_os::local_peer::capture_unix_peer_forcing(
            stream,
            subc_os::local_peer::ForcedFailures {
                peer_pidfd: self.handle_unsupported,
                ..Default::default()
            },
        );
        #[cfg(not(any(test, feature = "test-support")))]
        let (peer, pid) = subc_os::local_peer::capture_unix_peer_with_diagnostic_pid(stream);
        let number = numbering.map(Numbering::current);
        (AcceptedPeer { peer, number }, pid)
    }
}

fn peer_handle_unsupported() -> bool {
    #[cfg(feature = "test-support")]
    if std::env::var_os("SUBC_TEST_NO_PEER_PIDFD").is_some_and(|value| value == "1") {
        return true;
    }
    subc_os::local_peer::peer_handle_unsupported()
}

/// The accept loop's side: the only place that raises the number.
#[derive(Debug)]
pub(crate) struct Numbering<'a>(&'a AcceptFence);

impl Numbering<'_> {
    fn current(&self) -> FenceNumber {
        FenceNumber(*self.0.raised.borrow())
    }

    /// Wait until a launch asks for a number that isn't reached yet, and return
    /// it. Read it before emptying the queue, never after: a launch that asks
    /// in between must wait for the next time.
    pub(crate) async fn wanted(&self) -> u64 {
        let current = self.current().0;
        let mut requested = self.0.requested.subscribe();
        let wanted = requested.wait_for(|wanted| *wanted > current).await;
        let wanted = wanted.map(|wanted| *wanted);
        wanted.expect("the fence keeps the sender")
    }

    /// The queue was empty after `wanted` was read, and every connection taken
    /// from it has the current number.
    pub(crate) fn raise_to(&self, wanted: u64) {
        self.0.raised.send_replace(wanted);
    }
}

impl Drop for Numbering<'_> {
    fn drop(&mut self) {
        self.0.accepting.store(false, Ordering::Release);
    }
}
