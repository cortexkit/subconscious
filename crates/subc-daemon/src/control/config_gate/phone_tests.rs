use super::*;
use crate::config_gate::{
    capture::{ConfigCapturer, OfflineProjectRegistry},
    runtime::{daemon_review, DeliveryObserver, RuntimeOwner},
    PlanKind,
};
use crate::config_store::{ConfigStore, StoreRoot};
use crate::supervise::{
    HealthConfig, RestartPolicy, SupervisedModule, Supervisor, SupervisorHandle,
};
use serde_json::json;
use std::sync::atomic::Ordering;
use subc_protocol::config::{
    ConfigAppliedRequest, ConfigApplyResult, ConfigDeclareRequest, ConfigGetRequest,
};
use subc_protocol::consent::{ConsentDecision, ConsentRequest, ConsentResponse};
use tokio::sync::mpsc;

const PHONE: ConnectionId = ConnectionId::new(90);
const CALLER: ConnectionId = ConnectionId::new(7);

#[path = "any_device_tests.rs"]
mod any_device_tests;
#[path = "approver_phone_tests.rs"]
mod approver_phone_tests;
#[path = "callers_tests.rs"]
mod callers_tests;
#[path = "phone_cancel_r2_tests.rs"]
mod cancel_r2_tests;
#[path = "phone_cancel_r3_tests.rs"]
mod cancel_r3_tests;
#[path = "phone_cancel_r4_tests.rs"]
mod cancel_r4_tests;
#[path = "edit_note_tests.rs"]
mod edit_note_tests;
#[path = "phone_lifecycle_tests.rs"]
mod lifecycle_tests;
#[path = "one_card_tests.rs"]
mod one_card_tests;
#[path = "pending_settings_tests.rs"]
mod pending_settings_tests;
#[path = "plan_texts_card_tests.rs"]
mod plan_texts_card_tests;
#[path = "project_settings_tests.rs"]
mod project_settings_tests;
#[path = "waiting_modules_tests.rs"]
mod waiting_modules_tests;

struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Admitted;
impl crate::config_gate::ReviewAdmission for Admitted {
    fn check(
        &self,
        registration: &crate::registry::ModuleRegistration,
    ) -> std::result::Result<(), GateError> {
        assert_eq!(registration.manifest.module_id, "callosum");
        assert_eq!(registration.connection_id, PHONE);
        Ok(())
    }
}

/// No question can be asked at this computer.
struct NobodyHere;

impl crate::operator_confirm::OperatorProvider for NobodyHere {
    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
    ) -> crate::operator_confirm::ProviderResult {
        crate::operator_confirm::ProviderResult::Unavailable
    }
}

// How long a test waits for the phone card to arrive. It only stops a hung test:
// the card normally arrives within milliseconds, but a scheduled CI run with the
// whole workspace's tests in parallel once took longer than 5 s.
const PHONE_CARD_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

struct Fixture {
    scratch: Scratch,
    owner: Arc<RuntimeOwner>,
    handler: Arc<ControlHandler>,
    module: SupervisedModule,
    frames: mpsc::Receiver<crate::router::OutboundFrame>,
    sink: crate::FrameSink,
    plan: subc_control::config::ConfigPlanView,
}

async fn status_over_real_server(fixture: &Fixture) {
    status_polls_over_real_server(fixture, 1, false, None).await;
}

fn take_delivery_notification(notifications: &tokio::sync::Notify) -> bool {
    let mut notified = std::pin::pin!(notifications.notified());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    std::future::Future::poll(notified.as_mut(), &mut context).is_ready()
}

async fn status_polls_over_real_server(
    fixture: &Fixture,
    polls: usize,
    require_no_wakes: bool,
    authority_probe: Option<&std::sync::Mutex<Vec<std::thread::ThreadId>>>,
) {
    // Registration and health observations also wake the configuration delivery
    // worker. Hold their gate so only status requests can notify during the check.
    let gate = fixture.owner.module_gate("callosum").unwrap();
    let _observations = if require_no_wakes {
        Some(gate.lock().await)
    } else {
        None
    };
    let router = Arc::new(crate::Router::with_control_handler(fixture.handler.clone()));
    let info = subc_transport::ConnectionInfo {
        schema: subc_transport::SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![],
        key: vec![0x42; 32],
        daemon_id: [0x24; 16],
        pid: std::process::id(),
        daemon_ver: "test".into(),
    };
    static NEXT_SOCKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let cwd = std::env::current_dir().unwrap();
    let relative_root = if cwd == root {
        "target/scratch"
    } else {
        assert_eq!(cwd, root.join("crates/subc-daemon"));
        "../../target/scratch"
    };
    let path = std::path::PathBuf::from(relative_root).join(format!(
        "phone-verdict-{}-{}.sock",
        std::process::id(),
        NEXT_SOCKET.fetch_add(1, Ordering::Relaxed)
    ));
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let bound = crate::local_listener::BoundLocalListener::Unix {
        listener,
        path: path.clone(),
    };
    let server = tokio::spawn(crate::server::serve_local_listener(
        bound,
        router,
        crate::server::ServerAuth::new(info.key.clone(), info.daemon_id, "test"),
    ));
    let mut client = tokio::net::UnixStream::connect(path).await.unwrap();
    subc_transport::authenticate_client(&mut client, &info, std::time::Duration::from_secs(2))
        .await
        .unwrap();
    let notifications = fixture.owner.delivery_notifications();
    if require_no_wakes {
        while take_delivery_notification(&notifications) {}
    }
    let status = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&ConfigControlRequest::Status {}).unwrap(),
    )
    .unwrap();
    for _ in 0..polls {
        subc_transport::write_frame(&mut client, &status)
            .await
            .unwrap();
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            subc_transport::read_frame(&mut client),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(
            reply.header.ty,
            FrameType::Response,
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        if require_no_wakes {
            assert!(
                !take_delivery_notification(&notifications),
                "a read-only status poll must not wake the delivery worker"
            );
        }
    }
    if let Some(probes) = authority_probe {
        assert!(
            probes.lock().unwrap().is_empty(),
            "status polls must not hash program content"
        );
        // Program replacement is observed at the next approval, admission or
        // spawn, not by a status poll. Revalidate the phone approval's live
        // program binding on the serving handler while the real connection
        // remains open.
        assert!(fixture.handler.config_phone_surface().await.is_some());
    }
    server.abort();
}

#[tokio::test]
async fn config_phone_status_polls_never_wake_delivery_without_a_change() {
    let fixture = Fixture::build(true).await;
    status_polls_over_real_server(&fixture, 4, true, None).await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_verdict_hashes_once_off_async_worker_over_real_server() {
    let fixture = Fixture::build(true).await;
    let spawn = fixture
        .handler
        .supervisor
        .registration_spawn(PHONE)
        .unwrap();
    let threads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = threads.clone();
    spawn.set_content_probe_for_test(Arc::new(move || {
        observed.lock().unwrap().push(std::thread::current().id());
        Ok(())
    }));
    let async_thread = std::thread::current().id();
    status_polls_over_real_server(&fixture, 1, false, Some(threads.as_ref())).await;
    let threads = threads.lock().unwrap().clone();
    fixture.stop().await;
    assert_eq!(
        threads.len(),
        1,
        "one phone-surface evaluation hashes content once"
    );
    assert!(
        threads.iter().all(|thread| *thread != async_thread),
        "content verification belongs on a blocking worker"
    );
}

#[tokio::test]
async fn config_phone_verdict_refusal_never_kills_from_real_status_request() {
    let fixture = Fixture::build(true).await;
    let spawn = fixture
        .handler
        .supervisor
        .registration_spawn(PHONE)
        .unwrap();
    spawn.set_content_probe_for_test(Arc::new(|| {
        Err(GateError::new(
            "program_refused",
            "test content witness changed",
        ))
    }));
    status_over_real_server(&fixture).await;
    let refused = spawn.content_was_refused_for_test();
    let alive = fixture.module.status().unwrap().process_alive;
    fixture.stop().await;
    assert!(
        !refused,
        "a phone eligibility verdict must not record refusal or kill the launch"
    );
    assert!(
        alive,
        "a read-only status request must not kill a refused phone surface"
    );
}

impl Fixture {
    async fn new() -> Self {
        Self::build(false).await
    }

    async fn build(lifecycle: bool) -> Self {
        Self::build_with_development_module(lifecycle, false).await
    }

    async fn build_with_development_module(lifecycle: bool, development_module: bool) -> Self {
        Self::build_with_extra_settings(lifecycle, development_module, None).await
    }

    async fn build_with_extra_settings(
        lifecycle: bool,
        development_module: bool,
        extra: Option<serde_json::Value>,
    ) -> Self {
        Self::build_with_projects(lifecycle, development_module, extra, None).await
    }

    /// With `projects`, the modules `a` and `b` take settings from projects, too.
    async fn build_with_projects(
        lifecycle: bool,
        development_module: bool,
        extra: Option<serde_json::Value>,
        projects: Option<Arc<dyn crate::config_gate::project_registry::ProjectRegistry>>,
    ) -> Self {
        Self::build_with_presence(lifecycle, development_module, extra, projects, false).await
    }

    async fn build_with_presence(
        lifecycle: bool,
        development_module: bool,
        extra: Option<serde_json::Value>,
        projects: Option<Arc<dyn crate::config_gate::project_registry::ProjectRegistry>>,
        any_device: bool,
    ) -> Self {
        Self::build_with_proofs(
            lifecycle,
            development_module,
            extra,
            projects,
            any_device,
            false,
        )
        .await
    }

    async fn build_with_proofs(
        lifecycle: bool,
        development_module: bool,
        extra: Option<serde_json::Value>,
        projects: Option<Arc<dyn crate::config_gate::project_registry::ProjectRegistry>>,
        any_device: bool,
        proves: bool,
    ) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/scratch")
            .join(format!(
                "config-phone-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        std::fs::create_dir_all(path.join("store")).unwrap();
        std::fs::create_dir_all(path.join("cortexkit")).unwrap();
        // The owner refuses a folder reached through a symlink, and a build
        // folder can be one when it lives on another disk.
        let path = std::fs::canonicalize(path).unwrap();
        std::fs::copy(
            if development_module {
                crate::config_gate::program::native_fixture_for_test()
            } else {
                std::path::PathBuf::from("/bin/sh")
            },
            path.join("program"),
        )
        .unwrap();
        // Re-sign the copied native fixture before macOS verifies its
        // executable image at launch.
        #[cfg(target_os = "macos")]
        if development_module {
            assert!(std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(path.join("program"))
                .status()
                .unwrap()
                .success());
        }
        // Keep the dummy phone surface's native image stable for content verification:
        // a shell can exec sleep after its own image was sampled.
        let phone_program = std::path::PathBuf::from("/bin/sleep");
        let mut daemon = json!({"version":1,"modules":{
            "a":{"program":path.join("program"),"registration_channel":true,
                "args": if development_module { vec!["sleep"] } else { vec![] }},
            "callosum":{"program":phone_program,"args":["600"],"reserved":true,"registration_channel":true,
                "overlap": if lifecycle { "safe" } else { "exclusive" }}
        }});
        if extra.is_some() {
            daemon["modules"]["b"] =
                json!({"program": path.join("program"), "registration_channel": true});
            std::fs::write(path.join("cortexkit/b.jsonc"), b"{}").unwrap();
        }
        std::fs::write(
            path.join("subc.jsonc"),
            serde_json::to_vec(&daemon).unwrap(),
        )
        .unwrap();
        std::fs::write(path.join("cortexkit/a.jsonc"), b"{\"limit\":1}").unwrap();
        let with_projects = projects.is_some();
        let owner = Self::open_owner(&path, "phone-adapter", projects);
        Self::declare_modules(&path, &owner, with_projects, any_device, extra);
        let view = owner
            .finish_plan(owner.prepare(PlanKind::Stamp).unwrap(), daemon_review)
            .unwrap();
        let facts = ApprovalFacts {
            connection: CALLER.get(),
            owner_uid: true,
            desktop_app: true,
            attested_operator_app: true,
            os_prompt_available: true,
            phone: None,
            caller: Default::default(),
        };
        owner.desktop_view_delivered(CALLER, &view).unwrap();
        let challenge = owner.begin_approval(&view.digest, &facts).unwrap();
        owner
            .finish_approval(
                challenge.attempt(),
                &facts,
                ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
                1,
            )
            .unwrap();
        for (id, connection) in [("a", ConnectionId::new(20)), ("callosum", PHONE)] {
            let view = owner
                .module_get(connection, id, ConfigGetRequest::new())
                .unwrap();
            owner
                .module_view_delivered(connection, id, &view, Instant::now(), true)
                .unwrap();
            let probe = owner.health_probe(connection, id).unwrap().unwrap();
            owner.health_result(probe, true).unwrap();
            let pending = view.pending.unwrap();
            owner
                .module_applied(
                    connection,
                    id,
                    ConfigAppliedRequest::new(
                        pending.generation,
                        pending.attempt.unwrap(),
                        ConfigApplyResult::Ack,
                        vec![],
                    ),
                )
                .unwrap();
        }
        Self::attach(Scratch(path), owner, any_device, proves, None).await
    }

    fn open_owner(
        path: &std::path::Path,
        incarnation: &str,
        projects: Option<Arc<dyn crate::config_gate::project_registry::ProjectRegistry>>,
    ) -> Arc<RuntimeOwner> {
        let with_projects = projects.is_some();
        let owner = RuntimeOwner::new(
            incarnation.into(),
            ConfigStore::open_digest_only_for_tests(
                StoreRoot::from_service_definition(path.join("store")).unwrap(),
            ),
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: path.join("subc.jsonc"),
                config_home: path.to_path_buf(),
                projects: projects.unwrap_or_else(|| Arc::new(OfflineProjectRegistry)),
            },
        );
        Arc::new(if with_projects {
            owner.enable_project_settings()
        } else {
            owner
        })
    }

    fn declare_modules(
        path: &std::path::Path,
        owner: &RuntimeOwner,
        with_projects: bool,
        any_device: bool,
        extra: Option<serde_json::Value>,
    ) {
        let layers = if with_projects {
            json!(["user", "workspace", "project"])
        } else {
            json!(["user"])
        };
        for (id, connection) in [("a", ConnectionId::new(20)), ("callosum", PHONE)] {
            let mut properties = if id == "a" || any_device {
                json!({"limit":{"type":"integer","description":"Limit","default":1}})
            } else {
                json!({})
            };
            if id == "a" && any_device {
                for key in ["first", "second", "third"] {
                    properties[key] = json!({"type":"string","description":key,"default":"before"});
                }
            }
            owner.declare(connection, id, ConfigDeclareRequest::new(json!({
                "$schema":"https://json-schema.org/draft/2020-12/schema","type":"object",
                "properties":properties,
                "unevaluatedProperties":false,"x-ck-layers":layers,"x-ck-apply":"live"
            }), path.join(format!("cortexkit/{id}.jsonc")).to_string_lossy(), vec![]), true).unwrap();
        }
        if let Some(properties) = extra {
            owner.declare(ConnectionId::new(21), "b", ConfigDeclareRequest::new(json!({
                "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object",
                "properties":properties, "unevaluatedProperties":false,
                "x-ck-layers":layers, "x-ck-apply":"live"
            }), path.join("cortexkit/b.jsonc").to_string_lossy(), vec![]), true).unwrap();
        }
    }

    async fn attach(
        scratch: Scratch,
        owner: Arc<RuntimeOwner>,
        any_device: bool,
        proves: bool,
        earlier_plan: Option<subc_control::config::ConfigPlanView>,
    ) -> Self {
        let path = &scratch.0;
        let registry = Arc::new(Registry::default());
        let forwarding = Arc::new(crate::ForwardingTable::default());
        // A Mac always has a prompt of its own, a Linux build server none. A test
        // that wants somebody at the computer says so.
        forwarding
            .operator_confirms()
            .configure(Arc::new(NobodyHere), Default::default());
        let handle = SupervisorHandle::new();
        handle.capture_registration_channels_for_test();
        let supervisor = Supervisor::new_for_test(registry.clone(), RestartPolicy::default())
            .with_handle(handle.clone())
            .with_forwarding(forwarding.clone())
            .with_health_config(HealthConfig {
                cadence: std::time::Duration::from_secs(3600),
                ..Default::default()
            })
            .with_drain_timeout(std::time::Duration::from_millis(10));
        let supervisor = supervisor.with_config_runtime(owner.clone());
        let (config, _) = crate::daemon_config::parse_with_activity(
            &std::fs::read_to_string(path.join("subc.jsonc")).unwrap(),
            path.join("subc.jsonc"),
        )
        .unwrap();
        let spec = config
            .modules
            .iter()
            .find(|entry| entry.module_id == "callosum")
            .unwrap()
            .module_spec();
        let module = supervisor.spawn_async(spec).await.unwrap();
        let nonce = handle.spawn_launch_nonce_for("callosum");
        handle
            .registration_for_test("callosum")
            .unwrap()
            .bind(PHONE);
        let handler = Arc::new(
            ControlHandler::with_forwarding(registry.clone(), forwarding.clone())
                .with_supervisor(handle)
                .with_supervisor_rescan(supervisor, path.join("subc.jsonc"), None)
                .with_config_runtime(owner.clone())
                .with_config_review_admission(Arc::new(Admitted)),
        );
        handler.observed_peers.lock().unwrap().insert(
            CALLER,
            subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
        );
        handler
            .hello_launch_nonces
            .lock()
            .unwrap()
            .record(PHONE, nonce.as_deref());
        let mut manifest = subc_protocol::manifest::ModuleManifest::builder("callosum", "1.0.0")
            .capabilities((any_device || proves).then(|| {
                subc_protocol::manifest::CapabilityDeclarations {
                    provides: [
                        any_device
                            .then_some(subc_protocol::session::ANY_DEVICE_PRESENCE_CAPABILITY),
                        proves.then_some(subc_protocol::session::PRESENCE_REQUEST_CAPABILITY),
                    ]
                    .into_iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect(),
                    requires: vec![],
                    must_never_reach: vec![],
                }
            }))
            .build();
        manifest.ready = Some(true);
        registry
            .register_unpublished_verified_with_control_ops(
                manifest,
                subc_protocol::PROTOCOL_VERSION,
                PHONE,
                [
                    Some(subc_protocol::consent::CONSENT_V1),
                    Some(subc_protocol::consent::CONSENT_STRICT_V1),
                    proves.then_some(subc_protocol::approver::KEYS_V1),
                ]
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect(),
                true,
            )
            .unwrap();
        let (sender, frames) = mpsc::channel(8);
        let sink = crate::FrameSink::new(sender);
        forwarding
            .register_module_connection(
                PHONE,
                "callosum".into(),
                subc_protocol::PROTOCOL_VERSION,
                subc_protocol::manifest::Concurrency::ModuleManaged,
                sink.clone(),
            )
            .unwrap();
        registry.publish_registration(PHONE).unwrap();
        // Manual registration can precede confirmation that macOS has started
        // the module. Its reportable pid is published after that confirmation.
        // The wait is longer than the launch limit, so a slow start shows up as
        // the supervisor's own refusal and not as this fixture giving up.
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        loop {
            let status = module.status().unwrap();
            if status.enabled
                && status.process_alive
                && status.registration_active
                && status.pid.is_some()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < ready_deadline,
                "phone fixture did not finish exec and registration: {status:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let plan = earlier_plan.unwrap_or_else(|| {
            std::fs::write(path.join("cortexkit/a.jsonc"), b"{\"limit\":2}").unwrap();
            owner
                .finish_plan(owner.prepare(PlanKind::Change).unwrap(), daemon_review)
                .unwrap()
        });
        Self {
            scratch,
            owner,
            handler,
            module,
            frames,
            sink,
            plan,
        }
    }

    async fn restart_with_projects(
        self,
        projects: Arc<dyn crate::config_gate::project_registry::ProjectRegistry>,
    ) -> Self {
        let Self {
            scratch,
            owner,
            handler,
            module,
            frames,
            sink,
            plan,
        } = self;
        handler.registry.deregister_connection(PHONE).unwrap();
        module.stop().await.unwrap();
        drop((owner, handler, module, frames, sink));
        let owner = Self::open_owner(&scratch.0, "phone-adapter-restarted", Some(projects));
        Self::declare_modules(
            &scratch.0,
            &owner,
            true,
            false,
            Some(one_card_tests::limit()),
        );
        Self::attach(scratch, owner, false, false, Some(plan)).await
    }

    fn apply(
        &self,
    ) -> tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>> {
        self.apply_with_corr(881)
    }

    fn apply_with_corr(
        &self,
        correlation: u64,
    ) -> tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>> {
        self.apply_as(CALLER, correlation)
    }

    fn apply_as(
        &self,
        connection: ConnectionId,
        correlation: u64,
    ) -> tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>> {
        self.send_apply(connection, correlation, None)
    }

    /// Send the card for this plan, as the service does for a changed file. The
    /// request has a number of its own, so that a test can cancel it.
    fn card(
        &self,
    ) -> tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>> {
        let automatic = super::one_card::AutomaticSettingsAttempt {
            token: self.owner.next_settings_request_order(),
            feedback: None,
            replaces: None,
            of_a_project: false,
        };
        self.send_apply(CALLER, 881, Some(automatic))
    }

    fn send_apply(
        &self,
        connection: ConnectionId,
        correlation: u64,
        automatic: Option<super::one_card::AutomaticSettingsAttempt>,
    ) -> tokio::task::JoinHandle<std::result::Result<ConfigControlResponse, GateError>> {
        let handler = self.handler.clone();
        let owner = self.owner.clone();
        let digest = self.plan.digest.clone();
        let (sender, _) = mpsc::channel(1);
        tokio::spawn(async move {
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                correlation,
                serde_json::to_vec(&ConfigControlRequest::Apply {
                    digest: digest.clone(),
                })
                .unwrap(),
            )
            .unwrap();
            handler
                .execute_config_request_from(
                    &RouteCtx {
                        connection_id: connection,
                        egress: crate::FrameSink::new(sender),
                    },
                    &frame,
                    owner,
                    ConfigControlRequest::Apply { digest },
                    automatic,
                )
                .await
        })
    }

    async fn request(&mut self) -> (u64, ConsentRequest) {
        let (corr, request, _) = self.request_with_wire().await;
        (corr, request)
    }

    async fn request_with_wire(&mut self) -> (u64, ConsentRequest, Vec<u8>) {
        let (corr, request, raw) = self.next_phone_request().await;
        assert_eq!(request.plan_digest, self.plan.digest);
        assert_eq!(request.plan, self.plan.plan);
        (corr, request, raw)
    }

    async fn next_phone_request(&mut self) -> (u64, ConsentRequest, Vec<u8>) {
        let mut outbound = tokio::time::timeout(PHONE_CARD_BOUND, self.frames.recv())
            .await
            .expect("trusted active phone must receive the card")
            .expect("phone request");
        assert_eq!(outbound.frame.header.ty, FrameType::Request);
        let request: ConsentRequest = serde_json::from_slice(&outbound.frame.body).unwrap();
        assert!(request.is_consistent());
        if let Some(flushed) = outbound.flushed.take() {
            let _ = flushed.send(());
        }
        (
            outbound.frame.header.corr,
            request,
            outbound.frame.body.to_vec(),
        )
    }

    fn answer(&self, connection: ConnectionId, correlation: u64, request: &ConsentRequest) {
        let body =
            serde_json::to_vec(&ConsentResponse::new(request, ConsentDecision::Approved)).unwrap();
        assert!(!serde_json::from_slice::<serde_json::Value>(&body)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("op"));
        let frame = Frame::build(
            FrameType::Response,
            control_flags(),
            0,
            0,
            correlation,
            body,
        )
        .unwrap();
        assert!(self
            .handler
            .handle_module_relay_response(connection, frame)
            .unwrap()
            .is_empty());
    }

    fn reject(&self, correlation: u64, code: &str) {
        let frame = Frame::build(
            FrameType::Error,
            control_flags(),
            0,
            0,
            correlation,
            serde_json::to_vec(&subc_protocol::ErrorBody::new(code, "card unavailable")).unwrap(),
        )
        .unwrap();
        assert!(self
            .handler
            .handle_module_relay_response(PHONE, frame)
            .unwrap()
            .is_empty());
    }

    async fn stop(self) {
        self.handler.registry.deregister_connection(PHONE).unwrap();
        self.module.stop().await.unwrap();
        drop(self.scratch);
    }
}

#[tokio::test]
async fn config_phone_channel_surface_requires_current_live_binding() {
    let fixture = Fixture::build(true).await;
    let registration = fixture
        .handler
        .registry
        .get_module("callosum")
        .unwrap()
        .unwrap();
    let old = fixture
        .handler
        .supervisor
        .registration_spawn(PHONE)
        .unwrap();
    assert!(fixture.handler.config_phone_surface().await.is_some());
    fixture
        .handler
        .supervisor
        .forget_registration_connection(PHONE);
    assert!(
        fixture.handler.config_phone_surface().await.is_none(),
        "a claimed module id without its channel binding is not a phone surface"
    );
    old.bind(PHONE);
    assert!(fixture.handler.config_phone_surface().await.is_some());
    let previous = fixture.module.status().unwrap().spawn_generation;
    fixture.module.restart(None).await.unwrap();
    // The dummy process has no reader to perform connection teardown on stop.
    fixture.handler.cleanup_connection(PHONE).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fixture.module.status().unwrap().spawn_generation <= previous
            || fixture.module.status().unwrap().pid.is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "replacement launch did not become current: {error}; {:?}",
            fixture.module.status()
        )
    });
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    fixture
        .handler
        .registry
        .register_unpublished_verified_with_control_ops(
            registration.manifest,
            subc_protocol::PROTOCOL_VERSION,
            PHONE,
            registration.control_ops,
            true,
        )
        .unwrap();
    fixture
        .handler
        .registry
        .publish_registration(PHONE)
        .unwrap();
    fixture
        .handler
        .forwarding
        .register_module_connection(
            PHONE,
            "callosum".into(),
            subc_protocol::PROTOCOL_VERSION,
            subc_protocol::manifest::Concurrency::ModuleManaged,
            fixture.sink.clone(),
        )
        .unwrap();
    old.bind(PHONE);
    assert!(
        fixture.handler.config_phone_surface().await.is_none(),
        "the previous launch's channel cannot vouch for the replacement generation"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_relay_approves_the_exact_plan_with_wire_correlation_and_records_channel() {
    let mut fixture = Fixture::new().await;
    let apply = fixture.card();
    let (correlation, request) = fixture.request().await;
    assert_eq!(
        correlation, 1,
        "the endpoint's first wire correlation differs from approval attempt 2"
    );
    fixture.answer(ConnectionId::new(91), correlation, &request);
    fixture.answer(PHONE, correlation + 1, &request);
    assert!(!apply.is_finished());
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    let callosum_gate = fixture.owner.module_gate("callosum").unwrap();
    let held = callosum_gate.lock().await;
    fixture.answer(PHONE, correlation, &request);
    tokio::task::yield_now().await;
    assert!(
        !apply.is_finished(),
        "phone authority cannot change while approval commits"
    );
    drop(held);
    assert!(matches!(
        apply.await.unwrap().unwrap(),
        ConfigControlResponse::Applied { generation: 2, .. }
    ));
    let (history, _) = fixture.owner.history().unwrap();
    assert_eq!(
        history[1].approval_channel,
        subc_config::ApprovalChannel::PhoneCard
    );
    assert!(
        fixture.frames.try_recv().is_err(),
        "answered cards need no withdrawal"
    );
    fixture.stop().await;
}

async fn assert_phone_error_preserves_plan(reply_code: &str, expected_code: &str) {
    let mut fixture = Fixture::new().await;
    let apply = fixture.card();
    let (correlation, _) = fixture.request().await;
    fixture.reject(correlation, reply_code);
    assert_eq!(apply.await.unwrap().unwrap_err().code, expected_code);
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    let facts = fixture
        .handler
        .config_approval_facts(&RouteCtx {
            connection_id: CALLER,
            egress: crate::FrameSink::new(mpsc::channel(1).0),
        })
        .await;
    assert!(fixture
        .owner
        .begin_approval(&fixture.plan.digest, &facts)
        .is_ok());
    fixture.owner.disconnected(CALLER);
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_relay_surface_unavailable_error_preserves_the_pending_plan() {
    assert_phone_error_preserves_plan(
        "approval_surface_unavailable",
        "approval_surface_unavailable",
    )
    .await;
}

#[tokio::test]
async fn config_phone_relay_other_error_still_declines_and_preserves_the_pending_plan() {
    assert_phone_error_preserves_plan("card_rejected", "approval_declined").await;
}

#[tokio::test(start_paused = true)]
async fn config_phone_relay_deadline_withdraws_once_and_a_late_answer_changes_nothing() {
    let mut fixture = Fixture::new().await;
    let apply = fixture.card();
    let mut outbound = fixture.frames.recv().await.unwrap();
    let correlation = outbound.frame.header.corr;
    let request: ConsentRequest = serde_json::from_slice(&outbound.frame.body).unwrap();
    tokio::time::advance(std::time::Duration::from_secs(299)).await;
    outbound.flushed.take().unwrap().send(()).unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_millis(999)).await;
    assert!(!apply.is_finished());
    assert!(fixture.frames.try_recv().is_err());
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    // Nobody answered, which is no person's "no".
    assert_eq!(
        apply.await.unwrap().unwrap_err().code,
        "settings_card_expired"
    );
    let cancel = fixture.frames.recv().await.unwrap();
    assert_eq!(cancel.frame.header.ty, FrameType::Cancel);
    assert_eq!(cancel.frame.header.corr, correlation);
    assert!(cancel.frame.body.is_empty());
    fixture.answer(PHONE, correlation, &request);
    tokio::time::advance(crate::config_gate::CONFIG_PHONE_APPROVAL_TIMEOUT).await;
    assert!(
        fixture.frames.try_recv().is_err(),
        "the expired attempt withdraws only once"
    );
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    assert!(
        fixture
            .owner
            .begin_approval(
                &fixture.plan.digest,
                &fixture
                    .handler
                    .config_approval_facts(&RouteCtx {
                        connection_id: CALLER,
                        egress: crate::FrameSink::new(mpsc::channel(1).0),
                    })
                    .await
            )
            .is_ok(),
        "an unanswered card preserves the reviewed plan"
    );
    fixture.owner.disconnected(CALLER);
    fixture.stop().await;
}

#[tokio::test(start_paused = true)]
async fn config_phone_relay_cancel_disconnect_and_target_change_withdraw_without_waiting() {
    for event in 0..4 {
        let mut fixture = Fixture::new().await;
        let apply = fixture.card();
        let (correlation, request) = fixture.request().await;
        match event {
            0 => {
                let (sender, _) = mpsc::channel(1);
                let ctx = RouteCtx {
                    connection_id: CALLER,
                    egress: crate::FrameSink::new(sender),
                };
                let cancel =
                    Frame::build(FrameType::Cancel, control_flags(), 0, 0, 881, vec![]).unwrap();
                assert!(fixture
                    .handler
                    .handle_control_frame(&ctx, cancel)
                    .await
                    .unwrap()
                    .is_empty());
            }
            1 => fixture.owner.disconnected(PHONE),
            2 => fixture.owner.disconnected(CALLER),
            _ => {
                let candidate = ConnectionId::new(91);
                fixture.owner.declare(candidate, "callosum", ConfigDeclareRequest::new(json!({
                    "$schema":"https://json-schema.org/draft/2020-12/schema","type":"object",
                    "properties":{},"unevaluatedProperties":false,"x-ck-layers":["user"],"x-ck-apply":"live"
                }), fixture.scratch.0.join("cortexkit/callosum.jsonc").to_string_lossy(), vec![]), false).unwrap();
                let gate = fixture.owner.module_gate("callosum").unwrap();
                let _gate = gate.lock().await;
                fixture
                    .owner
                    .promoted(candidate, "callosum", Instant::now())
                    .unwrap();
            }
        }
        assert_eq!(
            apply.await.unwrap().unwrap_err().code,
            "approval_surface_unavailable"
        );
        let cancel = fixture.frames.recv().await.unwrap();
        assert_eq!(cancel.frame.header.ty, FrameType::Cancel);
        assert_eq!(cancel.frame.header.corr, correlation);
        fixture.answer(PHONE, correlation, &request);
        assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
        assert!(fixture.frames.try_recv().is_err());
        fixture.stop().await;
    }
}

#[tokio::test]
async fn config_phone_surface_requires_compiled_policy_and_current_program_binding() {
    let mut fixture = Fixture::new().await;
    assert!(fixture.handler.config_phone_surface().await.is_some());
    // Cards for changed settings don't bring the question about a program that
    // somebody built itself with them.
    let development = fixture.handler.development_approval_facts(CALLER).await;
    assert!(development.phone.is_none());
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .operator_app_policy
        .settings_cards = false;
    assert!(fixture.handler.config_phone_surface().await.is_none());
    let facts = fixture
        .handler
        .config_approval_facts(&RouteCtx {
            connection_id: CALLER,
            egress: crate::FrameSink::new(mpsc::channel(1).0),
        })
        .await;
    assert_eq!(
        fixture
            .owner
            .begin_approval(&fixture.plan.digest, &facts)
            .unwrap_err()
            .code,
        "approval_surface_unavailable"
    );
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .operator_app_policy
        .settings_cards = true;
    let binding = fixture
        .handler
        .supervisor
        .registration_spawn(PHONE)
        .unwrap();
    fixture
        .handler
        .supervisor
        .forget_registration_connection(PHONE);
    assert!(fixture.handler.config_phone_surface().await.is_none());
    binding.bind(PHONE);
    assert!(fixture.handler.config_phone_surface().await.is_some());
    binding.retire();
    assert!(fixture.handler.config_phone_surface().await.is_none());
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_relay_full_writer_queue_preserves_owned_withdrawal_and_blocks_new_cards() {
    let mut fixture = Fixture::new().await;
    let worker = fixture.handler.spawn_config_delivery_worker().unwrap();
    let apply = fixture.card();
    let (correlation, request) = fixture.request().await;
    for corr in 0..8 {
        fixture
            .sink
            .try_send(
                Frame::build(
                    FrameType::Push,
                    control_flags(),
                    0,
                    0,
                    corr,
                    br#"{"op":"test.backpressure"}"#.to_vec(),
                )
                .unwrap(),
            )
            .unwrap();
    }
    assert!(fixture.owner.cancel_approval_request(CALLER, 881));
    assert_eq!(
        apply.await.unwrap().unwrap_err().code,
        "approval_surface_unavailable"
    );
    assert!(
        fixture.handler.config_phone_surface().await.is_none(),
        "the old card must be withdrawn before another can be allocated on this endpoint"
    );
    for _ in 0..8 {
        assert_eq!(
            fixture.frames.recv().await.unwrap().frame.header.ty,
            FrameType::Push
        );
    }
    let mut cancel = fixture.frames.recv().await.unwrap();
    assert_eq!(cancel.frame.header.ty, FrameType::Cancel);
    assert_eq!(cancel.frame.header.corr, correlation);
    cancel.flushed.take().unwrap().send(()).unwrap();
    tokio::time::timeout(PHONE_CARD_BOUND, async {
        while fixture.handler.config_phone_surface().await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    fixture.answer(PHONE, correlation, &request);
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    worker.abort();
    let _ = worker.await;
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_answer_commit_timeout_records_nothing_and_preserves_the_plan() {
    let mut fixture = Fixture::new().await;
    tokio::time::pause();
    let operation = fixture.handler.supervisor.operation_lock();
    let held = operation.lock().await;
    let apply = fixture.card();
    let (correlation, request) = fixture.request().await;
    fixture.answer(PHONE, correlation, &request);
    let error = tokio::time::timeout(std::time::Duration::from_secs(31), apply)
        .await
        .expect("an answered card must not wait indefinitely for the commit locks")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, "config_commit_timeout");
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    drop(held);
    let facts = fixture
        .handler
        .config_approval_facts(&RouteCtx {
            connection_id: CALLER,
            egress: crate::FrameSink::new(mpsc::channel(1).0),
        })
        .await;
    assert!(fixture
        .owner
        .begin_approval(&fixture.plan.digest, &facts)
        .is_ok());
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_answer_expiring_just_before_publication_records_nothing() {
    let mut fixture = Fixture::new().await;
    tokio::time::pause();
    // Idle auto-advance must not outrun the blocking worker before it reaches
    // the controlled boundary; only the test advances this clock.
    let clock = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let (started, at_commit_point) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    fixture.owner.set_prepublication_hook(move || {
        let _ = started.send(());
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    });
    let apply = fixture.card();
    let (correlation, request) = fixture.request().await;
    fixture.answer(PHONE, correlation, &request);
    at_commit_point.await.unwrap();
    tokio::time::advance(std::time::Duration::from_secs(30)).await;
    release.send(()).unwrap();
    let error = apply.await.unwrap().unwrap_err();
    assert_eq!(error.code, "config_commit_timeout");
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    clock.abort();
    fixture.stop().await;
}

#[tokio::test]
async fn config_phone_answer_publication_started_before_deadline_returns_its_committed_result() {
    let mut fixture = Fixture::new().await;
    tokio::time::pause();
    let clock = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    let (started, publication) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    fixture.owner.set_publication_hook(move || {
        let _ = started.send(());
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    });
    let apply = fixture.card();
    let (correlation, request) = fixture.request().await;
    fixture.answer(PHONE, correlation, &request);
    publication.await.unwrap();
    tokio::time::advance(std::time::Duration::from_secs(31)).await;
    tokio::task::yield_now().await;
    assert!(
        !apply.is_finished(),
        "a started publication must not report a false timeout"
    );
    release.send(()).unwrap();
    assert!(matches!(
        apply.await.unwrap().unwrap(),
        ConfigControlResponse::Applied { generation: 2, .. }
    ));
    assert_eq!(fixture.owner.history().unwrap().0.len(), 2);
    clock.abort();
    fixture.stop().await;
}

#[derive(Clone)]
struct PendingPresence(Arc<PendingPresenceState>);

struct PendingPresenceState {
    done: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
    events: mpsc::UnboundedSender<&'static str>,
}

impl crate::operator_confirm::OperatorWithdraw for PendingPresence {
    fn withdraw(&self, _: &str) {
        let mut done = self.0.done.lock().unwrap();
        if !*done {
            *done = true;
            let _ = self.0.events.send("withdrawn");
            self.0.wake.notify_all();
        }
    }
}

impl crate::operator_confirm::OperatorProvider for PendingPresence {
    fn config_gate_ready(&self) -> bool {
        true
    }

    fn prompt(
        &self,
        _: &str,
        _: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
    ) -> crate::operator_confirm::ProviderResult {
        let _ = self.0.events.send("unexpected generic prompt");
        crate::operator_confirm::ProviderResult::Unavailable
    }

    fn prompt_gate(
        &self,
        _: &str,
        started: Box<dyn FnOnce(Arc<dyn crate::operator_confirm::OperatorWithdraw>) + Send>,
    ) -> crate::operator_confirm::ProviderResult {
        started(Arc::new(self.clone()));
        let _ = self.0.events.send("shown");
        let mut done = self.0.done.lock().unwrap();
        while !*done {
            done = self.0.wake.wait(done).unwrap();
        }
        crate::operator_confirm::ProviderResult::Unavailable
    }
}

async fn connection_approval_withdrawal(disconnect: bool, early_cancel: bool) {
    use crate::operator_confirm::OperatorWithdraw;
    let mut fixture = Fixture::new().await;
    let (events, mut presence_events) = mpsc::unbounded_channel();
    let presence = PendingPresence(Arc::new(PendingPresenceState {
        done: std::sync::Mutex::new(false),
        wake: std::sync::Condvar::new(),
        events,
    }));
    fixture.plan = fixture
        .owner
        .finish_plan(
            fixture.owner.prepare(PlanKind::Change).unwrap(),
            |old, new| {
                let mut changes = daemon_review(old, new)?;
                let mut field = subc_config::FieldChange::new(
                    "a",
                    "/limit",
                    subc_config::RecordedValue::Value { value: json!(1) },
                    subc_config::RecordedValue::Value { value: json!(2) },
                    subc_config::ApplyKind::Live,
                );
                field.old_source = subc_config::Layer::User;
                field.new_source = subc_config::Layer::User;
                changes.fields = vec![field];
                Ok(changes)
            },
        )
        .unwrap();
    fixture.owner.set_os_prompt_policy_for_tests();
    fixture
        .handler
        .forwarding
        .operator_confirms()
        .configure(Arc::new(presence.clone()), Default::default());
    let router = Arc::new(crate::Router::with_control_handler(fixture.handler.clone()));
    let (connection, socket, server) = crate::server::config_test_connection_loop(router);
    fixture.handler.observed_peers.lock().unwrap().insert(
        connection,
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let facts = fixture
        .handler
        .config_approval_facts(&RouteCtx {
            connection_id: connection,
            egress: crate::FrameSink::new(mpsc::channel(1).0),
        })
        .await;
    assert!(facts.os_prompt_available);
    let challenge = fixture
        .owner
        .begin_approval(&fixture.plan.digest, &facts)
        .unwrap();
    assert!(
        matches!(challenge, ApprovalChallenge::OsPrompt { .. }),
        "OS fixture must select the compact prompt"
    );
    fixture.owner.cancel_approval(challenge.attempt());
    let mut socket = Some(socket);
    let apply = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        881,
        serde_json::to_vec(&ConfigControlRequest::Apply {
            digest: fixture.plan.digest.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    crate::write_frame(socket.as_mut().unwrap(), &apply)
        .await
        .unwrap();
    if early_cancel {
        // Both frames enter the reader without waiting for any prompt or task
        // tracking. The reader must reserve cancellation before it defers Apply.
        let cancel = Frame::build(FrameType::Cancel, control_flags(), 0, 0, 881, vec![]).unwrap();
        crate::write_frame(socket.as_mut().unwrap(), &cancel)
            .await
            .unwrap();
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::read_frame(socket.as_mut().unwrap()),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let error: subc_protocol::ErrorBody = serde_json::from_slice(&response.body).unwrap();
        presence.withdraw("test cleanup");
        drop(socket);
        tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut shown = false;
        while let Ok(event) = presence_events.try_recv() {
            shown |= event == "shown" || event == "unexpected generic prompt";
        }
        assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
        fixture.stop().await;
        assert_eq!(
            error.code, "approval_surface_unavailable",
            "an immediate Cancel must cancel Apply, not become unknown_subscription"
        );
        assert!(
            !shown,
            "an Apply cancelled in the reader must never open a prompt"
        );
        return;
    }
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), presence_events.recv())
            .await
            .unwrap(),
        Some("shown")
    );
    if disconnect {
        drop(socket.take());
    } else {
        let cancel = Frame::build(FrameType::Cancel, control_flags(), 0, 0, 881, vec![]).unwrap();
        crate::write_frame(socket.as_mut().unwrap(), &cancel)
            .await
            .unwrap();
    }
    let withdrawn = matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), presence_events.recv()).await,
        Ok(Some("withdrawn"))
    );
    // The withdrawal is observed before the cleanup, which always releases the
    // blocked prompt and so can't turn a missing withdrawal into a passing test.
    presence.withdraw("test cleanup");
    drop(socket);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    fixture.stop().await;
    assert!(
        withdrawn,
        "connection_loop must withdraw a pending approval: disconnect={disconnect}"
    );
}

#[tokio::test]
async fn config_connection_loop_os_cancel_withdraws_without_recording() {
    connection_approval_withdrawal(false, false).await;
}

#[tokio::test]
async fn config_connection_loop_os_disconnect_withdraws_without_recording() {
    connection_approval_withdrawal(true, false).await;
}

/// Only the service sends cards. A program could send them without end, each in
/// the place of the last one.
#[tokio::test]
async fn a_program_that_applies_a_plan_sends_no_card() {
    let mut fixture = Fixture::new().await;
    assert!(
        fixture.handler.config_phone_surface().await.is_some(),
        "a paired device is there"
    );
    let router = Arc::new(crate::Router::with_control_handler(fixture.handler.clone()));
    let (connection, mut socket, server) = crate::server::config_test_connection_loop(router);
    fixture.handler.observed_peers.lock().unwrap().insert(
        connection,
        subc_protocol::peer::ObservedPeer::observed_uid(subc_os::effective_uid()),
    );
    let apply = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        881,
        serde_json::to_vec(&ConfigControlRequest::Apply {
            digest: fixture.plan.digest.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    crate::write_frame(&mut socket, &apply).await.unwrap();
    let response = tokio::time::timeout(PHONE_CARD_BOUND, crate::read_frame(&mut socket))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let error: subc_protocol::ErrorBody = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(error.code, "approval_surface_unavailable");
    assert!(
        fixture.frames.try_recv().is_err(),
        "nothing went to the paired device"
    );
    drop(socket);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fixture.owner.history().unwrap().0.len(), 1);
    fixture.stop().await;
}

#[tokio::test]
async fn config_connection_loop_cancel_before_tracking_never_prompts() {
    connection_approval_withdrawal(false, true).await;
}

#[tokio::test]
async fn registration_declaration_phone_surface_belongs_only_to_current_channel() {
    let fixture = Fixture::new().await;
    assert!(fixture
        .handler
        .supervisor
        .spawn_launch_nonce_for("callosum")
        .is_none());
    assert!(fixture
        .handler
        .hello_launch_nonces
        .lock()
        .unwrap()
        .nonce(PHONE)
        .is_none());
    let surface = fixture
        .handler
        .config_phone_surface()
        .await
        .expect("gated Callosum channel must offer phone approval without a nonce");
    assert_eq!(surface.connection, PHONE.get());
    assert!(surface.channel_registered);
    fixture
        .handler
        .registry
        .deregister_connection(PHONE)
        .unwrap();
    let foreign = ConnectionId::new(999);
    fixture
        .handler
        .registry
        .register_unpublished_verified_with_control_ops(
            subc_protocol::manifest::ModuleManifest::builder("callosum", "1.0.0").build(),
            subc_protocol::PROTOCOL_VERSION,
            foreign,
            vec![
                subc_protocol::consent::CONSENT_V1.into(),
                subc_protocol::consent::CONSENT_STRICT_V1.into(),
            ],
            true,
        )
        .unwrap();
    fixture
        .handler
        .registry
        .publish_registration(foreign)
        .unwrap();
    assert!(
        fixture.handler.config_phone_surface().await.is_none(),
        "verified catalog metadata alone must not create a phone surface"
    );
    fixture
        .handler
        .registry
        .deregister_connection(foreign)
        .unwrap();
    fixture.module.stop().await.unwrap();
}

#[tokio::test]
async fn origins_hello_files_one_phone_card_and_publishes_approved_entries() {
    let mut fixture = Fixture::build_with_development_module(false, true).await;
    // Off in public versions.
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .operator_app_policy
        .phone_enabled = true;
    let supervisor =
        Supervisor::new_for_test(fixture.handler.registry.clone(), RestartPolicy::default())
            .with_handle(fixture.handler.supervisor.clone())
            .with_forwarding(fixture.handler.forwarding.clone())
            .with_config_runtime(fixture.owner.clone());
    let config = crate::daemon_config::load(fixture.scratch.0.join("subc.jsonc"))
        .unwrap()
        .unwrap();
    let module = supervisor
        .spawn_async(
            config
                .modules
                .iter()
                .find(|entry| entry.module_id == "a")
                .unwrap()
                .module_spec(),
        )
        .await
        .unwrap();
    let spawn = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(spawn) = fixture.handler.supervisor.registration_for_test("a") {
                spawn.wait_launch().await;
                break spawn;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(spawn.launch_ready(), "{:?}", module.status().unwrap());
    spawn.authority.initialize_origin(
        subc_protocol::peer::CallerOrigin::Development,
        Default::default(),
        Some(false),
    );
    let connection = ConnectionId::new(20);
    spawn.bind(connection);
    let entries = json!({"provider-a":{"items":["one"]},"provider-b":{"operation":"read"}});
    let mut manifest = subc_protocol::manifest::ModuleManifest::builder("a", "1.0.0").build();
    manifest.provider_declarations = Some(serde_json::from_value(entries.clone()).unwrap());
    let hello = Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        10,
        serde_json::to_vec(&subc_protocol::ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest,
            protocol_ver: subc_protocol::PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: None,
        })
        .unwrap(),
    )
    .unwrap();
    let (sender, mut module_frames) = mpsc::channel(8);
    let responses = fixture
        .handler
        .handle_hello(
            connection,
            Some(crate::FrameSink::new(sender)),
            hello.clone(),
        )
        .unwrap();
    assert!(responses.is_empty(), "HELLO refused: {responses:?}");
    let ack = module_frames.recv().await.unwrap();
    assert_eq!(ack.frame.header.ty, FrameType::HelloAck);
    assert!(spawn
        .authority
        .capture()
        .unwrap()
        .approved
        .entries
        .is_empty());
    let mut outbound =
        tokio::time::timeout(std::time::Duration::from_secs(5), fixture.frames.recv())
            .await
            .expect("development HELLO must file a phone card")
            .unwrap();
    let request: ConsentRequest = serde_json::from_slice(&outbound.frame.body).unwrap();
    assert!(request.is_consistent());
    assert_eq!(
        request.plan.changeset.launch_manifests["a"]["origin"],
        "development"
    );
    assert_eq!(
        request.plan.changeset.launch_manifests["a"]["provider_declarations"],
        entries
    );
    if let Some(flushed) = outbound.flushed.take() {
        let _ = flushed.send(());
    }
    fixture.answer(PHONE, outbound.frame.header.corr, &request);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let capture = spawn.authority.capture().unwrap();
            if capture.epoch == 1 && capture.approved.entries.len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the approved set and epoch must be published");
    assert_eq!(
        fixture
            .owner
            .history()
            .unwrap()
            .0
            .last()
            .unwrap()
            .approval_channel,
        subc_config::ApprovalChannel::PhoneCard
    );
    let duplicate = fixture
        .handler
        .handle_hello(connection, None, hello)
        .unwrap();
    assert!(duplicate
        .iter()
        .any(|frame| frame.header.ty == FrameType::Error));
    assert!(
        fixture.frames.try_recv().is_err(),
        "one card covers all differing keys for the spawn"
    );
    fixture
        .handler
        .registry
        .deregister_connection(connection)
        .unwrap();
    module.stop().await.unwrap();
    fixture.stop().await;
}
