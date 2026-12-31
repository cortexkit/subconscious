//! Shared signed-index publication, independent of which programs setup installs.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use cortexkit_release_index::{
    kept::{self, ReadError, SettledError},
    ReleaseIndex,
};
use subc_daemon::release_trust;

use super::{
    desktop::Place,
    install_journal::{bootstrap::FileRecovery, sync_parent, Action, Journal, Step},
    install_lock::{InstallHold, Refusal},
    inventory::Inventory,
    kept_app,
    model::{Component, PlatformObservation},
    release_index::SignedIndex,
    upgrade::inventory_string,
};

#[cfg(all(test, feature = "test-support"))]
#[path = "index_publication_tests.rs"]
pub(super) mod release_index_publication;

pub(super) fn root(manifest: &Path) -> PathBuf {
    manifest.with_file_name("release-index")
}

pub(crate) fn current(root: &Path) -> Result<Option<PathBuf>, String> {
    match kept::current_generation(root) {
        Ok(name) => Ok(Some(name)),
        Err(ReadError::Settled(SettledError::CurrentAbsent)) => Ok(None),
        Err(error) => Err(format!(
            "could not read the previous release index pointer: {error}"
        )),
    }
}

pub(super) fn publish(inventory: &mut Inventory, index: &SignedIndex) -> Result<(), String> {
    publish_kept(inventory, index, None)
}

/// [`publish`] for a caller that kept a copy of `index` before, with
/// [`keep_for_check`]. That copy becomes the current one if it is still intact.
pub(super) fn publish_kept(
    inventory: &mut Inventory,
    index: &SignedIndex,
    copy: Option<&Path>,
) -> Result<(), String> {
    publish_for_run(inventory, index, copy, None)
}

pub(super) fn publish_for_run(
    inventory: &mut Inventory,
    index: &SignedIndex,
    copy: Option<&Path>,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<(), String> {
    // In-memory planning fixtures carry no authenticated bytes.
    #[cfg(test)]
    if index.bytes.is_empty() && index.signature.is_empty() {
        return Ok(());
    }
    let manifest = inventory.manifest().to_owned();
    require_lock(&manifest)?;
    let root = root(&manifest);
    let before = current(&root)?;
    if before.is_some() {
        match kept::read_current_with_next(&root) {
            Ok((_, pair)) if same_files(&pair, index) => {
                return Ok(());
            }
            Err(error @ ReadError::Transient(_)) => return Err(error.to_string()),
            _ => {}
        }
    }

    if let Some(run) = run {
        run.before_change()?;
    }
    let after = match copy.filter(|name| is_copy_of(&root, name, index)) {
        Some(name) => name.to_owned(),
        None => stage(&root, index)
            .map_err(|error| format!("could not stage the signed release index: {error}"))?,
    };
    #[cfg(feature = "test-support")]
    super::install_journal::crash_hook("release-index-staged");
    let standalone = !inventory.transaction_is_open();
    if standalone {
        inventory.start_transaction()?;
    }
    let applied = (|| {
        let journal = inventory.transaction().unwrap().journal();
        crate::window::upgrade_recording::record(|recording| {
            recording.prepare_release_index(journal.id(), &root, before.as_deref(), &after)
        })?;
        place(journal, &root, before, Some(after))
    })();
    if !standalone {
        return applied;
    }
    if let Err(error) = applied {
        return match inventory.undo_transaction(&mut FileRecovery) {
            Ok(()) => Err(error),
            Err(undo) => Err(format!("{error}; install recovery stopped: {undo}")),
        };
    }
    inventory.commit_transaction(&mut FileRecovery)
}

fn is_copy_of(root: &Path, name: &Path, index: &SignedIndex) -> bool {
    kept::read_generation_with_next(root, name).is_ok_and(|pair| same_files(&pair, index))
}

fn same_files(pair: &kept::KeptPairWithNext, index: &SignedIndex) -> bool {
    pair.primary.bytes == index.bytes
        && pair.primary.signature == index.signature
        && pair.next_signature == index.next_signature
}

fn stage(root: &Path, index: &SignedIndex) -> io::Result<PathBuf> {
    kept::stage_generation_with_next(
        root,
        &index.bytes,
        &index.signature,
        index.next_signature.as_deref(),
    )
}

/// Put `index` beside the kept lists without making it the current one, so that
/// the service can check new programs against it before anything changes.
/// Publishing it later, or the next cleanup of old lists, takes care of the copy.
/// Returns its name.
pub(super) fn keep_for_check(
    manifest: &Path,
    index: &SignedIndex,
) -> Result<Option<PathBuf>, String> {
    // In-memory planning fixtures carry no authenticated bytes.
    #[cfg(test)]
    if index.bytes.is_empty() && index.signature.is_empty() {
        return Ok(None);
    }
    require_lock(manifest)?;
    let root = root(manifest);
    let kept = kept::generation_names(&root)
        .unwrap_or_default()
        .into_iter()
        .find(|name| is_copy_of(&root, name, index));
    if kept.is_some() {
        return Ok(kept);
    }
    stage(&root, index)
        .map(Some)
        .map_err(|error| format!("could not stage the signed release index: {error}"))
}

/// Keep `index` for an install that has no kept list at all. An old `ck`, such
/// as the public 0.24.99, keeps none, and it runs the whole update to a newer
/// version. Afterwards the service can't recognise CortexKit's own programs.
///
/// This never waits, and changes nothing if there is a list already, even a
/// damaged one, or if nothing is installed. Returns whether the list was kept.
///
/// There is no earlier pointer to restore, so this needs no install journal: a
/// command that is cut off here leaves either no list or a complete one, and
/// never an install that has to be recovered.
pub(super) fn keep_first(manifest: &Path, index: &SignedIndex) -> Result<bool, String> {
    let root = root(manifest);
    let wanted = || -> Result<bool, String> {
        if !manifest.is_file()
            || super::upgrade::unresumed_activation_refusal(manifest)?.is_some()
            || current(&root)?.is_some()
        {
            return Ok(false);
        }
        let platform = super::PlatformObservation::current().to_string();
        Ok(Inventory::load_snapshot(manifest, &platform)?.has_rows())
    };
    if !wanted()? {
        return Ok(false);
    }
    let _hold = match InstallHold::take_now(manifest, "ck upgrade --check --report") {
        Ok(hold) => hold,
        Err(Refusal::Held { message, .. }) => {
            tracing::debug!(%message, "the release list isn't kept now");
            return Ok(false);
        }
        Err(refusal) => return Err(refusal.into()),
    };
    // Another command may have finished between the first look and the lock.
    if !wanted()? {
        return Ok(false);
    }
    let staged = stage(&root, index)
        .map_err(|error| format!("could not stage the signed release index: {error}"))?;
    if let Err(error) = replace(&root, None, Some(&staged)) {
        // The next check tries again, so a failure must not add up on the disk.
        let _ = fs::remove_dir_all(root.join(&staged));
        return Err(error);
    }
    Ok(true)
}

/// A check may replace a damaged list, but must never advance a healthy one.
fn damaged_current(root: &Path) -> Result<bool, String> {
    let Some(_) = current(root)? else {
        return Ok(false);
    };
    match kept::read_current_with_next(root) {
        Ok((_, pair)) => {
            Ok(release_trust::verify_kept(&pair, &release_trust::keys_for_kept(root)).is_err())
        }
        Err(ReadError::Settled(_)) => Ok(true),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn repair_if_damaged(manifest: &Path, index: &SignedIndex) -> Result<bool, String> {
    let root = root(manifest);
    if !damaged_current(&root)? {
        return Ok(false);
    }
    let _hold = InstallHold::take_now(manifest, "repair the release list").map_err(String::from)?;
    if !damaged_current(&root)? {
        return Ok(false);
    }
    if let Some(reason) = super::upgrade::unresumed_activation_refusal(manifest)? {
        return Err(reason);
    }
    let keys = release_trust::keys_for_kept(&root);
    for generation in kept::generation_names(&root).map_err(|error| error.to_string())? {
        match kept::read_generation_with_next(&root, &generation) {
            Ok(pair) => {
                if release_trust::verify_kept(&pair, &keys)
                    .is_ok_and(|retained| retained.generated_at_ms > index.generated_at_ms)
                {
                    return Err(
                        "The downloaded release list is older than a verified kept list.".into(),
                    );
                }
            }
            Err(error @ ReadError::Transient(_)) => return Err(error.to_string()),
            Err(ReadError::Settled(_)) => {}
        }
    }
    let platform = PlatformObservation::current().to_string();
    let mut inventory = Inventory::read(manifest.to_owned(), &platform)?;
    if !inventory.has_rows() {
        return Err("There is no managed installation to repair.".into());
    }
    publish(&mut inventory, index)?;
    Ok(true)
}

#[doc(hidden)]
pub fn repair_checked_release_list(index: &SignedIndex) -> Result<bool, String> {
    repair_if_damaged(&super::upgrade::current_manifest()?, index)
}

#[doc(hidden)]
pub fn refresh_damaged_release_list() -> Result<(), String> {
    let manifest = super::upgrade::current_manifest()?;
    if damaged_current(&root(&manifest))? {
        let index = super::release_index::fetch_index(
            &super::release_index::index_url(),
            super::TARGET_CHECK_BUDGET,
        )
        .map_err(|error| error.to_string())?;
        repair_if_damaged(&manifest, &index)?;
    }
    Ok(())
}

fn require_lock(manifest: &Path) -> Result<(), String> {
    if !InstallHold::is_held(manifest) {
        return Err("internal: release index publication requires the install lock".into());
    }
    Ok(())
}

fn place(
    journal: &mut Journal,
    root: &Path,
    before: Option<PathBuf>,
    after: Option<PathBuf>,
) -> Result<(), String> {
    let index = journal.prepare_local(Step {
        target: kept::current_path(root),
        action: Action::ReleaseIndex { before, after },
    })?;
    #[cfg(feature = "test-support")]
    super::install_journal::crash_hook("release-index-swap-prepared");
    replay(journal.step(index))?;
    #[cfg(feature = "test-support")]
    super::install_journal::crash_hook("release-index-swapped");
    super::desktop::fault("swap")?;
    journal.done(index)
}

fn states(step: &Step) -> Result<(&Path, Option<&Path>, Option<&Path>), String> {
    let Action::ReleaseIndex { before, after } = &step.action else {
        unreachable!("release index recovery requires a pointer step");
    };
    let root = step
        .target
        .parent()
        .ok_or("release index pointer has no parent")?;
    if root.file_name().is_none_or(|name| name != "release-index")
        || kept::current_path(root) != step.target
    {
        return Err("refusal: invalid release index pointer in install journal".into());
    }
    Ok((root, before.as_deref(), after.as_deref()))
}

pub(super) fn is_applied(step: &Step) -> Result<bool, String> {
    let (root, _, after) = states(step)?;
    Ok(current(root)?.as_deref() == after)
}

pub(super) fn can_replay(step: &Step) -> Result<bool, String> {
    let (root, before, _) = states(step)?;
    Ok(current(root)?.as_deref() == before)
}

pub(super) fn replay(step: &Step) -> Result<(), String> {
    let (root, before, after) = states(step)?;
    replace(root, before, after)
}

pub(super) fn restore(step: &Step) -> Result<(), String> {
    let (root, before, after) = states(step)?;
    replace(root, after, before)
}

pub(crate) fn replace(
    root: &Path,
    expected: Option<&Path>,
    next: Option<&Path>,
) -> Result<(), String> {
    let live = current(root)?;
    if live.as_deref() == next {
        return Ok(());
    }
    if live.as_deref() != expected {
        return Err("refusal: release index pointer changed since it was recorded".into());
    }
    if let Some(name) = next {
        return kept::swap_current(root, name)
            .map_err(|error| format!("could not replace the release index pointer: {error}"));
    }
    let path = kept::current_path(root);
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(
        &fs::symlink_metadata(&path)
            .map_err(|error| error.to_string())?
            .file_type(),
    ) {
        return fs::remove_dir(&path).map_err(|error| error.to_string());
    }
    fs::remove_file(&path)
        .map_err(|error| format!("could not remove {}: {error}", path.display()))?;
    sync_parent(&path)
}

pub(super) fn prune(manifest: &Path) {
    let run = || -> Result<(), String> {
        require_lock(manifest)?;
        if Journal::exists(manifest)? {
            return Ok(());
        }
        #[cfg(feature = "test-support")]
        super::install_journal::crash_hook("release-index-before-prune");
        let digests = Inventory::read_managed_digests(manifest)?;
        // A version of the app that waits isn't installed yet, so no installed
        // digest keeps its list.
        let install = manifest
            .parent()
            .ok_or("the install manifest has no folder")?;
        let waiting = super::waiting_app::needed_lists(install);
        let waiting = super::kept_app::pair_bytes(waiting.iter().map(String::as_str));
        let lists = root(manifest);
        let keys = release_trust::keys_for_kept(&lists);
        match kept::prune_generations_with(&lists, Some(&digests), &waiting, |pair| {
            release_trust::verify_kept(pair, &keys)
        }) {
            Ok(()) | Err(ReadError::Settled(SettledError::CurrentAbsent)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    };
    if let Err(error) = run() {
        super::messages::warning(format!("could not prune saved release indexes: {error}"));
    }
}

pub(super) fn unpublish(inventory: &mut Inventory) -> Result<(), String> {
    require_lock(inventory.manifest())?;
    let root = root(inventory.manifest());
    if let Some(before) = current(&root)? {
        let journal = inventory
            .transaction()
            .ok_or("release index removal requires an install journal")?
            .journal();
        place(journal, &root, Some(before), None)?;
    }
    Ok(())
}

pub(super) fn remove_after_uninstall(manifest: &Path) -> Result<(), String> {
    require_lock(manifest)?;
    if Journal::exists(manifest)? {
        return Err("refusal: release index removal requires a retired install journal".into());
    }
    let root = root(manifest);
    match fs::remove_dir_all(&root) {
        Ok(()) => sync_parent(&root),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not remove {}: {error}", root.display())),
    }
}

pub(super) fn uninstall_remaining_index(inventory: &mut Inventory) -> Result<(), String> {
    require_lock(inventory.manifest())?;
    if current(&root(inventory.manifest()))?.is_some() {
        inventory.start_transaction()?;
        if let Err(error) = unpublish(inventory) {
            return match inventory.undo_transaction(&mut FileRecovery) {
                Ok(()) => Err(error),
                Err(undo) => Err(format!("{error}; install recovery stopped: {undo}")),
            };
        }
        inventory.commit_transaction(&mut FileRecovery)?;
    }
    remove_after_uninstall(inventory.manifest())
}

fn backup_root(window: &Path) -> PathBuf {
    window.join("saved").join("release-index")
}

pub(crate) fn backup_pair(
    root: &Path,
    before: Option<&Path>,
    window: &Path,
) -> Result<Option<PathBuf>, String> {
    let Some(name) = before else { return Ok(None) };
    let keys = release_trust::keys_for_kept(root);
    match kept_app::read_generation(root, name, &keys) {
        Ok(pair) => stage(&backup_root(window), &pair)
            .map(Some)
            .map_err(|error| format!("could not back up the previous release index: {error}")),
        // There is no verified pair to save, but setup must still be able to
        // replace it. The live install journal still records the old name.
        Err(ReadError::Settled(_)) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// Whether the desktop app that is installed now needs the current release list.
/// On Windows and Linux the service opens the app only when the current list
/// admits its version, and a list admits nothing newer than what it names. An
/// undo doesn't change an installed app, so with the `older` list the person
/// would be left with an app that doesn't open.
///
/// The current list also has to admit the versions that the older one names.
/// Otherwise the service would refuse modules that come back.
fn app_needs_current_list(install: &Path, older: &ReleaseIndex) -> bool {
    let app = Component::AlfonsoDesktop.label();
    let installed = || {
        let manifest = install.join("installer-manifest.json");
        let platform = PlatformObservation::current().to_string();
        let inventory = Inventory::load_snapshot(&manifest, &platform).ok()?;
        let place = Place::installed(&inventory).ok()?;
        inventory_string(&inventory, &place.app, "version")
    };
    let Some(version) = installed() else {
        return false;
    };
    let Ok(current) = super::kept_app::current_list(install) else {
        return false;
    };
    let admits_older = || {
        older
            .components
            .iter()
            .filter_map(|(id, part)| Some((id.as_str(), part.version.as_deref()?)))
            .filter(|(id, version)| *id != app && older.admits(id, version))
            .all(|(id, version)| current.admits(id, version))
    };
    current.admits(app, &version) && !older.admits(app, &version) && admits_older()
}

/// Restore the saved release list and its signature under the install lock held
/// by whole-update undo. When the installed app needs the current list, that one
/// stays current. The saved one is then only put beside it, because the service
/// recognises the restored files by it.
pub(crate) fn undo_update(
    install: &Path,
    window: &Path,
    before: Option<&Path>,
    after: &Path,
    backup: Option<&Path>,
) -> Result<(), String> {
    // The update brought the first list of this computer. It stays: the service
    // recognises CortexKit's own modules by it, and without a list the ones that
    // the update left in place would lose their rights until the next check.
    let Some(before) = before else {
        return Ok(());
    };
    let root = install.join("release-index");
    let live = current(&root)?;
    let backup = backup.ok_or("the previous release index had no verified pair to restore")?;
    let keys = release_trust::keys_for_kept(&root);
    let saved = kept_app::read_generation(&backup_root(window), backup, &keys)
        .map_err(|error| format!("could not verify the backed up release index: {error}"))?;
    if let Some(name) = live.as_deref() {
        if (name == before || name == backup) && matching_pair(&root, name, &saved)? {
            return Ok(());
        }
    }
    let stays = app_needs_current_list(install, &saved.index);
    if !stays && live.as_deref() != Some(after) {
        return Err("release index pointer changed since the update".into());
    }
    // The backup generation name is stable across retries. If the original
    // name has been reused, restore without replacing that directory.
    let mut name = before;
    if !matching_pair(&root, before, &saved)? {
        if generation_exists(&root, before)? {
            name = backup;
        }
        if !matching_pair(&root, name, &saved)? {
            if generation_exists(&root, name)? {
                return Err("release index restore destination is already occupied".into());
            }
            let staged = stage(&root, &saved).map_err(|error| error.to_string())?;
            let from = root.join(staged);
            let to = root.join(name);
            #[cfg(unix)]
            {
                fs::rename(from, &to).map_err(|error| error.to_string())?;
                sync_parent(&to)?;
            }
            #[cfg(windows)]
            subc_os::durable_move_to_new_name(&from, &to).map_err(|error| error.to_string())?;
        }
    }
    if stays {
        return Ok(());
    }
    replace(&root, Some(after), Some(name))
}

fn generation_exists(root: &Path, name: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(root.join(name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

fn matching_pair(root: &Path, name: &Path, saved: &SignedIndex) -> Result<bool, String> {
    match kept::read_generation_with_next(root, name) {
        Ok(pair) => Ok(same_files(&pair, saved)),
        Err(ReadError::Settled(SettledError::InvalidGenerationName)) => {
            Err("invalid generation name in release index undo record".into())
        }
        Err(ReadError::Settled(_)) => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}
