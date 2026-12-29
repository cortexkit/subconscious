use super::{
    file_modes,
    install_journal::directory,
    inventory::{self, Inventory},
    release_index,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Seek},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const ASSET: &str = "ck-plexus-catalog";
const KIND: &str = "plexus-catalog";

pub(super) fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("plexus").join("catalog")
}

fn owned_digest(path: &Path, inventory: &Inventory) -> Result<Option<String>, String> {
    checked_digest(path, inventory, None)
}

fn checked_digest(
    path: &Path,
    inventory: &Inventory,
    repair_archive: Option<&str>,
) -> Result<Option<String>, String> {
    let parent = path.parent().expect("catalog has a parent");
    match fs::symlink_metadata(parent) {
        Ok(meta) if !meta.is_dir() || super::install_journal::is_reparse_point(&meta) => {
            return Err(format!(
                "refusal: {} is not a plain directory",
                parent.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let tree = directory::digest(path)?;
    let owned = inventory.entry_for_path(KIND, path);
    if tree.is_some()
        && tree.as_deref()
            != owned
                .and_then(|row| row.get("tree_sha256"))
                .and_then(Value::as_str)
        && !repair_archive.is_some_and(|sha256| {
            owned.and_then(|row| row["archive_sha256"].as_str()) == Some(sha256)
        })
    {
        return Err(unmanaged_refusal(path));
    }
    Ok(tree)
}

fn unmanaged_refusal(path: &Path) -> String {
    format!(
        "refusal: {} is not the managed Service Connections catalog; move it aside and retry",
        path.display()
    )
}

fn is_untracked_local_directory(catalog: &Path, inventory: &Inventory) -> bool {
    inventory
        .manifest()
        .parent()
        .is_some_and(|home| path(home) == catalog)
        && !inventory
            .mutations()
            .filter_map(|row| row["path"].as_str())
            .any(|owned| {
                Path::new(owned).ancestors().any(|ancestor| {
                    inventory::same_path(
                        &ancestor.to_string_lossy(),
                        &catalog.to_string_lossy(),
                        cfg!(windows),
                    )
                })
            })
        && subc_os::open_directory_nofollow_all(catalog).is_ok()
}

fn keep_untracked_directory(catalog: &Path, inventory: &Inventory) -> Result<PathBuf, String> {
    if !is_untracked_local_directory(catalog, inventory) {
        return Err(unmanaged_refusal(catalog));
    }
    for number in 1.. {
        let name = if number == 1 {
            "catalog.kept".to_owned()
        } else {
            format!("catalog.kept.{number}")
        };
        let kept = catalog.with_file_name(name);
        match subc_os::rename_noreplace(catalog, &kept) {
            Ok(()) => return Ok(kept),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("{}: {error}", unmanaged_refusal(catalog))),
        }
    }
    unreachable!()
}

pub(super) fn setup_needs_catalog(
    path: &Path,
    inventory: &Inventory,
    sha256: &str,
    repair: bool,
) -> Result<bool, String> {
    if is_untracked_local_directory(path, inventory) {
        return Ok(true);
    }
    let actual = checked_digest(path, inventory, repair.then_some(sha256))?;
    Ok(!is_current(path, inventory, sha256, actual.as_deref()))
}

fn is_current(path: &Path, inventory: &Inventory, sha256: &str, digest: Option<&str>) -> bool {
    let receipt = inventory.entry_for_path(KIND, path);
    digest.is_some()
        && receipt.and_then(|row| row["tree_sha256"].as_str()) == digest
        && receipt.and_then(|row| row["archive_sha256"].as_str()) == Some(sha256)
}

pub(super) fn installed_archive(
    path: &Path,
    inventory: &Inventory,
) -> Result<Option<String>, String> {
    if owned_digest(path, inventory)?.is_none() {
        return Ok(None);
    }
    Ok(inventory
        .entry_for_path(KIND, path)
        .and_then(|row| row.get("archive_sha256"))
        .and_then(Value::as_str)
        .map(str::to_owned))
}

pub(super) fn ensure(
    path: &Path,
    inventory: &mut Inventory,
    asset: &release_index::IndexAsset,
) -> Result<(), String> {
    let manifest = inventory.manifest().to_owned();
    ensure_with(path, inventory, &asset.sha256, |file| {
        download(&manifest, asset.into(), &asset.sha256, file)
    })
}

fn ensure_with(
    path: &Path,
    inventory: &mut Inventory,
    sha256: &str,
    download: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    ensure_with_mode(path, inventory, sha256, CatalogMode::Upgrade, download).map(|_| ())
}

pub(super) fn ensure_for_setup(
    path: &Path,
    inventory: &mut Inventory,
    addresses: super::archive_source::Addresses<'_>,
    sha256: &str,
    checking: bool,
) -> Result<bool, String> {
    let mode = if checking {
        CatalogMode::Repair
    } else {
        CatalogMode::Setup
    };
    let manifest = inventory.manifest().to_owned();
    ensure_with_mode(path, inventory, sha256, mode, |file| {
        download(&manifest, addresses, sha256, file)
    })
}

fn download(
    manifest: &Path,
    addresses: super::archive_source::Addresses<'_>,
    expected: &str,
    file: &Path,
) -> Result<(), String> {
    use super::archive_source::{self, FileError};
    archive_source::download_auxiliary(manifest, addresses, expected, file).map_err(|error| {
        match error {
            FileError::Digest { expected, actual } => {
                format!("{ASSET} SHA-256 mismatch: expected {expected}, found {actual}")
            }
            error => error.reason(),
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CatalogMode {
    Upgrade,
    Setup,
    Repair,
}

fn ensure_with_mode(
    path: &Path,
    inventory: &mut Inventory,
    sha256: &str,
    mode: CatalogMode,
    download: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<bool, String> {
    let keep_old = mode != CatalogMode::Upgrade && is_untracked_local_directory(path, inventory);
    let before = if keep_old {
        None
    } else {
        checked_digest(
            path,
            inventory,
            (mode == CatalogMode::Repair).then_some(sha256),
        )?
    };
    if is_current(path, inventory, sha256, before.as_deref()) {
        return Ok(false);
    }
    let workspace = Scratch::new()?;
    let archive = workspace.0.join("catalog.zip");
    let cache = inventory.archive_cache();
    let cached = cache
        .as_ref()
        .is_some_and(|cache| cache.reuse(sha256, &archive).is_some());
    if !cached {
        download(&archive)?;
    }
    let mut file = subc_os::open_regular_nofollow(&archive).map_err(|error| error.to_string())?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash).map_err(|error| error.to_string())?;
    let actual = format!("{:x}", hash.finalize());
    if actual != sha256 {
        return Err(format!(
            "{ASSET} SHA-256 mismatch: expected {sha256}, found {actual}"
        ));
    }
    if let Some(cache) = cache.filter(|_| !cached) {
        cache.keep(&archive, sha256);
    }
    file.rewind().map_err(|error| error.to_string())?;
    let candidate = workspace.0.join("catalog");
    file_modes::create_private_directory(&candidate)?;
    let notices = extract(file, &candidate)?;
    let notices_path = super::release_notices::path(
        inventory
            .manifest()
            .parent()
            .ok_or("installer manifest has no parent")?,
        super::model::Component::Plexus,
        ASSET,
    )?;
    if keep_old && inventory.transaction_is_open() {
        // Move only after the new catalog is verified. The kept folder is not
        // Setup's to clean up, even if a later step rolls the install back.
        let kept = keep_untracked_directory(path, inventory)?;
        super::presentation::important(format!(
            "Setup moved the old Service Connections catalog to {}.",
            inventory::path_for_people(&kept)
        ));
    }
    let transaction = inventory
        .transaction()
        .ok_or("Plexus catalog requires an install transaction")?;
    let digest = directory::place(transaction.journal(), path, &candidate, before)?;
    super::release_notices::place(transaction, &notices_path, notices.as_deref())?;
    if inventory.owns_path(KIND, path) {
        inventory.update_owned_string(KIND, path, "archive_sha256", sha256.into())?;
        inventory.update_owned_string(KIND, path, "tree_sha256", digest)?;
    } else {
        inventory.record(
            KIND,
            path,
            json!({"archive_sha256": sha256, "tree_sha256": digest})
                .as_object()
                .unwrap()
                .clone(),
        );
    }
    Ok(true)
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, String> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos();
        // Two calls in one process can read the same time: the clock of Windows
        // moves in steps.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ck-plexus-catalog-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        file_modes::create_private_directory(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn extract(file: fs::File, destination: &Path) -> Result<Option<String>, String> {
    let invalid = |detail| format!("invalid {ASSET} ZIP: {detail}");
    let mut directory = file
        .try_clone()
        .map_err(|error| invalid(error.to_string()))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|error| invalid(error.to_string()))?;
    super::apply::extension::reject_duplicate_headers(
        &mut directory,
        zip.central_directory_start(),
        zip.len(),
    )
    .map_err(|error| invalid(error.to_string()))?;
    let mut notices = None;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| invalid(error.to_string()))?;
        let name =
            std::str::from_utf8(entry.name_raw()).map_err(|error| invalid(error.to_string()))?;
        if name.strip_suffix('/').unwrap_or(name) == super::release_notices::NAME {
            notices = Some(
                super::release_notices::read_entry(entry)
                    .map_err(|error| invalid(error.to_string()))?,
            );
            continue;
        }
        if !entry.is_file()
            || !matches!(entry.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000)
            || !plain_name(name)
        {
            return Err(invalid(format!(
                "expected a plain root .jsonc file, found {name:?}"
            )));
        }
        let target = destination.join(name);
        let mut output =
            fs::File::create_new(&target).map_err(|error| invalid(error.to_string()))?;
        io::copy(&mut entry, &mut output).map_err(|error| invalid(error.to_string()))?;
    }
    Ok(notices)
}

fn plain_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonc") else {
        return false;
    };
    if stem.is_empty()
        || name
            .chars()
            .any(|c| c.is_control() || "/\\:<>\"|?*".contains(c))
    {
        return false;
    }
    // Reject names that Windows treats as devices even with an extension.
    let first = stem
        .split('.')
        .next()
        .unwrap()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(first.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].into_iter().any(|prefix| {
            matches!(
                first.strip_prefix(prefix),
                Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
            )
        })
}

#[cfg(test)]
mod tests;
