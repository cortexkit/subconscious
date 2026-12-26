//! Requests to modules while the route to another one is still opening, against
//! a stand-in daemon on a local socket.

use cortexkit_test_support::ScratchDir;
use subc_control::{ClientControlRequest, ClientControlResponse};
use subc_protocol::{Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_server, generate_daemon_id, generate_key, read_frame, write_atomic, write_frame,
    ConnectionInfo, Endpoint, SCHEMA_VERSION,
};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpListener;

use super::tests::test_shared;
use super::*;

/// The module whose route the stand-in opens only when the test says so.
const SLOW: &str = "insula";

type Writer = Arc<tokio::sync::Mutex<OwnedWriteHalf>>;

struct StandIn {
    connection_file: PathBuf,
    /// The module of each `route.open`, in order.
    opens: Arc<Mutex<Vec<String>>>,
    slow_asked: Arc<Notify>,
    open_slow: Arc<Notify>,
    _dir: ScratchDir,
}

async fn stand_in() -> StandIn {
    let dir = ScratchDir::new("ck-ui-module-routes");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connection = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: generate_key().unwrap(),
        daemon_id: generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "0.39.0".into(),
    };
    let connection_file = dir.join("subc-conn.json");
    write_atomic(&connection_file, &connection).unwrap();
    let daemon = StandIn {
        connection_file,
        opens: Arc::default(),
        slow_asked: Arc::default(),
        open_slow: Arc::default(),
        _dir: dir,
    };
    tokio::spawn(serve(
        listener,
        connection,
        Arc::clone(&daemon.opens),
        Arc::clone(&daemon.slow_asked),
        Arc::clone(&daemon.open_slow),
    ));
    daemon
}

async fn serve(
    listener: TcpListener,
    connection: ConnectionInfo,
    opens: Arc<Mutex<Vec<String>>>,
    slow_asked: Arc<Notify>,
    open_slow: Arc<Notify>,
) {
    let (mut stream, _) = listener.accept().await.unwrap();
    authenticate_server(
        &mut stream,
        &connection.key,
        &connection.daemon_id,
        &connection.daemon_ver,
        secs(5.0),
    )
    .await
    .unwrap();
    let (mut reader, writer) = stream.into_split();
    let writer: Writer = Arc::new(tokio::sync::Mutex::new(writer));
    while let Ok(Some(frame)) = read_frame(&mut reader).await {
        if frame.header.ty == FrameType::Ping {
            reply(&writer, &frame, FrameType::Pong, Vec::new()).await;
        }
        if frame.header.ty != FrameType::Request {
            continue;
        }
        if frame.header.channel != 0 {
            reply(&writer, &frame, FrameType::Response, b"{}".to_vec()).await;
            continue;
        }
        let body = match serde_json::from_slice(&frame.body).unwrap() {
            ClientControlRequest::ServerDescribe {} => serde_json::to_vec(&json!({
                "op": "server.describe",
                "protocol_ver": 1,
                "subc_ops": [],
                "capabilities": [],
                "connected_clients": 1
            })),
            ClientControlRequest::RouteOpen {
                target: RouteTarget::ManagementSurface { module_id },
                ..
            } => {
                let slow = module_id == SLOW;
                let route_channel = {
                    let mut opens = opens.lock().unwrap();
                    opens.push(module_id);
                    opens.len() as u16
                };
                let opened = serde_json::to_vec(&ClientControlResponse::RouteOpen {
                    request_window: None,
                    watch_window: None,
                    route_channel,
                    route_epoch: 1,
                });
                if slow {
                    slow_asked.notify_one();
                    let (writer, open_slow) = (Arc::clone(&writer), Arc::clone(&open_slow));
                    tokio::spawn(async move {
                        open_slow.notified().await;
                        reply(&writer, &frame, FrameType::Response, opened.unwrap()).await;
                    });
                    continue;
                }
                opened
            }
            other => panic!("unexpected request: {other:?}"),
        };
        reply(&writer, &frame, FrameType::Response, body.unwrap()).await;
    }
}

async fn reply(writer: &Writer, request: &Frame, ty: FrameType, body: Vec<u8>) {
    let header = &request.header;
    let frame = Frame::build_with_version(
        header.ver,
        ty,
        Flags::new(false, Priority::Interactive, false),
        header.channel,
        header.epoch,
        header.corr,
        body,
    )
    .unwrap();
    let mut writer = writer.lock().await;
    write_frame(&mut *writer, &frame).await.unwrap();
    writer.flush().await.unwrap();
}

#[tokio::test]
async fn a_module_whose_route_opens_slowly_holds_up_no_other_module() {
    let daemon = stand_in().await;
    let (consumer, _) = connect(Some(&daemon.connection_file), CALL_TIMEOUT)
        .await
        .unwrap();
    let conn = Conn {
        consumer: Arc::new(consumer),
    };
    let shared = test_shared(State::empty("This computer"));
    let call = |module: &'static str| module_call(&shared, &conn, module, "read", json!({}));

    call("broca").await.unwrap();
    let slow = async { tokio::join!(call(SLOW), call(SLOW)) };
    let others = async {
        daemon.slow_asked.notified().await;
        // Well within the five seconds an open may take.
        let answered = tokio::time::timeout(secs(2.0), async {
            // One module whose route is open, and one whose isn't yet.
            call("broca").await.unwrap();
            call("motor").await.unwrap();
        });
        answered.await.expect("the other modules answer meanwhile");
        daemon.open_slow.notify_one();
    };
    let ((first, second), ()) = tokio::join!(slow, others);
    first.unwrap();
    second.unwrap();
    // Two requests that waited for one module opened its route once, and an
    // open route is used again.
    assert_eq!(*daemon.opens.lock().unwrap(), ["broca", SLOW, "motor"]);
    conn.consumer.close().await;
}
