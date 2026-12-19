use super::Inventory;
use std::{fs, io, path::Path};

const RECEIPT: &str = "settings-receipt";
/// What a new install writes on every platform: the agent browser in its
/// automatic mode. The module finds and verifies Chrome itself and reports a
/// missing Chrome in its own browser status, so setup checks nothing first.
const CEREBELLUM_SETTINGS: &str = "{\"browser\":{\"mode\":\"automatic\"}}\n";

pub(super) fn present(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

pub(super) fn receipt(path: &Path, inventory: &mut Inventory) {
    inventory.record(RECEIPT, path, serde_json::Map::new());
}

pub(super) fn write(path: &Path, bytes: &[u8], inventory: &mut Inventory) -> Result<bool, String> {
    let created = inventory
        .transaction()
        .ok_or("settings write has no install transaction")?
        .write_create_only(path, bytes, 0o600)?;
    if created {
        receipt(path, inventory);
    }
    Ok(created)
}

pub(super) enum Plan {
    Write,
    Note(String),
    Skip,
}

/// Writes a missing settings file, leaves setup's own file alone, and notes a
/// file someone else put there, which setup never changes.
pub(super) fn plan(path: &Path, inventory: &Inventory) -> Result<Plan, String> {
    if present(path)? {
        return Ok(if inventory.owns_path(RECEIPT, path) {
            Plan::Skip
        } else {
            Plan::Note(left_as_is(path))
        });
    }
    Ok(Plan::Write)
}

pub(super) fn left_as_is(path: &Path) -> String {
    format!("{} left as it is", path.display())
}

pub(super) fn ensure_cerebellum(path: &Path, inventory: &mut Inventory) -> Result<String, String> {
    if present(path)? {
        return Ok(left_as_is(path));
    }
    Ok(write_report(
        path,
        write(path, CEREBELLUM_SETTINGS.as_bytes(), inventory)?,
    ))
}

fn write_report(path: &Path, created: bool) -> String {
    if created {
        format!("{}: ensured", path.display())
    } else {
        left_as_is(path)
    }
}
