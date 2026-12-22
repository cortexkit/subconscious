use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

use base64::{engine::general_purpose::STANDARD, Engine};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;

use super::*;

const BUDGET: Duration = Duration::from_secs(8);
const NOW: u64 = 1_800_000_000_000;
const INDEX_PATH: &str = "/index.json";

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

    fn index_url(&self) -> String {
        format!("{}{INDEX_PATH}", self.base)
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

fn index_body(time: u64) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"schema": 1, "channel": "alpha", "generated_at_ms": time, "components": {}}),
    )
    .unwrap()
}

fn signature(key: &SigningKey, body: &[u8]) -> String {
    STANDARD.encode(key.sign(body).to_bytes())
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

#[test]
fn local_read_distinguishes_empty_from_damaged_store() {
    let root = ScratchDir::new("key-list-local-damaged");
    let http = Http::new(vec![response(200, &[], &overlap_list())]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(KeyListSource::local(&fetcher), Ok(None));
    fs::write(&fetcher.data_dir, b"not a directory").unwrap();
    assert_eq!(
        KeyListSource::local(&fetcher),
        Err(KeyListReadError::LocalStateDamaged)
    );
    fs::remove_file(&fetcher.data_dir).unwrap();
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
    assert_eq!(
        KeyListSource::refresh(&fetcher),
        (None, TrustKeysRefresh::Failed)
    );
    http.assert_paths(&[KEY_LIST_PATH]);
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
    http.assert_paths(&[KEY_LIST_PATH]);
}

#[test]
fn unknown_signer_refreshes_once_and_retries_verification() {
    let root = ScratchDir::new("key-list-unknown-advances");
    let body = index_body(NOW);
    let next = signature(&next_signer(), &body);
    let http = Http::new(vec![
        response(304, &[], b""),
        response(
            200,
            &[(KEY_ID_HEADER, "next"), (SIGNATURE_HEADER, &next)],
            &body,
        ),
        response(200, &[], &overlap_list()),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    let (index, warning) = fetcher
        .index(&http.index_url(), BUDGET, NOW, false)
        .unwrap();
    assert_eq!(index.bytes, body);
    assert_eq!(index.signature, next);
    assert!(!warning);
    assert_eq!(fetcher.current().unwrap().unwrap().seq(), 2);
    http.assert_paths(&[KEY_LIST_PATH, INDEX_PATH, KEY_LIST_PATH]);
}

#[test]
fn repeated_unknown_signer_is_rate_limited_but_each_index_read_refreshes_first() {
    let root = ScratchDir::new("key-list-unknown-refuses");
    let body = index_body(NOW);
    let sig = signature(&next_signer(), &body);
    let index = || {
        response(
            200,
            &[(KEY_ID_HEADER, "unknown"), (SIGNATURE_HEADER, &sig)],
            &body,
        )
    };
    let http = Http::new(vec![
        response(304, &[], b""),
        index(),
        response(304, &[], b""),
        response(304, &[], b""),
        index(),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    for _ in 0..2 {
        let error = fetcher
            .index(&http.index_url(), BUDGET, NOW, false)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Signing key not recognized. Check for updates."
        );
    }
    http.assert_paths(&[
        KEY_LIST_PATH,
        INDEX_PATH,
        KEY_LIST_PATH,
        KEY_LIST_PATH,
        INDEX_PATH,
    ]);
}

#[test]
fn overlap_prefers_next_in_both_header_orders_and_never_uses_old_on_failure() {
    let root = ScratchDir::new("key-list-overlap");
    let body = index_body(NOW);
    let old = signature(&old_signer(), &body);
    let next = signature(&next_signer(), &body);
    let ordered: [(&str, &str); 4] = [
        (KEY_ID_HEADER, "old"),
        (SIGNATURE_HEADER, &old),
        (NEXT_KEY_ID_HEADER, "next"),
        (NEXT_SIGNATURE_HEADER, &next),
    ];
    let mut reversed = ordered;
    reversed.reverse();
    let mut bad = ordered;
    bad[3].1 = &old;
    let mut duplicate_id = ordered;
    duplicate_id[2].1 = "old";
    let mut cases = vec![
        ordered.to_vec(),
        reversed.to_vec(),
        ordered[..3].to_vec(),
        bad.to_vec(),
        duplicate_id.to_vec(),
        ordered[1..].to_vec(),
    ];
    for (header, value) in ordered {
        let mut duplicate = ordered.to_vec();
        duplicate.push((header, value));
        cases.push(duplicate);
    }
    let replies = cases
        .iter()
        .flat_map(|headers| [response(304, &[], b""), response(200, headers, &body)])
        .collect();
    let http = Http::new(replies);
    let fetcher = fetcher(&root, &http, Some(overlap_list()));
    for case in 0..cases.len() {
        let result = fetcher.index(&http.index_url(), BUDGET, NOW, false);
        if case < 2 {
            assert_eq!(result.unwrap().0.signature, next);
        } else {
            assert!(
                matches!(result, Err(IndexRefusal::ListSignatureInvalid { .. })),
                "header case {case}: {result:?}"
            );
        }
    }
    assert_eq!(http.requests.lock().unwrap().len(), cases.len() * 2);
}

#[test]
fn uses_only_final_response_headers_and_preserves_index_freshness() {
    let root = ScratchDir::new("key-list-final-headers");
    let mut index = b"HTTP/1.1 103 Early Hints\r\nX-CortexKit-Signature-Ed25519: ignored\r\nX-CortexKit-Next-Signature-Key-Id: ignored\r\n\r\n".to_vec();
    let stale = NOW - super::super::release_index::INDEX_FRESHNESS.as_millis() as u64 - 1;
    let body = index_body(stale);
    let sign = signature(&old_signer(), &body);
    index.extend(response(
        200,
        &[(KEY_ID_HEADER, "old"), (SIGNATURE_HEADER, &sign)],
        &body,
    ));
    let http = Http::new(vec![response(304, &[], b""), index]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert!(
        matches!(fetcher.index(&http.index_url(), BUDGET, NOW, false), Err(IndexRefusal::Stale { generated_at_ms, .. }) if generated_at_ms == stale)
    );
    http.assert_paths(&[KEY_LIST_PATH, INDEX_PATH]);
}

#[test]
fn neither_request_follows_redirects() {
    let root = ScratchDir::new("key-list-no-redirects");
    let redirect = response(302, &[("Location", "/not-allowed")], b"");
    let http = Http::new(vec![redirect.clone(), response(304, &[], b""), redirect]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(fetcher.refresh(BUDGET, false), TrustKeysRefresh::Failed);
    assert!(matches!(
        fetcher.index(&http.index_url(), BUDGET, NOW, false),
        Err(IndexRefusal::Unreachable { .. })
    ));
    http.assert_paths(&[KEY_LIST_PATH, KEY_LIST_PATH, INDEX_PATH]);
}

#[test]
fn failed_refresh_allows_read_only_reporting_with_the_verified_copy() {
    let root = ScratchDir::new("key-list-report");
    let body = index_body(NOW);
    let sign = signature(&old_signer(), &body);
    let failed = response(503, &[], b"");
    let http = Http::new(vec![
        failed.clone(),
        failed,
        response(
            200,
            &[(KEY_ID_HEADER, "old"), (SIGNATURE_HEADER, &sign)],
            &body,
        ),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(
        fetcher
            .index(&http.index_url(), BUDGET, NOW, false)
            .unwrap_err(),
        IndexRefusal::KeyListRefreshFailed
    );
    let (index, warning) = fetcher.index(&http.index_url(), BUDGET, NOW, true).unwrap();
    assert!(warning);
    assert_eq!(index.bytes, body);
    http.assert_paths(&[KEY_LIST_PATH, KEY_LIST_PATH, INDEX_PATH]);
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
