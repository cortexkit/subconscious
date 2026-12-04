use std::os::unix::fs::symlink;
use std::process::Command;
use std::sync::mpsc;
use std::thread;

use super::*;

#[test]
fn paths_follow_xdg_data_home() {
    const CHILD: &str = "RELEASE_INDEX_PATHS_CHILD";
    if let Some(data_home) = std::env::var_os(CHILD) {
        let data_home = PathBuf::from(data_home);
        let paths = LinuxPaths::from_env().unwrap();
        assert_eq!(paths.data_directory(), data_home.join("cortexkit"));
        assert_eq!(
            paths.app_install_path(),
            data_home.join("cortexkit/apps/alfonso-desktop/alfonso-desktop")
        );
        assert_eq!(
            paths.release_index_dir(),
            data_home.join("cortexkit/release-index")
        );
        assert_eq!(
            current_path(&paths.release_index_dir()),
            data_home.join("cortexkit/release-index/current")
        );
        assert_eq!(
            paths.launcher_path(),
            data_home.join("applications/io.cortexkit.alfonso-desktop.desktop")
        );
        assert_eq!(paths.ck_path(), data_home.join("cortexkit/cmd/ck"));
        return;
    }
    for (xdg, expected) in [
        (Some("/test/data home"), "/test/data home"),
        (None, "/test/home/.local/share"),
        (Some(""), "/test/home/.local/share"),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "linux::tests::paths_follow_xdg_data_home"])
            .env(CHILD, expected)
            .env("HOME", "/test/home")
            .env_remove("XDG_DATA_HOME");
        if let Some(xdg) = xdg {
            command.env("XDG_DATA_HOME", xdg);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn floor_is_reserved_and_the_environment_obeys_test_support() {
    const CHILD: &str = "RELEASE_INDEX_FLOOR_CHILD";
    let floor = Version::new(1, 2, 3);
    assert_eq!(
        RESERVED_LINUX_RELEASE_FLOOR,
        Version::new(u64::MAX, u64::MAX, u64::MAX)
    );
    assert!(!meets_linux_release_floor(
        Some(&RESERVED_LINUX_RELEASE_FLOOR.to_string()),
        &RESERVED_LINUX_RELEASE_FLOOR
    ));
    assert!(!meets_linux_release_floor(None, &floor));
    assert!(!meets_linux_release_floor(Some("not-semver"), &floor));
    assert!(!meets_linux_release_floor(Some("1.2.3-rc.1"), &floor));
    assert!(meets_linux_release_floor(Some("1.2.3+build"), &floor));
    if let Some(case) = std::env::var_os(CHILD) {
        let expected = if cfg!(feature = "test-support") && case == "valid" {
            floor
        } else {
            LINUX_RELEASE_FLOOR
        };
        assert_eq!(linux_release_floor(), expected);
        return;
    }
    for (case, value) in [("valid", "1.2.3"), ("invalid", "not-semver")] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux::tests::floor_is_reserved_and_the_environment_obeys_test_support",
            ])
            .env(CHILD, case)
            .env("SUBC_TEST_LINUX_APP_FLOOR", value)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

// The installer uses a journal to perform this atomic swap and to restore the
// previous link on failure. Only the test writer swaps links without a journal.
fn swap(root: &Path, generation: &Path) {
    let pending = root.join("pending");
    symlink(generation, &pending).unwrap();
    fs::rename(pending, current_path(root)).unwrap();
}

fn stage(root: &Path, id: usize) -> PathBuf {
    stage_generation(
        root,
        format!("index {id}").as_bytes(),
        &format!("signature {id}"),
    )
    .unwrap()
}

fn publish(root: &Path, id: usize) -> PathBuf {
    let old = current_generation(root).ok();
    let next = stage(root, id);
    swap(root, &next);
    cleanup_generations(root, old.as_deref()).unwrap();
    next
}

fn assert_pair(pair: KeptPair, id: usize) {
    assert_eq!(pair.bytes, format!("index {id}").as_bytes());
    assert_eq!(pair.signature, format!("signature {id}"));
}

#[test]
fn kept_pair_staging_is_private_and_cleanup_retains_the_previous_generation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("release-index");
    let first = publish(&root, 0);
    let undone = stage(&root, 1);
    assert_pair(read_kept_pair(&root).unwrap(), 0);
    let staged = root.join(&undone);
    let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(staged.clone()), 0o700);
    assert_eq!(mode(staged.join(INDEX)), 0o600);
    assert_eq!(mode(staged.join(SIGNATURE)), 0o600);

    swap(&root, &undone);
    assert_pair(read_kept_pair(&root).unwrap(), 1);
    swap(&root, &first);
    let unrelated = root.join("other");
    fs::create_dir(&unrelated).unwrap();
    let next = publish(&root, 2);
    assert_pair(read_kept_pair(&root).unwrap(), 2);
    assert!(root.join(first).is_dir());
    assert!(root.join(next).is_dir());
    assert!(unrelated.is_dir());
    assert!(!staged.exists());
}

#[test]
fn kept_pair_missing_file_does_not_retry_the_same_generation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert_eq!(
        read_kept_pair(root).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    let generation = publish(root, 0);
    fs::remove_file(root.join(generation).join(SIGNATURE)).unwrap();
    let mut reads = 0;
    let result = read_with(root, || reads += 1);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert_eq!(reads, 1);
}

fn read_across_evictions(evictions: usize) -> io::Result<KeptPair> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut generation = publish(root, 0);
    thread::scope(|scope| {
        let (paused, pause) = mpsc::sync_channel(0);
        let (resume, resumed) = mpsc::sync_channel(0);
        let reader = scope.spawn(move || {
            let mut pauses_left = evictions;
            read_with(root, || {
                if pauses_left > 0 {
                    pauses_left -= 1;
                    // The reader has pinned the generation and consumed its index,
                    // but has not opened its signature yet.
                    paused.send(()).unwrap();
                    resumed.recv().unwrap();
                }
            })
        });
        for id in (1..=evictions * 2).step_by(2) {
            pause.recv().unwrap();
            publish(root, id);
            assert!(root.join(&generation).is_dir());
            let next = publish(root, id + 1);
            assert!(!root.join(&generation).exists());
            generation = next;
            resume.send(()).unwrap();
        }
        reader.join().unwrap()
    })
}

#[test]
fn kept_pair_retries_after_two_publications_evict_its_open_generation() {
    assert_pair(read_across_evictions(1).unwrap(), 2);
}

#[test]
fn kept_pair_retries_again_if_two_more_publications_evict_the_retry() {
    assert_pair(read_across_evictions(2).unwrap(), 4);
}

#[test]
fn kept_pair_reports_not_found_when_all_three_attempts_are_evicted() {
    assert_eq!(
        read_across_evictions(3).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn kept_pair_loop_has_no_failures_with_at_most_five_swaps_per_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut current = publish(root, 0);
    thread::scope(|scope| {
        let (start, rounds) = mpsc::sync_channel::<mpsc::Receiver<()>>(0);
        let (ack, complete) = mpsc::sync_channel(0);
        let reader = scope.spawn(move || {
            let (mut failed, mut mixed) = (0, 0);
            while let Ok(round) = rounds.recv() {
                loop {
                    match read_kept_pair(root) {
                        Ok(pair) => {
                            let index = String::from_utf8_lossy(&pair.bytes);
                            if !index
                                .strip_prefix("index ")
                                .is_some_and(|id| pair.signature == format!("signature {id}"))
                            {
                                mixed += 1;
                            }
                        }
                        Err(_) => failed += 1,
                    }
                    if round.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
                        break;
                    }
                    thread::yield_now();
                }
                if ack.send(()).is_err() {
                    break;
                }
            }
            (failed, mixed)
        });

        for round in 0..16 {
            let (done, active) = mpsc::channel();
            start.send(active).unwrap();
            let id = round * 4 + 1;
            let provisional = stage(root, id);
            swap(root, &provisional);
            swap(root, &current);
            publish(root, id + 1);
            publish(root, id + 2);
            current = publish(root, id + 3);
            // A read ends before the next round starts, including when the
            // reader is descheduled during all five swaps in this round.
            drop(done);
            complete.recv().unwrap();
        }
        drop(start);
        let (failed, mixed) = reader.join().unwrap();
        assert_eq!(failed, 0, "kept pair reads failed");
        assert_eq!(mixed, 0, "kept pair reads mixed two generations");
    });
}
