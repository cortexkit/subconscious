//! The temporary folders in which an update unpacks its downloads.
//!
//! All of them lie in one folder of this process, `ck-upgrade-<pid>-<time>`,
//! which goes with the last of them. This process holds a lock in it as long as
//! it runs. An update that was cut off can't delete its folder, so the next one
//! does: the system has released the lock then, however the process ended and
//! whoever has its number now.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{components, file_modes};

const PREFIX: &str = "ck-upgrade-";
const LOCK: &str = "lock";

struct Run {
    folder: PathBuf,
    /// None where the file system has no locks.
    lock: Option<File>,
    open: BTreeSet<PathBuf>,
    next: u64,
}

static RUN: Mutex<Option<Run>> = Mutex::new(None);

fn run() -> MutexGuard<'static, Option<Run>> {
    RUN.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Where downloads are kept and unpacked. An update of every part needs about
/// two gigabytes there. Many Linux systems have `/tmp` in memory, where half of
/// the memory is all there is, and `/var/tmp` on the disk. A folder that the
/// person has named stays.
pub(super) fn temporary_folder() -> PathBuf {
    let temp = std::env::temp_dir();
    #[cfg(target_os = "linux")]
    if std::env::var_os("TMPDIR").is_none_or(|named| named.is_empty()) {
        return on_disk(temp, Path::new("/var/tmp"), in_memory);
    }
    temp
}

pub(super) fn download_lanes(sizes: impl Iterator<Item = u64>) -> usize {
    #[cfg(all(test, unix))]
    if let Some(free) = TEST_FREE.get() {
        return download_lanes_for(sizes, Some(free));
    }
    let temp = temporary_folder();
    #[cfg(target_os = "linux")]
    if in_memory(&temp) {
        return 1;
    }
    download_lanes_for(
        sizes,
        subc_os::host::disk_space(&temp).map(|s| s.free_bytes),
    )
}

#[cfg(all(test, unix))]
thread_local! {
    static TEST_FREE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(all(test, unix))]
pub(super) fn with_download_space<T>(free: u64, run: impl FnOnce() -> T) -> T {
    struct Reset(Option<u64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FREE.set(self.0);
        }
    }
    let _reset = Reset(TEST_FREE.replace(Some(free)));
    run()
}

pub(super) fn download_lanes_for(mut sizes: impl Iterator<Item = u64>, free: Option<u64>) -> usize {
    // Reserve room for a full set of verified archives, plus three times that
    // much for the unpacked programs Setup may hold together. A 755 MB set has
    // about 2.2 GB for extraction. The list has no unpacked sizes, so this is
    // headroom for the current releases, not a bound on ZIP expansion.
    const EXTRACTION_HEADROOM: u64 = 4;
    let needed = sizes
        .try_fold(0_u64, |sum, bytes| {
            (bytes != 0).then(|| sum.checked_add(bytes)).flatten()
        })
        .and_then(|sum| sum.checked_mul(EXTRACTION_HEADROOM));
    if free
        .zip(needed)
        .is_some_and(|(free, needed)| free >= needed)
    {
        4
    } else {
        1
    }
}

#[cfg(target_os = "linux")]
fn on_disk(temp: PathBuf, disk: &Path, in_memory: impl Fn(&Path) -> bool) -> PathBuf {
    if in_memory(&temp) && disk.is_dir() && !in_memory(disk) {
        disk.to_owned()
    } else {
        temp
    }
}

#[cfg(target_os = "linux")]
fn in_memory(folder: &Path) -> bool {
    const TMPFS: rustix::fs::FsWord = 0x0102_1994;
    rustix::fs::statfs(folder).is_ok_and(|system| system.f_type == TMPFS)
}

/// A new private folder. Give it back with [`remove`].
pub(super) fn create(label: &str) -> Result<PathBuf, String> {
    let mut run = run();
    // A program that tidies the temporary folder may have taken it away.
    if run.as_ref().is_some_and(|run| !run.folder.is_dir()) {
        *run = None;
    }
    if run.is_none() {
        *run = Some(Run::start(&temporary_folder())?);
    }
    let run = run.as_mut().expect("started above");
    let folder = run.folder.join(format!("{label}-{}", run.next));
    file_modes::create_private_directory(&folder)?;
    run.next += 1;
    run.open.insert(folder.clone());
    Ok(folder)
}

/// Delete a folder of [`create`] with everything in it.
pub(super) fn remove(folder: &Path) {
    let _ = fs::remove_dir_all(folder);
    let mut run = run();
    let last = run
        .as_mut()
        .is_some_and(|run| run.open.remove(folder) && run.open.is_empty());
    if last {
        run.take().expect("checked above").end();
    }
}

/// The folders of [`create`] that belong to one of these programs.
#[cfg(all(test, unix))]
pub(super) fn open_for(labels: &[&str]) -> Vec<PathBuf> {
    let run = run();
    let folders = run.iter().flat_map(|run| &run.open);
    let of_program = |folder: &&PathBuf| {
        let name = folder.file_name().unwrap().to_str().unwrap();
        let label = name.rsplit_once('-').unwrap().0;
        labels.contains(&label)
    };
    folders.filter(of_program).cloned().collect()
}

impl Run {
    fn start(temp: &Path) -> Result<Self, String> {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| format!("clock before Unix epoch: {error}"))?
            .as_nanos();
        let folder = temp.join(format!("{PREFIX}{}-{time}", std::process::id()));
        file_modes::create_private_directory(&folder)?;
        Ok(Self {
            lock: hold(&folder),
            folder,
            open: BTreeSet::new(),
            next: 0,
        })
    }

    fn end(self) {
        // Windows deletes no folder with an open file in it.
        drop(self.lock);
        let _ = fs::remove_dir_all(self.folder);
    }
}

/// The lock file gets its name when it is locked already, so that nobody finds
/// it free while this process lives.
fn hold(folder: &Path) -> Option<File> {
    let unnamed = folder.join("lock.new");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(&unnamed).ok()?;
    file.try_lock().ok()?;
    fs::rename(&unnamed, folder.join(LOCK)).ok()?;
    Some(file)
}

/// Delete what updates that were cut off have left in the temporary folder.
/// Whatever can't be deleted stays: that is no reason to stop this update.
pub(super) fn clear_left_over() {
    let (temp, used) = (std::env::temp_dir(), temporary_folder());
    clear_left_over_in(&used, is_own);
    // An older version unpacked there.
    if temp != used {
        clear_left_over_in(&temp, is_own);
    }
}

fn clear_left_over_in(temp: &Path, is_own: impl Fn(&Path) -> bool) {
    let Ok(entries) = fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        let folder = entry.path();
        let Some(pid) = entry.file_name().to_str().and_then(maker) else {
            continue;
        };
        if is_own(&folder) && has_ended(&folder, pid) {
            if let Err(error) = fs::remove_dir_all(&folder) {
                super::presentation::log(format!(
                    "could not delete {}, which an earlier update left: {error}",
                    folder.display()
                ));
            }
        }
    }
}

/// The number of the process that made the folder `name`, or None for a name
/// that `ck` doesn't write. Before 0.25.39, an update had a folder for its
/// downloads, `ck-upgrade-files-<pid>-<time>`, and one for each program,
/// `ck-upgrade-<program>-<pid>-<time>-<count>`, at first without the count.
fn maker(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PREFIX)?;
    let number = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| text.parse::<u128>().ok()).flatten()
    };
    let start = |rest: &str| {
        let (pid, time) = rest.split_once('-')?;
        number(time)?;
        u32::try_from(number(pid)?).ok()
    };
    if let Some(pid) = start(rest) {
        return Some(pid);
    }
    if let Some(rest) = rest.strip_prefix("files-") {
        return start(rest);
    }
    components::upgrade_labels().into_iter().find_map(|label| {
        let rest = rest.strip_prefix(label)?.strip_prefix('-')?;
        start(rest).or_else(|| {
            let (rest, count) = rest.rsplit_once('-')?;
            number(count)?;
            start(rest)
        })
    })
}

/// Whether this user owns the folder and nobody else can write to it.
#[cfg(unix)]
fn is_own(folder: &Path) -> bool {
    is_private_to(folder, subc_os::effective_uid())
}

#[cfg(unix)]
fn is_private_to(folder: &Path, user: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    fs::symlink_metadata(folder)
        .is_ok_and(|info| info.is_dir() && info.uid() == user && info.mode() & 0o7777 == 0o700)
}

#[cfg(windows)]
fn is_own(folder: &Path) -> bool {
    fs::symlink_metadata(folder)
        .is_ok_and(|info| info.is_dir() && !super::install_journal::is_reparse_point(&info))
        && subc_os::windows_acl::verify_private_dir(folder).is_ok()
}

fn has_ended(folder: &Path, pid: u32) -> bool {
    match subc_os::open_regular_nofollow(&folder.join(LOCK)) {
        // Closing the file again releases it before the folder goes.
        Ok(lock) => lock.try_lock().is_ok(),
        // An older version made it, or the process is about to lock it.
        Err(subc_os::OpenRegularError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            nobody_has(pid)
        }
        Err(_) => false,
    }
}

/// Whether no process has this number. Not knowing it isn't enough.
fn nobody_has(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use subc_os::process_identity::{liveness, Liveness};
        liveness(pid, None) == Liveness::Dead
    }
    #[cfg(windows)]
    {
        matches!(subc_os::listed_start_time(pid), Ok(None))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn parallel_downloads_reserve_room_for_extraction_and_need_known_sizes() {
        let sizes = [37, 63];
        assert_eq!(download_lanes_for(sizes.into_iter(), Some(400)), 4);
        assert_eq!(download_lanes_for(sizes.into_iter(), Some(399)), 1);
        assert_eq!(download_lanes_for(sizes.into_iter(), None), 1);
        assert_eq!(download_lanes_for([0, 63].into_iter(), Some(400)), 1);
        assert_eq!(
            download_lanes_for([u64::MAX, 1].into_iter(), Some(u64::MAX)),
            1
        );
    }

    fn folder(at: &Path, name: &str) -> PathBuf {
        let folder = at.join(name);
        file_modes::create_private_directory(&folder).unwrap();
        fs::write(folder.join("ck-aft"), "a program").unwrap();
        folder
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn downloads_go_to_the_disk_when_the_temporary_folder_is_in_memory() {
        let disk = ScratchDir::new("var-tmp");
        let temp = PathBuf::from("/tmp");
        let chosen = |disk: &Path, in_memory: &[&Path]| {
            on_disk(temp.clone(), disk, |folder| in_memory.contains(&folder))
        };
        assert_eq!(chosen(disk.path(), &[&temp]), disk.path());
        assert_eq!(chosen(disk.path(), &[]), temp);
        assert_eq!(chosen(disk.path(), &[&temp, disk.path()]), temp);
        assert_eq!(chosen(&disk.join("missing"), &[&temp]), temp);
        assert!(in_memory(Path::new("/dev/shm")));
        assert!(!in_memory(Path::new("/proc")));
    }

    /// The number of a process that has ended.
    fn ended() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        child.id()
    }

    #[test]
    fn folders_of_a_dead_process_go_and_everything_else_stays() {
        let temp = ScratchDir::new("upgrade-left-over");
        let dead = ended();
        let alive = std::process::id();

        // A free lock counts, also if another process has the number by now.
        let unlocked = folder(temp.path(), &format!("ck-upgrade-{alive}-17"));
        drop(hold(&unlocked).unwrap());
        let gone = [
            unlocked,
            folder(temp.path(), &format!("ck-upgrade-{dead}-17")),
            folder(temp.path(), &format!("ck-upgrade-files-{dead}-17")),
            folder(temp.path(), &format!("ck-upgrade-ck-aft-{dead}-17-3")),
            folder(temp.path(), &format!("ck-upgrade-ck-subc-mcp-{dead}-17")),
        ];

        let running = Run::start(temp.path()).unwrap();
        // The lock counts more than the number, which another computer or
        // container can use the same folder with.
        let locked = folder(temp.path(), &format!("ck-upgrade-{dead}-18"));
        let _lock = hold(&locked).unwrap();
        let open = folder(temp.path(), &format!("ck-upgrade-{dead}-19"));
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        let elsewhere = folder(temp.path(), "elsewhere");
        let link = temp.join(format!("ck-upgrade-{dead}-20"));
        symlink(&elsewhere, &link).unwrap();
        let file = temp.join(format!("ck-upgrade-{dead}-21"));
        fs::write(&file, "no folder").unwrap();
        let mut stays = vec![running.folder.clone(), locked, open, elsewhere, link, file];
        for name in [
            format!("ck-upgrade-files-{alive}-17"),
            format!("ck-upgrade-mine-{dead}-17"),
            format!("ck-upgrade-ck-aft-{dead}"),
            format!("ck-upgrade-{dead}-17-old"),
            format!("ck-upgrade-{dead}-+17"),
            format!("ck-upgrade-ck-aft-{dead}-17-3-4"),
            format!("ck-setup-ck-aft-{dead}-17-3"),
            "ck-upgrade-".into(),
        ] {
            stays.push(folder(temp.path(), &name));
        }

        // To another user, every one of these folders is a stranger's.
        let user = subc_os::effective_uid();
        clear_left_over_in(temp.path(), |path| is_private_to(path, user + 1));
        assert!(gone.iter().all(|path| path.exists()));

        clear_left_over_in(temp.path(), is_own);
        for path in gone {
            assert!(!path.exists(), "{}", path.display());
        }
        for path in stays {
            assert!(fs::symlink_metadata(&path).is_ok(), "{}", path.display());
        }
        assert!(temp.join("elsewhere/ck-aft").exists());
        running.end();
    }

    #[test]
    fn a_folder_that_cant_be_deleted_is_no_failure() {
        let temp = ScratchDir::new("upgrade-left-over-stuck");
        let stuck = folder(temp.path(), &format!("ck-upgrade-{}-17", ended()));
        let inner = folder(&stuck, "ck-aft-0");
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o000)).unwrap();
        clear_left_over_in(temp.path(), is_own);
        if inner.exists() {
            fs::set_permissions(&inner, fs::Permissions::from_mode(0o700)).unwrap();
        }
        clear_left_over_in(&temp.join("missing"), is_own);
    }

    #[test]
    fn the_folder_of_a_run_goes_with_its_last_workspace() {
        let temp = ScratchDir::new("upgrade-workspace");
        let run = Run::start(temp.path()).unwrap();
        let folder = run.folder.clone();
        assert!(!has_ended(&folder, ended()));
        run.end();
        assert!(!folder.exists());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
