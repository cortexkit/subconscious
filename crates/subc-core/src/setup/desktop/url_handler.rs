//! Register Alfonso for this Windows user without taking over another program's registry key.

use std::{
    io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};
use winreg::{
    enums::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ},
    types::FromRegValue,
    RegKey,
};

use crate::setup::{
    install_journal::{Action, Step, Undo},
    inventory::Inventory,
    presentation,
};

const KEY: &str = r"Software\Classes\alfonso";
const TARGET: &str = r"HKCU\Software\Classes\alfonso";
const KIND: &str = "desktop-url-handler";
const URL_PROTOCOL: &str = "URL Protocol";
const COMMAND: &str = r"shell\open\command";

#[derive(Debug, PartialEq, Eq)]
enum Shape {
    Missing,
    // A partially applied journal step may have created only some of the path
    // or values. Do not treat it as an owned registration on ordinary setup.
    Known {
        marker: bool,
        command: Option<String>,
    },
    Foreign,
}

impl Shape {
    fn is_ours(&self, expected: &str) -> bool {
        matches!(self, Self::Known { marker: true, command: Some(actual) } if actual == expected)
    }

    fn can_restore(&self, expected: &str) -> bool {
        match self {
            Self::Missing => true,
            Self::Known { command, .. } => command.as_deref().is_none_or(|value| value == expected),
            Self::Foreign => false,
        }
    }

    fn may_install(&self, effective_handler: bool) -> bool {
        *self == Self::Missing && !effective_handler
    }
}

fn open(root: &RegKey, key: &str) -> io::Result<Option<RegKey>> {
    match root.open_subkey_with_flags(key, KEY_READ) {
        Ok(open) => Ok(Some(open)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn check_shape(user: &RegKey, key: &str) -> io::Result<Shape> {
    let Some(mut current) = open(user, key)? else {
        return Ok(Shape::Missing);
    };
    let mut marker = false;
    for (child, value) in [
        (Some("shell"), Some(URL_PROTOCOL)),
        (Some("open"), None),
        (Some("command"), None),
        (None, Some("")),
    ] {
        let mut command = None;
        for entry in current.enum_values() {
            let (name, raw) = entry?;
            if !value.is_some_and(|expected| name.eq_ignore_ascii_case(expected))
                || raw.vtype != REG_SZ
            {
                return Ok(Shape::Foreign);
            }
            let Ok(text) = String::from_reg_value(&raw) else {
                return Ok(Shape::Foreign);
            };
            if value == Some(URL_PROTOCOL) {
                if !text.is_empty() {
                    return Ok(Shape::Foreign);
                }
                marker = true;
            } else {
                command = Some(text);
            }
        }
        for existing in current.enum_keys() {
            if !child.is_some_and(|name| {
                existing
                    .as_ref()
                    .is_ok_and(|key| key.eq_ignore_ascii_case(name))
            }) {
                existing?;
                return Ok(Shape::Foreign);
            }
        }
        let Some(child) = child else {
            return Ok(Shape::Known { marker, command });
        };
        let Some(next) = open(&current, child)? else {
            return Ok(Shape::Known {
                marker,
                command: None,
            });
        };
        current = next;
    }
    unreachable!("the command is the last key")
}

fn machine_has_handler() -> io::Result<bool> {
    Ok(open(&RegKey::predef(HKEY_CLASSES_ROOT), "alfonso")?.is_some())
}

fn put(user: &RegKey, key: &str, command: &str) -> io::Result<()> {
    let (root, _) = user.create_subkey(key)?;
    root.set_value(URL_PROTOCOL, &"")?;
    let (open, _) = root.create_subkey(COMMAND)?;
    open.set_value("", &command)
}

fn erase(user: &RegKey, key: &str) -> io::Result<()> {
    // Clear only the two values we wrote and prune empty keys bottom up. A
    // foreign subkey must not be deleted even if added during the operation.
    for (suffix, value) in [
        (COMMAND, Some("")),
        (r"shell\open", None),
        ("shell", None),
        ("", Some(URL_PROTOCOL)),
    ] {
        let path = if suffix.is_empty() {
            key.to_owned()
        } else {
            format!(r"{key}\{suffix}")
        };
        let entry = match user.open_subkey_with_flags(&path, KEY_READ | KEY_WRITE) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(value) = value {
            match entry.delete_value(value) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if entry.enum_keys().next().transpose()?.is_none()
            && entry.enum_values().next().transpose()?.is_none()
        {
            drop(entry);
            user.delete_subkey(&path)?;
        }
    }
    Ok(())
}

fn current() -> Result<Shape, String> {
    check_shape(&RegKey::predef(HKEY_CURRENT_USER), KEY).map_err(registry_error)
}

fn registry_error(error: io::Error) -> String {
    format!("could not change the Alfonso link registration: {error}")
}

fn owned_command(launcher: &Path) -> Result<String, String> {
    let launcher = launcher
        .to_str()
        .filter(|text| !text.contains('"') && !text.chars().any(char::is_control))
        .filter(|_| launcher.is_absolute())
        .ok_or("the Alfonso launcher needs an absolute, quotable path")?;
    Ok(format!(r#""{launcher}" "%1""#))
}

pub(in crate::setup) fn register(inventory: &mut Inventory, launcher: &Path) -> Result<(), String> {
    let command = owned_command(launcher)?;
    let state = current()?;
    if !state.is_ours(&command) {
        if !state.may_install(machine_has_handler().map_err(registry_error)?) {
            presentation::log(
                "Alfonso: another program owns the link registration; leaving it alone.",
            );
            return Ok(());
        }
        change(inventory, &command, false)?;
    }
    inventory.record(
        KIND,
        Path::new(TARGET),
        Map::from_iter([("command".into(), Value::String(command))]),
    );
    Ok(())
}

pub(in crate::setup) fn unregister(inventory: &mut Inventory) -> Result<(), String> {
    let target = Path::new(TARGET);
    let Some(command) = inventory
        .entry_for_path(KIND, target)
        .and_then(|row| row.get("command")?.as_str())
        .map(str::to_owned)
    else {
        return Ok(());
    };
    if current()?.is_ours(&command) {
        change(inventory, &command, true)?;
    }
    inventory.remove_owned_path(KIND, target);
    Ok(())
}

fn change(inventory: &mut Inventory, command: &str, remove: bool) -> Result<(), String> {
    let journal = inventory
        .transaction()
        .ok_or("the link registration needs an install transaction")?
        .journal();
    let step = journal.prepare_local(Step {
        target: PathBuf::from(TARGET),
        action: Action::DesktopUrl {
            command: command.into(),
            remove,
        },
    })?;
    replay(journal.step(step))?;
    journal.done(step)
}

fn fields(step: &Step) -> Result<(&str, bool), String> {
    match &step.action {
        Action::DesktopUrl { command, remove } if step.target == Path::new(TARGET) => {
            Ok((command, *remove))
        }
        _ => Err("invalid Alfonso link registration step".into()),
    }
}

pub(in crate::setup) fn verify(step: &Step) -> Result<bool, String> {
    let (command, remove) = fields(step)?;
    let state = current()?;
    Ok(if remove {
        state == Shape::Missing
    } else {
        state.is_ours(command)
    })
}

pub(in crate::setup) fn can_replay(step: &Step) -> Result<bool, String> {
    let (command, remove) = fields(step)?;
    let state = current()?;
    Ok(if remove {
        state.is_ours(command)
    } else {
        state.may_install(machine_has_handler().map_err(registry_error)?)
    })
}

pub(in crate::setup) fn replay(step: &Step) -> Result<(), String> {
    let (command, remove) = fields(step)?;
    if !can_replay(step)? {
        return Err("the Alfonso link registration changed before it could be written".into());
    }
    let user = RegKey::predef(HKEY_CURRENT_USER);
    if remove {
        erase(&user, KEY)
    } else {
        put(&user, KEY, command)
    }
    .map_err(registry_error)
}

pub(in crate::setup) fn undo(step: &Step, phase: Undo) -> Result<(), String> {
    if phase != Undo::Restore {
        return Ok(());
    }
    let (command, remove) = fields(step)?;
    let state = current()?;
    if !state.can_restore(command) {
        // A new handler is not ours to overwrite, even during recovery.
        return Ok(());
    }
    let user = RegKey::predef(HKEY_CURRENT_USER);
    if remove {
        if !state.is_ours(command)
            && (state != Shape::Missing || !machine_has_handler().map_err(registry_error)?)
        {
            put(&user, KEY, command).map_err(registry_error)?;
        }
    } else if state != Shape::Missing {
        erase(&user, KEY).map_err(registry_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_link_registration_preserves_a_foreign_handler() {
        let expected =
            owned_command(Path::new(r"C:\Program Files\Alfonso\alfonso-launcher.exe")).unwrap();
        assert_eq!(
            expected,
            r#""C:\Program Files\Alfonso\alfonso-launcher.exe" "%1""#
        );
        assert!(Shape::Missing.may_install(false));
        assert!(!Shape::Missing.may_install(true));
        let foreign = Shape::Known {
            marker: true,
            command: Some(r#""C:\Other\opener.exe" "%1""#.into()),
        };
        assert!(!foreign.may_install(false));
        assert!(!foreign.can_restore(&expected));
    }

    #[test]
    fn catalog_link_uninstall_removes_only_the_recorded_registration() {
        let command = r#""C:\Alfonso\alfonso-launcher.exe" "%1""#;
        let our_key = Shape::Known {
            marker: true,
            command: Some(command.into()),
        };
        assert!(our_key.is_ours(command));
        for state in [
            Shape::Missing,
            Shape::Foreign,
            Shape::Known {
                marker: false,
                command: Some(command.into()),
            },
            Shape::Known {
                marker: true,
                command: Some(r#""C:\Other\opener.exe" "%1""#.into()),
            },
        ] {
            assert!(!state.is_ours(command), "would remove {state:?}");
        }
    }
}
