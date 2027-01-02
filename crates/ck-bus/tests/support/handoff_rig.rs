//! Run with a real `nats-server` on PATH or in `CK_NATS_SERVER_BIN`.

#[allow(dead_code)]
#[path = "nats_federation.rs"]
mod fixture;
// Mounted here because it shares the server fixture.
#[path = "hub_change_rig.rs"]
mod hub_change_rig;

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use async_nats::{
    header::NATS_MESSAGE_ID,
    jetstream::{self, context::GetStreamErrorKind, message::PublishMessage},
};
use async_trait::async_trait;
use cortexkit_bus_naming::{
    federation::{
        fedout_stream, hub_inbox_stream, hub_inbox_stream_name, inbox_stream_name, leaf_user_grant,
        HubName, FEDOUT_STREAM, HUB_API_PREFIX,
    },
    shipped_streams, AccountNames,
};
use cortexkit_bus_testkit::{nats_server_bin, signer::HarnessSigner, RigError};
use fixture::{connect, http_get, Account, Operator, Resolver, Server};
use futures_util::StreamExt as _;
use hpke::{kem::X25519HkdfSha256 as Kem, Kem as _, Serializable as _};
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::{
    activity_mirror::tests::ready_without_fedout,
    bootstrap::{
        account_jwt::HandoffService,
        plane::{stream_config, NatsSystem},
        store::Store,
    },
    credentials::{
        roots::RootCredential,
        vault::{VaultError, VaultSigning},
        wire::{VaultPublicKey, VaultSignature},
        Credentials,
    },
    federation::handoff::{
        in_durable,
        mover::{Inputs, Mover},
        new_epoch, out_durable,
        production::{ensure_inbox, mover_grant},
        tests::{hpke_open, rig_seal, rig_stamp, start_once_the_key_is_allowed, A, B},
        Health, OpenError, Opener, Peer, PeerKeys, Peers,
    },
    federation::hub::{
        conf::url_port,
        grant::leaf_permissions,
        production::NatsHubServer,
        record::HubRecord,
        seams::{HubServer, HubStream},
        streams::config_for,
    },
    federation::test_support::KeyVault,
    grants,
    issuance::{handler::ReadyHub, HubSource, HubStatus},
    runtime::{GrantGeneration, OwnUser},
};
use cortexkit_bus_naming::federation::BoxId;

const SIGNING_ID: &str = "signing:msgsig";
const C: &str = "cccccccccccccccccccccccccccccccc";
const UNKNOWN: &str = "dddddddddddddddddddddddddddddddd";
const FRAME_ID: &str = "delivery-a-1";
const BODY: &str = "handoff payload";
const DEADLINE: Duration = Duration::from_secs(15);
const PEER_TAIL: &str = "peer.agent_x.handoff";
const WAKE_TAIL: &str = "wake.agent_x.handoff";

fn hub_name(pin: u8) -> HubName {
    HubName::from_key_pin(&format!("{pin:02x}").repeat(32)).unwrap()
}

struct Vault {
    signing: HarnessSigner,
    seal: <Kem as hpke::Kem>::PrivateKey,
    signatures: AtomicU64,
    rate_limit: AtomicBool,
    /// Refuses both keys, as when ck-bus has no permission for them.
    refuse: AtomicBool,
    /// When each refused signature was asked for.
    refused_signatures: Mutex<Vec<Instant>>,
}

impl Vault {
    fn new(signing: HarnessSigner, seal: <Kem as hpke::Kem>::PrivateKey) -> Self {
        Self {
            signing,
            seal,
            signatures: AtomicU64::new(0),
            rate_limit: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
            refused_signatures: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl VaultSigning for Vault {
    async fn sign(&self, id: &str, payload: &[u8]) -> Result<VaultSignature, VaultError> {
        assert_eq!(id, SIGNING_ID);
        if self.refuse.load(Ordering::Relaxed) {
            self.refused_signatures.lock().unwrap().push(Instant::now());
            return Err(VaultError::RootKeyUnreachable {
                credential_id: id.to_owned(),
            });
        }
        self.signatures.fetch_add(1, Ordering::Relaxed);
        let root = self.signing.root(id);
        Ok(VaultSignature {
            signature: root.pair.sign(payload).unwrap().try_into().unwrap(),
            key_id: root.key_id(),
        })
    }

    async fn public_key(&self, _: &str) -> Result<VaultPublicKey, VaultError> {
        panic!("the hand-off must not read A's own signing key")
    }
}

#[async_trait]
impl Opener for Vault {
    async fn open(&self, enc: &[u8], ciphertext: &[u8], info: &[u8]) -> Result<Vec<u8>, OpenError> {
        assert!(info.starts_with(b"ck-bus-seal/v1/ckbus/"));
        if self.refuse.load(Ordering::Relaxed) {
            return Err(OpenError::KeyRefused("not_found".into()));
        }
        if self.rate_limit.load(Ordering::Relaxed) {
            return Err(OpenError::RateLimited);
        }
        hpke_open(&self.seal, enc, ciphertext, info)
            .map_err(|_| OpenError::Refused("open_failed".into()))
    }
}

struct Roster(Vec<(BoxId, PeerKeys)>);
#[async_trait]
impl Peers for Roster {
    async fn lookup(&self, peer: &BoxId) -> Result<Peer, String> {
        Ok(self
            .0
            .iter()
            .find(|(known, _)| known == peer)
            .map_or(Peer::Unpaired, |(_, keys)| Peer::Live(*keys)))
    }
}

struct BoxServer {
    id: BoxId,
    names: AccountNames,
    server: Server,
    admin: jetstream::Context,
    fed_admin: jetstream::Context,
    ckbus: jetstream::Context,
    fed: jetstream::Context,
    publisher: async_nats::Client,
    fed_account: Account,
    leaf_creds: PathBuf,
    hub: HubName,
    purge_sources: Vec<String>,
}

impl BoxServer {
    async fn start(
        bin: &Path,
        root: &Path,
        hub_port: u16,
        hub_account: &Account,
        id: BoxId,
        allow_hub_purge: bool,
    ) -> Self {
        let names = AccountNames::derive(&format!("box_{id}")).unwrap();
        let operator = Operator::new(&format!("operator-{id}"));
        let mut local = Account::new(names.account(), true);
        let mut fed = Account::new(&format!("fed_{id}"), true);
        local.exports = service_claims(HandoffService::Export {
            box_name: names.account().into(),
        });
        fed.imports = service_claims(HandoffService::Import {
            box_name: names.account().into(),
            box_account: local.public_key(),
        });
        let hub = hub_name(1);
        let leaf = leaf_user_grant(&id, &hub);
        let leaf_user = hub_account.user_with_permissions(
            &format!("leaf-{id}"),
            &leaf.publish,
            &leaf.subscribe,
        );
        let creds = root.join(format!("leaf-{id}.creds"));
        std::fs::write(&creds, &leaf_user.creds).unwrap();
        let extra = format!(
            "max_control_line: 65536\nleafnodes {{ remotes: [{{ url: \"nats-leaf://127.0.0.1:{hub_port}\", credentials: {:?}, account: {:?}, deny_imports: [\"fedlocal.>\", \"fedout.>\"], deny_exports: [\"fedlocal.>\", \"fedout.>\"] }}] }}",
            creds.display().to_string(), fed.public_key(),
        );
        let tag = if id.as_str() == A { "box-a" } else { "box-b" };
        let mut server = Server::configure(
            bin,
            root,
            tag,
            "",
            &operator,
            &[&local, &fed],
            Resolver::Memory,
            &extra,
        );
        server.start().await;
        // Create no stream before the leaf link is up. The leaf solicitation looks up the
        // federation account, and resolving that account's service import builds the box
        // account too. nats-server hands a client that connects to either account during
        // that build the half-built account, whose JetStream is already usable while the
        // build still runs its write probe: it creates `<store>/<account>/streams`, then
        // deletes it and the account directory. A stream created meanwhile fails with
        // "error creating store for stream" (mkdir ENOENT), or loses its new directory.
        // The link is listed in /leafz only after that lookup has returned, so by then
        // both accounts are fully built.
        let fed_key = fed.public_key();
        fixture::wait_for(&format!("{tag} leaf link"), DEADLINE, || async {
            server
                .leafs()
                .await
                .iter()
                .any(|(_, account)| *account == fed_key)
        })
        .await;
        let admin = jetstream::new(connect(&server.url(), &local.user("admin")).await);
        let fed_admin = jetstream::new(connect(&server.url(), &fed.user("admin")).await);
        let local_key = local.public_key();
        for spec in shipped_streams(&names) {
            if [
                names.streams().fedsend.as_str(),
                names.streams().fedsend_dead.as_str(),
                names.streams().peer.as_str(),
                names.streams().wake.as_str(),
            ]
            .contains(&spec.name.as_str())
            {
                create_box_stream(&server, &local_key, &admin, stream_config(&spec)).await;
            }
        }
        create_box_stream(
            &server,
            &fed.public_key(),
            &fed_admin,
            stream_config(&fedout_stream()),
        )
        .await;
        let ckbus = scoped_client(&server, &local, "ckbus", |user| {
            let permissions = grants::GrantSeam
                .own_user_grant(OwnUser::BusModule, &names, user)
                .unwrap();
            grants::Grant::from_generated(grants::GrantRole::BusModule, &names, &permissions)
                .unwrap()
                .jwt_permissions()
        })
        .await;
        let publisher = scoped_client(&server, &local, "prefrontal", |user| {
            grants::issued_grant(&names, "prefrontal", user, &[])
                .unwrap()
                .jwt_permissions()
        })
        .await;
        let sources = vec![hub_inbox_stream_name(&id, &hub)];
        let purge_sources = if allow_hub_purge {
            sources.clone()
        } else {
            Vec::new()
        };
        let mover = scoped_client(&server, &fed, "mover", |user| {
            mover_grant(&id, user, &purge_sources, Some(&hub)).jwt_permissions()
        })
        .await;
        let mover = jetstream::new(mover);
        ensure_inbox(&mover, &id, &sources, |_| Ok(()))
            .await
            .unwrap();
        Self {
            id,
            names,
            server,
            admin,
            fed_admin,
            ckbus: jetstream::new(ckbus),
            fed: mover,
            publisher,
            fed_account: fed,
            leaf_creds: creds,
            hub,
            purge_sources,
        }
    }

    fn move_frames(
        &self,
        vault: &Arc<Vault>,
        peers: &[(BoxId, PeerKeys)],
        health: &Arc<Health>,
        journal: &Path,
    ) -> JoinHandle<()> {
        let mover = Mover::new(
            Inputs {
                machine: self.id.clone(),
                names: self.names.clone(),
                box_js: self.ckbus.clone(),
                fed_js: self.fed.clone(),
                peers: Arc::new(Roster(peers.to_vec())),
                signing: vault.clone(),
                opener: vault.clone(),
                health: health.clone(),
                // Every mover here stands for a new start of the module.
                epoch: new_epoch(),
                hub: Some(self.hub.clone()),
                linked: tokio::sync::watch::channel(true).1,
                sources: self.purge_sources.clone(),
                inbox_floor: 0,
            },
            journal,
        )
        .unwrap()
        .with_test_rate_limit_delay(Duration::from_secs(2));
        tokio::spawn(async move { mover.run().await })
    }

    async fn switch_hub(&mut self, old_port: u16, new_port: u16) {
        let conf_path = &self.server.conf;
        let conf = std::fs::read_to_string(conf_path).unwrap();
        let old_url = format!("nats-leaf://127.0.0.1:{old_port}");
        assert!(conf.contains(&old_url));
        let client_addr = self
            .server
            .url()
            .strip_prefix("nats://")
            .unwrap()
            .to_owned();
        let conf = conf
            .replace(&old_url, &format!("nats-leaf://127.0.0.1:{new_port}"))
            .replace(
                "listen: \"127.0.0.1:-1\"",
                &format!("listen: {client_addr:?}"),
            );
        self.server.stop().await;
        std::fs::write(&self.server.conf, conf).unwrap();
        self.server.start().await;
    }

    fn set_leaf_grant(&self, account: &Account, hubs: &[HubName]) {
        let (publish, subscribe) =
            crate::federation::hub::grant::leaf_permissions(&self.id, &hubs[0], &hubs[1..]);
        let user = account.user_with_permissions("leaf-box-b", &publish, &subscribe);
        std::fs::write(&self.leaf_creds, &user.creds).unwrap();
    }

    async fn apply_inbox_route(&mut self, hubs: &[HubName]) {
        let sources: Vec<_> = hubs
            .iter()
            .map(|hub| hub_inbox_stream_name(&self.id, hub))
            .collect();
        let mover = scoped_client(&self.server, &self.fed_account, "mover", |user| {
            mover_grant(&self.id, user, &sources, hubs.first()).jwt_permissions()
        })
        .await;
        self.fed = jetstream::new(mover);
        ensure_inbox(&self.fed, &self.id, &sources, |_| Ok(()))
            .await
            .unwrap();
        self.hub = hubs[0].clone();
        self.purge_sources = sources;
    }
}

async fn create_box_stream(
    server: &Server,
    account: &str,
    js: &jetstream::Context,
    config: jetstream::stream::Config,
) {
    let name = config.name.clone();
    if let Err(error) = js.create_stream(config).await {
        // The API hides the underlying file-store error, but the server logs it.
        panic!(
            "create JetStream stream {name} in account {account}: {error:?}\n{}",
            server.stream_store_diagnostics(account, &name)
        );
    }
    // A create that raced the account's JetStream setup can succeed and still have its
    // directory deleted under it; that only surfaces on the stream's next write.
    assert!(
        server.stream_store(account, &name).is_dir(),
        "JetStream stream {name} in account {account} was created without a store directory\n{}",
        server.stream_store_diagnostics(account, &name)
    );
}

fn service_claims(handoff: HandoffService) -> Vec<Value> {
    let Value::Array(claims) = handoff.claims().1 else {
        panic!("handoff claims must be an array");
    };
    claims
}

async fn scoped_client(
    server: &Server,
    account: &Account,
    name: &str,
    permissions: impl FnOnce(&str) -> Value,
) -> async_nats::Client {
    // NATS subjects for the response inbox include the same nkey that signed CONNECT.
    let user = account.user_with_claims_for_key(name, permissions);
    async_nats::ConnectOptions::with_credentials(&user.creds)
        .unwrap()
        .custom_inbox_prefix(format!("_INBOX.{}", user.public_key()))
        .connect(server.url())
        .await
        .unwrap()
}

async fn publish(
    js: &jetstream::Context,
    subject: &str,
    id: &str,
    body: impl Into<Vec<u8>>,
) -> jetstream::publish::PublishAck {
    js.send_publish(
        subject.to_owned(),
        PublishMessage::build()
            .payload(body.into().into())
            .message_id(id),
    )
    .await
    .unwrap()
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_rig() {
    let (bin, _) = match nats_server_bin() {
        Ok(binary) => binary,
        Err(RigError::MissingBinary { .. })
            if std::env::var_os("CK_BUS_TESTKIT_REQUIRE").is_none() =>
        {
            eprintln!("handoff rig skipped: nats-server is missing");
            return;
        }
        Err(error) => panic!("real nats-server: {error}"),
    };
    let root = tempfile::tempdir().unwrap();
    let a_id = BoxId::parse(A).unwrap();
    let b_id = BoxId::parse(B).unwrap();
    let hub_operator = Operator::new("hub-operator");
    let hub_account = Account::new("hub-account", true);
    let mut hub = Server::configure(
        &bin,
        root.path(),
        "hub",
        "hub",
        &hub_operator,
        &[&hub_account],
        Resolver::Memory,
        "leafnodes { listen: \"127.0.0.1:-1\", no_advertise: true }",
    );
    hub.start().await;
    let hub_port = serde_json::from_str::<Value>(&http_get(hub.http_port, "/varz").await.unwrap())
        .unwrap()["leaf"]["port"]
        .as_u64()
        .unwrap() as u16;
    let hub_js = jetstream::new(connect(&hub.url(), &hub_account.user("hub-client")).await);
    for id in [&a_id, &b_id] {
        let mut config = stream_config(&hub_inbox_stream(id, &hub_name(1)).stream);
        // Let the exact same envelope and delivery ID reach the mover twice, beyond
        // the hub's dedupe window, to test the receiver's independent receipt set.
        config.duplicate_window = Duration::from_millis(100);
        hub_js.create_stream(config).await.unwrap();
    }
    let a = BoxServer::start(
        &bin,
        root.path(),
        hub_port,
        &hub_account,
        a_id.clone(),
        false,
    )
    .await;
    let b = BoxServer::start(
        &bin,
        root.path(),
        hub_port,
        &hub_account,
        b_id.clone(),
        false,
    )
    .await;
    hub.wait_leaf_names(&["box-a", "box-b"], DEADLINE).await;
    let (a_kem, a_pub) = Kem::derive_keypair(&[2; 32]);
    let (b_kem, b_pub) = Kem::derive_keypair(&[3; 32]);
    let a_vault = Arc::new(Vault::new(HarnessSigner::fixed(SIGNING_ID, [4; 32]), a_kem));
    let b_vault = Arc::new(Vault::new(HarnessSigner::fixed(SIGNING_ID, [5; 32]), b_kem));
    let a_keys = PeerKeys {
        seal: a_pub.to_bytes().into(),
        sign: a_vault.signing.root(SIGNING_ID).public,
    };
    let b_keys = PeerKeys {
        seal: b_pub.to_bytes().into(),
        sign: b_vault.signing.root(SIGNING_ID).public,
    };
    let a_health = Arc::new(Health::default());
    let b_health = Arc::new(Health::default());
    let a_path = root.path().join("a.sqlite3");
    let b_path = root.path().join("b.sqlite3");
    let c_id = BoxId::parse(C).unwrap();
    let a_peers = [(b_id.clone(), b_keys), (c_id.clone(), b_keys)];
    let b_peers = [(a_id.clone(), a_keys)];
    let a_task = a.move_frames(&a_vault, &a_peers, &a_health, &a_path);
    let b_task = b.move_frames(&b_vault, &b_peers, &b_health, &b_path);

    let original = format!("ck.box_{A}.fedsend.{B}.peer.agent_x.handoff");
    let on_hub = format!("ck.{B}.peer.agent_x.handoff");
    let on_box = format!("ck.box_{B}.peer.fed.{A}.agent_x.handoff");
    let publisher = jetstream::new(a.publisher.clone());
    assert_eq!(
        publish(&publisher, &original, FRAME_ID, BODY.as_bytes())
            .await
            .stream,
        a.names.streams().fedsend
    );
    let peer = b.admin.get_stream(&b.names.streams().peer).await.unwrap();
    let received = tokio::time::timeout(DEADLINE, async {
        loop {
            if let Ok(frame) = peer.get_raw_message(1).await {
                break frame;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "no box PubAck: A {:?}; B {:?}",
            a_health.metrics(),
            b_health.metrics()
        )
    });
    assert_eq!(received.subject.as_str(), on_box);
    assert_eq!(&received.payload[..], BODY.as_bytes());
    assert_eq!(received.headers.iter().count(), 1);
    assert_eq!(
        received.headers.get(NATS_MESSAGE_ID).unwrap().as_str(),
        FRAME_ID
    );
    assert_eq!(b_health.metrics()["fed.inbound_gaps"], 0);

    let hub_inbox = hub_js
        .get_stream(hub_inbox_stream(&b_id, &hub_name(1)).stream.name)
        .await
        .unwrap();
    let sealed = hub_inbox.get_raw_message(1).await.unwrap();
    assert_eq!(sealed.subject.as_str(), on_hub);
    assert_ne!(&sealed.payload[..], BODY.as_bytes());
    assert_eq!(
        sealed.headers.get(NATS_MESSAGE_ID).unwrap().as_str(),
        FRAME_ID
    );
    let (epoch, sequence) = rig_stamp(
        &a_id,
        &b_id,
        &b_vault.seal,
        &sealed.payload,
        "peer.agent_x.handoff",
        FRAME_ID,
    );
    assert_ne!(epoch, 0);
    assert_eq!(sequence, 1);
    let inbox = inbox_stream_name(&b_id);
    let consumer: jetstream::consumer::PullConsumer = b
        .fed_admin
        .get_consumer_from_stream(in_durable("peer"), &inbox)
        .await
        .unwrap();
    fixture::wait_for("first receipt settled", DEADLINE, || async {
        consumer
            .clone()
            .info()
            .await
            .unwrap()
            .ack_floor
            .stream_sequence
            == 1
    })
    .await;
    stop(b_task).await;
    let b_task = b.move_frames(&b_vault, &b_peers, &b_health, &b_path);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !publish(&hub_js, &on_hub, FRAME_ID, sealed.payload.to_vec())
            .await
            .duplicate
    );
    wait_metric(&b_health, "fed.inbound_duplicate").await;
    assert!(peer.get_raw_message(2).await.is_err());

    let unknown = format!("ck.box_{A}.fedsend.{UNKNOWN}.peer.agent_x.handoff");
    publish(&publisher, &unknown, "delivery-unknown", b"never routed").await;
    wait_metric(&a_health, "fed.fedsend_dead").await;
    let dead = a
        .admin
        .get_stream(&a.names.streams().fedsend_dead)
        .await
        .unwrap()
        .get_raw_message(1)
        .await
        .unwrap();
    assert_eq!(
        dead.subject.as_str(),
        format!("ck.box_{A}.fedsend_dead.unknown_or_removed_computer.2")
    );
    assert_eq!(&dead.payload[..], b"never routed");

    let mut tampered = sealed.payload.to_vec();
    *tampered.last_mut().unwrap() ^= 1;
    publish(&hub_js, &on_hub, "tampered", tampered.clone()).await;
    wait_metric(&b_health, "fed.inbound_quarantined").await;
    assert!(peer.get_raw_message(2).await.is_err());
    fixture::wait_for("quarantine was recorded and settled", DEADLINE, || async {
        consumer
            .clone()
            .info()
            .await
            .unwrap()
            .ack_floor
            .stream_sequence
            == 3
    })
    .await;
    assert_quarantine(&b_path, &on_hub, &tampered);

    // Only the federation service import can place this exact subject on PEER.
    let illegal = jetstream::new(b.publisher.clone())
        .publish(on_box, "forgery".into())
        .await
        .unwrap();
    assert!(illegal.await.is_err());
    assert!(peer.get_raw_message(2).await.is_err());

    // C is paired but has no HUB_INBOX. Its durable must not block B's.
    let to_c = format!("ck.box_{A}.fedsend.{C}.peer.agent_x.handoff");
    publish(
        &publisher,
        &to_c,
        "delivery-c",
        b"waiting for C's hub stream",
    )
    .await;
    wait_metric(&a_health, "fed.hub_unavailable").await;
    let outbox = a.fed_admin.get_stream(FEDOUT_STREAM).await.unwrap();
    let c_consumer: jetstream::consumer::PullConsumer = a
        .fed_admin
        .get_consumer_from_stream(out_durable(&c_id), FEDOUT_STREAM)
        .await
        .unwrap();
    assert_eq!(c_consumer.cached_info().num_ack_pending, 1);

    let mut full = hub_inbox.cached_info().config.clone();
    let original_limit = full.max_messages;
    full.max_messages = 3;
    hub_js.update_stream(&full).await.unwrap();
    let next_id = "delivery-a-2";
    let boundary_body =
        vec![b'x'; 1024 * 1024 - 252 - "peer.agent_x.handoff".len() - next_id.len() - 53];
    // Crash A after saving the seal but before it can store in FEDOUT. The retry
    // must read the journal, not sign again or consume a second sequence.
    let mut outbox_config = outbox.cached_info().config.clone();
    let outbox_limit = outbox_config.max_messages;
    outbox_config.max_messages = 2;
    a.fed_admin.update_stream(&outbox_config).await.unwrap();
    publish(&publisher, &original, next_id, boundary_body.clone()).await;
    fixture::wait_for(
        "sealed bytes on disk while FEDOUT is full",
        DEADLINE,
        || async {
            recorded_seal(&a_path, 4).is_some()
                && a_health.metrics().contains_key("fed.fedsend_waiting")
        },
    )
    .await;
    let before_restart = recorded_seal(&a_path, 4).unwrap();
    assert_eq!(a_vault.signatures.load(Ordering::Relaxed), 3);
    stop(a_task).await;
    outbox_config.max_messages = outbox_limit;
    a.fed_admin.update_stream(&outbox_config).await.unwrap();
    let a_task = a.move_frames(&a_vault, &a_peers, &a_health, &a_path);
    wait_metric(&a_health, "fed.hub_full").await;
    assert_eq!(a_vault.signatures.load(Ordering::Relaxed), 3);
    let before_retry = outbox.get_raw_message(3).await.unwrap();
    assert_eq!(before_retry.payload.as_ref(), before_restart);
    assert!(hub_inbox.get_raw_message(4).await.is_err());

    full.max_messages = original_limit;
    hub_js.update_stream(&full).await.unwrap();
    fixture::wait_for("retry reached the box", DEADLINE, || async {
        peer.get_raw_message(2).await.is_ok()
    })
    .await;
    let retried = hub_inbox.get_raw_message(4).await.unwrap();
    assert_eq!(retried.payload, before_retry.payload);
    assert_eq!(
        rig_stamp(
            &a_id,
            &b_id,
            &b_vault.seal,
            &retried.payload,
            "peer.agent_x.handoff",
            next_id
        ),
        (epoch, 2)
    );
    assert_eq!(
        retried.headers.get(NATS_MESSAGE_ID).unwrap().as_str(),
        next_id
    );
    assert_eq!(
        &peer.get_raw_message(2).await.unwrap().payload[..],
        &boundary_body
    );
    assert_eq!(b_health.metrics()["fed.inbound_gaps"], 0);
    assert_eq!(c_consumer.clone().info().await.unwrap().num_ack_pending, 1);

    let other_epoch = if epoch == 1 { 2 } else { 1 };
    let a_signer = &a_vault.signing.root(SIGNING_ID).pair;
    let wake = b.admin.get_stream(&b.names.streams().wake).await.unwrap();
    let mut full_wake = wake.cached_info().config.clone();
    let wake_limit = full_wake.max_messages;
    full_wake.max_messages = 1;
    b.admin.update_stream(&full_wake).await.unwrap();
    publish(
        &b.admin,
        &format!("ck.box_{B}.wake.agent_x.fire"),
        "prefill",
        b"fill WAKE",
    )
    .await;
    let wake_tail = "wake.agent_x.handoff";
    let wake_id = "wake-waiting";
    publish(
        &hub_js,
        &format!("ck.{B}.{wake_tail}"),
        wake_id,
        rig_seal(
            &a_id,
            &b_id,
            &b_keys.seal,
            a_signer,
            wake_tail,
            wake_id,
            (other_epoch, 1),
        ),
    )
    .await;
    fixture::wait_for("WAKE is blocked", DEADLINE, || async {
        b_health.metrics().contains_key("fed.receive_waiting.wake")
    })
    .await;
    let peer_tail = "peer.agent_x.handoff";
    let peer_id = "peer-passes-wake";
    publish(
        &hub_js,
        &on_hub,
        peer_id,
        rig_seal(
            &a_id,
            &b_id,
            &b_keys.seal,
            a_signer,
            peer_tail,
            peer_id,
            (other_epoch, 2),
        ),
    )
    .await;
    fixture::wait_for("PEER passes blocked WAKE", DEADLINE, || async {
        peer.get_raw_message(3).await.is_ok()
    })
    .await;
    assert!(wake.get_raw_message(2).await.is_err());
    wait_metric(&b_health, "fed.inbound_gaps").await;
    full_wake.max_messages = wake_limit;
    b.admin.update_stream(&full_wake).await.unwrap();
    fixture::wait_for("late unseen sequence is delivered", DEADLINE, || async {
        wake.get_raw_message(2).await.is_ok()
    })
    .await;

    let limited_id = "open-then-retry";
    let limited = rig_seal(
        &a_id,
        &b_id,
        &b_keys.seal,
        a_signer,
        peer_tail,
        limited_id,
        (other_epoch, 3),
    );
    b_vault.rate_limit.store(true, Ordering::Relaxed);
    let limited_seq = publish(&hub_js, &on_hub, limited_id, limited)
        .await
        .sequence;
    fixture::wait_for("vault open is rate limited", DEADLINE, || async {
        waiting_on(&b_health, "peer", "open_rate_limited")
    })
    .await;
    let pending = consumer.clone().info().await.unwrap().clone();
    assert_eq!(pending.num_ack_pending, 1);
    assert!(pending.ack_floor.stream_sequence < limited_seq);
    assert!(peer.get_raw_message(4).await.is_err());
    assert_eq!(b_health.metrics()["fed.inbound_quarantined"], 1);
    b_vault.rate_limit.store(false, Ordering::Relaxed);
    fixture::wait_for(
        "rate-limited frame retried and delivered",
        DEADLINE,
        || async {
            peer.get_raw_message(4).await.is_ok()
                && consumer
                    .clone()
                    .info()
                    .await
                    .unwrap()
                    .ack_floor
                    .stream_sequence
                    == limited_seq
        },
    )
    .await;

    // C knows B's public seal key and builds a valid envelope claiming to be A,
    // but only A's signing key can authorize that origin.
    let c_signer = HarnessSigner::fixed(SIGNING_ID, [6; 32]);
    let forged_id = "origin-forged-by-c";
    let forgery = rig_seal(
        &a_id,
        &b_id,
        &b_keys.seal,
        &c_signer.root(SIGNING_ID).pair,
        peer_tail,
        forged_id,
        (other_epoch, 4),
    );
    let forged_seq = publish(&hub_js, &on_hub, forged_id, forgery).await.sequence;
    fixture::wait_for("signature mismatch waits on peer key", DEADLINE, || async {
        waiting_on(&b_health, "peer", "invalid_signature")
    })
    .await;
    let waiting = consumer.clone().info().await.unwrap().clone();
    assert_eq!(waiting.num_ack_pending, 1);
    assert!(waiting.ack_floor.stream_sequence < forged_seq);
    assert!(peer.get_raw_message(5).await.is_err());
    assert_eq!(b_health.metrics()["fed.inbound_quarantined"], 1);

    // What A seals after its restart has a new epoch and counts from 1.
    let after_restart = "delivery-a-3";
    publish(
        &publisher,
        &original,
        after_restart,
        b"sealed after the restart",
    )
    .await;
    fixture::wait_for("first message of A's new epoch", DEADLINE, || async {
        peer.get_raw_message(5).await.is_ok()
    })
    .await;
    let fresh = hub_inbox
        .get_last_raw_message_by_subject(&on_hub)
        .await
        .unwrap();
    let (epoch_now, sequence) = rig_stamp(
        &a_id,
        &b_id,
        &b_vault.seal,
        &fresh.payload,
        peer_tail,
        after_restart,
    );
    assert_ne!(epoch_now, epoch);
    assert_eq!(sequence, 1);
    stop(a_task).await;
    stop(b_task).await;
}

async fn stop(task: JoinHandle<()>) {
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

struct PurgeRig {
    bin: PathBuf,
    root: tempfile::TempDir,
    hub_account: Account,
    leaf: BoxServer,
    a_id: BoxId,
    signer: HarnessSigner,
    seal: [u8; 32],
    vault: Arc<Vault>,
    health: Arc<Health>,
}

impl PurgeRig {
    async fn start(first_sequence: u64, deny_purge: bool) -> Option<(Self, PurgeHub)> {
        let (bin, _) = match nats_server_bin() {
            Ok(binary) => binary,
            Err(RigError::MissingBinary { .. })
                if std::env::var_os("CK_BUS_TESTKIT_REQUIRE").is_none() =>
            {
                eprintln!("handoff purge rig skipped: nats-server is missing");
                return None;
            }
            Err(error) => panic!("real nats-server: {error}"),
        };
        let root = tempfile::tempdir().unwrap();
        let b_id = BoxId::parse(B).unwrap();
        let hub_account = Account::new("hub-account", true);
        let hub = PurgeHub::start(
            &bin,
            root.path(),
            "hub-old",
            &hub_account,
            &b_id,
            (hub_name(1), first_sequence, deny_purge),
        )
        .await;
        let leaf = BoxServer::start(&bin, root.path(), hub.port, &hub_account, b_id, true).await;
        hub.server.wait_leaf_names(&["box-b"], DEADLINE).await;
        let (secret, public) = Kem::derive_keypair(&[3; 32]);
        Some((
            Self {
                bin,
                root,
                hub_account,
                leaf,
                a_id: BoxId::parse(A).unwrap(),
                signer: HarnessSigner::fixed(SIGNING_ID, [4; 32]),
                seal: public.to_bytes().into(),
                vault: Arc::new(Vault::new(
                    HarnessSigner::fixed(SIGNING_ID, [5; 32]),
                    secret,
                )),
                health: Arc::new(Health::default()),
            },
            hub,
        ))
    }

    fn move_frames(&self) -> JoinHandle<()> {
        self.leaf.move_frames(
            &self.vault,
            &[(
                self.a_id.clone(),
                PeerKeys {
                    seal: self.seal,
                    sign: self.signer.root(SIGNING_ID).public,
                },
            )],
            &self.health,
            &self.root.path().join("purge.sqlite3"),
        )
    }

    async fn publish(&self, hub: &PurgeHub, tail: &str, sequence: u64) {
        let id = format!("delivery-{sequence}");
        let blob = rig_seal(
            &self.a_id,
            &self.leaf.id,
            &self.seal,
            &self.signer.root(SIGNING_ID).pair,
            tail,
            &id,
            (1, sequence),
        );
        publish(&hub.js, &format!("ck.{B}.{tail}"), &id, blob).await;
    }

    async fn inbox(&self) -> jetstream::stream::Stream {
        self.leaf
            .fed_admin
            .get_stream(inbox_stream_name(&self.leaf.id))
            .await
            .unwrap()
    }

    async fn wait_ack(&self, family: &str, local_sequence: u64) {
        let inbox = self.inbox().await;
        fixture::wait_for("inbox frame acknowledged", DEADLINE, || async {
            let consumer: Result<jetstream::consumer::PullConsumer, _> =
                inbox.get_consumer(&in_durable(family)).await;
            consumer.is_ok_and(|consumer| {
                consumer.cached_info().ack_floor.stream_sequence >= local_sequence
            })
        })
        .await;
    }

    async fn block_wake(&self) -> jetstream::stream::Config {
        let mut config = self
            .leaf
            .admin
            .get_stream(&self.leaf.names.streams().wake)
            .await
            .unwrap()
            .cached_info()
            .config
            .clone();
        let original = config.clone();
        config.max_messages = 1;
        self.leaf.admin.update_stream(&config).await.unwrap();
        publish(
            &self.leaf.admin,
            &format!("ck.box_{B}.wake.agent_x.fire"),
            "prefill",
            b"full",
        )
        .await;
        original
    }
}

struct PurgeHub {
    server: Server,
    port: u16,
    js: jetstream::Context,
    inbox: jetstream::stream::Stream,
}

impl PurgeHub {
    async fn start(
        bin: &Path,
        root: &Path,
        name: &str,
        account: &Account,
        box_id: &BoxId,
        (hub, first_sequence, deny_purge): (HubName, u64, bool),
    ) -> Self {
        let operator = Operator::new(name);
        let mut server = Server::configure(
            bin,
            root,
            name,
            "hub",
            &operator,
            &[account],
            Resolver::Memory,
            "leafnodes { listen: \"127.0.0.1:-1\", no_advertise: true }",
        );
        server.start().await;
        let port =
            serde_json::from_str::<Value>(&http_get(server.http_port, "/varz").await.unwrap())
                .unwrap()["leaf"]["port"]
                .as_u64()
                .unwrap() as u16;
        let js = jetstream::new(connect(&server.url(), &account.user("hub-client")).await);
        let mut config = stream_config(&hub_inbox_stream(box_id, &hub).stream);
        config.first_sequence = Some(first_sequence);
        config.deny_purge = deny_purge;
        let inbox = js.create_stream(config).await.unwrap();
        assert_eq!(
            inbox.cached_info().config.name,
            hub_inbox_stream_name(box_id, &hub)
        );
        Self {
            server,
            port,
            js,
            inbox,
        }
    }

    async fn message_count(&self) -> u64 {
        self.inbox.clone().info().await.unwrap().state.messages
    }

    async fn wait_empty(&self) {
        fixture::wait_for("confirmed frames purged at the hub", DEADLINE, || async {
            self.message_count().await == 0
        })
        .await;
    }

    async fn ensure_inboxes(
        &self,
        account: &Account,
        hub: &HubName,
        boxes: &[&str],
    ) -> std::collections::BTreeMap<String, Vec<HubName>> {
        let vault = Arc::new(KeyVault::default());
        vault.mint(
            &RootCredential::BusHubAccount.credential_id().unwrap(),
            nkeys::KeyPair::from_seed(&account.kp.seed().unwrap()).unwrap(),
        );
        let server = NatsHubServer::new(Arc::new(Credentials::new(vault)));
        let record = HubRecord {
            hub_account: account.public_key(),
            operator_public: String::new(),
            operator_key_id: String::new(),
            account_key_id: String::new(),
            tls_key_id: String::new(),
            system_account: String::new(),
            cert_der: vec![],
            spki_sha256: hub.as_str().repeat(4),
            issued: Default::default(),
            removed: Default::default(),
            revocations: Default::default(),
            revocations_pushed: true,
            leaf_port: None,
            admin_port: url_port(&self.server.url()),
            role_generation: None,
            memory_change: None,
            last_renewal: None,
        };
        let specs: Vec<_> = boxes
            .iter()
            .map(|box_id| HubStream::Inbox {
                box_id: (*box_id).to_owned(),
                hub: hub.clone(),
            })
            .collect();
        server.ensure_streams(&record, &specs).await.unwrap()
    }

    async fn assert_stream_missing(&self, name: &str) {
        let error = self.js.get_stream(name).await.unwrap_err();
        assert!(
            matches!(error.kind(), GetStreamErrorKind::JetStream(api) if api.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND),
            "{error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_hub_retires_legacy_inboxes_without_deleting_messages() {
    let Some((rig, hub)) = PurgeRig::start(1, false).await else {
        return;
    };
    let name = hub_name(1);
    for box_id in [A, C] {
        let mut config = config_for(&HubStream::Inbox {
            box_id: box_id.to_owned(),
            hub: name.clone(),
        })
        .unwrap();
        config.name = format!("HUB_INBOX_{box_id}");
        hub.js.create_stream(config).await.unwrap();
    }
    assert_eq!(
        publish(&hub.js, &format!("ck.{C}.{PEER_TAIL}"), "legacy", b"keep")
            .await
            .stream,
        format!("HUB_INBOX_{C}")
    );
    let draining = hub.ensure_inboxes(&rig.hub_account, &name, &[A, C]).await;
    assert!(draining.values().all(Vec::is_empty));
    hub.assert_stream_missing(&format!("HUB_INBOX_{A}")).await;
    let legacy = format!("HUB_INBOX_{C}");
    let stream = hub.js.get_stream(&legacy).await.unwrap();
    let info = stream.cached_info();
    assert_eq!(info.state.messages, 1);
    assert_eq!(info.config.subjects, [legacy]);
    assert_eq!(info.config.max_age, Duration::from_secs(7 * 24 * 60 * 60));
    for box_id in [A, C] {
        assert_eq!(
            publish(
                &hub.js,
                &format!("ck.{box_id}.{PEER_TAIL}"),
                "named",
                b"new"
            )
            .await
            .stream,
            format!("HUB_INBOX_{box_id}_{name}")
        );
    }
}

#[test]
fn handoff_move_grant_pins_exact_hub_api_subjects() {
    let id = BoxId::parse(B).unwrap();
    let hub = hub_name(1);
    let current = hub_inbox_stream_name(&id, &hub);
    let previous = hub_inbox_stream_name(&id, &hub_name(2));
    let hub_subjects = |sources: &[String]| {
        let jwt = mover_grant(&id, "U_TEST", sources, Some(&hub)).jwt_permissions();
        jwt["pub"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .filter(|subject| subject.starts_with(HUB_API_PREFIX))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        hub_subjects(&[current, previous.clone()]),
        [
            format!("$JS.hub.API.STREAM.INFO.HUB_INBOX_{B}_0101010101010101"),
            format!("$JS.hub.API.STREAM.PURGE.HUB_INBOX_{B}_0101010101010101"),
            format!("$JS.hub.API.STREAM.PURGE.HUB_INBOX_{B}_0202020202020202"),
        ]
    );
    assert_eq!(
        hub_subjects(std::slice::from_ref(&previous)),
        [format!("$JS.hub.API.STREAM.PURGE.{previous}")]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_move_grant_reads_only_its_own_hub_inbox() {
    let Some((rig, hub)) = PurgeRig::start(1, false).await else {
        return;
    };
    hub.ensure_inboxes(&rig.hub_account, &rig.leaf.hub, &[A, B])
        .await;
    let user = rig
        .leaf
        .fed_account
        .user_with_claims_for_key("move-drain", |user| {
            mover_grant(
                &rig.leaf.id,
                user,
                &rig.leaf.purge_sources,
                Some(&rig.leaf.hub),
            )
            .jwt_permissions()
        });
    let (errors, mut received) = tokio::sync::mpsc::unbounded_channel();
    let client = async_nats::ConnectOptions::with_credentials(&user.creds)
        .unwrap()
        .custom_inbox_prefix(format!("_INBOX.{}", user.public_key()))
        .event_callback(move |event| {
            let errors = errors.clone();
            async move {
                if let async_nats::Event::ServerError(error) = event {
                    let _ = errors.send(error.to_string());
                }
            }
        })
        .connect(rig.leaf.server.url())
        .await
        .unwrap();
    let own = hub_inbox_stream_name(&rig.leaf.id, &rig.leaf.hub);
    let other = hub_inbox_stream_name(&rig.a_id, &rig.leaf.hub);
    let js = jetstream::with_prefix(client.clone(), HUB_API_PREFIX);
    let stream = js.get_stream(&own).await.unwrap();
    assert_eq!(stream.cached_info().state.messages, 0);
    for denied in [
        format!("{HUB_API_PREFIX}.STREAM.INFO.{other}"),
        format!("{HUB_API_PREFIX}.STREAM.DELETE.{own}"),
    ] {
        client.publish(denied.clone(), "{}".into()).await.unwrap();
        let error = tokio::time::timeout(DEADLINE, received.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            error.contains("Permissions Violation for Publish") && error.contains(&denied),
            "{error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_hub_key_rotation_drains_named_inboxes_before_narrowing_grants() {
    let Some((mut rig, hub)) = PurgeRig::start(100, false).await else {
        return;
    };
    let old = hub_name(1);
    let new = hub_name(2);
    // One previous inbox has a pending delivery, the other is already empty.
    hub.ensure_inboxes(&rig.hub_account, &old, &[A]).await;
    rig.publish(&hub, PEER_TAIL, 1).await;
    let draining = hub.ensure_inboxes(&rig.hub_account, &new, &[A, B]).await;
    assert!(draining[A].is_empty());
    hub.assert_stream_missing(&format!("HUB_INBOX_{A}_{old}"))
        .await;
    assert_eq!(draining[B].as_slice(), std::slice::from_ref(&old));
    assert_eq!(hub.message_count().await, 1);
    let mut allowed = vec![new.clone()];
    allowed.extend(draining[B].clone());
    rig.leaf.set_leaf_grant(&rig.hub_account, &allowed);
    rig.leaf.switch_hub(hub.port, hub.port).await;
    rig.leaf.apply_inbox_route(&allowed).await;
    let mover = rig.move_frames();
    rig.publish(&hub, PEER_TAIL, 2).await;
    hub.wait_empty().await;
    let mut current = hub
        .js
        .get_stream(format!("HUB_INBOX_{B}_{new}"))
        .await
        .unwrap();
    fixture::wait_for("new pin inbox also purged", DEADLINE, || {
        let mut current = current.clone();
        async move { current.info().await.unwrap().state.messages == 0 }
    })
    .await;
    assert_eq!(current.info().await.unwrap().state.last_sequence, 1);
    let peer = rig
        .leaf
        .admin
        .get_stream(&rig.leaf.names.streams().peer)
        .await
        .unwrap();
    assert_eq!(peer.cached_info().state.messages, 2);
    stop(mover).await;

    let drained = hub.ensure_inboxes(&rig.hub_account, &new, &[B]).await;
    hub.assert_stream_missing(&format!("HUB_INBOX_{B}_{old}"))
        .await;
    let (pub_allow, _) = leaf_permissions(&rig.leaf.id, &new, &drained[B]);
    assert!(!pub_allow
        .iter()
        .any(|subject| subject.contains(&format!("HUB_INBOX_{B}_{old}"))));
    assert!(pub_allow.contains(&format!("$JS.hub.API.STREAM.PURGE.HUB_INBOX_{B}_{new}")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_purge_advances_after_acks_but_not_past_an_unfinished_frame() {
    let Some((rig, hub)) = PurgeRig::start(1, false).await else {
        return;
    };
    let wake = rig.block_wake().await;
    let mover = rig.move_frames();
    rig.publish(&hub, PEER_TAIL, 1).await;
    rig.wait_ack("peer", 1).await;
    hub.wait_empty().await;

    rig.publish(&hub, WAKE_TAIL, 2).await;
    rig.publish(&hub, PEER_TAIL, 3).await;
    rig.wait_ack("peer", 3).await;
    fixture::wait_for("earlier WAKE is still waiting", DEADLINE, || async {
        rig.health
            .metrics()
            .contains_key("fed.receive_waiting.wake")
    })
    .await;
    // There has been time for a purge triggered by the later ACK to run.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let state = hub.inbox.clone().info().await.unwrap().state.clone();
    assert_eq!((state.first_sequence, state.messages), (2, 2));

    rig.leaf.admin.update_stream(&wake).await.unwrap();
    rig.wait_ack("wake", 2).await;
    hub.wait_empty().await;
    stop(mover).await;
}

/// An unconfirmed frame stops the purge only as long as the local inbox holds it. A mover
/// that starts after the frame has left the inbox goes on past it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_purge_goes_on_once_the_inbox_dropped_the_unfinished_frame() {
    let Some((rig, hub)) = PurgeRig::start(1, false).await else {
        return;
    };
    let _wake = rig.block_wake().await;
    let mover = rig.move_frames();
    rig.publish(&hub, WAKE_TAIL, 1).await;
    rig.publish(&hub, PEER_TAIL, 2).await;
    rig.wait_ack("peer", 2).await;
    // There has been time to journal the later ACK, and for a purge it could have triggered.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(hub.message_count().await, 2);
    stop(mover).await;

    rig.inbox().await.purge().sequence(2).await.unwrap();
    let mover = rig.move_frames();
    hub.wait_empty().await;
    stop(mover).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_purge_delivers_old_hub_frames_after_a_switch_and_clears_them_on_return() {
    let Some((mut rig, old)) = PurgeRig::start(100, false).await else {
        return;
    };
    let new = PurgeHub::start(
        &rig.bin,
        rig.root.path(),
        "hub-new",
        &rig.hub_account,
        &rig.leaf.id,
        (hub_name(2), 1, false),
    )
    .await;
    rig.publish(&old, PEER_TAIL, 1).await;
    fixture::wait_for("old-hub frame sourced before switch", DEADLINE, || async {
        rig.inbox().await.cached_info().state.last_sequence == 1
    })
    .await;
    let wake = rig.block_wake().await;
    rig.publish(&new, WAKE_TAIL, 2).await;
    rig.leaf.set_leaf_grant(&rig.hub_account, &[hub_name(2)]);
    rig.leaf.switch_hub(old.port, new.port).await;
    new.server.wait_leaf_names(&["box-b"], DEADLINE).await;
    old.server.wait_leaf_names(&[], DEADLINE).await;
    rig.leaf.apply_inbox_route(&[hub_name(2)]).await;
    let mover = rig.move_frames();
    rig.wait_ack("peer", 1).await;
    fixture::wait_for("new-hub WAKE is still waiting", DEADLINE, || async {
        rig.health
            .metrics()
            .contains_key("fed.receive_waiting.wake")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(new.message_count().await, 1);
    assert_eq!(old.message_count().await, 1);

    rig.leaf.admin.update_stream(&wake).await.unwrap();
    rig.wait_ack("wake", 2).await;
    new.wait_empty().await;

    // The old hand-off can source again on this hub; its sender identity is unchanged.
    rig.publish(&new, PEER_TAIL, 1).await;
    rig.wait_ack("peer", 3).await;
    new.wait_empty().await;
    assert_eq!(rig.health.metrics()["fed.inbound_duplicate"], 1);
    let peer = rig
        .leaf
        .admin
        .get_stream(&rig.leaf.names.streams().peer)
        .await
        .unwrap();
    assert_eq!(peer.cached_info().state.messages, 1);
    assert_eq!(old.message_count().await, 1);
    stop(mover).await;

    rig.leaf.set_leaf_grant(&rig.hub_account, &[hub_name(1)]);
    rig.leaf.switch_hub(new.port, old.port).await;
    old.server.wait_leaf_names(&["box-b"], DEADLINE).await;
    rig.leaf.apply_inbox_route(&[hub_name(1)]).await;
    let mover = rig.move_frames();
    rig.publish(&old, PEER_TAIL, 3).await;
    old.wait_empty().await;
    let mut peer = peer;
    assert_eq!(peer.info().await.unwrap().state.messages, 2);
    stop(mover).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_purge_for_the_old_source_reaches_another_hub_and_finds_no_stream() {
    let Some((mut rig, old)) = PurgeRig::start(100, true).await else {
        return;
    };
    let new = PurgeHub::start(
        &rig.bin,
        rig.root.path(),
        "hub-new",
        &rig.hub_account,
        &rig.leaf.id,
        (hub_name(2), 1, false),
    )
    .await;
    let mover = rig.move_frames();
    rig.publish(&old, PEER_TAIL, 1).await;
    rig.wait_ack("peer", 1).await;
    fixture::wait_for(
        "saved cut first refused on its own hub",
        DEADLINE,
        || async {
            rig.health
                .metrics()
                .get("fed.hub_purge_waiting")
                .and_then(Value::as_str)
                .is_some_and(|error| error.contains("stream purge not permitted"))
        },
    )
    .await;
    stop(mover).await;
    rig.publish(&new, PEER_TAIL, 2).await;
    // Keep the old grant so the old request can cross the new link and reach NATS.
    rig.leaf.switch_hub(old.port, new.port).await;
    new.server.wait_leaf_names(&["box-b"], DEADLINE).await;
    let mover = rig.move_frames();
    fixture::wait_for(
        "wrong hub has no stream with the old name",
        DEADLINE,
        || async {
            rig.health
                .metrics()
                .get("fed.hub_purge_waiting")
                .and_then(Value::as_str)
                .is_some_and(|error| error.contains("stream not found"))
        },
    )
    .await;
    assert_eq!(new.message_count().await, 1);
    assert_eq!(old.message_count().await, 1);
    stop(mover).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_purge_refusal_preserves_delivery_without_retrying_the_same_cut() {
    let Some((rig, hub)) = PurgeRig::start(1, true).await else {
        return;
    };
    let mover = rig.move_frames();
    let failures = || {
        rig.health.metrics()["fed.hub_purge_failures"]
            .as_u64()
            .unwrap()
    };
    rig.publish(&hub, PEER_TAIL, 1).await;
    rig.wait_ack("peer", 1).await;
    fixture::wait_for("hub purge refused", DEADLINE, || async {
        let metrics = rig.health.metrics();
        metrics["fed.hub_purge_failures"] == 1
            && metrics["fed.hub_purge_waiting"]
                .as_str()
                .is_some_and(|error| error.contains("stream purge not permitted"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(failures(), 1);

    rig.publish(&hub, PEER_TAIL, 2).await;
    rig.wait_ack("peer", 2).await;
    fixture::wait_for("later confirmed cut attempted", DEADLINE, || async {
        failures() == 2
    })
    .await;
    let peer = rig
        .leaf
        .admin
        .get_stream(&rig.leaf.names.streams().peer)
        .await
        .unwrap();
    assert_eq!(peer.cached_info().state.messages, 2);
    assert_eq!(hub.message_count().await, 2);
    stop(mover).await;
}

/// The server counts the deliveries of a message, so the mover can ask it for a longer
/// delay each time without remembering the message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_message_whose_opening_key_is_refused_comes_back_less_often() {
    let Some((rig, hub)) = PurgeRig::start(1, false).await else {
        return;
    };
    let mut answers = rig
        .leaf
        .fed_admin
        .client()
        .subscribe("$JS.ACK.>")
        .await
        .unwrap();
    rig.leaf.fed_admin.client().flush().await.unwrap();
    rig.vault.refuse.store(true, Ordering::Relaxed);
    let mover = rig.move_frames();
    rig.publish(&hub, PEER_TAIL, 1).await;
    let delays = tokio::time::timeout(2 * DEADLINE, async {
        let mut delays = Vec::new();
        while delays.len() < 2 {
            let answer = answers.next().await.unwrap();
            if let Some(options) = answer.payload.strip_prefix(b"-NAK ") {
                let options: Value = serde_json::from_slice(options).unwrap();
                delays.push(Duration::from_nanos(options["delay"].as_u64().unwrap()));
            }
        }
        delays
    })
    .await
    .expect("the refused message is delivered again");
    // Any other message that has to wait comes back after 1 second, then after 2.
    assert_eq!(delays, [Duration::from_secs(5), Duration::from_secs(10)]);
    stop(mover).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handoff_message_whose_signing_key_is_refused_is_tried_less_often() {
    let Some((rig, _hub)) = PurgeRig::start(1, false).await else {
        return;
    };
    rig.vault.refuse.store(true, Ordering::Relaxed);
    let mover = rig.move_frames();
    publish(
        &jetstream::new(rig.leaf.publisher.clone()),
        &format!("ck.box_{B}.fedsend.{A}.{PEER_TAIL}"),
        FRAME_ID,
        BODY,
    )
    .await;
    let asked = || rig.vault.refused_signatures.lock().unwrap().clone();
    fixture::wait_for("three refused signatures", 3 * DEADLINE, || async {
        asked().len() >= 3
    })
    .await;
    let asked = asked();
    let waits = [asked[1] - asked[0], asked[2] - asked[1]];
    // Any other failure is tried again after 1 second, then after 2.
    assert!(
        waits[0] >= Duration::from_secs(5) && waits[1] >= Duration::from_secs(10),
        "{waits:?}"
    );
    stop(mover).await;
}

#[tokio::test(start_paused = true)]
async fn handoff_starts_at_once_when_a_hub_credential_request_gets_the_key() {
    let (bin, _) = match nats_server_bin() {
        Ok(binary) => binary,
        Err(RigError::MissingBinary { .. })
            if std::env::var_os("CK_BUS_TESTKIT_REQUIRE").is_none() =>
        {
            eprintln!("handoff start rig skipped: nats-server is missing");
            return;
        }
        Err(error) => panic!("real nats-server: {error}"),
    };
    let vault = Arc::new(KeyVault::default());
    let credentials = Arc::new(Credentials::new(vault.clone()));
    let starting = tokio::spawn({
        let credentials = credentials.clone();
        async move { start_once_the_key_is_allowed(&credentials).await }
    });
    // The attempt at second 635 is refused like the ones before it, and the next one is
    // due 10 minutes later. The real clock runs from here on, so only a wake-up can make
    // the hand-off start before this test's deadline.
    tokio::time::sleep(Duration::from_secs(640)).await;
    tokio::time::resume();

    let root = tempfile::tempdir().unwrap();
    let operator = Operator::new("operator");
    let mut server = Server::configure(
        &bin,
        root.path(),
        "box",
        "",
        &operator,
        &[],
        Resolver::Full,
        "",
    );
    server.start().await;
    let system = connect(&server.url(), &operator.sys_user).await;
    let mut ready = Arc::into_inner(ready_without_fedout()).unwrap();
    ready.account.machine_id = B.into();
    ready.system = Arc::new(NatsSystem::from_client(system));
    let (_ready, ready) = tokio::sync::watch::channel(Some(Arc::new(ready)));
    let hub = ReadyHub {
        ready,
        server_url: server.url(),
        credentials,
        store: Store::new(root.path().to_owned()),
        status: Arc::new(|| HubStatus {
            hub: None,
            linked: true,
            state: "ok",
            not_connected: None,
        }),
    };
    for (root, pair) in [
        (
            RootCredential::OperatorSigner,
            nkeys::KeyPair::from_seed(&operator.kp.seed().unwrap()).unwrap(),
        ),
        (
            RootCredential::FederationAccount,
            nkeys::KeyPair::new_account(),
        ),
    ] {
        vault.mint(&root.credential_id().unwrap(), pair);
    }
    assert!(!starting.is_finished());
    if let Err(refusal) = hub.current().await {
        panic!("the request gets the key: {refusal:?}");
    }
    tokio::time::timeout(DEADLINE, starting)
        .await
        .expect("the hand-off starts at once")
        .unwrap();
}

fn recorded_seal(path: &Path, source: u64) -> Option<Vec<u8>> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    connection
        .query_row(
            "SELECT blob FROM sealed WHERE source = ?",
            [source.to_be_bytes()],
            |row| row.get(0),
        )
        .ok()
}

fn assert_quarantine(path: &Path, subject: &str, blob: &[u8]) {
    use sha2::{Digest as _, Sha256};

    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let record: (String, String, String, usize, Vec<u8>) = connection
        .query_row(
            "SELECT subject, origin, reason, size, digest FROM quarantined",
            [],
            |row| {
                let size: i64 = row.get(3)?;
                let size = usize::try_from(size)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(3, size))?;
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, size, row.get(4)?))
            },
        )
        .unwrap();
    assert_eq!(
        record,
        (
            subject.into(),
            A.into(),
            "open_failed".into(),
            blob.len(),
            Sha256::digest(blob).to_vec()
        )
    );
}

async fn wait_metric(health: &Health, name: &str) {
    fixture::wait_for(name, DEADLINE, || async {
        health.metrics()[name].as_u64().unwrap_or_default() > 0
    })
    .await;
}

fn waiting_on(health: &Health, family: &str, reason: &str) -> bool {
    health
        .metrics()
        .get(&format!("fed.receive_waiting.{family}"))
        .and_then(Value::as_str)
        == Some(reason)
}
