//! Requests to modules while the route to another one is still opening, and
//! requests whose own route ends before the answer, against a stand-in daemon
//! on a local socket.

use std::sync::atomic::{AtomicBool, Ordering};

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
use crate::computer::{Command, Event, ShareCall, NO_ANSWER};

/// The module whose route the stand-in opens only when the test says so.
const SLOW: &str = "insula";

type Writer = Arc<tokio::sync::Mutex<OwnedWriteHalf>>;

struct StandIn {
    connection_file: PathBuf,
    /// The module of each `route.open`, in order.
    opens: Arc<Mutex<Vec<String>>>,
    /// The method of each request that reached a module, in order.
    received: Arc<Mutex<Vec<String>>>,
    /// Makes the next of those requests end its route instead of answering.
    end_route: Arc<AtomicBool>,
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
        received: Arc::default(),
        end_route: Arc::default(),
        slow_asked: Arc::default(),
        open_slow: Arc::default(),
        _dir: dir,
    };
    tokio::spawn(serve(
        listener,
        connection,
        Arc::clone(&daemon.opens),
        Arc::clone(&daemon.received),
        Arc::clone(&daemon.end_route),
        Arc::clone(&daemon.slow_asked),
        Arc::clone(&daemon.open_slow),
    ));
    daemon
}

async fn serve(
    listener: TcpListener,
    connection: ConnectionInfo,
    opens: Arc<Mutex<Vec<String>>>,
    received: Arc<Mutex<Vec<String>>>,
    end_route: Arc<AtomicBool>,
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
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            let method = body["method"].as_str().unwrap().to_string();
            received.lock().unwrap().push(method);
            if end_route.swap(false, Ordering::SeqCst) {
                reply(&writer, &frame, FrameType::Goodbye, Vec::new()).await;
            } else {
                reply(&writer, &frame, FrameType::Response, b"{}".to_vec()).await;
            }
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
            // The connection ends before the answer.
            ClientControlRequest::SupervisorRestart { .. } => return,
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

/// Gives `command` a route that ends as soon as the request is there; a new
/// route would answer at once. Returns what the app hears, and the requests
/// that reached the module.
async fn with_the_answer_lost(
    daemon: &StandIn,
    shared: &Arc<Shared>,
    command: Command,
) -> (Event, Vec<String>) {
    let (tx, mut events) = mpsc::unbounded_channel();
    let computer = crate::live::computer::Computer::new(
        Arc::new(DaemonCallosum(Arc::clone(shared))),
        Arc::new(move |event| {
            let _ = tx.send(event);
        }),
    );
    daemon.received.lock().unwrap().clear();
    daemon.end_route.store(true, Ordering::SeqCst);
    computer.run(command);
    let event = tokio::time::timeout(secs(5.0), events.recv())
        .await
        .expect("the command ends")
        .unwrap();
    let received = daemon.received.lock().unwrap().clone();
    (event, received)
}

#[tokio::test]
async fn a_command_whose_route_ends_before_the_answer_is_sent_once() {
    let daemon = stand_in().await;
    let (consumer, _) = connect(Some(&daemon.connection_file), CALL_TIMEOUT)
        .await
        .unwrap();
    let conn = Conn {
        consumer: Arc::new(consumer),
    };
    let shared = test_shared(State::empty("This computer"));
    *shared.conn.lock().unwrap() = Some(conn.clone());

    let confirm = Command::Confirm {
        window_id: 1,
        matches: true,
    };
    let (event, received) = with_the_answer_lost(&daemon, &shared, confirm).await;
    let Event::Confirmed { result, .. } = event else {
        panic!("another command's event")
    };
    assert_eq!(result.unwrap_err().code, NO_ANSWER);
    assert_eq!(received, ["callosum.pairing_computer_confirm"]);

    let share = Command::Sharing {
        ticket: 1,
        call: ShareCall {
            fingerprint: "02d449a31fbb267c8f352e9968a79e3e".into(),
            module: "motor".into(),
            share: "builds".into(),
            label: "Run builds".into(),
            enabled: true,
        },
    };
    let (event, received) = with_the_answer_lost(&daemon, &shared, share).await;
    let Event::Shared { result, .. } = event else {
        panic!("another command's event")
    };
    assert_eq!(result.unwrap_err().code, NO_ANSWER);
    assert_eq!(received, ["callosum.sharing_set"]);

    // A reading is sent again, on a new route.
    let read = Command::ReadRendezvous { ticket: 2 };
    let (_, received) = with_the_answer_lost(&daemon, &shared, read).await;
    assert_eq!(received, ["callosum.devices_read", "callosum.devices_read"]);
    conn.consumer.close().await;
}

#[tokio::test]
async fn a_restart_whose_answer_got_lost_is_not_called_refused() {
    let daemon = stand_in().await;
    let (consumer, _) = connect(Some(&daemon.connection_file), CALL_TIMEOUT)
        .await
        .unwrap();
    let shared = test_shared(State::empty("This computer"));
    *shared.conn.lock().unwrap() = Some(Conn {
        consumer: Arc::new(consumer),
    });
    let result = run_action(
        Arc::clone(&shared),
        ActionKind::Restart,
        "worker".into(),
        None,
    )
    .await;
    assert_eq!(result.detail, "worker: restart not confirmed");
}
