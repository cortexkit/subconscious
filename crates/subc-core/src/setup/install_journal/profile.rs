//! The shell profile stays user-owned. Setup only replaces the bytes delimited
//! by its own markers, and refuses an ambiguous or malformed block.

use super::{bootstrap, files, transaction::Transaction};
use crate::setup::path_entries::{Edit, PROFILE};
use serde_json::{Map, Value};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub(super) const BEGIN: &str = "# cortexkit-managed PATH begin";
pub(super) const END: &str = "# cortexkit-managed PATH end";

pub(in crate::setup) fn from_bootstrap(manifest: &Path, running: &Path) -> Result<(), String> {
    let Some(profile) = env::var_os("CK_BOOTSTRAP_PROFILE") else {
        return Ok(());
    };
    let fish = match env::var("CK_BOOTSTRAP_PROFILE_KIND").as_deref() {
        Ok("fish") => true,
        Ok("posix") => false,
        _ => return Err("refusal: bootstrap supplied an unknown shell profile kind".into()),
    };
    apply(manifest, running, &PathBuf::from(profile), fish)
}

fn apply(manifest: &Path, running: &Path, profile: &Path, fish: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let root = manifest
        .parent()
        .ok_or("installer manifest has no parent")?;
    let ck = bootstrap::destination(root);
    if !running
        .canonicalize()
        .ok()
        .zip(ck.canonicalize().ok())
        .is_some_and(|(running, ck)| running == ck)
    {
        return Err(format!(
            "refusal: bootstrap profile changes must run from {}",
            ck.display()
        ));
    }
    let path = resolve(profile)?;
    let mut inventory = bootstrap::read_inventory(manifest)?;
    let (before, mode) = read_profile(&path)?.unwrap_or_else(|| (Vec::new(), 0o600));
    let after = path_block(
        &before,
        ck.parent().expect("bootstrap command directory"),
        fish,
    )
    .map_err(|error| message(&path, error))?;
    let mut transaction = Transaction::begin(manifest)?;
    let steps = (|| {
        if after != before {
            transaction.write(&path, &after, mode)?;
        }
        inventory.record(
            PROFILE,
            &path,
            Map::from_iter([
                ("begin_marker".into(), Value::String(BEGIN.into())),
                ("end_marker".into(), Value::String(END.into())),
            ]),
        );

        let legacy = root.join("bin/ck");
        // A legacy path is eligible only inside our managed data directory,
        // never a shadowing ck elsewhere on PATH or outside a symlinked bin.
        if fs::symlink_metadata(root.join("bin")).is_ok_and(|info| info.is_dir())
            && fs::symlink_metadata(&legacy)
                .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
        {
            let tag = transaction.id().to_owned();
            let backup = legacy.with_file_name(format!("ck.retired-{tag}"));
            if fs::symlink_metadata(&backup).is_ok() {
                return Err(message(&backup, "retirement path already exists"));
            }
            let digest =
                files::digest(&legacy)?.ok_or_else(|| message(&legacy, "legacy ck disappeared"))?;
            transaction.replace(&backup, &legacy)?;
            transaction.remove(&legacy)?;
            for kind in crate::setup::components::OWNED_BINARY_KINDS {
                inventory.remove_owned_path(kind, &legacy);
            }
            inventory.record(
                "legacy-cli-retirement",
                &backup,
                Map::from_iter([
                    (
                        "original_path".into(),
                        Value::String(legacy.to_string_lossy().into_owned()),
                    ),
                    (
                        "backup_path".into(),
                        Value::String(backup.to_string_lossy().into_owned()),
                    ),
                    ("sha256".into(), Value::String(digest)),
                ]),
            );
        }
        Ok::<_, String>(())
    })();
    let mut recovery = bootstrap::FileRecovery;
    if let Err(error) = steps {
        if let Err(undo) = transaction.undo(&mut recovery) {
            return Err(format!("{error}; recovery stopped: {undo}"));
        }
        return Err(error);
    }
    transaction.commit(&inventory, &mut recovery)?;
    Ok(())
}

pub(in crate::setup) fn check(
    profile: &Path,
    command_dir: &Path,
    fish: bool,
) -> Result<(), String> {
    let path = resolve(profile)?;
    let before = match read_profile(&path)? {
        Some((bytes, _)) => bytes,
        None => match fs::symlink_metadata(profile) {
            // A dangling link is not a request to create its missing target.
            Ok(_) => return Err(message(profile, "not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(message(profile, error)),
        },
    };
    path_block(&before, command_dir, fish)
        .map(drop)
        .map_err(|error| message(&path, error))
}

fn read_profile(path: &Path) -> Result<Option<(Vec<u8>, u32)>, String> {
    use std::{io::Read as _, os::unix::fs::PermissionsExt as _};
    let mut file = match subc_os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(message(path, error)),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| message(path, error))?;
    let mode = file
        .metadata()
        .map_err(|error| message(path, error))?
        .permissions()
        .mode()
        & 0o777;
    Ok(Some((bytes, mode)))
}

fn resolve(path: &Path) -> Result<PathBuf, String> {
    let mut resolved = std::path::absolute(path).map_err(|error| message(path, error))?;
    for _ in 0..40 {
        match fs::read_link(&resolved) {
            Ok(link) if link.is_absolute() => resolved = link,
            Ok(link) => {
                resolved = resolved
                    .parent()
                    .ok_or_else(|| message(path, "profile has no parent"))?
                    .join(link)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(resolved)
            }
            Err(error) => return Err(message(path, error)),
        }
    }
    Err(message(path, "too many shell profile links"))
}

fn message(path: &Path, detail: impl std::fmt::Display) -> String {
    format!("refusal: bootstrap profile {}: {detail}", path.display())
}

pub(super) fn path_block(
    profile: &[u8],
    command_dir: &Path,
    fish: bool,
) -> Result<Vec<u8>, String> {
    let command = command(command_dir, fish).ok_or("command directory is not UTF-8")?;
    let adding = format!("{BEGIN}\n{command}\n{END}\n");
    let mut updated = Vec::new();
    if let Some(old) = marked_block(profile)? {
        updated.extend(&profile[..old.start]);
        updated.extend(adding.as_bytes());
        updated.extend(&profile[old.end..]);
    } else {
        updated.extend(profile);
        if !updated.is_empty() && !updated.ends_with(b"\n") {
            updated.push(b'\n');
        }
        updated.extend(adding.as_bytes());
    }
    Ok(updated)
}

fn marked_block(profile: &[u8]) -> Result<Option<std::ops::Range<usize>>, String> {
    let mut begin = None;
    let mut removal = None;
    let mut position = 0;
    for terminated in profile.split_inclusive(|&byte| byte == b'\n') {
        let line = line_text(terminated);
        let next = position + terminated.len();
        if line == BEGIN.as_bytes() {
            if begin.is_some() || removal.is_some() {
                return Err("malformed CortexKit PATH markers".into());
            }
            begin = Some(position);
        }
        if line == END.as_bytes() {
            let start = begin.take().ok_or("malformed CortexKit PATH markers")?;
            removal = Some(start..next);
        }
        position = next;
    }
    if begin.is_some() {
        return Err("malformed CortexKit PATH markers".into());
    }

    Ok(removal)
}

fn line_text(terminated: &[u8]) -> &[u8] {
    let line = terminated.strip_suffix(b"\n").unwrap_or(terminated);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn command(directory: &Path, fish: bool) -> Option<String> {
    let quoted = quote_path(directory.to_str()?, fish);
    Some(if fish {
        format!("set -gx PATH \"{quoted}\" $PATH")
    } else {
        format!("export PATH=\"{quoted}:$PATH\"")
    })
}

pub(in crate::setup) fn remove(profile: &Path, root: &Path) -> Edit {
    let attempt = || {
        if !profile.is_absolute() {
            return Err("the recorded shell file is not an absolute path".into());
        }
        let path = resolve(profile)?;
        let Some((before, mode)) = read_profile(&path)? else {
            return Ok(Edit::Absent);
        };
        let changed = || {
            Edit::Kept(format!(
                "Kept the CortexKit PATH block in {} because it changed.",
                profile.display()
            ))
        };
        let range = match marked_block(&before) {
            Ok(Some(range)) => range,
            Ok(None) => return Ok(Edit::Absent),
            Err(_) => return Ok(changed()),
        };
        let mut lines = before[range.clone()].split_inclusive(|&byte| byte == b'\n');
        let body = lines.nth(1).map(line_text);
        let expected = [root.join("cmd"), root.join("bin")]
            .into_iter()
            .flat_map(|dir| {
                [false, true]
                    .into_iter()
                    .filter_map(move |fish| command(&dir, fish))
            });
        // The first installers used $HOME literally, before they read XDG_DATA_HOME.
        let mut expected = expected.chain([
            "export PATH=\"$HOME/.local/share/cortexkit/bin:$PATH\"".into(),
            "set -gx PATH \"$HOME/.local/share/cortexkit/bin\" $PATH".into(),
        ]);
        if lines.count() != 1 || !expected.any(|command| body == Some(command.as_bytes())) {
            return Ok(changed());
        }
        // An atomic rename can replace a read-only file. Respect its mode instead.
        if mode & 0o222 == 0 {
            return Err("the file is read-only".into());
        }
        let after = [&before[..range.start], &before[range.end..]].concat();
        if read_profile(&path)?.as_ref() != Some(&(before, mode)) {
            return Ok(changed());
        }
        crate::setup::file_modes::write_atomic(&path, &after, mode, 0o7777)?;
        Ok::<_, String>(Edit::Removed)
    };
    attempt().unwrap_or_else(|error| {
        crate::setup::presentation::log(error);
        Edit::Kept(format!(
            "Could not edit {}. Remove the PATH line between '{BEGIN}' and '{END}'.",
            profile.display()
        ))
    })
}

fn quote_path(directory: &str, fish: bool) -> String {
    let mut quoted = String::new();
    for character in directory.chars() {
        if matches!(character, '\\' | '"' | '$') || (!fish && character == '`') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_only_the_owned_block_and_preserves_surrounding_bytes() {
        let old = [
            b"unchanged\r\n".as_slice(),
            format!("{BEGIN}\nold\n{END}\n").as_bytes(),
            b"non-UTF-8: \xff",
        ]
        .concat();
        let expected = [
            b"unchanged\r\n".as_slice(),
            format!("{BEGIN}\nexport PATH=\"/opt/\u{241f}\\$home:$PATH\"\n{END}\n").as_bytes(),
            b"non-UTF-8: \xff",
        ]
        .concat();
        assert_eq!(
            path_block(&old, Path::new("/opt/\u{241f}$home"), false).unwrap(),
            expected
        );
        assert_eq!(
            path_block(&expected, Path::new("/opt/\u{241f}$home"), false).unwrap(),
            expected
        );
    }

    #[test]
    fn refuses_missing_or_duplicate_markers() {
        for old in [
            format!("{BEGIN}\nunfinished"),
            format!("{END}\n"),
            format!("{BEGIN}\n{END}\n{BEGIN}\n{END}\n"),
        ] {
            assert!(path_block(old.as_bytes(), Path::new("/opt/bin"), true).is_err());
        }
    }

    #[test]
    fn profile_and_owned_legacy_retirement_commit_together() {
        use std::os::unix::fs::PermissionsExt as _;
        let fixture = cortexkit_test_support::ScratchDir::new("bootstrap-profile");
        let root = fs::canonicalize(fixture.path()).unwrap();
        let manifest = root.join("installer-manifest.json");
        let _lock =
            crate::setup::InstallHold::take(&manifest, "ck setup", std::time::Duration::ZERO)
                .unwrap();
        let ck = bootstrap::destination(&root);
        fs::create_dir(ck.parent().unwrap()).unwrap();
        fs::write(&ck, b"current executable").unwrap();
        let old = root.join("bin/ck");
        fs::create_dir(old.parent().unwrap()).unwrap();
        fs::write(&old, b"legacy executable").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
        let profile = root.join("actual-profile");
        fs::write(&profile, b"outside the installer's block\n").unwrap();
        let link = root.join(".bashrc");
        std::os::unix::fs::symlink("actual-profile", &link).unwrap();
        apply(&manifest, &ck, &link, false).unwrap();
        assert!(link.is_symlink());
        assert!(fs::read_to_string(&profile)
            .unwrap()
            .starts_with("outside the installer's block\n# cortexkit-managed PATH begin\n"));
        assert!(!old.exists());
        let owned = bootstrap::read_inventory(&manifest).unwrap();
        assert!(owned.owns_path("shell-profile-path", &profile));
        let [backup] = &owned.paths_for_kind("legacy-cli-retirement")[..] else {
            panic!("expected one retired legacy executable")
        };
        assert_eq!(fs::read(backup).unwrap(), b"legacy executable");
    }
}
