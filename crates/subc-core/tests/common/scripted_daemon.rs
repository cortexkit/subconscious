use cortexkit_test_support::ScratchDir;
use std::{future::pending, process, time::Duration};

use subc_control::{ClientControlRequest, ClientControlResponse, SupervisorHealthReports};
use subc_daemon::{read_frame, write_frame, Frame};
use subc_protocol::{FrameType, RouteTarget, PROTOCOL_VERSION};
use subc_transport::{
    authenticate_server, generate_daemon_id, generate_key, write_atomic, AuthError, AuthStage,
    ConnectionInfo, Endpoint, SCHEMA_VERSION,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// Authenticated wire stub for deadline/no-reply tests that a correct real
/// daemon cannot serve deterministically.
pub struct ScriptedDaemon {
    pub connection_file_path: std::path::PathBuf,
    _temp_dir: ScratchDir,
    task: JoinHandle<()>,
}

pub struct ScriptedControlStep {
    pub expected: ClientControlRequest,
    pub action: ScriptedControlAction,
}

pub enum ScriptedControlAction {
    Reply(Box<ClientControlResponse>),
    ReplyHealthReports(SupervisorHealthReports),
    Error(subc_protocol::ErrorBody),
    RouteUnary {
        request: serde_json::Value,
        reply: Result<serde_json::Value, subc_protocol::ErrorBody>,
    },
    NeverReply,
    Close,
}

impl ScriptedDaemon {
    pub async fn assert_complete(&mut self) {
        tokio::time::timeout(Duration::from_secs(10), &mut self.task)
            .await
            .expect("ck sends every scripted request")
            .expect("scripted sessions complete without mismatches");
    }

    pub async fn start(name: &str, steps: Vec<ScriptedControlStep>) -> Self {
        Self::start_sessions(name, vec![steps]).await
    }

    pub async fn start_sessions(name: &str, sessions: Vec<Vec<ScriptedControlStep>>) -> Self {
        Self::start_inner(name, sessions.into_iter(), false, false, &[]).await
    }

    /// Refuse probes for absent modules without consuming a scripted session.
    pub async fn start_sessions_without_modules(
        name: &str,
        sessions: Vec<Vec<ScriptedControlStep>>,
        absent: &'static [&'static str],
    ) -> Self {
        Self::start_inner(name, sessions.into_iter(), false, false, absent).await
    }

    /// [`Self::start_sessions`] by a service that is older than `updates.status`.
    /// It refuses that request on a connection of its own, which isn't one of
    /// the scripted sessions.
    pub async fn start_sessions_before_update_checks(
        name: &str,
        sessions: Vec<Vec<ScriptedControlStep>>,
    ) -> Self {
        Self::start_inner(name, sessions.into_iter(), false, true, &[]).await
    }

    /// Serve the same script for each connection until the fixture is dropped.
    pub async fn start_repeating(
        name: &str,
        session: impl FnMut() -> Vec<ScriptedControlStep> + Send + 'static,
    ) -> Self {
        Self::start_inner(name, std::iter::repeat_with(session), false, false, &[]).await
    }

    /// Lifecycle requests can wait for a drain while another connection reads progress.
    ///
    /// `ck` reads progress four times a second, so on a slow computer it reads
    /// more often than the script says. After its script, a session answers the
    /// same requests again with its last replies until `ck` closes it.
    pub async fn start_concurrent_sessions(
        name: &str,
        sessions: Vec<Vec<ScriptedControlStep>>,
    ) -> Self {
        Self::start_inner(name, sessions.into_iter(), true, false, &[]).await
    }

    async fn start_inner(
        name: &str,
        sessions: impl Iterator<Item = Vec<ScriptedControlStep>> + Send + 'static,
        concurrent: bool,
        refuse_update_checks: bool,
        absent: &'static [&'static str],
    ) -> Self {
        let temp_dir = ScratchDir::new(name);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("scripted daemon binds");
        let port = listener
            .local_addr()
            .expect("scripted daemon address")
            .port();
        let connection_file_path = temp_dir.join("subc-conn.json");
        let connection = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: std::net::Ipv4Addr::LOCALHOST.to_string(),
                port,
            }],
            key: generate_key().expect("scripted daemon key"),
            daemon_id: generate_daemon_id().expect("scripted daemon id"),
            pid: process::id(),
            daemon_ver: "scripted-test-daemon".to_string(),
        };
        write_atomic(&connection_file_path, &connection).expect("scripted connection file");

        let task = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            let mut greetings = tokio::task::JoinSet::new();
            for steps in sessions {
                let (mut stream, mut first) = loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let (stream, _) = accepted.expect("ck connects");
                            let greeting = greet(stream, connection.clone(), refuse_update_checks, absent);
                            if concurrent {
                                // One connection can wait before its first request
                                // while `ck` already opens the next one.
                                greetings.spawn(greeting);
                            } else if let Some(session) = greeting.await {
                                break session;
                            }
                        }
                        Some(greeted) = greetings.join_next() => {
                            if let Some(session) = greeted.expect("a scripted greeting") {
                                break session;
                            }
                        }
                    }
                };
                let session = async move {
                    let mut answered = Vec::new();
                    for step in steps {
                        let request_frame = match first.take() {
                            Some(frame) => frame,
                            None => read_frame(&mut stream)
                                .await
                                .expect("scripted request frame is valid")
                                .expect("ck keeps scripted connection open"),
                        };
                        assert_eq!(request_frame.header.channel, 0);
                        assert_eq!(request_frame.header.ty, FrameType::Request);
                        let request: ClientControlRequest =
                            serde_json::from_slice(&request_frame.body)
                                .expect("scripted request body decodes");
                        assert_eq!(request, step.expected);

                        match step.action {
                            ScriptedControlAction::Reply(response) => {
                                reply(&mut stream, &request_frame, &response).await;
                                answered.push((step.expected, response));
                            }
                            ScriptedControlAction::ReplyHealthReports(response) => {
                                reply(&mut stream, &request_frame, &response).await;
                            }
                            ScriptedControlAction::NeverReply => pending::<()>().await,
                            ScriptedControlAction::Close => return,
                            ScriptedControlAction::Error(error) => {
                                let response = Frame::build_with_version(
                                    request_frame.header.ver,
                                    FrameType::Error,
                                    request_frame.header.flags,
                                    0,
                                    0,
                                    request_frame.header.corr,
                                    serde_json::to_vec(&error).expect("scripted error serializes"),
                                )
                                .expect("scripted error frame builds");
                                write_frame(&mut stream, &response)
                                    .await
                                    .expect("scripted error writes");
                                stream.flush().await.expect("scripted error flushes");
                            }
                            ScriptedControlAction::RouteUnary { request, reply } => {
                                let (channel, epoch) = (42, 7);
                                let open = ClientControlResponse::RouteOpen {
                                    route_channel: channel,
                                    route_epoch: epoch,
                                    request_window: Some(1),
                                    watch_window: None,
                                };
                                let response = Frame::build_with_version(
                                    request_frame.header.ver,
                                    FrameType::Response,
                                    request_frame.header.flags,
                                    0,
                                    0,
                                    request_frame.header.corr,
                                    serde_json::to_vec(&open).unwrap(),
                                )
                                .unwrap();
                                write_frame(&mut stream, &response).await.unwrap();
                                let frame = read_frame(&mut stream).await.unwrap().unwrap();
                                assert_eq!(frame.header.ty, FrameType::Request);
                                assert_eq!(
                                    (frame.header.channel, frame.header.epoch),
                                    (channel, epoch)
                                );
                                assert_eq!(
                                    serde_json::from_slice::<serde_json::Value>(&frame.body)
                                        .unwrap(),
                                    request
                                );
                                let (kind, body) = match reply {
                                    Ok(body) => {
                                        (FrameType::Response, serde_json::to_vec(&body).unwrap())
                                    }
                                    Err(body) => {
                                        (FrameType::Error, serde_json::to_vec(&body).unwrap())
                                    }
                                };
                                let response = Frame::build_with_version(
                                    frame.header.ver,
                                    kind,
                                    frame.header.flags,
                                    channel,
                                    epoch,
                                    frame.header.corr,
                                    body,
                                )
                                .unwrap();
                                write_frame(&mut stream, &response).await.unwrap();
                                let goodbye = read_frame(&mut stream).await.unwrap().unwrap();
                                assert_eq!(goodbye.header.ty, FrameType::Goodbye);
                                assert_eq!(
                                    (goodbye.header.channel, goodbye.header.epoch),
                                    (channel, epoch)
                                );
                            }
                        }
                    }
                    if !concurrent {
                        return;
                    }
                    while let Ok(Some(request_frame)) = read_frame(&mut stream).await {
                        let request: ClientControlRequest =
                            serde_json::from_slice(&request_frame.body)
                                .expect("repeated request body decodes");
                        let (_, response) = answered
                            .iter()
                            .rfind(|(expected, _)| *expected == request)
                            .expect("ck repeats only scripted requests");
                        reply(&mut stream, &request_frame, response).await;
                    }
                };
                if concurrent {
                    tasks.spawn(session);
                } else {
                    session.await;
                }
            }
            while let Some(result) = tasks.join_next().await {
                result.expect("scripted session completes");
            }
        });

        Self {
            connection_file_path,
            _temp_dir: temp_dir,
            task,
        }
    }
}

impl Drop for ScriptedDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn asks_for_updates(frame: &Frame) -> bool {
    serde_json::from_slice::<serde_json::Value>(&frame.body)
        .is_ok_and(|request| request["op"] == subc_control::ops::UPDATES_STATUS)
}

/// Authenticate a connection and read its first request. `None` when it isn't one
/// of the scripted sessions.
async fn greet(
    mut stream: TcpStream,
    connection: ConnectionInfo,
    refuse_update_checks: bool,
    absent: &[&str],
) -> Option<(TcpStream, Option<Frame>)> {
    match authenticate_server(
        &mut stream,
        &connection.key,
        &connection.daemon_id,
        &connection.daemon_ver,
        Duration::from_secs(2),
    )
    .await
    {
        Ok(_) => {}
        // `ck` may first open a bare TCP connection to check that something
        // listens (connection-file discovery does this when more than one
        // candidate file exists, as on a shared CI runner). Such a probe closes
        // before its ClientHello.
        Err(AuthError::UnexpectedEof {
            stage: AuthStage::ClientHello,
            actual: 0,
            ..
        }) => return None,
        Err(error) => panic!("ck authenticates: {error:?}"),
    }
    let first = read_frame(&mut stream).await.expect("a valid first frame");
    match first {
        Some(frame)
            if asks_whether_held(&frame)
                || (refuse_update_checks && asks_for_updates(&frame))
                || (!absent.is_empty() && asks_for_absent_module(&frame, absent)) =>
        {
            refuse_unknown(&mut stream, &frame).await;
            if asks_whether_held(&frame) {
                // The client that asks this connects again when it loses the
                // connection, so `ck` has to be the one that closes it.
                while let Ok(Some(_)) = read_frame(&mut stream).await {}
            }
            None
        }
        first => Some((stream, first)),
    }
}

fn asks_for_absent_module(frame: &Frame, absent: &[&str]) -> bool {
    match serde_json::from_slice::<ClientControlRequest>(&frame.body) {
        Ok(ClientControlRequest::SupervisorHealthProbe { module_id })
        | Ok(ClientControlRequest::RouteOpen {
            target: RouteTarget::ManagementSurface { module_id },
            ..
        }) => absent.contains(&module_id.as_str()),
        _ => false,
    }
}

/// Many commands ask this on a connection of its own before their work. The
/// scripted service is like one from before that question.
fn asks_whether_held(frame: &Frame) -> bool {
    serde_json::from_slice::<serde_json::Value>(&frame.body)
        .is_ok_and(|request| request["op"] == subc_control::machine::STATUS)
}

async fn refuse_unknown(stream: &mut TcpStream, request: &Frame) {
    let body = serde_json::json!({"code": "unknown_control_op", "message": "not supported"});
    let response = Frame::build_with_version(
        request.header.ver,
        FrameType::Error,
        request.header.flags,
        0,
        0,
        request.header.corr,
        serde_json::to_vec(&body).expect("scripted refusal serializes"),
    )
    .expect("scripted refusal frame builds");
    // The other side may be gone already.
    let _ = write_frame(stream, &response).await;
    let _ = stream.flush().await;
}

async fn reply(stream: &mut TcpStream, request: &Frame, body: &impl serde::Serialize) {
    let response = Frame::build_with_version(
        request.header.ver,
        FrameType::Response,
        request.header.flags,
        0,
        0,
        request.header.corr,
        serde_json::to_vec(body).expect("scripted response serializes"),
    )
    .expect("scripted response frame builds");
    write_frame(stream, &response)
        .await
        .expect("scripted response writes");
    stream.flush().await.expect("scripted response flushes");
}

/// Answers every `server.describe` on every connection with a fixed JSON
/// body, sent as it is. The typed response can only carry fields
/// `subc_control` knows, so a test that needs a describe reply with a field
/// the daemon doesn't send yet uses this. Any other request closes the
/// connection.
pub struct ScriptedDescribeDaemon {
    pub connection_file_path: std::path::PathBuf,
    _temp_dir: ScratchDir,
    task: JoinHandle<()>,
}

impl ScriptedDescribeDaemon {
    /// `daemon_ver` is written to the connection file, which is where `ck
    /// daemon` reads the version it prints.
    pub async fn start(name: &str, daemon_ver: &str, describe: serde_json::Value) -> Self {
        let temp_dir = ScratchDir::new(name);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("scripted daemon binds");
        let port = listener
            .local_addr()
            .expect("scripted daemon address")
            .port();
        let connection_file_path = temp_dir.join("subc-conn.json");
        let connection = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: std::net::Ipv4Addr::LOCALHOST.to_string(),
                port,
            }],
            key: generate_key().expect("scripted daemon key"),
            daemon_id: generate_daemon_id().expect("scripted daemon id"),
            pid: process::id(),
            daemon_ver: daemon_ver.to_string(),
        };
        write_atomic(&connection_file_path, &connection).expect("scripted connection file");
        let body = serde_json::to_vec(&describe).expect("describe serializes");

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let connection = connection.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    if authenticate_server(
                        &mut stream,
                        &connection.key,
                        &connection.daemon_id,
                        &connection.daemon_ver,
                        Duration::from_secs(2),
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                    while let Ok(Some(request)) = read_frame(&mut stream).await {
                        let describe =
                            serde_json::from_slice::<ClientControlRequest>(&request.body)
                                .is_ok_and(|request| {
                                    matches!(request, ClientControlRequest::ServerDescribe {})
                                });
                        if request.header.channel != 0 || !describe {
                            return;
                        }
                        let response = Frame::build_with_version(
                            request.header.ver,
                            FrameType::Response,
                            request.header.flags,
                            0,
                            0,
                            request.header.corr,
                            body.clone(),
                        )
                        .expect("scripted response frame builds");
                        if write_frame(&mut stream, &response).await.is_err()
                            || stream.flush().await.is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        Self {
            connection_file_path,
            _temp_dir: temp_dir,
            task,
        }
    }
}

impl Drop for ScriptedDescribeDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Sends one control request to the daemon named by `connection_file` and
/// returns its reply body as JSON, every field kept, the way a client that
/// reads the raw reply sees it.
pub async fn raw_control(
    connection_file: &std::path::Path,
    request: &ClientControlRequest,
) -> serde_json::Value {
    let connection =
        subc_transport::read_for_client(connection_file).expect("readable connection file");
    let endpoint = connection.endpoints.first().expect("an endpoint");
    let mut stream = tokio::net::TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .expect("daemon accepts");
    subc_transport::authenticate_client(&mut stream, &connection, Duration::from_secs(2))
        .await
        .expect("client authenticates");
    let frame = Frame::build(
        FrameType::Request,
        subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false),
        0,
        0,
        1,
        serde_json::to_vec(request).expect("request serializes"),
    )
    .expect("request frame builds");
    write_frame(&mut stream, &frame)
        .await
        .expect("request writes");
    stream.flush().await.expect("request flushes");
    let reply = read_frame(&mut stream)
        .await
        .expect("reply frame is valid")
        .expect("daemon replies");
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "control request refused: {}",
        String::from_utf8_lossy(&reply.body)
    );
    serde_json::from_slice(&reply.body).expect("reply body is JSON")
}
