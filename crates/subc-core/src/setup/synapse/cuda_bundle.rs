//! The Local AI Engine's program for NVIDIA cards. Its ZIP also carries NVIDIA's
//! math libraries, which the program needs beside it, and their licenses.
//!
//! Linux releases from before the libraries came along have the program alone,
//! without a manifest.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::nvidia_driver;
use crate::setup::{
    components::OWNED_BINARY_KINDS,
    file_modes,
    install_journal::{files, is_reparse_point},
    inventory::Inventory,
    model::{AlphaTarget, Component},
    release_notices, release_zip, text,
};

pub(in crate::setup) const WORKER: &str = "ck-synapse-worker-cuda";
/// What the largest published ZIP takes unpacked, rounded up. The release list
/// names only the size of the ZIP itself.
pub(in crate::setup) const UNPACKED_BYTES: u64 = 700_000_000;
const MANIFEST: &str = "manifest.json";
const MANIFEST_LIMIT: u64 = 1024 * 1024;
const KIND: &str = "managed-binary";
const ASSET_FIELD: &str = "release_asset";

#[cfg(test)]
pub(in crate::setup) mod tests;

pub(in crate::setup) fn is_worker(component: Component, binary: &str) -> bool {
    component == Component::Synapse && binary == WORKER
}

pub(in crate::setup) fn applies(component: Component, target: AlphaTarget, binary: &str) -> bool {
    is_worker(component, binary)
        && matches!(
            target,
            AlphaTarget::WindowsX64 | AlphaTarget::LinuxX64 | AlphaTarget::LinuxArm64
        )
}

/// The program's file name, also when a test unpacks another system's release.
pub(in crate::setup) fn worker_file(target: AlphaTarget) -> &'static str {
    match target {
        AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64 => "ck-synapse-worker-cuda.exe",
        _ => WORKER,
    }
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
        target: AlphaTarget,
    ) -> Result<(Self, Option<String>), String> {
        let worker = worker_file(target);
        let windows = target == AlphaTarget::WindowsX64;
        if !windows && !has_manifest(archive).map_err(|error| error.to_string())? {
            let notices = release_zip::extract(archive, staging, worker)?;
            let sidecars = BTreeMap::new();
            return Ok((Self { sidecars }, notices));
        }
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
            let fits = if windows {
                windows_library(&name)
            } else {
                linux_library(&name)
            };
            if !fits || !runtime_names.insert(name.to_ascii_lowercase()) {
                return Err(format!(
                    "invalid or repeated CUDA runtime filename {name:?}"
                ));
            }
            sidecars.insert(name, runtime.sha256);
        }

        let mut selected = BTreeSet::new();
        let mut licenses = Vec::new();
        let notices =
            release_zip::extract_selected(archive, staging, worker, |name, directory| {
                if Path::new(name) == Path::new(release_notices::NAME) {
                    return Ok(true);
                }
                let license = name.starts_with("licenses/");
                if name != worker && !sidecars.contains_key(name) && !license {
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

        verify_digest(staging, worker, &manifest.worker_sha256)?;
        for (name, expected) in &sidecars {
            verify_digest(staging, name, expected)?;
        }
        for name in licenses {
            let digest = files::digest(&staging.join(&name))?
                .ok_or_else(|| format!("CUDA archive did not contain {name:?}"))?;
            sidecars.insert(name, digest);
        }
        if !windows {
            // The archive decides nothing about access: only the program itself
            // is executable.
            for name in sidecars.keys() {
                file_modes::set_new_file_mode(&staging.join(name), 0o644)?;
            }
        }
        Ok((Self { sidecars }, notices))
    }

    /// Whether the release has more than the program. Then the program alone
    /// doesn't prove that a whole release is there.
    pub(in crate::setup) fn has_side_files(&self) -> bool {
        !self.sidecars.is_empty()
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
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| windows_library(name) || linux_library(name))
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

/// Every file of the installed program for NVIDIA cards: the program itself,
/// then its side files and licenses. Empty when setup didn't install it.
pub(in crate::setup) fn installed_files(
    binary_home: &Path,
    target: AlphaTarget,
    inventory: &Inventory,
) -> Result<Vec<PathBuf>, String> {
    let worker = binary_home.join(worker_file(target));
    let mut files: Vec<_> = owned_row(inventory, &worker)
        .is_some()
        .then_some(worker)
        .into_iter()
        .collect();
    files.extend(owned_paths(binary_home, inventory)?);
    Ok(files)
}

/// The first file of the installed program for NVIDIA cards that is gone. The
/// contents aren't compared: hashing hundreds of megabytes takes longer than a
/// check may.
pub(in crate::setup) fn missing_file(
    binary_home: &Path,
    target: AlphaTarget,
    inventory: &Inventory,
) -> Result<Option<PathBuf>, String> {
    if !nvidia_driver::present() {
        return Ok(None);
    }
    Ok(installed_files(binary_home, target, inventory)?
        .into_iter()
        .find(|path| !path.is_file()))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::setup) enum Retired {
    NotInstalled,
    Removed,
    /// Why it is still there. A file that somebody changed is never deleted, and
    /// is no reason to stop an update of the engine.
    LeftInPlace(String),
}

/// Take the program for NVIDIA cards away with everything that came with it.
/// The open install transaction brings all of it back when it is undone.
pub(in crate::setup) fn retire(
    binary_home: &Path,
    target: AlphaTarget,
    inventory: &mut Inventory,
) -> Result<Retired, String> {
    let installed = match installed_files(binary_home, target, inventory) {
        Ok(files) if files.is_empty() => return Ok(Retired::NotInstalled),
        Ok(files) => files,
        Err(reason) => return Ok(Retired::LeftInPlace(reason)),
    };
    let mut present = Vec::new();
    for path in &installed {
        let digest = match files::digest(path) {
            Ok(Some(digest)) => digest,
            Ok(None) => continue,
            // Something that isn't a plain file, such as a link, took its place.
            Err(reason) => return Ok(Retired::LeftInPlace(reason)),
        };
        let recorded = owned_row(inventory, path).and_then(|row| row["sha256"].as_str());
        if recorded != Some(digest.as_str()) {
            return Ok(Retired::LeftInPlace(format!(
                "{} was changed after it was installed",
                path.display()
            )));
        }
        present.push(path);
    }
    for path in present {
        transaction(inventory)?.remove(path)?;
    }
    for path in &installed {
        for kind in OWNED_BINARY_KINDS {
            inventory.remove_owned_path(kind, path);
        }
    }
    release_notices::remove(inventory, Component::Synapse, WORKER)?;
    Ok(Retired::Removed)
}

fn owned_row<'a>(inventory: &'a Inventory, path: &Path) -> Option<&'a Value> {
    OWNED_BINARY_KINDS
        .iter()
        .find_map(|kind| inventory.entry_for_path(kind, path))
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

fn has_manifest(archive: &Path) -> io::Result<bool> {
    // Any spelling counts, so that a release with a misspelled manifest is
    // refused and not taken for one without libraries.
    Ok(zip::ZipArchive::new(File::open(archive)?)?
        .file_names()
        .any(|name| name.eq_ignore_ascii_case(MANIFEST)))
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

fn windows_library(name: &str) -> bool {
    windows_name(name) && !name.contains("..") && name.to_ascii_lowercase().ends_with(".dll")
}

/// A shared library as Linux names it: `libx.so` or, with a version,
/// `libx.so.13`. No other kind of file belongs beside the program.
fn linux_library(name: &str) -> bool {
    name.starts_with("lib")
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
        && name.split('.').skip(1).any(|part| part == "so")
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
