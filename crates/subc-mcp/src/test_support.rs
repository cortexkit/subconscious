//! What the unit tests of several modules need.

use super::*;
use tokio::io::DuplexStream;

/// A relay on a connection whose other end, the service, is played by the test.
pub(super) fn connect() -> (SubcClient, DuplexStream) {
    let (gateway, service) = tokio_io::duplex(1 << 16);
    let (events, _) = broadcast::channel(SUBC_EVENT_BUFFER);
    let connection = start_connection(gateway, events.clone());
    (SubcClient::with_connection(connection, events), service)
}

pub(super) fn start_connection(
    gateway: DuplexStream,
    events: broadcast::Sender<SubcEvent>,
) -> Arc<SubcConnection> {
    let (read_half, write_half) = tokio_io::split(gateway);
    SubcConnection::start_on(read_half, write_half, DaemonLink::default(), events, None).0
}
