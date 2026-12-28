use super::*;

#[test]
fn a_checked_child_cannot_be_replaced_during_cleanup_descent() {
    let scratch = cortexkit_test_support::ScratchDir::new("restore-pinned-child");
    let path = scratch.join("known");
    let child = path.join("child");
    let other = scratch.join("other");
    crate::create_private_directory_exclusive(&path).unwrap();
    crate::create_private_directory_exclusive(&child).unwrap();
    crate::create_private_directory_exclusive(&other).unwrap();
    std::fs::write(child.join("old"), b"expired data").unwrap();
    let unrelated = other.join("outside");
    std::fs::write(&unrelated, b"unrelated data").unwrap();

    let root = crate::open_directory_nofollow_all(scratch.path()).unwrap();
    let volume = crate::retained_file_identity(&root)
        .unwrap()
        .volume_serial_number;
    let known = open(&root, OsStr::new("known"), volume, true).unwrap();
    walk(&known, volume, 0, false, &mut |_| {}).unwrap();
    let mut witnessed = false;
    walk(&known, volume, 0, true, &mut |name| {
        if name == "child" {
            witnessed = true;
            // A competing directory replacement has to take away this
            // name before it can put a junction at it.
            assert!(std::fs::rename(&child, scratch.join("replacement")).is_err());
        }
    })
    .unwrap();
    drop(known);
    assert!(witnessed);
    assert!(!path.exists());
    assert_eq!(std::fs::read(unrelated).unwrap(), b"unrelated data");
}
