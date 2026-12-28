use base64::{engine::general_purpose::STANDARD, Engine as _};

use super::*;
use crate::setup::release_index::{
    download_index, IndexRefusal, SignedIndex, INDEX_FRESHNESS, NEXT_SIGNATURE_HEADER,
    SIGNATURE_HEADER,
};

const NOW: u64 = 1_800_000_000_000;
const INDEX_PATH: &str = "/index.json";

impl Http {
    fn index_url(&self) -> String {
        format!("{}{INDEX_PATH}", self.base)
    }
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

fn read(fetcher: &Fetcher, http: &Http) -> Result<SignedIndex, IndexRefusal> {
    let url = http.index_url();
    let (bytes, signatures) = download_index(&url, BUDGET, false)?;
    super::super::index::verify_with_fetcher(Some(fetcher), bytes, signatures, &url, NOW, BUDGET)
}

#[test]
fn unknown_signer_refreshes_once_and_retries_verification() {
    let root = ScratchDir::new("key-list-unknown-advances");
    let body = index_body(NOW);
    let next = signature(&next_signer(), &body);
    let http = Http::new(vec![
        response(200, &[(SIGNATURE_HEADER, &next)], &body),
        response(200, &[], &overlap_list()),
    ]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    fetcher.bootstrap().unwrap();
    let index = read(&fetcher, &http).unwrap();
    assert_eq!(index.bytes, body);
    assert_eq!(index.signature, next);
    assert_eq!(fetcher.current().unwrap().unwrap().seq(), 2);
    http.assert_paths(&[INDEX_PATH, KEY_LIST_PATH]);
}

#[test]
fn unknown_signer_without_a_newer_list_gets_the_usual_refusal() {
    for status in [304, 503] {
        let root = ScratchDir::new("key-list-unknown-refuses");
        let body = index_body(NOW);
        let sig = signature(&next_signer(), &body);
        let http = Http::new(vec![
            response(200, &[(SIGNATURE_HEADER, &sig)], &body),
            response(status, &[], b""),
        ]);
        let fetcher = fetcher(&root, &http, Some(old_list(1)));
        fetcher.bootstrap().unwrap();
        let error = read(&fetcher, &http).unwrap_err();
        assert!(matches!(error, IndexRefusal::SignatureInvalid { .. }));
        assert_eq!(
            error.to_string(),
            format!("index_signature_invalid: {}", http.index_url())
        );
        http.assert_paths(&[INDEX_PATH, KEY_LIST_PATH]);
    }
}

#[test]
fn fresh_index_rejects_retired_and_compromised_signers() {
    for state in ["retired", "compromised"] {
        let root = ScratchDir::new("key-list-inactive");
        let body = index_body(NOW);
        let sig = signature(&old_signer(), &body);
        let http = Http::new(vec![
            response(200, &[(SIGNATURE_HEADER, &sig)], &body),
            response(304, &[], b""),
        ]);
        let fetcher = fetcher(&root, &http, Some(old_list(1)));
        let successor = list(
            2,
            &[
                ("old", &old_signer(), state),
                ("next", &next_signer(), "active"),
            ],
        );
        fetcher.open(true).unwrap().accept(&successor).unwrap();
        assert!(
            matches!(
                read(&fetcher, &http),
                Err(IndexRefusal::SignatureInvalid { .. })
            ),
            "{state}"
        );
        http.assert_paths(&[INDEX_PATH, KEY_LIST_PATH]);
    }
}

#[test]
fn either_signature_can_prove_the_index_but_bad_headers_refuse_it() {
    let root = ScratchDir::new("key-list-overlap");
    let body = index_body(NOW);
    let good = signature(&old_signer(), &body);
    let other = signature(&next_signer(), &body);
    let cases = [
        (
            vec![
                (SIGNATURE_HEADER, other.as_str()),
                (NEXT_SIGNATURE_HEADER, &good),
            ],
            true,
        ),
        (
            vec![
                (NEXT_SIGNATURE_HEADER, other.as_str()),
                (SIGNATURE_HEADER, &good),
            ],
            true,
        ),
        (
            vec![
                (SIGNATURE_HEADER, good.as_str()),
                (NEXT_SIGNATURE_HEADER, "not base64"),
            ],
            false,
        ),
        (
            vec![(SIGNATURE_HEADER, "short"), (NEXT_SIGNATURE_HEADER, &good)],
            false,
        ),
        (vec![(NEXT_SIGNATURE_HEADER, good.as_str())], false),
        (
            vec![
                (SIGNATURE_HEADER, good.as_str()),
                ("x-cortexkit-signature-ed25519", &good),
            ],
            false,
        ),
        (
            vec![
                (SIGNATURE_HEADER, good.as_str()),
                (NEXT_SIGNATURE_HEADER, &other),
                (NEXT_SIGNATURE_HEADER, &other),
            ],
            false,
        ),
    ];
    let http = Http::new(
        cases
            .iter()
            .map(|(headers, _)| response(200, headers, &body))
            .collect(),
    );
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    for (headers, allowed) in &cases {
        let result = read(&fetcher, &http);
        if *allowed {
            assert_eq!(
                result.unwrap().next_signature.as_deref(),
                Some(
                    headers
                        .iter()
                        .find(|(name, _)| *name == NEXT_SIGNATURE_HEADER)
                        .unwrap()
                        .1
                )
            );
        } else {
            assert!(
                matches!(result, Err(IndexRefusal::SignatureInvalid { .. })),
                "{headers:?}: {result:?}"
            );
        }
    }
    http.assert_paths(&vec![INDEX_PATH; cases.len()]);
}

#[test]
fn missing_damaged_or_busy_store_uses_the_bundle_without_refreshing() {
    let root = ScratchDir::new("key-list-bundle-fallback");
    let body = index_body(NOW);
    let sig = signature(&old_signer(), &body);
    let index = || response(200, &[(SIGNATURE_HEADER, &sig)], &body);
    let cases = if cfg!(unix) { 4 } else { 3 };
    let http = Http::new((0..cases).map(|_| index()).collect());
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    read(&fetcher, &http).unwrap();
    assert!(!fetcher.data_dir.join("trust").exists());
    let newer = list(
        2,
        &[
            ("old", &old_signer(), "compromised"),
            ("next", &next_signer(), "active"),
        ],
    );
    fetcher.open(true).unwrap().accept(&newer).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fetcher.folder().join("lock"))
        .unwrap();
    // A program that another test starts at this moment can hold a copy of the store's
    // own lock file until it runs.
    let started = std::time::Instant::now();
    while let Err(busy) = lock.try_lock() {
        assert!(started.elapsed() < Duration::from_secs(20), "{busy}");
        std::thread::sleep(Duration::from_millis(20));
    }
    read(&fetcher, &http).unwrap();
    drop(lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let folder = fetcher.folder();
        fs::remove_file(folder.join("lock")).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        // A privileged runner can still create files here. A directory cannot
        // be opened as the lock file even on that runner.
        if fs::File::create_new(folder.join("probe")).is_ok() {
            fs::create_dir(folder.join("lock")).unwrap();
        }
        let result = read(&fetcher, &http);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        if folder.join("lock").is_dir() {
            fs::remove_dir(folder.join("lock")).unwrap();
        }
        result.unwrap();
    }
    fs::write(fetcher.folder().join("keys.json"), b"corrupt").unwrap();
    read(&fetcher, &http).unwrap();
    http.assert_paths(&vec![INDEX_PATH; cases]);
}

#[test]
fn an_answering_index_does_not_connect_to_a_silent_key_list_server() {
    let root = ScratchDir::new("key-list-silent");
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    silent.set_nonblocking(true).unwrap();
    let body = index_body(NOW);
    let sig = signature(&old_signer(), &body);
    let http = Http::new(vec![response(200, &[(SIGNATURE_HEADER, &sig)], &body)]);
    let mut fetcher = fetcher(&root, &http, Some(old_list(1)));
    fetcher.url = format!("http://{}{KEY_LIST_PATH}", silent.local_addr().unwrap());
    let url = http.index_url();
    let (body, signatures) = download_index(&url, BUDGET, false).unwrap();
    super::super::index::verify_with_fetcher(
        Some(&fetcher),
        body,
        signatures,
        &url,
        NOW,
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(
        silent.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    http.assert_paths(&[INDEX_PATH]);
}

#[test]
fn uses_only_final_response_headers_and_preserves_index_freshness() {
    let root = ScratchDir::new("key-list-final-headers");
    let mut index = b"HTTP/1.1 103 Early Hints\r\nX-CortexKit-Signature-Ed25519: ignored\r\nX-CortexKit-Next-Signature-Ed25519: ignored\r\n\r\n".to_vec();
    let stale = NOW - INDEX_FRESHNESS.as_millis() as u64 - 1;
    let body = index_body(stale);
    let sign = signature(&old_signer(), &body);
    index.extend(response(200, &[(SIGNATURE_HEADER, &sign)], &body));
    let http = Http::new(vec![index]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert!(
        matches!(read(&fetcher, &http), Err(IndexRefusal::Stale { generated_at_ms, .. }) if generated_at_ms == stale)
    );
    http.assert_paths(&[INDEX_PATH]);
}

#[test]
fn key_list_refresh_and_report_do_not_follow_redirects() {
    let root = ScratchDir::new("key-list-no-redirects");
    let redirect = response(302, &[("Location", "/not-allowed")], b"");
    let http = Http::new(vec![redirect.clone(), redirect]);
    let fetcher = fetcher(&root, &http, Some(old_list(1)));
    assert_eq!(fetcher.refresh(BUDGET, false), TrustKeysRefresh::Failed);
    assert!(matches!(
        read(&fetcher, &http),
        Err(IndexRefusal::Unreachable { .. })
    ));
    http.assert_paths(&[KEY_LIST_PATH, INDEX_PATH]);
}
