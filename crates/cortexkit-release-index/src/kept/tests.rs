use std::fs;

use super::*;
use crate::tests::{fixture_key, sign};

#[cfg(unix)]
fn set_current(root: &Path, name: &Path) {
    std::os::unix::fs::symlink(name, current_path(root)).unwrap();
}

#[cfg(windows)]
fn set_current(root: &Path, name: &Path) {
    fs::write(current_path(root), name.to_str().unwrap()).unwrap();
}

fn staged(root: &Path) -> PathBuf {
    stage_generation(root, b"index", "signature").unwrap()
}

#[test]
fn kept_reader_classifies_missing_and_wrong_kind() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("release-index");
    for exists in [false, true] {
        if exists {
            fs::create_dir(&root).unwrap();
        }
        assert!(matches!(
            read_kept_pair(&root),
            Err(ReadError::Settled(SettledError::CurrentAbsent))
        ));
    }
    fs::create_dir(current_path(&root)).unwrap();
    assert!(matches!(
        read_kept_pair(&root),
        Err(ReadError::Settled(SettledError::WrongKind(CURRENT)))
    ));
    fs::remove_dir(current_path(&root)).unwrap();

    let name = Path::new("gen-missing");
    set_current(&root, name);
    assert!(matches!(
        read_kept_pair(&root),
        Err(ReadError::Settled(SettledError::IncompleteGeneration))
    ));
    fs::write(root.join(name), "not a directory").unwrap();
    assert!(matches!(
        read_kept_pair(&root),
        Err(ReadError::Settled(SettledError::WrongKind("generation")))
    ));
    fs::remove_file(root.join(name)).unwrap();
    fs::create_dir(root.join(name)).unwrap();
    for (member, other) in [(INDEX, SIGNATURE), (SIGNATURE, INDEX)] {
        fs::write(root.join(name).join(other), "text").unwrap();
        assert!(matches!(
            read_kept_pair(&root),
            Err(ReadError::Settled(SettledError::IncompleteGeneration))
        ));
        fs::create_dir(root.join(name).join(member)).unwrap();
        assert!(
            matches!(read_kept_pair(&root), Err(ReadError::Settled(SettledError::WrongKind(name))) if name == member)
        );
        fs::remove_dir(root.join(name).join(member)).unwrap();
        fs::remove_file(root.join(name).join(other)).unwrap();
    }
}

#[test]
fn kept_reader_checks_name_grammar_before_opening() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for name in ["gen-1", "gen-", "gen-æ"] {
        assert!(is_generation_name(Path::new(name)), "{name}");
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::create_dir(root.join("not-a-generation")).unwrap();
    let mut names = generation_names(root).unwrap();
    names.sort();
    assert_eq!(names, ["gen-", "gen-1", "gen-æ"].map(PathBuf::from));

    for name in [
        "gen-1/",
        "gen-1/child",
        "gen-1/..",
        "./gen-1",
        "../gen-1",
        "/gen-1",
        "other",
        ".",
        "..",
    ] {
        let name = Path::new(name);
        assert!(!is_generation_name(name), "{name:?}");
        set_current(root, name);
        assert!(matches!(
            read_kept_pair(root),
            Err(ReadError::Settled(SettledError::InvalidGenerationName))
        ));
        assert!(matches!(
            read_generation(root, name),
            Err(ReadError::Settled(SettledError::InvalidGenerationName))
        ));
        fs::remove_file(current_path(root)).unwrap();
    }
    assert!(!is_generation_name(Path::new("gen-\0")));
    #[cfg(windows)]
    for name in [
        r"gen-1\child",
        r"C:gen-1",
        r"gen-1:stream",
        "gen-1.",
        "gen-1 ",
    ] {
        assert!(!is_generation_name(Path::new(name)), "{name}");
    }
}

#[test]
fn kept_reader_reopens_a_missing_member_restored_before_retry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let name = staged(root);
    set_current(root, &name);
    let signature = root.join(&name).join(SIGNATURE);
    let mut reads = 0;
    let (observed, pair) = read_with(
        root,
        || {
            reads += 1;
            if reads == 1 {
                fs::remove_file(&signature).unwrap();
            }
        },
        || fs::write(&signature, "signature").unwrap(),
    )
    .unwrap();
    assert_eq!(reads, 2);
    assert_eq!(observed, name);
    assert_eq!(pair.bytes, b"index");
    assert_eq!(pair.signature, "signature");
}

#[test]
fn kept_reader_rejects_non_utf8_signature_and_failed_verification() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let name = staged(root);
    set_current(root, &name);
    assert!(matches!(
        read_kept_pair(root),
        Err(ReadError::Settled(SettledError::Verification(
            VerifyError::SignatureInvalid
        )))
    ));
    fs::write(root.join(name).join(SIGNATURE), [0xff]).unwrap();
    assert!(matches!(
        read_kept_pair(root),
        Err(ReadError::Settled(SettledError::SignatureNotUtf8(_)))
    ));
}

#[test]
fn kept_reader_distinguishes_omitted_and_malformed_floors() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let key = fixture_key();
    for (floor, expected) in [
        ("", Ok(None)),
        (r#", "min_version": "1.2.3""#, Ok(Some("1.2.3"))),
        (r#", "min_version": null"#, Err(())),
        (r#", "min_version": 3"#, Err(())),
        (r#", "min_version": true"#, Err(())),
        (r#", "min_version": {}"#, Err(())),
        (r#", "min_version": []"#, Err(())),
    ] {
        let bytes = format!(
            r#"{{"schema":1,"channel":"stable","generated_at_ms":0,"unknown":42,
            "components":{{"core":{{"release":"v1.2.3","unknown":true{floor}}}}}}}"#
        );
        let signature = sign(&key, bytes.as_bytes());
        let name = stage_generation(root, bytes.as_bytes(), &signature).unwrap();
        let pair = read_at(&open_root(root).unwrap(), &name, false, &mut || {}).unwrap();
        let result = verify_pair(name, pair.primary, |bytes, sig| {
            crate::verify_and_parse_with_key(bytes, sig, &key.verifying_key().to_bytes())
        });
        match expected {
            Ok(floor) => assert_eq!(
                result.unwrap().index.components["core"]
                    .min_version
                    .as_deref(),
                floor
            ),
            Err(()) => assert!(
                matches!(
                    result,
                    Err(ReadError::Settled(SettledError::Verification(
                        VerifyError::Malformed(_)
                    )))
                ),
                "present field {floor} was accepted"
            ),
        }
    }
}

#[test]
fn kept_reader_enforces_member_caps() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let name = staged(root);
    set_current(root, &name);
    let directory = root.join(name);
    let index = File::options()
        .write(true)
        .open(directory.join(INDEX))
        .unwrap();
    index.set_len(INDEX_LIMIT + 1).unwrap();
    drop(index);
    assert!(matches!(
        read_kept_pair(root),
        Err(ReadError::Settled(SettledError::Oversized(INDEX)))
    ));
    let index = File::options()
        .write(true)
        .open(directory.join(INDEX))
        .unwrap();
    index.set_len(INDEX_LIMIT).unwrap();
    drop(index);
    fs::write(
        directory.join(SIGNATURE),
        vec![b'a'; SIGNATURE_LIMIT as usize],
    )
    .unwrap();
    let (_, pair) = read_with(root, || {}, || {}).unwrap();
    assert_eq!(pair.bytes.len() as u64, INDEX_LIMIT);
    assert_eq!(pair.signature.len() as u64, SIGNATURE_LIMIT);
    drop(pair);
    fs::write(directory.join(INDEX), b"index").unwrap();
    fs::write(
        directory.join(SIGNATURE),
        vec![b'a'; SIGNATURE_LIMIT as usize + 1],
    )
    .unwrap();
    assert!(matches!(
        read_kept_pair(root),
        Err(ReadError::Settled(SettledError::Oversized(SIGNATURE)))
    ));
}

#[test]
fn kept_reader_bounds_stream_when_metadata_is_stale() {
    struct Count(usize);
    impl Read for Count {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0 += buf.len();
            assert!(self.0 <= 1025, "read more than limit+1 bytes");
            buf.fill(b'a');
            Ok(buf.len())
        }
    }
    let mut read = Count(0);
    assert!(matches!(
        read_bounded(&mut read, SIGNATURE, SIGNATURE_LIMIT),
        Err(ReadError::Settled(SettledError::Oversized(SIGNATURE)))
    ));
    assert_eq!(read.0, 1025);
}

#[test]
fn kept_reader_classifies_permission_errors_as_transient() {
    struct Denied;
    impl Read for Denied {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }
    }
    assert!(
        matches!(read_bounded(Denied, SIGNATURE, SIGNATURE_LIMIT), Err(ReadError::Transient(error)) if error.kind() == io::ErrorKind::PermissionDenied)
    );
}

#[cfg(unix)]
#[test]
fn kept_reader_does_not_follow_generation_or_member_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let name = staged(root);
    let alias = Path::new("gen-alias");
    std::os::unix::fs::symlink(&name, root.join(alias)).unwrap();
    set_current(root, alias);
    assert!(matches!(
        read_kept_pair(root),
        Err(ReadError::Settled(SettledError::WrongKind("generation")))
    ));
    fs::remove_file(current_path(root)).unwrap();
    set_current(root, &name);
    let dir = root.join(name);
    fs::rename(dir.join(INDEX), dir.join("actual")).unwrap();
    std::os::unix::fs::symlink("actual", dir.join(INDEX)).unwrap();
    assert!(matches!(
        read_kept_pair(root),
        Err(ReadError::Settled(SettledError::WrongKind(INDEX)))
    ));
}

#[cfg(windows)]
#[test]
fn kept_reader_enforces_windows_pointer_cap_and_whole_content() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let name = format!("gen-{}", "a".repeat(60));
    set_current(root, Path::new(&name));
    assert_eq!(current_generation(root).unwrap(), Path::new(&name));
    fs::write(current_path(root), format!("{name}b")).unwrap();
    assert!(matches!(
        current_generation(root),
        Err(ReadError::Settled(SettledError::Oversized(CURRENT)))
    ));
    for bad in [b"gen-1\r\n".as_slice(), b"gen-\xff", b"gen-1\0"] {
        fs::write(current_path(root), bad).unwrap();
        assert!(matches!(
            current_generation(root),
            Err(ReadError::Settled(SettledError::InvalidGenerationName))
        ));
    }
}

#[cfg(windows)]
#[test]
fn kept_reader_accepts_windows_legacy_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let generation = staged(root);
    let link = current_path(root);
    match std::os::windows::fs::symlink_dir(&generation, &link) {
        Ok(()) => {}
        Err(error) if error.raw_os_error() == Some(1314) => {
            // A standard user without Developer Mode cannot create the legacy
            // link. Such a user can still publish and read the file pointer.
            eprintln!("legacy symlink test needs Windows symlink creation privileges");
            return;
        }
        Err(error) => panic!("create legacy pointer: {error}"),
    }
    assert_eq!(current_generation(root).unwrap(), generation);
    let (_, pair) = read_with(root, || {}, || {}).unwrap();
    assert_eq!(pair.bytes, b"index");
    assert_eq!(pair.signature, "signature");
}
#[test]
fn pair_digest_fixed_vector() {
    let expected =
        hex_literal::hex!("edefd71b4ed72ff88915c097857321986ef28ac484067d75f7c53b642eaee7d0");
    assert_eq!(super::pair_digest(b"{\"x\":1}\n", b"ZXhhY3Q=\n"), expected);
    assert_ne!(
        super::pair_digest(b"a", b"bc"),
        super::pair_digest(b"ab", b"c")
    );
}
