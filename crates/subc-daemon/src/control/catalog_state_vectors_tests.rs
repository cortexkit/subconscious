const CATALOG_STATE_ID: &str = "sample-reader";

fn catalog_state_request(corr: u64, body: &[u8]) -> Frame {
    Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        corr,
        body.to_vec(),
    )
    .unwrap()
}

fn catalog_state_json(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

async fn catalog_state_reply(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    request: Frame,
    ty: FrameType,
) -> Frame {
    let corr = request.header.corr;
    let replies = handler.handle_control_frame(ctx, request).await.unwrap();
    let [reply]: [Frame; 1] = replies.try_into().expect("one control reply");
    assert_eq!(reply.header.ty, ty, "{:?}", catalog_state_json(&reply));
    assert_eq!(reply.header.corr, corr);
    reply
}

async fn catalog_state_next(rx: &mut mpsc::Receiver<crate::router::OutboundFrame>) -> Frame {
    tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("expected a frame on the connection")
        .unwrap()
        .frame
}

async fn catalog_state_watch_push(
    rx: &mut mpsc::Receiver<crate::router::OutboundFrame>,
    corr: u64,
) -> Frame {
    let push = catalog_state_next(rx).await;
    assert_eq!(push.header.ty, FrameType::StreamData);
    assert_eq!(push.header.channel, 0);
    assert_eq!(push.header.corr, corr);
    assert_eq!(catalog_state_json(&push)["op"], "catalog.watch");
    push
}

fn catalog_state_hello(version: &str) -> Frame {
    let mut body = catalog_state_json(&hello_frame(CATALOG_STATE_ID, PROTOCOL_VERSION, 1));
    body["manifest"]["display_name"] = json!("Sample Reader");
    body["manifest"]["module_version"] = json!(version);
    body["manifest"]["capabilities"] = json!({"provides": ["accepting-drain/v1"]});
    body["control_ops"] = json!(["route.bind"]);
    catalog_state_hello_frame(&body)
}

fn catalog_state_hello_frame(body: &Value) -> Frame {
    Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(body).unwrap(),
    )
    .unwrap()
}

fn assert_catalog_state(frame: &Frame, state: &str, ready: bool, version: &str) -> u64 {
    let reply = catalog_state_json(frame);
    assert_eq!(reply["op"], "catalog.list");
    let entries = reply["modules"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["module_id"], CATALOG_STATE_ID);
    assert_eq!(entries[0]["state"], state);
    assert_eq!(entries[0]["configured_enabled"], true);
    assert_eq!(entries[0]["ready"], ready);
    assert_eq!(entries[0]["module_version"], version);
    reply["generation"].as_u64().unwrap()
}

fn check_catalog_state_vectors(samples: &[(&str, &[u8])]) {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/catalog-state-v1");
    let update = std::env::var_os("UPDATE_CATALOG_STATE_VECTORS").is_some();
    let check = |name: &str, bytes: &[u8]| {
        let path = root.join(name);
        if update {
            std::fs::write(&path, bytes).unwrap();
        } else {
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{}", path.display());
        }
    };
    let mut sums = String::new();
    for (name, body) in samples {
        let bytes = if name.starts_with("catalog-list.") && name.ends_with(".reply.json") {
            catalog_vector_bytes(body)
        } else {
            [*body, b"\n"].concat()
        };
        writeln!(sums, "{:x}  {name}", Sha256::digest(&bytes)).unwrap();
        check(name, &bytes);
    }
    check("SHA256SUMS", sums.as_bytes());
}

#[tokio::test]
async fn catalog_state_v1_vectors() {
    use crate::supervise::{
        HealthConfig, ModuleState, RestartPolicy, Supervisor, SupervisorHandle,
    };
    use std::time::Duration;
    use subc_control::ModuleProtocol;

    let root = ScratchDir::new("catalog-state");
    let registry = Arc::new(Registry::default());
    let forwarding = Arc::new(ForwardingTable::default());
    let handle = SupervisorHandle::new();
    let policy = RestartPolicy::new(1, Duration::ZERO);
    let supervisor = Supervisor::new_for_test(registry.clone(), policy)
        .with_handle(handle.clone())
        .with_forwarding(forwarding.clone())
        .with_daemon_incarnation("catalog-state-fixture".into());
    let handler = Arc::new(
        ControlHandler::with_forwarding(registry.clone(), forwarding.clone())
            .with_supervisor(handle)
            .with_capability_config(
                [(CATALOG_STATE_ID.to_owned(), true)],
                BTreeMap::new(),
            ),
    );
    // The test speaks for each inert child over an in-memory connection, so
    // neither the accepting phase nor the gap before HELLO depends on timing.
    let module = supervisor
        .supervise_configured_with_health(
            installed_spec(
                root.path(),
                CATALOG_STATE_ID,
                "/bin/sleep".into(),
                ModuleProtocol::Subc,
            ),
            true,
            HealthConfig::default(),
            Some(60_000),
            policy,
        )
        .unwrap();
    let before = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = module.status().unwrap();
            if status.process_alive && status.pid.is_some() {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the initial module did not launch");
    let (old, mut old_rx) = route_ctx(ConnectionId::new(101));
    hello_via_sink(&handler, &old, &mut old_rx, catalog_state_hello("0.1.0")).await;

    let (client, mut client_rx) = route_ctx(ConnectionId::new(102));
    let list = |corr| catalog_state_request(corr, br#"{"op":"catalog.list"}"#);
    let watch = catalog_state_request(3, br#"{"op":"catalog.watch"}"#);
    let baseline = catalog_state_reply(&handler, &client, list(2), FrameType::Response).await;
    assert!(handler
        .handle_control_frame(&client, watch.clone())
        .await
        .unwrap()
        .is_empty());
    let opening = catalog_state_watch_push(&mut client_rx, watch.header.corr).await;
    let initial = assert_catalog_state(&baseline, "running", true, "0.1.0");
    assert_eq!(catalog_state_json(&opening)["generation"], initial);

    let restart = catalog_state_request(
        4,
        &serde_json::to_vec(&ClientControlRequest::SupervisorRestart {
            module_id: CATALOG_STATE_ID.into(),
            drain_timeout_ms: None,
        })
        .unwrap(),
    );
    let restart_task = tokio::spawn({
        let (handler, client, restart) = (handler.clone(), client.clone(), restart.clone());
        async move { catalog_state_reply(&handler, &client, restart, FrameType::Response).await }
    });
    let notice = catalog_state_json(&catalog_state_next(&mut old_rx).await);
    assert_eq!(notice["op"], "module.draining");
    assert_eq!(notice["accepting"], true);
    assert!(forwarding
        .module_is_accepting_drain(CATALOG_STATE_ID)
        .unwrap());
    assert_eq!(
        registry
            .get_module(CATALOG_STATE_ID)
            .unwrap()
            .unwrap()
            .connection_id,
        old.connection_id
    );
    let accepting = catalog_state_reply(&handler, &client, list(5), FrameType::Response).await;
    let during_drain = assert_catalog_state(&accepting, "restarting", false, "0.1.0");
    let advance = catalog_state_watch_push(&mut client_rx, watch.header.corr).await;
    assert!(during_drain > initial);
    assert_eq!(catalog_state_json(&advance)["generation"], during_drain);

    let drain_ready = catalog_state_request(6, br#"{"op":"module.drain_ready"}"#);
    assert!(handler
        .handle_control_frame(&old, drain_ready)
        .await
        .unwrap()
        .is_empty());
    let ready_ack = catalog_state_next(&mut old_rx).await;
    assert_eq!(ready_ack.header.ty, FrameType::Response);
    assert_eq!(ready_ack.header.corr, 6);
    assert!(!forwarding
        .module_is_accepting_drain(CATALOG_STATE_ID)
        .unwrap());
    assert_eq!(
        catalog_state_next(&mut old_rx).await.header.ty,
        FrameType::Goodbye
    );

    // Simulate the old module closing its connection and exiting on GOODBYE.
    handler.cleanup_connection(old.connection_id).unwrap();
    let pid = rustix::process::Pid::from_raw(before.pid.unwrap() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let restarted = tokio::time::timeout(Duration::from_secs(10), restart_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(catalog_state_json(&restarted)["applied"], true);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = module.status().unwrap();
            if status.spawn_generation > before.spawn_generation
                && status.state == ModuleState::Running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the replacement did not launch");
    assert!(registry.get_module(CATALOG_STATE_ID).unwrap().is_none());
    let warming = catalog_state_reply(&handler, &client, list(7), FrameType::Response).await;
    let after_cutoff = assert_catalog_state(&warming, "restarting", false, "0.1.0");
    assert!(after_cutoff > during_drain);
    let open = catalog_state_request(
        8,
        br#"{"op":"route.open","target":{"kind":"tool_provider","module_id":"sample-reader"},"identity":{"harness":"test","session":"catalog-state"}}"#,
    );
    let refusal = catalog_state_reply(&handler, &client, open.clone(), FrameType::Error).await;
    assert_eq!(catalog_state_json(&refusal)["code"], "module_warming");
    // Keep the normal daemon's sorted detail keys even when another crate
    // enables serde_json's preserve_order feature in a workspace build.
    let mut error: ErrorBody = serde_json::from_slice(&refusal.body).unwrap();
    error.detail.as_mut().unwrap().sort_all_objects();
    let refusal_body = serde_json::to_vec(&error).unwrap();

    let (replacement, mut replacement_rx) = route_ctx(ConnectionId::new(103));
    hello_via_sink(
        &handler,
        &replacement,
        &mut replacement_rx,
        catalog_state_hello("0.1.1"),
    )
    .await;
    let recovered = catalog_state_reply(&handler, &client, list(9), FrameType::Response).await;
    assert!(assert_catalog_state(&recovered, "running", true, "0.1.1") > after_cutoff);
    handler
        .cleanup_connection(replacement.connection_id)
        .unwrap();
    module.set_enabled(false).await.unwrap();
    let runtime_stopped = catalog_state_reply(&handler, &client, list(10), FrameType::Response).await;
    assert!(assert_catalog_state(&runtime_stopped, "disabled", false, "0.1.1") > after_cutoff);
    handler.cleanup_connection(client.connection_id).unwrap();
    module.stop().await.unwrap();

    check_catalog_state_vectors(&[
        ("catalog-list.request.json", &list(2).body),
        ("catalog-list.running.reply.json", &baseline.body),
        ("catalog-list.accepting.reply.json", &accepting.body),
        ("catalog-list.warming.reply.json", &warming.body),
        ("catalog-list.replaced.reply.json", &recovered.body),
        ("catalog-list.runtime-stopped.reply.json", &runtime_stopped.body),
        ("supervisor-restart.request.json", &restart.body),
        ("supervisor-restart.reply.json", &restarted.body),
        ("route-open.request.json", &open.body),
        ("route-open.warming.error.json", &refusal_body),
        ("catalog-watch.request.json", &watch.body),
        ("catalog-watch.open.stream-data.json", &opening.body),
        ("catalog-watch.advance.stream-data.json", &advance.body),
    ]);
}
