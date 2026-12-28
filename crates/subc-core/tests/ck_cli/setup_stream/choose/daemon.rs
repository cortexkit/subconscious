use super::*;
use std::sync::{Arc, Mutex};
use subc_transport::connection_file;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, UnixListener},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
};

type Modules = Arc<Mutex<BTreeMap<String, bool>>>;

pub(super) struct RemovalPause {
    pub module: &'static str,
    pub reached: oneshot::Sender<()>,
    pub resume: oneshot::Receiver<()>,
}

pub(super) struct Daemon {
    _root: TempDir,
    pub connection: PathBuf,
    modules: Modules,
    task: JoinHandle<()>,
}

impl Daemon {
    pub async fn start(pause: Option<RemovalPause>) -> Self {
        let root = TempDir::new("choose-rpc");
        let socket = root.path().join("local.sock");
        let local = UnixListener::bind(&socket).unwrap();
        let tcp = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let info = connection_file::ConnectionInfo {
            schema: connection_file::SCHEMA_VERSION,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![connection_file::Endpoint {
                host: std::net::Ipv4Addr::LOCALHOST.to_string(),
                port: tcp.local_addr().unwrap().port(),
            }],
            key: connection_file::generate_key().unwrap(),
            daemon_id: connection_file::generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "scripted-test-daemon".into(),
        };
        let connection = root.path().join(connection_file::CONNECTION_FILE_NAME);
        connection_file::write_atomic_with_local_endpoint(
            &connection,
            &info,
            Some(&connection_file::LocalEndpoint::Unix { path: socket }),
        )
        .unwrap();
        let modules = Arc::new(Mutex::new(BTreeMap::from([
            ("aft".into(), true),
            ("insula".into(), true),
        ])));
        let task = tokio::spawn({
            let modules = modules.clone();
            let pause = Arc::new(Mutex::new(pause));
            async move {
                let mut sessions = JoinSet::new();
                loop {
                    // Setup changes modules over the owner-local socket; its status subprocesses
                    // can connect independently while a change is in flight.
                    tokio::select! {
                        local = local.accept() => {
                            sessions.spawn(serve(local.unwrap().0, info.clone(), modules.clone(), pause.clone()));
                        }
                        remote = tcp.accept() => {
                            sessions.spawn(serve(remote.unwrap().0, info.clone(), modules.clone(), pause.clone()));
                        }
                        Some(done) = sessions.join_next() => done.unwrap(),
                    }
                }
            }
        });
        Self {
            _root: root,
            connection,
            modules,
            task,
        }
    }

    pub fn enabled(&self, module: &str) -> bool {
        self.modules.lock().unwrap()[module]
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    info: connection_file::ConnectionInfo,
    modules: Modules,
    pause: Arc<Mutex<Option<RemovalPause>>>,
) {
    use subc_protocol::{Frame, FrameType};
    subc_transport::authenticate_server(
        &mut stream,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        TIMEOUT,
    )
    .await
    .unwrap();
    while let Some(frame) = subc_transport::read_frame(&mut stream).await.unwrap() {
        if frame.header.ty == FrameType::Goodbye {
            break;
        }
        let request: Value = serde_json::from_slice(&frame.body).unwrap();
        let module = request["module_id"].as_str().unwrap_or_default();
        let (authorize, no_approval) = no_module_approval();
        let reply = match request["op"].as_str().unwrap() {
            "supervisor.list" => {
                let rows = modules
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(id, enabled)| json!({"module_id":id,"enabled":enabled}))
                    .collect::<Vec<_>>();
                json!({"op":"supervisor.list","modules":rows})
            }
            "supervisor.provenance" => {
                assert!(modules.lock().unwrap().contains_key(module));
                json!({"op":"supervisor.provenance","modules":[{
                    "module_id":module,"daemon_observed":{"running_image":{"reason":"not_running"}},
                }]})
            }
            "supervisor.set_enabled" => {
                let enabled = request["enabled"].as_bool().unwrap();
                *modules.lock().unwrap().get_mut(module).unwrap() = enabled;
                let held = {
                    let mut pause = pause.lock().unwrap();
                    if !enabled && pause.as_ref().is_some_and(|p| p.module == module) {
                        pause.take()
                    } else {
                        None
                    }
                };
                if let Some(held) = held {
                    held.reached.send(()).unwrap();
                    held.resume.await.unwrap();
                }
                json!({"op":"supervisor.set_enabled","applied":true})
            }
            // Setup asks whether anything may run on this computer.
            "machine.status" => {
                let id = "0123456789abcdef0123456789abcdef";
                json!({"op":"machine.status","state":"ok","machine_id":id})
            }
            // Setup asks whether a restore is unfinished before it changes a program.
            "restore.status" => json!({"op":"restore.status","recent":[]}),
            // Setup asks whether the vault is locked before it changes anything.
            "supervisor.health_probe" => {
                assert_eq!(module, "claustrum");
                json!({"op":"supervisor.health_probe","module_id":module,"status":"ok"})
            }
            _ if request == authorize => no_approval,
            _ => panic!("unexpected choose fixture request: {request}"),
        };
        let reply = Frame::build_with_version(
            frame.header.ver,
            FrameType::Response,
            frame.header.flags,
            0,
            0,
            frame.header.corr,
            serde_json::to_vec(&reply).unwrap(),
        )
        .unwrap();
        subc_transport::write_frame(&mut stream, &reply)
            .await
            .unwrap();
    }
}
