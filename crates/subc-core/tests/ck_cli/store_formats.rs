use super::*;

#[test]
fn setup_records_signed_store_formats_on_the_installed_binary_row() {
    let fixture = SetupFixture::installed("setup-inventory-store-formats");
    let archive = stored_zip(&[("ck-mc", b"#!/bin/sh\necho 'ck-mc ck-mc-alpha.22464bf2'\n")]);
    let stores = json!({"local/history.db": 2, "state.db": 3});
    let formats = json!({"agent-grants": 2});
    let index = serve_signed_index(|base| {
        let (mut index, assets) = setup_index(base, Some(&archive));
        index["components"]["mc"]["stores"] = stores.clone();
        index["components"]["mc"]["formats"] = formats.clone();
        (index, assets)
    });

    let output = fixture.command(&index, &["setup", "mc"]).output().unwrap();

    assert_exit(&output, 0);
    let path = fixture.data_home.join("cortexkit/bin/ck-mc");
    let rows = manifest_rows(&fixture, "managed-binary");
    let installed = rows.iter().find(|row| row["path"] == json!(path)).unwrap();
    assert_eq!(installed["stores"], stores);
    assert_eq!(installed["formats"], formats);
    assert_eq!(installed["archive_sha256"], sha256_hex(&archive));
}

#[test]
fn upgrade_replaces_store_formats_only_on_the_replaced_binary_row() {
    let fixture = UpgradeFixture::new("upgrade-inventory-store-formats");
    let data = fixture.home.join(".local/share/cortexkit");
    let manifest = data.join("installer-manifest.json");
    let path = json!(data.join("bin/ck-auth"));
    let old_stores = json!({"obsolete.db": 1, "state.db": 2});
    let mut before: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let rows = before["mutations"].as_array_mut().unwrap();
    let auth = rows.iter().position(|row| row["path"] == path).unwrap();
    rows[auth]["stores"] = old_stores;
    rows[auth]["formats"] = json!({"agent-grants": 1, "obsolete": 2});
    fs::write(&manifest, serde_json::to_vec(&before).unwrap()).unwrap();

    // Upgrade the companion without needing to restart the fixture's module.
    let vault_cli = fs::read(env!("CARGO_BIN_EXE_vault-cli-fixture")).unwrap();
    let archive = stored_zip(&[("ck-auth", &vault_cli)]);
    let stores = json!({"state.db": 3});
    let formats = json!({"agent-grants": 3});
    let index = serve_signed_index(|base| {
        let (mut index, mut assets) = current_upgrade_index(base);
        let claustrum = &mut index["components"]["claustrum"];
        claustrum["stores"] = stores.clone();
        claustrum["formats"] = formats.clone();
        claustrum["assets"][host_target()]["ck-auth"] = fixture_asset(
            format!("{base}/auth.zip"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some(VAULT_VERSION),
        );
        assets.insert("/auth.zip".into(), archive.clone());
        (index, assets)
    });

    let output = fixture.command(&index, &["upgrade"]).output().unwrap();

    assert_exit(&output, 0);
    let after: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let rows = after["mutations"].as_array().unwrap();
    assert_eq!(rows[auth]["path"], path);
    assert_eq!(rows[auth]["stores"], stores);
    assert_eq!(rows[auth]["formats"], formats);
    assert_eq!(rows[auth]["archive_sha256"], sha256_hex(&archive));
    for (i, prior) in before["mutations"].as_array().unwrap().iter().enumerate() {
        if i != auth {
            assert_eq!(rows[i], *prior);
        }
    }
}
