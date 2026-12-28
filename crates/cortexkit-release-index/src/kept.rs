//! Handle-relative storage for signed release index generations.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{verify_and_parse, ReleaseIndex, VerifyError};

#[cfg_attr(unix, path = "kept/unix.rs")]
#[cfg_attr(windows, path = "kept/windows.rs")]
mod platform;
mod retention;

pub use retention::{prune_generations, prune_generations_keeping, prune_generations_with};

const GENERATION_PREFIX: &str = "gen-";
const CURRENT: &str = "current";
const INDEX: &str = "index.json";
const SIGNATURE: &str = "index.json.sig";
const NEXT_SIGNATURE: &str = "index.json.next.sig";
const INDEX_LIMIT: u64 = 64 * 1024 * 1024;
const SIGNATURE_LIMIT: u64 = 1024;
const READ_ATTEMPTS: usize = 3;

/// A kept pair that was read and verified as one generation.
#[derive(Debug)]
pub struct VerifiedPair {
    pub generation: PathBuf,
    pub bytes: Vec<u8>,
    pub signature: String,
    pub index: ReleaseIndex,
}

/// SHA-256 of `ck-release-index-pair/v1` (ASCII) and a zero byte, then the
/// index length as a big-endian u64 and the exact index bytes, then the
/// signature length as a big-endian u64 and the exact signature bytes.
pub fn pair_digest(index: &[u8], signature: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"ck-release-index-pair/v1\0");
    for member in [index, signature] {
        hash.update((member.len() as u64).to_be_bytes());
        hash.update(member);
    }
    hash.finalize().into()
}

/// A settled failure means there is no verified generation. Transient errors
/// are I/O failures that do not establish whether the generation is valid.
#[derive(Debug)]
pub enum ReadError {
    Settled(SettledError),
    Transient(io::Error),
}

#[derive(Debug)]
pub enum SettledError {
    CurrentAbsent,
    InvalidGenerationName,
    IncompleteGeneration,
    WrongKind(&'static str),
    Oversized(&'static str),
    SignatureNotUtf8(std::string::FromUtf8Error),
    Verification(VerifyError),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(error) => write!(f, "could not read the kept release index: {error}"),
            Self::Settled(reason) => match reason {
                SettledError::CurrentAbsent => {
                    f.write_str("release index current pointer is absent")
                }
                SettledError::InvalidGenerationName => {
                    f.write_str("invalid release index generation name")
                }
                SettledError::IncompleteGeneration => {
                    f.write_str("incomplete release index generation")
                }
                SettledError::WrongKind(name) => {
                    write!(f, "unexpected file type for release index {name}")
                }
                SettledError::Oversized(name) => write!(f, "release index {name} is too large"),
                SettledError::SignatureNotUtf8(_) => {
                    f.write_str("release index signature is not UTF-8")
                }
                SettledError::Verification(error) => error.fmt(f),
            },
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transient(error) => Some(error),
            Self::Settled(SettledError::Verification(error)) => Some(error),
            Self::Settled(SettledError::SignatureNotUtf8(error)) => Some(error),
            Self::Settled(_) => None,
        }
    }
}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Transient(error)
    }
}

impl From<SettledError> for ReadError {
    fn from(error: SettledError) -> Self {
        Self::Settled(error)
    }
}

fn missing(error: ReadError, settled: SettledError) -> ReadError {
    match error {
        ReadError::Transient(error) if error.kind() == io::ErrorKind::NotFound => settled.into(),
        error => error,
    }
}

#[cfg(target_os = "linux")]
impl From<ReadError> for io::Error {
    fn from(error: ReadError) -> Self {
        let kind = match error {
            ReadError::Transient(error) => return error,
            ReadError::Settled(
                SettledError::CurrentAbsent | SettledError::IncompleteGeneration,
            ) => io::ErrorKind::NotFound,
            ReadError::Settled(_) => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, error)
    }
}

/// The `current` pointer the install journal swaps or removes.
pub fn current_path(root: &Path) -> PathBuf {
    root.join(CURRENT)
}

pub(crate) fn is_generation_name(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    path.file_name() == Some(path.as_os_str())
        && bytes.starts_with(GENERATION_PREFIX.as_bytes())
        && !bytes.contains(&0)
        // Windows also treats a colon as a stream separator and can normalize
        // away trailing spaces and periods in path-based writer operations.
        && (!cfg!(windows)
            || (!bytes.iter().any(|byte| matches!(byte, 0..=31 | b':' | b'<' | b'>' | b'"' | b'|' | b'?' | b'*'))
                && !matches!(bytes.last(), Some(b' ' | b'.'))))
}

fn checked_name(name: PathBuf) -> Result<PathBuf, ReadError> {
    if is_generation_name(&name) {
        Ok(name)
    } else {
        Err(SettledError::InvalidGenerationName.into())
    }
}

fn open_root(root: &Path) -> Result<platform::Directory, ReadError> {
    platform::open_root(root).map_err(|error| missing(error, SettledError::CurrentAbsent))
}

fn current_at(root: &platform::Directory) -> Result<PathBuf, ReadError> {
    checked_name(
        platform::read_current(root)
            .map_err(|error| missing(error, SettledError::CurrentAbsent))?,
    )
}

/// Read the validated name `current` points to, without opening the generation.
pub fn current_generation(root: &Path) -> Result<PathBuf, ReadError> {
    current_at(&open_root(root)?)
}

/// List eligible generation names. This does not open or verify the generations.
pub fn generation_names(root: &Path) -> Result<Vec<PathBuf>, ReadError> {
    platform::directory_names(&open_root(root)?, is_generation_name)
}

/// Read and verify the generation named by the current pointer.
pub fn read_kept_pair(root: &Path) -> Result<VerifiedPair, ReadError> {
    let (generation, pair) = read_with(root, || {}, || {})?;
    verify_pair(generation, pair, verify_and_parse)
}

/// Read and verify an exact, validated generation name, without using `current`.
pub fn read_generation(root: &Path, name: &Path) -> Result<VerifiedPair, ReadError> {
    verify_pair(
        name.to_owned(),
        read_unverified_generation(root, name)?,
        verify_and_parse,
    )
}

/// Like [`read_generation`], but without checking the signature. For a caller that
/// has already verified a pair with the same [`pair_digest`]; otherwise it must
/// call [`verify_and_parse`] before it uses anything of this pair.
pub fn read_unverified_generation(root: &Path, name: &Path) -> Result<KeptPair, ReadError> {
    read_generation_members(root, name, false).map(|pair| pair.primary)
}

/// Read the index and both signature files from one named generation without
/// authenticating them. Old generations may have only the primary signature.
pub fn read_generation_with_next(root: &Path, name: &Path) -> Result<KeptPairWithNext, ReadError> {
    read_generation_members(root, name, true)
}

fn read_generation_members(
    root: &Path,
    name: &Path,
    with_next: bool,
) -> Result<KeptPairWithNext, ReadError> {
    if !is_generation_name(name) {
        return Err(SettledError::InvalidGenerationName.into());
    }
    read_pair_at(&open_root(root)?, name, with_next)
}

fn read_generation_at(
    root: &platform::Directory,
    name: &Path,
    verify: impl FnOnce(&[u8], &str) -> Result<ReleaseIndex, VerifyError>,
) -> Result<VerifiedPair, ReadError> {
    verify_pair(
        name.to_owned(),
        read_pair_at(root, name, false)?.primary,
        verify,
    )
}

fn read_pair_at(
    root: &platform::Directory,
    name: &Path,
    with_next: bool,
) -> Result<KeptPairWithNext, ReadError> {
    match read_at(root, name, with_next, &mut || {}) {
        Err(ReadError::Settled(SettledError::IncompleteGeneration)) => {
            read_at(root, name, with_next, &mut || {})
        }
        result => result,
    }
}

fn verify_pair(
    generation: PathBuf,
    pair: KeptPair,
    verify: impl FnOnce(&[u8], &str) -> Result<ReleaseIndex, VerifyError>,
) -> Result<VerifiedPair, ReadError> {
    let index = verify(&pair.bytes, &pair.signature).map_err(SettledError::Verification)?;
    Ok(VerifiedPair {
        generation,
        bytes: pair.bytes,
        signature: pair.signature,
        index,
    })
}

/// The exact index bytes and base64 signature from a single generation.
/// Reading the pair does not authenticate it.
#[derive(Debug)]
pub struct KeptPair {
    pub bytes: Vec<u8>,
    pub signature: String,
}

/// The index and both signatures from one generation, not yet authenticated.
#[derive(Debug)]
pub struct KeptPairWithNext {
    pub primary: KeptPair,
    pub next_signature: Option<String>,
}

/// Read one generation through `current` without authenticating it.
pub fn read_current_with_next(root: &Path) -> Result<(PathBuf, KeptPairWithNext), ReadError> {
    read_current_members(root, true, || {}, || {})
}

pub(crate) fn read_with(
    root: &Path,
    after_index: impl FnMut(),
    before_retry: impl FnMut(),
) -> Result<(PathBuf, KeptPair), ReadError> {
    read_current_members(root, false, after_index, before_retry)
        .map(|(generation, pair)| (generation, pair.primary))
}

fn read_current_members(
    root: &Path,
    with_next: bool,
    mut after_index: impl FnMut(),
    mut before_retry: impl FnMut(),
) -> Result<(PathBuf, KeptPairWithNext), ReadError> {
    let root = open_root(root)?;
    let mut generation = current_at(&root)?;
    let mut attempts = 1;
    let mut observed_twice = false;
    loop {
        let failure = match read_at(&root, &generation, with_next, &mut after_index) {
            Err(error @ ReadError::Settled(SettledError::IncompleteGeneration)) => error,
            result => return result.map(|pair| (generation, pair)),
        };
        before_retry();
        let next = current_at(&root)?;
        if next == generation {
            if observed_twice {
                return Err(failure);
            }
            observed_twice = true;
        } else {
            if attempts == READ_ATTEMPTS {
                return Err(failure);
            }
            attempts += 1;
            observed_twice = false;
            generation = next;
        }
    }
}

fn read_at(
    root: &platform::Directory,
    generation: &Path,
    with_next: bool,
    after_index: &mut impl FnMut(),
) -> Result<KeptPairWithNext, ReadError> {
    let dir = platform::open_generation(root, generation)
        .map_err(|error| missing(error, SettledError::IncompleteGeneration))?;
    let read = |name, limit| {
        let file = platform::open_member(&dir, name)
            .map_err(|error| missing(error, SettledError::IncompleteGeneration))?;
        read_capped(file, name, limit)
    };
    let bytes = read(INDEX, INDEX_LIMIT)?;
    after_index();
    let signature = String::from_utf8(read(SIGNATURE, SIGNATURE_LIMIT)?)
        .map_err(SettledError::SignatureNotUtf8)?;
    // Older writers know nothing about the sidecar. A bad sidecar must not
    // prevent the primary signature from proving the index on its own.
    let next_signature = with_next
        .then(|| read(NEXT_SIGNATURE, SIGNATURE_LIMIT).ok())
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    Ok(KeptPairWithNext {
        primary: KeptPair { bytes, signature },
        next_signature,
    })
}

fn read_capped(mut file: File, name: &'static str, limit: u64) -> Result<Vec<u8>, ReadError> {
    if file.metadata()?.len() > limit {
        return Err(SettledError::Oversized(name).into());
    }
    read_bounded(&mut file, name, limit)
}

fn read_bounded(reader: impl Read, name: &'static str, limit: u64) -> Result<Vec<u8>, ReadError> {
    // The length can change after the handle's metadata was read.
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(SettledError::Oversized(name).into());
    }
    Ok(bytes)
}

/// Write and sync a private generation without publishing it. The returned
/// name is relative to `root`, for the install journal's pointer swap.
pub fn stage_generation(root: &Path, bytes: &[u8], signature: &str) -> io::Result<PathBuf> {
    stage_generation_with_next(root, bytes, signature, None)
}

/// Stage both signatures together with the index before publishing a pointer.
pub fn stage_generation_with_next(
    root: &Path,
    bytes: &[u8],
    signature: &str,
    next_signature: Option<&str>,
) -> io::Result<PathBuf> {
    let generation = platform::create_generation(root)?;
    let primary = [(INDEX, bytes), (SIGNATURE, signature.as_bytes())];
    let next = next_signature.map(|sig| (NEXT_SIGNATURE, sig.as_bytes()));
    for (name, contents) in primary.into_iter().chain(next) {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = platform::create_member(options, &generation.path().join(name))?;
        file.write_all(contents)?;
        platform::sync_member(&file)?;
    }
    #[cfg(unix)]
    {
        File::open(generation.path())?.sync_all()?;
        File::open(root)?.sync_all()?;
    }
    Ok(generation.keep().file_name().unwrap().into())
}

/// Atomically publish a relative generation name, replacing the old pointer
/// without following it. The caller must hold the install lock and record the
/// old pointer in the install journal before calling this function.
pub fn swap_current(root: &Path, generation: &Path) -> io::Result<()> {
    if !is_generation_name(generation) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid release index generation name",
        ));
    }
    platform::swap_current(root, generation)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
#[path = "kept/writer_tests.rs"]
mod writer_tests;
