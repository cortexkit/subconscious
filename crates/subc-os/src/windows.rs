//! Handle-pinned process observations and spawn-time executable identity on Windows.
#![allow(unsafe_code)]

use std::{
    fs::File,
    io,
    mem::size_of,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{
            GetExitCodeProcess, GetProcessTimes, OpenProcess, TerminateProcess,
            WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE,
        },
    },
};

use crate::retained_file_identity as identity;
use crate::{MemoryKind, Observation, Process, ResourceUsage};

/// A Windows file object identity, not a content hash. All sixteen ID bytes matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowsFileIdentity {
    pub volume_serial_number: u64,
    pub file_id: [u8; 16],
}

/// A resolved executable held against rename or deletion until the suspended spawn binds it.
#[derive(Debug)]
pub struct ExecutableCapture {
    file: File,
    path: PathBuf,
    identity: WindowsFileIdentity,
}

/// A started child whose mapped image the kernel confirmed to be the captured
/// file, retaining the exact process handle used at spawn.
#[derive(Debug)]
pub struct SpawnedImage {
    process: Process,
    path: PathBuf,
    start_time: u64,
    identity: WindowsFileIdentity,
}

impl PartialEq for SpawnedImage {
    fn eq(&self, other: &Self) -> bool {
        self.process.pid() == other.process.pid()
            && self.start_time == other.start_time
            && self.identity == other.identity
            && self.path == other.path
    }
}
impl Eq for SpawnedImage {}

/// Why the running image cannot be confirmed. Unknown identity is never agreement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageUnavailable {
    ProcessExited,
    ProcessIdentityUnconfirmed,
    SpawnPathUnreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageAgreement {
    Match(WindowsFileIdentity),
    Mismatch {
        running: WindowsFileIdentity,
        disk: WindowsFileIdentity,
    },
    Unavailable(ImageUnavailable),
}

fn open_image(path: &Path) -> io::Result<File> {
    open_image_with_sharing(path, FILE_SHARE_READ | FILE_SHARE_WRITE)
}

fn open_image_with_sharing(path: &Path, share: u32) -> io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        // Omitting FILE_SHARE_DELETE denies renaming or deleting this file
        // while it is held. Its path can still resolve to another file, so
        // the image must be confirmed after CreateProcessW.
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut attributes: FILE_ATTRIBUTE_TAG_INFO = Default::default();
    // SAFETY: file owns a live handle; the output buffer has the requested layout and size.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&mut attributes as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "executable is a reparse point",
        ));
    }
    Ok(file)
}

impl ExecutableCapture {
    /// Open the resolved spawn path before CreateProcessW. The caller must use
    /// `path()` for the suspended spawn, then bind before resuming the child.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with_sharing(path, FILE_SHARE_READ | FILE_SHARE_WRITE)
    }

    /// Pin the bytes as well as the file identity for a checksum-verified launch.
    pub fn open_immutable(path: &Path) -> io::Result<Self> {
        Self::open_with_sharing(path, FILE_SHARE_READ)
    }

    fn open_with_sharing(path: &Path, share: u32) -> io::Result<Self> {
        // Reject the supplied leaf before canonicalizing: canonicalize would hide
        // a symlink or other leaf reparse point by resolving its target.
        let supplied = open_image_with_sharing(path, share)?;
        let path = std::fs::canonicalize(path)?;
        let file = open_image_with_sharing(&path, share)?;
        if share == FILE_SHARE_READ && !file.metadata()?.is_file() {
            return Err(io::Error::other("executable is not a regular file"));
        }
        let identity = identity(&file)?;
        if identity != self::identity(&supplied)? {
            return Err(io::Error::other(
                "executable changed while resolving its path",
            ));
        }
        Ok(Self {
            file,
            path,
            identity,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the held file, not a fresh open of its path. Read or hash the bytes
    /// before binding so they come from the file object whose identity is bound.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Advisory version-resource metadata. Keep it separate from the digest:
    /// executable metadata describes the build but cannot identify its bytes.
    pub fn file_version(&self) -> Option<(String, Option<u64>)> {
        use std::{os::windows::ffi::OsStrExt as _, ptr};
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO,
        };

        let path: Vec<u16> = self.path.as_os_str().encode_wide().chain([0]).collect();
        let mut unused = 0;
        // SAFETY: path includes a NUL terminator and unused is a valid out parameter.
        let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut unused) };
        if size == 0 || size > 1024 * 1024 {
            return None;
        }
        let mut bytes = vec![0_u8; size as usize];
        // SAFETY: bytes is writable for exactly size bytes and path is NUL terminated.
        if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, bytes.as_mut_ptr().cast()) } == 0 {
            return None;
        }
        let mut data = ptr::null_mut();
        let mut length = 0;
        let root = [b'\\' as u16, 0];
        // SAFETY: bytes holds the API's version resource, root is NUL terminated,
        // and the two out parameters remain live for the call.
        if unsafe { VerQueryValueW(bytes.as_ptr().cast(), root.as_ptr(), &mut data, &mut length) }
            == 0
            || data.is_null()
            || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        // SAFETY: the successful query returns the fixed-version block within
        // bytes. Read by value so neither alignment nor an escaping borrow is needed.
        let info = unsafe { data.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
        if info.dwSignature != 0xfeef_04bd {
            return None;
        }
        let version = format!(
            "{}.{}.{}.{}",
            info.dwFileVersionMS >> 16,
            info.dwFileVersionMS & 0xffff,
            info.dwFileVersionLS >> 16,
            info.dwFileVersionLS & 0xffff
        );
        let time = (u64::from(info.dwFileDateMS) << 32) | u64::from(info.dwFileDateLS);
        let seconds = (time / 10_000_000).checked_sub(11_644_473_600);
        Some((version, seconds))
    }

    /// Bind while the child is suspended. `child` must be the handle returned by
    /// the spawn, not a process reopened by PID. Fails unless the kernel
    /// confirms that the child runs the captured file: `path()` was resolved
    /// again by the spawn and could have named another one. On failure the
    /// caller still owns the child and must end it. The file lock is released
    /// only after the child's handle and creation time have been retained.
    pub fn bind(self, child: &std::process::Child) -> io::Result<SpawnedImage> {
        self.bind_held(child)
    }

    /// Bind without releasing the capture, so the caller can compare the
    /// suspended image while the file remains locked against writes.
    pub fn bind_held(&self, child: &std::process::Child) -> io::Result<SpawnedImage> {
        let handle = child.as_raw_handle();
        // SAFETY: AsRawHandle borrows a live child process handle for this call.
        let borrowed = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(handle) };
        self.bind_owned(child.id(), borrowed.try_clone_to_owned()?)
    }

    /// Bind a Tokio child while it is suspended, retaining its spawn handle.
    #[cfg(feature = "tokio")]
    pub fn bind_tokio(self, child: &tokio::process::Child) -> io::Result<SpawnedImage> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("child already reaped"))?;
        let handle = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("child handle unavailable"))?;
        // SAFETY: raw_handle borrows the unreaped Tokio child's live process handle.
        let borrowed = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(handle) };
        self.bind_owned(pid, borrowed.try_clone_to_owned()?)
    }

    /// Bind a protected child using its original process handle before resume.
    /// Like `bind`, fails unless the child runs the captured file.
    /// This consumes the no-delete capture; the returned image holds only the
    /// process handle and identity facts, so it does not prevent replacement.
    pub fn bind_protected(self, child: &crate::windows_spawn::Child) -> io::Result<SpawnedImage> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("child already reaped"))?;
        let handle = child
            .process_handle()
            .ok_or_else(|| io::Error::other("child handle unavailable"))?;
        self.bind_owned(pid, handle.try_clone_to_owned()?)
    }

    fn bind_owned(&self, pid: u32, handle: OwnedHandle) -> io::Result<SpawnedImage> {
        if !crate::windows_image::runs_file(handle.as_handle(), &self.file)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the started program is not the captured executable",
            ));
        }
        let process = Process { pid, handle };
        let start_time = observe(&process)
            .ok_or_else(|| io::Error::other("spawned process identity unavailable"))?
            .start_time;
        Ok(SpawnedImage {
            process,
            path: self.path.clone(),
            start_time,
            identity: self.identity,
        })
    }
}

/// A daemon-made copy of a verified executable, held open for reading with
/// neither write nor delete sharing, so its bytes cannot change and it cannot
/// be renamed while it is held. Launching the copy instead of the original
/// means the process image comes from a file object nobody else ever had open
/// for writing, rather than from a cached image section another program could
/// have prepared. The launch still names the copy by path, so
/// `is_image_of` must confirm the started process.
#[derive(Debug)]
pub struct PrivateExecutableCopy {
    file: File,
    path: PathBuf,
    // The copy's folder and each of its ancestors up to the caller's anchor,
    // opened without delete sharing, so none of them can be renamed or
    // removed while the copy is held. This does not fix what the drive letter
    // in the path means.
    _folders: Vec<File>,
}

impl ExecutableCapture {
    /// `open_immutable` for a file the daemon will copy and launch. Also
    /// refuses a file that is not on a fixed local volume (a network share or
    /// other remote file system may serve different bytes to different
    /// reads) and a path with a reparse point (symbolic link, junction or
    /// mount point) among its folders, before or after resolution.
    pub fn open_local_immutable(path: &Path) -> io::Result<Self> {
        refuse_reparse_ancestors(path)?;
        let capture = Self::open_immutable(path)?;
        refuse_reparse_ancestors(&capture.path)?;
        require_fixed_volume(&capture.path)?;
        Ok(capture)
    }

    /// Copy at most `limit` bytes of the held file into a new file in a new
    /// owner-only subfolder of `parent`, which must already be a private
    /// folder on a fixed local drive. A source longer than `limit` fails with
    /// `ErrorKind::FileTooLarge` and leaves nothing behind.
    ///
    /// No other handle to the copy can exist while it is written: the writer
    /// shares nothing. Before the writer closes, the copy's DACL is sealed so
    /// that the same user may only read, run and delete it, never write it,
    /// and the new folder's DACL is sealed so nothing can be added beside the
    /// copy (it is the app's DLL folder). The copy is then reopened for
    /// reading with read-only sharing and checked to be the same file.
    ///
    /// The returned copy also holds every folder from the copy's own up to
    /// and including `hold_up_to` (an ancestor of `parent`) without delete
    /// sharing, so none of them can be renamed while the copy is held.
    pub fn copy_private(
        &self,
        parent: &Path,
        hold_up_to: &Path,
        limit: u64,
    ) -> io::Result<PrivateExecutableCopy> {
        use std::io::{Read as _, Seek as _, Write as _};
        if !parent.starts_with(hold_up_to) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the held ancestor does not contain the copies folder",
            ));
        }
        require_fixed_volume(parent)?;
        crate::windows_acl::verify_private_dir(parent)?;
        let folder = parent.join(unique_folder_name());
        crate::windows_acl::create_private_directory_exclusive(&folder)?;
        let name = self
            .path
            .file_name()
            .ok_or_else(|| io::Error::other("executable path has no file name"))?;
        let path = folder.join(name);
        let copied = (|| {
            let mut folders = vec![open_folder_pinned(&folder, true)?];
            for ancestor in parent.ancestors() {
                folders.push(open_folder_pinned(ancestor, false)?);
                if ancestor == hold_up_to {
                    break;
                }
            }
            let mut writer = create_exclusive(&path)?;
            let mut source = &self.file;
            source.rewind()?;
            let mut remaining = limit.saturating_add(1);
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let want = buffer
                    .len()
                    .min(usize::try_from(remaining).unwrap_or(usize::MAX));
                let read = match source.read(&mut buffer[..want]) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                remaining -= read as u64;
                if remaining == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        "executable is larger than the launch limit",
                    ));
                }
                writer.write_all(&buffer[..read])?;
            }
            writer.flush()?;
            let written = identity(&writer)?;
            crate::windows_acl::seal_handle_dacl(
                writer.as_raw_handle(),
                crate::windows_acl::SEALED_FILE_ACCESS,
            )?;
            crate::windows_acl::seal_handle_dacl(
                folders[0].as_raw_handle(),
                crate::windows_acl::SEALED_FOLDER_ACCESS,
            )?;
            drop(writer);
            let file = open_image_with_sharing(&path, FILE_SHARE_READ)?;
            if identity(&file)? != written {
                return Err(io::Error::other("the executable copy was replaced"));
            }
            Ok(PrivateExecutableCopy {
                file,
                path: path.clone(),
                _folders: folders,
            })
        })();
        if copied.is_err() {
            let _ = std::fs::remove_dir_all(&folder);
        }
        copied
    }
}

impl PrivateExecutableCopy {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the held copy, not a fresh open of its path.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// The folder created for this copy; launch the copy with it as the
    /// working folder so nothing else sits beside the image.
    pub fn folder(&self) -> &Path {
        self.path
            .parent()
            .expect("a copy always lives in its own folder")
    }

    /// Whether `child` runs this held copy. The kernel compares the held file
    /// with the image it mapped for the process; the reported image path is
    /// not used, because opening it again can reach another file. Another
    /// program is `false`, and so is a copy of the same bytes in another file.
    /// If the kernel does not answer, that is an error. Only `Ok(true)` is a
    /// confirmed match.
    pub fn is_image_of(&self, child: &crate::windows_spawn::Child) -> io::Result<bool> {
        let process = child
            .process_handle()
            .ok_or_else(|| io::Error::other("child already reaped"))?;
        crate::windows_image::runs_file(process, &self.file)
    }
}

/// Remove copy folders under `parent` created at least `older_than` ago. A
/// folder whose copy is still running cannot be removed and is kept for
/// later; the age keeps a launch in progress (in this or another daemon)
/// from losing its copy.
pub fn remove_stale_private_copies(parent: &Path, older_than: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry.metadata().is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata
                    .created()
                    .ok()
                    .and_then(|created| created.elapsed().ok())
                    .is_some_and(|age| age >= older_than)
        });
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn unique_folder_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Create `path` as a new owner-only file, open for writing (and for sealing
/// its DACL) with no sharing, so no other handle to it can exist while the
/// bytes are written.
fn create_exclusive(path: &Path) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        WRITE_DAC,
    };
    let name = crate::windows_acl::wide(path)?;
    crate::windows_acl::with_security(false, |attributes| {
        // SAFETY: name is terminated and attributes reference live security
        // storage. CREATE_NEW never opens an existing file or reparse point.
        let raw = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | WRITE_DAC,
                0,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned a new owned handle; File takes ownership.
        Ok(unsafe { File::from_raw_handle(raw) })
    })
}

/// Open a folder for listing without delete sharing, which denies renaming
/// or removing it while the handle is open. `rewrite_dacl` adds `WRITE_DAC`
/// so the caller can seal the folder through this handle.
fn open_folder_pinned(path: &Path, rewrite_dacl: bool) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_READ, WRITE_DAC,
    };
    let access = if rewrite_dacl {
        FILE_GENERIC_READ | WRITE_DAC
    } else {
        FILE_GENERIC_READ
    };
    let folder = std::fs::OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if attributes(&folder)? & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "folder is a reparse point",
        ));
    }
    Ok(folder)
}

fn attributes(file: &File) -> io::Result<u32> {
    let mut attributes: FILE_ATTRIBUTE_TAG_INFO = Default::default();
    // SAFETY: file owns a live handle; the output buffer has the requested layout and size.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&mut attributes as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(attributes.FileAttributes)
}

/// Refuse a path whose folders include a reparse point. The volume root is
/// not checked: it is where the path starts, not a redirection inside it.
fn refuse_reparse_ancestors(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    for folder in path.ancestors().skip(1) {
        if folder.as_os_str().is_empty() || folder.parent().is_none() {
            continue;
        }
        let handle = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(folder)?;
        if attributes(&handle)? & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a reparse point", folder.display()),
            ));
        }
    }
    Ok(())
}

/// Refuse anything but a drive-letter path on a fixed local disk.
fn require_fixed_volume(path: &Path) -> io::Result<()> {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_FIXED: u32 = 3;
    let letter = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "executable is not on a local drive",
                ))
            }
        },
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "executable path has no drive",
            ))
        }
    };
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: root is a NUL-terminated drive root.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "executable is not on a fixed local drive",
        ));
    }
    Ok(())
}

impl SpawnedImage {
    pub fn process(&self) -> &Process {
        &self.process
    }
    pub fn start_time(&self) -> u64 {
        self.start_time
    }
    pub fn identity(&self) -> WindowsFileIdentity {
        self.identity
    }
    /// The path the child was started from. The file it names now need not be
    /// the one the child runs.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether this process runs the file behind `held`, from the kernel's
    /// record of the mapped image. Unlike comparing `identity()`, this does
    /// not depend on file IDs, which the file system supplies. Only
    /// `Ok(true)` is a confirmed match; an unanswered query is an error.
    pub fn runs_file(&self, held: &File) -> io::Result<bool> {
        crate::windows_image::runs_file(self.process.handle.as_handle(), held)
    }

    /// Compare the running image with the file now at the spawn path, for
    /// reporting a program replaced on disk. The running side was confirmed
    /// when the child was bound; the disk side is a fresh lookup of the path
    /// and says nothing about what runs.
    pub fn agreement(&self, expected_start_time: u64) -> ImageAgreement {
        if expected_start_time != self.start_time {
            return ImageAgreement::Unavailable(ImageUnavailable::ProcessIdentityUnconfirmed);
        }
        if !matches!(observe(&self.process), Some(observed) if observed.start_time == self.start_time)
        {
            return self.unavailable_process();
        }
        let disk = match open_image(&self.path).and_then(|file| identity(&file)) {
            Ok(identity) => identity,
            Err(_) => return ImageAgreement::Unavailable(ImageUnavailable::SpawnPathUnreadable),
        };
        // Check again on the pinned process handle: IDs may be reused after exit,
        // so a disk observation made as the child exited must not be compared.
        if !matches!(observe(&self.process), Some(observed) if observed.start_time == self.start_time)
        {
            return self.unavailable_process();
        }
        if disk == self.identity {
            ImageAgreement::Match(self.identity)
        } else {
            ImageAgreement::Mismatch {
                running: self.identity,
                disk,
            }
        }
    }

    fn unavailable_process(&self) -> ImageAgreement {
        ImageAgreement::Unavailable(if matches!(wait(&self.process, Duration::ZERO), Ok(true)) {
            ImageUnavailable::ProcessExited
        } else {
            ImageUnavailable::ProcessIdentityUnconfirmed
        })
    }
}

pub(crate) fn open(pid: u32) -> io::Result<Option<OwnedHandle>> {
    // SAFETY: OpenProcess takes a numeric pid and returns an owned handle or null.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(error);
    }
    // SAFETY: successful OpenProcess transfers ownership of this handle.
    Ok(Some(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

fn times(handle: HANDLE) -> Option<(u64, u64, u64)> {
    let (mut creation, mut exit, mut kernel, mut user): (FILETIME, FILETIME, FILETIME, FILETIME) =
        Default::default();
    // SAFETY: the caller holds a live process handle; all output buffers are valid FILETIMEs.
    if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    Some((ticks(creation), ticks(kernel), ticks(user)))
}

/// The creation time of the process behind a live handle, in the units
/// `observe` reports as `start_time`.
pub(crate) fn creation_time(handle: HANDLE) -> Option<u64> {
    times(handle).map(|(creation, _, _)| creation)
}

pub(crate) fn cumulative_cpu_ms(process: &Process) -> Option<u64> {
    let (_, kernel, user) = times(process.handle.as_raw_handle())?;
    Some(kernel.saturating_add(user) / 10_000)
}

impl std::os::windows::io::AsRawHandle for Process {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        self.handle.as_raw_handle()
    }
}

/// Whether the process with this pid has ended or is ending. A process that this
/// account may not look at counts as running.
pub(crate) fn has_ended(pid: u32) -> bool {
    // SAFETY: OpenProcess accepts a numeric pid and returns an owned handle.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        // The error for a pid that no process has.
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: successful OpenProcess transfers ownership of this handle.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut code = 0;
    // SAFETY: the handle is live and `code` is a valid output pointer.
    let known = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } != 0;
    // The exit code is there as soon as the process begins to end, the signal
    // only at the end. The signal also covers a program that ended with 259.
    // SAFETY: the owned process handle stays live throughout the call.
    known && code != STILL_ACTIVE as u32
        || unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_OBJECT_0
}

#[test]
fn an_ended_process_is_told_from_a_running_one() {
    let mut child = std::process::Command::new("ping")
        .args(["-n", "600", "127.0.0.1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(!has_ended(child.id()));
    child.kill().unwrap();
    child.wait().unwrap();
    // `child` still holds its handle, so the pid belongs to nobody else.
    assert!(has_ended(child.id()));
    assert!(!has_ended(std::process::id()));
}

pub(crate) fn parent_pid(pid: u32) -> Option<u32> {
    // Query-only handles also work for ancestors we may not terminate. Holding
    // the child handle prevents its pid from being reused during the snapshot.
    let query = |pid| {
        // SAFETY: OpenProcess accepts a numeric pid and returns an owned handle.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            None
        } else {
            // SAFETY: successful OpenProcess transfers ownership of this handle.
            Some(unsafe { OwnedHandle::from_raw_handle(raw) })
        }
    };
    let child = query(pid)?;
    let child_time = times(child.as_raw_handle())?.0;
    // SAFETY: no pointers are passed; a successful snapshot is an owned handle.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the successful snapshot transfers ownership of this handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: PROCESSENTRY32W is a C output structure with valid zero values.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: the snapshot is live and entry has the required size and alignment.
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32ProcessID == pid {
            let parent = query(entry.th32ParentProcessID)?;
            let parent_time = times(parent.as_raw_handle())?.0;
            return older_parent(entry.th32ParentProcessID, parent_time, child_time);
        }
        // SAFETY: the snapshot and the initialized entry remain valid.
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    None
}

fn older_parent(parent: u32, parent_time: u64, child_time: u64) -> Option<u32> {
    (parent_time <= child_time).then_some(parent)
}

#[test]
fn a_parent_created_after_its_child_is_a_reused_pid() {
    assert_eq!(older_parent(42, 101, 100), None);
    assert_eq!(older_parent(42, 100, 100), Some(42));
    assert_eq!(older_parent(42, 99, 100), Some(42));
}

pub(crate) fn wait(process: &Process, timeout: Duration) -> io::Result<bool> {
    let millis = u32::try_from(timeout.as_millis())
        .unwrap_or(u32::MAX - 1)
        .min(u32::MAX - 1);
    // SAFETY: the owned process handle stays live throughout the wait.
    let result = match unsafe { WaitForSingleObject(process.handle.as_raw_handle(), millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    };
    #[cfg(test)]
    if !timeout.is_zero() && matches!(result, Ok(true)) {
        // TerminateProcess can finish before a test's next observation. Record
        // the actual bounded wait too, so removing it cannot pass by scheduling luck.
        COMPLETED_BOUNDED_WAITS.with(|count| count.set(count.get() + 1));
    }
    result
}

#[cfg(test)]
thread_local! {
    static COMPLETED_BOUNDED_WAITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn completed_bounded_waits() -> u64 {
    COMPLETED_BOUNDED_WAITS.with(|count| count.get())
}

pub(crate) fn observe(process: &Process) -> Option<Observation> {
    if wait(process, Duration::ZERO).ok()? {
        return None;
    }
    let start_time = times(process.handle.as_raw_handle())?.0;
    if wait(process, Duration::ZERO).ok()? {
        return None;
    }
    Some(Observation {
        start_time,
        executable: None,
    })
}

pub(crate) fn force_stop(process: &Process, expected: u64, timeout: Duration) -> io::Result<bool> {
    let Some(observed) = observe(process) else {
        return if wait(process, Duration::ZERO)? {
            Ok(true)
        } else {
            Err(io::Error::other("process identity unavailable"))
        };
    };
    if observed.start_time != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process creation time does not match",
        ));
    }
    // SAFETY: the checked process is the same owned handle, never reopened by PID.
    if unsafe { TerminateProcess(process.handle.as_raw_handle(), 1) } == 0 {
        let error = io::Error::last_os_error();
        if !wait(process, Duration::ZERO)? {
            return Err(error);
        }
    }
    wait(process, timeout)
}

pub(crate) fn terminate_with_exit_code(process: &Process, exit_code: u32) -> io::Result<bool> {
    if wait(process, Duration::ZERO)? {
        return Ok(false);
    }
    // SAFETY: the retained process handle remains owned throughout this call.
    if unsafe { TerminateProcess(process.handle.as_raw_handle(), exit_code) } == 0 {
        let error = io::Error::last_os_error();
        if wait(process, Duration::ZERO)? {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(true)
}

pub(crate) fn resource_usage(process: &Process) -> Option<ResourceUsage> {
    observe(process)?;
    let mut counters: PROCESS_MEMORY_COUNTERS = Default::default();
    // SAFETY: the process handle is live and the output buffer has the requested layout and size.
    if unsafe {
        GetProcessMemoryInfo(
            process.handle.as_raw_handle(),
            &mut counters,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    } == 0
    {
        return None;
    }
    let (_, kernel, user) = times(process.handle.as_raw_handle())?;
    observe(process)?;
    let duration = |ticks: u64| {
        Duration::from_secs(ticks / 10_000_000) + Duration::from_nanos((ticks % 10_000_000) * 100)
    };
    Some(ResourceUsage {
        memory_bytes: counters.WorkingSetSize as u64,
        memory_kind: MemoryKind::WindowsWorkingSet,
        swap_bytes: None,
        cpu_user: duration(user),
        cpu_system: duration(kernel),
    })
}

mod process_snapshot;
pub(crate) use process_snapshot::process_entries;
