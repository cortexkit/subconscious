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

pub(super) fn tool_call(subc: &SubcClient, route: RouteHandle, body: Vec<u8>) -> SubcFrame {
    let corr = subc.next_corr().unwrap();
    subc.build_route_frame(FrameType::Request, data_flags(), route, corr, body)
        .unwrap()
}

/// An open route to a module, as `route.open` leaves it.
pub(super) async fn install(subc: &SubcClient, channel: u16) -> RouteHandle {
    let route = subc.route_handle(channel, 1);
    let session = Arc::new(RelaySession::new("session".to_owned()));
    subc.relay().install_route(route, session).await.unwrap();
    route
}

/// Sends calls until the socket and the queue take no more. The service
/// must not be reading.
pub(super) async fn fill_the_queue(
    subc: &SubcClient,
    route: RouteHandle,
) -> Vec<mpsc::Receiver<SubcReply>> {
    let connection = subc.connection();
    let mut accepted = Vec::new();
    loop {
        while connection.tx.capacity() > 0 {
            assert!(accepted.len() < 1000, "the queue never fills up");
            let call = tool_call(subc, route, vec![b' '; 4096]);
            accepted.push(subc.request_route_frames(route, call).await.unwrap());
        }
        // The writer takes what still fits in the socket.
        time::sleep(Duration::from_millis(1)).await;
        if connection.tx.capacity() == 0 {
            return accepted;
        }
    }
}
