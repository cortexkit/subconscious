use super::*;
use cortexkit_test_support::ScratchDir;

const FIXTURE: &str = "control::module_app_launch::windows::tests::pending_app_child";
const ID: &str = "0123456789abcdef0123456789abcdef";

#[test]
#[ignore = "started as a child process by the pending app tests"]
fn pending_app_child() {
    std::thread::sleep(Duration::from_secs(90));
}

#[test]
fn module_app_launch_floor_checks_resolved_roots_and_windows_aliases() {
    let root = ScratchDir::new("app-floor");
    let named = [
        ("user temp folder", root.join("tmp")),
        (
            "CortexKit data folder",
            root.join("Long Refused Folder Name"),
        ),
        ("CortexKit config folder", root.join("config")),
        ("CortexKit staging folder", root.join("stage")),
        ("requesting module data folder", root.join("requester")),
    ];
    let manager = PendingLaunches::open(root.join("pending"), named.to_vec()).unwrap();
    for (rule, directory) in &named {
        fs::create_dir(directory).unwrap();
        let path = directory.join("app.exe");
        fs::write(&path, "placeholder for a floor check").unwrap();
        let image = HeldImage::open(&path).unwrap();
        assert_eq!(
            manager.check_floor(&image),
            Err(("image_not_allowed", *rule))
        );
    }
    let allowed = root.join("Long Refused Folder Name Other");
    fs::create_dir(&allowed).unwrap();
    let allowed_image = allowed.join("app.exe");
    fs::write(&allowed_image, "not beneath data").unwrap();
    assert_eq!(
        manager.check_floor(&HeldImage::open(&allowed_image).unwrap()),
        Ok(())
    );
    let lower = named[1].1.join("app.exe");
    let upper = root.join("LONG REFUSED FOLDER NAME").join("APP.EXE");
    let verbatim = std::fs::canonicalize(&lower).unwrap();
    assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
    for path in [&upper, &verbatim] {
        assert_eq!(
            manager.check_floor(&HeldImage::open(path).unwrap()),
            Err(("image_not_allowed", "CortexKit data folder"))
        );
    }
    let short = pending_app::test_support::short_path(&verbatim).unwrap();
    if short
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .eq_ignore_ascii_case(named[1].1.file_name().unwrap())
    {
        eprintln!("skipping 8.3 alias assertion: this volume did not generate a short name for the fixture directory");
    } else {
        assert_eq!(
            manager.check_floor(&HeldImage::open(&short).unwrap()),
            Err(("image_not_allowed", "CortexKit data folder"))
        );
    }
    let junction = root.join("alias");
    let output = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/J"])
        .arg(&junction)
        .arg(&named[1].1)
        .output()
        .unwrap();
    assert!(output.status.success(), "mklink failed: {output:?}");
    let image = HeldImage::open(&junction.join("app.exe")).unwrap();
    assert_eq!(
        manager.check_floor(&image),
        Err(("image_not_allowed", "CortexKit data folder"))
    );
    drop(image);
    fs::remove_dir(junction).unwrap();
}

fn insert(manager: &PendingLaunches, connection: ConnectionId) -> Option<subc_os::Process> {
    insert_at(manager, connection, ID)
}

fn insert_at(
    manager: &PendingLaunches,
    connection: ConnectionId,
    id: &str,
) -> Option<subc_os::Process> {
    let exe = manager.dir.join(format!("fixture-{id}.exe"));
    fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let image = HeldImage::open(&exe).unwrap();
    let system = windows_spawn::system_locations().unwrap();
    let environment =
        crate::app_open::windows_app_environment(std::env::vars_os(), &system, &[]).unwrap();
    let result = PendingApp::create(
        &image,
        ["--ignored", "--exact", FIXTURE].map(OsStr::new),
        &environment,
        exe.parent().unwrap(),
    );
    let app = match result {
        Ok(app) => app,
        Err(error) if pending_app::test_support::report_blocked_breakaway(&error) => return None,
        Err(error) => panic!("could not create fixture app: {error}"),
    };
    let birth = app.birth();
    let process = subc_os::Process::open(birth.pid).unwrap().unwrap();
    let record = Record {
        launch_id: id.to_owned(),
        pid: birth.pid,
        creation_time: birth.creation_time,
        thread_id: birth.thread_id,
        thread_creation_time: birth.thread_creation_time,
        image: exe,
        requester: APP_LAUNCH_MODULE.to_owned(),
        route: connection.get(),
    };
    manager.write(&record).unwrap();
    manager.live.lock().unwrap().entries.insert(
        id.to_owned(),
        Arc::new(LiveLaunch {
            connection,
            pending: Mutex::new(Some(Pending { app, record })),
        }),
    );
    Some(process)
}

#[tokio::test]
async fn module_app_launch_deadline_reaps_pending_app_and_removes_record() {
    let root = ScratchDir::new("app-deadline");
    let manager = Arc::new(PendingLaunches::open(root.join("pending"), Vec::new()).unwrap());
    let connection = ConnectionId::new(1);
    let Some(process) = insert(&manager, connection) else {
        return;
    };
    assert!(!process.wait_for_exit(Duration::ZERO).unwrap());
    manager
        .schedule_deadline(connection, ID.to_owned(), Instant::now())
        .await
        .unwrap();
    assert!(process.wait_for_exit(Duration::ZERO).unwrap());
    assert!(!manager.path(ID).exists());
}

#[test]
fn module_app_launch_settle_requires_own_registration_and_durable_pending_entry() {
    let root = ScratchDir::new("app-settle");
    let manager = PendingLaunches::open(root.join("pending"), Vec::new()).unwrap();
    let connection = ConnectionId::new(1);
    let Some(process) = insert(&manager, connection) else {
        return;
    };
    assert_eq!(
        read_record(&manager.path(ID)).unwrap().route,
        connection.get()
    );
    let request = |outcome| AppLaunchSettled {
        launch_id: ID.to_owned(),
        outcome,
    };
    assert_eq!(
        manager.settle(ConnectionId::new(2), request(AppLaunchOutcome::Terminated)),
        Err(UNKNOWN_LAUNCH)
    );
    assert_eq!(
        manager.settle(connection, request(AppLaunchOutcome::Resumed)),
        Err(STATE_MISMATCH)
    );
    assert!(!process.wait_for_exit(Duration::ZERO).unwrap());
    manager
        .settle(connection, request(AppLaunchOutcome::Terminated))
        .unwrap();
    assert!(process.wait_for_exit(Duration::ZERO).unwrap());
    assert!(!manager.path(ID).exists());
}

#[test]
fn module_app_launch_startup_drops_records_from_a_closed_daemon() {
    let root = ScratchDir::new("app-sweep");
    let dir = root.join("pending");
    let manager = PendingLaunches::open(dir.clone(), Vec::new()).unwrap();
    let Some(process) = insert(&manager, ConnectionId::new(1)) else {
        return;
    };
    let path = manager.path(ID);
    assert!(path.exists());
    drop(manager);
    assert!(process.wait_for_exit(Duration::from_secs(5)).unwrap());
    let _next_daemon = PendingLaunches::open(dir, Vec::new()).unwrap();
    assert!(!path.exists());
}

#[test]
fn module_app_launch_graceful_shutdown_ends_suspended_and_releases_resumed_app() {
    const RESUMED_ID: &str = "1123456789abcdef0123456789abcdef";
    let root = ScratchDir::new("app-shutdown");
    let manager = PendingLaunches::open(root.join("pending"), Vec::new()).unwrap();
    let connection = ConnectionId::new(1);
    let Some(suspended) = insert(&manager, connection) else {
        return;
    };
    let Some(resumed) = insert_at(&manager, connection, RESUMED_ID) else {
        return;
    };
    let entry = manager.live.lock().unwrap().entries[RESUMED_ID].clone();
    pending_app::test_support::resume_fixture(&entry.pending.lock().unwrap().as_ref().unwrap().app)
        .unwrap();
    manager.shutdown();
    let records_cleared = !manager.path(ID).exists() && !manager.path(RESUMED_ID).exists();
    drop(manager);
    let stays_open = !resumed.wait_for_exit(Duration::ZERO).unwrap();
    let _ = resumed.terminate_with_exit_code(0);
    assert!(resumed.wait_for_exit(Duration::from_secs(5)).unwrap());
    assert!(
        stays_open,
        "graceful shutdown must release the resumed app before job close"
    );
    assert!(records_cleared);
    assert!(suspended.wait_for_exit(Duration::ZERO).unwrap());
}

#[tokio::test]
async fn module_app_launch_hello_with_manager_still_requires_verified_registration() {
    use super::super::tests::hello;
    use subc_protocol::session::APP_LAUNCH_SUSPENDED_CAPABILITY;
    let root = ScratchDir::new("app-unverified-hello");
    let handler = ControlHandler {
        pending_app_launches: Some(Arc::new(
            PendingLaunches::open(root.join("pending"), Vec::new()).unwrap(),
        )),
        ..ControlHandler::default()
    };
    for (number, module) in [(1, "probe"), (2, APP_LAUNCH_MODULE)] {
        let ack = hello(&handler, ConnectionId::new(number), module);
        assert!(!ack
            .subc_capabilities
            .iter()
            .any(|capability| capability == APP_LAUNCH_SUSPENDED_CAPABILITY));
    }
}

#[tokio::test]
async fn module_app_launch_tcp_nonce_registration_without_pipe_birth_is_refused() {
    use super::super::tests::hello_frame;
    use crate::{
        local_listener::{bind_named_pipe, LOCAL_ENDPOINT_CLIENTS_ONLY},
        server::{serve_listener, serve_local_listener, ServerAuth},
        supervise::{RestartPolicy, Supervisor},
        ModuleOverlap, ModuleSpec, Router,
    };
    use subc_protocol::session::APP_LAUNCH_SUSPENDED_CAPABILITY;
    use subc_protocol::{ErrorBody, FrameType, ModuleHelloAckBody};
    use subc_transport::{authenticate_client, read_frame, write_frame, ConnectionInfo};
    use tokio::io::{AsyncRead, AsyncWrite};
    use tokio::net::{windows::named_pipe::ClientOptions, TcpListener, TcpStream};

    async fn exchange(stream: &mut (impl AsyncRead + AsyncWrite + Unpin), frame: &Frame) -> Frame {
        tokio::time::timeout(Duration::from_secs(5), async {
            write_frame(stream, frame).await.unwrap();
            read_frame(stream)
                .await
                .unwrap()
                .expect("server closed without replying")
        })
        .await
        .expect("timed out waiting for a control reply")
    }

    let root = ScratchDir::new("app-current-nonce");
    let handler = ControlHandler {
        pending_app_launches: Some(Arc::new(
            PendingLaunches::open(root.join("pending"), Vec::new()).unwrap(),
        )),
        ..ControlHandler::default()
    };
    handler.supervisor.capture_registration_channels_for_test();
    let supervisor = Supervisor::new_for_test(handler.registry.clone(), RestartPolicy::default())
        .with_handle(handler.supervisor.clone())
        .with_forwarding(handler.forwarding.clone());
    let program = root.join("requester.exe");
    fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let module = supervisor
        .spawn_async(ModuleSpec {
            script: None,
            module_id: APP_LAUNCH_MODULE.into(),
            program,
            args: ["--ignored", "--exact", FIXTURE].map(Into::into).to_vec(),
            env: Vec::new(),
            reserved: false,
            reserved_prefixes: Vec::new(),
            protocol: subc_control::ModuleProtocol::Subc,
            overlap: ModuleOverlap::Safe,
            carry_containment: false,
        })
        .await
        .unwrap();
    let spawn = handler
        .supervisor
        .registration_for_test(APP_LAUNCH_MODULE)
        .expect("fixture did not capture the supervised spawn");
    tokio::time::timeout(Duration::from_secs(6), spawn.wait_launch())
        .await
        .unwrap();
    assert!(spawn.launch_ready());
    assert!(spawn.app_launch_caller.get().is_some());
    let nonce = handler
        .supervisor
        .spawn_launch_nonce_for(APP_LAUNCH_MODULE)
        .unwrap();
    let info = ConnectionInfo {
        schema: subc_transport::SCHEMA_VERSION,
        wire_version: None,
        endpoints: Vec::new(),
        key: vec![0x42; 32],
        daemon_id: [0x24; 16],
        pid: std::process::id(),
        daemon_ver: "test".into(),
    };
    let auth = ServerAuth::new(info.key.clone(), info.daemon_id, info.daemon_ver.clone());
    let handler = Arc::new(handler);
    let router = Arc::new(Router::with_control_handler(handler.clone()));
    let hello = hello_frame(APP_LAUNCH_MODULE, Some(&nonce));

    // The local pipe records the connecting process's identity, but refuses
    // module HELLOs.
    let pipe = format!(r"\\.\pipe\subc-app-launch-test-{}", std::process::id());
    let bound = bind_named_pipe(&pipe).unwrap();
    let local_server = tokio::spawn(serve_local_listener(bound, router.clone(), auth.clone()));
    let mut pipe_client = ClientOptions::new().open(&pipe).unwrap();
    authenticate_client(&mut pipe_client, &info, Duration::from_secs(5))
        .await
        .unwrap();
    let refused = exchange(&mut pipe_client, &hello).await;
    assert_eq!(refused.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&refused.body)
            .unwrap()
            .code,
        LOCAL_ENDPOINT_CLIENTS_ONLY
    );
    assert!(handler
        .registry
        .get_module(APP_LAUNCH_MODULE)
        .unwrap()
        .is_none());
    local_server.abort();

    // A real legacy connection can register by nonce over TCP, but TCP never
    // supplies the accept-time pipe identity required to transfer handles.
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let tcp_server = tokio::spawn(serve_listener(tcp, router, auth));
    let mut client = TcpStream::connect(addr).await.unwrap();
    authenticate_client(&mut client, &info, Duration::from_secs(5))
        .await
        .unwrap();
    let reply = exchange(&mut client, &hello).await;
    assert_eq!(reply.header.ty, FrameType::HelloAck);
    let ack: ModuleHelloAckBody = serde_json::from_slice(&reply.body).unwrap();
    assert!(!ack
        .subc_capabilities
        .iter()
        .any(|token| token == APP_LAUNCH_SUSPENDED_CAPABILITY));
    let connection = handler
        .registry
        .get_module(APP_LAUNCH_MODULE)
        .unwrap()
        .unwrap()
        .connection_id;
    assert!(matches!(
        handler.connection_is_current_launch(APP_LAUNCH_MODULE, connection, Some(&nonce)),
        crate::scopes::LaunchStanding::Current
    ));
    assert_eq!(handler.captured_windows_peer_birth(connection), None);
    let frame = Frame::build(FrameType::Request, crate::control::control_flags(), 0, 0, 2,
        br#"{"op":"app.launch_suspended","image":"fixture.exe","arguments":[],"working_directory":"."}"#.to_vec()).unwrap();
    let reply = exchange(&mut client, &frame).await;
    assert_eq!(reply.header.ty, FrameType::Error);
    assert_eq!(
        serde_json::from_slice::<ErrorBody>(&reply.body)
            .unwrap()
            .code,
        NOT_ADMITTED.0
    );
    drop(client);
    tcp_server.abort();
    module.stop().await.unwrap();
}
