use std::{
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    time::Instant,
};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use subc_os::local_peer::LinuxSocketPeer;
use subc_protocol::peer::OperatorApp;
use tokio::sync::watch;

use crate::app_open::{LaunchTable, LinuxLaunchPhase, LiveLaunch};

use super::OperatorAppStamp;

pub(super) enum StampDecision {
    NotCandidate,
    Stamped(OperatorAppStamp),
    Unstamped(StampRefusal),
}

impl StampDecision {
    pub(super) fn into_stamp(self) -> Option<OperatorAppStamp> {
        match self {
            Self::Stamped(stamp) => Some(stamp),
            Self::NotCandidate | Self::Unstamped(_) => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StampRefusal {
    LaunchPending,
    CheckIncomplete,
    PeerIdentityUnverified,
    PtraceUnrestricted,
    Dumpable,
    DumpableUnknown,
    Traced,
    LaunchExited,
    NotTrusted,
}

impl StampRefusal {
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::LaunchPending | Self::CheckIncomplete => "launch_pending",
            Self::PeerIdentityUnverified => "peer_identity_unverified",
            Self::PtraceUnrestricted => "ptrace_unrestricted",
            Self::Dumpable => "dumpable",
            Self::DumpableUnknown => "dumpable_unknown",
            Self::Traced => "traced",
            Self::LaunchExited => "launch_exited",
            Self::NotTrusted => "not_trusted",
        }
    }
}

trait StampObservations: Sync {
    fn peer_pidfd_pid(&self) -> Option<i32>;
    fn ptrace_scope(&self) -> Option<u32>;
    fn status_owner(&self, pid: u32) -> std::io::Result<u32>;
    fn tracer_pid(&self, pid: u32) -> Option<u32>;
    fn launch_still_live(&self, launch: LiveLaunch) -> bool;
}

struct KernelObservations<'a> {
    peer: &'a LinuxSocketPeer,
    launches: &'a LaunchTable,
    app: &'a str,
}

impl StampObservations for KernelObservations<'_> {
    fn peer_pidfd_pid(&self) -> Option<i32> {
        let fd = self.peer.pidfd()?;
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
        let pid = info.lines().find_map(|line| line.strip_prefix("Pid:"))?;
        let pid: i32 = pid.trim().parse().ok()?;
        // An exited but not yet reaped process can still have a PID in fdinfo.
        // The socket pidfd polls readable as soon as the process exits.
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        if pid > 0 && !matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0)) {
            return None;
        }
        Some(pid)
    }

    fn ptrace_scope(&self) -> Option<u32> {
        #[cfg(feature = "test-support")]
        if let Some(scope) = std::env::var_os("SUBC_TEST_YAMA_PTRACE_SCOPE") {
            return scope.to_str()?.parse().ok();
        }
        std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn status_owner(&self, pid: u32) -> std::io::Result<u32> {
        // The proc directory itself always reports the process's effective
        // uid. Per-process files such as status become root-owned instead.
        std::fs::metadata(format!("/proc/{pid}/status")).map(|metadata| metadata.uid())
    }

    fn tracer_pid(&self, pid: u32) -> Option<u32> {
        // The status file stays world-readable for a non-dumpable process,
        // unlike /proc/<pid>/exe and maps, which need ptrace access.
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("TracerPid:"))?
            .trim()
            .parse()
            .ok()
    }

    fn launch_still_live(&self, launch: LiveLaunch) -> bool {
        self.launches
            .is_live_incarnation(self.app, launch.incarnation)
    }
}

pub(super) async fn stamp_peer(
    launches: &LaunchTable,
    app: &str,
    peer: &LinuxSocketPeer,
    phase: watch::Receiver<LinuxLaunchPhase>,
    deadline: Instant,
) -> StampDecision {
    let observations = KernelObservations {
        peer,
        launches,
        app,
    };
    match stamp_conditions(phase, peer.uid(), deadline, &observations).await {
        Ok(launch) => StampDecision::Stamped(OperatorAppStamp::linux_launch_stamp(
            OperatorApp::new(app, launch.pid),
            launch,
        )),
        Err(StampRefusal::LaunchExited)
            if launches
                .live_entry(app)
                .is_some_and(|launch| launch.pid == peer.pid() && launch.test_build) =>
        {
            StampDecision::Unstamped(StampRefusal::NotTrusted)
        }
        Err(reason) => StampDecision::Unstamped(reason),
    }
}

async fn stamp_conditions(
    mut phase: watch::Receiver<LinuxLaunchPhase>,
    peer_uid: u32,
    deadline: Instant,
    observations: &impl StampObservations,
) -> Result<LiveLaunch, StampRefusal> {
    let launch = loop {
        let current = *phase.borrow_and_update();
        match current {
            LinuxLaunchPhase::Live(launch) => break launch,
            LinuxLaunchPhase::Failed => return Err(StampRefusal::LaunchPending),
            LinuxLaunchPhase::Pending => {
                let deadline = tokio::time::Instant::from_std(deadline);
                if tokio::time::Instant::now() >= deadline {
                    return Err(StampRefusal::CheckIncomplete);
                }
                match tokio::time::timeout_at(deadline, phase.changed()).await {
                    Ok(Err(_)) => return Err(StampRefusal::LaunchPending),
                    Ok(Ok(())) if tokio::time::Instant::now() < deadline => {}
                    _ => return Err(StampRefusal::CheckIncomplete),
                }
            }
        }
    };
    if observations
        .peer_pidfd_pid()
        .and_then(|pid| u32::try_from(pid).ok())
        != Some(launch.pid)
    {
        return Err(StampRefusal::PeerIdentityUnverified);
    }
    if observations.ptrace_scope().unwrap_or(0) == 0 {
        return Err(StampRefusal::PtraceUnrestricted);
    }
    if peer_uid == 0 {
        return Err(StampRefusal::DumpableUnknown);
    }
    match observations.status_owner(launch.pid) {
        Ok(0) => {}
        Ok(owner) if owner == peer_uid => return Err(StampRefusal::Dumpable),
        _ => return Err(StampRefusal::DumpableUnknown),
    }
    // A process that is already being traced (attached before Yama or the
    // non-dumpable flag took effect) is controlled by its tracer.
    if observations.tracer_pid(launch.pid) != Some(0) {
        return Err(StampRefusal::Traced);
    }
    if !observations.launch_still_live(launch) {
        return Err(StampRefusal::LaunchExited);
    }
    Ok(launch)
}

#[cfg(test)]
#[path = "linux_stamp/tests.rs"]
mod tests;
