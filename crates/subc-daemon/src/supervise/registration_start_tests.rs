use super::*;
use subc_protocol::{Frame, FrameType};
use subc_transport::{authenticate_client, read_frame, write_frame, ConnectionInfo};

#[tokio::test]
async fn registration_auth_completes_during_post_exec_roster_write() {
    let scratch = cortexkit_test_support::ScratchDir::new("registration-start");
    let registry = Arc::new(Registry::default());
    let handle = SupervisorHandle::new();
    let control = crate::ControlHandler::new(registry.clone()).with_supervisor(handle.clone());
    let router = Arc::new(crate::Router::with_control_handler(Arc::new(control)));
    let info = ConnectionInfo {
        schema: subc_transport::SCHEMA_VERSION,
        wire_version: None,
        endpoints: Vec::new(),
        key: vec![0x42; 32],
        daemon_id: [0x24; 16],
        pid: std::process::id(),
        daemon_ver: "test".into(),
    };
    router.install_registration_service(crate::server::ServerAuth::new(
        info.key.clone(),
        info.daemon_id,
        &info.daemon_ver,
    ));
    let roster = ChildRoster::default();
    roster.record_to(scratch.join("live-children.json"));
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let gate = Mutex::new(Some((held_tx, release_rx)));
    roster.set_record_write_hook_for_test(move |_| {
        if let Some((held, release)) = gate.lock().unwrap().take() {
            let _ = held.send(());
            let _ = release.blocking_recv();
        }
    });
    let spec = ModuleSpec {
        script: None,
        module_id: "registration-start".into(),
        program: "/bin/sleep".into(),
        args: vec!["60".into()],
        env: vec![],
        reserved: true,
        reserved_prefixes: vec![],
        protocol: ModuleProtocol::Subc,
        overlap: Default::default(),
        carry_containment: false,
    };
    let manifest = subc_protocol::manifest::ModuleManifest::builder(&spec.module_id, "0.1.0")
        .protocol_ver(subc_protocol::PROTOCOL_VERSION)
        .build();
    let hello = Frame::build(
        FrameType::Hello,
        super::super::control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&serde_json::json!({
            "protocol_ver": subc_protocol::PROTOCOL_VERSION,
            "manifest": manifest,
        }))
        .unwrap(),
    )
    .unwrap();

    let mut prepared = prepare_child_in_slot(
        &spec,
        None,
        Some(&handle),
        None,
        &roster,
        None,
        None,
        SpawnRole::Plain,
        false,
        true,
    )
    .unwrap();
    let spawn = prepared.registration_spawn.clone().unwrap();
    // Keep the real process launch and write path, but drive the child end of
    // the registration socketpair directly so the test observes auth separately
    // from HELLO and can release the write only once auth has completed.
    let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
    prepared.registration_channel = Some(server);
    client.set_nonblocking(true).unwrap();
    let mut client = tokio::net::UnixStream::from_std(client).unwrap();
    let launch = tokio::task::spawn_blocking(move || {
        let ring = Arc::new(Mutex::new(StderrRing::new(StderrTailConfig::default())));
        launch_child_in_slot(&spec, &ring, &roster, prepared, DEFAULT_REGISTER_TIMEOUT)
    });
    tokio::time::timeout(Duration::from_secs(10), held_rx)
        .await
        .expect("the child launch reached its post-exec roster write")
        .unwrap();
    let auth = authenticate_client(&mut client, &info, Duration::from_secs(2)).await;
    let ready_during_write = spawn.launch_ready();
    if auth.is_ok() {
        write_frame(&mut client, &hello).await.unwrap();
    }
    release_tx.send(()).unwrap();
    let mut child = launch.await.unwrap().unwrap();

    let reply = if auth.is_ok() {
        tokio::time::timeout(Duration::from_secs(10), read_frame(&mut client)).await
    } else {
        Ok(Ok(None))
    };
    let _ = child.start_admission_kill();
    child.wait().await.unwrap();
    auth.expect("the inherited channel must answer auth before the roster write returns");
    assert!(!ready_during_write, "auth must not admit the launch");
    assert_eq!(
        reply.unwrap().unwrap().unwrap().header.ty,
        FrameType::HelloAck
    );
}
