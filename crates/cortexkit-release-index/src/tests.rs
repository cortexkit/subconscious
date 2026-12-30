use std::process::Command;

use ed25519_dalek::{Signer, SigningKey};

use super::*;

const FIXTURE_INDEX: &[u8] = br#"{
  "schema": 1, "channel": "stable", "generated_at_ms": 0,
  "components": {"alfonso-desktop": {
    "release": "v1.2.3", "version": "1.2.3",
    "repository": "cortexkit/example",
    "assets": {"linux-x64": {"alfonso-desktop": {
      "url": "https://example.com/archive.zip",
      "source_url": "https://mirror.example.com/archive.zip",
      "sha256": "archive-digest", "executable_sha256": "executable-digest"
    }}, "linux-arm64": {"alfonso-desktop": {
      "url": "https://example.com/older-archive.zip", "sha256": "older-archive-digest"
    }}}
  }, "core": {"release": "v1.2.3"}}
}"#;

#[test]
fn release_target_uses_mac_hardware_not_rosetta_architecture() {
    assert_eq!(target_for("macos", "x86_64", false), Some("darwin-x64"));
    assert_eq!(target_for("macos", "x86_64", true), Some("darwin-arm64"));
    assert_eq!(target_for("macos", "aarch64", false), Some("darwin-arm64"));
    assert_eq!(target_for("linux", "x86_64", true), Some("linux-x64"));
    assert_eq!(target_for("macos", "i686", false), None);
}

#[test]
fn signed_index_distinguishes_all_six_platforms() {
    let paths = [
        "ck-darwin-arm64.zip",
        "ck-darwin-x64.zip",
        "ck-linux-arm64.zip",
        "ck-linux-x64.zip",
        "ck-windows-arm64.zip",
        "ck-windows-x64.zip",
    ];
    let assets = paths.into_iter().map(|name| {
        let target = &name[3..name.len() - 4];
        (target.to_owned(), serde_json::json!({"ck": {"url": format!("https://example.com/{name}"), "sha256": "fixture"}}))
    }).collect::<serde_json::Map<_, _>>();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema": 1, "channel": "stable", "generated_at_ms": 0,
        "components": {"core": {"release": "subc-core-v1.2.3", "assets": assets}}
    }))
    .unwrap();
    let key = fixture_key();
    let signature = sign(&key, &bytes);
    let index =
        verify_and_parse_with_key(&bytes, &signature, &key.verifying_key().to_bytes()).unwrap();
    let assets = &index.components["core"].assets;
    assert_eq!(assets.len(), 6);
    assert_eq!(
        assets["darwin-x64"]["ck"].url,
        "https://example.com/ck-darwin-x64.zip"
    );
    assert_eq!(
        assets["darwin-arm64"]["ck"].url,
        "https://example.com/ck-darwin-arm64.zip"
    );
}

pub(super) fn fixture_key() -> SigningKey {
    // The public RFC 8032 test vector seed is never used to sign releases.
    let seed = include_str!("../tests/fixtures/index-signing-seed.b64").trim();
    let seed = base64::engine::general_purpose::STANDARD
        .decode(seed)
        .unwrap();
    SigningKey::from_bytes(&seed.try_into().unwrap())
}

pub(super) fn sign(key: &SigningKey, bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(key.sign(bytes).to_bytes())
}

#[test]
fn verification_accepts_the_exact_signed_bytes_only() {
    let key = fixture_key();
    let pubkey = key.verifying_key().to_bytes();
    assert_ne!(pubkey, RELEASE_INDEX_PUBKEY);
    let signature = sign(&key, FIXTURE_INDEX);
    let index = verify_and_parse_with_key(FIXTURE_INDEX, &signature, &pubkey).unwrap();
    let app = &index.components["alfonso-desktop"];
    assert_eq!(app.repository.as_deref(), Some("cortexkit/example"));
    assert!(index.components["core"].repository.is_none());
    let asset = &app.assets["linux-x64"]["alfonso-desktop"];
    assert_eq!(
        asset.executable_sha256.as_deref(),
        Some("executable-digest")
    );
    assert_eq!(asset.sha256, "archive-digest");
    assert_eq!(
        asset.source_url.as_deref(),
        Some("https://mirror.example.com/archive.zip")
    );
    assert!(app.assets["linux-arm64"]["alfonso-desktop"]
        .source_url
        .is_none());
    assert!(app.assets["linux-arm64"]["alfonso-desktop"]
        .executable_sha256
        .is_none());
    assert_eq!(
        index.generated_at_ms, 0,
        "verification does not apply freshness"
    );

    let mut tampered = FIXTURE_INDEX.to_vec();
    tampered[1] = b' ';
    for (bytes, signature, key) in [
        (tampered.as_slice(), signature.as_str(), &pubkey),
        (FIXTURE_INDEX, signature.as_str(), &RELEASE_INDEX_PUBKEY),
        (FIXTURE_INDEX, "not-base64", &pubkey),
    ] {
        assert!(matches!(
            verify_and_parse_with_key(bytes, signature, key),
            Err(VerifyError::SignatureInvalid)
        ));
    }
    assert!(matches!(
        verify_and_parse_with_key(b"{}", &sign(&key, b"{}"), &pubkey),
        Err(VerifyError::Malformed(_))
    ));
}

#[test]
fn verification_environment_obeys_test_support() {
    const CHILD: &str = "RELEASE_INDEX_VERIFY_CHILD";
    let key = fixture_key();
    if let Some(case) = std::env::var_os(CHILD) {
        let accepted = cfg!(feature = "test-support") && case == "valid";
        let signature = sign(&key, FIXTURE_INDEX);
        assert_eq!(
            verify_and_parse(FIXTURE_INDEX, &signature).is_ok(),
            accepted
        );
        assert_eq!(
            release_index_pubkey(),
            if accepted {
                key.verifying_key().to_bytes()
            } else {
                RELEASE_INDEX_PUBKEY
            }
        );
        return;
    }

    let encoded = base64::engine::general_purpose::STANDARD.encode(key.verifying_key().to_bytes());
    for (case, value) in [("valid", encoded.as_str()), ("invalid", "YWJj")] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::verification_environment_obeys_test_support",
            ])
            .env(CHILD, case)
            .env("CK_TEST_RELEASE_INDEX_PUBKEY", value)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn the_shipped_floor_accepts_the_first_public_version_and_later_ones() {
    assert_eq!(RELEASE_FLOOR.to_string(), "0.2.1");
    for (version, accepted) in [
        (Some("0.1.9"), false),
        (Some("0.2.0"), false),
        (Some("0.2.1-rc.1"), false),
        (Some("0.2.1"), true),
        (Some("0.2.2"), true),
        (Some("1.0.0"), true),
        (Some("0.2"), false),
        (Some("v0.2.1"), false),
        (Some(""), false),
        (None, false),
    ] {
        assert_eq!(
            meets_release_floor(version, &RELEASE_FLOOR),
            accepted,
            "{version:?}"
        );
        assert!(!meets_release_floor(version, &RESERVED_RELEASE_FLOOR));
    }
    let reserved = RESERVED_RELEASE_FLOOR.to_string();
    assert!(!meets_release_floor(
        Some(&reserved),
        &RESERVED_RELEASE_FLOOR
    ));
}

#[test]
fn a_list_admits_a_version_between_its_floor_and_its_listed_one() {
    let list = |version: serde_json::Value, floor: Option<&str>| -> ReleaseIndex {
        let mut component = serde_json::json!({"release": "v2", "version": version});
        if let Some(floor) = floor {
            component["min_version"] = floor.into();
        }
        serde_json::from_value(serde_json::json!({
            "schema": 1, "channel": "stable", "generated_at_ms": 0,
            "components": {"app": component},
        }))
        .unwrap()
    };
    let open = list("2.0.0".into(), None);
    for (version, admitted) in [
        ("2.0.0", true),
        ("2.0.0+other", true),
        ("1.0.0", true),
        ("2.0.0-rc.1", true),
        ("2.0.1", false),
        ("newest", false),
    ] {
        assert_eq!(open.admits("app", version), admitted, "{version}");
    }
    assert!(!open.admits("other", "1.0.0"));
    let floored = list("2.0.0".into(), Some("1.5.0"));
    assert!(floored.admits("app", "1.5.0"));
    assert!(!floored.admits("app", "1.4.9"));
    assert!(!list("2.0.0".into(), Some("lowest")).admits("app", "2.0.0"));
    assert!(!list(serde_json::Value::Null, None).admits("app", "1.0.0"));
}
