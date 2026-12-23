use std::fs;
use std::path::PathBuf;

use super::*;
use crate::kept::{generation_names, stage_generation, swap_current};
use crate::tests::{fixture_key, sign};

fn signed_generation(root: &Path, name: &str, time: u64, digest: Option<&str>) {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema": 1,
        "channel": "stable",
        "generated_at_ms": time,
        "components": {
            "example": {
                "release": "v1",
                "assets": {"tool": {"any-target": {
                    "url": "https://example.com/tool",
                    "sha256": "archive-digest",
                    "executable_sha256": digest,
                }}}
            }
        }
    }))
    .unwrap();
    let signature = sign(&fixture_key(), &bytes);
    let random_name = stage_generation(root, &bytes, &signature).unwrap();
    fs::rename(root.join(random_name), root.join(name)).unwrap();
}

fn verify_fixture(bytes: &[u8], signature: &str) -> Result<ReleaseIndex, VerifyError> {
    crate::verify_and_parse_with_key(bytes, signature, &fixture_key().verifying_key().to_bytes())
}

fn assert_names(root: &Path, expected: &[&str]) {
    let mut actual = generation_names(root).unwrap();
    actual.sort();
    let mut expected = expected.iter().map(PathBuf::from).collect::<Vec<_>>();
    expected.sort();
    assert_eq!(actual, expected);
}

#[test]
fn retention_ranks_signed_times_and_breaks_cutoff_ties_by_name() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    // Neither creation order nor name order is recency order.
    for (name, time) in [
        ("gen-b", 20),
        ("gen-d", 90),
        ("gen-a", 20),
        ("gen-e", 60),
        ("gen-current", 0),
        ("gen-c", 19),
        ("gen-g", 70),
        ("gen-f", 80),
    ] {
        signed_generation(&root, name, time, None);
    }
    swap_current(&root, Path::new("gen-current")).unwrap();
    prune_with(
        &root,
        Some(&HashSet::new()),
        &HashSet::new(),
        verify_fixture,
    )
    .unwrap();
    assert_names(
        &root,
        &["gen-a", "gen-d", "gen-e", "gen-f", "gen-g", "gen-current"],
    );

    swap_current(&root, Path::new("gen-g")).unwrap();
    prune_with(
        &root,
        Some(&HashSet::new()),
        &HashSet::new(),
        verify_fixture,
    )
    .unwrap();
    assert_names(&root, &["gen-a", "gen-d", "gen-e", "gen-f", "gen-g"]);
}

#[test]
fn retention_pins_only_executable_digest_matches_and_removes_settled_failures() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    for time in 10..15 {
        signed_generation(&root, &format!("gen-{time}"), time, None);
    }
    signed_generation(&root, "gen-pinned", 2, Some("installed"));
    signed_generation(&root, "gen-unpinned", 1, Some("different"));
    signed_generation(&root, "gen-bad-signature", 100, Some("installed"));
    fs::write(root.join("gen-bad-signature/index.json.sig"), "bad").unwrap();
    fs::create_dir(root.join("gen-incomplete")).unwrap();
    fs::write(root.join("gen-wrong-kind"), "file").unwrap();
    fs::create_dir(root.join("unrelated")).unwrap();
    fs::create_dir(root.join("gen-current")).unwrap();
    swap_current(&root, Path::new("gen-current")).unwrap();

    let installed = HashSet::from(["installed".into(), "archive-digest".into()]);
    prune_with(&root, Some(&installed), &HashSet::new(), verify_fixture).unwrap();
    assert_names(
        &root,
        &[
            "gen-10",
            "gen-11",
            "gen-12",
            "gen-13",
            "gen-14",
            "gen-current",
            "gen-pinned",
        ],
    );
    assert!(root.join("unrelated").is_dir());
}

#[test]
fn retention_keeps_the_pair_that_a_waiting_download_names() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    for time in 10..15 {
        signed_generation(&root, &format!("gen-{time}"), time, None);
    }
    signed_generation(&root, "gen-waiting", 2, None);
    signed_generation(&root, "gen-other", 1, None);
    swap_current(&root, Path::new("gen-14")).unwrap();
    let read = |member| fs::read(root.join("gen-waiting").join(member)).unwrap();
    let pair = pair_digest(&read("index.json"), &read("index.json.sig"));

    let installed = HashSet::new();
    let keep = HashSet::from([pair]);
    prune_with(&root, Some(&installed), &keep, verify_fixture).unwrap();
    let newest = ["gen-10", "gen-11", "gen-12", "gen-13", "gen-14"];
    assert_names(&root, &[&newest[..], &["gen-waiting"]].concat());

    prune_with(&root, Some(&installed), &HashSet::new(), verify_fixture).unwrap();
    assert_names(&root, &newest);
}

#[test]
fn retention_defers_when_a_generation_or_inventory_cannot_be_read() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    for time in 10..15 {
        signed_generation(&root, &format!("gen-{time}"), time, None);
    }
    signed_generation(&root, "gen-unreadable", 1, None);
    fs::create_dir(root.join("gen-incomplete")).unwrap();
    swap_current(&root, Path::new("gen-14")).unwrap();

    prune_generations(&root, None).unwrap();
    assert!(root.join("gen-incomplete").is_dir());
    assert!(root.join("gen-unreadable").is_dir());

    prune_with_reader(&root, Some(&HashSet::new()), |dir, name| {
        if name == Path::new("gen-unreadable") {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
        }
        read_generation_at(dir, name, verify_fixture).map(|pair| (pair.index, false))
    })
    .unwrap();
    // One transient read stops the whole pass, even for a settled failure.
    assert!(root.join("gen-incomplete").is_dir());
    assert!(root.join("gen-unreadable").is_dir());

    prune_with(
        &root,
        Some(&HashSet::new()),
        &HashSet::new(),
        verify_fixture,
    )
    .unwrap();
    assert_names(&root, &["gen-10", "gen-11", "gen-12", "gen-13", "gen-14"]);
}

#[test]
fn retention_keeps_current_resolved_with_different_case() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let name = root.join("gen-mixedCase");
    let alias = Path::new("gen-MIXEDCASE");
    fs::create_dir_all(&name).unwrap();
    if !root.join(alias).exists() {
        // The filesystem is case-sensitive, so the spelling is not an alias.
        return;
    }
    swap_current(&root, alias).unwrap();
    prune_generations(&root, Some(&HashSet::new())).unwrap();
    assert!(name.is_dir());
}

#[cfg(windows)]
#[test]
fn retention_allows_swap_and_prune_while_a_windows_generation_reader_is_open() {
    use std::io::Read;

    use crate::kept::{current_generation, INDEX, SIGNATURE};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let old = stage_generation(&root, b"old-index", "old-signature").unwrap();
    let new = stage_generation(&root, b"new-index", "new-signature").unwrap();
    swap_current(&root, &old).unwrap();
    let dir = open_root(&root).unwrap();
    let generation = platform::open_generation(&dir, &old).unwrap();
    let mut index = platform::open_member(&generation, INDEX).unwrap();
    let mut signature = platform::open_member(&generation, SIGNATURE).unwrap();

    swap_current(&root, &new).unwrap();
    prune_generations(&root, Some(&HashSet::new())).unwrap();
    assert_eq!(current_generation(&root).unwrap(), new);
    assert!(root.join(&new).is_dir());

    for (reader, expected) in [(&mut index, "old-index"), (&mut signature, "old-signature")] {
        let mut contents = String::new();
        reader.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, expected);
    }
    drop((index, signature, generation));
    prune_generations(&root, Some(&HashSet::new())).unwrap();
    assert!(!root.join(old).exists());
}

#[cfg(windows)]
#[test]
fn retention_retries_a_sharing_failure_but_leaves_the_folder_for_the_next_run() {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let current = stage_generation(&root, b"unsigned", "unsigned").unwrap();
    let old = stage_generation(&root, b"unsigned", "unsigned").unwrap();
    swap_current(&root, &current).unwrap();
    let held = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(root.join(&old).join(super::super::INDEX))
        .unwrap();
    prune_generations(&root, Some(&HashSet::new())).unwrap();
    assert!(root.join(&old).is_dir());
    drop(held);
    prune_generations(&root, Some(&HashSet::new())).unwrap();
    assert!(!root.join(old).exists());
    assert!(root.join(current).is_dir());
}
