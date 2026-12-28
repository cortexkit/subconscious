use super::*;
use crate::setup::{
    install_journal::system::SystemRecovery,
    runtime::{self, RuntimePlatform, SystemCommandRunner},
};
use cortexkit_test_support::ScratchDir;
use std::{
    io::{Cursor, Write},
    time::Duration,
};
use zip::{write::SimpleFileOptions, ZipWriter};

fn archive(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in entries {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn install(path: &Path, inventory: &mut Inventory, bytes: &[u8]) -> String {
    let digest = format!("{:x}", Sha256::digest(bytes));
    ensure_with(path, inventory, &digest, |to| {
        fs::write(to, bytes).map_err(|error| error.to_string())
    })
    .unwrap();
    digest
}

#[test]
fn release_notices_plexus_catalog_rolls_back_with_programs() {
    let scratch = ScratchDir::new("plexus-catalog");
    let data = fs::canonicalize(scratch.path()).unwrap();
    let path = path(&data);
    let mut inventory = Inventory::load_locked(
        data.join("installer-manifest.json"),
        "linux-x64",
        "test",
        Duration::ZERO,
    )
    .unwrap();
    let platform = RuntimePlatform::current();
    let mut recovery = SystemRecovery {
        module_control: None,
        lifecycle: Default::default(),
        executable: &data.join("ck"),
        connection: None,
        platform,
        paths: &runtime::runtime_paths(platform, &data, &data),
        runner: &mut SystemCommandRunner,
    };
    let name = crate::setup::release_notices::NAME;
    let notice = data.join("licenses/plexus/ck-plexus-catalog.md");
    let old_zip = archive(&[
        ("removed.jsonc", "removed"),
        ("updated.jsonc", "old"),
        (name, "catalog notices"),
    ]);
    let new_zip = archive(&[("updated.jsonc", "new"), ("added.jsonc", "added")]);
    inventory.start_transaction().unwrap();
    let old_digest = install(&path, &mut inventory, &old_zip);
    inventory.commit_transaction(&mut recovery).unwrap();
    assert_eq!(fs::read_to_string(&notice).unwrap(), "catalog notices");
    assert!(!path.join(name).exists(), "notices are not catalog entries");
    ensure_with(&path, &mut inventory, &old_digest, |_| {
        panic!("current catalog should not download")
    })
    .unwrap();

    let binary = data.join("ck-plexus");
    let next = data.join("new-plexus");
    fs::write(&binary, "old program").unwrap();
    fs::write(&next, "new program").unwrap();
    inventory.start_transaction().unwrap();
    inventory
        .transaction()
        .unwrap()
        .replace(&binary, &next)
        .unwrap();
    install(&path, &mut inventory, &new_zip);
    assert!(!notice.exists());
    assert!(!path.join("removed.jsonc").exists());
    assert_eq!(
        fs::read_to_string(path.join("updated.jsonc")).unwrap(),
        "new"
    );
    inventory.undo_transaction(&mut recovery).unwrap();
    assert_eq!(fs::read_to_string(&notice).unwrap(), "catalog notices");
    assert_eq!(fs::read_to_string(&binary).unwrap(), "old program");
    assert_eq!(
        fs::read_to_string(path.join("removed.jsonc")).unwrap(),
        "removed"
    );
    assert_eq!(
        fs::read_to_string(path.join("updated.jsonc")).unwrap(),
        "old"
    );
    assert!(!path.join("added.jsonc").exists());
    assert!(!setup_needs_catalog(&path, &inventory, &old_digest, false).unwrap());

    inventory.start_transaction().unwrap();
    let new_digest = install(&path, &mut inventory, &new_zip);
    inventory.commit_transaction(&mut recovery).unwrap();
    assert!(!notice.parent().unwrap().exists());
    assert!(!path.join("removed.jsonc").exists());
    assert_eq!(
        fs::read_to_string(path.join("added.jsonc")).unwrap(),
        "added"
    );
    assert!(!setup_needs_catalog(&path, &inventory, &new_digest, false).unwrap());
}

#[test]
fn setup_preserves_an_untracked_catalog_beside_the_verified_install() {
    let scratch = ScratchDir::new("kept-plexus-catalog");
    let root = fs::canonicalize(scratch.path()).unwrap();
    let mut inventory = Inventory::load_locked(
        root.join("installer-manifest.json"),
        "linux-x64",
        "test",
        Duration::ZERO,
    )
    .unwrap();
    let catalog = path(&root);
    fs::create_dir_all(catalog.join("nested")).unwrap();
    fs::write(catalog.join("nested/old.jsonc"), "old settings").unwrap();
    let first_kept = catalog.with_file_name("catalog.kept");
    fs::create_dir(&first_kept).unwrap();
    fs::write(first_kept.join("prior.jsonc"), "earlier settings").unwrap();
    let bytes = archive(&[("new.jsonc", "new settings")]);
    let digest = format!("{:x}", Sha256::digest(&bytes));

    assert!(setup_needs_catalog(&catalog, &inventory, &digest, false).unwrap());
    assert!(
        catalog.join("nested/old.jsonc").is_file(),
        "planning must not rename data"
    );
    inventory.start_transaction().unwrap();
    let install = |inventory: &mut Inventory, mode, bytes: &[u8]| {
        ensure_with_mode(&catalog, inventory, &digest, mode, |to| {
            fs::write(to, bytes).map_err(|error| error.to_string())
        })
    };
    assert!(install(&mut inventory, CatalogMode::Setup, b"wrong download").is_err());
    assert!(
        catalog.join("nested/old.jsonc").is_file(),
        "an unverified ZIP must not rename data"
    );
    assert!(install(&mut inventory, CatalogMode::Setup, &bytes).unwrap());
    assert_eq!(
        fs::read_to_string(catalog.join("new.jsonc")).unwrap(),
        "new settings"
    );
    assert_eq!(
        fs::read_to_string(first_kept.join("prior.jsonc")).unwrap(),
        "earlier settings"
    );
    let kept = catalog.with_file_name("catalog.kept.2");
    assert_eq!(
        fs::read_to_string(kept.join("nested/old.jsonc")).unwrap(),
        "old settings"
    );

    fs::write(catalog.join("new.jsonc"), "changed managed file").unwrap();
    assert!(setup_needs_catalog(&catalog, &inventory, &digest, false).is_err());
}

#[cfg(unix)]
#[test]
fn setup_does_not_move_a_catalog_through_a_link() {
    let scratch = ScratchDir::new("linked-plexus-catalog");
    let root = fs::canonicalize(scratch.path()).unwrap();
    let inventory =
        Inventory::load_snapshot(root.join("installer-manifest.json"), "linux-x64").unwrap();
    let outside = root.join("outside");
    fs::create_dir_all(outside.join("catalog")).unwrap();
    std::os::unix::fs::symlink(outside, root.join("plexus")).unwrap();
    let error = setup_needs_catalog(&path(&root), &inventory, &"01".repeat(32), false).unwrap_err();
    assert!(error.contains("is not a plain directory"), "{error}");
    assert!(root.join("outside/catalog").is_dir());
}

#[test]
fn plexus_catalog_checks_digest_before_extraction_and_rejects_non_root_non_files() {
    let scratch = ScratchDir::new("invalid-plexus-catalog");
    let root = scratch.path();
    let mut inventory = Inventory::load_snapshot(root.join("manifest.json"), "linux-x64").unwrap();
    let catalog = path(root);
    let error = ensure_with(&catalog, &mut inventory, &"01".repeat(32), |to| {
        fs::write(to, b"not a zip").map_err(|error| error.to_string())
    })
    .unwrap_err();
    assert!(error.contains("SHA-256 mismatch"), "{error}");

    let mut link = ZipWriter::new(Cursor::new(Vec::new()));
    link.add_symlink("link.jsonc", "good.jsonc", SimpleFileOptions::default())
        .unwrap();
    let link = link.finish().unwrap().into_inner();
    for bad in [
        archive(&[("nested/a.jsonc", "bad")]),
        archive(&[("../a.jsonc", "bad")]),
        archive(&[("dir.jsonc/", "")]),
        archive(&[("not-json.txt", "bad")]),
        link,
    ] {
        let digest = format!("{:x}", Sha256::digest(&bad));
        let error = ensure_with(&catalog, &mut inventory, &digest, |file| {
            fs::write(file, &bad).map_err(|error| error.to_string())
        })
        .unwrap_err();
        assert!(
            error.contains("expected a plain root .jsonc file"),
            "{error}"
        );
        assert!(!catalog.exists());
    }
}
