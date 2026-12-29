//! What the service remembers about program files, so that it reads a whole
//! program again only when its file changed. This is the only place that decides
//! when a remembered checksum may still be used.
//!
//! A file counts as unchanged when all of this holds, read from the open file
//! and not from its path:
//!
//! * It is the same file (device and inode, on Windows volume and file number),
//!   with the same length, modification time and change time, each to the
//!   nanosecond or as fine as the system has it.
//! * It had these before and after it was read.
//! * Its change time was already older than [`SETTLED`] when the reading began.
//!   Otherwise a second write within one tick of the file system's clock would
//!   leave the same time.
//! * Every later write changes the change time. On Linux that needs a look at
//!   who has the file open; see [`subc_os::later_writes_change_ctime`].
//!
//! When one of these fails, the result is used once and not remembered.
//!
//! A remembered checksum never lets a program start. With Settings protection
//! on, each start reads the file whole before it, and the running program once
//! more right after it. Only later checks of that same process use the memory.

use std::{
    collections::VecDeque,
    fs::File,
    io,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use crate::config_gate::settings_fingerprint::FileVersion;

/// Longer than one tick of any supported file system's clock.
const SETTLED: Duration = Duration::from_secs(2);
/// A full installation has about thirty programs. The oldest entry goes first.
const LIMIT: usize = 256;

/// What reading a whole program tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProgramBytes {
    pub(crate) length: u64,
    pub(crate) sha256: [u8; 32],
    /// It begins with `#!`, so another program would run it.
    pub(crate) script: bool,
    #[cfg(target_os = "macos")]
    pub(crate) signature: subc_os::code_signature::FileSignature,
}

impl ProgramBytes {
    /// The SHA-256 in lowercase hexadecimal digits.
    pub(crate) fn hex_digest(&self) -> String {
        self.sha256
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

#[derive(Debug)]
pub(crate) enum ReadError {
    /// On macOS the reader has no limit of its own; its caller checks the size first.
    #[cfg(not(target_os = "macos"))]
    TooLarge,
    /// A macOS program with a damaged structure.
    #[cfg(target_os = "macos")]
    Invalid,
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A SHA-256 in hexadecimal digits that the module list compares and shows, and
/// that decides nothing. Some files can't be remembered by the rule above, for
/// example in a container, whose file system doesn't promise to show every
/// write. The list is asked for every few seconds, and reading all programs each
/// time would cost far more than a wrong line there. A type of its own keeps
/// this value out of plans and starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShownDigest(String);

#[cfg(target_os = "linux")]
impl ShownDigest {
    pub(crate) fn into_text(self) -> String {
        self.0
    }
}

/// Whether the version that a file had while it was read can stand for its bytes
/// later.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum Seen {
    /// The rule of this module holds, and it is remembered.
    Unchanging,
    /// As far as the times tell. A write could still stay unseen.
    Shown(FileVersion),
    Never,
}

fn remember<T>(entries: &mut VecDeque<(FileVersion, T)>, version: FileVersion, value: T) {
    entries.retain(|(known, _)| *known != version);
    if entries.len() >= LIMIT {
        entries.pop_front();
    }
    entries.push_back((version, value));
}

/// The memory. It lasts as long as the service runs and is never written down.
#[derive(Debug)]
pub(crate) struct ProgramDigests(Mutex<Entries>);

#[derive(Debug)]
struct Entries {
    known: VecDeque<(FileVersion, ProgramBytes)>,
    /// Only for files that `known` can't have; see [`ShownDigest`]. Only Linux
    /// compares checksums in the module list.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    shown: VecDeque<(FileVersion, ShownDigest)>,
    /// How often each file was really read, by its identity.
    #[cfg(test)]
    reads: std::collections::BTreeMap<String, usize>,
}

/// The one that the whole service uses.
pub(crate) static PROGRAM_DIGESTS: ProgramDigests = ProgramDigests::new();

impl ProgramDigests {
    const fn new() -> Self {
        Self(Mutex::new(Entries {
            known: VecDeque::new(),
            shown: VecDeque::new(),
            #[cfg(test)]
            reads: std::collections::BTreeMap::new(),
        }))
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is remembered about `file`, if it didn't change since.
    pub(crate) fn known(&self, file: &File) -> Option<ProgramBytes> {
        let version = FileVersion::from_handle(file).ok()?;
        self.entries()
            .known
            .iter()
            .find(|(known, _)| *known == version)
            .map(|(_, bytes)| bytes.clone())
    }

    /// Read `file` unless it is remembered. `check` can end the reading early.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn known_or_read(
        &self,
        file: &File,
        limit: u64,
        check: &dyn Fn() -> io::Result<()>,
    ) -> Result<ProgramBytes, ReadError> {
        match self.known(file) {
            Some(bytes) => Ok(bytes),
            None => self.read(file, limit, check),
        }
    }

    /// Read the whole of `file`, whatever is remembered. The result replaces
    /// what was remembered, or is not remembered at all.
    pub(crate) fn read(
        &self,
        file: &File,
        limit: u64,
        check: &dyn Fn() -> io::Result<()>,
    ) -> Result<ProgramBytes, ReadError> {
        self.read_and_see(file, limit, check)
            .map(|(bytes, _)| bytes)
    }

    /// The checksum of `file` for the module list.
    #[cfg(target_os = "linux")]
    pub(crate) fn digest_to_show(&self, file: &File) -> Result<ShownDigest, ReadError> {
        if let Some(bytes) = self.known(file) {
            return Ok(ShownDigest(bytes.hex_digest()));
        }
        let version = FileVersion::from_handle(file)?;
        let shown = self
            .entries()
            .shown
            .iter()
            .find(|(shown, _)| *shown == version)
            .map(|(_, digest)| digest.clone());
        if let Some(digest) = shown {
            return Ok(digest);
        }
        let (bytes, seen) = self.read_and_see(file, u64::MAX, &|| Ok(()))?;
        let digest = ShownDigest(bytes.hex_digest());
        if let Seen::Shown(version) = seen {
            remember(&mut self.entries().shown, version, digest.clone());
        }
        Ok(digest)
    }

    fn read_and_see(
        &self,
        file: &File,
        limit: u64,
        check: &dyn Fn() -> io::Result<()>,
    ) -> Result<(ProgramBytes, Seen), ReadError> {
        #[cfg(test)]
        {
            self.count(file);
            crate::registration_cost::count(|cost| cost.file_hashes += 1);
        }
        let began = SystemTime::now();
        let before = FileVersion::from_handle(file).ok();
        // In this order: a write that the version doesn't show is over by then
        // and so is in the bytes below, and each later one changes the version.
        let later_writes_show = subc_os::later_writes_change_ctime(file);
        let bytes = {
            #[cfg(test)]
            let _hash =
                crate::registration_cost::time(crate::registration_cost::Stage::ProgramHash);
            read_bytes(file, limit, check)?
        };
        let Some(before) = before else {
            return Ok((bytes, Seen::Never));
        };
        let settled = before
            .changed_at()
            .ok()
            .and_then(|changed| began.duration_since(changed).ok())
            .is_some_and(|age| age > SETTLED);
        let unchanged = FileVersion::from_handle(file).is_ok_and(|after| after == before);
        let mut entries = self.entries();
        entries.known.retain(|(known, _)| *known != before);
        if !settled || !unchanged || bytes.length != before.len() {
            return Ok((bytes, Seen::Never));
        }
        if !later_writes_show {
            return Ok((bytes, Seen::Shown(before)));
        }
        remember(&mut entries.known, before, bytes.clone());
        Ok((bytes, Seen::Unchanging))
    }
}

#[cfg(not(target_os = "macos"))]
fn read_bytes(
    file: &File,
    limit: u64,
    check: &dyn Fn() -> io::Result<()>,
) -> Result<ProgramBytes, ReadError> {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Seek as _};

    let mut reader = file;
    reader.rewind()?;
    let mut hasher = Sha256::new();
    let mut length = 0;
    let mut start = Vec::with_capacity(2);
    let mut buffer = [0; 64 * 1024];
    loop {
        check()?;
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        length += count as u64;
        if length > limit {
            return Err(ReadError::TooLarge);
        }
        // From the same bytes that the checksum is about, not from an earlier
        // look at the file.
        start.extend_from_slice(&buffer[..count.min(2 - start.len())]);
        hasher.update(&buffer[..count]);
    }
    Ok(ProgramBytes {
        length,
        sha256: hasher.finalize().into(),
        script: start == b"#!",
    })
}

/// On macOS the same pass also reads the code signature.
#[cfg(target_os = "macos")]
fn read_bytes(
    file: &File,
    _limit: u64,
    check: &dyn Fn() -> io::Result<()>,
) -> Result<ProgramBytes, ReadError> {
    use subc_os::code_signature::{file_signature_and_sha256, SignatureError};

    let mut length = 0;
    let mut start = Vec::with_capacity(2);
    let (signature, sha256) = file_signature_and_sha256(file, check, |chunk| {
        start.extend_from_slice(&chunk[..chunk.len().min(2 - start.len())]);
        length += chunk.len() as u64;
    })
    .map_err(|error| match error {
        SignatureError::Parse => ReadError::Invalid,
        SignatureError::Other(error) => ReadError::Io(error),
        other => ReadError::Io(io::Error::other(other.to_string())),
    })?;
    Ok(ProgramBytes {
        length,
        sha256,
        script: start == b"#!",
        signature,
    })
}

#[cfg(test)]
#[path = "program_digests_tests.rs"]
pub(crate) mod tests;
