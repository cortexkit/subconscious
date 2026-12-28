//! PATH edits the installer records separately from the programs it places.

use super::{components::OWNED_BINARY_KINDS, install_journal::bootstrap, inventory::Inventory};
use serde_json::Value;
use std::{fs, io, path::Path};

pub(super) const PROFILE: &str = "shell-profile-path";
pub(super) const REGISTRY: &str = "user-path-registry";

pub(super) fn entry(row: &Value) -> Option<(&'static str, &Path, &Value)> {
    let kind = match row["kind"].as_str()? {
        PROFILE => PROFILE,
        REGISTRY => REGISTRY,
        _ => return None,
    };
    Some((kind, Path::new(row["path"].as_str()?), row))
}

pub(super) fn recorded(
    inventory: &Inventory,
) -> impl Iterator<Item = (&'static str, &Path, &Value)> {
    inventory.mutations().filter_map(entry)
}

pub(super) enum Edit {
    Absent,
    Removed,
    Kept(String),
}

/// Do this after the program removal commits. A failed edit cannot roll it
/// back, and the still-recorded rows let the next uninstall retry the edit.
pub(super) fn after_uninstall(inventory: &mut Inventory) -> Vec<String> {
    let rows: Vec<_> = recorded(inventory)
        .map(|(kind, path, _)| (kind, path.to_owned()))
        .collect();
    if rows.is_empty() {
        return Vec::new();
    }
    let Some(root) = inventory.manifest().parent() else {
        return Vec::new();
    };
    let ck = bootstrap::destination(root);
    let legacy = root.join("bin").join(ck.file_name().unwrap());
    let retained = OWNED_BINARY_KINDS
        .into_iter()
        .chain(["managed-link"])
        .any(|kind| {
            inventory
                .paths_for_kind(kind)
                .iter()
                .any(|path| path.file_name() == ck.file_name())
        });
    let absent = |path| matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound);
    if retained || !absent(&ck) || !absent(&legacy) {
        return Vec::new();
    }

    let mut notes = Vec::new();
    let mut done = Vec::new();
    let mut removed = false;
    for (kind, path) in rows {
        let edit = match kind {
            #[cfg(unix)]
            PROFILE => super::install_journal::profile::remove(&path, root),
            #[cfg(windows)]
            REGISTRY => super::install_journal::user_path::remove(&path, root),
            _ => continue,
        };
        match edit {
            Edit::Absent => done.push((kind, path)),
            Edit::Removed => {
                removed = true;
                done.push((kind, path));
            }
            Edit::Kept(note) => notes.push(note),
        }
    }
    if removed {
        notes.insert(0, "Removed CortexKit's PATH entry.".into());
    }
    if !done.is_empty() {
        let saved = inventory.start_transaction().and_then(|()| {
            for (kind, path) in done {
                inventory.remove_owned_path(kind, &path);
            }
            inventory.commit_transaction(&mut bootstrap::FileRecovery)
        });
        if let Err(error) = saved {
            super::presentation::log(error);
            notes.push("CortexKit could not save which PATH entries it checked. Run uninstall again to check them.".into());
        }
    }
    notes
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use serde_json::Map;
    use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

    const BEGIN: &str = "# cortexkit-managed PATH begin";
    const END: &str = "# cortexkit-managed PATH end";

    fn load(manifest: &Path) -> Inventory {
        Inventory::load_locked(manifest, "linux-x64", "test uninstall", Duration::ZERO).unwrap()
    }

    #[test]
    fn uninstall_removes_only_the_installer_lines_in_each_profile() {
        let fixture = ScratchDir::new("uninstall-profiles");
        let home = fs::canonicalize(fixture.path()).unwrap();
        let root = home.join("cortexkit");
        let manifest = root.join("installer-manifest.json");
        fs::create_dir(&root).unwrap();
        let mut inventory = load(&manifest);
        let posix = format!("export PATH=\"{}/cmd:$PATH\"", root.display());
        let fish = format!("set -gx PATH \"{}/cmd\" $PATH", root.display());
        let legacy = format!("export PATH=\"{}/bin:$PATH\"", root.display());
        let profiles = [
            (".zshrc", posix.as_str()),
            (".bashrc", posix.as_str()),
            (".bash_profile", legacy.as_str()),
            (".bash_login", legacy.as_str()),
            (
                ".profile",
                "export PATH=\"$HOME/.local/share/cortexkit/bin:$PATH\"",
            ),
            ("config.fish", fish.as_str()),
        ];
        let user_before = b"# user settings\r\nexport PATH=/other:$PATH\r\n";
        let user_after = b"# user settings: \xff\nlast line with no newline";
        for (name, line) in profiles {
            let profile = home.join(name);
            fs::write(
                &profile,
                [
                    user_before.as_slice(),
                    format!("{BEGIN}\r\n{line}\r\n{END}\r\n").as_bytes(),
                    user_after,
                ]
                .concat(),
            )
            .unwrap();
            fs::set_permissions(&profile, fs::Permissions::from_mode(0o640)).unwrap();
            inventory.record(PROFILE, &profile, Map::new());
        }
        // A released installer can record the shell link rather than its target.
        let target = home.join("dotfiles-zsh");
        let link = home.join(".zshrc");
        fs::rename(&link, &target).unwrap();
        std::os::unix::fs::symlink("dotfiles-zsh", &link).unwrap();
        inventory.save().unwrap();
        assert_eq!(
            after_uninstall(&mut inventory),
            ["Removed CortexKit's PATH entry."]
        );
        for (name, _) in profiles {
            let profile = home.join(name);
            assert_eq!(
                fs::read(&profile).unwrap(),
                [user_before.as_slice(), user_after].concat()
            );
            assert_eq!(
                fs::metadata(profile).unwrap().permissions().mode() & 0o7777,
                0o640
            );
        }
        assert_eq!(fs::read_link(link).unwrap(), Path::new("dotfiles-zsh"));
        assert!(fs::read(&target).unwrap().ends_with(user_after));
        drop(inventory);
        let mut inventory = load(&manifest);
        assert_eq!(recorded(&inventory).count(), 0);
        assert!(after_uninstall(&mut inventory).is_empty());
    }

    #[test]
    fn uninstall_keeps_modified_blocks_and_retries_an_unwritable_file() {
        let fixture = ScratchDir::new("uninstall-kept-profile");
        let root = fs::canonicalize(fixture.path()).unwrap();
        let manifest = root.join("installer-manifest.json");
        let mut inventory = load(&manifest);
        let unmarked = root.join("unmarked");
        let changed = root.join("changed");
        let malformed = root.join("malformed");
        let locked = root.join("locked");
        let line = format!("export PATH=\"{}/cmd:$PATH\"", root.display());
        let modified = format!("{BEGIN}\n{line}\n# edited by the user\n{END}\n");
        let incomplete = format!("{BEGIN}\n{line}\n");
        let installed = format!("{BEGIN}\n{line}\n{END}\n");
        for (path, text) in [
            (&unmarked, &line),
            (&changed, &modified),
            (&malformed, &incomplete),
            (&locked, &installed),
        ] {
            fs::write(path, text).unwrap();
            inventory.record(PROFILE, path, Map::new());
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).unwrap();
        inventory.save().unwrap();
        let notes = after_uninstall(&mut inventory);
        for (path, text) in [
            (&unmarked, &line),
            (&changed, &modified),
            (&malformed, &incomplete),
            (&locked, &installed),
        ] {
            assert_eq!(&fs::read_to_string(path).unwrap(), text);
        }
        assert!(notes
            .iter()
            .any(|note| note.contains(&*changed.to_string_lossy())
                && note.contains("because it changed")));
        assert!(notes
            .iter()
            .any(|note| note.contains(&*malformed.to_string_lossy())
                && note.contains("because it changed")));
        assert!(notes
            .iter()
            .any(|note| note.contains(&*locked.to_string_lossy())
                && note.contains("Remove the PATH line")
                && note.contains(BEGIN)));
        drop(inventory);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        let mut inventory = load(&manifest);
        assert!(inventory.owns_path(PROFILE, &locked));
        assert!(after_uninstall(&mut inventory)
            .iter()
            .any(|note| note.starts_with("Removed")));
        assert_eq!(fs::read(&locked).unwrap(), b"");
        assert!(!inventory.owns_path(PROFILE, &locked));
    }

    #[test]
    fn uninstall_leaves_path_until_ck_is_gone_and_accepts_an_already_edited_file() {
        let fixture = ScratchDir::new("uninstall-path-after-cut");
        let root = fs::canonicalize(fixture.path()).unwrap();
        let manifest = root.join("installer-manifest.json");
        let mut inventory = load(&manifest);
        let ck = bootstrap::destination(&root);
        fs::create_dir(ck.parent().unwrap()).unwrap();
        fs::write(&ck, b"kept ck").unwrap();
        let profile = root.join(".bashrc");
        let installed = format!(
            "{BEGIN}\nexport PATH=\"{}/cmd:$PATH\"\n{END}\n",
            root.display()
        );
        fs::write(&profile, &installed).unwrap();
        inventory.record(PROFILE, &profile, Map::new());
        inventory.save().unwrap();
        assert!(after_uninstall(&mut inventory).is_empty());
        assert_eq!(fs::read_to_string(&profile).unwrap(), installed);
        assert!(inventory.owns_path(PROFILE, &profile));
        // Simulate an interruption after removing the program and profile lines, but
        // before the manifest recorded the completed profile edit.
        fs::remove_file(ck).unwrap();
        fs::write(&profile, b"user settings\n").unwrap();
        drop(inventory);
        let mut inventory = load(&manifest);
        assert!(after_uninstall(&mut inventory).is_empty());
        assert!(!inventory.owns_path(PROFILE, &profile));
        assert_eq!(fs::read(profile).unwrap(), b"user settings\n");
    }
}
