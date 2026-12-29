//! Select and verify the signed core ck ZIP before opening it as an archive.

pub(super) mod content;

pub use content::{prepare, PreparedBootstrap, MAX_BOOTSTRAP_EXECUTABLE_BYTES};

use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    thread,
    time::{Duration, Instant},
};

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use ureq::http::{header, HeaderMap, Uri};

use super::{
    archive_source::{Addresses, FailureKind, Run},
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    bootstrap_index::{http_uri, Source},
    model::{AlphaTarget, Component, PlatformObservation},
    release_index::{IndexAsset, SignedIndex},
};

pub const MAX_BOOTSTRAP_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
/// The shortest time between two reports of how far the download is.
const REPORT_EVERY: Duration = Duration::from_millis(500);

/// Hears how many bytes of how many have arrived. A download that starts again
/// starts at zero again.
pub type OnDownload<'a> = &'a mut dyn FnMut(u64, u64);

#[derive(Debug)]
pub struct VerifiedArchive {
    file: File,
    metadata: ArchiveMetadata,
}

#[derive(Debug)]
#[non_exhaustive]
pub struct ArchiveMetadata {
    pub version: String,
    pub root_name: &'static str,
    pub archive_sha256: String,
    pub executable_sha256: String,
    /// The signed list has an Alfonso app for this computer, so the first
    /// install will place it.
    pub lists_app: bool,
    /// Keep the inherited URL and test key only when this fixture source was used.
    pub preserve_test_source: bool,
}

impl VerifiedArchive {
    /// Returns the same private file handle supplied to `fetch`, rewound for extraction.
    pub fn into_parts(self) -> (File, ArchiveMetadata) {
        (self.file, self.metadata)
    }
}

/// Uses the running build's version and target. The CLI target selects whether the
/// loopback fixture source is permitted. The caller supplies a fresh, empty, read/write
/// regular file in its private staging area and discards staging on any error.
pub fn fetch(
    file: File,
    allow_test_source: bool,
    on_download: OnDownload<'_>,
) -> Result<VerifiedArchive, BootstrapError> {
    let target = match PlatformObservation::current() {
        PlatformObservation::Supported(target) => Some(target),
        PlatformObservation::Unsupported(_) => None,
    };
    fetch_for_platform(file, allow_test_source, target, on_download)
}

fn fetch_for_platform(
    file: File,
    allow_test_source: bool,
    target: Option<AlphaTarget>,
    on_download: OnDownload<'_>,
) -> Result<VerifiedArchive, BootstrapError> {
    let Some(target) = target else {
        return Err(BootstrapError::new(
            BootstrapErrorClass::UnsupportedComputer,
            "this computer has no supported release",
        ));
    };
    let source = Source::current(allow_test_source)?;
    fetch_for_target(
        file,
        &source,
        target,
        env!("CARGO_PKG_VERSION"),
        on_download,
    )
}

fn fetch_for_target(
    mut file: File,
    source: &Source,
    target: AlphaTarget,
    bootstrap_version: &str,
    on_download: OnDownload<'_>,
) -> Result<VerifiedArchive, BootstrapError> {
    let staged = file
        .metadata()
        .map_err(|error| BootstrapError::from_io(error.to_string(), &error))?;
    if !staged.is_file() || staged.len() != 0 {
        return Err(BootstrapError::local(
            "the bootstrap ZIP needs an empty private staging file",
        ));
    }
    file.rewind()
        .map_err(|error| BootstrapError::from_io(error.to_string(), &error))?;

    let index = source.fetch_index()?;
    super::intel::check_bootstrap(&index, target, true)?;
    let selected = select(&index, target, bootstrap_version)?;
    let app = Component::AlfonsoDesktop.label();
    let lists_app = index
        .components
        .get(app)
        .and_then(|component| component.assets.get(target.label()))
        .is_some_and(|assets| assets.contains_key(app));
    // The installed `ck` would refuse this app. Stop before anything is placed.
    if lists_app {
        super::desktop::listed_program(&index, target)
            .map_err(|reason| BootstrapError::new(BootstrapErrorClass::ListUnusable, reason))?;
    }
    let url = selected.url.to_string();
    let addresses = Addresses {
        primary: &url,
        alternate: selected.source_url.as_deref(),
    };
    Run::default().try_addresses(addresses, |address| {
        let address = if address == url {
            &selected.url
        } else {
            &http_uri(address).map_err(|detail| {
                (
                    FailureKind::Final,
                    BootstrapError::new(BootstrapErrorClass::ListUnusable, detail),
                )
            })?
        };
        let mut retries = 0;
        loop {
            match download(source, address, &selected, &mut file, on_download) {
                Err((_, error))
                    if error.class() == BootstrapErrorClass::DownloadFailed
                        && retries < source.retries =>
                {
                    retries += 1;
                    thread::sleep(Duration::from_secs(1 << retries.min(4)) / 2);
                }
                result => return result,
            }
        }
    })?;
    file.rewind()
        .map_err(|error| BootstrapError::from_io(error.to_string(), &error))?;
    Ok(VerifiedArchive {
        file,
        metadata: ArchiveMetadata {
            version: selected.version,
            root_name: selected.root_name,
            archive_sha256: selected.archive_sha256,
            executable_sha256: selected.executable_sha256,
            lists_app,
            preserve_test_source: source.preserves_test_source(),
        },
    })
}

/// Write the archive into `file`, over what an earlier try left there.
fn download(
    source: &Source,
    url: &Uri,
    selected: &SelectedArchive,
    file: &mut File,
    on_download: OnDownload<'_>,
) -> Result<(), (FailureKind, BootstrapError)> {
    on_download(0, selected.bytes);
    file.set_len(0)
        .and_then(|()| file.rewind())
        .map_err(|error| {
            (
                FailureKind::Final,
                BootstrapError::from_io(error.to_string(), &error),
            )
        })?;
    let mut response = source.get(url).map_err(|(kind, error)| {
        (
            kind,
            error.with_context(|detail| format!("could not fetch the signed ck archive: {detail}")),
        )
    })?;
    let length =
        content_length(response.headers()).map_err(|error| (FailureKind::RetryElsewhere, error))?;
    let body = Counted {
        body: response.body_mut().as_reader(),
        done: 0,
        reported: Instant::now(),
        report: &mut |done| on_download(done, selected.bytes),
    };
    read_archive(body, file, length, selected).map_err(|error| {
        let kind = match error.class() {
            BootstrapErrorClass::DownloadFailed | BootstrapErrorClass::DownloadDamaged => {
                FailureKind::RetryElsewhere
            }
            _ => FailureKind::Final,
        };
        (kind, error)
    })
}

/// Reports how much of `body` has been read, at the end in any case.
struct Counted<'a, R> {
    body: R,
    done: u64,
    reported: Instant,
    report: &'a mut dyn FnMut(u64),
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let received = self.body.read(buffer)?;
        self.done += received as u64;
        if received == 0 || self.reported.elapsed() >= REPORT_EVERY {
            self.reported = Instant::now();
            (self.report)(self.done);
        }
        Ok(received)
    }
}

#[derive(Debug)]
struct SelectedArchive {
    url: Uri,
    source_url: Option<String>,
    version: String,
    root_name: &'static str,
    bytes: u64,
    archive_sha256: String,
    executable_sha256: String,
}

fn select(
    index: &SignedIndex,
    target: AlphaTarget,
    bootstrap_version: &str,
) -> Result<SelectedArchive, BootstrapError> {
    // The general reader's component, target and binary maps retain only the
    // last value for a duplicate key. Refuse ambiguous ck rows by checking
    // the authenticated index bytes before selection.
    let selection: SelectionIndex = serde_json::from_slice(&index.bytes).map_err(|error| {
        BootstrapError::new(
            BootstrapErrorClass::ListUnusable,
            format!("invalid signed core ck selection: {error}"),
        )
    })?;
    let core = selection.components.core;
    let version = Version::parse(&core.version).map_err(|_| {
        BootstrapError::new(
            BootstrapErrorClass::ListUnusable,
            "invalid signed core version",
        )
    })?;
    let bootstrap = Version::parse(bootstrap_version)
        .map_err(|_| BootstrapError::unavailable("invalid bootstrap version"))?;
    if core.release != format!("subc-core-v{}", core.version) {
        return Err(BootstrapError::new(
            BootstrapErrorClass::ListUnusable,
            "the signed core release tag does not match its version",
        ));
    }
    if version.cmp_precedence(&bootstrap).is_lt() {
        return Err(BootstrapError::new(
            BootstrapErrorClass::SetupTooNew,
            "the signed core release is older than this bootstrap",
        ));
    }
    let (binaries, root_name) = match target {
        AlphaTarget::DarwinArm64 => (core.assets.darwin_arm64, "ck"),
        AlphaTarget::DarwinX64 => (core.assets.darwin_x64, "ck"),
        AlphaTarget::LinuxX64 => (core.assets.linux_x64, "ck"),
        AlphaTarget::LinuxArm64 => (core.assets.linux_arm64, "ck"),
        AlphaTarget::WindowsX64 => (core.assets.windows_x64, "ck.exe"),
        AlphaTarget::WindowsArm64 => (core.assets.windows_arm64, "ck.exe"),
    };
    let ck = binaries.and_then(|binaries| binaries.ck).ok_or_else(|| {
        BootstrapError::new(
            BootstrapErrorClass::ListUnusable,
            format!("the signed core release has no ck for {target}"),
        )
    })?;
    let url = http_uri(&ck.url)
        .map_err(|detail| BootstrapError::new(BootstrapErrorClass::ListUnusable, detail))?;
    if ck.bytes == 0 || ck.bytes > MAX_BOOTSTRAP_ARCHIVE_BYTES {
        return Err(BootstrapError::new(
            BootstrapErrorClass::ListUnusable,
            "the signed ck archive byte count is missing or out of range",
        ));
    }
    // The handoff argument and the installed ck's signed-index check use the
    // same canonical lowercase digest. Do not select an unlaunchable release.
    if !is_sha256(&ck.sha256) {
        return Err(BootstrapError::new(
            BootstrapErrorClass::ListUnusable,
            "the signed ck archive digest is malformed",
        ));
    }
    let executable_sha256 = ck
        .executable_sha256
        .filter(|value| is_sha256(value))
        .ok_or_else(|| {
            BootstrapError::new(
                BootstrapErrorClass::ListUnusable,
                "the signed ck executable digest is missing or malformed",
            )
        })?;
    Ok(SelectedArchive {
        url,
        source_url: ck.source_url,
        version: core.version,
        root_name,
        bytes: ck.bytes,
        archive_sha256: ck.sha256,
        executable_sha256,
    })
}

pub(super) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Deserialize)]
struct SelectionIndex {
    components: SelectionComponents,
}

#[derive(Deserialize)]
struct SelectionComponents {
    core: SelectionCore,
}

#[derive(Deserialize)]
struct SelectionCore {
    release: String,
    version: String,
    assets: TargetAssets,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct TargetAssets {
    darwin_arm64: Option<CkAsset>,
    darwin_x64: Option<CkAsset>,
    linux_x64: Option<CkAsset>,
    linux_arm64: Option<CkAsset>,
    windows_x64: Option<CkAsset>,
    windows_arm64: Option<CkAsset>,
}

#[derive(Deserialize)]
struct CkAsset {
    ck: Option<IndexAsset>,
}

fn content_length(headers: &HeaderMap) -> Result<Option<u64>, BootstrapError> {
    let all = headers.get_all(header::CONTENT_LENGTH);
    let mut values = all.iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let malformed = "the ck archive response has an invalid Content-Length";
    let value = value
        .to_str()
        .map_err(|_| BootstrapError::new(BootstrapErrorClass::DownloadFailed, malformed))?;
    if values.next().is_some() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(BootstrapError::new(
            BootstrapErrorClass::DownloadFailed,
            malformed,
        ));
    }
    value
        .parse()
        .map(Some)
        .map_err(|_| BootstrapError::new(BootstrapErrorClass::DownloadFailed, malformed))
}

fn read_archive(
    mut body: impl Read,
    mut output: impl Write,
    content_length: Option<u64>,
    selected: &SelectedArchive,
) -> Result<(), BootstrapError> {
    let mut count = 0;
    let mut digest = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        // Do not stop at the signed length or trust it as a transfer limit.
        // Read at most one byte past the hard cap to distinguish EOF from oversend.
        let bound = buffer
            .len()
            .min((MAX_BOOTSTRAP_ARCHIVE_BYTES + 1 - count) as usize);
        let received = body.read(&mut buffer[..bound]).map_err(|error| {
            BootstrapError::new(
                BootstrapErrorClass::DownloadFailed,
                format!("could not read the ck archive: {error}"),
            )
        })?;
        if received == 0 {
            break;
        }
        count += received as u64;
        if count > MAX_BOOTSTRAP_ARCHIVE_BYTES {
            return Err(BootstrapError::new(
                BootstrapErrorClass::DownloadDamaged,
                "the ck archive exceeds the download limit",
            ));
        }
        output.write_all(&buffer[..received]).map_err(|error| {
            BootstrapError::from_io(format!("could not stage the ck archive: {error}"), &error)
        })?;
        digest.update(&buffer[..received]);
    }
    if content_length.is_some_and(|length| count != length) {
        return Err(BootstrapError::new(
            BootstrapErrorClass::DownloadFailed,
            "the downloaded ck archive does not match Content-Length",
        ));
    }
    if count != selected.bytes {
        return Err(BootstrapError::new(
            BootstrapErrorClass::DownloadDamaged,
            "the downloaded ck archive does not match the signed byte count",
        ));
    }
    if format!("{:x}", digest.finalize()) != selected.archive_sha256 {
        return Err(BootstrapError::new(
            BootstrapErrorClass::DownloadDamaged,
            "the downloaded ck archive does not match its signed SHA-256",
        ));
    }
    Ok(())
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
