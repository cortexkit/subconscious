//! Replaces a file with complete new contents.
//!
//! The contents go to a new file with a random name first. A fixed name would
//! let a link or a file left there decide where the bytes go and who can read
//! them.

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use cortexkit_lease::durable_replace;
use rand_core::{OsRng, TryRngCore as _};

/// Replaces `path` and flushes the file and its directory. Only the owner can
/// read the new file on Unix, unless `permissions` says otherwise.
pub fn replace_file(
    path: &Path,
    contents: &[u8],
    permissions: Option<fs::Permissions>,
) -> io::Result<()> {
    let temporary = temporary_name(path)?;
    let mut file = create_private(&temporary)?;
    // From here on the file is ours, so every failure removes it.
    let result = (|| {
        file.write_all(contents)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        drop(file);
        durable_replace(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Removes what an interrupted replacement of `path` left behind, including the
/// fixed name that earlier versions used. It was never the real file.
pub fn remove_leftovers(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let name = name.to_string_lossy();
    let _ = fs::remove_file(dir.join(format!("{name}.tmp")));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let prefix = format!(".{name}.");
    for entry in entries.filter_map(Result::ok) {
        let is_leftover = entry
            .file_name()
            .to_str()
            .and_then(|entry| entry.strip_prefix(&prefix)?.strip_suffix(".tmp"))
            .is_some_and(|nonce| nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        if is_leftover {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn temporary_name(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("a replaced file has a name"))?
        .to_string_lossy();
    let mut nonce = [0; 16];
    OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(path.with_file_name(format!(".{name}.{:032x}.tmp", u128::from_ne_bytes(nonce))))
}

/// Fails if anything has this name already, even a link that leads nowhere.
fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_replacement_leaves_only_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.conf");
        for contents in [&b"first"[..], b"second"] {
            replace_file(&path, contents, None).unwrap();
            assert_eq!(fs::read(&path).unwrap(), contents);
            assert_eq!(names(dir.path()), ["server.conf"]);
        }
        assert_ne!(
            temporary_name(&path).unwrap(),
            temporary_name(&path).unwrap()
        );
    }

    #[test]
    fn an_existing_temporary_file_is_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("taken.tmp");
        fs::write(&path, "someone else's").unwrap();
        let error = create_private(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"someone else's");
    }

    #[test]
    fn a_failed_replacement_removes_its_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // A directory with an entry can't be replaced by a file.
        let path = dir.path().join("server.conf");
        fs::create_dir_all(path.join("entry")).unwrap();
        replace_file(&path, b"new", None).unwrap_err();
        assert_eq!(names(dir.path()), ["server.conf"]);
    }

    #[test]
    fn leftovers_of_one_file_are_removed_and_other_files_stay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("account.json");
        let unfinished = temporary_name(&path).unwrap();
        for leftover in [&unfinished, &dir.path().join("account.json.tmp")] {
            fs::write(leftover, "unfinished").unwrap();
        }
        let kept = [
            ".account.json.notes.tmp",
            ".own_users.json.00000000000000000000000000000000.tmp",
            "account.json",
        ];
        for name in kept {
            fs::write(dir.path().join(name), "kept").unwrap();
        }
        remove_leftovers(&path);
        assert_eq!(names(dir.path()), kept);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn a_link_at_the_temporary_name_is_not_followed() {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("link.tmp");
            for target in ["missing", "existing"] {
                let target = dir.path().join(target);
                if target.ends_with("existing") {
                    fs::write(&target, "untouched").unwrap();
                }
                symlink(&target, &link).unwrap();
                let error = create_private(&link).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
                fs::remove_file(&link).unwrap();
            }
            assert!(!dir.path().join("missing").exists());
            assert_eq!(fs::read(dir.path().join("existing")).unwrap(), b"untouched");
        }

        #[test]
        fn the_file_is_private_from_its_creation() {
            let dir = tempfile::tempdir().unwrap();
            let created = dir.path().join("created");
            create_private(&created).unwrap();
            assert_eq!(mode(&created), 0o600);
            let path = dir.path().join("server.conf");
            replace_file(&path, b"new", None).unwrap();
            assert_eq!(mode(&path), 0o600);
            replace_file(&path, b"new", Some(fs::Permissions::from_mode(0o640))).unwrap();
            assert_eq!(mode(&path), 0o640);
        }
    }
}
