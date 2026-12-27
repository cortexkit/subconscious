use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use cortexkit_test_support::ScratchDir;
use cortexkit_trust::Purpose;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;

use super::*;

#[cfg(all(feature = "key-list", feature = "test-support"))]
mod index;

const BUDGET: Duration = Duration::from_secs(30);
const ROOT_ID: &str = "fleet-test-root-1";

struct Http {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Http {
    fn new(replies: Vec<Vec<u8>>) -> Self {
        Self::script(
            replies
                .into_iter()
                .map(|reply| Box::new(move || reply) as Reply)
                .collect(),
        )
    }

    fn script(mut replies: VecDeque<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = requests.clone();
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("HTTP fixture: {error}"),
                };
                // On Windows and macOS an accepted socket inherits the listener's
                // nonblocking mode, which would fail reads that arrive early.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(BUDGET)).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                loop {
                    let start = request.len();
                    let read = reader.read_line(&mut request).unwrap();
                    if read == 0 || request[start..].trim_end().is_empty() {
                        break;
                    }
                }
                recorded.lock().unwrap().push(request);
                let reply = replies.pop_front().map_or_else(
                    || response(500, &[], b"unexpected request"),
                    |reply| reply(),
                );
                stream.write_all(&reply).unwrap();
            }
        });
        Self {
            base,
            requests,
            stop,
            thread: Some(worker),
        }
    }

    fn assert_paths(&self, paths: &[&str]) {
        let requests = self.requests.lock().unwrap();
        let actual: Vec<_> = requests
            .iter()
            .map(|request| {
                let mut first = request.lines().next().unwrap().split_ascii_whitespace();
                assert_eq!(first.next(), Some("GET"));
                first.next().unwrap()
            })
            .collect();
        assert_eq!(actual, paths);
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take().unwrap().join().unwrap();
    }
}

type Reply = Box<dyn FnOnce() -> Vec<u8> + Send>;

fn response(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    )
    .into_bytes();
    for (name, value) in headers {
        write!(&mut response, "{name}: {value}\r\n").unwrap();
    }
    response.extend(b"\r\n");
    response.extend(body);
    response
}

fn root_signer() -> SigningKey {
    SigningKey::from_bytes(&[0x76; 32])
}
fn old_signer() -> SigningKey {
    SigningKey::from_bytes(&[0xf1; 32])
}
fn next_signer() -> SigningKey {
    SigningKey::from_bytes(&[0xf2; 32])
}

fn list(seq: u64, keys: &[(&str, &SigningKey, &str)]) -> Vec<u8> {
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let keys: Vec<_> = keys
        .iter()
        .map(|(id, key, state)| {
            json!({
                "purpose": "release-index", "key_id": id,
                "public_key": hex(key.verifying_key().as_bytes()), "state": state,
            })
        })
        .collect();
    let document = json!({"format": "cortexkit-keys/v1", "seq": seq, "issued_at": "2026-01-01T00:00:00Z", "keys": keys}).to_string();
    let signature = root_signer().sign(
        &[
            b"cortexkit-keys/v1\0".as_slice(),
            &Sha256::digest(document.as_bytes()),
        ]
        .concat(),
    );
    serde_json::to_vec(
        &json!({"document": document, "key_id": ROOT_ID, "signature": hex(&signature.to_bytes())}),
    )
    .unwrap()
}

fn old_list(seq: u64) -> Vec<u8> {
    list(seq, &[("old", &old_signer(), "active")])
}

fn overlap_list() -> Vec<u8> {
    list(
        2,
        &[
            ("old", &old_signer(), "active"),
            ("next", &next_signer(), "active"),
        ],
    )
}

fn fetcher(root: &ScratchDir, http: &Http, bundle: Option<Vec<u8>>) -> Fetcher {
    Fetcher::new(
        root.join("cortexkit"),
        TrustRoot {
            key_id: ROOT_ID.into(),
            public_key: root_signer().verifying_key(),
        },
        bundle,
        &http.base,
    )
}

#[test]
fn bundle_bootstraps_the_store_with_exact_public_fixture_bytes() {
    let root = ScratchDir::new("key-list-bundle");
    let fetcher = Fetcher::new(
        root.join("cortexkit"),
        test_root(),
        Some(test_bundle().to_vec()),
        "http://127.0.0.1:1",
    );
    let state = fetcher.open(true).unwrap();
    let list = state.current().unwrap().unwrap();
    assert_eq!(list.seq(), 1);
    assert!(list
        .for_new(&Purpose::ReleaseIndex, "release-index-1")
        .is_ok());
    assert_eq!(
        fs::read(root.join(format!("cortexkit/trust/{ROOT_ID}/keys.json"))).unwrap(),
        test_bundle()
    );
    assert_eq!(
        KeyListSource::local(&fetcher).unwrap().unwrap().as_bytes(),
        test_bundle()
    );
}

/// Asks again without waiting for the shortest time between two requests.
fn fresh_request(fetcher: &Fetcher) -> (Option<String>, TrustKeysRefresh) {
    fetcher.coordinator.lock().unwrap().last_limited = None;
    KeyListSource::refresh(fetcher)
}

/// The list that comes with this version, under the root that every released
/// program has built in.
#[test]
fn the_released_list_is_signed_by_cortexkits_root_and_names_the_keys_in_use() {
    let list = verify(fleet_bundle(), &fleet_root()).unwrap();
    assert_eq!(list.seq(), 1);
    let releases = list
        .for_new(&Purpose::ReleaseIndex, "release-index-1")
        .unwrap();
    assert_eq!(
        releases.as_bytes(),
        &cortexkit_release_index::RELEASE_INDEX_PUBKEY
    );
    assert!(verify(fleet_bundle(), &test_root()).is_err());
}

fn install_harnesses(fetcher: &Fetcher, version: &str) {
    let platform = crate::setup::model::PlatformObservation::current().to_string();
    let program = crate::setup::components::desired_binary_path(
        &fetcher.data_dir.join("bin"),
        "ck-thalamus-harness",
    );
    let manifest = fetcher.data_dir.join("installer-manifest.json");
    let document = json!({
        "schema_version": 1, "platform": platform, "mutations": [
            {"kind": "managed-binary", "path": program, "version": version},
        ],
    });
    fs::create_dir_all(&fetcher.data_dir).unwrap();
    fs::write(manifest, document.to_string()).unwrap();
}

/// Third-Party Harnesses 0.1.0 accepts no harness version any more once the
/// list's folder is there.
#[test]
fn a_first_list_waits_until_third_party_harnesses_can_read_it() {
    let root = ScratchDir::new("key-list-old-harnesses");
    let http = Http::new(vec![
        response(304, &[], b""),
        response(200, &[], &overlap_list()),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    let folder = fetcher.data_dir.join("trust");
    install_harnesses(&fetcher, "0.1.0");
    fetcher.bootstrap().unwrap();
    assert_eq!(KeyListSource::local(&fetcher), Ok(None));
    assert_eq!(fresh_request(&fetcher), (None, TrustKeysRefresh::Failed));
    assert!(!folder.exists());
    http.assert_paths(&[]);

    fs::write(fetcher.data_dir.join("installer-manifest.json"), b"{").unwrap();
    fetcher.bootstrap().unwrap();
    assert!(!folder.exists(), "nobody can tell the version");

    install_harnesses(&fetcher, "0.1.1");
    let (envelope, status) = fresh_request(&fetcher);
    assert_eq!(status, TrustKeysRefresh::Unchanged);
    assert_eq!(envelope.unwrap().as_bytes(), old_list(1));

    // Going back to 0.1.0 doesn't take a withdrawn key's list away.
    install_harnesses(&fetcher, "0.1.0");
    assert_eq!(fresh_request(&fetcher).1, TrustKeysRefresh::Advanced);
    http.assert_paths(&[KEY_LIST_PATH; 2]);
}

#[test]
fn local_read_distinguishes_empty_from_damaged_store() {
    let root = ScratchDir::new("key-list-local-damaged");
    let http = Http::new(vec![
        response(200, &[], &overlap_list()),
        response(200, &[], &old_list(1)),
        response(200, &[], &overlap_list()),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(KeyListSource::local(&fetcher), Ok(None));
    // Windows says of a file in a folder's place only that nothing is there.
    #[cfg(unix)]
    {
        fs::write(&fetcher.data_dir, b"not a directory").unwrap();
        assert_eq!(
            KeyListSource::local(&fetcher),
            Err(KeyListReadError::LocalStateDamaged)
        );
        fs::remove_file(&fetcher.data_dir).unwrap();
    }
    fs::create_dir(&fetcher.data_dir).unwrap();
    assert_eq!(KeyListSource::local(&fetcher), Ok(None));

    let (envelope, status) = KeyListSource::refresh(&fetcher);
    assert_eq!(status, TrustKeysRefresh::Advanced);
    assert_eq!(envelope.unwrap().as_bytes(), overlap_list());
    fs::write(
        fetcher
            .data_dir
            .join("trust")
            .join(ROOT_ID)
            .join("keys.json"),
        b"corrupt",
    )
    .unwrap();
    assert_eq!(
        KeyListSource::local(&fetcher),
        Err(KeyListReadError::LocalStateDamaged)
    );
    // The list from before still counts for what follows it: an older one is refused.
    assert_eq!(fresh_request(&fetcher), (None, TrustKeysRefresh::Failed));
    let (envelope, status) = fresh_request(&fetcher);
    assert_eq!(status, TrustKeysRefresh::Advanced);
    assert_eq!(envelope.unwrap().as_bytes(), overlap_list());
    http.assert_paths(&[KEY_LIST_PATH; 3]);
}

#[test]
fn local_read_reports_busy_when_the_store_lock_is_held() {
    let root = ScratchDir::new("key-list-local-busy");
    let http = Http::new(vec![response(200, &[], &overlap_list())]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(
        KeyListSource::refresh(&fetcher).1,
        TrustKeysRefresh::Advanced
    );
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fetcher.data_dir.join("trust").join(ROOT_ID).join("lock"))
        .unwrap();
    held.try_lock().unwrap();
    assert_eq!(KeyListSource::local(&fetcher), Err(KeyListReadError::Busy));
    assert_eq!(
        KeyListSource::refresh(&fetcher),
        (None, TrustKeysRefresh::Failed)
    );
    drop(held);
    assert_eq!(
        KeyListSource::local(&fetcher).unwrap().unwrap().as_bytes(),
        overlap_list()
    );
    http.assert_paths(&[KEY_LIST_PATH]);
}

#[test]
fn advances_then_keeps_verified_bytes_on_304_and_older_or_conflicting_lists() {
    let root = ScratchDir::new("key-list-transitions");
    let second = overlap_list();
    let conflict = list(
        2,
        &[
            ("old", &old_signer(), "retired"),
            ("next", &next_signer(), "active"),
        ],
    );
    let http = Http::new(vec![
        response(200, &[], &second),
        response(304, &[], b""),
        response(200, &[], &old_list(1)),
        response(200, &[], &conflict),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    for outcome in [
        TrustKeysRefresh::Advanced,
        TrustKeysRefresh::Unchanged,
        TrustKeysRefresh::Failed,
        TrustKeysRefresh::Failed,
    ] {
        assert_eq!(fetcher.refresh(BUDGET, false), outcome);
        assert_eq!(fetcher.current().unwrap().unwrap().envelope_bytes(), second);
    }
    http.assert_paths(&[KEY_LIST_PATH; 4]);
    let requests = http.requests.lock().unwrap();
    let quoted = |bytes: &[u8]| format!("if-none-match: \"{:x}\"", Sha256::digest(bytes));
    assert!(requests[0]
        .to_ascii_lowercase()
        .contains(&quoted(&old_list(1))));
    assert!(requests[1..]
        .iter()
        .all(|request| request.to_ascii_lowercase().contains(&quoted(&second))));
}

#[test]
fn refuses_304_without_a_local_copy() {
    let root = ScratchDir::new("key-list-empty");
    let http = Http::new(vec![response(304, &[], b"")]);
    let fetcher = fetcher(&root, &http, None);
    assert_eq!(fetcher.refresh(BUDGET, false), TrustKeysRefresh::Failed);
    assert!(fetcher.current().unwrap().is_none());
    http.assert_paths(&[KEY_LIST_PATH]);
    assert!(!http.requests.lock().unwrap()[0]
        .to_ascii_lowercase()
        .contains("if-none-match"));
}

/// `ck` and the daemon can refresh at the same time. A 304 answers only for the
/// list whose tag was sent, not for one that the other program stored meanwhile.
#[test]
fn refuses_304_after_another_program_stored_a_newer_list() {
    let root = ScratchDir::new("key-list-raced-304");
    let other = Http::new(vec![response(200, &[], &overlap_list())]);
    let raced = fetcher(&root, &other, Some(old_list(1)));
    let http = Http::script(VecDeque::from([Box::new(move || {
        assert_eq!(raced.refresh(BUDGET, false), TrustKeysRefresh::Advanced);
        response(304, &[], b"")
    }) as Reply]));
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(fetcher.refresh(BUDGET, false), TrustKeysRefresh::Failed);
    assert_eq!(
        fetcher.current().unwrap().unwrap().envelope_bytes(),
        overlap_list()
    );
}

#[test]
fn rejects_damage_even_when_the_304_request_had_a_valid_tag() {
    let root = ScratchDir::new("key-list-damaged");
    let path = root.join(format!("cortexkit/trust/{ROOT_ID}/keys.json"));
    let http = Http::script(VecDeque::from([Box::new(move || {
        fs::write(&path, "damaged").unwrap();
        response(304, &[], b"")
    }) as Reply]));
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(fetcher.refresh(BUDGET, false), TrustKeysRefresh::Failed);
    assert!(
        fetcher.open(true).is_err(),
        "must not fall back to the bundle"
    );
    assert_eq!(fetcher.refresh(BUDGET, false), TrustKeysRefresh::Failed);
    // The second time, the damaged list is asked for anew, and that fails too.
    http.assert_paths(&[KEY_LIST_PATH, KEY_LIST_PATH]);
}

#[test]
fn concurrent_refreshes_share_one_advance_and_immediate_repeats_are_throttled() {
    let root = ScratchDir::new("key-list-concurrent");
    let (reached, fetching) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let http = Http::script(VecDeque::from([Box::new(move || {
        reached.send(()).unwrap();
        released.recv_timeout(BUDGET).unwrap();
        response(200, &[], &overlap_list())
    }) as Reply]));
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    thread::scope(|scope| {
        let first = scope.spawn(|| fetcher.refresh(BUDGET, true));
        fetching.recv_timeout(BUDGET).unwrap();
        let second = scope.spawn(|| fetcher.refresh(BUDGET, true));
        let started = Instant::now();
        loop {
            let shared = {
                let guard = fetcher.coordinator.lock().unwrap();
                Arc::strong_count(guard.in_flight.as_ref().unwrap()) >= 3
            };
            if shared {
                break;
            }
            assert!(
                started.elapsed() < BUDGET,
                "second caller did not join the flight"
            );
            thread::sleep(Duration::from_millis(2));
        }
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), TrustKeysRefresh::Advanced);
        assert_eq!(second.join().unwrap(), TrustKeysRefresh::Advanced);
    });
    assert_eq!(fetcher.refresh(BUDGET, true), TrustKeysRefresh::Unchanged);
    http.assert_paths(&[KEY_LIST_PATH]);
}
