use std::{
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use subc_transport::{connection_file, AuthError, ConnectionFileError};

/// Error returned by [`super::SubcConsumer`]'s TCP and local connection constructors.
#[derive(Debug)]
pub enum ConsumerError {
    Discovery {
        source: connection_file::DiscoveryError,
    },
    ConnectionFile {
        path: PathBuf,
        source: ConnectionFileError,
    },
    /// No endpoint for the requested transport. [`super::SubcConsumer::connect_local`]
    /// returns this when the connection file has no `local_endpoint`.
    NoEndpoint {
        path: PathBuf,
    },
    Connect {
        path: PathBuf,
        endpoint: String,
        source: io::Error,
    },
    Auth {
        path: PathBuf,
        endpoint: String,
        source: AuthError,
    },
    Closed,
}

impl ConsumerError {
    pub(crate) fn claim(error: crate::ClaimError) -> Self {
        Self::Connect {
            path: PathBuf::new(),
            endpoint: String::new(),
            source: io::Error::other(error),
        }
    }

    pub(super) fn claim_after_connect(
        error: crate::ClaimError,
        path: &Path,
        endpoint: String,
    ) -> Self {
        Self::Connect {
            path: path.to_path_buf(),
            endpoint,
            source: io::Error::other(error),
        }
    }
}

impl fmt::Display for ConsumerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Discovery { source } => source.fmt(f),
            Self::ConnectionFile { path, source } => write!(
                f,
                "failed to read subc connection file '{}': {source}",
                path.display()
            ),
            Self::NoEndpoint { path } => {
                write!(
                    f,
                    "subc connection file '{}' has no endpoint for the requested transport",
                    path.display()
                )
            }
            Self::Connect {
                path,
                endpoint,
                source,
            } if source
                .get_ref()
                .is_some_and(|err| err.is::<crate::ClaimError>()) =>
            {
                // The claim runs after the transport is up, so a claim error names the endpoint
                // and connection file it used; an empty endpoint means it failed before dialing.
                if endpoint.is_empty() {
                    write!(f, "subc claim failed before connecting: {source}")
                } else {
                    write!(
                        f,
                        "subc claim failed for endpoint {endpoint} from '{}': {source}",
                        path.display()
                    )
                }
            }
            Self::Connect {
                path,
                endpoint,
                source,
            } => write!(
                f,
                "failed to connect to subc endpoint {endpoint} from '{}': {source}",
                path.display()
            ),
            Self::Auth {
                path,
                endpoint,
                source,
            } => write!(
                f,
                "failed to authenticate to subc endpoint {endpoint} from '{}': {source}",
                path.display()
            ),
            Self::Closed => write!(f, "consumer closed"),
        }
    }
}

impl Error for ConsumerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Discovery { source } => Some(source),
            Self::ConnectionFile { source, .. } => Some(source),
            Self::Connect { source, .. } => Some(source),
            Self::Auth { source, .. } => Some(source),
            Self::NoEndpoint { .. } | Self::Closed => None,
        }
    }
}

/// Why [`super::SubcConsumer::reconnect`] did not restore the connection.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ReconnectError {
    /// The client stopped trying: it used all its attempts or met a failure
    /// that retrying can't fix. Every caller that joined the reconnect gets the
    /// same last error. The consumer stays usable: its next request, or another
    /// `reconnect()`, tries again.
    GaveUp { last_error: Arc<ConsumerError> },
    /// The consumer is closed, or the module that owns it is shutting down.
    Closed,
}

impl From<ConsumerError> for ReconnectError {
    fn from(error: ConsumerError) -> Self {
        match error {
            ConsumerError::Closed => Self::Closed,
            error => Self::GaveUp {
                last_error: Arc::new(error),
            },
        }
    }
}

impl fmt::Display for ReconnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GaveUp { last_error } => write!(f, "gave up reconnecting: {last_error}"),
            Self::Closed => write!(f, "consumer closed"),
        }
    }
}

impl Error for ReconnectError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::GaveUp { last_error } => Some(last_error.as_ref()),
            Self::Closed => None,
        }
    }
}
