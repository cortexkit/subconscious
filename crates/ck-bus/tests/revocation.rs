//! Ladder row "A3 revocation" (slice 6 of `docs/ck-bus.md`), against a real
//! nats-server and the acceptance daemon.
//!
//! Serving sides, per arm:
//! - harness-signer: every arm but the last. The operator signer that signs each
//!   revocation list is the harness signer's fixture key; the operator ROOT (which signed
//!   the operator JWT) is never asked for anything.
//! - claustrum-binary: `the_operator_signer_grant_authorizes_the_revocation_signature`,
//!   the vault-permission arm. It asserts vault authority, so it runs only against a
//!   real claustrum and otherwise records `claustrum-binary-absent` loudly and reports
//!   SKIP. It reports under the Vault authorization row, whose gates cell names that
//!   skip; the A3 revocation row's cell names none.
//!
//! Arms:
//! - The three steps: the revoked user's live socket is severed, the server emits one
//!   `$SYS` disconnect event for it, an explicit reconnect within 5 s is refused as
//!   revoked, and after a server restart it is still refused (the resolver persisted the
//!   claims). The claims read back carry the key exactly once, signed by the operator
//!   signer. A replay changes nothing: the account JWT is byte-identical and no new
//!   disconnect event appears.
//! - (i) A stop at every boundary (just after a record, and just after a step's effect
//!   and before its record), then a fresh process over the same store and server, ends
//!   with one revocation entry, one disconnect event and no record. The stop is
//!   simulated in-process at the exact boundary (as the census row does): a real kill
//!   cannot be aimed between two statements. The restart arm below uses a real kill.
//! - (ii) Progress corrupted after step (1), census entry present: the inputs are
//!   re-derived from the census and the steps replay. (iii) Corrupted after step (2):
//!   the record is cleared and nothing is pushed. (iv) Corrupted with the census read
//!   failing: recovery defers and leaves the file as it is.
//! - Restart (real `SIGKILL` of the supervised ck-bus): established connections survive
//!   and the restarted ck-bus preserves its unchanged grant. The participant's next connect
//!   fails inside `ckbus.nonce_sign` (`ckbus_credential_superseded`) without the server
//!   seeing a credential. Its refetch revokes the superseded user, which the restarted
//!   process found in the census. That user connected before the restarted process was
//!   watching, so there was nothing to kick: the revocation list alone closed the live
//!   connection. A second refetch revokes a user whose connection the process did see,
//!   and that one is recorded with its kick target.
//!
//! Controls: an unrevoked bystander keeps working; the revoked client runs no census
//! watch (the trait layer's) and is refused all the same; a kick without the claims
//! update reconnects; a bus-module user without census read fails step (1) outright; a
//! refused operator signature fails step (1), pushes nothing and leaves the census
//! entry as it is.

#[allow(dead_code)]
#[path = "../src/bootstrap/mod.rs"]
mod bootstrap;
#[allow(dead_code)]
#[path = "../src/credentials/mod.rs"]
mod credentials;
#[allow(dead_code)]
#[path = "../src/grants/mod.rs"]
mod grants;
#[allow(dead_code)]
mod harness;
#[allow(dead_code)]
#[path = "../src/issuance/mod.rs"]
mod issuance;
#[allow(dead_code)]
#[path = "../src/membership/mod.rs"]
mod membership;
#[allow(dead_code)]
#[path = "../src/revocation/mod.rs"]
mod revocation;
#[allow(dead_code)]
#[path = "../src/runtime/seams.rs"]
mod runtime;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_nats::ConnectErrorKind;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bootstrap::plane::{
    BoxPlane, Broker, CensusRecord, ConnectionEvent, DurableConsumer, NatsBroker, NatsSystem,
    PlaneError, SystemPlane,
};
use bootstrap::store::Store;
use cortexkit_bus_naming::{
    federation::{BoxId, HUB_MODULES},
    AccountNames, Operation, StreamSpec,
};
use credentials::{
    issue::{sign_user_jwt, UserJwtRequest},
    vault::{VaultError, VaultSigning},
    wire::{self, VaultPublicKey, VaultSignature},
    Credentials,
};
use futures_util::StreamExt;
use harness::{
    bus::{self, BusServer, TrustChain, LOOPBACK},
    issuance::{self as rows, PARTICIPANT},
    report::{Row, RowReport, ServedBy},
    signer::{
        nats::{nats_server_bin, unix_now},
        run::{ClaustrumSide, RunOptions, SignerRun},
        HarnessSigner, SIGNER_OPERATIONS,
    },
};
use issuance::census::CensusValue;
use nkeys::KeyPair;
use revocation::{
    cause,
    connections::Connections,
    progress::{self, Identity, KickTarget, ProgressStore, Record},
    Boundary, Completed, RevocationError, RevocationPlane, Revoker, Target,
};
use serde_json::{json, Value};
use subc_client_rs::HandlerOutcome;

const BOOT_LIMIT: Duration = Duration::from_secs(60);
/// The spec's bound for the explicit reconnect after a revocation.
const RECONNECT_BOUND: Duration = Duration::from_secs(5);
/// The `$SYS` disconnect reason nats-server 2.15.0 reports when a claims update revokes
/// a connected user.
const REVOKED_REASON: &str = "Credentials Revoked";

/// Runs only when the daemon starts this executable as the participant.
#[test]
fn participant_child() {
    rows::participant_child_entry();
}

fn vocabulary() -> BTreeSet<String> {
    SIGNER_OPERATIONS
        .iter()
        .map(|op| (*op).to_string())
        .collect()
}

fn passed() {
    RowReport::passed(Row::Revocation)
        .served_by(ServedBy::HarnessSigner)
        .reached("credential.sign")
        .reached("credential.public_key")
        .emit(&vocabulary());
}

fn fresh_machine_id() -> String {
    cortexkit_bus_testkit::new_machine_id()
}

/// A supervised ck-bus that booted (so the box account exists) beside a real server.
struct Run {
    trust: TrustChain,
    server: BusServer,
    run: SignerRun,
    ready: Value,
    bin: PathBuf,
}

impl Run {
    fn names(&self) -> AccountNames {
        grants::derive_account(self.ready["acct"].as_str().unwrap()).unwrap()
    }

    fn account_public(&self) -> String {
        self.ready["account_public"].as_str().unwrap().to_string()
    }

    async fn system_observer(&self) -> async_nats::Client {
        bus::system_client(&self.trust, &self.server).await
    }

    /// The box account JWT the resolver stores now.
    async fn account_jwt(&self) -> String {
        bus::lookup(&self.system_observer().await, &self.account_public())
            .await
            .expect("the box account JWT is stored")
    }

    async fn revocations(&self) -> serde_json::Map<String, Value> {
        bus::claims(&self.account_jwt().await)["nats"]["revocations"]
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    async fn census_value(&self, module_id: &str) -> Option<CensusValue> {
        let observer = bus::box_client(&self.trust, &self.server, &self.account_public()).await;
        async_nats::jetstream::new(observer)
            .get_key_value(self.names().buckets().census.clone())
            .await
            .expect("the census bucket exists")
            .get(AccountNames::census_key(module_id).unwrap())
            .await
            .expect("census get")
            .map(|bytes| CensusValue::parse(&bytes).expect("a census value"))
    }
}

async fn start(with_participant: bool) -> Option<Run> {
    harness::require_sentinel_test_support();
    let bin = match nats_server_bin() {
        Ok((bin, _)) => bin,
        Err((gate, observation)) => {
            RowReport::skipped(Row::Revocation, gate, observation)
                .served_by(ServedBy::HarnessSigner)
                .emit(&vocabulary());
            return None;
        }
    };
    let trust = TrustChain::generate();
    let root = SignerRun::tree();
    let server = BusServer::start(&bin, &root.join("nats"), &trust, LOOPBACK).await;
    let mut env = server.ckbus_env();
    env.push(("CKBUS_SENTINEL_PERIOD_MS".to_string(), "500".to_string()));
    let run = SignerRun::start_with(
        root,
        Path::new(env!("CARGO_BIN_EXE_ck-bus")),
        ClaustrumSide::Signer(trust.signer.clone()),
        RunOptions {
            ckbus_env: env,
            machine_id: Some(fresh_machine_id()),
        },
    )
    .await;
    let ready = bus::wait_event(run.root.path(), "ckbus.bootstrap.ready", 1, BOOT_LIMIT).await;
    if with_participant {
        rows::register_participant(&run).await;
    }
    Some(Run {
        trust,
        server,
        run,
        ready,
        bin,
    })
}

/// Disables the supervised ck-bus once it has booted the box account, and waits until
/// its process is gone. The arms that call this plant census entries for modules that
/// have no live process and revoke them with a `Revoker` in this process. A running
/// ck-bus reconciles its census against the spawn snapshot and would revoke those
/// entries first, so the test's revoker must be the only one.
async fn retire_supervised_ckbus(run: &Run) {
    let pid = run.run.supervised_pid("ckbus").await;
    let reply = harness::control::rpc(
        &run.run.connection_file,
        subc_control::ClientControlRequest::SupervisorSetEnabled {
            module_id: "ckbus".to_string(),
            enabled: false,
        },
    )
    .await;
    if let harness::control::ControlReply::Error(error) = reply {
        panic!(
            "supervisor.set_enabled ckbus false refused: {} {}",
            error.code, error.message
        );
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let response = harness::control::response(
            &run.run.connection_file,
            subc_control::ClientControlRequest::SupervisorList {},
        )
        .await;
        let subc_control::ClientControlResponse::SupervisorList { modules, .. } = response else {
            panic!("supervisor.list must return its matching response variant");
        };
        let entry = modules
            .iter()
            .find(|module| module.module_id == "ckbus")
            .expect("supervisor.list lists ckbus");
        let exited = !entry.live && entry.state != "running" && !process_exists(pid);
        if !entry.enabled && exited {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the supervised ck-bus (pid {pid}) did not stop: {entry:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether a process with `pid` still exists (`kill -0` succeeds). Off unix the
/// supervisor's report alone is used.
fn process_exists(pid: u32) -> bool {
    if !cfg!(unix) {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// The harness signer answered in-process through ck-bus's own vault wire.
struct InProcessSigner(HarnessSigner);

#[async_trait]
impl VaultSigning for InProcessSigner {
    async fn sign(
        &self,
        credential_id: &str,
        payload: &[u8],
    ) -> Result<VaultSignature, VaultError> {
        let body = wire::sign_request(credential_id, payload)
            .map_err(|error| VaultError::Malformed(format!("{error:?}")))?;
        match self.0.answer(&body) {
            HandlerOutcome::Response(bytes) => wire::parse_sign_reply(&bytes)
                .map_err(|error| VaultError::Malformed(format!("{error:?}"))),
            other => Err(VaultError::Malformed(format!("{other:?}"))),
        }
    }

    async fn public_key(&self, credential_id: &str) -> Result<VaultPublicKey, VaultError> {
        match self.0.answer(&wire::public_key_request(credential_id)) {
            HandlerOutcome::Response(bytes) => wire::parse_public_key_reply(&bytes)
                .map_err(|error| VaultError::Malformed(format!("{error:?}"))),
            other => Err(VaultError::Malformed(format!("{other:?}"))),
        }
    }
}

fn credentials_over(signer: HarnessSigner) -> Arc<Credentials> {
    Arc::new(Credentials::new(Arc::new(InProcessSigner(signer))))
}

/// ck-bus's own connection code, in this process, for users the harness signer signs:
/// a system user with the generated system grant, and a bus-module user with `grant`.
async fn plane_with(
    run: &Run,
    box_grant: impl FnOnce(&AccountNames, &str) -> grants::Grant,
) -> RevocationPlane {
    let credentials = credentials_over(run.trust.signer.clone());
    let names = run.names();
    let account_public = run.account_public();
    let broker = NatsBroker::new(run.server.url.clone(), credentials.clone());

    let system_user = credentials.custody.generate_user();
    let system_jwt = sign_user_jwt(
        credentials.vault.as_ref(),
        &credentials.key_ids,
        &UserJwtRequest {
            root_credential_id: &bus::system_root_id(),
            user_public: &system_user,
            issuer_account: Some(&run.trust.system_account),
            name: "revocation-row-system",
            issued_at: unix_now() - 60,
            expires_at: unix_now() - 60 + credentials::lifetime::USER_JWT_LIFETIME.as_secs() as i64,
            grant: &grants::system_account_grant(&names, &system_user).unwrap(),
        },
    )
    .await
    .expect("system user JWT");
    let system = broker
        .connect_system(&system_jwt.jwt, &system_user)
        .await
        .unwrap_or_else(|error| panic!("system user connects: {error}"));

    let box_user = credentials.custody.generate_user();
    let box_jwt = sign_user_jwt(
        credentials.vault.as_ref(),
        &credentials.key_ids,
        &UserJwtRequest {
            root_credential_id: &bus::box_root_id(),
            user_public: &box_user,
            issuer_account: Some(&account_public),
            name: "revocation-row-bus-module",
            issued_at: unix_now() - 60,
            expires_at: unix_now() - 60 + credentials::lifetime::USER_JWT_LIFETIME.as_secs() as i64,
            grant: &box_grant(&names, &box_user),
        },
    )
    .await
    .expect("bus-module user JWT");
    let box_plane = broker
        .connect_box(
            &box_jwt.jwt,
            &box_user,
            bootstrap::plane::Reconnect::WhileOwned,
        )
        .await
        .unwrap_or_else(|error| panic!("bus-module user connects: {error}"));
    RevocationPlane {
        names,
        account_public,
        system,
        box_plane,
        federation_account: None,
    }
}

async fn plane(run: &Run) -> RevocationPlane {
    plane_with(run, |names, user| {
        grants::bus_module_grant(names, user).unwrap()
    })
    .await
}

/// A revoker with fresh memory over `store`, as a restarted process has, following the
/// server's connect events from now on.
async fn process(plane: &RevocationPlane, signer: HarnessSigner, store: &Path) -> Arc<Revoker> {
    let connections = Arc::new(Connections::default());
    let events = plane
        .system
        .watch_connections(&plane.account_public)
        .await
        .expect("the system user watches connections");
    let following = connections.clone();
    let system = plane.system.clone();
    tokio::spawn(async move { following.follow(system, events).await });
    let credentials = credentials_over(signer);
    Store::new(store.to_path_buf()).keep_latest_issue(&credentials.latest_issue);
    Arc::new(Revoker::new(credentials, store, connections))
}

/// Every `$SYS` disconnect event for the box account, as a harness system client sees it.
struct Disconnects {
    seen: Arc<Mutex<Vec<Value>>>,
    _client: async_nats::Client,
}

impl Disconnects {
    async fn watch(run: &Run) -> Self {
        let client = run.system_observer().await;
        let mut sub = client
            .subscribe(format!("$SYS.ACCOUNT.{}.DISCONNECT", run.account_public()))
            .await
            .unwrap();
        client.flush().await.unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recording = seen.clone();
        tokio::spawn(async move {
            while let Some(message) = sub.next().await {
                if let Ok(value) = serde_json::from_slice::<Value>(&message.payload) {
                    recording.lock().unwrap().push(value);
                }
            }
        });
        Self {
            seen,
            _client: client,
        }
    }

    fn for_user(&self, user: &str) -> Vec<Value> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["client"]["user"] == user || event["client"]["nkey"] == user)
            .cloned()
            .collect()
    }

    /// Waits for the first event for `user`, then a settling second, and returns all.
    async fn settled_for(&self, user: &str) -> Vec<Value> {
        let deadline = Instant::now() + RECONNECT_BOUND;
        while self.for_user(user).is_empty() {
            assert!(
                Instant::now() < deadline,
                "no $SYS disconnect event for {user}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        self.for_user(user)
    }
}

/// A client whose connection events are recorded and which never reconnects by itself,
/// so every connection the server sees from it is one the arm made.
async fn connect_once(
    url: &str,
    jwt: &str,
    sign: impl Fn(Vec<u8>) -> futures_util::future::BoxFuture<'static, Result<Vec<u8>, String>>
        + Send
        + Sync
        + 'static,
) -> Result<(async_nats::Client, Arc<Mutex<Vec<String>>>), async_nats::ConnectError> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let sign = Arc::new(sign);
    let client = async_nats::ConnectOptions::with_jwt(jwt.to_string(), move |nonce| {
        let signing = tokio::spawn(sign(nonce.to_vec()));
        async move {
            signing
                .await
                .map_err(|error| async_nats::AuthError::new(error.to_string()))?
                .map_err(async_nats::AuthError::new)
        }
    })
    .event_callback(move |event| {
        let recorded = recorded.clone();
        async move {
            recorded.lock().unwrap().push(event.to_string());
        }
    })
    .max_reconnects(0)
    .connection_timeout(Duration::from_secs(5))
    .connect(url)
    .await?;
    Ok((client, events))
}

fn seed_signer(
    seed: String,
) -> impl Fn(Vec<u8>) -> futures_util::future::BoxFuture<'static, Result<Vec<u8>, String>> + Send + Sync
{
    move |nonce| {
        let seed = seed.clone();
        Box::pin(async move {
            KeyPair::from_seed(&seed)
                .and_then(|pair| pair.sign(&nonce))
                .map_err(|error| error.to_string())
        })
    }
}

/// A harness-held user in the box account, recorded in the census as module `module`
/// at (`generation`, 0), and connected.
struct Victim {
    module: String,
    seed: String,
    public: String,
    jwt: String,
    jti: String,
    generation: u64,
    client: async_nats::Client,
    events: Arc<Mutex<Vec<String>>>,
}

impl Victim {
    async fn enter(run: &Run, plane: &RevocationPlane, module: &str, generation: u64) -> Self {
        let pair = KeyPair::new_user();
        let jwt = run.trust.user_jwt(
            &bus::box_root_id(),
            &run.account_public(),
            &pair,
            unix_now() - 60,
        );
        Self::enter_with(run, plane, module, generation, pair, jwt).await
    }

    async fn enter_with(
        run: &Run,
        plane: &RevocationPlane,
        module: &str,
        generation: u64,
        pair: KeyPair,
        jwt: String,
    ) -> Self {
        let seed = pair.seed().unwrap();
        let public = pair.public_key();
        let jti = bus::claims(&jwt)["jti"].as_str().unwrap().to_string();
        let value = CensusValue {
            credential_public: public.clone(),
            user_jwt_id: jti.clone(),
            spawn_generation: generation,
            credential_epoch: 0,
            grant_digest: None,
            identities: vec![],
            rooms: vec![],
        };
        plane
            .box_plane
            .census_put(
                &plane.names.census_subject(module).unwrap(),
                value.to_bytes(),
            )
            .await
            .expect("the census entry is written");
        let (client, events) = connect_once(&run.server.url, &jwt, seed_signer(seed.clone()))
            .await
            .expect("the victim connects before its revocation");
        client.flush().await.unwrap();
        Self {
            module: module.to_string(),
            seed,
            public,
            jwt,
            jti,
            generation,
            client,
            events,
        }
    }

    fn target(&self) -> Target {
        Target {
            identity: self.identity(),
            user_public: self.public.clone(),
            user_jwt_id: self.jti.clone(),
        }
    }

    fn identity(&self) -> Identity {
        Identity {
            module_id: self.module.clone(),
            spawn_generation: self.generation,
            credential_epoch: 0,
        }
    }

    /// Waits until the revoker has seen this victim's connect event.
    async fn tracked_by(&self, revoker: &Revoker) {
        let deadline = Instant::now() + RECONNECT_BOUND;
        while revoker.connections().targets(&self.public).is_empty() {
            assert!(
                Instant::now() < deadline,
                "the connect event for {} never arrived",
                self.public
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// "Unavailable on the severed socket": the connection is closed by the server and
    /// the client reports it.
    ///
    /// This waits for the client's `disconnected` event, not for its connection
    /// state. `connect_once` sets `max_reconnects(0)`, which async-nats reads as "no
    /// limit", so a kicked client whose credential is still valid reconnects at
    /// once. A 25 ms poll of the state can then miss the whole disconnected
    /// window, while the event is always recorded.
    async fn expect_severed(&self) {
        let deadline = Instant::now() + RECONNECT_BOUND;
        loop {
            // Copy the log before asserting: panicking while the guard is held
            // would poison the lock the event callback still writes to.
            let events = self.events.lock().unwrap().clone();
            if events
                .iter()
                .any(|event| event.to_ascii_lowercase().contains("disconnected"))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the client reported no disconnect: {events:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// An explicit reconnect with the same JWT and seed is refused as revoked.
    async fn expect_refused(&self, url: &str, server: &BusServer) {
        let started = Instant::now();
        match connect_once(url, &self.jwt, seed_signer(self.seed.clone())).await {
            Ok(_) => panic!("{} reconnected after its revocation", self.public),
            Err(error) => assert_eq!(error.kind(), ConnectErrorKind::AuthorizationViolation),
        }
        assert!(started.elapsed() < RECONNECT_BOUND);
        assert!(
            server.log_text().contains("User authentication revoked"),
            "the server refused the reconnect as revoked"
        );
    }

    async fn expect_still_connected(&self) {
        self.client
            .flush()
            .await
            .expect("an unrevoked client still round-trips");
        assert_eq!(
            self.client.connection_state(),
            async_nats::connection::State::Connected
        );
    }
}

fn revoked_once(revocations: &serde_json::Map<String, Value>, user: &str) {
    assert_eq!(
        revocations
            .keys()
            .filter(|key| key.as_str() == user)
            .count(),
        1,
        "exactly one revocation entry for {user}: {revocations:?}"
    );
}

async fn progress_is_empty(store: &Path) {
    assert_eq!(
        ProgressStore::new(store).list().unwrap(),
        vec![],
        "no revocation record is left"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_three_steps_sever_refuse_and_survive_a_server_restart() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(false).await else {
        return;
    };
    // This arm's census entries name modules with no live process; the supervised
    // ck-bus would revoke them by reconciliation before this arm's own revoker could.
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let store = tempfile::tempdir().unwrap();
    let revoker = process(&plane, run.trust.signer.clone(), store.path()).await;
    let disconnects = Disconnects::watch(&run).await;
    let victim = Victim::enter(&run, &plane, "victim", 3).await;
    let bystander = Victim::enter(&run, &plane, "bystander", 5).await;
    victim.tracked_by(&revoker).await;
    let before = run.account_jwt().await;

    let completed = revoker
        .revoke_module(&plane, "victim")
        .await
        .expect("the revocation completes")
        .expect("the census names the victim");
    assert!(
        completed.pushed && completed.census_deleted,
        "{completed:?}"
    );

    // Step (1): read back, signed by the operator signer and never by the root.
    let after = run.account_jwt().await;
    assert_ne!(after, before);
    let claims = bus::claims(&after);
    assert_eq!(claims["iss"], run.trust.signer_public());
    assert_ne!(claims["iss"], bus::claims(&run.trust.operator_jwt())["iss"]);
    revoked_once(&run.revocations().await, &victim.public);
    // Step (2): the census key is gone; the bystander's entry is untouched.
    assert_eq!(run.census_value("victim").await, None);
    assert_eq!(
        run.census_value("bystander")
            .await
            .unwrap()
            .credential_public,
        bystander.public
    );
    // The severed socket, one disconnect event, and the refused reconnect. The client
    // runs no census watch of its own; the server refuses it all the same.
    victim.expect_severed().await;
    let events = disconnects.settled_for(&victim.public).await;
    assert_eq!(events.len(), 1, "exactly one disconnect event: {events:?}");
    // The push itself closed the connection (nats-server 2.15.0 names the reason
    // "Credentials Revoked"), so the kick, step (3), found nothing left to close.
    assert_eq!(events[0]["reason"], REVOKED_REASON);
    assert_eq!(completed.kicked, 0);
    victim.expect_refused(&run.server.url, &run.server).await;
    progress_is_empty(store.path()).await;
    // Control: the unrevoked bystander keeps working.
    bystander.expect_still_connected().await;

    // A replay is a no-op on every observable.
    let replay = revoker
        .revoke(&plane, victim.target())
        .await
        .expect("a replay completes");
    assert_eq!(replay, Completed::default());
    assert_eq!(run.account_jwt().await, after, "the claims are unchanged");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(disconnects.for_user(&victim.public).len(), 1);

    // A server restart keeps the refusal: the resolver persisted the claims update.
    let Run {
        trust,
        server,
        run: supervised,
        bin,
        ..
    } = run;
    let dir = server.dir.clone();
    server.stop().await;
    let restarted = BusServer::start(&bin, &dir, &trust, LOOPBACK).await;
    victim.expect_refused(&restarted.url, &restarted).await;
    let bystander_again = connect_once(
        &restarted.url,
        &bystander.jwt,
        seed_signer(bystander.seed.clone()),
    )
    .await;
    assert!(
        bystander_again.is_ok(),
        "control: the unrevoked user reconnects after the restart"
    );

    passed();
    restarted.stop().await;
    supervised.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_at_every_boundary_ends_with_one_revocation_and_one_disconnect() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(false).await else {
        return;
    };
    // This arm's census entries name modules with no live process; the supervised
    // ck-bus would revoke them by reconciliation before this arm's own revoker could.
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let disconnects = Disconnects::watch(&run).await;
    for (index, boundary) in [
        Boundary::ZeroRecorded,
        Boundary::Step1Done,
        Boundary::Step1Recorded,
        Boundary::Step2Done,
        Boundary::Step2Recorded,
        Boundary::Step3Done,
    ]
    .into_iter()
    .enumerate()
    {
        let store = tempfile::tempdir().unwrap();
        let module = format!("crash{}", ["a", "b", "c", "d", "e", "f"][index]);
        // The process watches connections before the victim connects, so its record
        // carries a kick target.
        let first = process(&plane, run.trust.signer.clone(), store.path()).await;
        let victim = Victim::enter(&run, &plane, &module, 1).await;
        victim.tracked_by(&first).await;
        *first.stop_at.lock().unwrap() = Some(boundary);
        let stopped = first
            .revoke_module(&plane, &module)
            .await
            .expect_err("the act stops at the boundary");
        assert_eq!(stopped, RevocationError::Stopped(boundary));
        assert!(
            ProgressStore::new(store.path())
                .read(&victim.identity())
                .is_some(),
            "{boundary:?}: the record survives the stop"
        );
        drop(first);

        // A fresh process (fresh memory, no connection seen) over the same store.
        let second = process(&plane, run.trust.signer.clone(), store.path()).await;
        let outcomes = second.resume_all(&plane).await;
        assert_eq!(outcomes.len(), 1, "{boundary:?}: {outcomes:?}");
        assert!(outcomes[0].1.is_ok(), "{boundary:?}: {outcomes:?}");
        revoked_once(&run.revocations().await, &victim.public);
        assert_eq!(run.census_value(&module).await, None, "{boundary:?}");
        victim.expect_severed().await;
        let events = disconnects.settled_for(&victim.public).await;
        assert_eq!(events.len(), 1, "{boundary:?}: {events:?}");
        assert_eq!(events[0]["reason"], REVOKED_REASON, "{boundary:?}");
        victim.expect_refused(&run.server.url, &run.server).await;
        progress_is_empty(store.path()).await;

        // Replays are no-ops.
        let jwt = run.account_jwt().await;
        assert!(second.resume_all(&plane).await.is_empty());
        assert_eq!(
            second.revoke(&plane, victim.target()).await,
            Ok(Completed::default()),
            "{boundary:?}"
        );
        assert_eq!(run.account_jwt().await, jwt, "{boundary:?}");
        assert_eq!(
            disconnects.for_user(&victim.public).len(),
            1,
            "{boundary:?}"
        );
    }

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

/// The clock of a computer that also runs another system, before its time server answers.
const CLOCK_AHEAD_SECS: i64 = 2 * 3_600;

/// A sign-in for `pair` that ck-bus gives out while the clock is ahead, by a process that
/// keeps its records in `store`.
async fn sign_in_from_a_clock_ahead(run: &Run, store: &Path, name: &str, pair: &KeyPair) -> String {
    let credentials = credentials_over(run.trust.signer.clone());
    Store::new(store.to_path_buf()).keep_latest_issue(&credentials.latest_issue);
    let issued_at = unix_now() + CLOCK_AHEAD_SECS;
    credentials
        .sign_user(&UserJwtRequest {
            root_credential_id: &bus::box_root_id(),
            user_public: &pair.public_key(),
            issuer_account: Some(&run.account_public()),
            name,
            issued_at,
            expires_at: credentials.lifetime.expires_at(issued_at),
            grant: &grants::issued_grant(&run.names(), PARTICIPANT, &pair.public_key(), &[])
                .unwrap(),
        })
        .await
        .unwrap()
        .jwt
}

/// The clock is put right between the sign-in and its revocation. The server takes the
/// sign-in as valid, and compares its `iat` with the time in the revocation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_from_a_clock_that_was_ahead_is_refused_after_its_revocation() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let store = tempfile::tempdir().unwrap();
    let pair = KeyPair::new_user();
    let jwt = sign_in_from_a_clock_ahead(&run, store.path(), "victim", &pair).await;
    let victim = Victim::enter_with(&run, &plane, "victim", 3, pair, jwt).await;

    // Another process, as after a restart of the computer.
    let revoker = process(&plane, run.trust.signer.clone(), store.path()).await;
    revoker
        .revoke_module(&plane, "victim")
        .await
        .expect("the revocation completes")
        .expect("the census names the victim");

    victim.expect_severed().await;
    victim.expect_refused(&run.server.url, &run.server).await;

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

/// The same for what a starting ck-bus revokes: its own user of the process before it, and
/// a module's sign-in with permissions that this build no longer gives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_revokes_sign_ins_from_a_clock_that_was_ahead() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(true).await else {
        return;
    };
    let first = credential(&run.run).await;
    let plane = plane(&run).await;
    let store = bus::own_users_json(run.run.root.path());
    let store = store.parent().unwrap();

    let own = KeyPair::new_user();
    let own_jwt = sign_in_from_a_clock_ahead(&run, store, "ckbus-box", &own).await;
    let mut recorded = bus::read_json(&bus::own_users_json(run.run.root.path()));
    recorded["box"]
        .as_array_mut()
        .unwrap()
        .push(json!(own.public_key()));
    std::fs::write(
        bus::own_users_json(run.run.root.path()),
        serde_json::to_vec(&recorded).unwrap(),
    )
    .unwrap();

    let module = KeyPair::new_user();
    let module_jwt = sign_in_from_a_clock_ahead(&run, store, PARTICIPANT, &module).await;
    let row = CensusValue {
        credential_public: module.public_key(),
        user_jwt_id: bus::claims(&module_jwt)["jti"]
            .as_str()
            .unwrap()
            .to_string(),
        spawn_generation: first["spawn_generation"].as_u64().unwrap(),
        credential_epoch: first["credential_epoch"].as_u64().unwrap(),
        grant_digest: Some("the permissions of an earlier build".to_string()),
        identities: vec![],
        rooms: vec![],
    };
    plane
        .box_plane
        .census_put(
            &run.names().census_subject(PARTICIPANT).unwrap(),
            row.to_bytes(),
        )
        .await
        .unwrap();

    let sign_ins = [
        ("own user", own_jwt, own.seed().unwrap()),
        ("module", module_jwt, module.seed().unwrap()),
    ];
    for (name, jwt, seed) in &sign_ins {
        let connected = connect_once(&run.server.url, jwt, seed_signer(seed.clone())).await;
        assert!(connected.is_ok(), "control: the {name} is valid before");
    }
    bus::restart_ckbus(&run.run.connection_file).await;
    bus::wait_event(run.run.root.path(), "ckbus.bootstrap.ready", 2, BOOT_LIMIT).await;
    for (name, jwt, seed) in &sign_ins {
        match connect_once(&run.server.url, jwt, seed_signer(seed.clone())).await {
            Ok(_) => panic!("the {name} connected after its revocation"),
            Err(error) => {
                assert_eq!(
                    error.kind(),
                    ConnectErrorKind::AuthorizationViolation,
                    "{name}"
                )
            }
        }
    }

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

/// A census plane whose reads fail and whose every other call goes to `inner`.
struct UnreadableCensus(Arc<dyn BoxPlane>);

#[async_trait]
impl BoxPlane for UnreadableCensus {
    async fn ensure_census(&self, account: &AccountNames) -> Result<(), PlaneError> {
        self.0.ensure_census(account).await
    }
    async fn ensure_stream(&self, spec: &StreamSpec) -> Result<(), PlaneError> {
        self.0.ensure_stream(spec).await
    }
    async fn publish(&self, subject: &str, payload: Vec<u8>) -> Result<(), PlaneError> {
        self.0.publish(subject, payload).await
    }
    async fn census_put(&self, subject: &str, value: Vec<u8>) -> Result<(), PlaneError> {
        self.0.census_put(subject, value).await
    }
    async fn census_get(
        &self,
        _account: &AccountNames,
        key: &str,
    ) -> Result<Option<CensusRecord>, PlaneError> {
        Err(PlaneError::new(format!(
            "census get {key}: the harness made the census unreadable"
        )))
    }
    async fn census_delete(
        &self,
        account: &AccountNames,
        key: &str,
        revision: u64,
    ) -> Result<(), PlaneError> {
        self.0.census_delete(account, key, revision).await
    }
    async fn create_durable(&self, _durable: &DurableConsumer) -> Result<(), PlaneError> {
        Err(PlaneError::new("UnreadableCensus serves no durable create"))
    }
    async fn consumer_state(
        &self,
        _stream: &str,
        _durable: &str,
    ) -> Result<Option<bootstrap::plane::ConsumerState>, PlaneError> {
        Err(PlaneError::new("UnreadableCensus serves no consumer read"))
    }
    async fn delete_durable(&self, _stream: &str, _durable: &str) -> Result<bool, PlaneError> {
        Err(PlaneError::new("UnreadableCensus serves no durable delete"))
    }
    async fn purge_subject(&self, _stream: &str, _filter_subject: &str) -> Result<u64, PlaneError> {
        Err(PlaneError::new("UnreadableCensus serves no purge"))
    }
    async fn consumer_names(&self, _stream: &str) -> Result<Vec<String>, PlaneError> {
        Err(PlaneError::new(
            "UnreadableCensus serves no consumer listing",
        ))
    }
}

/// Enters a victim for `module`, stops its revocation at `boundary`, then damages its
/// record. Returns the victim and the damaged record's path.
async fn stop_and_damage(
    plane: &RevocationPlane,
    run: &Run,
    module: &str,
    store: &Path,
    boundary: Boundary,
) -> (Victim, PathBuf) {
    let revoker = process(plane, run.trust.signer.clone(), store).await;
    let victim = Victim::enter(run, plane, module, 2).await;
    victim.tracked_by(&revoker).await;
    *revoker.stop_at.lock().unwrap() = Some(boundary);
    revoker
        .revoke_module(plane, &victim.module)
        .await
        .expect_err("the act stops at the boundary");
    let path = ProgressStore::new(store).path(&victim.identity());
    std::fs::write(&path, b"{\"highest_completed_step\": 1").unwrap();
    (victim, path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revocation_prunes_expired_user_cutoffs_but_keeps_live_cutoffs() {
    let _gate = harness::acceptance_gate().await;
    // Skip where nats-server is not installed (the Windows CI runner has
    // none), as every other row here does.
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let expired = KeyPair::new_user().public_key();
    let recent = KeyPair::new_user().public_key();
    let current = bootstrap::account_jwt::decode_claims(&run.account_jwt().await).unwrap();
    let now = unix_now();
    let claims = bootstrap::account_jwt::AccountClaims {
        account_public: plane.account_public.clone(),
        name: current["name"].as_str().unwrap().into(),
        signing_keys: current["nats"]["signing_keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().into())
            .collect(),
        revocations: [(expired.clone(), now - 901), (recent.clone(), now)].into(),
        issued_at: now.max(current["iat"].as_i64().unwrap() + 1),
        handoff: Some(bootstrap::account_jwt::HandoffService::Export {
            box_name: plane.names.account().to_owned(),
        }),
    };
    let signer = InProcessSigner(run.trust.signer.clone());
    let jwt = bootstrap::account_jwt::sign_account_jwt(
        &signer,
        &Default::default(),
        &bus::signer_root_id(),
        &claims,
    )
    .await
    .unwrap();
    bootstrap::plane::apply_account_jwt(plane.system.as_ref(), &plane.account_public, &jwt)
        .await
        .unwrap();
    let store = tempfile::tempdir().unwrap();
    let victim = Victim::enter(&run, &plane, "pruneprobe", 2).await;
    let revoker = process(&plane, run.trust.signer.clone(), store.path()).await;
    revoker.revoke_module(&plane, &victim.module).await.unwrap();
    let revoked = run.revocations().await;
    assert!(
        !revoked.contains_key(&expired),
        "expired JWT cutoffs must not accumulate"
    );
    assert!(revoked.contains_key(&recent));
    revoked_once(&revoked, &victim.public);
    run.server.stop().await;
    run.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn census_replacement_records_predecessor_before_the_crash_boundary() {
    struct Live;
    #[async_trait]
    impl issuance::LiveGenerations for Live {
        async fn live_generation(&self, _: &str) -> Result<Option<u64>, String> {
            Ok(Some(2))
        }
    }
    struct Source(issuance::Plane);
    impl issuance::PlaneSource for Source {
        fn current(&self) -> Option<issuance::Plane> {
            Some(self.0.clone())
        }
    }
    let _gate = harness::acceptance_gate().await;
    // Skip where nats-server is not installed (the Windows CI runner has
    // none), as every other row here does.
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let store = tempfile::tempdir().unwrap();
    let victim = Victim::enter(&run, &plane, "replacecrash", 2).await;
    let revoker = process(&plane, run.trust.signer.clone(), store.path()).await;
    let (_, ready) = tokio::sync::watch::channel(None);
    let area = Arc::new(revocation::handler::Area::new(revoker.clone(), ready));
    let issuing = issuance::Issuance::new(
        Arc::new(Credentials::new(Arc::new(InProcessSigner(
            run.trust.signer.clone(),
        )))),
        store.path(),
        Arc::new(Live),
        Arc::new(Source(issuance::Plane {
            names: plane.names.clone(),
            account_public: plane.account_public.clone(),
            server_url: run.server.url.clone(),
            box_plane: plane.box_plane.clone(),
        })),
    );
    issuing.set_replacement_guard(area);
    *issuing.crash_after.lock().unwrap() = Some(issuance::StopAfter::Census);
    assert_eq!(
        issuing.issue(&victim.module).await.unwrap_err().code,
        "test_crash"
    );
    let successor = run.census_value(&victim.module).await.unwrap();
    assert_ne!(successor.credential_public, victim.public);
    let Some(progress::Entry::Present(record)) = revoker.progress().read(&victim.identity()) else {
        panic!("predecessor disappeared at the census-write crash boundary");
    };
    assert_eq!(record.user_public, victim.public);
    // A new revoker stands in for a restarted ck-bus: the crashed process's in-memory
    // state (its record of issued credentials and the revoker that began the
    // revocation) is gone, and only the durable progress record remains. Recovery
    // resumes the recorded predecessor revocation from that record, and the census
    // entry, which already names the successor, is left unchanged.
    let recovering = process(&plane, run.trust.signer.clone(), store.path()).await;
    let outcomes = recovering.resume_all(&plane).await;
    assert!(outcomes[0].1.is_ok(), "{outcomes:?}");
    revoked_once(&run.revocations().await, &victim.public);
    assert_eq!(run.census_value(&victim.module).await.unwrap(), successor);
    victim.expect_severed().await;
    run.server.stop().await;
    run.run.shutdown().await;
}

/// A TCP relay that loses exactly one census metadata request by closing its socket.
/// Unlike a sleeping broker or an unreadable entry, the broker remains healthy and the
/// client's next connection can answer the same read immediately.
async fn lose_one_census_request(
    backend: String,
) -> (
    String,
    Arc<std::sync::atomic::AtomicBool>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_request = armed.clone();
    let task = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let backend = backend.clone();
            let drop_request = drop_request.clone();
            tokio::spawn(async move {
                let server = tokio::net::TcpStream::connect(backend.trim_start_matches("nats://"))
                    .await
                    .unwrap();
                eprintln!("census relay: connected to the healthy broker");
                let (client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let uplink = async {
                    let mut client_read = BufReader::new(client_read);
                    loop {
                        let mut header = String::new();
                        if client_read.read_line(&mut header).await? == 0 {
                            return Ok::<_, std::io::Error>(());
                        }
                        if header.starts_with("PUB $JS.API.STREAM.INFO.")
                            && drop_request.swap(false, std::sync::atomic::Ordering::SeqCst)
                        {
                            eprintln!("census relay: lost {header:?}; closing the box connection");
                            return Ok(());
                        }
                        server_write.write_all(header.as_bytes()).await?;
                        if header.starts_with("PUB ") || header.starts_with("HPUB ") {
                            let length: usize =
                                header.split_whitespace().last().unwrap().parse().unwrap();
                            let mut payload = vec![0; length + 2];
                            client_read.read_exact(&mut payload).await?;
                            server_write.write_all(&payload).await?;
                        }
                    }
                };
                tokio::select! {
                    _ = uplink => {}
                    _ = tokio::io::copy(&mut server_read, &mut client_write) => {}
                }
            });
        }
    });
    (url, armed, task)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_census_read_lost_at_box_reconnect_is_replayed_within_its_original_budget() {
    let _gate = harness::acceptance_gate().await;
    // Skip where nats-server is not installed (the Windows CI runner has
    // none), as every other row here does.
    let Some(mut run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let (url, armed, relay) = lose_one_census_request(run.server.url.clone()).await;
    run.server.url = url;
    let plane = plane(&run).await;
    let module = "readreconnect";
    let key = AccountNames::census_key(module).unwrap();
    let value = CensusValue {
        credential_public: KeyPair::new_user().public_key(),
        user_jwt_id: "predecessor".into(),
        spawn_generation: 2,
        credential_epoch: 0,
        grant_digest: None,
        identities: vec![],
        rooms: vec![],
    };
    plane
        .box_plane
        .census_put(&plane.names.census_subject(&key).unwrap(), value.to_bytes())
        .await
        .unwrap();
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let began = Instant::now();
    let read = plane.box_plane.census_get(&plane.names, &key).await;
    eprintln!(
        "census read after {:?}, box state {:?}: {:?}",
        began.elapsed(),
        plane
            .box_plane
            .sentinel_link()
            .unwrap()
            .client
            .connection_state(),
        read.as_ref()
            .map(|record| record.as_ref().map(|record| record.revision))
    );
    let record = read
        .expect("a healthy census is readable after the box connection reconnects")
        .expect("reconnect must not be interpreted as an absent entry");
    assert!(
        !armed.load(std::sync::atomic::Ordering::SeqCst),
        "the relay must actually lose the request"
    );
    assert_eq!(CensusValue::parse(&record.value).unwrap(), value);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "replay stays inside the existing broker request budget"
    );
    // A real read failure still refuses: recovery must not fabricate an absent entry.
    async_nats::jetstream::new(
        bus::box_client(&run.trust, &run.server, &plane.account_public).await,
    )
    .delete_stream(&plane.names.buckets().census_stream)
    .await
    .unwrap();
    assert!(plane
        .box_plane
        .census_get(&plane.names, &key)
        .await
        .is_err());
    relay.abort();
    run.server.stop().await;
    run.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn census_replacement_refuses_predecessors_when_the_read_fails() {
    struct Live;
    #[async_trait]
    impl issuance::LiveGenerations for Live {
        async fn live_generation(&self, _: &str) -> Result<Option<u64>, String> {
            Ok(Some(2))
        }
    }
    struct Source(issuance::Plane);
    impl issuance::PlaneSource for Source {
        fn current(&self) -> Option<issuance::Plane> {
            Some(self.0.clone())
        }
    }
    let _gate = harness::acceptance_gate().await;
    // Skip where nats-server is not installed (the Windows CI runner has
    // none), as every other row here does.
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    {
        let store = tempfile::tempdir().unwrap();
        let module = "unreadablepredecessor";
        let key = AccountNames::census_key(module).unwrap();
        let bytes = b"not a census value".to_vec();
        plane
            .box_plane
            .census_put(&plane.names.census_subject(&key).unwrap(), bytes.clone())
            .await
            .unwrap();
        let credentials = credentials_over(run.trust.signer.clone());
        let revoker = Arc::new(Revoker::new(
            credentials.clone(),
            store.path(),
            Arc::new(Connections::default()),
        ));
        let (_, ready) = tokio::sync::watch::channel(None);
        let area = Arc::new(revocation::handler::Area::new(revoker, ready));
        let issuing = issuance::Issuance::new(
            credentials.clone(),
            store.path(),
            Arc::new(Live),
            Arc::new(Source(issuance::Plane {
                names: plane.names.clone(),
                account_public: plane.account_public.clone(),
                server_url: run.server.url.clone(),
                box_plane: Arc::new(UnreadableCensus(plane.box_plane.clone())),
            })),
        );
        issuing.set_replacement_guard(area);
        let refusal = issuing
            .issue(module)
            .await
            .expect_err("an unreadable predecessor must never be overwritten");
        assert_eq!(refusal.code, issuance::code::CENSUS_UNAVAILABLE);
        assert!(issuing.current(module).is_none());
        assert_eq!(
            plane
                .box_plane
                .census_get(&plane.names, &key)
                .await
                .unwrap()
                .unwrap()
                .value,
            bytes
        );
    }
    run.server.stop().await;
    run.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_supersede_progress_never_infers_revocation_from_a_replaced_census() {
    let _gate = harness::acceptance_gate().await;
    // Skip where nats-server is not installed (the Windows CI runner has
    // none), as every other row here does.
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    for (module, replacement) in [("damagedsupersede", true), ("damagedcensus", false)] {
        let store = tempfile::tempdir().unwrap();
        let (victim, path) =
            stop_and_damage(&plane, &run, module, store.path(), Boundary::ZeroRecorded).await;
        let key = AccountNames::census_key(module).unwrap();
        let bytes = if replacement {
            CensusValue {
                credential_public: KeyPair::new_user().public_key(),
                user_jwt_id: "successor".into(),
                spawn_generation: victim.identity().spawn_generation,
                credential_epoch: victim.identity().credential_epoch + 1,
                grant_digest: None,
                identities: vec![],
                rooms: vec![],
            }
            .to_bytes()
        } else {
            b"not JSON".to_vec()
        };
        plane
            .box_plane
            .census_put(&plane.names.census_subject(&key).unwrap(), bytes)
            .await
            .unwrap();
        let damaged = std::fs::read(&path).unwrap();
        let recovering = process(&plane, run.trust.signer.clone(), store.path()).await;
        let outcomes = recovering.resume_all(&plane).await;
        assert!(
            matches!(outcomes[0].1, Err(RevocationError::Deferred { .. })),
            "{outcomes:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        assert!(!run.revocations().await.contains_key(&victim.public));
        victim.expect_still_connected().await;
    }
    run.server.stop().await;
    run.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_record_is_recovered_from_the_census_or_deferred() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(false).await else {
        return;
    };
    // This arm's census entries name modules with no live process; the supervised
    // ck-bus would revoke them by reconciliation before this arm's own revoker could.
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let disconnects = Disconnects::watch(&run).await;

    // (ii) Damaged after step (1), census entry present: re-derived and replayed.
    let store = tempfile::tempdir().unwrap();
    let (victim, _) = stop_and_damage(
        &plane,
        &run,
        "damagedone",
        store.path(),
        Boundary::Step1Recorded,
    )
    .await;
    let jwt = run.account_jwt().await;
    let recovering = process(&plane, run.trust.signer.clone(), store.path()).await;
    let outcomes = recovering.resume_all(&plane).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let completed = outcomes[0].1.clone().expect("recovery replays the steps");
    assert!(!completed.pushed, "step (1) had committed: {completed:?}");
    assert!(completed.census_deleted, "{completed:?}");
    assert_eq!(run.account_jwt().await, jwt);
    revoked_once(&run.revocations().await, &victim.public);
    assert_eq!(run.census_value(&victim.module).await, None);
    victim.expect_severed().await;
    assert_eq!(disconnects.settled_for(&victim.public).await.len(), 1);
    progress_is_empty(store.path()).await;

    // (iii) Damaged after step (2), the census delete: the record's inputs (the user
    // key, JWT id, generation and epoch) are unreadable and the census entry they were
    // derived from is gone. An absent entry says nothing about which key it held, nor
    // whether the revocation finished, so recovery defers and keeps the record.
    let store = tempfile::tempdir().unwrap();
    let (victim, _) = stop_and_damage(
        &plane,
        &run,
        "damagedtwo",
        store.path(),
        Boundary::Step2Recorded,
    )
    .await;
    let jwt = run.account_jwt().await;
    let recovering = process(&plane, run.trust.signer.clone(), store.path()).await;
    let outcomes = recovering.resume_all(&plane).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert!(matches!(
        outcomes[0].1,
        Err(RevocationError::Deferred { .. })
    ));
    assert_eq!(run.account_jwt().await, jwt, "nothing was pushed");
    revoked_once(&run.revocations().await, &victim.public);
    assert!(ProgressStore::new(store.path())
        .path(&victim.identity())
        .exists());

    // (iv) Damaged with the census read failing: deferred, the file left as it is.
    let store = tempfile::tempdir().unwrap();
    let (victim, path) = stop_and_damage(
        &plane,
        &run,
        "damagedthree",
        store.path(),
        Boundary::Step1Recorded,
    )
    .await;
    let damaged = std::fs::read(&path).unwrap();
    let unreadable = RevocationPlane {
        box_plane: Arc::new(UnreadableCensus(plane.box_plane.clone())),
        ..plane.clone()
    };
    let recovering = process(&unreadable, run.trust.signer.clone(), store.path()).await;
    let outcomes = recovering.resume_all(&unreadable).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let Err(RevocationError::Deferred { cause: why, .. }) = &outcomes[0].1 else {
        panic!("recovery must defer: {outcomes:?}");
    };
    assert_eq!(*why, cause::CENSUS_READ_FAILED);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        damaged,
        "the file is untouched"
    );
    // Once the census reads again, the same record recovers.
    let outcomes = recovering.resume_all(&plane).await;
    assert!(outcomes[0].1.is_ok(), "{outcomes:?}");
    assert_eq!(run.census_value(&victim.module).await, None);
    progress_is_empty(store.path()).await;

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connection_watch_drops_old_targets_on_system_server_change() {
    let _gate = harness::acceptance_gate().await;
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let mut plane = plane(&run).await;
    let next_dir = tempfile::tempdir().unwrap();
    let next = BusServer::start(&run.bin, next_dir.path(), &run.trust, LOOPBACK).await;
    let next_system = NatsSystem::from_client(bus::system_client(&run.trust, &next).await);
    let account_jwt = run.account_jwt().await;
    bootstrap::plane::apply_account_jwt(&next_system, &plane.account_public, &account_jwt)
        .await
        .unwrap();

    let user = KeyPair::new_user();
    let jwt = run.trust.user_jwt(
        &bus::system_root_id(),
        &run.trust.system_account,
        &user,
        unix_now() - 60,
    );
    let user = Arc::new(user);
    let system = async_nats::ConnectOptions::with_jwt(jwt, move |nonce| {
        let user = user.clone();
        async move { user.sign(&nonce).map_err(async_nats::AuthError::new) }
    })
    .retain_servers_order()
    .connect(vec![run.server.url.clone(), next.url.clone()])
    .await
    .unwrap();
    let old_id = system.server_info().server_id;
    assert_ne!(Some(old_id.clone()), next_system.server_id());
    plane.system = Arc::new(NatsSystem::from_client(system.clone()));
    let store = tempfile::tempdir().unwrap();
    let revoker = process(&plane, run.trust.signer.clone(), store.path()).await;
    let victim = Victim::enter(&run, &plane, "watchfailover", 1).await;
    victim.tracked_by(&revoker).await;
    assert_eq!(
        revoker
            .connections()
            .targets(&victim.public)
            .iter()
            .next()
            .unwrap()
            .server_id,
        old_id
    );

    run.server.stop().await;
    tokio::time::timeout(RECONNECT_BOUND, async {
        while plane.system.server_id() != next_system.server_id() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        system.flush().await.unwrap();
    })
    .await
    .expect("the same system client must reconnect to the second server");
    tokio::time::timeout(Duration::from_secs(3), async {
        while !revoker.connections().targets(&victim.public).is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the old server's target must disappear without a new connect event");

    let (client, _) = connect_once(&next.url, &victim.jwt, seed_signer(victim.seed.clone()))
        .await
        .unwrap();
    victim.tracked_by(&revoker).await;
    let info = client.server_info();
    assert_eq!(
        revoker.connections().targets(&victim.public),
        BTreeSet::from([KickTarget {
            server_id: info.server_id,
            client_id: info.client_id,
        }])
    );
    next.stop().await;
    run.run.shutdown().await;
    passed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_server_kick_targets_complete_and_live_targets_are_kicked() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(false).await else {
        return;
    };
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;
    let store = tempfile::tempdir().unwrap();
    let progress = ProgressStore::new(store.path());
    let first = process(&plane, run.trust.signer.clone(), store.path()).await;
    let victim = Victim::enter(&run, &plane, "staleserver", 1).await;
    victim.tracked_by(&first).await;
    *first.stop_at.lock().unwrap() = Some(Boundary::Step2Recorded);
    assert_eq!(
        first.revoke_module(&plane, &victim.module).await,
        Err(RevocationError::Stopped(Boundary::Step2Recorded))
    );
    let Some(progress::Entry::Present(mut record)) = progress.read(&victim.identity()) else {
        panic!("the kick step's inputs must survive the stop");
    };
    assert_eq!(record.highest_completed_step, 2);
    assert_eq!(record.kick.len(), 1);
    assert_eq!(
        plane.system.server_id(),
        Some(victim.client.server_info().server_id)
    );
    // Model a persisted connection from a previous server instance. There is no
    // responder for this address, but step (1) has already revoked the credential.
    record.kick = record
        .kick
        .into_iter()
        .map(|target| KickTarget {
            server_id: "NRETIREDINSTANCE".to_string(),
            ..target
        })
        .collect();
    progress.write(&record).unwrap();
    drop(first);
    let jwt = run.account_jwt().await;
    let resuming = process(&plane, run.trust.signer.clone(), store.path()).await;
    let outcomes = resuming.resume_all(&plane).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    assert_eq!(
        outcomes[0].1,
        Ok(Completed::default()),
        "a target on an old server must not defer: {outcomes:?}"
    );
    progress_is_empty(store.path()).await;
    assert!(resuming.resume_all(&plane).await.is_empty());
    assert_eq!(run.account_jwt().await, jwt, "no claims update is replayed");
    victim.expect_refused(&run.server.url, &run.server).await;

    // Start directly at step (3) for a live connection so a claims update cannot
    // hide a skipped kick by closing the socket first.
    let live = Victim::enter(&run, &plane, "livekick", 1).await;
    live.tracked_by(&resuming).await;
    let info = live.client.server_info();
    progress
        .write(&Record {
            identity: live.identity(),
            highest_completed_step: 2,
            user_public: live.public.clone(),
            user_jwt_id: live.jti.clone(),
            kick: BTreeSet::from([KickTarget {
                server_id: info.server_id,
                client_id: info.client_id,
            }]),
        })
        .unwrap();
    let outcomes = resuming.resume_all(&plane).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let completed = outcomes[0].1.clone().expect("the live kick completes");
    assert_eq!(completed.kicked, 1, "{completed:?}");
    live.expect_severed().await;
    progress_is_empty(store.path()).await;

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

/// Forwards real system requests without exposing the connected server's identity.
struct UnknownServer(Arc<dyn SystemPlane>);

#[async_trait]
impl SystemPlane for UnknownServer {
    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError> {
        self.0.list_accounts().await
    }
    async fn lookup(&self, account_public: &str) -> Result<Option<String>, PlaneError> {
        self.0.lookup(account_public).await
    }
    async fn update(&self, jwt: &str) -> Result<(), PlaneError> {
        self.0.update(jwt).await
    }
    async fn kick(&self, server_id: &str, client_id: u64) -> Result<(), PlaneError> {
        self.0.kick(server_id, client_id).await
    }
    async fn watch_connections(
        &self,
        account_public: &str,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError> {
        self.0.watch_connections(account_public).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refusals_defer_their_step_and_a_kick_alone_revokes_nothing() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(false).await else {
        return;
    };
    // This arm's census entries name modules with no live process; the supervised
    // ck-bus would revoke them by reconciliation before this arm's own revoker could.
    retire_supervised_ckbus(&run).await;
    let plane = plane(&run).await;

    // A refused operator-key signature: step (1) fails, nothing is pushed, and the
    // census entry is left as it is.
    let store = tempfile::tempdir().unwrap();
    let victim = Victim::enter(&run, &plane, "refusedsigner", 4).await;
    let jwt = run.account_jwt().await;
    let refusing = process(
        &plane,
        run.trust.signer.without(&bus::signer_root_id()),
        store.path(),
    )
    .await;
    let refused = refusing
        .revoke_module(&plane, &victim.module)
        .await
        .expect_err("a refused signature fails step (1)");
    let RevocationError::Deferred {
        completed_step,
        cause: why,
        ..
    } = &refused
    else {
        panic!("expected a deferral, got {refused:?}");
    };
    assert_eq!(
        (*completed_step, *why),
        (0, cause::OPERATOR_SIGNATURE_REFUSED)
    );
    assert_eq!(run.account_jwt().await, jwt, "nothing was pushed");
    assert_eq!(
        run.census_value(&victim.module)
            .await
            .unwrap()
            .credential_public,
        victim.public,
        "the census entry is untouched"
    );
    victim.expect_still_connected().await;

    // A bus-module user generated without census read: step (1) cannot read its input
    // and fails outright, writing nothing.
    let without_read = plane_with(&run, |names, user| {
        let census_stream = names.buckets().census_stream.clone();
        let entries = grants::bus_module_grant(names, user)
            .unwrap()
            .allow_entries()
            .into_iter()
            .filter(|entry| {
                let read_only_census = [
                    format!("$JS.API.DIRECT.GET.{census_stream}"),
                    format!("$JS.API.STREAM.MSG.GET.{census_stream}"),
                    format!("$JS.API.STREAM.INFO.{census_stream}"),
                    format!("$JS.API.CONSUMER.CREATE.{census_stream}"),
                    format!("$JS.API.CONSUMER.DURABLE.CREATE.{census_stream}"),
                    format!("$JS.API.CONSUMER.DELETE.{census_stream}"),
                ];
                let reads = entry.operation == Operation::Subscribe
                    && entry.subject.starts_with("$KV.")
                    || read_only_census
                        .iter()
                        .any(|prefix| entry.subject.starts_with(prefix.as_str()));
                !reads
            })
            .collect();
        grants::Grant::from_entries(grants::GrantRole::BusModule, names, entries)
            .expect("the grant without census read is a valid grant")
    })
    .await;
    let store = tempfile::tempdir().unwrap();
    let blind = process(&without_read, run.trust.signer.clone(), store.path()).await;
    let refused = blind
        .revoke_module(&without_read, &victim.module)
        .await
        .expect_err("no census read, no revocation");
    assert!(
        matches!(refused, RevocationError::CensusUnreadable(_)),
        "{refused:?}"
    );
    assert_eq!(run.account_jwt().await, jwt, "nothing was pushed");
    progress_is_empty(store.path()).await;
    victim.expect_still_connected().await;

    // A kick without the claims update closes one socket and revokes nothing: the
    // same JWT reconnects.
    let kicked = bus::box_client(&run.trust, &run.server, &run.account_public()).await;
    kicked.flush().await.unwrap();
    let info = kicked.server_info();
    plane
        .system
        .kick(&info.server_id, info.client_id)
        .await
        .expect("the kick is answered");
    let deadline = Instant::now() + RECONNECT_BOUND;
    loop {
        let reconnected = kicked.server_info().client_id != info.client_id
            && kicked.connection_state() == async_nats::connection::State::Connected;
        if reconnected {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the kicked client never reconnected"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    kicked.flush().await.expect("the kicked client works again");
    assert_eq!(run.account_jwt().await, jwt, "a kick pushes nothing");

    // A kick refused for any reason but the server's "no such client" answer fails
    // step (3): the record stays at step (2) for the next pass. Without the current
    // server ID, a missing responder alone cannot prove the target is gone.
    let store = tempfile::tempdir().unwrap();
    let progress = ProgressStore::new(store.path());
    let stuck = Record {
        identity: Identity {
            module_id: "kickrefused".to_string(),
            spawn_generation: 1,
            credential_epoch: 0,
        },
        highest_completed_step: 2,
        user_public: KeyPair::new_user().public_key(),
        user_jwt_id: "JTI".to_string(),
        kick: BTreeSet::from([KickTarget {
            server_id: "NNOSUCHSERVER".to_string(),
            client_id: 1,
        }]),
    };
    progress.write(&stuck).unwrap();
    let unknown_server = RevocationPlane {
        system: Arc::new(UnknownServer(plane.system.clone())),
        ..plane.clone()
    };
    assert_eq!(unknown_server.system.server_id(), None);
    let resuming = process(&unknown_server, run.trust.signer.clone(), store.path()).await;
    let outcomes = resuming.resume_all(&unknown_server).await;
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let Err(RevocationError::Deferred {
        completed_step,
        cause: why,
        ..
    }) = &outcomes[0].1
    else {
        panic!("a refused kick must defer: {outcomes:?}");
    };
    assert_eq!((*completed_step, *why), (2, cause::KICK_FAILED));
    assert_eq!(
        progress.read(&stuck.identity),
        Some(progress::Entry::Present(stuck.clone())),
        "the record stays at step (2)"
    );

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

async fn credential(run: &SignerRun) -> Value {
    rows::relay(
        &run.connection_file,
        true,
        issuance::CREDENTIAL_OP,
        json!({}),
    )
    .await
    .expect("ckbus.credential answers")
}

/// Connects as the participant's credential in `answer`, the nonce signed by ck-bus
/// through the participant's own `ckbus.nonce_sign`.
async fn connect_participant(
    run: &Run,
    answer: &Value,
) -> Result<(async_nats::Client, Arc<Mutex<Vec<String>>>), async_nats::ConnectError> {
    let connection_file = run.run.connection_file.clone();
    let credential_public = answer["credential_public"].as_str().unwrap().to_string();
    connect_once(
        &run.server.url,
        answer["jwt"].as_str().unwrap(),
        move |nonce: Vec<u8>| {
            let connection_file = connection_file.clone();
            let credential_public = credential_public.clone();
            Box::pin(async move {
                let reply = rows::relay(
                    &connection_file,
                    true,
                    issuance::NONCE_SIGN_OP,
                    json!({"nonce_b64": STANDARD.encode(&nonce), "credential_public": credential_public}),
                )
                .await
                .map_err(|(code, message)| format!("{code}: {message}"))?;
                STANDARD
                    .decode(reply["signature_b64"].as_str().unwrap_or_default())
                    .map_err(|error| error.to_string())
            })
        },
    )
    .await
}

/// The `ckbus.revocation.completed` line for `user`, waiting for it.
async fn completed_for(run: &Run, user: &str) -> Value {
    let deadline = Instant::now() + BOOT_LIMIT;
    loop {
        if let Some(line) = bus::events(run.run.root.path(), "ckbus.revocation.completed")
            .into_iter()
            .find(|line| line["user_public"] == user)
        {
            return line;
        }
        assert!(
            Instant::now() < deadline,
            "no completed revocation for {user}; deferrals: {:?}",
            bus::events(run.run.root.path(), "ckbus.revocation.deferred")
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_severed(client: &async_nats::Client) {
    let deadline = Instant::now() + RECONNECT_BOUND;
    while client.connection_state() == async_nats::connection::State::Connected {
        assert!(
            Instant::now() < deadline,
            "the revoked user stayed connected"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_ckbus_restarts_and_revokes_the_superseded_user_it_finds_in_the_census() {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let Some(run) = start(true).await else {
        return;
    };
    let root = run.run.root.path().to_path_buf();
    bus::wait_event(&root, "ckbus.revocation.watching", 1, BOOT_LIMIT).await;
    let disconnects = Disconnects::watch(&run).await;
    let first = credential(&run.run).await;
    let first_key = first["credential_public"].as_str().unwrap().to_string();
    let (first_client, _) = connect_participant(&run, &first)
        .await
        .expect("the participant connects through ckbus.nonce_sign");
    first_client.flush().await.unwrap();

    // A real kill of the supervised process; the supervisor starts a new one.
    let pid = run.run.supervised_pid("ckbus").await;
    let killed = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill runs");
    assert!(killed.success());
    bus::wait_event(&root, "ckbus.bootstrap.ready", 2, BOOT_LIMIT).await;
    bus::wait_event(&root, "ckbus.revocation.watching", 2, BOOT_LIMIT).await;
    assert_ne!(run.run.supervised_pid("ckbus").await, pid);

    // The established connection survives, and the restarted process revokes nothing
    // by itself: it cannot sign for the user, but revoking would disconnect it.
    first_client
        .flush()
        .await
        .expect("an established connection survives the kill");
    assert!(!run.revocations().await.contains_key(&first_key));

    // Control: ck-bus merely no longer holding the key fails the next connect inside
    // ckbus.nonce_sign, and the server never sees a credential for it.
    let refusals_before = run
        .server
        .log_text()
        .matches("Authorization Violation")
        .count();
    let (code, _) = rows::relay(
        &run.run.connection_file,
        true,
        issuance::NONCE_SIGN_OP,
        json!({"nonce_b64": STANDARD.encode(b"nonce"), "credential_public": first_key}),
    )
    .await
    .expect_err("ck-bus holds no key for the first credential");
    assert_eq!(code, issuance::code::CREDENTIAL_SUPERSEDED);
    let local = connect_participant(&run, &first)
        .await
        .expect_err("a key ck-bus no longer holds cannot connect");
    // The client's own signing callback failed (its nonce_sign got the refusal above);
    // a server refusal would be an authorization violation instead.
    assert_eq!(local.kind(), ConnectErrorKind::Authentication, "{local:?}");
    assert_eq!(
        run.server
            .log_text()
            .matches("Authorization Violation")
            .count(),
        refusals_before,
        "the refusal happened in ck-bus, not at the server"
    );

    // The refetch revokes the user the census named, found by the restarted process.
    let second = credential(&run.run).await;
    let second_key = second["credential_public"].as_str().unwrap().to_string();
    assert_ne!(second_key, first_key);
    let revoked = completed_for(&run, &first_key).await;
    assert_eq!(revoked["pushed"], true);
    // The superseded entry had been overwritten by the refetch: nothing to delete.
    assert_eq!(revoked["census_deleted"], false);
    // It connected before this process watched, so nothing was known to kick; the
    // revocation list alone closes its live connection.
    assert_eq!(revoked["kick_targets"], 0);
    assert_eq!(revoked["kicked"], 0);
    revoked_once(&run.revocations().await, &first_key);
    wait_severed(&first_client).await;
    let events = disconnects.settled_for(&first_key).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["reason"], REVOKED_REASON);
    assert_eq!(
        run.census_value(PARTICIPANT)
            .await
            .unwrap()
            .credential_public,
        second_key
    );

    // A user whose connection the restarted process did see is recorded with its kick
    // target when a later refetch supersedes it.
    let (second_client, _) = connect_participant(&run, &second)
        .await
        .expect("the refetched credential connects");
    second_client.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let third = credential(&run.run).await;
    let revoked = completed_for(&run, &second_key).await;
    assert_eq!(revoked["kick_targets"], 1);
    revoked_once(&run.revocations().await, &second_key);
    wait_severed(&second_client).await;
    assert_eq!(disconnects.settled_for(&second_key).await.len(), 1);
    let (third_client, _) = connect_participant(&run, &third)
        .await
        .expect("the current credential connects");
    third_client
        .flush()
        .await
        .expect("the current credential works");

    passed();
    run.server.stop().await;
    run.run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_revokes_a_changed_grant_before_readiness_and_reissues_the_new_grant() {
    restart_with_previous_grant("changed").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_revokes_a_legacy_grant_without_a_digest() {
    restart_with_previous_grant("legacy").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_revokes_a_readable_key_and_skips_a_damaged_census_row() {
    restart_with_previous_grant("damaged").await;
}

async fn restart_with_previous_grant(mode: &str) {
    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    // Without a nats-server, `start` reports the row skipped (as every other
    // row here does); CI runners without one, such as Windows, skip it.
    let Some(run) = start(true).await else {
        return;
    };
    let first = credential(&run.run).await;
    let names = run.names();
    let pair = KeyPair::new_user();
    let public = pair.public_key();
    let grant_b = grants::issued_grant(&names, PARTICIPANT, &public, &[]).unwrap();
    let added_permission = grant_b.publish_allow().iter().next().unwrap().clone();
    let legacy = mode == "legacy";
    // Model an earlier build by signing its smaller permission set, rather than
    // merely falsifying the digest of an otherwise current credential.
    let grant_a = grants::Grant::from_entries(
        grant_b.role(),
        &names,
        grant_b
            .allow_entries()
            .into_iter()
            .filter(|entry| {
                legacy || entry.operation != Operation::Publish || entry.subject != added_permission
            })
            .collect(),
    )
    .unwrap();
    let credentials = credentials_over(run.trust.signer.clone());
    let signed = sign_user_jwt(
        credentials.vault.as_ref(),
        &credentials.key_ids,
        &UserJwtRequest {
            root_credential_id: &bus::box_root_id(),
            user_public: &public,
            issuer_account: Some(&run.account_public()),
            name: PARTICIPANT,
            issued_at: unix_now() - 60,
            expires_at: unix_now() + 600,
            grant: &grant_a,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        bus::claims(&signed.jwt)["nats"]["pub"],
        grant_a.jwt_permissions()["pub"]
    );
    if !legacy {
        assert!(!grant_a.publish_allow().contains(&added_permission));
        assert_ne!(grant_a.permission_digest(), grant_b.permission_digest());
    }
    let plane = plane(&run).await;
    let old = CensusValue {
        credential_public: public.clone(),
        user_jwt_id: signed.jti,
        spawn_generation: first["spawn_generation"].as_u64().unwrap(),
        credential_epoch: first["credential_epoch"].as_u64().unwrap(),
        grant_digest: (!legacy).then(|| grant_a.permission_digest()),
        identities: vec![],
        rooms: vec![],
    };
    let old = if mode == "damaged" {
        plane
            .box_plane
            .census_put(
                &names.census_subject("unreadablerow").unwrap(),
                b"not JSON".to_vec(),
            )
            .await
            .unwrap();
        json!({"credential_public": public, "schema_versions": {"census": 2}})
            .to_string()
            .into_bytes()
    } else {
        old.to_bytes()
    };
    plane
        .box_plane
        .census_put(&names.census_subject(PARTICIPANT).unwrap(), old)
        .await
        .unwrap();
    let (client, _) = connect_once(
        &run.server.url,
        &signed.jwt,
        seed_signer(pair.seed().unwrap()),
    )
    .await
    .unwrap();
    client.flush().await.unwrap();
    let disconnects = Disconnects::watch(&run).await;
    bus::restart_ckbus(&run.run.connection_file).await;
    bus::wait_event(run.run.root.path(), "ckbus.bootstrap.ready", 2, BOOT_LIMIT).await;
    assert!(
        run.revocations().await.contains_key(&public),
        "changed grant was not revoked at boot"
    );
    wait_severed(&client).await;
    let events = disconnects.settled_for(&public).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["reason"], REVOKED_REASON);
    let changed = bus::events(run.run.root.path(), "ckbus.bootstrap.module_revoked");
    assert_eq!(changed.len(), 1);
    let mut changed = changed[0].clone();
    assert!(changed["at_ms"].is_u64());
    changed.as_object_mut().unwrap().remove("at_ms");
    let cause = if mode == "damaged" {
        "census_damaged"
    } else {
        "grant_changed"
    };
    assert_eq!(
        changed,
        json!({"event": "ckbus.bootstrap.module_revoked", "module_id": PARTICIPANT, "cause": cause})
    );
    let next = credential(&run.run).await;
    let next_public = next["credential_public"].as_str().unwrap();
    assert_ne!(next_public, public);
    let expected = grants::issued_grant(&names, PARTICIPANT, next_public, &[]).unwrap();
    let claims = bus::claims(next["jwt"].as_str().unwrap());
    assert_eq!(claims["nats"]["pub"], expected.jwt_permissions()["pub"]);
    assert_eq!(claims["nats"]["sub"], expected.jwt_permissions()["sub"]);
    assert!(expected.publish_allow().contains(&added_permission));
    let (reconnected, _) = connect_participant(&run, &next).await.unwrap();
    reconnected.flush().await.unwrap();
    assert_eq!(
        run.census_value(PARTICIPANT).await.unwrap().grant_digest,
        Some(expected.permission_digest())
    );
    run.server.stop().await;
    run.run.shutdown().await;
    passed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn issuance_overwrites_a_damaged_census_row_and_revokes_its_readable_key() {
    let _gate = harness::acceptance_gate().await;
    let Some(run) = start(true).await else { return };
    let first = credential(&run.run).await;
    let public = first["credential_public"].as_str().unwrap();
    let (client, _) = connect_participant(&run, &first).await.unwrap();
    client.flush().await.unwrap();
    let plane = plane(&run).await;
    let subject = run.names().census_subject(PARTICIPANT).unwrap();
    plane
        .box_plane
        .census_put(
            &subject,
            json!({"credential_public": public})
                .to_string()
                .into_bytes(),
        )
        .await
        .unwrap();

    let next = credential(&run.run).await;
    let next_public = next["credential_public"].as_str().unwrap();
    assert_ne!(next_public, public);
    assert_eq!(
        run.census_value(PARTICIPANT)
            .await
            .unwrap()
            .credential_public,
        next_public
    );
    assert!(run.revocations().await.contains_key(public));
    wait_severed(&client).await;
    run.server.stop().await;
    run.run.shutdown().await;
    passed();
}

/// Read-only census fixture: any attempt to mutate broker data fails the sweep.
#[derive(Default)]
struct GrantCensus {
    rows: BTreeMap<String, Vec<u8>>,
    fail_list: bool,
    fail_read: bool,
}

#[async_trait]
impl BoxPlane for GrantCensus {
    async fn census_keys(&self, _: &AccountNames) -> Result<Vec<String>, PlaneError> {
        if self.fail_list {
            return Err(PlaneError::new("census list unavailable"));
        }
        Ok(self.rows.keys().cloned().collect())
    }
    async fn census_get(
        &self,
        _: &AccountNames,
        key: &str,
    ) -> Result<Option<CensusRecord>, PlaneError> {
        if self.fail_read {
            return Err(PlaneError::new("census read unavailable"));
        }
        Ok(self.rows.get(key).map(|value| CensusRecord {
            value: value.clone(),
            revision: 1,
        }))
    }
    async fn ensure_census(&self, _: &AccountNames) -> Result<(), PlaneError> {
        panic!("sweep must not ensure census")
    }
    async fn ensure_stream(&self, _: &StreamSpec) -> Result<(), PlaneError> {
        panic!("sweep must not ensure streams")
    }
    async fn publish(&self, _: &str, _: Vec<u8>) -> Result<(), PlaneError> {
        panic!("sweep must not publish")
    }
    async fn census_put(&self, _: &str, _: Vec<u8>) -> Result<(), PlaneError> {
        panic!("sweep must not overwrite census")
    }
    async fn census_delete(&self, _: &AccountNames, _: &str, _: u64) -> Result<(), PlaneError> {
        panic!("sweep must not delete census")
    }
    async fn create_durable(&self, _: &DurableConsumer) -> Result<(), PlaneError> {
        panic!("sweep must not create durables")
    }
    async fn consumer_state(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<bootstrap::plane::ConsumerState>, PlaneError> {
        panic!("sweep must not inspect durables")
    }
    async fn delete_durable(&self, _: &str, _: &str) -> Result<bool, PlaneError> {
        panic!("sweep must not delete durables")
    }
    async fn purge_subject(&self, _: &str, _: &str) -> Result<u64, PlaneError> {
        panic!("sweep must not purge data")
    }
    async fn consumer_names(&self, _: &str) -> Result<Vec<String>, PlaneError> {
        panic!("sweep must not enumerate consumers")
    }
}

#[tokio::test]
async fn boot_grant_sweep_batches_changes_and_preserves_unchanged_users_and_data() {
    let trust = TrustChain::generate();
    let credentials = credentials_over(trust.signer.clone());
    let names = grants::derive_account("box_test").unwrap();
    let system = StoredAccount {
        jwt: Mutex::new(String::new()),
        updates: Mutex::new(vec![]),
    };
    let mut census = GrantCensus::default();
    let mut keys = BTreeMap::new();
    for module in ["unchanged", "changed", "legacy", "invalid.module", "ckbus"] {
        let public = KeyPair::new_user().public_key();
        let digest = match module {
            "unchanged" => Some(
                grants::issued_grant(&names, module, &public, &[])
                    .unwrap()
                    .permission_digest(),
            ),
            "changed" => Some("previous permission digest".to_string()),
            _ => None,
        };
        if module == "invalid.module" {
            assert!(grants::issued_grant(&names, module, &public, &[]).is_err());
        }
        census.rows.insert(
            module.to_string(),
            CensusValue {
                credential_public: public.clone(),
                user_jwt_id: "JTI".to_string(),
                spawn_generation: 1,
                credential_epoch: 0,
                grant_digest: digest,
                identities: vec![],
                rooms: vec![],
            }
            .to_bytes(),
        );
        keys.insert(module, public);
    }
    let mut claims = bootstrap::account_jwt::AccountClaims {
        account_public: KeyPair::new_account().public_key(),
        name: names.account().to_string(),
        signing_keys: vec![],
        revocations: BTreeMap::new(),
        issued_at: unix_now(),
        handoff: None,
    };
    let signer = credentials::roots::RootCredential::OperatorSigner
        .credential_id()
        .unwrap();
    bootstrap::grant_changes::revoke_changed(
        &credentials,
        &system,
        &census,
        &names,
        "ckbus",
        &signer,
        &mut claims,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        system.updates.lock().unwrap().len(),
        1,
        "all changes share one claims push"
    );
    let applied = bus::claims(&system.jwt.lock().unwrap());
    assert_eq!(applied["nats"]["revocations"].as_object().unwrap().len(), 3);
    for module in ["changed", "legacy", "invalid.module"] {
        assert!(applied["nats"]["revocations"].get(&keys[module]).is_some());
    }
    assert!(!claims.revocations.contains_key(&keys["unchanged"]));
    assert!(!claims.revocations.contains_key(&keys["ckbus"]));
    bootstrap::grant_changes::revoke_changed(
        &credentials,
        &system,
        &census,
        &names,
        "ckbus",
        &signer,
        &mut claims,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        system.updates.lock().unwrap().len(),
        1,
        "no push when nothing new changed"
    );
}

#[tokio::test]
async fn boot_grant_sweep_refuses_census_transport_failures_before_pushing() {
    let trust = TrustChain::generate();
    let credentials = credentials_over(trust.signer.clone());
    let names = grants::derive_account("box_test").unwrap();
    let signer = credentials::roots::RootCredential::OperatorSigner
        .credential_id()
        .unwrap();
    for mode in ["list", "read"] {
        let system = StoredAccount {
            jwt: Mutex::new(String::new()),
            updates: Mutex::new(vec![]),
        };
        let census = GrantCensus {
            rows: BTreeMap::from([("module".to_string(), b"not JSON".to_vec())]),
            fail_list: mode == "list",
            fail_read: mode == "read",
        };
        let mut claims = bootstrap::account_jwt::AccountClaims {
            account_public: KeyPair::new_account().public_key(),
            name: names.account().to_string(),
            signing_keys: vec![],
            revocations: BTreeMap::new(),
            issued_at: unix_now(),
            handoff: None,
        };
        let error = bootstrap::grant_changes::revoke_changed(
            &credentials,
            &system,
            &census,
            &names,
            "ckbus",
            &signer,
            &mut claims,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.cause, bootstrap::cause::CENSUS_UNAVAILABLE, "{mode}");
        assert!(system.updates.lock().unwrap().is_empty(), "{mode}");
    }
}

/// The machine id of the hub sweep fixtures; hub grants require a canonical box id.
const HUB_MACHINE: &str = "0123456789abcdef0123456789abcdef";

/// A resolver holding one account JWT per account id and recording which account each
/// update was for, so a test can tell a box account push from a federation one.
#[derive(Default)]
struct Resolver {
    jwts: Mutex<BTreeMap<String, String>>,
    updates: Mutex<Vec<String>>,
}

impl Resolver {
    fn claims(&self, account_public: &str) -> Value {
        bus::claims(&self.jwts.lock().unwrap()[account_public])
    }
}

#[async_trait]
impl SystemPlane for Resolver {
    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError> {
        Err(PlaneError::new("Resolver serves no claims list"))
    }
    async fn lookup(&self, account_public: &str) -> Result<Option<String>, PlaneError> {
        Ok(self.jwts.lock().unwrap().get(account_public).cloned())
    }
    async fn update(&self, jwt: &str) -> Result<(), PlaneError> {
        let account = bus::claims(jwt)["sub"].as_str().unwrap().to_string();
        self.updates.lock().unwrap().push(account.clone());
        self.jwts.lock().unwrap().insert(account, jwt.to_string());
        Ok(())
    }
    async fn kick(&self, _server_id: &str, _client_id: u64) -> Result<(), PlaneError> {
        Err(PlaneError::new("Resolver serves no kick"))
    }
    async fn watch_connections(
        &self,
        _account_public: &str,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError> {
        Err(PlaneError::new("Resolver serves no connection events"))
    }
}

/// The census key of one hub sweep fixture row.
fn hub_sweep_key(row: &str) -> String {
    match row {
        "stale" => format!("hub.{}", HUB_MODULES[0]),
        "current" => format!("hub.{}", HUB_MODULES[1]),
        // A module that has no hub grant (any more).
        "removed" => "hub.retiredmodule".to_string(),
        "box" => "boxmodule".to_string(),
        _ => unreachable!("{row}"),
    }
}

/// A box census with the given rows, and a federation account whose JWT carries the box
/// handoff import, as `federation_account::ensure_account` writes it.
struct HubSweep {
    _trust: TrustChain,
    credentials: Arc<Credentials>,
    system: Resolver,
    census: GrantCensus,
    names: AccountNames,
    box_id: BoxId,
    federation_public: String,
    box_claims: bootstrap::account_jwt::AccountClaims,
    keys: BTreeMap<&'static str, String>,
}

impl HubSweep {
    async fn new(rows: &[&'static str]) -> Self {
        use bootstrap::account_jwt::{sign_account_jwt, AccountClaims, HandoffService};

        let trust = TrustChain::generate();
        let credentials = credentials_over(trust.signer.clone());
        let names = grants::derive_account(&format!("box_{HUB_MACHINE}")).unwrap();
        let box_id = BoxId::parse(HUB_MACHINE).unwrap();
        let box_public = KeyPair::new_account().public_key();
        let federation_public = KeyPair::new_account().public_key();
        let federation = AccountClaims {
            account_public: federation_public.clone(),
            name: format!("fed_{HUB_MACHINE}"),
            signing_keys: vec![KeyPair::new_account().public_key()],
            revocations: BTreeMap::new(),
            issued_at: unix_now() - 60,
            handoff: Some(HandoffService::Import {
                box_name: names.account().to_string(),
                box_account: box_public.clone(),
            }),
        };
        let jwt = sign_account_jwt(
            credentials.vault.as_ref(),
            &credentials.key_ids,
            &bus::signer_root_id(),
            &federation,
        )
        .await
        .unwrap();
        let system = Resolver::default();
        system
            .jwts
            .lock()
            .unwrap()
            .insert(federation_public.clone(), jwt);
        let mut census = GrantCensus::default();
        let mut keys = BTreeMap::new();
        for row in rows {
            let public = KeyPair::new_user().public_key();
            let digest = match *row {
                "current" => {
                    bootstrap::federation_account::hub_module_user_grant(&box_id, HUB_MODULES[1])
                        .unwrap()
                        .permission_digest()
                }
                "box" => grants::issued_grant(&names, "boxmodule", &public, &[])
                    .unwrap()
                    .permission_digest(),
                _ => "previous permission digest".to_string(),
            };
            if *row == "removed" {
                assert!(bootstrap::federation_account::hub_module_user_grant(
                    &box_id,
                    "retiredmodule"
                )
                .is_none());
            }
            census.rows.insert(
                hub_sweep_key(row),
                CensusValue {
                    credential_public: public.clone(),
                    user_jwt_id: "JTI".to_string(),
                    spawn_generation: 1,
                    credential_epoch: 0,
                    grant_digest: Some(digest),
                    identities: vec![],
                    rooms: vec![],
                }
                .to_bytes(),
            );
            keys.insert(*row, public);
        }
        let box_claims = AccountClaims {
            account_public: box_public,
            name: names.account().to_string(),
            signing_keys: vec![],
            revocations: BTreeMap::new(),
            issued_at: unix_now(),
            handoff: None,
        };
        Self {
            _trust: trust,
            credentials,
            system,
            census,
            names,
            box_id,
            federation_public,
            box_claims,
            keys,
        }
    }

    /// Runs the boot sweep, with the federation account known or not, and answers the
    /// revoked census keys with their causes, sorted.
    async fn run(&mut self, federation_known: bool) -> Vec<(String, &'static str)> {
        let signer = credentials::roots::RootCredential::OperatorSigner
            .credential_id()
            .unwrap();
        let federation = federation_known.then(|| bootstrap::grant_changes::FederationAccount {
            box_id: &self.box_id,
            account_public: &self.federation_public,
        });
        let mut revoked = bootstrap::grant_changes::revoke_changed(
            &self.credentials,
            &self.system,
            &self.census,
            &self.names,
            "ckbus",
            &signer,
            &mut self.box_claims,
            federation,
        )
        .await
        .unwrap();
        revoked.sort();
        revoked
    }
}

#[tokio::test]
async fn boot_grant_sweep_revokes_stale_hub_credentials_in_the_federation_account() {
    let mut sweep = HubSweep::new(&["stale", "current", "removed", "box"]).await;
    let before = sweep.system.claims(&sweep.federation_public);
    let revoked = sweep.run(true).await;
    let mut expected = vec![
        (hub_sweep_key("stale"), "grant_changed"),
        (hub_sweep_key("removed"), "grant_removed"),
    ];
    expected.sort();
    assert_eq!(revoked, expected);
    assert_eq!(
        *sweep.system.updates.lock().unwrap(),
        vec![sweep.federation_public.clone()],
        "one federation account push, and none for the unchanged box row"
    );
    let after = sweep.system.claims(&sweep.federation_public);
    let revocations = after["nats"]["revocations"].as_object().unwrap();
    assert_eq!(revocations.len(), 2, "{revocations:?}");
    assert!(revocations.contains_key(&sweep.keys["stale"]));
    assert!(revocations.contains_key(&sweep.keys["removed"]));
    assert!(!revocations.contains_key(&sweep.keys["current"]));
    assert!(sweep.box_claims.revocations.is_empty());
    // Everything but the revocations, the date and the token id is carried over.
    for field in ["name", "sub"] {
        assert_eq!(after[field], before[field], "{field}");
    }
    for field in ["signing_keys", "imports", "limits"] {
        assert_eq!(after["nats"][field], before["nats"][field], "{field}");
    }
    assert!(after["iat"].as_i64() > before["iat"].as_i64());

    assert!(sweep.run(true).await.is_empty(), "already revoked");
    assert_eq!(sweep.system.updates.lock().unwrap().len(), 1);
}

/// Only the written time is checked here; the tests with a real server above show that the
/// server goes by it.
#[tokio::test]
async fn boot_grant_sweep_covers_a_hub_credential_from_a_clock_that_was_ahead() {
    let mut sweep = HubSweep::new(&["stale"]).await;
    let ahead = unix_now() + CLOCK_AHEAD_SECS;
    sweep.credentials.latest_issue.note(ahead);
    assert_eq!(sweep.run(true).await.len(), 1);
    let claims = sweep.system.claims(&sweep.federation_public);
    assert_eq!(
        claims["nats"]["revocations"][&sweep.keys["stale"]],
        json!(ahead)
    );
}

#[tokio::test]
async fn boot_grant_sweep_leaves_a_hub_credential_whose_grant_matches() {
    let mut sweep = HubSweep::new(&["current"]).await;
    assert!(sweep.run(true).await.is_empty());
    assert!(sweep.system.updates.lock().unwrap().is_empty());
}

#[tokio::test]
async fn boot_grant_sweep_skips_hub_rows_without_a_federation_account() {
    // Boot knows no federation account: none was provisioned and none is recorded.
    let mut sweep = HubSweep::new(&["stale", "removed"]).await;
    assert!(sweep.run(false).await.is_empty());
    assert!(sweep.system.updates.lock().unwrap().is_empty());

    // A recorded account the server holds no JWT for.
    let mut sweep = HubSweep::new(&["stale", "removed"]).await;
    sweep.system.jwts.lock().unwrap().clear();
    assert!(sweep.run(true).await.is_empty());
    assert!(sweep.system.updates.lock().unwrap().is_empty());
}

/// A system plane holding one stored account JWT, recording every update. Nothing in
/// the foreign-claim arm lists accounts, kicks or watches, so those calls fail loudly.
struct StoredAccount {
    jwt: Mutex<String>,
    updates: Mutex<Vec<String>>,
}

#[async_trait]
impl SystemPlane for StoredAccount {
    async fn list_accounts(&self) -> Result<Vec<String>, PlaneError> {
        Err(PlaneError::new("StoredAccount serves no claims list"))
    }
    async fn lookup(&self, _account_public: &str) -> Result<Option<String>, PlaneError> {
        Ok(Some(self.jwt.lock().unwrap().clone()))
    }
    async fn update(&self, jwt: &str) -> Result<(), PlaneError> {
        self.updates.lock().unwrap().push(jwt.to_string());
        *self.jwt.lock().unwrap() = jwt.to_string();
        Ok(())
    }
    async fn kick(&self, _server_id: &str, _client_id: u64) -> Result<(), PlaneError> {
        Err(PlaneError::new("StoredAccount serves no kick"))
    }
    async fn watch_connections(
        &self,
        _account_public: &str,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<ConnectionEvent>, PlaneError> {
        Err(PlaneError::new("StoredAccount serves no connection events"))
    }
}

/// A box plane whose census holds nothing; every other call fails loudly.
struct EmptyCensus;

#[async_trait]
impl BoxPlane for EmptyCensus {
    async fn ensure_census(&self, _account: &AccountNames) -> Result<(), PlaneError> {
        Err(PlaneError::new("EmptyCensus creates nothing"))
    }
    async fn ensure_stream(&self, _spec: &StreamSpec) -> Result<(), PlaneError> {
        Err(PlaneError::new("EmptyCensus creates nothing"))
    }
    async fn publish(&self, _subject: &str, _payload: Vec<u8>) -> Result<(), PlaneError> {
        Err(PlaneError::new("EmptyCensus publishes nothing"))
    }
    async fn census_put(&self, _subject: &str, _value: Vec<u8>) -> Result<(), PlaneError> {
        Err(PlaneError::new("EmptyCensus writes nothing"))
    }
    async fn census_get(
        &self,
        _account: &AccountNames,
        _key: &str,
    ) -> Result<Option<CensusRecord>, PlaneError> {
        Ok(None)
    }
    async fn census_delete(
        &self,
        _account: &AccountNames,
        _key: &str,
        _revision: u64,
    ) -> Result<(), PlaneError> {
        Err(PlaneError::new("EmptyCensus deletes nothing"))
    }
    async fn create_durable(&self, _durable: &DurableConsumer) -> Result<(), PlaneError> {
        Err(PlaneError::new("EmptyCensus serves no durable create"))
    }
    async fn consumer_state(
        &self,
        _stream: &str,
        _durable: &str,
    ) -> Result<Option<bootstrap::plane::ConsumerState>, PlaneError> {
        Err(PlaneError::new("EmptyCensus serves no consumer read"))
    }
    async fn delete_durable(&self, _stream: &str, _durable: &str) -> Result<bool, PlaneError> {
        Err(PlaneError::new("EmptyCensus serves no durable delete"))
    }
    async fn purge_subject(&self, _stream: &str, _filter_subject: &str) -> Result<u64, PlaneError> {
        Err(PlaneError::new("EmptyCensus serves no purge"))
    }
    async fn consumer_names(&self, _stream: &str) -> Result<Vec<String>, PlaneError> {
        Err(PlaneError::new("EmptyCensus serves no consumer listing"))
    }
}

/// `jwt` with its claims replaced by `claims`; the signature is kept, since step (1)
/// reads the looked-up claims without checking it.
fn with_claims(jwt: &str, claims: &Value) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let parts: Vec<&str> = jwt.split('.').collect();
    format!(
        "{}.{}.{}",
        parts[0],
        URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes()),
        parts[2]
    )
}

#[tokio::test]
async fn a_claim_ck_bus_did_not_write_refuses_the_push_and_is_named() {
    use bootstrap::account_jwt::{sign_account_jwt, AccountClaims};

    let trust = TrustChain::generate();
    let credentials = credentials_over(trust.signer.clone());
    let account_public = KeyPair::new_account().public_key();
    let written = AccountClaims {
        account_public: account_public.clone(),
        name: "box_foreignclaim".to_string(),
        signing_keys: vec![trust.box_root_public()],
        revocations: Default::default(),
        issued_at: unix_now() - 60,
        handoff: None,
    };
    let own_jwt = sign_account_jwt(
        credentials.vault.as_ref(),
        &credentials.key_ids,
        &bus::signer_root_id(),
        &written,
    )
    .await
    .expect("the operator signer signs the account JWT");
    let mut foreign = bus::claims(&own_jwt);
    foreign["nats"]["imports"] = json!([{
        "name": "planted",
        "subject": "planted.>",
        "account": KeyPair::new_account().public_key(),
        "type": "stream",
    }]);
    let target = |module: &str| Target {
        identity: Identity {
            module_id: module.to_string(),
            spawn_generation: 1,
            credential_epoch: 0,
        },
        user_public: KeyPair::new_user().public_key(),
        user_jwt_id: "JTI".to_string(),
    };
    let revoke = |stored: Arc<StoredAccount>, module: &'static str| {
        let credentials = credentials.clone();
        let account_public = account_public.clone();
        async move {
            let store = tempfile::tempdir().unwrap();
            let plane = RevocationPlane {
                names: grants::derive_account("box_foreignclaim").unwrap(),
                account_public,
                system: stored,
                box_plane: Arc::new(EmptyCensus),
                federation_account: None,
            };
            Revoker::new(credentials, store.path(), Arc::new(Connections::default()))
                .revoke(&plane, target(module))
                .await
        }
    };

    // Control: the account JWT as ck-bus wrote it is updated.
    let own = Arc::new(StoredAccount {
        jwt: Mutex::new(own_jwt.clone()),
        updates: Mutex::new(Vec::new()),
    });
    revoke(own.clone(), "ownclaims")
        .await
        .expect("an account JWT with only ck-bus's own claims is updated");
    assert_eq!(own.updates.lock().unwrap().len(), 1);

    // A claim ck-bus did not write: nothing is pushed, and the claim is named.
    let planted = Arc::new(StoredAccount {
        jwt: Mutex::new(with_claims(&own_jwt, &foreign)),
        updates: Mutex::new(Vec::new()),
    });
    let refused = revoke(planted.clone(), "foreignclaims")
        .await
        .expect_err("a foreign claim refuses the push");
    let RevocationError::Deferred {
        completed_step,
        cause: why,
        message,
    } = &refused
    else {
        panic!("expected a deferral, got {refused:?}");
    };
    assert_eq!(
        (*completed_step, *why),
        (0, cause::ACCOUNT_JWT_FOREIGN_CLAIM)
    );
    assert!(message.contains("nats.imports"), "{message}");
    assert!(
        planted.updates.lock().unwrap().is_empty(),
        "nothing was pushed"
    );
    passed_in_process();
}

fn passed_in_process() {
    RowReport::passed(Row::Revocation)
        .served_by(ServedBy::HarnessSigner)
        .emit(&vocabulary());
}

/// ck-bus's own census entry is written by bootstrap, which cannot name issuance's type;
/// it must stay in the layout issuance's reader accepts.
#[test]
fn bootstraps_own_census_value_is_a_census_value() {
    let user = KeyPair::new_user().public_key();
    let value = bootstrap::own_census_value(&user, "JTI", 7);
    let parsed = CensusValue::parse(&serde_json::to_vec(&value).unwrap())
        .expect("issuance's census reader accepts bootstrap's own value");
    assert_eq!(
        parsed,
        CensusValue {
            credential_public: user,
            user_jwt_id: "JTI".to_string(),
            spawn_generation: 7,
            credential_epoch: 0,
            grant_digest: None,
            identities: vec![],
            rooms: vec![],
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operator_signer_grant_authorizes_the_revocation_signature() {
    use credentials::{
        nkey::{encode_public, NkeyRole},
        roots::KeyIdLedger,
        vault::ClaustrumRoute,
    };
    use harness::signer::claustrum::{RealClaustrum, CLAUSTRUM_BINARY_ABSENT};

    let _gate = harness::acceptance_gate().await;
    harness::install_tracing();
    let tree = SignerRun::tree();
    let real = match RealClaustrum::discover(&SignerRun::data_home(&tree), &tree.join("keys")) {
        Ok(real) => real,
        Err(observation) => {
            RowReport::skipped(
                Row::VaultAuthorization,
                CLAUSTRUM_BINARY_ABSENT,
                format!("revocation's operator-signer arm: {observation}"),
            )
            .served_by(ServedBy::ClaustrumBinary)
            .emit(&BTreeSet::new());
            return;
        }
    };
    let signer_id = bus::signer_root_id();
    std::fs::create_dir_all(tree.join("keys")).unwrap();
    let (signer_hex, signer_key_id) = real.bootstrap_and_mint(&signer_id);
    real.grant(&signer_id, "sign");
    real.grant(&signer_id, "read");

    // This arm proves Claustrum authorizes reserved:ckbus to use the operator
    // signer. The relay does not exercise the production ck-bus binary's calls.
    let run = SignerRun::start_vault_relay(tree, ClaustrumSide::Binary(&real)).await;
    let revocation_list = bootstrap::account_jwt::AccountClaims {
        account_public: KeyPair::new_account().public_key(),
        name: "box_revocationgrant".to_string(),
        signing_keys: vec![KeyPair::new_account().public_key()],
        revocations: [(KeyPair::new_user().public_key(), unix_now())]
            .into_iter()
            .collect(),
        issued_at: unix_now(),
        handoff: None,
    };

    // Reserved: ck-bus's exact grants on the operator signer sign the revocation list,
    // issued by the signer (O...), verifiable under the vault's public key.
    let reserved = vault_relay::RelayVault(run.connection_file.clone());
    let jwt = bootstrap::account_jwt::sign_account_jwt(
        &reserved,
        &KeyIdLedger::new(),
        &signer_id,
        &revocation_list,
    )
    .await
    .expect("reserved:ckbus signs the revocation list with the operator signer");
    let claims = bootstrap::account_jwt::verify_self_named_issuer(&jwt)
        .expect("the signature verifies under the named issuer");
    let signer_public: [u8; 32] = wire::decode_hex_lower(&signer_hex)
        .and_then(|bytes| bytes.try_into().ok())
        .expect("the printed public key is 32 bytes of hex");
    assert_eq!(
        claims["iss"],
        encode_public(NkeyRole::Operator, &signer_public)
    );
    assert_eq!(wire::key_id_for(&signer_public), signer_key_id);

    // Direct twin: the same call without ck-bus's identity gets not_found.
    let direct = ClaustrumRoute::new(run.connection_file.clone(), None);
    let refused = bootstrap::account_jwt::sign_account_jwt(
        &direct,
        &KeyIdLedger::new(),
        &signer_id,
        &revocation_list,
    )
    .await
    .expect_err("a Direct caller cannot sign with the operator signer");
    assert!(
        matches!(
            refused,
            bootstrap::account_jwt::AccountSignError::Vault(VaultError::RootKeyUnreachable { .. })
        ),
        "{refused:?}"
    );

    run.shutdown().await;
    RowReport::passed(Row::VaultAuthorization)
        .served_by(ServedBy::ClaustrumBinary)
        .asserts_authorization()
        .reached("credential.sign")
        .reached("credential.public_key")
        .emit(&vocabulary());
}

#[path = "harness/signer/vault_relay.rs"]
mod vault_relay;

#[test]
fn vault_relay_child() {
    harness::issuance::participant_child_entry();
}
