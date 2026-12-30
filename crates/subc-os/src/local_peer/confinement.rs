use super::CapturedPeer;
use std::net::SocketAddr;

/// Confinement of the process that owns a connection, not proof of who started it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Confinement {
    Yes,
    No,
    #[default]
    Unknown,
}

impl From<Option<bool>> for Confinement {
    fn from(outcome: Option<bool>) -> Self {
        match outcome {
            Some(true) => Self::Yes,
            Some(false) => Self::No,
            None => Self::Unknown,
        }
    }
}

impl CapturedPeer {
    /// Check the process captured at accept, without letting a recycled PID
    /// stand in for it. This may block and must run off an async worker.
    pub fn confined(&self) -> Confinement {
        #[cfg(target_os = "linux")]
        return linux::socket(self).into();
        #[cfg(target_os = "macos")]
        return self
            .token
            .and_then(super::macos::audit_token_confined)
            .into();
        #[cfg(windows)]
        return super::windows::captured_confined(self).into();
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        Confinement::Unknown
    }
}

/// Check a loopback TCP opener, given the accepted socket's addresses. When
/// the operating system cannot establish a live holder, the answer is unknown.
/// Like [`CapturedPeer::confined`], this performs blocking process inspection.
pub fn loopback_peer_confined(local: SocketAddr, peer: SocketAddr) -> Confinement {
    #[cfg(target_os = "linux")]
    return linux::loopback(local, peer).into();
    #[cfg(target_os = "macos")]
    return super::macos::loopback_confined(local, peer).into();
    #[cfg(windows)]
    return super::windows::loopback_confined(local, peer).into();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (local, peer);
        Confinement::Unknown
    }
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(all(test, unix, any(target_os = "linux", target_os = "macos")))]
mod tests;
