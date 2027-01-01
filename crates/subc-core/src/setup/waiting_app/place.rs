//! Put the waiting version in place, while nothing uses the app's files.

use std::path::Path;

use subc_daemon::waiting_app::{self as records, Waiting};

use super::{
    super::{
        app_glibc,
        components::ReleaseArtifactSource,
        desktop::{self, Managed},
        install_journal::{
            system::{self, SystemRecovery},
            Journal,
        },
        install_lock::{self, InstallHold, Refusal},
        inventory::Inventory,
        kept_app::{self, ARCHIVE},
        model::{AlphaTarget, Component, PlatformObservation},
        release_index::SignedIndex,
        runtime::{self, RuntimePaths, RuntimePlatform, SystemCommandRunner},
        update_run::UpdateRun,
        upgrade,
    },
    discard, find, note, running, Failure, Outcome, StillWaiting,
};

/// `ck app place-waiting`, without waiting for anything.
pub fn place_now() -> Outcome {
    place_now_with_prompt(false)
}

#[doc(hidden)]
pub fn place_now_with_prompt(may_ask: bool) -> Outcome {
    let root = match super::super::data_directory() {
        Ok(root) => root,
        Err(error) => return failed(String::new(), Failure::PlaceFailed, error),
    };
    if !records::folder(&root).exists() {
        return Outcome::Nothing;
    }
    let version = find(&root).map(|waiting| waiting.record.version);
    let waits = |why| Outcome::Waiting(version.clone().unwrap_or_default(), why);
    let manifest = root.join("installer-manifest.json");
    let _hold = match InstallHold::take_to_place_app(&manifest) {
        Ok(hold) => hold,
        Err(Refusal::Held { placing, .. }) if version.is_some() => {
            return waits(if placing {
                StillWaiting::Placing
            } else {
                StillWaiting::Busy
            });
        }
        Err(Refusal::Held { .. }) => return Outcome::Nothing,
        Err(Refusal::Failed(error)) => {
            return failed(version.unwrap_or_default(), Failure::PlaceFailed, error);
        }
    };
    match recover(&root, &manifest) {
        Ok(true) => {}
        // An upgrade was cut off while it replaced the service. The next setup
        // or upgrade finishes or undoes that.
        Ok(false) if version.is_some() => return waits(StillWaiting::Busy),
        Ok(false) => return Outcome::Nothing,
        Err(error) => return failed(version.unwrap_or_default(), Failure::PlaceFailed, error),
    }
    place_locked(&root, None, may_ask)
}

/// The same for `ck setup` and `ck upgrade`, which hold the install lock and
/// have finished every earlier transaction.
fn place_under_hold(root: &Path, run: Option<&UpdateRun>, may_ask: bool) -> Outcome {
    if run.is_some_and(UpdateRun::stop_requested) {
        return Outcome::Nothing;
    }
    let outcome = if records::folder(root).exists() {
        let _placing = install_lock::note_placing(&root.join("installer-manifest.json"));
        place_locked(root, run, may_ask)
    } else {
        Outcome::Nothing
    };
    if run.is_some_and(UpdateRun::stop_requested) {
        return Outcome::Nothing;
    }
    if matches!(outcome, Outcome::Failed(_, Failure::NotManaged, _)) {
        // Nothing is kept for an app that setup doesn't manage.
        discard(root);
    }
    // A result about an app that is gone would puzzle the person who removed it.
    if records::result_file(root).exists()
        && upgrade::load_current_inventory().is_ok_and(|inventory| {
            !matches!(
                upgrade::app_state(&inventory),
                Some(Managed::Yes | Managed::Changed)
            )
        })
    {
        super::forget_result(root);
    }
    outcome
}

/// Try once more at the end of `ck upgrade`, which still holds the install
/// lock: a person without an open Alfonso has the new version at once. Returns
/// what to tell the person, if a version waited.
pub fn place_after_upgrade() -> Option<String> {
    place_after_upgrade_for_run(None)
}

#[doc(hidden)]
pub fn place_after_upgrade_for_run(run: Option<&UpdateRun>) -> Option<String> {
    place_after_upgrade_with_prompt(run, false)
}

#[doc(hidden)]
pub fn place_after_upgrade_with_prompt(run: Option<&UpdateRun>, may_ask: bool) -> Option<String> {
    let root = super::super::data_directory().ok()?;
    if !InstallHold::is_held(&root.join("installer-manifest.json")) {
        return None;
    }
    match place_under_hold(&root, run, may_ask) {
        Outcome::Nothing => None,
        outcome => Some(outcome.sentence()),
    }
}

/// [`place_under_hold`] before a command does anything else with the app. Only
/// a success is worth a line then: the command itself goes on either way.
pub(in crate::setup) fn place_first(root: &Path) -> bool {
    place_first_for_upgrade(root, None).unwrap_or(false)
}

pub(in crate::setup) fn place_first_for_upgrade(
    root: &Path,
    run: Option<&UpdateRun>,
) -> Result<bool, String> {
    let outcome = place_under_hold(root, run, false);
    if let Some(run) = run {
        run.check_stop()?;
    }
    let placed = matches!(outcome, Outcome::Placed(_));
    if placed {
        super::super::messages::notice(outcome.sentence());
    }
    Ok(placed)
}

fn failed(version: String, why: Failure, cause: impl std::fmt::Display) -> Outcome {
    Outcome::Failed(version, why, cause.to_string())
}

fn runtime_paths(root: &Path) -> Result<RuntimePaths, String> {
    runtime::session_runtime_paths(
        RuntimePlatform::current(),
        &root.join("bin"),
        &super::super::user_home()?,
    )
}

fn recover(root: &Path, manifest: &Path) -> Result<bool, String> {
    if !Journal::exists(manifest)? {
        return Ok(true);
    }
    let paths = runtime_paths(root)?;
    let mut recovered = false;
    // The surrounding call also closes the backup record of an upgrade that was
    // cut off, exactly as `ck upgrade` does.
    super::super::upgrade_backup::recover(root, || {
        recovered =
            system::recover_files(manifest, Path::new("ck"), &paths, &mut SystemCommandRunner)?;
        if recovered {
            Ok(())
        } else {
            Err("recovery needs the service".into())
        }
    })
    .map(|_| true)
    .or_else(|error| {
        super::super::presentation::log(format!("could not place Alfonso yet: {error}"));
        if recovered {
            Err(error)
        } else {
            Ok(false)
        }
    })
}

/// The caller holds the install lock and no transaction is open.
fn place_locked(root: &Path, run: Option<&UpdateRun>, may_ask: bool) -> Outcome {
    let Some(waiting) = find(root) else {
        // Parts of a version that an interrupted command left.
        discard(root);
        return Outcome::Nothing;
    };
    let version = waiting.record.version.clone();
    let sha256 = waiting.record.archive_sha256.clone();
    let attempt = place_waiting(root, &waiting, run, may_ask);
    if run.is_some_and(UpdateRun::stop_requested) {
        return Outcome::Nothing;
    }
    let outcome = match attempt {
        Ok(None) => {
            discard(root);
            Outcome::Placed(version)
        }
        Ok(Some(why)) => Outcome::Waiting(version, why),
        Err((why, cause)) => {
            super::super::presentation::log(format!(
                "could not place Alfonso {version} ({why:?}): {cause}"
            ));
            // A version that can't run here is no longer ready. The next update
            // offers it again once the system is new enough.
            if matches!(
                why,
                Failure::DownloadChanged | Failure::Withdrawn | Failure::NeedsNewerSystem(_)
            ) {
                discard(root);
            }
            Outcome::Failed(version, why, cause)
        }
    };
    note(root, &outcome, &sha256);
    outcome
}

type Attempt = Result<Option<StillWaiting>, (Failure, String)>;

fn place_waiting(
    root: &Path,
    waiting: &Waiting,
    run: Option<&UpdateRun>,
    may_ask: bool,
) -> Attempt {
    let broken = |error: String| (Failure::PlaceFailed, error);
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        return Err(broken("this computer has no supported release".into()));
    };
    let mut inventory = Inventory::load_locked(
        root.join("installer-manifest.json"),
        target.label(),
        install_lock::PLACING,
        install_lock::WAIT,
    )
    .map_err(broken)?;
    let (place, state) = desktop::update_place(&inventory).map_err(broken)?;
    let installed = upgrade::inventory_string(&inventory, &place.app, "archive_sha256");
    match state {
        // An earlier attempt was cut off after it had finished.
        Managed::Yes if installed.as_ref() == Some(&waiting.record.archive_sha256) => {
            return Ok(None)
        }
        Managed::Yes => {}
        state => {
            return Err((
                Failure::NotManaged,
                format!("the app at {} is {state:?}", place.app.display()),
            ))
        }
    }
    let list = check(root, waiting, target)?;
    // Unpacking takes a while, so look first.
    if let Some(why) = running::in_the_way(&place) {
        return Ok(Some(why));
    }

    let mut source = ReleaseArtifactSource::from_signed_index(list, target);
    let fetched = source
        .candidate_from(
            Component::AlfonsoDesktop,
            Component::AlfonsoDesktop.label(),
            &waiting.folder.join(ARCHIVE),
            &waiting.record.archive_sha256,
        )
        .map_err(broken)?;
    if let Some(unmet) = app_glibc::unmet_by(&fetched.candidate) {
        let cause = unmet.stays(&waiting.record.version);
        return Err((Failure::NeedsNewerSystem(unmet), cause));
    }
    let paths = runtime_paths(root).map_err(broken)?;
    let mut runner = SystemCommandRunner;
    let mut recovery = SystemRecovery {
        module_control: None,
        lifecycle: Default::default(),
        executable: Path::new("ck"),
        connection: None,
        platform: RuntimePlatform::current(),
        paths: &paths,
        runner: &mut runner,
    };
    // From here on the app can't start until its files are complete again.
    let lock = match running::take_app(&place) {
        Ok(lock) => lock,
        Err(why) => return Ok(Some(why)),
    };
    if let Some(run) = run {
        run.before_change().map_err(broken)?;
    }
    inventory.start_transaction().map_err(broken)?;
    inventory
        .transaction()
        .expect("the transaction was just started")
        .hold_app(lock);
    match desktop::replace(
        &place,
        &mut source,
        &mut inventory,
        &fetched,
        may_ask,
        run.is_some_and(UpdateRun::unattended),
    ) {
        Ok(()) => inventory
            .commit_transaction(&mut recovery)
            .map(|()| None)
            .map_err(broken),
        Err(error) => match inventory.undo_transaction(&mut recovery) {
            Ok(()) => Err(broken(error)),
            Err(undo) => Err(broken(format!("{error}; recovery stopped: {undo}"))),
        },
    }
}

/// Check the archive again with the signed list it came from, and the version
/// with the current list. Returns the list it came from.
fn check(
    root: &Path,
    waiting: &Waiting,
    target: AlphaTarget,
) -> Result<SignedIndex, (Failure, String)> {
    let changed = |cause: String| (Failure::DownloadChanged, cause);
    let app = Component::AlfonsoDesktop.label();
    let record = &waiting.record;
    let list = kept_app::list_named(root, &record.index_pair_sha256).map_err(changed)?;
    let component = list.index.components.get(app);
    let listed = component
        .and_then(|component| component.assets.get(target.label())?.get(app))
        .ok_or_else(|| changed("its release list has no app for this computer".into()))?;
    if component.and_then(|component| component.version.as_ref()) != Some(&record.version)
        || record.target != target.label()
        || !listed.sha256.eq_ignore_ascii_case(&record.archive_sha256)
    {
        return Err(changed(format!(
            "its record (version {}, {}, {}) doesn't match its release list (version {:?}, {})",
            record.version,
            record.target,
            record.archive_sha256,
            component.and_then(|component| component.version.as_deref()),
            listed.sha256
        )));
    }
    let mut archive = subc_os::open_regular_nofollow(&waiting.folder.join(ARCHIVE))
        .map_err(|error| changed(error.to_string()))?;
    let digest = kept_app::digest(&mut archive).map_err(|error| changed(error.to_string()))?;
    if !digest.eq_ignore_ascii_case(&listed.sha256) {
        return Err(changed(format!("the archive's checksum is {digest}")));
    }
    let current = kept_app::current_list(root)
        .map_err(|error| (Failure::PlaceFailed, format!("the current list: {error}")))?;
    if !current.admits(app, &record.version) {
        return Err((
            Failure::Withdrawn,
            "the current release list doesn't admit it".into(),
        ));
    }
    Ok(list)
}

/// Whether the service should look again after `outcome`.
pub fn tell_service_after(outcome: &Outcome) -> bool {
    !matches!(outcome, Outcome::Nothing | Outcome::Started(_))
}
