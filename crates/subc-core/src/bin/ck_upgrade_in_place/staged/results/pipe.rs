use std::{
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use rustix::fs::{fcntl_getfl, fcntl_setfl, fstat, FileType, OFlags};
use tokio::{
    io::unix::AsyncFd,
    time::{self, Instant},
};

use super::MAX_LINE_BYTES;

pub(in super::super) struct Pipe(AsyncFd<OwnedFd>);

impl AsFd for Pipe {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.get_ref().as_fd()
    }
}

impl Pipe {
    pub(in super::super) fn new(fd: BorrowedFd<'_>) -> io::Result<Self> {
        Self::open(fd, OFlags::WRONLY)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in super::super) fn input(fd: BorrowedFd<'_>) -> io::Result<Self> {
        Self::open(fd, OFlags::RDONLY)
    }

    fn open(fd: BorrowedFd<'_>, access: OFlags) -> io::Result<Self> {
        let fd = fd.try_clone_to_owned()?;
        let flags = fcntl_getfl(&fd)?;
        if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::Fifo
            || flags & OFlags::ACCMODE != access
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a dedicated pipe",
            ));
        }
        // The private protocol uses a dedicated pipe. The duplicate shares
        // the original descriptor's status flags, but not its ownership.
        fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
        Ok(Self(AsyncFd::new(fd)?))
    }

    pub(in super::super) async fn write_line(&self, line: &[u8], deadline: Instant) -> bool {
        self.write_line_checked(line, deadline, "staged_output_timed_out", || Ok(()))
            .await
            .is_ok()
    }

    pub(in super::super) async fn write_line_checked(
        &self,
        line: &[u8],
        deadline: Instant,
        timeout_reason: &'static str,
        mut check: impl FnMut() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        if line.len() > MAX_LINE_BYTES || !line.ends_with(b"\n") {
            return Err("invalid_staged_output");
        }
        loop {
            let mut ready = match time::timeout_at(deadline, self.0.writable()).await {
                Ok(Ok(ready)) => ready,
                Ok(Err(_)) => return Err("staged_output_unavailable"),
                Err(_) => return Err(timeout_reason),
            };
            if Instant::now() >= deadline {
                return Err(timeout_reason);
            }
            check()?;
            // Write the complete line directly to the kernel, with no user-space
            // buffer to flush and no partial-write retry on this atomic path.
            match ready.try_io(|fd| rustix::io::write(fd.get_ref(), line).map_err(Into::into)) {
                Ok(Ok(n)) if n == line.len() => return Ok(()),
                Ok(Err(ref err)) if err.kind() == io::ErrorKind::Interrupted => (),
                Ok(_) => return Err("staged_output_unavailable"),
                Err(_) => (),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(in super::super) async fn read_some(
        &self,
        bytes: &mut [u8],
        deadline: Instant,
    ) -> io::Result<Option<usize>> {
        let result = time::timeout_at(
            deadline,
            self.0.async_io(tokio::io::Interest::READABLE, |fd| {
                rustix::io::read(fd, &mut *bytes).map_err(Into::into)
            }),
        )
        .await;
        result.ok().transpose()
    }
}
