use super::*;

const LIST_PATH: &str = "/.well-known/cortexkit-keys.json";

/// `ck` checks the list of releases with its built-in key. Only the service asks
/// for the list of signing keys and stores it.
#[test]
fn an_update_check_requests_and_stores_no_key_list() {
    let fixture = UpgradeFixture::new("upgrade-no-key-list");
    let index = serve_signed_index(current_upgrade_index);
    let base = index.url.strip_suffix("/index.json").unwrap();
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .env("CK_TEST_KEY_LIST_BASE_URL", base)
        .output()
        .unwrap();
    let requests = index.requests.lock().unwrap().clone();
    assert!(
        requests.iter().any(|path| path == "/index.json"),
        "the check never reached the index: {requests:?}\n{}",
        text(&output.stderr)
    );
    assert!(
        !requests.iter().any(|path| path == LIST_PATH),
        "{requests:?}"
    );
    assert!(!fixture.home.join(".local/share/cortexkit/trust").exists());
}
