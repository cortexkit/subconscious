use super::{bootstrap, files, transaction::Transaction, Action, Step, Undo, UserPath};
use crate::setup::path_entries::{Edit, REGISTRY};
use serde_json::{Map, Value};
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use subc_os::user_path::{read_user_path, write_user_path, UserPathValue};

const TARGET: &str = r"HKCU\Environment\Path";

impl From<UserPathValue> for UserPath {
    fn from(value: UserPathValue) -> Self {
        let (expandable, text) = match value {
            UserPathValue::Literal(text) => (false, text),
            UserPathValue::Expandable(text) => (true, text),
        };
        Self {
            expandable,
            units: text.encode_wide().collect(),
        }
    }
}

/// A file that stands for the registry value in tests. The value belongs to the
/// whole account, and tests that install side by side would change it under each
/// other between two steps.
#[cfg(feature = "test-support")]
fn stand_in() -> Option<PathBuf> {
    std::env::var_os("CK_TEST_USER_PATH_FILE").map(PathBuf::from)
}

fn set(value: Option<&UserPath>) -> Result<(), String> {
    #[cfg(feature = "test-support")]
    if let Some(file) = stand_in() {
        let text = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        return std::fs::write(file, text).map_err(|error| error.to_string());
    }
    let value = value.map(|value| {
        let text = OsString::from_wide(&value.units);
        if value.expandable {
            UserPathValue::Expandable(text)
        } else {
            UserPathValue::Literal(text)
        }
    });
    write_user_path(value.as_ref())
        .map_err(|error| format!("could not write {TARGET}: {error}"))?;
    subc_os::user_path::broadcast_user_environment_change();
    Ok(())
}

fn read() -> Result<Option<UserPath>, String> {
    #[cfg(feature = "test-support")]
    if let Some(file) = stand_in() {
        return match std::fs::read(file) {
            Ok(text) => serde_json::from_slice(&text).map_err(|error| error.to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        };
    }
    read_user_path()
        .map(|value| value.map(Into::into))
        .map_err(|error| format!("could not read {TARGET}: {error}"))
}

pub(in crate::setup) fn from_bootstrap(manifest: &Path, running: &Path) -> Result<(), String> {
    if std::env::var_os("CK_BOOTSTRAP_WINDOWS_PATH").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return Ok(());
    }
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
            "refusal: bootstrap PATH changes must run from {}",
            ck.display()
        ));
    }
    let cmd = ck.parent().ok_or("installed ck has no command directory")?;
    let mut inventory = bootstrap::read_inventory(manifest)?;
    let mut transaction = Transaction::begin(manifest)?;
    let result = (|| {
        let before = read()?;
        let after = Some(prepend(cmd, before.as_ref())?);
        if before != after {
            let index = transaction.journal().prepare(Step {
                target: PathBuf::from(TARGET),
                action: Action::UserPath { before, after },
            })?;
            replay(transaction.journal().step(index))?;
            transaction.journal().done(index)?;
        }
        inventory.record(
            REGISTRY,
            cmd,
            Map::from_iter([
                (
                    "registry_key".into(),
                    Value::String(r"HKCU\Environment".into()),
                ),
                ("registry_value".into(), Value::String("Path".into())),
            ]),
        );
        retire_legacy_cli(root, &mut inventory, &mut transaction)
    })();
    let mut recovery = bootstrap::FileRecovery;
    if let Err(error) = result {
        if let Err(undo) = transaction.undo(&mut recovery) {
            return Err(format!("{error}; install recovery stopped: {undo}"));
        }
        return Err(error);
    }
    transaction.commit(&inventory, &mut recovery)?;
    Ok(())
}

fn retire_legacy_cli(
    root: &Path,
    inventory: &mut crate::setup::inventory::Inventory,
    transaction: &mut Transaction,
) -> Result<(), String> {
    let legacy = root.join("bin/ck.exe");
    if !std::fs::symlink_metadata(root.join("bin"))
        .is_ok_and(|data| data.is_dir() && !super::is_reparse_point(&data))
        || !std::fs::symlink_metadata(&legacy)
            .is_ok_and(|data| data.is_file() && !super::is_reparse_point(&data))
    {
        return Ok(());
    }
    let old = files::digest(&legacy)?.ok_or("legacy ck.exe disappeared")?;
    let backup = legacy.with_file_name(format!("ck.exe.retired-{}", transaction.journal().id()));
    if std::fs::symlink_metadata(&backup).is_ok() {
        return Err(format!("refusal: {} already exists", backup.display()));
    }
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
            ("sha256".into(), Value::String(old)),
        ]),
    );
    Ok(())
}

fn prepend(directory: &Path, old: Option<&UserPath>) -> Result<UserPath, String> {
    let command = directory
        .to_str()
        .ok_or("command directory is not Unicode")?;
    if command.contains([';', '"', '\0']) {
        return Err("command directory cannot be added to PATH".into());
    }
    let expandable = old.is_none_or(|old| old.expandable);
    if expandable && command.contains('%') {
        return Err(
            "command directory contains a percent sign that Windows would expand in PATH".into(),
        );
    }
    let normal = |value: &str| {
        value
            .trim()
            .trim_matches('"')
            .trim_end_matches(['/', '\\'])
            .replace('/', "\\")
            .to_lowercase()
    };
    let command_spelling = normal(command);
    let mut units: Vec<u16> = command.encode_utf16().collect();
    if let Some(old) = old {
        for entry in old.units.split(|&unit| unit == u16::from(b';')) {
            if normal(&String::from_utf16_lossy(entry)) == command_spelling {
                continue;
            }
            units.push(u16::from(b';'));
            units.extend_from_slice(entry);
        }
    }
    Ok(UserPath { expandable, units })
}

pub(in crate::setup) fn remove(directory: &Path, root: &Path) -> Edit {
    if directory != root.join("cmd") && directory != root.join("bin") {
        return Edit::Kept(format!(
            "Kept the user PATH entry for {} because it is outside the installation.",
            directory.display()
        ));
    }
    remove_entry(directory, read, |value| set(Some(value)))
}

fn remove_entry(
    directory: &Path,
    mut read: impl FnMut() -> Result<Option<UserPath>, String>,
    write: impl FnOnce(&UserPath) -> Result<(), String>,
) -> Edit {
    let attempt = || {
        let Some(before) = read()? else {
            return Ok(Edit::Absent);
        };
        let command = directory.as_os_str().encode_wide().collect::<Vec<_>>();
        let separator = u16::from(b';');
        let mut entries: Vec<_> = before.units.split(|&unit| unit == separator).collect();
        let mut exact = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| **entry == command);
        let Some((index, _)) = exact.next() else {
            return Ok(Edit::Absent);
        };
        // The installer writes one entry. Two identical entries cannot be
        // told apart, including after an interruption between edit and commit.
        if exact.next().is_some() {
            return Err("the user PATH contains duplicate entries for this folder".into());
        }
        entries.remove(index);
        let after = UserPath {
            expandable: before.expandable,
            units: entries.join(&separator),
        };
        if read()?.as_ref() != Some(&before) {
            return Err("the user PATH changed while uninstall was reading it".into());
        }
        write(&after)?;
        Ok::<_, String>(Edit::Removed)
    };
    attempt().unwrap_or_else(|error| {
        crate::setup::presentation::log(error);
        Edit::Kept(format!(
            "Could not update the Windows user PATH. Remove the entry for {} from your user PATH.",
            directory.display()
        ))
    })
}

fn states(step: &Step) -> Result<(&Option<UserPath>, &Option<UserPath>), String> {
    let Action::UserPath { before, after } = &step.action else {
        return Err("expected a Windows PATH step".into());
    };
    if step.target != Path::new(TARGET) {
        return Err(format!(
            "refusal: unsupported registry path {}",
            step.target.display()
        ));
    }
    Ok((before, after))
}

pub(in crate::setup) fn verify(step: &Step) -> Result<bool, String> {
    Ok(&read()? == states(step)?.1)
}

pub(in crate::setup) fn can_replay(step: &Step) -> Result<bool, String> {
    Ok(&read()? == states(step)?.0)
}

pub(in crate::setup) fn replay(step: &Step) -> Result<(), String> {
    if !can_replay(step)? {
        return Err(format!("refusal: {TARGET} changed after write-ahead"));
    }
    set(states(step)?.1.as_ref())
}

pub(in crate::setup) fn undo(step: &Step, phase: Undo) -> Result<(), String> {
    if phase != Undo::Restore {
        return Ok(());
    }
    let current = read()?;
    let (before, after) = states(step)?;
    if should_restore(&current, before, after)? {
        set(before.as_ref())?;
    }
    Ok(())
}

fn should_restore(
    current: &Option<UserPath>,
    before: &Option<UserPath>,
    after: &Option<UserPath>,
) -> Result<bool, String> {
    if current == before {
        return Ok(false);
    }
    if current == after {
        return Ok(true);
    }
    let describe = |value: &Option<UserPath>| {
        value.as_ref().map_or_else(
            || "absent".into(),
            |path| {
                let units = String::from_utf16(&path.units).map_or_else(
                    |_| format!("UTF-16 units {:04x?}", path.units),
                    |text| format!("{text:?}"),
                );
                format!(
                    "{} {units}",
                    if path.expandable {
                        "REG_EXPAND_SZ"
                    } else {
                        "REG_SZ"
                    }
                )
            },
        )
    };
    Err(format!("refusal: {TARGET} has an unexpected value: current {}, recorded before {}, recorded after {}. Save the current Path elsewhere, use the Windows Environment Variables editor to restore either recorded value and type (or remove the value if recorded as absent), then rerun the installer command", describe(current), describe(before), describe(after)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_removes_one_windows_entry_without_rewriting_the_other_units() {
        use std::cell::RefCell;

        let folder = Path::new(r"C:\Users\Jürgen\CortexKit\cmd");
        for expandable in [true, false] {
            let prefix: Vec<_> = r"C:\first;%USERPROFILE%\bin;;".encode_utf16().collect();
            let suffix: Vec<_> =
                r#";  "C:\space folder" ;"#.encode_utf16().chain([0xd800]).collect();
            let mut initial = prefix.clone();
            initial.extend(folder.as_os_str().encode_wide());
            initial.extend(&suffix);
            let path = RefCell::new(Some(UserPath {
                expandable,
                units: initial,
            }));
            let remove = || {
                remove_entry(
                    folder,
                    || Ok(path.borrow().clone()),
                    |new| {
                        *path.borrow_mut() = Some(new.clone());
                        Ok(())
                    },
                )
            };
            assert!(matches!(remove(), Edit::Removed));
            let expected = [prefix.as_slice(), &suffix[1..]].concat();
            assert_eq!(
                path.borrow().as_ref(),
                Some(&UserPath {
                    expandable,
                    units: expected
                })
            );
            assert!(matches!(remove(), Edit::Absent));
        }
    }

    #[test]
    fn uninstall_does_not_remove_an_ambiguous_or_differently_spelled_windows_entry() {
        let folder = Path::new(r"C:\CortexKit\cmd");
        let current = |text| {
            Some(UserPath::from(UserPathValue::Expandable(OsString::from(
                text,
            ))))
        };
        assert!(matches!(
            remove_entry(
                folder,
                || Ok(current(r"c:/cortexkit/cmd/")),
                |_| panic!("a person's entry must stay")
            ),
            Edit::Absent
        ));
        let twice = current(r"C:\CortexKit\cmd;C:\CortexKit\cmd");
        assert!(matches!(
            remove_entry(
                folder,
                || Ok(twice.clone()),
                |_| panic!("cannot tell which entry CortexKit wrote")
            ),
            Edit::Kept(_)
        ));
    }

    #[test]
    fn the_path_entry_keeps_every_letter() {
        let folder =
            "C:\\Users\\J\u{fc}rgen \u{142} \u{65e5}\u{672c}\\AppData\\Local\\cortexkit\\cmd";
        let old = UserPath {
            expandable: true,
            units: "C:\\Tools".encode_utf16().collect(),
        };
        let path = prepend(Path::new(folder), Some(&old)).unwrap();
        assert_eq!(
            String::from_utf16(&path.units).unwrap(),
            format!("{folder};C:\\Tools")
        );
        assert_eq!(prepend(Path::new(folder), Some(&path)).unwrap(), path);
    }

    #[test]
    fn windows_bootstrap_retires_only_the_legacy_cli_in_the_install_root() {
        use std::fs;
        let fixture = cortexkit_test_support::ScratchDir::new("legacy-cli-retirement");
        let root = fixture.join("install");
        let manifest = root.join("installer-manifest.json");
        let legacy = root.join("bin/ck.exe");
        let module = root.join("bin/ck-subc.exe");
        let public = bootstrap::destination(&root);
        let foreign = fixture.join("ck.exe");
        for (path, bytes) in [
            (&legacy, &b"legacy cli"[..]),
            (&module, b"module"),
            (&public, b"managed cli"),
            (&foreign, b"foreign cli"),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let mut inventory = bootstrap::read_inventory(&manifest).unwrap();
        inventory.record("managed-binary", &legacy, Map::new());
        let previous = files::digest(&legacy).unwrap().unwrap();
        let mut tx = Transaction::begin(&manifest).unwrap();
        retire_legacy_cli(&root, &mut inventory, &mut tx).unwrap();
        tx.commit(&inventory, &mut bootstrap::FileRecovery).unwrap();

        let inventory = bootstrap::read_inventory(&manifest).unwrap();
        let [backup] = &inventory.paths_for_kind("legacy-cli-retirement")[..] else {
            panic!("expected one recorded backup")
        };
        let row = inventory
            .entry_for_path("legacy-cli-retirement", backup)
            .unwrap();
        assert_eq!(row["original_path"], legacy.to_string_lossy().as_ref());
        assert_eq!(row["backup_path"], backup.to_string_lossy().as_ref());
        assert_eq!(row["sha256"], previous);
        assert!(backup.starts_with(root.join("bin")));
        assert_eq!(fs::read(backup).unwrap(), b"legacy cli");
        assert!(!legacy.exists() && !inventory.owns_path("managed-binary", &legacy));
        assert_eq!(fs::read(module).unwrap(), b"module");
        assert_eq!(fs::read(public).unwrap(), b"managed cli");
        assert_eq!(fs::read(foreign).unwrap(), b"foreign cli");
    }

    #[test]
    fn path_edit_preserves_registry_type_and_unrelated_entries() {
        let previous = UserPath::from(UserPathValue::Expandable(
            r"C:\tools;%USERPROFILE%\bin;c:/CK/;C:\space folder".into(),
        ));
        let result = prepend(Path::new(r"C:\ck"), Some(&previous)).unwrap();
        assert!(result.expandable);
        assert_eq!(
            String::from_utf16(&result.units).unwrap(),
            r"C:\ck;C:\tools;%USERPROFILE%\bin;C:\space folder"
        );
    }

    #[test]
    fn path_recovery_refusal_names_current_and_recorded_values_and_types() {
        let before = Some(UserPath::from(UserPathValue::Expandable(
            r"%USERPROFILE%\bin".into(),
        )));
        let after = Some(UserPath::from(UserPathValue::Literal(r"C:\tools".into())));
        let current = Some(UserPath::from(UserPathValue::Literal(
            r"C:\user-edit".into(),
        )));
        let error = should_restore(&current, &before, &after).unwrap_err();
        for expected in [
            TARGET,
            "current REG_SZ",
            "user-edit",
            "recorded before REG_EXPAND_SZ",
            "%USERPROFILE%",
            "recorded after REG_SZ",
            "tools",
            "rerun the installer command",
        ] {
            assert!(error.contains(expected), "missing {expected:?}: {error}");
        }
        assert!(should_restore(&after, &before, &after).unwrap());
        assert!(!should_restore(&before, &before, &after).unwrap());
    }
}
