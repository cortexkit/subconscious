//! A small record that an in-place upgrade handed its carried children to a
//! new image that has not finished resuming yet.
//!
//! The old image writes it beside the handover, just before exec. The resumed
//! image deletes the handover while validating it, but keeps this record until
//! it has published its connection file, and deletes it then. If the resumed
//! image fails first, the process exits and a cold daemon starts. Without this
//! record that cold daemon could not tell the carried children (still running,
//! trying to reconnect) from orphans, and its boot sweep would end them. With
//! it, the cold daemon holds exactly the processes it names, after checking
//! each one's recorded identity: it leaves them unsignalled, keeps their
//! modules from starting a second copy, and lets them exit by themselves when
//! their resume is refused. Whatever is still running at the hold deadline is
//! ended with the sweep's verified signals.
//!
//! The file is one JSON object, mode 0600, closed to unknown members:
//! `format` (1), `attempt_id` (the handover's attempt id, lowercase hex),
//! `started_at_ms` and `reconnect_by_ms` (Unix ms, from the handover), and
//! `children`, each with `module_id`, `pid`, `start_time` and, for a carried
//! process-group container, `container` with `pgid` and `created_start_time`.
//! A carried cgroup container isn't named: its live-children row identifies it.
//! It is not authenticated: it can only make a cold boot hold a process that
//! the live-children record already names with the same identity, never
//! signal one.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use rustix::fs::{self as rfs, Mode, OFlags};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    child_roster::ChildRoster,
    live_children::{self, AdoptedPids, RecordedChild, RetainedReason, SweepBounds},
    run_dir_lock::RunDirLock,
    supervise::handover::Handover,
};

pub(crate) const TOMBSTONE_FILE_NAME: &str = "daemon-upgrade.resume-attempt";
const FORMAT: u32 = 1;
/// How long after the carried children's reconnect deadline a cold boot keeps
/// holding them. A carried child whose resume is refused, or whose deadline
/// passes, exits by itself; this leaves it time to do so before any signal.
const HOLD_GRACE: Duration = Duration::from_secs(15);
/// A record whose hold would last longer than this is not trusted: the old
/// image grants a 30 second reconnect window, so a longer one means a wrong
/// clock or a damaged file.
const MAX_HOLD: Duration = Duration::from_secs(120);
/// How often a cold boot checks whether a held child has exited.
const HOLD_POLL: Duration = Duration::from_millis(250);
/// The largest record read. Each child is well under 200 bytes.
const MAX_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Tombstone {
    pub(crate) format: u32,
    pub(crate) attempt_id: String,
    pub(crate) started_at_ms: u64,
    pub(crate) reconnect_by_ms: u64,
    pub(crate) children: Vec<CarriedChild>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CarriedChild {
    pub(crate) module_id: String,
    pub(crate) pid: u32,
    pub(crate) start_time: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) container: Option<CarriedGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CarriedGroup {
    pub(crate) pgid: u32,
    pub(crate) created_start_time: u64,
}

impl Tombstone {
    pub(crate) fn from_handover(handover: &Handover) -> Self {
        Self {
            format: FORMAT,
            attempt_id: handover.attempt_id.to_string(),
            started_at_ms: handover.started_at_ms,
            reconnect_by_ms: handover.reconnect_by_ms,
            children: handover
                .children
                .iter()
                .map(|child| CarriedChild {
                    module_id: child.module_id.clone(),
                    pid: child.pid,
                    start_time: child.start_time,
                    container: child
                        .carried_container
                        .as_ref()
                        .map(|carried| CarriedGroup {
                            pgid: carried.pgid,
                            created_start_time: carried.created_start_time,
                        }),
                })
                .collect(),
        }
    }

    fn hold_until_ms(&self) -> u64 {
        self.reconnect_by_ms
            .saturating_add(HOLD_GRACE.as_millis() as u64)
    }
}

/// The record's path in the run directory that holds `sibling`, such as the
/// handover file or the live-children record.
pub(crate) fn path_beside(sibling: &Path) -> PathBuf {
    sibling.with_file_name(TOMBSTONE_FILE_NAME)
}

/// Write the record durably, replacing any earlier one.
pub(crate) fn write(path: &Path, tombstone: &Tombstone) -> io::Result<()> {
    let bytes = serde_json::to_vec(tombstone).map_err(io::Error::other)?;
    let staging = path.with_extension("tmp");
    let _ = fs::remove_file(&staging);
    let mut file = File::from(
        rfs::open(
            &staging,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(io::Error::from)?,
    );
    let written = file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&staging, path));
    if let Err(error) = written {
        let _ = fs::remove_file(&staging);
        return Err(error);
    }
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Remove the record; a missing one is not an error.
pub(crate) fn remove(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            warn!(path = %path.display(), %error, "could not remove the record of a daemon resume attempt");
        }
    }
}

fn read(path: &Path) -> io::Result<Option<Tombstone>> {
    let file = match rfs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != subc_os::effective_uid() || stat.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "must be a regular file owned by this user and private to it",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut bytes)?;
    let tombstone: Tombstone = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if tombstone.format != FORMAT {
        return Err(io::Error::other(format!(
            "unknown format {}",
            tombstone.format
        )));
    }
    Ok(Some(tombstone))
}

fn now_ms() -> u64 {
    crate::stderr_tail::unix_ms(SystemTime::now())
}

/// What a cold boot holds because it found a fresh record of an unfinished
/// resume: the record's module process rows whose identity it verified, and
/// the carried container rows of those modules.
pub(crate) struct ColdHold {
    path: PathBuf,
    attempt_id: String,
    started_at_ms: u64,
    hold_until: tokio::time::Instant,
    processes: Vec<RecordedChild>,
    containers: Vec<RecordedChild>,
}

impl ColdHold {
    /// Read the record in `owner`'s run directory. A stale, unreadable or
    /// implausible record is removed and ignored, so the boot sweep treats
    /// every child as it would without one.
    pub(crate) fn load(owner: &RunDirLock) -> Option<Self> {
        Self::load_at(owner.live_children_record(), now_ms())
    }

    fn load_at(record: &Path, now_ms: u64) -> Option<Self> {
        let path = path_beside(record);
        let tombstone = match read(&path) {
            Ok(Some(tombstone)) => tombstone,
            Ok(None) => return None,
            Err(error) => {
                warn!(path = %path.display(), %error,
                    "ignoring an unreadable record of a daemon resume attempt");
                remove(&path);
                return None;
            }
        };
        let hold_until_ms = tombstone.hold_until_ms();
        let remaining = hold_until_ms.saturating_sub(now_ms);
        if remaining == 0 || remaining > MAX_HOLD.as_millis() as u64 {
            info!(
                attempt_id = %tombstone.attempt_id,
                reconnect_by_ms = tombstone.reconnect_by_ms,
                "ignoring the record of an earlier daemon resume attempt: its hold deadline is not in the next {} s",
                MAX_HOLD.as_secs()
            );
            remove(&path);
            return None;
        }
        // An unreadable record is the boot sweep's to quarantine; with no rows
        // there is nothing to hold.
        let rows = live_children::read_record_entries(record)
            .map(|(rows, _)| rows)
            .unwrap_or_default();
        let mut processes = Vec::new();
        for row in rows.iter().filter(|row| !row.child.is_carried_container()) {
            let named = tombstone.children.iter().any(|carried| {
                carried.module_id == row.child.module_id
                    && carried.pid == row.child.pid
                    && Some(carried.start_time) == row.child.start_time
            });
            if !named {
                continue;
            }
            if live_children::verified_running(&row.child) {
                processes.push(row.clone());
            } else {
                info!(
                    attempt_id = %tombstone.attempt_id,
                    module_id = %row.child.module_id,
                    pid = row.child.pid,
                    "not holding a carried child: no running process matches its recorded pid, start time and executable"
                );
            }
        }
        let held_modules: BTreeSet<_> = processes
            .iter()
            .map(|row| row.child.module_id.as_str())
            .collect();
        let containers = rows
            .iter()
            .filter(|row| {
                if !held_modules.contains(row.child.module_id.as_str()) {
                    return false;
                }
                // The tombstone names only process groups. A held module's cgroup
                // container is known from its own row, and stays with it.
                if row.child.is_cgroup_container() {
                    return true;
                }
                row.child.is_group_container()
                    && tombstone.children.iter().any(|carried| {
                        carried.module_id == row.child.module_id
                            && carried.container.as_ref().is_some_and(|group| {
                                group.pgid == row.child.pid
                                    && Some(group.created_start_time) == row.child.start_time
                            })
                    })
            })
            .cloned()
            .collect();
        Some(Self {
            path,
            attempt_id: tombstone.attempt_id,
            started_at_ms: tombstone.started_at_ms,
            hold_until: tokio::time::Instant::now() + Duration::from_millis(remaining),
            processes,
            containers,
        })
    }

    /// The pids the boot sweep must hold rather than signal.
    pub(crate) fn protected(&self) -> AdoptedPids {
        let (cgroups, groups): (Vec<_>, Vec<_>) = self
            .containers
            .iter()
            .partition(|row| row.child.is_cgroup_container());
        AdoptedPids::from_classes(
            [],
            self.processes.iter().chain(groups).map(|row| row.child.pid),
        )
        .with_cgroup_containers(
            [],
            cgroups
                .into_iter()
                .map(|row| (row.child.module_id.clone(), row.child.pid)),
        )
    }

    fn held_modules(&self) -> BTreeSet<String> {
        self.processes
            .iter()
            .map(|row| row.child.module_id.clone())
            .collect()
    }

    /// What `server.describe` reports as `last_upgrade` on this daemon.
    pub(crate) fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "attempt_id": self.attempt_id,
            "started_at_ms": self.started_at_ms,
            "outcome": "failed",
            "stage": "daemon_restarted_cold",
            "detail": format!("booted after an unfinished resume, attempt {}", self.attempt_id),
            "held": self.held_modules(),
        })
    }

    pub(crate) fn log_start(&self) {
        let held = self.held_modules();
        info!(
            attempt_id = %self.attempt_id,
            held_modules = ?held,
            hold_ms = self
                .hold_until
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64,
            "booted after an unfinished daemon resume; holding its carried children instead of ending them"
        );
        for row in &self.processes {
            info!(
                attempt_id = %self.attempt_id,
                module_id = %row.child.module_id,
                pid = row.child.pid,
                "holding a carried child of the unfinished resume; its module starts once it exits"
            );
        }
    }

    /// Release each held child once it has exited; at the hold deadline end
    /// what is left with the sweep's verified signals. A carried container is
    /// settled once its module process is gone, under the sweep's usual
    /// rule: members that survive keep blocking a fresh start. Stops early,
    /// leaving the rows and the record for the next boot, if the daemon
    /// begins shutting down.
    pub(crate) async fn run(self, roster: ChildRoster, bounds: SweepBounds) {
        let Self {
            path,
            attempt_id,
            hold_until,
            mut processes,
            mut containers,
            ..
        } = self;
        loop {
            processes.retain(|row| {
                if !live_children::recorded_process_gone(&row.child) {
                    return true;
                }
                info!(%attempt_id, module_id = %row.child.module_id, pid = row.child.pid,
                    "a held carried child exited; its module may start again");
                settle(&roster, row, None);
                false
            });
            let (ready, waiting): (Vec<_>, Vec<_>) = containers.into_iter().partition(|row| {
                !processes
                    .iter()
                    .any(|process| process.child.module_id == row.child.module_id)
            });
            containers = waiting;
            settle_containers(&roster, &attempt_id, ready, bounds).await;
            if processes.is_empty() && containers.is_empty() {
                break;
            }
            if roster.is_closed() {
                return;
            }
            if tokio::time::Instant::now() >= hold_until {
                break;
            }
            tokio::time::sleep_until(hold_until.min(tokio::time::Instant::now() + HOLD_POLL)).await;
        }
        if !processes.is_empty() {
            for (row, decision) in live_children::end_recorded(processes, bounds).await {
                info!(%attempt_id, module_id = %row.child.module_id, pid = row.child.pid,
                    ?decision, "a held carried child was still running at the hold deadline; ended it");
                settle(&roster, &row, decision.retained_reason());
            }
        }
        settle_containers(&roster, &attempt_id, containers, bounds).await;
        remove(&path);
    }
}

async fn settle_containers(
    roster: &ChildRoster,
    attempt_id: &str,
    rows: Vec<RecordedChild>,
    bounds: SweepBounds,
) {
    if rows.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    let placement = roster.cgroup_placement();
    let ended = live_children::end_containers(
        rows,
        bounds,
        #[cfg(target_os = "linux")]
        placement.as_ref(),
        #[cfg(target_os = "linux")]
        roster
            .record_path()
            .unwrap_or(Path::new(live_children::LIVE_CHILDREN_FILE_NAME)),
    )
    .await;
    for (row, reason) in ended {
        match &reason {
            Some(reason) => warn!(
                attempt_id,
                module_id = %row.child.module_id,
                pgid = row.child.pid,
                waiting = %reason.waiting_message(row.child.pid),
                "a held carried container still has members; the module starts once they exit"
            ),
            None => info!(attempt_id, module_id = %row.child.module_id, pgid = row.child.pid,
                "a held carried container is empty; its module may start again"),
        }
        settle(roster, &row, reason);
    }
}

fn settle(roster: &ChildRoster, row: &RecordedChild, outcome: Option<RetainedReason>) {
    if let Err(error) = roster.settle_held_row(&row.child, outcome) {
        warn!(module_id = %row.child.module_id, pid = row.child.pid, %error,
            "could not record the end of a cold boot's hold on a carried child");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_children::{
        read_record, record_path, sweep_orphans, write_record, ExecutableIdentity, LiveChild,
        SweepDecision,
    };
    use cortexkit_test_support::ScratchDir;
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Command, Stdio};

    struct Owned(Child);

    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn sleep_program() -> PathBuf {
        ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
            .expect("sleep is installed")
    }

    /// A child of this test standing in for a carried module process,
    /// recorded the way the daemon records one at spawn.
    fn spawn_recorded(module_id: &str) -> (Owned, LiveChild) {
        let program = sleep_program();
        let child = Command::new(&program)
            .arg("60")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let entry = LiveChild {
            container: None,
            module_id: module_id.to_owned(),
            pid: child.id(),
            protocol: subc_control::ModuleProtocol::None,
            start_time: subc_os::start_time(child.id()),
            executable: subc_os::file_identity(&program).map(ExecutableIdentity::from),
            cgroup_name: None,
        };
        assert!(entry.start_time.is_some() && entry.executable.is_some());
        // Until its exec completes the child still runs this test's image.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !live_children::verified_running(&entry) {
            assert!(
                std::time::Instant::now() < deadline,
                "child never ran sleep"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        (Owned(child), entry)
    }

    fn tombstone_for(children: &[&LiveChild], reconnect_by_ms: u64) -> Tombstone {
        Tombstone {
            format: FORMAT,
            attempt_id: "0123456789abcdef0123456789abcdef".into(),
            started_at_ms: reconnect_by_ms.saturating_sub(31_000),
            reconnect_by_ms,
            children: children
                .iter()
                .map(|child| CarriedChild {
                    module_id: child.module_id.clone(),
                    pid: child.pid,
                    start_time: child.start_time.unwrap(),
                    container: None,
                })
                .collect(),
        }
    }

    fn quick() -> SweepBounds {
        SweepBounds {
            term_grace: Duration::from_millis(300),
            kill_bound: Duration::from_secs(2),
        }
    }

    #[tokio::test]
    async fn a_fresh_record_holds_the_matching_children_instead_of_ending_them() {
        let dir = ScratchDir::new("cold-hold-fresh");
        let path = record_path(&dir);
        let (mut child, entry) = spawn_recorded("carried");
        let (mut other, orphan) = spawn_recorded("orphan");
        write_record(&path, &[entry.clone(), orphan.clone()]).unwrap();
        write(
            &path_beside(&path),
            &tombstone_for(&[&entry], now_ms() + 30_000),
        )
        .unwrap();
        let owner = RunDirLock::acquire(&path).unwrap();

        let hold = ColdHold::load(&owner).expect("a fresh record is trusted");
        assert_eq!(hold.held_modules(), BTreeSet::from(["carried".to_owned()]));
        assert_eq!(
            hold.report()["attempt_id"],
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(hold.report()["stage"], "daemon_restarted_cold");
        let decisions = sweep_orphans(&owner, &hold.protected(), quick()).await;

        assert_eq!(
            decisions,
            vec![
                (entry.clone(), SweepDecision::Held),
                (orphan, SweepDecision::Terminated),
            ]
        );
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "a held carried child must not be signalled"
        );
        assert_eq!(other.0.wait().unwrap().signal(), Some(15));
        assert_eq!(read_record(&path).unwrap(), vec![entry]);
        assert!(
            path_beside(&path).exists(),
            "the record stays until the hold ends"
        );
    }

    #[tokio::test]
    async fn a_stale_record_or_a_changed_identity_is_not_trusted() {
        // Past its hold deadline: ignored and removed, and the child is
        // ended as any orphan is.
        let dir = ScratchDir::new("cold-hold-stale");
        let path = record_path(&dir);
        let (mut child, entry) = spawn_recorded("carried");
        write_record(&path, std::slice::from_ref(&entry)).unwrap();
        let stale = now_ms() - HOLD_GRACE.as_millis() as u64 - 1_000;
        write(&path_beside(&path), &tombstone_for(&[&entry], stale)).unwrap();
        let owner = RunDirLock::acquire(&path).unwrap();
        assert!(ColdHold::load(&owner).is_none());
        assert!(!path_beside(&path).exists());
        let decisions = sweep_orphans(&owner, &AdoptedPids::none(), quick()).await;
        assert_eq!(decisions, vec![(entry, SweepDecision::Terminated)]);
        assert_eq!(child.0.wait().unwrap().signal(), Some(15));
        drop(owner);

        // A record naming a start time other than the recorded one holds
        // nothing, so the matching recorded child is ended as before.
        let dir = ScratchDir::new("cold-hold-other-start");
        let path = record_path(&dir);
        let (mut child, entry) = spawn_recorded("carried");
        write_record(&path, std::slice::from_ref(&entry)).unwrap();
        let mut reused = entry.clone();
        reused.start_time = entry.start_time.map(|start| start + 1);
        write(
            &path_beside(&path),
            &tombstone_for(&[&reused], now_ms() + 30_000),
        )
        .unwrap();
        let owner = RunDirLock::acquire(&path).unwrap();
        let hold = ColdHold::load(&owner).expect("a fresh record still reports the attempt");
        assert!(hold.held_modules().is_empty());
        let decisions = sweep_orphans(&owner, &hold.protected(), quick()).await;
        assert_eq!(decisions, vec![(entry, SweepDecision::Terminated)]);
        assert_eq!(child.0.wait().unwrap().signal(), Some(15));
        drop(owner);

        // The record and the tombstone agree, but the running process has
        // another executable: not held, and the sweep's own identity check
        // leaves it unsignalled as a mismatch.
        let dir = ScratchDir::new("cold-hold-other-image");
        let path = record_path(&dir);
        let (mut child, mut entry) = spawn_recorded("carried");
        let other_image = std::env::current_exe().unwrap();
        entry.executable = subc_os::file_identity(&other_image).map(ExecutableIdentity::from);
        write_record(&path, std::slice::from_ref(&entry)).unwrap();
        write(
            &path_beside(&path),
            &tombstone_for(&[&entry], now_ms() + 30_000),
        )
        .unwrap();
        let owner = RunDirLock::acquire(&path).unwrap();
        let hold = ColdHold::load(&owner).expect("a fresh record still reports the attempt");
        assert!(hold.held_modules().is_empty());
        let decisions = sweep_orphans(&owner, &hold.protected(), quick()).await;
        assert_eq!(
            decisions,
            vec![(
                entry,
                SweepDecision::Mismatched(live_children::IdentityVerdict::ExecutableDiffers)
            )]
        );
        assert!(child.0.try_wait().unwrap().is_none());
    }

    #[tokio::test]
    async fn the_hold_releases_exited_children_and_ends_the_rest_at_its_deadline() {
        let dir = ScratchDir::new("cold-hold-run");
        let path = record_path(&dir);
        let (mut leaving, exits) = spawn_recorded("leaves");
        let (mut staying, stays) = spawn_recorded("stays");
        write_record(&path, &[exits.clone(), stays.clone()]).unwrap();
        // Holds for about 1.5 s.
        let reconnect_by = now_ms() + 1_500 - HOLD_GRACE.as_millis() as u64;
        write(
            &path_beside(&path),
            &tombstone_for(&[&exits, &stays], reconnect_by),
        )
        .unwrap();
        let owner = RunDirLock::acquire(&path).unwrap();
        let hold = ColdHold::load(&owner).unwrap();
        let protected = hold.protected();
        sweep_orphans(&owner, &protected, quick()).await;
        let roster = ChildRoster::default();
        roster.record_to_owned(&owner, &protected);
        assert!(roster.previous_instance("leaves").is_some());
        assert!(roster.previous_instance("stays").is_some());

        let started = tokio::time::Instant::now();
        let run = tokio::spawn(hold.run(roster.clone(), quick()));
        // A carried child refused its resume exits by itself.
        leaving.0.kill().unwrap();
        leaving.0.wait().unwrap();
        let deadline = started + Duration::from_secs(1);
        while roster.previous_instance("leaves").is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "an exited child was not released before the hold deadline"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            roster.previous_instance("stays").is_some(),
            "a running held child keeps blocking a fresh copy"
        );
        assert!(staying.0.try_wait().unwrap().is_none());

        run.await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(1_000));
        assert_eq!(staying.0.wait().unwrap().signal(), Some(15));
        assert!(roster.previous_instance("stays").is_none());
        assert!(read_record(&path).unwrap().is_empty());
        assert!(!path_beside(&path).exists());
    }
}
