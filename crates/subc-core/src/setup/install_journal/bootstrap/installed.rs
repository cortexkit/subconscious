//! The small downloaded app on a computer where our installer has already been.
//!
//! The first-install check in `freshness` accepts only an empty folder or one it
//! can roll back. When it refuses, this decides whether the folder is ours, and
//! which `ck` finishes the setup: the installed one, or the listed one placed
//! over it because the installed one is older, missing or damaged.

use super::{
    desktop::{published_recoverable, verify_adopted, DesktopBootstrapError},
    destination, files, freshness, read_inventory, recover_open, refuse_legacy, FileRecovery,
};
use crate::setup::{
    bootstrap_archive::{ArchiveMetadata, PreparedBootstrap},
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    components::OWNED_BINARY_KINDS,
    file_modes,
    install_journal::{is_reparse_point, legacy, Action, Journal, JournalKind, Outcome, State},
    install_lock::{self, InstallHold},
    inventory::Inventory,
    messages,
    presentation::SetupLog,
    release_notices,
};
use semver::Version;
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// What the small app's `ck` does with an installation that is ours.
#[derive(Debug, Eq, PartialEq)]
pub(in crate::setup) enum Installed {
    /// The installed `ck` is intact and at least as new as this one.
    HandOver { sha256: String },
    /// The listed `ck` has to be placed first. An unfinished transaction must
    /// be recovered before that.
    Replace { unfinished: bool },
}

/// The platform whose programs the installation at `root` has, by its own record.
/// `None` means that there is no record that can be read.
pub(in crate::setup) fn recorded_platform(root: &Path) -> Option<String> {
    let record = fs::read(root.join("installer-manifest.json")).ok()?;
    let record: Value = serde_json::from_slice(&record).ok()?;
    record["platform"].as_str().map(str::to_owned)
}

/// Read the installation at `root` without changing it. `refusal` is why this
/// isn't a first install; it stays the answer when the folder isn't ours.
pub(in crate::setup) fn inspect(
    root: &Path,
    refusal: &BootstrapError,
) -> Result<Installed, BootstrapError> {
    let ours = Version::parse(env!("CARGO_PKG_VERSION")).expect("the package version is valid");
    inspect_for(root, &ours, refusal)
}

fn inspect_for(
    root: &Path,
    ours: &Version,
    refusal: &BootstrapError,
) -> Result<Installed, BootstrapError> {
    let refuse = |reason: String| {
        BootstrapError::new(
            refusal.class(),
            format!(
                "{}; it can't be continued either: {reason}",
                refusal.detail()
            ),
        )
    };
    owned_directory(root).map_err(refuse)?;
    let target = destination(root);
    let commands = target.parent().expect("the ck destination has a folder");
    if exists(commands).map_err(refuse)? {
        owned_directory(commands).map_err(refuse)?;
    }
    let actual = if exists(&target).map_err(refuse)? {
        owned_file(&target).map_err(refuse)?;
        files::digest(&target).map_err(refuse)?
    } else {
        None
    };

    let manifest = root.join("installer-manifest.json");
    let journal = Journal::path(&manifest);
    let state = exists(&journal)
        .and_then(|exists| {
            exists
                .then(|| freshness::journal_prefix(&journal).map_err(String::from))
                .transpose()
        })
        .map_err(refuse)?
        .map(|(state, _)| state);
    let unfinished = state.is_some();
    // Between placement and its commit only the journal knows the new `ck`.
    let placed = state
        .as_ref()
        .and_then(|state| placed_release(state, &target))
        .filter(|placed| actual.as_deref() == Some(&placed.executable_sha256));

    let recorded = if exists(&manifest).map_err(refuse)? {
        owned_file(&manifest).map_err(refuse)?;
        let inventory = read_inventory(&manifest).map_err(refuse)?;
        Record::read(&inventory, &target, actual.as_deref())
    } else if placed
        .as_ref()
        .is_some_and(|placed| matches!(published_recoverable(&manifest, &target, placed), Ok(true)))
    {
        Record::Other
    } else {
        return Err(refuse("setup has no record of this installation".into()));
    };
    let version = match (recorded, placed) {
        (Record::Missing, _) => {
            return Err(refuse(format!(
                "setup has no record of {}",
                target.display()
            )))
        }
        (_, Some(placed)) => Version::parse(&placed.version).ok(),
        (Record::Same(version), None) => version,
        (Record::Other, None) => None,
    };
    Ok(match (actual, version) {
        (Some(sha256), Some(version)) if version.cmp_precedence(ours).is_ge() => {
            Installed::HandOver { sha256 }
        }
        _ => Installed::Replace { unfinished },
    })
}

/// The manifest's row for the installed `ck`.
enum Record {
    Missing,
    /// It names another file than the one that is there, or none is there.
    Other,
    /// It names exactly this file, with the version if that can be read.
    Same(Option<Version>),
}

impl Record {
    fn read(inventory: &Inventory, target: &Path, actual: Option<&str>) -> Self {
        let mut found = Self::Missing;
        for kind in OWNED_BINARY_KINDS {
            for path in inventory.paths_for_kind(kind) {
                if !legacy::same_sibling(&path, target) {
                    continue;
                }
                let Some(row) = inventory.entry_for_path(kind, &path) else {
                    continue;
                };
                if actual.is_some() && row["sha256"].as_str() == actual {
                    return Self::Same(
                        row.get("version")
                            .and_then(Value::as_str)
                            .and_then(|version| Version::parse(version).ok()),
                    );
                }
                found = Self::Other;
            }
        }
        found
    }
}

/// Whether the manifest at `root` records `sha256` for the installed `ck`.
pub(in crate::setup) fn is_recorded(root: &Path, sha256: &str) -> bool {
    let manifest = root.join("installer-manifest.json");
    owned_file(&manifest).is_ok()
        && read_inventory(&manifest).is_ok_and(|inventory| {
            matches!(
                Record::read(&inventory, &destination(root), Some(sha256)),
                Record::Same(_)
            )
        })
}

/// The release that an unfinished install transaction placed at `target`.
fn placed_release(state: &State, target: &Path) -> Option<ArchiveMetadata> {
    let step = state.steps.first()?;
    let Action::Bootstrap {
        file,
        archive_sha256,
        version,
    } = &step.action
    else {
        return None;
    };
    (state.kind == JournalKind::Install
        && state.undo.is_none()
        && state.outcome != Some(Outcome::Undone)
        && step.target == target)
        .then(|| ArchiveMetadata {
            version: version.clone(),
            root_name: if cfg!(windows) { "ck.exe" } else { "ck" },
            archive_sha256: archive_sha256.clone(),
            executable_sha256: file.after.clone().unwrap_or_default(),
            lists_app: false,
            preserve_test_source: false,
        })
}

/// Place the listed `ck` over the installed one under the install lock, and
/// return the digest of the `ck` to hand over to.
pub(in crate::setup) fn replace(
    root: &Path,
    prepared: &PreparedBootstrap,
    refusal: &BootstrapError,
) -> Result<String, DesktopBootstrapError> {
    let no_change = |detail| DesktopBootstrapError::NoChange(BootstrapError::install(detail));
    let manifest = root.join("installer-manifest.json");
    let target = destination(root);
    let _hold = InstallHold::take(&manifest, "ck desktop bootstrap", install_lock::WAIT)
        .map_err(no_change)?;
    // Another installer may have finished or stopped since the first look.
    match inspect(root, refusal).map_err(DesktopBootstrapError::NoChange)? {
        Installed::HandOver { sha256 } => return Ok(sha256),
        Installed::Replace { unfinished: true } => {
            return Err(DesktopBootstrapError::NoChange(BootstrapError::new(
                BootstrapErrorClass::SetupRunning,
                "another installer left an unfinished transaction while this one was downloading",
            )))
        }
        Installed::Replace { unfinished: false } => {}
    }
    let metadata = prepared.metadata();
    let (result, _) = messages::keep(|| {
        legacy::reconcile(&manifest)?;
        let inventory = read_inventory(&manifest)?;
        refuse_legacy(&manifest, &inventory)?;
        if files::digest(&prepared.path())?.as_deref() != Some(&metadata.executable_sha256) {
            return Err("the staged ck changed after it was verified".into());
        }
        if let Some(actual) = files::digest(&target)? {
            if !matches!(
                Record::read(&inventory, &target, Some(&actual)),
                Record::Same(_)
            ) {
                keep_copy(&target)?;
            }
        }
        Ok(())
    });
    result.map_err(no_change)?;

    let (result, _) = messages::keep(|| {
        let mut journal = Journal::create_bootstrap(&manifest)?;
        files::bootstrap(
            &mut journal,
            &target,
            &prepared.path(),
            metadata.archive_sha256.clone(),
            metadata.version.clone(),
            None,
        )?;
        recover_open(&manifest, journal, &mut FileRecovery, false)
            .map_err(BootstrapError::local)?;
        verify_adopted(&manifest, &target, metadata).map_err(BootstrapError::local)?;
        release_notices::keep_for_placed_ck(root, &prepared.path());
        Ok::<_, BootstrapError>(())
    });
    result
        .map(|()| metadata.executable_sha256.clone())
        .map_err(DesktopBootstrapError::Partial)
}

/// Where setup keeps the last installed `ck` that it replaced although the file
/// wasn't the one it had recorded.
fn copy_path() -> Result<PathBuf, String> {
    Ok(SetupLog::directory()?.join(if cfg!(windows) {
        "replaced-ck.exe"
    } else {
        "replaced-ck"
    }))
}

/// Somebody may have built that `ck`, so it must not be lost. The newest copy
/// replaces the one before it.
fn keep_copy(target: &Path) -> Result<(), String> {
    let copy = copy_path()?;
    file_modes::create_private_directory(copy.parent().expect("the copy has a folder"))?;
    // Only one installer at a time gets here, so a file with this name is left
    // over from one that was cut off.
    let unfinished = copy.with_file_name(".replaced-ck.new");
    let clear = || match fs::remove_file(&unfinished) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(format!(
            "could not remove {}: {error}",
            unfinished.display()
        )),
        _ => Ok(()),
    };
    clear()?;
    file_modes::copy_file_with_mode(target, &unfinished, 0o600)
        .and_then(|()| {
            fs::rename(&unfinished, &copy)
                .map_err(|error| format!("could not keep {}: {error}", copy.display()))
        })
        .inspect_err(|_| {
            let _ = clear();
        })
}

/// The line for the log about a copy that exists.
pub fn replaced_ck_note() -> Option<String> {
    let copy = copy_path().ok()?;
    fs::symlink_metadata(&copy)
        .is_ok_and(|info| info.is_file())
        .then(|| {
            format!(
                "An installed ck that wasn't the one setup had recorded was replaced. A copy of it is at {}.",
                copy.display()
            )
        })
}

fn exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

/// Setup itself tightens the mode of its folder, so only the owner counts here.
fn owned_directory(path: &Path) -> Result<(), String> {
    let info = fs::symlink_metadata(path)
        .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
    if !info.is_dir() || is_reparse_point(&info) {
        return Err(format!("{} is not a regular folder", path.display()));
    }
    #[cfg(unix)]
    let owned = is_this_person(&info);
    #[cfg(windows)]
    let owned = subc_os::windows_acl::verify_private_dir(path).is_ok();
    owned
        .then_some(())
        .ok_or_else(|| format!("{} belongs to somebody else", path.display()))
}

fn owned_file(path: &Path) -> Result<(), String> {
    let file = subc_os::open_regular_nofollow(path)
        .map_err(|error| format!("{} is not a regular file: {error}", path.display()))?;
    #[cfg(unix)]
    let owned = file.metadata().is_ok_and(|info| is_this_person(&info));
    #[cfg(windows)]
    let owned = subc_os::windows_acl::verify_owner_only(&file).is_ok();
    owned
        .then_some(())
        .ok_or_else(|| format!("{} belongs to somebody else", path.display()))
}

#[cfg(unix)]
fn is_this_person(info: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    info.uid() == rustix::process::geteuid().as_raw()
}

#[cfg(test)]
mod tests;
