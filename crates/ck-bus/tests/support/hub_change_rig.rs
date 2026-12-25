//! What a module sees when this computer's hub becomes another one.
//!
//! Two hubs and one leaf computer run as real nats-servers. ck-bus's own leaf area,
//! issuance and revocation run in this process on top of them. The local server's leaf
//! remote points at a relay in the test, and the relay follows the remote that the leaf
//! area publishes, as the engine does. So a module's connection to the local server stays
//! open while the leaf link moves, which is the case these tests are about.
//!
//! Run with a real `nats-server` on PATH or in `CK_NATS_SERVER_BIN`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

use async_nats::jetstream;
use async_trait::async_trait;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use cortexkit_bus_naming::{
    federation::{leaf_user_grant, BoxId, HubName, HUB_API_PREFIX, HUB_MEMORY_STREAM},
    AccountNames,
};
use cortexkit_bus_testkit::{nats_server_bin, RigError};
use nkeys::KeyPair;
use serde_json::{json, Value};
use subc_client_rs::HandlerOutcome;
use subc_protocol::Principal;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch, Notify},
    task::JoinHandle,
};

use super::fixture::{connect, http_get, unix_now, Account, Operator, Resolver, Server};
use crate::{
    bootstrap::{
        plane::{
            Broker, ConnectionEvent, LeafLink, NatsBroker, NatsSystem, PlaneError, Reconnect,
            SystemPlane,
        },
        store::{AccountRecord, Store},
        Ready,
    },
    credentials::{
        issue::{sign_user_jwt, UserJwtRequest},
        refusal::KeyFailure,
        roots::RootCredential,
        vault::{VaultError, VaultSigning},
        wire::{VaultPublicKey, VaultSignature},
        Credentials,
    },
    federation::{
        leaf::{
            area::{LeafArea, LeafDeps, Timing},
            production::ReadyFederationAccounts,
            seams::{
                AlwaysQuiet, BridgeRefusal, Callosum, LeafLinks, LocalHub, LocalHubIdentity,
                PeerIssuer,
            },
        },
        test_support::KeyVault,
    },
    grants,
    issuance::{
        handler::IssuanceHandler, HubReference, Issuance, LiveGenerations, Plane, PlaneSource,
        CREDENTIAL_OP, CREDENTIAL_RENEW_OP, HUB_CREDENTIAL_OP, HUB_CREDENTIAL_RENEW_OP,
        NONCE_SIGN_OP,
    },
    leaf_hub_source,
    revocation::{
        connections::Connections, handler::Area as RevocationArea, hub_change::HubCredentialEnder,
        Revoker,
    },
};

const BOX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MODULE: &str = "magic-context";
const CENSUS_KEY: &str = "hub.magic-context";
const DEADLINE: Duration = Duration::from_secs(20);
/// How soon after a change of hub the module has its connection to the new one. It is the
/// time until the leaf has linked, and then the rest of the client's pause at that moment.
const A_FEW_SECONDS: Duration = Duration::from_secs(8);

/// Another computer that the first hub, with its id, can move to.
const MOVED_COMPUTER: &str = "33333333333333333333333333333333";

/// How long Callosum takes to open a bridge when a test makes it slow.
const SLOW_BRIDGE: Duration = Duration::from_secs(2);

/// One hub: its server, and how the leaf computer names it.
struct Hub {
    _server: Server,
    leaf_port: u16,
    computer: String,
    id: String,
    /// The messages in its memory stream, which tell whose answer a read got.
    messages: u64,
}

/// A relay on the port that the local server's leaf remote dials. It leads to the hub
/// that ck-bus published, or to none.
struct Relay {
    port: u16,
    to: Mutex<Option<u16>>,
    open: Mutex<Vec<JoinHandle<()>>>,
}

impl Relay {
    async fn start() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Arc::new(Self {
            port: listener.local_addr().unwrap().port(),
            to: Mutex::default(),
            open: Mutex::default(),
        });
        let accepting = relay.clone();
        tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                // Held across the spawn, so `lead_to` closes every connection to the hub
                // it leaves.
                let to = accepting.to.lock().unwrap();
                let Some(port) = *to else { continue };
                let relayed = tokio::spawn(async move {
                    if let Ok(mut outbound) = TcpStream::connect(("127.0.0.1", port)).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
                accepting.open.lock().unwrap().push(relayed);
            }
        });
        relay
    }

    fn lead_to(&self, port: Option<u16>) {
        let mut to = self.to.lock().unwrap();
        if *to != port {
            *to = port;
            self.close_all();
        }
    }

    fn close_all(&self) {
        for relayed in self.open.lock().unwrap().drain(..) {
            relayed.abort();
        }
    }
}

/// ck-bus's system connection, with kicks that can fail or hang.
struct RigSystem {
    server: NatsSystem,
    kicks: AtomicUsize,
    refuse_kicks: AtomicBool,
    hang_kicks: AtomicBool,
    account_updates: AtomicUsize,
}

#[async_trait]
impl SystemPlane for RigSystem {
    fn server_id(&self) -> Option<String> {
        self.server.server_id()
    }
    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError> {
        self.server.list_accounts().await
    }
    async fn lookup(&self, account: &str) -> Result<Option<String>, PlaneError> {
        self.server.lookup(account).await
    }
    async fn update(&self, jwt: &str) -> Result<(), PlaneError> {
        self.account_updates.fetch_add(1, Ordering::SeqCst);
        self.server.update(jwt).await
    }
    async fn kick(&self, server_id: &str, client_id: u64) -> Result<(), PlaneError> {
        self.kicks.fetch_add(1, Ordering::SeqCst);
        if self.hang_kicks.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.refuse_kicks.load(Ordering::SeqCst) {
            return Err(PlaneError::new("the server refuses kicks in this test"));
        }
        self.server.kick(server_id, client_id).await
    }
    async fn watch_connections(
        &self,
        account: &str,
    ) -> Result<mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError> {
        self.server.watch_connections(account).await
    }
    async fn leafz(&self, account: &str) -> Result<Vec<LeafLink>, PlaneError> {
        self.server.leafz(account).await
    }
}

/// A vault that can hold back one signature with the federation account's key.
#[derive(Default)]
struct GatedVault {
    keys: KeyVault,
    hold_next: AtomicBool,
    holding: Notify,
    release: Notify,
}

#[async_trait]
impl VaultSigning for GatedVault {
    async fn sign(&self, id: &str, payload: &[u8]) -> Result<VaultSignature, VaultError> {
        if id == federation_root() && self.hold_next.swap(false, Ordering::SeqCst) {
            self.holding.notify_one();
            self.release.notified().await;
        }
        self.keys.sign(id, payload).await
    }
    async fn public_key(&self, id: &str) -> Result<VaultPublicKey, VaultError> {
        self.keys.public_key(id).await
    }
}

fn federation_root() -> String {
    RootCredential::FederationAccount.credential_id().unwrap()
}

/// Callosum: the hub rows the test sends, and a bridge that is the hub's own port.
struct Rows {
    rows: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    bridges: HashMap<String, u16>,
    slow: Arc<AtomicBool>,
}

#[async_trait]
impl Callosum for Rows {
    async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
        self.rows
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| "one watch only".into())
    }
    async fn hub_read(&self) -> Result<Vec<u8>, String> {
        Err("the watch serves the rows".into())
    }
    async fn leaf_bridge_open(&self, computer: &str) -> Result<u16, BridgeRefusal> {
        if self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(SLOW_BRIDGE).await;
        }
        Ok(self.bridges[computer])
    }
}

/// The leaf credential ck-bus gets from a hub. The relay's link uses a credential of its
/// own, so only the claims that ck-bus reads matter here.
fn leaf_jwt(leaf_nkey: &str) -> String {
    let now = unix_now();
    let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    format!(
        "{}.{}.sig",
        part(json!({"typ": "JWT", "alg": "ed25519-nkey"})),
        part(
            json!({"jti": "leaf", "sub": leaf_nkey, "iat": now, "exp": now + 86_400,
            "nats": {"pub": {"allow": []}}})
        ),
    )
}

struct Issuer;

#[async_trait]
impl PeerIssuer for Issuer {
    async fn hub_leaf_issue(&self, _: &str, leaf_nkey: &str) -> Result<String, String> {
        Ok(leaf_jwt(leaf_nkey))
    }
    async fn hub_leaf_grant_digest(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// The hub on this computer, when a row says that it is the hub.
struct OwnHub(LocalHubIdentity);

#[async_trait]
impl LocalHub for OwnHub {
    async fn identity(&self) -> Result<LocalHubIdentity, String> {
        Ok(self.0.clone())
    }
    async fn issue(&self, leaf_nkey: &str) -> Result<String, KeyFailure> {
        Ok(leaf_jwt(leaf_nkey))
    }
    fn leaf_port(&self) -> Option<u16> {
        Some(self.0.leaf_port)
    }
    fn leaf_grant_digest(&self) -> Option<String> {
        None
    }
}

/// The real leaf report, with each connection at the port of the hub the relay led it to.
struct Links {
    system: Arc<RigSystem>,
    relay: Arc<Relay>,
    area: OnceLock<Weak<LeafArea>>,
    ports: Mutex<HashMap<u64, u16>>,
}

#[async_trait]
impl LeafLinks for Links {
    async fn leafs(&self, account: &str) -> Result<Vec<LeafLink>, String> {
        let mut links = self
            .system
            .leafz(account)
            .await
            .map_err(|error| error.message)?;
        for link in &mut links {
            let known = self.ports.lock().unwrap().get(&link.id).copied();
            link.port = match known {
                Some(port) => port,
                None => {
                    let Some(port) = *self.relay.to.lock().unwrap() else {
                        continue;
                    };
                    self.ports.lock().unwrap().insert(link.id, port);
                    // A real leaf is signed for by ck-bus when it connects.
                    let area = self.area.get().and_then(Weak::upgrade).unwrap();
                    if let Some(remote) = area.current().remotes.first() {
                        let _ = area.sign(&remote.name, "abcdefghijklmn0").await;
                    }
                    port
                }
            };
        }
        Ok(links)
    }
    async fn kick(&self, link: &LeafLink) -> Result<(), String> {
        self.system
            .server
            .kick(&link.server_id, link.id)
            .await
            .map_err(|error| error.message)
    }
}

struct Generation;

#[async_trait]
impl LiveGenerations for Generation {
    async fn live_generation(&self, _: &str) -> Result<Option<u64>, String> {
        Ok(Some(7))
    }
}

struct FixedPlane(Plane);

impl PlaneSource for FixedPlane {
    fn current(&self) -> Option<Plane> {
        Some(self.0.clone())
    }
}

/// The two hubs and the leaf computer's server and keys, which outlive a ck-bus process.
struct Computers {
    _root: tempfile::TempDir,
    store: PathBuf,
    hubs: [Hub; 2],
    local: Server,
    relay: Arc<Relay>,
    vault: Arc<GatedVault>,
    system: Arc<RigSystem>,
    names: AccountNames,
    box_account: String,
    federation: String,
}

async fn start_hub(bin: &Path, root: &Path, operator: &Operator, account: &Account, n: u64) -> Hub {
    let mut server = Server::configure(
        bin,
        root,
        &format!("hub-{n}"),
        "hub",
        operator,
        &[account],
        Resolver::Memory,
        "leafnodes { listen: \"127.0.0.1:-1\", no_advertise: true }",
    );
    server.start().await;
    let varz: Value =
        serde_json::from_str(&http_get(server.http_port, "/varz").await.unwrap()).unwrap();
    let js = jetstream::new(connect(&server.url(), &account.user("admin")).await);
    js.create_stream(jetstream::stream::Config {
        name: HUB_MEMORY_STREAM.into(),
        subjects: vec!["rig.memory".into()],
        ..Default::default()
    })
    .await
    .unwrap();
    for _ in 0..n {
        js.publish("rig.memory", "x".into())
            .await
            .unwrap()
            .await
            .unwrap();
    }
    Hub {
        _server: server,
        leaf_port: varz["leaf"]["port"].as_u64().unwrap() as u16,
        computer: n.to_string().repeat(32),
        id: format!("{n}f").repeat(32),
        messages: n,
    }
}

impl Computers {
    /// `None` when nats-server is missing and the run doesn't require it.
    async fn start() -> Option<Self> {
        let bin = match nats_server_bin() {
            Ok((bin, _)) => bin,
            Err(RigError::MissingBinary { .. })
                if std::env::var_os("CK_BUS_TESTKIT_REQUIRE").is_none() =>
            {
                eprintln!("hub change rig skipped: nats-server is missing");
                return None;
            }
            Err(error) => panic!("real nats-server: {error}"),
        };
        let root = tempfile::tempdir().unwrap();
        let box_id = BoxId::parse(BOX).unwrap();
        let operator = Operator::new("hub-operator");
        let account = Account::new("hub-account", true);
        let hubs = [
            start_hub(&bin, root.path(), &operator, &account, 1).await,
            start_hub(&bin, root.path(), &operator, &account, 2).await,
        ];
        let grant = leaf_user_grant(&box_id, &HubName::from_key_pin(&hubs[0].id).unwrap());
        let leaf = account.user_with_permissions("leaf", &grant.publish, &grant.subscribe);
        let creds = root.path().join("leaf.creds");
        std::fs::write(&creds, &leaf.creds).unwrap();

        let relay = Relay::start().await;
        let names = AccountNames::derive(&format!("box_{BOX}")).unwrap();
        let operator = Operator::new("box-operator");
        let local_account = Account::new(names.account(), true);
        let federation = Account::new(&format!("fed_{BOX}"), true);
        let mut local = Server::configure(
            &bin,
            root.path(),
            "box",
            "local",
            &operator,
            &[&local_account, &federation],
            Resolver::Full,
            &format!(
                "max_control_line: 65536\nleafnodes {{ reconnect: \"100ms\", remotes: [{{ url: \"nats-leaf://127.0.0.1:{}\", credentials: {:?}, account: {:?} }}] }}",
                relay.port,
                creds.display().to_string(),
                federation.public_key(),
            ),
        );
        local.start().await;

        let vault = Arc::new(GatedVault::default());
        let copy = |pair: &KeyPair| KeyPair::from_seed(&pair.seed().unwrap()).unwrap();
        for (root, pair) in [
            (RootCredential::BoxAccount, copy(&local_account.kp)),
            (RootCredential::OperatorSigner, copy(&operator.kp)),
            (RootCredential::FederationAccount, KeyPair::new_account()),
            (RootCredential::BusLeaf, KeyPair::new_user()),
        ] {
            vault.keys.mint(&root.credential_id().unwrap(), pair);
        }
        let system = Arc::new(RigSystem {
            server: NatsSystem::from_client(connect(&local.url(), &operator.sys_user).await),
            kicks: AtomicUsize::new(0),
            refuse_kicks: AtomicBool::new(false),
            hang_kicks: AtomicBool::new(false),
            account_updates: AtomicUsize::new(0),
        });
        let store = root.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        Some(Self {
            store,
            hubs,
            local,
            relay,
            vault,
            system,
            names,
            box_account: local_account.public_key(),
            federation: federation.public_key(),
            _root: root,
        })
    }
}

/// One ck-bus process on the leaf computer.
struct CkBus {
    issuance: Arc<Issuance>,
    handler: Arc<IssuanceHandler<()>>,
    leaf: Arc<LeafArea>,
    rows: mpsc::Sender<Vec<u8>>,
    connections: Arc<Connections>,
    slow_bridge: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<()>>,
}

impl CkBus {
    async fn start(on: &Computers) -> Self {
        let credentials = Arc::new(Credentials::new(on.vault.clone()));
        let broker = NatsBroker::new(on.local.url(), credentials.clone());
        let root = RootCredential::BoxAccount.credential_id().unwrap();
        let user = credentials.custody.generate_user();
        let now = unix_now();
        let jwt = sign_user_jwt(
            on.vault.as_ref(),
            &credentials.key_ids,
            &UserJwtRequest {
                root_credential_id: &root,
                user_public: &user,
                issuer_account: None,
                name: "ckbus-box",
                issued_at: now,
                expires_at: now + 900,
                grant: &grants::bus_module_grant(&on.names, &user).unwrap(),
            },
        )
        .await
        .unwrap()
        .jwt;
        let box_plane = broker
            .connect_box(&jwt, &user, Reconnect::WhileOwned)
            .await
            .unwrap();
        box_plane.ensure_census(&on.names).await.unwrap();
        // Dropping the sender keeps the last value, which is all these tests need.
        let ready = watch::channel(Some(Arc::new(Ready {
            orphaned_module_durables: 0,
            account: AccountRecord {
                machine_id: BOX.into(),
                acct: on.names.account().to_owned(),
                account_public: on.box_account.clone(),
            },
            system_user: String::new(),
            box_user: user,
            system: on.system.clone(),
            box_plane: box_plane.clone(),
            federation_account: Some(on.federation.clone()),
            fedout_account: tokio::sync::OnceCell::new(),
            renewals: Vec::new(),
        })))
        .1;
        let issuance = Arc::new(Issuance::new(
            credentials.clone(),
            &on.store,
            Arc::new(Generation),
            Arc::new(FixedPlane(Plane {
                names: on.names.clone(),
                account_public: on.box_account.clone(),
                server_url: on.local.url(),
                box_plane,
            })),
        ));
        let connections = Arc::new(Connections::default());
        let revocation = Arc::new(RevocationArea::new(
            Arc::new(Revoker::new(
                credentials.clone(),
                &on.store,
                connections.clone(),
            )),
            ready.clone(),
        ));
        issuance.set_replacement_guard(revocation.clone());
        let mut tasks = vec![tokio::spawn(
            revocation.clone().run(Duration::from_millis(200)),
        )];

        let (rows, row_receiver) = mpsc::channel(4);
        let slow_bridge = Arc::new(AtomicBool::new(false));
        let links = Arc::new(Links {
            system: on.system.clone(),
            relay: on.relay.clone(),
            area: OnceLock::new(),
            ports: Mutex::default(),
        });
        let store = Store::new(on.store.clone());
        let leaf = LeafArea::new(
            LeafDeps {
                callosum: Arc::new(Rows {
                    rows: Mutex::new(Some(row_receiver)),
                    bridges: on
                        .hubs
                        .iter()
                        .map(|hub| (hub.computer.clone(), hub.leaf_port))
                        .chain([(MOVED_COMPUTER.to_owned(), on.hubs[0].leaf_port)])
                        .collect(),
                    slow: slow_bridge.clone(),
                }),
                issuer: Arc::new(Issuer),
                local_hub: Arc::new(OwnHub(LocalHubIdentity {
                    spki_sha256: on.hubs[1].id.clone(),
                    leaf_port: on.hubs[1].leaf_port,
                })),
                hub_credentials: Arc::new(HubCredentialEnder::new(issuance.clone(), revocation)),
                vault: on.vault.clone(),
                links: links.clone(),
                quiet: Arc::new(AlwaysQuiet),
                accounts: Arc::new(ReadyFederationAccounts {
                    ready: ready.clone(),
                    credentials: credentials.clone(),
                    store: store.clone(),
                }),
                store: store.clone(),
            },
            Timing {
                link_poll: Duration::from_millis(50),
                tick: Duration::from_millis(50),
                ..Timing::default()
            },
        );
        links.area.set(Arc::downgrade(&leaf)).unwrap();
        // The local server's engine: it dials what ck-bus published.
        let (relay, mut states) = (on.relay.clone(), leaf.subscribe());
        tasks.push(tokio::spawn(async move {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                relay.lead_to(state.remotes.first().map(|remote| {
                    let port = remote.urls[0].rsplit(':').next().unwrap();
                    port.parse().unwrap()
                }));
            }
        }));
        // The hand-off mover, with nothing left to fetch from the old hub.
        let (mover, mut drains) = (leaf.clone(), leaf.subscribe_drain());
        tasks.push(tokio::spawn(async move {
            while drains.changed().await.is_ok() {
                let drain = drains.borrow_and_update().clone();
                if let Some(drain) = drain {
                    mover.report_inbox_drained(&drain);
                }
            }
        }));
        issuance.set_hub_source(leaf_hub_source(
            &leaf,
            ready,
            on.local.url(),
            credentials,
            store,
        ));
        leaf.spawn();
        Self {
            handler: Arc::new(IssuanceHandler::new((), issuance.clone())),
            issuance,
            leaf,
            rows,
            connections,
            slow_bridge,
            tasks,
        }
    }

    async fn row(&self, hub: Value) {
        let body = json!({ "hub": hub }).to_string().into_bytes();
        self.rows.send(body).await.unwrap();
    }

    /// Callosum names `hub`, on another computer, as this computer's hub.
    async fn choose(&self, hub: &Hub, generation: u64) {
        self.row(json!({
            "source": "peer", "fingerprint": hub.computer, "spki_sha256": hub.id,
            "generation": generation.to_string(), "candidates": [],
        }))
        .await;
    }

    async fn wait_linked(&self, hub: &Hub, generation: u64) {
        let want = HubReference {
            id: hub.id.clone(),
            generation: generation.to_string(),
        };
        wait_for("the leaf to link to its hub", || {
            let status = self.leaf.hub_status();
            status.linked && status.hub.as_ref() == Some(&want)
        })
        .await;
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        call(&self.handler, method, params).await
    }

    async fn sign(&self, public: &str) -> Result<Value, String> {
        self.call(
            NONCE_SIGN_OP,
            json!({"credential_public": public, "nonce_b64": STANDARD.encode("nonce")}),
        )
        .await
    }

    /// Waits until ck-bus knows a connection of `public`, so that it can kick it.
    async fn wait_seen(&self, public: &str) {
        wait_for("ck-bus to see the module's connection", || {
            !self.connections.targets(public).is_empty()
        })
        .await;
    }
}

impl Drop for CkBus {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// Calls ck-bus as the module; an `Err` is the refusal's code, with its reason if any.
async fn call(handler: &IssuanceHandler<()>, method: &str, params: Value) -> Result<Value, String> {
    let principal = Principal::Reserved {
        module_id: MODULE.into(),
    };
    let body = json!({"method": method, "params": params}).to_string();
    match handler.answer(Some(&principal), body.as_bytes()).await {
        Some(HandlerOutcome::Response(body)) => {
            let mut value: Value = serde_json::from_slice(&body).unwrap();
            Ok(value["result"].take())
        }
        Some(HandlerOutcome::Error { code, .. }) => Err(code),
        Some(HandlerOutcome::ErrorWithDetail { code, detail, .. }) => {
            Err(format!("{code}/{}", detail["reason"].as_str().unwrap()))
        }
        other => panic!("unexpected outcome {other:?}"),
    }
}

async fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What the module sees: the connection its client installed last, and the hub that the
/// credential of that connection named.
#[derive(Clone)]
struct Installed {
    hub_id: String,
    public: String,
    client: async_nats::Client,
}

/// A module's hub client. It takes the steps that `HubClient` in cortexkit-bus-client
/// takes, in the same order and with the same pauses: a reconnect asks ck-bus to sign the
/// nonce; if that is refused as superseded it asks for a new credential, again and again
/// while that is refused, and then opens a new connection and tells the module.
struct Module {
    installed: watch::Receiver<Option<Installed>>,
    /// Each answer to a request for a signature or a credential.
    answers: Arc<Mutex<Vec<String>>>,
    /// The pause that came before the credential was issued.
    last_pause: Arc<Mutex<Duration>>,
    maintenance: JoinHandle<()>,
}

const FIRST_PAUSE: Duration = Duration::from_millis(250);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

impl Module {
    async fn start(bus: &CkBus) -> Self {
        let (install, installed) = watch::channel(None);
        let answers = Arc::new(Mutex::new(Vec::new()));
        let last_pause = Arc::new(Mutex::new(Duration::ZERO));
        let maintenance = tokio::spawn(Self::maintain(
            bus.handler.clone(),
            install,
            answers.clone(),
            last_pause.clone(),
        ));
        let module = Self {
            installed,
            answers,
            last_pause,
            maintenance,
        };
        wait_for("the module's first connection", || {
            module.installed.borrow().is_some()
        })
        .await;
        module
    }

    async fn maintain(
        handler: Arc<IssuanceHandler<()>>,
        install: watch::Sender<Option<Installed>>,
        answers: Arc<Mutex<Vec<String>>>,
        last_pause: Arc<Mutex<Duration>>,
    ) {
        loop {
            let mut next_pause = FIRST_PAUSE;
            // The first refusal is met while the nonce is being signed, and the client
            // then tries once more at once, before its first pause.
            let mut pauses = false;
            *last_pause.lock().unwrap() = Duration::ZERO;
            let credential = loop {
                match call(&handler, HUB_CREDENTIAL_OP, json!({})).await {
                    Ok(credential) => break credential,
                    Err(refusal) => {
                        answers.lock().unwrap().push(refusal);
                        if pauses {
                            *last_pause.lock().unwrap() = next_pause;
                            tokio::time::sleep(next_pause).await;
                            next_pause = (next_pause * 2).min(LONGEST_PAUSE);
                        }
                        pauses = true;
                    }
                }
            };
            let superseded = Arc::new(Notify::new());
            let connection =
                Self::connect(&handler, &credential, superseded.clone(), answers.clone()).await;
            install.send_replace(Some(connection));
            superseded.notified().await;
        }
    }

    async fn connect(
        handler: &Arc<IssuanceHandler<()>>,
        credential: &Value,
        superseded: Arc<Notify>,
        answers: Arc<Mutex<Vec<String>>>,
    ) -> Installed {
        let text = |name: &str| credential[name].as_str().unwrap().to_owned();
        let (public, jwt) = (text("credential_public"), text("jwt"));
        let (handler, signer) = (handler.clone(), public.clone());
        // Once superseded, the old connection asks ck-bus for nothing more.
        let stale = Arc::new(AtomicBool::new(false));
        let client = async_nats::ConnectOptions::with_auth_callback(move |nonce| {
            let (handler, signer, jwt) = (handler.clone(), signer.clone(), jwt.clone());
            let (superseded, answers) = (superseded.clone(), answers.clone());
            let stale = stale.clone();
            async move {
                if stale.load(Ordering::SeqCst) {
                    return Err(async_nats::AuthError::new("the credential was replaced"));
                }
                // async-nats wants a `Sync` future, which the handler's isn't.
                let signed = tokio::spawn(async move {
                    let params =
                        json!({"credential_public": signer, "nonce_b64": STANDARD.encode(nonce)});
                    call(&handler, NONCE_SIGN_OP, params).await
                })
                .await
                .unwrap();
                match signed {
                    Ok(answer) => {
                        let mut auth = async_nats::Auth::new();
                        auth.jwt = Some(jwt);
                        auth.signature = Some(
                            STANDARD
                                .decode(answer["signature_b64"].as_str().unwrap())
                                .unwrap(),
                        );
                        Ok(auth)
                    }
                    Err(refusal) => {
                        answers.lock().unwrap().push(refusal.clone());
                        if refusal == "ckbus_credential_superseded" {
                            stale.store(true, Ordering::SeqCst);
                            superseded.notify_one();
                        }
                        Err(async_nats::AuthError::new(refusal))
                    }
                }
            }
        })
        .custom_inbox_prefix(text("inbox_prefix"))
        .max_reconnects(20)
        .connect(text("server_url"))
        .await
        .unwrap();
        Installed {
            hub_id: credential["hub"]["id"].as_str().unwrap().to_owned(),
            public,
            client,
        }
    }

    fn hub_id(&self) -> String {
        self.now().hub_id
    }

    fn now(&self) -> Installed {
        self.installed.borrow().clone().unwrap()
    }

    /// Reads on the installed connection until it's stopped, and records which hub
    /// answered under which hub's credential.
    fn keep_reading(&self, hubs: &[Hub; 2]) -> Reads {
        let ids: Vec<(u64, String)> = hubs
            .iter()
            .map(|hub| (hub.messages, hub.id.clone()))
            .collect();
        let installed = self.installed.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let task = tokio::spawn(async move {
            loop {
                let connection = installed.borrow().clone().unwrap();
                if let Some(messages) = read(&connection.client).await {
                    let answered = &ids.iter().find(|(n, _)| *n == messages).unwrap().1;
                    record
                        .lock()
                        .unwrap()
                        .push((connection.hub_id, answered.clone()));
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        Reads { seen, task }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        self.maintenance.abort();
    }
}

/// The number of messages in the memory stream of the hub that answers.
async fn read(client: &async_nats::Client) -> Option<u64> {
    let subject = format!("{HUB_API_PREFIX}.STREAM.INFO.{HUB_MEMORY_STREAM}");
    let request = client.request(subject, "".into());
    let reply = tokio::time::timeout(Duration::from_millis(300), request)
        .await
        .ok()?
        .ok()?;
    let value: Value = serde_json::from_slice(&reply.payload).unwrap();
    value["state"]["messages"].as_u64()
}

struct Reads {
    /// The hub that the connection's credential named, and the hub that answered.
    seen: Arc<Mutex<Vec<(String, String)>>>,
    task: JoinHandle<()>,
}

impl Reads {
    fn of(&self, id: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|(_, answered)| answered == id).count()
    }

    fn assert_only_from_the_named_hub(&self) {
        let seen = self.seen.lock().unwrap();
        let wrong = seen
            .iter()
            .filter(|(named, answered)| named != answered)
            .count();
        assert_eq!(
            wrong,
            0,
            "{wrong} of {} reads reached another hub than the credential names",
            seen.len()
        );
    }
}

impl Drop for Reads {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_module_reads_only_the_hub_that_its_credential_names() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let [first, second] = &computers.hubs;
    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;
    let module = Module::start(&bus).await;
    assert_eq!(module.hub_id(), first.id);
    let reads = module.keep_reading(&computers.hubs);
    wait_for("a read from the first hub", || reads.of(&first.id) > 0).await;

    let own = json!({"source": "self", "fingerprint": second.computer, "generation": "4"});
    let peer = |hub: &Hub, generation: &str| {
        json!({"source": "peer", "fingerprint": hub.computer, "spki_sha256": hub.id,
            "generation": generation})
    };
    // Joining another computer's hub, back, becoming the hub, stepping back for another
    // hub, and losing the hub before another one is chosen.
    let changes = [
        ("joins another hub", vec![peer(second, "2")], second),
        ("moves back", vec![peer(first, "3")], first),
        ("becomes the hub", vec![own], second),
        ("steps back", vec![peer(first, "5")], first),
        (
            "has no hub for a while",
            vec![Value::Null, peer(second, "7")],
            second,
        ),
        ("moves over a slow bridge", vec![peer(first, "8")], first),
    ];
    let slow = changes.len() - 1;
    let mut longest = Duration::ZERO;
    for (n, (change, rows, to)) in changes.into_iter().enumerate() {
        bus.slow_bridge.store(n == slow, Ordering::SeqCst);
        let before = module.now();
        bus.wait_seen(&before.public).await;
        let from_new = reads.of(&to.id);
        let kicks = computers.system.kicks.load(Ordering::SeqCst);
        module.answers.lock().unwrap().clear();
        let start = Instant::now();
        for row in rows {
            bus.row(row).await;
        }
        let mut linked = None;
        while module.now().public == before.public {
            reads.assert_only_from_the_named_hub();
            if linked.is_none() && bus.leaf.hub_status().linked && start.elapsed().as_millis() > 20
            {
                linked = Some(start.elapsed());
            }
            assert!(
                start.elapsed() < A_FEW_SECONDS,
                "{change}: the module still has its old connection; ck-bus answered {:?}",
                module.answers.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let took = start.elapsed();
        longest = longest.max(took);
        let answers = module.answers.lock().unwrap().clone();
        println!(
            "{change}: new connection after {took:?}, leaf linked after {linked:?}, \
             last pause {:?}, refusals {answers:?}",
            *module.last_pause.lock().unwrap()
        );
        assert_eq!(answers[0], "ckbus_credential_superseded", "{change}");
        assert!(
            answers[1..]
                .iter()
                .all(|answer| answer.starts_with("hub_unavailable/")),
            "{change}: {answers:?}"
        );
        assert_eq!(module.hub_id(), to.id, "{change}");
        assert_eq!(
            bus.issuance.current(CENSUS_KEY).unwrap().hub_id.as_ref(),
            Some(&to.id)
        );
        wait_for("reads from the new hub", || reads.of(&to.id) > from_new).await;
        reads.assert_only_from_the_named_hub();
        assert!(
            computers.system.kicks.load(Ordering::SeqCst) > kicks,
            "{change}"
        );
    }
    println!("longest time from a change of hub to the new connection: {longest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_that_is_none_keeps_the_module_credential() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let first = &computers.hubs[0];
    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;
    let module = Module::start(&bus).await;
    let before = module.now().public;
    bus.wait_seen(&before).await;
    let unchanged = || {
        assert_eq!(module.now().public, before);
        assert_eq!(computers.system.kicks.load(Ordering::SeqCst), 0);
        assert!(bus.issuance.ended_hub_credentials().is_empty());
        assert_eq!(*module.answers.lock().unwrap(), Vec::<String>::new());
    };

    // The link breaks and comes back.
    computers.relay.lead_to(None);
    wait_for("the link to break", || !bus.leaf.hub_status().linked).await;
    assert_eq!(read(&module.now().client).await, None);
    computers.relay.lead_to(Some(first.leaf_port));
    bus.wait_linked(first, 1).await;
    wait_for_read(&module, first).await;
    unchanged();

    // The same hub under another generation.
    bus.choose(first, 2).await;
    bus.wait_linked(first, 2).await;
    wait_for_read(&module, first).await;
    unchanged();
    let renewed = bus
        .call(
            HUB_CREDENTIAL_RENEW_OP,
            json!({ "credential_public": before }),
        )
        .await
        .unwrap();
    assert_eq!(renewed["hub"], json!({"id": first.id, "generation": "2"}));
    unchanged();

    // No hub for a moment, and then the same one.
    bus.row(Value::Null).await;
    wait_for("the link to go", || !bus.leaf.hub_status().linked).await;
    bus.choose(first, 3).await;
    bus.wait_linked(first, 3).await;
    wait_for_read(&module, first).await;
    unchanged();
}

async fn wait_for_read(module: &Module, hub: &Hub) {
    let start = Instant::now();
    while read(&module.now().client).await != Some(hub.messages) {
        assert!(start.elapsed() < DEADLINE, "the hub doesn't answer");
    }
}

/// Holds one issue or renewal back while the vault signs, changes the hub, and lets it go
/// on either before or after the leaf has linked to the new hub.
async fn cross_a_change(renewal: bool, after_the_link: bool) {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let [first, second] = &computers.hubs;
    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;
    let held = bus.call(HUB_CREDENTIAL_OP, json!({})).await.unwrap()["credential_public"]
        .as_str()
        .unwrap()
        .to_owned();

    computers.vault.hold_next.store(true, Ordering::SeqCst);
    let handler = bus.handler.clone();
    let (method, params) = if renewal {
        (
            HUB_CREDENTIAL_RENEW_OP,
            json!({ "credential_public": held }),
        )
    } else {
        (HUB_CREDENTIAL_OP, json!({}))
    };
    let crossing = tokio::spawn(async move { call(&handler, method, params).await });
    computers.vault.holding.notified().await;
    bus.choose(second, 2).await;
    wait_for("the old credential to end", || {
        bus.issuance.current(CENSUS_KEY).is_none()
    })
    .await;
    if after_the_link {
        bus.wait_linked(second, 2).await;
    }
    computers.vault.release.notify_one();

    let refusal = crossing.await.unwrap().unwrap_err();
    if renewal {
        assert_eq!(refusal, "ckbus_credential_superseded");
    } else {
        assert_eq!(refusal, "hub_unavailable/moving");
    }
    assert_eq!(bus.issuance.current(CENSUS_KEY), None);
    assert_eq!(
        bus.sign(&held).await.unwrap_err(),
        "ckbus_credential_superseded"
    );
    assert_eq!(
        bus.call(
            HUB_CREDENTIAL_RENEW_OP,
            json!({ "credential_public": held })
        )
        .await
        .unwrap_err(),
        "ckbus_credential_superseded",
        "also while the leaf has not linked to the new hub"
    );

    bus.wait_linked(second, 2).await;
    let next = bus.call(HUB_CREDENTIAL_OP, json!({})).await.unwrap();
    assert_eq!(next["hub"]["id"], json!(second.id));
    bus.sign(next["credential_public"].as_str().unwrap())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_refuses_an_issue_that_crosses_it() {
    cross_a_change(false, false).await;
    cross_a_change(false, true).await;
}

/// The first hub credential on a computer sets up the federation account's stream first.
/// The hub can change while that takes its time, and the issue then reads the new hub.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_answers_an_issue_for_the_new_hub_that_began_before_it() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let [first, second] = &computers.hubs;
    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;

    computers.vault.hold_next.store(true, Ordering::SeqCst);
    let handler = bus.handler.clone();
    let issue = tokio::spawn(async move { call(&handler, HUB_CREDENTIAL_OP, json!({})).await });
    computers.vault.holding.notified().await;
    bus.choose(second, 2).await;
    bus.wait_linked(second, 2).await;
    computers.vault.release.notify_one();

    let issued = issue.await.unwrap().expect("an issue for the new hub");
    assert_eq!(issued["hub"], json!({"id": second.id, "generation": "2"}));
    bus.sign(issued["credential_public"].as_str().unwrap())
        .await
        .unwrap();
}

/// A hub is known by its id, so the same id on another computer is the same hub.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_of_only_the_computer_keeps_the_module_credential() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let first = &computers.hubs[0];
    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;
    let module = Module::start(&bus).await;
    let before = module.now().public;
    bus.wait_seen(&before).await;
    let updates = computers.system.account_updates.load(Ordering::SeqCst);

    bus.row(json!({
        "source": "peer", "fingerprint": MOVED_COMPUTER, "spki_sha256": first.id,
        "generation": "2", "candidates": [],
    }))
    .await;
    bus.wait_linked(first, 2).await;
    wait_for_read(&module, first).await;
    assert_eq!(module.now().public, before);
    assert_eq!(*module.answers.lock().unwrap(), Vec::<String>::new());
    assert_eq!(computers.system.kicks.load(Ordering::SeqCst), 0);
    assert_eq!(
        computers.system.account_updates.load(Ordering::SeqCst),
        updates,
        "no revocation was pushed"
    );
    bus.sign(&before).await.unwrap();
    let renewed = bus
        .call(
            HUB_CREDENTIAL_RENEW_OP,
            json!({ "credential_public": before }),
        )
        .await
        .unwrap();
    assert_eq!(renewed["hub"], json!({"id": first.id, "generation": "2"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_refuses_a_renewal_that_crosses_it() {
    cross_a_change(true, false).await;
    cross_a_change(true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_happens_when_the_kick_fails() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let [first, second] = &computers.hubs;
    let bus = CkBus::start(&computers).await;
    for (from, to, generation, switch) in [
        (first, second, 1, &computers.system.refuse_kicks),
        (second, first, 3, &computers.system.hang_kicks),
    ] {
        bus.choose(from, generation).await;
        bus.wait_linked(from, generation).await;
        let module = Module::start(&bus).await;
        let old = module.now().public;
        bus.wait_seen(&old).await;
        let kicks = computers.system.kicks.load(Ordering::SeqCst);
        switch.store(true, Ordering::SeqCst);
        bus.choose(to, generation + 1).await;
        bus.wait_linked(to, generation + 1).await;
        assert!(computers.system.kicks.load(Ordering::SeqCst) > kicks);
        assert_eq!(
            bus.sign(&old).await.unwrap_err(),
            "ckbus_credential_superseded"
        );
        // The module's next renewal gets it to the new hub.
        assert_eq!(
            bus.call(HUB_CREDENTIAL_RENEW_OP, json!({"credential_public": old}))
                .await
                .unwrap_err(),
            "ckbus_credential_superseded"
        );
        let next = bus.call(HUB_CREDENTIAL_OP, json!({})).await.unwrap();
        assert_eq!(next["hub"]["id"], json!(to.id));
        switch.store(false, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_closes_a_connection_made_before_ck_bus_started() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let [first, second] = &computers.hubs;
    let earlier = CkBus::start(&computers).await;
    earlier.choose(first, 1).await;
    earlier.wait_linked(first, 1).await;
    let module = Module::start(&earlier).await;
    let old = module.now();
    drop(earlier);

    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;
    let kept = computers.system.account_updates.load(Ordering::SeqCst);
    wait_for_read(&module, first).await;
    assert!(
        bus.connections.targets(&old.public).is_empty(),
        "this process never saw the connection"
    );
    assert_eq!(
        kept,
        computers.system.account_updates.load(Ordering::SeqCst),
        "a restart under the same hub ends nothing"
    );

    // The module's client talks to the earlier process, so it doesn't come back: any
    // answer now would be one that the old connection got from the new hub.
    module.maintenance.abort();
    bus.choose(second, 2).await;
    bus.wait_linked(second, 2).await;
    assert_eq!(read(&old.client).await, None);
    assert_ne!(
        old.client.connection_state(),
        async_nats::connection::State::Connected
    );
    let next = bus.call(HUB_CREDENTIAL_OP, json!({})).await.unwrap();
    assert_eq!(next["hub"]["id"], json!(second.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_change_keeps_box_credentials() {
    let Some(computers) = Computers::start().await else {
        return;
    };
    let [first, second] = &computers.hubs;
    let bus = CkBus::start(&computers).await;
    bus.choose(first, 1).await;
    bus.wait_linked(first, 1).await;
    let boxed = bus.call(CREDENTIAL_OP, json!({})).await.unwrap();
    let public = boxed["credential_public"].as_str().unwrap().to_owned();
    let hub = bus.call(HUB_CREDENTIAL_OP, json!({})).await.unwrap();
    let held = bus.issuance.current(MODULE).unwrap();

    bus.choose(second, 2).await;
    bus.wait_linked(second, 2).await;
    assert_eq!(
        bus.sign(hub["credential_public"].as_str().unwrap())
            .await
            .unwrap_err(),
        "ckbus_credential_superseded"
    );
    assert_eq!(bus.issuance.current(MODULE), Some(held));
    bus.sign(&public).await.unwrap();
    bus.call(CREDENTIAL_RENEW_OP, json!({ "credential_public": public }))
        .await
        .unwrap();
}
