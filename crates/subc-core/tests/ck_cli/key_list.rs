use super::*;

#[test]
fn failed_key_list_refresh_does_not_replace_the_index_signature_refusal() {
    let fixture = UpgradeFixture::new("upgrade-key-list-refusal");
    let index = serve_signed_index(current_upgrade_index);
    let base = index.url.strip_suffix("/index.json").unwrap();
    let data = fixture.home.join(".local/share/cortexkit");
    let manifest = data.join("installer-manifest.json");
    let app = data.join("bin").join(platform_binary("ck-aft"));
    let before = fs::read(&manifest).unwrap();
    let app_before = fs::read(&app).unwrap();
    let output = fixture
        .command(&index, &["upgrade", "--no-backup"])
        .env("CK_TEST_KEY_LIST_BASE_URL", base)
        .output()
        .unwrap();
    assert_exit(&output, 1);
    let error = text(&output.stderr);
    assert!(error.contains("index_signature_invalid"), "{error}");
    assert!(
        !error.contains("Could not refresh the CortexKit signing keys"),
        "{error}"
    );
    assert_eq!(
        *index.requests.lock().unwrap(),
        ["/index.json", "/.well-known/cortexkit-keys.json"]
    );
    assert_eq!(fs::read(manifest).unwrap(), before);
    assert_eq!(fs::read(app).unwrap(), app_before);
    assert!(data.join("trust/fleet-test-root-1/keys.json").is_file());
    assert!(!fixture._root.join("update-metadata.json").exists());
}

#[test]
fn an_update_check_with_a_valid_index_does_not_request_or_store_a_key_list() {
    let fixture = UpgradeFixture::new("upgrade-no-key-list");
    let index = serve_signed_index(current_upgrade_index);
    let output = fixture
        .command(&index, &["upgrade", "--check"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert_eq!(*index.requests.lock().unwrap(), ["/index.json"]);
    assert!(!fixture.home.join(".local/share/cortexkit/trust").exists());
}
