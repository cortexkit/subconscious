use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::setup::{
    install_journal::{is_reparse_point, open_journal},
    known_digests,
    update_run::UpdateRun,
};

use super::{
    durable, entries,
    paths::{error_at, info},
};

pub fn file_info(path: &Path) -> Result<Option<fs::Metadata>, String> {
    let info = info(path)?;
    if info
        .as_ref()
        .is_some_and(|info| !info.is_file() || is_reparse_point(info))
    {
        return Err(error_at(path, "not a plain file"));
    }
    Ok(info)
}

/// Hash the bytes of a plain file without following a final symlink.
pub fn file_digest(path: &Path) -> Result<Option<String>, String> {
    digest_by(path, known_digests::read)
}

fn digest_by(
    path: &Path,
    hash: impl FnOnce(&Path, &mut fs::File) -> io::Result<String>,
) -> Result<Option<String>, String> {
    if file_info(path)?.is_none() {
        return Ok(None);
    }
    let mut file = subc_os::open_regular_nofollow(path).map_err(|error| error_at(path, error))?;
    hash(path, &mut file)
        .map(Some)
        .map_err(|error| error_at(path, error))
}

/// Digest the bundle tree, using the installer's digest on Unix.
#[cfg(unix)]
pub fn bundle_digest(path: &Path) -> Result<Option<String>, String> {
    crate::setup::install_journal::bundle::tree_digest(path)
}

#[cfg(windows)]
pub fn bundle_digest(path: &Path) -> Result<Option<String>, String> {
    if !super::paths::plain_dir(path)? {
        return Ok(None);
    }
    let mut digest = Sha256::new();
    hash_windows_tree(path, path, &mut digest)?;
    Ok(Some(format!("{:x}", digest.finalize())))
}

#[cfg(windows)]
fn hash_windows_tree(root: &Path, path: &Path, digest: &mut Sha256) -> Result<(), String> {
    use std::os::windows::{ffi::OsStrExt, fs::FileTypeExt};
    let put_path = |digest: &mut Sha256, path: &Path| {
        let units: Vec<_> = path.as_os_str().encode_wide().collect();
        digest.update((units.len() as u64).to_le_bytes());
        for unit in units {
            digest.update(unit.to_le_bytes());
        }
    };
    let metadata = fs::symlink_metadata(path).map_err(|error| error_at(path, error))?;
    put_path(digest, path.strip_prefix(root).expect("bundle descendant"));
    if metadata.file_type().is_symlink() {
        digest.update(if metadata.file_type().is_symlink_dir() {
            b"LD"
        } else {
            b"LF"
        });
        put_path(
            digest,
            &fs::read_link(path).map_err(|error| error_at(path, error))?,
        );
    } else if is_reparse_point(&metadata) {
        return Err(error_at(
            path,
            "bundle contains an unsupported reparse point",
        ));
    } else if metadata.is_dir() {
        digest.update(b"D");
        for entry in entries(path)? {
            hash_windows_tree(root, &entry, digest)?;
        }
    } else if metadata.is_file() {
        digest.update(b"F");
        digest.update(file_digest(path)?.ok_or_else(|| error_at(path, "bundle file disappeared"))?);
    } else {
        return Err(error_at(path, "bundle contains a special file"));
    }
    Ok(())
}

pub(crate) fn mode(metadata: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

pub(crate) fn tree_size(path: &Path) -> Result<u64, String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| error_at(path, error))?;
    if metadata.file_type().is_symlink() {
        return Ok(metadata.len());
    }
    if is_reparse_point(&metadata) {
        return Err(error_at(path, "unsupported reparse point"));
    }
    if metadata.is_dir() {
        entries(path)?.into_iter().try_fold(0_u64, |sum, entry| {
            Ok(sum.saturating_add(tree_size(&entry)?))
        })
    } else if metadata.is_file() {
        Ok(metadata.len())
    } else {
        Err(error_at(path, "not a plain file or directory"))
    }
}

pub(crate) fn require_space(path: &Path, needed: u64) -> Result<(), String> {
    #[cfg(test)]
    let supplied = SPACE.with(|space| space.get());
    #[cfg(not(test))]
    let supplied = None;
    let free = supplied
        .or_else(|| subc_os::host::disk_space(path).map(|usage| usage.free_bytes))
        .ok_or_else(|| error_at(path, "could not determine available space"))?;
    if free < needed {
        return Err(error_at(
            path,
            format!("not enough free space: need {needed} bytes, have {free}"),
        ));
    }
    Ok(())
}

pub(crate) fn copy_checked(source: &Path, copy: &Path) -> Result<String, String> {
    copy_checked_for_run(source, copy, None)
}

pub(crate) fn copy_checked_for_run(
    source: &Path,
    copy: &Path,
    run: Option<&UpdateRun>,
) -> Result<String, String> {
    let input = subc_os::open_regular_nofollow(source).map_err(|error| error_at(source, error))?;
    let mut staged = open_journal(copy, true).map_err(|error| error_at(copy, error))?;
    copy_until_stopped(input, &mut staged, run).map_err(|error| error_at(copy, error))?;
    #[cfg(test)]
    if TRUNCATE.with(|truncate| truncate.replace(false)) {
        staged.set_len(0).map_err(|error| error_at(copy, error))?;
    }
    durable::file(copy, &staged)?;
    drop(staged);
    durable::parent(copy)?;
    if run.is_some() {
        let hash = |path: &Path| {
            digest_by(path, |_, file| {
                let mut digest = Sha256::new();
                copy_until_stopped(file, &mut digest, run)?;
                Ok(format!("{:x}", digest.finalize()))
            })
        };
        return verify_copy(source, copy, hash, hash);
    }
    // An undo relies on the copy, so its bytes are read in any case. They must
    // match a source that this process may have read before.
    let source_digest = |path: &Path| digest_by(path, known_digests::recall);
    verify_copy(source, copy, source_digest, file_digest)
}

fn copy_until_stopped(
    mut input: impl Read,
    output: &mut impl io::Write,
    run: Option<&UpdateRun>,
) -> io::Result<u64> {
    let Some(run) = run else {
        return io::copy(&mut input, output);
    };
    struct Checked<'a, R>(R, &'a UpdateRun, std::time::Instant);
    impl<R: Read> Read for Checked<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let now = std::time::Instant::now();
            if now >= self.2 {
                self.1.check_stop().map_err(io::Error::other)?;
                self.2 = now + std::time::Duration::from_millis(50);
            }
            self.0.read(buf)
        }
    }
    io::copy(&mut Checked(input, run, std::time::Instant::now()), output)
}

/// Transfer an already-created snapshot if its filesystem supports the rename.
/// Hash the open file before publication and confirm the rename moved that file.
pub(crate) fn move_snapshot(
    source: &Path,
    destination: &Path,
) -> Result<Option<String>, durable::RenameError> {
    use durable::RenameError;

    let before = |error: io::Error| RenameError::before(error_at(source, error));
    let mut file = open_journal(source, false).map_err(before)?;
    let info = file.metadata().map_err(before)?;
    if !info.is_file() || is_reparse_point(&info) {
        return Err(RenameError::before(error_at(
            source,
            "not a plain snapshot file",
        )));
    }
    let identity = subc_os::retained_file_identity(&file).map_err(before)?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(before)?;
    durable::file(source, &file).map_err(RenameError::before)?;
    if !durable::try_rename_new(source, destination)? {
        return Ok(None);
    }
    let file = subc_os::open_regular_nofollow(destination)
        .map_err(|error| RenameError::after(error_at(destination, error)))?;
    let moved = subc_os::retained_file_identity(&file)
        .map_err(|error| RenameError::after(error_at(destination, error)))?;
    if identity != moved {
        return Err(RenameError::after(error_at(
            destination,
            "snapshot identity changed during rename",
        )));
    }
    Ok(Some(format!("{:x}", digest.finalize())))
}

pub(crate) fn bundle_copy_checked(source: &Path, copy: &Path) -> Result<String, String> {
    bundle_copy_checked_for_run(source, copy, None)
}

pub(crate) fn bundle_copy_checked_for_run(
    source: &Path,
    copy: &Path,
    run: Option<&UpdateRun>,
) -> Result<String, String> {
    copy_bundle(source, copy, run)?;
    sync_tree(copy)?;
    durable::parent(copy)?;
    verify_copy(source, copy, bundle_digest, bundle_digest)
}

fn verify_copy(
    source: &Path,
    copy: &Path,
    source_digest: impl Fn(&Path) -> Result<Option<String>, String>,
    digest: impl Fn(&Path) -> Result<Option<String>, String>,
) -> Result<String, String> {
    let expected = source_digest(source)?.ok_or_else(|| error_at(source, "source disappeared"))?;
    let actual = digest(copy)?;
    if Some(expected.as_str()) != actual.as_deref() {
        return Err(error_at(
            copy,
            format!(
                "saved copy digest {:?} does not match source digest {expected}",
                actual.as_deref().unwrap_or("absent")
            ),
        ));
    }
    Ok(expected)
}

#[cfg(unix)]
fn copy_bundle(source: &Path, copy: &Path, run: Option<&UpdateRun>) -> Result<(), String> {
    use std::process::Command;
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("/usr/bin/ditto");
        command.args(["--rsrc", "--extattr", "--acl"]);
        command
    };
    #[cfg(not(target_os = "macos"))]
    let mut command = {
        let mut command = Command::new("cp");
        command.args(["-RP", "--preserve=mode,timestamps,links,xattr", "--"]);
        command
    };
    command.arg(source).arg(copy);
    let result = if let Some(run) = run {
        copy_command(&mut command, run)
    } else {
        command.output()
    }
    .map_err(|error| error_at(copy, error))?;
    if !result.status.success() {
        return Err(error_at(
            copy,
            String::from_utf8_lossy(&result.stderr).trim(),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn copy_command(
    command: &mut std::process::Command,
    run: &UpdateRun,
) -> io::Result<std::process::Output> {
    use std::{process::Stdio, thread, time::Duration};
    run.check_stop().map_err(io::Error::other)?;
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stderr = child.stderr.take().expect("piped copy errors");
    thread::scope(|scope| {
        let errors = scope.spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).map(|_| bytes)
        });
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if let Err(stopped) = run.check_stop() {
                let _ = child.kill();
                child.wait()?;
                return Err(io::Error::other(stopped));
            }
            thread::sleep(Duration::from_millis(100));
        };
        Ok(std::process::Output {
            status,
            stderr: errors.join().expect("copy errors thread")?,
            stdout: Vec::new(),
        })
    })
}

#[cfg(windows)]
fn copy_bundle(source: &Path, copy: &Path, run: Option<&UpdateRun>) -> Result<(), String> {
    use std::os::windows::fs::{symlink_dir, symlink_file, FileTypeExt};
    let result = (|| -> io::Result<()> {
        if let Some(run) = run {
            run.check_stop().map_err(io::Error::other)?;
        }
        let metadata = fs::symlink_metadata(source)?;
        if metadata.file_type().is_symlink_dir() {
            symlink_dir(fs::read_link(source)?, copy)?;
        } else if metadata.file_type().is_symlink_file() {
            symlink_file(fs::read_link(source)?, copy)?;
        } else if is_reparse_point(&metadata) {
            return Err(io::Error::other("unsupported reparse point"));
        } else if metadata.is_dir() {
            fs::create_dir(copy)?;
            durable::parent(copy).map_err(io::Error::other)?;
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                copy_bundle(&entry.path(), &copy.join(entry.file_name()), run)
                    .map_err(io::Error::other)?;
            }
        } else if metadata.is_file() {
            if let Some(run) = run {
                let input = fs::File::open(source)?;
                let mut output = fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(copy)?;
                copy_until_stopped(input, &mut output, Some(run))?;
                output.set_permissions(metadata.permissions())?;
            } else {
                fs::copy(source, copy)?;
            }
        } else {
            return Err(io::Error::other("not a plain file or directory"));
        }
        Ok(())
    })();
    result.map_err(|error| error_at(copy, error))
}

fn sync_tree(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|error| error_at(path, error))?;
    if metadata.file_type().is_symlink() {
        return durable::parent(path);
    }
    if is_reparse_point(&metadata) {
        return Err(error_at(path, "unsupported reparse point"));
    }
    if metadata.is_dir() {
        for entry in entries(path)? {
            sync_tree(&entry)?;
        }
        // Every directory name, including one containing only links, matters.
        durable::parent(&path.join(".directory-sync"))?;
    } else if metadata.is_file() {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(path)
            .map_err(|error| error_at(path, error))?;
        durable::file(path, &file)?;
    } else {
        return Err(error_at(path, "not a plain file or directory"));
    }
    durable::parent(path)
}

/// The name of the file that says which format numbers a program must read for the data
/// beside it and below it.
pub(crate) const FLOOR_NAME: &str = "format-floor.json";
/// How far below a module's data folder, or below the folder of a database, a floor file can
/// lie, itself included. Without a limit, a folder with hundreds of thousands of small files
/// keeps a finished update waiting for minutes.
pub(crate) const FLOOR_DEPTH: usize = 4;

/// A folder with more subfolders than this holds one for each chat, job or upload.
/// Opening them all takes minutes where there's a lot of data, and no floor file
/// lies in them: a floor speaks for a store, not for one item.
const FLOOR_MANY: usize = 256;

/// The floor files below `tree`, whose own redirection is the caller's to refuse.
/// Below `tree` itself, the subfolders of a folder with very many aren't opened.
/// Symlinks and reparse points aren't followed.
pub(crate) fn floor_files(tree: &Path) -> Result<Vec<PathBuf>, String> {
    let mut floors = Vec::new();
    let mut directories = vec![(tree.to_owned(), 1)];
    while let Some((directory, depth)) = directories.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            // The module runs, and may clean up a folder while this looks through it.
            Err(error) if error.kind() == io::ErrorKind::NotFound && depth > 1 => continue,
            Err(error) => return Err(error_at(&directory, error)),
        };
        let mut below = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| error_at(&directory, error))?;
            // The folder's own listing says what an entry is. Only the few that count are
            // asked for more.
            let path = entry.path();
            let kind = entry.file_type().map_err(|error| error_at(&path, error))?;
            let is_floor = !kind.is_dir() && entry.file_name() == FLOOR_NAME;
            if !is_floor {
                if kind.is_dir() && depth < FLOOR_DEPTH {
                    below.push(path);
                }
                continue;
            }
            let Some(found) = info(&path)? else {
                return Err(error_at(&path, "floor file disappeared"));
            };
            if found.is_file() && !is_reparse_point(&found) {
                floors.push(path);
            }
        }
        if depth > 1 && below.len() > FLOOR_MANY {
            continue;
        }
        for path in below {
            // Windows' junctions show as folders in a listing.
            if info(&path)?.is_some_and(|found| found.is_dir() && !is_reparse_point(&found)) {
                directories.push((path, depth + 1));
            }
        }
    }
    floors.sort();
    Ok(floors)
}

/// The same, as paths from the folder of a database.
pub(crate) fn floor_paths(tree: &Path) -> Result<Vec<PathBuf>, String> {
    let inside = |path: PathBuf| {
        path.strip_prefix(tree)
            .expect("store descendant")
            .to_owned()
    };
    Ok(floor_files(tree)?.into_iter().map(inside).collect())
}

#[cfg(test)]
mod floor_tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn the_folders_of_very_many_items_are_not_opened() {
        let root = ScratchDir::new("floor-files-many");
        let (store, items) = (root.join("store"), root.join("chats"));
        for i in 0..=FLOOR_MANY {
            fs::create_dir_all(items.join(format!("item-{i}"))).unwrap();
        }
        fs::create_dir_all(&store).unwrap();
        for folder in [&store, &items, &items.join("item-7")] {
            fs::write(folder.join(FLOOR_NAME), "{}").unwrap();
        }
        let found = floor_paths(&root).unwrap();
        assert_eq!(
            found,
            [items.join(FLOOR_NAME), store.join(FLOOR_NAME)]
                .map(|path| { path.strip_prefix(&root).unwrap().to_owned() })
        );
        // One folder fewer, and all of them are looked through.
        fs::remove_dir(items.join("item-0")).unwrap();
        assert_eq!(floor_paths(&root).unwrap().len(), 3);
        // The data folder itself may hold as many as it likes.
        assert_eq!(floor_paths(&items).unwrap().len(), 2);
        fs::create_dir(items.join("item-0")).unwrap();
        assert_eq!(floor_paths(&items).unwrap().len(), 2);
    }

    #[test]
    fn floors_are_found_four_folders_deep_and_nothing_below_is_opened() {
        let root = ScratchDir::new("floor-files");
        let deep = root.join("one/two/three");
        fs::create_dir_all(deep.join("four/five")).unwrap();
        for folder in [
            root.to_path_buf(),
            root.join("one"),
            deep.clone(),
            deep.join("four"),
        ] {
            fs::write(folder.join(FLOOR_NAME), "{}").unwrap();
        }
        fs::write(deep.join("other.json"), "{}").unwrap();
        assert_eq!(
            floor_paths(&root).unwrap(),
            [
                FLOOR_NAME,
                "one/format-floor.json",
                "one/two/three/format-floor.json"
            ]
            .map(PathBuf::from)
        );
        // A folder that can't be opened there would stop the walk if it looked.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let closed = deep.join("four");
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
            let found = floor_paths(&root).map(|floors| floors.len());
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(found, Ok(3));
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static SPACE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    pub(crate) static TRUNCATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
