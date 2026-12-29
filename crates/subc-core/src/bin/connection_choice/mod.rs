//! Which daemon `ck` talks to when no connection file is named.
//!
//! A daemon that crashed can leave its connection file in a directory the
//! next daemon no longer writes to, ahead of the live daemon's file in the
//! discovery order. Discovery passes over such a file when nothing listens
//! at its endpoint and says so, except for the installed daemon's run-dir
//! file, which takes precedence over the temporary fallback. A file whose
//! daemon answers but fails the identity check is never passed over: the
//! error names the other files so the operator can choose one with `--subc`.

use std::{
    collections::BTreeSet,
    io::IsTerminal as _,
    path::{Path, PathBuf},
    pin::pin,
};

use subc_transport::{connection_file, AuthError, ConnectionInfo};

use super::{
    authenticate_client, modules_array, supervisor_list, time, CkClient, CkError,
    ResolvedConnection, AUTH_DEADLINE, AUTH_NOTICE, CONNECT_TIMEOUT,
};
use std::net::{IpAddr, SocketAddr};
use tokio::net::TcpStream;

pub(super) fn discover_connection_file(
    override_path: Option<&Path>,
) -> Result<ResolvedConnection, CkError> {
    discover(override_path, true)
}

pub(super) fn discover_connection_file_quiet(
    override_path: Option<&Path>,
) -> Result<ResolvedConnection, CkError> {
    discover(override_path, false)
}

fn discover(override_path: Option<&Path>, warn: bool) -> Result<ResolvedConnection, CkError> {
    let found = connection_file::discover_reachable(override_path).map_err(CkError::from)?;
    if warn {
        for stale in &found.stale {
            eprintln!(
                "warning: skipped stale connection file {}: nothing is listening at its endpoint; using {}",
                stale.display(),
                found.discovered.path.display()
            );
        }
    }
    Ok(ResolvedConnection {
        path: found.discovered.path,
        info: found.discovered.info,
        others: found.others,
    })
}

pub(super) async fn fetch_supervised_roster(
    subc: Option<&Path>,
) -> Result<BTreeSet<String>, String> {
    supervised_roster(subc, discover_connection_file)
        .await
        .map(|roster| roster.modules)
}

pub(super) async fn fetch_supervised_roster_quiet(
    subc: Option<&Path>,
) -> Result<BTreeSet<String>, String> {
    supervised_roster(subc, discover_connection_file_quiet)
        .await
        .map(|roster| roster.modules)
}

#[derive(Default)]
pub(super) struct SupervisedRoster {
    pub modules: BTreeSet<String>,
    pub configured_off: BTreeSet<String>,
    pub temporarily_off: BTreeSet<String>,
}

pub(super) async fn supervised_roster(
    subc: Option<&Path>,
    discover: fn(Option<&Path>) -> Result<ResolvedConnection, CkError>,
) -> Result<SupervisedRoster, String> {
    #[cfg(feature = "test-support")]
    {
        if let Some(reason) = std::env::var_os("CK_TEST_DAEMON_UNREACHABLE") {
            return Err(reason.to_string_lossy().into_owned());
        }
        if let Some(modules) = std::env::var_os("CK_TEST_SETUP_MODULES") {
            return Ok(SupervisedRoster {
                modules: modules
                    .to_string_lossy()
                    .split(',')
                    .filter(|m| !m.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
                ..SupervisedRoster::default()
            });
        }
    }

    let resolved = discover(subc).map_err(|error| error.to_string())?;
    let mut client = CkClient::connect(resolved)
        .await
        .map_err(|error| error.to_string())?;
    let value = supervisor_list(&mut client)
        .await
        .map_err(|error| error.to_string())?;
    Ok(roster_from_list(&value))
}

fn roster_from_list(value: &serde_json::Value) -> SupervisedRoster {
    let mut roster = SupervisedRoster::default();
    for row in modules_array(value) {
        let Some(id) = row["module_id"].as_str() else {
            continue;
        };
        roster.modules.insert(id.into());
        if subc_core::setup::module_is_switched_off(row) {
            if row["configured_enabled"].as_bool() == Some(false) {
                roster.configured_off.insert(id.into());
            } else {
                roster.temporarily_off.insert(id.into());
            }
        }
    }
    roster
}

/// Connects to the service. The system may otherwise hold back the first request
/// until the service has confirmed the last message of the handshake, about 40 ms.
/// A socket that can't take the option still works, only slower.
pub(super) async fn connect_tcp(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect(addr).await?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Waits up to [`AUTH_DEADLINE`] for a busy service, and tells a person so.
async fn authenticate_patiently(
    stream: &mut TcpStream,
    info: &ConnectionInfo,
) -> Result<(), AuthError> {
    let mut answer = pin!(authenticate_client(stream, info, AUTH_DEADLINE));
    if let Ok(result) = time::timeout(AUTH_NOTICE, &mut answer).await {
        return result;
    }
    if std::io::stderr().is_terminal() {
        eprintln!("The CortexKit service is busy. Waiting for its answer…");
    }
    answer.await
}

impl CkClient {
    pub(super) async fn connect(resolved: ResolvedConnection) -> Result<Self, CkError> {
        let endpoint = resolved
            .info
            .endpoints
            .first()
            .ok_or_else(|| CkError::Connection {
                path: resolved.path.clone(),
                source: "connection file has no endpoints".to_string(),
            })?;
        let ip: IpAddr = endpoint.host.parse().map_err(|_| CkError::Connection {
            path: resolved.path.clone(),
            source: format!("endpoint host is not an IP: {}", endpoint.host),
        })?;
        let addr = SocketAddr::new(ip, endpoint.port);
        let mut stream = match time::timeout(CONNECT_TIMEOUT, connect_tcp(addr)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(source)) => {
                return Err(CkError::Connection {
                    path: resolved.path,
                    source: format!("connect {addr}: {source}"),
                })
            }
            Err(_) => {
                return Err(CkError::Connection {
                    path: resolved.path,
                    source: format!("connect {addr}: timed out after {CONNECT_TIMEOUT:?}"),
                })
            }
        };
        authenticate_patiently(&mut stream, &resolved.info)
            .await
            .map_err(|source| CkError::Connection {
                path: resolved.path.clone(),
                source: tcp_authentication_failure(source, &resolved.others),
            })?;

        Ok(Self {
            path: resolved.path,
            info: resolved.info,
            stream: Box::new(stream),
            next_corr: 1,
        })
    }
}

/// [`authentication_failure`] for the TCP handshake most commands use.
pub(super) fn tcp_authentication_failure(
    error: impl std::fmt::Display,
    others: &[PathBuf],
) -> String {
    authentication_failure("authenticate", error, others)
}

/// The reason given when the chosen daemon fails the identity check, naming
/// any other connection files discovery found but did not try.
pub(super) fn authentication_failure(
    what: &str,
    error: impl std::fmt::Display,
    others: &[PathBuf],
) -> String {
    if others.is_empty() {
        return format!("{what}: {error}");
    }
    let others = others
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{what}: {error}; another connection file exists at {others}, which ck does not try after a failed identity check; pass --subc <file> to choose the CortexKit service"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requests_to_the_service_are_sent_without_delay() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = connect_tcp(listener.local_addr().unwrap()).await.unwrap();
        assert!(stream.nodelay().unwrap());
    }

    #[test]
    fn an_identity_failure_names_the_files_not_tried() {
        let lone = authentication_failure("authenticate", "bad proof", &[]);
        assert_eq!(lone, "authenticate: bad proof");
        let named = authentication_failure(
            "authenticate",
            "bad proof",
            &[PathBuf::from("/tmp/subc-501.connection.json")],
        );
        assert!(
            named.starts_with("authenticate: bad proof; another connection file exists at /tmp/subc-501.connection.json"),
            "{named}"
        );
        assert!(named.contains("--subc"), "{named}");
    }
}
