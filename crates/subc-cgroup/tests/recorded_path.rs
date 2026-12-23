#![cfg(target_os = "linux")]

use cortexkit_test_support::ScratchDir;
use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::Duration,
};
use subc_cgroup::{
    freeze_path, freeze_path_blocking, kill_path, prepare_at, FreezeOutcome, KillOutcome,
    Placement, ProcsOutcome, ThawOutcome,
};

fn fixture(label: &str) -> (ScratchDir, Placement, PathBuf) {
    let root = ScratchDir::new(label);
    fs::write(root.join("cgroup.procs"), "").unwrap();
    let placement = prepare_at(&root).unwrap().unwrap();
    let module = placement.module_path("owned").unwrap();
    (root, placement, module)
}

#[tokio::test]
async fn recorded_path_operations_never_create_missing_cgroups_or_interfaces() {
    let (_root, placement, module) = fixture("recorded-cgroup-missing");
    let absent = module.parent().unwrap().join("m-missing");
    for path in [&absent, &module] {
        let missing = path == &absent;
        assert!(matches!(kill_path(&placement, path), KillOutcome::NotPlaced) == missing);
        assert!(
            matches!(
                freeze_path(&placement, path, Duration::ZERO).await,
                FreezeOutcome::NotPlaced
            ) == missing
        );
        assert!(
            matches!(
                freeze_path_blocking(&placement, path, Duration::ZERO),
                FreezeOutcome::NotPlaced
            ) == missing
        );
    }
    assert!(
        !absent.exists(),
        "a recorded missing container must not be recreated"
    );
    for interface in ["cgroup.kill", "cgroup.freeze", "cgroup.events"] {
        assert!(
            !module.join(interface).exists(),
            "lookup must never manufacture a kernel interface"
        );
    }
    assert!(matches!(
        kill_path(&placement, &module),
        KillOutcome::Unsupported
    ));
    assert!(matches!(
        freeze_path_blocking(&placement, &module, Duration::ZERO),
        FreezeOutcome::Unsupported
    ));
    placement.remove_path(&absent).unwrap();
    placement.remove_path(&module).unwrap();
    placement.remove_path(&module).unwrap();
    assert!(!module.exists());
}

#[tokio::test]
async fn recorded_path_refuses_other_roots_dot_components_and_symlinks() {
    let (root, placement, module) = fixture("recorded-cgroup-root-guard");
    let outside = root.join("unrelated-container");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("cgroup.kill"), "untouched").unwrap();
    fs::write(outside.join("cgroup.freeze"), "untouched").unwrap();
    fs::write(outside.join("cgroup.events"), "frozen 1\n").unwrap();
    let modules = module.parent().unwrap();
    let escaped = modules.join("../unrelated-container");
    let link = modules.join("m-link");
    symlink(&outside, &link).unwrap();
    let inside_link = modules.join("m-inside-link");
    symlink(&module, &inside_link).unwrap();
    let noncanonical = PathBuf::from(format!("{}/./m-owned", modules.display()));
    for path in [
        &outside,
        &escaped,
        &link,
        &inside_link,
        &noncanonical,
        modules,
    ] {
        assert!(
            matches!(kill_path(&placement, path), KillOutcome::IoError { error, .. } if error.kind() == io::ErrorKind::InvalidInput),
            "must refuse {}",
            path.display()
        );
        assert!(
            matches!(freeze_path(&placement, path, Duration::ZERO).await, FreezeOutcome::IoError { error, .. } if error.kind() == io::ErrorKind::InvalidInput)
        );
        assert!(
            matches!(freeze_path_blocking(&placement, path, Duration::ZERO), FreezeOutcome::IoError { error, .. } if error.kind() == io::ErrorKind::InvalidInput)
        );
        assert_eq!(
            placement.remove_path(path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        fs::read_to_string(outside.join("cgroup.kill")).unwrap(),
        "untouched"
    );
    assert_eq!(
        fs::read_to_string(outside.join("cgroup.freeze")).unwrap(),
        "untouched"
    );
    assert!(outside.is_dir());
}

#[tokio::test]
async fn recorded_path_freeze_confirms_lists_and_thaws_in_async_and_blocking_cleanup() {
    let (_root, placement, module) = fixture("recorded-cgroup-freeze");
    fs::write(module.join("cgroup.kill"), "0").unwrap();
    fs::write(module.join("cgroup.freeze"), "0").unwrap();
    fs::write(module.join("cgroup.events"), "populated 1\nfrozen 1\n").unwrap();
    fs::write(module.join("cgroup.procs"), "42\n").unwrap();
    let child = module.join("child");
    fs::create_dir(&child).unwrap();
    fs::write(child.join("cgroup.procs"), "43\n").unwrap();
    assert_eq!(
        placement.existing_module_path(&module).unwrap(),
        Some(module.clone())
    );
    let FreezeOutcome::Frozen(frozen) = freeze_path(&placement, &module, Duration::ZERO).await
    else {
        panic!("must confirm the asynchronous freeze")
    };
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"1");
    assert!(matches!(frozen.processes(), ProcsOutcome::Listed(pids) if pids == [42, 43]));
    assert!(matches!(frozen.thaw(), ThawOutcome::Thawed));
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
    let blocking_placement = placement.clone();
    let blocking_module = module.clone();
    let outcome = std::thread::spawn(move || {
        freeze_path_blocking(&blocking_placement, &blocking_module, Duration::ZERO)
    })
    .join()
    .unwrap();
    assert!(matches!(outcome, FreezeOutcome::Frozen(_)));
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"1");
    drop(outcome);
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
    assert!(matches!(
        kill_path(&placement, &module),
        KillOutcome::Killed
    ));
    assert_eq!(fs::read(module.join("cgroup.kill")).unwrap(), b"1");
}

#[tokio::test]
async fn recorded_path_failed_freeze_always_releases_its_request() {
    let (_root, placement, module) = fixture("recorded-cgroup-failed-freeze");
    fs::write(module.join("cgroup.freeze"), "0").unwrap();
    fs::write(module.join("cgroup.events"), "frozen 0\n").unwrap();
    assert!(matches!(
        freeze_path(&placement, &module, Duration::ZERO).await,
        FreezeOutcome::TimedOut { .. }
    ));
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
    assert!(tokio::time::timeout(
        Duration::from_millis(5),
        freeze_path(&placement, &module, Duration::from_secs(60))
    )
    .await
    .is_err());
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
    assert!(matches!(
        freeze_path_blocking(&placement, &module, Duration::ZERO),
        FreezeOutcome::TimedOut { .. }
    ));
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
    fs::remove_file(module.join("cgroup.events")).unwrap();
    assert!(matches!(
        freeze_path(&placement, &module, Duration::ZERO).await,
        FreezeOutcome::IoError { .. }
    ));
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
    assert!(matches!(
        freeze_path_blocking(&placement, &module, Duration::ZERO),
        FreezeOutcome::IoError { .. }
    ));
    assert_eq!(fs::read(module.join("cgroup.freeze")).unwrap(), b"0");
}

#[test]
fn outside_path_reports_only_a_missing_folder_as_gone() {
    let (root, placement, module) = fixture("outside-cgroup-gone");
    let old_unit = root.join("old.service");
    let recorded = old_unit.join("subc-modules/m-owned");
    // Neither the unit's folder nor anything below it exists.
    assert!(placement.outside_path_is_gone(&recorded).unwrap());
    fs::create_dir_all(&recorded).unwrap();
    fs::write(recorded.join("cgroup.kill"), "untouched").unwrap();
    assert!(!placement.outside_path_is_gone(&recorded).unwrap());
    assert_eq!(
        fs::read_to_string(recorded.join("cgroup.kill")).unwrap(),
        "untouched"
    );
    // Only the last folder is missing.
    assert!(placement
        .outside_path_is_gone(&old_unit.join("subc-modules/m-other"))
        .unwrap());
    // This placement's own folders, and the folders that contain them.
    let modules = module.parent().unwrap();
    for path in [&module, &modules.join("m-missing"), modules, &root] {
        assert!(
            placement.outside_path_is_gone(path).is_err(),
            "{}",
            path.display()
        );
    }
}

#[test]
fn outside_path_refuses_every_lookup_that_is_not_a_plain_missing_folder() {
    let (root, placement, _module) = fixture("outside-cgroup-refused");
    let real = root.join("real.service");
    fs::create_dir(&real).unwrap();
    let link = root.join("link.service");
    symlink(&real, &link).unwrap();
    let dangling = root.join("dangling.service");
    symlink(root.join("nowhere"), &dangling).unwrap();
    let file = root.join("file.service");
    fs::write(&file, "").unwrap();
    let base = root.display();
    for path in [
        // A symlink on the way, and as the last part.
        link.join("m-owned"),
        dangling.clone(),
        // Not a folder.
        file.join("m-owned"),
        // Not a plain absolute path.
        PathBuf::from("old.service/m-owned"),
        PathBuf::from(format!("{base}/old.service/../m-owned")),
        PathBuf::from(format!("{base}/./old.service/m-owned")),
        PathBuf::from(format!("{base}//old.service/m-owned")),
        PathBuf::from(format!("{base}/old.service/")),
        // Another file system.
        PathBuf::from("/proc/no-such-unit.service/m-owned"),
        // Too long to look up, which is not the same as missing.
        root.join("n".repeat(300)),
    ] {
        let error = placement
            .outside_path_is_gone(&path)
            .expect_err(&format!("must refuse {}", path.display()));
        assert_ne!(error.kind(), io::ErrorKind::NotFound, "{}", path.display());
    }
}

#[test]
fn a_program_without_a_placement_can_tell_that_a_cgroup_is_gone() {
    let mount = Path::new("/sys/fs/cgroup");
    if !mount.join("cgroup.controllers").is_file() {
        eprintln!("SKIP: no cgroup v2 at /sys/fs/cgroup");
        return;
    }
    let gone = mount.join("subc-no-such.service/subc-modules/m-one");
    assert!(subc_cgroup::recorded_path_is_gone(&gone).unwrap());
    assert!(!subc_cgroup::recorded_path_is_gone(mount).unwrap());
    // A missing folder anywhere else proves nothing about processes, and
    // neither does a file, a relative path or one with dots.
    for path in [
        "/tmp/subc-no-such.service",
        "/sys/fs/cgroup/cgroup.controllers",
        "/sys/fs/cgroup/../cgroup/subc-no-such.service",
        "/sys/fs/cgroup/./subc-no-such.service",
        "sys/fs/cgroup/subc-no-such.service",
    ] {
        assert!(
            subc_cgroup::recorded_path_is_gone(Path::new(path)).is_err(),
            "{path}"
        );
    }
}
