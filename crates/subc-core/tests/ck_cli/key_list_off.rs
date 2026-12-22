use super::*;

const LIST_PATH: &str = "/.well-known/cortexkit-keys.json";

/// Without the `key-list` feature, `ck` reads the release index with its fixed
/// key. It asks nobody for a signing key list and stores none.
#[test]
fn upgrade_without_the_feature_requests_and_stores_no_key_list() {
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

/// The address and the daemon operation must be absent from the programs
/// themselves, so no command can use them.
#[test]
fn programs_without_the_feature_do_not_contain_the_list_address_or_operation() {
    for program in [env!("CARGO_BIN_EXE_ck"), env!("CARGO_BIN_EXE_ck-subc")] {
        let bytes = fs::read(program).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("server.describe"), "{program}: no known text");
        assert!(!text.contains(LIST_PATH), "{program}");
        assert!(!text.contains("trust.keys_get"), "{program}");
    }
}
