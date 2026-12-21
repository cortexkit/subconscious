//! The Windows x64 CUDA worker carries its redistributable runtime and licenses.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::setup::{
    install_journal::{files, is_reparse_point},
    inventory::Inventory,
    model::{AlphaTarget, Component},
    release_zip, text,
};

const WORKER: &str = "ck-synapse-worker-cuda";
pub(in crate::setup) const EXE: &str = "ck-synapse-worker-cuda.exe";
const MANIFEST: &str = "manifest.json";
const MANIFEST_LIMIT: u64 = 1024 * 1024;
const KIND: &str = "managed-binary";
const ASSET_FIELD: &str = "release_asset";

#[cfg(test)]
mod tests;

pub(in crate::setup) fn applies(component: Component, target: AlphaTarget, binary: &str) -> bool {
    component == Component::Synapse && target == AlphaTarget::WindowsX64 && binary == WORKER
}

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    worker_sha256: String,
    runtime_files: Vec<RuntimeFile>,
}

#[derive(Deserialize)]
struct RuntimeFile {
    file: String,
    sha256: String,
}

#[derive(Clone, Debug)]
pub(in crate::setup) struct Bundle {
    sidecars: BTreeMap<String, String>,
}

impl Bundle {
    pub(in crate::setup) fn extract(
        archive: &Path,
        staging: &Path,
    ) -> Result<(Self, Option<String>), String> {
        let manifest = read_manifest(archive).map_err(|error| error.to_string())?;
        if manifest.schema != 1 {
            return Err(format!(
                "unknown CUDA bundle manifest schema {}",
                manifest.schema
            ));
        }
        let mut sidecars = BTreeMap::new();
        let mut runtime_names = BTreeSet::new();
        for runtime in manifest.runtime_files {
            let name = runtime.file;
            if !windows_name(&name)
                || name.contains("..")
                || !name.to_ascii_lowercase().ends_with(".dll")
                || !runtime_names.insert(name.to_ascii_lowercase())
            {
                return Err(format!(
                    "invalid or repeated CUDA runtime filename {name:?}"
                ));
            }
            sidecars.insert(name, runtime.sha256);
        }

        let mut selected = BTreeSet::new();
        let mut licenses = Vec::new();
        let notices = release_zip::extract_selected(archive, staging, EXE, |name, directory| {
            if Path::new(name) == Path::new(crate::setup::release_notices::NAME) {
                return Ok(true);
            }
            let license = name.starts_with("licenses/");
            if name != EXE && !sidecars.contains_key(name) && !license {
                return Ok(false);
            }
            if license && directory {
                return Ok(false); // The extractor creates only parents of selected files.
            }
            if directory
                || !name.split('/').all(windows_name)
                || !selected.insert(name.to_ascii_lowercase())
            {
                return Err(invalid(format!(
                    "invalid or repeated CUDA archive entry {name:?}"
                )));
            }
            if license {
                licenses.push(name.to_owned());
            }
            Ok(true)
        })?;

        verify_digest(staging, EXE, &manifest.worker_sha256)?;
        for (name, expected) in &sidecars {
            verify_digest(staging, name, expected)?;
        }
        for name in licenses {
            let digest = files::digest(&staging.join(&name))?
                .ok_or_else(|| format!("CUDA archive did not contain {name:?}"))?;
            sidecars.insert(name, digest);
        }
        Ok((Self { sidecars }, notices))
    }

    pub(in crate::setup) fn place(
        &self,
        worker: &Path,
        candidate: &Path,
        inventory: &mut Inventory,
    ) -> Result<(), String> {
        self.place_with_mode(worker, candidate, inventory, false)
    }

    pub(in crate::setup) fn repair(
        &self,
        worker: &Path,
        candidate: &Path,
        inventory: &mut Inventory,
    ) -> Result<(), String> {
        self.place_with_mode(worker, candidate, inventory, true)
    }

    fn place_with_mode(
        &self,
        worker: &Path,
        candidate: &Path,
        inventory: &mut Inventory,
        repair: bool,
    ) -> Result<(), String> {
        let binary_home = worker
            .parent()
            .ok_or("CUDA worker has no binary directory")?;
        let staging = candidate
            .parent()
            .ok_or("CUDA candidate has no staging directory")?;
        let data = data_dir(inventory)?.to_owned();
        let mut retired: BTreeSet<_> = owned_paths(binary_home, inventory)?.into_iter().collect();
        for (name, sha256) in &self.sidecars {
            let destination = if name.starts_with("licenses/") {
                data.join("share/synapse").join(name)
            } else {
                binary_home.join(name)
            };
            check_parent_path(
                &destination,
                if name.starts_with("licenses/") {
                    &data
                } else {
                    binary_home
                },
            )?;
            let prior = files::digest(&destination)?;
            let owned = retired.remove(&destination);
            if !owned && prior.is_some() {
                return Err(text::unowned_binary_refusal(&destination));
            }
            if owned {
                // Repair can replace changed bytes only with the same bundle
                // file the receipt recorded, never with a different asset.
                let expected = if repair {
                    Some(sha256.as_str())
                } else {
                    prior.as_deref()
                };
                check_owned_digest(inventory, &destination, expected)?;
            }
            transaction(inventory)?.replace(&destination, &staging.join(name))?;
            inventory.remove_owned_path(KIND, &destination);
            inventory.record(
                KIND,
                &destination,
                Map::from_iter([
                    (
                        "component".into(),
                        Value::String(Component::Synapse.label().into()),
                    ),
                    (ASSET_FIELD.into(), Value::String(WORKER.into())),
                    ("sha256".into(), Value::String(sha256.clone())),
                ]),
            );
        }
        for path in retired {
            if repair {
                return Err(format!(
                    "the installed CUDA release doesn't contain {}",
                    path.display()
                ));
            }
            let prior = files::digest(&path)?;
            check_owned_digest(inventory, &path, prior.as_deref())?;
            if prior.is_some() {
                transaction(inventory)?.remove(&path)?;
            }
            inventory.remove_owned_path(KIND, &path);
        }
        Ok(())
    }
}

pub(in crate::setup) fn owned_paths(
    binary_home: &Path,
    inventory: &Inventory,
) -> Result<Vec<PathBuf>, String> {
    let data = data_dir(inventory)?;
    let licenses = data.join("share/synapse/licenses");
    inventory
        .paths_for_kind(KIND)
        .into_iter()
        .filter(|path| {
            inventory.entry_for_path(KIND, path).is_some_and(|row| {
                row[ASSET_FIELD] == WORKER && row["component"] == Component::Synapse.label()
            })
        })
        .map(|path| {
            let root = if path.starts_with(&licenses) && path != licenses {
                data
            } else if path.parent() == Some(binary_home)
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"))
            {
                binary_home
            } else {
                return Err(format!(
                    "CUDA bundle receipt points outside its install directories: {}",
                    path.display()
                ));
            };
            check_parent_path(&path, root)?;
            Ok(path)
        })
        .collect()
}

fn data_dir(inventory: &Inventory) -> Result<&Path, String> {
    inventory
        .manifest()
        .parent()
        .ok_or_else(|| "inventory has no data directory".into())
}

fn check_parent_path(file: &Path, root: &Path) -> Result<(), String> {
    let relative = file.strip_prefix(root).map_err(|error| error.to_string())?;
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(format!("invalid CUDA bundle path {}", file.display()));
    }
    for path in file
        .ancestors()
        .skip(1)
        .take_while(|path| path.starts_with(root))
    {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() && !is_reparse_point(&metadata) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "CUDA bundle parent is not a regular directory: {}",
                    path.display()
                ))
            }
        }
    }
    Ok(())
}

fn check_owned_digest(
    inventory: &Inventory,
    path: &Path,
    prior: Option<&str>,
) -> Result<(), String> {
    let expected = inventory
        .entry_for_path(KIND, path)
        .and_then(|row| row["sha256"].as_str());
    if prior.is_some() && prior != expected {
        return Err(text::removal_binary_refusal(
            path,
            "it does not match the recorded CUDA bundle file",
        ));
    }
    Ok(())
}

fn transaction(
    inventory: &mut Inventory,
) -> Result<&mut crate::setup::install_journal::transaction::Transaction, String> {
    inventory
        .transaction()
        .ok_or_else(|| "CUDA bundle placement requires an install transaction".into())
}

fn read_manifest(archive: &Path) -> io::Result<Manifest> {
    let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
    if zip
        .file_names()
        .filter(|name| name.eq_ignore_ascii_case(MANIFEST))
        .count()
        != 1
    {
        return Err(invalid("CUDA archive must contain one root manifest.json"));
    }
    let mut entry = zip.by_name(MANIFEST)?;
    if !entry.is_file() || entry.is_symlink() || entry.size() > MANIFEST_LIMIT {
        return Err(invalid("invalid CUDA bundle manifest"));
    }
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(MANIFEST_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != entry.size() {
        return Err(invalid("CUDA bundle manifest size does not match"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("invalid CUDA bundle manifest: {error}")))
}

fn verify_digest(staging: &Path, name: &str, expected: &str) -> Result<(), String> {
    let actual = files::digest(&staging.join(name))?
        .ok_or_else(|| format!("CUDA archive did not contain {name:?}"))?;
    if actual != expected {
        return Err(format!("CUDA archive SHA-256 mismatch for {name:?}"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn windows_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
        && !name.chars().any(char::is_control)
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].into_iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}
