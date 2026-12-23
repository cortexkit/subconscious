//! A connected program, held by a kernel handle, for asking the system about
//! exactly that process.
//!
//! A pid alone proves nothing: the process can end and another one can get its
//! number. A [`PinnedProcess`] therefore has a pidfd, which stays bound to the
//! one process it was opened for, and the start time that process had. It is
//! only handed out for a process of the caller's own account, so nobody else's
//! password is ever asked for, and never for a process that switched accounts.

use std::{
    net::SocketAddr,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

use rustix::process::{pidfd_open, Pid, PidfdFlags};

use crate::{
    local_peer::{pidfd_alive, CapturedPeer},
    socket_peer::loopback_socket_peer,
};

/// See the [module documentation](self).
#[derive(Clone, Debug)]
pub struct PinnedProcess {
    pid: u32,
    start_time: u64,
    pidfd: Arc<OwnedFd>,
}

impl PinnedProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Field 22 of `/proc/<pid>/stat`, in clock ticks since the computer started.
    pub fn start_time(&self) -> u64 {
        self.start_time
    }

    pub fn pidfd(&self) -> BorrowedFd<'_> {
        self.pidfd.as_fd()
    }

    pub fn try_clone_pidfd(&self) -> std::io::Result<OwnedFd> {
        self.pidfd.try_clone()
    }

    /// The process that opened an accepted Unix-domain socket, if it still runs.
    ///
    /// The kernel's own handle (`SO_PEERPIDFD`) is used where it exists. Before
    /// Linux 6.5, it is the handle opened when the connection was accepted.
    pub fn of_socket_peer(peer: &CapturedPeer) -> Option<Self> {
        let peer = peer.linux_socket_peer()?;
        let (pidfd, start_time) = peer.process_handle()?;
        let uid = crate::effective_uid();
        let pinned = Self::pin(peer.pid(), pidfd.try_clone_to_owned().ok()?, uid)?;
        (peer.uid() == uid && start_time.is_none_or(|start| start == pinned.start_time))
            .then_some(pinned)
    }

    /// The process at the other end of an accepted loopback TCP connection, if
    /// it still runs. `local` and `peer` are the accepted socket's addresses.
    ///
    /// The kernel doesn't name a TCP peer, so its socket's holder is looked up,
    /// pinned and looked up again: the pinned process then held the socket at a
    /// moment when its pid was already ours. More than one holder is no answer.
    /// This searches the process table, so don't call it on an async worker.
    pub fn of_loopback_peer(local: SocketAddr, peer: SocketAddr) -> Option<Self> {
        Self::of_loopback_peer_with(
            || loopback_socket_peer(local, peer).map(|holder| holder.pid),
            open,
            crate::effective_uid(),
        )
    }

    fn of_loopback_peer_with(
        mut holder: impl FnMut() -> Option<u32>,
        open: impl FnOnce(u32) -> Option<OwnedFd>,
        uid: u32,
    ) -> Option<Self> {
        let pid = holder()?;
        let pinned = Self::pin(pid, open(pid)?, uid)?;
        (holder()? == pid && pidfd_alive(&pinned.pidfd)).then_some(pinned)
    }

    /// Read the process's start time and account, then check that the handle's
    /// process is still there: its pid can't have been given away before that.
    fn pin(pid: u32, pidfd: OwnedFd, uid: u32) -> Option<Self> {
        let start_time = crate::start_time(pid)?;
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        (belongs_only_to(&status, uid) && pidfd_alive(&pidfd)).then(|| Self {
            pid,
            start_time,
            pidfd: Arc::new(pidfd),
        })
    }
}

/// A handle for whatever process has this pid now. The caller must prove that
/// it is the one it means.
pub(crate) fn open(pid: u32) -> Option<OwnedFd> {
    pidfd_open(
        Pid::from_raw(i32::try_from(pid).ok()?)?,
        PidfdFlags::empty(),
    )
    .ok()
}

/// Whether the real, effective, saved and file system user are all `uid`. A
/// program started with `sudo` or as another user must not be asked about.
fn belongs_only_to(status: &str, uid: u32) -> bool {
    let Some(line) = status.lines().find_map(|line| line.strip_prefix("Uid:")) else {
        return false;
    };
    let ids: Vec<_> = line.split_whitespace().map(str::parse::<u32>).collect();
    ids.len() == 4 && ids.iter().all(|id| *id == Ok(uid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    struct Killed(Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sleeper() -> Killed {
        Killed(
            Command::new("/bin/sleep")
                .arg("30")
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn pin_holder(
        holder: impl FnMut() -> Option<u32>,
        open: impl FnOnce(u32) -> Option<OwnedFd>,
    ) -> Option<PinnedProcess> {
        PinnedProcess::of_loopback_peer_with(holder, open, crate::effective_uid())
    }

    #[test]
    fn a_pinned_process_has_its_own_start_time_and_handle() {
        let child = sleeper();
        let pid = child.0.id();
        let pinned = pin_holder(|| Some(pid), open).unwrap();
        assert_eq!(pinned.pid(), pid);
        assert_eq!(Some(pinned.start_time()), crate::start_time(pid));
        drop(child);
        assert!(!pidfd_alive(&pinned.pidfd));
    }

    #[test]
    fn no_handle_a_changed_holder_or_a_gone_process_pins_nothing() {
        let child = sleeper();
        let other = sleeper();
        let pid = child.0.id();
        assert!(pin_holder(|| Some(pid), |_| None).is_none());
        for second in [None, Some(other.0.id())] {
            let mut answers = [Some(pid), second].into_iter();
            assert!(pin_holder(|| answers.next().unwrap(), open).is_none());
        }
        // The handle of a process that ended while its number stayed readable.
        let pidfd = open(other.0.id()).unwrap();
        drop(other);
        assert!(pin_holder(|| Some(pid), |_| Some(pidfd)).is_none());
    }

    #[test]
    fn a_process_of_another_account_is_never_pinned() {
        let child = sleeper();
        let pid = child.0.id();
        let somebody_else = crate::effective_uid() + 1;
        assert!(PinnedProcess::of_loopback_peer_with(|| Some(pid), open, somebody_else).is_none());
        assert!(belongs_only_to(
            "Name:\tck\nUid:\t501\t501\t501\t501\n",
            501
        ));
        for ids in [
            "0\t0\t0\t0",
            "501\t0\t0\t0",
            "501\t501\t0\t501",
            "501\t501\t501",
            "501\t501\t501\tx",
        ] {
            assert!(!belongs_only_to(&format!("Uid:\t{ids}\n"), 501), "{ids}");
        }
        assert!(!belongs_only_to("Name:\tck\n", 501));
    }
}
