use super::{OperatorConfirms, OperatorLimits, OperatorProvider, OperatorWithdraw, ProviderResult};
use crate::{
    forwarding::ModuleRouteKey, operator_apps::OperatorAppStamp, router::OutboundFrame,
    ConnectionId, ControlHandler, ForwardingTable, Frame, FrameSink, Registry, RouteCtx, Router,
    ServerAuth, SupervisorHandle,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::{mpsc as blocking, Arc},
    time::Duration,
};
use subc_protocol::{
    manifest::{
        CapabilityDeclarations, Concurrency, ExecutionMode, IdentityScope, ModuleManifest,
        ProviderRole, Tool,
    },
    BindIdentity, Flags, FrameType, ModuleHelloAckBody, ModuleHelloBody, Principal, Priority,
    RouteTarget, PROTOCOL_VERSION,
};
use subc_transport::{authenticate_client, ConnectionInfo, Endpoint, SCHEMA_VERSION};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::{timeout, Instant},
};

const WAIT: Duration = Duration::from_secs(8);
const MODULE: &str = "example-workspace-tools";
const DEVICES: &str = "callosum";
const DEVICE: &str = "1234567890abcdef1234567890abcdef";
const FIXTURE: &str = include_str!("../../../../vectors/operator-review-v1/samples.json");

fn frame(ty: FrameType, corr: u64, subscription: bool, body: &Value) -> Frame {
    Frame::build(
        ty,
        Flags(
            Flags::new(false, Priority::Interactive, false).0
                | if subscription {
                    subc_protocol::FLAG_SUBSCRIPTION
                } else {
                    0
                },
        ),
        0,
        0,
        corr,
        if ty == FrameType::Cancel {
            vec![]
        } else {
            serde_json::to_vec(body).unwrap()
        },
    )
    .unwrap()
}

fn body(frame: &Frame) -> Value {
    serde_json::from_slice(&frame.body).unwrap()
}

fn envelope(frame: &Frame, ty: FrameType, corr: u64) {
    assert_eq!(
        (
            frame.header.ty,
            frame.header.corr,
            frame.header.channel,
            frame.header.epoch
        ),
        (ty, corr, 0, 0),
        "unexpected frame: {:?}",
        frame.header,
    );
}

struct Peer {
    socket: TcpStream,
    id: ConnectionId,
    task: tokio::task::JoinHandle<Result<(), crate::server::ConnectionError>>,
    inbox: VecDeque<Frame>,
}

impl Peer {
    async fn send(&mut self, frame: Frame) {
        crate::write_frame(&mut self.socket, &frame).await.unwrap();
    }

    async fn request(&mut self, corr: u64, body: Value) {
        self.send(frame(FrameType::Request, corr, false, &body))
            .await;
    }

    async fn read(&mut self, context: impl std::fmt::Display) -> Frame {
        timeout(WAIT, crate::read_frame(&mut self.socket))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {context}"))
            .unwrap()
            .expect("daemon closed connection")
    }

    async fn receive(&mut self, corr: u64) -> Frame {
        if let Some(index) = self.inbox.iter().position(|f| f.header.corr == corr) {
            return self.inbox.remove(index).unwrap();
        }
        loop {
            let frame = self.read(format_args!("correlation {corr}")).await;
            if frame.header.corr == corr {
                return frame;
            }
            assert!(self.inbox.len() < 12, "too many unexpected frames");
            self.inbox.push_back(frame);
        }
    }

    async fn rpc(&mut self, corr: u64, input: Value, ty: FrameType) -> Value {
        self.request(corr, input).await;
        let response = self.receive(corr).await;
        envelope(&response, ty, corr);
        body(&response)
    }

    async fn describe(&mut self) -> Value {
        self.rpc(
            900,
            json!({"op":"connection.describe"}),
            FrameType::Response,
        )
        .await
    }

    async fn assert_no_pending_frames(&mut self) {
        self.describe().await;
        assert!(self.inbox.is_empty(), "unexpected frames: {:?}", self.inbox);
    }

    async fn close(self) {
        drop(self.socket);
        timeout(WAIT, self.task).await.unwrap().unwrap().unwrap();
    }
}

struct Provider(mpsc::UnboundedSender<Prompt>);

struct Prompt {
    text: String,
    finish: blocking::Sender<ProviderResult>,
    withdrawn: oneshot::Receiver<()>,
}

struct Withdraw(std::sync::Mutex<Option<oneshot::Sender<()>>>);

impl OperatorWithdraw for Withdraw {
    fn withdraw(&self, _: &str) {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

impl OperatorProvider for Provider {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        panic!("review must use the interactive presence gate, never a summary prompt");
    }

    fn prompt_gate(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        let (finish, reply) = blocking::channel();
        let (withdraw, withdrawn) = oneshot::channel();
        publish(Arc::new(Withdraw(std::sync::Mutex::new(Some(withdraw)))));
        self.0
            .send(Prompt {
                text: text.into(),
                finish,
                withdrawn,
            })
            .unwrap();
        // A provider can still be running after it receives withdrawal. Only
        // the test may release it so a late success can race a fresh press.
        reply
            .recv_timeout(WAIT)
            .expect("test did not release its prompt")
    }
}

struct Daemon {
    listener: TcpListener,
    router: Arc<Router>,
    handler: Arc<ControlHandler>,
    forwarding: Arc<ForwardingTable>,
    supervisor: SupervisorHandle,
    confirms: Arc<OperatorConfirms>,
    prompts: mpsc::UnboundedReceiver<Prompt>,
    next_id: u64,
}

impl Daemon {
    async fn new() -> Self {
        let forwarding = Arc::new(ForwardingTable::default());
        let confirms = forwarding.operator_confirms();
        let (tx, prompts) = mpsc::unbounded_channel();
        confirms.configure(Arc::new(Provider(tx)), OperatorLimits::default());
        let supervisor = SupervisorHandle::new();
        let handler = Arc::new(
            ControlHandler::with_forwarding(Arc::new(Registry::default()), forwarding.clone())
                .with_supervisor(supervisor.clone())
                .with_activity_ledger(
                    std::path::Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap()),
                    "review-fixture".into(),
                ),
        );
        Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            router: Arc::new(Router::with_control_handler(handler.clone())),
            handler,
            forwarding,
            supervisor,
            confirms,
            prompts,
            next_id: 1,
        }
    }

    async fn connect(&mut self) -> Peer {
        let addr = self.listener.local_addr().unwrap();
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let (accepted, _) = self.listener.accept().await.unwrap();
        let key = vec![0x42; 32];
        let daemon_id = [0x24; 16];
        let task = tokio::spawn(crate::handle_connection(
            accepted,
            self.router.clone(),
            ServerAuth::new(key.clone(), daemon_id, "test-subc"),
        ));
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: addr.ip().to_string(),
                port: addr.port(),
            }],
            key,
            daemon_id,
            pid: std::process::id(),
            daemon_ver: "test-subc".into(),
        };
        authenticate_client(&mut socket, &info, WAIT).await.unwrap();
        // Only this fixture accepts connections, serially, on its own Router.
        let id = ConnectionId::new(self.next_id);
        self.next_id += 1;
        let mut peer = Peer {
            socket,
            id,
            task,
            inbox: VecDeque::new(),
        };
        peer.describe().await;
        peer
    }

    fn mark(&self, connection: ConnectionId) {
        self.handler
            .operator_apps
            .lock()
            .unwrap()
            .insert(connection, self.stamp());
    }

    fn stamp(&self) -> OperatorAppStamp {
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut stamp = OperatorAppStamp::fixture("alfonso-desktop", std::process::id());
        // macOS checks the connected process's code signature again before it
        // tells a connection about its rights. These connections come from the
        // test program, which has no such signature, so let the stamp stand.
        #[cfg(target_os = "macos")]
        {
            stamp.delivery_fixture = true;
        }
        stamp
    }

    async fn register(&mut self, id: &str, capabilities: Option<Vec<String>>) -> Peer {
        let mut peer = self.connect().await;
        let nonce = format!("fixture-{id}-nonce");
        let mut manifest = ModuleManifest::builder(id, "0.1.0").protocol_ver(PROTOCOL_VERSION);
        if let Some(provides) = capabilities {
            self.supervisor.set_reserved_nonce(id, nonce.clone());
            manifest = manifest.capabilities(Some(CapabilityDeclarations {
                provides,
                requires: vec![],
                must_never_reach: vec![],
            }));
        } else {
            self.supervisor.set_spawn_nonce(id, nonce.clone());
            manifest = manifest
                .display_name(Some("Example Workspace Tools".into()))
                .unwrap()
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
                    sub_supervises: false,
                }]);
        }
        let mut manifest = manifest.build();
        manifest.ready = Some(true);
        let hello = ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: Some(nonce),
        };
        peer.send(frame(FrameType::Hello, 1, false, &json!(hello)))
            .await;
        let ack = peer.receive(1).await;
        envelope(&ack, FrameType::HelloAck, 1);
        let ack: ModuleHelloAckBody = serde_json::from_slice(&ack.body).unwrap();
        for op in [
            "operator.confirm.review/v1",
            "operator.review_watch",
            "operator.review_answer",
            "operator.review_ready",
            "app.confirm.approve_review",
        ] {
            assert!(
                ack.subc_ops.iter().any(|supported| supported == op),
                "missing {op}"
            );
        }
        self.forwarding.cutover_candidate(id).unwrap();
        peer
    }

    async fn route(&mut self, module: &mut Peer) -> (Peer, ModuleRouteKey, u32) {
        let mut opener = self.connect().await;
        opener
            .request(
                2,
                json!(subc_control::ClientControlRequest::RouteOpen {
                    busy_refusals: None,
                    target: RouteTarget::ToolProvider {
                        module_id: MODULE.into()
                    },
                    identity: BindIdentity::new("review-fixture", "session"),
                    consumer_identity: None,
                    consumer_capabilities: None,
                    role_versions: None,
                    admission_facts: None,
                    scope: None,
                }),
            )
            .await;
        let bind = module.read("route.bind").await;
        envelope(&bind, FrameType::Request, bind.header.corr);
        let subc_protocol::session::ModuleControlRequest::RouteBind {
            route_channel,
            epoch,
            ..
        } = serde_json::from_slice(&bind.body).unwrap()
        else {
            panic!("expected route.bind")
        };
        module
            .send(frame(
                FrameType::Response,
                bind.header.corr,
                false,
                &json!(subc_protocol::session::ModuleControlResponse::RouteBindAck {}),
            ))
            .await;
        envelope(&opener.receive(2).await, FrameType::Response, 2);
        let key = ModuleRouteKey {
            endpoint: self
                .forwarding
                .active_module_endpoint(MODULE)
                .unwrap()
                .unwrap(),
            channel: route_channel,
        };
        // Synthetic opener authority substitutes for OS application attestation.
        self.forwarding
            .alter_operator_binding_for_test(key, |binding| {
                binding.principal = Principal::Direct;
                binding.operator_app = Some(self.stamp());
            });
        (opener, key, epoch)
    }

    async fn prompt(&mut self, text: &str) -> Prompt {
        let prompt = timeout(WAIT, self.prompts.recv())
            .await
            .expect("expected presence prompt")
            .unwrap();
        assert_eq!(prompt.text, text);
        prompt
    }

    fn no_prompt(&mut self) {
        assert!(
            matches!(
                self.prompts.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ),
            "unexpected presence prompt"
        );
        assert!(
            self.confirms.lock().review_prompt.is_none(),
            "unexpected reserved prompt slot"
        );
    }

    async fn slot_released(&self) {
        timeout(WAIT, async {
            while self.confirms.lock().review_prompt.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("provider returned without releasing the prompt slot");
    }
}

fn steps(sample: u64) -> Vec<Value> {
    let vectors: Value = serde_json::from_str(FIXTURE).unwrap();
    vectors["samples"]
        .as_array()
        .unwrap()
        .iter()
        .find(|vector| vector["number"] == sample)
        .unwrap()["cases"][0]["steps"]
        .as_array()
        .unwrap()
        .clone()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}
fn number(value: &Value) -> u64 {
    value.as_u64().unwrap()
}

struct Bindings {
    canonicalize: Value,
    watches: HashMap<u64, u64>,
    paired_corr: Option<u64>,
    review: Option<LiveBindings>,
}

struct LiveBindings {
    id: Value,
    expires: Value,
    computer: String,
    canonical: String,
    digest: String,
    check_code: String,
}

impl Bindings {
    fn new(steps: &[Value]) -> Self {
        Self {
            canonicalize: steps
                .iter()
                .find(|step| step["kind"] == "canonicalize")
                .unwrap()
                .clone(),
            watches: HashMap::new(),
            paired_corr: None,
            review: None,
        }
    }

    fn learn(&mut self, actual: &Value, expected: &Value) {
        if expected["event"] == "snapshot_begin" {
            let live = number(&actual["watch"]);
            assert_ne!(live, 0);
            assert!(
                !self.watches.values().any(|generation| *generation == live),
                "reused watch generation"
            );
            assert!(self
                .watches
                .insert(number(&expected["watch"]), live)
                .is_none());
        }
        if self.review.is_some()
            || !matches!(
                (expected["event"].as_str(), expected["op"].as_str()),
                (Some("open"), _) | (_, Some("presence.request"))
            )
        {
            return;
        }
        let id = &actual["request_id"];
        let expires = &actual["expires_at_ms"];
        assert_eq!(text(id).len(), 32);
        assert!(text(id)
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        assert!(number(expires) > 0);
        let computer =
            super::any_device::computer_name().unwrap_or_else(|| "Unnamed computer".into());

        // Keep the published bytes and change only daemon-assigned fields. Do
        // not freeze the live document with the same encoder under test.
        let fields = &self.canonicalize["fields"];
        let mut bytes = String::from_utf8(
            URL_SAFE_NO_PAD
                .decode(text(&self.canonicalize["canonical"]))
                .unwrap(),
        )
        .unwrap();
        for (field, live) in [
            ("request_id", id.clone()),
            ("expires_at_ms", expires.clone()),
            ("computer_name", json!(computer)),
        ] {
            let before = format!("\"{field}\":{}", fields[field]);
            assert_eq!(bytes.matches(&before).count(), 1);
            bytes = bytes.replacen(&before, &format!("\"{field}\":{live}"), 1);
        }
        let digest = format!("{:x}", Sha256::digest(bytes.as_bytes()));
        let check_code = format!("{}-{}", &digest[..3], &digest[3..6]).to_ascii_uppercase();
        self.review = Some(LiveBindings {
            id: id.clone(),
            expires: expires.clone(),
            computer,
            canonical: URL_SAFE_NO_PAD.encode(bytes),
            digest,
            check_code,
        });
    }

    fn replay_body(&self, mut body: Value) -> Value {
        let Some(fields) = body.as_object_mut() else {
            return body;
        };
        for (field, original) in fields {
            match field.as_str() {
                "watch" => *original = json!(self.watches[&number(original)]),
                "route_channel" | "route_epoch" => (),
                "request_id" => *original = self.review.as_ref().unwrap().id.clone(),
                "expires_at_ms" => *original = self.review.as_ref().unwrap().expires.clone(),
                "review_digest" => *original = json!(self.review.as_ref().unwrap().digest),
                "computer_name" => *original = json!(self.review.as_ref().unwrap().computer),
                "canonical" => *original = json!(self.review.as_ref().unwrap().canonical),
                "review" if original.is_string() => {
                    *original = json!(self.review.as_ref().unwrap().canonical)
                }
                _ => (),
            }
        }
        body
    }

    fn prompt_text(&self, step: &Value) -> String {
        text(&step["text"]).replace(
            text(&self.canonicalize["check_code"]),
            &self.review.as_ref().unwrap().check_code,
        )
    }
}

fn assert_sample(frame: &Frame, ty: FrameType, corr: u64, expected: Value) {
    envelope(frame, ty, corr);
    if ty == FrameType::Cancel {
        assert!(frame.body.is_empty());
    } else {
        let mut actual = body(frame);
        if ty == FrameType::Error && expected.get("message").is_none() {
            actual.as_object_mut().unwrap().remove("message");
        }
        assert_eq!(actual, expected);
    }
}

fn frame_type(step: &Value) -> FrameType {
    match text(&step["type"]) {
        "REQUEST" => FrameType::Request,
        "RESPONSE" => FrameType::Response,
        "PUSH" => FrameType::Push,
        "ERROR" => FrameType::Error,
        "CANCEL" => FrameType::Cancel,
        other => panic!("unknown vector frame type {other}"),
    }
}

fn approve_review() -> Value {
    json!({"op":"app.confirm", "action":"approve_review", "computer":"Büro PC", "check_code":"4F2-9AC"})
}

const APPROVAL_TEXT: &str =
    "Approve the review from Büro PC. Check code 4F2-9AC.\nRequested by: Alfonso";

fn answer(watch: u64, id: &Value, digest: &str) -> Value {
    json!({"op":"operator.review_answer", "watch":watch, "request_id":id, "review_digest":digest, "decision":"approve"})
}

async fn assert_answer(peer: &mut Peer, corr: u64, input: Value, outcome: &str) {
    assert_eq!(
        peer.rpc(corr, input, FrameType::Response).await,
        json!({"op":"operator.review_answer", "outcome":outcome})
    );
}

fn assert_refusal(reply: &Value, code: &str, reason: Option<&str>) {
    assert_eq!(reply["code"], code);
    if let Some(reason) = reason {
        let (cause, group) = match reason {
            "busy" | "provider_stuck" => ("verify_another_open", "wait"),
            "person" => ("verify_declined", "permission"),
            "check_failed" | "provider_error" | "review_unsupported" => ("verify_failed", "defect"),
            "no_presence" => ("verify_nobody_here", "permission"),
            "unsupported_platform" => ("verify_not_possible", "other"),
            "account_without_password" => ("verify_no_password", "sign_in"),
            _ => panic!("no cause expectation for {reason}"),
        };
        assert_eq!(
            reply["detail"],
            json!({"reason": reason, "causes": [{
                "code": cause, "group": group, "module": "subc"
            }]})
        );
    }
}

async fn assert_withdrawn(prompt: &mut Prompt) {
    timeout(WAIT, &mut prompt.withdrawn)
        .await
        .expect("provider did not receive withdrawal")
        .unwrap();
}

async fn run_sample(sample: u64) {
    let steps = steps(sample);
    let mut bindings = Bindings::new(&steps);
    let mut daemon = Daemon::new().await;
    let mut module = daemon.register(MODULE, None).await;
    let (_opener, route, epoch) = daemon.route(&mut module).await;
    let mut peers = HashMap::from([("module".to_owned(), module)]);
    let mut prompts = HashMap::<u64, Prompt>::new();
    let mut held = None;
    let mut bounded_watch = None;
    let mut buffered_begin = None;
    let monotonic_deadline = Instant::now() + Duration::from_secs(290);

    for (index, step) in steps.iter().enumerate() {
        eprintln!(
            "sample {sample}, step {index}: {} {}",
            step["kind"], step["event"]
        );
        match text(&step["kind"]) {
            "canonicalize" => continue,
            "context" => match text(&step["event"]) {
                "connected_devices_ready" => {
                    let caps = serde_json::from_value(step["capabilities"].clone()).unwrap();
                    peers.insert(
                        "connected_devices".into(),
                        daemon.register(DEVICES, Some(caps)).await,
                    );
                }
                "mark" => {
                    assert_eq!(step["mark"], "alfonso-desktop");
                    let name = text(&step["peer"]);
                    if sample == 12 {
                        // Keep snapshot_begin in a one-frame egress queue so
                        // the delivery task cannot offer the review before expiry.
                        let (tx, rx) = mpsc::channel::<OutboundFrame>(1);
                        let ctx = RouteCtx {
                            connection_id: ConnectionId::new(1000),
                            egress: FrameSink::new(tx),
                        };
                        daemon.mark(ctx.connection_id);
                        bounded_watch = Some((ctx, rx));
                    } else {
                        let peer = daemon.connect().await;
                        daemon.mark(peer.id);
                        peers.insert(name.into(), peer);
                    }
                }
                "prompt_started" => {
                    let prompt = daemon.prompt(&bindings.prompt_text(step)).await;
                    assert!(prompts.insert(number(&step["attempt"]), prompt).is_none());
                }
                "prompt_cancelled" => {
                    assert_withdrawn(prompts.get_mut(&number(&step["attempt"])).unwrap()).await
                }
                "provider_returned" => {
                    if sample == 9 && step["attempt"] == 1 {
                        let live = bindings.review.as_ref().unwrap();
                        let desktop = peers.get_mut("desktop_reopened").unwrap();
                        let current = bindings.watches[&8];
                        assert_answer(
                            desktop,
                            930,
                            answer(bindings.watches[&7], &live.id, &live.digest),
                            "not_open",
                        )
                        .await;
                        assert_answer(
                            desktop,
                            931,
                            answer(current, &live.id, &live.digest),
                            "busy",
                        )
                        .await;
                        let reply = desktop.rpc(932, approve_review(), FrameType::Error).await;
                        assert_refusal(&reply, "operator_presence_unavailable", Some("busy"));
                        assert!(daemon.confirms.lock().review_prompt.is_some());
                        assert!(matches!(
                            daemon.prompts.try_recv(),
                            Err(mpsc::error::TryRecvError::Empty)
                        ));
                    }
                    let result = match text(&step["outcome"]) {
                        "verified" => ProviderResult::Approved,
                        "cancelled" => ProviderResult::Declined,
                        other => panic!("unknown provider result {other}"),
                    };
                    prompts
                        .remove(&number(&step["attempt"]))
                        .unwrap()
                        .finish
                        .send(result)
                        .unwrap();
                    daemon.slot_released().await;
                }
                "slot_held" => {
                    assert_eq!(step["by"], "app.confirm");
                    peers
                        .get_mut("desktop")
                        .unwrap()
                        .request(901, approve_review())
                        .await;
                    held = Some(daemon.prompt(APPROVAL_TEXT).await);
                }
                "slot_released" => {
                    assert_eq!(step["by"], "app.confirm");
                    assert!(matches!(
                        daemon.prompts.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                    held.take()
                        .unwrap()
                        .finish
                        .send(ProviderResult::Approved)
                        .unwrap();
                    let reply = peers.get_mut("desktop").unwrap().receive(901).await;
                    envelope(&reply, FrameType::Response, 901);
                    assert_eq!(
                        body(&reply),
                        json!({"op":"app.confirm", "outcome":"confirmed"})
                    );
                }
                "connection_closed" => peers.remove(text(&step["peer"])).unwrap().close().await,
                "revoke_mark" => {
                    let id = peers[text(&step["peer"])].id;
                    assert!(daemon
                        .handler
                        .operator_apps
                        .lock()
                        .unwrap()
                        .remove(&id)
                        .is_some());
                    // Readiness revalidates the live watch against the removed
                    // mark; the later answer must independently refuse authority.
                    let reply = peers
                        .get_mut("module")
                        .unwrap()
                        .rpc(
                            903,
                            json!({"op":"operator.review_ready"}),
                            FrameType::Response,
                        )
                        .await;
                    assert_eq!(reply["desktop"], false);
                }
                "set_wall_clock" => {
                    let live = bindings.review.as_ref().unwrap();
                    // This lower bound was taken before admission, so it must
                    // precede the daemon's monotonic review deadline.
                    assert!(Instant::now() < monotonic_deadline);
                    daemon
                        .confirms
                        .set_review_wall_ms_for_test(number(&live.expires));
                    if let Some((_, rx)) = &bounded_watch {
                        // The next snapshot frame stays blocked until expiry
                        // sends the module's terminal answer.
                        assert_eq!(rx.len(), 1);
                        let reply = peers.get_mut("module").unwrap().receive(101).await;
                        peers.get_mut("module").unwrap().inbox.push_back(reply);
                    }
                    assert!(Instant::now() < monotonic_deadline);
                }
                "expect_open" => {
                    assert_eq!(
                        super::review::pending_queue_count(&daemon.confirms.lock()),
                        1
                    );
                }
                "expect_no_frames" => {
                    for peer in peers.values_mut() {
                        peer.assert_no_pending_frames().await;
                    }
                    daemon.no_prompt();
                }
                event => panic!("unsupported context: {event}"),
            },
            "frame" => {
                let name = text(&step["peer"]);
                let recorded = number(&step["correlation"]);
                let ty = frame_type(step);
                let sub = step["subscription"] == true;
                let to_daemon = step["direction"] == "to_daemon";
                if let Some((ctx, rx)) = bounded_watch.as_mut().filter(|_| name == "desktop") {
                    if to_daemon {
                        assert!(daemon
                            .handler
                            .handle_control_frame(ctx, frame(ty, recorded, sub, &step["body"]))
                            .await
                            .unwrap()
                            .is_empty());
                    } else if step["body"]["event"] == "snapshot_begin" {
                        // Leave snapshot_begin in the one-frame queue until the
                        // wall-clock jump has ended the review.
                        timeout(WAIT, async {
                            while rx.is_empty() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .unwrap();
                        buffered_begin = Some(step["body"].clone());
                    } else {
                        if step["body"]["event"] == "ended" {
                            let begin = rx.recv().await.unwrap().frame;
                            let expected = buffered_begin.take().unwrap();
                            bindings.learn(&body(&begin), &expected);
                            assert_sample(
                                &begin,
                                FrameType::Push,
                                recorded,
                                bindings.replay_body(expected),
                            );
                        }
                        let frame = timeout(WAIT, rx.recv()).await.unwrap().unwrap().frame;
                        assert_sample(
                            &frame,
                            ty,
                            recorded,
                            bindings.replay_body(step["body"].clone()),
                        );
                    }
                    continue;
                }
                let peer = peers.get_mut(name).unwrap();
                if to_daemon {
                    let mut input = bindings.replay_body(step["body"].clone());
                    if input["op"] == "operator.confirm" {
                        input["route_channel"] = json!(route.channel);
                        input["route_epoch"] = json!(epoch);
                    }
                    peer.send(frame(
                        ty,
                        if name == "connected_devices" {
                            bindings.paired_corr.unwrap()
                        } else {
                            recorded
                        },
                        sub,
                        &input,
                    ))
                    .await;
                } else {
                    let (received, corr) =
                        if name == "connected_devices" && bindings.paired_corr.is_none() {
                            let received = peer.read("presence.request").await;
                            let corr = received.header.corr;
                            assert_ne!(corr, 0);
                            bindings.paired_corr = Some(corr);
                            (received, corr)
                        } else {
                            let corr = if name == "connected_devices" {
                                bindings.paired_corr.unwrap()
                            } else {
                                recorded
                            };
                            (peer.receive(corr).await, corr)
                        };
                    if ty != FrameType::Cancel {
                        bindings.learn(&body(&received), &step["body"]);
                    }
                    assert_sample(
                        &received,
                        ty,
                        corr,
                        bindings.replay_body(step["body"].clone()),
                    );
                }
            }
            kind => panic!("unsupported step kind: {kind}"),
        }
    }
    assert!(prompts.is_empty());
    for peer in peers.values_mut() {
        peer.assert_no_pending_frames().await;
    }
    if let Some((_, mut rx)) = bounded_watch {
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    daemon.no_prompt();
}

async fn desktop_authority() {
    let mut daemon = Daemon::new().await;
    let mut module = daemon.register(MODULE, None).await;
    let (_opener, route, epoch) = daemon.route(&mut module).await;
    let mut desktop = daemon.connect().await;
    let mut unmarked = daemon.connect().await;
    let mut marked_without_watch = daemon.connect().await;
    daemon.mark(desktop.id);
    daemon.mark(marked_without_watch.id);
    let watch = json!({"op":"operator.review_watch"});

    // Linux's describe re-attests a local process, not the cached fixture
    // mark. The native Linux app-stamp integration test covers that path.
    #[cfg(not(target_os = "linux"))]
    assert_eq!(
        desktop.describe().await["operator_review"],
        json!({"watch":true,"answer":true})
    );
    assert!(unmarked.describe().await.get("operator_review").is_none());
    for (peer, ty) in [
        (&mut unmarked, FrameType::Error),
        (&mut desktop, FrameType::Push),
    ] {
        peer.send(frame(FrameType::Request, 201, true, &watch))
            .await;
        let first = peer.receive(201).await;
        envelope(&first, ty, 201);
        if ty == FrameType::Error {
            assert_refusal(&body(&first), "operator_carrier_required", None);
        } else {
            assert_eq!(body(&first)["count"], 0);
            let end = peer.receive(201).await;
            envelope(&end, FrameType::Push, 201);
            assert_eq!(
                body(&end),
                json!({"event":"snapshot_end", "watch":body(&first)["watch"]})
            );
        }
    }
    desktop
        .send(frame(FrameType::Request, 202, true, &watch))
        .await;
    let duplicate = desktop.receive(202).await;
    envelope(&duplicate, FrameType::Error, 202);
    assert_refusal(&body(&duplicate), "already_watching", None);

    let mut request = steps(6)
        .into_iter()
        .find(|step| step["body"]["op"] == "operator.confirm")
        .unwrap()["body"]
        .clone();
    request["route_channel"] = json!(route.channel);
    request["route_epoch"] = json!(epoch);
    module.request(101, request.clone()).await;
    let opened = desktop.receive(201).await;
    envelope(&opened, FrameType::Push, 201);
    let open = body(&opened);
    assert_eq!(open["event"], "open");
    let generation = number(&open["watch"]);
    let id = &open["request_id"];
    let digest = text(&open["review_digest"]);
    let reply = unmarked
        .rpc(203, answer(generation, id, digest), FrameType::Error)
        .await;
    assert_refusal(&reply, "operator_carrier_required", None);
    assert_answer(
        &mut marked_without_watch,
        204,
        answer(generation, id, digest),
        "not_open",
    )
    .await;
    let wrong = if digest.starts_with('0') { "1" } else { "0" }.to_owned() + &digest[1..];
    assert_answer(
        &mut desktop,
        205,
        answer(generation, id, &wrong),
        "digest_mismatch",
    )
    .await;
    daemon.no_prompt();
    module.assert_no_pending_frames().await;

    let mut decline = answer(generation, id, digest);
    decline["decision"] = json!("decline");
    assert_answer(&mut desktop, 206, decline, "declined").await;
    let refused = module.receive(101).await;
    envelope(&refused, FrameType::Error, 101);
    assert_refusal(&body(&refused), "operator_declined", Some("person"));
    assert_sample(
        &desktop.receive(201).await,
        FrameType::Push,
        201,
        json!({"event":"ended","watch":generation,"request_id":id,"reason":"answered"}),
    );

    // Keep the Desktop watch open but bind this route to one paired device.
    let mut paired = daemon
        .register(
            DEVICES,
            Some(vec![
                "presence-request/v1".into(),
                "presence-request-review/v1".into(),
            ]),
        )
        .await;
    daemon
        .forwarding
        .alter_operator_binding_for_test(route, |binding| {
            binding.principal = Principal::Reserved {
                module_id: DEVICES.into(),
            };
            binding.harness = format!("fed-phone:{DEVICE}");
            binding.build_class = Some("production".into());
            binding.operator_app = None;
        });
    module.request(102, request).await;
    let offer = paired.read("single-device review offer").await;
    envelope(&offer, FrameType::Request, offer.header.corr);
    let offered = body(&offer);
    assert_eq!(offered["device"], DEVICE);
    assert_answer(
        &mut desktop,
        207,
        answer(
            generation,
            &offered["request_id"],
            text(&offered["review_digest"]),
        ),
        "not_open",
    )
    .await;
    desktop.assert_no_pending_frames().await;
    module.assert_no_pending_frames().await;
    daemon.no_prompt();
    paired.send(frame(FrameType::Response, offer.header.corr, false, &json!({
        "op":"presence.review_answer", "outcome":"unavailable", "reason":"review_unsupported",
        "request_id":offered["request_id"], "review_digest":offered["review_digest"],
    }))).await;
    let refused = module.receive(102).await;
    envelope(&refused, FrameType::Error, 102);
    assert_refusal(
        &body(&refused),
        "operator_presence_unavailable",
        Some("review_unsupported"),
    );
    assert_eq!(
        super::review::pending_queue_count(&daemon.confirms.lock()),
        0
    );
    let path = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
        .join("activity.jsonl");
    let entry = timeout(WAIT, async {
        loop {
            if let Ok(ledger) = tokio::fs::read_to_string(&path).await {
                if let Some(entry) = ledger
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|entry| entry["details"]["request_id"] == offered["request_id"])
                {
                    break entry;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("missing unavailable ledger record for the offered request");
    assert_eq!(entry["kind"], "operator_confirm_outcome");
    assert_eq!(entry["details"]["outcome"], "unavailable");
    assert!(entry["details"].get("answered_on").is_none());
    assert!(entry["details"].get("device").is_none());
    desktop.assert_no_pending_frames().await;
    daemon.no_prompt();
}

async fn paired_desktop_approval() {
    let mut daemon = Daemon::new().await;
    let mut desktop = daemon.connect().await;
    daemon.mark(desktop.id);
    for (field, invalid) in [
        ("computer", json!("")),
        ("computer", json!("Fixture\nPC")),
        ("check_code", json!("4f2-9AC")),
        ("check_code", json!("4F29AC")),
        ("check_code", json!("4G2-9AC")),
    ] {
        let mut input = approve_review();
        input[field] = invalid;
        assert_refusal(
            &desktop.rpc(201, input, FrameType::Error).await,
            "invalid_control_body",
            None,
        );
        daemon.no_prompt();
    }

    daemon.confirms.lock().stuck = Some(super::StuckPrompt::for_test());
    let stuck = desktop.rpc(202, approve_review(), FrameType::Error).await;
    assert_refusal(
        &stuck,
        "operator_presence_unavailable",
        Some("provider_stuck"),
    );
    daemon.no_prompt();
    daemon.confirms.lock().stuck = None;

    for (result, reason) in [
        (ProviderResult::Declined, Some("check_failed")),
        (ProviderResult::Declined, Some("check_failed")),
        (ProviderResult::Declined, Some("check_failed")),
        (ProviderResult::NoPresence, Some("no_presence")),
        (ProviderResult::Unavailable, Some("provider_error")),
        (
            ProviderResult::UnsupportedPlatform,
            Some("unsupported_platform"),
        ),
        (
            ProviderResult::ProviderError {
                reason: subc_presence::ACCOUNT_WITHOUT_PASSWORD,
            },
            Some("account_without_password"),
        ),
        (ProviderResult::Approved, None),
    ] {
        desktop.request(203, approve_review()).await;
        let prompt = daemon.prompt(APPROVAL_TEXT).await;
        prompt.finish.send(result).unwrap();
        let reply = desktop.receive(203).await;
        if let Some(reason) = reason {
            envelope(&reply, FrameType::Error, 203);
            assert_refusal(&body(&reply), "operator_presence_unavailable", Some(reason));
        } else {
            envelope(&reply, FrameType::Response, 203);
            assert_eq!(
                body(&reply),
                json!({"op":"app.confirm","outcome":"confirmed"})
            );
        }
        daemon.no_prompt();
    }

    // When Alfonso closes, the window that it asked for goes, too.
    desktop.request(204, approve_review()).await;
    let mut prompt = daemon.prompt(APPROVAL_TEXT).await;
    desktop.close().await;
    assert_withdrawn(&mut prompt).await;
    prompt.finish.send(ProviderResult::Unavailable).unwrap();
}

const CASE_ENV: &str = "SUBC_TEST_OPERATOR_REVIEW_DESKTOP_CASE";

#[tokio::test]
#[ignore = "started by the review tests with isolated XDG directories"]
async fn isolated_daemon_child() {
    match std::env::var(CASE_ENV).unwrap().as_str() {
        "authority" => desktop_authority().await,
        "approval" => paired_desktop_approval().await,
        sample => run_sample(sample.parse().unwrap()).await,
    }
}

fn isolated(case: &str) {
    let root = cortexkit_test_support::ScratchDir::new("operator-review-desktop");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    for dir in [
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "HOME",
        "USERPROFILE",
    ] {
        let path = root.join(dir);
        std::fs::create_dir(&path).unwrap();
        command.env(dir, path);
    }
    let child = format!(
        "{}::isolated_daemon_child",
        module_path!().split_once("::").unwrap().1
    );
    let output = command
        .args(["--ignored", "--exact", &child, "--nocapture"])
        .env(CASE_ENV, case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "review case {case}:\n{stdout}{stderr}"
    );
}

macro_rules! isolated_cases {
    ($($name:ident => $case:literal),+ $(,)?) => {$ (
        #[test]
        fn $name() { isolated($case); }
    )+};
}

isolated_cases! {
    sample_05_snapshot_approval => "5",
    sample_06_busy_slot => "6",
    sample_07_failed_check_then_decline => "7",
    sample_08_paired_winner_cancels_desktop => "8",
    sample_09_disconnect_keeps_slot_until_provider_returns => "9",
    sample_10_revoked_mark_invalidates_attempt => "10",
    sample_11_wall_clock_expires_review => "11",
    sample_12_ended_replaces_snapshot_open => "12",
    desktop_watch_authority_and_unavailable_device_route => "authority",
    approve_review_validates_and_maps_presence => "approval",
}
