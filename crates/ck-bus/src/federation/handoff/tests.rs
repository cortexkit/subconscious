use std::time::Duration;

use ed25519_dalek::{Signer as _, SigningKey};
use hpke::{
    aead::ChaCha20Poly1305, kdf::HkdfSha256, kem::X25519HkdfSha256, Deserializable as _, OpModeR,
};
use rand_core::{CryptoRng, RngCore};

use super::{
    new_epoch,
    production::start_when_possible,
    store::{unix_secs, ClockWatch, Source, Store},
    wire::{self, Envelope, Frame, Refusal, SizeLimit, Stamp},
    Address, BoxId, Health,
};
use crate::credentials::{roots::RootCredential, Credentials};

pub(crate) const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(crate) const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn handoff_purge_journal_preserves_gaps_and_saves_each_sources_cut() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("handoff.sqlite3");
    let (old, new) = ("old-source", "new-source");
    {
        let mut store = Store::open(&path, 7).unwrap();
        store.initialize_inbox_prefix(15).unwrap();
        assert_eq!(
            store
                .confirm_purge_receipt(16, old, Some(101), |name| name == old)
                .unwrap(),
            [(old.to_owned(), 101)]
        );
        assert!(store
            .confirm_purge_receipt(18, old, Some(103), |name| name == old)
            .unwrap()
            .is_empty());
    }
    let mut store = Store::open(&path, 7).unwrap();
    store.initialize_inbox_prefix(999).unwrap();
    assert_eq!(store.purge_cut(old).unwrap(), 101);
    assert_eq!(store.purge_cut(new).unwrap(), 0);
    assert!(store
        .confirm_purge_receipt(19, new, Some(2), |name| name == new)
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .confirm_purge_receipt(17, old, None, |name| name == new)
            .unwrap(),
        [(new.to_owned(), 2)]
    );
    assert_eq!(store.purge_cut(old).unwrap(), 101);
    // Returning to the earlier hub finds its own cut, not the new source's.
    assert!(store
        .confirm_purge_receipt(20, old, Some(101), |name| name == old)
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .confirm_purge_receipt(21, old, Some(105), |name| name == old)
            .unwrap(),
        [(old.to_owned(), 105)]
    );
    assert_eq!(store.purge_cut(new).unwrap(), 2);
}

#[test]
fn handoff_purge_journal_passes_a_gap_once_the_inbox_dropped_the_frame() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("handoff.sqlite3");
    let source = "hub-source";
    let active = |name: &str| name == source;
    let mut store = Store::open(&path, 7).unwrap();
    store.initialize_inbox_prefix(15).unwrap();
    for (local, cut) in [(16, 101), (18, 103), (20, 105)] {
        store
            .confirm_purge_receipt(local, source, Some(cut), active)
            .unwrap();
    }
    let open = || -> (u64, Vec<u64>) {
        let db = rusqlite::Connection::open(&path).unwrap();
        let prefix = db
            .query_row("SELECT finished FROM inbox_prefix", [], |row| row.get(0))
            .map(u64::from_be_bytes)
            .unwrap();
        let mut statement = db
            .prepare("SELECT sequence FROM inbox_acked ORDER BY sequence")
            .unwrap();
        let acked = statement
            .query_map([], |row| row.get(0).map(u64::from_be_bytes))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (prefix, acked)
    };

    // The inbox still holds 17, so its acknowledgement can still come.
    assert!(store.pass_expired_gaps(17, active).unwrap().is_empty());
    assert_eq!(open(), (16, vec![18, 20]));
    // 17 is gone. 19 is still there.
    assert_eq!(
        store.pass_expired_gaps(18, active).unwrap(),
        [(source.to_owned(), 103)]
    );
    assert_eq!(open(), (18, vec![20]));
    // An empty inbox names the sequence it gives next. Everything before it is passed.
    assert_eq!(
        store.pass_expired_gaps(23, active).unwrap(),
        [(source.to_owned(), 105)]
    );
    assert_eq!(open(), (22, vec![]));
    assert_eq!(store.purge_cut(source).unwrap(), 105);
    assert!(store.pass_expired_gaps(18, active).unwrap().is_empty());
    assert_eq!(
        store
            .confirm_purge_receipt(23, source, Some(108), active)
            .unwrap(),
        [(source.to_owned(), 108)]
    );
}

#[test]
fn handoff_journal_keeps_retry_bytes_and_late_receipts_across_restart_and_counts_anew() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("handoff.sqlite3");
    let a = BoxId::parse(A).unwrap();
    let b = BoxId::parse(B).unwrap();
    let source = Source::new(42, "original", Some("id"));
    let other_subject = Source::new(42, "other", Some("id"));
    let other_id = Source::new(42, "original", Some("different id"));
    let epoch = 7;
    {
        let mut store = Store::open(&path, epoch).unwrap();
        assert_eq!(store.epoch(), epoch);
        assert_eq!(store.next(&a).unwrap(), 1);
        store.save_seal(&source, &a, 1, b"sealed-one").unwrap();
        assert_eq!(store.next(&b).unwrap(), 1);
        assert_eq!(store.received(&a, 71, 3).unwrap(), Some(1));
        assert!(store
            .quarantine(&source, "original", Some(&a), "open_failed", b"tampered")
            .unwrap());
    }
    // The same start of the module opens the file more than once.
    assert_eq!(Store::open(&path, epoch).unwrap().next(&a).unwrap(), 2);

    let mut store = Store::open(&path, 8).unwrap();
    assert_eq!(store.epoch(), 8);
    assert_eq!(store.next(&a).unwrap(), 1);
    // Its outbox can still hold messages from before.
    assert_eq!(store.recipients().unwrap(), std::slice::from_ref(&a));
    assert_eq!(store.next(&b).unwrap(), 1);
    assert_eq!(
        store.sealed(&source).unwrap().as_deref(),
        Some(b"sealed-one".as_slice())
    );
    for unrelated in [&other_subject, &other_id] {
        assert!(store.sealed(unrelated).unwrap().is_none());
        assert!(!store.quarantined(unrelated).unwrap());
    }
    store.forget_seal(&source).unwrap();
    assert!(store.sealed(&source).unwrap().is_none());
    assert_eq!(store.next(&a).unwrap(), 1);
    assert!(store.seen(&a, 71, 3).unwrap());
    assert!(!store.seen(&a, 71, 2).unwrap());
    assert!(!store.seen(&a, 72, 3).unwrap());
    assert_eq!(store.received(&a, 71, 2).unwrap(), None);
    assert!(store.seen(&a, 71, 2).unwrap());
    assert_eq!(store.received(&a, 71, 5).unwrap(), Some(4));
    assert!(store.quarantined(&source).unwrap());
    assert!(!store
        .quarantine(&source, "original", Some(&a), "open_failed", b"tampered")
        .unwrap());
    let now = unix_secs();
    store.prune(now + 7 * 86_400).unwrap();
    assert!(store.seen(&a, 71, 3).unwrap());
    store.prune(now + 9 * 86_400).unwrap();
    assert!(!store.seen(&a, 71, 3).unwrap());
    assert_eq!(store.received(&a, 71, 6).unwrap(), None);
}

/// The home folder is put back from a backup, or a second computer goes on with a copy of it.
/// Neither may give a number out that the original gave out after the copy was made.
#[test]
fn handoff_a_restored_or_copied_journal_gives_out_no_number_twice() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("handoff.sqlite3");
    let copy = directory.path().join("copy.sqlite3");
    let sender = BoxId::parse(A).unwrap();
    let receiver = BoxId::parse(B).unwrap();
    let mut source = 0;
    let mut send = |store: &mut Store| {
        source += 1;
        let number = (store.epoch(), store.next(&receiver).unwrap());
        store
            .save_seal(
                &Source::new(source, "subject", None),
                &receiver,
                number.1,
                b"",
            )
            .unwrap();
        number
    };
    let mut sent = Vec::new();
    {
        let mut original = Store::open(&path, new_epoch()).unwrap();
        sent.push(send(&mut original));
    }
    std::fs::copy(&path, &copy).unwrap();
    for file in [&path, &copy, &copy] {
        let mut store = Store::open(file, new_epoch()).unwrap();
        sent.push(send(&mut store));
        sent.push(send(&mut store));
    }
    let mut inbox = Store::open(&directory.path().join("receiver.sqlite3"), 1).unwrap();
    for (epoch, sequence) in sent {
        assert!(!inbox.seen(&sender, epoch, sequence).unwrap());
        // A new start is no gap.
        assert_eq!(inbox.received(&sender, epoch, sequence).unwrap(), None);
        assert!(inbox.seen(&sender, epoch, sequence).unwrap());
    }
}

/// A message that was sealed before a restart of its sender can come after the first one of
/// the new epoch.
#[test]
fn handoff_journal_takes_several_epochs_of_a_sender_and_forgets_the_old_ones() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("handoff.sqlite3");
    let mut store = Store::open(&path, 1).unwrap();
    let a = BoxId::parse(A).unwrap();
    let b = BoxId::parse(B).unwrap();
    let mut take = |sender, epoch, sequence| {
        assert!(!store.seen(sender, epoch, sequence).unwrap());
        assert_eq!(store.received(sender, epoch, sequence).unwrap(), None);
        assert!(store.seen(sender, epoch, sequence).unwrap());
    };
    take(&a, 71, 1);
    take(&a, 72, 1);
    take(&a, 71, 2);
    take(&a, 72, 2);
    take(&b, 71, 1);

    let marks = || {
        let db = rusqlite::Connection::open(&path).unwrap();
        let mut statement = db
            .prepare("SELECT peer, epoch FROM receive_watermarks ORDER BY peer, epoch")
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, u64::from_be_bytes(row.get(1)?)))
            })
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    };
    let now = unix_secs();
    store.prune(now).unwrap();
    assert_eq!(marks().len(), 3);
    // Nine days later only the newest epoch of A was in use. B has sent nothing, so its
    // place in the count stays.
    let nine_days = 9 * 86_400;
    store.clock_set_forward(-nine_days, now).unwrap();
    store.received(&a, 73, 1).unwrap();
    store.prune(now).unwrap();
    assert_eq!(marks(), [(A.to_owned(), 73), (B.to_owned(), 71)]);
    assert_eq!(store.received(&b, 71, 2).unwrap(), None);
}

/// A receipt is kept for eight days. A clock that is set forward by years doesn't make it
/// eight days old, so a message that comes again is still known.
#[test]
fn handoff_receipts_survive_a_clock_set_forward() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = Store::open(&directory.path().join("handoff.sqlite3"), 7).unwrap();
    let a = BoxId::parse(A).unwrap();
    store.received(&a, 71, 1).unwrap();
    let before = unix_secs();
    let mut clock = ClockWatch::new(before, Duration::from_secs(500));
    let hour = |n: u64| Duration::from_secs(500 + n * 3_600);
    // An hour in which a time server moved the clock by a few seconds.
    assert_eq!(clock.set_forward(before + 3_605, hour(1)), None);
    // Then somebody sets it back and forth.
    assert_eq!(clock.set_forward(before - 7_200, hour(2)), None);
    let years = 5 * 365 * 86_400;
    let now = before - 7_200 + 3_600 + years;
    assert_eq!(clock.set_forward(now, hour(3)), Some(years));

    store.clock_set_forward(years, now).unwrap();
    store.prune(now).unwrap();
    assert!(store.seen(&a, 71, 1).unwrap());
    store.prune(now + 7 * 86_400).unwrap();
    assert!(store.seen(&a, 71, 1).unwrap());
    store.prune(now + 9 * 86_400).unwrap();
    assert!(!store.seen(&a, 71, 1).unwrap());
}

#[test]
fn handoff_refusals_and_size_boundary() {
    let a = BoxId::parse(A).unwrap();
    let box_b = super::AccountNames::derive(&format!("box_{B}")).unwrap();
    for (tail, refusal, code) in [
        ("sync.item", Refusal::Family, "family_not_supported"),
        ("wake.agent.fire", Refusal::Subject, "invalid_subject"),
        ("peer.agent.*.handoff", Refusal::Subject, "invalid_subject"),
    ] {
        assert_eq!(Address::parse(tail, &box_b, &a).err(), Some(refusal));
        assert_eq!(refusal.code(), code);
    }
    assert!(Address::parse("room.room_id.post", &box_b, &a).is_ok());
    assert!(Address::parse("peer.custody", &box_b, &a).is_ok());
    assert_eq!(
        wire::check_fields("peer.custody", ""),
        Err(Refusal::MessageId)
    );
    assert_eq!(
        wire::check_fields("peer.custody", &"a".repeat(257)),
        Err(Refusal::MessageId)
    );
    assert_eq!(
        wire::check_fields(&"a".repeat(513), "id"),
        Err(Refusal::DestinationTooLong)
    );
    assert_eq!(Refusal::Unpaired.code(), "unknown_or_removed_computer");
    assert_eq!(Refusal::NoKey.code(), "peer_key_missing_or_invalid");

    // Wire overhead: 65 bytes for the outer version, sender ID and encapsulation;
    // 16 for the AEAD tag; 107 for fixed transcript fields; 64 for the signature.
    const OVERHEAD: usize = 65 + 16 + 107 + 64;
    let destination = "peer.custody";
    for (id, extra, hop) in [
        ("ab".to_owned(), 53, SizeLimit::Vault),
        ("a".repeat(256), 27 + 256, SizeLimit::Nats),
    ] {
        let biggest = wire::MAX_FRAME - OVERHEAD - destination.len() - id.len() - extra;
        assert_eq!(
            wire::check_size(destination, &id, &vec![0; biggest]),
            Ok(())
        );
        let expected = Refusal::TooLarge(hop);
        assert_eq!(
            wire::check_size(destination, &id, &vec![0; biggest + 1]),
            Err(expected)
        );
        assert_eq!(expected.code(), "sealed_frame_too_large");
    }
    let over = Refusal::TooLarge(SizeLimit::Envelope);
    assert_eq!(
        wire::check_size(destination, "id", &vec![0; wire::MAX_FRAME]),
        Err(over)
    );
    assert_eq!(over.detail(), Some("envelope"));
}

struct FixedEphemeralInput;
impl RngCore for FixedEphemeralInput {
    fn next_u32(&mut self) -> u32 {
        panic!("HPKE should fill the ephemeral IKM directly")
    }
    fn next_u64(&mut self) -> u64 {
        panic!("HPKE should fill the ephemeral IKM directly")
    }
    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        assert_eq!(bytes.len(), 32);
        bytes.fill(3);
    }
}
impl CryptoRng for FixedEphemeralInput {}

type Kem = hpke::kem::X25519HkdfSha256;

/// The hand-off's start loop with no hub route: each attempt only asks the vault for the
/// federation key, and it ends once the vault gives it.
pub(crate) async fn start_once_the_key_is_allowed(credentials: &Credentials) {
    let key = RootCredential::FederationAccount.credential_id().unwrap();
    let (_route, mut routes) = tokio::sync::watch::channel(None);
    let started = start_when_possible(
        &mut routes,
        &credentials.federation_key_allowed,
        &Health::default(),
        |_| async {
            credentials.vault.public_key(&key).await?;
            Ok(())
        },
    )
    .await;
    assert_eq!(started, Some(()));
}

pub(crate) fn hpke_open(
    secret: &<Kem as hpke::Kem>::PrivateKey,
    enc: &[u8],
    ciphertext: &[u8],
    info: &[u8],
) -> Result<Vec<u8>, hpke::HpkeError> {
    let enc = <Kem as hpke::Kem>::EncappedKey::from_bytes(enc)?;
    let mut context = hpke::setup_receiver::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
        &OpModeR::Base,
        secret,
        &enc,
        info,
    )?;
    context.open(ciphertext, &[])
}

pub(crate) fn rig_seal(
    a: &BoxId,
    b: &BoxId,
    key: &[u8; 32],
    signer: &nkeys::KeyPair,
    tail: &str,
    id: &str,
    number: (u64, u64),
) -> Vec<u8> {
    let stamp = Stamp {
        epoch: number.0,
        sequence: number.1,
    };
    let transcript = wire::transcript(a, b, tail, id, stamp, b"rig payload");
    let signature = signer.sign(&transcript).unwrap().try_into().unwrap();
    wire::seal(a, b, key, transcript, &signature).unwrap()
}

pub(crate) fn rig_stamp(
    a: &BoxId,
    b: &BoxId,
    secret: &<Kem as hpke::Kem>::PrivateKey,
    bytes: &[u8],
    tail: &str,
    id: &str,
) -> (u64, u64) {
    let envelope = Envelope::parse(bytes).unwrap();
    let plaintext = hpke_open(
        secret,
        envelope.enc,
        envelope.ciphertext,
        wire::info(a, b).as_bytes(),
    )
    .unwrap();
    let stamp = Frame::check(&plaintext, a, b, tail, id).unwrap().stamp;
    (stamp.epoch, stamp.sequence)
}

#[test]
fn handoff_fixed_v1_wire_vector() {
    use hpke::{Kem as _, Serializable as _};

    let a = BoxId::parse(A).unwrap();
    let b = BoxId::parse(B).unwrap();
    let signer = SigningKey::from_bytes(&[1; 32]);
    let (secret, public) = Kem::derive_keypair(&[2; 32]);
    let destination = "peer.agent_x.handoff";
    let delivery_id = "delivery-42";
    let body = b"\x00handoff\xff";
    let stamp = Stamp {
        epoch: 0x0102_0304_0506_0708,
        sequence: 42,
    };
    let mut plaintext = wire::transcript(&a, &b, destination, delivery_id, stamp, body);
    plaintext.extend_from_slice(&signer.sign(&plaintext).to_bytes());
    let blob = wire::seal_with_rng(
        &a,
        &b,
        &public.to_bytes().into(),
        &plaintext,
        &mut FixedEphemeralInput,
    )
    .unwrap();
    assert_eq!(
        data_encoding::HEXLOWER.encode(&blob),
        include_str!("vector.hex").trim()
    );
    let envelope = Envelope::parse(&blob).unwrap();
    assert_eq!(envelope.sender, a);
    let info = wire::info(&a, &b);
    assert_eq!(info, format!("ck-bus-seal/v1/ckbus/{A}|{B}"));
    let opened = hpke_open(&secret, envelope.enc, envelope.ciphertext, info.as_bytes()).unwrap();
    let frame = Frame::check(&opened, &a, &b, destination, delivery_id).unwrap();
    frame.verify(&signer.verifying_key().to_bytes()).unwrap();
    assert_eq!(frame.stamp, stamp);
    assert_eq!(frame.body, body);
    assert_eq!(
        Frame::check(&opened, &b, &a, destination, delivery_id).unwrap_err(),
        Refusal::Sender
    );
    assert_eq!(
        Frame::check(&opened, &a, &a, destination, delivery_id).unwrap_err(),
        Refusal::Recipient
    );
    assert_eq!(
        Frame::check(&opened, &a, &b, "peer.custody", delivery_id).unwrap_err(),
        Refusal::Destination
    );
    assert_eq!(
        Frame::check(&opened, &a, &b, destination, "wrong-id").unwrap_err(),
        Refusal::MessageIdMismatch
    );
    assert!(hpke_open(
        &secret,
        envelope.enc,
        envelope.ciphertext,
        wire::info(&b, &b).as_bytes()
    )
    .is_err());
}

#[test]
fn handoff_rejects_invalid_epoch_sequence_version_truncation_and_signature() {
    let a = BoxId::parse(A).unwrap();
    let b = BoxId::parse(B).unwrap();
    let sign = SigningKey::from_bytes(&[1; 32]);
    let other = SigningKey::from_bytes(&[2; 32]);
    let signed = |epoch, sequence| {
        let mut data = wire::transcript(
            &a,
            &b,
            "peer.custody",
            "id",
            Stamp { epoch, sequence },
            b"body",
        );
        data.extend_from_slice(&sign.sign(&data).to_bytes());
        data
    };
    let check = |data: &[u8]| Frame::check(data, &a, &b, "peer.custody", "id").unwrap_err();
    assert_eq!(check(&signed(0, 1)), Refusal::Epoch);
    assert_eq!(check(&signed(1, 0)), Refusal::Sequence);
    let mut valid = signed(1, 1);
    assert_eq!(check(&valid[..63]), Refusal::Envelope);
    let frame = Frame::check(&valid, &a, &b, "peer.custody", "id").unwrap();
    assert_eq!(
        frame.verify(&other.verifying_key().to_bytes()),
        Err(Refusal::Signature)
    );
    valid[b"ck-bus-handoff/v1\0".len()] = 2;
    assert_eq!(check(&valid), Refusal::Envelope);
}
