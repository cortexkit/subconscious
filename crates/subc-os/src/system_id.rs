//! An installation's OS identity, read without launching a helper.

use std::{fmt, io};

/// A system ID stays in the process. Derive a purpose-specific hash before
/// keeping or sharing it, and do not use it as proof of identity.
pub struct SystemId(String);

impl SystemId {
    /// The OS value in lowercase, for deriving the installation's hash.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SystemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SystemId(<redacted>)")
    }
}

/// Read the computer's own ID. Containers and systems without an ID return
/// `None`; failures to read the platform's identity are returned as errors.
pub fn current() -> io::Result<Option<SystemId>> {
    platform::current().map(|value| value.map(|value| SystemId(value.to_ascii_lowercase())))
}

#[cfg(target_os = "linux")]
#[path = "system_id/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "system_id/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "system_id/windows.rs"]
mod platform;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub(super) fn current() -> std::io::Result<Option<String>> {
        Ok(None)
    }
}
