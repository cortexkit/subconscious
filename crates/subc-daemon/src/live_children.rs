//! The live-children record and the boot-time orphan sweep.
//!
//! Supervised modules lead their own process groups (see `spawn_child_in_slot`),
//! so when the daemon dies without running its shutdown stop (a crash, an OOM
//! kill, SIGKILL) nothing ends the children that do not exit on EOF: every
//! `protocol: "none"` child, which has no connection to see EOF on, and any
//! module that ignores it. The next daemon would then start fresh copies
//! beside them, fighting over ports and stores.
//!
//! So the daemon keeps a record, in its run directory, of every child in its
//! roster: rewritten whole (temp file, then rename) on each admit and release,
//! so a reader only ever sees a complete record. At boot, before any module is
//! spawned, the boot-time sweep reads the previous daemon's record and ends every
//! listed process that is still the process that was recorded.
//!
//! "Still the process that was recorded" is three checks, and a process that
//! fails any of them is never signalled: the pid, the kernel's start time for
//! it (a reaped pid can be reused by an unrelated process, which then has a
//! later start time), and the device and inode of the image it is executing
//! (which catches a reuse inside one start-time tick). The start time and
//! image come from the `subc-os` crate, the only place those reads need unsafe
//! code. On macOS, `/bin/sh` is a launcher that re-execs its selected shell;
//! when recording that image, also retain the selected interpreter's identity.
//! Matching never resolves the shell selection again after a crash or upgrade.
//!
//! On Windows the job object is the primary crash cleanup. The sweep is a
//! fallback: only a matching creation time on a retained process handle permits
//! a forced stop. An inaccessible process or reused PID is left alone.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use subc_control::ModuleProtocol;
use tracing::{error, info, warn};

use crate::run_dir_lock::RunDirLock;

/// The record's file name inside the daemon run directory.
pub(crate) const LIVE_CHILDREN_FILE_NAME: &str = "live-children.json";

#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum ContainerEndReason {
    DaemonShutdown,
    Stop,
    Disable,
    CleanExit,
    BudgetExhausted,
    SpawnFailed,
    #[default]
    SupervisorFailure,
    BootRecovery,
}

impl ContainerEndReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::DaemonShutdown => "daemon_shutdown",
            Self::Stop => "stop",
            Self::Disable => "disable",
            Self::CleanExit => "clean_exit",
            Self::BudgetExhausted => "budget_exhausted",
            Self::SpawnFailed => "spawn_failed",
            Self::SupervisorFailure => "supervisor_failure",
            Self::BootRecovery => "boot_recovery",
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ContainerEnd {
    pub(crate) reason: ContainerEndReason,
    members: Option<(std::time::Instant, usize)>,
    pub(crate) failed: bool,
    signals: Vec<(std::time::Instant, &'static str)>,
}

impl ContainerEnd {
    pub(crate) fn signal(&mut self, signal: &'static str) {
        if self.signals.last().map(|&(_, last)| last) != Some(signal) {
            self.signals.push((std::time::Instant::now(), signal));
        }
    }

    #[cfg(unix)]
    pub(crate) fn observe_members(&mut self, members: usize) {
        // The first complete count is closest to the start of teardown.
        self.members
            .get_or_insert_with(|| (std::time::Instant::now(), members));
    }

    #[cfg(unix)]
    pub(crate) fn merge(&mut self, other: Self) {
        self.members = self.members.into_iter().chain(other.members).min();
        self.failed |= other.failed;
        self.signals.extend(other.signals);
    }

    pub(crate) fn log(&self, module_id: &str) {
        let reason = self.reason.as_str();
        let members = self
            .members
            .map_or_else(|| "unknown".into(), |(_, n)| n.to_string());
        let signals = if self.signals.is_empty() {
            "none".into()
        } else {
            // Shutdown can send KILL while container recovery is still waiting
            // for members to respond to TERM.
            let mut ordered = self.signals.clone();
            ordered.sort_by_key(|&(at, _)| at);
            let mut signals: Vec<_> = ordered.into_iter().map(|(_, signal)| signal).collect();
            signals.dedup();
            signals.join(",")
        };
        if self.failed {
            warn!(%module_id, %reason, %members, %signals, "carried container teardown incomplete or signal failed");
        } else {
            info!(%module_id, %reason, %members, %signals, "ended a carried container");
        }
    }
}

/// Bumped on any change a previous daemon's reader would misread. A record
/// with another version is not swept: nothing in it is trusted enough to
/// signal on.
const RECORD_VERSION: u32 = 2;

/// The device and inode of the executable a child was recorded running.
///
/// On macOS, `/bin/sh` re-execs the shell `/private/var/select/sh` points to
/// (see `man sh`), so a `#!/bin/sh` module's image changes once after launch.
/// For that image only, the identity also records the selected shell, read at
/// launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutableIdentity {
    /// Device number on Unix; zero for a Windows file identity.
    pub device: u64,
    /// Inode number on Unix; zero for a Windows file identity.
    pub inode: u64,
    /// The selected shell for a `/bin/sh` image, read when the child was
    /// recorded; the orphan check never looks it up again, so a selection
    /// changed after a crash cannot make an unrelated process match. Absent on
    /// every other image and in records written before this field existed,
    /// which then match only the executable itself. Daemons that predate the
    /// field ignore it when reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    macos_sh_interpreter: Option<InterpreterIdentity>,
    /// Older daemons reading version-1 `live-children.json` ignore unknown
    /// executable fields, so adding this does not lose the roster on rollback.
    /// Unix omits it, preserving its record bytes. Windows IDs stay here in full;
    /// the legacy device/inode slots are zero, not a truncated Windows file ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    windows_file_identity: Option<WindowsFileIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct WindowsFileIdentity {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct InterpreterIdentity {
    device: u64,
    inode: u64,
}

impl From<subc_os::FileIdentity> for ExecutableIdentity {
    fn from(identity: subc_os::FileIdentity) -> Self {
        // This runs when the supervisor records a confirmed module image, so the
        // shell selection is read at launch time, never at sweep time.
        #[cfg(target_os = "macos")]
        let macos_sh_interpreter = recorded_sh_interpreter(identity);
        #[cfg(not(target_os = "macos"))]
        let macos_sh_interpreter = None;
        Self {
            device: identity.device,
            inode: identity.inode,
            macos_sh_interpreter,
            windows_file_identity: None,
        }
    }
}

#[cfg(windows)]
impl From<subc_os::WindowsFileIdentity> for ExecutableIdentity {
    fn from(identity: subc_os::WindowsFileIdentity) -> Self {
        Self {
            device: 0,
            inode: 0,
            macos_sh_interpreter: None,
            windows_file_identity: Some(WindowsFileIdentity {
                volume_serial_number: identity.volume_serial_number,
                file_id: identity.file_id,
            }),
        }
    }
}

#[cfg(target_os = "macos")]
fn recorded_sh_interpreter(image: subc_os::FileIdentity) -> Option<InterpreterIdentity> {
    if subc_os::file_identity(Path::new("/bin/sh")) != Some(image) {
        return None;
    }
    // `man sh` names bash, dash and zsh as the only shells `/bin/sh` re-execs.
    // Any other or missing selection records nothing extra, so the orphan check
    // matches only `/bin/sh` itself.
    let selected = fs::canonicalize("/private/var/select/sh").ok()?;
    if !["/bin/bash", "/bin/dash", "/bin/zsh"]
        .iter()
        .any(|shell| selected == Path::new(shell))
    {
        return None;
    }
    let interpreter = subc_os::file_identity(&selected)?;
    Some(InterpreterIdentity {
        device: interpreter.device,
        inode: interpreter.inode,
    })
}

impl ExecutableIdentity {
    fn matches(self, running: subc_os::FileIdentity) -> bool {
        let direct = self.device == running.device && self.inode == running.inode;
        #[cfg(target_os = "macos")]
        let via_interpreter = self.macos_sh_interpreter.is_some_and(|interpreter| {
            interpreter.device == running.device && interpreter.inode == running.inode
        });
        #[cfg(not(target_os = "macos"))]
        let via_interpreter = false;
        direct || via_interpreter
    }
}

/// A container entry outlives its original leader and every launch generation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerIdentity {
    pub pgid: Option<u32>,
    pub created_start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_path: Option<PathBuf>,
}

#[cfg(unix)]
impl ContainerIdentity {
    fn current_boot(&self) -> io::Result<bool> {
        let current = subc_os::boot_id::is_current(self.boot_id.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "recorded container has no boot identity",
            )
        })?)?;
        if current && self.session_id.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recorded container has no session identity",
            ));
        }
        Ok(current)
    }

    fn group(&self) -> io::Result<crate::group_recovery::RecordedGroup<'_>> {
        let missing = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "recorded container has no complete boot, session and process-group identity",
            )
        };
        Ok(crate::group_recovery::RecordedGroup {
            pgid: self.pgid.ok_or_else(missing)?,
            created_start_time: self.created_start_time.ok_or_else(missing)?,
            boot_id: self.boot_id.as_deref().ok_or_else(missing)?,
            session_id: self.session_id.ok_or_else(missing)?,
        })
    }

    #[cfg(test)]
    pub(crate) fn test_metadata() -> Self {
        Self {
            boot_id: Some(subc_os::boot_id::current().unwrap()),
            session_id: subc_os::process_group::session_id(std::process::id()).unwrap(),
            ..Self::default()
        }
    }
}

/// One roster entry as recorded on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveChild {
    pub module_id: String,
    pub pid: u32,
    pub protocol: ModuleProtocol,
    /// `subc_os::start_time` read right after spawn. `None` where the platform
    /// has no source, and then the entry is never signalled.
    pub start_time: Option<u64>,
    /// The running image's device and inode, read after exec at spawn. This
    /// includes PATH resolution and a script's interpreter. `None` if the image
    /// could not be read, and then the entry is never signalled.
    pub executable: Option<ExecutableIdentity>,
    /// The child's cgroup directory name, when it was placed in one (Linux).
    pub cgroup_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerIdentity>,
}

impl LiveChild {
    /// Whether this row records a carried process-group container rather than
    /// a module process. Such a row is written under the group's first module
    /// process, whose pid is the group id.
    pub(crate) fn is_group_container(&self) -> bool {
        self.container
            .as_ref()
            .is_some_and(|container| container.pgid == Some(self.pid))
    }

    /// Whether this row records a carried cgroup container rather than a
    /// module process. It is written under the first module process that was
    /// started in the cgroup, which can have exited long ago or still run
    /// beside the module's own row with the same pid. A module process's own
    /// row can name its cgroup too, but never when a container was created.
    pub(crate) fn is_cgroup_container(&self) -> bool {
        self.container.as_ref().is_some_and(|container| {
            container.pgid.is_none()
                && container.created_start_time.is_some()
                && container.cgroup_path.is_some()
        })
    }

    /// Whether this row records a container that a module keeps across its
    /// restarts, of either kind.
    pub(crate) fn is_carried_container(&self) -> bool {
        self.is_group_container() || self.is_cgroup_container()
    }
}

/// Daemon-private fields travel with the child's identity in the v2 record,
/// but aren't part of the public inspection API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedChild {
    #[serde(flatten)]
    pub(crate) child: LiveChild,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_resume_token_sha256"
    )]
    pub(crate) resume_token_sha256: Option<String>,
}

pub(crate) fn valid_resume_token_sha256(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_resume_token_sha256<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    // A damaged hash cannot resume a child, but must not prevent a cold start
    // from using that child's process identity for orphan recovery.
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(hash) if valid_resume_token_sha256(&hash) => Some(hash),
        _ => None,
    })
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordFile<Child> {
    version: u32,
    children: Vec<Child>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retained_reasons: BTreeMap<u32, RetainedReason>,
}

/// Replace the record at `path` with `children`.
#[cfg(test)]
pub(crate) fn write_record(path: &Path, children: &[LiveChild]) -> io::Result<()> {
    write_record_with_reasons(path, children, BTreeMap::new())
}

pub(crate) fn write_record_with_reasons<Child: Serialize>(
    path: &Path,
    children: &[Child],
    retained_reasons: BTreeMap<u32, RetainedReason>,
) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(&RecordFile {
        version: RECORD_VERSION,
        children: children.iter().collect(),
        retained_reasons,
    })
    .map_err(io::Error::other)?;
    write_atomically(path, &bytes, |_| Ok(()))
}

/// Why a record could not be used.
#[derive(Debug)]
pub enum RecordReadError {
    /// The file could not be read for a reason other than being absent.
    Io(io::Error),
    /// The contents could not be decoded as a roster record.
    Malformed(serde_json::Error),
    /// The record decoded, but its version is not supported.
    UnknownVersion(u32),
}

impl std::fmt::Display for RecordReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not read the record: {error}"),
            Self::Malformed(error) => write!(f, "the record is not valid: {error}"),
            Self::UnknownVersion(version) => {
                write!(
                    f,
                    "the record has version {version}, expected {RECORD_VERSION}"
                )
            }
        }
    }
}

impl std::error::Error for RecordReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Malformed(error) => Some(error),
            Self::UnknownVersion(_) => None,
        }
    }
}

/// A snapshot of a decoded `live-children.json` record, not a liveness check.
#[derive(Debug)]
pub struct LiveChildrenRoster {
    /// The version recorded on disk.
    pub version: u32,
    pub children: Vec<LiveChild>,
    /// Reasons why entries were retained, keyed by pid.
    pub retained_reasons: BTreeMap<u32, RetainedReason>,
}

/// Read the daemon's `live-children.json` at `path` without modifying it.
///
/// A missing file returns `Ok(None)`, distinct from a present roster with no
/// children. Versions 1 and 2 are supported. This reader never sweeps processes
/// or quarantines the record.
///
/// # Errors
///
/// Returns [`RecordReadError::Io`] for other read failures,
/// [`RecordReadError::Malformed`] if the file cannot be decoded, or
/// [`RecordReadError::UnknownVersion`] if it decodes with an unsupported version.
pub fn read_live_children_roster(
    path: &Path,
) -> Result<Option<LiveChildrenRoster>, RecordReadError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(RecordReadError::Io(error)),
    };
    let record: RecordFile<LiveChild> =
        serde_json::from_slice(&bytes).map_err(RecordReadError::Malformed)?;
    if !matches!(record.version, 1 | 2) {
        return Err(RecordReadError::UnknownVersion(record.version));
    }
    Ok(Some(LiveChildrenRoster {
        version: record.version,
        children: record.children,
        retained_reasons: record.retained_reasons,
    }))
}

/// The children listed at `path`. A missing file is an empty record: the
/// previous daemon never spawned anything, or this is the first boot.
#[cfg(test)]
pub(crate) fn read_record(path: &Path) -> Result<Vec<LiveChild>, RecordReadError> {
    read_record_with_reasons(path).map(|(children, _)| children)
}

#[cfg(test)]
pub(crate) fn read_record_with_reasons(
    path: &Path,
) -> Result<(Vec<LiveChild>, BTreeMap<u32, RetainedReason>), RecordReadError> {
    read_record_entries(path).map(|(children, reasons)| {
        (
            children.into_iter().map(|entry| entry.child).collect(),
            reasons,
        )
    })
}

pub(crate) fn read_record_entries(
    path: &Path,
) -> Result<(Vec<RecordedChild>, BTreeMap<u32, RetainedReason>), RecordReadError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((Vec::new(), BTreeMap::new()))
        }
        Err(error) => return Err(RecordReadError::Io(error)),
    };
    let record: RecordFile<RecordedChild> =
        serde_json::from_slice(&bytes).map_err(RecordReadError::Malformed)?;
    if !matches!(record.version, 1 | RECORD_VERSION) {
        return Err(RecordReadError::UnknownVersion(record.version));
    }
    Ok((record.children, record.retained_reasons))
}

/// Preserve an unusable record as a durable fail-closed marker. Only offline
/// administration may remove it after establishing that no old module processes
/// or helpers remain.
pub(crate) fn quarantine_record(path: &Path, error: &RecordReadError) -> io::Result<PathBuf> {
    quarantine_record_named(path, error, "", false)
}

#[cfg(unix)]
pub(crate) fn quarantine_failed_admission(
    path: &Path,
    reason: &str,
    source: &io::Error,
) -> io::Result<PathBuf> {
    // The filename remains the durable marker. Keep a readable cause there as
    // well, so a restart can explain the failure without modifying the evidence.
    let label: String = source
        .to_string()
        .chars()
        .take(96)
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let suffix = format!(".failed-late-admission-write.{label}");
    quarantine_record_named(
        path,
        &RecordReadError::Io(io::Error::other(reason)),
        &suffix,
        true,
    )
}

fn quarantine_record_named(
    path: &Path,
    error: &RecordReadError,
    suffix: &str,
    allow_missing: bool,
) -> io::Result<PathBuf> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    loop {
        let quarantine = directory.join(format!(
            "{name}.quarantined.{}.{}{suffix}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::symlink_metadata(&quarantine) {
            Ok(_) => continue,
            Err(found) if found.kind() == io::ErrorKind::NotFound => {}
            Err(found) => return Err(found),
        }
        // The daemon owns the run-directory lock. Never replace a quarantine
        // from an earlier boot, even if its PID and sequence were reused.
        match replace_record(path, &quarantine, directory) {
            Err(found) if allow_missing && found.kind() == io::ErrorKind::NotFound => {
                // A failed first write may have left no original record. There
                // is then no evidence to rename, but absence must not erase the
                // failure marker at the next daemon start.
                use std::io::Write;
                let mut marker = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&quarantine)?;
                writeln!(marker, "{error}")?;
                marker.sync_all()?;
                #[cfg(unix)]
                fs::File::open(directory)?.sync_all()?;
            }
            result => result?,
        }
        error!(path = %path.display(), quarantine = %quarantine.display(), %error,
            "live-children record quarantined; carried modules remain blocked until offline clearance");
        return Ok(quarantine);
    }
}

/// The presence of a quarantine marker means past child identities are lost.
/// A newer readable roster cannot prove that those earlier children are gone.
pub fn quarantine_block(path: &Path) -> Option<String> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let prefix = format!("{name}.quarantined.");
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("cannot verify recovery quarantines: {error}")),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Some(format!("cannot verify recovery quarantines: {error}")),
        };
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let cause = if entry
                .file_name()
                .to_string_lossy()
                .contains(".failed-late-admission-write.")
            {
                "failed late admission write; "
            } else {
                ""
            };
            return Some(format!(
                "{cause}unknown previous container identity: quarantined recovery record {}; offline clearance is required",
                entry.path().display()
            ));
        }
    }
    None
}

/// Remove the temporary record files that an earlier daemon left behind when
/// it ended between writing one and renaming it over the record.
///
/// Requiring the run-directory lock means no running daemon can still be about
/// to rename one. The caller runs this before this daemon's first record
/// write, because an in-place upgrade keeps the process id: a leftover could
/// otherwise have the very name the new image wants to create.
///
/// Only regular files with exactly the name [`write_atomically`] gives them
/// go. A failure is logged and startup continues.
pub(crate) fn remove_leftover_temporaries(owner: &RunDirLock) {
    let record = owner.live_children_record();
    let directory = record.parent().unwrap_or_else(|| Path::new("."));
    let name = record.file_name().unwrap_or_default().to_string_lossy();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            warn!(path = %directory.display(), %error, "could not look for leftover temporary record files");
            return;
        }
    };
    for entry in entries.flatten() {
        let file = entry.file_name();
        // `file_type` does not follow a symlink.
        if !file
            .to_str()
            .is_some_and(|file| is_temporary_name(file, &name))
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {
                info!(path = %path.display(), "removed a temporary record file left by an earlier daemon")
            }
            Err(error) => {
                warn!(path = %path.display(), %error, "could not remove a leftover temporary record file")
            }
        }
    }
}

fn temporary_name(record: &str, pid: u32, sequence: u64) -> String {
    format!(".{record}.{pid}.{sequence}.tmp")
}

fn is_temporary_name(file: &str, record: &str) -> bool {
    let numbers = file
        .strip_prefix(&format!(".{record}."))
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .and_then(|numbers| numbers.split_once('.'));
    let Some((Ok(pid), Ok(sequence))) =
        numbers.map(|(pid, sequence)| (pid.parse::<u32>(), sequence.parse::<u64>()))
    else {
        return false;
    };
    // Rebuilding the name refuses spellings such as `+1` or `007`, which parse
    // as numbers but which the daemon never writes.
    file == temporary_name(record, pid, sequence)
}

/// Write `bytes` to a new file beside `path`, then rename it over `path`.
///
/// Rename within one directory is atomic, so `path` always holds either the
/// previous complete record or the new one, never a prefix, whenever the
/// daemon dies. `before_rename` runs between the two steps; it exists so a
/// test can fail the write at that point. Sync the file before replacement and
/// the containing directory afterwards so successful admission is durable.
fn write_atomically(
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| LIVE_CHILDREN_FILE_NAME.to_owned());
    let temp = directory.join(temporary_name(
        &file_name,
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
    ));
    let result = write_new_owner_only(&temp, bytes)
        .and_then(|()| before_rename(&temp))
        .and_then(|()| replace_record(&temp, path, directory));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn replace_record(temp: &Path, path: &Path, directory: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let _ = directory;
        // The temp file's bytes were synced before this point. Plain rename
        // (MoveFileExW with replace) is used rather than a write-through
        // replace helper because it succeeds while another process holds the
        // destination open with the default share mode, which a concurrent
        // reader of this record does. Windows has no directory fsync.
        fs::rename(temp, path)
    }
    #[cfg(not(windows))]
    {
        fs::rename(temp, path)?;
        #[cfg(unix)]
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_FILE_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_file_sync() {
    FAIL_NEXT_FILE_SYNC.set(true);
}

fn write_new_owner_only(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Pids and module ids of a user's processes: nobody else's business.
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    #[cfg(test)]
    if FAIL_NEXT_FILE_SYNC.replace(false) {
        return Err(io::Error::other("injected live-children file sync failure"));
    }
    file.sync_all()
}

/// Children owned by the new daemon image after a handover. The orphan sweep
/// must leave both verified adoptees and unresolved children alone.
#[derive(Debug, Clone, Default)]
pub(crate) struct AdoptedPids {
    adopted: BTreeSet<u32>,
    held: BTreeSet<u32>,
    // Rows of carried cgroup containers, by module and pid. Unlike a process
    // group's pin, a cgroup's first process is reaped when it exits, so its
    // pid can belong to another module by now.
    adopted_cgroups: BTreeSet<(String, u32)>,
    held_cgroups: BTreeSet<(String, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtectedChild {
    Adopted,
    Held,
}

impl AdoptedPids {
    pub(crate) fn none() -> Self {
        Self::default()
    }

    // The startup adoption path supplies the two sets after reconciliation.
    #[allow(dead_code)]
    pub(crate) fn from_classes(
        adopted: impl IntoIterator<Item = u32>,
        held: impl IntoIterator<Item = u32>,
    ) -> Self {
        Self {
            adopted: adopted.into_iter().collect(),
            held: held.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Protect the rows of carried cgroup containers as well, each given by
    /// its module and recorded pid. The pids alone never protect such a row.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_cgroup_containers(
        mut self,
        adopted: impl IntoIterator<Item = (String, u32)>,
        held: impl IntoIterator<Item = (String, u32)>,
    ) -> Self {
        self.adopted_cgroups.extend(adopted);
        self.held_cgroups.extend(held);
        self
    }

    pub(crate) fn protection(&self, child: &LiveChild) -> Option<ProtectedChild> {
        let (held, adopted) = if child.is_cgroup_container() {
            let row = (child.module_id.clone(), child.pid);
            (
                self.held_cgroups.contains(&row),
                self.adopted_cgroups.contains(&row),
            )
        } else {
            (
                self.held.contains(&child.pid),
                self.adopted.contains(&child.pid),
            )
        };
        // If a caller lists a row in both sets, keep the stricter protection.
        if held {
            Some(ProtectedChild::Held)
        } else if adopted {
            Some(ProtectedChild::Adopted)
        } else {
            None
        }
    }
}

/// Whether a live process is the one a record entry describes.
// Only the Linux and macOS sweep compares identities and signals; elsewhere
// the record is logged and these go unused.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityVerdict {
    Matches,
    #[cfg(target_os = "linux")]
    MatchesWithExecutablePermissionDenied,
    #[cfg(target_os = "linux")]
    ProcessHidden,
    PidDiffers,
    StartTimeUnrecorded,
    StartTimeDiffers,
    ExecutableUnrecorded,
    ExecutableUnreadable,
    ExecutableDiffers,
}

impl IdentityVerdict {
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    fn permits_signal(self) -> bool {
        match self {
            Self::Matches => true,
            #[cfg(target_os = "linux")]
            Self::MatchesWithExecutablePermissionDenied => true,
            _ => false,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Matches => "matches",
            #[cfg(target_os = "linux")]
            Self::MatchesWithExecutablePermissionDenied => {
                "pid and start time match; executable not readable (non-dumpable)"
            }
            #[cfg(target_os = "linux")]
            Self::ProcessHidden => "process still exists but its procfs entry is hidden",
            Self::PidDiffers => "the observed process has another pid",
            Self::StartTimeUnrecorded => "no start time was recorded at spawn",
            Self::StartTimeDiffers => {
                "the pid now belongs to a process with another start time (pid reused)"
            }
            Self::ExecutableUnrecorded => "no executable identity was recorded at spawn",
            Self::ExecutableUnreadable => "the process's executable could not be read",
            Self::ExecutableDiffers => "the process is running another executable",
        }
    }

    fn refusal(self) -> SweepDecision {
        match self {
            Self::PidDiffers | Self::StartTimeDiffers | Self::ExecutableDiffers => {
                SweepDecision::Mismatched(self)
            }
            _ => SweepDecision::Unverifiable(self.describe().to_owned()),
        }
    }
}

/// Compare a record entry with what is running at `observed_pid` now. Only
/// [`IdentityVerdict::Matches`] permits a signal; a field the record lacks or
/// the platform cannot read refuses, like a field that differs.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) fn identity_verdict(
    recorded: &LiveChild,
    observed_pid: u32,
    observed: &subc_os::Observation,
) -> IdentityVerdict {
    if observed_pid != recorded.pid {
        return IdentityVerdict::PidDiffers;
    }
    let Some(start_time) = recorded.start_time else {
        return IdentityVerdict::StartTimeUnrecorded;
    };
    if observed.start_time != start_time {
        return IdentityVerdict::StartTimeDiffers;
    }
    let Some(executable) = recorded.executable else {
        return IdentityVerdict::ExecutableUnrecorded;
    };
    let Some(running) = observed.executable else {
        return IdentityVerdict::ExecutableUnreadable;
    };
    if !executable.matches(running) {
        return IdentityVerdict::ExecutableDiffers;
    }
    IdentityVerdict::Matches
}

/// What the sweep did with one record entry.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SweepDecision {
    /// Claimed by a handover; left running.
    Adopted,
    /// Still owned but not verified at handover; left unsignalled.
    Held,
    /// No process holds the pid any more, or it has exited.
    Gone,
    /// Something holds the pid, but not the recorded process; not signalled.
    Mismatched(IdentityVerdict),
    /// The process could not be inspected; not signalled.
    Unverifiable(String),
    #[cfg(target_os = "linux")]
    AliveButUnobservable,
    /// Matched; exited after SIGTERM.
    Terminated,
    /// Matched; still running at the SIGTERM grace, exited after SIGKILL.
    Killed,
    /// Windows forced stop, confirmed by waiting on the checked process handle.
    #[cfg(windows)]
    ForcedStopped,
    /// Matched and signalled, but still observed at the end of the bound.
    Survived,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ContainerSurvivors(Vec<u32>),
    #[cfg(target_os = "linux")]
    EmptyContainerDirectory,
    /// No process identity source on this platform; not signalled.
    #[cfg_attr(any(target_os = "linux", target_os = "macos"), allow(dead_code))]
    NotSignalledOnThisPlatform,
}

/// Why a previous instance remains recorded. An empty directory awaiting
/// removal is housekeeping only and does not prevent a fresh instance.
/// Kept separately from identity evidence so it can never authorize a signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetainedReason {
    Hidden,
    Unverifiable,
    Survived,
    ContainerSurvivors(Vec<u32>),
    ContainerUnverifiable(String),
    EmptyContainerDirectory,
}

impl RetainedReason {
    pub(crate) fn blocks_fresh_copy(&self) -> bool {
        !matches!(self, Self::EmptyContainerDirectory)
    }

    pub(crate) fn waiting_message(&self, pid: u32) -> String {
        let reason = match self {
            Self::Hidden => "is still running but hidden; it cannot be identified",
            Self::Unverifiable => "is still running but could not be verified",
            Self::Survived => "did not stop",
            Self::ContainerSurvivors(pids) => {
                return format!("waiting: container survivors (pids {pids:?})")
            }
            #[cfg(target_os = "linux")]
            Self::ContainerUnverifiable(error)
                if error.starts_with(crate::cgroup_recovery::EARLIER_COPY) =>
            {
                return format!("waiting: {error}")
            }
            Self::ContainerUnverifiable(error) => {
                return format!("waiting: container survivors could not be verified: {error}")
            }
            Self::EmptyContainerDirectory => {
                return "container stopped; directory removal pending".into()
            }
        };
        format!("waiting: previous instance (pid {pid}) {reason}")
    }
}

#[cfg(unix)]
pub(crate) fn recheck_container(
    entry: &LiveChild,
    #[cfg(target_os = "linux")] placement: Option<&subc_cgroup::Placement>,
    #[cfg(target_os = "linux")] record: &Path,
) -> Option<RetainedReason> {
    let container = entry.container.as_ref()?;
    match container.current_boot() {
        Ok(false) => return None,
        Ok(true) => {}
        Err(error) => return Some(RetainedReason::ContainerUnverifiable(error.to_string())),
    }
    #[cfg(target_os = "linux")]
    if let Some(path) = &container.cgroup_path {
        use crate::cgroup_recovery::{recheck, refused_row, RefusedRow};
        return match refused_row(placement, entry, path, record) {
            Some(RefusedRow::Gone) => None,
            Some(RefusedRow::Blocked(why)) => Some(RetainedReason::ContainerUnverifiable(why)),
            None => recheck(placement, path),
        };
    }
    match container.group() {
        Ok(group) => crate::group_recovery::recheck(group),
        Err(error) => Some(RetainedReason::ContainerUnverifiable(error.to_string())),
    }
}

impl SweepDecision {
    fn is_protected(&self) -> bool {
        matches!(self, Self::Adopted | Self::Held)
    }

    pub(crate) fn retained_reason(&self) -> Option<RetainedReason> {
        match self {
            #[cfg(target_os = "linux")]
            Self::EmptyContainerDirectory => Some(RetainedReason::EmptyContainerDirectory),
            #[cfg(target_os = "linux")]
            Self::AliveButUnobservable => Some(RetainedReason::Hidden),
            Self::Unverifiable(_) => Some(RetainedReason::Unverifiable),
            Self::Survived => Some(RetainedReason::Survived),
            Self::ContainerSurvivors(pids) => {
                Some(RetainedReason::ContainerSurvivors(pids.clone()))
            }
            _ => None,
        }
    }
}

/// How long the sweep waits after each signal.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SweepBounds {
    /// Between SIGTERM and SIGKILL. An orphan's daemon is already gone, so
    /// this only has to let a module finish a clean exit (flush, remove its
    /// socket) that a SIGKILL would skip; it also delays boot, but only when
    /// there is an orphan to end.
    pub(crate) term_grace: Duration,
    /// After SIGKILL. SIGKILL cannot be ignored, so this covers scheduling
    /// and the orphan's new parent reaping it.
    pub(crate) kill_bound: Duration,
}

impl Default for SweepBounds {
    fn default() -> Self {
        Self {
            term_grace: Duration::from_secs(2),
            kill_bound: Duration::from_secs(1),
        }
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
const POLL: Duration = Duration::from_millis(20);

/// End every process the previous daemon's record lists that is still
/// exactly the process recorded, except those in `adopted`, then replace the
/// record with protected children and instances that could not be verified or
/// stopped. Runs before any module is spawned.
///
/// The record is the one in the run directory `owner` locks. Requiring the
/// lock means the record cannot belong to a daemon that is still running:
/// such a daemon would hold the lock itself.
///
/// Every entry is logged with its decision. Returns the decisions for tests.
#[cfg(any(test, not(target_os = "linux")))]
pub(crate) async fn sweep_orphans(
    owner: &RunDirLock,
    adopted: &AdoptedPids,
    bounds: SweepBounds,
) -> Vec<(LiveChild, SweepDecision)> {
    sweep_orphans_with(owner, adopted, bounds, sweep_entries).await
}

#[cfg(target_os = "linux")]
pub(crate) async fn sweep_orphans_with_placement(
    owner: &RunDirLock,
    adopted: &AdoptedPids,
    bounds: SweepBounds,
    placement: Option<&subc_cgroup::Placement>,
) -> Vec<(LiveChild, SweepDecision)> {
    let record = owner.live_children_record();
    sweep_orphans_with(owner, adopted, bounds, |entries, bounds| {
        sweep_entries_with_placement(entries, bounds, placement, record)
    })
    .await
}

#[cfg(target_os = "linux")]
async fn sweep_entries_with_placement(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
    placement: Option<&subc_cgroup::Placement>,
    record: &Path,
) -> Vec<(RecordedChild, SweepDecision)> {
    let mut decisions = Vec::new();
    let mut other = Vec::new();
    for entry in entries {
        if let Some(container) = &entry.child.container {
            let decision = match container.current_boot() {
                Ok(false) => Some(SweepDecision::Gone),
                Ok(true) => None,
                Err(error) => Some(SweepDecision::Unverifiable(error.to_string())),
            };
            if let Some(decision) = decision {
                decisions.push((entry, decision));
                continue;
            }
        }
        if let Some(path) = entry
            .child
            .container
            .as_ref()
            .and_then(|container| container.cgroup_path.as_ref())
        {
            let mut end = ContainerEnd {
                reason: ContainerEndReason::BootRecovery,
                ..Default::default()
            };
            use crate::cgroup_recovery::{refused_row, sweep, RefusedRow};
            let decision = match refused_row(placement, &entry.child, path, record) {
                Some(RefusedRow::Gone) => SweepDecision::Gone,
                Some(RefusedRow::Blocked(why)) => SweepDecision::Unverifiable(why),
                None => sweep(placement, path, bounds, &mut end).await,
            };
            if !matches!(decision, SweepDecision::Gone) || end.members.is_some() {
                end.failed |= matches!(
                    decision,
                    SweepDecision::Unverifiable(_) | SweepDecision::ContainerSurvivors(_)
                );
                end.log(&entry.child.module_id);
            }
            decisions.push((entry, decision));
        } else {
            other.push(entry);
        }
    }
    decisions.extend(sweep_entries(other, bounds).await);
    decisions
}

async fn sweep_orphans_with<F, Fut>(
    owner: &RunDirLock,
    adopted: &AdoptedPids,
    bounds: SweepBounds,
    sweep: F,
) -> Vec<(LiveChild, SweepDecision)>
where
    F: FnOnce(Vec<RecordedChild>, SweepBounds) -> Fut,
    Fut: std::future::Future<Output = Vec<(RecordedChild, SweepDecision)>>,
{
    let path = owner.live_children_record();
    let (entries, previous_reasons) = match read_record_entries(path) {
        Ok(entries) => entries,
        Err(error) => {
            let quarantine = quarantine_record(path, &error);
            error!(
                path = %path.display(),
                %error,
                ?quarantine,
                "live-children record unusable; no orphan sweep, nothing signalled; carried modules must remain blocked"
            );
            // Do not reset an unreadable identity to an empty record. A failed
            // rename leaves the original evidence in place for the next boot.
            return Vec::new();
        }
    };
    // A Held child has no verified identity. Filter it out before passing any
    // entries to platform recovery, which may inspect or signal containers.
    let mut decisions = Vec::new();
    let mut orphans = Vec::new();
    for entry in entries {
        match adopted.protection(&entry.child) {
            Some(ProtectedChild::Adopted) => decisions.push((entry, SweepDecision::Adopted)),
            Some(ProtectedChild::Held) => decisions.push((entry, SweepDecision::Held)),
            None => orphans.push(entry),
        }
    }
    decisions.extend(sweep(orphans, bounds).await);
    for (entry, decision) in &decisions {
        log_decision(&entry.child, decision);
    }
    let retained: Vec<_> = decisions
        .iter()
        .filter(|(_, decision)| decision.is_protected() || decision.retained_reason().is_some())
        .map(|(entry, _)| entry.clone())
        .collect();
    let reasons = decisions
        .iter()
        .filter_map(|(entry, decision)| {
            let reason = match decision {
                SweepDecision::Unverifiable(error) if entry.child.container.is_some() => {
                    Some(RetainedReason::ContainerUnverifiable(error.clone()))
                }
                _ if decision.is_protected() => previous_reasons.get(&entry.child.pid).cloned(),
                _ => decision.retained_reason(),
            };
            reason.map(|reason| (entry.child.pid, reason))
        })
        .collect();
    if let Err(error) = write_record_with_reasons(path, &retained, reasons) {
        warn!(path = %path.display(), %error, "could not reset the live-children record after the orphan sweep");
    }
    decisions
        .into_iter()
        .map(|(entry, decision)| (entry.child, decision))
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn sweep_entries(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
) -> Vec<(RecordedChild, SweepDecision)> {
    sweep_entries_with_verdict(entries, bounds, current_verdict).await
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn sweep_entries_with_verdict(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
    verdict_for: impl Fn(&LiveChild, &subc_os::Process) -> Option<IdentityVerdict>,
) -> Vec<(RecordedChild, SweepDecision)> {
    sweep_entries_with_hooks(entries, bounds, verdict_for, |process, signal| {
        process.signal(signal)
    })
    .await
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn sweep_entries_with_hooks(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
    verdict_for: impl Fn(&LiveChild, &subc_os::Process) -> Option<IdentityVerdict>,
    signal: impl Fn(&subc_os::Process, subc_os::Signal) -> io::Result<bool>,
) -> Vec<(RecordedChild, SweepDecision)> {
    use subc_os::{Process, Signal};
    use tokio::time::{sleep, Instant};

    let mut decisions = Vec::new();
    let mut signalled = Vec::new();
    for entry in entries {
        if let Some(container) = &entry.child.container {
            let mut end = ContainerEnd {
                reason: ContainerEndReason::BootRecovery,
                ..Default::default()
            };
            let decision = match container.current_boot() {
                Ok(false) => SweepDecision::Gone,
                Err(error) => SweepDecision::Unverifiable(error.to_string()),
                Ok(true) => match container.group() {
                    Ok(group) => crate::group_recovery::sweep(group, bounds, &mut end).await,
                    Err(error) => SweepDecision::Unverifiable(error.to_string()),
                },
            };
            if !matches!(decision, SweepDecision::Gone) {
                end.failed |= matches!(decision, SweepDecision::Unverifiable(_));
                end.log(&entry.child.module_id);
            }
            decisions.push((entry, decision));
            continue;
        }
        // Opened before any check, so on Linux the checks and the signal
        // below all refer to one process through its pidfd.
        let process = match Process::open(entry.child.pid) {
            Ok(Some(process)) => process,
            Ok(None) => {
                decisions.push((entry, SweepDecision::Gone));
                continue;
            }
            Err(error) => {
                decisions.push((entry, SweepDecision::Unverifiable(error.to_string())));
                continue;
            }
        };
        match verdict_for(&entry.child, &process) {
            None => decisions.push((entry, SweepDecision::Gone)),
            #[cfg(target_os = "linux")]
            Some(IdentityVerdict::ProcessHidden) => {
                decisions.push((entry, SweepDecision::AliveButUnobservable))
            }
            Some(verdict) if verdict.permits_signal() => {
                let result = signal(&process, Signal::Terminate);
                #[cfg(target_os = "linux")]
                if verdict == IdentityVerdict::MatchesWithExecutablePermissionDenied {
                    info!(
                        module_id = %entry.child.module_id,
                        pid = entry.child.pid,
                        pidfd = process.signals_through_pidfd(),
                        "orphan sweep: pid and start time matched; executable not readable (non-dumpable); requested SIGTERM"
                    );
                } else {
                    info!(
                        module_id = %entry.child.module_id,
                        pid = entry.child.pid,
                        pidfd = process.signals_through_pidfd(),
                        "orphan sweep: previous daemon's child matched pid, start time and executable; requested SIGTERM"
                    );
                }
                #[cfg(not(target_os = "linux"))]
                info!(
                    module_id = %entry.child.module_id,
                    pid = entry.child.pid,
                    pidfd = process.signals_through_pidfd(),
                    "orphan sweep: previous daemon's child matched pid, start time and executable; requested SIGTERM"
                );
                match result {
                    Ok(true) => signalled.push((entry, process)),
                    // It exited between the check and the signal.
                    Ok(false) => decisions.push((entry, SweepDecision::Gone)),
                    Err(error) => {
                        decisions.push((entry, SweepDecision::Unverifiable(error.to_string())))
                    }
                }
            }
            Some(verdict) => decisions.push((entry, verdict.refusal())),
        }
    }

    let departed = |entry: &LiveChild, process: &Process, exited| {
        let verdict = verdict_for(entry, process);
        #[cfg(target_os = "linux")]
        if verdict == Some(IdentityVerdict::ProcessHidden) {
            return Some(SweepDecision::AliveButUnobservable);
        }
        // This process was verified before it was signalled, so a positive
        // mismatch now means the pid has gone (and may already be reused). An
        // unreadable executable is usually the process mid-exit; keep polling
        // rather than recording a verified, signalled child as unverifiable.
        // Whatever is still present at the kill deadline is Survived.
        match verdict {
            None => Some(exited),
            Some(verdict) if verdict.permits_signal() => None,
            Some(verdict) => match verdict.refusal() {
                SweepDecision::Mismatched(_) => Some(exited),
                _ => None,
            },
        }
    };
    let term_deadline = Instant::now() + bounds.term_grace;
    loop {
        signalled.retain(|(entry, process)| {
            if let Some(decision) = departed(&entry.child, process, SweepDecision::Terminated) {
                decisions.push((entry.clone(), decision));
                false
            } else {
                true
            }
        });
        if signalled.is_empty() || Instant::now() >= term_deadline {
            break;
        }
        sleep(POLL).await;
    }

    for (entry, process) in &signalled {
        // Recheck immediately before delivery, not before the log: without a
        // pidfd, the PID could be reused after the earlier check for SIGTERM.
        if !verdict_for(&entry.child, process).is_some_and(IdentityVerdict::permits_signal) {
            continue;
        }
        let _ = signal(process, Signal::Kill);
        warn!(
            module_id = %entry.child.module_id,
            pid = entry.child.pid,
            grace_ms = bounds.term_grace.as_millis() as u64,
            "orphan sweep: previous daemon's child still running after SIGTERM grace; requested SIGKILL"
        );
    }
    let kill_deadline = Instant::now() + bounds.kill_bound;
    loop {
        signalled.retain(|(entry, process)| {
            if let Some(decision) = departed(&entry.child, process, SweepDecision::Killed) {
                decisions.push((entry.clone(), decision));
                false
            } else {
                true
            }
        });
        if signalled.is_empty() || Instant::now() >= kill_deadline {
            break;
        }
        sleep(POLL).await;
    }
    decisions.extend(
        signalled
            .into_iter()
            .map(|(entry, _)| (entry, SweepDecision::Survived)),
    );
    decisions
}

/// `None` once the process has exited; otherwise whether it is still the
/// recorded one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn current_verdict(entry: &LiveChild, process: &subc_os::Process) -> Option<IdentityVerdict> {
    let Some((observed, access)) = process.observe_with_executable_access() else {
        #[cfg(target_os = "linux")]
        if process.is_alive_but_unobservable() {
            return Some(IdentityVerdict::ProcessHidden);
        }
        return None;
    };
    Some(verdict_with_executable_access(
        entry,
        process.pid(),
        &observed,
        access,
    ))
}

/// Whether the recorded process is running now as exactly the process the
/// record describes: the same pid, start time and executable, the identity
/// the sweep requires before it signals.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn verified_running(entry: &LiveChild) -> bool {
    matches!(subc_os::Process::open(entry.pid), Ok(Some(process))
        if current_verdict(entry, &process).is_some_and(IdentityVerdict::permits_signal))
}

/// Whether the recorded process has exited, or its pid now names another
/// process. A process that cannot be inspected is not proven gone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn recorded_process_gone(entry: &LiveChild) -> bool {
    match subc_os::Process::open(entry.pid) {
        Ok(None) => true,
        Ok(Some(process)) => match current_verdict(entry, &process) {
            None => true,
            Some(verdict) if verdict.permits_signal() => false,
            Some(verdict) => matches!(verdict.refusal(), SweepDecision::Mismatched(_)),
        },
        Err(_) => false,
    }
}

/// End record entries outside the boot sweep, with the same verified
/// SIGTERM, grace and SIGKILL (or, for a container row, the same recovery of
/// its recorded anchor), and log each decision as the sweep does.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn end_recorded(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
) -> Vec<(RecordedChild, SweepDecision)> {
    let decisions = sweep_entries(entries, bounds).await;
    for (entry, decision) in &decisions {
        log_decision(&entry.child, decision);
    }
    decisions
}

/// End carried containers outside the boot sweep under the sweep's own proof,
/// and log each decision. A cgroup is touched only below `placement`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn end_containers(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
    #[cfg(target_os = "linux")] placement: Option<&subc_cgroup::Placement>,
    #[cfg(target_os = "linux")] record: &Path,
) -> Vec<(RecordedChild, Option<RetainedReason>)> {
    #[cfg(target_os = "linux")]
    let decisions = sweep_entries_with_placement(entries, bounds, placement, record).await;
    #[cfg(not(target_os = "linux"))]
    let decisions = sweep_entries(entries, bounds).await;
    decisions
        .into_iter()
        .map(|(entry, decision)| {
            log_decision(&entry.child, &decision);
            let reason = match decision {
                SweepDecision::Unverifiable(error) => {
                    Some(RetainedReason::ContainerUnverifiable(error))
                }
                decision => decision.retained_reason(),
            };
            (entry, reason)
        })
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn verdict_with_executable_access(
    entry: &LiveChild,
    pid: u32,
    observed: &subc_os::Observation,
    _access: subc_os::ExecutableAccess,
) -> IdentityVerdict {
    let verdict = identity_verdict(entry, pid, observed);
    // An ExecutableUnreadable verdict already confirms the recorded PID and
    // Linux start time, ruling out PID reuse. Only permission denial permits
    // signalling without the image; other read failures remain unverifiable.
    #[cfg(target_os = "linux")]
    if verdict == IdentityVerdict::ExecutableUnreadable
        && _access == subc_os::ExecutableAccess::PermissionDenied
    {
        return IdentityVerdict::MatchesWithExecutablePermissionDenied;
    }
    verdict
}

#[cfg(windows)]
async fn sweep_entries(
    entries: Vec<RecordedChild>,
    bounds: SweepBounds,
) -> Vec<(RecordedChild, SweepDecision)> {
    let mut decisions = Vec::new();
    for entry in entries {
        let recorded = entry.child.clone();
        let decision =
            tokio::task::spawn_blocking(move || sweep_windows_entry(&recorded, bounds.kill_bound))
                .await
                .unwrap_or_else(|error| SweepDecision::Unverifiable(error.to_string()));
        if entry.child.container.is_some()
            && matches!(
                decision,
                SweepDecision::ForcedStopped
                    | SweepDecision::Survived
                    | SweepDecision::Unverifiable(_)
            )
        {
            let mut end = ContainerEnd {
                reason: ContainerEndReason::BootRecovery,
                ..Default::default()
            };
            end.failed = !matches!(decision, SweepDecision::ForcedStopped);
            if matches!(
                decision,
                SweepDecision::ForcedStopped | SweepDecision::Survived
            ) {
                end.signal("TerminateProcess");
            }
            end.log(&entry.child.module_id);
        }
        decisions.push((entry, decision));
    }
    decisions
}

/// Whether the recorded pid now belongs to a process that started at another
/// time, or to none. Also answers for a process that can't be opened: a module
/// may refuse that, and so do Windows' own services, one of which can get the
/// number of a module that ended with the computer's last session.
#[cfg(windows)]
fn listed_start_differs(entry: &LiveChild) -> std::io::Result<bool> {
    let listed = subc_os::listed_start_time(entry.pid)?;
    Ok(entry.start_time.is_some() && listed != entry.start_time)
}

/// Whether a recorded process may still run.
#[cfg(windows)]
pub(crate) fn may_still_run(entry: &LiveChild) -> bool {
    match subc_os::Process::open(entry.pid) {
        Ok(None) => false,
        Ok(Some(process)) if matches!(process.wait_for_exit(Duration::ZERO), Ok(true)) => false,
        _ => !matches!(listed_start_differs(entry), Ok(true)),
    }
}

#[cfg(windows)]
fn sweep_windows_entry(entry: &LiveChild, wait_bound: Duration) -> SweepDecision {
    let Some(expected) = entry.start_time else {
        return IdentityVerdict::StartTimeUnrecorded.refusal();
    };
    // Open once: creation-time validation, the forced stop and its wait all use
    // this handle even if the PID is subsequently reused.
    let process = match subc_os::Process::open(entry.pid) {
        Ok(Some(process)) => process,
        Ok(None) => return SweepDecision::Gone,
        Err(error) => {
            return match listed_start_differs(entry) {
                Ok(true) => SweepDecision::Mismatched(IdentityVerdict::StartTimeDiffers),
                _ => SweepDecision::Unverifiable(error.to_string()),
            }
        }
    };
    let Some(observed) = process.observe() else {
        return match process.wait_for_exit(Duration::ZERO) {
            Ok(true) => SweepDecision::Gone,
            _ => SweepDecision::Unverifiable("process creation time unavailable".to_owned()),
        };
    };
    if observed.start_time != expected {
        return SweepDecision::Mismatched(IdentityVerdict::StartTimeDiffers);
    }
    match process.force_stop(expected, wait_bound) {
        Ok(true) => SweepDecision::ForcedStopped,
        Ok(false) => SweepDecision::Survived,
        Err(error) => SweepDecision::Unverifiable(error.to_string()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
async fn sweep_entries(
    entries: Vec<RecordedChild>,
    _bounds: SweepBounds,
) -> Vec<(RecordedChild, SweepDecision)> {
    entries
        .into_iter()
        .map(|entry| (entry, SweepDecision::NotSignalledOnThisPlatform))
        .collect()
}

fn log_decision(entry: &LiveChild, decision: &SweepDecision) {
    let module_id = entry.module_id.as_str();
    let pid = entry.pid;
    match decision {
        SweepDecision::Adopted => {
            info!(module_id, pid, "orphan sweep: child adopted by the handover; left running")
        }
        SweepDecision::Held => {
            info!(module_id, pid, "orphan sweep: handover child could not be adopted; left unsignalled")
        }
        SweepDecision::Gone => {
            info!(module_id, pid, "orphan sweep: previous daemon's child is gone; dropped from the record")
        }
        SweepDecision::Mismatched(verdict) => info!(
            module_id,
            pid,
            reason = verdict.describe(),
            "orphan sweep: pid does not match the recorded child; not signalled"
        ),
        SweepDecision::Unverifiable(error) if entry.container.is_some() => tracing::error!(
            module_id, pid, container = ?entry.container, %error,
            "orphan sweep: container could not be verified; retaining its record and blocking fresh starts"
        ),
        SweepDecision::Unverifiable(error) => warn!(
            module_id,
            pid,
            %error,
            "orphan sweep: could not verify or stop the recorded pid; keeping its record and blocking its module"
        ),
        #[cfg(target_os = "linux")]
        SweepDecision::AliveButUnobservable => info!(
            module_id, pid,
            "orphan sweep: previous child is alive but unobservable (process hidden); not signalled; keeping its record"
        ),
        SweepDecision::Terminated => {
            info!(module_id, pid, "orphan sweep: previous daemon's child exited after SIGTERM")
        }
        SweepDecision::Killed => {
            info!(module_id, pid, "orphan sweep: previous daemon's child exited after SIGKILL")
        }
        #[cfg(windows)]
        SweepDecision::ForcedStopped => {
            info!(module_id, pid, "orphan sweep: previous daemon's child exited after a forced stop")
        }
        SweepDecision::Survived => warn!(
            module_id,
            pid,
            "orphan sweep: previous daemon's child still observed after SIGKILL; keeping its record and blocking its module"
        ),
        SweepDecision::ContainerSurvivors(pids) => tracing::error!(
            module_id, pid, ?pids, container = ?entry.container,
            "orphan sweep: container survivors block a fresh instance"
        ),
        #[cfg(target_os = "linux")]
        SweepDecision::EmptyContainerDirectory => warn!(
            module_id, container = ?entry.container,
            "orphan sweep: container is stopped; retaining only a directory-removal retry, without blocking fresh starts"
        ),
        SweepDecision::NotSignalledOnThisPlatform => info!(
            module_id,
            pid,
            "orphan sweep: previous daemon's child recorded; not signalled, the job object ends a crashed daemon's children on this platform"
        ),
    }
}

/// The record's path inside a daemon run directory.
pub(crate) fn record_path(run_dir: &Path) -> PathBuf {
    run_dir.join(LIVE_CHILDREN_FILE_NAME)
}

#[cfg(test)]
mod strict_roster_reader_tests {
    use super::record_path;
    use crate::{read_live_children_roster, RecordReadError, RetainedReason};
    use cortexkit_test_support::ScratchDir;
    use std::{fs, path::Path};

    #[test]
    fn reads_v1_without_container_or_retained_metadata() {
        let dir = ScratchDir::new("strict-roster-v1");
        let path = record_path(&dir);
        let bytes = br#"{
            "version": 1,
            "children": [{
                "module_id": "worker", "pid": 41, "protocol": "none",
                "start_time": 1000, "executable": {"device": 7, "inode": 11},
                "cgroup_name": "worker-a"
            }]
        }"#;
        fs::write(&path, bytes).unwrap();

        let roster = read_live_children_roster(&path).unwrap().unwrap();
        assert_eq!(roster.version, 1);
        let [child] = roster.children.as_slice() else {
            panic!("expected one roster child");
        };
        assert_eq!(child.module_id, "worker");
        assert_eq!(child.pid, 41);
        assert_eq!(child.protocol, subc_control::ModuleProtocol::None);
        assert_eq!(child.start_time, Some(1000));
        let image = child.executable.unwrap();
        assert_eq!((image.device, image.inode), (7, 11));
        assert_eq!(child.cgroup_name.as_deref(), Some("worker-a"));
        assert!(child.container.is_none());
        assert!(roster.retained_reasons.is_empty());
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
    }

    #[test]
    fn reads_v2_with_container_and_retained_metadata() {
        let dir = ScratchDir::new("strict-roster-v2");
        let path = record_path(&dir);
        let bytes = br#"{
            "version": 2,
            "children": [{
                "module_id": "worker", "pid": 41, "protocol": "subc",
                "container": {
                    "pgid": 41, "created_start_time": 1000, "boot_id": "recorded-boot",
                    "session_id": 40, "cgroup_path": "worker-a"
                }
            }],
            "retained_reasons": {"41": {"container_survivors": [42]}}
        }"#;
        fs::write(&path, bytes).unwrap();

        let roster = read_live_children_roster(&path).unwrap().unwrap();
        assert_eq!(roster.version, 2);
        let [child] = roster.children.as_slice() else {
            panic!("expected one roster child");
        };
        let container = child.container.as_ref().unwrap();
        assert_eq!(container.pgid, Some(41));
        assert_eq!(container.created_start_time, Some(1000));
        assert_eq!(container.boot_id.as_deref(), Some("recorded-boot"));
        assert_eq!(container.session_id, Some(40));
        assert_eq!(
            container.cgroup_path.as_deref(),
            Some(Path::new("worker-a"))
        );
        assert_eq!(
            roster.retained_reasons.get(&41),
            Some(&RetainedReason::ContainerSurvivors(vec![42]))
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
    }

    #[test]
    fn absent_is_distinct_from_present_and_empty() {
        let dir = ScratchDir::new("strict-roster-absent");
        let path = record_path(&dir);
        assert!(read_live_children_roster(&path).unwrap().is_none());
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 0);

        fs::write(&path, br#"{"version":2,"children":[]}"#).unwrap();
        let roster = read_live_children_roster(&path).unwrap().unwrap();
        assert_eq!(roster.version, 2);
        assert!(roster.children.is_empty());
    }

    #[test]
    fn reports_io_errors_without_quarantine() {
        let dir = ScratchDir::new("strict-roster-unreadable");
        let path = record_path(&dir);
        // A directory fails a byte read even when the process is privileged.
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            read_live_children_roster(&path),
            Err(RecordReadError::Io(_))
        ));
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
    }

    #[test]
    fn reports_malformed_before_unknown_version_without_quarantine() {
        let dir = ScratchDir::new("strict-roster-invalid");
        let path = record_path(&dir);
        for bytes in [
            &b"{"[..],
            br#"{"version":2,"children":[{"pid":41}]}"#,
            br#"{"version":3,"children":null}"#,
        ] {
            fs::write(&path, bytes).unwrap();
            assert!(matches!(
                read_live_children_roster(&path),
                Err(RecordReadError::Malformed(_))
            ));
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
        }

        let bytes = br#"{"version":3,"children":[]}"#;
        fs::write(&path, bytes).unwrap();
        assert!(matches!(
            read_live_children_roster(&path),
            Err(RecordReadError::UnknownVersion(3))
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1);
    }
}

#[cfg(test)]
#[path = "live_children/quarantine_tests.rs"]
mod quarantine_tests;

#[cfg(test)]
#[path = "live_children/boot_session_tests.rs"]
mod boot_session_tests;

#[cfg(test)]
mod roster_resume_hash_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn child(module_id: &str, pid: u32, hash_digit: char) -> RecordedChild {
        RecordedChild {
            child: LiveChild {
                module_id: module_id.into(),
                pid,
                protocol: ModuleProtocol::Subc,
                start_time: Some(1000),
                executable: None,
                cgroup_name: None,
                container: None,
            },
            resume_token_sha256: Some(hash_digit.to_string().repeat(64)),
        }
    }

    #[test]
    fn last_release_startup_and_inspection_read_inline_hash_records() {
        let dir = ScratchDir::new("released-roster-readers");
        let path = record_path(&dir);
        let recorded = child("worker", 41, 'a');
        let reasons = BTreeMap::from([(41, RetainedReason::Unverifiable)]);
        write_record_with_reasons(&path, std::slice::from_ref(&recorded), reasons.clone()).unwrap();
        let bytes = fs::read(&path).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wire["version"], 2);
        assert_eq!(wire["children"][0]["resume_token_sha256"], "a".repeat(64));

        let (startup_children, startup_reasons) =
            released_v2::read_record_with_reasons(&path).unwrap();
        let inspection = released_v2::read_live_children_roster(&path)
            .unwrap()
            .unwrap();
        assert_eq!(inspection.version, 2);
        let expected = serde_json::to_value([&recorded.child]).unwrap();
        assert_eq!(serde_json::to_value(startup_children).unwrap(), expected);
        assert_eq!(serde_json::to_value(inspection.children).unwrap(), expected);
        assert_eq!(startup_reasons, reasons);
        assert_eq!(inspection.retained_reasons, reasons);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(quarantine_block(&path).is_none());
    }

    #[test]
    fn public_inspection_does_not_return_the_hash() {
        let dir = ScratchDir::new("inspect-roster-with-hash");
        let path = record_path(&dir);
        let recorded = child("worker", 41, 'b');
        let hash = recorded.resume_token_sha256.as_deref().unwrap();
        write_record_with_reasons(&path, std::slice::from_ref(&recorded), BTreeMap::new()).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains(hash));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let inspection = read_live_children_roster(&path).unwrap().unwrap();
        assert!(!format!("{inspection:?}").contains(hash));
        assert_eq!(inspection.children, [recorded.child]);
        let child = serde_json::to_value(&inspection.children[0]).unwrap();
        assert!(child.get("resume_token_sha256").is_none());
    }

    #[tokio::test]
    async fn protected_sweep_keeps_both_identities_hashes_and_reasons() {
        let dir = ScratchDir::new("sweep-protected-children");
        let path = record_path(&dir);
        let owner = RunDirLock::acquire(&path).unwrap();
        let adopted = child("adopted", 41, 'a');
        let held = child("held", 42, 'b');
        let orphan = child("orphan", 43, 'c');
        let entries = [adopted.clone(), held.clone(), orphan.clone()];
        let reasons = BTreeMap::from([(42, RetainedReason::Unverifiable)]);
        write_record_with_reasons(&path, &entries, reasons.clone()).unwrap();

        let decisions = sweep_orphans_with(
            &owner,
            &AdoptedPids::from_classes([41], [42]),
            SweepBounds::default(),
            |entered_recovery, _| async move {
                assert_eq!(entered_recovery, [orphan]);
                entered_recovery
                    .into_iter()
                    .map(|entry| (entry, SweepDecision::Gone))
                    .collect()
            },
        )
        .await;

        assert_eq!(
            decisions,
            [
                (adopted.child.clone(), SweepDecision::Adopted),
                (held.child.clone(), SweepDecision::Held),
                (entries[2].child.clone(), SweepDecision::Gone),
            ]
        );
        assert_eq!(
            read_record_entries(&path).unwrap(),
            (vec![adopted, held], reasons)
        );
    }

    #[tokio::test]
    async fn missing_record_and_damaged_optional_hash_do_not_block_cold_recovery() {
        let dir = ScratchDir::new("sweep-without-usable-hash");
        let path = record_path(&dir);
        let owner = RunDirLock::acquire(&path).unwrap();
        let protected = AdoptedPids::none();
        let bounds = SweepBounds::default();
        let decisions = sweep_orphans_with(&owner, &protected, bounds, |entries, _| async move {
            assert!(entries.is_empty());
            Vec::new()
        })
        .await;
        assert!(decisions.is_empty());

        let expected = child("worker", 41, 'a').child;
        for hash in [
            serde_json::json!({"damaged": true}),
            serde_json::json!("not a digest"),
        ] {
            let mut wire = serde_json::to_value(&expected).unwrap();
            wire["resume_token_sha256"] = hash;
            fs::write(
                &path,
                serde_json::json!({"version": 2, "children": [wire]}).to_string(),
            )
            .unwrap();
            let decisions =
                sweep_orphans_with(&owner, &protected, bounds, |mut entries, _| async move {
                    assert_eq!(entries.len(), 1);
                    let entry = entries.pop().unwrap();
                    assert!(entry.resume_token_sha256.is_none());
                    vec![(entry, SweepDecision::Gone)]
                })
                .await;
            assert_eq!(decisions, [(expected.clone(), SweepDecision::Gone)]);
            assert!(read_record(&path).unwrap().is_empty());
            assert!(quarantine_block(&path).is_none());
        }
    }

    // Frozen v0.50.49 readers and record shape from crates/subc-daemon/src/live_children.rs
    // (tag subc-daemon-v0.50.49, commit a92c126175d7081bc9706c26c77af427909925d5).
    mod released_v2 {
        use super::{
            ContainerIdentity, ExecutableIdentity, ModuleProtocol, RecordReadError, RetainedReason,
        };
        use serde::{Deserialize, Serialize};
        use std::{collections::BTreeMap, fs, io, path::Path};

        const RECORD_VERSION: u32 = 2;

        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        pub struct LiveChild {
            pub module_id: String,
            pub pid: u32,
            pub protocol: ModuleProtocol,
            pub start_time: Option<u64>,
            pub executable: Option<ExecutableIdentity>,
            pub cgroup_name: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub container: Option<ContainerIdentity>,
        }

        #[derive(Debug, Serialize, Deserialize)]
        struct RecordFile {
            version: u32,
            children: Vec<LiveChild>,
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
            retained_reasons: BTreeMap<u32, RetainedReason>,
        }

        #[derive(Debug)]
        pub struct LiveChildrenRoster {
            pub version: u32,
            pub children: Vec<LiveChild>,
            pub retained_reasons: BTreeMap<u32, RetainedReason>,
        }

        pub fn read_live_children_roster(
            path: &Path,
        ) -> Result<Option<LiveChildrenRoster>, RecordReadError> {
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(RecordReadError::Io(error)),
            };
            let record: RecordFile =
                serde_json::from_slice(&bytes).map_err(RecordReadError::Malformed)?;
            if !matches!(record.version, 1 | 2) {
                return Err(RecordReadError::UnknownVersion(record.version));
            }
            Ok(Some(LiveChildrenRoster {
                version: record.version,
                children: record.children,
                retained_reasons: record.retained_reasons,
            }))
        }

        pub(crate) fn read_record_with_reasons(
            path: &Path,
        ) -> Result<(Vec<LiveChild>, BTreeMap<u32, RetainedReason>), RecordReadError> {
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok((Vec::new(), BTreeMap::new()))
                }
                Err(error) => return Err(RecordReadError::Io(error)),
            };
            let record: RecordFile =
                serde_json::from_slice(&bytes).map_err(RecordReadError::Malformed)?;
            if !matches!(record.version, 1 | RECORD_VERSION) {
                return Err(RecordReadError::UnknownVersion(record.version));
            }
            Ok((record.children, record.retained_reasons))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[cfg(unix)]
    #[test]
    fn carried_end_log_orders_overlapping_teardown_actions() {
        let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
        let before = std::time::Instant::now();
        let after = before + Duration::from_millis(1);
        let mut shutdown = ContainerEnd {
            reason: ContainerEndReason::DaemonShutdown,
            members: Some((after, 0)),
            signals: vec![(after, "KILL")],
            ..Default::default()
        };
        shutdown.merge(ContainerEnd {
            members: Some((before, 4)),
            signals: vec![(before, "TERM")],
            ..Default::default()
        });
        shutdown.log("sample");
        let captured = crate::router::test_log::captured_logs(&logs);
        assert!(
            captured.contains("INFO ended a carried container module_id=sample reason=daemon_shutdown members=4 signals=TERM,KILL"),
            "{captured}"
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) struct NonDumpableChild {
        pub(crate) child: std::process::Child,
        pub(crate) entry: LiveChild,
        pub(crate) program: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Drop for NonDumpableChild {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn spawn_non_dumpable_child(dir: &Path) -> NonDumpableChild {
        let ready = dir.join("ready");
        let program = std::env::current_exe().unwrap();
        let child = std::process::Command::new(&program)
            .args([
                "--exact",
                "live_children::tests::linux_non_dumpable_child_is_swept_and_image_is_not_readable",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("SUBC_NON_DUMPABLE_CHILD_READY", &ready)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut fixture = NonDumpableChild {
            entry: LiveChild {
                container: None,
                module_id: "previous".to_owned(),
                pid: child.id(),
                protocol: ModuleProtocol::None,
                start_time: None,
                executable: subc_os::file_identity(&program).map(ExecutableIdentity::from),
                cgroup_name: None,
            },
            child,
            program,
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let observed = subc_os::Process::open(fixture.child.id())
                .unwrap()
                .and_then(|process| process.observe());
            if let Some(observed) = observed.filter(|observed| {
                observed.executable.map(ExecutableIdentity::from) == fixture.entry.executable
            }) {
                fixture.entry.start_time = Some(observed.start_time);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "helper never completed exec"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Capture the executable inode and process start time before the child
        // calls PR_SET_DUMPABLE, which can hide both from this parent.
        std::io::Write::write_all(fixture.child.stdin.as_mut().unwrap(), b"x").unwrap();
        while !ready.exists() {
            assert!(
                fixture.child.try_wait().unwrap().is_none(),
                "helper exited before readiness"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "helper never became non-dumpable"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fixture
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires an unprivileged Linux process with procfs hidepid=0"]
    async fn linux_non_dumpable_child_is_swept_and_image_is_not_readable() {
        if let Some(ready) = std::env::var_os("SUBC_NON_DUMPABLE_CHILD_READY") {
            let mut release = [0u8; 1];
            std::io::Read::read_exact(&mut std::io::stdin(), &mut release).unwrap();
            rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
                .unwrap();
            std::fs::write(ready, b"ready").unwrap();
            std::io::Read::read_exact(&mut std::io::stdin(), &mut release).unwrap();
            return;
        }
        let dir = ScratchDir::new("non-dumpable-sweep");
        let mut fixture = spawn_non_dumpable_child(&dir).await;
        let pid = fixture.child.id();
        let program = &fixture.program;
        let entry = fixture.entry.clone();
        let process = subc_os::Process::open(pid).unwrap().unwrap();
        let (observed, access) = process.observe_with_executable_access().unwrap_or_else(|| {
            panic!(
                "non-dumpable child must remain observable: stat={:?}, status={:?}, wait={:?}",
                std::fs::read_to_string(format!("/proc/{pid}/stat")),
                std::fs::read_to_string(format!("/proc/{pid}/status")),
                fixture.child.try_wait()
            );
        });
        assert_eq!(access, subc_os::ExecutableAccess::PermissionDenied);
        assert_eq!(observed.executable, None);
        assert_eq!(process.observe(), Some(observed));
        let error = std::fs::File::open(format!("/proc/{pid}/exe")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(std::fs::read_to_string(format!("/proc/{pid}/status")).is_ok());

        assert!(entry.executable.is_some());
        assert_eq!(
            current_verdict(&entry, &process),
            Some(IdentityVerdict::MatchesWithExecutablePermissionDenied)
        );
        let mut reused = entry.clone();
        reused.start_time = Some(observed.start_time + 1);
        assert_eq!(
            current_verdict(&reused, &process),
            Some(IdentityVerdict::StartTimeDiffers)
        );
        reused.start_time = None;
        assert_eq!(
            current_verdict(&reused, &process),
            Some(IdentityVerdict::StartTimeUnrecorded)
        );
        reused = entry.clone();
        reused.pid += 1;
        assert_eq!(
            current_verdict(&reused, &process),
            Some(IdentityVerdict::PidDiffers)
        );
        reused = entry.clone();
        reused.executable = None;
        assert_eq!(
            current_verdict(&reused, &process),
            Some(IdentityVerdict::ExecutableUnrecorded)
        );

        let probe = crate::provenance::ExecutableIdentityProbe::default();
        assert_eq!(
            probe
                .observe(Some(pid), Some(program), None, Some(observed.start_time))
                .await,
            subc_control::RunningImageAgreement::Unavailable {
                reason:
                    subc_control::RunningImageUnavailableReason::RunningExecutablePermissionDenied,
            }
        );
        assert_eq!(
            probe
                .observe(
                    Some(pid),
                    Some(program),
                    None,
                    Some(observed.start_time + 1)
                )
                .await,
            subc_control::RunningImageAgreement::Unavailable {
                reason: subc_control::RunningImageUnavailableReason::ProcessIdentityUnconfirmed,
            }
        );

        let path = record_path(&dir);
        write_record(&path, std::slice::from_ref(&entry)).unwrap();
        let decisions = sweep_orphans(
            &RunDirLock::acquire(&path).unwrap(),
            &AdoptedPids::none(),
            SweepBounds {
                term_grace: Duration::from_millis(300),
                kill_bound: Duration::from_secs(2),
            },
        )
        .await;
        assert_eq!(decisions, vec![(entry, SweepDecision::Terminated)]);
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(fixture.child.wait().unwrap().signal(), Some(15));
        assert!(read_record(&path).unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    mod hidden_processes {
        use super::*;
        use crate::registry::Registry;
        use crate::supervise::{ModuleOverlap, ModuleSpec, RestartPolicy, Supervisor};
        use std::sync::Arc;

        fn spec(module_id: &str) -> ModuleSpec {
            ModuleSpec {
                script: None,
                carry_containment: false,
                module_id: module_id.to_owned(),
                program: PathBuf::from("/bin/sleep"),
                args: vec!["60".to_owned()],
                env: vec![],
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::None,
                overlap: ModuleOverlap::Exclusive,
            }
        }

        async fn retained_fixture(dir: &Path) -> NonDumpableChild {
            let fixture = spawn_non_dumpable_child(dir).await;
            assert!(
                subc_os::Process::open(fixture.entry.pid)
                    .unwrap()
                    .unwrap()
                    .is_alive_but_unobservable(),
                "this gate requires procfs hidepid=invisible"
            );
            let path = record_path(dir);
            write_record(&path, std::slice::from_ref(&fixture.entry)).unwrap();
            sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                SweepBounds::default(),
            )
            .await;
            fixture
        }

        #[tokio::test]
        #[ignore = "requires Linux procfs hidepid=invisible"]
        async fn linux_hidden_non_dumpable_child_is_retained_and_image_is_hidden() {
            let dir = ScratchDir::new("hidden-sweep");
            let mut fixture = spawn_non_dumpable_child(&dir).await;
            let process = subc_os::Process::open(fixture.entry.pid).unwrap().unwrap();
            assert!(process.is_alive_but_unobservable());
            rustix::process::test_kill_process(
                rustix::process::Pid::from_raw(fixture.entry.pid as i32).unwrap(),
            )
            .unwrap();
            assert_eq!(
                std::fs::metadata(format!("/proc/{}/stat", fixture.entry.pid))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::NotFound
            );
            assert!(process.observe().is_none());
            let identity = subc_os::process_identity::ProcessStart::parse(&format!(
                "linux-v1-{}",
                fixture.entry.start_time.unwrap()
            ))
            .unwrap();
            assert_eq!(
                subc_os::process_identity::liveness(fixture.entry.pid, Some(&identity)),
                subc_os::process_identity::Liveness::Unknown
            );
            let image = crate::provenance::ExecutableIdentityProbe::default()
                .observe(
                    Some(fixture.entry.pid),
                    Some(&fixture.program),
                    None,
                    fixture.entry.start_time,
                )
                .await;
            assert_eq!(
                image,
                subc_control::RunningImageAgreement::Unavailable {
                    reason: subc_control::RunningImageUnavailableReason::ProcessHidden,
                }
            );
            let path = record_path(&dir);
            write_record(&path, std::slice::from_ref(&fixture.entry)).unwrap();
            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                SweepBounds::default(),
            )
            .await;
            assert_eq!(
                decisions,
                vec![(fixture.entry.clone(), SweepDecision::AliveButUnobservable)]
            );
            assert_eq!(read_record(&path).unwrap(), vec![fixture.entry.clone()]);
            assert!(
                fixture.child.try_wait().unwrap().is_none(),
                "hidden child must never be signalled"
            );
        }

        #[tokio::test]
        #[ignore = "requires Linux procfs hidepid=invisible"]
        async fn linux_hidden_orphan_blocks_only_its_module_and_refuses_start_requests() {
            let dir = ScratchDir::new("hidden-blocks-one");
            let mut fixture = retained_fixture(&dir).await;
            let supervisor =
                Supervisor::new(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_live_children_record(record_path(&dir));
            let waiting = supervisor
                .supervise_configured_with_health(
                    spec("previous"),
                    true,
                    crate::supervise::HealthConfig::default(),
                    None,
                    RestartPolicy::default(),
                )
                .unwrap();
            let other = supervisor
                .supervise_configured(spec("unrelated"), true)
                .unwrap();
            let other_live = other.status().unwrap().live;
            let refused = waiting.set_enabled(true).await.unwrap_err().to_string();
            assert!(refused.contains(&format!("waiting: previous instance (pid {}) is still running but hidden; it cannot be identified", fixture.entry.pid)));
            assert!(waiting.restart(None).await.is_err());
            assert!(waiting.reload().await.is_err());
            assert!(waiting.swap(None).await.is_err());
            assert!(supervisor.spawn(spec("previous")).is_err());
            tokio::time::sleep(Duration::from_millis(5200)).await;
            let status = waiting.status().unwrap();
            let orphan_alive = fixture.child.try_wait().unwrap().is_none();
            waiting.stop().await.unwrap();
            other.stop().await.unwrap();
            assert!(
                other_live,
                "an unrelated configured module must start normally"
            );
            assert!(!status.process_alive && status.pid.is_none());
            assert_eq!(status.waiting_for_previous_pid, Some(fixture.entry.pid));
            assert_eq!(status.spawn_generation, 0);
            assert!(
                orphan_alive,
                "blocking must never signal the previous instance"
            );
        }

        #[tokio::test]
        #[ignore = "requires Linux procfs hidepid=invisible"]
        async fn linux_hidden_orphan_module_starts_after_previous_pid_exits() {
            let dir = ScratchDir::new("hidden-starts-after-exit");
            let mut fixture = retained_fixture(&dir).await;
            let supervisor =
                Supervisor::new(Arc::new(Registry::default()), RestartPolicy::default())
                    .with_live_children_record(record_path(&dir));
            let waiting = supervisor
                .supervise_configured(spec("previous"), true)
                .unwrap();
            assert_eq!(
                waiting.status().unwrap().waiting_for_previous_pid,
                Some(fixture.entry.pid)
            );
            fixture.child.kill().unwrap();
            fixture.child.wait().unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            let status = loop {
                let status = waiting.status().unwrap();
                if status.process_alive {
                    break status;
                }
                if tokio::time::Instant::now() >= deadline {
                    waiting.stop().await.unwrap();
                    panic!("module never started after the orphan exited");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let record = read_record(&record_path(&dir)).unwrap();
            waiting.stop().await.unwrap();
            assert_eq!(status.waiting_for_previous_pid, None);
            assert_eq!(status.restart_count, 0);
            assert_eq!(status.lifetime_restarts, 0);
            assert_eq!(status.spawn_generation, 1);
            assert_eq!(record.len(), 1);
            assert_eq!(record[0].pid, status.pid.unwrap());
            assert_ne!(record[0].pid, fixture.entry.pid);
        }

        #[tokio::test]
        #[ignore = "requires Linux procfs hidepid=invisible"]
        async fn linux_hidden_orphan_record_survives_roster_rewrites() {
            let dir = ScratchDir::new("hidden-record-rewrite");
            let mut fixture = retained_fixture(&dir).await;
            let path = record_path(&dir);
            let roster = crate::child_roster::ChildRoster::default();
            roster.record_to(path.clone());
            let guard = roster.admit(
                "unrelated".to_owned(),
                std::process::id(),
                ModuleProtocol::None,
                None,
                crate::child_roster::RecordedIdentity::default(),
            );
            assert!(read_record(&path).unwrap().contains(&fixture.entry));
            drop(guard);
            assert_eq!(read_record(&path).unwrap(), vec![fixture.entry.clone()]);
            fixture.child.kill().unwrap();
            fixture.child.wait().unwrap();
            assert_eq!(roster.previous_instance_pid("previous"), None);
            assert!(read_record(&path).unwrap().is_empty());
        }
    }

    fn child(module_id: &str, pid: u32) -> LiveChild {
        LiveChild {
            container: None,
            module_id: module_id.to_owned(),
            pid,
            protocol: ModuleProtocol::None,
            start_time: Some(1_000),
            executable: Some(ExecutableIdentity {
                device: 7,
                inode: 11,
                macos_sh_interpreter: None,
                windows_file_identity: None,
            }),
            cgroup_name: Some(format!("{module_id}-a")),
        }
    }

    fn observed(start_time: u64, device: u64, inode: u64) -> subc_os::Observation {
        subc_os::Observation {
            start_time,
            executable: Some(subc_os::FileIdentity { device, inode }),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sh_reexec_matches_the_interpreter_recorded_at_launch() {
        // A `#!/bin/sh` child is first seen as `/bin/sh` and then, after the
        // re-exec, as the selected shell. Build both observations from the
        // real files instead of trying to catch the brief `/bin/sh` phase,
        // which some macOS versions don't expose to a sampler.
        let launcher = subc_os::file_identity(Path::new("/bin/sh")).unwrap();
        let interpreter = subc_os::file_identity(Path::new("/private/var/select/sh")).unwrap();
        assert_ne!(
            launcher, interpreter,
            "the fixture must model a real image change"
        );
        let mut entry = child("sh-script", 40);
        entry.executable = Some(ExecutableIdentity::from(launcher));
        let dir = ScratchDir::new("sh-interpreter-record");
        let path = record_path(&dir);
        write_record(&path, &[entry]).unwrap();
        let recorded = read_record(&path).unwrap().pop().unwrap();
        let after_reexec = observed(1_000, interpreter.device, interpreter.inode);
        assert_eq!(
            identity_verdict(&recorded, 40, &after_reexec),
            IdentityVerdict::Matches
        );
        assert_eq!(
            identity_verdict(&recorded, 41, &after_reexec),
            IdentityVerdict::PidDiffers
        );
        assert_eq!(
            identity_verdict(
                &recorded,
                40,
                &observed(1_001, interpreter.device, interpreter.inode)
            ),
            IdentityVerdict::StartTimeDiffers
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sh_reexec_refuses_an_unrelated_system_binary() {
        let launcher = subc_os::file_identity(Path::new("/bin/sh")).unwrap();
        let unrelated = subc_os::file_identity(Path::new("/usr/bin/true")).unwrap();
        let interpreter = subc_os::file_identity(Path::new("/private/var/select/sh")).unwrap();
        let mut entry = child("sh-script", 40);
        entry.executable = Some(ExecutableIdentity::from(launcher));
        assert_eq!(
            identity_verdict(
                &entry,
                40,
                &observed(1_000, unrelated.device, unrelated.inode)
            ),
            IdentityVerdict::ExecutableDiffers
        );
        let ordinary = ExecutableIdentity::from(unrelated);
        assert!(ordinary.macos_sh_interpreter.is_none());
        entry.executable = Some(ordinary);
        assert_eq!(
            identity_verdict(
                &entry,
                40,
                &observed(1_000, interpreter.device, interpreter.inode)
            ),
            IdentityVerdict::ExecutableDiffers
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_sh_legacy_record_does_not_infer_an_unrecorded_interpreter() {
        let launcher = subc_os::file_identity(Path::new("/bin/sh")).unwrap();
        let interpreter = subc_os::file_identity(Path::new("/private/var/select/sh")).unwrap();
        let mut entry = child("legacy-sh-script", 40);
        // The old shape lacks the interpreter field, even on a host where the
        // current shell selection would match. Matching must use recorded facts.
        entry.executable = Some(
            serde_json::from_value(serde_json::json!({
                "device": launcher.device, "inode": launcher.inode,
            }))
            .unwrap(),
        );
        assert_eq!(
            identity_verdict(
                &entry,
                40,
                &observed(1_000, interpreter.device, interpreter.inode)
            ),
            IdentityVerdict::ExecutableDiffers
        );
        assert_eq!(
            identity_verdict(
                &entry,
                40,
                &observed(1_000, launcher.device, launcher.inode)
            ),
            IdentityVerdict::Matches
        );
    }

    #[test]
    fn a_roster_with_a_recorded_sh_interpreter_is_readable_by_the_previous_shape() {
        // The previous serde shapes still decode the image identity. A released
        // reader rejects the v2 header before using any decoded child to signal.
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        struct PreviousExecutableIdentity {
            device: u64,
            inode: u64,
        }
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        struct PreviousLiveChild {
            module_id: String,
            pid: u32,
            protocol: ModuleProtocol,
            start_time: Option<u64>,
            executable: Option<PreviousExecutableIdentity>,
            cgroup_name: Option<String>,
        }
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        struct PreviousRecordFile {
            version: u32,
            children: Vec<PreviousLiveChild>,
        }

        let mut entry = child("sh-script", 40);
        entry.executable.as_mut().unwrap().macos_sh_interpreter = Some(InterpreterIdentity {
            device: 7,
            inode: 12,
        });
        let dir = ScratchDir::new("previous-roster-reader");
        let path = record_path(&dir);
        write_record(&path, &[entry]).unwrap();
        let bytes = fs::read(&path).unwrap();
        let new: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            new["children"][0]["executable"]["macos_sh_interpreter"]["inode"],
            12
        );
        let previous: PreviousRecordFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            previous,
            PreviousRecordFile {
                version: 2,
                children: vec![PreviousLiveChild {
                    module_id: "sh-script".to_owned(),
                    pid: 40,
                    protocol: ModuleProtocol::None,
                    start_time: Some(1_000),
                    executable: Some(PreviousExecutableIdentity {
                        device: 7,
                        inode: 11
                    }),
                    cgroup_name: Some("sh-script-a".to_owned()),
                }],
            }
        );
    }

    #[test]
    fn record_round_trips() {
        let dir = ScratchDir::new("live-children-round-trip");
        let path = record_path(&dir);
        let mut subc = child("aft", 41);
        subc.protocol = ModuleProtocol::Subc;
        subc.start_time = None;
        subc.executable = None;
        subc.cgroup_name = None;
        let children = vec![child("nats", 40), subc];
        write_record(&path, &children).unwrap();
        assert_eq!(read_record(&path).unwrap(), children);
        write_record(&path, &[]).unwrap();
        assert_eq!(read_record(&path).unwrap(), Vec::new());
    }

    #[test]
    fn windows_file_id_record_is_full_width_and_decodable_by_previous_serde_shape() {
        #[derive(Deserialize)]
        struct PreviousImage {
            device: u64,
            inode: u64,
        }
        #[derive(Deserialize)]
        struct PreviousChild {
            module_id: String,
            pid: u32,
            protocol: ModuleProtocol,
            start_time: Option<u64>,
            executable: Option<PreviousImage>,
            cgroup_name: Option<String>,
        }
        #[derive(Deserialize)]
        struct PreviousRecord {
            version: u32,
            children: Vec<PreviousChild>,
        }
        let dir = ScratchDir::new("windows-file-id-rollback");
        let path = record_path(&dir);
        let mut entry = child("windows-child", 40);
        let image = entry.executable.as_mut().unwrap();
        image.device = 0;
        image.inode = 0;
        image.windows_file_identity = Some(WindowsFileIdentity {
            volume_serial_number: u64::MAX,
            file_id: [
                0, 1, 2, 3, 4, 5, 6, 7, 128, 129, 130, 131, 252, 253, 254, 255,
            ],
        });
        write_record(&path, std::slice::from_ref(&entry)).unwrap();
        assert_eq!(read_record(&path).unwrap(), vec![entry]);
        let previous: PreviousRecord = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(previous.version, 2);
        let previous = &previous.children[0];
        assert_eq!(previous.module_id, "windows-child");
        assert_eq!(previous.pid, 40);
        assert_eq!(previous.protocol, ModuleProtocol::None);
        assert_eq!(previous.start_time, Some(1_000));
        assert_eq!(previous.cgroup_name.as_deref(), Some("windows-child-a"));
        assert_eq!(previous.executable.as_ref().unwrap().device, 0);
        assert_eq!(previous.executable.as_ref().unwrap().inode, 0);
    }

    #[test]
    fn unix_record_without_windows_identity_keeps_original_child_bytes() {
        let dir = ScratchDir::new("unix-record-bytes");
        let path = record_path(&dir);
        write_record(&path, &[child("nats", 40)]).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "{\n  \"version\": 2,\n  \"children\": [\n    {\n      \"module_id\": \"nats\",\n      \"pid\": 40,\n      \"protocol\": \"none\",\n      \"start_time\": 1000,\n      \"executable\": {\n        \"device\": 7,\n        \"inode\": 11\n      },\n      \"cgroup_name\": \"nats-a\"\n    }\n  ]\n}");
    }

    #[cfg(windows)]
    mod windows_processes {
        use super::*;
        use std::os::windows::process::CommandExt;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        fn spawn_recorded() -> (ChildGuard, LiveChild) {
            // Suspended test executable: a real process identity without running
            // another test suite or depending on an installed helper program.
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .creation_flags(0x4)
                .spawn()
                .unwrap();
            let entry = LiveChild {
                container: None,
                module_id: "previous".to_owned(),
                pid: child.id(),
                protocol: ModuleProtocol::None,
                start_time: subc_os::start_time(child.id()),
                executable: None,
                cgroup_name: None,
            };
            assert!(entry.start_time.is_some());
            (ChildGuard(child), entry)
        }

        #[tokio::test]
        async fn windows_orphan_sweep_leaves_different_creation_time_alone() {
            let (mut child, mut entry) = spawn_recorded();
            entry.start_time = entry.start_time.map(|time| time + 1);
            let dir = ScratchDir::new("windows-sweep-reused-pid");
            let path = record_path(&dir);
            write_record(&path, std::slice::from_ref(&entry)).unwrap();
            let owner = RunDirLock::acquire(&path).unwrap();
            let decisions =
                sweep_orphans(&owner, &AdoptedPids::none(), SweepBounds::default()).await;
            assert_eq!(
                decisions,
                vec![(
                    entry,
                    SweepDecision::Mismatched(IdentityVerdict::StartTimeDiffers)
                )]
            );
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "unrelated process was terminated"
            );
        }

        /// After a restart of the computer, a protected service of Windows can
        /// hold a module's old number. Process 4 is one that nobody may open.
        #[tokio::test]
        async fn windows_orphan_sweep_frees_a_module_whose_number_a_protected_process_got() {
            let since = subc_os::listed_start_time(4).unwrap();
            assert!(since.is_some());
            let entry = |start_time| LiveChild {
                container: None,
                module_id: "previous".to_owned(),
                pid: 4,
                protocol: ModuleProtocol::Subc,
                start_time,
                executable: None,
                cgroup_name: None,
            };
            for (start_time, blocks) in [(Some(1), false), (since, true), (None, true)] {
                let entry = entry(start_time);
                assert_eq!(may_still_run(&entry), blocks, "{start_time:?}");
                let dir = ScratchDir::new("windows-sweep-protected");
                let path = record_path(&dir);
                write_record(&path, std::slice::from_ref(&entry)).unwrap();
                let owner = RunDirLock::acquire(&path).unwrap();
                let decisions =
                    sweep_orphans(&owner, &AdoptedPids::none(), SweepBounds::default()).await;
                let [(_, decision)] = &decisions[..] else {
                    panic!("one decision: {decisions:?}");
                };
                assert_eq!(decision.retained_reason().is_some(), blocks, "{decision:?}");
            }
        }

        #[tokio::test]
        async fn windows_orphan_sweep_force_stops_matching_creation_time() {
            let (mut child, entry) = spawn_recorded();
            let dir = ScratchDir::new("windows-sweep-matched");
            let path = record_path(&dir);
            write_record(&path, std::slice::from_ref(&entry)).unwrap();
            let owner = RunDirLock::acquire(&path).unwrap();
            let decisions =
                sweep_orphans(&owner, &AdoptedPids::none(), SweepBounds::default()).await;
            assert_eq!(decisions, vec![(entry, SweepDecision::ForcedStopped)]);
            assert!(
                child.0.try_wait().unwrap().is_some(),
                "sweep did not await forced exit"
            );
        }
    }

    #[test]
    fn a_missing_record_is_empty_and_an_unknown_version_is_refused() {
        let dir = ScratchDir::new("live-children-missing");
        let path = record_path(&dir);
        assert_eq!(read_record(&path).unwrap(), Vec::new());
        fs::write(&path, br#"{"version":99,"children":[]}"#).unwrap();
        assert!(matches!(
            read_record(&path),
            Err(RecordReadError::UnknownVersion(99))
        ));
    }

    /// A write that fails after the new bytes are on disk but before the
    /// rename must leave the previous record whole and no temp file behind.
    #[test]
    fn a_failed_write_leaves_the_previous_record_whole() {
        let dir = ScratchDir::new("live-children-failed-write");
        let path = record_path(&dir);
        let previous = vec![child("nats", 40)];
        write_record(&path, &previous).unwrap();
        let before = fs::read(&path).unwrap();

        let error = write_atomically(&path, b"{\"version\":1,\"chil", |temp| {
            assert!(temp.exists(), "the new bytes are written before the rename");
            Err(io::Error::other("simulated crash before rename"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "simulated crash before rename");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(read_record(&path).unwrap(), previous);
        let leftovers: Vec<_> = fs::read_dir(&*dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != LIVE_CHILDREN_FILE_NAME)
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    /// Only our own files go: the exact name the writer gives them, and only
    /// if they are regular files.
    #[test]
    fn startup_removes_only_exact_leftover_temporary_files() {
        let dir = ScratchDir::new("live-children-leftovers");
        let path = record_path(&dir);
        write_record(&path, &[]).unwrap();
        let owner = RunDirLock::acquire(&path).unwrap();
        let leftovers = [
            ".live-children.json.12.0.tmp",
            ".live-children.json.4294967295.77.tmp",
        ];
        let kept = [
            ".live-children.json.12.tmp",
            ".live-children.json.12.0.3.tmp",
            ".live-children.json.+12.0.tmp",
            ".live-children.json.012.0.tmp",
            ".live-children.json.12.x.tmp",
            ".live-children.json.12.0.tmp.old",
            "live-children.json.12.0.tmp",
            ".terminals.jsonl.12.0.tmp",
            "live-children.json.quarantined.12.0",
        ];
        for name in leftovers.iter().chain(&kept) {
            fs::write(dir.join(name), "x").unwrap();
        }
        fs::create_dir(dir.join(".live-children.json.13.0.tmp")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.join("live-children.json.12.0.tmp"),
            dir.join(".live-children.json.14.0.tmp"),
        )
        .unwrap();

        remove_leftover_temporaries(&owner);

        for name in leftovers {
            assert!(!dir.join(name).exists(), "{name} is a leftover");
        }
        for name in kept {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"x", "{name}");
        }
        assert!(dir.join(".live-children.json.13.0.tmp").is_dir());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(dir.join(".live-children.json.14.0.tmp")).is_ok());
        assert!(read_record(&path).unwrap().is_empty());
    }

    /// The cleanup matches the names the writer really uses.
    #[test]
    fn a_write_cut_before_its_rename_is_cleaned_at_the_next_start() {
        let dir = ScratchDir::new("live-children-cut-write");
        let path = record_path(&dir);
        let mut temporary = None;
        write_atomically(&path, b"new", |temp| {
            temporary = Some(temp.to_owned());
            // Keep a copy, as if the process had ended here.
            fs::copy(temp, dir.join("copy")).map(|_| ())
        })
        .unwrap();
        let temporary = temporary.unwrap();
        fs::rename(dir.join("copy"), &temporary).unwrap();
        remove_leftover_temporaries(&RunDirLock::acquire(&path).unwrap());
        assert!(!temporary.exists());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    /// A reader racing a writer only ever sees a complete record. Records of
    /// different lengths alternate, so a reader of a file written in place
    /// would sooner or later see a torn one.
    #[test]
    fn a_concurrent_reader_never_sees_a_partial_record() {
        let dir = ScratchDir::new("live-children-concurrent");
        let path = record_path(&dir);
        let short = vec![child("nats", 40)];
        let long: Vec<LiveChild> = (0..200).map(|pid| child("module", pid)).collect();
        write_record(&path, &short).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rounds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer = {
            let (path, stop, rounds, short, long) = (
                path.clone(),
                stop.clone(),
                rounds.clone(),
                short.clone(),
                long.clone(),
            );
            std::thread::spawn(move || {
                let mut round = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let children = if round.is_multiple_of(2) {
                        &long
                    } else {
                        &short
                    };
                    write_record(&path, children).unwrap();
                    round += 1;
                    rounds.store(round, Ordering::Relaxed);
                }
            })
        };
        // Keep reading until the writer has really overlapped the reads. A
        // fixed number of reads can finish before a busy machine schedules the
        // writer at all, which proves nothing about torn records and used to
        // fail the "writer ran" check instead.
        const MIN_READS: usize = 2_000;
        const MIN_WRITER_ROUNDS: usize = 50;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut reads = 0usize;
        while reads < MIN_READS || rounds.load(Ordering::Relaxed) < MIN_WRITER_ROUNDS {
            assert!(
                std::time::Instant::now() < deadline,
                "writer completed only {} rounds in 60 s",
                rounds.load(Ordering::Relaxed)
            );
            let read = read_record(&path).expect("every read sees a complete record");
            assert!(
                read == short || read == long,
                "read a torn record: {read:?}"
            );
            reads += 1;
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    #[test]
    fn matcher_accepts_only_when_pid_start_time_and_executable_all_match() {
        let recorded = child("nats", 40);
        assert_eq!(
            identity_verdict(&recorded, 40, &observed(1_000, 7, 11)),
            IdentityVerdict::Matches
        );
    }

    #[test]
    fn matcher_refuses_another_pid() {
        let recorded = child("nats", 40);
        assert_eq!(
            identity_verdict(&recorded, 41, &observed(1_000, 7, 11)),
            IdentityVerdict::PidDiffers
        );
    }

    #[test]
    fn matcher_refuses_a_reused_pid_with_another_start_time() {
        let recorded = child("nats", 40);
        assert_eq!(
            identity_verdict(&recorded, 40, &observed(1_001, 7, 11)),
            IdentityVerdict::StartTimeDiffers
        );
    }

    #[test]
    fn matcher_refuses_same_pid_and_start_time_running_another_executable() {
        let recorded = child("nats", 40);
        assert_eq!(
            identity_verdict(&recorded, 40, &observed(1_000, 7, 12)),
            IdentityVerdict::ExecutableDiffers
        );
        assert_eq!(
            identity_verdict(&recorded, 40, &observed(1_000, 8, 11)),
            IdentityVerdict::ExecutableDiffers
        );
    }

    #[test]
    fn matcher_refuses_whatever_it_cannot_compare() {
        let mut no_start = child("nats", 40);
        no_start.start_time = None;
        assert_eq!(
            identity_verdict(&no_start, 40, &observed(1_000, 7, 11)),
            IdentityVerdict::StartTimeUnrecorded
        );
        let mut no_exe = child("nats", 40);
        no_exe.executable = None;
        assert_eq!(
            identity_verdict(&no_exe, 40, &observed(1_000, 7, 11)),
            IdentityVerdict::ExecutableUnrecorded
        );
        let unreadable = subc_os::Observation {
            start_time: 1_000,
            executable: None,
        };
        assert_eq!(
            identity_verdict(&child("nats", 40), 40, &unreadable),
            IdentityVerdict::ExecutableUnreadable
        );
    }

    /// The roster rewrites the record on every admit and release, so it
    /// always lists exactly the processes the daemon has running.
    #[test]
    fn the_roster_keeps_the_record_in_step_with_admits_and_releases() {
        let dir = ScratchDir::new("roster-record");
        let path = record_path(&dir);
        let roster = crate::child_roster::ChildRoster::default();
        roster.record_to(path.clone());
        let recorded = crate::child_roster::RecordedIdentity {
            container: None,
            #[cfg(unix)]
            carried: None,
            #[cfg(unix)]
            plain_group: None,
            start_time: Some(5),
            executable: Some(ExecutableIdentity {
                device: 1,
                inode: 2,
                macos_sh_interpreter: None,
                windows_file_identity: None,
            }),
            cgroup_name: Some("nats-a".to_owned()),
            #[cfg(target_os = "linux")]
            cgroup_placement: None,
        };
        let first = roster.admit(
            "nats".to_owned(),
            40,
            ModuleProtocol::None,
            None,
            recorded.clone(),
        );
        let second = roster.admit(
            "aft".to_owned(),
            41,
            ModuleProtocol::Subc,
            None,
            crate::child_roster::RecordedIdentity::default(),
        );
        let pids = |path: &Path| -> Vec<u32> {
            read_record(path)
                .unwrap()
                .iter()
                .map(|child| child.pid)
                .collect()
        };
        assert_eq!(pids(&path), vec![40, 41]);
        assert_eq!(
            read_record(&path).unwrap()[0],
            LiveChild {
                module_id: "nats".to_owned(),
                pid: 40,
                protocol: ModuleProtocol::None,
                start_time: Some(5),
                executable: recorded.executable,
                cgroup_name: Some("nats-a".to_owned()),
                container: None,
            }
        );
        drop(first);
        assert_eq!(pids(&path), vec![41]);
        drop(second);
        assert_eq!(pids(&path), Vec::<u32>::new());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod real_processes {
        use std::{
            os::unix::process::ExitStatusExt,
            path::Path,
            process::{Child, Command, Stdio},
            time::Instant,
        };

        use super::*;

        fn executable(name: &str) -> PathBuf {
            ["/bin", "/usr/bin"]
                .into_iter()
                .map(|dir| Path::new(dir).join(name))
                .find(|path| path.exists())
                .unwrap_or_else(|| panic!("{name} is installed"))
        }

        /// A child of this test standing in for a previous daemon's child,
        /// recorded the way the daemon records one at spawn: the start time
        /// read right after spawn and the spawned path's device and inode.
        fn spawn_recorded(program: &Path, args: &[&str]) -> (Child, LiveChild) {
            let child = Command::new(program)
                .args(args)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let entry = LiveChild {
                container: None,
                module_id: "previous".to_owned(),
                pid: child.id(),
                protocol: ModuleProtocol::None,
                start_time: subc_os::start_time(child.id()),
                executable: subc_os::file_identity(program).map(ExecutableIdentity::from),
                cgroup_name: None,
            };
            assert!(entry.start_time.is_some() && entry.executable.is_some());
            // Until its exec completes the child still runs this test's image.
            let deadline = Instant::now() + Duration::from_secs(5);
            while subc_os::Process::open(child.id())
                .unwrap()
                .and_then(|process| process.observe())
                .and_then(|observation| observation.executable)
                .map(ExecutableIdentity::from)
                != entry.executable
            {
                assert!(Instant::now() < deadline, "child never ran {program:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
            (child, entry)
        }

        fn quick() -> SweepBounds {
            SweepBounds {
                term_grace: Duration::from_millis(300),
                kill_bound: Duration::from_secs(2),
            }
        }

        fn still_running(child: &mut Child) -> bool {
            child.try_wait().unwrap().is_none()
        }

        #[tokio::test]
        async fn a_recorded_child_still_running_is_terminated_at_boot() {
            let dir = ScratchDir::new("sweep-terminates");
            let path = record_path(&dir);
            let (mut child, entry) = spawn_recorded(&executable("sleep"), &["60"]);
            write_record(&path, std::slice::from_ref(&entry)).unwrap();

            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;

            assert_eq!(decisions, vec![(entry, SweepDecision::Terminated)]);
            let status = child.wait().unwrap();
            assert_eq!(status.signal(), Some(15), "ended by SIGTERM: {status}");
            assert_eq!(read_record(&path).unwrap(), Vec::new());
        }

        /// An update replaced the app's folder under a running module, and the
        /// service ended without stopping it. Linux still knows the file that
        /// the process runs, so the next service ends the process. macOS gives
        /// only a path for a running process, and that path is gone. Then
        /// nobody may signal the process, and the module waits until it has
        /// ended: two copies would work on the same data.
        #[tokio::test]
        async fn a_recorded_child_in_an_app_is_never_taken_for_another_program() {
            use crate::program_place::tests::{copy, put_into_app};

            let dir = ScratchDir::new("sweep-app");
            let path = record_path(&dir);
            std::fs::create_dir(dir.join("bin")).unwrap();
            let program = dir.join("bin/ck-widget");
            let fixture = crate::config_gate::program::native_fixture_for_test();
            copy(&fixture, &program);
            put_into_app(&dir, "widget", "Widget", "ck-widget");
            let (mut child, entry) = spawn_recorded(&program, &["60"]);
            let app = dir.join("apps/widget/Widget.app");
            std::fs::rename(&app, dir.join("old.app")).unwrap();
            std::fs::remove_file(&program).unwrap();
            copy(&fixture, &program);
            put_into_app(&dir, "widget", "Widget", "ck-widget");
            std::fs::remove_dir_all(dir.join("old.app")).unwrap();
            assert_ne!(
                subc_os::file_identity(&program).map(ExecutableIdentity::from),
                entry.executable
            );
            assert!(!recorded_process_gone(&entry));
            write_record(&path, std::slice::from_ref(&entry)).unwrap();

            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;
            let [(_, decision)] = &decisions[..] else {
                panic!("{decisions:?}")
            };
            if cfg!(target_os = "linux") {
                assert_eq!(decision, &SweepDecision::Terminated);
                assert_eq!(child.wait().unwrap().signal(), Some(15));
            } else {
                let reason = decision.retained_reason().unwrap();
                assert_eq!(reason, RetainedReason::Unverifiable);
                assert!(reason.blocks_fresh_copy());
                assert_eq!(
                    reason.waiting_message(entry.pid),
                    format!(
                        "waiting: previous instance (pid {}) is still running but could not be verified",
                        entry.pid
                    )
                );
                assert!(still_running(&mut child), "it must not be signalled");
                child.kill().unwrap();
                child.wait().unwrap();
                assert!(recorded_process_gone(&entry), "the wait is over");
            }
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn linux_child_with_other_executable_read_failure_is_not_signalled() {
            let (mut child, entry) = spawn_recorded(&executable("sleep"), &["60"]);
            // Inject an unavailable image into a live child's observation. Unlike
            // EACCES/EPERM, an ENOENT or I/O failure must still prevent signalling
            // even when the recorded PID and start time match.
            let recorded = RecordedChild {
                child: entry,
                resume_token_sha256: None,
            };
            let decisions =
                sweep_entries_with_verdict(vec![recorded.clone()], quick(), |entry, process| {
                    let mut observed = process.observe().unwrap();
                    observed.executable = None;
                    Some(verdict_with_executable_access(
                        entry,
                        process.pid(),
                        &observed,
                        subc_os::ExecutableAccess::Unavailable,
                    ))
                })
                .await;
            let alive = still_running(&mut child);
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(
                decisions,
                vec![(
                    recorded,
                    SweepDecision::Unverifiable(
                        IdentityVerdict::ExecutableUnreadable.describe().to_owned()
                    )
                )]
            );
            assert!(alive, "the sweep must leave the unreadable child running");
        }

        #[cfg(target_os = "linux")]
        async fn retained_orphan_blocks_only_its_module(survived: bool) {
            use crate::supervise::{ModuleOverlap, ModuleSpec, RestartPolicy, Supervisor};
            use std::sync::Arc;

            let dir = ScratchDir::new("unverified-orphan-blocks-one");
            let path = record_path(&dir);
            let program = executable("sleep");
            let (child, entry) = spawn_recorded(&program, &["60"]);
            let mut fixture = NonDumpableChild {
                child,
                entry,
                program: program.clone(),
            };
            write_record(&path, std::slice::from_ref(&fixture.entry)).unwrap();
            let owner = RunDirLock::acquire(&path).unwrap();
            let decisions = sweep_orphans_with(
                &owner,
                &AdoptedPids::none(),
                SweepBounds {
                    term_grace: Duration::ZERO,
                    kill_bound: Duration::ZERO,
                },
                |entries, bounds| async move {
                    sweep_entries_with_hooks(
                        entries,
                        bounds,
                        |entry, process| {
                            if survived {
                                current_verdict(entry, process)
                            } else {
                                let mut observed = process.observe().unwrap();
                                observed.executable = None;
                                Some(verdict_with_executable_access(
                                    entry,
                                    process.pid(),
                                    &observed,
                                    subc_os::ExecutableAccess::Unavailable,
                                ))
                            }
                        },
                        |_process, signal| {
                            // Simulate successful TERM delivery without exiting, then
                            // a failed KILL. The real child stays killable for cleanup.
                            if signal == subc_os::Signal::Terminate {
                                Ok(true)
                            } else {
                                Err(io::Error::other("injected signal failure"))
                            }
                        },
                    )
                    .await
                },
            )
            .await;
            let reason = if survived {
                RetainedReason::Survived
            } else {
                RetainedReason::Unverifiable
            };
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0].1.retained_reason(), Some(reason.clone()));
            assert_eq!(
                read_record(&path).unwrap(),
                vec![fixture.entry.clone()],
                "the top-level sweep must retain the blocker"
            );
            assert!(still_running(&mut fixture.child));

            let roster = crate::child_roster::ChildRoster::default();
            roster.record_to(path.clone());
            assert_eq!(
                roster.previous_instance("previous"),
                Some((fixture.entry.pid, reason.clone()))
            );
            assert_eq!(roster.previous_instance_pid("unrelated"), None);
            let guard = roster.admit(
                "unrelated".to_owned(),
                std::process::id(),
                ModuleProtocol::None,
                None,
                crate::child_roster::RecordedIdentity::default(),
            );
            assert!(read_record(&path).unwrap().contains(&fixture.entry));
            drop(guard);
            let supervisor = Supervisor::new(
                Arc::new(crate::registry::Registry::default()),
                RestartPolicy::default(),
            )
            .with_live_children_record(path.clone());
            let spec = |module_id: &str| ModuleSpec {
                script: None,
                carry_containment: false,
                module_id: module_id.to_owned(),
                program: program.clone(),
                args: vec!["60".to_owned()],
                env: vec![],
                reserved: false,
                reserved_prefixes: vec![],
                protocol: ModuleProtocol::None,
                overlap: ModuleOverlap::Exclusive,
            };
            let waiting = supervisor
                .supervise_configured(spec("previous"), true)
                .unwrap();
            let other = supervisor
                .supervise_configured(spec("unrelated"), true)
                .unwrap();
            let status = waiting.status().unwrap();
            assert_eq!(status.waiting_for_previous_pid, Some(fixture.entry.pid));
            assert_eq!(
                status.waiting_for_previous_detail,
                Some(reason.waiting_message(fixture.entry.pid))
            );
            assert!(!status.process_alive && status.pid.is_none());
            assert_eq!(status.spawn_generation, 0);
            assert!(
                other.status().unwrap().live,
                "an unrelated module must start"
            );
            let refusal = waiting.set_enabled(true).await.unwrap_err().to_string();
            assert!(refusal.contains(&reason.waiting_message(fixture.entry.pid)));
            assert!(waiting.restart(None).await.is_err());
            assert!(waiting.reload().await.is_err());
            assert!(waiting.swap(None).await.is_err());
            assert!(supervisor.spawn(spec("previous")).is_err());
            other.stop().await.unwrap();
            waiting.stop().await.unwrap();
            assert_eq!(read_record(&path).unwrap(), vec![fixture.entry.clone()]);
            assert!(still_running(&mut fixture.child));
            fixture.child.kill().unwrap();
            fixture.child.wait().unwrap();
            assert_eq!(roster.previous_instance_pid("previous"), None);
            assert!(read_record(&path).unwrap().is_empty());
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn live_unverifiable_orphan_is_retained_and_blocks_only_its_module() {
            retained_orphan_blocks_only_its_module(false).await;
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn surviving_orphan_is_retained_and_blocks_only_its_module() {
            retained_orphan_blocks_only_its_module(true).await;
        }

        #[tokio::test]
        async fn a_recorded_child_ignoring_sigterm_is_killed_after_the_grace() {
            let dir = ScratchDir::new("sweep-kills");
            let path = record_path(&dir);
            // `read` is a shell builtin, so the shell itself waits on the
            // piped stdin with SIGTERM ignored; nothing else is exec'd. The
            // marker (the script's `$0`) appears once the trap is in place.
            let ready = dir.join("ready");
            let (mut child, entry) = spawn_recorded(
                &executable("bash"),
                &[
                    "-c",
                    "trap '' TERM; : > \"$0\"; read -r _",
                    ready.to_str().unwrap(),
                ],
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready.exists() {
                assert!(Instant::now() < deadline, "shell never installed its trap");
                std::thread::sleep(Duration::from_millis(5));
            }
            write_record(&path, std::slice::from_ref(&entry)).unwrap();

            let started = Instant::now();
            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;

            assert_eq!(decisions, vec![(entry, SweepDecision::Killed)]);
            assert!(started.elapsed() >= quick().term_grace);
            let status = child.wait().unwrap();
            assert_eq!(status.signal(), Some(9), "ended by SIGKILL: {status}");
        }

        #[tokio::test]
        async fn a_pid_now_held_by_an_unrelated_process_is_not_signalled() {
            let dir = ScratchDir::new("sweep-reused-pid");
            let path = record_path(&dir);
            let (mut child, entry) = spawn_recorded(&executable("sleep"), &["60"]);
            // The record says the pid belonged to a process started at
            // another time: what a reaped pid handed to a new process reads as.
            let mut reused = entry.clone();
            reused.start_time = reused.start_time.map(|start| start + 1);
            write_record(&path, std::slice::from_ref(&reused)).unwrap();

            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;

            assert_eq!(
                decisions,
                vec![(
                    reused,
                    SweepDecision::Mismatched(IdentityVerdict::StartTimeDiffers)
                )]
            );
            assert!(
                still_running(&mut child),
                "an unrelated process was signalled"
            );
            child.kill().unwrap();
            child.wait().unwrap();
        }

        #[tokio::test]
        async fn same_pid_and_start_time_running_another_executable_is_not_signalled() {
            let dir = ScratchDir::new("sweep-other-executable");
            let path = record_path(&dir);
            let (mut child, entry) = spawn_recorded(&executable("sleep"), &["60"]);
            let mut other = entry.clone();
            other.executable = subc_os::file_identity(&std::env::current_exe().unwrap())
                .map(ExecutableIdentity::from);
            write_record(&path, std::slice::from_ref(&other)).unwrap();

            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;

            assert_eq!(
                decisions,
                vec![(
                    other,
                    SweepDecision::Mismatched(IdentityVerdict::ExecutableDiffers)
                )]
            );
            assert!(
                still_running(&mut child),
                "an unrelated process was signalled"
            );
            child.kill().unwrap();
            child.wait().unwrap();
        }

        #[tokio::test]
        async fn an_entry_for_a_gone_process_is_dropped() {
            let dir = ScratchDir::new("sweep-gone");
            let path = record_path(&dir);
            let (mut child, entry) = spawn_recorded(&executable("sleep"), &["60"]);
            child.kill().unwrap();
            child.wait().unwrap();
            write_record(&path, std::slice::from_ref(&entry)).unwrap();

            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;

            assert_eq!(decisions, vec![(entry, SweepDecision::Gone)]);
            assert_eq!(read_record(&path).unwrap(), Vec::new());
        }

        #[tokio::test]
        async fn an_adopted_pid_is_left_running() {
            let dir = ScratchDir::new("sweep-adopted");
            let path = record_path(&dir);
            let (mut child, entry) = spawn_recorded(&executable("sleep"), &["60"]);
            write_record(&path, std::slice::from_ref(&entry)).unwrap();

            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::from_classes([entry.pid], []),
                quick(),
            )
            .await;

            assert_eq!(decisions, vec![(entry, SweepDecision::Adopted)]);
            assert!(still_running(&mut child), "an adopted child was signalled");
            child.kill().unwrap();
            child.wait().unwrap();
        }

        #[tokio::test]
        async fn an_unconfirmed_trampoline_image_is_never_signalled_by_orphan_cleanup() {
            let dir = ScratchDir::new("sweep-unconfirmed-trampoline");
            let path = record_path(&dir);
            let (mut child, mut entry) = spawn_recorded(&executable("sleep"), &["60"]);
            entry.executable = None;
            write_record(&path, std::slice::from_ref(&entry)).unwrap();
            let decisions = sweep_orphans(
                &RunDirLock::acquire(&path).unwrap(),
                &AdoptedPids::none(),
                quick(),
            )
            .await;
            assert_eq!(
                decisions,
                vec![(
                    entry,
                    SweepDecision::Unverifiable(
                        IdentityVerdict::ExecutableUnrecorded.describe().to_owned()
                    )
                )]
            );
            assert!(
                still_running(&mut child),
                "a pid without a confirmed module image was signalled"
            );
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
}
