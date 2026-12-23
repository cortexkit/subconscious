//! The program on this computer that a question belongs to.
//!
//! On Linux, "Verify it's you" appears where that program runs: in the
//! desktop's window or in the terminal of the command. So the question must
//! name the process, and it must really be the one that asked. When that can't
//! be proven, the question names no program and the service asks for itself.
//! macOS and Windows show their prompt without knowing the program.

use std::net::SocketAddr;

use subc_os::local_peer::CapturedPeer;

/// What the service saw of a connection when it accepted it. It says nothing
/// about a process yet; [`Self::program`] does. Only Linux reads it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug)]
pub(crate) enum ProgramEvidence {
    /// The accepted socket's own address and its peer's.
    Loopback(SocketAddr, SocketAddr),
    Local(CapturedPeer),
}

/// A program proven to be the process that opened the connection.
#[derive(Clone, Debug)]
pub struct LocalProgram {
    #[cfg(target_os = "linux")]
    process: subc_os::pinned_process::PinnedProcess,
    #[cfg(not(target_os = "linux"))]
    never: std::convert::Infallible,
}

impl LocalProgram {
    pub fn pid(&self) -> u32 {
        #[cfg(target_os = "linux")]
        return self.process.pid();
        #[cfg(not(target_os = "linux"))]
        match self.never {}
    }

    #[cfg(target_os = "linux")]
    pub(super) fn to_presence(&self) -> Option<subc_presence::Program> {
        Some(subc_presence::Program {
            pid: self.process.pid(),
            start_time: self.process.start_time(),
            pidfd: self.process.try_clone_pidfd().ok()?,
        })
    }
}

impl ProgramEvidence {
    /// Prove which process it is, right before the question. This reads the
    /// process table, so it must run on a blocking thread.
    pub(super) fn program(&self) -> Option<LocalProgram> {
        #[cfg(target_os = "linux")]
        {
            use subc_os::pinned_process::PinnedProcess;
            let process = match self {
                Self::Loopback(local, peer) => PinnedProcess::of_loopback_peer(*local, *peer),
                Self::Local(peer) => PinnedProcess::of_socket_peer(peer),
            }?;
            Some(LocalProgram { process })
        }
        #[cfg(not(target_os = "linux"))]
        None
    }
}
