use std::fs;

use super::*;

#[test]
fn writer_stages_privately_without_publishing() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let name = stage_generation(&root, b"index", "signature").unwrap();
    let generation = root.join(name);
    assert!(matches!(
        current_generation(&root),
        Err(ReadError::Settled(SettledError::CurrentAbsent))
    ));
    assert_eq!(fs::read(generation.join(INDEX)).unwrap(), b"index");
    assert_eq!(fs::read(generation.join(SIGNATURE)).unwrap(), b"signature");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(root), 0o700);
        assert_eq!(mode(generation.clone()), 0o700);
        assert_eq!(mode(generation.join(INDEX)), 0o600);
        assert_eq!(mode(generation.join(SIGNATURE)), 0o600);
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::verify_private_dir(&root).unwrap();
        subc_os::windows_acl::verify_private_dir(&generation).unwrap();
        for member in [INDEX, SIGNATURE] {
            let file = File::open(generation.join(member)).unwrap();
            subc_os::windows_acl::verify_owner_only(&file).unwrap();
        }
    }
}

#[cfg(windows)]
#[test]
fn writer_replaces_windows_legacy_symlinks() {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let old = stage_generation(&root, b"old", "old-sig").unwrap();
    let new = stage_generation(&root, b"new", "new-sig").unwrap();
    let pointer = current_path(&root);
    for (kind, directory) in [("file", false), ("directory", true)] {
        let result = if directory {
            symlink_dir(&old, &pointer)
        } else {
            symlink_file(&old, &pointer)
        };
        match result {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) => {
                eprintln!("legacy {kind} symlink test needs Windows symlink creation privileges");
                return;
            }
            Err(error) => panic!("create legacy {kind} symlink: {error}"),
        }
        assert_eq!(current_generation(&root).unwrap(), old);
        swap_current(&root, &new).unwrap_or_else(|error| panic!("replace {kind} symlink: {error}"));
        assert!(!fs::symlink_metadata(&pointer).unwrap().is_symlink());
        assert_eq!(current_generation(&root).unwrap(), new);
        fs::remove_file(&pointer).unwrap();
    }
    assert!(root.join(old).is_dir());
}

#[cfg(windows)]
#[test]
fn writer_propagates_a_persistent_windows_sharing_failure() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let old = stage_generation(&root, b"old", "old-sig").unwrap();
    let new = stage_generation(&root, b"new", "new-sig").unwrap();
    swap_current(&root, &old).unwrap();
    let dir = open_root(&root).unwrap();
    let mut held = platform::open_member(&dir, CURRENT).unwrap();
    drop(dir);

    let mut failures = Vec::new();
    let error = platform::swap_with_retry(&root, &new, |error| {
        failures.push(error.raw_os_error());
    })
    .unwrap_err();
    assert!(matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    ));
    assert_eq!(failures.len(), 6);
    assert_eq!(error.raw_os_error(), failures[5]);
    assert_eq!(current_generation(&root).unwrap(), old);
    let mut previous = String::new();
    held.read_to_string(&mut previous).unwrap();
    assert_eq!(Path::new(&previous), old);
}

#[cfg(windows)]
#[test]
fn writer_swaps_on_retry_after_a_windows_pointer_reader_closes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let old = stage_generation(&root, b"old", "old-sig").unwrap();
    let new = stage_generation(&root, b"new", "new-sig").unwrap();
    swap_current(&root, &old).unwrap();
    let dir = open_root(&root).unwrap();
    let mut held = Some(platform::open_member(&dir, CURRENT).unwrap());
    drop(dir);

    platform::swap_with_retry(&root, &new, |_| drop(held.take())).unwrap();
    assert!(
        held.is_none(),
        "the first rename should hit the held reader"
    );
    assert_eq!(current_generation(&root).unwrap(), new);
}

#[test]
fn writer_replaces_a_file_pointer_then_replaces_its_own_pointer() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    let first = stage_generation(&root, b"one", "sig-one").unwrap();
    let second = stage_generation(&root, b"two", "sig-two").unwrap();
    let pointer = current_path(&root);
    fs::write(&pointer, b"gen-old").unwrap();

    for (name, bytes, signature) in [(&first, b"one", "sig-one"), (&second, b"two", "sig-two")] {
        swap_current(&root, name).unwrap();
        #[cfg(unix)]
        assert_eq!(fs::read_link(&pointer).unwrap(), *name);
        #[cfg(windows)]
        assert_eq!(
            fs::read(&pointer).unwrap(),
            name.to_str().unwrap().as_bytes()
        );
        let (current, pair) = read_with(&root, || {}, || {}).unwrap();
        assert_eq!(current, *name);
        assert_eq!(&pair.bytes, bytes);
        assert_eq!(pair.signature, signature);
    }
    assert!(root.join(first).is_dir());
}

#[test]
fn writer_rejects_bad_names_without_touching_current() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let generation = stage_generation(root, b"index", "signature").unwrap();
    swap_current(root, &generation).unwrap();
    assert_eq!(
        swap_current(root, Path::new("../gen-other"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(current_generation(root).unwrap(), generation);
}
