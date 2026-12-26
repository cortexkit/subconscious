//! Connects the gateway to the daemon, and a shim to the gateway.

use super::*;

/// What is known about a connection from its handshake.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DaemonLink {
    /// The daemon marks the frames that it wrote itself.
    pub(super) origin_trusted: bool,
    /// The daemon knows this connection as the gateway's own, so its routes
    /// carry no launch nonce.
    pub(super) proven: bool,
}

#[derive(Clone, Copy)]
pub(super) enum ConnectionService {
    /// The gateway, for a shim that starts.
    Gateway,
    /// The gateway, for a shim that was connected to it before. It tries again
    /// by itself, so a failure tells nobody what to do.
    GatewayAgain,
    /// The service, for the gateway. The service started the gateway, so when
    /// it is away, it restarts: nobody has stopped it.
    Daemon,
}

impl ConnectionService {
    /// What to tell when there is no connection file. The gateway leaves its
    /// file behind when it ends, so without one it hasn't run here, at least
    /// since the computer started.
    fn no_file(self) -> String {
        self.diagnostic(GATEWAY_UNAVAILABLE_MESSAGE)
    }

    /// What to tell when nobody listens at the address in the file. That is the
    /// same during a restart as after a person stopped the service.
    fn refused(self) -> String {
        self.diagnostic(GATEWAY_NO_ANSWER_MESSAGE)
    }

    fn diagnostic(self, gateway_message: &str) -> String {
        match self {
            Self::Gateway => {
                // Shim hosts may only surface stderr, not the gateway's log file.
                eprintln!("subc-mcp: {gateway_message}");
                format!("{gateway_message} ")
            }
            Self::GatewayAgain => String::new(),
            Self::Daemon => format!("{NO_ANSWER_MESSAGE} "),
        }
    }
}

pub(super) async fn connect_authenticated(
    connection_file_path: &Path,
    service: ConnectionService,
) -> Result<TcpStream> {
    let (stream, _) = connect_authenticated_with_origin(connection_file_path, service).await?;
    Ok(stream)
}

/// A connection for the tool calls that the daemon knows as the gateway's own,
/// if the gateway was started with a registration channel.
pub(super) async fn connect_to_daemon(
    connection_file_path: &Path,
) -> Result<(TcpStream, DaemonLink)> {
    let (mut stream, origin_trusted) =
        connect_authenticated_with_origin(connection_file_path, ConnectionService::Daemon).await?;
    let proven = subc_client_rs::registration::prove_connection(&mut stream, AUTH_DEADLINE)
        .await
        .map_err(|source| {
            other_error(format!(
                "the service didn't accept the gateway's connection as its own: {source}"
            ))
        })?;
    Ok((
        stream,
        DaemonLink {
            origin_trusted,
            proven,
        },
    ))
}

async fn connect_authenticated_with_origin(
    connection_file_path: &Path,
    service: ConnectionService,
) -> Result<(TcpStream, bool)> {
    let conn = connection_file::read_for_client(connection_file_path).map_err(|source| {
        let recovery = if matches!(&source, connection_file::ConnectionFileError::Io { source, .. } if source.kind() == stdio::ErrorKind::NotFound) {
            service.no_file()
        } else {
            String::new()
        };
        other_error(format!(
            "{recovery}failed to read connection file {}: {source}",
            connection_file_path.display()
        ))
    })?;
    let endpoint = conn.endpoints.first().ok_or_else(|| {
        other_error(format!(
            "connection file {} has no endpoints",
            connection_file_path.display()
        ))
    })?;
    let endpoint_label = format!("{}:{}", endpoint.host, endpoint.port);
    let ip: IpAddr = endpoint.host.parse().map_err(|source| {
        other_error(format!(
            "connection file {} endpoint {endpoint_label} is not an IP address: {source}",
            connection_file_path.display()
        ))
    })?;
    if !ip.is_loopback() {
        return Err(other_error(format!(
            "connection file {} endpoint {endpoint_label} is not a loopback address",
            connection_file_path.display()
        )));
    }
    let mut stream = TcpStream::connect(SocketAddr::new(ip, endpoint.port))
        .await
        .map_err(|source| {
            let recovery = if source.kind() == stdio::ErrorKind::ConnectionRefused {
                service.refused()
            } else {
                String::new()
            };
            other_error(format!(
                "{recovery}failed to connect to {} from {}: {source}",
                endpoint_label,
                connection_file_path.display()
            ))
        })?;
    // Otherwise the system can hold back the request after the handshake.
    let _ = stream.set_nodelay(true);
    authenticate_client(&mut stream, &conn, AUTH_DEADLINE)
        .await
        .map_err(|source| {
            other_error(format!(
                "failed to authenticate to {} from {}: {source}",
                endpoint_label,
                connection_file_path.display()
            ))
        })?;
    // Authentication checked the connected daemon's id against this file.
    // Retain its version now: a replacement file may name a different daemon.
    let daemon_origin_trusted = subc_client_rs::consumer::trusts_daemon_origin(&conn.daemon_ver);
    Ok((stream, daemon_origin_trusted))
}
