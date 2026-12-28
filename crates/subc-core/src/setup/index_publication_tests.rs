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

pub(in crate::setup) fn isolated(test: &str, run: impl FnOnce()) {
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

pub(in crate::setup) fn signed(time: u64, binaries: &[(&str, &[u8])]) -> SignedIndex {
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
        next_signature: None,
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

/// The service recognises CortexKit's own modules by the kept list. Undoing the
/// update that brought the first one must not take their rights away.
#[test]
fn undoing_an_update_keeps_the_first_list_and_restores_an_earlier_one() {
    isolated(
        concat!(
            module_path!(),
            "::undoing_an_update_keeps_the_first_list_and_restores_an_earlier_one"
        ),
        || {
            let scratch = ScratchDir::new("index-publication-undo-update");
            let install = scratch.join("install");
            let window = scratch.join("window");
            fs::create_dir_all(&install).unwrap();
            fs::create_dir_all(&window).unwrap();
            let manifest = install.join("installer-manifest.json");
            let root = root(&manifest);
            let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
            let mut inventory = Inventory::load(manifest.clone(), "test").unwrap();
            let first = signed(1, &[("first", b"first")]);
            let second = signed(2, &[("first", b"second")]);

            publish(&mut inventory, &first).unwrap();
            let brought = current(&root).unwrap().unwrap();
            undo_update(&install, &window, None, &brought, None).unwrap();
            assert_eq!(kept::read_kept_pair(&root).unwrap().bytes, first.bytes);

            let backup = backup_pair(&root, Some(&brought), &window).unwrap();
            publish(&mut inventory, &second).unwrap();
            let after = current(&root).unwrap().unwrap();
            assert_eq!(kept::read_kept_pair(&root).unwrap().bytes, second.bytes);
            undo_update(&install, &window, Some(&brought), &after, backup.as_deref()).unwrap();
            assert_eq!(kept::read_kept_pair(&root).unwrap().bytes, first.bytes);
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

/// An install as `ck` 0.24.99 leaves it: a manifest with rows, and no kept
/// list.
fn install_without_list(scratch: &ScratchDir) -> PathBuf {
    let manifest = scratch.join("installer-manifest.json");
    let _hold = InstallHold::take(&manifest, "test", Duration::ZERO).unwrap();
    let mut inventory = Inventory::load(manifest.clone(), "test").unwrap();
    own(&mut inventory, &scratch.join("program"), b"program");
    inventory.start_transaction().unwrap();
    inventory.commit_transaction(&mut FileRecovery).unwrap();
    manifest
}

/// Every path below `root` with its bytes, or the target of a link.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut found = std::collections::BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let bytes = if kind.is_dir() {
                folders.push(entry.path());
                Vec::new()
            } else if kind.is_symlink() {
                let target = fs::read_link(entry.path()).unwrap();
                target.to_string_lossy().into_owned().into_bytes()
            } else {
                fs::read(entry.path()).unwrap()
            };
            found.insert(entry.path(), bytes);
        }
    }
    found
}

#[test]
fn first_list_is_kept_only_for_an_install_that_has_none() {
    isolated(
        concat!(
            module_path!(),
            "::first_list_is_kept_only_for_an_install_that_has_none"
        ),
        || {
            let index = signed(10, &[("program", b"program")]);
            let newer = signed(20, &[("program", b"program")]);

            // Without an install, not even its folder may appear.
            let nothing = ScratchDir::new("first-list-nothing");
            let missing = nothing.join("cortexkit/installer-manifest.json");
            assert!(!keep_first(&missing, &index).unwrap());
            assert!(tree(&nothing).is_empty());

            // A manifest without rows belongs to no install.
            let empty = ScratchDir::new("first-list-empty");
            let manifest = empty.join("installer-manifest.json");
            let document = json!({"schema_version": 1, "platform": "test", "mutations": []});
            fs::write(&manifest, document.to_string()).unwrap();
            let before = tree(&empty);
            assert!(!keep_first(&manifest, &index).unwrap());
            assert_eq!(tree(&empty), before);

            let scratch = ScratchDir::new("first-list");
            let manifest = install_without_list(&scratch);
            let receipts = fs::read(&manifest).unwrap();
            let root = root(&manifest);
            assert!(keep_first(&manifest, &index).unwrap());
            let kept = kept::read_kept_pair(&root).unwrap();
            assert_eq!(kept.bytes, index.bytes);
            assert_eq!(kept.signature, index.signature);
            assert_eq!(fs::read(&manifest).unwrap(), receipts);
            assert!(!Journal::exists(&manifest).unwrap());

            // A list that is there stays, also a damaged one.
            let before = tree(&scratch);
            assert!(!keep_first(&manifest, &newer).unwrap());
            assert_eq!(tree(&scratch), before);
            let generation = root.join(current(&root).unwrap().unwrap());
            fs::write(generation.join("index.json.sig"), "damaged").unwrap();
            let before = tree(&scratch);
            assert!(!keep_first(&manifest, &newer).unwrap());
            assert_eq!(tree(&scratch), before);
            let pointer = kept::current_path(&root);
            // On Windows it is a link or a file, whatever the computer allows.
            let live = current(&root).unwrap();
            replace(&root, live.as_deref(), None).unwrap();
            fs::write(&pointer, "damaged").unwrap();
            let before = tree(&scratch);
            assert!(keep_first(&manifest, &newer).is_err());
            assert_eq!(tree(&scratch), before);
        },
    );
}

#[test]
fn first_list_does_not_wait_for_another_installer_command() {
    isolated(
        concat!(
            module_path!(),
            "::first_list_does_not_wait_for_another_installer_command"
        ),
        || {
            let scratch = ScratchDir::new("first-list-busy");
            let manifest = install_without_list(&scratch);
            let index = signed(10, &[("program", b"program")]);
            // The lock belongs to an open file, so a second one in this process
            // stands in for another command.
            let other = fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(scratch.join("installer.lock"))
                .unwrap();
            other.try_lock().unwrap();
            let started = std::time::Instant::now();
            assert!(!keep_first(&manifest, &index).unwrap());
            assert!(started.elapsed() < Duration::from_secs(5));
            assert!(!root(&manifest).exists());
            other.unlock().unwrap();
            assert!(keep_first(&manifest, &index).unwrap());
        },
    );
}

#[test]
fn a_first_list_that_cannot_be_placed_leaves_nothing_behind() {
    isolated(
        concat!(
            module_path!(),
            "::a_first_list_that_cannot_be_placed_leaves_nothing_behind"
        ),
        || {
            let scratch = ScratchDir::new("first-list-fails");
            let manifest = install_without_list(&scratch);
            let index = signed(10, &[("program", b"program")]);
            // A file where the folder of the lists belongs.
            fs::write(root(&manifest), "in the way").unwrap();
            let before = tree(&scratch);
            assert!(keep_first(&manifest, &index).is_err());
            assert_eq!(tree(&scratch), before);
        },
    );
}
