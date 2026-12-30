#![forbid(unsafe_code)]

mod approvers;
mod events;
mod machine_copy;

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use serde_json::json;
use sha2::{Digest, Sha256};
use subc_client_rs::{
    async_trait,
    config::{ConfigDeclareRequest, ConfigReviewReply, ConfigReviewRequest, ConfigState},
    BindDecision, CallOptions, ConnectionEnd, DrainNotice, HandlerOutcome, ModuleHandle,
    ModuleHandler, RequestCtx, RouteBindRequest, RouteCloseReason, ScopeCallError, ScopeSyncReply,
    ServeOptions, SubcConsumer,
};
use subc_protocol::{
    manifest::{CapabilityDeclarations, Concurrency, ModuleManifest, ProviderRole},
    peer::CALLER_ATTESTATION_CAPABILITY,
    BindIdentity, ModuleHelloAckBody, Principal, RouteTarget,
};
use tokio::{sync::Notify, time::timeout};

#[derive(Clone)]
struct Module {
    root: PathBuf,
    id: String,
    upgrade_fixture: Option<String>,
    resumed: Arc<Notify>,
    resume_health: Arc<AtomicBool>,
}

impl Module {
    fn event(&self, value: serde_json::Value) {
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join(format!("{}.events", self.id)))
            .unwrap();
        events::append_event(file, &value).unwrap();
    }

    fn e2e_carried(&self) -> bool {
        matches!(
            self.upgrade_fixture.as_deref(),
            Some("e2e-carry" | "release-carry" | "release-attestation")
        )
    }

    fn tests_attestation_wait(&self) -> bool {
        self.upgrade_fixture.as_deref() == Some("release-attestation")
    }

    fn look_for_helper(&self) {
        if self.upgrade_fixture.as_deref() == Some("helper-beside") {
            self.event(json!({
                "event":"looked", "pid":std::process::id(), "found":helper_beside(),
            }));
        }
    }

    fn retains_nonce_consumer(&self) -> bool {
        self.upgrade_fixture.as_deref() == Some("nonce-consumer")
    }

    async fn attest_principal(&self, handle: &ModuleHandle, phase: &str) {
        let stage_timeout = Duration::from_secs(5);
        let connection = self.root.join("runtime/subc-connection.json");
        let consumer = timeout(
            stage_timeout,
            handle.consumer_local(&connection, Default::default()),
        )
        .await
        .unwrap_or_else(|_| panic!("{phase}: local consumer connection timed out"))
        .unwrap_or_else(|error| panic!("{phase}: local consumer connection failed: {error}"));
        if self.tests_attestation_wait() && phase == "reconnected" {
            self.event(json!({"event": "reconnected_opening"}));
        }
        let payload = phase.as_bytes();
        let reply = consumer
            .call(
                RouteTarget::ToolProvider {
                    module_id: self.id.clone(),
                },
                BindIdentity::new(phase, "live-upgrade"),
                payload.to_vec(),
                CallOptions {
                    timeout: if self.tests_attestation_wait() {
                        Duration::from_secs(8)
                    } else {
                        stage_timeout
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("{phase}: self-call failed: {error}"));
        assert_eq!(reply, payload);
        self.event(json!({"event":phase}));
    }

    async fn retained_nonce_consumer(&self) {
        let current = self.root.join("runtime/subc-connection.json");
        let retained = current.with_file_name("retained-consumer.json");
        copy_connection(&current, &retained);
        let consumer = SubcConsumer::connect(&retained, Default::default())
            .await
            .unwrap();
        self.retained_route(&consumer, "before-exec").await;
        self.resumed.notified().await;
        // The daemon rotates its handshake keys at exec. Only expose the new
        // keys after the module has resumed and can mint this consumer's claim.
        copy_connection(&current, &retained);
        self.retained_route(&consumer, "after-resume").await;
    }

    async fn retained_route(&self, consumer: &SubcConsumer, phase: &str) {
        let result = consumer
            .open_route(
                RouteTarget::ToolProvider {
                    module_id: self.id.clone(),
                },
                BindIdentity::new(phase, "live-upgrade"),
                CallOptions {
                    timeout: Duration::from_secs(8),
                    ..Default::default()
                },
            )
            .await;
        self.event(json!({
            "event":"retained_route", "phase":phase, "pid":std::process::id(),
            "epoch":consumer.current_epoch(), "opened":result.is_ok(),
            "refusal":result.as_ref().err().and_then(|error| error.route_open_refusal()),
            "error":result.err().map(|error| error.to_string()),
        }));
    }
}

/// Whether the plain program `ck-helper` lies in the same folder as this program:
/// by the path this process was started with, and by the one the system reports.
/// Neither path has its links resolved here.
fn helper_beside() -> serde_json::Value {
    let beside = |path: PathBuf| path.with_file_name("ck-helper").exists();
    json!({
        "argv0": beside(std::env::args_os().next().unwrap().into()),
        "current_exe": beside(std::env::current_exe().unwrap()),
    })
}

fn copy_connection(current: &Path, retained: &Path) {
    let staging = retained.with_extension("staging");
    fs::copy(current, &staging).unwrap();
    fs::rename(staging, retained).unwrap();
}

#[async_trait]
impl ModuleHandler for Module {
    async fn handle(&self, ctx: RequestCtx, body: Vec<u8>) -> HandlerOutcome {
        if self.upgrade_fixture.as_deref() == Some("approver-bridge") {
            return approvers::question(&ctx, &body).await;
        }
        if self.e2e_carried() && body == b"original-generation payload" {
            print!("upgrade output crosses ");
            io::stdout().flush().unwrap();
            eprintln!("upgrade stderr before exec");
            self.event(json!({"event":"entered_barrier"}));
            while !self.root.join("release-handler").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!ctx.cancellation_token().is_cancelled());
            println!("the exec");
            println!("upgrade original-generation handler completed");
            self.event(json!({"event":"finished_barrier"}));
        }
        HandlerOutcome::Response(body)
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        if self.e2e_carried() {
            let hash = ack
                .resume_token
                .as_ref()
                .map(|token| format!("{:x}", Sha256::digest(token)));
            self.event(json!({"event":"hello_ack", "pid":std::process::id(), "token_sha256":hash}));
        }
    }

    async fn on_reconnected(
        &self,
        handle: &ModuleHandle,
        _: Option<Result<ScopeSyncReply, ScopeCallError>>,
    ) {
        if self.e2e_carried() {
            self.attest_principal(handle, "reconnected").await;
        }
        self.look_for_helper();
        if self.retains_nonce_consumer() {
            self.resumed.notify_one();
        }
    }

    async fn on_connection_end(&self, end: ConnectionEnd) {
        if self.tests_attestation_wait() {
            self.resume_health.store(true, Ordering::Release);
        }
        if self.e2e_carried() || self.upgrade_fixture.as_deref() == Some("slow-stop") {
            self.event(
                json!({"event":"connection_end", "reason":end.as_str(), "pid":std::process::id()}),
            );
        }
        if self.upgrade_fixture.as_deref() == Some("slow-stop") {
            std::future::pending::<()>().await;
        }
    }

    async fn on_draining_notice(&self, notice: DrainNotice) {
        if matches!(
            self.upgrade_fixture.as_deref(),
            Some("drain-daemon-shutdown" | "legacy-drain")
        ) {
            let reason = match notice.reason {
                RouteCloseReason::DaemonShutdown => "daemon_shutdown",
                RouteCloseReason::Restart => "restart",
                RouteCloseReason::Disable => "disable",
                reason => panic!("unexpected fixture drain reason: {reason:?}"),
            };
            self.event(json!({"event":"draining", "reason":reason}));
        }
    }

    async fn health(&self) -> subc_client_rs::HealthReport {
        let hold = self.root.join("hold-resume-health");
        if self.tests_attestation_wait()
            && self.resume_health.load(Ordering::Acquire)
            && hold.exists()
        {
            self.event(json!({"event": "health_held"}));
            while hold.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        machine_copy::health(&self.root, &self.id)
    }

    async fn on_bind(&self, request: &RouteBindRequest) -> BindDecision {
        self.event(json!({
            "event":"bind", "principal":request.principal, "identity":request.identity,
            "claim":request.peer.caller.as_ref().map(|caller| &caller.claim),
            "caller": request.peer.caller,
        }));
        if self.retains_nonce_consumer()
            && !matches!(&request.principal, Some(Principal::Reserved { module_id }) if module_id == &self.id)
        {
            return BindDecision::reject(
                "fixture_principal_required",
                "only the reserved fixture can bind",
            );
        }
        BindDecision::accept()
    }

    fn config_declaration(&self) -> Option<ConfigDeclareRequest> {
        Some(ConfigDeclareRequest::new(
            json!({"$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object", "properties":{}, "unevaluatedProperties":false}),
            self.root
                .join(format!("config/cortexkit/{}.jsonc", self.id))
                .to_str()
                .unwrap(),
            vec![],
        ))
    }

    async fn config_review(&self, _: ConfigReviewRequest) -> ConfigReviewReply {
        self.event(json!({"event":"review"}));
        ConfigReviewReply::new(vec![], vec![])
    }

    async fn config_apply(&self, _: subc_client_rs::config::ConfigView) -> Result<(), Vec<String>> {
        Ok(())
    }

    async fn on_config_state(&self, state: ConfigState) {
        self.event(json!({"event":"config", "state":state.as_str()}));
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("channel-module-rs 1.0.0");
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--helper-beside") {
        println!("{}", helper_beside());
        return;
    }
    // The control deliberately models an older SDK that registers with its
    // nonce even though the daemon also supplied a registration channel. The
    // nonce-consumer upgrade fixture registers the same way, so its consumers
    // start without a claim and gain one only after the module's first resume.
    if std::env::var_os("CHANNEL_MODULE_LEGACY").is_some()
        || std::env::var("CHANNEL_MODULE_UPGRADE_FIXTURE").as_deref() == Ok("nonce-consumer")
    {
        std::env::remove_var("SUBC_REGISTRATION_FD");
        std::env::remove_var("SUBC_REGISTRATION_PIPE");
    }
    tokio::runtime::Runtime::new().unwrap().block_on(run());
}

async fn run() {
    let root = PathBuf::from(std::env::var_os("CHANNEL_MODULE_ROOT").unwrap());
    let id = std::env::var("SUBC_MODULE_ID").unwrap();
    if root.join(format!("{id}.exit-before-hello")).is_file() {
        std::process::exit(7);
    }
    let machine_record = std::env::var_os("CHANNEL_MODULE_MACHINE_RECORD").map(PathBuf::from);
    if let Some(record) = &machine_record {
        machine_copy::startup(&root, &id, record);
    }
    if id == "caller" {
        if let Some(nonce) = subc_client_rs::launch_nonce().unwrap() {
            fs::write(root.join("caller.nonce"), nonce.value()).unwrap();
        }
    }
    let upgrade_fixture = std::env::var("CHANNEL_MODULE_UPGRADE_FIXTURE").ok();
    let attestation_wait = upgrade_fixture.as_deref() == Some("release-attestation");
    let channel_nonce_consumer = upgrade_fixture.as_deref() == Some("channel-nonce-consumer");
    if channel_nonce_consumer {
        assert!(std::env::var_os("SUBC_REGISTRATION_FD").is_some());
        let nonce = subc_client_rs::launch_nonce().unwrap().unwrap();
        fs::write(root.join(format!("{id}.nonce")), nonce.value()).unwrap();
    }
    let manifest = ModuleManifest::builder(&id, "1.0.0").self_signals(
        (id == "callosum" && machine_record.is_some()).then(machine_copy::report_signals),
    );
    let manifest = if matches!(
        upgrade_fixture.as_deref(),
        Some("release-carry" | "release-attestation" | "own-code")
    ) {
        manifest.hosts_third_party_code(false).ready(true)
    } else {
        manifest
    };
    let manifest =
        manifest
            .provides(vec![ProviderRole::ToolProvider {
                tools: vec![],
                identity_scope: vec![],
                concurrency: Concurrency::ModuleManaged,
                emits_push: false,
                sub_supervises: false,
            }])
            .capabilities(
                (attestation_wait || upgrade_fixture.as_deref() == Some("nonce-consumer")).then(
                    || CapabilityDeclarations {
                        provides: vec![CALLER_ATTESTATION_CAPABILITY.into()],
                        requires: vec![],
                        must_never_reach: vec![],
                    },
                ),
            )
            .provider_declarations(attestation_wait.then(|| {
                serde_json::from_value(json!({(id.clone()): {"items": ["test"]}})).unwrap()
            }))
            .build();
    let live_upgrade = channel_nonce_consumer
        || matches!(
            upgrade_fixture.as_deref(),
            Some(
                "carry"
                    | "e2e-carry"
                    | "carry-helper"
                    | "helper-beside"
                    | "nonce-consumer"
                    | "release-carry"
                    | "release-attestation"
            )
        );
    let module = Module {
        root: root.clone(),
        id: id.clone(),
        upgrade_fixture: upgrade_fixture.clone(),
        resumed: Arc::new(Notify::new()),
        resume_health: Arc::new(AtomicBool::new(false)),
    };
    module.look_for_helper();
    let (handle, serving) = ServeOptions::default()
        .with_live_upgrade(live_upgrade)
        .with_drain_daemon_shutdown(upgrade_fixture.as_deref() == Some("drain-daemon-shutdown"))
        .serve_from_env_with_handle(manifest, module.clone())
        .await
        .unwrap()
        .unwrap();
    if upgrade_fixture.is_some() {
        // The first process starts one long-lived helper in its own process
        // group. Later processes leave it alone, so a test can see whether the
        // helper outlives restarts of the module.
        let helper = root.join(format!("{id}.helper"));
        if upgrade_fixture.as_deref() == Some("carry-helper") && !helper.exists() {
            // The helper is meant to outlive this process, which therefore
            // never waits for it; its eventual parent reaps it.
            #[allow(clippy::zombie_processes)]
            let process = std::process::Command::new("/bin/sleep")
                .arg("600")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            fs::write(&helper, process.id().to_string()).unwrap();
        }
        fs::write(
            root.join(format!("{id}.registered")),
            std::process::id().to_string(),
        )
        .unwrap();
    }
    let task = tokio::spawn(serving);
    if upgrade_fixture.as_deref() == Some("approver-bridge") {
        tokio::spawn(approvers::serve(root.clone(), handle.clone()));
    }
    if machine_record.is_some() {
        module.event(json!({"event": "machine-ack", "system": handle.system(), "counts_since_ms": handle.counts_since_ms(), "counts_again_ms": handle.counts_again_ms()}));
        if id == "callosum" {
            tokio::spawn(machine_copy::serve_reports(root.clone(), handle.clone()));
        }
    }
    if module.e2e_carried() {
        module.attest_principal(&handle, "connected").await;
    }
    if module.retains_nonce_consumer() {
        module.retained_nonce_consumer().await;
    }
    if id == "caller" {
        while !root.join("go").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let sync = handle.scope_sync(1, vec![]).await;
        let apply = handle.scope_apply(2, vec![], vec![]).await;
        let agents = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let result = handle.agent_commands(vec![], vec![], Some(vec![])).await;
                match result {
                    Err(error) if error.is_retryable() => {
                        tokio::time::sleep(Duration::from_millis(20)).await
                    }
                    result => break result,
                }
            }
        })
        .await
        .expect("agent command accounting settles");
        let consumer = SubcConsumer::connect(
            &root.join("runtime/subc-connection.json"),
            Default::default(),
        )
        .await
        .unwrap();
        // A supervised SDK consumer mints and presents a self claim before opening routes.
        let result = consumer
            .call(
                RouteTarget::ToolProvider {
                    module_id: "target".into(),
                },
                BindIdentity::new("channel-fixture", "session"),
                b"child-bound roundtrip".to_vec(),
                CallOptions {
                    timeout: Duration::from_secs(5),
                    ..Default::default()
                },
            )
            .await;
        fs::write(
            root.join("result.staging"),
            json!({
                "sync":sync.map(|r| r.generation).map_err(|e| e.to_string()),
                "apply":apply.map(|r| r.generation).map_err(|e| e.to_string()),
                "agents":agents.map_err(|e| e.to_string()),
                "reply":result.map(|b| String::from_utf8(b).unwrap()).map_err(|e| e.to_string()),
            })
            .to_string(),
        )
        .unwrap();
        fs::rename(root.join("result.staging"), root.join("result.json")).unwrap();
    }
    task.await.unwrap().unwrap();
}
