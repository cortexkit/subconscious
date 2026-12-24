use std::path::Path;

#[cfg(target_os = "linux")]
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
use subc_control::{RunningImageAgreement, RunningImageUnavailableReason};
// Both evidence constructors are cfg-gated to their probing platform, so on a
// platform without a probe this import has no user and -D warnings rejects it.
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
use subc_control::RunningImageEvidence;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpawnedFileIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    #[cfg(windows)]
    pub(crate) windows_image: Option<std::sync::Arc<subc_os::SpawnedImage>>,
}

pub(crate) fn spawned_file_identity(path: &Path) -> Option<SpawnedFileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        // Followed metadata identifies the spawn-time target the supervisor executed, not a symlink name.
        std::fs::metadata(path)
            .ok()
            .map(|metadata| SpawnedFileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
    }

    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ExecutableIdentityProbe {
    #[cfg(target_os = "linux")]
    cache: Arc<Mutex<ImageDigestCache>>,
    #[cfg(test)]
    stalled: Option<std::sync::Arc<StalledProbe>>,
}

#[cfg(test)]
#[derive(Debug)]
struct StalledProbe {
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl ExecutableIdentityProbe {
    #[cfg(test)]
    pub(crate) fn held() -> (
        Self,
        std::sync::mpsc::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (release, wait) = std::sync::mpsc::channel();
        let (entered, began) = tokio::sync::oneshot::channel();
        (
            Self {
                stalled: Some(std::sync::Arc::new(StalledProbe {
                    release: std::sync::Mutex::new(wait),
                    entered: std::sync::Mutex::new(Some(entered)),
                })),
                #[cfg(target_os = "linux")]
                cache: Default::default(),
            },
            release,
            began,
        )
    }

    pub(crate) async fn observe(
        &self,
        pid: Option<u32>,
        spawned_from: Option<&Path>,
        _spawned_identity: Option<SpawnedFileIdentity>,
        expected_start_time: Option<u64>,
    ) -> RunningImageAgreement {
        if pid.is_none() {
            return unavailable(RunningImageUnavailableReason::NotRunning);
        }
        if spawned_from.is_none() {
            return unavailable(RunningImageUnavailableReason::SpawnedPathUnreadable);
        }
        let probe = self.clone();
        let spawned_from = spawned_from.map(Path::to_path_buf);
        static SLOTS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
            std::sync::OnceLock::new();
        let slots = SLOTS.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(2)));
        let deadline = crate::control::list_diagnostics::deadline();
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return unavailable(RunningImageUnavailableReason::NotYetMeasured);
        }
        let read = async {
            let permit = std::sync::Arc::clone(slots).acquire_owned().await.ok()?;
            tokio::task::spawn_blocking(move || {
                // Keep admission until the syscall or hash really finishes, even
                // when the request has already returned an unknown observation.
                let _permit = permit;
                let reading = probe.observe_blocking(
                    pid,
                    spawned_from.as_deref(),
                    _spawned_identity,
                    expected_start_time,
                    deadline.is_none(),
                );
                (reading, tokio::time::Instant::now())
            })
            .await
            .ok()
        };
        if let Some(deadline) = deadline {
            match tokio::time::timeout_at(deadline, read).await {
                Ok(Some((reading, finished))) if finished < deadline => reading,
                _ => unavailable(RunningImageUnavailableReason::NotYetMeasured),
            }
        } else {
            // Explicit provenance reads finish their observation; only optional
            // list diagnostics trade completeness for a response deadline.
            read.await.map_or_else(
                || unavailable(RunningImageUnavailableReason::HashFailed),
                |(reading, _)| reading,
            )
        }
    }

    /// Like [`Self::observe`], for a process this daemon started.
    /// `seen_at_start` is the file the daemon recorded for exactly this process
    /// at its start. It counts only while the process hides its file.
    ///
    /// That comparison hashes nothing, so it neither waits for the hashes of
    /// other programs nor gives up when they used the time of a module list:
    /// `ck upgrade` asks once after a restart and needs the answer then.
    #[cfg(target_os = "linux")]
    pub(crate) async fn observe_child(
        &self,
        pid: Option<u32>,
        spawned_from: Option<&Path>,
        spawned_identity: Option<SpawnedFileIdentity>,
        expected_start_time: Option<u64>,
        seen_at_start: Option<subc_os::FileIdentity>,
    ) -> RunningImageAgreement {
        let hidden = || {
            hidden_image_agreement(
                pid,
                spawned_from,
                spawned_identity.clone(),
                expected_start_time,
                seen_at_start,
            )
        };
        if let Some(answer) = hidden().await {
            return answer;
        }
        let answer = self
            .observe(
                pid,
                spawned_from,
                spawned_identity.clone(),
                expected_start_time,
            )
            .await;
        if matches!(answer, RunningImageAgreement::Unavailable { .. }) {
            // A program can hide its file while it is being read.
            return hidden().await.unwrap_or(answer);
        }
        answer
    }

    fn observe_blocking(
        &self,
        pid: Option<u32>,
        spawned_from: Option<&Path>,
        _spawned_identity: Option<SpawnedFileIdentity>,
        expected_start_time: Option<u64>,
        _wait_for_cache: bool,
    ) -> RunningImageAgreement {
        #[cfg(test)]
        if let Some(stalled) = &self.stalled {
            if let Some(entered) = stalled.entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            let _ = stalled.release.lock().unwrap().recv();
        }
        let Some(pid) = pid else {
            return unavailable(RunningImageUnavailableReason::NotRunning);
        };
        let Some(spawned_from) = spawned_from else {
            return unavailable(RunningImageUnavailableReason::SpawnedPathUnreadable);
        };

        #[cfg(target_os = "linux")]
        {
            if subc_os::Process::open(pid)
                .ok()
                .flatten()
                .is_some_and(|process| process.is_alive_but_unobservable())
            {
                return unavailable(RunningImageUnavailableReason::ProcessHidden);
            }
            let Some(expected_start_time) = expected_start_time else {
                return unavailable(RunningImageUnavailableReason::ProcessIdentityUnconfirmed);
            };
            let cache = Arc::clone(&self.cache);
            let running_path = PathBuf::from(format!("/proc/{pid}/exe"));
            let spawned_from = spawned_from.to_path_buf();
            {
                let running = match File::open(&running_path) {
                    Ok(file) => file,
                    Err(error) => {
                        if subc_os::Process::open(pid)
                            .ok()
                            .flatten()
                            .is_some_and(|process| process.is_alive_but_unobservable())
                        {
                            return unavailable(RunningImageUnavailableReason::ProcessHidden);
                        }
                        if error.kind() == std::io::ErrorKind::PermissionDenied {
                            if process_start_time(pid) != Some(expected_start_time) {
                                return unavailable(
                                    RunningImageUnavailableReason::ProcessIdentityUnconfirmed,
                                );
                            }
                            return unavailable(
                                RunningImageUnavailableReason::RunningExecutablePermissionDenied,
                            );
                        }
                        return unavailable(
                            RunningImageUnavailableReason::RunningExecutableUnreadable,
                        );
                    }
                };
                if process_start_time(pid) != Some(expected_start_time) {
                    return unavailable(RunningImageUnavailableReason::ProcessIdentityUnconfirmed);
                }
                if !exe_link_names_spawned_path(pid, &spawned_from)
                    && !runs_file_from_its_start(
                        pid,
                        &running,
                        &spawned_from,
                        _spawned_identity.as_ref(),
                    )
                {
                    return unavailable(RunningImageUnavailableReason::ProcessIdentityUnconfirmed);
                }
                // Optional list reads must not queue behind an ongoing hash.
                // Explicit provenance waits for that complete observation.
                let cache = if _wait_for_cache {
                    cache.lock().ok()
                } else {
                    cache.try_lock().ok()
                };
                let Some(mut cache) = cache else {
                    return unavailable(RunningImageUnavailableReason::NotYetMeasured);
                };
                compare_opened_descriptor(&mut cache, &running_path, running, &spawned_from)
            }
        }

        #[cfg(target_os = "macos")]
        {
            let _ = (pid, expected_start_time);
            match (_spawned_identity, spawned_file_identity(spawned_from)) {
                (Some(spawned_identity), Some(current_identity)) => {
                    compare_spawn_inode(spawned_identity, current_identity)
                }
                _ => unavailable(RunningImageUnavailableReason::SpawnedPathUnreadable),
            }
        }

        #[cfg(windows)]
        {
            let Some(image) = _spawned_identity.and_then(|identity| identity.windows_image) else {
                return unavailable(RunningImageUnavailableReason::ProcessIdentityUnconfirmed);
            };
            let Some(expected) = expected_start_time else {
                return unavailable(RunningImageUnavailableReason::ProcessIdentityUnconfirmed);
            };
            if image.process().pid() != pid || image.path() != spawned_from {
                return unavailable(RunningImageUnavailableReason::ProcessIdentityUnconfirmed);
            }
            windows_agreement(image.agreement(expected))
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (pid, spawned_from, _spawned_identity, expected_start_time);
            unavailable(RunningImageUnavailableReason::UnsupportedPlatform)
        }
    }
}

/// Runs [`compare_hidden_image`] outside the async loop.
///
/// A module list waits for it a little past its shared deadline, which the
/// hashes of other programs may already have used. That extra time is shared,
/// too, so a disk that doesn't answer can't hold up the list for long.
#[cfg(target_os = "linux")]
async fn hidden_image_agreement(
    pid: Option<u32>,
    spawned_from: Option<&Path>,
    spawned: Option<SpawnedFileIdentity>,
    start_time: Option<u64>,
    seen_at_start: Option<subc_os::FileIdentity>,
) -> Option<RunningImageAgreement> {
    const PAST_LIST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);
    // At most two threads wait for a disk that doesn't answer.
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

    let (pid, start_time, running, spawned) = (pid?, start_time?, seen_at_start?, spawned?);
    let spawned_from = spawned_from?.to_path_buf();
    let read = async {
        let permit = SLOTS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            compare_hidden_image(pid, start_time, running, &spawned, &spawned_from)
        })
        .await
        .ok()?
    };
    match crate::control::list_diagnostics::deadline() {
        Some(deadline) => tokio::time::timeout_at(deadline + PAST_LIST_DEADLINE, read)
            .await
            .ok()?,
        None => read.await,
    }
}

/// The answer for a process that hides its program file, as the credential
/// vault does: which file it runs comes from what the daemon recorded when
/// it started exactly this process.
///
/// Comparing device and inode is enough to notice an update, because the
/// installers put a new file in place by rename, and the running file's inode
/// can't be used again while the process lives. It proves which file runs, not
/// that nobody wrote into that same file since. A byte-identical copy put in
/// place counts as another file, as on macOS.
///
/// `None` if the process doesn't hide its file. The same goes for a program
/// that started as another file than `spawned_from`, such as a script and its
/// interpreter: comparing those two would always report a replaced file.
#[cfg(target_os = "linux")]
pub(crate) fn compare_hidden_image(
    pid: u32,
    start_time: u64,
    running: subc_os::FileIdentity,
    spawned: &SpawnedFileIdentity,
    spawned_from: &Path,
) -> Option<RunningImageAgreement> {
    if (spawned.device, spawned.inode) != (running.device, running.inode)
        || !crate::supervise::hides_image(pid, start_time)
    {
        return None;
    }
    let Some(disk) = subc_os::file_identity(spawned_from) else {
        return Some(unavailable(
            RunningImageUnavailableReason::SpawnedPathUnreadable,
        ));
    };
    let evidence = |file: subc_os::FileIdentity| {
        RunningImageEvidence::linux_spawn_inode(file.device, file.inode)
    };
    Some(if running == disk {
        RunningImageAgreement::Match {
            evidence: evidence(running),
        }
    } else {
        RunningImageAgreement::Mismatch {
            running: evidence(running),
            disk: evidence(disk),
        }
    })
}

#[cfg(windows)]
fn windows_agreement(agreement: subc_os::ImageAgreement) -> RunningImageAgreement {
    let evidence =
        |identity: subc_os::WindowsFileIdentity| RunningImageEvidence::WindowsSpawnFileId {
            volume_serial_number: identity.volume_serial_number,
            file_id: identity.file_id,
        };
    match agreement {
        subc_os::ImageAgreement::Match(identity) => RunningImageAgreement::Match {
            evidence: evidence(identity),
        },
        subc_os::ImageAgreement::Mismatch { running, disk } => RunningImageAgreement::Mismatch {
            running: evidence(running),
            disk: evidence(disk),
        },
        subc_os::ImageAgreement::Unavailable(reason) => unavailable(match reason {
            subc_os::ImageUnavailable::ProcessExited => RunningImageUnavailableReason::NotRunning,
            subc_os::ImageUnavailable::ProcessIdentityUnconfirmed => {
                RunningImageUnavailableReason::ProcessIdentityUnconfirmed
            }
            subc_os::ImageUnavailable::SpawnPathUnreadable => {
                RunningImageUnavailableReason::SpawnedPathUnreadable
            }
        }),
    }
}

/// Whether `/proc/<pid>/exe` names the path the supervisor spawned, so the
/// image digested through that link is the spawned program's and not some
/// other file the pid happens to be executing.
///
/// The case this exists for is a child observed in the instant after
/// `spawn()` returned. With glibc's `posix_spawn` the parent resumes when the
/// child releases the old address space, which the kernel does in
/// `exec_mmap` before installing the new one, so for a moment the child's
/// exe link still names the parent's own binary. A digest read through the
/// link then is the parent's, it disagrees with the spawned file by
/// construction, and without this check the probe called that a `Mismatch`
/// (twice on GitHub's Ubuntu runners; the running digest changed with every
/// build while the disk digest never did). The same guard covers a program
/// that re-executes another binary, such as a wrapper script: the probe
/// cannot confirm that image against the spawned path, and says so, rather
/// than reporting the wrapper as replaced.
///
/// A replaced binary is not this case: rename-over leaves the link naming
/// the same path with ` (deleted)` appended, which is stripped so the digest
/// comparison still runs and reports the replacement.
#[cfg(target_os = "linux")]
fn exe_link_names_spawned_path(pid: u32, spawned_from: &Path) -> bool {
    let Ok(link) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    let Ok(spawned) = std::fs::canonicalize(spawned_from) else {
        return false;
    };
    let link = link.to_string_lossy();
    let link = link.strip_suffix(" (deleted)").unwrap_or(&link);
    Path::new(link) == spawned
}

/// The same question for a program inside an app, which is started by a link.
/// An update replaces the app's folder, moves the old one aside, or puts an app
/// in place of a plain file. The process then runs a file with another path than
/// the one the link leads to now, and it is still the module's program. So this
/// compares the running file itself with the file that the supervisor saw when
/// it started the process.
///
/// A plain program doesn't need this, and its answer stays what it was.
#[cfg(target_os = "linux")]
fn runs_file_from_its_start(
    pid: u32,
    running: &File,
    spawned_from: &Path,
    spawned: Option<&SpawnedFileIdentity>,
) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(link) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    let link = link.to_string_lossy();
    let link = Path::new(link.strip_suffix(" (deleted)").unwrap_or(&link));
    crate::program_place::involves_an_app(link, spawned_from)
        && spawned.is_some_and(|spawned| {
            running
                .metadata()
                .is_ok_and(|now| (now.dev(), now.ino()) == (spawned.device, spawned.inode))
        })
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| process_start_time_from_stat(&stat))
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    subc_os::start_time(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn process_start_time_from_stat(stat: &str) -> Option<u64> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct ImageDigestCache {
    digests: HashMap<FileCacheKey, String>,
    #[cfg(all(test, target_os = "linux"))]
    digest_computations: usize,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FileCacheKey {
    device: u64,
    inode: u64,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[cfg(target_os = "linux")]
fn compare_opened_paths(
    cache: &mut ImageDigestCache,
    running_path: &Path,
    spawned_path: &Path,
) -> RunningImageAgreement {
    let running = match File::open(running_path) {
        Ok(file) => file,
        Err(_) => return unavailable(RunningImageUnavailableReason::RunningExecutableUnreadable),
    };
    compare_opened_descriptor(cache, running_path, running, spawned_path)
}

#[cfg(target_os = "linux")]
fn compare_opened_descriptor(
    cache: &mut ImageDigestCache,
    _running_path: &Path,
    running: File,
    spawned_path: &Path,
) -> RunningImageAgreement {
    let disk = match File::open(spawned_path) {
        Ok(file) => file,
        Err(_) => return unavailable(RunningImageUnavailableReason::SpawnedPathUnreadable),
    };
    let running = match digest_open_file(cache, running) {
        Ok(digest) => digest,
        Err(_) => return unavailable(RunningImageUnavailableReason::HashFailed),
    };
    let disk = match digest_open_file(cache, disk) {
        Ok(digest) => digest,
        Err(_) => return unavailable(RunningImageUnavailableReason::HashFailed),
    };
    let running = RunningImageEvidence::LinuxProcSha256 { digest: running };
    let disk = RunningImageEvidence::LinuxProcSha256 { digest: disk };
    if running == disk {
        RunningImageAgreement::Match { evidence: running }
    } else {
        RunningImageAgreement::Mismatch { running, disk }
    }
}

#[cfg(target_os = "linux")]
fn digest_open_file(cache: &mut ImageDigestCache, mut file: File) -> io::Result<String> {
    let key = cache_key(&file)?;
    if let Some(digest) = cache.digests.get(&key) {
        return Ok(digest.clone());
    }

    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = format!("{:x}", hasher.finalize());
    if cache.digests.len() == 64 {
        cache.digests.clear();
    }
    cache.digests.insert(key, digest.clone());
    #[cfg(test)]
    {
        cache.digest_computations += 1;
    }
    Ok(digest)
}

#[cfg(target_os = "linux")]
/// All five fields are load-bearing; none is redundant. Inode numbers are
/// reused after deletion, so a `(device, inode)` key alone would serve a
/// cached digest for replaced content — the same identifier-reuse hazard the
/// start-time pairing above guards against for PIDs. `size` and the
/// nanosecond mtime are what make a recycled inode miss the cache.
fn cache_key(file: &File) -> io::Result<FileCacheKey> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    Ok(FileCacheKey {
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        mtime_sec: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
    })
}

#[cfg(any(target_os = "macos", test))]
fn compare_spawn_inode(
    spawned: SpawnedFileIdentity,
    current: SpawnedFileIdentity,
) -> RunningImageAgreement {
    let running = RunningImageEvidence::MacosSpawnInode {
        device: spawned.device,
        inode: spawned.inode,
    };
    let disk = RunningImageEvidence::MacosSpawnInode {
        device: current.device,
        inode: current.inode,
    };
    if running == disk {
        RunningImageAgreement::Match { evidence: running }
    } else {
        RunningImageAgreement::Mismatch { running, disk }
    }
}

fn unavailable(reason: RunningImageUnavailableReason) -> RunningImageAgreement {
    RunningImageAgreement::Unavailable { reason }
}

#[cfg(all(test, target_os = "linux"))]
impl ImageDigestCache {
    fn len(&self) -> usize {
        self.digests.len()
    }

    fn digest_computations(&self) -> usize {
        self.digest_computations
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn image_probe_stalled_reader_has_a_bounded_reply() {
        let (probe, release, _) = super::ExecutableIdentityProbe::held();
        let executable = std::env::current_exe().unwrap();
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            crate::control::list_diagnostics::scope(probe.observe(
                Some(std::process::id()),
                Some(&executable),
                None,
                None,
            )),
        )
        .await;
        // Release only after the caller receives its answer. Dropping also
        // releases the blocking worker when an assertion below fails.
        drop(release);
        assert_eq!(
            reply.expect("the image reader never returns, but the request must"),
            super::unavailable(subc_control::RunningImageUnavailableReason::NotYetMeasured),
        );
    }

    use cortexkit_test_support::ScratchDir;
    // Only the linux sha256 tests open files directly, and only non-linux
    // platforms assert the unavailable arm; each import gates with its users
    // so the other platforms' clippy does not fail them as unused.
    #[cfg(target_os = "linux")]
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::fs::File;
    #[cfg(target_os = "linux")]
    use tokio::process::Command;

    use super::*;
    use subc_control::RunningImageAgreement;
    #[cfg(target_os = "linux")]
    use subc_control::RunningImageUnavailableReason;

    fn temp_dir(label: &str) -> ScratchDir {
        ScratchDir::new(label)
    }

    /// A live child running a test-owned shell, returned after a readiness byte.
    ///
    /// A child owns the copy's writable descriptor so other test threads cannot
    /// inherit it while forking. An exe link alone does not confirm userspace
    /// startup: Ubuntu's rust-coreutils `sleep` can still be checking its own
    /// executable name and exit if rename-over has appended ` (deleted)`.
    /// The shell emits its readiness byte after startup, then blocks in a
    /// builtin read so it keeps running the copied image without another exec.
    #[cfg(target_os = "linux")]
    async fn spawn_owned_waiter(dir: &Path) -> (tokio::process::Child, PathBuf) {
        use tokio::io::AsyncReadExt;

        let executable = dir.join("sh");
        assert!(std::process::Command::new("cp")
            .args([std::ffi::OsStr::new("/bin/sh"), executable.as_os_str()])
            .status()
            .expect("copy shell fixture")
            .success());
        let mut child = Command::new(&executable)
            .args(["-c", "printf R; read -r line"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = [0];
        let readiness = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            child.stdout.as_mut().unwrap().read_exact(&mut ready),
        )
        .await;
        if !matches!(readiness, Ok(Ok(1))) || ready != *b"R" {
            let _ = child.start_kill();
            child.wait().await.unwrap();
            panic!("shell fixture did not signal readiness: {readiness:?}, byte: {ready:?}");
        }
        (child, executable)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn equal_opened_images_match() {
        let dir = temp_dir("equal");
        let left = dir.join("left");
        let right = dir.join("right");
        fs::write(&left, b"same executable image").unwrap();
        fs::write(&right, b"same executable image").unwrap();

        let mut cache = ImageDigestCache::default();
        let agreement = compare_opened_paths(&mut cache, &left, &right);

        assert!(matches!(agreement, RunningImageAgreement::Match { .. }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changed_opened_image_mismatches_with_distinct_digests() {
        let dir = temp_dir("mismatch");
        let left = dir.join("left");
        let right = dir.join("right");
        fs::write(&left, b"original executable image").unwrap();
        fs::write(&right, b"original executable image").unwrap();
        fs::write(&right, b"mutated executable image with a different size").unwrap();

        let mut cache = ImageDigestCache::default();
        let agreement = compare_opened_paths(&mut cache, &left, &right);

        match agreement {
            RunningImageAgreement::Mismatch { running, disk } => assert_ne!(running, disk),
            other => panic!("expected distinct digests after mutation, got {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_image_is_typed_unavailable() {
        let dir = temp_dir("missing");
        let left = dir.join("left");
        fs::write(&left, b"existing executable image").unwrap();

        let mut cache = ImageDigestCache::default();
        let agreement = compare_opened_paths(&mut cache, &left, &dir.join("missing"));

        assert_eq!(
            agreement,
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::SpawnedPathUnreadable,
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_running_image_is_typed_unavailable() {
        let dir = temp_dir("missing-running");
        let disk = dir.join("disk");
        fs::write(&disk, b"existing spawned image").unwrap();

        let mut cache = ImageDigestCache::default();
        let agreement = compare_opened_paths(&mut cache, &dir.join("missing"), &disk);

        assert_eq!(
            agreement,
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::RunningExecutableUnreadable,
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_running_descriptor_survives_path_replacement() {
        let dir = temp_dir("retained-descriptor");
        let running_path = dir.join("running");
        let spawned_path = dir.join("spawned");
        fs::write(&running_path, b"content A").unwrap();
        fs::write(&spawned_path, b"content A").unwrap();

        let running = File::open(&running_path).unwrap();
        fs::remove_file(&running_path).unwrap();
        fs::write(&running_path, b"content B").unwrap();

        let agreement = compare_opened_descriptor(
            &mut ImageDigestCache::default(),
            &running_path,
            running,
            &spawned_path,
        );

        assert_eq!(
            agreement,
            RunningImageAgreement::Match {
                evidence: RunningImageEvidence::LinuxProcSha256 {
                    digest: "49114a9a2b7d46ec27be62ae3eade12f78d46cf5a99c52cd4f80381d723eed6e"
                        .to_string(),
                },
            }
        );
    }

    #[test]
    fn proc_stat_parser_ignores_spaces_and_parentheses_in_comm() {
        let stat = "123 (foo) bar) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 20";

        assert_eq!(process_start_time_from_stat(stat), Some(424242));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn differing_process_start_time_after_open_is_typed_unavailable() {
        let executable = std::env::current_exe().unwrap();
        let current_start_time = process_start_time(std::process::id()).unwrap();
        let agreement = ExecutableIdentityProbe::default()
            .observe(
                Some(std::process::id()),
                Some(&executable),
                None,
                Some(current_start_time + 1),
            )
            .await;

        assert_eq!(
            agreement,
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::ProcessIdentityUnconfirmed,
            }
        );
        assert!(!matches!(
            agreement,
            RunningImageAgreement::Match { .. } | RunningImageAgreement::Mismatch { .. }
        ));
    }

    /// The child runs a copy of `sleep` that this test owns, so nothing but
    /// the test can change the file. The three CI failures this test has had
    /// were all the pre-exec instant `spawn_owned_sleep` now waits out: each
    /// had a different "running" digest and the same disk digest.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_spawned_process_with_matching_start_time_still_matches() {
        let dir = temp_dir("live-child");
        let (mut child, executable) = spawn_owned_waiter(&dir).await;
        let pid = child.id().unwrap();
        let start_time = process_start_time(pid).unwrap();
        let agreement = ExecutableIdentityProbe::default()
            .observe(Some(pid), Some(&executable), None, Some(start_time))
            .await;
        let running_target = fs::read_link(format!("/proc/{pid}/exe")).ok();
        child.start_kill().unwrap();
        child.wait().await.unwrap();

        assert!(
            matches!(agreement, RunningImageAgreement::Match { .. }),
            "expected Match for a live child spawned from {}, got {agreement:?}; /proc/{pid}/exe -> {running_target:?}",
            executable.display()
        );
    }

    /// The probe is told the child was spawned from a file other than the
    /// one its exe link names: the pre-exec instant, or a wrapper that
    /// re-executed something else. Both files exist and differ, so without
    /// the link check this reads as a replaced binary; the honest answer is
    /// that the running image cannot be confirmed against the spawned path.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exe_link_naming_another_path_is_unconfirmed_not_a_mismatch() {
        let dir = temp_dir("other-path");
        let claimed = dir.join("claimed");
        fs::write(
            &claimed,
            b"a different image at the path the probe was told about",
        )
        .unwrap();
        let (mut child, _executable) = spawn_owned_waiter(&dir).await;
        let pid = child.id().unwrap();
        let start_time = process_start_time(pid).unwrap();
        let agreement = ExecutableIdentityProbe::default()
            .observe(Some(pid), Some(&claimed), None, Some(start_time))
            .await;
        child.start_kill().unwrap();
        child.wait().await.unwrap();

        assert_eq!(
            agreement,
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::ProcessIdentityUnconfirmed,
            },
        );
    }

    /// A binary replaced by rename-over while the process runs: the exe link
    /// keeps naming the spawned path (with ` (deleted)`), so the link check
    /// must let the digest comparison through to report the replacement.
    /// The control for the test above: same shape, opposite verdict.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_binary_replaced_under_a_live_process_is_a_mismatch() {
        let dir = temp_dir("replaced");
        let (mut child, executable) = spawn_owned_waiter(&dir).await;
        let pid = child.id().unwrap();
        let start_time = process_start_time(pid).unwrap();
        let replacement = dir.join("sleep.new");
        fs::write(&replacement, b"not the image the child is running").unwrap();
        fs::rename(&replacement, &executable).unwrap();
        let agreement = ExecutableIdentityProbe::default()
            .observe(Some(pid), Some(&executable), None, Some(start_time))
            .await;
        child.start_kill().unwrap();
        child.wait().await.unwrap();

        assert!(
            matches!(agreement, RunningImageAgreement::Mismatch { .. }),
            "expected Mismatch for a replaced binary, got {agreement:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn differing_start_time_wins_over_a_different_image_digest() {
        let running_executable = PathBuf::from("/bin/sleep");
        let spawned_executable = std::env::current_exe().unwrap();
        let mut child = Command::new(&running_executable).arg("60").spawn().unwrap();
        let pid = child.id().unwrap();
        let start_time = process_start_time(pid).unwrap();
        let agreement = ExecutableIdentityProbe::default()
            .observe(
                Some(pid),
                Some(&spawned_executable),
                None,
                Some(start_time + 1),
            )
            .await;
        child.start_kill().unwrap();
        child.wait().await.unwrap();

        assert_eq!(
            agreement,
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::ProcessIdentityUnconfirmed,
            }
        );
        assert!(!matches!(agreement, RunningImageAgreement::Mismatch { .. }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cache_reuses_an_opened_identity_and_invalidates_changed_metadata() {
        let dir = temp_dir("cache");
        let image = dir.join("image");
        fs::write(&image, b"first executable image").unwrap();

        let mut cache = ImageDigestCache::default();
        let first = digest_open_file(&mut cache, File::open(&image).unwrap()).unwrap();
        let computations_after_first = cache.digest_computations();
        let repeated = digest_open_file(&mut cache, File::open(&image).unwrap()).unwrap();
        assert_eq!(first, repeated);
        assert_eq!(cache.digest_computations(), computations_after_first);

        fs::write(&image, b"second executable image with a different size").unwrap();
        let changed = digest_open_file(&mut cache, File::open(&image).unwrap()).unwrap();
        assert_ne!(first, changed);
        assert_eq!(cache.digest_computations(), computations_after_first + 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cache_clears_before_storing_the_sixty_fifth_identity() {
        let dir = temp_dir("cache-bound");
        let mut cache = ImageDigestCache::default();
        for index in 0..65 {
            let image = dir.join(format!("image-{index}"));
            fs::write(&image, format!("image-{index}")).unwrap();
            digest_open_file(&mut cache, File::open(image).unwrap()).unwrap();
        }

        assert_eq!(
            cache.len(),
            1,
            "the 65th identity clears the 64-entry cache"
        );
        // No manual cleanup: the cortexkit_test_support::ScratchDir guard removes the tree on drop and
        // deliberately preserves it when the test panics.
    }

    #[test]
    fn spawn_inode_comparator_reports_path_replacement_without_claiming_a_hash() {
        let spawned = SpawnedFileIdentity {
            device: 7,
            inode: 11,
            #[cfg(windows)]
            windows_image: None,
        };
        let same_path = SpawnedFileIdentity {
            device: 7,
            inode: 11,
            #[cfg(windows)]
            windows_image: None,
        };
        let replacement = SpawnedFileIdentity {
            device: 7,
            inode: 12,
            #[cfg(windows)]
            windows_image: None,
        };

        assert!(matches!(
            compare_spawn_inode(spawned.clone(), same_path),
            RunningImageAgreement::Match { .. }
        ));
        assert!(matches!(
            compare_spawn_inode(spawned, replacement),
            RunningImageAgreement::Mismatch { .. }
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_provenance_reports_match_replacement_and_exited_unavailable() {
        use std::os::windows::process::CommandExt;
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = temp_dir("windows-provenance");
        let executable = dir.join("child.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        let capture = subc_os::ExecutableCapture::open(&executable).unwrap();
        let mut child = ChildGuard(
            std::process::Command::new(capture.path())
                .creation_flags(0x4)
                .spawn()
                .unwrap(),
        );
        let image = std::sync::Arc::new(capture.bind(&child.0).unwrap());
        let pid = Some(child.0.id());
        let path = image.path().to_path_buf();
        let start = Some(image.start_time());
        let identity = Some(SpawnedFileIdentity {
            device: 0,
            inode: 0,
            windows_image: Some(image),
        });
        let probe = ExecutableIdentityProbe::default();
        assert!(matches!(
            probe
                .observe(pid, Some(&path), identity.clone(), start)
                .await,
            RunningImageAgreement::Match { .. }
        ));
        std::fs::rename(&path, dir.join("old.exe")).unwrap();
        std::fs::write(&path, b"replacement file object").unwrap();
        assert!(matches!(
            probe
                .observe(pid, Some(&path), identity.clone(), start)
                .await,
            RunningImageAgreement::Mismatch { .. }
        ));
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert_eq!(
            probe.observe(pid, Some(&path), identity, start).await,
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::NotRunning
            }
        );
    }
}
