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

/// Start a process that may ask for app launches: a supervised child with the
/// Browser and Computer Use module's ID.
async fn start_requester(
    handler: &ControlHandler,
    root: &Path,
) -> (crate::supervise::SupervisedModule, Arc<RegistrationSpawn>) {
    use crate::{
        supervise::{RestartPolicy, Supervisor},
        ModuleOverlap, ModuleSpec,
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
    (module, spawn)
}

fn refused_folders(root: &Path) -> Vec<(&'static str, PathBuf)> {
    let folders = vec![
        ("user temp folder", root.join("tmp")),
        ("CortexKit staging folder", root.join("stage")),
        ("requesting module data folder", root.join("requester")),
        ("CortexKit data folder", root.join("data")),
        ("CortexKit config folder", root.join("config")),
    ];
    for (_, folder) in &folders {
        fs::create_dir(folder).unwrap();
    }
    folders
}

/// Request a launch of a copy of this program, in the requester's name. It is
/// created suspended and never runs.
/// `before_start` runs between the first check of the folders and the start.
fn launch(
    manager: &Arc<PendingLaunches>,
    caller: &RegistrationSpawn,
    program: &Path,
    before_start: impl Fn(),
) -> Result<AppLaunchSuspendedReply, LaunchError> {
    launch_with(manager, caller, program, &[], before_start)
}

fn launch_with(
    manager: &Arc<PendingLaunches>,
    caller: &RegistrationSpawn,
    program: &Path,
    arguments: &[&str],
    before_start: impl Fn(),
) -> Result<AppLaunchSuspendedReply, LaunchError> {
    let request = AppLaunchSuspended {
        image: program.to_str().unwrap().to_owned(),
        arguments: arguments.iter().map(|&argument| argument.into()).collect(),
        working_directory: program.parent().unwrap().to_str().unwrap().to_owned(),
    };
    pending_app::test_support::within_parent_job(|| {
        manager.launch(request, ConnectionId::new(1), caller, || {
            before_start();
            true
        })
    })
}

#[tokio::test]
async fn module_app_launch_starts_a_program_only_if_all_its_names_are_allowed() {
    let root = ScratchDir::new("app-names");
    let folders = refused_folders(&root);
    let manager = Arc::new(PendingLaunches::open(root.join("pending"), folders.clone()).unwrap());
    let handler = ControlHandler::default();
    let (module, caller) = start_requester(&handler, &root).await;

    let apps = root.join("apps");
    fs::create_dir(&apps).unwrap();
    let program = apps.join("app.exe");
    fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    fs::hard_link(&program, root.join("Second Name.exe")).unwrap();
    for (rule, folder) in &folders {
        let other = folder.join("other.exe");
        fs::hard_link(&program, &other).unwrap();
        let refused = launch(&manager, &caller, &program, || {
            panic!("the first check let a name in the {rule} through")
        });
        assert_eq!(refused.unwrap_err(), ("image_not_allowed", *rule));
        fs::remove_file(other).unwrap();
    }

    let started = launch(&manager, &caller, &program, || ()).unwrap();
    let process = subc_os::Process::open(started.pid).unwrap().unwrap();
    assert!(!process.wait_for_exit(Duration::ZERO).unwrap());
    manager
        .settle(
            ConnectionId::new(1),
            AppLaunchSettled {
                launch_id: started.launch_id,
                outcome: AppLaunchOutcome::Terminated,
            },
        )
        .unwrap();
    module.stop().await.unwrap();
}

#[tokio::test]
async fn module_app_launch_refuses_arguments_before_anything_starts() {
    let root = ScratchDir::new("app-arguments");
    let manager = Arc::new(PendingLaunches::open(root.join("pending"), Vec::new()).unwrap());
    let handler = ControlHandler::default();
    let (module, caller) = start_requester(&handler, &root).await;
    let program = root.join("app.exe");
    fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    for arguments in [&["--load-extension=C:\\extension"][..], &[""]] {
        let refused = launch_with(&manager, &caller, &program, arguments, || {
            panic!("a launch with arguments went on")
        });
        assert_eq!(refused.unwrap_err(), WITH_ARGUMENTS);
    }
    module.stop().await.unwrap();
}

#[tokio::test]
async fn module_app_launch_finds_a_name_added_after_the_first_check() {
    let root = ScratchDir::new("app-late-name");
    let folders = refused_folders(&root);
    let manager = Arc::new(PendingLaunches::open(root.join("pending"), folders.clone()).unwrap());
    let handler = ControlHandler::default();
    let (module, caller) = start_requester(&handler, &root).await;

    let program = root.join("app.exe");
    fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let (rule, folder) = &folders[3];
    let late = folder.join("late.exe");
    let refused = launch(&manager, &caller, &program, || {
        assert!(!late.exists(), "the launch went on after the second check");
        fs::hard_link(&program, &late).unwrap();
    });
    assert_eq!(refused.unwrap_err(), ("image_not_allowed", *rule));
    assert!(late.exists(), "the refusal came from the first check");
    assert!(
        manager
            .for_connection(ConnectionId::new(1), None)
            .is_empty(),
        "a refused launch stayed pending"
    );
    module.stop().await.unwrap();
}

#[test]
fn module_app_launch_refuses_names_it_cannot_read() {
    const UNREAD: LaunchError = (
        "image_not_allowed",
        "could not verify every name of the app image",
    );
    let root = ScratchDir::new("app-unread-names");
    let manager = PendingLaunches::open(root.join("pending"), refused_folders(&root)).unwrap();
    let check = |path: &Path| manager.check_floor(&HeldImage::open_with_any_names(path).unwrap());

    let many = root.join("many.exe");
    fs::write(&many, "placeholder for a floor check").unwrap();
    for number in 2..=64 {
        fs::hard_link(&many, root.join(format!("many-{number}.exe"))).unwrap();
    }
    assert_eq!(check(&many), Ok(()));
    fs::hard_link(&many, root.join("many-65.exe")).unwrap();
    assert_eq!(check(&many), Err(UNREAD));

    // Reading a folder's attributes is allowed to whoever may list the folder
    // above it, so both must be closed.
    let outer = root.join("closed");
    let inner = outer.join("inner");
    fs::create_dir_all(&inner).unwrap();
    let program = root.join("app.exe");
    fs::write(&program, "placeholder for a floor check").unwrap();
    fs::hard_link(&program, inner.join("app.exe")).unwrap();
    assert_eq!(check(&program), Ok(()));
    let icacls = |folder: &Path, arguments: &[&str]| {
        let output = std::process::Command::new("icacls.exe")
            .arg(folder)
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "icacls failed: {output:?}");
    };
    // Git's own shell turns the right to make backups on for an administrator, and
    // every program it starts has it, too. No folder is closed to those.
    let rights = std::process::Command::new("whoami.exe")
        .args(["/priv", "/fo", "csv"])
        .output()
        .unwrap();
    let reads_everything = String::from_utf8_lossy(&rights.stdout)
        .lines()
        .any(|line| line.contains("SeBackupPrivilege") && line.contains("Enabled"));
    icacls(&inner, &["/deny", "*S-1-1-0:(RA)"]);
    icacls(&outer, &["/deny", "*S-1-1-0:(RD)"]);
    let closed = check(&program);
    icacls(&outer, &["/remove:d", "*S-1-1-0"]);
    icacls(&inner, &["/remove:d", "*S-1-1-0"]);
    assert_eq!(
        closed,
        if reads_everything {
            Ok(())
        } else {
            Err(UNREAD)
        }
    );
}

#[test]
fn module_app_launch_allows_a_program_that_comes_with_windows() {
    let root = ScratchDir::new("app-of-windows");
    let data = daemon_config::default_data_home().join("cortexkit");
    let folders = vec![
        ("user temp folder", std::env::temp_dir()),
        (
            "requesting module data folder",
            data.join(APP_LAUNCH_MODULE),
        ),
        ("CortexKit data folder", data),
        (
            "CortexKit config folder",
            daemon_config::default_config_home().join("cortexkit"),
        ),
    ];
    let manager = PendingLaunches::open(root.join("pending"), folders).unwrap();
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let mut with_several = Vec::new();
    for name in ["notepad.exe", "mspaint.exe", "cmd.exe", "whoami.exe"] {
        let path = system.join(name);
        if !path.exists() {
            continue;
        }
        let image = HeldImage::open_with_any_names(&path).unwrap();
        assert_eq!(manager.check_floor(&image), Ok(()), "{name}");
        if image.require_single_link().is_err() {
            with_several.push(name);
        }
    }
    assert!(
        !with_several.is_empty(),
        "none of these programs has a second name"
    );
}

#[tokio::test]
async fn module_app_launch_tcp_nonce_registration_without_pipe_birth_is_refused() {
    use super::super::tests::hello_frame;
    use crate::{
        local_listener::{bind_named_pipe, LOCAL_ENDPOINT_CLIENTS_ONLY},
        server::{serve_listener, serve_local_listener, ServerAuth},
        Router,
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
    let (module, _spawn) = start_requester(&handler, &root).await;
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
