#![allow(unsafe_code)]

use super::{
    CapturedPeer, ForcedFailures, LinuxSocketPeer, ObservedPeer, PeerObservation, PeerUser,
};
use std::{
    mem::size_of,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    path::PathBuf,
};

use rustix::event::{poll, PollFd, PollFlags, Timespec};

pub(super) fn observe(socket: BorrowedFd<'_>, forced: ForcedFailures) -> ObservedPeer {
    observe_checking(socket, forced, pidfd_alive)
}

/// [`observe`] with the after-read liveness check supplied, so a test can
/// report the peer as exited between the exe read and the check.
pub(super) fn observe_checking(
    socket: BorrowedFd<'_>,
    forced: ForcedFailures,
    alive: impl FnOnce(&OwnedFd) -> bool,
) -> ObservedPeer {
    collect(socket, forced, alive).0
}

pub(super) fn capture(
    socket: BorrowedFd<'_>,
    forced: ForcedFailures,
) -> (CapturedPeer, Option<u32>) {
    let (observation, linux_peer, diagnostic_pid) = collect(socket, forced, pidfd_alive);
    (
        CapturedPeer {
            observation,
            linux_peer: linux_peer.map(std::sync::Arc::new),
        },
        diagnostic_pid,
    )
}

fn collect(
    socket: BorrowedFd<'_>,
    forced: ForcedFailures,
    alive: impl FnOnce(&OwnedFd) -> bool,
) -> (ObservedPeer, Option<LinuxSocketPeer>, Option<u32>) {
    // Both values were recorded by the kernel when the peer connected. The
    // pidfd pins that process, so a later exe read can be checked against it.
    let handle = if forced.peer_pidfd {
        Err(libc::ENOPROTOOPT)
    } else {
        peer_pidfd(socket)
    };
    let handle_unsupported = matches!(handle, Err(libc::ENOPROTOOPT));
    let pidfd = handle.ok();
    let Some(credentials) = peer_credentials(socket.as_raw_fd()) else {
        return (ObservedPeer::Unobserved, None, None);
    };
    // A negative pid never names a process.
    let Ok(pid) = u32::try_from(credentials.pid) else {
        return (ObservedPeer::Unobserved, None, None);
    };
    let diagnostic_pid = (pid != 0).then_some(pid);
    if forced.user {
        // Without a pidfd, the diagnostic PID is still available separately.
        return (
            ObservedPeer::Unobserved,
            None,
            diagnostic_pid.filter(|_| pidfd.is_none()),
        );
    }
    let uid = credentials.uid;
    let opened_at_accept = if pidfd.is_none() {
        // Start time first: a process that takes over the pid between the two
        // reads then has a later one than recorded here.
        crate::start_time(pid).zip(crate::pinned_process::open(pid))
    } else {
        None
    };
    let peer = LinuxSocketPeer {
        pid,
        uid,
        pidfd,
        handle_unsupported,
        opened_at_accept: opened_at_accept.map(|(start_time, pidfd)| (pidfd, start_time)),
    };
    let Some(pidfd) = peer.pidfd.as_ref() else {
        return (ObservedPeer::Unobserved, Some(peer), diagnostic_pid);
    };
    let exe = (!forced.exe)
        .then(|| executable(pid))
        .flatten()
        // Read first, then check: if the peer has exited, its pid may already
        // name another process, whose executable the read may have returned.
        .filter(|_| alive(pidfd));
    (
        ObservedPeer::Observed(PeerObservation {
            user: PeerUser::Uid(uid),
            pid,
            exe,
            signing_id: None,
        }),
        Some(peer),
        diagnostic_pid,
    )
}

pub(super) fn peer_pid(socket: RawFd) -> Option<u32> {
    u32::try_from(peer_credentials(socket)?.pid)
        .ok()
        .filter(|pid| *pid != 0)
}

/// The peer's pidfd, or the error number: `ENOPROTOOPT` when the kernel has no
/// `SO_PEERPIDFD` (before 6.5), and others when the read fails, for example
/// because the peer has already gone.
fn peer_pidfd(socket: BorrowedFd<'_>) -> Result<OwnedFd, libc::c_int> {
    let mut fd: libc::c_int = -1;
    let mut length = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: fd and length are live, writable and sized for the int this
    // option returns; the socket descriptor is borrowed for the call.
    let status = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERPIDFD,
            (&mut fd as *mut libc::c_int).cast(),
            &mut length,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    if length as usize != size_of::<libc::c_int>() || fd < 0 {
        return Err(libc::EIO);
    }
    // SAFETY: a successful SO_PEERPIDFD read returns a new descriptor that
    // this process owns and nothing else closes.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether this kernel has no `SO_PEERPIDFD` at all, asked on a socket pair of
/// this process. Any other failure is not taken for a missing option.
pub fn peer_handle_unsupported() -> bool {
    std::os::unix::net::UnixStream::pair().is_ok_and(|(socket, _peer)| {
        matches!(
            peer_pidfd(std::os::fd::AsFd::as_fd(&socket)),
            Err(libc::ENOPROTOOPT)
        )
    })
}

/// The account and the process at the other end of a connected Unix socket. For
/// the client's end, that is who listens there. The process id is 0 when it runs
/// outside this pid namespace.
pub fn socket_peer(socket: std::os::fd::BorrowedFd<'_>) -> Option<(u32, u32)> {
    let peer = peer_credentials(std::os::fd::AsRawFd::as_raw_fd(&socket))?;
    Some((peer.uid, u32::try_from(peer.pid).unwrap_or(0)))
}

fn peer_credentials(socket: RawFd) -> Option<libc::ucred> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: credentials and length are live, writable and sized for the
    // ucred this option returns. An invalid descriptor returns an error.
    let status = unsafe {
        libc::getsockopt(
            socket,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    (status == 0 && length as usize == size_of::<libc::ucred>()).then_some(credentials)
}

fn executable(pid: u32) -> Option<PathBuf> {
    // pid 0 means the peer is outside this pid namespace: nothing to read.
    if pid == 0 {
        return None;
    }
    // This procfs kernel lookup does not open the executable's file.
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// A pidfd polls readable once its process has exited, reaped or not. Only a
/// poll that answers "not readable" counts as alive; an error does not.
pub(crate) fn pidfd_alive(pidfd: &OwnedFd) -> bool {
    let mut fds = [PollFd::new(pidfd, PollFlags::IN)];
    matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0))
}
