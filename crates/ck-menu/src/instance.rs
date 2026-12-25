//! `menu.lock` is the authority for whether the menu is running. A PID left
//! behind after the lock is released is not evidence of a running menu.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub const QUIT_TIMEOUT: Duration = Duration::from_secs(10);
pub const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub struct Instance {
    listener: platform::Listener,
    _lock: HeldLock,
}

impl Instance {
    /// `None` means another instance has the lock. Keep the guard until the
    /// last GUI resources have been removed.
    pub fn acquire(path: &Path) -> io::Result<Option<Self>> {
        Self::acquire_with(path, &platform::Endpoint::default())
    }

    pub(crate) fn acquire_with(
        path: &Path,
        endpoint: &platform::Endpoint,
    ) -> io::Result<Option<Self>> {
        let Attempt::Held(mut lock) = try_take(path)? else {
            return Ok(None);
        };
        let listener = endpoint.listen()?;
        let owner = platform::owner_record()?;
        lock.file.set_len(0)?;
        lock.file.write_all(owner.as_bytes())?;
        Ok(Some(Self {
            listener,
            _lock: lock,
        }))
    }

    pub fn quit_requested(&self) -> io::Result<bool> {
        self.listener.requested()
    }

    /// Calls `wake` from another thread as soon as the menu is asked to quit.
    pub fn on_quit(&mut self, wake: impl FnOnce() + Send + 'static) -> io::Result<()> {
        self.listener.on_request(wake)
    }
}

pub(crate) struct HeldLock {
    file: File,
    path: PathBuf,
}

impl HeldLock {
    /// Unlink while the lock is still held. Contenders verify the identity of
    /// the named file rather than taking ownership of the unlinked file.
    pub(crate) fn remove(self) -> io::Result<()> {
        fs::remove_file(&self.path)
    }
}

enum Attempt {
    Held(HeldLock),
    Busy(File),
}

fn try_take(path: &Path) -> io::Result<Attempt> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("menu lock has no parent"))?;
    fs::create_dir_all(parent)?;
    loop {
        let file = open_lock(path, true)?;
        match file.try_lock() {
            Ok(()) => match open_lock(path, false) {
                Ok(named) if platform::same_file(&file, &named)? => {
                    return Ok(Attempt::Held(HeldLock {
                        file,
                        path: path.into(),
                    }));
                }
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            },
            Err(TryLockError::WouldBlock) => return Ok(Attempt::Busy(file)),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    platform::lock_options(&mut options);
    let file = options.open(path)?;
    platform::check_lock_file(&file)?;
    Ok(file)
}

pub(crate) fn request_quit(
    path: &Path,
    endpoint: &platform::Endpoint,
    timeout: Duration,
) -> io::Result<(HeldLock, bool)> {
    let deadline = Instant::now() + timeout;
    let mut was_running = false;
    let mut signalled = false;
    loop {
        let file = match try_take(path)? {
            Attempt::Held(lock) => return Ok((lock, was_running)),
            Attempt::Busy(file) => file,
        };
        was_running = true;
        if !signalled {
            signalled = endpoint.signal(file)?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the menu did not quit",
            ));
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

#[cfg(unix)]
pub(crate) mod platform {
    use super::*;
    use std::{
        io::Read,
        os::unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };
    use subc_os::{Process, Signal};

    #[derive(Default)]
    pub(crate) struct Endpoint {
        _private: (),
    }

    pub(super) struct Listener {
        requested: Arc<AtomicBool>,
        registration: signal_hook::SigId,
        waker: Option<signal_hook::SigId>,
    }

    impl Endpoint {
        pub(super) fn listen(&self) -> io::Result<Listener> {
            let requested = Arc::new(AtomicBool::new(false));
            let registration = signal_hook::flag::register(libc::SIGTERM, Arc::clone(&requested))?;
            Ok(Listener {
                requested,
                registration,
                waker: None,
            })
        }

        pub(super) fn signal(&self, file: File) -> io::Result<bool> {
            let mut record = String::new();
            if let Err(error) = file.take(128).read_to_string(&mut record) {
                if error.kind() == io::ErrorKind::InvalidData {
                    return Ok(false);
                }
                return Err(error);
            }
            let Some((pid, start, image)) = parse_owner_record(&record) else {
                return Ok(false);
            };
            let Some(process) = Process::open(pid)? else {
                return Ok(false);
            };
            // Check the start and executable before signalling. Where the Linux
            // kernel supports it, a process file descriptor also prevents PID reuse
            // from redirecting the signal after the check.
            if process
                .observe()
                .is_some_and(|seen| seen.start_time == start && seen.executable == Some(image))
            {
                process.signal(Signal::Terminate)
            } else {
                Ok(false)
            }
        }
    }

    impl Listener {
        pub(super) fn requested(&self) -> io::Result<bool> {
            Ok(self.requested.load(Ordering::Relaxed))
        }

        pub(super) fn on_request(
            &mut self,
            wake: impl FnOnce() + Send + 'static,
        ) -> io::Result<()> {
            let (mut reader, writer) = UnixStream::pair()?;
            // Registered after the flag, so the flag is set when `wake` runs.
            self.waker = Some(signal_hook::low_level::pipe::register(
                libc::SIGTERM,
                writer,
            )?);
            thread::Builder::new()
                .name("ck-menu-quit".into())
                .spawn(move || {
                    // Dropping the listener closes the other end, which is no request.
                    if reader.read_exact(&mut [0]).is_ok() {
                        wake();
                    }
                })?;
            Ok(())
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            signal_hook::low_level::unregister(self.registration);
            if let Some(waker) = self.waker {
                signal_hook::low_level::unregister(waker);
            }
        }
    }

    pub(super) fn owner_record() -> io::Result<String> {
        let pid = std::process::id();
        let observation = Process::open(pid)?.and_then(|process| process.observe());
        let (start, image) = observation
            .and_then(|seen| Some((seen.start_time, seen.executable?)))
            .ok_or_else(|| io::Error::other("could not identify the menu process"))?;
        Ok(format!("{pid} {start} {} {}\n", image.device, image.inode))
    }

    fn parse_owner_record(record: &str) -> Option<(u32, u64, subc_os::FileIdentity)> {
        let mut words = record.strip_suffix('\n')?.split_whitespace();
        let pid = words.next()?.parse::<u32>().ok()?;
        if pid == 0 || pid > i32::MAX as u32 {
            return None;
        }
        let start = words.next()?.parse().ok()?;
        let device = words.next()?.parse().ok()?;
        let inode = words.next()?.parse().ok()?;
        words
            .next()
            .is_none()
            .then_some((pid, start, subc_os::FileIdentity { device, inode }))
    }

    pub(super) fn lock_options(options: &mut OpenOptions) {
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }

    pub(super) fn check_lock_file(file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if metadata.is_file() && metadata.nlink() <= 1 {
            Ok(())
        } else {
            Err(io::Error::other(
                "menu lock must be a regular file without hard links",
            ))
        }
    }

    pub(super) fn same_file(first: &File, second: &File) -> io::Result<bool> {
        let (first, second) = (first.metadata()?, second.metadata()?);
        Ok(first.dev() == second.dev() && first.ino() == second.ino())
    }
}

#[cfg(windows)]
pub(crate) mod platform {
    use super::*;
    use std::{
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT},
        System::Threading::{
            CreateEventW, OpenEventW, ResetEvent, SetEvent, WaitForSingleObject,
            EVENT_MODIFY_STATE, INFINITE,
        },
    };

    pub(crate) struct Endpoint(Vec<u16>);

    impl Default for Endpoint {
        fn default() -> Self {
            Self::named(r"Local\CortexKitMenuQuit")
        }
    }

    pub(super) struct Listener(OwnedHandle);

    impl Endpoint {
        pub(crate) fn named(name: &str) -> Self {
            Self(name.encode_utf16().chain([0]).collect())
        }

        pub(super) fn listen(&self) -> io::Result<Listener> {
            // SAFETY: The event name is a live, NUL-terminated UTF-16 buffer.
            let handle = unsafe { CreateEventW(ptr::null(), 1, 0, self.0.as_ptr()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreateEventW returned a new owned handle.
            let event = unsafe { OwnedHandle::from_raw_handle(handle) };
            // SAFETY: The event handle remains valid throughout the call.
            if unsafe { ResetEvent(event.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Listener(event))
        }

        pub(super) fn signal(&self, _file: File) -> io::Result<bool> {
            // SAFETY: The event name is a live, NUL-terminated UTF-16 buffer.
            let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, self.0.as_ptr()) };
            if handle.is_null() {
                let error = io::Error::last_os_error();
                // The lock holder may still be starting and not have created the event.
                return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                    Ok(false)
                } else {
                    Err(error)
                };
            }
            // SAFETY: OpenEventW returned a new owned handle.
            let event = unsafe { OwnedHandle::from_raw_handle(handle) };
            // SAFETY: The event handle remains valid throughout the call.
            if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(true)
        }
    }

    impl Listener {
        pub(super) fn requested(&self) -> io::Result<bool> {
            // SAFETY: Waiting with a zero timeout polls the live event handle.
            match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                _ => Err(io::Error::last_os_error()),
            }
        }

        pub(super) fn on_request(
            &mut self,
            wake: impl FnOnce() + Send + 'static,
        ) -> io::Result<()> {
            let event = self.0.try_clone()?;
            thread::Builder::new()
                .name("ck-menu-quit".into())
                .spawn(move || {
                    // SAFETY: The thread owns the live event handle that it waits for.
                    let status = unsafe { WaitForSingleObject(event.as_raw_handle(), INFINITE) };
                    if status == WAIT_OBJECT_0 {
                        wake();
                    }
                })?;
            Ok(())
        }
    }

    pub(super) fn owner_record() -> io::Result<String> {
        Ok(format!("{}\n", std::process::id()))
    }

    pub(super) fn lock_options(options: &mut OpenOptions) {
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }

    pub(super) fn check_lock_file(file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
            Ok(())
        } else {
            Err(io::Error::other(
                "menu lock must be a regular file, not a reparse point",
            ))
        }
    }

    pub(super) fn same_file(first: &File, second: &File) -> io::Result<bool> {
        Ok(subc_os::retained_file_index(first)? == subc_os::retained_file_index(second)?)
    }
}
