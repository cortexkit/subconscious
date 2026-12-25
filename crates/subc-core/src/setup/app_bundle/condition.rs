//! Whether the app of an installed module is still what setup placed.

use serde_json::Value;

use super::{
    components, fs,
    module_app::{self, links_are_used},
    Inventory, Path, PathBuf,
};

/// The inventory field that holds the digest of a whole app. The row's `sha256`
/// covers only the program in it.
pub(in crate::setup) const TREE_DIGEST: &str = "bundle_sha256";

/// What is wrong with a module's app.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppDamage {
    /// The app, its program or the link to it is gone.
    Missing,
    /// Something in the app changed, or the program was taken out of it.
    Changed,
    /// The name in `bin/` is a link that setup didn't make.
    LinkedElsewhere,
}

/// The digest of the app that the program at `launch` lies in, or `None` for a
/// plain program.
pub(in crate::setup) fn placed_tree(launch: &Path) -> Result<Option<String>, String> {
    match module_app::linked_app(launch) {
        #[cfg(unix)]
        Some(installed) => crate::setup::install_journal::bundle::tree_digest(&installed.bundle),
        _ => Ok(None),
    }
}

/// Compare the program at `launch` with the inventory row that setup wrote for
/// it. `None` if its app is intact, or if it never was in one: then the digest
/// of the plain file tells everything.
pub(in crate::setup) fn damage(launch: &Path, row: &Value) -> Result<Option<AppDamage>, String> {
    let is_module = launch
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| module_app::module_program(name).is_some());
    if !links_are_used() || !is_module {
        return Ok(None);
    }
    let recorded = row.get(TREE_DIGEST).and_then(Value::as_str);
    let Some(installed) = module_app::linked_app(launch) else {
        return Ok(match fs::symlink_metadata(launch) {
            Ok(info) if info.is_symlink() => Some(AppDamage::LinkedElsewhere),
            Ok(_) => recorded.map(|_| AppDamage::Changed),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                recorded.map(|_| AppDamage::Missing)
            }
            Err(error) => return Err(format!("{}: {error}", launch.display())),
        });
    };
    if !fs::symlink_metadata(&installed.executable).is_ok_and(|info| info.is_file()) {
        return Ok(Some(AppDamage::Missing));
    }
    let unchanged = match recorded {
        Some(recorded) => placed_tree(launch)?.as_deref() == Some(recorded),
        None => true,
    };
    Ok((!unchanged).then_some(AppDamage::Changed))
}

/// An installed module whose app has to be repaired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DamagedApp {
    /// The name that `ck setup` takes.
    pub component: &'static str,
    pub name: &'static str,
    /// The program's name in `bin/`.
    pub path: PathBuf,
    pub damage: AppDamage,
}

/// The damaged apps of this computer's installation, for `ck doctor`.
pub fn damaged_apps() -> Result<Vec<DamagedApp>, String> {
    if !links_are_used() {
        return Ok(Vec::new());
    }
    damaged_in(&crate::setup::upgrade::load_current_inventory()?)
}

pub(in crate::setup) fn damaged_in(inventory: &Inventory) -> Result<Vec<DamagedApp>, String> {
    let mut damaged = Vec::new();
    for kind in components::OWNED_BINARY_KINDS {
        for path in inventory.paths_for_kind(kind) {
            let Some(row) = inventory.entry_for_path(kind, &path) else {
                continue;
            };
            let Some(program) = path
                .file_name()
                .and_then(|name| module_app::module_program(name.to_str()?))
            else {
                continue;
            };
            if let Some(damage) = damage(&path, row)? {
                damaged.push(DamagedApp {
                    component: program.component.label(),
                    name: program.component.person_name(),
                    path,
                    damage,
                });
            }
        }
    }
    damaged.sort_by(|a, b| a.path.cmp(&b.path));
    damaged.dedup();
    Ok(damaged)
}
