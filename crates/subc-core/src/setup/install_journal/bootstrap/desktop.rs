//! Publish the verified `ck` executable and record its ownership without running the setup plan.

use super::{
    destination, files, freshness, read_inventory, record_binary, recover_open, FileRecovery,
};
use crate::setup::{
    bootstrap_archive::{ArchiveMetadata, PreparedBootstrap},
    install_journal::{Action, End, Journal, JournalKind, Outcome, State, Step},
    install_lock,
    inventory::Inventory,
    messages, PlatformObservation,
};
use freshness::{FreshInstall, FreshInstallError, Inspection};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub enum DesktopBootstrapError {
    NoChange(String),
    Partial(String),
}

impl DesktopBootstrapError {
    /// The setup-stream terminal event and process status use the same code.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NoChange(_) => 2,
            Self::Partial(_) => 1,
        }
    }
}

impl fmt::Display for DesktopBootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoChange(message) | Self::Partial(message) => f.write_str(message),
        }
    }
}

/// Return the installed path only after adoption commits and passes verification.
/// The install lock is released on return; the caller owns staging and launch.
pub fn place_desktop_bootstrap(
    root: &Path,
    prepared: &PreparedBootstrap,
) -> Result<PathBuf, DesktopBootstrapError> {
    place_prepared(root, &prepared.path(), prepared.metadata())
}

fn place_prepared(
    root: &Path,
    source: &Path,
    metadata: &ArchiveMetadata,
) -> Result<PathBuf, DesktopBootstrapError> {
    match FreshInstall::acquire(root) {
        Ok(hold) => place_locked(hold, source, metadata),
        Err(FreshInstallError::Refused(error)) => Err(DesktopBootstrapError::NoChange(error)),
        Err(FreshInstallError::Recovery { hold, .. }) => {
            let outcome = classify_failure(&root.join("installer-manifest.json"), metadata);
            drop(hold);
            Err(outcome)
        }
    }
}

pub(super) fn place_locked(
    hold: FreshInstall,
    source: &Path,
    metadata: &ArchiveMetadata,
) -> Result<PathBuf, DesktopBootstrapError> {
    let manifest = hold.manifest();
    let target = destination(root_of(manifest));
    let (result, _) = messages::keep(|| {
        let mut journal = Journal::create(manifest)?;
        #[cfg(feature = "test-support")]
        super::super::crash_hook("desktop-after-journal-create");
        files::bootstrap(
            &mut journal,
            &target,
            source,
            metadata.archive_sha256.clone(),
            metadata.version.clone(),
            Some(&metadata.executable_sha256),
        )?;
        #[cfg(feature = "test-support")]
        super::super::crash_hook("desktop-after-bootstrap-done");
        #[cfg(test)]
        tests::alter_published_file(&target)?;

        recover_open(manifest, journal, &mut FileRecovery, false)?;
        verify_adopted(manifest, &target, metadata)
    });
    // The durable state, not the failed operation or its retry advice, determines
    // which command is safe to suggest. Keep the lock through this inspection.
    let outcome = result
        .map(|()| target)
        .map_err(|_| classify_failure(manifest, metadata));
    drop(hold);
    outcome
}

fn verify_adopted(
    manifest: &Path,
    target: &Path,
    metadata: &ArchiveMetadata,
) -> Result<(), String> {
    if Journal::exists(manifest)?
        || !digest_matches(target, &metadata.executable_sha256)?
        || files::digest(manifest)?.is_none()
    {
        return Err("the committed bootstrap executable or inventory could not be verified".into());
    }
    let inventory = read_inventory(manifest)?;
    let row = inventory.entry_for_path("managed-binary", target);
    if !row.is_some_and(|row| {
        row["component"].as_str() == Some("core")
            && row["sha256"].as_str() == Some(&metadata.executable_sha256)
            && row["archive_sha256"].as_str() == Some(&metadata.archive_sha256)
            && row["version"].as_str() == Some(&metadata.version)
    }) {
        return Err(
            "the committed bootstrap inventory row does not match the verified release".into(),
        );
    }
    Ok(())
}

fn classify_failure(manifest: &Path, metadata: &ArchiveMetadata) -> DesktopBootstrapError {
    let root = root_of(manifest);
    let target = destination(root);
    let journal = Journal::path(manifest);
    match freshness::inspect(root, false) {
        Ok(Inspection::Clean) => DesktopBootstrapError::NoChange(format!(
            "Could not install ck at {}; no executable or transaction remains.",
            target.display()
        )),
        Ok(Inspection::Rollbackable) if matches!(files::digest(&target), Ok(None)) => {
            DesktopBootstrapError::Partial(format!(
                "First install stopped with a rollbackable journal at {}. Retry `ck setup --stream --bootstrap-desktop` using the bootstrap executable.",
                journal.display()
            ))
        }
        _ if matches!(published_recoverable(manifest, &target, metadata), Ok(true)) => {
            DesktopBootstrapError::Partial(format!(
                "Verified ck at {} is awaiting recovery of {}. Run installed `ck setup --stream`.",
                target.display(), journal.display()
            ))
        }
        _ => DesktopBootstrapError::Partial(format!(
            "Could not verify the install state. Check the journal at {} and destination at {}.",
            journal.display(), target.display()
        )),
    }
}

fn published_recoverable(
    manifest: &Path,
    target: &Path,
    metadata: &ArchiveMetadata,
) -> Result<bool, String> {
    let root = root_of(manifest);
    let cmd = target.parent().expect("bootstrap destination has a parent");
    install_lock::check_existing_root(root)?;
    install_lock::check_existing_root(cmd)?;
    install_lock::check_holder(&root.join(install_lock::HOLDER_NAME))?;
    if !digest_matches(target, &metadata.executable_sha256)? {
        return Ok(false);
    }

    let journal = Journal::path(manifest);
    // Installed recovery can trim a torn tail. The valid prefix still has to
    // describe exactly the verified handover; inspection must not trim it.
    let (state, _) = freshness::journal_prefix(&journal)?;
    let Some(id) = state.id.as_deref() else {
        return Ok(false);
    };
    let Some((handover, rest)) = state.steps.split_first() else {
        return Ok(false);
    };
    if state.kind != JournalKind::Install
        || state.untrusted_seal
        || state.undo.is_some()
        || state.outcome == Some(Outcome::Undone)
        || !freshness::fresh_handover_step(id, target, handover)
    {
        return Ok(false);
    }
    let Action::Bootstrap {
        file,
        archive_sha256,
        version,
    } = &handover.action
    else {
        return Ok(false);
    };
    if file.after.as_deref() != Some(&metadata.executable_sha256)
        || archive_sha256 != &metadata.archive_sha256
        || version != &metadata.version
        || !only_entries(cmd, &[target, &file.staging_directory])?
    {
        return Ok(false);
    }
    inspect_published_stage(&state, id, handover, 0, true)?;

    let mut allowed = vec![cmd, &journal];
    let lock = root.join(install_lock::LOCK_NAME);
    let holder = root.join(install_lock::HOLDER_NAME);
    allowed.extend([lock.as_path(), holder.as_path()]);
    match (state.end, rest) {
        (End::Handover, []) => {}
        (End::Sealed, [inventory]) if inventory.target == manifest => {
            let Action::Inventory {
                file,
                contents,
                mode,
            } = &inventory.action
            else {
                return Ok(false);
            };
            if !freshness::fresh_file_step(id, 1, manifest, file)
                || *mode != 0o644
                || file.after.as_deref() != Some(&format!("{:x}", Sha256::digest(contents)))
                || *contents != expected_inventory(manifest, target, metadata)
            {
                return Ok(false);
            }
            let actual = files::digest(manifest)?;
            if actual.is_some() && actual != file.after
                || actual.is_none() && (state.done[1] || state.outcome.is_some())
            {
                return Ok(false);
            }
            inspect_published_stage(&state, id, inventory, 1, actual.is_some())?;
            allowed.extend([manifest, &file.staging_directory]);
        }
        _ => return Ok(false),
    }
    only_entries(root, &allowed)
}

fn expected_inventory(manifest: &Path, target: &Path, metadata: &ArchiveMetadata) -> String {
    let mut inventory = Inventory::empty(
        manifest.to_owned(),
        &PlatformObservation::current().to_string(),
    );
    record_binary(
        &mut inventory,
        target,
        metadata.executable_sha256.clone(),
        metadata.archive_sha256.clone(),
        metadata.version.clone(),
    );
    inventory.serialized()
}

fn inspect_published_stage(
    state: &State,
    id: &str,
    step: &Step,
    index: usize,
    published: bool,
) -> Result<(), String> {
    let cleanup = state
        .cleanup
        .get(&index)
        .map(|(_, identity)| identity.as_str());
    // Once cleanup was recorded, the stage may already be gone.
    if cleanup.is_some() {
        let stage = &step
            .action
            .file()
            .expect("bootstrap stage is a file step")
            .staging_directory;
        match fs::symlink_metadata(stage) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("could not inspect {}: {error}", stage.display())),
            Ok(_) => {}
        }
    }
    files::inspect_first_install_stage(id, step, cleanup, published, false)
}

fn only_entries(directory: &Path, allowed: &[&Path]) -> Result<bool, String> {
    let error = |error| format!("could not inspect {}: {error}", directory.display());
    for entry in fs::read_dir(directory).map_err(error)? {
        if !allowed.contains(&entry.map_err(error)?.path().as_path()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn root_of(manifest: &Path) -> &Path {
    manifest.parent().expect("bootstrap manifest has a parent")
}

fn digest_matches(path: &Path, sha256: &str) -> Result<bool, String> {
    Ok(files::digest(path)?.as_deref() == Some(sha256))
}

#[cfg(test)]
pub(in crate::setup::install_journal) mod tests;
