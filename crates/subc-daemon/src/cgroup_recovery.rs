//! Recorded cgroup cleanup uses only the daemon's current trusted placement.
//! Directory removal is housekeeping: kernel-confirmed emptiness ends the block.

use crate::live_children::{LiveChild, RetainedReason, SweepBounds, SweepDecision};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use subc_cgroup::{FreezeOutcome, FrozenModule, KillOutcome, Placement, ProcsOutcome};
use subc_os::{Process, Signal};

const FREEZE_BOUND: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);
const ROOT_UNAVAILABLE: &str = "container root unavailable";
/// How every text of a [`RefusedRow::Blocked`] begins. These texts are whole
/// sentences for the person, so `RetainedReason::waiting_message` shows them
/// without its own lead-in. They are stored in the record as an ordinary
/// `container_unverifiable` reason because a daemon that doesn't know a new
/// kind of reason would refuse the whole record.
pub(crate) const EARLIER_COPY: &str = "an earlier copy of module ";

/// The recorded cgroup folder, if it is one of this daemon's own: below its
/// placement, without symlinks, and owned by this user. `Ok(None)` means that
/// the folder is gone.
pub(crate) fn trusted_path(
    placement: Option<&Placement>,
    path: &Path,
) -> Result<Option<PathBuf>, RetainedReason> {
    let placement = placement.ok_or_else(root_unavailable)?;
    let path = placement.existing_module_path(path).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            root_unavailable()
        } else {
            RetainedReason::ContainerUnverifiable(error.to_string())
        }
    })?;
    let Some(path) = path else {
        return Ok(None);
    };
    match fs::symlink_metadata(&path) {
        Ok(metadata)
            if metadata.is_dir() && metadata.uid() == rustix::process::geteuid().as_raw() =>
        {
            Ok(Some(path))
        }
        Ok(_) => Err(RetainedReason::ContainerUnverifiable(format!(
            "cgroup {} is not a daemon-owned directory",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(RetainedReason::ContainerUnverifiable(error.to_string())),
    }
}

fn root_unavailable() -> RetainedReason {
    RetainedReason::ContainerUnverifiable(ROOT_UNAVAILABLE.into())
}

/// What a record row means when this daemon may not touch its cgroup folder.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RefusedRow {
    /// Nothing of the row is left, so it can be dropped.
    Gone,
    /// The row keeps blocking its module. The text says why and what to do.
    Blocked(String),
}

/// Decide about a row whose cgroup folder is not one of this daemon's own.
/// `None` means the folder is this daemon's, so the ordinary recovery decides.
///
/// The usual case is a record from a daemon that ran in a systemd unit with
/// another name. Its folder is only looked at, never written to, signalled or
/// removed. The row is dropped only if that folder is missing and the recorded
/// process is gone too. A missing folder rules out every process still inside
/// it, including survivors an earlier daemon listed: the kernel keeps a cgroup
/// while a live process or a child cgroup is in it, and cgroup v2 cannot
/// rename or move one. The process check covers the one way out, a privileged
/// move of the process into another cgroup.
pub(crate) fn refused_row(
    placement: Option<&Placement>,
    entry: &LiveChild,
    path: &Path,
    record: &Path,
) -> Option<RefusedRow> {
    let refusal = trusted_path(placement, path).err()?;
    let module = &entry.module_id;
    let folder = path.display();
    let record = record.display();
    let cause = match placement.map(|placement| placement.outside_path_is_gone(path)) {
        Some(Ok(true)) if crate::live_children::recorded_process_gone(entry) => {
            return Some(RefusedRow::Gone)
        }
        Some(Ok(true)) => {
            let pid = entry.pid;
            return Some(RefusedRow::Blocked(format!(
                "{EARLIER_COPY}{module} may still run as process {pid}, but its folder {folder} is gone (record: {record}). Stop process {pid}; the module then starts by itself."
            )));
        }
        Some(Ok(false)) => {
            return Some(RefusedRow::Blocked(format!(
                "{EARLIER_COPY}{module} may still run in {folder} (record: {record}). Stop the old service that owns this folder; the module then starts by itself."
            )))
        }
        None => "the service has no cgroup folder of its own".to_owned(),
        Some(Err(error)) if error.kind() != io::ErrorKind::InvalidInput => error.to_string(),
        Some(Err(_)) => match refusal {
            RetainedReason::ContainerUnverifiable(error) if error != ROOT_UNAVAILABLE => error,
            _ => "it is not a cgroup folder the service can look up".to_owned(),
        },
    };
    Some(RefusedRow::Blocked(format!(
        "{EARLIER_COPY}{module} can't be checked in {folder}: {cause} (record: {record}). Restart the computer; the module then starts by itself."
    )))
}

pub(crate) fn populated(path: &Path) -> io::Result<bool> {
    let events = fs::read_to_string(path.join("cgroup.events"))?;
    match events
        .lines()
        .find_map(|line| line.strip_prefix("populated "))
    {
        Some("0") => Ok(false),
        Some("1") => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing or malformed cgroup populated state",
        )),
    }
}

fn directories(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut pending = vec![path.to_owned()];
    let mut all = Vec::new();
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
        all.push(path);
    }
    Ok(all)
}

fn survivors(path: &Path) -> io::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for path in directories(path)? {
        for line in fs::read_to_string(path.join("cgroup.procs"))?.lines() {
            let pid = line.parse::<u32>().map_err(io::Error::other)?;
            if pid > 1 {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}

pub(crate) fn remove_empty(placement: &Placement, path: &Path) -> io::Result<()> {
    // Remove child directories before their parent, never interface files or
    // symlinks. Every removal repeats the trusted-root path check.
    for path in directories(path)?.into_iter().rev() {
        placement.remove_path(&path)?;
    }
    Ok(())
}

pub(crate) fn state(placement: Option<&Placement>, path: &Path) -> Option<RetainedReason> {
    let path = match trusted_path(placement, path) {
        Ok(Some(path)) => path,
        Ok(None) => return None,
        Err(reason) => return Some(reason),
    };
    match populated(&path) {
        Ok(false) => {
            if let Err(error) = remove_empty(placement.expect("validated placement"), &path) {
                tracing::warn!(path = %path.display(), %error, "stopped container directory removal deferred");
                return Some(RetainedReason::EmptyContainerDirectory);
            }
            None
        }
        Ok(true) => match survivors(&path) {
            Ok(pids) if !pids.is_empty() => Some(RetainedReason::ContainerSurvivors(pids)),
            Ok(_) => Some(RetainedReason::ContainerUnverifiable(
                "container is populated but no member PID is observable".into(),
            )),
            Err(error) => Some(RetainedReason::ContainerUnverifiable(error.to_string())),
        },
        Err(error) => match trusted_path(placement, &path) {
            Ok(None) => None,
            _ => Some(RetainedReason::ContainerUnverifiable(error.to_string())),
        },
    }
}

pub(crate) fn signal_frozen(frozen: &FrozenModule, signal: Signal) -> io::Result<()> {
    signal_frozen_reported(frozen, signal, &mut Default::default())
}

fn signal_frozen_reported(
    frozen: &FrozenModule,
    signal: Signal,
    end: &mut crate::live_children::ContainerEnd,
) -> io::Result<()> {
    let ProcsOutcome::Listed(pids) = frozen.processes() else {
        return Err(io::Error::other("cannot list frozen cgroup members"));
    };
    end.observe_members(pids.len());
    let mut failure = None;
    for pid in pids {
        let result: io::Result<()> = (|| {
            let Some(process) = Process::open(pid as u32)? else {
                return Ok(());
            };
            // Open the process handle first, then confirm it is still a member.
            // Linux signals through the opened process file descriptor (a
            // pidfd) where the kernel has them; on older kernels the frozen
            // guard keeps members stable instead.
            match frozen.processes() {
                ProcsOutcome::Listed(current) if current.contains(&pid) => {
                    if process.signal(signal)? {
                        end.signal(if signal == Signal::Kill {
                            "KILL"
                        } else {
                            "TERM"
                        });
                    }
                }
                ProcsOutcome::Listed(_) => {}
                ProcsOutcome::IoError { error, .. } => return Err(error),
            }
            Ok(())
        })();
        if let Err(error) = result {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(test)]
#[path = "cgroup_recovery_tests.rs"]
mod tests;

fn kill_checked(placement: &Placement, path: &Path, end: &mut crate::live_children::ContainerEnd) {
    match subc_cgroup::kill_path(placement, path) {
        KillOutcome::Killed => {
            end.signal("KILL");
            return;
        }
        KillOutcome::NotPlaced => return,
        outcome => {
            tracing::warn!(path = %path.display(), ?outcome, "atomic carried-cgroup kill unavailable; trying frozen members")
        }
    }
    match subc_cgroup::freeze_path_blocking(placement, path, FREEZE_BOUND) {
        FreezeOutcome::Frozen(frozen) => {
            if let Err(error) = signal_frozen_reported(&frozen, Signal::Kill, end) {
                end.failed = true;
                tracing::warn!(path = %path.display(), %error, "frozen carried-cgroup kill failed");
            }
        }
        outcome => {
            end.failed = true;
            tracing::warn!(path = %path.display(), ?outcome, "carried-cgroup freezer fallback failed")
        }
    }
}

/// Retry without an async runtime. Never clear a populated or uninspectable
/// subtree just because its leader is gone or its kill request was accepted.
pub(crate) fn recheck(placement: Option<&Placement>, path: &Path) -> Option<RetainedReason> {
    recheck_reported(placement, path, &mut Default::default())
}

pub(crate) fn recheck_reported(
    placement: Option<&Placement>,
    path: &Path,
    end: &mut crate::live_children::ContainerEnd,
) -> Option<RetainedReason> {
    let path = match trusted_path(placement, path) {
        Ok(Some(path)) => path,
        Ok(None) => return None,
        Err(reason) => return Some(reason),
    };
    if !matches!(populated(&path), Ok(false)) {
        kill_checked(placement.expect("validated placement"), &path, end);
    } else {
        end.observe_members(0);
    }
    let reason = state(placement, &path);
    if let Some(RetainedReason::ContainerSurvivors(pids)) = &reason {
        end.observe_members(pids.len());
    }
    reason
}

fn decision(reason: Option<RetainedReason>, cleared: SweepDecision) -> SweepDecision {
    match reason {
        None => cleared,
        Some(RetainedReason::EmptyContainerDirectory) => SweepDecision::EmptyContainerDirectory,
        Some(RetainedReason::ContainerSurvivors(pids)) => SweepDecision::ContainerSurvivors(pids),
        Some(RetainedReason::ContainerUnverifiable(error)) => SweepDecision::Unverifiable(error),
        Some(other) => SweepDecision::Unverifiable(other.waiting_message(0)),
    }
}

/// Freeze and TERM first, then hard-kill and confirm the whole subtree empty.
pub(crate) async fn sweep(
    placement: Option<&Placement>,
    path: &Path,
    bounds: SweepBounds,
    end: &mut crate::live_children::ContainerEnd,
) -> SweepDecision {
    let path = match trusted_path(placement, path) {
        Ok(Some(path)) => path,
        Ok(None) => return SweepDecision::Gone,
        Err(reason) => return decision(Some(reason), SweepDecision::Gone),
    };
    let placement = placement.expect("validated placement");
    if matches!(populated(&path), Ok(false)) {
        end.observe_members(0);
        return decision(state(Some(placement), &path), SweepDecision::Gone);
    }
    if let FreezeOutcome::Frozen(frozen) =
        subc_cgroup::freeze_path(placement, &path, FREEZE_BOUND).await
    {
        if let Err(error) = signal_frozen_reported(&frozen, Signal::Terminate, end) {
            end.failed = true;
            tracing::warn!(path = %path.display(), %error, "frozen carried-cgroup TERM failed");
        }
        drop(frozen);
        let deadline = tokio::time::Instant::now() + bounds.term_grace;
        loop {
            if matches!(populated(&path), Ok(false)) {
                return decision(state(Some(placement), &path), SweepDecision::Terminated);
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
    }
    kill_checked(placement, &path, end);
    let deadline = tokio::time::Instant::now() + bounds.kill_bound;
    loop {
        let reason = state(Some(placement), &path);
        if reason
            .as_ref()
            .is_none_or(|reason| !reason.blocks_fresh_copy())
            || tokio::time::Instant::now() >= deadline
        {
            if let Some(RetainedReason::ContainerSurvivors(pids)) = &reason {
                end.observe_members(pids.len());
            }
            return decision(reason, SweepDecision::Killed);
        }
        tokio::time::sleep(POLL).await;
    }
}
