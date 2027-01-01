use super::*;
use crate::setup::apply::module_steps_tests::inventory;
use cortexkit_test_support::ScratchDir;
use std::io::{Cursor, Write};
use zip::{write::SimpleFileOptions, ZipWriter};

fn archive(files: &[(&str, &str)], link: Option<&str>) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for &(name, bytes) in files {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes.as_bytes()).unwrap();
    }
    if let Some(link) = link {
        zip.add_symlink(link, "../../operator-file", options)
            .unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn formatted_version(version: u8) -> String {
    format!("{{\"version\":{version}}}")
}

fn archive_for(version: u8) -> Vec<u8> {
    archive(
        &[
            ("manifest.json", &formatted_version(version)),
            ("levels/nested/script.js", "void(0)"),
        ],
        None,
    )
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn install(paths: &Paths, inventory: &mut Inventory, bytes: &[u8]) -> Result<bool, String> {
    ensure_with(paths, inventory, &sha(bytes), |download| {
        fs::write(download, bytes).unwrap();
        Ok(())
    })
}

fn assert_version(paths: &Paths, version: u8) {
    assert_eq!(
        fs::read_to_string(paths.live.join("manifest.json")).unwrap(),
        formatted_version(version)
    );
    assert!(!paths.new.exists());
    assert!(!paths.old.exists());
}

#[test]
fn extension_undo_restores_the_verified_earlier_tree_without_a_download() {
    let root = ScratchDir::new("extension-window");
    let paths = Paths::new(root.path());
    let saved = root.path().join("window");
    let mut inventory = inventory(root.path());
    let before = "11".repeat(32);
    let after = "22".repeat(32);
    let first = archive_for(1);
    assert!(install(&paths, &mut inventory, &first).unwrap());
    bind_program(&paths, &mut inventory, &before).unwrap();
    save_for_undo(&paths, &inventory, &saved, &before, None).unwrap();

    assert!(install(&paths, &mut inventory, &archive_for(2)).unwrap());
    bind_program(&paths, &mut inventory, &after).unwrap();
    assert!(restore_for_undo(&paths, &mut inventory, &saved, &after).is_err());
    assert_version(&paths, 2);

    assert!(restore_for_undo(&paths, &mut inventory, &saved, &before).unwrap());
    assert_version(&paths, 1);
    assert!(matches_program(&paths, &inventory, &before, None).unwrap());
    assert_eq!(
        Row::read(&paths, &inventory).unwrap().zip,
        Some(sha(&first))
    );
}

#[test]
fn extension_upgrade_without_the_prefetched_zip_keeps_the_earlier_tree() {
    let root = ScratchDir::new("extension-optional-download");
    let paths = Paths::new(root.path());
    let mut inventory = inventory(root.path());
    assert!(install(&paths, &mut inventory, &archive_for(1)).unwrap());
    let before = Row::read(&paths, &inventory).unwrap();
    assert!(ensure_prefetched(&paths, &mut inventory, &sha(&archive_for(2))).is_err());
    assert_version(&paths, 1);
    assert_eq!(Row::read(&paths, &inventory).unwrap(), before);
}

#[test]
fn release_notices_extension_swaps_the_root_notice_with_the_tree() {
    let root = ScratchDir::new("extension-notices");
    let paths = Paths::new(root.path());
    let mut inventory = inventory(root.path());
    let name = crate::setup::release_notices::NAME;
    let good = archive(
        &[
            ("manifest.json", &formatted_version(1)),
            (name, "Extension licenses"),
        ],
        None,
    );
    assert!(install(&paths, &mut inventory, &good).unwrap());
    assert_eq!(
        fs::read_to_string(paths.live.join(name)).unwrap(),
        "Extension licenses"
    );
    let bad = archive(
        &[
            ("manifest.json", &formatted_version(2)),
            (name, &"x".repeat(8 * 1024 * 1024 + 1)),
        ],
        None,
    );
    assert!(install(&paths, &mut inventory, &bad)
        .unwrap_err()
        .contains("exceeds 8 MiB"));
    assert_version(&paths, 1);
    assert!(install(&paths, &mut inventory, &archive_for(2)).unwrap());
    assert!(!paths.live.join(name).exists());
    assert_version(&paths, 2);
}

#[test]
fn extension_repair_restores_a_changed_nested_file_only_from_the_installed_zip() {
    let root = ScratchDir::new("ck-extension-repair");
    let paths = Paths::new(root.path());
    let mut inventory = inventory(root.path());
    let bytes = archive_for(1);
    assert!(install(&paths, &mut inventory, &bytes).unwrap());
    let file = paths.live.join("levels/nested/script.js");
    fs::write(&file, "changed").unwrap();
    // Another version leaves the changed folder whole and keeps it aside.
    assert!(plan_repair(&paths, &inventory, &sha(&archive_for(2))).unwrap());
    assert!(plan_repair(&paths, &inventory, &sha(&bytes)).unwrap());
    assert!(
        ensure_with_mode(&paths, &mut inventory, &sha(&bytes), true, |destination| {
            fs::write(destination, &bytes).unwrap();
            Ok(())
        })
        .unwrap()
    );
    assert_eq!(fs::read_to_string(file).unwrap(), "void(0)");
    assert!(!plan_repair(&paths, &inventory, &sha(&bytes)).unwrap());
    assert_version(&paths, 1);
}

#[test]
fn extension_tree_digest_sorts_path_bytes_and_includes_empty_directories() {
    let root = ScratchDir::new("ck-extension-tree-hash");
    fs::create_dir_all(root.join("z/sub")).unwrap();
    fs::write(root.join("ab"), b"second").unwrap();
    fs::write(root.join("a"), b"first").unwrap();
    fs::write(root.join("z/a"), b"third").unwrap();
    let expected = format!(
        "f {}  a\nf {}  ab\nd  z\nf {}  z/a\nd  z/sub\n",
        sha(b"first"),
        sha(b"second"),
        sha(b"third")
    );
    assert_eq!(
        tree_digest(root.path()).unwrap().unwrap(),
        sha(expected.as_bytes())
    );
}

#[test]
fn extension_rejects_bad_archives_without_leaving_staging_or_changing_owned_rows() {
    let mut duplicate = archive(&[("manifest.json", "{}"), ("manifest.jsom", "{}")], None);
    let bad_name = b"manifest.jsom";
    for index in 0..=duplicate.len() - bad_name.len() {
        if &duplicate[index..index + bad_name.len()] == bad_name {
            duplicate[index + bad_name.len() - 1] = b'n';
        }
    }
    let cases = [
        (
            archive(&[("manifest.json", "{}"), ("../x", "escape")], None),
            "unsafe ZIP entry",
        ),
        (
            archive(&[("manifest.json", "{}"), ("/absolute", "escape")], None),
            "unsafe ZIP entry",
        ),
        (
            archive(&[("manifest.json", "{}")], Some("nested/evil")),
            "not a regular file or directory",
        ),
        (
            archive(&[("nested/manifest.json", "{}")], None),
            "no root manifest.json",
        ),
        (
            archive(&[("manifest.json", "not JSON")], None),
            "manifest.json",
        ),
        (duplicate, "duplicate ZIP entry"),
    ];
    for seeded in [false, true] {
        let root = ScratchDir::new("ck-extension-bad-archives");
        let mut inventory = inventory(root.path());
        let paths = Paths::new(root.path());
        if seeded {
            assert!(install(&paths, &mut inventory, &archive_for(1)).unwrap());
        }
        let before = Row::read(&paths, &inventory).unwrap();
        let original_manifest = fs::read(inventory.manifest()).ok();
        for (bytes, reason) in &cases {
            let error = install(&paths, &mut inventory, bytes).unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert!(!paths.new.exists() && !paths.old.exists());
            assert_eq!(Row::read(&paths, &inventory).unwrap(), before);
            if let Some(original) = &original_manifest {
                assert_eq!(&fs::read(inventory.manifest()).unwrap(), original);
            }
        }
        let error = ensure_with(&paths, &mut inventory, &sha(b"wrong zip"), |destination| {
            fs::write(destination, archive_for(2)).unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(error.contains("SHA-256 mismatch"), "{error}");
        assert_eq!(Row::read(&paths, &inventory).unwrap(), before);
        if seeded {
            assert_version(&paths, 1);
        } else {
            assert!(!paths.live.exists());
        }
        assert!(!root.join("x").exists());
    }
}

#[test]
fn extension_updates_owned_tree_and_reextracts_a_missing_tree() {
    let root = ScratchDir::new("ck-extension-reinstall");
    let paths = Paths::new(root.path());
    let first = archive_for(1);
    let second = archive_for(2);
    {
        let mut inventory = inventory(root.path());
        assert!(install(&paths, &mut inventory, &first).unwrap());
        assert_version(&paths, 1);
        assert!(install(&paths, &mut inventory, &second).unwrap());
    }
    let mut inventory = inventory(root.path());
    assert_version(&paths, 2);
    let row = Row::read(&paths, &inventory).unwrap();
    assert_eq!(row.zip.as_deref(), Some(sha(&second).as_str()));
    assert_eq!(row.tree, tree_digest(&paths.live).unwrap());
    assert!(row.pending_zip.is_none());
    assert!(!plan(&paths, &inventory, &sha(&second)).unwrap());
    let prior = fs::read(inventory.manifest()).unwrap();
    assert!(
        !ensure_with(&paths, &mut inventory, &sha(&second), |_| panic!(
            "unchanged archive must not download"
        ))
        .unwrap()
    );
    assert_eq!(fs::read(inventory.manifest()).unwrap(), prior);
    fs::remove_dir_all(&paths.live).unwrap();
    assert!(plan(&paths, &inventory, &sha(&second)).unwrap());
    assert!(install(&paths, &mut inventory, &second).unwrap());
    assert_version(&paths, 2);
}

fn kept(root: &Path) -> Vec<PathBuf> {
    let mut kept: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            name.starts_with(&format!("{KIND}.kept-"))
        })
        .collect();
    kept.sort();
    kept
}

/// A folder from before Setup kept receipts must not stop every later update.
#[test]
fn extension_keeps_a_folder_without_a_receipt_aside_and_installs() {
    for index in 0..3 {
        let root = ScratchDir::new("ck-extension-unowned");
        let paths = Paths::new(root.path());
        let path = [&paths.live, &paths.new, &paths.old][index];
        fs::create_dir(path).unwrap();
        fs::write(path.join("operator.txt"), "keep").unwrap();
        let mut inventory = inventory(root.path());
        let zip = archive_for(1);
        assert!(plan(&paths, &inventory, &sha(&zip)).unwrap());

        // Without the archive, nothing moves.
        assert!(ensure_prefetched(&paths, &mut inventory, &sha(&zip)).is_err());
        assert!(path.join("operator.txt").is_file());
        assert!(kept(root.path()).is_empty());

        assert!(install(&paths, &mut inventory, &zip).unwrap());
        assert_version(&paths, 1);
        assert!(!paths.new.exists() && !paths.old.exists());
        let kept = kept(root.path());
        assert_eq!(kept.len(), 1);
        assert_eq!(
            fs::read_to_string(kept[0].join("operator.txt")).unwrap(),
            "keep"
        );
        assert!(!plan(&paths, &inventory, &sha(&zip)).unwrap());
    }
}

#[test]
fn extension_keeps_a_changed_folder_aside_and_installs() {
    for variant in 0..2 {
        let root = ScratchDir::new("ck-extension-modified");
        let mut inventory = inventory(root.path());
        let paths = Paths::new(root.path());
        let zip = archive_for(1);
        assert!(install(&paths, &mut inventory, &zip).unwrap());
        if variant == 0 {
            fs::create_dir(paths.live.join("levels/nested/empty")).unwrap();
        } else {
            fs::remove_dir_all(&paths.live).unwrap();
            fs::create_dir(&paths.live).unwrap();
            fs::write(paths.live.join("operator.txt"), "keep").unwrap();
        }
        let changed = tree_digest(&paths.live).unwrap();
        let next = archive_for(2);
        assert!(plan(&paths, &inventory, &sha(&next)).unwrap());
        assert!(install(&paths, &mut inventory, &next).unwrap());
        assert_version(&paths, 2);
        let kept = kept(root.path());
        assert_eq!(kept.len(), 1);
        assert_eq!(tree_digest(&kept[0]).unwrap(), changed);
    }
}

#[cfg(unix)]
#[test]
fn extension_never_follows_nested_symlink_in_owned_tree() {
    let root = ScratchDir::new("ck-extension-nested-link");
    let mut inventory = inventory(root.path());
    let paths = Paths::new(root.path());
    let zip = archive_for(1);
    assert!(install(&paths, &mut inventory, &zip).unwrap());
    let link = Path::new("levels/nested/link");
    std::os::unix::fs::symlink(root.path(), paths.live.join(link)).unwrap();
    assert!(install(&paths, &mut inventory, &zip).unwrap());
    assert_version(&paths, 1);
    let kept = kept(root.path());
    assert_eq!(fs::read_link(kept[0].join(link)).unwrap(), root.path());
}

#[cfg(feature = "test-support")]
#[test]
fn child_extension_checkpoint() {
    let Some(root) = std::env::var_os("CK_MODULE_STEP_TEST_ROOT").map(PathBuf::from) else {
        return;
    };
    let mut inventory = inventory(&root);
    let paths = Paths::new(&root);
    assert!(install(&paths, &mut inventory, &archive_for(2)).unwrap());
}

#[cfg(feature = "test-support")]
#[test]
fn process_restart_restores_pre_swap_and_rename_gap_and_adopts_published_tree() {
    use crate::setup::apply::module_steps_tests::crash_at;
    for (cut, seeded, expected) in [
        ("extension-zip-pending", false, None),
        ("extension-zip-pending", true, Some(1)),
        ("extension-old-renamed", true, Some(1)),
        ("extension-new-published", false, Some(2)),
        ("extension-new-published", true, Some(2)),
    ] {
        let root = ScratchDir::new("ck-extension-process-cut");
        let paths = Paths::new(root.path());
        if seeded {
            assert!(install(&paths, &mut inventory(root.path()), &archive_for(1)).unwrap());
        }
        crash_at(
            root.path(),
            concat!(module_path!(), "::child_extension_checkpoint"),
            cut,
            &[],
        );
        if cut == "extension-zip-pending" {
            fs::create_dir(&paths.new).unwrap();
            fs::write(paths.new.join("partial-file"), b"interrupted extraction").unwrap();
        }
        let mut rows = inventory(root.path());
        let before = Row::read(&paths, &rows).unwrap();
        assert!(before.pending_zip.is_some(), "{cut}");
        assert!(
            plan(&paths, &rows, &sha(&archive_for(expected.unwrap_or(2)))).unwrap(),
            "{cut}"
        );
        if expected == Some(2) {
            assert!(
                ensure_with(&paths, &mut rows, &sha(&archive_for(2)), |_| panic!(
                    "published digest needs no re-extract"
                ))
                .unwrap()
            );
        } else {
            recover(&paths, &mut rows).unwrap();
        }
        let after = Row::read(&paths, &rows).unwrap();
        assert!(
            after.pending_zip.is_none() && after.pending_tree.is_none(),
            "{cut}"
        );
        assert!(!paths.new.exists() && !paths.old.exists(), "{cut}");
        if let Some(version) = expected {
            assert_version(&paths, version);
            assert_eq!(after.tree, tree_digest(&paths.live).unwrap());
            assert_eq!(after.zip, Some(sha(&archive_for(version))));
        } else {
            assert!(!paths.live.exists());
            assert!(!rows.owns_path(KIND, &paths.live));
        }
    }
}
