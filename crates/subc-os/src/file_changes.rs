//! Whether a file's change time will tell about every later write to it.

use std::fs::File;

/// Whether each write to `file` from now on will show in its change time (the
/// `ctime` that a program can't set). Only then may somebody keep a result that
/// was computed from the contents and use it while the change time stays the
/// same. Ask this first, and read the contents after it.
///
/// Two things can hide a write. A file system may not keep a change time of its
/// own, such as one on another computer. And on Linux, a program that mapped the
/// file into its memory for writing changes the change time only with its first
/// write to a page. If it did that write earlier, it can change the bytes again
/// and again and nobody sees it. So this is false while any program has the file
/// open or mapped for writing. One that maps it later has to write a first time
/// again, and that shows.
///
/// The check is needed for a running program, too. Linux mostly refuses writes
/// to its file, but versions 6.11 and 6.12 allow them.
///
/// False also means "can't tell", for example for a file of another user.
#[cfg(target_os = "linux")]
pub fn later_writes_change_ctime(file: &File) -> bool {
    linux::keeps_ctime(file) && linux::without_writers(file, || ()).is_some()
}

/// See the Linux version. macOS and Windows have no way to ask for programs
/// that map the file for writing, so this only looks at the file system there.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn later_writes_change_ctime(file: &File) -> bool {
    use std::os::fd::AsRawFd;

    let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the descriptor is open and `info` is a writable buffer of the
    // size that this call fills in.
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: the call succeeded, and zeroed bytes are valid for this structure.
    let info = unsafe { info.assume_init() };
    let name: Vec<u8> = info
        .f_fstypename
        .iter()
        .map(|byte| *byte as u8)
        .take_while(|byte| *byte != 0)
        .collect();
    info.f_flags & libc::MNT_LOCAL as u32 != 0 && (name == b"apfs" || name == b"hfs")
}

/// See the Linux version and the note for macOS. On Windows a program can also
/// set the change time, so nothing that decides about a start may rely on this.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn later_writes_change_ctime(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileRemoteProtocolInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
        FILE_REMOTE_PROTOCOL_INFO,
    };

    let mut remote = FILE_REMOTE_PROTOCOL_INFO::default();
    // SAFETY: the handle is open and the buffer has the size passed with it.
    // The call succeeds only for a file on another computer.
    let is_remote = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileRemoteProtocolInfo,
            (&mut remote as *mut FILE_REMOTE_PROTOCOL_INFO).cast(),
            std::mem::size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32,
        )
    } != 0;
    let mut name = [0u16; 16];
    // SAFETY: the handle is open, the name buffer has the length passed with
    // it, and every other result is left out with a null pointer.
    let named = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    } != 0;
    let length = name.iter().position(|unit| *unit == 0).unwrap_or(0);
    let name = String::from_utf16_lossy(&name[..length]);
    !is_remote && named && (name == "NTFS" || name == "ReFS")
}

/// See the Linux version. Nothing is known about other systems.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn later_writes_change_ctime(_: &File) -> bool {
    false
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod linux {
    use std::{fs::File, os::fd::AsRawFd};

    /// The same number on every processor that Rust's Linux targets have,
    /// `F_SETSIG` in `fcntl.h`. The libc crate doesn't have it.
    const F_SETSIG: libc::c_int = 10;

    /// The local file systems whose first write to a mapped page changes the
    /// change time at once: ext2 to ext4, XFS, Btrfs and F2FS. Others (NFS, SMB,
    /// FUSE, overlay, ZFS) aren't known to, so they don't count. Neither does
    /// tmpfs: there a program that reads a mapped page first can write to it
    /// afterwards, and no write shows.
    pub(super) fn keeps_ctime(file: &File) -> bool {
        let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: the descriptor is open and `info` is a writable buffer of
        // the size that this call fills in.
        if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: the call succeeded, and zeroed bytes are valid here.
        let info = unsafe { info.assume_init() };
        // The type of the field differs between systems. The numbers have 32 bits.
        matches!(
            info.f_type as u32,
            0xEF53 | 0x5846_5342 | 0x9123_683E | 0xF2F5_2010
        )
    }

    /// Run `work` while a read lease on `file` is held, and give the lease back.
    /// Linux grants one only if nobody has the file open or mapped for writing,
    /// and only to the owner of the file. `None` if it was refused, or if it
    /// couldn't be given back.
    ///
    /// While the lease is held, another program that opens the file for writing
    /// waits, and this process gets a signal. That is SIGIO if nothing else is
    /// chosen, which would end the process. SIGURG is ignored unless somebody
    /// asks for it, so it's chosen before the lease is taken.
    pub(super) fn without_writers<T>(file: &File, work: impl FnOnce() -> T) -> Option<T> {
        let descriptor = file.as_raw_fd();
        // SAFETY: these calls take an open descriptor and whole numbers.
        unsafe {
            if libc::fcntl(descriptor, F_SETSIG, libc::SIGURG) == -1
                || libc::fcntl(descriptor, libc::F_SETLEASE, libc::F_RDLCK) == -1
            {
                return None;
            }
        }
        let result = work();
        // SAFETY: as above.
        let released = unsafe { libc::fcntl(descriptor, libc::F_SETLEASE, libc::F_UNLCK) } != -1;
        released.then_some(result)
    }

    /// Whether another program waits for the lease on `file` to end.
    #[cfg(test)]
    pub(super) fn is_asked_for(file: &File) -> bool {
        // SAFETY: as above.
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLEASE) == libc::F_UNLCK }
    }
}

/// A program's file mapped into this process for writing, for tests. Unlike a
/// write to an open file, a write here isn't always seen in the file's times.
#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
pub struct MappedForWriting {
    start: *mut u8,
    length: usize,
}

#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
#[allow(unsafe_code)]
impl MappedForWriting {
    pub fn new(path: &std::path::Path) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;

        let file = File::options().read(true).write(true).open(path)?;
        let length = file.metadata()?.len() as usize;
        // SAFETY: a new shared mapping of an open file, at a place that the
        // system chooses. The mapping keeps the file after it is closed here.
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            start: start.cast(),
            length,
        })
    }

    pub fn last(&self) -> u8 {
        // SAFETY: the last byte of a mapping that lives as long as `self`.
        unsafe { self.start.add(self.length - 1).read_volatile() }
    }

    pub fn set_last(&mut self, byte: u8) {
        // SAFETY: as above, and nothing in this process has a reference to it.
        unsafe { self.start.add(self.length - 1).write_volatile(byte) }
    }
}

#[cfg(all(target_os = "linux", any(test, feature = "test-support")))]
#[allow(unsafe_code)]
impl Drop for MappedForWriting {
    fn drop(&mut self) {
        // SAFETY: this is the mapping made in `new`, which ends only here.
        unsafe { libc::munmap(self.start.cast(), self.length) };
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use std::{
        fs::OpenOptions,
        time::{Duration, Instant},
    };

    /// Another test may be starting a program at the same time. Between fork and
    /// exec, that child still holds every file this process had open, so a writer
    /// that was closed here can count as open a little longer.
    fn wait_until_nobody_writes(file: &File) {
        let end = Instant::now() + Duration::from_secs(20);
        while !later_writes_change_ctime(file) {
            assert!(Instant::now() < end, "somebody still has it open");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The test program has no handler for either signal. If the lease chose the
    /// usual one, this whole test program would end here.
    #[test]
    fn a_writer_that_comes_while_the_lease_is_held_does_not_end_this_process() {
        let folder = ScratchDir::new("lease-writer");
        let path = folder.join("program");
        std::fs::write(&path, b"content").unwrap();
        let file = File::open(&path).unwrap();
        let mut writer = linux::without_writers(&file, || {
            let mut command = std::process::Command::new("/bin/sh");
            command.args(["-c", "printf more >> \"$0\""]).arg(&path);
            let writer = command.spawn().unwrap();
            let end = Instant::now() + Duration::from_secs(20);
            while !linux::is_asked_for(&file) {
                assert!(Instant::now() < end, "nobody asked for the lease");
                std::thread::sleep(Duration::from_millis(5));
            }
            // The signal was sent before the kernel says that somebody waits.
            std::thread::sleep(Duration::from_millis(50));
            writer
        })
        .expect("a lease on a file of our own");
        assert!(writer.wait().unwrap().success());
        assert_eq!(std::fs::read(&path).unwrap(), b"contentmore");
    }

    #[test]
    fn an_open_writer_is_noticed_and_a_closed_one_is_not() {
        let folder = ScratchDir::new("lease-open-writer");
        let path = folder.join("program");
        std::fs::write(&path, b"content").unwrap();
        let file = File::open(&path).unwrap();
        wait_until_nobody_writes(&file);
        let writer = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(!later_writes_change_ctime(&file));
        drop(writer);
        wait_until_nobody_writes(&file);
    }

    #[test]
    fn a_file_system_without_a_change_time_of_its_own_does_not_count() {
        let file = File::open("/proc/self/status").unwrap();
        assert!(!linux::keeps_ctime(&file));
    }

    /// Why the lease is needed: after its first write, a program that mapped
    /// the file changes it without changing any of its times.
    #[test]
    fn a_mapped_writer_hides_its_later_writes_and_is_noticed() {
        use std::os::unix::fs::MetadataExt;

        let folder = ScratchDir::new("mapped-writer");
        let path = folder.join("program");
        std::fs::write(&path, b"approved").unwrap();
        let file = File::open(&path).unwrap();
        let times = || {
            let now = file.metadata().unwrap();
            (now.mtime(), now.mtime_nsec(), now.ctime(), now.ctime_nsec())
        };
        // Each write below comes later than one tick of the clock.
        let pause = || std::thread::sleep(Duration::from_millis(50));
        // When the system saves the file between two writes, the second one
        // shows after all, and this must be tried again.
        let unseen = (0..20).any(|_| {
            let mut writer = MappedForWriting::new(&path).unwrap();
            writer.set_last(b'1');
            let before = times();
            pause();
            assert!(!later_writes_change_ctime(&file));
            writer.set_last(b'2');
            std::fs::read(&path).unwrap() == b"approve2" && times() == before
        });
        assert!(unseen, "each write showed, so the lease isn't needed");
        wait_until_nobody_writes(&file);

        // A later writer's first write shows, also if it reads there first.
        for reads_first in [false, true] {
            let before = times();
            pause();
            let mut writer = MappedForWriting::new(&path).unwrap();
            if reads_first {
                writer.last();
            }
            writer.set_last(b'?');
            assert_ne!(times(), before, "reads first: {reads_first}");
        }
    }

    #[test]
    fn a_file_in_memory_does_not_count() {
        let path = format!("/dev/shm/ck-file-changes-{}", std::process::id());
        std::fs::write(&path, b"content").unwrap();
        let file = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!later_writes_change_ctime(&file));
    }
}
