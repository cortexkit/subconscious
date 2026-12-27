//! The list of releases, checked with the listed keys.

use base64::{engine::general_purpose::STANDARD, Engine};

use super::super::index::{KEY_ID_HEADER, NEXT_KEY_ID_HEADER, NEXT_SIGNATURE_HEADER};
use super::*;
use crate::setup::release_index::{IndexRefusal, INDEX_FRESHNESS, SIGNATURE_HEADER};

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
    let stale = NOW - INDEX_FRESHNESS.as_millis() as u64 - 1;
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
