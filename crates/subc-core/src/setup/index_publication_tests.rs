use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use cortexkit_test_support::ScratchDir;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Map};
use sha2::{Digest, Sha256};
use std::{process::Command, time::Duration};

const CHILD: &str = "CK_INDEX_PUBLICATION_TEST_CHILD";

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x42; 32])
}

fn isolated(test: &str, run: impl FnOnce()) {
    if std::env::var_os(CHILD).is_some() {
        run();
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            test.strip_prefix("subc_core::").unwrap_or(test),
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env(
            "CK_TEST_RELEASE_INDEX_PUBKEY",
            STANDARD.encode(key().verifying_key()),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn signed(time: u64, binaries: &[(&str, &[u8])]) -> SignedIndex {
    let assets: Map<_, _> = binaries
        .iter()
        .map(|(name, bytes)| {
            (
                name.to_string(),
                json!({
                    "url": "https://example.invalid/release.zip",
                    "sha256": "abcd",
                    "executable_sha256": digest(bytes)
                }),
            )
        })
        .collect();
    let bytes = serde_json::to_vec(&json!({
        "schema": 1,
        "channel": "alpha",
        "generated_at_ms": time,
        "components": { "test-module": {
            "version": format!("1.0.{time}"),
            "release": format!("v1.0.{time}"),
            "assets": { "linux-x64": assets }
        } }
    }))
    .unwrap();
    let signature = STANDARD.encode(key().sign(&bytes).to_bytes());
    let index = cortexkit_release_index::verify_and_parse(&bytes, &signature).unwrap();
    SignedIndex {
        bytes,
        signature,
        index,
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn stage(root: &Path, time: u64) -> PathBuf {
    let index = signed(time, &[]);
    kept::stage_generation(root, &index.bytes, &index.signature).unwrap()
}

fn own(inventory: &mut Inventory, path: &Path, bytes: &[u8]) {
    inventory.record(
        "managed-binary",
        path,
        Map::from_iter([("sha256".into(), json!(digest(bytes)))]),
    );
}

#[test]
fn undo_restores_current_and_both_managed_binary_receipts() {
    isolated(
        concat!(
            module_path!(),
            "::undo_restores_current_and_both_managed_binary_receipts"
        ),
        || {
            let scratch = ScratchDir::new("index-publication-undo");
            let manifest = scratch.join("installer-manifest.json");
            let root = root(&manifest);
            let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
            let mut inventory = Inventory::load(manifest.clone(), "test").unwrap();
            let first = scratch.join("first");
            let second = scratch.join("second");
            let old = signed(1, &[("first", b"old first"), ("second", b"old second")]);
            let new = signed(10, &[("first", b"new first"), ("second", b"old second")]);

            inventory.start_transaction().unwrap();
            publish(&mut inventory, &old).unwrap();
            let previous = current(&root).unwrap().unwrap();
            let transaction = inventory.transaction().unwrap();
            transaction.write(&first, b"old first", 0o700).unwrap();
            transaction.write(&second, b"old second", 0o700).unwrap();
            own(&mut inventory, &first, b"old first");
            own(&mut inventory, &second, b"old second");
            inventory.commit_transaction(&mut FileRecovery).unwrap();
            let receipts = fs::read(&manifest).unwrap();
            let obsolete = stage(&root, 0);
            for time in 2..8 {
                stage(&root, time);
            }

            inventory.start_transaction().unwrap();
            publish(&mut inventory, &new).unwrap();
            assert_eq!(kept::read_kept_pair(&root).unwrap().bytes, new.bytes);
            assert_eq!(fs::read(&first).unwrap(), b"old first");
            inventory
                .transaction()
                .unwrap()
                .write(&first, b"new first", 0o700)
                .unwrap();
            inventory
                .update_owned_string("managed-binary", &first, "sha256", digest(b"new first"))
                .unwrap();
            assert_ne!(inventory.serialized().as_bytes(), receipts);
            // Even a cleanup attempt while the new image is present cannot reap
            // a generation that this open journal could still need.
            prune(&manifest);
            assert!(root.join(&obsolete).exists());
            inventory.undo_transaction(&mut FileRecovery).unwrap();
            assert_eq!(current(&root).unwrap(), Some(previous.clone()));
            assert_eq!(fs::read(&manifest).unwrap(), receipts);
            assert_eq!(fs::read(&first).unwrap(), b"old first");
            assert_eq!(fs::read(&second).unwrap(), b"old second");
            let pair = kept::read_generation(&root, &previous).unwrap();
            let assets = &pair.index.components["test-module"].assets["linux-x64"];
            for (name, path) in [("first", &first), ("second", &second)] {
                assert_eq!(
                    assets[name].executable_sha256.as_deref(),
                    Some(digest(&fs::read(path).unwrap()).as_str())
                );
            }
            assert!(root.join(&obsolete).exists(), "undo must not prune");
            prune(&manifest);
            assert!(
                !root.join(&obsolete).exists(),
                "the next run removes unneeded generations"
            );
        },
    );
}

/// Nothing installed names the list of a version that only waits, and placing
/// that version later needs the list.
#[test]
fn the_list_of_a_waiting_app_version_is_kept_as_long_as_it_waits() {
    isolated(
        concat!(
            module_path!(),
            "::the_list_of_a_waiting_app_version_is_kept_as_long_as_it_waits"
        ),
        || {
            let scratch = ScratchDir::new("index-publication-waiting-app");
            let manifest = scratch.join("installer-manifest.json");
            let root = root(&manifest);
            let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
            let mut inventory = Inventory::load(manifest.clone(), "test").unwrap();
            fs::write(&manifest, br#"{"schema_version":1,"mutations":[]}"#).unwrap();
            let needed = signed(1, &[]);
            let list = kept::stage_generation(&root, &needed.bytes, &needed.signature).unwrap();
            publish(&mut inventory, &signed(9, &[])).unwrap();
            for time in 2..9 {
                stage(&root, time);
            }
            let folder = scratch.join("setup/app-next/ab");
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("app.zip"), b"archive").unwrap();
            let record = json!({
                "version": "1.3.0", "target": "any", "archive_sha256": "ab",
                "index_pair_sha256":
                    crate::setup::kept_app::pair_sha256(&needed.bytes, &needed.signature),
            });
            fs::write(folder.join("app.json"), record.to_string()).unwrap();
            prune(&manifest);
            assert!(root.join(&list).exists());
            crate::setup::waiting_app::discard(&scratch);
            prune(&manifest);
            assert!(!root.join(&list).exists());
        },
    );
}

#[test]
fn transient_inventory_read_skips_the_entire_prune_pass() {
    isolated(
        concat!(
            module_path!(),
            "::transient_inventory_read_skips_the_entire_prune_pass"
        ),
        || {
            let scratch = ScratchDir::new("index-publication-inventory-error");
            let manifest = scratch.join("installer-manifest.json");
            let root = root(&manifest);
            let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
            let mut inventory = Inventory::load(manifest.clone(), "test").unwrap();
            publish(&mut inventory, &signed(8, &[])).unwrap();
            let old = stage(&root, 1);
            for time in 2..8 {
                stage(&root, time);
            }
            // A directory at the manifest path makes the read fail even if the
            // test itself runs with privileges that bypass read permissions.
            fs::create_dir(&manifest).unwrap();
            let before = kept::generation_names(&root).unwrap().len();
            prune(&manifest);
            assert_eq!(kept::generation_names(&root).unwrap().len(), before);
            fs::remove_dir(&manifest).unwrap();
            fs::write(&manifest, br#"{"schema_version":1,"mutations":[]}"#).unwrap();
            prune(&manifest);
            assert!(!root.join(old).exists());
            assert_eq!(kept::generation_names(&root).unwrap().len(), 5);
        },
    );
}

#[cfg(windows)]
#[test]
fn transient_generation_read_skips_the_entire_prune_pass() {
    use std::os::windows::fs::OpenOptionsExt;
    isolated(
        concat!(
            module_path!(),
            "::transient_generation_read_skips_the_entire_prune_pass"
        ),
        || {
            let scratch = ScratchDir::new("index-publication-generation-error");
            let manifest = scratch.join("installer-manifest.json");
            let root = root(&manifest);
            let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
            let mut inventory = Inventory::load(manifest.clone(), "test").unwrap();
            let installed = signed(1, &[("program", b"pinned program")]);
            publish(&mut inventory, &installed).unwrap();
            inventory.start_transaction().unwrap();
            own(&mut inventory, &scratch.join("program"), b"pinned program");
            inventory.commit_transaction(&mut FileRecovery).unwrap();
            let pinned = current(&root).unwrap().unwrap();
            publish(&mut inventory, &signed(9, &[])).unwrap();
            let obsolete = stage(&root, 0);
            for time in 2..8 {
                stage(&root, time);
            }
            let handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(root.join(&pinned).join("index.json"))
                .unwrap();
            prune(&manifest);
            assert!(root.join(&obsolete).exists());
            assert!(root.join(&pinned).exists());
            drop(handle);
            prune(&manifest);
            assert!(!root.join(&obsolete).exists());
            assert!(root.join(&pinned).exists());
        },
    );
}
