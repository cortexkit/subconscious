// Each runtime capability is installed independently; until then its placeholder returns an explicit not-implemented error.
#[allow(dead_code)]
mod runtime;
// Generated grants. Bootstrap asks the grant seam for ck-bus's own users; the
// participant grant waits for issuance.
#[allow(dead_code)]
mod grants;
// Vault roots, in-memory user keys and user JWTs. Bootstrap signs ck-bus's own users and
// the box account through it; issuance, when it lands, is the next caller.
#[allow(dead_code)]
mod credentials;
// The machine id, the box account, ck-bus's own users, the census bucket and the six
// streams.
#[allow(dead_code)]
mod bootstrap;
mod doctor;
// The offline `install-plan` and `install-apply` commands `ck setup` drives.
mod install;
// `ckbus.credential` and `ckbus.nonce_sign`: participant credentials, the census write
// and the epoch high-water mark.
#[allow(dead_code)]
mod issuance;
// Agent durables: prefrontal's bind, delete, list and effect-pending read (R15).
#[allow(dead_code)]
mod membership;
// Revocation: the operator-signed revocation list, the census delete and the kick, with
// durable progress; superseded users are found from the census.
#[allow(dead_code)]
mod revocation;
// The activity projection has its own checkpoint and cannot delay ledger appends.
mod activity_mirror;
// The leaf link to the user's hub: the federation account, `ckbus.leaf_watch` and
// `ckbus.leaf_sign` for the local server's wrapper, and the leaf credential; and, on
// the hub computer, the self-hosted hub's setup and its four ops.
#[allow(dead_code)]
mod federation;

#[cfg(test)]
mod hub_status_tests;

#[cfg(test)]
#[path = "../tests/support/handoff_rig.rs"]
mod handoff_rig;
// The spawn-stream consumer: revokes the credential of every process that exits, and
// reconciles the census against the supervisor's spawn snapshot.
#[allow(dead_code)]
mod spawn_consumer;
// The sentinel probe and the health answer: bootstrap's cause until it is ready, then
// the verdict of a real round trip through the server.
#[allow(dead_code)]
mod sentinel;
// The dead-letter consumer: `c_ckbus_dead`, one record per message id.
#[allow(dead_code)]
mod dead_letter;

#[cfg(any(windows, test))]
mod roaming;

use std::{
    env,
    error::Error,
    sync::{Arc, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde_json::json;
use subc_client_rs::{
    HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx, ResumeRefused, ScopeCallError,
    ScopeSyncReply, UpgradeNotice,
};
use subc_protocol::{
    manifest::ModuleManifest,
    session::{HealthReport, HealthStatus},
    MachineId, ModuleHelloAckBody, SUBC_MODULE_ID_ENV,
};

const MODULE_ID: &str = "ckbus";
const SENTINEL_PERIOD_MS: u64 = 10_000;
const SENTINEL_TIMEOUT_MS: u64 = 2_000;

struct BusHandler {
    runtime: Arc<runtime::Runtime>,
    upgrades: Arc<bootstrap::upgrade_window::UpgradeWindow>,
    /// The machine id in the first HELLO_ACK, which bootstrap built everything on.
    machine_id: OnceLock<Option<MachineId>>,
}

impl BusHandler {
    fn new(
        runtime: Arc<runtime::Runtime>,
        upgrades: Arc<bootstrap::upgrade_window::UpgradeWindow>,
    ) -> Self {
        Self {
            runtime,
            upgrades,
            machine_id: OnceLock::new(),
        }
    }

    /// Bootstrap reads the machine id once, and it names the account this process serves.
    /// Under a different id ck-bus has to start again and decide from the beginning.
    fn accepts_machine_id(&self, resumed: Option<&MachineId>) -> Result<(), ResumeRefused> {
        match self.machine_id.get() {
            Some(first) if first.as_ref() != resumed => Err(ResumeRefused {
                reason: "the upgraded daemon names a different machine id".to_string(),
            }),
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl ModuleHandler for BusHandler {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        HandlerOutcome::Error {
            code: "ckbus_area_not_yet_landed".to_string(),
            message: "ck-bus data routes refuse until their owning runtime area lands".to_string(),
        }
    }

    async fn on_hello_ack(&self, ack: &ModuleHelloAckBody) {
        self.machine_id.get_or_init(|| {
            ack.machine_id
                .as_deref()
                .and_then(|id| MachineId::parse(id).ok())
        });
    }

    async fn on_upgrading(&self, notice: UpgradeNotice) {
        self.upgrades.announce(notice.deadline);
        spawn_consumer::log_event("ckbus.upgrade.announced", json!({}));
    }

    async fn check_resume(&self, handle: &ModuleHandle) -> Result<(), ResumeRefused> {
        self.accepts_machine_id(handle.machine_id())
    }

    async fn on_reconnected(
        &self,
        _handle: &ModuleHandle,
        _scope_sync: Option<Result<ScopeSyncReply, ScopeCallError>>,
    ) {
        spawn_consumer::log_event("ckbus.upgrade.resumed", json!({}));
    }

    async fn health(&self) -> HealthReport {
        match self.runtime.sentinel_health.report_health().await {
            Ok(report) => report,
            Err(refusal) => HealthReport {
                status: HealthStatus::Failing,
                detail: Some("Message bus is down.".to_string()),
                metrics: Some(json!({
                    "class": "Unavailable",
                    "runtime_refusal": refusal.to_string(),
                })),
                summary: None,
            },
        }
    }
}

fn main() -> Result<std::process::ExitCode, Box<dyn Error + Send + Sync>> {
    subc_os::protect_current_thread().expect("protect main thread");
    if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("doctor")) {
        return Ok(doctor::run());
    }
    subc_os::keep_new_files_private();
    install_nats_tls_provider();
    // Version and install commands need neither the async runtime nor supervision.
    let args: Vec<String> = env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if args.first().is_some_and(|arg| arg == "--version") {
        cortexkit_cli_output::outln!("ck-bus {}", env!("CARGO_PKG_VERSION"));
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if let Some(status) = install::run(&args) {
        std::process::exit(status);
    }
    runtime(subc_os::protect_current_thread)?.block_on(run_supervised())?;
    Ok(std::process::ExitCode::SUCCESS)
}

fn install_nats_tls_provider() {
    // cortexkit-bus-nats enables async-nats/ring, and async-nats builds TLS
    // configs with the process default. Rustls can't infer a default when a
    // workspace build unifies its aws_lc_rs and ring features.
    let _ = async_nats::rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
#[tokio::test]
async fn nats_tls_sends_client_hello_with_ring_process_default() {
    use std::time::Duration;
    use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};

    install_nats_tls_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = tokio::spawn(async move {
        async_nats::ConnectOptions::new()
            .tls_first()
            .connect(format!("tls://{addr}"))
            .await
    });
    let record_start = timeout(Duration::from_secs(5), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 6];
        stream.read_exact(&mut bytes).await.unwrap();
        bytes
    })
    .await
    .expect("async-nats did not start the TLS handshake");
    client.abort();
    assert_eq!(record_start[0], 22, "expected a TLS handshake record");
    assert_eq!(record_start[5], 1, "expected a ClientHello message");
}

fn leaf_hub_source(
    leaf: &Arc<federation::leaf::area::LeafArea>,
    ready: tokio::sync::watch::Receiver<Option<Arc<bootstrap::Ready>>>,
    server_url: String,
    credentials: Arc<credentials::Credentials>,
    store: bootstrap::store::Store,
) -> Arc<issuance::handler::ReadyHub> {
    let leaf = leaf.clone();
    Arc::new(issuance::handler::ReadyHub {
        ready,
        server_url,
        credentials,
        store,
        status: Arc::new(move || leaf.hub_status()),
    })
}

/// The async runtime, in which every thread runs `protect` before anything
/// else. On Windows, another program of the same account could otherwise take
/// over one of them.
fn runtime(protect: fn() -> std::io::Result<()>) -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(move || protect().expect("protect runtime thread"))
        .enable_all()
        .build()
}

async fn run_supervised() -> Result<(), Box<dyn Error + Send + Sync>> {
    let module_id = env::var(SUBC_MODULE_ID_ENV)
        .map_err(|_| format!("{SUBC_MODULE_ID_ENV} is required; ck-bus only runs supervised"))?;
    let store_root = runtime::resolve_store_root()?;
    let manifest = ModuleManifest::builder(&module_id, env!("CARGO_PKG_VERSION")).provenance(Some(
        subc_protocol::manifest::build_provenance(
            option_env!("CK_BUILD_REV"),
            option_env!("CK_BUILD_LOCK_DIGEST"),
            None,
        )?,
    ));
    #[cfg(windows)]
    if let Some(refusal) = roaming::windows_refusal(&store_root) {
        // Keep the advertised routes and health probe available without starting
        // bootstrap or any of the background tasks that use the store.
        let manifest = federation::hub::handler::advertise(federation::leaf::handler::advertise(
            issuance::handler::advertise(manifest),
        ));
        let connection_file = credentials::vault::subc_arg(env::args_os())
            .ok_or(subc_client_rs::SubcModuleError::MissingSubcArg)?;
        return Ok(subc_client_rs::serve_with(&connection_file, manifest, refusal).await?);
    }
    let runtime =
        runtime::Runtime::refusing_defaults(store_root).with_grants(Arc::new(grants::GrantSeam));

    let credentials = Arc::new(credentials::Credentials::supervised()?);
    bootstrap::store::Store::new(runtime.store_root().clone())
        .keep_latest_issue(&credentials.latest_issue);

    let (sentinel_period_ms, sentinel_timeout_ms) = (SENTINEL_PERIOD_MS, SENTINEL_TIMEOUT_MS);
    #[cfg(feature = "test-support")]
    let (sentinel_period_ms, sentinel_timeout_ms) = (
        positive_env_ms("CKBUS_SENTINEL_PERIOD_MS", sentinel_period_ms)?,
        positive_env_ms("CKBUS_SENTINEL_TIMEOUT_MS", sentinel_timeout_ms)?,
    );
    let incarnation = process_incarnation();
    let bootstrap = bootstrap::Bootstrap::new(
        bootstrap::BootDeps {
            credentials: credentials.clone(),
            grants: runtime.grants.clone(),
            store: bootstrap::store::Store::new(runtime.store_root().clone()),
            incarnation: incarnation.clone(),
            own_spawn: Arc::new(bootstrap::SnapshotOwnSpawn {
                connection_file: credentials::vault::subc_arg(env::args_os()).unwrap_or_default(),
                module_id: module_id.clone(),
            }),
        },
        std::time::Duration::from_millis(sentinel_period_ms),
    );
    let store_root = runtime.store_root().clone();
    let runtime = Arc::new(runtime.with_sentinel_health(sentinel::wire(
        bootstrap.health(),
        bootstrap.ready(),
        &store_root,
        module_id.clone(),
        incarnation.clone(),
        sentinel::Timing {
            period: std::time::Duration::from_millis(sentinel_period_ms),
            timeout: std::time::Duration::from_millis(sentinel_timeout_ms),
        },
    )));
    eprintln!(
        "{}",
        json!({
            "event": "ckbus.runtime.started",
            "module_id": module_id,
            "process_incarnation": incarnation,
            "sentinel_period_ms": sentinel_period_ms,
            "sentinel_timeout_ms": sentinel_timeout_ms,
        })
    );

    let upgrades = Arc::new(bootstrap::upgrade_window::UpgradeWindow::default());
    let wired = issuance::handler::wire(
        manifest,
        BusHandler::new(runtime, upgrades.clone()),
        credentials.clone(),
        &store_root,
        bootstrap.ready(),
        upgrades.clone(),
    )?;
    let issuance = wired.handler.issuance().clone();
    let wired = revocation::handler::wire(
        wired,
        credentials.clone(),
        &store_root,
        bootstrap.ready(),
        std::time::Duration::from_millis(sentinel_period_ms),
    );
    let connection_file = credentials::vault::subc_arg(env::args_os())
        .ok_or("ck-bus needs --subc <connection file> to follow the hub")?;
    let callosum = Arc::new(federation::leaf::production::SubcFederation::new(
        connection_file.clone(),
    ));
    let hub = federation::hub::production::start(
        callosum.clone(),
        credentials.clone(),
        &store_root,
        bootstrap.ready(),
    );
    let leaf = federation::leaf::production::start(
        callosum.clone(),
        hub.clone(),
        Arc::new(revocation::hub_change::HubCredentialEnder::new(
            issuance.clone(),
            wired.handler.area().clone(),
        )),
        credentials.clone(),
        &store_root,
        bootstrap.ready(),
    );
    let handoff = federation::handoff::production::start(
        callosum,
        Arc::new(credentials::vault::ClaustrumRoute::new(
            connection_file,
            None,
        )),
        credentials.clone(),
        store_root.clone(),
        bootstrap.ready(),
        leaf.clone(),
    );
    issuance.set_hub_source(leaf_hub_source(
        &leaf,
        bootstrap.ready(),
        bootstrap::config::BrokerConfig::from_env()
            .map(|config| config.url)
            .unwrap_or_default(),
        credentials,
        bootstrap::store::Store::new(store_root.clone()),
    ));
    let revoker = wired.handler.area().revoker().clone();
    let manifest =
        federation::hub::handler::advertise(federation::leaf::handler::advertise(wired.manifest));
    let handler = federation::leaf::handler::LeafHandler::new(
        federation::hub::handler::HubHandler::new(wired.handler, hub.clone(), leaf.clone()),
        leaf,
        module_id.clone(),
    )
    .with_handoff_health(handoff);
    dead_letter::consumer::wire(
        bootstrap.ready(),
        std::time::Duration::from_millis(sentinel_period_ms),
    );
    spawn_consumer::wire(
        credentials::vault::subc_arg(env::args_os())
            .ok_or("ck-bus needs --subc <connection file> to follow the spawn stream")?,
        revoker,
        &store_root,
        bootstrap.ready(),
        module_id.clone(),
        std::time::Duration::from_millis(sentinel_period_ms),
        upgrades,
    );
    let _activity_mirror = activity_mirror::wire(
        credentials::vault::subc_arg(env::args_os())
            .ok_or("ck-bus needs --subc <connection file> to mirror activity")?,
        &store_root,
        bootstrap.ready(),
        std::time::Duration::from_millis(sentinel_period_ms),
    );
    bootstrap
        .serve(manifest, handler, move |handle| {
            hub.set_restarter(Arc::new(handle))
        })
        .await?;
    Ok(())
}

#[cfg(feature = "test-support")]
fn positive_env_ms(name: &str, default: u64) -> Result<u64, Box<dyn Error + Send + Sync>> {
    let Some(raw) = env::var_os(name) else {
        return Ok(default);
    };
    let raw = raw
        .into_string()
        .map_err(|_| format!("{name} must be valid UTF-8"))?;
    let value = raw
        .parse::<u64>()
        .map_err(|_| format!("{name} must be a positive integer"))?;
    if value == 0 {
        return Err(format!("{name} must be greater than zero").into());
    }
    Ok(value)
}

#[cfg(test)]
#[test]
fn a_resume_is_refused_only_when_the_machine_id_changed() {
    let id = |digit: &str| MachineId::parse(&digit.repeat(32)).unwrap();
    let handler = |first: Option<MachineId>| {
        let handler = BusHandler::new(
            Arc::new(runtime::Runtime::refusing_defaults("unused".into())),
            Arc::default(),
        );
        handler.machine_id.set(first).unwrap();
        handler
    };
    assert!(handler(Some(id("1")))
        .accepts_machine_id(Some(&id("1")))
        .is_ok());
    assert!(handler(None).accepts_machine_id(None).is_ok());
    assert!(handler(Some(id("1")))
        .accepts_machine_id(Some(&id("2")))
        .is_err());
    // Bootstrap stopped for want of an id, so the first one needs a fresh start too.
    assert!(handler(None).accepts_machine_id(Some(&id("1"))).is_err());
}

fn process_incarnation() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

#[cfg(test)]
mod runtime_tests {
    use std::cell::Cell;

    thread_local!(static PROTECTED: Cell<bool> = const { Cell::new(false) });

    #[test]
    fn every_thread_of_the_runtime_is_protected_before_it_works() {
        let runtime = super::runtime(|| {
            PROTECTED.set(true);
            Ok(())
        })
        .unwrap();
        let (task, blocking) = runtime.block_on(async {
            (
                tokio::spawn(async { PROTECTED.get() }).await.unwrap(),
                tokio::task::spawn_blocking(|| PROTECTED.get())
                    .await
                    .unwrap(),
            )
        });
        assert!(task && blocking);
    }
}
