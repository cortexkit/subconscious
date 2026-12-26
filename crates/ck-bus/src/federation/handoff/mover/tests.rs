//! The mover's waits, and what it does when the clock is set, without a server.

use std::{cell::Cell, path::Path};

use async_nats::HeaderMap;
use async_trait::async_trait;
use hpke::{kem::X25519HkdfSha256, Kem as _, Serializable as _};
use nkeys::KeyPair;
use tokio::time::{sleep, Instant};

use super::{
    super::{
        store,
        tests::{hpke_open, rig_seal, A, B},
        PeerKeys,
    },
    *,
};
use crate::federation::{leaf::area::LOGGED, test_support::KeyVault};

thread_local! {
    static CLOCK_SET_FORWARD: Cell<i64> = const { Cell::new(0) };
}

/// The mover's clock in tests, which a test can set forward for its own thread.
pub(super) fn unix_secs() -> i64 {
    store::unix_secs() + CLOCK_SET_FORWARD.get()
}

struct Unreachable;

#[async_trait]
impl Peers for Unreachable {
    async fn lookup(&self, _: &BoxId) -> Result<Peer, String> {
        Err("no answer".into())
    }
}

#[async_trait]
impl Opener for Unreachable {
    async fn open(&self, _: &[u8], _: &[u8], _: &[u8]) -> Result<Vec<u8>, OpenError> {
        Err(OpenError::Unavailable("no answer".into()))
    }
}

/// A mover whose connections have ended: whatever it sends or acknowledges fails at once.
async fn mover(directory: &Path) -> Mover {
    mover_with(directory, Arc::new(Unreachable), Arc::new(Unreachable)).await
}

async fn mover_with(directory: &Path, peers: Arc<dyn Peers>, opener: Arc<dyn Opener>) -> Mover {
    let client = async_nats::ConnectOptions::new()
        .retry_on_initial_connect()
        .max_reconnects(1)
        .connect("127.0.0.1:1")
        .await
        .unwrap();
    while client.subscribe("probe").await.is_ok() {
        sleep(Duration::from_millis(10)).await;
    }
    let js = jetstream::new(client);
    Mover::new(
        Inputs {
            machine: BoxId::parse(A).unwrap(),
            names: AccountNames::derive(&format!("box_{A}")).unwrap(),
            box_js: js.clone(),
            fed_js: js,
            peers,
            signing: Arc::new(KeyVault::default()),
            opener,
            health: Arc::default(),
            epoch: 1,
            hub: Some(HubName::from_key_pin(&"01".repeat(32)).unwrap()),
            linked: watch::channel(true).1,
            sources: Vec::new(),
            inbox_floor: 0,
        },
        &directory.join("handoff.sqlite3"),
    )
    .unwrap()
}

/// When the first `count` attempts to move a message came, in seconds since the first.
async fn attempts(mover: &Mover, lane: Lane, subject: String, count: usize) -> Vec<u64> {
    let mut headers = HeaderMap::new();
    headers.insert(NATS_MESSAGE_ID, "delivery-1");
    let published = unix_secs() * 1_000_000_000;
    let message = Message {
        message: async_nats::Message {
            subject: subject.into(),
            reply: Some(format!("$JS.ACK.stream.reader.1.1.1.{published}.0").into()),
            payload: "not a sealed frame".into(),
            headers: Some(headers),
            status: None,
            description: None,
            length: 0,
        },
        context: mover.fed_js.clone(),
    };
    let begun = Instant::now();
    let failures = async {
        let mut seen = Vec::new();
        // Attempts come on full seconds, so look between them.
        sleep(Duration::from_millis(500)).await;
        while seen.len() < count {
            if mover.health.lock().remove(&lane.health()).is_some() {
                seen.push(begun.elapsed().as_secs());
            }
            sleep(Duration::from_secs(1)).await;
        }
        seen
    };
    tokio::select! {
        () = mover.process(&lane, &message) => panic!("the message was given up"),
        seen = failures => seen,
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_for_the_hub_waits_at_most_thirty_seconds_and_others_up_to_five_minutes() {
    let directory = tempfile::tempdir().unwrap();
    let mover = mover(directory.path()).await;
    let tail = "peer.agent_x.handoff";

    let to_hub = Lane::Forward(BoxId::parse(B).unwrap());
    assert_eq!(
        attempts(&mover, to_hub, format!("fedout.{B}.{tail}"), 9).await,
        [0, 1, 3, 7, 15, 31, 61, 91, 121]
    );

    // A message from the hub for this computer, and one that isn't ready for the hub yet.
    let own_limit = [0, 1, 3, 7, 15, 31, 63, 127, 255, 511, 811, 1_111];
    let to_here = Lane::Receive("peer");
    assert_eq!(
        attempts(&mover, to_here, format!("ck.{A}.{tail}"), 12).await,
        own_limit
    );
    let account = mover.names.account();
    let unsealed = format!("ck.{account}.fedsend.{B}.{tail}");
    assert_eq!(attempts(&mover, Lane::Send, unsealed, 12).await, own_limit);
}

/// The hourly cleanup removes receipts by their age, so it has to notice that the clock was
/// set: otherwise a message that comes again would count as new.
#[tokio::test(start_paused = true)]
async fn the_cleanup_keeps_receipts_when_the_clock_was_set_forward() {
    let directory = tempfile::tempdir().unwrap();
    let mover = mover(directory.path()).await;
    let sender = BoxId::parse(B).unwrap();
    let peer = sender.clone();
    mover
        .journal
        .run(move |journal| journal.received(&peer, 71, 1))
        .await
        .unwrap();
    let month = 30 * 24 * 60 * 60;
    tokio::select! {
        () = mover.run_pruner() => {}
        () = async {
            sleep(Duration::from_secs(60)).await;
            CLOCK_SET_FORWARD.set(month);
            sleep(Duration::from_secs(60 * 60)).await;
        } => {}
    }
    // Afterwards it has the new clock's time, so it stays for its usual days from here on.
    let in_a_week = unix_secs() + 7 * 24 * 60 * 60;
    let seen = mover
        .journal
        .run(move |journal| {
            let before = journal.seen(&sender, 71, 1)?;
            journal.prune(in_a_week)?;
            Ok((before, journal.seen(&sender, 71, 1)?))
        })
        .await
        .unwrap();
    assert_eq!(seen, (true, true));
}

/// The lanes share one task, so one that waits for the disk mustn't hold up the others.
#[tokio::test]
async fn a_slow_journal_write_lets_the_other_lanes_go_on() {
    let directory = tempfile::tempdir().unwrap();
    let journal = Journal::new(Store::open(&directory.path().join("handoff.sqlite3"), 1).unwrap());
    let (other_lane_ran, disk) = std::sync::mpsc::channel();
    let (written, ()) = tokio::join!(
        journal.run(move |_| Ok(disk.recv_timeout(Duration::from_secs(10)).is_ok())),
        async { other_lane_ran.send(()).unwrap() },
    );
    assert!(written.unwrap());
}

type Secret = <X25519HkdfSha256 as hpke::Kem>::PrivateKey;

/// This computer's key, and the ones of the computer that sends.
struct Paired(Secret, PeerKeys);

#[async_trait]
impl Peers for Paired {
    async fn lookup(&self, _: &BoxId) -> Result<Peer, String> {
        Ok(Peer::Live(self.1))
    }
}

#[async_trait]
impl Opener for Paired {
    async fn open(&self, enc: &[u8], ciphertext: &[u8], info: &[u8]) -> Result<Vec<u8>, OpenError> {
        hpke_open(&self.0, enc, ciphertext, info)
            .map_err(|_| OpenError::Refused("open_failed".into()))
    }
}

/// A repeat is dropped, so the log is the only place where a person can find out about it.
#[tokio::test(start_paused = true)]
async fn dropped_repeats_leave_one_log_line_a_minute_with_the_sender_and_the_count() {
    let directory = tempfile::tempdir().unwrap();
    let (secret, public) = X25519HkdfSha256::derive_keypair(&[2; 32]);
    let seal = public.to_bytes().into();
    let signer = KeyPair::new_account();
    let sign = nkeys::from_public_key(&signer.public_key()).unwrap().1;
    let paired = Arc::new(Paired(secret, PeerKeys { seal, sign }));
    let mover = mover_with(directory.path(), paired.clone(), paired).await;
    let (sender, here) = (BoxId::parse(B).unwrap(), BoxId::parse(A).unwrap());
    let peer = sender.clone();
    mover
        .journal
        .run(move |journal| journal.received(&peer, 71, 1))
        .await
        .unwrap();

    let (tail, id) = ("peer.agent_x.handoff", "delivery-1");
    let mut headers = HeaderMap::new();
    headers.insert(NATS_MESSAGE_ID, id);
    let message = Message {
        message: async_nats::Message {
            subject: format!("ck.{A}.{tail}").into(),
            reply: None,
            payload: rig_seal(&sender, &here, &seal, &signer, tail, id, (71, 1)).into(),
            headers: Some(headers),
            status: None,
            description: None,
            length: 0,
        },
        context: mover.fed_js.clone(),
    };
    let source = Source::new(1, &message.subject, Some(id));
    let repeats = async |count: usize| {
        for _ in 0..count {
            // Nothing is delivered: these connections have ended.
            assert!(matches!(mover.receive(&message, &source).await, Ok(true)));
        }
    };
    let lines = || {
        LOGGED.with_borrow(|logged| {
            logged
                .iter()
                .filter(|line| line["event"] == "ckbus.federation.repeats_dropped")
                .map(|line| (line["sender"].clone(), line["count"].clone()))
                .collect::<Vec<_>>()
        })
    };
    let line = |count: u64| (json!(B), json!(count));
    tokio::select! {
        () = mover.health.repeats.run() => {}
        () = async {
            repeats(4).await;
            assert_eq!(lines(), [line(1)]);
            sleep(Duration::from_secs(130)).await;
            assert_eq!(lines(), [line(1), line(3)]);
            sleep(Duration::from_secs(600)).await;
            assert_eq!(lines(), [line(1), line(3)]);
            repeats(1).await;
            assert_eq!(lines(), [line(1), line(3), line(1)]);
        } => {}
    }
    assert_eq!(mover.health.metrics()["fed.inbound_duplicate"], 5);
}
