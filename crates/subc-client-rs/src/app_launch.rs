//! Windows app launch over a module's own daemon registration connection.
//!
//! The caller drives the frame loop: check HELLO_ACK for
//! [`APP_LAUNCH_SUSPENDED_OP`], [`APP_LAUNCH_SETTLED_OP`] and
//! [`APP_LAUNCH_SUSPENDED_CAPABILITY`] before sending. A successful launch
//! body decodes as [`AppLaunchSuspendedReply`] without an `op` field; a
//! successful settle body is `{}`. Refusals arrive as control error frames.
//!
//! If the loop gives up waiting, it must still pass any late, matching launch
//! success reply to [`SuspendedApp::from_reply`] once and drop the result.
//! Never resume the thread after deciding to give up on the launch. The daemon
//! cleans up on disconnect or at its deadline; cleanup leaves an already
//! resumed app running.

use std::{
    fmt,
    os::windows::io::{AsHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle},
};

use subc_protocol::session::{
    AppLaunchOutcome, AppLaunchSettled, AppLaunchSuspended, AppLaunchSuspendedReply,
    ModuleControlRequestFromModule,
};
#[cfg(doc)]
use subc_protocol::session::{
    APP_LAUNCH_SETTLED_OP, APP_LAUNCH_SUSPENDED_CAPABILITY, APP_LAUNCH_SUSPENDED_OP,
};

/// Build the tagged request body for a channel-0 `app.launch_suspended` call.
pub fn suspended_body(request: AppLaunchSuspended) -> Result<Vec<u8>, AppLaunchError> {
    request_body(ModuleControlRequestFromModule::AppLaunchSuspended(request))
}

/// A pending daemon launch with two handles owned by this process.
///
/// Dropping this value closes the local handles only; it does not settle the
/// launch. The daemon owns the app until it is settled or cleaned up.
pub struct SuspendedApp {
    launch_id: String,
    pid: u32,
    creation_time: u64,
    process: OwnedHandle,
    thread: OwnedHandle,
}

impl SuspendedApp {
    /// Take ownership of the handles transferred in a daemon launch reply.
    ///
    /// On a validation error, any valid transferred handles are still closed.
    /// The checks cannot establish whether a handle belongs to this reply.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that the reply came from a registration
    /// connection it trusts as the real daemon (for example, the inherited
    /// channel from [`crate::registration::adopt_channel`]), in answer to an
    /// `app.launch_suspended` request this process sent on that connection.
    /// This process must consume the reply exactly once. Every non-sentinel
    /// handle accepted by this method must be a live handle the daemon has
    /// duplicated into this process for this reply, not already owned or closed
    /// here. No other code may take ownership of or close those handles.
    #[allow(unsafe_code)]
    pub unsafe fn from_reply(reply: AppLaunchSuspendedReply) -> Result<Self, AppLaunchError> {
        let process = checked_handle(reply.process_handle);
        let thread = checked_handle(reply.thread_handle);
        let duplicate = reply.process_handle == reply.thread_handle;

        // SAFETY: The caller guarantees that each accepted value is a live
        // handle transferred into this process by the daemon for this reply.
        // Adopt each distinct value once, even if its companion is malformed.
        let (process, thread) = unsafe {
            (
                process.map(|handle| OwnedHandle::from_raw_handle(handle)),
                thread
                    .filter(|_| !duplicate)
                    .map(|handle| OwnedHandle::from_raw_handle(handle)),
            )
        };
        let process = process.ok_or(AppLaunchError::InvalidProcessHandle)?;
        if duplicate {
            return Err(AppLaunchError::DuplicateHandles);
        }
        let thread = thread.ok_or(AppLaunchError::InvalidThreadHandle)?;
        Ok(Self {
            launch_id: reply.launch_id,
            pid: reply.pid,
            creation_time: reply.creation_time,
            process,
            thread,
        })
    }

    pub fn launch_id(&self) -> &str {
        &self.launch_id
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Windows process creation FILETIME, in 100 ns ticks since 1601 UTC.
    pub fn creation_time(&self) -> u64 {
        self.creation_time
    }

    pub fn process_handle(&self) -> BorrowedHandle<'_> {
        self.process.as_handle()
    }

    pub fn thread_handle(&self) -> BorrowedHandle<'_> {
        self.thread.as_handle()
    }

    /// Build the tagged request body for a channel-0 `app.launch_settled` call.
    /// Send it on the connection that started this launch. This method does
    /// not send the request or close either handle.
    pub fn settled_body(&self, outcome: AppLaunchOutcome) -> Result<Vec<u8>, AppLaunchError> {
        request_body(ModuleControlRequestFromModule::AppLaunchSettled(
            AppLaunchSettled {
                launch_id: self.launch_id.clone(),
                outcome,
            },
        ))
    }

    /// Close both local handles. This does not send anything to the daemon.
    pub fn finish(self) {
        drop(self);
    }
}

impl fmt::Debug for SuspendedApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuspendedApp")
            .field("launch_id", &self.launch_id)
            .field("pid", &self.pid)
            .field("creation_time", &self.creation_time)
            .finish_non_exhaustive()
    }
}

/// Failure to build an app launch request body or adopt the reply's handles.
#[derive(Debug)]
#[non_exhaustive]
pub enum AppLaunchError {
    Protocol(serde_json::Error),
    InvalidProcessHandle,
    InvalidThreadHandle,
    DuplicateHandles,
}

impl fmt::Display for AppLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(error) => write!(f, "could not encode an app launch request: {error}"),
            Self::InvalidProcessHandle => f.write_str("invalid process handle in app launch reply"),
            Self::InvalidThreadHandle => f.write_str("invalid thread handle in app launch reply"),
            Self::DuplicateHandles => f.write_str("app launch reply repeats a handle value"),
        }
    }
}

impl std::error::Error for AppLaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Protocol(error) => Some(error),
            _ => None,
        }
    }
}

fn request_body(request: ModuleControlRequestFromModule) -> Result<Vec<u8>, AppLaunchError> {
    serde_json::to_vec(&request).map_err(AppLaunchError::Protocol)
}

fn checked_handle(value: u64) -> Option<RawHandle> {
    let value = usize::try_from(value).ok()?;
    // Null, INVALID_HANDLE_VALUE, and the negative Windows pseudo-handles
    // for the current process, thread and tokens cannot be transferred.
    (value != 0 && value < (-6isize as usize)).then_some(value as RawHandle)
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests;
