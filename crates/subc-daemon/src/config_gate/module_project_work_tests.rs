use super::*;
use crate::{
    config_gate::project_registry::EntorhinalProjectRegistry,
    control::{control_flags, ControlHandler, ModuleProjectWork},
    forwarding::ForwardingTable,
    router::{OutboundFrame, RouteCtx},
    server::{config_test_connection_loop, config_test_module_connection_loop},
    FrameSink, Registry, Router,
};
use std::sync::Arc;
use subc_control::ClientControlRequest;
use subc_protocol::{
    manifest::{Concurrency, ExecutionMode, IdentityScope, ModuleManifest, ProviderRole, Tool},
    session::{ModuleControlRequest, ModuleControlResponse},
    BindIdentity, Frame, FrameType, ModuleHelloBody, RouteTarget, PROTOCOL_VERSION,
};
use tokio::{io::DuplexStream, sync::mpsc, task::JoinHandle, time::timeout};

const SHORT_DEADLINE: Duration = Duration::from_secs(1);

struct Setup {
    rig: Rig,
    owner: Arc<RuntimeOwner>,
    registry: Arc<Registry>,
    forwarding: Arc<ForwardingTable>,
    control: Arc<ControlHandler>,
    router: Arc<Router>,
}

impl Setup {
    fn new() -> Self {
        Self::with_supervisor(crate::SupervisorHandle::new(), false)
    }

    /// `stamped` turns protection on, with the settings of `a` approved.
    fn with_supervisor(supervisor: crate::SupervisorHandle, stamped: bool) -> Self {
        let rig = Rig::new();
        let registry = Arc::new(Registry::default());
        let forwarding = Arc::new(ForwardingTable::default());
        let mut owner = rig.owner("module-project-work");
        owner.capturer.projects = Arc::new(EntorhinalProjectRegistry::new(
            registry.clone(),
            forwarding.clone(),
        ));
        owner.project_capture_enabled = true;
        let owner = Arc::new(owner);
        if stamped {
            write(&rig, 1);
            rig.declare(&owner, 10);
            rig.stamp(&owner);
        }
        let control = Arc::new(
            ControlHandler::with_forwarding(registry.clone(), forwarding.clone())
                .with_supervisor(supervisor)
                .with_config_runtime(owner.clone()),
        );
        let router = Arc::new(Router::with_control_handler(control.clone()));
        Self {
            rig,
            owner,
            registry,
            forwarding,
            control,
            router,
        }
    }

    async fn module(&self) -> (ConnectionId, Wire) {
        let (id, stream, task) = config_test_module_connection_loop(self.router.clone());
        let mut wire = Wire { stream, task };
        let manifest = ModuleManifest::builder("a", "0.1.0")
            .protocol_ver(PROTOCOL_VERSION)
            .provides(vec![ProviderRole::ToolProvider {
                tools: vec![Tool {
                    name: "read".into(),
                    description: None,
                    execution_mode: ExecutionMode::Pure,
                    schema: json!({"type":"object"}),
                }],
                identity_scope: vec![IdentityScope::Project, IdentityScope::Session],
                concurrency: Concurrency::ModuleManaged,
                emits_push: false,
                sub_supervises: true,
            }])
            .build();
        wire.send(frame(
            FrameType::Hello,
            1,
            &ModuleHelloBody {
                manifest,
                protocol_ver: PROTOCOL_VERSION,
                control_ops: None,
                launch_nonce: None,
                module_capabilities: None,
                resume_token: None,
            },
        ))
        .await;
        let hello = wire.recv().await;
        assert_eq!(
            hello.header.ty,
            FrameType::HelloAck,
            "{}",
            String::from_utf8_lossy(&hello.body)
        );
        self.owner
            .declare(id, "a", self.rig.declaration.clone(), true)
            .unwrap();
        (id, wire)
    }

    // The target matches production selection, but its receiver deliberately
    // keeps every enumerate request unanswered.
    fn silent_registry(&self) -> (ConnectionId, mpsc::Receiver<OutboundFrame>) {
        let id = ConnectionId::new(900);
        let mut manifest = ModuleManifest::builder("entorhinal", "1.0.0").build();
        manifest.ready = Some(true);
        self.registry
            .register_unpublished_verified_with_control_ops(
                manifest,
                PROTOCOL_VERSION,
                id,
                vec!["projects.enumerate".into()],
                true,
            )
            .unwrap();
        let (sender, receiver) = mpsc::channel(16);
        self.forwarding
            .register_module_connection(
                id,
                "entorhinal".into(),
                PROTOCOL_VERSION,
                Concurrency::ModuleManaged,
                FrameSink::new(sender),
            )
            .unwrap();
        self.registry.publish_registration(id).unwrap();
        (id, receiver)
    }
}

struct Wire {
    stream: DuplexStream,
    task: JoinHandle<std::result::Result<(), crate::server::ConnectionError>>,
}

impl Wire {
    fn new(router: Arc<Router>) -> (ConnectionId, Self) {
        let (id, stream, task) = config_test_connection_loop(router);
        (id, Self { stream, task })
    }

    async fn send(&mut self, frame: Frame) {
        crate::write_frame(&mut self.stream, &frame).await.unwrap();
    }

    async fn recv(&mut self) -> Frame {
        timeout(SHORT_DEADLINE, crate::read_frame(&mut self.stream))
            .await
            .expect("reply must arrive before the test deadline")
            .unwrap()
            .unwrap()
    }

    async fn assert_no_reply(&mut self) {
        use tokio::io::AsyncReadExt;
        let mut byte = [0];
        tokio::select! {
            biased;
            result = self.stream.read(&mut byte) => panic!("expected no reply or EOF, read {result:?}"),
            _ = std::future::ready(()) => {}
        }
    }

    async fn close(self) {
        drop(self.stream);
        self.task.await.unwrap().unwrap();
    }
}

fn frame(ty: FrameType, corr: u64, body: &impl serde::Serialize) -> Frame {
    Frame::build(
        ty,
        control_flags(),
        0,
        0,
        corr,
        serde_json::to_vec(body).unwrap(),
    )
    .unwrap()
}

fn get(corr: u64) -> Frame {
    frame(
        FrameType::Request,
        corr,
        &json!({"op":"config.get", "project_id": format!("p{corr}")}),
    )
}

fn assert_error(reply: Frame, corr: u64, code: &str) {
    assert_eq!(reply.header.corr, corr);
    assert_eq!(
        reply.header.ty,
        FrameType::Error,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(
        serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body)
            .unwrap()
            .code,
        code
    );
}

async fn enumeration(registry: &mut mpsc::Receiver<OutboundFrame>) -> Frame {
    let frame = timeout(SHORT_DEADLINE, registry.recv())
        .await
        .unwrap()
        .unwrap()
        .frame;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&frame.body).unwrap(),
        json!({"op":"projects.enumerate"})
    );
    frame
}

async fn pending_bind(setup: &Setup, module: &mut Wire) -> (Wire, Frame) {
    let (_, mut client) = Wire::new(setup.router.clone());
    client
        .send(frame(
            FrameType::Request,
            2,
            &ClientControlRequest::RouteOpen {
                busy_refusals: None,
                target: RouteTarget::ToolProvider {
                    module_id: "a".into(),
                },
                identity: BindIdentity::new("unit", "session"),
                consumer_identity: None,
                consumer_capabilities: None,
                role_versions: None,
                admission_facts: None,
                scope: None,
            },
        ))
        .await;
    let bind = module.recv().await;
    assert!(matches!(
        serde_json::from_slice::<ModuleControlRequest>(&bind.body).unwrap(),
        ModuleControlRequest::RouteBind { .. }
    ));
    (client, bind)
}

async fn settle_bind(module: &mut Wire, client: &mut Wire, bind: Frame) {
    module
        .send(frame(
            FrameType::Response,
            bind.header.corr,
            &ModuleControlResponse::RouteBindAck {},
        ))
        .await;
    let opened = timeout(SHORT_DEADLINE, crate::read_frame(&mut client.stream))
        .await
        .expect("route.bind ACK must settle before the registry deadline")
        .unwrap()
        .unwrap();
    assert_eq!(opened.header.corr, 2);
    assert_eq!(
        opened.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&opened.body)
    );
}

#[tokio::test(start_paused = true)]
async fn module_project_config_get_does_not_block_same_connection_route_bind_ack() {
    let setup = Setup::new();
    let (_, mut module) = setup.module().await;
    let (_, mut registry) = setup.silent_registry();
    let (mut client, bind) = pending_bind(&setup, &mut module).await;
    module.send(get(10)).await;
    enumeration(&mut registry).await;

    settle_bind(&mut module, &mut client, bind).await;
    module.assert_no_reply().await;

    tokio::time::advance(Duration::from_secs(10)).await;
    assert_error(module.recv().await, 10, "project_registry_unavailable");
    module.close().await;
    client.close().await;
}

/// Whether the file of a note belongs to a workspace is known by another module,
/// which can take ten seconds to answer.
#[tokio::test(start_paused = true)]
async fn a_note_about_a_workspaces_file_does_not_hold_up_the_modules_other_frames() {
    let supervisor = crate::SupervisorHandle::new();
    supervisor.set_spawn_nonce("aft", "launch-nonce".into());
    let setup = Setup::with_supervisor(supervisor, true);
    let (_, mut registry) = setup.silent_registry();
    let (_, stream, task) = config_test_module_connection_loop(setup.router.clone());
    let mut module = Wire { stream, task };
    let mut hello = json!({
        "protocol_ver": PROTOCOL_VERSION,
        "manifest": ModuleManifest::builder("aft", "1.0.0").build(),
    });
    hello["launch_nonce"] = json!("launch-nonce");
    module.send(frame(FrameType::Hello, 1, &hello)).await;
    let ack = module.recv().await;
    assert_eq!(
        ack.header.ty,
        FrameType::HelloAck,
        "{}",
        String::from_utf8_lossy(&ack.body)
    );
    let note = |corr: u64, path: &std::path::Path| {
        let digest = |bytes: &[u8]| Some(subc_config::raw_digest(bytes));
        let note = subc_protocol::session::ConfigEditNote::new(
            path.to_string_lossy(),
            digest(b"before"),
            digest(b"after"),
            subc_protocol::session::ConfigEditBy::Tool,
        );
        frame(FrameType::Request, corr, &note)
    };
    let in_a_workspace = setup.rig.path.join("workspace/.cortexkit/a.jsonc");
    let refused = 10 + crate::control::MAX_WAITING_EDIT_NOTES as u64;
    for corr in 10..refused {
        module.send(note(corr, &in_a_workspace)).await;
        tokio::select! {
            biased;
            _ = enumeration(&mut registry) => {}
            reply = module.recv() => panic!("{corr}: {}", String::from_utf8_lossy(&reply.body)),
        }
    }

    let ping = Frame::build(FrameType::Ping, control_flags(), 0, 0, 5, Vec::new()).unwrap();
    module.send(ping).await;
    let pong = module.recv().await;
    assert_eq!((pong.header.ty, pong.header.corr), (FrameType::Pong, 5));
    module.send(note(refused, &in_a_workspace)).await;
    assert_error(module.recv().await, refused, "config_busy");
    // The service knows this file itself.
    module
        .send(note(6, &setup.rig.path.join("cortexkit/a.jsonc")))
        .await;
    let kept = module.recv().await;
    assert_eq!(kept.header.corr, 6);
    let recorded = |reply: &Frame| {
        serde_json::from_slice::<serde_json::Value>(&reply.body).unwrap()["recorded"] == true
    };
    assert!(recorded(&kept));

    tokio::time::advance(Duration::from_secs(10)).await;
    let mut answered = BTreeSet::new();
    for _ in 10..refused {
        let reply = module.recv().await;
        assert!(!recorded(&reply), "nobody said that this is a workspace");
        answered.insert(reply.header.corr);
    }
    assert_eq!(answered, (10..refused).collect());
    // There is room for the next one.
    module.send(note(refused, &in_a_workspace)).await;
    enumeration(&mut registry).await;
    module.close().await;
}

#[tokio::test(start_paused = true)]
async fn module_project_config_full_queue_refuses_without_running_and_still_settles_bind() {
    let setup = Setup::new();
    let (_, mut module) = setup.module().await;
    let (_, mut registry) = setup.silent_registry();
    let (mut client, bind) = pending_bind(&setup, &mut module).await;
    module.send(get(10)).await;
    enumeration(&mut registry).await;
    let refused = 11 + crate::control::MAX_QUEUED_PROJECT_WORK as u64;
    for corr in 11..=refused {
        module.send(get(corr)).await;
    }
    assert_error(module.recv().await, refused, "config_busy");
    assert!(matches!(
        registry.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    settle_bind(&mut module, &mut client, bind).await;

    // Let every admitted request run in FIFO order. If the refused request
    // also ran, it would make one extra enumerate call after the last reply.
    for corr in 10..refused {
        if corr != 10 {
            enumeration(&mut registry).await;
        }
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_error(module.recv().await, corr, "project_registry_unavailable");
    }
    assert!(timeout(SHORT_DEADLINE, registry.recv()).await.is_err());
    module.assert_no_reply().await;
    module.close().await;
    client.close().await;
}

#[tokio::test(start_paused = true)]
async fn module_project_config_declare_overflow_reports_partial_success_and_admits_bare_get() {
    let setup = Setup::new();
    let mut connection = setup.router.begin_connection();
    let id = connection.id();
    let close = connection.take_close_receiver();
    setup
        .registry
        .register_with_control_ops(
            ModuleManifest::builder("a", "1.0.0").build(),
            PROTOCOL_VERSION,
            id,
            vec![],
        )
        .unwrap();
    let (sender, mut replies) = mpsc::channel(8);
    let ctx = RouteCtx {
        connection_id: id,
        egress: FrameSink::new(sender),
    };
    setup
        .forwarding
        .register_module_connection(
            id,
            "a".into(),
            PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            ctx.egress.clone(),
        )
        .unwrap();
    let mut work = ModuleProjectWork::default();
    work.saturate_for_test(&setup.control, &ctx, "a").await;
    let (_, mut registry) = setup.silent_registry();
    // A user configuration error must still appear in the declaration reply
    // when the project scan is incomplete.
    std::fs::write(setup.rig.path.join("cortexkit/a.jsonc"), b"not JSON").unwrap();
    let declare = frame(FrameType::Request, 1, &setup.rig.declaration);
    let [reply]: [Frame; 1] = setup
        .control
        .handle_control_frame_with_project_work(&ctx, declare, None, false, Some(&mut work))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(reply.header.corr, 1);
    assert_eq!(reply.header.ty, FrameType::Response);
    let receipt: subc_protocol::config::ConfigDeclareReply =
        serde_json::from_slice(&reply.body).unwrap();
    assert!(receipt.problems.project_scan_incomplete);
    assert_eq!(receipt.problems.view_problems.len(), 1);
    assert!(matches!(
        registry.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    write(&setup.rig, 1);
    let bare = frame(FrameType::Request, 2, &ConfigGetRequest::new());
    let get_bare = setup.control.handle_control_frame_with_project_work(
        &ctx,
        bare,
        None,
        false,
        Some(&mut work),
    );
    let flush = async {
        let mut reply = replies.recv().await.unwrap();
        assert_eq!(reply.frame.header.corr, 2);
        assert_eq!(
            reply.frame.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&reply.frame.body)
        );
        reply.flushed.take().unwrap().send(()).unwrap();
    };
    let (result, ()) = timeout(SHORT_DEADLINE, async { tokio::join!(get_bare, flush) })
        .await
        .unwrap();
    assert!(result.unwrap().is_empty());

    // A get refusal with no writer capacity must close rather than fall back
    // to the normal, waiting reply path.
    for corr in 20..28 {
        ctx.egress
            .try_send(frame(FrameType::Pong, corr, &()))
            .unwrap();
    }
    assert!(timeout(
        SHORT_DEADLINE,
        setup.control.handle_control_frame_with_project_work(
            &ctx,
            get(40),
            None,
            false,
            Some(&mut work),
        )
    )
    .await
    .unwrap()
    .unwrap()
    .is_empty());
    let close = timeout(SHORT_DEADLINE, close).await.unwrap().unwrap();
    assert!(close.to_string().starts_with("config_reply_unavailable:"));
    work.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn module_project_config_goodbye_cancels_running_and_queued_work() {
    let setup = Setup::new();
    let (id, mut module) = setup.module().await;
    let (registry_id, mut registry) = setup.silent_registry();
    module.send(get(10)).await;
    let in_flight = enumeration(&mut registry).await;
    module.send(get(11)).await;
    // The Pong fences FIFO admission, not completion of the queued jobs.
    let signal = |kind, corr| Frame::build(kind, control_flags(), 0, 0, corr, vec![]).unwrap();
    module.send(signal(FrameType::Ping, 20)).await;
    assert_eq!(module.recv().await.header.corr, 20);
    module.send(signal(FrameType::Goodbye, 21)).await;
    module.send(signal(FrameType::Ping, 22)).await;
    assert_eq!(module.recv().await.header.corr, 22);
    assert!(setup
        .registry
        .get_module_by_connection(id)
        .unwrap()
        .is_none());
    assert!(setup
        .forwarding
        .pending_module_control_op(registry_id, in_flight.header.corr)
        .unwrap()
        .is_none());
    assert!(setup
        .owner
        .unstamped_project_observations()
        .unwrap()
        .is_empty());
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(matches!(
        registry.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    module.assert_no_reply().await;
    module.close().await;
}
