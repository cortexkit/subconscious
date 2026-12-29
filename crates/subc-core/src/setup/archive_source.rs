use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;

use super::release_index::{self, DownloadFailure, Said};
use super::{download_watch, messages};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum FailureKind {
    #[default]
    Final,
    Stopped,
    Unreachable,
    RetryElsewhere,
}

#[derive(Clone, Copy)]
pub(super) struct Addresses<'a> {
    pub primary: &'a str,
    pub alternate: Option<&'a str>,
}

impl<'a> Addresses<'a> {
    pub(super) fn alternate(self) -> Option<&'a str> {
        self.alternate.filter(|url| *url != self.primary)
    }
}

impl<'a> From<&'a release_index::IndexAsset> for Addresses<'a> {
    fn from(asset: &'a release_index::IndexAsset) -> Self {
        Self {
            primary: &asset.url,
            alternate: asset.source_url.as_deref(),
        }
    }
}

/// Shared by the downloads of one command, not kept on disk.
#[derive(Debug, Default)]
pub(super) struct Run(Mutex<HashSet<(String, String, u16)>>);

impl Run {
    pub(super) fn try_addresses<T, E: fmt::Display>(
        &self,
        addresses: Addresses<'_>,
        mut attempt: impl FnMut(&str) -> Result<T, (FailureKind, E)>,
    ) -> Result<T, E> {
        let primary = addresses.primary;
        let alternate = addresses.alternate();
        let origin = origin(primary);
        if let Some(alternate) = alternate {
            if origin.as_ref().is_some_and(|origin| {
                self.0
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .contains(origin)
            }) {
                return attempt(alternate).map_err(|(_, error)| error);
            }
        }
        let first = match attempt(primary) {
            Ok(value) => return Ok(value),
            Err((FailureKind::Unreachable, error)) => {
                if let Some(origin) = origin {
                    self.0
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .insert(origin);
                }
                error
            }
            Err((FailureKind::RetryElsewhere, error)) => error,
            Err((_, error)) => return Err(error),
        };
        let Some(alternate) = alternate else {
            return Err(first);
        };
        super::presentation::log(format!(
            "Archive download from {primary} failed: {first}. Trying {alternate}."
        ));
        match attempt(alternate) {
            Ok(value) => Ok(value),
            Err((kind, second)) => {
                super::presentation::log(format!(
                    "Archive download from {alternate} failed: {second}"
                ));
                Err(if kind == FailureKind::Stopped {
                    second
                } else {
                    first
                })
            }
        }
    }
}

fn origin(url: &str) -> Option<(String, String, u16)> {
    let uri = super::bootstrap_index::http_uri(url).ok()?;
    let scheme = uri.scheme_str()?;
    let port = uri
        .port_u16()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme.into(), uri.host()?.to_ascii_lowercase(), port))
}

#[derive(Debug)]
pub(super) enum FileError {
    Download(DownloadFailure),
    Local(String),
    Digest { expected: String, actual: String },
}

impl FileError {
    fn kind(&self) -> FailureKind {
        match self {
            Self::Download(error) => error.kind,
            Self::Local(_) => FailureKind::Final,
            Self::Digest { .. } => FailureKind::RetryElsewhere,
        }
    }

    pub(super) fn reason(self) -> String {
        match self {
            Self::Download(error) => error.reason(),
            other => other.to_string(),
        }
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Download(error) => error.fmt(out),
            Self::Local(reason) => out.write_str(reason),
            Self::Digest { expected, actual } => {
                write!(out, "SHA-256 mismatch: expected {expected}, found {actual}")
            }
        }
    }
}

/// The platform downloaders start each attempt at byte zero. Check the digest
/// inside the attempt so a damaged transfer can use the other address, too.
pub(super) fn download_file(
    run: &Run,
    addresses: Addresses<'_>,
    expected: &str,
    destination: &Path,
    stop: Option<&dyn Fn() -> bool>,
    said: &mut Vec<Said>,
) -> Result<(), FileError> {
    let result = run.try_addresses(addresses, |url| {
        let mut attempt = || {
            release_index::download_to(url, destination, stop, said)
                .map_err(FileError::Download)?;
            super::file_modes::set_new_file_mode(destination, 0o600).map_err(FileError::Local)?;
            let actual =
                super::upgrade_assets::sha256_file(destination).map_err(FileError::Local)?;
            if actual != expected {
                return Err(FileError::Digest {
                    expected: expected.into(),
                    actual,
                });
            }
            Ok(())
        };
        attempt().map_err(|error| (error.kind(), error))
    });
    result.map_err(|mut error| {
        if let FileError::Download(download) = &mut error {
            if addresses.alternate().is_some()
                && matches!(
                    download.kind,
                    FailureKind::Unreachable | FailureKind::RetryElsewhere
                )
            {
                // A serial batch retry would skip the first address and could
                // replace its error with the alternate's error.
                download.connecting = false;
            }
        }
        error
    })
}

pub(super) fn download_watched(
    run: &Run,
    addresses: Addresses<'_>,
    expected: &str,
    destination: &Path,
) -> Result<(), FileError> {
    let mut said = Vec::new();
    let result = download_watch::watched(
        destination,
        || download_file(run, addresses, expected, destination, None, &mut said),
        &mut |seen| {
            if seen == download_watch::Seen::StandsStill {
                messages::progress(download_watch::STANDS_STILL.into());
            }
        },
    );
    said.iter().for_each(Said::log);
    result.unwrap_or_else(|_| {
        Err(FileError::Download(DownloadFailure::plain(format!(
            "could not download {}: it stopped",
            addresses.primary
        ))))
    })
}

/// Auxiliary archives already check the kept cache before calling this.
pub(super) fn download_auxiliary(
    manifest: &Path,
    addresses: Addresses<'_>,
    expected: &str,
    destination: &Path,
) -> Result<(), FileError> {
    let expected = expected.to_ascii_lowercase();
    if super::upgrade_prefetch::take(&expected, destination) {
        return Ok(());
    }
    let lock = super::install_lock::InstallHold::current_lock(manifest);
    let local = Run::default();
    let sources = lock.as_ref().map_or(&local, |lock| lock.sources());
    download_watched(sources, addresses, &expected, destination)
}
