use std::{
    error::Error,
    fmt, io,
    path::{Path, PathBuf},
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
