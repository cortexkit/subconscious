//! Journaled Linux app and launcher placement.

use std::{
    fs,
    path::{Path, PathBuf},
};

use cortexkit_release_index::linux::{LinuxPaths, LINUX_APP_ID};
use serde_json::{Map, Value};

use super::{
    components::{
        self, ArtifactSource, PlacementDigests, ReleaseArtifactSource, OWNED_BINARY_KINDS,
    },
    file_modes,
    install_journal::files,
    inventory::Inventory,
    model::{AlphaTarget, Component},
    release_index::SignedIndex,
};

#[cfg(test)]
mod tests;

pub(super) const LAUNCHER_KIND: &str = "desktop-launcher";

struct Helper {
    name: &'static str,
    missing_error: Option<&'static str>,
}

const HELPERS: [Helper; 2] = [
    Helper {
        name: "alfonso-desktop-page-view",
        missing_error: Some("the Alfonso Desktop page view helper is missing"),
    },
    Helper {
        name: "alfonso-desktop-pdf",
        missing_error: None,
    },
];

pub(super) fn helper_paths(app: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    HELPERS.iter().map(|helper| app.with_file_name(helper.name))
}

pub(super) fn validate_helpers(candidate: &Path) -> Result<(), String> {
    for helper in HELPERS {
        let path = candidate.with_file_name(helper.name);
        if helper.missing_error.is_some() {
            if !path.is_file() {
                return Err(format!(
                    "the Alfonso Desktop archive has no {} at its root",
                    helper.name
                ));
            }
        } else if !path.try_exists().map_err(|error| {
            format!(
                "could not inspect staged helper {}: {error}",
                path.display()
            )
        })? {
            continue;
        }
        file_modes::set_new_file_mode(&path, 0o755)?;
    }
    Ok(())
}

fn owns_binary(inventory: &Inventory, path: &Path) -> bool {
    OWNED_BINARY_KINDS
        .iter()
        .any(|kind| inventory.owns_path(kind, path))
}

pub(super) fn install(
    source: &mut ReleaseArtifactSource,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let paths = LinuxPaths::from_env().map_err(|error| error.to_string())?;
    let app = paths.app_install_path();
    let before = files::digest(&app)?;
    let kept = before.is_some() && owns_binary(inventory, &app);
    let platform = source.target();
    if !kept {
        let component = Component::AlfonsoDesktop;
        let fetched = source.fetch_candidate(component, LINUX_APP_ID)?;
        if let Some(on_disk) = before {
            if files::digest(&fetched.candidate)?.as_ref() != Some(&on_disk) {
                return Err(super::text::unowned_binary_refusal(&app));
            }
        } else {
            let notices_path = super::release_notices::path(
                inventory
                    .manifest()
                    .parent()
                    .ok_or("installer manifest has no parent")?,
                component,
                LINUX_APP_ID,
            )?;
            let transaction = inventory
                .transaction()
                .ok_or("Alfonso Desktop placement requires an install transaction")?;
            transaction.replace(&app, &fetched.candidate)?;
            super::release_notices::place(transaction, &notices_path, fetched.notices.as_deref())?;
        }
        place_helpers(inventory, &app, &fetched.candidate)?;
        fault("placement")?;
        let acceptance = source.acceptance(component, LINUX_APP_ID)?;
        source.verify(&app, &acceptance)?;
        let index = source.loaded_index()?;
        let version = version(index)?;
        // A missing file can leave an ownership row behind. Replace that
        // receipt with the digests of the image that was actually restored.
        for kind in OWNED_BINARY_KINDS {
            inventory.remove_owned_path(kind, &app);
        }
        components::record_placement(
            component,
            LINUX_APP_ID,
            &app,
            PlacementDigests {
                binary_sha256: files::digest(&app)?
                    .ok_or("the installed Alfonso Desktop app is missing")?,
                archive_sha256: fetched.archive_sha256.clone(),
            },
            &Default::default(),
            Some(version),
            inventory,
        )?;
    }
    finish(
        &paths,
        &app,
        source.loaded_index()?,
        platform,
        !kept,
        inventory,
    )
}

pub(super) fn place_helpers(
    inventory: &mut Inventory,
    app: &Path,
    candidate: &Path,
) -> Result<(), String> {
    for helper in HELPERS {
        let source = candidate.with_file_name(helper.name);
        let digest = match (files::digest(&source)?, helper.missing_error) {
            (Some(digest), _) => digest,
            (None, Some(error)) => return Err(error.into()),
            (None, None) => continue,
        };
        let destination = app.with_file_name(helper.name);
        place_helper(inventory, &destination, &source, digest)?;
    }
    Ok(())
}

fn place_helper(
    inventory: &mut Inventory,
    destination: &Path,
    source: &Path,
    digest: String,
) -> Result<(), String> {
    let installed = files::digest(destination)?;
    if installed.is_some()
        && installed.as_ref() != Some(&digest)
        && !owns_binary(inventory, destination)
    {
        return Err(super::text::unowned_binary_refusal(destination));
    }
    inventory
        .transaction()
        .ok_or("Alfonso Desktop placement requires an install transaction")?
        .replace(destination, source)?;
    if inventory.owns_path("managed-binary", destination) {
        return inventory.update_owned_string("managed-binary", destination, "sha256", digest);
    }
    inventory.record(
        "managed-binary",
        destination,
        Map::from_iter([
            ("component".into(), Value::String(LINUX_APP_ID.into())),
            ("sha256".into(), Value::String(digest)),
        ]),
    );
    Ok(())
}

pub(super) fn version(index: &SignedIndex) -> Result<&str, String> {
    index
        .components
        .get(LINUX_APP_ID)
        .and_then(|component| component.version.as_deref())
        .ok_or_else(|| "the signed index has no Alfonso Desktop version".into())
}

fn verify_digest(app: &Path, index: &SignedIndex, platform: AlphaTarget) -> Result<(), String> {
    let expected = index
        .components
        .get(LINUX_APP_ID)
        .and_then(|entry| entry.assets.get(platform.label()))
        .and_then(|assets| assets.get(LINUX_APP_ID))
        .and_then(|asset| asset.executable_sha256.as_deref())
        .ok_or("the signed Alfonso Desktop asset is missing executable_sha256")?;
    let actual = files::digest(app)?.ok_or("the installed Alfonso Desktop app is missing")?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("Alfonso Desktop executable_sha256 does not match the installed app".into());
    }
    Ok(())
}

pub(super) fn finish(
    paths: &LinuxPaths,
    app: &Path,
    index: &SignedIndex,
    platform: AlphaTarget,
    placed: bool,
    inventory: &mut Inventory,
) -> Result<(), String> {
    if placed {
        verify_digest(app, index, platform)?;
    }
    write_launcher(paths, inventory)?;
    let transaction = inventory
        .transaction()
        .ok_or("Alfonso Desktop placement requires an install transaction")?;
    transaction.finish_desktop();
    Ok(())
}

fn launcher(ck: &Path) -> Result<String, String> {
    let path = ck
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .filter(|_| ck.is_absolute())
        .ok_or("the bootstrapped ck path must be absolute UTF-8 without control characters")?;
    let mut quoted = String::new();
    for ch in path.chars() {
        // The desktop-entry string escapes are decoded before Exec quoting.
        // Two backslashes in the file give Exec one quoting backslash.
        match ch {
            '\\' => quoted.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(ch);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    Ok(format!("[Desktop Entry]\nType=Application\nName=Alfonso Desktop\nExec=\"{quoted}\" app open {LINUX_APP_ID}\nTerminal=false\n"))
}

fn write_launcher(paths: &LinuxPaths, inventory: &mut Inventory) -> Result<(), String> {
    let path = paths.launcher_path();
    let entry = launcher(&paths.ck_path())?;
    if !inventory.owns_path(LAUNCHER_KIND, &path)
        && files::digest(&path)?.is_some()
        && fs::read(&path).map_err(|error| error.to_string())? != entry.as_bytes()
    {
        return Err(format!(
            "Alfonso Desktop launcher already exists without inventory ownership: {}",
            path.display()
        ));
    }
    let transaction = inventory
        .transaction()
        .ok_or("Alfonso Desktop launcher requires an install transaction")?;
    // The launcher sits in the desktop's applications folder, outside the
    // CortexKit data folder that `ck upgrade --undo` restores. This install
    // transaction restores it on failure; a later upgrade undo does not.
    files::place_local(
        transaction.journal(),
        &path,
        files::Content::Bytes(entry.as_bytes(), 0o644),
    )?;
    inventory.record(LAUNCHER_KIND, &path, Map::new());
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAULT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

pub(super) fn fault(_stage: &str) -> Result<(), String> {
    #[cfg(test)]
    if FAULT.with(|fault| fault.get() == Some(_stage)) {
        return Err(format!("injected desktop failure at {_stage}"));
    }
    Ok(())
}
