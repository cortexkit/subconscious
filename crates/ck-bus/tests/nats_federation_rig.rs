//! Rig for the stock `nats-server` behaviours that `docs/designs/nats-federation.md`
//! depends on. The measured results are written up in
//! `docs/designs/nats-federation-rig-results.md`.
//!
//! Every test is `#[ignore]`d because it needs a real `nats-server` binary, found
//! through `NATS_SERVER_BIN` or `PATH`. A missing binary FAILS the test with a clear
//! message rather than passing: an ignored rig runs only when someone asked for the
//! measurement, and a silent pass would report a measurement that never happened.
//!
//! Run: `cargo test -p ck-bus --test nats_federation_rig -- --ignored --nocapture`
//!
//! Topology per test, in its own temp directory, all on loopback with free ports:
//!
//! ```text
//!  box A server (own operator)          hub server (hub operator)            box B server (own operator)
//!  accounts LOCAL_A, FED_A  --leaf-->   account U (one per user)   <--leaf-- accounts LOCAL_B, FED_B
//!  JetStream domain "a"      (proxy)    JetStream domain "hub"      (proxy)  JetStream domain "b"
//! ```
//!
//! Each leaf remote binds only the box's federation account and authenticates with a
//! user JWT issued by the hub account U. Every leaf link runs through an in-test TCP
//! proxy so a network split can be cut and restored without stopping either server.
//!
//! Keys are generated in-process with the `nkeys` crate. `nsc` is not installed, so
//! operator, account and user JWTs are assembled here in the nats-io/jwt v2 format
//! (header `{"typ":"JWT","alg":"ed25519-nkey"}`, claims, ed25519 signature by the
//! issuer's nkey). All servers run in operator (JWT) mode; the hub uses the `full`
//! (directory) account resolver so account updates can be pushed over `$SYS`.
//!
//! Rig 7 is not a measurement of the stock server but ck-bus's own leaf area driving
//! the engine pair (`ck-nats-server` and `ck-nats-engine`) as the leaf; it needs those
//! two binaries as well (`CK_NATS_SERVER_BIN`, `CK_NATS_ENGINE_BIN`) and `openssl`.
//!
//! Rig 8 runs the same pair as the hub instance (`nats-hub`), configured from ck-bus's
//! hub setup and signing its TLS handshakes through ck-bus, with a second pair as a box
//! joining it. It needs only the two binaries. The rig treats the hub's usual ports as
//! taken, so the hub runs on the next free pair and the leaf connects to the port that the
//! hub names, whatever the computer running the test has on the usual ones.
//!
//! Rigs 9 to 11 run the pair as a leaf against a stock hub whose grants the test changes:
//! which connection is replaced when a leaf's permissions change, after a restart, when
//! the hub refuses the new credential, and shortly before a credential expires.
//!
//! Rig 12 runs the pair as a hub whose admin port another program holds. It needs only the
//! two binaries.
//!
//! Rig 13 runs the pair as a hub that comes back after another computer was the hub, and
//! looks at what is left of its streams. It needs only the two binaries.
//! Rig 14 renews a single computer's hub on request after the vault's TLS key changed.
//!
//! The standalone `tests/hub-module-rig` measures shared hub streams.

#[allow(dead_code)] // The standalone hub-module rig uses the permission fixtures.
#[path = "support/nats_federation.rs"]
mod fixture;

// ck-bus's own modules, for rig 7.
#[allow(dead_code)]
#[path = "../src/bootstrap/mod.rs"]
mod bootstrap;
#[allow(dead_code)]
#[path = "../src/credentials/mod.rs"]
mod credentials;
#[allow(dead_code)]
#[path = "../src/federation/mod.rs"]
mod federation;
#[allow(dead_code)]
#[path = "../src/grants/mod.rs"]
mod grants;
#[allow(dead_code)]
#[path = "../src/issuance/mod.rs"]
mod issuance;
#[allow(dead_code)]
#[path = "../src/membership/mod.rs"]
mod membership;
#[allow(dead_code)]
#[path = "../src/runtime/seams.rs"]
mod runtime;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use async_nats::jetstream::{self, stream};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::process::Command;

use fixture::*;

// ---------------------------------------------------------------------------------
// The three-server rig
// ---------------------------------------------------------------------------------

struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    hub: Server,
    a: Server,
    b: Server,
    proxy_a: Proxy,
    proxy_b: Proxy,
    hub_operator: Operator,
    /// The one per-user account on the hub that both leafs bind into.
    user_account: Account,
    leaf_user_a: User,
    hub_client: User,
    a_local: User,
    a_fed: User,
    b_local: User,
    b_fed: User,
}

impl Rig {
    async fn start(label: &str) -> Rig {
        let bin = nats_server_bin();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("ck-nats-rig-{label}-"))
            .tempdir()
            .expect("rig tempdir");
        let root = tmp.path().to_path_buf();

        let hub_operator = Operator::new("hub-operator");
        let user_account = Account::new("user-u", true);
        let leaf_user_a = user_account.user("leaf-a");
        let leaf_user_b = user_account.user("leaf-b");
        let hub_client = user_account.user("hub-client");

        let mut hub = Server::configure(
            &bin,
            &root,
            "hub",
            "hub",
            &hub_operator,
            &[&user_account],
            Resolver::Full,
            // `no_advertise`: by default the hub puts its own leaf listen address in
            // the INFO it sends each leaf, and the leaf adds that address to its
            // remote's URL list. A leaf that lost its proxied link then redials the
            // hub directly and the split never happens (measured; see the results
            // document).
            "leafnodes { listen: \"127.0.0.1:-1\", no_advertise: true }",
        );
        hub.start().await;
        // The ports file names only client and monitoring listeners; `/varz`
        // reports the leafnode listener the hub bound.
        let hub_leaf_port = http_get(hub.http_port, "/varz")
            .await
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .and_then(|varz| varz["leaf"]["port"].as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .expect("hub /varz reports its bound leafnode port");
        let proxy_a = Proxy::start(hub_leaf_port).await;
        let proxy_b = Proxy::start(hub_leaf_port).await;

        let (a, a_local, a_fed) = Self::box_server(&bin, &root, "a", &leaf_user_a, &proxy_a);
        let (b, b_local, b_fed) = Self::box_server(&bin, &root, "b", &leaf_user_b, &proxy_b);
        let (mut a, mut b) = (a, b);
        a.start().await;
        b.start().await;
        hub.wait_leaf_names(&["box-a", "box-b"], Duration::from_secs(20))
            .await;

        Rig {
            _tmp: tmp,
            root,
            hub,
            a,
            b,
            proxy_a,
            proxy_b,
            hub_operator,
            user_account,
            leaf_user_a,
            hub_client,
            a_local,
            a_fed,
            b_local,
            b_fed,
        }
    }

    /// One box: its own operator, a LOCAL account and a FED account, and a leaf remote
    /// that binds ONLY the FED account to the hub, authenticating as `leaf_user`.
    fn box_server(
        bin: &Path,
        root: &Path,
        tag: &str,
        leaf_user: &User,
        proxy: &Proxy,
    ) -> (Server, User, User) {
        let operator = Operator::new(&format!("box-{tag}-operator"));
        let local = Account::new(&format!("box-{tag}-local"), true);
        let fed = Account::new(&format!("box-{tag}-fed"), true);
        let creds_path = root.join(format!("leaf-{tag}.creds"));
        std::fs::write(&creds_path, &leaf_user.creds).expect("leaf creds");
        let extra = format!(
            "leafnodes {{\n  remotes: [\n    {{ url: \"nats-leaf://127.0.0.1:{port}\", \
             credentials: \"{creds}\", account: \"{fed}\" }}\n  ]\n}}",
            port = proxy.port,
            creds = creds_path.display(),
            fed = fed.public_key(),
        );
        let server = Server::configure(
            bin,
            root,
            &format!("box-{tag}"),
            tag,
            &operator,
            &[&local, &fed],
            Resolver::Memory,
            &extra,
        );
        let local_user = local.user(&format!("box-{tag}-local-client"));
        let fed_user = fed.user(&format!("box-{tag}-fed-client"));
        (server, local_user, fed_user)
    }

    fn leaf_creds_path(&self, tag: &str) -> PathBuf {
        self.root.join(format!("leaf-{tag}.creds"))
    }

    /// Signs the user account's current claims with the hub operator and pushes them
    /// through the hub's `$SYS.REQ.CLAIMS.UPDATE`, returning the server's reply.
    async fn push_user_account(&mut self) -> String {
        self.user_account.iat = (self.user_account.iat + 1).max(unix_now());
        let jwt = self.user_account.jwt(&self.hub_operator.kp);
        let sys = connect(&self.hub.url(), &self.hub_operator.sys_user).await;
        let reply = sys
            .request("$SYS.REQ.CLAIMS.UPDATE", jwt.into())
            .await
            .expect("claims update request");
        String::from_utf8_lossy(&reply.payload).into_owned()
    }
}

/// Core NATS is at-most-once and subscription interest crosses leafs asynchronously,
/// so the first cross-machine message is re-published until it lands. Returns how
/// many attempts that took.
async fn publish_until_received(
    publisher: &async_nats::Client,
    subject: &str,
    subscriber: &mut async_nats::Subscriber,
    limit: Duration,
) -> u32 {
    let start = Instant::now();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        publisher
            .publish(subject.to_string(), format!("probe-{attempt}").into())
            .await
            .expect("publish");
        publisher.flush().await.expect("flush");
        let deadline = Instant::now() + Duration::from_millis(200);
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline.into(), subscriber.next()).await
        {
            if msg.subject.as_str() == subject {
                return attempt;
            }
        }
        assert!(
            start.elapsed() < limit,
            "no message on {subject} after {attempt} attempts in {limit:?}"
        );
    }
}

/// Subscribes to `subject` and returns only once the server has registered the
/// subscription.
///
/// `async_nats::Client::flush` only drains the client's socket write buffer; it sends no
/// PING, so it does not wait for the server to process the SUB. The server reads each
/// connection independently, so a PUB sent right afterwards on ANOTHER connection can be
/// processed first and routed to nobody (measured in the revocation test: the server's
/// trace showed the other client's PUB 7 µs before this client's SUB). The server does
/// process one connection's commands in order, so publishing a marker on the same
/// connection and receiving it back proves the SUB is in place. The marker is consumed
/// here and never reaches the caller.
async fn subscribe_confirmed(client: &async_nats::Client, subject: &str) -> async_nats::Subscriber {
    subscribe_confirmed_via(client, subject, subject).await
}

/// `subscribe_confirmed` for a wildcard subscription, which cannot be published to:
/// the marker goes to `marker_subject`, a literal subject the wildcard covers.
async fn subscribe_confirmed_via(
    client: &async_nats::Client,
    subject: &str,
    marker_subject: &str,
) -> async_nats::Subscriber {
    let mut sub = client
        .subscribe(subject.to_string())
        .await
        .expect("subscribe");
    let marker = format!("subscription-registered-{}", client.new_inbox());
    client
        .publish(marker_subject.to_string(), marker.clone().into())
        .await
        .expect("publish subscription marker");
    client.flush().await.expect("flush");
    let msg = tokio::time::timeout(Duration::from_secs(5), sub.next())
        .await
        .unwrap_or_else(|_| panic!("the server never echoed the marker on {subject}"))
        .expect("subscription closed before its marker arrived");
    assert_eq!(
        msg.payload.as_ref(),
        marker.as_bytes(),
        "the first message on a fresh subscription must be its own marker"
    );
    sub
}

/// Everything that arrives on `sub` within `window`, as `(subject, payload)`.
async fn drain(sub: &mut async_nats::Subscriber, window: Duration) -> Vec<(String, String)> {
    let deadline = Instant::now() + window;
    let mut got = Vec::new();
    while let Ok(Some(msg)) = tokio::time::timeout_at(deadline.into(), sub.next()).await {
        got.push((
            msg.subject.to_string(),
            String::from_utf8_lossy(&msg.payload).into_owned(),
        ));
    }
    got
}

async fn stream_messages(js: &jetstream::Context, name: &str) -> u64 {
    match js.get_stream(name).await {
        Ok(stream) => stream.cached_info().state.messages,
        Err(_) => 0,
    }
}

/// `(sequence, subject, payload)` for every message currently in the stream.
async fn stream_contents(js: &jetstream::Context, name: &str) -> Vec<(u64, String, String)> {
    let stream = js.get_stream(name).await.expect("get stream");
    let state = stream.cached_info().state.clone();
    let mut out = Vec::new();
    if state.messages == 0 {
        return out;
    }
    for seq in state.first_sequence..=state.last_sequence {
        if let Ok(msg) = stream.get_raw_message(seq).await {
            out.push((
                seq,
                msg.subject.to_string(),
                String::from_utf8_lossy(&msg.payload).into_owned(),
            ));
        }
    }
    out
}

async fn js_publish(
    js: &jetstream::Context,
    subject: &str,
    payload: &str,
) -> Result<String, String> {
    let ack = tokio::time::timeout(Duration::from_secs(5), async {
        js.publish(subject.to_string(), payload.to_string().into())
            .await
            .map_err(|e| format!("publish: {e}"))?
            .await
            .map_err(|e| format!("ack: {e}"))
    })
    .await
    .map_err(|_| "no ack within 5s".to_string())??;
    Ok(format!(
        "stream={} seq={} domain={}",
        ack.stream, ack.sequence, ack.domain
    ))
}

// ---------------------------------------------------------------------------------
// 1. Leaf routing into a per-user hub account
// ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the nats-server binary"]
async fn rig1_leaf_routing_into_per_user_hub_account() {
    let _serial = RIG_LOCK.lock().await;
    let rig = Rig::start("routing").await;
    let user_pub = rig.user_account.public_key();

    let leafs = rig.hub.leafs().await;
    for (name, account) in &leafs {
        note(
            1,
            format!("hub /leafz: leaf {name} bound to hub account {account}"),
        );
    }
    assert_eq!(leafs.len(), 2, "both boxes must hold a leaf to the hub");
    assert!(
        leafs.iter().all(|(_, account)| *account == user_pub),
        "both leafs must bind into the one per-user hub account {user_pub}"
    );

    let a = connect(&rig.a.url(), &rig.a_fed).await;
    let b = connect(&rig.b.url(), &rig.b_fed).await;
    let mut inbox = b.subscribe("ck.b.peer.>").await.expect("subscribe");
    b.flush().await.expect("flush");
    let attempts = publish_until_received(
        &a,
        "ck.b.peer.agent_rig1",
        &mut inbox,
        Duration::from_secs(10),
    )
    .await;
    note(
        1,
        format!(
            "A FED -> B FED on ck.b.peer.agent_rig1 arrived after {attempts} publish attempt(s)"
        ),
    );

    for i in 0..5 {
        a.publish("ck.b.peer.agent_rig1", format!("steady-{i}").into())
            .await
            .expect("publish");
    }
    a.flush().await.expect("flush");
    let steady: Vec<String> = drain(&mut inbox, Duration::from_secs(2))
        .await
        .into_iter()
        .map(|(_, payload)| payload)
        .filter(|payload| payload.starts_with("steady-"))
        .collect();
    note(1, format!("steady-state messages at B: {steady:?}"));
    assert_eq!(
        steady,
        (0..5).map(|i| format!("steady-{i}")).collect::<Vec<_>>(),
        "every steady-state message must arrive at B in order"
    );
    rig.hub.print_log(1, &["Leafnode connection created"]);
    note(
        1,
        "RESULT: PASS - A's FED account reaches B's FED account through the per-user hub account",
    );
}

// ---------------------------------------------------------------------------------
// 2. Local subjects stay off the leaf
// ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the nats-server binary"]
async fn rig2_local_subjects_stay_off_the_leaf() {
    let _serial = RIG_LOCK.lock().await;
    let rig = Rig::start("local").await;

    let hub = connect(&rig.hub.url(), &rig.hub_client).await;
    let a_local = connect(&rig.a.url(), &rig.a_local).await;
    let a_fed = connect(&rig.a.url(), &rig.a_fed).await;
    let b_fed = connect(&rig.b.url(), &rig.b_fed).await;
    let b_local = connect(&rig.b.url(), &rig.b_local).await;

    // The widest possible hub-side interest in the user account. Each `>` is confirmed
    // registered before anything is published, so an empty drain below means nothing
    // arrived, not that the subscription was not yet in place.
    let mut hub_all = subscribe_confirmed_via(&hub, ">", "rig.marker.hub").await;
    let mut b_fed_all = subscribe_confirmed_via(&b_fed, ">", "rig.marker.b_fed").await;
    let mut b_local_all = subscribe_confirmed_via(&b_local, ">", "rig.marker.b_local").await;

    // Positive control: the hub's `>` really does pull A's FED traffic across, so a
    // silent hub subscription below means the subject stayed home, not a dead probe.
    let attempts = publish_until_received(
        &a_fed,
        "ck.a.peer.fed_control",
        &mut hub_all,
        Duration::from_secs(10),
    )
    .await;
    note(
        2,
        format!("control: A FED publish reached hub `>` after {attempts} attempt(s)"),
    );

    for i in 0..20 {
        for subject in [
            "ck.a.peer.agent_local",
            "ck.b.peer.agent_local",
            "ck.a.room.rm_local",
        ] {
            a_local
                .publish(subject, format!("LOCAL-{i}").into())
                .await
                .expect("local publish");
        }
    }
    a_local.flush().await.expect("flush");
    a_fed
        .publish("ck.a.peer.fed_control", "after-local".into())
        .await
        .expect("publish");
    a_fed.flush().await.expect("flush");

    let hub_seen = drain(&mut hub_all, Duration::from_secs(2)).await;
    let b_fed_seen = drain(&mut b_fed_all, Duration::from_millis(500)).await;
    let b_local_seen = drain(&mut b_local_all, Duration::from_millis(500)).await;
    let leaked = |seen: &[(String, String)]| {
        seen.iter()
            .filter(|(_, payload)| payload.starts_with("LOCAL-"))
            .count()
    };
    note(
        2,
        format!(
            "after 60 LOCAL publishes on A: hub `>` saw {} message(s) ({} LOCAL), B FED `>` saw {} LOCAL, B LOCAL `>` saw {} LOCAL",
            hub_seen.len(),
            leaked(&hub_seen),
            leaked(&b_fed_seen),
            leaked(&b_local_seen)
        ),
    );
    assert!(
        hub_seen.iter().any(|(_, payload)| payload == "after-local"),
        "the trailing FED control must reach the hub, or the silence proves nothing"
    );
    assert_eq!(
        leaked(&hub_seen),
        0,
        "A LOCAL traffic reached the hub: {hub_seen:?}"
    );
    assert_eq!(leaked(&b_fed_seen), 0, "A LOCAL traffic reached B FED");
    assert_eq!(leaked(&b_local_seen), 0, "A LOCAL traffic reached B LOCAL");

    // Reverse direction: a hub publish on a subject A's LOCAL account listens to.
    let mut a_local_all = subscribe_confirmed_via(&a_local, ">", "rig.marker.a_local").await;
    let mut a_fed_peer = a_fed.subscribe("ck.a.peer.>").await.expect("a fed sub");
    a_fed.flush().await.expect("flush");
    let attempts = publish_until_received(
        &hub,
        "ck.a.peer.agent_local",
        &mut a_fed_peer,
        Duration::from_secs(10),
    )
    .await;
    let a_local_seen = drain(&mut a_local_all, Duration::from_secs(1)).await;
    note(
        2,
        format!(
            "reverse: hub publish reached A FED after {attempts} attempt(s); A LOCAL `>` saw {} message(s)",
            a_local_seen.len()
        ),
    );
    assert!(
        a_local_seen.is_empty(),
        "hub traffic reached A LOCAL: {a_local_seen:?}"
    );
    note(
        2,
        "RESULT: PASS - nothing in a box's LOCAL account crosses the leaf in either direction",
    );
}

// ---------------------------------------------------------------------------------
// 3. Stream sourcing across a split
// ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the nats-server binary"]
async fn rig3_stream_sourcing_across_a_split() {
    let _serial = RIG_LOCK.lock().await;
    let mut rig = Rig::start("split").await;
    let recipient = "ck.b.peer.agent_rig3";

    let hub_js = jetstream::new(connect(&rig.hub.url(), &rig.hub_client).await);
    let a_js = jetstream::new(connect(&rig.a.url(), &rig.a_fed).await);

    // Sender-side outbox on A. Its subjects are sender-namespaced (`ckout.a.>`) so no
    // other stream's subject interest overlaps it; the hub sources it and rewrites the
    // subject back into the recipient's inbox family.
    a_js.create_stream(stream::Config {
        name: "CK_A_OUTBOX".into(),
        subjects: vec!["ckout.a.>".into()],
        storage: stream::StorageType::File,
        discard: stream::DiscardPolicy::New,
        max_age: Duration::from_secs(3 * 24 * 3600),
        ..Default::default()
    })
    .await
    .expect("create A outbox");

    // The hub holds every box's inbox subjects for the user, as the design's
    // store-and-forward hop does, and also sources A's outbox.
    hub_js
        .create_stream(stream::Config {
            name: "CK_HUB_PEER".into(),
            subjects: vec!["ck.*.peer.>".into()],
            storage: stream::StorageType::File,
            discard: stream::DiscardPolicy::New,
            max_age: Duration::from_secs(3 * 24 * 3600),
            sources: Some(vec![stream::Source {
                name: "CK_A_OUTBOX".into(),
                external: Some(stream::External {
                    api_prefix: "$JS.a.API".into(),
                    delivery_prefix: None,
                }),
                subject_transforms: vec![stream::SubjectTransform {
                    source: "ckout.a.>".into(),
                    destination: "ck.>".into(),
                }],
                ..Default::default()
            }]),
            ..Default::default()
        })
        .await
        .expect("create hub stream");

    // B's inbox binds no subjects of its own: it only sources its filter from the hub,
    // so a message reaches it by exactly one path.
    let b_config = stream::Config {
        name: "CK_B_INBOX".into(),
        storage: stream::StorageType::File,
        sources: Some(vec![stream::Source {
            name: "CK_HUB_PEER".into(),
            filter_subject: Some("ck.b.peer.>".into()),
            external: Some(stream::External {
                api_prefix: "$JS.hub.API".into(),
                delivery_prefix: None,
            }),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let b_js = jetstream::new(connect(&rig.b.url(), &rig.b_fed).await);
    b_js.create_stream(b_config).await.expect("create B inbox");

    // Warm-up: wait until the hub stream's subject interest has crossed A's leaf.
    wait_for(
        "hub stream reachable from A",
        Duration::from_secs(10),
        || {
            let js = a_js.clone();
            async move { js_publish(&js, "ck.z.peer.warmup", "warmup").await.is_ok() }
        },
    )
    .await;

    let mut expected = Vec::new();
    for i in 1..=3 {
        let payload = format!("m{i:02}");
        let ack = js_publish(&a_js, recipient, &payload)
            .await
            .expect("publish");
        note(3, format!("connected: {payload} acked {ack}"));
        expected.push(payload);
    }
    let js = b_js.clone();
    wait_for("B inbox == 3", Duration::from_secs(20), || {
        let js = js.clone();
        async move { stream_messages(&js, "CK_B_INBOX").await == 3 }
    })
    .await;

    // Phase A: network split between B and the hub (both servers keep running).
    rig.proxy_b.cut();
    rig.hub
        .wait_leaf_names(&["box-a"], Duration::from_secs(20))
        .await;
    note(3, "split: B's leaf link cut; hub /leafz shows only box-a");
    for i in 4..=8 {
        let payload = format!("m{i:02}");
        let ack = js_publish(&a_js, recipient, &payload)
            .await
            .expect("publish during split");
        note(3, format!("during B split: {payload} acked {ack}"));
        expected.push(payload);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let during = stream_messages(&b_js, "CK_B_INBOX").await;
    note(3, format!("B inbox during split holds {during} message(s)"));
    assert_eq!(during, 3, "nothing can reach B while its link is cut");
    rig.proxy_b.restore();
    let js = b_js.clone();
    let caught_up = wait_for(
        "B inbox == 8 after restore",
        Duration::from_secs(120),
        || {
            let js = js.clone();
            async move { stream_messages(&js, "CK_B_INBOX").await == 8 }
        },
    )
    .await;
    note(
        3,
        format!("link restored: B caught up to 8 in {caught_up:?}"),
    );

    // Phase B: B's server itself is down (a closed laptop), then restarts from disk.
    rig.b.stop().await;
    rig.hub
        .wait_leaf_names(&["box-a"], Duration::from_secs(20))
        .await;
    for i in 9..=10 {
        let payload = format!("m{i:02}");
        let ack = js_publish(&a_js, recipient, &payload)
            .await
            .expect("publish while B down");
        note(
            3,
            format!("while B's server is stopped: {payload} acked {ack}"),
        );
        expected.push(payload);
    }
    rig.b.start().await;
    let b_js = jetstream::new(connect(&rig.b.url(), &rig.b_fed).await);
    let js = b_js.clone();
    let caught_up = wait_for(
        "B inbox == 10 after restart",
        Duration::from_secs(120),
        || {
            let js = js.clone();
            async move { stream_messages(&js, "CK_B_INBOX").await == 10 }
        },
    )
    .await;
    note(3, format!("B restarted: caught up to 10 in {caught_up:?}"));

    // Phase C: the SENDER is split and publishes straight to the recipient subject,
    // which is what the design's text describes (A publishes `ck.{b}.peer.…`).
    rig.proxy_a.cut();
    rig.hub
        .wait_leaf_names(&["box-b"], Duration::from_secs(20))
        .await;
    let direct = js_publish(&a_js, recipient, "lost-11").await;
    note(
        3,
        format!("A split, direct publish to {recipient}: {direct:?} (no stream on A binds it)"),
    );
    rig.proxy_a.restore();
    rig.hub
        .wait_leaf_names(&["box-a", "box-b"], Duration::from_secs(20))
        .await;

    // Phase D: the sender is split but writes to its local outbox, which the hub sources.
    let outbox_subject = "ckout.a.b.peer.agent_rig3";
    let ack = js_publish(&a_js, outbox_subject, "o00")
        .await
        .expect("outbox publish");
    note(3, format!("connected: o00 into A outbox acked {ack}"));
    expected.push("o00".into());
    let js = b_js.clone();
    wait_for(
        "B inbox == 11 (outbox path live)",
        Duration::from_secs(60),
        || {
            let js = js.clone();
            async move { stream_messages(&js, "CK_B_INBOX").await == 11 }
        },
    )
    .await;
    rig.proxy_a.cut();
    rig.hub
        .wait_leaf_names(&["box-b"], Duration::from_secs(20))
        .await;
    for i in 1..=3 {
        let payload = format!("o{i:02}");
        let ack = js_publish(&a_js, outbox_subject, &payload)
            .await
            .expect("outbox publish during A split");
        note(
            3,
            format!("during A split: {payload} into A outbox acked {ack}"),
        );
        expected.push(payload);
    }
    rig.proxy_a.restore();
    let js = b_js.clone();
    let caught_up = wait_for(
        "B inbox == 14 after A restore",
        Duration::from_secs(120),
        || {
            let js = js.clone();
            async move { stream_messages(&js, "CK_B_INBOX").await == 14 }
        },
    )
    .await;
    note(3, format!("A restored: B caught up to 14 in {caught_up:?}"));

    // Settle, then read B's inbox back: every message exactly once, in order.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let contents = stream_contents(&b_js, "CK_B_INBOX").await;
    let got: Vec<String> = contents.iter().map(|(_, _, p)| p.clone()).collect();
    for (seq, subject, payload) in &contents {
        note(3, format!("B inbox seq {seq}: {subject} {payload}"));
    }
    let hub_contents = stream_contents(&hub_js, "CK_HUB_PEER").await;
    note(
        3,
        format!(
            "hub stream holds {} message(s); `lost-11` present: {}",
            hub_contents.len(),
            hub_contents.iter().any(|(_, _, p)| p == "lost-11")
        ),
    );
    rig.a.print_log(
        3,
        &["Leafnode connection created", "Leafnode connection closed"],
    );
    rig.b.print_log(
        3,
        &["Leafnode connection created", "Leafnode connection closed"],
    );
    assert_eq!(
        got, expected,
        "B must hold every message exactly once, in order"
    );
    assert!(
        direct.is_err(),
        "a direct publish during a sender split had nowhere to land"
    );
    assert!(
        !got.iter().any(|p| p == "lost-11"),
        "the direct publish during the sender split must not reappear"
    );
    note(
        3,
        "RESULT: PASS - recipient splits (link cut and server restart) and a sender split through an outbox all caught up exactly once, in order; a direct publish during a sender split is lost",
    );
}

// ---------------------------------------------------------------------------------
// 4. Subject-filtered purge of one recipient's inbox
// ---------------------------------------------------------------------------------

async fn per_recipient_counts(stream: &stream::Stream) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let subjects = stream
        .info_with_subjects("ck.*.peer.>")
        .await
        .expect("info with subjects");
    let mut subjects = std::pin::pin!(subjects);
    while let Some(item) = subjects.next().await {
        let (subject, count) = item.expect("subject count");
        let recipient = subject.split('.').nth(1).unwrap_or_default().to_string();
        *counts.entry(recipient).or_insert(0) += count;
    }
    counts
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the nats-server binary"]
async fn rig4_subject_filtered_purge_of_one_inbox() {
    let _serial = RIG_LOCK.lock().await;
    let rig = Rig::start("purge").await;
    let hub_js = jetstream::new(connect(&rig.hub.url(), &rig.hub_client).await);
    let stream = hub_js
        .create_stream(stream::Config {
            name: "CK_HUB_PEER".into(),
            subjects: vec!["ck.*.peer.>".into()],
            storage: stream::StorageType::File,
            ..Default::default()
        })
        .await
        .expect("create hub stream");

    let recipients = ["b", "c", "d"];
    for i in 0..12 {
        let recipient = recipients[i % 3];
        js_publish(
            &hub_js,
            &format!("ck.{recipient}.peer.agent_{i}"),
            &format!("{recipient}-{i}"),
        )
        .await
        .expect("publish");
    }
    let before = per_recipient_counts(&stream).await;
    note(
        4,
        format!("before purge, messages per recipient: {before:?}"),
    );

    let purge = stream
        .purge()
        .filter("ck.b.peer.>")
        .await
        .expect("filtered purge");
    note(
        4,
        format!(
            "purge filter ck.b.peer.> -> success={} purged={}",
            purge.success, purge.purged
        ),
    );
    let after = per_recipient_counts(&stream).await;
    note(4, format!("after purge, messages per recipient: {after:?}"));
    let remaining: Vec<String> = stream_contents(&hub_js, "CK_HUB_PEER")
        .await
        .into_iter()
        .map(|(seq, _, payload)| format!("{seq}:{payload}"))
        .collect();
    note(4, format!("remaining seq:payload: {remaining:?}"));

    assert_eq!(purge.purged, 4, "exactly B's four messages are purged");
    assert_eq!(after.get("b"), None, "B's inbox is empty");
    assert_eq!(after.get("c"), before.get("c"), "C is untouched");
    assert_eq!(after.get("d"), before.get("d"), "D is untouched");
    assert!(
        remaining.iter().all(|entry| !entry.contains(":b-")),
        "no B payload survives"
    );
    note(
        4,
        "RESULT: PASS - a subject-filtered purge removes one recipient's messages and nothing else",
    );
}

// ---------------------------------------------------------------------------------
// 5. SignatureCB and keeping the leaf key off disk
// ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the nats-server binary"]
async fn rig5_leaf_signature_callback_and_key_on_disk() {
    let _serial = RIG_LOCK.lock().await;
    let bin = nats_server_bin();
    let version = Command::new(&bin)
        .arg("--version")
        .output()
        .await
        .expect("nats-server --version");
    let version = String::from_utf8_lossy(&version.stdout).trim().to_string();
    note(5, format!("binary: {} reports `{version}`", bin.display()));
    assert!(version.contains("v2.15.0"), "rig is pinned to v2.15.0");

    // The config file has no key for a signing callback: `SignatureCB` exists only on
    // the Go `RemoteLeafOpts` struct. Offer the obvious spellings and let the parser
    // answer.
    let tmp = tempfile::tempdir().expect("tempdir");
    for key in ["signature_cb", "signature", "sign_callback"] {
        let conf = tmp.path().join(format!("{key}.conf"));
        std::fs::write(
            &conf,
            format!(
                // `-t` only parses the file, so no port is ever bound.
                "listen: \"127.0.0.1:-1\"\nleafnodes {{ remotes: [ {{ url: \"nats-leaf://127.0.0.1:1\", {key}: \"vault\" }} ] }}\n"
            ),
        )
        .expect("conf");
        let out = Command::new(&bin)
            .arg("-t")
            .arg("-c")
            .arg(&conf)
            .output()
            .await
            .expect("nats-server -t");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        note(
            5,
            format!(
                "config remote key `{key}`: exit={:?} output={}",
                out.status.code(),
                text.trim()
            ),
        );
        assert!(
            !out.status.success(),
            "config key `{key}` must not be accepted"
        );
    }

    // The stock alternative is a creds file. It is read at EVERY connect and
    // reconnect, so it must exist whenever the leaf dials, not only at startup.
    let rig = Rig::start("creds").await;
    let creds = rig.leaf_creds_path("a");
    std::fs::remove_file(&creds).expect("remove creds");
    note(
        5,
        "A connected; its creds file is now deleted; cutting A's link",
    );
    rig.proxy_a.cut();
    rig.hub
        .wait_leaf_names(&["box-b"], Duration::from_secs(20))
        .await;
    rig.proxy_a.restore();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let leafs_without_file = rig.hub.leafs().await;
    note(
        5,
        format!(
            "4s after restoring the link with no creds file, hub leafs: {:?}",
            leafs_without_file
                .iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
        ),
    );
    rig.a.print_log(5, &["redentials", "no such file"]);
    assert!(
        !leafs_without_file.iter().any(|(name, _)| name == "box-a"),
        "the leaf cannot reconnect once its creds file is gone"
    );
    std::fs::write(&creds, &rig.leaf_user_a.creds).expect("rewrite creds");
    let back = rig
        .hub
        .wait_leaf_names(&["box-a", "box-b"], Duration::from_secs(20))
        .await;
    note(
        5,
        format!("creds file written back: leaf reconnected in {back:?}"),
    );
    note(
        5,
        "RESULT: SignatureCB is Go-API only (server/opts.go RemoteLeafOpts, v2.15.0); stock config needs creds/nkey material readable at every (re)connect",
    );
}

// ---------------------------------------------------------------------------------
// 6. Revoking one user
// ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the nats-server binary"]
async fn rig6_revoking_one_user() {
    let _serial = RIG_LOCK.lock().await;
    let mut rig = Rig::start("revoke").await;
    let u1 = rig.user_account.user("client-u1");
    let u2 = rig.user_account.user("client-u2");

    let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = events.clone();
    let c1 = async_nats::ConnectOptions::with_credentials(&u1.creds)
        .expect("creds")
        .event_callback(move |event| {
            let sink = sink.clone();
            async move {
                sink.lock().expect("events").push(event.to_string());
            }
        })
        .connect(rig.hub.url())
        .await
        .expect("u1 connect");
    let c2 = connect(&rig.hub.url(), &u2).await;
    let mut c2_sub = subscribe_confirmed(&c2, "rev.check").await;
    c1.publish("rev.check", "before".into()).await.expect("pub");
    c1.flush().await.expect("flush");
    let before = drain(&mut c2_sub, Duration::from_millis(500)).await;
    note(
        6,
        format!("before revocation: u2 received {before:?} from u1"),
    );
    assert_eq!(before.len(), 1, "both users work before revocation");

    // Revoke u1 only, by account JWT revocation pushed to the hub's resolver.
    rig.user_account
        .revocations
        .insert(u1.public_key(), unix_now());
    let reply = rig.push_user_account().await;
    note(
        6,
        format!("revoke u1: $SYS.REQ.CLAIMS.UPDATE reply {reply}"),
    );

    let sink = events.clone();
    wait_for("u1 disconnect event", Duration::from_secs(10), move || {
        let sink = sink.clone();
        async move {
            sink.lock()
                .expect("events")
                .iter()
                .any(|e| e.contains("disconnected"))
        }
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    note(
        6,
        format!("u1 client events: {:?}", events.lock().expect("events")),
    );
    note(
        6,
        format!("u1 connection state: {:?}", c1.connection_state()),
    );
    let fresh = async_nats::ConnectOptions::with_credentials(&u1.creds)
        .expect("creds")
        .connect(rig.hub.url())
        .await;
    let refused = fresh.as_ref().err().map(|e| e.to_string());
    note(6, format!("fresh connect as u1: {refused:?}"));
    assert!(
        refused.is_some(),
        "a revoked user's new connection must be refused"
    );
    assert_ne!(
        c1.connection_state(),
        async_nats::connection::State::Connected,
        "u1's own reconnects must fail"
    );

    // u2 is untouched: its existing connection and a fresh one both still work.
    c2.publish("rev.check", "after".into()).await.expect("pub");
    c2.flush().await.expect("flush");
    let after = drain(&mut c2_sub, Duration::from_millis(500)).await;
    let c2_fresh = async_nats::ConnectOptions::with_credentials(&u2.creds)
        .expect("creds")
        .connect(rig.hub.url())
        .await;
    note(
        6,
        format!(
            "u2 after u1's revocation: existing connection received {after:?}, fresh connect ok={}",
            c2_fresh.is_ok()
        ),
    );
    assert_eq!(after.len(), 1, "u2's existing connection keeps working");
    assert!(c2_fresh.is_ok(), "u2 can still connect");

    // The design's case: revoke one machine's leaf credential. Box A's leaf must be
    // dropped and refused; box B's leaf, in the same account, keeps routing.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    rig.user_account
        .revocations
        .insert(rig.leaf_user_a.public_key(), unix_now());
    let reply = rig.push_user_account().await;
    note(
        6,
        format!("revoke leaf-a: $SYS.REQ.CLAIMS.UPDATE reply {reply}"),
    );
    let dropped = rig
        .hub
        .wait_leaf_names(&["box-b"], Duration::from_secs(10))
        .await;
    note(
        6,
        format!("hub /leafz shows only box-b {dropped:?} after the update"),
    );
    tokio::time::sleep(Duration::from_secs(4)).await;
    let leafs = rig.hub.leafs().await;
    note(
        6,
        format!(
            "4s later hub leafs: {:?}",
            leafs.iter().map(|(n, _)| n).collect::<Vec<_>>()
        ),
    );
    assert!(
        !leafs.iter().any(|(name, _)| name == "box-a"),
        "box-a's leaf must stay refused"
    );
    let hub = connect(&rig.hub.url(), &rig.hub_client).await;
    let b = connect(&rig.b.url(), &rig.b_fed).await;
    let mut b_inbox = b.subscribe("ck.b.peer.>").await.expect("sub");
    b.flush().await.expect("flush");
    let attempts = publish_until_received(
        &hub,
        "ck.b.peer.agent_rig6",
        &mut b_inbox,
        Duration::from_secs(10),
    )
    .await;
    note(
        6,
        format!("box-b still receives hub traffic (after {attempts} attempt(s))"),
    );
    rig.hub
        .print_log(6, &["evoked", "Authorization", "authorization"]);
    rig.a
        .print_log(6, &["evoked", "Authorization", "authorization"]);
    note(
        6,
        "RESULT: PASS - account-JWT revocation closes the revoked user's connection (client or leaf) and refuses its reconnect; other users in the account are unaffected",
    );
}

// ---------------------------------------------------------------------------------
// 7. ck-bus's leaf area and the engine pair against a hub with its own operator
// ---------------------------------------------------------------------------------

mod leaf_link {
    use std::{
        path::{Path, PathBuf},
        process::Stdio,
        sync::{
            atomic::{AtomicI64, AtomicUsize, Ordering},
            Arc, Mutex as StdMutex,
        },
        time::Duration,
    };

    use async_trait::async_trait;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use cortexkit_bus_naming::federation::{
        hub_module_grant, leaf_user_grant, module_deliver_prefix, BoxId, HubFile, HubName,
        CUTS_STREAM,
    };
    use futures_util::StreamExt;
    use nkeys::KeyPair;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use subc_protocol::{
        Flags, Frame, FrameType, ModuleHelloAckBody, ModuleHelloBody, Priority, PROTOCOL_VERSION,
    };
    use subc_transport::{
        authenticate_server,
        connection_file::{
            generate_daemon_id, generate_key, write_atomic, ConnectionInfo, Endpoint,
            SCHEMA_VERSION,
        },
        read_frame, write_frame,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
        process::{Child, Command},
        sync::{mpsc, watch},
        task::JoinHandle,
        time::timeout,
    };

    use super::{
        b64url, http_get, js_publish, leafs_at, nats_server_bin, note, stream_contents, unix_now,
        url_port, wait_for, Account, Operator, Proxy, Resolver, Server, User, RIG_LOCK,
    };
    use crate::{
        bootstrap::{
            plane::{LeafLink, NatsSystem, SystemPlane},
            store::Store,
        },
        credentials::{nkey::NkeyRole, refusal::KeyFailure, roots::RootCredential, Credentials},
        federation::{
            hub::{
                area::{HubArea, HubDeps, HubFiles, HubServerState, HubTiming, ServerWatch},
                conf::{self, admin_url},
                issue_code,
                jwt::{admin_user_permissions, sign_claims, UserJwt},
                production::{NatsHubServer, CONNECTION_REUSE},
                record::HubRecord,
                seams::{HubServer, HubStream, OwnMachine, PairedDevices},
                streams::config_for,
                tls_code,
            },
            leaf::{
                area::{LeafArea, LeafDeps, Timing},
                seams::{
                    AlwaysQuiet, BridgeRefusal, Callosum, FederationAccounts, LeafLinks, LocalHub,
                    LocalHubIdentity, NoHubCredentials, NoLocalHub, PeerIssuer,
                },
            },
            test_support::KeyVault,
        },
    };

    const HUB_FINGERPRINT: &str = "11111111111111111111111111111111";
    const LIMIT: Duration = Duration::from_secs(30);
    const JWT_LIFETIME: i64 = 3600;

    #[tokio::test]
    #[ignore = "needs real nats-server"]
    async fn hub_reconciles_stream_limits_without_replacing_the_stream() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let operator = Operator::new("hub");
        let account = Account::new("hub-user", true);
        let mut server = Server::configure(
            &nats_server_bin(),
            root.path(),
            "hub",
            "hub",
            &operator,
            &[&account],
            Resolver::Memory,
            "",
        );
        server.start().await;
        let client = super::connect(&server.url(), &account.user("test")).await;
        let js = async_nats::jetstream::new(client.clone());
        let vault = Arc::new(KeyVault::default());
        vault.mint(
            &RootCredential::BusHubAccount.credential_id().unwrap(),
            KeyPair::from_seed(&account.kp.seed().unwrap()).unwrap(),
        );
        let hub = NatsHubServer::new(Arc::new(Credentials::new(vault)));
        let record = HubRecord {
            hub_account: account.public_key(),
            operator_public: String::new(),
            operator_key_id: String::new(),
            account_key_id: String::new(),
            tls_key_id: String::new(),
            system_account: String::new(),
            cert_der: vec![],
            spki_sha256: String::new(),
            issued: Default::default(),
            removed: Default::default(),
            revocations: Default::default(),
            revocations_pushed: true,
            leaf_port: None,
            admin_port: conf::url_port(&server.url()),
            role_generation: None,
            memory_change: None,
            last_renewal: None,
        };

        let desired = config_for(&HubStream::Memory).unwrap();
        js.create_stream(async_nats::jetstream::stream::Config {
            max_consumers: -1,
            max_message_size: 1024,
            ..desired.clone()
        })
        .await
        .unwrap();
        js.publish("ck.fleet.memory.a.b", "keep".into())
            .await
            .unwrap()
            .await
            .unwrap();

        let mut immutable = config_for(&HubStream::Rooms).unwrap();
        immutable.storage = async_nats::jetstream::stream::StorageType::Memory;
        js.create_stream(immutable.clone()).await.unwrap();
        hub.ensure_streams(&record, &[HubStream::Rooms, HubStream::Memory])
            .await
            .unwrap();

        let mut stream = js.get_stream(&desired.name).await.unwrap();
        let info = stream.info().await.unwrap();
        assert_eq!(
            Some(info.config.max_consumers),
            cortexkit_bus_naming::federation::hub_memory_stream()
                .stream
                .max_consumers
        );
        assert_eq!(info.config.max_message_size, desired.max_message_size);
        assert_eq!(info.state.messages, 1);
        let mut stream = js.get_stream(&immutable.name).await.unwrap();
        assert_eq!(
            stream.info().await.unwrap().config.storage,
            immutable.storage
        );

        hub.ensure_streams(&record, &[HubStream::IdLog])
            .await
            .unwrap();
        let idlog = config_for(&HubStream::IdLog).unwrap();
        let mut updates = client
            .subscribe(format!("$JS.API.STREAM.UPDATE.{}", idlog.name))
            .await
            .unwrap();
        client.flush().await.unwrap();
        hub.ensure_streams(&record, &[HubStream::IdLog])
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(250), updates.next())
                .await
                .is_err(),
            "a stream already at the shipped settings must not receive an update request"
        );

        hub.ensure_streams(&record, &[HubStream::PlexusEvents])
            .await
            .unwrap();
        let mut events = js.get_stream("HUB_PLEXUS_EVENTS").await.unwrap();
        let config = &events.info().await.unwrap().config;
        assert_eq!(config.subjects, ["ck.fleet.plexus.events.>"]);
        assert_eq!(config.duplicate_window, Duration::from_secs(24 * 60 * 60));
        assert_eq!(config.max_bytes, 1024 * 1024 * 1024);
        assert_eq!(
            config.discard,
            async_nats::jetstream::stream::DiscardPolicy::Old
        );

        let kv_streams = [
            HubStream::VaultSharedLogins,
            HubStream::VaultManifestActive,
            HubStream::VaultRecoveryKey,
            HubStream::SpendTotals,
            HubStream::VaultSyncedItems,
            HubStream::FleetRecords,
            HubStream::FleetRecordResults,
            HubStream::PlexusWatches,
        ];
        hub.ensure_streams(&record, &kv_streams).await.unwrap();
        for (bucket, max_value, max_bytes) in [
            ("vault-shared-logins", 256 * 1024, 64 * 1024 * 1024),
            ("vault-manifest-active", 16 * 1024, 16 * 1024 * 1024),
            ("vault-recovery-key", 4 * 1024, 1024 * 1024),
            ("astrocyte-spend-totals", 64 * 1024, 1024 * 1024),
            ("vault-synced-items", 256 * 1024, 64 * 1024 * 1024),
            ("fleet-records", 128 * 1024, 256 * 1024 * 1024),
            ("fleet-record-results", 8 * 1024, 64 * 1024 * 1024),
            ("plexus-watches", 64 * 1024, 64 * 1024 * 1024),
        ] {
            let kv = js.get_key_value(bucket).await.unwrap();
            let mut stream = js.get_stream(format!("KV_{bucket}")).await.unwrap();
            let mut config = stream.cached_info().config.clone();
            assert_eq!(config.max_messages_per_subject, 1, "{bucket}: history");
            assert_eq!(config.max_message_size, max_value, "{bucket}: value limit");
            assert_eq!(config.max_bytes, max_bytes, "{bucket}: bucket limit");
            assert!(
                config.deny_delete && config.allow_direct && !config.allow_rollup,
                "{bucket}"
            );

            kv.put("probe", "keep".into()).await.unwrap();
            config.max_message_size = 1024;
            js.update_stream(config).await.unwrap();
            hub.ensure_streams(&record, &kv_streams).await.unwrap();
            assert_eq!(
                stream.info().await.unwrap().config.max_message_size,
                max_value
            );
            assert_eq!(kv.get("probe").await.unwrap().unwrap().as_ref(), b"keep");
        }

        // A deletion counts for good, so its key can't be changed, not even by a
        // computer that may write it: no second value and no delete marker.
        hub.ensure_streams(&record, &[HubStream::EngramDeletions])
            .await
            .unwrap();
        let deletions = js.get_key_value("engram-deletions").await.unwrap();
        deletions.put("d.chat", "".into()).await.unwrap();
        deletions.put("d.chat", "again".into()).await.unwrap_err();
        deletions.delete("d.chat").await.unwrap_err();
        deletions.purge("d.chat").await.unwrap_err();
        let entry = deletions.entry("d.chat").await.unwrap().unwrap();
        assert!(entry.value.is_empty() && entry.revision == 1);
        deletions.put("d.other", "".into()).await.unwrap();
    }

    /// A hub server holding one account with JetStream, and ck-bus's hub seam signing
    /// into it with that account's key as its hub-account root.
    struct AdminRig {
        server: Server,
        hub: NatsHubServer,
        credentials: Arc<Credentials>,
        vault: Arc<KeyVault>,
        record: HubRecord,
        account: Account,
    }

    async fn admin_rig(root: &Path) -> AdminRig {
        admin_rig_with(root, "").await
    }

    /// `extra` goes into the server's configuration.
    async fn admin_rig_with(root: &Path, extra: &str) -> AdminRig {
        let operator = Operator::new("hub");
        let account = Account::new("hub-user", true);
        let mut server = Server::configure(
            &nats_server_bin(),
            root,
            "hub",
            "hub",
            &operator,
            &[&account],
            Resolver::Memory,
            extra,
        );
        server.start().await;
        let vault = Arc::new(KeyVault::default());
        vault.mint(
            &RootCredential::BusHubAccount.credential_id().unwrap(),
            KeyPair::from_seed(&account.kp.seed().unwrap()).unwrap(),
        );
        let credentials = Arc::new(Credentials::new(vault.clone()));
        let admin_port = conf::url_port(&server.url());
        AdminRig {
            hub: NatsHubServer::new(credentials.clone()),
            server,
            credentials,
            vault,
            record: HubRecord {
                hub_account: account.public_key(),
                operator_public: String::new(),
                operator_key_id: String::new(),
                account_key_id: String::new(),
                tls_key_id: String::new(),
                system_account: String::new(),
                cert_der: vec![],
                spki_sha256: String::new(),
                issued: Default::default(),
                removed: Default::default(),
                revocations: Default::default(),
                revocations_pushed: true,
                leaf_port: None,
                admin_port,
                role_generation: None,
                memory_change: None,
                last_renewal: None,
            },
            account,
        }
    }

    /// A client whose replies come to an inbox that its grant allows.
    async fn granted_client(url: &str, user: &User, inbox: String) -> async_nats::Client {
        async_nats::ConnectOptions::with_credentials(&user.creds)
            .unwrap()
            .custom_inbox_prefix(inbox)
            .connect(url)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "needs real nats-server"]
    async fn hub_release_connection_is_replaced_before_its_credential_ends() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let rig = admin_rig(root.path()).await;
        let service = rig.hub.serve_releases(&rig.record).await.unwrap();
        tokio::time::pause();
        tokio::time::advance(CONNECTION_REUSE - Duration::from_secs(1)).await;
        assert!(service.usable());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!service.usable());
    }

    /// Backup and Restore on computer A reaches the hub over a leaf link, on computer B
    /// directly. The link and both modules have exactly the grants that ck-bus issues.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs real nats-server"]
    async fn hub_releases_only_the_named_file_and_only_for_its_computers() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let rig = admin_rig_with(
            root.path(),
            "leafnodes { listen: \"127.0.0.1:-1\", no_advertise: true }",
        )
        .await;
        let [a, b, c] = ["a", "b", "c"].map(|id| BoxId::parse(&id.repeat(32)).unwrap());
        let hub_name = HubName::from_key_pin(&"0f1e2d3c4b5a6978".repeat(4)).unwrap();
        let owner = super::connect(&rig.server.url(), &rig.account.user("owner")).await;
        let owner_js = async_nats::jetstream::new(owner);

        // A hub that was set up before keeps its stream, with the new setting.
        let mut before = config_for(&HubStream::Cuts).unwrap();
        before.allow_rollup = true;
        owner_js.create_stream(before).await.unwrap();
        rig.hub
            .ensure_streams(&rig.record, &[HubStream::Cuts])
            .await
            .unwrap();
        let mut stream = owner_js.get_stream(CUTS_STREAM).await.unwrap();
        assert!(!stream.info().await.unwrap().config.allow_rollup);
        let service = rig.hub.serve_releases(&rig.record).await.unwrap();
        assert!(service.usable());

        let leaf_grant = leaf_user_grant(&a, &hub_name);
        let leaf_user = rig.account.user_with_permissions(
            "computer-a",
            &leaf_grant.publish,
            &leaf_grant.subscribe,
        );
        let hub_leaf_port = http_get(rig.server.http_port, "/varz")
            .await
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .and_then(|varz| varz["leaf"]["port"].as_u64())
            .unwrap();
        let creds = root.path().join("leaf-a.creds");
        std::fs::write(&creds, &leaf_user.creds).unwrap();
        let fed = Account::new("box-a-fed", true);
        let mut box_a = Server::configure(
            &nats_server_bin(),
            root.path(),
            "box-a",
            "a",
            &Operator::new("box-a-operator"),
            &[&fed],
            Resolver::Memory,
            &format!(
                "leafnodes {{ remotes: [ {{ url: \"nats-leaf://127.0.0.1:{hub_leaf_port}\", \
                 credentials: {creds:?}, account: \"{}\" }} ] }}",
                fed.public_key()
            ),
        );
        box_a.start().await;
        rig.server
            .wait_leaf_names(&["box-a"], Duration::from_secs(20))
            .await;
        let module = |account: &Account, box_id: &BoxId, url: String| {
            let grant = hub_module_grant(box_id, "engram").unwrap();
            let user = account.user_with_permissions("engram", &grant.publish, &grant.subscribe);
            let inbox = module_deliver_prefix(box_id, "engram").unwrap();
            async move { granted_client(&url, &user, inbox).await }
        };
        let on_a = module(&fed, &a, box_a.url()).await;
        let on_b = module(&rig.account, &b, rig.server.url()).await;

        // True once the hub has stored the message.
        let store = |client: async_nats::Client, subject: String, rollup: Option<&'static str>| async move {
            let mut headers = async_nats::HeaderMap::new();
            if let Some(rollup) = rollup {
                headers.insert("Nats-Rollup", rollup);
            }
            let mut js = async_nats::jetstream::new(client);
            js.set_timeout(Duration::from_secs(2));
            js.publish_with_headers(subject, headers, "x".into())
                .await
                .unwrap()
                .await
                .is_ok()
        };
        let id = |n: u8| format!("{n:022}");
        let sent = HubFile::new(a.clone(), b.clone(), &id(1)).unwrap();
        let received = HubFile::new(b.clone(), a.clone(), &id(2)).unwrap();
        let foreign = HubFile::new(b.clone(), c.clone(), &id(3)).unwrap();
        // The hub's interest reaches a new leaf link a moment later.
        wait_for("computer A stores its file", LIMIT, || {
            store(on_a.clone(), sent.description_subject(), None)
        })
        .await;
        assert!(store(on_a.clone(), sent.content_subject(), None).await);
        assert!(store(on_a.clone(), sent.content_subject(), None).await);
        for file in [&received, &foreign] {
            assert!(store(on_b.clone(), file.content_subject(), None).await);
            assert!(store(on_b.clone(), file.description_subject(), None).await);
        }

        // Nobody writes below another computer's id, and nobody deletes on their own.
        for (client, file) in [(&on_a, &received), (&on_a, &foreign), (&on_b, &sent)] {
            assert!(!store(client.clone(), file.content_subject(), None).await);
            assert!(!store(client.clone(), file.description_subject(), None).await);
        }
        let left = |subject: String| {
            let stream = &stream;
            async move {
                stream
                    .info_with_subjects(subject)
                    .await
                    .unwrap()
                    .map(|entry| entry.unwrap().1)
                    .collect::<Vec<_>>()
                    .await
                    .into_iter()
                    .sum::<usize>()
            }
        };
        let everything = left(">".into()).await;
        assert!(everything >= 7);
        for rollup in ["all", "sub"] {
            assert!(!store(on_a.clone(), sent.content_subject(), Some(rollup)).await);
        }
        for client in [&on_a, &on_b] {
            let purge = client.request("$JS.hub.API.STREAM.PURGE.OBJ_cuts", "".into());
            assert!(!matches!(
                timeout(Duration::from_secs(1), purge).await,
                Ok(Ok(_))
            ));
        }
        assert_eq!(left(">".into()).await, everything);

        // The receiver releases a file, over the leaf link, and may repeat it.
        let ask = |client: async_nats::Client, subject: String| async move {
            let reply = timeout(LIMIT, client.request(subject, "".into()))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_slice::<Value>(&reply.payload).unwrap()
        };
        for _ in 0..2 {
            assert_eq!(
                ask(on_a.clone(), received.release_subject(&a).unwrap()).await,
                json!({ "released": true })
            );
            assert_eq!(left(received.content_subject()).await, 0);
            assert_eq!(left(received.description_subject()).await, 0);
            assert_eq!(left(">".into()).await, everything - 2);
        }

        // A computer that is neither sender nor receiver gets a refusal, and none can
        // ask in another's name.
        let refusal = ask(
            on_a.clone(),
            format!("hubcuts.release.{a}.{b}.{c}.{}", id(3)),
        )
        .await;
        assert_eq!(refusal["error"]["code"], "invalid_release", "{refusal}");
        let forged = on_a.request(foreign.release_subject(&b).unwrap(), "".into());
        assert!(!matches!(
            timeout(Duration::from_secs(1), forged).await,
            Ok(Ok(_))
        ));
        assert_eq!(left(foreign.content_subject()).await, 1);

        // The sender releases, too. Every part of the content goes.
        assert_eq!(
            ask(on_a.clone(), sent.release_subject(&a).unwrap()).await,
            json!({ "released": true })
        );
        assert_eq!(left(">".into()).await, 2);

        // Without the stream, the computer learns that it has to ask again.
        owner_js.delete_stream(CUTS_STREAM).await.unwrap();
        let failed = ask(on_a.clone(), sent.release_subject(&a).unwrap()).await;
        assert_eq!(failed["error"]["code"], "release_failed", "{failed}");

        // Nobody answers any more once the service is gone.
        drop(service);
        let unanswered = on_b.request(foreign.release_subject(&b).unwrap(), "".into());
        assert!(!matches!(
            timeout(Duration::from_secs(2), unanswered).await,
            Ok(Ok(_))
        ));
    }

    /// Waits until the client behind `connections` has ended, which drops the sender.
    async fn ended(connections: &mut watch::Receiver<u64>) {
        while connections.changed().await.is_ok() {}
    }

    #[tokio::test]
    #[ignore = "needs real nats-server"]
    async fn hub_closes_an_idle_admin_connection_at_its_reuse_limit() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let rig = admin_rig(root.path()).await;
        rig.hub.ensure_streams(&rig.record, &[]).await.unwrap();
        // The test keeps no client handle, which would hold the connection open.
        let (_, open) = rig.hub.cached_admin().await.expect("a cached connection");
        let mut connections = open.connections;
        drop(open.client);

        tokio::time::pause();
        tokio::time::advance(CONNECTION_REUSE - Duration::from_secs(1)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            connections.has_changed().is_ok(),
            "the connection stays open inside its reuse limit"
        );
        assert!(rig.hub.cached_admin().await.is_some());

        // Nothing asks for the connection again: only the release timer can close it.
        // While paused, the clock jumps to the next timer whenever the runtime is idle,
        // so a connection nobody closes fails here at once rather than after 30 s.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            timeout(LIMIT, ended(&mut connections)).await.is_ok(),
            "the idle connection is closed at its reuse limit"
        );
        assert!(rig.hub.cached_admin().await.is_none());

        tokio::time::resume();
        rig.hub.ensure_streams(&rig.record, &[]).await.unwrap();
        let (_, fresh) = rig.hub.cached_admin().await.expect("a fresh connection");
        assert_eq!(
            fresh.client.connection_state(),
            async_nats::connection::State::Connected
        );
    }

    #[tokio::test]
    #[ignore = "needs real nats-server"]
    async fn hub_admin_connection_ends_when_its_reconnect_is_refused() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let rig = admin_rig(root.path()).await;
        rig.hub.ensure_streams(&rig.record, &[]).await.unwrap();
        let (user, open) = rig.hub.cached_admin().await.expect("a cached connection");
        let mut connections = open.connections;
        // Each WARN line is logged in the same step that changes `gave_up`.
        let mut gave_up = open.gave_up;
        let reports = tokio::spawn(async move {
            let mut reports = Vec::new();
            while gave_up.changed().await.is_ok() {
                reports.push(gave_up.borrow_and_update().clone());
            }
            reports
        });

        // The next connect presents a JWT that expired a minute ago, as the reconnect
        // after an idle admin connection's expiry would.
        let issued_at = unix_now() - 120;
        let (publish, subscribe) = admin_user_permissions(&user);
        let expired = sign_claims(
            rig.vault.as_ref(),
            &RootCredential::BusHubAccount.credential_id().unwrap(),
            NkeyRole::Account,
            |issuer| {
                UserJwt {
                    user_public: &user,
                    issuer_account: &rig.record.hub_account,
                    name: "ckbus-hub-admin",
                    issued_at,
                    expires_at: issued_at + 60,
                    publish: &publish,
                    subscribe: &subscribe,
                    answers_within: None,
                }
                .claims(issuer)
            },
        )
        .await
        .unwrap()
        .jwt;
        rig.credentials.own_jwts.set(&user, &expired);
        open.client.force_reconnect().await.unwrap();
        drop(open.client);

        assert!(
            timeout(LIMIT, ended(&mut connections)).await.is_ok(),
            "a client whose reconnect is refused ends instead of retrying"
        );
        assert_eq!(
            timeout(LIMIT, reports).await.unwrap().unwrap(),
            [Some(
                "reconnect failed: authorization violation".to_string()
            )],
            "one WARN, naming the refusal"
        );

        // The next request still gets a working connection with a fresh JWT.
        rig.hub.ensure_streams(&rig.record, &[]).await.unwrap();
        let (_, fresh) = rig.hub.cached_admin().await.expect("a fresh connection");
        assert_eq!(
            fresh.client.connection_state(),
            async_nats::connection::State::Connected
        );
    }

    fn binary(var: &str) -> PathBuf {
        let path = PathBuf::from(std::env::var_os(var).unwrap_or_else(|| {
            panic!("LEAF RIG NOT RUN: set {var}; this rig runs the real engine pair")
        }));
        assert!(
            path.is_file(),
            "LEAF RIG NOT RUN: {var}={} is not a file",
            path.display()
        );
        path
    }

    /// Runs one helper command with the isolated XDG directories every child gets.
    fn run(dir: &Path, program: &str, args: &[&str]) {
        let status = std::process::Command::new(program)
            .args(args)
            .current_dir(dir)
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap_or_else(|error| panic!("LEAF RIG NOT RUN: {program}: {error}"));
        assert!(status.success(), "{program} {args:?} failed");
    }

    /// A self-signed hub certificate, its key, and the SHA-256 of its
    /// SubjectPublicKeyInfo, which is the pin a peer hub row carries.
    fn hub_certificate(dir: &Path) -> (PathBuf, PathBuf, String) {
        std::fs::create_dir_all(dir).unwrap();
        run(
            dir,
            "openssl",
            &[
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                "hub-key.pem",
                "-out",
                "hub-cert.pem",
                "-days",
                "1",
                "-subj",
                "/CN=ck-test-hub",
            ],
        );
        run(
            dir,
            "openssl",
            &[
                "x509",
                "-in",
                "hub-cert.pem",
                "-pubkey",
                "-noout",
                "-out",
                "hub-pub.pem",
            ],
        );
        run(
            dir,
            "openssl",
            &[
                "pkey",
                "-pubin",
                "-in",
                "hub-pub.pem",
                "-outform",
                "DER",
                "-out",
                "hub-pub.der",
            ],
        );
        let spki = std::fs::read(dir.join("hub-pub.der")).unwrap();
        let pin = Sha256::digest(&spki)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        (dir.join("hub-cert.pem"), dir.join("hub-key.pem"), pin)
    }

    /// A leaf user JWT issued by the hub account, expiring after `JWT_LIFETIME`.
    fn leaf_user_jwt(account: &KeyPair, leaf_nkey: &str, serial: usize) -> String {
        let now = unix_now();
        signed_leaf_jwt(
            account,
            leaf_nkey,
            &format!("box-leaf-{serial}"),
            (now, now + JWT_LIFETIME),
            json!({"pub": {}, "sub": {}}),
        )
    }

    /// A leaf user JWT valid for `(iat, exp)` with the `pub` and `sub` of `permissions`.
    fn signed_leaf_jwt(
        account: &KeyPair,
        leaf_nkey: &str,
        name: &str,
        (issued_at, expires_at): (i64, i64),
        permissions: Value,
    ) -> String {
        let mut claims = json!({
            "jti": "",
            "iat": issued_at,
            "exp": expires_at,
            "iss": account.public_key(),
            "name": name,
            "sub": leaf_nkey,
            "nats": {
                "type": "user", "version": 2,
                "pub": permissions["pub"], "sub": permissions["sub"],
                "subs": -1, "data": -1, "payload": -1,
            },
        });
        let digest = Sha256::digest(claims.to_string().as_bytes());
        claims["jti"] = Value::String(digest.iter().map(|b| format!("{b:02X}")).collect());
        let input = format!(
            "{}.{}",
            b64url(
                json!({"typ": "JWT", "alg": "ed25519-nkey"})
                    .to_string()
                    .as_bytes()
            ),
            b64url(claims.to_string().as_bytes())
        );
        let signature = account.sign(input.as_bytes()).unwrap();
        format!("{input}.{}", b64url(&signature))
    }

    /// The digest the leaf computer derives from the JWT it was issued.
    fn jwt_grant_digest(jwt: &str) -> String {
        use crate::federation::leaf::credential::{LeafCredential, LeafKey};
        let claims = crate::bootstrap::account_jwt::decode_claims(jwt).unwrap();
        let key = LeafKey {
            nkey: claims["sub"].as_str().unwrap().to_owned(),
            key_id: String::new(),
        };
        LeafCredential::accept(jwt, &key, HUB_FINGERPRINT, Duration::ZERO)
            .unwrap()
            .grant_digest
    }

    /// Callosum with one hub row and, for a peer hub, a loopback relay.
    struct OneHub {
        body: Vec<u8>,
        bridge_port: Option<u16>,
    }

    #[async_trait]
    impl Callosum for OneHub {
        async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
            let (notices, receiver) = mpsc::channel(1);
            let body = self.body.clone();
            tokio::spawn(async move {
                notices.send(body).await.ok();
                std::future::pending::<()>().await;
                drop(notices);
            });
            Ok(receiver)
        }

        async fn hub_read(&self) -> Result<Vec<u8>, String> {
            Ok(self.body.clone())
        }

        async fn leaf_bridge_open(&self, fingerprint: &str) -> Result<u16, BridgeRefusal> {
            assert_eq!(fingerprint, HUB_FINGERPRINT);
            self.bridge_port
                .ok_or_else(|| "no peer hub bridge".to_string().into())
        }
    }

    /// The hub computer's ck-bus: issues leaf JWTs with the hub account's key.
    struct HubIssuer {
        account: KeyPair,
        issued: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl PeerIssuer for HubIssuer {
        async fn hub_leaf_issue(&self, hub: &str, leaf_nkey: &str) -> Result<String, String> {
            assert_eq!(hub, HUB_FINGERPRINT);
            let mut issued = self.issued.lock().unwrap();
            let jwt = leaf_user_jwt(&self.account, leaf_nkey, issued.len());
            issued.push(jwt.clone());
            Ok(jwt)
        }

        /// A hub whose ck-bus does not report its grant.
        async fn hub_leaf_grant_digest(&self, _hub: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
    }

    /// The box server's leaf report and kick, through the production system plane. The
    /// server only exists once the pair has started it, so the connection is made on
    /// first use after `url` is set.
    struct SystemLinks {
        url: StdMutex<Option<String>>,
        creds: String,
        system: tokio::sync::Mutex<Option<Arc<NatsSystem>>>,
    }

    impl SystemLinks {
        async fn system(&self) -> Result<Arc<NatsSystem>, String> {
            let mut system = self.system.lock().await;
            if system.is_none() {
                let url = self
                    .url
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or("the box server is not up yet")?;
                let client = async_nats::ConnectOptions::with_credentials(&self.creds)
                    .map_err(|error| error.to_string())?
                    .connect(url)
                    .await
                    .map_err(|error| error.to_string())?;
                *system = Some(Arc::new(NatsSystem::from_client(client)));
            }
            Ok(system.as_ref().unwrap().clone())
        }
    }

    #[async_trait]
    impl LeafLinks for SystemLinks {
        async fn leafs(&self, account: &str) -> Result<Vec<LeafLink>, String> {
            self.system()
                .await?
                .leafz(account)
                .await
                .map_err(|error| error.message)
        }

        async fn kick(&self, link: &LeafLink) -> Result<(), String> {
            self.system()
                .await?
                .kick(&link.server_id, link.id)
                .await
                .map_err(|error| error.message)
        }
    }

    struct FixedAccount(String);

    #[async_trait]
    impl FederationAccounts for FixedAccount {
        async fn ensure(&self) -> Result<String, KeyFailure> {
            Ok(self.0.clone())
        }
    }

    /// One `ckbus.leaf_sign` the wrapper made, and the JWT it was answered with.
    #[derive(Debug, Clone)]
    struct SignSeen {
        remote: String,
        jwt: Option<String>,
    }

    /// The engine pair under a stand-in daemon that routes the wrapper's ck-bus calls to
    /// a leaf area in this process.
    struct EnginePair {
        _child: Child,
        _primary: TcpStream,
        _bus: JoinHandle<()>,
        signs: Arc<StdMutex<Vec<SignSeen>>>,
        client_port: u16,
        replace_area: mpsc::Sender<Arc<LeafArea>>,
    }

    async fn send(stream: &mut TcpStream, ty: FrameType, channel: u16, corr: u64, body: Value) {
        let frame = Frame::build(
            ty,
            Flags::new(false, Priority::Interactive, false),
            channel,
            if channel == 0 { 0 } else { 1 },
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        write_frame(stream, &frame).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn authenticate(stream: &mut TcpStream, info: &ConnectionInfo) {
        authenticate_server(
            stream,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    }

    /// A wrapper (`ck-nats-server`) under a stand-in daemon: started with `conf` as the
    /// module `module_id`, its hello answered. Returns the child, its primary connection,
    /// and the listener and connection info its consumer connection arrives on.
    async fn start_wrapper(
        dir: &Path,
        conf: &Path,
        module_id: &str,
    ) -> (Child, TcpStream, TcpListener, ConnectionInfo) {
        std::fs::create_dir_all(dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: generate_key().unwrap(),
            daemon_id: generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "0.41.0".into(),
        };
        let connection = dir.join("subc.json");
        write_atomic(&connection, &info).unwrap();
        let child = Command::new(binary("CK_NATS_SERVER_BIN"))
            .arg("-c")
            .arg(conf)
            .arg("--engine")
            .arg(binary("CK_NATS_ENGINE_BIN"))
            .arg("--subc")
            .arg(&connection)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("SUBC_MODULE_ID", module_id)
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn ck-nats-server");
        let (mut primary, _) = timeout(LIMIT, listener.accept()).await.unwrap().unwrap();
        authenticate(&mut primary, &info).await;
        let hello = read_frame(&mut primary).await.unwrap().unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let body: ModuleHelloBody = serde_json::from_slice(&hello.body).unwrap();
        assert_eq!(body.manifest.module_id, module_id);
        let ack = ModuleHelloAckBody {
            resume_token: None,
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: vec![],
            subc_capabilities: vec![],
            storage: None,
            machine_id: None,
        };
        send(
            &mut primary,
            FrameType::HelloAck,
            0,
            hello.header.corr,
            serde_json::to_value(ack).unwrap(),
        )
        .await;
        (child, primary, listener, info)
    }

    impl EnginePair {
        async fn start(dir: &Path, conf: &Path, area: Arc<LeafArea>) -> Self {
            let ports_dir = conf.parent().unwrap().join("ports");
            let _ = std::fs::remove_dir_all(&ports_dir);
            std::fs::create_dir_all(&ports_dir).unwrap();
            let (child, primary, listener, info) = start_wrapper(dir, conf, "nats-server").await;
            let signs = Arc::new(StdMutex::new(Vec::new()));
            let bus_signs = signs.clone();
            let (replace_area, replacements) = mpsc::channel(1);
            let bus = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                authenticate(&mut stream, &info).await;
                stand_in_daemon(stream, area, bus_signs, replacements).await;
            });
            let client_port = wait_for_client_port(&ports_dir).await;
            Self {
                _child: child,
                _primary: primary,
                _bus: bus,
                signs,
                client_port,
                replace_area,
            }
        }

        fn signs(&self) -> Vec<SignSeen> {
            self.signs.lock().unwrap().clone()
        }
    }

    /// The engine's server writes `<executable>_<pid>.ports` once it listens; the pid is
    /// the engine's, not the wrapper's, so any ports file in the fresh directory is it.
    async fn wait_for_client_port(ports_dir: &Path) -> u16 {
        let found = Arc::new(StdMutex::new(None));
        wait_for("the engine's ports file", LIMIT, || {
            let found = found.clone();
            let dir = ports_dir.to_path_buf();
            async move {
                let port = std::fs::read_dir(&dir)
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
                    .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
                    .find_map(|value| url_port(&value["nats"]));
                *found.lock().unwrap() = port;
                port.is_some()
            }
        })
        .await;
        let port = found.lock().unwrap().expect("a port was read");
        port
    }

    /// What the daemon would route: the wrapper's catalog reads and its two ck-bus ops,
    /// answered by `area`.
    async fn stand_in_daemon(
        mut stream: TcpStream,
        mut area: Arc<LeafArea>,
        signs: Arc<StdMutex<Vec<SignSeen>>>,
        mut replacements: mpsc::Receiver<Arc<LeafArea>>,
    ) {
        let mut states = area.subscribe();
        let mut leaf_corr: Option<u64> = None;
        loop {
            tokio::select! {
                Some(replacement) = replacements.recv() => {
                    area = replacement;
                    states = area.subscribe();
                    states.mark_changed();
                }
                changed = states.changed(), if leaf_corr.is_some() => {
                    if changed.is_err() {
                        return;
                    }
                    let Some(state) = states.borrow_and_update().watch_json() else { continue };
                    send(&mut stream, FrameType::StreamData, 41, leaf_corr.unwrap(), json!({"result": state})).await;
                }
                frame = read_frame(&mut stream) => {
                    let Ok(Some(frame)) = frame else { return };
                    if frame.header.ty == FrameType::Ping {
                        send(&mut stream, FrameType::Pong, 0, frame.header.corr, Value::Null).await;
                        continue;
                    }
                    if frame.header.ty != FrameType::Request {
                        continue;
                    }
                    let body: Value = serde_json::from_slice(&frame.body).unwrap();
                    let (ty, reply) = match body["op"].as_str() {
                        Some("catalog.watch") => (
                            FrameType::StreamData,
                            json!({"op": "catalog.watch", "generation": 1}),
                        ),
                        Some("catalog.list") => (FrameType::Response, json!({
                            "op": "catalog.list", "generation": 1,
                            "modules": [{"module_id": "ckbus", "ready": true, "roles": [{
                                "role": "management_surface",
                                "operations": [
                                    {"name": "ckbus.leaf_watch", "kind": "query"},
                                    {"name": "ckbus.leaf_sign", "kind": "query"},
                                ],
                                "config_schema": {}, "observability": [], "identity_scope": [],
                                "concurrency": "module_managed",
                            }], "control_ops": []}],
                            "subc_ops": [],
                        })),
                        Some("server.describe") => (FrameType::Response, json!({
                            "op": "server.describe", "protocol_ver": 1, "subc_ops": [],
                            "capabilities": [], "connected_clients": 2,
                        })),
                        Some("route.open") => (FrameType::Response, json!({
                            "op": "route.open", "route_channel": 41, "route_epoch": 1,
                        })),
                        Some(other) => panic!("unexpected control op {other}"),
                        None => match body["method"].as_str() {
                            Some("ckbus.leaf_watch") => {
                                leaf_corr = Some(frame.header.corr);
                                let Some(state) = states.borrow_and_update().watch_json() else { continue };
                                send(&mut stream, FrameType::StreamData, 41, frame.header.corr, json!({"result": state})).await;
                                continue;
                            }
                            Some("ckbus.leaf_sign") => {
                                let remote = body["params"]["remote"].as_str().unwrap_or_default().to_string();
                                let nonce = body["params"]["nonce_b64"].as_str().unwrap_or_default();
                                match area.sign(&remote, nonce).await {
                                    Ok(result) => {
                                        let jwt = result["jwt"].as_str().map(str::to_string);
                                        signs.lock().unwrap().push(SignSeen { remote, jwt });
                                        (FrameType::Response, json!({"result": result}))
                                    }
                                    Err(refusal) => {
                                        signs.lock().unwrap().push(SignSeen { remote, jwt: None });
                                        (FrameType::Error, json!({"code": refusal.code, "message": refusal.message}))
                                    }
                                }
                            }
                            other => panic!("unexpected ck-bus method {other:?}"),
                        },
                    };
                    send(&mut stream, ty, frame.header.channel, frame.header.corr, reply).await;
                }
            }
        }
    }

    /// The leaf computer's time since its start, moved ahead by the test.
    fn leaf_uptime(offset: &AtomicI64) -> Duration {
        let ahead = u64::try_from(offset.load(Ordering::SeqCst)).unwrap();
        subc_uptime::suspend_inclusive_now() + Duration::from_secs(ahead)
    }

    struct Leaf {
        area: Arc<LeafArea>,
        issued: Arc<StdMutex<Vec<String>>>,
        links: Arc<SystemLinks>,
        uptime_offset: Arc<AtomicI64>,
    }

    impl Leaf {
        fn issued(&self) -> Vec<String> {
            self.issued.lock().unwrap().clone()
        }
    }

    /// A leaf area for a peer hub pinned to `pin`, reached through the relay.
    fn leaf(
        store: Store,
        hub_leaf_port: u16,
        bridge_port: u16,
        pin: &str,
        hub_account: &Account,
        sys_creds: &str,
        fed: &str,
    ) -> Leaf {
        let vault = Arc::new(KeyVault::default());
        vault.mint(
            &RootCredential::BusLeaf.credential_id().unwrap(),
            KeyPair::new_user(),
        );
        let issued = Arc::new(StdMutex::new(Vec::new()));
        let links = Arc::new(SystemLinks {
            url: StdMutex::new(None),
            creds: sys_creds.to_string(),
            system: tokio::sync::Mutex::new(None),
        });
        let body = json!({"hub": {
            "source": "peer", "fingerprint": HUB_FINGERPRINT, "generation": "1",
            "spki_sha256": pin,
            "candidates": [{"host": "127.0.0.1", "port": hub_leaf_port, "kind": "lan"}],
        }});
        let uptime_offset = Arc::new(AtomicI64::new(0));
        let offset = uptime_offset.clone();
        let area = LeafArea::with_uptime(
            LeafDeps {
                callosum: Arc::new(OneHub {
                    body: serde_json::to_vec(&body).unwrap(),
                    bridge_port: Some(bridge_port),
                }),
                issuer: Arc::new(HubIssuer {
                    account: KeyPair::from_seed(&hub_account.kp.seed().unwrap()).unwrap(),
                    issued: issued.clone(),
                }),
                local_hub: Arc::new(NoLocalHub),
                hub_credentials: Arc::new(NoHubCredentials),
                vault,
                links: links.clone(),
                quiet: Arc::new(AlwaysQuiet),
                accounts: Arc::new(FixedAccount(fed.to_string())),
                store,
            },
            Timing {
                link_poll: Duration::from_millis(500),
                tick: Duration::from_millis(200),
                ..Timing::default()
            },
            move || leaf_uptime(&offset),
        );
        area.spawn();
        Leaf {
            area,
            issued,
            links,
            uptime_offset,
        }
    }

    async fn hub_leafs_bound_to(http_port: u16, account: &str) -> usize {
        leafs_at(http_port)
            .await
            .iter()
            .filter(|(_, bound)| bound == account)
            .count()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs nats-server, the engine pair and openssl"]
    async fn rig7_ck_bus_leaf_area_drives_the_engine_pair() {
        let _serial = RIG_LOCK.lock().await;
        let bin = nats_server_bin();
        let root = tempfile::tempdir().unwrap();

        // A stock hub with its own operator and a TLS-first leaf listener to match the engine.
        let (cert, key, pin) = hub_certificate(&root.path().join("tls"));
        let hub_operator = Operator::new("HUB");
        let hub_account = Account::new("USER", true);
        let mut hub = Server::configure(
            &bin,
            root.path(),
            "hub",
            "hub",
            &hub_operator,
            &[&hub_account],
            Resolver::Memory,
            &format!(
                "leafnodes {{ listen: \"127.0.0.1:-1\", tls {{ cert_file: \"{}\", key_file: \"{}\", handshake_first: true }} }}",
                cert.display(),
                key.display()
            ),
        );
        hub.start().await;
        let varz: Value =
            serde_json::from_str(&http_get(hub.http_port, "/varz").await.unwrap()).unwrap();
        let hub_leaf_port = u16::try_from(varz["leaf"]["port"].as_u64().unwrap()).unwrap();
        let bridge = Proxy::start(hub_leaf_port).await;
        let user = hub_account.public_key();

        // This machine: its own operator and the federation account. Each arm gets its
        // own server directory, so a stopping engine never shares a store with the next.
        let box_operator = Operator::new("BOX");
        let fed = Account::new("FED", true);
        let box_conf = |name: &str| {
            Server::configure(
                &bin,
                root.path(),
                name,
                name,
                &box_operator,
                &[&fed],
                Resolver::Memory,
                "",
            )
            .conf
            .clone()
        };
        let sys_creds = box_operator.sys_user.creds.clone();

        // A wrong pin: the engine refuses the hub's certificate before the connect, so it
        // never asks for a signature and the hub sees no leaf.
        {
            let leaf = leaf(
                Store::new(root.path().join("pair-wrong-pin/state")),
                hub_leaf_port,
                bridge.port,
                &"00".repeat(32),
                &hub_account,
                &sys_creds,
                &fed.public_key(),
            );
            let pair = EnginePair::start(
                &root.path().join("pair-wrong-pin"),
                &box_conf("boxa"),
                leaf.area.clone(),
            )
            .await;
            *leaf.links.url.lock().unwrap() =
                Some(format!("nats://127.0.0.1:{}", pair.client_port));
            let area = leaf.area.clone();
            wait_for("the wrong-pin remote reaches the engine", LIMIT, || {
                let area = area.clone();
                async move { !area.current().remotes.is_empty() }
            })
            .await;
            // The engine retries every second; several attempts fit in this window.
            tokio::time::sleep(Duration::from_secs(8)).await;
            assert_eq!(leaf.issued().len(), 1, "the credential was issued");
            assert!(
                pair.signs().is_empty(),
                "a wrong pin must stop the handshake before any signature: {:?}",
                pair.signs()
            );
            assert_eq!(hub_leafs_bound_to(hub.http_port, &user).await, 0);
            assert_eq!(leaf.area.health_metrics()["fed.remote_state"], "connecting");
            note(7, "wrong pin: no sign request, no leaf at the hub");
        }

        // The right pin: the link comes up on the area's remote with the hub's JWT.
        let leaf = leaf(
            Store::new(root.path().join("pair/state")),
            hub_leaf_port,
            bridge.port,
            &pin,
            &hub_account,
            &sys_creds,
            &fed.public_key(),
        );
        let pair = EnginePair::start(
            &root.path().join("pair"),
            &box_conf("boxb"),
            leaf.area.clone(),
        )
        .await;
        *leaf.links.url.lock().unwrap() = Some(format!("nats://127.0.0.1:{}", pair.client_port));
        let hub_port = hub.http_port;
        let took = wait_for("the leaf at the hub", LIMIT, || {
            let user = user.clone();
            async move { hub_leafs_bound_to(hub_port, &user).await == 1 }
        })
        .await;
        let remote = leaf.area.current().remotes[0].name.clone();
        let signs = pair.signs();
        assert!(!signs.is_empty());
        assert_eq!(signs[0].remote, remote);
        assert_eq!(signs[0].jwt.as_deref(), Some(leaf.issued()[0].as_str()));
        let area = leaf.area.clone();
        wait_for("the area sees the link up", LIMIT, || {
            let area = area.clone();
            async move { area.health_metrics()["fed.remote_state"] == "connected_via_bridge" }
        })
        .await;
        let first_link = leaf.links.leafs(&fed.public_key()).await.unwrap();
        assert_eq!(first_link.len(), 1, "{first_link:?}");
        note(7, format!("right pin: leaf up at the hub after {took:?}"));

        // Renewal at half life: a second JWT under the same grant leaves the link alone, and
        // the next reconnect, here after a cut, signs with it.
        leaf.uptime_offset.store(JWT_LIFETIME / 2, Ordering::SeqCst);
        let issued = leaf.issued.clone();
        wait_for("the renewal", LIMIT, || {
            let issued = issued.clone();
            async move { issued.lock().unwrap().len() >= 2 }
        })
        .await;
        let renewed = leaf.issued()[1].clone();
        let signs = pair.signs.clone();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(
            leaf.links.leafs(&fed.public_key()).await.unwrap(),
            first_link,
            "a renewal under the same grant keeps the connection"
        );
        assert_eq!(signs.lock().unwrap().len(), 1);
        bridge.cut();
        bridge.restore();
        wait_for("a reconnect signed with the renewed JWT", LIMIT, || {
            let signs = signs.clone();
            let renewed = renewed.clone();
            async move {
                signs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|sign| sign.jwt.as_deref() == Some(renewed.as_str()))
            }
        })
        .await;
        wait_for("the leaf back at the hub", LIMIT, || {
            let user = user.clone();
            async move { hub_leafs_bound_to(hub_port, &user).await == 1 }
        })
        .await;
        let links = leaf.links.clone();
        let fed_public = fed.public_key();
        let first_id = first_link[0].id;
        wait_for("a new leaf connection on the box server", LIMIT, || {
            let links = links.clone();
            let fed_public = fed_public.clone();
            async move {
                links
                    .leafs(&fed_public)
                    .await
                    .is_ok_and(|now| now.len() == 1 && now[0].id != first_id)
            }
        })
        .await;
        assert_eq!(
            leaf.issued().len(),
            2,
            "one renewal in the window, no re-issue loop"
        );
        note(
            7,
            "renewal: the link stayed, and the next connect used the renewed JWT",
        );
        hub.stop().await;
    }

    // ---------------------------------------------------------------------------------
    // Rig 8: ck-bus's hub side runs our engine pair as the hub instance (`nats-hub`),
    // configured from its own setup and signing TLS through `ckbus.hub_tls_sign`, and a
    // box's leaf area joins it with a JWT from `ckbus.hub_leaf_issue`.
    // ---------------------------------------------------------------------------------

    /// The joining computer, as callosum lists it, and its machine id.
    const LEAF_FP: &str = "22222222222222222222222222222222";
    const LEAF_BOX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    /// A second paired computer whose inbox the first must not reach.
    const OTHER_FP: &str = "33333333333333333333333333333333";
    const OTHER_BOX: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn paired(fingerprints: &[&str]) -> Value {
        json!({
            "devices": fingerprints
                .iter()
                .map(|fp| json!({"class": "computer", "fingerprint": fp}))
                .collect::<Vec<_>>(),
            "self": {"static_public_key_hex": "00"},
            "tombstones": [],
        })
    }

    /// Callosum's paired devices, with a watch the test pushes each change into.
    struct RigDevices {
        body: StdMutex<Value>,
        notices: StdMutex<Option<mpsc::Sender<Vec<u8>>>>,
    }

    impl RigDevices {
        async fn set(&self, body: Value) {
            *self.body.lock().unwrap() = body.clone();
            let notices = self.notices.lock().unwrap().clone();
            if let Some(notices) = notices {
                notices
                    .send(serde_json::to_vec(&body).unwrap())
                    .await
                    .unwrap();
            }
        }
    }

    #[async_trait]
    impl PairedDevices for RigDevices {
        async fn watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
            let (notices, receiver) = mpsc::channel(16);
            let body = serde_json::to_vec(&*self.body.lock().unwrap()).unwrap();
            notices.send(body).await.unwrap();
            *self.notices.lock().unwrap() = Some(notices);
            Ok(receiver)
        }

        async fn read(&self) -> Result<Vec<u8>, String> {
            Ok(serde_json::to_vec(&*self.body.lock().unwrap()).unwrap())
        }

        async fn peer_keys(&self) -> Result<Vec<u8>, String> {
            Ok(serde_json::to_vec(&json!({"peers": [
                {"fingerprint": LEAF_FP, "machine_id": LEAF_BOX},
                {"fingerprint": OTHER_FP, "machine_id": OTHER_BOX},
            ]}))
            .unwrap())
        }
    }

    struct RigOwn;

    #[async_trait]
    impl OwnMachine for RigOwn {
        async fn machine_id(&self) -> Result<String, String> {
            Ok("c".repeat(32))
        }
    }

    /// What callosum's re-export does for the joining computer: the hub area's
    /// `hub_leaf_issue`, attributed to that computer's fingerprint.
    struct ForwardedIssue {
        hub: Arc<HubArea>,
        issued: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl PeerIssuer for ForwardedIssue {
        async fn hub_leaf_issue(&self, hub: &str, leaf_nkey: &str) -> Result<String, String> {
            assert_eq!(hub, HUB_FINGERPRINT);
            let jwt = self
                .hub
                .leaf_issue(LEAF_FP, leaf_nkey)
                .await
                .map_err(|refusal| format!("{}: {}", refusal.code, refusal.message))?;
            self.issued.lock().unwrap().push(jwt.clone());
            Ok(jwt)
        }

        async fn hub_leaf_grant_digest(&self, _hub: &str) -> Result<Option<String>, String> {
            Ok(self.hub.leaf_grant_digest(LEAF_FP))
        }
    }

    /// Sends the wrapper a listener state, once there is a decided one.
    async fn send_state(
        stream: &mut TcpStream,
        corr: u64,
        watch: &ServerWatch,
        state: &HubServerState,
    ) {
        let Some(json) = state.watch_json() else {
            return;
        };
        watch.sending(state);
        let body = json!({ "result": json });
        send(stream, FrameType::StreamData, 41, corr, body).await;
        watch.sent(state);
    }

    /// What the daemon would route for the hub instance's wrapper: its catalog reads,
    /// `ckbus.hub_server_watch`, `ckbus.hub_port_taken` and `ckbus.hub_tls_sign`, answered by
    /// `area`.
    async fn stand_in_hub_daemon(
        mut stream: TcpStream,
        mut area: Arc<HubArea>,
        tls_signs: Arc<AtomicUsize>,
        mut replacements: mpsc::Receiver<Arc<HubArea>>,
    ) {
        let mut states = area.subscribe();
        let mut watch = area.watch_opened();
        let mut watch_corr: Option<u64> = None;
        loop {
            tokio::select! {
                Some(replacement) = replacements.recv() => {
                    area = replacement;
                    states = area.subscribe();
                    watch = area.watch_opened();
                    states.mark_changed();
                }
                changed = states.changed(), if watch_corr.is_some() => {
                    if changed.is_err() {
                        return;
                    }
                    let state = states.borrow_and_update().clone();
                    send_state(&mut stream, watch_corr.unwrap(), &watch, &state).await;
                }
                frame = read_frame(&mut stream) => {
                    let Ok(Some(frame)) = frame else { return };
                    if frame.header.ty == FrameType::Ping {
                        send(&mut stream, FrameType::Pong, 0, frame.header.corr, Value::Null).await;
                        continue;
                    }
                    if frame.header.ty != FrameType::Request {
                        continue;
                    }
                    let body: Value = serde_json::from_slice(&frame.body).unwrap();
                    let (ty, reply) = match body["op"].as_str() {
                        Some("catalog.watch") => (
                            FrameType::StreamData,
                            json!({"op": "catalog.watch", "generation": 1}),
                        ),
                        Some("catalog.list") => (FrameType::Response, json!({
                            "op": "catalog.list", "generation": 1,
                            "modules": [{"module_id": "ckbus", "ready": true, "roles": [{
                                "role": "management_surface",
                                "operations": [
                                    {"name": "ckbus.hub_server_watch", "kind": "query"},
                                    {"name": "ckbus.hub_tls_sign", "kind": "query"},
                                ],
                                "config_schema": {}, "observability": [], "identity_scope": [],
                                "concurrency": "module_managed",
                            }], "control_ops": []}],
                            "subc_ops": [],
                        })),
                        Some("server.describe") => (FrameType::Response, json!({
                            "op": "server.describe", "protocol_ver": 1, "subc_ops": [],
                            "capabilities": [], "connected_clients": 2,
                        })),
                        Some("route.open") => (FrameType::Response, json!({
                            "op": "route.open", "route_channel": 41, "route_epoch": 1,
                        })),
                        Some(other) => panic!("unexpected control op {other}"),
                        None => match body["method"].as_str() {
                            Some("ckbus.hub_server_watch") => {
                                watch_corr = Some(frame.header.corr);
                                let state = states.borrow_and_update().clone();
                                send_state(&mut stream, frame.header.corr, &watch, &state).await;
                                continue;
                            }
                            Some("ckbus.hub_port_taken") => {
                                let generation = body["params"]["generation"].as_u64().unwrap();
                                let port = body["params"]["port"].as_u64().unwrap() as u16;
                                let changed = area.port_taken(generation, port).await;
                                (FrameType::Response, json!({"result": {"changed": changed}}))
                            }
                            Some("ckbus.hub_tls_sign") => {
                                tls_signs.fetch_add(1, Ordering::SeqCst);
                                let message = body["params"]["message_b64"].as_str().unwrap_or_default();
                                let scheme = body["params"]["scheme"].as_str().unwrap_or_default();
                                match area.tls_sign(message, scheme).await {
                                    Ok(result) => (FrameType::Response, json!({"result": result})),
                                    Err(refusal) => (FrameType::Error, json!({"code": refusal.code, "message": refusal.message})),
                                }
                            }
                            other => panic!("unexpected ck-bus method {other:?}"),
                        },
                    };
                    send(&mut stream, ty, frame.header.channel, frame.header.corr, reply).await;
                }
            }
        }
    }

    /// The engine pair as the hub instance, under a stand-in daemon routing its ck-bus
    /// calls to a hub area in this process.
    struct HubPair {
        _child: Child,
        _primary: TcpStream,
        _bus: JoinHandle<()>,
        tls_signs: Arc<AtomicUsize>,
        replace_area: mpsc::Sender<Arc<HubArea>>,
    }

    impl HubPair {
        async fn start(dir: &Path, conf: &Path, area: Arc<HubArea>) -> Self {
            let (child, primary, listener, info) = start_wrapper(dir, conf, "nats-hub").await;
            let tls_signs = Arc::new(AtomicUsize::new(0));
            let bus_signs = tls_signs.clone();
            let (replace_area, replacements) = mpsc::channel(1);
            let bus = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                authenticate(&mut stream, &info).await;
                stand_in_hub_daemon(stream, area, bus_signs, replacements).await;
            });
            Self {
                _child: child,
                _primary: primary,
                _bus: bus,
                tls_signs,
                replace_area,
            }
        }
    }

    /// TLS 1.3 server `CertificateVerify` content with a SHA-256 transcript hash.
    fn certificate_verify() -> Vec<u8> {
        let mut message = vec![b' '; 64];
        message.extend_from_slice(b"TLS 1.3, server CertificateVerify\0");
        message.extend_from_slice(&[9; 32]);
        message
    }

    async fn hub_server_id(admin_port: u16) -> String {
        let stream = TcpStream::connect(("127.0.0.1", admin_port)).await.unwrap();
        let mut line = String::new();
        timeout(LIMIT, BufReader::new(stream).read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let info: Value = serde_json::from_str(line.strip_prefix("INFO ").unwrap()).unwrap();
        info["server_id"].as_str().unwrap().to_owned()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs the engine pair (CK_NATS_SERVER_BIN, CK_NATS_ENGINE_BIN)"]
    async fn rig12_a_hub_whose_admin_port_is_taken_comes_up_on_other_ports() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let vault = Arc::new(KeyVault::default());
        for (root_credential, pair) in [
            (RootCredential::BusHubOperator, KeyPair::new_operator()),
            (RootCredential::BusHubAccount, KeyPair::new_account()),
            (RootCredential::BusHubTls, KeyPair::new_user()),
        ] {
            vault.mint(&root_credential.credential_id().unwrap(), pair);
        }
        let files = HubFiles {
            store_root: root.path().join("ckbus"),
            hub_dir: root.path().join("nats-hub"),
        };
        let self_hub = json!({"hub": {
            "source": "self", "fingerprint": HUB_FINGERPRINT, "generation": "1",
            "spki_sha256": "ab".repeat(32), "candidates": [],
        }});
        let hub = HubArea::new(
            HubDeps {
                callosum: Arc::new(OneHub {
                    body: serde_json::to_vec(&self_hub).unwrap(),
                    bridge_port: None,
                }),
                devices: Arc::new(RigDevices {
                    body: StdMutex::new(paired(&[])),
                    notices: StdMutex::new(None),
                }),
                vault: vault.clone(),
                server: Arc::new(NatsHubServer::new(Arc::new(Credentials::new(vault)))),
                own: Arc::new(RigOwn),
                files: files.clone(),
                local_server_url: None,
                account: subc_os::FIRST_ACCOUNT,
                port_is_free: conf::port_is_free,
            },
            HubTiming {
                tick: Duration::from_millis(200),
                ..HubTiming::default()
            },
        );
        hub.spawn();
        let area = hub.clone();
        wait_for("hub setup writes its listener", LIMIT, || {
            let area = area.clone();
            async move { area.current().listener.is_some() }
        })
        .await;
        let ports = || {
            let crate::federation::hub::record::RecordFile::Present(record) =
                crate::federation::hub::record::read(&files.store_root)
            else {
                panic!("missing persisted hub record");
            };
            record.ports()
        };
        let old = ports();
        // It accepts connections and says nothing, as many programs would.
        let _held = TcpListener::bind(("127.0.0.1", old.admin)).await.unwrap();
        let _hub_pair = HubPair::start(
            &root.path().join("hub-pair"),
            &files.server_conf(),
            hub.clone(),
        )
        .await;
        let took = wait_for("the hub up on other ports", Duration::from_secs(90), || {
            let area = area.clone();
            async move { area.health_metrics()["fed.hub_setup"] == "ready" }
        })
        .await;
        note(
            12,
            format!("the hub was ready on other ports after {took:?}"),
        );
        let new = ports();
        assert!(new.leaf != old.leaf && new.admin != old.admin);
        assert!(!hub_server_id(new.admin).await.is_empty());
        assert!(!conf::port_is_free(new.leaf), "the leaf listener is open");
        assert!(conf::port_is_free(old.leaf), "nothing stays at the old one");
    }

    /// The hub of a computer that was linked to another computer's hub in between: with the
    /// real engine, whose store this empties and starts again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs the engine pair (CK_NATS_SERVER_BIN, CK_NATS_ENGINE_BIN)"]
    async fn rig13_a_hub_that_comes_back_after_another_one_has_nothing_old_but_its_inboxes() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let vault = Arc::new(KeyVault::default());
        for (root_credential, pair) in [
            (RootCredential::BusHubOperator, KeyPair::new_operator()),
            (RootCredential::BusHubAccount, KeyPair::new_account()),
            (RootCredential::BusHubTls, KeyPair::new_user()),
        ] {
            vault.mint(&root_credential.credential_id().unwrap(), pair);
        }
        vault.can_rotate.store(true, Ordering::SeqCst);
        let files = HubFiles {
            store_root: root.path().join("ckbus"),
            hub_dir: root.path().join("nats-hub"),
        };
        let hub = HubArea::new(
            HubDeps {
                callosum: Arc::new(OneHub {
                    body: Vec::new(),
                    bridge_port: None,
                }),
                devices: Arc::new(RigDevices {
                    body: StdMutex::new(paired(&[LEAF_FP])),
                    notices: StdMutex::new(None),
                }),
                vault: vault.clone(),
                server: Arc::new(NatsHubServer::new(Arc::new(Credentials::new(
                    vault.clone(),
                )))),
                own: Arc::new(RigOwn),
                files: files.clone(),
                local_server_url: None,
                account: subc_os::FIRST_ACCOUNT,
                port_is_free: |port| {
                    ![conf::HUB_LEAF_PORT, conf::HUB_ADMIN_PORT].contains(&port)
                        && conf::port_is_free(port)
                },
            },
            HubTiming::default(),
        );
        // The test names the hub computer itself, so it steps the area instead of Callosum.
        let row = |source: &str, generation: &str| {
            let fingerprint = match source {
                "self" => HUB_FINGERPRINT,
                _ => OTHER_FP,
            };
            let row = json!({"hub": {
                "source": source, "fingerprint": fingerprint, "generation": generation,
                "spki_sha256": "ab".repeat(32), "candidates": [],
            }});
            crate::federation::leaf::hub::parse_hub_body(&serde_json::to_vec(&row).unwrap())
        };
        let until_ready = |old_pin: Option<String>| {
            let hub = hub.clone();
            async move {
                let began = std::time::Instant::now();
                loop {
                    hub.step(tokio::time::Instant::now()).await;
                    if let (Some(identity), Some(old)) = (hub.identity_json(), &old_pin) {
                        assert_ne!(&identity["spki_sha256"], old);
                    }
                    let health = hub.health_metrics();
                    if health["fed.hub_setup"] == "ready" && hub.identity_json().is_some() {
                        return began.elapsed();
                    }
                    assert!(began.elapsed() < Duration::from_secs(90), "{health:?}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        };
        hub.apply_hub(row("self", "1"));
        hub.step(tokio::time::Instant::now()).await;
        let _hub_pair = HubPair::start(
            &root.path().join("hub-pair"),
            &files.server_conf(),
            hub.clone(),
        )
        .await;
        until_ready(None).await;
        hub.leaf_issue(LEAF_FP, &KeyPair::new_user().public_key())
            .await
            .unwrap();
        let record = || {
            let crate::federation::hub::record::RecordFile::Present(record) =
                crate::federation::hub::record::read(&files.store_root)
            else {
                panic!("missing persisted hub record");
            };
            *record
        };
        let old = record();
        let old_server = hub_server_id(old.ports().admin).await;

        // A credential that the old hub signed for a user who may do everything.
        let user = Arc::new(KeyPair::new_user());
        let everything = [">".to_string()];
        let claims = UserJwt {
            user_public: &user.public_key(),
            issuer_account: &old.hub_account,
            name: "everything",
            issued_at: unix_now(),
            expires_at: unix_now() + JWT_LIFETIME,
            publish: &everything,
            subscribe: &everything,
            answers_within: None,
        };
        let jwt = sign_claims(
            vault.as_ref(),
            &RootCredential::BusHubAccount.credential_id().unwrap(),
            NkeyRole::Account,
            |issuer| claims.claims(issuer),
        )
        .await
        .unwrap()
        .jwt;
        let connect = || {
            let (jwt, user, admin) = (jwt.clone(), user.clone(), old.ports().admin);
            async move {
                let client = async_nats::ConnectOptions::with_jwt(jwt, move |nonce| {
                    let user = user.clone();
                    async move { user.sign(&nonce).map_err(async_nats::AuthError::new) }
                })
                .connect(admin_url(admin))
                .await
                .unwrap();
                async_nats::jetstream::new(client)
            }
        };
        let publish = |js: async_nats::jetstream::Context, subject: String| async move {
            let sent = js.publish(subject, "x".into()).await.unwrap();
            sent.await.unwrap()
        };
        let messages = |js: async_nats::jetstream::Context, stream: String| async move {
            let mut stream = js.get_stream(stream).await.unwrap();
            stream.info().await.unwrap().state.messages
        };
        let old_name = HubName::from_key_pin(&old.spki_sha256).unwrap();
        let inbox = format!("HUB_INBOX_{LEAF_BOX}_{old_name}");
        let js = connect().await;
        let inbox_subject = {
            let stream = js.get_stream(&inbox).await.unwrap();
            stream.cached_info().config.subjects[0].replace('>', "x")
        };
        publish(js.clone(), "ck.fleet.idlog".into()).await;
        publish(js.clone(), inbox_subject).await;
        let residence = js.get_key_value("residence").await.unwrap();
        residence.put("somewhere", "x".into()).await.unwrap();
        assert_eq!(messages(js.clone(), inbox.clone()).await, 1);
        drop((js, residence));

        // Another computer is the hub, this one's leaf links to it, and then it is over.
        hub.apply_hub(row("peer", "2"));
        hub.step(tokio::time::Instant::now()).await;
        Store::new(files.store_root.clone())
            .write_last_linked_hub(OTHER_FP)
            .unwrap();
        hub.apply_hub(row("self", "3"));
        assert_eq!(hub.identity_json(), None);
        let took = until_ready(Some(old.spki_sha256.clone())).await;
        note(13, format!("the new hub was ready after {took:?}"));

        let new = record();
        assert_ne!(new.spki_sha256, old.spki_sha256);
        assert_eq!(new.role_generation.as_deref(), Some("3"));
        assert_eq!(new.ports(), old.ports());
        assert_eq!(vault.rotations.load(Ordering::SeqCst), 1);
        assert_ne!(hub_server_id(new.ports().admin).await, old_server);

        // The old credential still signs in, and finds nothing of the old time.
        let js = connect().await;
        for stream in ["HUB_IDLOG", "KV_residence"] {
            assert_eq!(messages(js.clone(), stream.into()).await, 0, "{stream}");
            let first = js.get_stream(stream).await.unwrap();
            assert!(first.get_raw_message(1).await.is_err(), "{stream}");
        }
        let residence = js.get_key_value("residence").await.unwrap();
        assert_eq!(residence.get("somewhere").await.unwrap(), None);
        // Both are usable, and start from their first message.
        assert_eq!(
            publish(js.clone(), "ck.fleet.idlog".into()).await.sequence,
            1
        );
        assert_eq!(residence.put("elsewhere", "y".into()).await.unwrap(), 1);

        // The inbox kept its message, also when its computer gets a credential for the new
        // hub, which gives the inbox's subjects to a new one.
        assert_eq!(messages(js.clone(), inbox.clone()).await, 1);
        hub.leaf_issue(LEAF_FP, &KeyPair::new_user().public_key())
            .await
            .unwrap();
        assert_eq!(messages(js.clone(), inbox).await, 1);

        let kept: Vec<_> = std::fs::read_dir(files.hub_dir.join("earlier"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(kept.len(), 1);
        for stream in ["HUB_IDLOG", "KV_residence"] {
            assert!(kept[0].join(stream).join("msgs").is_dir(), "{stream}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs the engine pair (CK_NATS_SERVER_BIN, CK_NATS_ENGINE_BIN)"]
    async fn rig14_requested_renewal_reopens_the_real_hub_with_new_empty_streams() {
        use crate::federation::hub::{
            handler::{renew_answer, Caller},
            HUB_RENEW_OP,
        };
        use subc_client_rs::HandlerOutcome;
        use subc_protocol::Principal;

        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let vault = Arc::new(KeyVault::default());
        for (root, pair) in [
            (RootCredential::BusHubOperator, KeyPair::new_operator()),
            (RootCredential::BusHubAccount, KeyPair::new_account()),
            (RootCredential::BusHubTls, KeyPair::new_user()),
        ] {
            vault.mint(&root.credential_id().unwrap(), pair);
        }
        vault.can_rotate.store(true, Ordering::SeqCst);
        let files = HubFiles {
            store_root: root.path().join("ckbus"),
            hub_dir: root.path().join("nats-hub"),
        };
        let hub = HubArea::new(
            HubDeps {
                callosum: Arc::new(OneHub {
                    body: Vec::new(),
                    bridge_port: None,
                }),
                devices: Arc::new(RigDevices {
                    body: StdMutex::new(paired(&[])),
                    notices: StdMutex::new(None),
                }),
                vault: vault.clone(),
                server: Arc::new(NatsHubServer::new(Arc::new(Credentials::new(
                    vault.clone(),
                )))),
                own: Arc::new(RigOwn),
                files: files.clone(),
                local_server_url: None,
                account: subc_os::FIRST_ACCOUNT,
                port_is_free: |port| {
                    ![conf::HUB_LEAF_PORT, conf::HUB_ADMIN_PORT].contains(&port)
                        && conf::port_is_free(port)
                },
            },
            HubTiming::default(),
        );
        hub.apply_hub(crate::federation::leaf::hub::HubView::SelfHub {
            fingerprint: HUB_FINGERPRINT.into(),
            generation: Some("1".into()),
            resume_hub_id: None,
        });
        hub.step(tokio::time::Instant::now()).await;
        let _pair = HubPair::start(
            &root.path().join("hub-pair"),
            &files.server_conf(),
            hub.clone(),
        )
        .await;
        let until_ready = || async {
            let started = std::time::Instant::now();
            loop {
                hub.step(tokio::time::Instant::now()).await;
                if hub.health_metrics()["fed.hub_setup"] == "ready" && hub.identity_json().is_some()
                {
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(90),
                    "{:?}",
                    hub.health_metrics()
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        until_ready().await;
        let record = || match crate::federation::hub::record::read(&files.store_root) {
            crate::federation::hub::record::RecordFile::Present(record) => record,
            _ => panic!("missing hub record"),
        };
        let old = record();
        let old_server = hub_server_id(old.ports().admin).await;
        let user = Arc::new(KeyPair::new_user());
        let claims = UserJwt {
            user_public: &user.public_key(),
            issuer_account: &old.hub_account,
            name: "renew-rig",
            issued_at: unix_now(),
            expires_at: unix_now() + JWT_LIFETIME,
            publish: &[">".into()],
            subscribe: &[">".into()],
            answers_within: None,
        };
        let jwt = sign_claims(
            vault.as_ref(),
            &RootCredential::BusHubAccount.credential_id().unwrap(),
            NkeyRole::Account,
            |issuer| claims.claims(issuer),
        )
        .await
        .unwrap()
        .jwt;
        let connect = || {
            let (jwt, user, admin) = (jwt.clone(), user.clone(), old.ports().admin);
            async move {
                let client = async_nats::ConnectOptions::with_jwt(jwt, move |nonce| {
                    let user = user.clone();
                    async move { user.sign(&nonce).map_err(async_nats::AuthError::new) }
                })
                .connect(admin_url(admin))
                .await
                .unwrap();
                async_nats::jetstream::new(client)
            }
        };
        let js = connect().await;
        js.publish("ck.fleet.idlog", "old".into())
            .await
            .unwrap()
            .await
            .unwrap();
        assert_eq!(
            js.get_stream("HUB_IDLOG")
                .await
                .unwrap()
                .cached_info()
                .state
                .messages,
            1
        );
        drop(js);

        let tls = RootCredential::BusHubTls.credential_id().unwrap();
        vault.mint(&tls, KeyPair::new_user());
        let restored = crate::federation::hub::cert::spki_sha256_hex(&vault.raw_public(&tls));
        let caller = Caller {
            principal: Some(Principal::Reserved {
                module_id: "entorhinal".into(),
            }),
            harness: "restore-rig".into(),
        };
        let request = serde_json::to_vec(&json!({"method": HUB_RENEW_OP, "params": {
            "request_key": "restore", "expected_hub_id": old.spki_sha256, "reason": "restored"
        }}))
        .unwrap();
        let ask = || async {
            let HandlerOutcome::Response(body) = renew_answer(&hub, Some(&caller), &request).await
            else {
                panic!("renewal refused");
            };
            serde_json::from_slice::<Value>(&body).unwrap()["result"].clone()
        };
        assert_eq!(ask().await, json!({"state": "renewing"}));
        assert_eq!(hub.identity_json(), None);
        until_ready().await;
        let new = record();
        assert_eq!(
            ask().await,
            json!({"state": "renewed", "hub_id": new.spki_sha256})
        );
        assert_ne!(new.spki_sha256, old.spki_sha256);
        assert_ne!(new.spki_sha256, restored);
        assert_eq!(new.ports(), old.ports());
        assert_eq!(new.hub_account, old.hub_account);
        assert_eq!(vault.rotations.load(Ordering::SeqCst), 1);
        assert_ne!(hub_server_id(new.ports().admin).await, old_server);
        let js = connect().await;
        assert_eq!(
            js.get_stream("HUB_IDLOG")
                .await
                .unwrap()
                .cached_info()
                .state
                .messages,
            0
        );
        let sent = js
            .publish("ck.fleet.idlog", "new".into())
            .await
            .unwrap()
            .await
            .unwrap();
        assert_eq!(sent.sequence, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs the engine pair (CK_NATS_SERVER_BIN, CK_NATS_ENGINE_BIN)"]
    async fn rig8_ck_bus_hub_side_runs_the_hub_instance() {
        let _serial = RIG_LOCK.lock().await;
        let root = tempfile::tempdir().unwrap();
        let engine = binary("CK_NATS_ENGINE_BIN");

        // The hub computer's ck-bus: the three hub keys in a test vault, the real admin
        // connection to its instance, callosum naming this computer as the hub.
        let vault = Arc::new(KeyVault::default());
        for (root_credential, pair) in [
            (RootCredential::BusHubOperator, KeyPair::new_operator()),
            (RootCredential::BusHubAccount, KeyPair::new_account()),
            (RootCredential::BusHubTls, KeyPair::new_user()),
        ] {
            vault.mint(&root_credential.credential_id().unwrap(), pair);
        }
        let devices = Arc::new(RigDevices {
            body: StdMutex::new(paired(&[LEAF_FP, OTHER_FP])),
            notices: StdMutex::new(None),
        });
        let files = HubFiles {
            store_root: root.path().join("ckbus"),
            hub_dir: root.path().join("nats-hub"),
        };
        let self_hub = json!({"hub": {
            "source": "self", "fingerprint": HUB_FINGERPRINT, "generation": "1",
            "spki_sha256": "ab".repeat(32), "candidates": [],
        }});
        let new_hub = || {
            HubArea::new(
                HubDeps {
                    callosum: Arc::new(OneHub {
                        body: serde_json::to_vec(&self_hub).unwrap(),
                        bridge_port: None,
                    }),
                    devices: devices.clone(),
                    vault: vault.clone(),
                    server: Arc::new(NatsHubServer::new(Arc::new(Credentials::new(
                        vault.clone(),
                    )))),
                    own: Arc::new(RigOwn),
                    files: files.clone(),
                    local_server_url: None,
                    account: subc_os::FIRST_ACCOUNT,
                    port_is_free: |port| {
                        ![conf::HUB_LEAF_PORT, conf::HUB_ADMIN_PORT].contains(&port)
                            && conf::port_is_free(port)
                    },
                },
                HubTiming {
                    leaf_poll: Duration::from_millis(500),
                    tick: Duration::from_millis(200),
                    ..HubTiming::default()
                },
            )
        };
        let hub = new_hub();
        hub.spawn();
        let area = hub.clone();
        wait_for("hub setup writes its listener", LIMIT, || {
            let area = area.clone();
            async move { area.current().listener.is_some() }
        })
        .await;
        assert!(files.server_conf().is_file());
        let hub_pair = HubPair::start(
            &root.path().join("hub-pair"),
            &files.server_conf(),
            hub.clone(),
        )
        .await;
        let took = wait_for(
            "the hub instance up with its accounts and streams",
            Duration::from_secs(60),
            || {
                let area = area.clone();
                async move { area.health_metrics()["fed.hub_setup"] == "ready" }
            },
        )
        .await;
        note(8, format!("hub setup ready after {took:?}"));
        let identity = hub
            .identity_json()
            .expect("a hub that finished setup knows its identity");
        let pin = identity["spki_sha256"].as_str().unwrap().to_string();
        let leaf_port = u16::try_from(identity["leaf_port"].as_u64().unwrap()).unwrap();
        let hub_record = crate::federation::hub::record::read(&files.store_root);
        let crate::federation::hub::record::RecordFile::Present(record) = hub_record else {
            panic!("missing persisted hub record");
        };
        let ports = record.ports();
        assert_ne!(ports.leaf, conf::HUB_LEAF_PORT);
        assert_ne!(ports.admin, conf::HUB_ADMIN_PORT);
        assert_eq!(leaf_port, ports.leaf);
        assert_eq!(
            hub.current().to_json()["hub_listener"]["port"],
            json!(leaf_port)
        );

        // The joining computer: its own operator and federation account, connecting to
        // the pinned hub through the relay with a JWT from `hub_leaf_issue`.
        let box_operator = Operator::new("BOX");
        let fed = Account::new("FED", true);
        let box_conf = Server::configure(
            &engine,
            root.path(),
            "boxa",
            "boxa",
            &box_operator,
            &[&fed],
            Resolver::Memory,
            "",
        )
        .conf
        .clone();
        let issued = Arc::new(StdMutex::new(Vec::new()));
        let leaf_vault = Arc::new(KeyVault::default());
        let leaf_nkey = leaf_vault.mint(
            &RootCredential::BusLeaf.credential_id().unwrap(),
            KeyPair::new_user(),
        );
        let links = Arc::new(SystemLinks {
            url: StdMutex::new(None),
            creds: box_operator.sys_user.creds.clone(),
            system: tokio::sync::Mutex::new(None),
        });
        let peer_row = json!({"hub": {
            "source": "peer", "fingerprint": HUB_FINGERPRINT, "generation": "1",
            "spki_sha256": pin,
            "candidates": [{"host": "127.0.0.1", "port": leaf_port, "kind": "lan"}],
        }});
        let bridge = Proxy::start(leaf_port).await;
        let new_leaf = || {
            LeafArea::new(
                LeafDeps {
                    callosum: Arc::new(OneHub {
                        body: serde_json::to_vec(&peer_row).unwrap(),
                        bridge_port: Some(bridge.port),
                    }),
                    issuer: Arc::new(ForwardedIssue {
                        hub: hub.clone(),
                        issued: issued.clone(),
                    }),
                    local_hub: Arc::new(NoLocalHub),
                    hub_credentials: Arc::new(NoHubCredentials),
                    vault: leaf_vault.clone(),
                    links: links.clone(),
                    quiet: Arc::new(AlwaysQuiet),
                    accounts: Arc::new(FixedAccount(fed.public_key())),
                    store: Store::new(root.path().join("pair/state")),
                },
                Timing {
                    link_poll: Duration::from_millis(500),
                    tick: Duration::from_millis(200),
                    ..Timing::default()
                },
            )
        };
        let leaf = new_leaf();
        leaf.spawn();
        let pair = EnginePair::start(&root.path().join("pair"), &box_conf, leaf.clone()).await;
        let box_url = format!("nats://127.0.0.1:{}", pair.client_port);
        *links.url.lock().unwrap() = Some(box_url.clone());

        // 1. The leaf connects with the JWT `hub_leaf_issue` gave it.
        let took = wait_for("the leaf at the hub", LIMIT, || {
            let area = area.clone();
            async move { area.health_metrics()["fed.hub_leafs_connected"] == 1 }
        })
        .await;
        let jwt = issued.lock().unwrap()[0].clone();
        assert!(pair
            .signs()
            .iter()
            .any(|sign| sign.jwt.as_deref() == Some(jwt.as_str())));
        assert!(hub_pair.tls_signs.load(Ordering::SeqCst) >= 1);
        assert_eq!(hub.health_metrics()["fed.hub_issued"], 1);
        assert_eq!(
            hub.leaf_grant_digest(LEAF_FP).as_deref(),
            Some(jwt_grant_digest(&jwt).as_str()),
            "the hub reports the digest of the grant it issued"
        );
        note(
            8,
            format!("leaf up at the hub after {took:?} with the issued JWT"),
        );

        // Put fresh bus areas behind the existing watches, withholding their hub views
        // as happens while callosum is still delivering its initial snapshot.
        let fed_public = fed.public_key();
        let before = links.leafs(&fed_public).await.unwrap();
        assert_eq!(before.len(), 1);
        let original_hub = hub_server_id(ports.admin).await;
        let restarted_hub = new_hub();
        let restarted_leaf = new_leaf();
        hub_pair
            .replace_area
            .send(restarted_hub.clone())
            .await
            .unwrap();
        pair.replace_area
            .send(restarted_leaf.clone())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            links.leafs(&fed_public).await.unwrap(),
            before,
            "the original leaf link must survive undecided watches"
        );
        assert_eq!(hub_server_id(ports.admin).await, original_hub);
        restarted_hub.apply_hub(crate::federation::leaf::hub::parse_hub_body(
            &serde_json::to_vec(&self_hub).unwrap(),
        ));
        restarted_hub.step(tokio::time::Instant::now()).await;
        restarted_leaf.apply_hub(crate::federation::leaf::hub::parse_hub_body(
            &serde_json::to_vec(&peer_row).unwrap(),
        ));
        restarted_leaf.step(tokio::time::Instant::now()).await;
        assert_eq!(
            restarted_hub.current().listener,
            Some(record.as_ref().into())
        );
        assert_eq!(restarted_leaf.current().remotes, leaf.current().remotes);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            links.leafs(&fed_public).await.unwrap(),
            before,
            "the unchanged decisions must not replace the link"
        );
        assert_eq!(hub_server_id(ports.admin).await, original_hub);

        // 2. Its own hub inbox answers across the leaf; another box's never does.
        let other_key = Arc::new(KeyPair::new_user());
        let other_jwt = hub
            .leaf_issue(OTHER_FP, &other_key.public_key())
            .await
            .unwrap();
        let probe = super::connect(&box_url, &fed.user("probe")).await;
        let ask = |subject: String| {
            let probe = probe.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), probe.request(subject, "".into()))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|reply| serde_json::from_slice::<Value>(&reply.payload).ok())
            }
        };
        let hub_name = &pin[..16];
        let own = format!("HUB_INBOX_{LEAF_BOX}_{hub_name}");
        let mut answered = None;
        for _ in 0..20 {
            answered = ask(format!("$JS.hub.API.STREAM.INFO.{own}")).await;
            if answered.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let answered = answered.expect("the own inbox's info crosses the leaf");
        assert_eq!(answered["config"]["name"], json!(own), "{answered}");
        let other = format!("HUB_INBOX_{OTHER_BOX}_{hub_name}");
        for verb in [
            "STREAM.INFO",
            "STREAM.PURGE",
            "STREAM.DELETE",
            "CONSUMER.CREATE",
        ] {
            let reply = ask(format!("$JS.hub.API.{verb}.{other}")).await;
            assert!(
                reply.is_none(),
                "{verb} on another box's inbox answered: {reply:?}"
            );
        }
        note(
            8,
            "own HUB_INBOX answers; another box's info, purge, delete and create do not",
        );

        // 3. The 41st immediate TLS signature is refused. The link is up, so no
        // handshake competes for the bucket; two seconds refill it to its burst. The
        // first 40 name a scheme the hub refuses after taking their token: they return
        // at once, where 40 real signatures in a debug build take long enough to earn
        // a token back at 20 a second and would hide the refusal.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let message = URL_SAFE_NO_PAD.encode(certificate_verify());
        let mut outcomes = Vec::new();
        for _ in 0..40 {
            outcomes.push(
                hub.tls_sign(&message, "rsa")
                    .await
                    .map(|_| ())
                    .map_err(|r| r.code),
            );
        }
        outcomes.push(
            hub.tls_sign(&message, "ed25519")
                .await
                .map(|_| ())
                .map_err(|r| r.code),
        );
        assert!(
            outcomes[..40]
                .iter()
                .all(|o| *o == Err(tls_code::BAD_REQUEST)),
            "{outcomes:?}"
        );
        assert_eq!(outcomes[40], Err(tls_code::RATE_LIMITED));
        // A token returns within 50 ms, and a real signature passes again.
        tokio::time::sleep(Duration::from_millis(100)).await;
        hub.tls_sign(&message, "ed25519").await.unwrap();
        note(
            8,
            "the 41st immediate TLS signature is refused, and one passes 100 ms later",
        );

        // 4. The hub refuses the old JWT after the other computer rotates its key.
        let connect_other = |jwt, key: Arc<KeyPair>| async move {
            async_nats::ConnectOptions::with_jwt(jwt, move |nonce| {
                let key = key.clone();
                async move { key.sign(&nonce).map_err(async_nats::AuthError::new) }
            })
            .connect(admin_url(ports.admin))
            .await
        };
        let computer = connect_other(other_jwt.clone(), other_key.clone())
            .await
            .unwrap();
        let memory = async_nats::jetstream::with_domain(computer, "hub");
        let old_subject = format!("ck.fleet.memory.{OTHER_BOX}.change");
        assert!(js_publish(&memory, &old_subject, "before change-over")
            .await
            .unwrap()
            .contains("stream=HUB_MEMORY seq=1"));
        let response = crate::federation::hub::handler::query(
            &restarted_hub,
            &restarted_leaf,
            Some(&crate::federation::hub::handler::Caller {
                principal: Some(subc_protocol::Principal::Reserved {
                    module_id: "magic-context".into(),
                }),
                harness: "memory-test".into(),
            }),
            &json!({"method": "ckbus.hub_memory", "params": {"step": "change_over"}}),
        )
        .await;
        let Some(subc_client_rs::HandlerOutcome::Response(body)) = response else {
            panic!("the memory change-over did not return a response");
        };
        let reply: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(reply["result"]["state"], "changed", "{reply}");
        // The computer's reader uses the hub domain across the leaf link. The direct
        // connection above exercises the publishing permissions of the issued login.
        let reader = async_nats::jetstream::with_domain(probe.clone(), "hub");
        let old = reader.get_stream("HUB_MEMORY").await.unwrap();
        assert!(old.cached_info().config.sealed);
        assert_eq!(
            old.get_raw_message(1).await.unwrap().payload,
            "before change-over"
        );
        let error = js_publish(&memory, &old_subject, "after change-over")
            .await
            .unwrap_err();
        assert!(error.contains("sealed"), "{error}");
        let own_box = format!("ck.fleet.membox.{OTHER_BOX}");
        assert!(js_publish(&memory, &own_box, "own mailbox")
            .await
            .unwrap()
            .contains("stream=HUB_MEMORY_BOX seq=1"));
        assert!(js_publish(
            &memory,
            &format!("ck.fleet.membox.{LEAF_BOX}"),
            "other mailbox"
        )
        .await
        .is_err());
        assert_eq!(
            stream_contents(&reader, "HUB_MEMORY_BOX").await,
            [(1, own_box, "own mailbox".into())]
        );

        let next_key = Arc::new(KeyPair::new_user());
        let next_jwt = hub
            .leaf_issue(OTHER_FP, &next_key.public_key())
            .await
            .unwrap();
        connect_other(next_jwt.clone(), next_key.clone())
            .await
            .unwrap();
        assert!(
            connect_other(other_jwt, other_key.clone()).await.is_err(),
            "rotation must revoke the previous key before returning"
        );

        // 5. Removal: the computer leaves callosum's list. Its leaf key is revoked in the
        // hub account, the claims update drops its connection, it stays out, and a
        // re-issue is refused.
        tokio::time::sleep(Duration::from_secs(1)).await;
        devices.set(paired(&[])).await;
        let took = wait_for("the removed leaf dropped at the hub", LIMIT, || {
            let area = area.clone();
            async move { area.health_metrics()["fed.hub_leafs_connected"] == 0 }
        })
        .await;
        let fed_public = fed.public_key();
        wait_for("the removed leaf dropped at the box", LIMIT, || {
            let links = links.clone();
            let fed_public = fed_public.clone();
            async move {
                links
                    .leafs(&fed_public)
                    .await
                    .is_ok_and(|now| now.is_empty())
            }
        })
        .await;
        // The engine redials every second with its revoked JWT; none gets in.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(hub.health_metrics()["fed.hub_leafs_connected"], 0);
        assert!(links.leafs(&fed_public).await.unwrap().is_empty());
        let refused = hub.leaf_issue(LEAF_FP, &leaf_nkey).await.unwrap_err();
        assert_eq!(refused.code, issue_code::NOT_PAIRED);
        assert!(connect_other(next_jwt, next_key.clone()).await.is_err());
        let crate::federation::hub::record::RecordFile::Present(removed) =
            crate::federation::hub::record::read(&files.store_root)
        else {
            panic!("missing removal record")
        };
        let removal_cutoff = removed.removed[OTHER_FP].removed_at;
        assert_eq!(removed.revocations[&next_key.public_key()], removal_cutoff);
        assert_eq!(
            removed.revocations[&other_key.public_key()],
            removal_cutoff,
            "removal revokes historical keys at the removal cutoff too"
        );
        note(
            8,
            format!("removal: revoked and dropped after {took:?}, stays out, re-issue refused"),
        );
    }

    // ---------------------------------------------------------------------------------
    // Rig 9: a changed leaf grant reaches the live link. The hub is a stock server; the
    // leaf is the engine pair driven by ck-bus's leaf area, whose steps the test runs
    // itself so it can stop them at any point, as a crash would.
    // ---------------------------------------------------------------------------------

    /// The hub's ck-bus as the leaf sees it, issuing whatever grant the test sets, and
    /// callosum's bridges to it. As the leaf's own hub it issues the same way.
    struct ScriptedHub {
        /// Signs the leaf JWTs. The hub refuses any signer but its own account.
        signer: StdMutex<KeyPair>,
        /// The subjects a leaf may publish to the hub.
        publish: StdMutex<Vec<String>>,
        issued: StdMutex<Vec<String>>,
        /// When set, the real time the next JWT expires at.
        next_expiry: StdMutex<Option<i64>>,
        leaf_port: u16,
        pin: String,
        bridges: AtomicUsize,
        bridges_down: std::sync::atomic::AtomicBool,
    }

    /// How much older than it looks a JWT with a short life is.
    const HIDDEN_AGE: i64 = 3000;

    impl ScriptedHub {
        fn grant(&self, publish: &[&str]) {
            *self.publish.lock().unwrap() = publish.iter().map(|s| s.to_string()).collect();
        }

        fn issue_now(&self, leaf_nkey: &str) -> String {
            let mut issued = self.issued.lock().unwrap();
            let now = unix_now();
            // A JWT that ends soon looks long-lived to the leaf, which measures its life
            // from its arrival: so it is neither renewed nor refused before the link is up.
            let times = match self.next_expiry.lock().unwrap().take() {
                Some(expires_at) => (now - HIDDEN_AGE, expires_at),
                None => (now, now + JWT_LIFETIME),
            };
            let jwt = signed_leaf_jwt(
                &self.signer.lock().unwrap(),
                leaf_nkey,
                &format!("box-leaf-{}", issued.len()),
                times,
                json!({
                    "pub": {"allow": *self.publish.lock().unwrap()},
                    "sub": {"allow": ["_INBOX.>"]},
                }),
            );
            issued.push(jwt.clone());
            jwt
        }

        fn digest(&self) -> String {
            let none = Default::default();
            crate::grants::permission_digest(
                &self.publish.lock().unwrap().iter().cloned().collect(),
                &["_INBOX.>".to_string()].into(),
                &none,
                &none,
            )
        }

        fn issues(&self) -> usize {
            self.issued.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl PeerIssuer for ScriptedHub {
        async fn hub_leaf_issue(&self, _hub: &str, leaf_nkey: &str) -> Result<String, String> {
            Ok(self.issue_now(leaf_nkey))
        }

        async fn hub_leaf_grant_digest(&self, _hub: &str) -> Result<Option<String>, String> {
            Ok(Some(self.digest()))
        }
    }

    #[async_trait]
    impl LocalHub for ScriptedHub {
        async fn identity(&self) -> Result<LocalHubIdentity, String> {
            Ok(LocalHubIdentity {
                spki_sha256: self.pin.clone(),
                leaf_port: self.leaf_port,
            })
        }

        async fn issue(&self, leaf_nkey: &str) -> Result<String, KeyFailure> {
            Ok(self.issue_now(leaf_nkey))
        }

        fn leaf_port(&self) -> Option<u16> {
            Some(self.leaf_port)
        }

        fn leaf_grant_digest(&self) -> Option<String> {
            Some(self.digest())
        }
    }

    #[async_trait]
    impl Callosum for ScriptedHub {
        async fn hub_watch(&self) -> Result<mpsc::Receiver<Vec<u8>>, String> {
            Err("the test hands the hub row over itself".into())
        }

        async fn hub_read(&self) -> Result<Vec<u8>, String> {
            Err("the test hands the hub row over itself".into())
        }

        /// Like callosum's, a bridge port carries one connection and then stops listening.
        async fn leaf_bridge_open(&self, _fingerprint: &str) -> Result<u16, BridgeRefusal> {
            if self.bridges_down.load(Ordering::SeqCst) {
                return Err("the hub computer is not connected".to_string().into());
            }
            self.bridges.fetch_add(1, Ordering::SeqCst);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let hub_port = self.leaf_port;
            tokio::spawn(async move {
                let Ok(Ok((mut leaf, _))) = timeout(LIMIT, listener.accept()).await else {
                    return;
                };
                drop(listener);
                if let Ok(mut hub) = TcpStream::connect(("127.0.0.1", hub_port)).await {
                    let _ = tokio::io::copy_bidirectional(&mut leaf, &mut hub).await;
                }
            });
            Ok(port)
        }
    }

    /// One ck-bus process: a leaf area and the loop driving it. Dropping it is a crash.
    struct BusProcess {
        area: Arc<LeafArea>,
        steps: JoinHandle<()>,
    }

    impl Drop for BusProcess {
        fn drop(&mut self) {
            self.steps.abort();
        }
    }

    struct GrantRig {
        root: tempfile::TempDir,
        hub_server: Server,
        hub: Arc<ScriptedHub>,
        hub_account: Account,
        fed: Account,
        vault: Arc<KeyVault>,
        links: Arc<SystemLinks>,
        uptime_offset: Arc<AtomicI64>,
        self_hub: bool,
        expiry_margin: Duration,
    }

    impl GrantRig {
        /// A hub, and the leaf computer's engine pair linked to it under `publish`.
        async fn start(
            self_hub: bool,
            expiry_margin: Duration,
            publish: &[&str],
            first_expiry: Option<i64>,
        ) -> (Self, BusProcess, EnginePair) {
            let root = tempfile::tempdir().unwrap();
            let (cert, key, pin) = hub_certificate(&root.path().join("tls"));
            let hub_account = Account::new("USER", true);
            // As ck-bus configures its hub: the leaf must not learn a second address and
            // dial past the bridge.
            let mut hub_server = Server::configure(
                &nats_server_bin(),
                root.path(),
                "hub",
                "hub",
                &Operator::new("HUB"),
                &[&hub_account],
                Resolver::Memory,
                &format!(
                    "leafnodes {{ listen: \"127.0.0.1:-1\", no_advertise: true, tls {{ cert_file: \"{}\", key_file: \"{}\", handshake_first: true }} }}",
                    cert.display(),
                    key.display()
                ),
            );
            hub_server.start().await;
            let varz: Value =
                serde_json::from_str(&http_get(hub_server.http_port, "/varz").await.unwrap())
                    .unwrap();
            let hub = Arc::new(ScriptedHub {
                signer: StdMutex::new(KeyPair::from_seed(&hub_account.kp.seed().unwrap()).unwrap()),
                publish: StdMutex::default(),
                issued: StdMutex::default(),
                next_expiry: StdMutex::new(first_expiry),
                leaf_port: u16::try_from(varz["leaf"]["port"].as_u64().unwrap()).unwrap(),
                pin,
                bridges: AtomicUsize::new(0),
                bridges_down: Default::default(),
            });
            hub.grant(publish);
            let operator = Operator::new("BOX");
            let fed = Account::new("FED", true);
            let conf = Server::configure(
                &nats_server_bin(),
                root.path(),
                "box",
                "box",
                &operator,
                &[&fed],
                Resolver::Memory,
                "",
            )
            .conf
            .clone();
            let vault = Arc::new(KeyVault::default());
            vault.mint(
                &RootCredential::BusLeaf.credential_id().unwrap(),
                KeyPair::new_user(),
            );
            let rig = Self {
                hub_server,
                hub,
                hub_account,
                fed,
                vault,
                links: Arc::new(SystemLinks {
                    url: StdMutex::new(None),
                    creds: operator.sys_user.creds.clone(),
                    system: tokio::sync::Mutex::new(None),
                }),
                uptime_offset: Arc::new(AtomicI64::new(0)),
                self_hub,
                expiry_margin,
                root,
            };
            let bus = rig.start_bus();
            let pair =
                EnginePair::start(&rig.root.path().join("pair"), &conf, bus.area.clone()).await;
            *rig.links.url.lock().unwrap() = Some(format!("nats://127.0.0.1:{}", pair.client_port));
            rig.wait_state(&bus, "connected").await;
            (rig, bus, pair)
        }

        fn start_bus(&self) -> BusProcess {
            let offset = self.uptime_offset.clone();
            let area = LeafArea::with_uptime(
                LeafDeps {
                    callosum: self.hub.clone(),
                    issuer: self.hub.clone(),
                    local_hub: self.hub.clone(),
                    hub_credentials: Arc::new(NoHubCredentials),
                    vault: self.vault.clone(),
                    links: self.links.clone(),
                    quiet: Arc::new(AlwaysQuiet),
                    accounts: Arc::new(FixedAccount(self.fed.public_key())),
                    store: Store::new(self.root.path().join("pair/state")),
                },
                Timing {
                    link_poll: Duration::from_millis(200),
                    grant_check_period: Duration::from_secs(1),
                    expiry_margin: self.expiry_margin,
                    ..Timing::default()
                },
                move || leaf_uptime(&offset),
            );
            let row = json!({"hub": {
                "source": if self.self_hub { "self" } else { "peer" },
                "fingerprint": HUB_FINGERPRINT, "generation": "1",
                "spki_sha256": self.hub.pin, "candidates": [],
            }});
            area.apply_hub(crate::federation::leaf::hub::parse_hub_body(
                &serde_json::to_vec(&row).unwrap(),
            ));
            let driven = area.clone();
            let steps = tokio::spawn(async move {
                loop {
                    driven.step(tokio::time::Instant::now()).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
            BusProcess { area, steps }
        }

        async fn wait_state(&self, bus: &BusProcess, prefix: &str) {
            wait_for("the remote state", LIMIT, || async {
                bus.area.health_metrics()["fed.remote_state"]
                    .as_str()
                    .unwrap()
                    .starts_with(prefix)
            })
            .await;
        }

        async fn link(&self) -> LeafLink {
            let links = self.links.leafs(&self.fed.public_key()).await.unwrap();
            assert_eq!(links.len(), 1, "{links:?}");
            links[0].clone()
        }

        /// Waits until a connection other than `old` is up, then long enough that a second
        /// reconnect would show, and returns the connection that stayed.
        async fn replaced(&self, old: &LeafLink) -> LeafLink {
            let account = self.fed.public_key();
            wait_for("a new leaf connection", LIMIT, || async {
                self.links
                    .leafs(&account)
                    .await
                    .is_ok_and(|links| links.len() == 1 && links[0].id != old.id)
            })
            .await;
            let new = self.link().await;
            self.stays(&new).await;
            assert_eq!(new.server_id, old.server_id, "the engine kept running");
            new
        }

        async fn stays(&self, link: &LeafLink) {
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert_eq!(self.link().await.id, link.id, "an unwanted reconnect");
            }
            let user = self.hub_account.public_key();
            assert_eq!(
                hub_leafs_bound_to(self.hub_server.http_port, &user).await,
                1,
                "the hub holds one connection: the old one is gone"
            );
        }

        /// Whether a message a local client publishes on `subject` reaches the hub.
        async fn crosses(&self, local: &async_nats::Client, subject: &str) -> bool {
            let hub =
                super::connect(&self.hub_server.url(), &self.hub_account.user("reader")).await;
            let mut messages = hub.subscribe(subject.to_string()).await.unwrap();
            hub.flush().await.unwrap();
            for _ in 0..8 {
                local
                    .publish(subject.to_string(), "x".into())
                    .await
                    .unwrap();
                local.flush().await.unwrap();
                if timeout(Duration::from_millis(250), messages.next())
                    .await
                    .is_ok()
                {
                    return true;
                }
            }
            false
        }
    }

    /// A local client's connection id and the server run it is connected to.
    fn local_id(client: &async_nats::Client) -> (String, u64) {
        let info = client.server_info();
        (info.server_id, info.client_id)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs nats-server, the engine pair and openssl"]
    async fn rig9_a_changed_grant_replaces_only_the_peer_leaf_link_and_only_once() {
        let _serial = RIG_LOCK.lock().await;
        let (rig, bus, pair) = GrantRig::start(
            false,
            Duration::from_secs(60),
            &["fed.kept", "fed.removed"],
            None,
        )
        .await;
        let local = super::connect(
            &format!("nats://127.0.0.1:{}", pair.client_port),
            &rig.fed.user("local"),
        )
        .await;
        let local_before = local_id(&local);
        let first = rig.link().await;
        assert!(rig.crosses(&local, "fed.kept").await);
        assert!(rig.crosses(&local, "fed.removed").await);
        assert!(!rig.crosses(&local, "fed.added").await);

        // A renewal under the same grant: a new JWT, the same connection.
        rig.uptime_offset.store(JWT_LIFETIME / 2, Ordering::SeqCst);
        wait_for("the renewal", LIMIT, || async { rig.hub.issues() >= 2 }).await;
        rig.uptime_offset.store(0, Ordering::SeqCst);
        rig.stays(&first).await;
        let issues = rig.hub.issues();
        assert_eq!(pair.signs().len(), 1);
        note(9, "same-grant renewal: no reconnect");

        // The hub's build grants another set: one new JWT, one reconnect.
        rig.hub.grant(&["fed.kept", "fed.added"]);
        let second = rig.replaced(&first).await;
        assert_eq!((rig.hub.issues(), pair.signs().len()), (issues + 1, 2));
        assert_eq!(rig.hub.bridges.load(Ordering::SeqCst), 2);
        assert!(rig.crosses(&local, "fed.kept").await);
        assert!(rig.crosses(&local, "fed.added").await);
        assert!(!rig.crosses(&local, "fed.removed").await);
        note(
            9,
            "grant change: one reconnect; the added subject passes, the removed one doesn't",
        );

        // ck-bus dies holding the new JWT, before it could reconnect.
        rig.hub.bridges_down.store(true, Ordering::SeqCst);
        rig.hub.grant(&["fed.kept", "fed.later"]);
        wait_for("the pending reconnect", LIMIT, || async {
            bus.area.health_metrics()["fed.leaf_reconnect_pending"] == "grant_changed"
        })
        .await;
        assert_eq!(
            rig.link().await.id,
            second.id,
            "no bridge, so the old link stays"
        );
        drop(bus);
        rig.hub.bridges_down.store(false, Ordering::SeqCst);
        let bus = rig.start_bus();
        pair.replace_area.send(bus.area.clone()).await.unwrap();
        let third = rig.replaced(&second).await;
        assert_eq!(pair.signs().len(), 3);
        assert!(rig.crosses(&local, "fed.later").await);
        assert!(!rig.crosses(&local, "fed.added").await);
        note(
            9,
            "restart before the reconnect: the next ck-bus ends on the new grant",
        );

        // A hub that refuses the new credential: each attempt needs a new bridge, and
        // those keep their ten-second spacing. Local clients notice nothing.
        let (bridges, signs) = (rig.hub.bridges.load(Ordering::SeqCst), pair.signs().len());
        let own_signer =
            std::mem::replace(&mut *rig.hub.signer.lock().unwrap(), KeyPair::new_account());
        rig.hub.grant(&["fed.kept"]);
        rig.wait_state(&bus, "connecting").await;
        tokio::time::sleep(Duration::from_secs(15)).await;
        let bridges = rig.hub.bridges.load(Ordering::SeqCst) - bridges;
        let signs = pair.signs().len() - signs;
        assert!((1..=3).contains(&bridges), "{bridges} bridges in 15 s");
        assert!((1..=3).contains(&signs), "{signs} signatures in 15 s");
        let health = bus.area.health_metrics();
        assert_eq!(health["fed.remote_state"], "connecting");
        assert_eq!(health["fed.hub_state"], "unreachable");
        note(
            9,
            format!("refusing hub: {bridges} bridges and {signs} signatures in 15 s"),
        );

        // Accepted again at the next renewal, on the grant that was refused before.
        *rig.hub.signer.lock().unwrap() = own_signer;
        rig.uptime_offset.store(JWT_LIFETIME / 2, Ordering::SeqCst);
        rig.wait_state(&bus, "connected").await;
        rig.uptime_offset.store(0, Ordering::SeqCst);
        assert!(rig.crosses(&local, "fed.kept").await);
        assert!(!rig.crosses(&local, "fed.later").await);
        assert_ne!(rig.link().await.id, third.id);
        assert_eq!(
            local_id(&local),
            local_before,
            "the local connection never dropped"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs nats-server, the engine pair and openssl"]
    async fn rig10_a_self_hub_follows_its_grant_across_a_ck_bus_restart() {
        let _serial = RIG_LOCK.lock().await;
        let (rig, bus, pair) =
            GrantRig::start(true, Duration::from_secs(60), &["fed.old"], None).await;
        let local = super::connect(
            &format!("nats://127.0.0.1:{}", pair.client_port),
            &rig.fed.user("local"),
        )
        .await;
        let local_before = local_id(&local);
        let first = rig.link().await;

        // A restart under the same grant keeps the connection.
        drop(bus);
        let bus = rig.start_bus();
        pair.replace_area.send(bus.area.clone()).await.unwrap();
        rig.wait_state(&bus, "connected").await;
        rig.stays(&first).await;
        assert_eq!(pair.signs().len(), 1);

        // The next build grants another set. Its first JWT already carries it, and only the
        // record of the old connect shows that the live link does not.
        drop(bus);
        rig.hub.grant(&["fed.new"]);
        let bus = rig.start_bus();
        pair.replace_area.send(bus.area.clone()).await.unwrap();
        rig.replaced(&first).await;
        assert_eq!(pair.signs().len(), 2);
        assert!(rig.crosses(&local, "fed.new").await);
        assert!(!rig.crosses(&local, "fed.old").await);

        // A refusing hub: nats-server redials the fixed port about once a second.
        *rig.hub.signer.lock().unwrap() = KeyPair::new_account();
        rig.hub.grant(&["fed.refused"]);
        rig.wait_state(&bus, "connecting").await;
        let signs = pair.signs().len();
        tokio::time::sleep(Duration::from_secs(10)).await;
        let signs = pair.signs().len() - signs;
        assert!((1..=11).contains(&signs), "{signs} signatures in 10 s");
        assert_eq!(rig.hub.bridges.load(Ordering::SeqCst), 0);
        assert_eq!(bus.area.health_metrics()["fed.hub_state"], "unreachable");
        assert_eq!(
            local_id(&local),
            local_before,
            "the local connection never dropped"
        );
        note(
            10,
            format!(
                "self hub: one reconnect across a restart; {signs} signatures in 10 s of refusals"
            ),
        );
    }

    /// Runs a leaf whose first JWT expires after 45 s while a renewed one is held, and
    /// answers how long the hub was without a leaf connection and how many connects were
    /// signed. `deliberate` lets ck-bus act before the expiry; otherwise the hub's close
    /// ends the connection.
    async fn gap_around_expiry(self_hub: bool, deliberate: bool) -> (Duration, usize) {
        let expires_at = unix_now() + 45;
        let (rig, bus, pair) = GrantRig::start(
            self_hub,
            Duration::from_secs(20),
            &["fed.kept"],
            Some(expires_at),
        )
        .await;
        assert!(unix_now() < expires_at - 25, "the link came up in time");
        // Now the leaf learns the JWT's real age, or 100 s less than that.
        let age = if deliberate {
            HIDDEN_AGE
        } else {
            HIDDEN_AGE - 100
        };
        rig.uptime_offset.store(age, Ordering::SeqCst);
        wait_for("the renewal", LIMIT, || async { rig.hub.issues() >= 2 }).await;
        let user = rig.hub_account.public_key();
        let (mut gap, mut down_since) = (Duration::ZERO, None);
        while unix_now() < expires_at + 25 {
            if hub_leafs_bound_to(rig.hub_server.http_port, &user).await == 0 {
                let since = *down_since.get_or_insert_with(std::time::Instant::now);
                gap = gap.max(since.elapsed());
            } else {
                down_since = None;
            }
            if deliberate && unix_now() == expires_at - 2 {
                assert_eq!(pair.signs().len(), 2, "reconnected before the expiry");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        rig.wait_state(&bus, "connected").await;
        (gap, pair.signs().len())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "needs nats-server, the engine pair and openssl"]
    async fn rig11_an_expiring_leaf_reconnects_once_before_the_hub_closes_it() {
        let _serial = RIG_LOCK.lock().await;
        for self_hub in [false, true] {
            let (left_alone, _) = gap_around_expiry(self_hub, false).await;
            let (gap, signs) = gap_around_expiry(self_hub, true).await;
            note(
                11,
                format!(
                    "self hub {self_hub}: without a leaf for {left_alone:?} after the hub's \
                     expiry close, {gap:?} after a deliberate reconnect"
                ),
            );
            assert_eq!(signs, 2, "one deliberate reconnect");
            assert!(gap < Duration::from_secs(4), "{gap:?}");
        }
    }
}
