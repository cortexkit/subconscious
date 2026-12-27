use std::{collections::BTreeMap, io::Read as _, path::Path};

use cortexkit_release_index::IndexComponent;
use serde::Deserialize;
use subc_control::restore::{manifest::RestoreMember, RestoreModuleFormats};

use crate::{
    config_gate::standard,
    program_digests::PROGRAM_DIGESTS,
    program_origin::{
        kept_lists::KeptLists,
        unstamped::{binary_name, listed_component, Listed},
    },
    supervise::{ModuleSpec, SupervisorHandle},
};

use super::{plan::InstalledRelease, Result, UNAVAILABLE};

const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_INVENTORY_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn installed_releases(
    supervisor: &SupervisorHandle,
    root: &Path,
    floor: u64,
) -> Result<BTreeMap<String, InstalledRelease>> {
    let lists = KeptLists::read(&root.join("release-index"));
    let target = cortexkit_release_index::current_target();
    let index = lists.restore_index(floor);
    supervisor
        .list()
        .into_iter()
        .map(|module| {
            let (spec, _) = module.configuration().map_err(|_| UNAVAILABLE)?;
            let standard = standard::module(&spec.module_id);
            let path = &spec.program;
            let search = index.zip(target).zip(binary_name(path));
            let release = if let Some(((index, target), binary)) = search {
                let listed = listed_component(index, target, binary, |_| true);
                match listed {
                    Listed::One(component, row)
                        if standard.map_or(spec.module_id == component, |entry| {
                            entry.component == component
                        }) =>
                    {
                        from_release(&spec, target, binary, row, &lists, floor)
                    }
                    Listed::None if standard.is_none() && !lists.can_check(path) => {
                        InstalledRelease::OtherMaker
                    }
                    Listed::None if lists.can_check(path) => InstalledRelease::Older,
                    _ => InstalledRelease::Unverified,
                }
            } else if standard.is_none() && !lists.can_check(path) {
                InstalledRelease::OtherMaker
            } else {
                InstalledRelease::Unverified
            };
            Ok((spec.module_id, release))
        })
        .collect()
}

fn from_release(
    spec: &ModuleSpec,
    target: &str,
    binary: &str,
    row: &IndexComponent,
    lists: &KeptLists,
    floor: u64,
) -> InstalledRelease {
    let Some(version) = row.version.clone() else {
        return InstalledRelease::Unverified;
    };
    let Some(expected) = row
        .assets
        .get(target)
        .and_then(|assets| assets.get(binary))
        .and_then(|asset| asset.executable_sha256.as_deref())
    else {
        return InstalledRelease::Unverified;
    };
    let Some(digest) = std::fs::File::open(&spec.program).ok().and_then(|file| {
        file.metadata()
            .ok()
            .filter(|metadata| metadata.is_file() && metadata.len() <= MAX_EXECUTABLE_BYTES)?;
        PROGRAM_DIGESTS
            .known_or_read(&file, MAX_EXECUTABLE_BYTES, &|| Ok(()))
            .ok()
            .map(|bytes| bytes.hex_digest())
    }) else {
        return InstalledRelease::Unverified;
    };
    if expected != digest {
        return InstalledRelease::Older;
    }
    // The launch check also refuses a withdrawn executable or an ambiguous
    // match (one executable with claims from two signed components).
    if spec.script.is_some() || lists.release(floor, &spec.program, &digest).is_none() {
        return InstalledRelease::Unverified;
    }
    let rules = match row.restore.as_deref() {
        Some(raw) => {
            let rules = serde_json::from_str(raw.get())
                .ok()
                .and_then(|value| RestoreMember::from_value(&value, &spec.module_id).ok());
            let Some(rules) = rules else {
                return InstalledRelease::Unverified;
            };
            Some(rules)
        }
        None => None,
    };
    InstalledRelease::Current { version, rules }
}

#[derive(Deserialize)]
struct Inventory {
    mutations: Vec<InventoryEntry>,
}

#[derive(Deserialize)]
struct InventoryEntry {
    kind: String,
    path: std::path::PathBuf,
    version: Option<String>,
    stores: Option<BTreeMap<String, u32>>,
    formats: Option<BTreeMap<String, u32>>,
}

pub(crate) fn installed_formats(
    supervisor: &SupervisorHandle,
    root: &Path,
) -> Result<Vec<RestoreModuleFormats>> {
    let path = root.join("installer-manifest.json");
    let file = match subc_os::open_regular_nofollow(&path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(Vec::new())
        }
        Err(_) => return Err(UNAVAILABLE),
    };
    let inventory: Inventory =
        serde_json::from_reader(file.take(MAX_INVENTORY_BYTES)).map_err(|_| UNAVAILABLE)?;
    let rows = inventory
        .mutations
        .into_iter()
        .filter(|row| matches!(row.kind.as_str(), "managed-binary" | "binary-placement"))
        .map(|row| (row.path.clone(), row))
        .collect::<BTreeMap<_, _>>();
    let mut result = Vec::new();
    for module in supervisor.list() {
        let (spec, _) = module.configuration().map_err(|_| UNAVAILABLE)?;
        if let Some(row) = rows.get(&spec.program) {
            if let Some(version) = &row.version {
                result.push(RestoreModuleFormats {
                    module: spec.module_id,
                    version: version.clone(),
                    stores: row.stores.clone().unwrap_or_default(),
                    formats: row.formats.clone().unwrap_or_default(),
                });
            }
        }
    }
    result.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(result)
}
