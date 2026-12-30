use super::*;

// Model the old reader explicitly: the current identity decoder drops project
// fields, so re-encoding it cannot check legacy byte preservation.
#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyBind {
    op: String,
    route_channel: u16,
    epoch: u32,
    target: RouteTarget,
    identity: LegacyIdentity,
    principal: Principal,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyIdentity {
    project_root: std::path::PathBuf,
    harness: String,
    session: String,
}

fn hello_operations(field: &str, operations: Option<Value>) -> Frame {
    let hello = hello_with_flow_operations(json!(["flow-scopes/v1"]), None);
    let mut body: Value = serde_json::from_slice(&hello.body).unwrap();
    if let Some(operations) = operations {
        body["manifest"][field] = operations;
    }
    Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        401,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap()
}

#[test]
fn invalid_operation_lists_register_with_one_warning_and_no_catalog_field() {
    for field in ["flow_operations", "confirm_operations"] {
        for operations in [
            json!(["missing"]),
            json!(["reset", "reset"]),
            json!(vec!["reset"; 257]),
            json!([true]),
            json!("reset"),
        ] {
            let handler = ControlHandler::default();
            let capture = EventCapture::default();
            let _subscriber = tracing::subscriber::set_default(
                tracing_subscriber::registry().with(capture.clone()),
            );
            let reply = handler
                .handle_control(
                    ConnectionId::new(401),
                    hello_operations(field, Some(operations)),
                )
                .unwrap();
            assert_eq!(reply[0].header.ty, FrameType::HelloAck);
            let (raw, _) = role_declarations_catalog(&handler);
            assert_eq!(raw["module_id"], "flow-ops");
            assert!(raw.get(field).is_none(), "{field}: {raw}");
            let warnings: Vec<_> = capture
                .events()
                .into_iter()
                .filter(|event| event.level == tracing::Level::WARN)
                .collect();
            assert_eq!(warnings.len(), 1, "{field}: {warnings:?}");
            assert_eq!(warnings[0].fields["module_id"], "\"flow-ops\"");
            assert_eq!(
                warnings[0].fields["message"],
                format!("dropping {field} from HELLO")
            );
        }
    }
}

#[test]
fn confirm_operations_catalog_keeps_order_empty_and_absent_without_a_capability() {
    for operations in [
        Some(json!(["reset", "diagnostics.findings"])),
        Some(json!([])),
        None,
    ] {
        let handler = ControlHandler::default();
        let hello = hello_operations("confirm_operations", operations.clone());
        let mut body: Value = serde_json::from_slice(&hello.body).unwrap();
        body["manifest"]
            .as_object_mut()
            .unwrap()
            .remove("capabilities");
        let hello = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            401,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let reply = handler
            .handle_control(ConnectionId::new(401), hello)
            .unwrap();
        assert_eq!(reply[0].header.ty, FrameType::HelloAck);
        let (raw, entry) = role_declarations_catalog(&handler);
        assert_eq!(raw.get("confirm_operations"), operations.as_ref());
        assert_eq!(
            entry.confirm_operations,
            operations.map(|value| serde_json::from_value::<Vec<String>>(value).unwrap())
        );
    }
}

async fn bind_route(
    handler: &ControlHandler,
    target: &RouteCtx,
    target_rx: &mut mpsc::Receiver<crate::router::OutboundFrame>,
    client: &RouteCtx,
    identity: BindIdentity,
    consumer_identity: Option<subc_control::ConsumerIdentity>,
) -> (Frame, Arc<crate::forwarding::RouteBinding>) {
    let request = ClientControlRequest::RouteOpen {
        busy_refusals: None,
        target: RouteTarget::ToolProvider {
            module_id: "target".into(),
        },
        identity,
        consumer_identity,
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: None,
    };
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        30,
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    bind_request(handler, target, target_rx, client, frame).await
}

async fn bind_request(
    handler: &ControlHandler,
    target: &RouteCtx,
    target_rx: &mut mpsc::Receiver<crate::router::OutboundFrame>,
    client: &RouteCtx,
    frame: Frame,
) -> (Frame, Arc<crate::forwarding::RouteBinding>) {
    let (opened, bind) = tokio::join!(handler.handle_control_frame(client, frame), async {
        let bind = tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
            .await
            .expect("route.bind arrives")
            .unwrap()
            .frame;
        handler
            .handle_control_frame(target, route_bind_ack(bind.header.corr))
            .await
            .unwrap();
        bind
    });
    assert!(opened.unwrap().is_empty());
    let (channel, epoch) = route_bind_channel(&bind);
    let crate::forwarding::DataRoute::Module(crate::forwarding::DataRouteState::Bound(binding)) =
        handler
            .forwarding
            .lookup_data_route(target.connection_id, channel, epoch)
            .unwrap()
    else {
        panic!("accepted bind must be committed")
    };
    (bind, binding)
}

fn operator_app_handler(macos_enabled: bool, windows_enabled: bool) -> ControlHandler {
    ControlHandler::default().with_test_operator_app_policy(
        crate::operator_apps::TestOperatorAppPolicy {
            macos_enabled,
            windows_enabled,
            linux_enabled: false,
            app: "alfonso-desktop",
            requirement: crate::operator_apps::MACOS_REQUIREMENT,
            floor: semver::Version::new(1, 2, 10),
            windows_path: None,
            linux_path: None,
            windows_breakaway: true,
            linux_force_direct: false,
        },
    )
}

async fn operator_app_target(
    handler: &ControlHandler,
    connection: u64,
    capabilities: Value,
) -> (RouteCtx, mpsc::Receiver<crate::router::OutboundFrame>) {
    let (target, mut rx) = route_ctx(ConnectionId::new(connection));
    let mut hello: Value =
        serde_json::from_slice(&hello_frame("target", PROTOCOL_VERSION, 1).body).unwrap();
    hello["manifest"]["capabilities"] = json!({"provides": capabilities});
    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&hello).unwrap(),
    )
    .unwrap();
    hello_via_sink(handler, &target, &mut rx, hello).await;
    (target, rx)
}

#[tokio::test]
async fn operator_app_claim_in_route_open_is_ignored_at_both_locations() {
    let handler = operator_app_handler(true, true);
    let (target, mut rx) = operator_app_target(&handler, 1, json!(["operator-app/v1"])).await;
    let (client, _client_rx) = route_ctx(ConnectionId::new(2));
    handler.record_local_connection(client.connection_id);
    let claim = json!({"app": "alfonso-desktop", "pid": std::process::id()});

    for location in ["body", "identity"] {
        let open = route_open_frame(30, "target", unique_project_root("claimed-operator-app"));
        let mut body: Value = serde_json::from_slice(&open.body).unwrap();
        if location == "body" {
            body["operator_app"] = claim.clone();
        } else {
            body["identity"]["operator_app"] = claim.clone();
        }
        let open = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            30,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let (bind, _) = bind_request(&handler, &target, &mut rx, &client, open).await;
        let raw: Value = serde_json::from_slice(&bind.body).unwrap();
        assert_eq!(raw["op"], "route.bind");
        assert!(raw.get("operator_app").is_none(), "{location}: {raw}");
        assert!(raw["identity"].get("operator_app").is_none(), "{location}: {raw}");
    }
}

#[tokio::test]
async fn operator_app_target_never_receives_route_bind_from_module_opener() {
    let handler = operator_app_handler(true, true);
    let (_target, mut rx) = operator_app_target(&handler, 1, json!(["operator-app/v1"])).await;
    let (module, mut module_rx) = route_ctx(ConnectionId::new(2));
    hello_via_sink(
        &handler,
        &module,
        &mut module_rx,
        hello_frame("opener", PROTOCOL_VERSION, 2),
    )
    .await;
    let open = route_open_frame(30, "target", unique_project_root("module-opener"));
    let replies = tokio::select! {
        biased;
        bind = rx.recv() => panic!("a module opener must not relay a route.bind: {bind:?}"),
        replies = handler.handle_control_frame(&module, open) => replies.unwrap(),
    };
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].header.ty, FrameType::Error);
    assert_eq!(replies[0].header.corr, 30);
    let error: subc_protocol::ErrorBody = serde_json::from_slice(&replies[0].body).unwrap();
    assert_eq!(error.code, "unsupported_control_frame");
    assert!(matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
}

#[tokio::test]
async fn observed_peer_is_opt_in_tcp_is_unobserved_and_legacy_bytes_are_unchanged() {
    use subc_os::local_peer::{ObservedPeer as OsPeer, PeerObservation, PeerUser};
    for capabilities in [
        json!([]),
        json!(["operator-app/v1"]),
        json!(["observed-peer/v1"]),
        json!(["operator-app/v1", "observed-peer/v1"]),
    ] {
        for (peer, expected) in [
            (None, json!({"status":"unobserved"})),
            (Some(OsPeer::Unobserved), json!({"status":"unobserved"})),
            (
                Some(OsPeer::Observed(PeerObservation {
                    user: PeerUser::Uid(123),
                    pid: 42,
                    exe: Some("/example/app".into()),
                    signing_id: Some("example.app".into()),
                })),
                json!({"status":"observed", "uid":123, "exe":"/example/app", "signing_id":"example.app"}),
            ),
            (
                Some(OsPeer::Observed(PeerObservation {
                    user: PeerUser::Sid("S-1-5-21".into()),
                    pid: 42,
                    exe: None,
                    signing_id: None,
                })),
                json!({"status":"observed", "sid":"S-1-5-21"}),
            ),
        ] {
            let handler = ControlHandler::default();
            let (target, mut target_rx) = route_ctx(ConnectionId::new(1));
            let mut hello: Value =
                serde_json::from_slice(&hello_frame("target", PROTOCOL_VERSION, 1).body).unwrap();
            hello["manifest"]["capabilities"] = json!({"provides": capabilities});
            // An empty advisory declaration must not prevent route admission.
            hello["manifest"]["confirm_operations"] = json!([]);
            let hello = Frame::build(
                FrameType::Hello,
                control_flags(),
                0,
                0,
                1,
                serde_json::to_vec(&hello).unwrap(),
            )
            .unwrap();
            hello_via_sink(&handler, &target, &mut target_rx, hello).await;
            let (client, _client_rx) = route_ctx(ConnectionId::new(2));
            if let Some(peer) = peer {
                handler.record_observed_peer(client.connection_id, peer);
            }
            let identity = BindIdentity::new("unit", "s");
            let (bind, binding) =
                bind_route(&handler, &target, &mut target_rx, &client, identity, None).await;
            let raw: Value = serde_json::from_slice(&bind.body).unwrap();
            assert_eq!(binding.principal, Principal::Direct);
            assert!(
                raw.get("operator_app").is_none(),
                "an observation is not an app stamp"
            );
            if capabilities
                .as_array()
                .unwrap()
                .iter()
                .any(|cap| cap == "observed-peer/v1")
            {
                assert_eq!(raw["observed_peer"], expected);
            } else {
                assert!(raw.get("observed_peer").is_none());
                let legacy: LegacyBind = serde_json::from_slice(&bind.body).unwrap();
                assert_eq!(bind.body, serde_json::to_vec(&legacy).unwrap());
            }
            handler.cleanup_connection(client.connection_id).unwrap();
            assert!(!handler
                .observed_peers
                .lock()
                .unwrap()
                .contains_key(&client.connection_id));
        }
    }
}

#[tokio::test]
async fn operator_app_bind_is_gated_independently_and_the_stamp_survives_route_commit() {
    for observed in [false, true] {
        for operator in [false, true] {
            for enabled in [false, true] {
                for stamped in [false, true] {
                    let handler = ControlHandler::default().with_test_operator_app_policy(
                        crate::operator_apps::TestOperatorAppPolicy {
                            macos_enabled: enabled,
                            windows_enabled: false,
                            linux_enabled: false,
                            app: "fixture",
                            requirement: "always",
                            floor: semver::Version::new(1, 2, 10),
                            windows_path: None,
                            linux_path: None,
                            windows_breakaway: true,
                            linux_force_direct: false,
                        },
                    );
                    let (target, mut rx) = route_ctx(ConnectionId::new(1));
                    let mut hello: Value =
                        serde_json::from_slice(&hello_frame("target", PROTOCOL_VERSION, 1).body)
                            .unwrap();
                    let mut capabilities = Vec::new();
                    if observed {
                        capabilities.push("observed-peer/v1");
                    }
                    if operator {
                        capabilities.push("operator-app/v1");
                    }
                    hello["manifest"]["capabilities"] = json!({"provides": capabilities});
                    hello_via_sink(
                        &handler,
                        &target,
                        &mut rx,
                        Frame::build(
                            FrameType::Hello,
                            control_flags(),
                            0,
                            0,
                            1,
                            serde_json::to_vec(&hello).unwrap(),
                        )
                        .unwrap(),
                    )
                    .await;
                    let (client, _client_rx) = route_ctx(ConnectionId::new(2));
                    handler.record_local_connection(client.connection_id);
                    if stamped {
                        let stamp = crate::operator_apps::OperatorAppStamp::fixture("fixture", 42);
                        #[cfg(target_os = "macos")]
                        let stamp = {
                            let mut stamp = stamp;
                            stamp.delivery_fixture = true;
                            stamp
                        };
                        handler
                            .operator_apps
                            .lock()
                            .unwrap()
                            .insert(client.connection_id, stamp);
                    }
                    // On Linux a stamp comes only from the kernel-verified socket
                    // peer of a daemon launch (tests/linux_app_stamp.rs covers that
                    // path through bind); an entry placed in the connection's stamp
                    // map confers nothing there, for describe or for bind.
                    let delivered = enabled && stamped && cfg!(not(target_os = "linux"));
                    let identity = BindIdentity::new("unit", "s");
                    let (bind, binding) =
                        bind_route(&handler, &target, &mut rx, &client, identity, None).await;
                    let raw: Value = serde_json::from_slice(&bind.body).unwrap();
                    let describe = Frame::build(
                        FrameType::Request,
                        control_flags(),
                        0,
                        0,
                        99,
                        serde_json::to_vec(&subc_control::ConnectionDescribeRequest::new())
                            .unwrap(),
                    )
                    .unwrap();
                    let described = handler
                        .handle_control_frame(&client, describe)
                        .await
                        .unwrap();
                    assert_eq!(described[0].header.ty, FrameType::Response);
                    let facts: subc_control::ConnectionDescribeReply =
                        serde_json::from_slice(&described[0].body).unwrap();
                    assert!(facts.local);
                    assert_eq!(
                        facts.operator_app,
                        delivered.then(|| subc_protocol::peer::OperatorApp::new("fixture", 42))
                    );
                    if operator {
                        assert_eq!(
                            raw.get("operator_app"),
                            facts
                                .operator_app
                                .as_ref()
                                .map(|app| serde_json::to_value(app).unwrap())
                                .as_ref()
                        );
                    }
                    assert_eq!(
                        raw.get("operator_app"),
                        (operator && delivered)
                            .then(|| json!({"app":"fixture", "pid":42}))
                            .as_ref()
                    );
                    assert_eq!(
                        raw.get("observed_peer"),
                        observed.then(|| json!({"status":"unobserved"})).as_ref()
                    );
                    assert!(raw.get("build_class").is_none());
                    assert_eq!(binding.principal, Principal::Direct);
                    assert_eq!(binding.operator_app.is_some(), operator && delivered);
                    if !observed && !(operator && delivered) {
                        let legacy: LegacyBind =
                            serde_json::from_slice(&bind.body).unwrap();
                        assert_eq!(bind.body, serde_json::to_vec(&legacy).unwrap());
                    }
                    handler.cleanup_connection(client.connection_id).unwrap();
                    assert!(!handler
                        .local_connections
                        .lock()
                        .unwrap()
                        .contains(&client.connection_id));
                    assert!(!handler
                        .operator_apps
                        .lock()
                        .unwrap()
                        .contains_key(&client.connection_id));
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn operator_app_bind_uses_the_relay_registration_and_revalidates_disk_seals() {
    use crate::operator_apps::dev_builds::{self, TrustedBuilds};
    use subc_os::local_peer::fixture::SignedAppFixture;
    const RELEASE_ID: &str = "net.example.release-app-fixture";
    let root = cortexkit_test_support::ScratchDir::new("operator-app-cutover");
    for (dev, invalidate) in [(false, false), (false, true), (true, false), (true, true)] {
        let id = if dev {
            dev_builds::IDENTIFIER
        } else {
            RELEASE_ID
        };
        let app = SignedAppFixture::new(
            &root.join(format!("dev-{dev}-changed-{invalidate}")),
            id,
            Some("1.0.0"),
            true,
            None,
        );
        let mut process = app.launch();
        let (_socket, peer) = process.connect();
        let mut handler = ControlHandler::default().with_test_operator_app_policy(
            crate::operator_apps::TestOperatorAppPolicy {
                macos_enabled: true,
                windows_enabled: false,
                linux_enabled: false,
                app: "fixture",
                requirement: "identifier \"net.example.release-app-fixture\"",
                floor: semver::Version::new(1, 0, 0),
                windows_path: None,
                linux_path: None,
                windows_breakaway: true,
                linux_force_direct: false,
            },
        );
        if dev {
            let code = subc_os::local_peer::check_dev_app_bundle(app.bundle(), id).unwrap();
            let store = TrustedBuilds::memory_for_tests();
            store
                .add(subc_control::TrustedAppBuild::new(
                    id.into(),
                    dev_builds::format_hash(code.cdhash),
                    "1.0.0".into(),
                    None,
                    0,
                ))
                .unwrap();
            handler.operator_app_policy.trusted_builds = Arc::new(store);
        }
        let (client, _client_rx) = route_ctx(ConnectionId::new(1));
        handler.record_captured_peer(client.connection_id, peer);
        if invalidate {
            let describe = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                2,
                br#"{"op":"connection.describe"}"#.to_vec(),
            )
            .unwrap();
            let frames = handler
                .handle_control_frame(&client, describe)
                .await
                .unwrap();
            let raw: Value = serde_json::from_slice(&frames[0].body).unwrap();
            assert_eq!(
                raw["operator_app"],
                json!({"app":"fixture", "pid":process.pid()})
            );
        }
        let (incumbent, mut incumbent_rx) = route_ctx(ConnectionId::new(2));
        hello_via_sink(
            &handler,
            &incumbent,
            &mut incumbent_rx,
            hello_frame("target", PROTOCOL_VERSION, 1),
        )
        .await;
        let (candidate, mut candidate_rx) = route_ctx(ConnectionId::new(3));
        let mut manifest = manifest("target", PROTOCOL_VERSION);
        manifest.capabilities =
            Some(serde_json::from_value(json!({"provides":["operator-app/v1"]})).unwrap());
        let registration = handler
            .registry
            .register_candidate_with_control_ops(
                manifest,
                PROTOCOL_VERSION,
                candidate.connection_id,
                module_baseline_control_ops(),
            )
            .unwrap();
        handler
            .forwarding
            .register_candidate_module_connection(
                candidate.connection_id,
                "target".into(),
                PROTOCOL_VERSION,
                manifest_concurrency(&registration.manifest),
                candidate.egress.clone(),
            )
            .unwrap();
        let hold = Arc::new(tokio::sync::Barrier::new(2));
        handler.route_bind_before_reservation_hold = Some(hold.clone());
        let (result, ()) = tokio::join!(
            bind_route(
                &handler,
                &candidate,
                &mut candidate_rx,
                &client,
                BindIdentity::new("unit", "cutover"),
                None
            ),
            async {
                hold.wait().await;
                if invalidate {
                    std::fs::write(
                        app.bundle().join("Contents/Resources/index.html"),
                        "changed after recognition",
                    )
                    .unwrap();
                }
                handler
                    .forwarding
                    .cutover_candidate("target")
                    .unwrap()
                    .unwrap();
                handler
                    .registry
                    .promote_candidate("target")
                    .unwrap()
                    .unwrap();
                hold.wait().await;
            }
        );
        let (bind, binding) = result;
        let raw: Value = serde_json::from_slice(&bind.body).unwrap();
        assert_eq!(
            raw.get("operator_app"),
            (!invalidate)
                .then(|| json!({"app":"fixture", "pid":process.pid()}))
                .as_ref()
        );
        assert_eq!(binding.operator_app.is_some(), !invalidate);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn operator_app_native_connection_is_stamped_again_by_a_restarted_daemon() {
    use subc_os::local_peer::fixture::SignedPeerFixture;
    let root = cortexkit_test_support::ScratchDir::new("operator-restart");
    let mut fixture = SignedPeerFixture::app(
        &root,
        "io.cortexkit.alfonso.fixture",
        Some("1.2.10"),
        true,
        None,
    );
    let original_pid = fixture.pid();
    for _restart in 0..2 {
        let handler = ControlHandler::default().with_test_operator_app_policy(
            crate::operator_apps::TestOperatorAppPolicy {
                macos_enabled: true,
                windows_enabled: false,
                linux_enabled: false,
                app: "fixture",
                requirement: "identifier \"io.cortexkit.alfonso.fixture\"",
                floor: semver::Version::new(1, 2, 10),
                windows_path: None,
                linux_path: None,
                windows_breakaway: true,
                linux_force_direct: false,
            },
        );
        let (target, mut rx) = route_ctx(ConnectionId::new(1));
        let mut hello: Value =
            serde_json::from_slice(&hello_frame("target", PROTOCOL_VERSION, 1).body).unwrap();
        hello["manifest"]["capabilities"] = json!({"provides":["operator-app/v1"]});
        hello_via_sink(
            &handler,
            &target,
            &mut rx,
            Frame::build(
                FrameType::Hello,
                control_flags(),
                0,
                0,
                1,
                serde_json::to_vec(&hello).unwrap(),
            )
            .unwrap(),
        )
        .await;
        let (client, _rx) = route_ctx(ConnectionId::new(2));
        let (stream, peer) = fixture.connect();
        handler.record_captured_peer(client.connection_id, peer);
        let identity = BindIdentity::new("unit", "s");
        let (bind, binding) = bind_route(&handler, &target, &mut rx, &client, identity, None).await;
        assert_eq!(binding.principal, Principal::Direct);
        assert!(
            binding
                .operator_app
                .as_ref()
                .unwrap()
                .revalidate_with_launches(&handler.launch_table)
                .await
        );
        let raw: Value = serde_json::from_slice(&bind.body).unwrap();
        assert_eq!(
            raw["operator_app"],
            json!({"app":"fixture", "pid":original_pid})
        );
        handler.cleanup_connection(client.connection_id).unwrap();
        drop(stream);
        drop(handler);
    }
    assert_eq!(fixture.pid(), original_pid);
}

async fn peer_facts_bind(
    opener: Option<&str>,
    claim: Option<&str>,
    capabilities: Option<Value>,
) -> (Frame, Arc<crate::forwarding::RouteBinding>) {
    let supervisor = SupervisorHandle::new();
    if let Some(module_id) = opener {
        supervisor.set_spawn_nonce(module_id, "nonce".into());
    }
    let handler = ControlHandler::default().with_supervisor(supervisor);
    let (target, mut target_rx) = route_ctx(ConnectionId::new(1));
    let mut hello: Value =
        serde_json::from_slice(&hello_frame("target", PROTOCOL_VERSION, 1).body).unwrap();
    if let Some(provides) = capabilities {
        hello["manifest"]["capabilities"] = json!({"provides": provides});
    }
    hello_via_sink(
        &handler,
        &target,
        &mut target_rx,
        Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            1,
            serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap(),
    )
    .await;
    let (client, _client_rx) = route_ctx(ConnectionId::new(2));
    let mut identity = BindIdentity::new("fed-phone:0123456789abcdef0123456789abcdef", "s");
    identity.build_class = claim.map(str::to_owned);
    let consumer = opener.map(|module_id| subc_control::ConsumerIdentity {
        module_id: module_id.into(),
        launch_nonce: "nonce".into(),
    });
    bind_route(
        &handler,
        &target,
        &mut target_rx,
        &client,
        identity,
        consumer,
    )
    .await
}

#[tokio::test]
async fn peer_build_production_reaches_opted_in_target() {
    let (bind, binding) = peer_facts_bind(
        Some("callosum"),
        Some("production"),
        Some(json!(["peer-build/v1"])),
    )
    .await;
    let raw: Value = serde_json::from_slice(&bind.body).unwrap();
    assert_eq!(raw["peer_build"], "production");
    assert_eq!(binding.build_class.as_deref(), Some("production"));
    assert_eq!(
        binding.principal,
        Principal::Reserved { module_id: "callosum".into() }
    );
    assert!(!String::from_utf8_lossy(&bind.body).contains("build_class"));
}

#[tokio::test]
async fn peer_build_requires_opt_in_and_callosums_exact_production_claim() {
    for capabilities in [None, Some(json!([])), Some(json!(["peer-build/v1"]))] {
        for opener in [None, Some("other"), Some("callosum")] {
            for claim in [None, Some("debug"), Some("Production"), Some("production")] {
                let opted_in = capabilities == Some(json!(["peer-build/v1"]));
                if opted_in && opener == Some("callosum") && claim == Some("production") {
                    continue;
                }
                let (bind, _) = peer_facts_bind(opener, claim, capabilities.clone()).await;
                let raw: Value = serde_json::from_slice(&bind.body).unwrap();
                assert!(raw.get("peer_build").is_none(), "{opener:?} {claim:?} {capabilities:?}");
                assert!(!String::from_utf8_lossy(&bind.body).contains("build_class"));
                let legacy: LegacyBind = serde_json::from_slice(&bind.body).unwrap();
                assert_eq!(bind.body, serde_json::to_vec(&legacy).unwrap());
            }
        }
    }
}

#[tokio::test]
async fn peer_confined_reaches_only_direct_binds_to_opted_in_targets() {
    for (opener, capabilities, expect_status) in [
        (None, Some(json!(["peer-confined/v1"])), true),
        (Some("other"), Some(json!(["peer-confined/v1"])), false),
        (None, None, false),
    ] {
        let (bind, _) = peer_facts_bind(opener, None, capabilities).await;
        if expect_status {
            let raw: Value = serde_json::from_slice(&bind.body).unwrap();
            assert_eq!(raw["confined"], "unknown");
        } else {
            let legacy: LegacyBind = serde_json::from_slice(&bind.body).unwrap();
            assert_eq!(bind.body, serde_json::to_vec(&legacy).unwrap());
        }
    }
}

#[tokio::test]
async fn peer_build_is_advertised_in_hello_ack() {
    let handler = ControlHandler::default();
    let (target, mut rx) = route_ctx(ConnectionId::new(1));
    let ack = hello_via_sink(
        &handler,
        &target,
        &mut rx,
        hello_frame("target", PROTOCOL_VERSION, 1),
    )
    .await;
    assert!(parse_ack(&ack).subc_capabilities.iter().any(|cap| cap == "peer-build/v1"));
}

#[tokio::test]
async fn build_class_is_callosum_production_only_captured_not_relayed_and_warned_once() {
    for opener in [None, Some("other"), Some("callosum")] {
        let supervisor = SupervisorHandle::new();
        if let Some(module_id) = opener {
            supervisor.set_spawn_nonce(module_id, "nonce".into());
        }
        let handler = ControlHandler::default().with_supervisor(supervisor);
        let (target, mut target_rx) = route_ctx(ConnectionId::new(1));
        hello_via_sink(
            &handler,
            &target,
            &mut target_rx,
            hello_frame("target", PROTOCOL_VERSION, 1),
        )
        .await;
        let (client, mut client_rx) = route_ctx(ConnectionId::new(2));
        let harness = "fed-phone:0123456789abcdef0123456789abcdef";
        let capture = EventCapture::default();
        let _subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
        let mut legacy = None;
        for build_class in [
            None,
            Some("production"),
            Some("debug"),
            Some("Production"),
            Some("production"),
        ] {
            let mut identity = BindIdentity::new(harness, "s");
            identity.build_class = build_class.map(str::to_owned);
            let consumer = opener.map(|module_id| subc_control::ConsumerIdentity {
                module_id: module_id.into(),
                launch_nonce: "nonce".into(),
            });
            let (bind, binding) = bind_route(
                &handler,
                &target,
                &mut target_rx,
                &client,
                identity,
                consumer,
            )
            .await;
            client_rx.recv().await.unwrap();
            assert_eq!(binding.harness, harness);
            assert_eq!(
                binding.build_class.as_deref(),
                (opener == Some("callosum") && build_class == Some("production"))
                    .then_some("production")
            );
            assert_eq!(
                binding.principal,
                opener
                    .map(|module_id| Principal::Reserved {
                        module_id: module_id.into()
                    })
                    .unwrap_or(Principal::Direct)
            );
            assert!(!String::from_utf8_lossy(&bind.body).contains("build_class"));
            let mut normalized: Value = serde_json::from_slice(&bind.body).unwrap();
            normalized.as_object_mut().unwrap().remove("route_channel");
            normalized.as_object_mut().unwrap().remove("epoch");
            let bytes = serde_json::to_vec(&normalized).unwrap();
            if let Some(legacy) = &legacy {
                assert_eq!(&bytes, legacy);
            } else {
                legacy = Some(bytes);
            }
        }
        let warnings: Vec<_> = capture
            .events()
            .into_iter()
            .filter(|event| {
                event.fields.get("message").map(String::as_str)
                    == Some("ignoring build_class from a non-Callosum opener")
            })
            .collect();
        assert_eq!(warnings.len(), usize::from(opener != Some("callosum")));
        for warning in warnings {
            assert_eq!(warning.level, tracing::Level::WARN);
            assert_eq!(warning.fields["connection_id"], "2");
        }
        handler.cleanup_connection(client.connection_id).unwrap();
        assert!(!handler
            .build_class_warned
            .lock()
            .unwrap()
            .contains(&client.connection_id));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn accepted_local_and_tcp_connections_relay_their_own_peer_snapshot() {
    use crate::{
        local_listener,
        server::{serve_listener, serve_local_listener, ServerAuth},
    };
    use subc_transport::{
        authenticate_client, generate_daemon_id, generate_key, ConnectionInfo, Endpoint,
        SCHEMA_VERSION,
    };

    let handler = Arc::new(operator_app_handler(true, false));
    let (target, mut target_rx) =
        operator_app_target(&handler, 50_000, json!(["observed-peer/v1", "operator-app/v1"]))
            .await;
    let router = Arc::new(crate::Router::with_control_handler(Arc::clone(&handler)));
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: Some(PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: tcp.local_addr().unwrap().port(),
        }],
        key: generate_key().unwrap(),
        daemon_id: generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "test".into(),
    };
    let socket_dir = std::env::temp_dir().join(format!("subc-peer-{}", std::process::id()));
    let config = local_listener::LocalListenerConfig::in_socket_dir(&socket_dir);
    let bound = local_listener::bind(&config, &socket_dir.join("connection.json")).unwrap();
    let subc_transport::LocalEndpoint::Unix { path } = bound.endpoint() else {
        panic!("expected Unix endpoint")
    };
    let auth = ServerAuth::new(info.key.clone(), info.daemon_id, info.daemon_ver.clone());
    let tcp_server = tokio::spawn(serve_listener(tcp, Arc::clone(&router), auth.clone()));
    let local_server = tokio::spawn(serve_local_listener(bound, router, auth));
    let mut local = tokio::net::UnixStream::connect(path).await.unwrap();
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", info.endpoints[0].port))
        .await
        .unwrap();
    authenticate_client(&mut local, &info, Duration::from_secs(5))
        .await
        .unwrap();
    authenticate_client(&mut tcp, &info, Duration::from_secs(5))
        .await
        .unwrap();
    for is_local in [true, false] {
        let open = route_open_frame(30, "target", unique_project_root("accepted-peer"));
        if is_local {
            crate::write_frame(&mut local, &open).await.unwrap();
        } else {
            crate::write_frame(&mut tcp, &open).await.unwrap();
        }
        let bind = tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let raw: Value = serde_json::from_slice(&bind.body).unwrap();
        let peer = &raw["observed_peer"];
        if is_local && peer["status"] == "observed" {
            assert_eq!(peer["uid"], rustix::process::geteuid().as_raw());
            assert!(peer.get("sid").is_none());
        } else {
            assert_eq!(peer, &json!({"status":"unobserved"}));
            #[cfg(target_os = "macos")]
            assert!(!is_local, "macOS local peers have audit tokens");
        }
        assert_eq!(raw["principal"], json!({"kind":"direct"}));
        assert!(raw.get("operator_app").is_none(), "is_local={is_local}: {raw}");
        handler
            .handle_control_frame(&target, route_bind_ack(bind.header.corr))
            .await
            .unwrap();
        let reply = if is_local {
            crate::read_frame(&mut local).await.unwrap().unwrap()
        } else {
            crate::read_frame(&mut tcp).await.unwrap().unwrap()
        };
        assert_eq!(reply.header.ty, FrameType::Response);
    }
    tcp_server.abort();
    local_server.abort();
    let _ = tcp_server.await;
    let _ = local_server.await;
    std::fs::remove_dir(&socket_dir).unwrap();
}
#[cfg(windows)]
fn record_windows_peer(handler: &ControlHandler, connection: ConnectionId, pid: u32) {
    use subc_os::local_peer::{CapturedPeer, ObservedPeer as OsPeer, PeerObservation, PeerUser};

    handler.record_captured_peer(
        connection,
        CapturedPeer::from(OsPeer::Observed(PeerObservation {
            user: PeerUser::Sid("S-1-5-21-1".to_string()),
            pid,
            exe: None,
            signing_id: None,
        }))
        .with_windows_start_time(
            subc_os::Process::open(pid)
                .ok()
                .flatten()
                .and_then(|process| process.observe())
                .map(|observed| observed.start_time),
        ),
    );
}

#[cfg(windows)]
#[tokio::test]
async fn operator_app_bind_omits_windows_pid_not_in_launch_table() {
    let handler = operator_app_handler(false, true);
    let (target, mut rx) = operator_app_target(&handler, 1, json!(["operator-app/v1"])).await;
    let pid = std::process::id();
    let process = subc_os::Process::open(pid).unwrap().unwrap();
    handler.launch_table.publish("alfonso-desktop", pid, process, None);
    let (client, _client_rx) = route_ctx(ConnectionId::new(2));
    record_windows_peer(&handler, client.connection_id, pid.wrapping_add(1));
    let identity = BindIdentity::new("unit", "s");
    let (bind, binding) = bind_route(&handler, &target, &mut rx, &client, identity, None).await;
    let raw: Value = serde_json::from_slice(&bind.body).unwrap();
    assert!(raw.get("operator_app").is_none(), "{raw}");
    assert!(binding.operator_app.is_none());
}

#[cfg(windows)]
#[tokio::test]
async fn operator_app_bind_omits_a_replaced_windows_launch_incarnation() {
    let handler = operator_app_handler(false, true);
    let (target, mut rx) = operator_app_target(&handler, 1, json!(["operator-app/v1"])).await;
    let pid = std::process::id();
    let publish = || {
        let process = subc_os::Process::open(pid).unwrap().unwrap();
        handler.launch_table.publish("alfonso-desktop", pid, process, None)
    };
    let original = publish();
    let (client, _client_rx) = route_ctx(ConnectionId::new(2));
    record_windows_peer(&handler, client.connection_id, pid);
    let identity = BindIdentity::new("unit", "s");
    let (bind, _) = bind_route(&handler, &target, &mut rx, &client, identity.clone(), None).await;
    let raw: Value = serde_json::from_slice(&bind.body).unwrap();
    assert_eq!(raw["operator_app"], json!({"app": "alfonso-desktop", "pid": pid}));

    // The same numeric PID can match a new launch, not the existing connection.
    let replacement = publish();
    assert_ne!(replacement, original);
    assert_eq!(handler.launch_table.match_live_pid("alfonso-desktop", pid), Some(replacement));
    let (bind, binding) = bind_route(&handler, &target, &mut rx, &client, identity, None).await;
    let raw: Value = serde_json::from_slice(&bind.body).unwrap();
    assert!(raw.get("operator_app").is_none(), "stale launch: {raw}");
    assert!(binding.operator_app.is_none());
}

#[cfg(windows)]
#[tokio::test]
async fn windows_launch_stamp_is_relayed_only_with_the_windows_switch() {
    for enabled in [false, true] {
        let handler = ControlHandler::default().with_test_operator_app_policy(
            crate::operator_apps::TestOperatorAppPolicy {
                macos_enabled: false,
                windows_enabled: enabled,
                linux_enabled: false,
                app: "fixture",
                requirement: "always",
                floor: semver::Version::new(1, 2, 10),
                windows_path: None,
                linux_path: None,
                windows_breakaway: true,
                linux_force_direct: false,
            },
        );
        let (target, mut rx) = route_ctx(ConnectionId::new(1));
        let mut hello: Value =
            serde_json::from_slice(&hello_frame("target", PROTOCOL_VERSION, 1).body).unwrap();
        hello["manifest"]["capabilities"] = json!({"provides":["operator-app/v1"]});
        hello_via_sink(
            &handler,
            &target,
            &mut rx,
            Frame::build(
                FrameType::Hello,
                control_flags(),
                0,
                0,
                1,
                serde_json::to_vec(&hello).unwrap(),
            )
            .unwrap(),
        )
        .await;
        // A pipe client whose pid matches a live launch entry is stamped with
        // the entry's incarnation; the bind carries it only with the Windows
        // switch on.
        let own_pid = std::process::id();
        let process = subc_os::Process::open(own_pid).unwrap().unwrap();
        let incarnation = handler
            .launch_table
            .publish("fixture", own_pid, process, None);
        let (client, _client_rx) = route_ctx(ConnectionId::new(2));
        record_windows_peer(&handler, client.connection_id, own_pid);
        assert!(handler
            .launch_table
            .is_live_incarnation("fixture", incarnation));
        let identity = BindIdentity::new("unit", "s");
        let (bind, binding) = bind_route(&handler, &target, &mut rx, &client, identity, None).await;
        let raw: Value = serde_json::from_slice(&bind.body).unwrap();
        assert_eq!(
            raw.get("operator_app"),
            enabled
                .then(|| json!({"app": "fixture", "pid": own_pid}))
                .as_ref(),
            "enabled={enabled}"
        );
        // Without the switch no stamp is recorded at all, mirroring the
        // macOS gate; with it the binding carries the stamp and only the
        // relay is gated.
        assert_eq!(binding.operator_app.is_some(), enabled, "enabled={enabled}");
        handler.cleanup_connection(client.connection_id).unwrap();
    }
}
