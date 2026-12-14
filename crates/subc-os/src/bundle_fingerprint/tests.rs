use super::*;
use cortexkit_test_support::ScratchDir;
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
    path::PathBuf,
    time::Duration,
};

const RESOURCE: &str = "Contents/Resources/index.html";

/// Kernels stamp ctime from a coarse clock (a few milliseconds on Linux), so
/// a change made within the same tick as the tree's creation could keep the
/// same ctime. Production code covers that with the racy-clean rule; these
/// tests wait out the tick instead.
fn next_tick() {
    std::thread::sleep(Duration::from_millis(50));
}

fn tree() -> (ScratchDir, PathBuf) {
    let root = ScratchDir::new("bundle-fingerprint");
    let bundle = root.join("Fixture.app");
    fs::create_dir_all(bundle.join("Contents/Resources/assets")).unwrap();
    fs::write(bundle.join("Contents/Info.plist"), "plist").unwrap();
    fs::write(bundle.join(RESOURCE), "resource").unwrap();
    fs::write(bundle.join("Contents/Resources/assets/a.bin"), "asset").unwrap();
    symlink("index.html", bundle.join("Contents/Resources/link")).unwrap();
    (root, bundle)
}

fn assert_detects(change: impl FnOnce(&Path)) {
    let (_root, bundle) = tree();
    let before = BundleFingerprint::take(&bundle).unwrap();
    assert_eq!(
        BundleFingerprint::take(&bundle).as_ref(),
        Some(&before),
        "an unchanged tree gives the same fingerprint"
    );
    next_tick();
    change(&bundle);
    assert_ne!(BundleFingerprint::take(&bundle).unwrap(), before);
}

#[test]
fn fingerprint_detects_same_size_rewrite_with_mtime_set_back() {
    assert_detects(|bundle| {
        let path = bundle.join(RESOURCE);
        let original = fs::metadata(&path).unwrap();
        fs::write(&path, "RESOURCE").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(original.modified().unwrap())
            .unwrap();
        let rewritten = fs::metadata(&path).unwrap();
        // Only the kernel-set ctime is left to show the change.
        assert_eq!(rewritten.len(), original.len());
        assert_eq!(rewritten.modified().unwrap(), original.modified().unwrap());
        assert_eq!(rewritten.ino(), original.ino());
        assert_ne!(
            (rewritten.ctime(), rewritten.ctime_nsec()),
            (original.ctime(), original.ctime_nsec())
        );
    });
}

#[test]
fn fingerprint_detects_file_replaced_by_rename() {
    assert_detects(|bundle| {
        let path = bundle.join(RESOURCE);
        let original = fs::metadata(&path).unwrap();
        let staged = bundle.join("Contents/Resources/staged");
        fs::write(&staged, "resource").unwrap();
        fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(original.modified().unwrap())
            .unwrap();
        fs::rename(&staged, &path).unwrap();
        assert_ne!(fs::metadata(&path).unwrap().ino(), original.ino());
    });
}

#[test]
fn fingerprint_detects_added_and_removed_files() {
    assert_detects(|bundle| fs::write(bundle.join("Contents/Resources/extra"), "").unwrap());
    assert_detects(|bundle| {
        fs::remove_file(bundle.join("Contents/Resources/assets/a.bin")).unwrap()
    });
}

#[test]
fn fingerprint_detects_retargeted_symlink_and_renamed_directory() {
    assert_detects(|bundle| {
        let link = bundle.join("Contents/Resources/link");
        fs::remove_file(&link).unwrap();
        symlink("assets/a.bin", &link).unwrap();
    });
    assert_detects(|bundle| {
        fs::rename(
            bundle.join("Contents/Resources/assets"),
            bundle.join("Contents/Resources/assetz"),
        )
        .unwrap();
    });
}

#[test]
fn fingerprint_is_bounded_and_refuses_a_linked_root() {
    let (root, bundle) = tree();
    let full = BundleFingerprint::take(&bundle).unwrap();
    // The root, Contents, Info.plist, Resources, index.html, assets, a.bin, link.
    assert_eq!(full.entries(), 8);
    assert_eq!(
        BundleFingerprint::take_bounded(&bundle, 8).as_ref(),
        Some(&full)
    );
    assert_eq!(BundleFingerprint::take_bounded(&bundle, 7), None);

    let linked = root.join("Linked.app");
    symlink(&bundle, &linked).unwrap();
    assert_eq!(BundleFingerprint::take(&linked), None);
    assert_eq!(BundleFingerprint::take(&bundle.join(RESOURCE)), None);

    let mut deep = bundle.join("Contents/Resources");
    for _ in 0..MAX_DEPTH {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    assert_eq!(BundleFingerprint::take(&bundle), None);
}

#[test]
fn fingerprint_reports_changes_since_an_instant() {
    let (_root, bundle) = tree();
    let fingerprint = BundleFingerprint::take(&bundle).unwrap();
    let now = SystemTime::now();
    assert!(fingerprint.changed_since(now - Duration::from_secs(60)));
    assert!(!fingerprint.changed_since(now + Duration::from_secs(60)));
}
