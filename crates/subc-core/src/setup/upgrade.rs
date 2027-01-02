use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{cli_output::println, machine::Held};
use serde_json::Value;
use subc_control::CatalogEntry;
use subc_transport::connection_file;

use super::{
    apply::extension,
    bus,
    components::{self, installed_components, upgrade_roster, MENU_BINARY},
    file_modes,
    install_lock::InstallHold,
    inventory::Inventory,
    local_mcp,
    model::{
        AlphaTarget, Component, ReleaseAvailability, UpgradeObserved, UpgradeState, UpgradeTarget,
    },
    release_index::{ReleaseIndex, ReleaseIndexStores, SignedIndex},
    runtime::{CommandRunner, RuntimePlatform},
    synapse::{cuda_bundle, nvidia_driver},
    update_cache::UpdateMetadata,
    update_check::{observed_from_metadata, InstalledBinary},
    upgrade_assets::{
        prepare_upgrade_asset, sha256_file, PreparedUpgradeAsset, ReleaseUpgradeAssetFetcher,
        WaitingAssets,
    },
    upgrade_executor::{RollbackDecision, UpgradeExecutionBackend, UpgradeExecutionReport},
    upgrade_verification::{
        destination_inode, expected_post_activation, verify_post_activation, VerificationEvidence,
    },
};

mod approval;
#[cfg(all(test, target_os = "linux"))]
#[path = "upgrade/basal_tests.rs"]
mod basal_tests;
mod health;
pub(crate) use health::sentence_for_person;
mod in_place;
pub use in_place::replaces_service_in_place;
mod journal;
#[cfg(all(test, unix))]
mod module_app_tests;
mod settings_lines;
pub(super) use journal::stop_module_and_wait;
#[cfg(all(test, unix))]
#[path = "upgrade/approval_tests.rs"]
mod approval_tests;
#[cfg(all(test, unix))]
#[path = "upgrade/health_tests.rs"]
mod health_tests;
#[cfg(all(test, target_os = "linux"))]
#[path = "upgrade/nvidia_tests.rs"]
mod nvidia_tests;
#[cfg(test)]
#[path = "upgrade/plexus_tests.rs"]
mod plexus_tests;
#[cfg(all(test, unix))]
#[path = "upgrade/ready_tests.rs"]
mod ready_tests;
#[cfg(all(test, unix))]
#[path = "upgrade/still_down_tests.rs"]
mod still_down_tests;
#[cfg(all(test, target_os = "linux"))]
#[path = "upgrade/stop_tests.rs"]
mod stop_tests;
#[cfg(all(test, unix))]
#[path = "upgrade/switched_off_tests.rs"]
mod switched_off_tests;
#[cfg(all(test, unix))]
#[path = "upgrade/way_back_tests.rs"]
pub(super) mod way_back_tests;

#[cfg(all(test, unix))]
const NATIVE_HOST: &str = "ck-cerebellum-native-host";
pub(super) const VERSION_UNKNOWN: &str = "version unknown";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonCatalogBuild {
    pub pid: u32,
    /// Connection metadata reports the daemon library, not the core release.
    pub version: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedUpgradeTarget {
    pub target: UpgradeTarget,
    pub destination: PathBuf,
    /// Observed version; the core release also gates module compatibility.
    pub installed_version: String,
    /// Archive digest recorded at placement. Currency is undecidable without it.
    pub installed_archive_sha256: Option<String>,
    pub(super) registration_channel_missing: bool,
    /// The archive of a new version that waits until the app is closed.
    pub(super) waiting_archive_sha256: Option<String>,
}

impl ManagedUpgradeTarget {
    pub fn version_is_unknown(&self) -> bool {
        self.installed_version == VERSION_UNKNOWN
    }

    /// A program that isn't there yet and that an update may place.
    pub(super) fn is_first_placement(&self) -> bool {
        self.installed_version.is_empty()
            && (self.target.binary == MENU_BINARY
                || cuda_bundle::is_worker(self.target.component, self.target.binary))
    }

    /// Whether the installed module's Chrome extension still needs attention.
    pub fn chrome_extension_refresh_needed(&self, index: &ReleaseIndex) -> Result<bool, String> {
        if self.target.module_id() != Some("cerebellum") {
            return Ok(false);
        }
        Ok(chrome_extension_refresh_needed(
            &load_current_inventory()?,
            index,
            components::host_alpha_target(),
        ))
    }
}

#[derive(serde::Deserialize)]
struct CoreBuildInfo {
    core_version: String,
    build_git_sha: Option<String>,
    build_lock_digest: Option<String>,
}

impl CoreBuildInfo {
    fn has_identity(&self) -> bool {
        [(&self.build_git_sha, 40), (&self.build_lock_digest, 64)]
            .into_iter()
            .all(|(value, length)| {
                value.as_ref().is_some_and(|value| {
                    value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            })
    }

    fn matches_running(&self, running: &Value) -> bool {
        self.has_identity()
            && running.get("build_git_sha").and_then(Value::as_str) == self.build_git_sha.as_deref()
            && running.get("build_lock_digest").and_then(Value::as_str)
                == self.build_lock_digest.as_deref()
    }
}

/// Load the ownership record from the per-user data directory before discovery.
/// The record, not PATH or a configuration file, decides which destinations an
/// upgrade is allowed to replace.
pub fn discover_current_upgrade_targets(
    executable: &Path,
    _daemon_catalog: Option<&DaemonCatalogBuild>,
) -> Result<Vec<ManagedUpgradeTarget>, String> {
    discover_current_upgrade_targets_with_catalog(executable, &[], &mut Vec::new())
}

pub(super) fn discover_current_upgrade_targets_with_catalog(
    executable: &Path,
    catalog: &[CatalogEntry],
    diagnostics: &mut Vec<String>,
) -> Result<Vec<ManagedUpgradeTarget>, String> {
    let inventory = load_current_inventory()?;
    discover_snapshot_with_catalog(&inventory, executable, catalog, diagnostics)
}

pub(super) fn discover_snapshot_with_catalog(
    inventory: &Inventory,
    executable: &Path,
    catalog: &[CatalogEntry],
    diagnostics: &mut Vec<String>,
) -> Result<Vec<ManagedUpgradeTarget>, String> {
    let mut targets = discover_with_catalog(inventory, executable, catalog, diagnostics)?;
    if targets.iter().any(|item| item.target.module_id().is_some()) {
        let config_path = upgrade_config_path(inventory);
        observe_registration_channels(&mut targets, &config_path);
        let adapter = targets
            .iter()
            .find(|item| item.target.is_local_mcp() && item.target.module_id().is_some());
        // The person runs an adapter of their own, so leave the pair out.
        if let Some(home) = adapter.and_then(|item| item.destination.parent()) {
            if local_mcp::has_own_entry(&config_path, home).unwrap_or(false) {
                targets.retain(|item| !item.target.is_local_mcp());
            }
        }
    }
    Ok(targets)
}

fn observe_registration_channels(targets: &mut [ManagedUpgradeTarget], path: &Path) {
    // Release checks still work without a readable config. Only propose
    // declarations for entries observed matching an owned program.
    if let Ok(Some((_, document))) = super::config::read_registration_config(path) {
        for item in targets {
            item.registration_channel_missing = item.target.module_id().is_some_and(|module_id| {
                super::config::missing_registration_channel(&document, module_id, &item.destination)
            });
        }
    }
}

/// Recover under the install lock before reading ownership or checking the
/// core version that upgrades of dependent modules require.
/// Previews report the journal without locking or changing it.
pub enum UpgradeDiscovery {
    /// Something that was cut off, but was no recorded update, may have been
    /// recovered on the way.
    Ready {
        hold: Option<InstallHold>,
        discovered: Vec<ManagedUpgradeTarget>,
        recovered: Option<Recovered>,
        /// The record of an update that stopped between two parts was completed.
        completed: bool,
    },
    /// An update that was cut off, with the time at which its backup was
    /// finished.
    Recovered(Option<u64>, Option<Recovered>),
}

pub fn lock_and_discover_upgrade_targets(
    executable: &Path,
    subc: Option<&Path>,
    check_only: bool,
    json: bool,
) -> Result<UpgradeDiscovery, String> {
    lock_and_discover_upgrade_targets_with_catalog(
        executable,
        subc,
        check_only,
        json,
        &[],
        &mut Vec::new(),
    )
}

pub fn lock_and_discover_upgrade_targets_with_catalog(
    executable: &Path,
    subc: Option<&Path>,
    check_only: bool,
    json: bool,
    catalog: &[CatalogEntry],
    diagnostics: &mut Vec<String>,
) -> Result<UpgradeDiscovery, String> {
    discover_cli_upgrade(
        executable,
        subc,
        check_only,
        json,
        catalog,
        diagnostics,
        None,
    )
}

#[doc(hidden)]
pub fn authorize_cli_upgrade(
    connection: Option<&Path>,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<
    (
        InstallHold,
        super::protected::Decision,
        super::ModuleControl,
    ),
    String,
> {
    // `ck stack stop` also takes the install lock. It cannot change the daemon
    // service state or stopped marker between observation and authorization.
    let hold = take_install_hold_for_run("ck upgrade", run)?;
    authorize_upgrade_under_hold_with_run(connection, hold, None, run)
}

pub(super) fn authorize_upgrade_under_hold(
    connection: Option<&Path>,
    hold: InstallHold,
    prompts: Option<super::owner_control::PromptWatcher>,
) -> Result<
    (
        InstallHold,
        super::protected::Decision,
        super::ModuleControl,
    ),
    String,
> {
    authorize_upgrade_under_hold_with_run(connection, hold, prompts, None)
}

fn authorize_upgrade_under_hold_with_run(
    connection: Option<&Path>,
    hold: InstallHold,
    prompts: Option<super::owner_control::PromptWatcher>,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<
    (
        InstallHold,
        super::protected::Decision,
        super::ModuleControl,
    ),
    String,
> {
    let root = load_current_inventory_root()?;
    let platform = super::runtime::RuntimePlatform::current();
    let paths = super::runtime::session_runtime_paths(
        platform,
        &root.join("bin"),
        &super::apply::user_home()?,
    )?;
    let decision = super::protected::Decision::before_upgrade(
        &root,
        platform,
        &paths,
        &mut super::runtime::SystemCommandRunner,
    )?;
    let control = super::ModuleControl::new(connection, "ck upgrade")?;
    if run.is_some() {
        control.watch_update(run);
    } else {
        control.watch_prompts(prompts);
    }
    control.preflight(&paths, platform, decision)?;
    Ok((hold, decision, control))
}

fn check_vault_shell(
    auth: &Path,
    runner: &mut dyn CommandRunner,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<(), String> {
    if !auth.is_absolute() {
        return Ok(());
    }
    let program = auth.to_string_lossy();
    let status = runner
        .run(&program, &["key", "status", "--json"].map(str::to_owned))
        .ok()
        .filter(|answer| answer.success)
        .and_then(|answer| serde_json::from_str::<Value>(&answer.stdout).ok());
    let Some(status) = status else {
        return Ok(());
    };
    // Older vaults cannot answer, and a vault with no key has nothing to grant.
    if status["open"].as_bool() != Some(false) || status["key_source"].as_str().is_none() {
        return Ok(());
    }
    let detail = runner
        .run(&program, &["key", "status"].map(str::to_owned))
        .ok()
        .map(|answer| answer.explanation())
        .filter(|text| text != "(no output)");
    let sentence = "Run the update in Terminal on this Mac, or start it in Alfonso.";
    if let Some(run) = run {
        run.start(None, None);
        let cause = crate::causes::new(crate::causes::machine::VAULT_NOT_OPENED).with_started("no");
        run.error(
            "vault_key_unavailable",
            sentence,
            true,
            detail.as_deref(),
            &crate::causes::one(cause),
        );
        run.nothing_changed("vault_key_unavailable");
        run.end(&super::update_run::Outcome::new(
            1,
            subc_control::UpdateRunResult::Failed,
        ));
    }
    Err(detail.map_or_else(
        || sentence.into(),
        |detail| format!("{} {sentence}", detail.trim()),
    ))
}

#[doc(hidden)]
pub fn discover_cli_upgrade(
    executable: &Path,
    subc: Option<&Path>,
    check_only: bool,
    json: bool,
    catalog: &[CatalogEntry],
    diagnostics: &mut Vec<String>,
    authorization: Option<(super::protected::Decision, super::ModuleControl)>,
) -> Result<UpgradeDiscovery, String> {
    let update_run = authorization
        .as_ref()
        .and_then(|(_, control)| control.update_run());
    let run = update_run.as_ref();
    let unattended = run.is_some_and(super::update_run::UpdateRun::unattended);
    let mut recovered = None;
    let mut completed = false;
    let hold = if check_only {
        None
    } else {
        Some(take_install_hold_for_run("ck upgrade", run)?)
    };
    if !check_only && unattended {
        let root = load_current_inventory_root()?;
        if super::unfinished(&root)?.is_some() {
            return Err(unfinished_install(&root.join("installer-manifest.json")));
        }
        // Don't finish another run's work before checking this run's approved
        // plan. Waiting desktop placement and journal recovery are separate work.
    } else if !check_only {
        let root = load_current_inventory_root()?;
        let manifest = root.join("installer-manifest.json");
        // Recovery can replace files too, so check the installed command before
        // recovery or the release download. A stopped service won't grant keys.
        if RuntimePlatform::current() == RuntimePlatform::Macos
            && !authorization
                .as_ref()
                .is_some_and(|(decision, _)| decision.person_stopped())
        {
            if let Ok(inventory) = load_current_inventory() {
                let owned = components::owned_binary_paths(&inventory);
                if let Some(auth) = owned_program(&owned, "ck-auth").filter(|_| {
                    upgrade_components(&inventory, &owned).contains(&Component::Claustrum)
                }) {
                    check_vault_shell(auth, &mut super::runtime::SystemCommandRunner, run)?;
                }
            }
        }
        if let Some(run) = run {
            run.check_stop()?;
            // Recheck under the install lock: another installer could have
            // left recovery work after this run first looked.
            if super::upgrade_backup::recovery_pending(&root)? {
                run.before_change()?;
                super::first_app::discard_for_run(&root, run)?;
            }
        }
        // On Windows, an update can't delete the `ck.exe` that runs it. The next
        // one does. What still can't go is no reason to refuse an update.
        if let Err(error) = super::install_journal::sweep_retired(&manifest) {
            super::messages::log_only(error);
        }
        if super::install_journal::Journal::exists(&manifest)? {
            if let Some(finished) = recover_upgrade_with_control(
                executable,
                || subc.map(Path::to_owned),
                authorization,
                &mut recovered,
            )? {
                return Ok(UpgradeDiscovery::Recovered(finished, recovered));
            }
        } else {
            super::upgrade_backup::recover(&root, || Ok(()))?;
            super::install_journal::bootstrap::refuse_legacy(
                &manifest,
                &load_current_inventory()?,
            )?;
        }
        completed = super::upgrade_backup::finish_stopped_halfway(&root)?;
        super::waiting_app::place_first_for_upgrade(&root, run)?;
    } else {
        use super::install_journal::{retired, Journal, Status};
        let manifest = current_manifest()?;
        match Journal::status(&manifest)? {
            Some(Status::Retired) => super::messages::log_only(retired::notice(&manifest)),
            Some(Status::Open | Status::NeedsCleanup) => {
                upgrade_line(json, &unfinished_install(&manifest))
            }
            None => {}
        }
    }
    let discovered =
        discover_current_upgrade_targets_with_catalog(executable, catalog, diagnostics)?;
    Ok(UpgradeDiscovery::Ready {
        hold,
        discovered,
        recovered,
        completed,
    })
}

/// Completed installer work that still awaits automatic cleanup.
#[doc(hidden)]
pub fn upgrade_retired_notice() -> Option<String> {
    use super::install_journal::{retired, Journal, Status};
    let manifest = current_manifest().ok()?;
    match Journal::status(&manifest).ok()? {
        Some(Status::Retired) => Some(retired::notice(&manifest)),
        _ => None,
    }
}

/// Takes the install lock for the current install root, for an applying
/// command that holds it from before its first read until it is done.
pub(super) fn take_install_hold(command: &str) -> Result<InstallHold, String> {
    take_install_hold_for_run(command, None)
}

fn take_install_hold_for_run(
    command: &str,
    run: Option<&super::update_run::UpdateRun>,
) -> Result<InstallHold, String> {
    let root = load_current_inventory_root()?;
    let manifest = root.join("installer-manifest.json");
    let limit = std::time::Instant::now() + super::install_lock::WAIT;
    let hold = if let Some(run) = run {
        // An older installation can still need its permissions tightened.
        // Treat that as a change rather than doing it during cancellable planning.
        if super::install_lock::check_existing_root(&root).is_err() {
            run.before_change()?;
            let hold = InstallHold::take(&manifest, command, super::install_lock::WAIT)?;
            hold.prune_downloads();
            return Ok(hold);
        }
        loop {
            run.check_stop()?;
            match InstallHold::take_installed_within(
                &manifest,
                command,
                std::time::Duration::from_millis(100),
            ) {
                Err(super::install_lock::Refusal::Held { .. })
                    if std::time::Instant::now() < limit =>
                {
                    continue
                }
                result => break result?,
            }
        }
    } else {
        InstallHold::take(&manifest, command, super::install_lock::WAIT)?
    };
    hold.prune_downloads();
    if run.is_none() {
        super::first_app::discard(&root);
    }
    Ok(hold)
}

pub(super) fn recover_upgrade(
    executable: &Path,
    connection: impl FnOnce() -> Option<PathBuf>,
    authorization: (super::protected::Decision, super::ModuleControl),
) -> Result<Option<Option<u64>>, String> {
    recover_upgrade_with_control(executable, connection, Some(authorization), &mut None)
}

/// What became of the part at which an earlier command was cut off.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recovered {
    Finished,
    PutBack,
}

impl Recovered {
    /// What the person reads before the update goes on. `update` says that it was
    /// an update that had been cut off, and not a setup.
    pub fn sentence(self, update: bool) -> String {
        let what = if update {
            "The last update"
        } else {
            "The last change to CortexKit"
        };
        let part = match self {
            Self::Finished => "is finished now",
            Self::PutBack => "has its old version again",
        };
        format!("{what} was cut off. The part at which it stopped {part}. The update goes on now.")
    }
}

pub(super) fn recover_upgrade_with_control(
    executable: &Path,
    connection: impl FnOnce() -> Option<PathBuf>,
    authorization: Option<(super::protected::Decision, super::ModuleControl)>,
    recovered: &mut Option<Recovered>,
) -> Result<Option<Option<u64>>, String> {
    let root = load_current_inventory_root()?;
    let platform = super::runtime::RuntimePlatform::current();
    let paths = super::runtime::session_runtime_paths(
        platform,
        &root.join("bin"),
        &super::apply::user_home()?,
    )?;
    let manifest = root.join("installer-manifest.json");
    let (decision, module_control) = authorization.map_or((None, None), |(decision, control)| {
        (Some(decision), Some(control))
    });
    let finished = super::upgrade_backup::recover(&root, || {
        super::install_journal::system::recover_with_module_control(
            &manifest,
            executable,
            connection,
            &paths,
            &mut super::runtime::SystemCommandRunner,
            module_control,
            decision,
        )
        .map(|outcome| {
            *recovered = outcome.map(|outcome| match outcome {
                super::install_journal::Outcome::Committed => Recovered::Finished,
                super::install_journal::Outcome::Undone => Recovered::PutBack,
            });
        })
    })?;
    let inventory = Inventory::read(
        manifest.clone(),
        &super::model::PlatformObservation::current().to_string(),
    )?;
    super::install_journal::bootstrap::refuse_legacy(&manifest, &inventory)?;
    if let Some(recovered) = recovered {
        super::messages::notice(recovered.sentence(finished.is_some()));
    }
    Ok(finished)
}

/// The folder of this account's installation, if there is one.
#[doc(hidden)]
pub fn current_install() -> Option<PathBuf> {
    load_current_inventory_root()
        .ok()
        .filter(|root| root.join("installer-manifest.json").is_file())
}

/// Find the install's own `ck`, even if recovery has yet to put it back.
pub(super) fn installed_ck(root: &Path) -> Result<Option<PathBuf>, String> {
    let inventory = Inventory::read(
        root.join("installer-manifest.json"),
        &super::model::PlatformObservation::current().to_string(),
    )?;
    Ok(components::ck_candidates(root)
        .into_iter()
        .find(|path| super::ckni::ck_is_owned(path, &inventory)))
}

pub(super) fn current_manifest() -> Result<PathBuf, String> {
    Ok(load_current_inventory_root()?.join("installer-manifest.json"))
}

pub(super) fn unresumed_activation_refusal(path: &Path) -> Result<Option<String>, String> {
    use super::install_journal::{Journal, Status};
    Ok(match Journal::status(path)? {
        Some(Status::Open | Status::NeedsCleanup) => Some(unfinished_install(path)),
        Some(Status::Retired) | None => None,
    })
}

pub(crate) fn unfinished_install(manifest: &Path) -> String {
    format!("An install transaction needs recovery at {}; run ck setup or ck upgrade in a terminal first.", super::install_journal::Journal::path(manifest).display())
}

/// Refuse incomplete ownership before reporting currency or planning writes.
/// The inventory authorizes destinations; the presence of a binary alone does not.
pub fn upgrade_ownership_outcomes(
    executable: &Path,
    discovered: &[ManagedUpgradeTarget],
) -> Result<Vec<super::PlanOutcome>, String> {
    let inventory = load_current_inventory()?;
    let binary_home = load_current_inventory_root()?.join("bin");
    Ok(ownership_outcomes(
        executable,
        discovered,
        &inventory,
        &binary_home,
        super::PlatformObservation::current(),
    ))
}

/// [`upgrade_ownership_outcomes`] over an inventory and bin folder already
/// located.
pub(super) fn ownership_outcomes(
    executable: &Path,
    discovered: &[ManagedUpgradeTarget],
    inventory: &Inventory,
    binary_home: &Path,
    platform: super::PlatformObservation,
) -> Vec<super::PlanOutcome> {
    let mut outcomes = Vec::new();
    if let super::PlatformObservation::Supported(target) = platform {
        let mut unowned = Vec::new();
        let mut left_alone = Vec::new();
        let owned = components::owned_binary_paths(inventory);
        for component in Component::ALL {
            if component == Component::AlfonsoDesktop {
                // An app from elsewhere is left alone and holds nothing up.
                if app_state(inventory) == Some(super::desktop::Managed::Changed) {
                    outcomes.push(super::PlanOutcome::SetupNote {
                        message: APP_CHANGED.into(),
                    });
                }
                continue;
            }
            let binaries = components::setup_binaries_for_target(component, target)
                .iter()
                .copied()
                .chain(
                    components::component_optional_binaries_for_target(component, target)
                        .iter()
                        .copied(),
                )
                .collect::<Vec<_>>();
            let by_program = component.is_installed_by_module_program();
            let any_owned = binaries
                .iter()
                .any(|binary| owned_program(&owned, binary).is_some());
            let mut paths = components::unowned_binary_paths(&binaries, binary_home, inventory);
            if component == Component::Plexus {
                paths.extend(components::unowned_binary_paths(
                    local_mcp::programs(target),
                    binary_home,
                    inventory,
                ));
            }
            if by_program && !any_owned {
                left_alone.extend(paths.into_iter().map(|(_, path)| path));
            } else {
                unowned.extend(paths.into_iter().map(|(_, path)| path));
            }
            if by_program && owned_module_program(&owned, component).is_some() {
                for binary in binaries
                    .iter()
                    .filter(|binary| !components::is_optional_companion(component, binary))
                    .filter(|binary| owned_program(&owned, binary).is_none())
                {
                    outcomes.push(super::PlanOutcome::SetupNote {
                        message: format!("run ck setup to add {binary}"),
                    });
                }
            }
        }
        unowned.extend(
            components::unowned_binary_paths(&["ck"], binary_home, inventory)
                .into_iter()
                .map(|(_, path)| path),
        );
        if !left_alone.is_empty() {
            outcomes.push(super::PlanOutcome::SetupNote {
                message: format!(
                    "leaving unowned programs in place: {}",
                    left_alone
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
        // A `ckni` that `ck setup` did not install, sitting beside the
        // managed `ck`, is refused with the other unowned binaries before
        // anything changes. The replacement step leaves such a `ckni` alone
        // if one appears during the run.
        if let Some(ck) = discovered
            .iter()
            .find(|item| item.target.is_self_replacing())
        {
            let ckni =
                super::ckni::observe(&ck.destination, inventory, super::ckni::Mechanism::CURRENT);
            if ckni.state == super::ckni::CkniState::Unowned {
                unowned.push(ckni.link);
            }
        }
        if !discovered.is_empty()
            && unowned.is_empty()
            && !discovered
                .iter()
                .any(|item| item.target.is_self_replacing())
        {
            // A copy somewhere else, such as the one that was downloaded first.
            // It has nothing to replace, and the installed one can do the update.
            match owned_program(&owned, "ck").filter(|path| path.is_file()) {
                Some(installed) => outcomes.push(super::PlanOutcome::Refusal {
                    reason: super::text::upgrade_from_a_copy_refusal(executable, installed),
                }),
                None => unowned.push(executable.to_path_buf()),
            }
        }
        if !unowned.is_empty() {
            // The installer puts `ck` in one of two folders, and Setup records it in the
            // inventory near its end. Without that record, Setup was ended before. It never
            // records a copy in another folder, so running it again wouldn't help there.
            let reason = if unowned.iter().any(|path| path != executable) {
                super::text::upgrade_unowned_binaries_refusal(&unowned)
            } else if installers_place(executable, binary_home) {
                super::text::UPGRADE_BEFORE_SETUP_ENDED.into()
            } else {
                super::text::upgrade_without_an_installed_ck(executable)
            };
            outcomes.push(super::PlanOutcome::Refusal { reason });
        } else if discovered.is_empty() {
            outcomes.push(super::PlanOutcome::Refusal {
                reason: super::text::upgrade_nothing_managed_refusal(),
            });
        }
    }
    outcomes
}

fn installers_place(executable: &Path, binary_home: &Path) -> bool {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let folder = executable.parent().map(real);
    folder == Some(real(binary_home)) || folder == Some(real(&binary_home.with_file_name("cmd")))
}

const APP_CHANGED: &str = "Alfonso was changed outside CortexKit, so it isn't updated.";

pub(super) fn app_state(inventory: &Inventory) -> Option<super::desktop::Managed> {
    super::desktop::update_place(inventory)
        .ok()
        .map(|(_, state)| state)
}

fn owned_program<'a>(owned: &'a [PathBuf], binary: &str) -> Option<&'a Path> {
    let name = components::platform_binary(binary);
    owned
        .iter()
        .map(PathBuf::as_path)
        .find(|path| path.file_name().is_some_and(|base| base == name.as_str()))
}

fn owned_module_program(owned: &[PathBuf], component: Component) -> Option<&Path> {
    owned_program(owned, components::module_program(component)?).filter(|path| path.is_file())
}

// Some components count as installed when their owned module program is present.
// For the remaining ones, keep checking their whole program set.
fn upgrade_components(inventory: &Inventory, owned: &[PathBuf]) -> Vec<Component> {
    installed_components(inventory)
        .into_iter()
        .filter(|component| !component.is_installed_by_module_program())
        .chain(Component::ALL.into_iter().filter(|&component| {
            component.is_installed_by_module_program()
                && owned_module_program(owned, component).is_some()
        }))
        .collect()
}

pub(super) fn chrome_extension_refresh_needed(
    inventory: &Inventory,
    index: &ReleaseIndex,
    target: AlphaTarget,
) -> bool {
    let Some(asset) = index
        .components
        .get(Component::Cerebellum.label())
        .and_then(|entry| entry.assets.get(target.label()))
        .and_then(|assets| assets.get(extension::ASSET))
    else {
        return false;
    };
    let data_dir = inventory
        .manifest()
        .parent()
        .expect("inventory has a parent");
    let paths = extension::Paths::new(data_dir);
    extension::refresh_pending(&paths, inventory).is_some()
        || extension::plan(&paths, inventory, &asset.sha256).unwrap_or(true)
}

/// Reads only inventory evidence for the dashboard. It avoids probing binaries:
/// a bare `ck` must not assume every managed sibling shares its own crate version.
pub fn dashboard_installed_binaries() -> Result<BTreeMap<String, InstalledBinary>, String> {
    let inventory = load_current_inventory()?;
    let mut installed = BTreeMap::new();
    let owned = components::owned_binary_paths(&inventory);
    for target in upgrade_roster(upgrade_components(&inventory, &owned)) {
        let path = ["managed-binary", "binary-placement"]
            .into_iter()
            .flat_map(|kind| inventory.paths_for_kind(kind))
            .find(|path| file_name_matches(path, target));
        let Some(path) = path else {
            continue;
        };
        let version =
            inventory_string(&inventory, &path, "version").unwrap_or_else(|| "unknown".to_string());
        let sha256 = inventory_string(&inventory, &path, "sha256");
        let mut archive_sha256 = inventory_string(&inventory, &path, "archive_sha256");
        let mut version = version;
        if target.component == Component::AlfonsoDesktop {
            // A version that only waits until the app is closed needs no update.
            let root = inventory.manifest().parent();
            if let Some(waiting) = root.and_then(super::waiting_app::find) {
                version = waiting.record.version;
                archive_sha256 = Some(waiting.record.archive_sha256);
            } else if let Some(refused) = root.and_then(super::waiting_app::refused) {
                // Neither is a version offered that can't run on this computer.
                archive_sha256 = Some(refused.archive_sha256);
            }
        }
        installed.insert(
            target.label().to_string(),
            InstalledBinary {
                version,
                sha256,
                archive_sha256,
            },
        );
    }
    Ok(installed)
}

pub(super) fn inventory_string(inventory: &Inventory, path: &Path, key: &str) -> Option<String> {
    ["managed-binary", "binary-placement"]
        .into_iter()
        .filter_map(|kind| inventory.entry_for_path(kind, path))
        .find_map(|entry| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
}

/// The managed data directory, resolved the way setup resolves it; the
/// inventory and the placed binaries both live under it.
pub(super) fn load_current_inventory_root() -> Result<PathBuf, String> {
    if cfg!(windows) {
        return env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .map(|path| path.join("cortexkit"))
            .ok_or_else(|| {
                "LOCALAPPDATA is unavailable for managed upgrade discovery".to_string()
            });
    }
    if let Some(data_home) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(data_home).join("cortexkit"));
    }
    Ok(env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            "the user home directory is unavailable for managed upgrade discovery".to_string()
        })?
        .join(".local")
        .join("share")
        .join("cortexkit"))
}

/// A read-only view of the current inventory: see [`Inventory::load_snapshot`].
pub(super) fn load_current_inventory() -> Result<Inventory, String> {
    Inventory::load_snapshot(
        load_current_inventory_root()?.join("installer-manifest.json"),
        super::model::PlatformObservation::current()
            .to_string()
            .as_str(),
    )
}

fn tighten_upgrade_permissions(data_dir: &Path, inventory: &Inventory) -> Result<(), String> {
    file_modes::tighten_owned_directory(data_dir, 0o700)?;
    file_modes::tighten_owned_directory(&data_dir.join("bin"), 0o755)?;
    file_modes::tighten_owned_directory(&data_dir.join("cmd"), 0o755)?;
    file_modes::tighten_owned_directory(&data_dir.join("claustrum"), 0o700)?;
    file_modes::tighten_owned_directory(&data_dir.join("stores"), 0o700)?;
    for path in inventory.paths_for_kind("configuration") {
        if let Some(parent) = path.parent() {
            file_modes::tighten_owned_directory(parent, 0o700)?;
        }
    }
    for path in inventory
        .paths_for_kind("runtime-definition")
        .into_iter()
        .chain(inventory.paths_for_kind("runtime-registration"))
    {
        if let Some(parent) = path.parent() {
            file_modes::tighten_owned_directory(parent, 0o755)?;
        }
    }
    file_modes::tighten_owned_file(&data_dir.join("installer-manifest.json"), 0o644)?;
    file_modes::tighten_owned_file(&data_dir.join("claustrum/master.key"), 0o600)?;
    file_modes::tighten_inventory_files(inventory)
}

/// Discover owned binaries and absent later companions beside an owned daemon.
#[cfg(all(test, unix))]
fn discover_managed_upgrade_targets(
    inventory: &Inventory,
    executable: &Path,
    _daemon_catalog: Option<&DaemonCatalogBuild>,
) -> Result<Vec<ManagedUpgradeTarget>, String> {
    discover_with_catalog(inventory, executable, &[], &mut Vec::new())
}

fn discover_with_catalog(
    inventory: &Inventory,
    executable: &Path,
    catalog: &[CatalogEntry],
    diagnostics: &mut Vec<String>,
) -> Result<Vec<ManagedUpgradeTarget>, String> {
    let owned = components::owned_binary_paths(inventory);
    let executable = canonical_or_original(executable);
    let mut targets = Vec::new();
    let installed = upgrade_components(inventory, &owned);
    #[cfg(target_os = "linux")]
    if installed.contains(&Component::Core) {
        if let super::desktop_session::DesktopSession::MissingLibrary(library) =
            super::desktop_session::current()
        {
            diagnostics.push(format!(
                "{MENU_BINARY} not in the upgrade roster: could not load {library}"
            ));
        }
    }
    for target in upgrade_roster(installed) {
        if target.is_plexus_catalog() {
            let data_dir = inventory
                .manifest()
                .parent()
                .ok_or("inventory has no data directory")?;
            let destination = super::plexus_catalog::path(data_dir);
            let installed_archive_sha256 =
                super::plexus_catalog::installed_archive(&destination, inventory)?;
            targets.push(ManagedUpgradeTarget {
                target,
                destination,
                installed_version: String::new(),
                installed_archive_sha256,
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            });
            continue;
        }
        let destination = if target.is_self_replacing() {
            owned
                .iter()
                .find(|path| canonical_or_original(path) == executable)
                .cloned()
        } else if target.component == Component::AlfonsoDesktop {
            // A missing or changed app is left alone and holds nothing up.
            let (place, state) = super::desktop::update_place(inventory)?;
            (state == super::desktop::Managed::Yes).then_some(place.app)
        } else {
            owned_program(&owned, target.binary).map(Path::to_path_buf)
        };
        let destination = destination.or_else(|| {
            if !target.is_plexus_admin() {
                return None;
            }
            let home = owned_module_program(&owned, Component::Plexus)?.parent()?;
            let destination = home.join(components::platform_binary(target.binary));
            fs::symlink_metadata(&destination)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                .then_some(destination)
        });
        let Some(destination) = destination else {
            if super::components::is_later_companion(target.component, target.binary) {
                let anchor = if target.component == Component::Core {
                    owned
                        .iter()
                        .find(|path| {
                            path.file_name().is_some_and(|name| {
                                name == super::components::platform_binary("ck-subc").as_str()
                            })
                        })
                        .map(PathBuf::as_path)
                } else {
                    owned_module_program(&owned, target.component)
                };
                if let Some(anchor) = anchor {
                    let binary_home =
                        if cfg!(target_os = "macos") && target.component == Component::Core {
                            super::daemon_bundle::binary_home(anchor)?
                        } else {
                            anchor
                                .parent()
                                .expect("owned program has a parent")
                                .to_path_buf()
                        };
                    let destination = components::desired_binary_path(&binary_home, target.binary);
                    // An occupied path is never adopted or executed by upgrade.
                    // The ownership gate reports it as an unowned binary.
                    if fs::symlink_metadata(&destination)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    {
                        targets.push(ManagedUpgradeTarget {
                            target,
                            destination,
                            installed_version: String::new(),
                            installed_archive_sha256: None,
                            registration_channel_missing: false,
                            waiting_archive_sha256: None,
                        });
                    }
                }
            }
            continue;
        };
        let missing_admin =
            target.is_plexus_admin() && owned_program(&owned, target.binary).is_none();
        if !missing_admin && !destination.is_file() {
            return Err(format!(
                "refusal: inventory-owned {target} destination is missing: {}",
                destination.display()
            ));
        }
        let installed_version = if missing_admin {
            String::new()
        } else if target.component == Component::AlfonsoDesktop {
            inventory_string(inventory, &destination, "version").unwrap_or_default()
        } else {
            installed_version(target, &destination, inventory, catalog, diagnostics)
        };
        let installed_archive_sha256 = inventory_string(inventory, &destination, "archive_sha256");
        let waiting = (target.component == Component::AlfonsoDesktop)
            .then(|| super::waiting_app::find(inventory.manifest().parent()?))
            .flatten();
        targets.push(ManagedUpgradeTarget {
            target,
            destination,
            installed_version,
            installed_archive_sha256,
            registration_channel_missing: false,
            waiting_archive_sha256: waiting.map(|waiting| waiting.record.archive_sha256),
        });
    }
    Ok(targets)
}

fn installed_version(
    target: UpgradeTarget,
    destination: &Path,
    inventory: &Inventory,
    catalog: &[CatalogEntry],
    diagnostics: &mut Vec<String>,
) -> String {
    if components::digest_only_binary(target.binary) {
        return "version not reported".into();
    }
    if let Some(entry) = target
        .module_id()
        .and_then(|id| catalog.iter().find(|entry| entry.module_id == id))
    {
        let version = entry.module_version.as_deref();
        let commit = entry
            .provenance
            .as_ref()
            .and_then(|p| p.build_git_sha.as_deref());
        diagnostics.push(format!(
            "{target}: running version {version:?}, build commit {commit:?}"
        ));
        if let Some(version) = version.and_then(comparable_version) {
            return version.to_owned();
        }
    }
    #[cfg(feature = "test-support")]
    if let Some(version) = test_installed_version(target) {
        return version;
    }
    if let Some(version) = inventory_string(inventory, destination, "version") {
        if let Some(version) = comparable_version(&version) {
            return version.to_owned();
        }
        diagnostics.push(format!("{target}: invalid recorded version {version:?}"));
    }
    match binary_version(destination) {
        Ok(version) => version,
        Err(error) => {
            diagnostics.push(format!("{target}: {error}"));
            VERSION_UNKNOWN.into()
        }
    }
}

#[cfg(feature = "test-support")]
/// `CK_TEST_<LABEL>_VERSION` for any roster binary, the label upper-cased
/// with its `ck-` prefix dropped and dashes as underscores: `ck-subc-mcp` →
/// `CK_TEST_SUBC_MCP_VERSION`, `ck` → `CK_TEST_CK_VERSION`. Derived rather
/// than listed so a binary the roster gains is coverable by the CLI fixtures
/// on Windows, where a shell-script fake cannot be executed for its version.
fn test_installed_version(target: UpgradeTarget) -> Option<String> {
    let label = target.label();
    let stem = label.strip_prefix("ck-").unwrap_or(label);
    let key = format!(
        "CK_TEST_{}_VERSION",
        stem.to_ascii_uppercase().replace('-', "_")
    );
    env::var_os(key).map(|version| version.to_string_lossy().into_owned())
}

/// Combines inventory and installed binary versions with the release check.
pub fn observed_upgrade_targets(
    metadata: &UpdateMetadata,
    discovered: &[ManagedUpgradeTarget],
    roster: Result<BTreeSet<String>, String>,
    index: Option<&ReleaseIndex>,
) -> UpgradeObserved {
    let first_placements = discovered
        .iter()
        .filter(|item| item.is_first_placement())
        .map(|item| item.target)
        .collect();
    let installed = discovered
        .iter()
        .filter(|item| !item.is_first_placement())
        .map(|item| {
            (
                item.target.label().to_string(),
                InstalledBinary {
                    version: item.installed_version.clone(),
                    sha256: None,
                    archive_sha256: item.installed_archive_sha256.clone(),
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut observed = observed_from_metadata(metadata, &installed, &first_placements);
    observed.desktop_repair = cfg!(any(windows, target_os = "linux"))
        && discovered.iter().any(|item| {
            item.target.component == Component::AlfonsoDesktop
                && item.installed_archive_sha256.is_some()
        });
    // Nothing is left to download for a version that only waits until the app
    // is closed.
    for item in discovered {
        let listed = metadata
            .targets
            .get(item.target.label())
            .and_then(|release| release.sha256.as_deref());
        if item
            .waiting_archive_sha256
            .as_deref()
            .is_some_and(|waiting| listed.is_some_and(|sha| sha.eq_ignore_ascii_case(waiting)))
        {
            observed
                .targets
                .insert(item.target.label().into(), UpgradeState::Current);
        } else if item.target.component == Component::AlfonsoDesktop {
            observed.app_needs_newer_system = super::data_directory()
                .ok()
                .and_then(|root| super::waiting_app::refused(&root))
                .filter(|refused| {
                    listed.is_some_and(|sha| sha.eq_ignore_ascii_case(&refused.archive_sha256))
                })
                .map(|refused| refused.sentence);
        }
    }
    let platform = components::host_alpha_target();
    let grouped: Vec<_> = observed
        .roster
        .iter()
        .copied()
        .filter(|target| target.component.stops_before_upgrade_on(platform))
        .collect();
    for target in grouped
        .iter()
        .copied()
        .filter(|target| target.module_id().is_some())
    {
        let members = || {
            grouped
                .iter()
                .copied()
                .filter(|member| member.component == target.component)
        };
        if members().any(|member| {
            matches!(
                observed.target_state(member),
                UpgradeState::UpdateAvailable { .. }
            )
        }) && members().all(|member| observed.release(member) == ReleaseAvailability::Available)
        {
            for member in members() {
                if observed.target_state(member) == UpgradeState::Current {
                    let release = &metadata.targets[member.label()];
                    observed.targets.insert(
                        member.label().into(),
                        UpgradeState::UpdateAvailable {
                            from: if release.reports_release_version {
                                installed[member.label()].version.clone()
                            } else {
                                String::new()
                            },
                            to: release.version.clone(),
                            reason: Some("upgrading the module and worker together".into()),
                        },
                    );
                }
            }
        }
    }
    let plexus = observed
        .roster
        .iter()
        .copied()
        .filter(|target| target.component == Component::Plexus && !target.is_local_mcp())
        .collect::<Vec<_>>();
    if plexus.len() == 3
        && plexus.iter().any(|target| {
            matches!(
                observed.target_state(*target),
                UpgradeState::UpdateAvailable { .. }
            )
        })
        && plexus.iter().all(|target| {
            metadata
                .targets
                .get(target.label())
                .is_some_and(|release| release.sha256.is_some())
        })
    {
        // A release is placed as one group; even a byte-identical program is
        // checked in the same transaction as the changed program or catalog.
        for target in plexus
            .into_iter()
            .filter(|target| !target.is_plexus_catalog())
        {
            if observed.target_state(target) == UpgradeState::Current {
                let release = &metadata.targets[target.label()];
                observed.targets.insert(
                    target.label().to_owned(),
                    UpgradeState::UpdateAvailable {
                        from: if release.reports_release_version {
                            installed[target.label()].version.clone()
                        } else {
                            String::new()
                        },
                        to: release.version.clone(),
                        reason: Some("upgrading the Plexus programs and catalog together".into()),
                    },
                );
            }
        }
    }
    observed.registration_channels_to_add = discovered
        .iter()
        .filter(|item| item.registration_channel_missing)
        .map(|item| item.target)
        .collect();
    observed.installed_core_version = discovered
        .iter()
        .find(|item| item.target.is_daemon() && !item.version_is_unknown())
        .map(|item| item.installed_version.clone());
    if let Some(index) = index {
        let core = index.components.get(Component::Core.label());
        observed.available_core_version = core.and_then(|entry| entry.version.clone());
        if let super::PlatformObservation::Supported(platform) = observed.platform {
            // Older Linux installation records can still need the menu and icon repair.
            observed.desktop_repair |= cfg!(target_os = "linux")
                && index
                    .components
                    .get(Component::AlfonsoDesktop.label())
                    .and_then(|entry| entry.assets.get(platform.label()))
                    .is_some_and(|assets| assets.contains_key(Component::AlfonsoDesktop.label()));
            for &target in &observed.roster {
                // Check programs upgrade would place, including newly added companions.
                // The component binary table excludes ck itself and non-binary assets.
                if target.binary != MENU_BINARY
                    && !components::component_binaries_for_target(target.component, platform)
                        .contains(&target.binary)
                {
                    continue;
                }
                let Some(entry) = index.components.get(target.component.label()) else {
                    // No indexed release is different from an incomplete indexed release.
                    continue;
                };
                if entry
                    .assets
                    .get(platform.label())
                    .is_some_and(|assets| assets.contains_key(target.binary))
                {
                    if target.component == Component::AlfonsoDesktop {
                        if let Err(reason) = super::desktop::listed_program(index, platform) {
                            observed.releases.insert(
                                target.label().into(),
                                ReleaseAvailability::Unresolvable { reason },
                            );
                        }
                    }
                    continue;
                }
                observed.releases.insert(
                    target.label().into(),
                    ReleaseAvailability::NotYetPublished {
                        release_tag: entry.release.clone(),
                        missing_asset: format!("{}-{}.zip", target.binary, platform.label()),
                    },
                );
            }
        }
        observed.requires_core = Component::ALL
            .into_iter()
            .filter_map(|component| {
                index
                    .components
                    .get(component.label())
                    .and_then(|entry| entry.requires_core.clone())
                    .map(|floor| (component, floor))
            })
            .collect();
        observed.stores = index.store_formats();
    }
    // Archive digests cannot rule out a downgrade when the version is missing.
    // An atomic release must also leave its other programs and assets untouched.
    for item in discovered.iter().filter(|item| item.version_is_unknown()) {
        let unknown = item.target;
        for &target in &observed.roster {
            let atomic_sibling = target.component == unknown.component
                && target.is_local_mcp() == unknown.is_local_mcp()
                && (target.component.stops_before_upgrade_on(platform)
                    || target.component == Component::Plexus);
            // Message hub companions need the matching daemon to activate them.
            let daemon_group = |t: UpgradeTarget| {
                t.is_daemon() || matches!(t.binary, "ck-nats-engine" | "ck-nats-server")
            };
            if target == unknown
                || atomic_sibling
                || (daemon_group(target) && daemon_group(unknown))
            {
                let source = observed
                    .skipped_for_unknown_version
                    .entry(target)
                    .or_insert(unknown);
                if target == unknown {
                    *source = unknown;
                }
                observed
                    .targets
                    .insert(target.label().into(), UpgradeState::Current);
            }
        }
    }
    // A missing program for NVIDIA cards comes with a new version of the engine
    // and is never an update of its own; until then, `ck setup synapse` adds it.
    let engine_changes = observed.roster.iter().any(|target| {
        target.module_id() == Some("synapse")
            && matches!(
                observed.target_state(*target),
                UpgradeState::UpdateAvailable { .. }
            )
    });
    if !engine_changes {
        for item in discovered.iter().filter(|item| {
            item.is_first_placement()
                && cuda_bundle::is_worker(item.target.component, item.target.binary)
        }) {
            observed.roster.retain(|target| *target != item.target);
            observed.targets.remove(item.target.label());
            observed.releases.remove(item.target.label());
            observed.skipped_for_unknown_version.remove(&item.target);
        }
    }
    match roster {
        Ok(modules) => {
            observed.supervised_modules = modules;
            observed.daemon_unreachable_reason = None;
        }
        Err(reason) => {
            observed.supervised_modules = BTreeSet::new();
            observed.daemon_unreachable_reason = Some(reason);
        }
    }
    observed
}

/// The concrete command backend keeps mutation at the inventory-owned
/// destinations while its control calls go through `ck`'s established command
/// surface. Daemon activation deliberately uses the OS service manager rather
/// than a supervisor restart request.
pub struct SystemUpgradeBackend {
    module_control: Option<super::ModuleControl>,
    decision: Option<super::protected::Decision>,
    app_hold: Option<InstallHold>,
    rollback_prompt: Option<journal::RollbackPrompt>,
    runner: Box<dyn super::runtime::CommandRunner>,
    journal_activations: BTreeMap<String, usize>,
    /// A moment before this upgrade restarted the service.
    daemon_restarted_after: Option<SystemTime>,
    core_cut: CoreCut,
    plexus_admin_verified: bool,
    grouped_placement: bool,
    menu_before: Option<super::menu_lifecycle::QuitState>,
    health_before: health::HealthBefore,
    platform: AlphaTarget,
    targets: BTreeMap<String, ManagedUpgradeTarget>,
    executable: PathBuf,
    subc: Option<PathBuf>,
    /// Looks for the service's connection file when `subc` is empty. An update that starts right after
    /// the computer did can plan before the service has written that file.
    find_connection: Box<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    /// Fixed at construction so inventory changes cannot redirect config writes.
    config_path: PathBuf,
    assets: ReleaseUpgradeAssetFetcher,
    index_published: bool,
    inventory: Inventory,
    prepared: WaitingAssets,
    /// Per target, the identity of the verified file just placed at its
    /// destination: the inode on Unix, the file's SHA-256 on Windows (see
    /// `destination_inode`). It is captured right after placement, before
    /// activation, so post-activation verification can check that the
    /// destination still holds the file this upgrade verified and placed, not a
    /// file something else put there in the meantime.
    activated_inodes: BTreeMap<String, String>,
    /// Missing later companions roll back to absence, not to a copied image.
    new_companions: BTreeSet<String>,
    expected_versions: BTreeMap<String, String>,
    /// The planner's `from` per target, empty for a binary that prints its own
    /// crate version (see `version_transition`). The completion line renders
    /// this rather than the binary's self-report so the plan and the result
    /// spell the same transition.
    planned_from: BTreeMap<String, String>,
    supervised_modules: BTreeSet<String>,
    left_stopped: BTreeSet<String>,
    /// The vault can't read its key, so nothing that needs the vault can be set up.
    keyring_is_closed: bool,
    approval: approval::Approval,
    rollback: RollbackRule,
    in_place: in_place::InPlace,
    /// Whether this update took the program for NVIDIA cards away.
    nvidia_part_removed: bool,
    /// Where the backend's own lines go, fixed when it is built.
    lines: Lines,
}

const NVIDIA_PART_REMOVED: &str = "Local AI Engine: the part for NVIDIA cards was removed, because this computer has no NVIDIA driver.";

/// What decides whether a part that doesn't work goes back to its old version.
#[derive(Default)]
struct RollbackRule {
    /// Nobody is there to ask, or to start the command again.
    unattended: bool,
    data_changes: BTreeMap<String, super::upgrade_backup::DataChange>,
    /// Databases to copy again once their module has stopped.
    final_copies: BTreeMap<String, super::store_snapshot::StorePlan>,
    store_probes: BTreeMap<String, super::upgrade_backup::StoreProbes>,
    stopped_copies: BTreeMap<&'static str, super::upgrade_backup::StoppedRefresh>,
    helpers_before_stores: BTreeSet<String>,
    store_refusals: BTreeSet<Component>,
    /// New versions that were started in the open transaction, or may have been.
    started: BTreeSet<&'static str>,
    /// Modules for which the open transaction says already that recovery finishes
    /// their update.
    decided: BTreeSet<&'static str>,
    /// The new version stays although it doesn't work, because the old one
    /// can't use the data any more.
    data_keeps_new: bool,
    /// Modules whose data from before the update is back.
    data_back: BTreeSet<&'static str>,
    #[cfg(test)]
    holds_lock: bool,
}

#[derive(Default)]
struct CoreCut {
    captured: bool,
    nats: Option<super::nats_migration::Migration>,
    deferred: BTreeSet<String>,
}

fn nats_companion(target: UpgradeTarget) -> bool {
    target.component == Component::Core
        && matches!(target.binary, "ck-nats-engine" | "ck-nats-server")
}

fn default_upgrade_config_path() -> PathBuf {
    // Unit tests must supply an explicit config path instead of consulting user config.
    #[cfg(test)]
    panic!("an upgrade test backend must receive an explicit config path");
    #[cfg(not(test))]
    subc_daemon::daemon_config::default_config_path()
}

pub(super) fn upgrade_config_path(inventory: &Inventory) -> PathBuf {
    inventory
        .paths_for_kind("configuration")
        .into_iter()
        .next()
        .unwrap_or_else(default_upgrade_config_path)
}

/// Where [`SystemUpgradeBackend`] sends its own lines: the completion line
/// after each verified target, and cleanup warnings (a previous image or a
/// rollback copy it couldn't delete). Chosen when the backend is built, so
/// nothing it does from then on can print in the wrong mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpgradeOutput {
    /// `ck upgrade`: completion lines on stdout, warnings on stderr.
    Terminal,
    /// Leave stdout to the machine-readable result.
    Json,
    /// The terminal app owns the screen, where a stray write would corrupt
    /// the frame. Nothing is printed: warnings are kept for
    /// [`SystemUpgradeBackend::take_warnings`], and the app reports each
    /// completed target itself.
    Kept,
}

/// The one place the backend's lines leave it.
#[derive(Debug)]
struct Lines {
    output: UpgradeOutput,
    kept: Vec<String>,
    /// What went to the terminal, so tests can see which branch each line
    /// took without capturing the process's own stdout and stderr.
    #[cfg(test)]
    printed: Vec<String>,
}

impl Lines {
    fn new(output: UpgradeOutput) -> Self {
        Self {
            output,
            kept: Vec::new(),
            #[cfg(test)]
            printed: Vec::new(),
        }
    }

    fn completed(&mut self, line: String) {
        match self.output {
            UpgradeOutput::Terminal => {
                super::restart_wait::elapsed::heard();
                println!("{line}");
                #[cfg(test)]
                self.printed.push(line);
            }
            UpgradeOutput::Json => eprintln!("{line}"),
            UpgradeOutput::Kept => {}
        }
    }
}

impl SystemUpgradeBackend {
    #[doc(hidden)]
    pub fn set_module_control(&mut self, control: Option<super::ModuleControl>) {
        self.module_control = control;
    }

    #[doc(hidden)]
    pub fn set_lifecycle_decision(&mut self, decision: super::protected::Decision) {
        self.decision = Some(decision);
    }

    fn person_stopped(&self) -> bool {
        self.lifecycle().person_stopped()
    }

    fn lifecycle(&self) -> super::protected::Lifecycle {
        self.decision
            .map(super::protected::Decision::lifecycle)
            .unwrap_or_default()
    }

    pub(super) fn retain_app_hold(&mut self, hold: InstallHold) {
        self.app_hold = Some(hold);
    }
    fn capture_core_cut(&mut self, target: UpgradeTarget) -> Result<(), String> {
        if !target.is_daemon() && !nats_companion(target) {
            return Ok(());
        }
        if !self.core_cut.captured {
            let daemon = self
                .targets
                .values()
                .find(|t| t.target.is_daemon())
                .map(|t| t.destination.as_path())
                .unwrap_or(&self.target(target)?.destination);
            let home = super::daemon_bundle::binary_home(daemon)?;
            let connection = self
                .subc
                .clone()
                .unwrap_or_else(subc_daemon::bootstrap::connection_file_path);
            self.core_cut.nats = super::nats_migration::Migration::capture(
                &self.config_path,
                &home,
                &connection,
                &self.inventory,
            )?;
            self.core_cut.captured = true;
        }
        Ok(())
    }

    /// The backend that executes a plan. The caller must already hold the
    /// install lock it took before discovering `targets` (see
    /// [`lock_and_discover_upgrade_targets`]): the plan and everything this
    /// backend does then come from one locked view of the install.
    pub fn new(
        executable: impl Into<PathBuf>,
        subc: Option<PathBuf>,
        targets: Vec<ManagedUpgradeTarget>,
        index: SignedIndex,
        output: UpgradeOutput,
    ) -> Result<Self, String> {
        let platform = match super::model::PlatformObservation::current() {
            super::model::PlatformObservation::Supported(platform) => platform,
            super::model::PlatformObservation::Unsupported(host) => {
                let supported: Vec<&str> = AlphaTarget::ALL.iter().map(|t| t.label()).collect();
                return Err(format!(
                    "unsupported-platform: {host} (alpha supports: {})",
                    supported.join(", ")
                ));
            }
        };
        let data_dir = load_current_inventory_root()?;
        let manifest = data_dir.join("installer-manifest.json");
        if !super::install_lock::InstallHold::is_held(&manifest) {
            return Err(
                "internal: ck upgrade must take the install lock before it discovers what to upgrade"
                    .into(),
            );
        }
        let inventory = Inventory::load_locked(
            manifest,
            super::model::PlatformObservation::current()
                .to_string()
                .as_str(),
            "ck upgrade",
            super::install_lock::WAIT,
        )?;
        tighten_upgrade_permissions(&data_dir, &inventory)?;
        super::upgrade_workspace::clear_left_over();
        super::upgrade_prefetch::set_service(subc.as_deref());
        let config_path = upgrade_config_path(&inventory);
        let mut backend = Self::with_inventory(
            platform,
            executable,
            config_path,
            targets,
            index,
            inventory,
            output,
        );
        backend.subc = subc;
        Ok(backend)
    }

    /// Builds the backend over an inventory already loaded, first sweeping
    /// the previous images earlier replacements left behind. Their warnings
    /// go where `output` sends every other line. The configuration path is
    /// explicit even when the inventory has no record of that file.
    fn with_inventory(
        platform: AlphaTarget,
        executable: impl Into<PathBuf>,
        config_path: impl Into<PathBuf>,
        targets: Vec<ManagedUpgradeTarget>,
        index: SignedIndex,
        inventory: Inventory,
        output: UpgradeOutput,
    ) -> Self {
        let lines = Lines::new(output);
        let expected_versions = targets
            .iter()
            .map(|item| {
                (
                    item.target.label().to_string(),
                    item.installed_version.clone(),
                )
            })
            .collect();
        let new_companions = targets
            .iter()
            .filter(|item| {
                item.installed_version.is_empty()
                    && super::components::is_later_companion(
                        item.target.component,
                        item.target.binary,
                    )
            })
            .map(|item| item.target.label().to_string())
            .collect();
        Self {
            platform,
            module_control: None,
            decision: None,
            runner: Box::new(crate::setup::runtime::SystemCommandRunner),
            core_cut: CoreCut::default(),
            plexus_admin_verified: false,
            grouped_placement: false,
            menu_before: None,
            health_before: health::HealthBefore::default(),
            app_hold: None,
            rollback_prompt: None,
            journal_activations: BTreeMap::new(),
            daemon_restarted_after: None,
            targets: targets
                .into_iter()
                .map(|item| (item.target.label().to_string(), item))
                .collect(),
            executable: executable.into(),
            subc: None,
            find_connection: Box::new(|| {
                connection_file::discover_reachable(None)
                    .ok()
                    .map(|found| found.discovered.path)
            }),
            config_path: config_path.into(),
            assets: ReleaseUpgradeAssetFetcher::from_signed_index(index),
            index_published: false,
            inventory,
            prepared: WaitingAssets::default(),
            activated_inodes: BTreeMap::new(),
            new_companions,
            expected_versions,
            planned_from: BTreeMap::new(),
            supervised_modules: BTreeSet::new(),
            left_stopped: BTreeSet::new(),
            keyring_is_closed: false,
            approval: approval::Approval::default(),
            rollback: RollbackRule::default(),
            in_place: in_place::InPlace::default(),
            nvidia_part_removed: false,
            lines,
        }
    }

    /// What this update does to databases, for the decision on a rollback.
    #[doc(hidden)]
    pub fn set_data_changes(&mut self, backup: &super::UpgradeBackupPlan, backed_up: bool) {
        self.rollback.data_changes = backup.data_changes(backed_up);
        self.rollback.final_copies = backup.final_copies(backed_up);
        self.rollback.store_probes = backup.store_probes(backed_up);
        self.rollback.helpers_before_stores = backup.helpers_before_stores();
    }

    /// Nobody can answer a question, and nobody is there to start the command
    /// again.
    #[doc(hidden)]
    pub fn set_unattended(&mut self) {
        self.rollback.unattended = true;
    }

    /// The last failed part kept its new version because of its data.
    #[doc(hidden)]
    pub fn kept_new_because_of_data(&self) -> bool {
        self.rollback.data_keeps_new
    }

    /// What an unattended run says about permissions after it went back. For a
    /// person at a terminal, the way back has said it already.
    pub(super) fn permissions_for_run(&self) -> Option<String> {
        self.permissions_back().filter(|_| self.rollback.unattended)
    }

    /// The next update finds out how the hand-over of the service ended.
    #[doc(hidden)]
    pub fn is_left_open(&self) -> bool {
        self.in_place.unknown()
    }

    /// Modules of the open transaction whose new version may have updated their
    /// databases, and what is known about those.
    fn updated_data(&self) -> Vec<(&'static str, super::upgrade_backup::DataChange)> {
        use super::upgrade_backup::DataChange;
        let mut modules: Vec<_> = self
            .rollback
            .started
            .iter()
            .filter_map(|label| self.targets.get(*label)?.target.component.module_id())
            .map(|module| (module, self.data_change(module)))
            .filter(|(_, change)| *change != DataChange::Same)
            .collect();
        modules.dedup();
        modules
    }

    /// Without an approval the service isn't even asked to start anything.
    fn forget_refused_start(&mut self, target: UpgradeTarget) {
        if self
            .module_control
            .as_ref()
            .is_some_and(super::ModuleControl::stopped)
        {
            self.rollback.started.remove(target.label());
        }
    }

    /// Everything that belongs to the new version is in its place now. After a
    /// cut-off, keep all of it.
    fn note_complete_placement(&mut self, target: UpgradeTarget) -> Result<(), String> {
        match target.component.module_id() {
            Some(_) => self.inventory.keep_new_version(Vec::new()),
            None => Ok(()),
        }
    }

    fn a_new_version_must_stay(&mut self) -> bool {
        self.note_unasked_starts();
        self.updated_data()
            .iter()
            .any(|(_, change)| *change == super::upgrade_backup::DataChange::Unknown)
    }

    fn data_change(&self, module: &str) -> super::upgrade_backup::DataChange {
        self.rollback
            .data_changes
            .get(module)
            .copied()
            .unwrap_or(super::upgrade_backup::DataChange::Unknown)
    }

    fn publish_index_once(&mut self) -> Result<(), String> {
        if !self.index_published {
            super::index_publication::publish_kept(
                &mut self.inventory,
                self.assets.signed_index(),
                self.approval.kept_list.as_deref(),
            )?;
            self.index_published = true;
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn finish_index_publication(&mut self) -> Result<(), String> {
        self.publish_index_once()?;
        super::index_publication::prune(self.inventory.manifest());
        Ok(())
    }

    /// Keep the archives of parts that were not updated for the next try.
    #[doc(hidden)]
    pub fn finish_downloads(&self, report: &UpgradeExecutionReport) {
        if report.app_failure().is_none() && report.needs_approval().is_empty() {
            if let Some(cache) = self.inventory.archive_cache() {
                cache.remove();
            }
        }
    }

    /// Downloads can outlast access to the key in this shell. Check again before
    /// placing any part of the update.
    #[doc(hidden)]
    pub fn check_vault_before_replacement(
        &mut self,
        plan: &super::UpgradePlan,
        run: Option<&super::update_run::UpdateRun>,
    ) -> Result<(), String> {
        if !cfg!(target_os = "macos") || self.person_stopped() {
            return Ok(());
        }
        if let Some(auth) = plan
            .operations
            .iter()
            .find_map(|operation| match operation {
                super::UpgradeOperation::GrantMessageKeys { target } => {
                    self.targets.get(target.label())
                }
                _ => None,
            })
        {
            check_vault_shell(&auth.destination, &mut *self.runner, run)?;
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn finish_menu_upgrade(
        &mut self,
        plan: &super::UpgradePlan,
        result: &Result<UpgradeExecutionReport, super::UpgradeExecutionFailure>,
    ) {
        use super::{desktop_session, menu_lifecycle};

        let report = result.as_ref().unwrap_or_else(|failure| &failure.report);
        let finished = |binary| {
            report.evidence.iter().any(|evidence| {
                evidence.target.binary == binary
                    && evidence.stage == "post-verification"
                    && !result.as_ref().is_err_and(|failure| {
                        failure.target == evidence.target && failure.stage == evidence.stage
                    })
            })
        };
        let before = self.menu_before.take();
        if !finished(MENU_BINARY) && !before.is_some_and(|state| state.was_running) {
            return;
        }
        let Some(menu) = self
            .targets
            .values()
            .find(|item| item.target.binary == MENU_BINARY)
        else {
            return;
        };
        let path = &menu.destination;
        let ck_pending = plan.operations.iter().any(|operation| {
            matches!(operation, super::UpgradeOperation::PostVerify { target } if target.is_self_replacing())
        }) && !finished("ck");
        let notice = if ck_pending || !finished(MENU_BINARY) {
            Some(format!(
                "The CortexKit menu was not started. {}",
                menu_lifecycle::manual_launch(path)
            ))
        } else if let Some(before) = before {
            #[cfg(target_os = "linux")]
            {
                menu_lifecycle::restart_after_quit(path, before)
            }
            #[cfg(not(target_os = "linux"))]
            if before.was_running
                && desktop_session::current() == desktop_session::DesktopSession::Ready
            {
                menu_lifecycle::launch_warning(path)
            } else if before.login_entry_present {
                Some("The CortexKit menu was not started. It opens at the next sign-in.".into())
            } else {
                Some(menu_lifecycle::manual_launch(path))
            }
        } else if desktop_session::current() == desktop_session::DesktopSession::Ready {
            menu_lifecycle::initialize_and_launch(path)
        } else {
            Some(menu_lifecycle::manual_launch(path))
        };
        if let Some(notice) = notice {
            self.menu_notice(notice);
        }
    }

    fn menu_notice(&mut self, message: String) {
        if self.lines.output == UpgradeOutput::Kept {
            self.lines.kept.push(message);
        } else {
            self.lines.completed(message);
        }
    }

    #[doc(hidden)]
    pub fn publish_without_upgrade(index: &SignedIndex) -> Result<(), String> {
        Self::publish_without_upgrade_for_run(index, None)
    }

    #[doc(hidden)]
    pub fn publish_without_upgrade_for_run(
        index: &SignedIndex,
        run: Option<&super::update_run::UpdateRun>,
    ) -> Result<(), String> {
        let manifest = current_manifest()?;
        let mut inventory = Inventory::load_locked(
            &manifest,
            &super::PlatformObservation::current().to_string(),
            "ck upgrade",
            super::install_lock::WAIT,
        )?;
        super::index_publication::publish_for_run(&mut inventory, index, None, run)?;
        super::index_publication::prune(&manifest);
        Ok(())
    }

    /// The warnings kept under [`UpgradeOutput::Kept`], oldest first; always
    /// empty under [`UpgradeOutput::Terminal`], which printed them.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lines.kept)
    }

    /// What the person reads when this update took the program for NVIDIA cards
    /// away. A terminal has shown it already.
    pub fn removed_nvidia_part(&self) -> Option<&'static str> {
        self.nvidia_part_removed.then_some(NVIDIA_PART_REMOVED)
    }

    pub fn set_supervised_modules(&mut self, modules: BTreeSet<String>) {
        self.supervised_modules = modules;
    }

    pub fn is_module_supervised(&self, target: UpgradeTarget) -> bool {
        target
            .module_id()
            .is_some_and(|id| self.supervised_modules.contains(id))
    }

    pub fn set_expected_version(&mut self, target: UpgradeTarget, version: String) {
        self.expected_versions
            .insert(target.label().to_string(), version);
    }

    pub fn set_planned_from(&mut self, target: UpgradeTarget, from: String) {
        self.planned_from.insert(target.label().to_string(), from);
    }

    fn completion_line(&self, target: UpgradeTarget) -> String {
        let from = self
            .planned_from
            .get(target.label())
            .cloned()
            .unwrap_or_else(|| {
                self.targets
                    .get(target.label())
                    .expect("a completed upgrade has a discovered target")
                    .installed_version
                    .clone()
            });
        let to = self
            .expected_versions
            .get(target.label())
            .expect("a completed upgrade has an expected version");
        if let Some(down) = self.module_still_down(target) {
            down.result_line()
        } else if self.module_left_stopped(target) {
            format!(
                "upgraded {}; left stopped",
                super::model::version_transition(&target.to_string(), &from, to)
            )
        } else {
            upgraded_line(target, &from, to)
        }
    }

    fn target(&self, target: UpgradeTarget) -> Result<&ManagedUpgradeTarget, String> {
        self.targets
            .get(target.label())
            .ok_or_else(|| format!("refusal: {target} is not a managed inventory target"))
    }

    fn ck_command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        if let Some(subc) = &self.subc {
            command.arg("--subc").arg(subc);
        }
        command
    }

    fn prepare_download(&mut self, target: UpgradeTarget) -> Result<PreparedUpgradeAsset, String> {
        // It may have been unpacked while the other programs downloaded.
        let ready = self
            .assets
            .asset(target, self.platform)
            .and_then(super::upgrade_prefetch::take_unpacked);
        if let Some(prepared) = ready {
            return prepared.map_err(|error| error.to_string());
        }
        // On macOS an app needs system tools, and every program can come in one.
        if self.platform.is_macos() {
            super::upgrade_assets::prepare_upgrade_asset_with_runner(
                &mut self.assets,
                target,
                self.platform,
                &mut self.runner,
            )
        } else {
            prepare_upgrade_asset(&mut self.assets, target, self.platform)
        }
        .map_err(|error| error.to_string())
    }

    fn run_ck(&self, args: &[&str]) -> Result<String, String> {
        self.run_ck_with_error(args).map_err(|(_, message)| message)
    }

    fn run_ck_with_error(&self, args: &[&str]) -> Result<String, (Option<String>, String)> {
        let output = self.ck_command().args(args).output().map_err(|error| {
            (
                None,
                format!("could not run ck {}: {error}", args.join(" ")),
            )
        })?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            let code = ck_error_code(&output.stdout);
            Err((
                code,
                format!(
                    "ck {} exited {}: {}",
                    args.join(" "),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ))
        }
    }

    fn module_is_off(&mut self, module: &str) -> bool {
        self.run_ck_with_runner(&["--json", "module", "list"])
            .ok()
            .and_then(|output| serde_json::from_str::<Value>(&output).ok())
            .and_then(|list| {
                list["modules"].as_array()?.iter().find_map(|row| {
                    (row["module_id"].as_str() == Some(module)).then(|| module_is_switched_off(row))
                })
            })
            .unwrap_or(false)
    }

    fn run_ck_with_runner(&mut self, args: &[&str]) -> Result<String, String> {
        let mut command = Vec::new();
        if let Some(subc) = &self.subc {
            command.extend(["--subc".into(), subc.to_string_lossy().into_owned()]);
        }
        command.extend(args.iter().map(|arg| (*arg).to_owned()));
        let output = self
            .runner
            .run(&self.executable.to_string_lossy(), &command)?;
        if output.success {
            Ok(output.stdout)
        } else {
            Err(format!(
                "ck {} failed: {}",
                args.join(" "),
                output.explanation()
            ))
        }
    }

    fn service_connection(&self) -> Option<PathBuf> {
        self.subc.clone().or_else(|| (self.find_connection)())
    }

    fn daemon_ready(&self) -> Result<bool, String> {
        let target = self
            .targets
            .values()
            .find(|item| item.target.is_daemon())
            .ok_or_else(|| {
                "no managed daemon target was supplied for service verification".to_string()
            })?;
        let disk = self.daemon_build(target.target)?;
        // Polled from the moment the service manager returns, which on macOS
        // is before the new daemon has bound its port or rewritten the
        // connection file. An unreadable file, a stale pid, or a refused
        // connection are "not yet" here. The completion loop separately checks
        // for an ended service with no daemon, so a failed start need not spend
        // the entire health budget.
        let Some(Ok(connection)) = self
            .service_connection()
            .map(connection_file::read_for_client)
        else {
            return Ok(false);
        };
        if connection.pid == 0 {
            return Ok(false);
        }
        let Ok(response) = self.run_ck(&["--json", "daemon"]) else {
            return Ok(false);
        };
        let Ok(running) = serde_json::from_str::<Value>(&response) else {
            return Ok(false);
        };
        Ok(disk.matches_running(&running))
    }

    fn daemon_build(&self, target: UpgradeTarget) -> Result<CoreBuildInfo, String> {
        let destination = &self.target(target)?.destination;
        // This run replaced the daemon at `destination`, so its build-identity
        // probe uses the bound for a binary setup placed.
        let output = super::components::run_probe_tolerating_text_busy(
            destination,
            "--build-info",
            super::components::ProbeSubject::PlacedBySetup,
        )
        .map_err(|error| format!("could not read managed ck-subc build identity: {error}"))?;
        if !output.status.success() {
            return Err("refusal: managed ck-subc does not report offline build identity; cannot verify the running daemon release".to_string());
        }
        let disk: CoreBuildInfo = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("invalid managed ck-subc build identity: {error}"))?;
        if !disk.has_identity() {
            return Err("refusal: managed ck-subc build identity is unavailable; cannot verify the running daemon release".to_string());
        }
        let version = super::components::observed_binary_version(destination)
            .ok_or_else(|| "could not read managed ck-subc release version".to_string())?;
        if disk.core_version != version || version != self.expected_version(target)? {
            return Err(format!("refusal: managed ck-subc reports CortexKit {}, expected {}; cannot verify the running daemon release", disk.core_version, self.expected_version(target)?));
        }
        Ok(disk)
    }

    fn module_provenance(&mut self, target: UpgradeTarget) -> Result<(Option<u32>, bool), String> {
        let module_id = target
            .module_id()
            .ok_or_else(|| format!("{target} is not a supervised module"))?;
        let output = self.run_ck_with_runner(&["--json", "provenance", module_id])?;
        let value: Value = serde_json::from_str(&output)
            .map_err(|error| format!("invalid provenance JSON for {target}: {error}"))?;
        let module = value
            .get("modules")
            .and_then(Value::as_array)
            .and_then(|modules| modules.first())
            .ok_or_else(|| format!("provenance response omitted {target}"))?;
        let pid = module
            .get("daemon_observed")
            .and_then(|observed| observed.get("pid"))
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        let matches_destination = module
            .get("daemon_observed")
            .and_then(|observed| observed.get("running_image"))
            .and_then(|image| image.get("status"))
            .and_then(Value::as_str)
            == Some("match");
        Ok((pid, matches_destination))
    }

    fn record_replacement_digest(
        &mut self,
        target: UpgradeTarget,
        destination: &Path,
        archive_sha256: Option<&str>,
    ) -> Result<(), String> {
        let digest = sha256_file(destination)?;
        let tree = super::app_bundle::placed_tree(destination)?.map(Value::String);
        let declarations = self
            .assets
            .data_formats(target.component)
            .transpose()?
            .unwrap_or_default();
        let stores = declarations
            .stores
            .as_ref()
            .and_then(super::release_stores::inventory_field);
        let formats = super::release_stores::inventory_field(&declarations.named);
        // A replacement changes the inode, so retain the extracted-binary
        // ownership digest, the archive digest currency compares to the index,
        // and the self-reported version for the next dashboard. Version text is
        // not an update decision.
        let version = if target.component == Component::AlfonsoDesktop {
            Some(super::desktop::version(self.assets.signed_index())?.to_owned())
        } else if components::digest_only_binary(target.binary) {
            None
        } else {
            binary_version(destination).ok()
        };
        let kinds = ["managed-binary", "binary-placement"]
            .into_iter()
            .filter(|kind| self.inventory.owns_path(kind, destination))
            .collect::<Vec<_>>();
        if kinds.is_empty() {
            if self.new_companions.contains(target.label()) {
                let mut fields = serde_json::Map::new();
                fields.insert(
                    "component".into(),
                    Value::String(target.component.label().into()),
                );
                fields.insert("sha256".into(), Value::String(digest));
                if let Some(tree) = tree {
                    fields.insert(super::app_bundle::TREE_DIGEST.into(), tree);
                }
                if let Some(archive) = archive_sha256 {
                    fields.insert("archive_sha256".into(), Value::String(archive.into()));
                }
                if let Some(version) = version {
                    fields.insert("version".into(), Value::String(version));
                }
                if let Some(stores) = stores {
                    fields.insert("stores".into(), stores);
                }
                if let Some(formats) = formats {
                    fields.insert("formats".into(), formats);
                }
                self.inventory
                    .record("binary-placement", destination, fields);
                return Ok(());
            }
            return Err(format!(
                "inventory no longer owns {target} destination {}; refusing to record replacement",
                destination.display()
            ));
        }
        for kind in kinds {
            self.inventory
                .update_owned_field(kind, destination, "stores", stores.clone())?;
            self.inventory
                .update_owned_field(kind, destination, "formats", formats.clone())?;
            self.inventory
                .update_owned_string(kind, destination, "sha256", digest.clone())?;
            if target.component != Component::AlfonsoDesktop {
                self.inventory.update_owned_field(
                    kind,
                    destination,
                    super::app_bundle::TREE_DIGEST,
                    tree.clone(),
                )?;
            }
            match archive_sha256 {
                Some(archive) => self.inventory.update_owned_string(
                    kind,
                    destination,
                    "archive_sha256",
                    archive.to_string(),
                )?,
                None => self
                    .inventory
                    .remove_owned_string(kind, destination, "archive_sha256")?,
            }
            if let Some(version) = &version {
                self.inventory.update_owned_string(
                    kind,
                    destination,
                    "version",
                    version.clone(),
                )?;
            }
        }
        Ok(())
    }

    fn expected_version(&self, target: UpgradeTarget) -> Result<&str, String> {
        self.expected_versions
            .get(target.label())
            .map(String::as_str)
            .ok_or_else(|| format!("no expected release version recorded for {target}"))
    }

    fn configure_bus_with_control(
        &mut self,
        target: UpgradeTarget,
        connection: &Path,
        control: &mut dyn bus::BusControl,
    ) -> Result<(bool, String), String> {
        if self.inventory.transaction_is_open() {
            return Err(
                "cannot configure the message bus while an upgrade transaction is open".into(),
            );
        }
        let ck_bus = self.target(target)?.destination.clone();
        let ck_auth = self
            .targets
            .get("ck-auth")
            .ok_or("ck-auth is not installed")?
            .destination
            .clone();
        let nats_dir = self
            .inventory
            .manifest()
            .parent()
            .ok_or("installer manifest has no parent")?
            .join("nats");
        let mut control = health::BusAsBefore::new(control, &self.health_before);
        let result = bus::configure(
            &bus::BusPaths {
                nats_dir: &nats_dir,
                config_path: &self.config_path,
                ck_bus: &ck_bus,
                ck_auth: &ck_auth,
            },
            &ck_bus.with_file_name(components::platform_binary("ck-nats-server")),
            connection,
            &mut self.inventory,
            &mut *self.runner,
            &mut control,
            thread::sleep,
        )?;
        let still_down = control.finish(&mut self.health_before);
        let (changed, detail) = match result {
            bus::BusOutcome::Configured(true) => (true, "Configured the message bus".to_string()),
            bus::BusOutcome::Configured(false) => {
                (false, "Message bus: nothing changed".to_string())
            }
            bus::BusOutcome::HandMade(message) => (false, message),
        };
        self.lines.completed(detail.clone());
        for down in still_down {
            self.lines
                .completed(format!("{} {}.", down.name, down.as_before()));
        }
        Ok((changed, detail))
    }
}

impl UpgradeExecutionBackend for SystemUpgradeBackend {
    fn defer_unchanged_part(&self, target: UpgradeTarget) -> bool {
        self.rollback.store_refusals.contains(&target.component)
    }

    fn module_left_stopped(&self, target: UpgradeTarget) -> bool {
        target
            .module_id()
            .is_some_and(|id| self.left_stopped.contains(id))
    }

    fn still_down(&self) -> Vec<super::StillDown> {
        self.health_before.all_still_down()
    }

    fn cannot_be_used_yet(&mut self) -> Vec<String> {
        self.all_alone()
    }

    fn parts_off(&mut self) -> Option<super::PartsOff> {
        self.wait_for_parts()
    }

    fn needs_approval(
        &mut self,
        target: UpgradeTarget,
    ) -> Option<super::needs_approval::NeedsApproval> {
        self.pass_over(target)
    }

    fn module_control_stopped(&self) -> bool {
        self.in_place.not_confirmed()
            || self
                .module_control
                .as_ref()
                .is_some_and(super::ModuleControl::stopped)
    }

    fn pause_rollback_prompt(&mut self) -> Result<(), String> {
        self.pause_app_rollback()
    }

    fn resume_rollback_prompt(&mut self, decision: RollbackDecision) -> Result<(), String> {
        self.resume_app_rollback(decision)
            .inspect_err(|error| self.lines.kept.push(error.clone()))
    }
    fn abort_before_activation(&mut self) -> Result<bool, String> {
        // A grouped replacement has its own locked transaction and must
        // restore the entire pair rather than prompt after replacing only one binary.
        let held = super::install_lock::InstallHold::is_held(self.inventory.manifest());
        // A process has only one such hold, and tests run beside each other.
        #[cfg(test)]
        let held = held || self.rollback.holds_lock;
        if !self.grouped_placement && !held {
            return Ok(false);
        }
        if self.inventory.transaction_is_open() {
            if self.a_new_version_must_stay() {
                return Ok(false);
            }
            self.close_upgrade_journal(false)?;
        }
        Ok(true)
    }
    fn undo_unstarted(&mut self) -> Option<Result<String, String>> {
        // The old version still runs, so this needs no approval.
        let undo = (self.rollback.unattended || self.in_place.not_confirmed())
            && self.rollback.started.is_empty()
            && self.inventory.transaction_is_open()
            && !self.a_new_version_must_stay();
        undo.then(|| {
            self.close_upgrade_journal(false)?;
            Ok("restored the previous installation; the new version was never started".into())
        })
    }
    fn leave_unconfirmed(&mut self, _target: UpgradeTarget) -> Result<(), String> {
        if self.is_left_open() {
            // The service may still take over. Only the next command can see that.
            return self.inventory.leave_transaction_unconfirmed();
        }
        // The new version stays although it doesn't work. A later command could
        // not decide anything else, so nothing is left open.
        self.close_upgrade_journal(true)
    }

    fn finish_verified(&mut self, target: UpgradeTarget) -> Result<(), String> {
        if self.inventory.transaction().is_none()
            || nats_companion(target)
            || target.is_plexus_admin()
            || (target.component.stops_before_upgrade_on(self.platform)
                && target.module_id().is_none())
        {
            return Ok(());
        }
        self.verify_journal_activation(target)?;
        if target.is_daemon() {
            self.retire_flat_daemon()?;
            if let Some(nats) = self.core_cut.nats.as_mut() {
                nats.complete(&mut self.inventory)?;
            }
            self.core_cut.nats = None;
        } else if target.component == Component::Synapse {
            self.retire_owned_bin_file("ck-synapse-opctl", Component::Synapse)?;
            if target.module_id().is_some() && self.retire_nvidia_part(target)? {
                self.close_upgrade_journal(true)?;
                self.nvidia_part_removed = true;
                self.lines.completed(NVIDIA_PART_REMOVED.into());
                return Ok(());
            }
        } else if target.component == Component::Cerebellum {
            self.retire_unlisted_optional_companions(target.component)?;
        }
        self.close_upgrade_journal(true)
    }

    fn keep_app(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        // Before placing the version, its record is compared with this list.
        let version = super::desktop::version(self.assets.signed_index())?.to_owned();
        super::desktop::listed_program(self.assets.signed_index(), self.platform)?;
        let prepared = self.prepare_download(target)?;
        if let Some(unmet) = super::app_glibc::unmet_by(&prepared.candidate) {
            let root = self.inventory.manifest().parent();
            let sentence = super::waiting_app::refuse(
                root.ok_or("the install manifest has no folder")?,
                &version,
                &prepared.archive_sha256,
                unmet,
            );
            prepared.cleanup();
            return Ok((false, sentence));
        }
        let kept = (|| {
            // The kept record names this release list.
            self.publish_index_once()?;
            // Undoing the update deletes a waiting version on its own.
            crate::window::upgrade_recording::unrecorded(|| {
                self.inventory.start_transaction()?;
                let kept = super::waiting_app::keep(
                    &mut self.inventory,
                    &prepared.archive(),
                    super::waiting_app::Download {
                        version: &version,
                        archive_sha256: &prepared.archive_sha256,
                        index: self.assets.signed_index(),
                        target: self.platform,
                    },
                );
                self.close_upgrade_journal(kept.is_ok())?;
                kept
            })
        })();
        let archive_sha256 = prepared.archive_sha256.clone();
        prepared.cleanup();
        kept?;
        let root = self.inventory.manifest().parent();
        super::waiting_app::kept(root.ok_or("the install manifest has no folder")?);
        crate::window::upgrade_recording::record(|recording| {
            recording.kept_app(&version, &archive_sha256)
        })?;
        Ok((true, super::waiting_app::ready(&version)))
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn repair_desktop(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.target(target)?;
        let place = super::desktop::Place::installed(&self.inventory)?;
        self.inventory.start_transaction()?;
        self.publish_index_once()?;
        super::desktop::repair_menu(&place, &mut self.inventory)?;
        self.close_upgrade_journal(true)?;
        Ok("Alfonso's launcher checked against the installed release".into())
    }

    fn configure_message_hub(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let home = super::daemon_bundle::binary_home(&self.target(target)?.destination)?;
        let data_dir = home
            .parent()
            .ok_or("installed binary folder has no data directory")?;
        let connection = self
            .subc
            .clone()
            .unwrap_or_else(subc_daemon::bootstrap::connection_file_path);
        if let Some(change) =
            super::message_plane::plan_hub(&self.config_path, &home, data_dir, &connection)?
        {
            let repaired = change.had_module("nats-hub")?;
            self.before_settings_line();
            let independent = self.inventory.transaction().is_none()
                && super::install_lock::InstallHold::is_held(self.inventory.manifest());
            if independent {
                self.inventory.start_transaction()?;
            }
            super::config::apply_recorded(&change, &mut self.inventory)?;
            if independent {
                self.close_upgrade_journal(true)?;
            }
            let detail = if repaired {
                "The connection between your computers uses its settings in the Local folder now"
            } else {
                "Prepared the connection between your computers"
            }
            .to_string();
            self.lines.completed(detail.clone());
            Ok((true, detail))
        } else {
            let detail = "Connection between your computers: nothing changed".to_string();
            self.lines.completed(detail.clone());
            Ok((false, detail))
        }
    }

    fn add_registration_channel(
        &mut self,
        target: UpgradeTarget,
    ) -> Result<(bool, String), String> {
        let module_id = target
            .module_id()
            .ok_or_else(|| format!("{target} has no module entry"))?;
        let program = &self.target(target)?.destination;
        let Some(change) =
            super::config::plan_registration_channel(&self.config_path, module_id, program)?
        else {
            return Ok((
                false,
                format!("{module_id}: no declaration is missing in a matching entry"),
            ));
        };
        self.before_settings_line();
        let independent = self.inventory.transaction().is_none();
        if independent {
            self.inventory.start_transaction()?;
        }
        super::config::apply_recorded(&change, &mut self.inventory)?;
        if independent {
            self.close_upgrade_journal(true)?;
        }
        let detail = super::config::only_our_program(module_id);
        self.lines.completed(detail.clone());
        Ok((true, detail))
    }

    fn grant_message_keys(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        if self.person_stopped() {
            return Ok((
                false,
                "CortexKit is stopped, so the message bus could not be given its keys. Run ck setup to finish".into(),
            ));
        }
        self.note_health_for_the_bus();
        // On a copied computer the vault stops until the person has said which computer
        // counts. Every command says that first, so advice about the vault would mislead.
        if let Some(held) = self.health_before.held {
            return Ok((false, held.line().into()));
        }
        if self.vault_stays_down() {
            let detail = "The Credential Vault isn't running, so the message bus could not be given its keys. Run ck setup when it runs again".to_string();
            self.lines.completed(detail.clone());
            return Ok((false, detail));
        }
        let auth = self.target(target)?.destination.clone();
        self.lines
            .completed(if self.lines.output == UpgradeOutput::Terminal {
                super::message_plane::CHECKING_KEYS.into()
            } else {
                super::message_plane::GRANT_STEP.into()
            });
        {
            let _waiting = super::restart_wait::elapsed::step("the Credential Vault to start");
            super::message_plane::wait_for_vault(
                &self.executable,
                self.subc.as_deref(),
                &mut *self.runner,
                super::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
            )?;
        }
        // Somebody whose desktop logs in by itself has a closed keyring, and the vault
        // can't read its key then. Everything else can still be updated.
        let mut vault = super::apply::vault::Auth {
            program: &auth,
            runner: &mut *self.runner,
            wait: std::thread::sleep,
        };
        if vault.key_store_is_closed() {
            let detail = format!(
                "This computer's {} isn't open, so the message bus could not be given its keys. Log out, log in with your password, then run ck setup",
                if cfg!(target_os = "macos") { "keychain" } else { "keyring" }
            );
            self.keyring_is_closed = true;
            self.lines.completed(detail.clone());
            return Ok((false, detail));
        }
        let (changed, detail) = super::message_plane::upgrade_keys(&auth, &mut *self.runner)?;
        self.lines.completed(detail.clone());
        let _waiting = super::restart_wait::elapsed::step("access to shared chat keys");
        let installed = self
            .targets
            .values()
            .filter(|target| !target.is_first_placement())
            .map(|target| target.target.component)
            .collect();
        let mut vault = super::apply::vault::Auth {
            program: &auth,
            runner: &mut *self.runner,
            wait: std::thread::sleep,
        };
        // Without it a chat can't move to the other runner. The update itself is fine, and
        // the next one tries again.
        if let Err(error) =
            super::apply::broca::share_keys_once(&mut vault, &mut self.inventory, &installed)
        {
            super::presentation::log(format!("chat keys could not be shared: {error}"));
        }
        Ok((changed, detail))
    }

    fn configure_message_bus(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        if self.person_stopped() {
            return Ok((
                false,
                "CortexKit is stopped, so the message bus could not be set up. Run ck setup to finish".into(),
            ));
        }
        self.note_health_for_the_bus();
        if let Some(held) = self.health_before.held {
            return Ok((false, held.line().into()));
        }
        if self.vault_stays_down() {
            return Ok((
                false,
                "The Credential Vault isn't running, so the message bus could not be set up. Run ck setup when it runs again".into(),
            ));
        }
        // The step before has said what to do.
        if self.keyring_is_closed {
            return Ok((
                false,
                "The Credential Vault can't read its key, so the message bus could not be set up"
                    .into(),
            ));
        }
        self.publish_index_once()?;
        let connection = self
            .subc
            .clone()
            .unwrap_or_else(subc_daemon::bootstrap::connection_file_path);
        let mut control = super::bus_control_for_setup(
            &self.executable,
            Some(&connection),
            self.module_control.clone(),
        );
        self.configure_bus_with_control(target, &connection, &mut *control)
    }

    fn install_local_mcp(&mut self, target: UpgradeTarget) -> Result<(bool, String), String> {
        let binary_home = self
            .target(target)?
            .destination
            .parent()
            .ok_or("installed program has no parent folder")?
            .to_owned();
        self.note_health_for_the_bus();
        let comeback = self.health_before.comeback(local_mcp::MODULE);
        self.publish_index_once()?;
        let paths = self.runtime_paths()?;
        let mut recovery = super::install_journal::system::SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle: self
                .decision
                .map(super::protected::Decision::lifecycle)
                .unwrap_or_default(),
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform: super::runtime::RuntimePlatform::current(),
            paths: &paths,
            runner: &mut self.runner,
        };
        let (installed, trouble) = local_mcp::apply_or_stays_down(
            &local_mcp::Install {
                index: self.assets.signed_index(),
                target: self.platform,
                binary_home: &binary_home,
                config_path: &self.config_path,
                health_deadline: local_mcp::HEALTH_DEADLINE,
            },
            &mut self.inventory,
            &mut recovery,
            comeback,
        )?;
        if !installed {
            return Ok((false, local_mcp::OWN_ENTRY_NOTE.into()));
        }
        self.health_before.ended(local_mcp::MODULE, trouble);
        if self.module_is_off(local_mcp::MODULE) {
            self.left_stopped.insert(local_mcp::MODULE.into());
        }
        let pending = self
            .targets
            .values()
            .map(|item| item.target)
            .filter(|target| {
                target.is_local_mcp() && self.planned_from.contains_key(target.label())
            })
            .collect::<Vec<_>>();
        for target in pending {
            let line = self.completion_line(target);
            self.lines.completed(line);
        }
        Ok((
            true,
            "installed, and the adapter is healthy if it is enabled".into(),
        ))
    }

    fn failure_rollback_target(&self) -> Option<UpgradeTarget> {
        if !self.inventory.transaction_is_open() {
            return None;
        }
        self.targets
            .values()
            .filter(|item| self.activated_inodes.contains_key(item.target.label()))
            .map(|item| item.target)
            .min_by_key(|target| !target.is_daemon())
    }
    fn download_and_verify(&mut self, target: UpgradeTarget) -> Result<String, String> {
        // The check of new programs may have unpacked it already.
        if !self.prepared.contains_key(target.label()) {
            let prepared = self.prepare_download(target)?;
            self.prepared.insert(target.label().to_string(), prepared);
        }
        Ok(format!(
            "archive={} SHA-256=verified",
            self.prepared[target.label()].names.archive
        ))
    }

    fn skip_menu_replacement(&mut self, target: UpgradeTarget) -> Option<String> {
        if self.new_companions.contains(target.label()) {
            return None;
        }
        match self
            .target(target)
            .and_then(|item| super::menu_lifecycle::quit(&item.destination))
        {
            Ok(before) => {
                self.menu_before = Some(before);
                None
            }
            Err(error) => {
                if let Some(prepared) = self.prepared.remove(target.label()) {
                    prepared.cleanup();
                }
                let message = format!("Skipped replacing the CortexKit menu: {error}");
                self.menu_notice(message.clone());
                Some(message)
            }
        }
    }

    fn create_rollback_copy(&mut self, target: UpgradeTarget) -> Result<String, String> {
        self.note_health_before();
        self.capture_core_cut(target)?;
        if self.inventory.transaction().is_none() {
            self.inventory.start_transaction()?;
        }
        self.publish_index_once()?;
        if target.component.stops_before_upgrade_on(self.platform) {
            self.grouped_placement = true;
            let destination = self.target(target)?.destination.clone();
            let prepared = self
                .prepared
                .get_mut(target.label())
                .ok_or("no verified candidate")?;
            super::app_bundle::check_place(
                &destination,
                &prepared.candidate,
                target.binary,
                &self.inventory,
            )?;
            let transaction = self
                .inventory
                .transaction()
                .ok_or("no install transaction")?;
            #[cfg(unix)]
            {
                prepared.app_placement = transaction.prepare_module_app(
                    &destination,
                    &prepared.candidate,
                    &mut self.runner,
                )?;
            }
            if !prepared.is_staged() {
                prepared.replacement_step =
                    Some(transaction.prepare_replacement(&destination, &prepared.candidate)?);
            }
            return Ok("previous image retained before stopping the module".into());
        }
        Ok("previous image retained by the install journal at replacement".into())
    }

    fn stop_module(&mut self, target: UpgradeTarget, timeout: Duration) -> Result<String, String> {
        self.stop_for_placement(target, timeout)
    }

    fn start_module(&mut self, target: UpgradeTarget) -> Result<String, String> {
        if self.module_left_stopped(target) {
            self.finish_store_refresh(target);
            return Ok("module was switched off by the person; left stopped".into());
        }
        if self.journal_activations.contains_key(target.label()) {
            self.note_complete_placement(target)?;
            self.rollback.started.insert(target.label());
        }
        let result = self
            .start_after_placement(target)
            .or_else(|error| self.start_failed_as_before(target, error));
        self.forget_refused_start(target);
        if let (Ok(_), Some(module), Some(transaction)) =
            (&result, target.module_id(), self.inventory.transaction())
        {
            if transaction.journal().stopped_by_update(module) {
                // From now on it is the person who switches it off.
                transaction.journal().note_update_stop(module, false)?;
            }
        }
        self.finish_store_refresh(target);
        result
    }

    fn replace_destination(&mut self, target: UpgradeTarget) -> Result<String, String> {
        let destination = self.target(target)?.destination.clone();
        if self.new_companions.contains(target.label())
            && fs::symlink_metadata(&destination).is_ok()
        {
            return Err(format!(
                "refusal: new companion destination is occupied: {}",
                destination.display()
            ));
        }
        let prepared = self
            .prepared
            .remove(target.label())
            .ok_or_else(|| format!("no verified candidate was prepared for {target}"))?;
        let ready = if target.is_daemon() {
            self.prepare_in_place(&destination, &prepared.candidate)
        } else {
            Ok(())
        };
        let result = ready.and_then(|()| self.journal_place(target, &destination, &prepared));
        #[cfg(feature = "test-support")]
        if result.is_ok() && target.module_id().is_some() {
            super::install_journal::crash_hook("upgrade-module-placed");
        }
        prepared.cleanup();
        result
    }

    fn warm_execute(&mut self, target: UpgradeTarget) -> Result<String, String> {
        if components::digest_only_binary(target.binary) {
            return Ok(if target.component == Component::AlfonsoDesktop {
                "no version probe: the release is verified by digest"
            } else if components::is_optional_companion(target.component, target.binary) {
                "no version probe: the companion is verified by digest"
            } else {
                "no version probe: the native host only accepts --register"
            }
            .into());
        }
        let destination = &self.target(target)?.destination;
        let output = components::run_probe_tolerating_text_busy(
            destination,
            "--version",
            components::ProbeSubject::PlacedBySetup,
        )
        .map_err(|error| format!("could not warm-execute {}: {error}", destination.display()))?;
        if !output.status.success() {
            return Err(format!(
                "destination inode {} exited {}: {}",
                destination_inode(destination)?,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(format!(
            "destination inode={} executed successfully ({})",
            destination_inode(destination)?,
            version_from_output(&output.stdout)?
        ))
    }

    fn refresh_plexus_catalog(&mut self, target: UpgradeTarget) -> Result<String, String> {
        let asset = self
            .assets
            .plexus_catalog(self.platform)
            .ok_or("Plexus release has no catalog")?
            .clone();
        let path = self.target(target)?.destination.clone();
        super::plexus_catalog::ensure(&path, &mut self.inventory, &asset)?;
        Ok(format!(
            "catalog at {}; archive SHA-256 verified",
            path.display()
        ))
    }

    fn initiate_module_restart(&mut self, target: UpgradeTarget) -> Result<String, String> {
        let module_id = target
            .module_id()
            .ok_or_else(|| format!("{target} is not a supervised module"))?;
        let stopped = self
            .inventory
            .transaction()
            .is_some_and(|transaction| transaction.journal().stopped_by_update(module_id));
        if stopped {
            // It ended before its last copy and its new program.
            self.start_module(target)?;
            return Ok("start acknowledged".into());
        }
        if self.module_left_stopped(target) || self.module_is_off(module_id) {
            self.left_stopped.insert(module_id.into());
            self.finish_store_refresh(target);
            return Ok("module left stopped; no restart requested".into());
        }
        self.note_complete_placement(target)?;
        self.rollback.started.insert(target.label());
        let result = if let Some(control) = &self.module_control {
            // No drain limit: the module's own decides how long its running
            // work gets.
            control.restart(module_id, None).map_err(|error| {
                let code = error.code.clone();
                (code, error.exited(&format!("module restart {module_id}")))
            })
        } else {
            self.run_ck_with_error(&["--json", "module", "restart", module_id])
                .and_then(|output| {
                    if serde_json::from_str::<Value>(&output)
                        .is_ok_and(|ack| ack["applied"].is_boolean())
                    {
                        Ok(())
                    } else {
                        Err((
                            None,
                            format!(
                                "restart command returned no initiation acknowledgement for {target}"
                            ),
                        ))
                    }
                })
        };
        if let Err((code, message)) = result {
            self.finish_store_refresh(target);
            self.forget_refused_start(target);
            if code.as_deref() == Some("module_disabled") {
                self.left_stopped.insert(module_id.into());
                return Ok("module left stopped; restart no longer applies".into());
            }
            if code.as_deref() == Some("config_gated") {
                return self.start_failed_as_before(target, message);
            }
            return Err(message);
        }
        self.finish_store_refresh(target);
        Ok("initiation acknowledged".into())
    }

    fn poll_module_restart_completion(
        &mut self,
        target: UpgradeTarget,
        completion_timeout: Duration,
        say: &mut dyn FnMut(ck_ui::upgrade::StageStatus),
    ) -> Result<String, String> {
        use super::restart_wait::{
            press_r, restarting_line, DrainDisplay, DrainDisplayMode, DrainKey, Draining,
            RestartWait, WaitStream,
        };
        use ck_ui::upgrade::{DrainAction, StageStatus};

        if target.component.stops_before_upgrade_on(self.platform)
            && !self.journal_activations.contains_key(target.label())
        {
            return Ok("module was left stopped; no restart to verify".into());
        }
        let started = Instant::now();
        let module = target
            .module_id()
            .ok_or_else(|| format!("{target} is not a supervised module"))?;
        let _quiet =
            super::presentation::waiting(&format!("{} to restart", target.component.person_name()));
        let mut wait = RestartWait::new(completion_timeout, started);
        let mut display = DrainDisplay::new(match self.lines.output {
            UpgradeOutput::Terminal => DrainDisplayMode::Terminal,
            UpgradeOutput::Json => DrainDisplayMode::Quiet,
            UpgradeOutput::Kept => DrainDisplayMode::Managed,
        });
        let mut stream = WaitStream::new(target.component.label(), module);
        let connection = self
            .module_control
            .as_ref()
            .and_then(super::ModuleControl::connection)
            .or_else(|| self.subc.clone());
        let mut restart_now = None;
        let managed = self.lines.output == UpgradeOutput::Kept;
        let mut showed_detail = false;
        let mut settling = health::Settling::default();
        while !self.module_restarted(target, completion_timeout, &mut settling)? {
            let now = Instant::now();
            if let Some(draining) = wait.observe(now, || {
                let list = self
                    .run_ck_with_runner(&["--json", "module", "list"])
                    .map_err(|_| ())?;
                Ok(Draining::from_list(&list, module))
            }) {
                if let Some(draining) = draining {
                    if let Some(detail) = draining.detail() {
                        stream.observe(now, detail);
                        let can_restart = (managed || display.can_offer_key())
                            && *restart_now.get_or_insert_with(|| {
                                super::owner_control::offers_drain_now(connection.as_deref())
                            });
                        if let Some(line) = display.observe(now, module, detail, can_restart) {
                            if managed {
                                showed_detail = true;
                                say(StageStatus::Draining {
                                    line,
                                    action: can_restart.then(|| DrainAction {
                                        module_id: module.into(),
                                        hint: press_r(),
                                        restarting: restarting_line(module),
                                    }),
                                });
                            } else {
                                self.lines.completed(line);
                            }
                        }
                    } else if let Some(line) = wait.tell_legacy(now, module, &draining) {
                        self.lines.completed(line.clone());
                        say(StageStatus::Waiting(line));
                    }
                } else {
                    display.end();
                    stream.end();
                    if std::mem::take(&mut showed_detail) {
                        say(StageStatus::DrainOver);
                    }
                }
            }
            match display.key() {
                Ok(Some(DrainKey::RestartNow)) => {
                    display.end();
                    let ended = super::owner_control::end_drain_now(connection.as_deref(), module);
                    display.requested(module, ended);
                    if ended {
                        stream.end();
                    }
                }
                Ok(Some(DrainKey::Interrupted)) => {
                    display.end();
                    // Raw mode delivered Ctrl+C as input. Restore the terminal
                    // before taking the command's normal interrupt exit.
                    std::process::exit(130);
                }
                Err(_) => display.end(),
                Ok(None) => {}
            }
            if wait.expired(Instant::now()) {
                if self.excused(target, &mut settling) {
                    break;
                }
                return Err(format!(
                    "completion {} within {} seconds",
                    settling.missing(),
                    completion_timeout.as_secs()
                ));
            }
            thread::sleep(Duration::from_millis(250));
        }
        display.end();
        stream.end();
        if let Some(line) = settling.report_line(module) {
            self.lines.completed(line.clone());
            say(StageStatus::Waiting(line));
        }
        Ok(format!(
            "module {} {:.0}s after restart (budget {}s)",
            settling.outcome(),
            started.elapsed().as_secs_f64(),
            completion_timeout.as_secs()
        ))
    }

    fn restart_daemon_via_service_manager(
        &mut self,
        drain_timeout: Duration,
    ) -> Result<String, String> {
        if self.replace_in_place()? {
            return Ok("replaced the running service without stopping it".into());
        }
        let lifecycle = self.lifecycle();
        let paths = self.runtime_paths()?;
        let platform = super::runtime::RuntimePlatform::current();
        let mut recovery = super::install_journal::system::SystemRecovery {
            module_control: self.module_control.clone(),
            lifecycle,
            executable: &self.executable,
            connection: self.subc.as_deref(),
            platform,
            paths: &paths,
            runner: &mut self.runner,
        };
        self.daemon_restarted_after = Some(SystemTime::now());
        recovery.install_and_restart_daemon(&mut self.inventory)?;
        if lifecycle.person_stopped() {
            return Ok("daemon left stopped".into());
        }
        Ok(format!(
            "restarted daemon through the service manager; drain budget={}s",
            drain_timeout.as_secs()
        ))
    }

    fn poll_daemon_service_ready(
        &mut self,
        completion_timeout: Duration,
    ) -> Result<String, String> {
        if self.person_stopped() {
            return Ok("no daemon launch to verify".into());
        }
        let started = Instant::now();
        let platform = super::runtime::RuntimePlatform::current();
        let root = load_current_inventory_root()?;
        let paths = super::runtime::session_runtime_paths(
            platform,
            &root.join("bin"),
            &super::apply::user_home()?,
        )?;
        super::runtime::wait_for_service_ready(
            platform,
            &paths,
            &mut super::runtime::SystemCommandRunner,
            self.daemon_restarted_after.unwrap_or_else(SystemTime::now),
            completion_timeout,
            || self.daemon_ready(),
        )
        .map_err(|error| {
            let Some(sentence) = super::start_failure::sentence(&error, "run ck upgrade again")
            else {
                return error;
            };
            super::presentation::log(error);
            sentence
        })?;
        if let Some(module_control) = &self.module_control {
            module_control.authorize_after_first_start()?;
        }
        self.restart_message_servers();
        self.ask_the_new_service();
        Ok(format!(
            "daemon service is live and healthy {:.0}s after restart (budget {}s)",
            started.elapsed().as_secs_f64(),
            completion_timeout.as_secs()
        ))
    }

    fn post_verify(&mut self, target: UpgradeTarget) -> Result<String, String> {
        let destination = self.target(target)?.destination.clone();
        if target.is_daemon() && self.person_stopped() {
            let inode = destination_inode(&destination)?;
            if self.activated_inodes.get(target.label()) != Some(&inode) {
                return Err(format!(
                    "{target}: destination no longer matches the verified replacement"
                ));
            }
            self.daemon_build(target)?;
            return Ok(format!(
                "inode={inode}; verified installed daemon without starting it"
            ));
        }
        if components::digest_only_binary(target.binary) {
            // The archive was verified before placement. Confirm that the
            // image at the destination is still the one placed from it.
            let inode = destination_inode(&destination)?;
            if self.activated_inodes.get(target.label()) != Some(&inode)
                || inventory_string(&self.inventory, &destination, "sha256").as_deref()
                    != Some(sha256_file(&destination)?.as_str())
            {
                return Err(format!(
                    "{target}: destination no longer matches the verified replacement"
                ));
            }
            return Ok(format!("inode={inode}; binary SHA-256=verified"));
        }
        let left_stopped = self.module_left_stopped(target)
            || self.module_still_down(target).is_some()
            || (self.is_module_supervised(target) && self.fell_back(target)?);
        if left_stopped
            && inventory_string(&self.inventory, &destination, "sha256").as_deref()
                != Some(sha256_file(&destination)?.as_str())
        {
            return Err(format!(
                "{target}: destination no longer matches the verified replacement"
            ));
        }
        let is_supervised_module = if left_stopped {
            false
        } else if target.component.stops_before_upgrade_on(self.platform) {
            self.journal_activations.contains_key(target.label())
        } else {
            self.is_module_supervised(target)
        };
        let (pid, fitness, running_image_matches_destination, version) = if is_supervised_module {
            let (pid, running_image_matches_destination) = self.module_provenance(target)?;
            let fitness = self.final_fitness(target)?;
            (
                pid,
                fitness,
                running_image_matches_destination,
                binary_version(&destination)?,
            )
        } else if target.is_daemon() {
            let disk = self.daemon_build(target)?;
            let subc = self.service_connection().ok_or_else(|| {
                "CortexKit's service has not written its connection file".to_string()
            })?;
            let info = connection_file::read_for_client(subc)
                .map_err(|error| format!("could not read daemon connection: {error}"))?;
            if info.pid == 0 {
                return Err("daemon connection did not report a live pid".to_string());
            }
            let response = self.run_ck(&["--json", "daemon"])?;
            let running: Value = serde_json::from_str(&response)
                .map_err(|error| format!("invalid daemon build response: {error}"))?;
            // A healthy old daemon can have the same library version. Only its
            // own build identity can tie the running process to the placed core.
            (
                Some(info.pid),
                health::Fitness::Fit,
                disk.matches_running(&running),
                disk.core_version,
            )
        } else if target.is_self_replacing() {
            (
                Some(process_id()),
                health::Fitness::Fit,
                true,
                binary_version(&destination)?,
            )
        } else {
            (
                None,
                health::Fitness::Unhealthy,
                false,
                binary_version(&destination)?,
            )
        };
        let expected_version = if target.accepts_reported_version()
            || self.assets.accepts_reported_version(target, self.platform)
        {
            version.clone()
        } else if let Some(reports) = self
            .assets
            .reports(target, self.platform)
            .filter(|_| !target.is_daemon() && !target.is_self_replacing())
        {
            // The same check as after a first install. A release can have a name that
            // isn't the program's version, so the two aren't compared.
            components::verify_acceptance(&destination, &components::Acceptance::Reports(reports))?;
            version.clone()
        } else {
            self.expected_version(target)?.to_string()
        };
        let require_live_process = is_supervised_module || target.is_daemon();
        let expectation = expected_post_activation(
            self.activated_inodes
                .get(target.label())
                .ok_or_else(|| format!("no replacement identity recorded for {target}"))?
                .clone(),
            expected_version,
            require_live_process,
            require_live_process,
        );
        let evidence = VerificationEvidence {
            pid,
            inode: destination_inode(&destination)?,
            healthy: fitness != health::Fitness::Unhealthy,
            ready: fitness != health::Fitness::NotReady,
            version,
            running_image_matches_destination,
        };
        let detail = verify_post_activation(&evidence, &expectation).map_err(|error| {
            format!(
                "{}: {error}",
                super::upgrade_verification::target_verification_label(target)
            )
        })?;
        if target.is_daemon() {
            if let Some(nats) = &self.core_cut.nats {
                let server = super::bus_monitoring::NATS_SERVER_MODULE;
                let trouble = nats.verify_or_stays_down(
                    &self.executable,
                    &mut self.runner,
                    super::upgrade_executor::RESTART_COMPLETION_TIMEOUT,
                    self.health_before.comeback(server),
                )?;
                self.health_before.ended(server, trouble);
            }
        }
        if let Some(down) = self.module_still_down(target) {
            Ok(format!(
                "{detail}; binary SHA-256 verified; module {}",
                down.as_before()
            ))
        } else if left_stopped {
            Ok(format!(
                "{detail}; binary SHA-256 verified; module left stopped"
            ))
        } else if target.module_id().is_some() && !is_supervised_module {
            if target.component.stops_before_upgrade_on(self.platform) {
                Ok(format!(
                    "{detail}; module left stopped and verified by binary version only"
                ))
            } else {
                Ok(format!("{detail}; module is not supervised on this host and was verified by binary version only"))
            }
        } else {
            Ok(detail)
        }
    }

    fn completed(&mut self, target: UpgradeTarget) {
        if target.is_plexus_admin() {
            self.plexus_admin_verified = true;
            return;
        }
        if target.module_id() == Some("plexus") && std::mem::take(&mut self.plexus_admin_verified) {
            if let Some(admin) = self.targets.get("ck-plexus-admin") {
                self.lines.completed(self.completion_line(admin.target));
            }
        }
        if nats_companion(target) && self.core_cut.captured {
            self.core_cut.deferred.insert(target.label().into());
            return;
        }
        if target.is_daemon() {
            let cut = std::mem::take(&mut self.core_cut);
            for label in cut.deferred {
                if let Some(item) = self.targets.get(&label) {
                    self.completed(item.target);
                }
            }
        }
        let line = self.completion_line(target);
        self.lines.completed(line);
    }

    fn rollback_refusal(&mut self) -> Option<String> {
        use super::upgrade_backup::DataChange;
        if self.in_place.unknown() {
            // The hand-over may still end well. Going back would start another
            // service meanwhile, so the next command finds out what happened.
            return Some("the service may still be taking over its new version".into());
        }
        self.note_unasked_starts();
        let (module, _) = self
            .updated_data()
            .into_iter()
            .find(|(_, change)| *change == DataChange::Unknown)?;
        self.rollback.data_keeps_new = true;
        let sentence = format!(
            "{} keeps its new version, because that one may have changed data that the old version can't use any more. Run `ck doctor` to see why it doesn't work, then start the update again.",
            Component::module_display_name(module).unwrap_or(module)
        );
        // An unattended run reports it with the result of this part.
        if !self.rollback.unattended {
            super::messages::notice(sentence.clone());
        }
        Some(sentence)
    }

    fn rollback_decision(&mut self, _target: UpgradeTarget) -> RollbackDecision {
        // `rollback_refusal` has kept every new version whose data the old one
        // may not understand, so nothing speaks against the old version here.
        RollbackDecision::Accepted
    }

    fn rollback(&mut self, _target: UpgradeTarget) -> Result<String, String> {
        let closed = self.close_upgrade_journal(false);
        if !self.rollback.unattended {
            if let Some(said) = self.permissions_back() {
                super::messages::notice(said);
            }
        }
        closed?;
        Ok("restored the previous installation from the install journal".into())
    }
}

/// A stopped or disabled row must also have its runtime switch off. A process
/// can be stopped after a crash or a clean exit with that switch still on.
#[doc(hidden)]
pub fn module_is_switched_off(row: &Value) -> bool {
    // No start helps before the person has said which of two computers counts, and
    // that is neither the new version's fault nor a reason to take it back.
    if row["live"] == false && Held::in_list(std::slice::from_ref(row)).is_some() {
        return true;
    }
    row["enabled"].as_bool() == Some(false)
        && row["live"].as_bool() != Some(true)
        && matches!(row["state"].as_str(), Some("stopped" | "disabled"))
}

fn ck_error_code(stdout: &[u8]) -> Option<String> {
    let response: Value = serde_json::from_slice(stdout).ok()?;
    if response["schema"] != "ck.error/v1" {
        return None;
    }
    response["code"].as_str().map(str::to_owned)
}

pub fn render_execution_report(report: &UpgradeExecutionReport, json: bool) {
    for evidence in &report.evidence {
        upgrade_line(json, &evidence.to_string());
    }
}

fn upgrade_line(json: bool, line: &str) {
    if json {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
}

pub fn upgraded_line(target: UpgradeTarget, from: &str, to: &str) -> String {
    let restarted = if target.is_daemon() || target.module_id().is_some() {
        ", restarted"
    } else {
        ""
    };
    format!(
        "upgraded {}{restarted}",
        super::model::version_transition(&target.to_string(), from, to)
    )
}

pub fn binary_version(path: &Path) -> Result<String, String> {
    let output = components::run_probe_tolerating_text_busy(
        path,
        "--version",
        components::ProbeSubject::PlacedBySetup,
    )
    .map_err(|error| format!("could not run {} --version: {error}", path.display()))?;
    if !output.status.success() {
        return Err(super::components::version_probe_failed(path, &output));
    }
    version_from_output(&output.stdout)
}

fn version_from_output(output: &[u8]) -> Result<String, String> {
    let output = String::from_utf8_lossy(output);
    output
        .split_whitespace()
        .find_map(comparable_version)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("refusal: --version output had no semantic version: {output:?}"))
}

fn comparable_version(text: &str) -> Option<&str> {
    let version = text.trim().trim_start_matches('v');
    (super::model::CoreVersion::from_release(version).is_ok()
        // Versions beginning with `ck-mc-` are release identifiers even though they are not numeric.
        || version.strip_prefix("ck-mc-").is_some_and(|train| {
            !train.is_empty()
                && train.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        }))
    .then_some(version)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn file_name_matches(path: &Path, target: UpgradeTarget) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name == Some(target.label()) || name == Some(&format!("{}.exe", target.label()))
}

fn process_id() -> u32 {
    std::process::id()
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::Map;
    #[cfg(unix)]
    use serde_json::Value;

    use super::*;
    #[cfg(unix)]
    use crate::setup::test_exec::write_executable;
    use crate::setup::{components::ReleaseArtifactSource, planner::plan_upgrade};
    #[cfg(unix)]
    use cortexkit_test_support::ScratchDir;

    #[test]
    fn mac_vault_preflight_refuses_only_a_definite_closed_key() {
        use super::super::runtime::CommandResult;

        struct Vault<'a> {
            path: &'a Path,
            status: &'a str,
            recognized: bool,
            calls: usize,
        }
        impl CommandRunner for Vault<'_> {
            fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
                assert_eq!(program, self.path.to_str().unwrap());
                self.calls += 1;
                let stdout = if self.calls == 1 {
                    assert_eq!(args, ["key", "status", "--json"]);
                    self.status
                } else {
                    assert_eq!(args, ["key", "status"]);
                    "The login keychain could not be opened."
                };
                Ok(CommandResult {
                    success: self.recognized,
                    exit_code: Some(if self.recognized { 0 } else { 2 }),
                    stdout: stdout.into(),
                    ..CommandResult::default()
                })
            }
        }

        let auth = std::env::current_dir().unwrap().join("ck-auth");
        for (status, recognized, refuse) in [
            (r#"{"key_source":"keychain","open":false}"#, true, true),
            (r#"{"key_source":"keychain","open":true}"#, true, false),
            (r#"{"key_source":null,"open":false}"#, true, false),
            (r#"{"key_source":"keychain","open":false}"#, false, false),
            ("not JSON", true, false),
        ] {
            let mut vault = Vault {
                path: &auth,
                status,
                recognized,
                calls: 0,
            };
            let result = check_vault_shell(&auth, &mut vault, None);
            if refuse {
                assert_eq!(result.unwrap_err(), "The login keychain could not be opened. Run the update in Terminal on this Mac, or start it in Alfonso.");
            } else {
                assert_eq!(result, Ok(()));
            }
            assert_eq!(vault.calls, if refuse { 2 } else { 1 });
        }
    }

    pub(super) fn upgrade_target(binary: &str) -> UpgradeTarget {
        upgrade_roster(Component::ALL)
            .into_iter()
            .find(|target| target.label() == binary)
            .unwrap_or_else(|| panic!("missing upgrade target {binary}"))
    }

    // Used only by the unix-gated tests below; gate it with them so windows
    // clippy under -D warnings does not read it as dead code.
    #[cfg(unix)]
    pub(super) fn fixture_dir(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    #[cfg(unix)]
    pub(super) fn version_binary(path: &Path, version: &str) {
        write_executable(
            path,
            format!("#!/bin/sh\necho 'binary {version}'\n").as_bytes(),
        );
    }

    #[cfg(unix)]
    fn discover_test_module_versions(
        catalog: &[CatalogEntry],
        recorded_module: Option<&str>,
    ) -> (Vec<ManagedUpgradeTarget>, UpgradeObserved, Vec<String>) {
        use super::super::update_cache::CachedRelease;

        let root = fixture_dir("version-sources");
        let executable = root.join("ck");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        for (binary, output, recorded) in [
            ("ck-basal", "(abcdef) tree=clean", recorded_module),
            ("ck-basal-worker", "1.0.0", None),
            ("ck-aft", "(fedcba) tree=clean", Some("1.0.0")),
        ] {
            let path = root.join(binary);
            version_binary(&path, output);
            let mut fields = serde_json::Map::new();
            if let Some(version) = recorded {
                fields.insert("version".into(), version.into());
            }
            inventory.record("managed-binary", &path, fields);
        }
        let mut diagnostics = Vec::new();
        let discovered =
            discover_with_catalog(&inventory, &executable, catalog, &mut diagnostics).unwrap();
        let metadata = UpdateMetadata {
            format_version: 1,
            checked_at_unix_secs: 1,
            targets: ["ck-basal", "ck-basal-worker", "ck-aft"]
                .into_iter()
                .map(|binary| {
                    (
                        binary.into(),
                        CachedRelease {
                            version: "2.0.0".into(),
                            sha256: Some("aa".repeat(32)),
                            reports_release_version: binary != "ck-basal-worker",
                        },
                    )
                })
                .collect(),
        };
        let observed = observed_upgrade_targets(
            &metadata,
            &discovered,
            Ok(BTreeSet::from(["basal".into()])),
            None,
        );
        (discovered, observed, diagnostics)
    }

    #[cfg(unix)]
    #[test]
    fn module_version_from_the_running_manifest_beats_inventory_and_binary_output() {
        use crate::setup::{plan_upgrade, UpgradeOperation};
        use subc_protocol::manifest::ManifestProvenance;

        let commit = "01".repeat(20);
        let module = CatalogEntry::new("basal", vec![], vec![])
            .with_module_version(Some("1.1.0".into()))
            .with_provenance(Some(
                ManifestProvenance::new().with_build_git_sha(Some(commit.clone())),
            ));
        let (discovered, observed, diagnostics) =
            discover_test_module_versions(&[module], Some("9.0.0"));
        let module = discovered
            .iter()
            .find(|item| item.target.binary == "ck-basal")
            .unwrap();
        assert_eq!(module.installed_version, "1.1.0");
        assert!(diagnostics.iter().any(|line| line.contains(&commit)));
        assert!(!diagnostics.iter().any(|line| line.contains("--version")));
        let plan = plan_upgrade(&observed);
        assert!(plan
            .operations
            .contains(&UpgradeOperation::ReplaceDestination {
                target: module.target
            }));
    }

    #[cfg(unix)]
    #[test]
    fn module_version_unknown_skips_its_atomic_group_but_checks_other_programs() {
        use crate::setup::{plan_upgrade, wizard::plan_rows, UpgradeOperation};

        let (discovered, observed, diagnostics) = discover_test_module_versions(&[], None);
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized());
        let replaced: Vec<_> = plan
            .operations
            .iter()
            .filter_map(|operation| match operation {
                UpgradeOperation::ReplaceDestination { target } => Some(target.binary),
                _ => None,
            })
            .collect();
        assert_eq!(replaced, ["ck-aft"]);
        assert!(plan
            .render()
            .contains("Automations: version unknown, not updated."));
        assert_eq!(
            super::super::text::upgrade_current_summary(&discovered),
            "No updates found for the programs that could be checked."
        );
        assert!(diagnostics
            .iter()
            .any(|line| line.contains("--version output had no semantic version")));
        let rows = plan_rows(&discovered, &observed, &plan);
        assert!(rows.iter().any(|row| row.component == "Automations"
            && row.what == "version unknown, not updated"
            && !row.replaces));
    }

    #[test]
    fn unknown_daemon_group_version_does_not_leave_an_unpaired_message_hub_update() {
        use super::super::update_cache::CachedRelease;
        use crate::setup::{plan_upgrade, UpgradeOperation};

        let programs = ["ck-nats-engine", "ck-nats-server", "ck-subc", "ck-aft"];
        let discovered: Vec<_> = upgrade_roster(Component::ALL)
            .into_iter()
            .filter(|target| programs.contains(&target.binary))
            .map(|target| ManagedUpgradeTarget {
                target,
                destination: target.label().into(),
                installed_version: if target.binary == "ck-nats-server" {
                    VERSION_UNKNOWN
                } else {
                    "1.0.0"
                }
                .into(),
                installed_archive_sha256: None,
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            })
            .collect();
        let metadata = UpdateMetadata {
            format_version: 1,
            checked_at_unix_secs: 1,
            targets: programs
                .into_iter()
                .map(|binary| {
                    (
                        binary.into(),
                        CachedRelease {
                            version: "2.0.0".into(),
                            sha256: Some("aa".repeat(32)),
                            reports_release_version: true,
                        },
                    )
                })
                .collect(),
        };
        let observed = observed_upgrade_targets(&metadata, &discovered, Ok(BTreeSet::new()), None);
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{}", plan.render());
        let replacing: Vec<_> = plan
            .operations
            .iter()
            .filter_map(|op| match op {
                UpgradeOperation::ReplaceDestination { target } => Some(target.binary),
                _ => None,
            })
            .collect();
        assert_eq!(replacing, ["ck-aft"]);
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_bus_refuses_an_open_transaction_without_writing() {
        use super::super::install_journal::Journal;

        let root = fixture_dir("upgrade-bus-open-transaction");
        let bus = upgrade_target("ck-bus");
        let mut backend = managed_backend(&root, bus, &root.join("ck-bus"));
        let manifest = backend.inventory.manifest().to_owned();
        let config = backend.config_path.clone();
        fs::write(&config, "{}\n").unwrap();
        backend.inventory.start_transaction().unwrap();
        let journal = Journal::path(&manifest);
        let paths = [&manifest, &journal, &config];
        let before = paths.map(|path| fs::read(path).unwrap());

        let error = backend.configure_message_bus(bus).unwrap_err();

        assert_eq!(
            error,
            "cannot configure the message bus while an upgrade transaction is open"
        );
        assert!(backend.inventory.transaction_is_open());
        assert_eq!(paths.map(|path| fs::read(path).unwrap()), before);
        assert!(!root.join("nats").exists());
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_adds_only_missing_declarations_and_journals_the_edit() {
        for (channel, reserved) in [
            (None, None),
            (None, Some(true)),
            (Some(false), None),
            (Some(true), None),
            (Some(false), Some(false)),
            (Some(true), Some(true)),
        ] {
            let root = fixture_dir("upgrade-registration-channel");
            let target = upgrade_target("ck-broca");
            let destination = root.join(target.binary);
            version_binary(&destination, "0.1.0");
            let mut backend = managed_backend(&root, target, &destination);
            let mut entry = serde_json::json!({"program": destination});
            for (name, existing) in [("registration_channel", channel), ("reserved", reserved)] {
                if let Some(existing) = existing {
                    entry[name] = Value::Bool(existing);
                }
            }
            let before =
                format!("// keep operator comments\n{{\"modules\": {{\"broca\": {entry}}}}}\n");
            fs::write(&backend.config_path, &before).unwrap();
            let workspace = root.join("candidate");
            fs::create_dir(&workspace).unwrap();
            let candidate = workspace.join("ck-broca");
            version_binary(&candidate, "0.2.0");
            backend.prepared.insert(
                target.label().into(),
                PreparedUpgradeAsset::test_candidate(candidate, target),
            );
            backend.create_rollback_copy(target).unwrap();
            backend.replace_destination(target).unwrap();
            backend.warm_execute(target).unwrap();
            let (changed, _) = backend.add_registration_channel(target).unwrap();
            let complete = channel.is_some() && reserved.is_some();
            assert_eq!(changed, !complete);

            let after = fs::read_to_string(&backend.config_path).unwrap();
            if complete {
                assert_eq!(after, before);
            } else {
                assert!(after.starts_with("// keep operator comments\n"));
                let document: Value =
                    serde_json::from_str(&subc_jsonc::jsonc_to_json(&after).unwrap()).unwrap();
                let broca = &document["modules"]["broca"];
                assert_eq!(broca["registration_channel"], channel.unwrap_or(true));
                assert_eq!(broca["reserved"], reserved.unwrap_or(true));
            }
            backend.close_upgrade_journal(false).unwrap();
            assert_eq!(fs::read_to_string(&backend.config_path).unwrap(), before);
            assert_eq!(binary_version(&destination).unwrap(), "0.1.0");
        }
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_plans_only_owned_new_component_programs_and_names_missing_commands() {
        use crate::setup::model::UpgradeOperation;
        use crate::setup::update_cache::CachedRelease;

        let root = fixture_dir("new-component-upgrade");
        let mut inventory = Inventory::load(root.join("manifest.json"), "linux-x64").unwrap();
        // Fusiform has no command row. Broca has both rows, including a
        // command with no supervised module id to infer ownership from.
        let programs = ["ck-fusiform", "ck-broca", "broca-session"];
        for program in programs {
            let path = root.join(program);
            version_binary(&path, "1.0.0");
            inventory.record(
                "managed-binary",
                &path,
                Map::from_iter([("archive_sha256".into(), Value::String("a1".repeat(32)))]),
            );
        }
        let executable = root.join("ck");
        let discovered = discover_managed_upgrade_targets(&inventory, &executable, None).unwrap();
        let outcomes = ownership_outcomes(
            &executable,
            &discovered,
            &inventory,
            &root,
            super::super::PlatformObservation::Supported(AlphaTarget::LinuxX64),
        );
        assert!(
            outcomes.contains(&super::super::PlanOutcome::SetupNote {
                message: "run ck setup to add ck-models".into(),
            }),
            "{outcomes:?}"
        );
        let metadata = UpdateMetadata {
            format_version: super::super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
            checked_at_unix_secs: 0,
            targets: programs
                .into_iter()
                .map(|program| {
                    (
                        program.into(),
                        CachedRelease {
                            version: "2.0.0".into(),
                            sha256: Some("b2".repeat(32)),
                            reports_release_version: true,
                        },
                    )
                })
                .collect(),
        };
        let observed = observed_upgrade_targets(&metadata, &discovered, Ok(BTreeSet::new()), None);
        let plan = plan_upgrade(&observed);
        assert!(plan.is_authorized(), "{plan:?}");
        let replaced = plan
            .operations
            .iter()
            .filter_map(|operation| match operation {
                UpgradeOperation::ReplaceDestination { target } => Some(target.binary),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(replaced, programs);
    }

    #[test]
    fn upgrade_lists_unowned_programs_but_refuses_when_the_component_has_an_owner() {
        use super::super::{PlanOutcome, PlatformObservation};

        let root = cortexkit_test_support::ScratchDir::new("upgrade-unowned-component");
        let mut inventory = Inventory::load(root.join("manifest.json"), "darwin-arm64").unwrap();
        let executable = root.join(components::platform_binary("ck"));
        let discovered = [ManagedUpgradeTarget {
            target: upgrade_target("ck"),
            destination: executable.clone(),
            installed_version: "1.0.0".into(),
            installed_archive_sha256: None,
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        }];
        for binary in ["ck-broca", "ck-models", "ck-cerebellum-extension"] {
            fs::write(
                root.join(components::platform_binary(binary)),
                "user program",
            )
            .unwrap();
        }
        let outcomes = |inventory: &Inventory| {
            ownership_outcomes(
                &executable,
                &discovered,
                inventory,
                &root,
                PlatformObservation::Supported(AlphaTarget::DarwinArm64),
            )
        };
        let initial = outcomes(&inventory);
        assert_eq!(initial.len(), 1, "{initial:?}");
        assert!(matches!(&initial[0], PlanOutcome::SetupNote { message }
            if message.contains("ck-broca") && message.contains("ck-models") && !message.contains("ck-cerebellum-extension")));

        let module = root.join(components::platform_binary("ck-fusiform"));
        fs::write(&module, "owned program").unwrap();
        inventory.record("managed-binary", &module, Map::new());
        let after = outcomes(&inventory);
        assert!(
            after
                .iter()
                .any(|outcome| matches!(outcome, PlanOutcome::Refusal { reason }
            if reason.contains("ck-models") && !reason.contains("ck-broca"))),
            "{after:?}"
        );
        assert!(
            after.iter().any(
                |outcome| matches!(outcome, PlanOutcome::SetupNote { message }
            if message.contains("ck-broca"))
            ),
            "{after:?}"
        );

        // A command row is also enough to refuse an unowned module, even
        // though a command by itself doesn't make the component installed.
        inventory.record(
            "binary-placement",
            &root.join(components::platform_binary("broca-session")),
            Map::new(),
        );
        assert!(outcomes(&inventory)
            .iter()
            .any(|outcome| matches!(outcome, PlanOutcome::Refusal { reason }
            if reason.contains("ck-broca"))));
    }

    #[test]
    fn upgrade_extension_refresh_depends_on_the_signed_zip_and_inventory_row() {
        let root = cortexkit_test_support::ScratchDir::new("upgrade-chrome-extension");
        let mut inventory = Inventory::load_locked(
            root.join("manifest.json"),
            "darwin-arm64",
            "test upgrade",
            Duration::ZERO,
        )
        .unwrap();
        let dir = extension::Paths::new(&root).live;
        let index: ReleaseIndex = serde_json::from_value(serde_json::json!({
            "schema": 1, "channel": "alpha", "generated_at_ms": 0,
            "components": {"cerebellum": {"release": "v2.0.0", "version": "2.0.0",
                "assets": {"darwin-arm64": {"ck-cerebellum-extension": {
                    "url": "https://example.invalid/extension.zip", "sha256": "22".repeat(32), "reports": null
                }}}}}
        })).unwrap();
        let mac = AlphaTarget::DarwinArm64;
        assert!(chrome_extension_refresh_needed(&inventory, &index, mac));
        // Releases for the other systems may come without the extension, and
        // then the person hears nothing about it.
        for target in AlphaTarget::ALL.into_iter().filter(|target| *target != mac) {
            assert!(!chrome_extension_refresh_needed(&inventory, &index, target));
            let mut listed = index.clone();
            let assets = &mut listed.components.get_mut("cerebellum").unwrap().assets;
            let extension = assets.remove(mac.label()).unwrap();
            assets.insert(target.label().into(), extension);
            assert!(chrome_extension_refresh_needed(&inventory, &listed, target));
        }
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("manifest.json"), "{}").unwrap();
        let tree = extension::tree_digest(&dir).unwrap().unwrap();
        for (digest, needs_refresh) in [("11", true), ("22", false)] {
            inventory
                .persist_retained(
                    extension::KIND,
                    &dir,
                    Map::from_iter([
                        (
                            "zip_sha256".into(),
                            serde_json::Value::String(digest.repeat(32)),
                        ),
                        (
                            "tree_digest".into(),
                            serde_json::Value::String(tree.clone()),
                        ),
                    ]),
                )
                .unwrap();
            assert_eq!(
                chrome_extension_refresh_needed(&inventory, &index, mac),
                needs_refresh
            );
        }
        fs::remove_dir_all(&dir).unwrap();
        assert!(
            chrome_extension_refresh_needed(&inventory, &index, mac),
            "a receipt without a tree is still missing an extension"
        );
        assert!(!dir.exists(), "planning must not extract the extension");
    }

    #[cfg(unix)]
    #[test]
    fn native_host_replacement_does_not_probe_and_verifies_placed_bytes() {
        let root = fixture_dir("native-host-no-version");
        let target = UpgradeTarget {
            component: Component::Cerebellum,
            binary: NATIVE_HOST,
            module_id: None,
        };
        let destination = root.join(NATIVE_HOST);
        let executable = b"#!/bin/sh\ntouch \"$0.was-run\"\nexit 2\n";
        write_executable(&destination, executable);
        let mut backend = managed_backend(&root, target, &destination);
        assert_eq!(
            installed_version(
                target,
                &destination,
                &backend.inventory,
                &[],
                &mut Vec::new()
            ),
            "version not reported"
        );

        stage_candidate(&mut backend, &root, target, executable);
        backend.create_rollback_copy(target).unwrap();
        backend.replace_destination(target).unwrap();
        backend.warm_execute(target).unwrap();
        backend.post_verify(target).unwrap();
        assert_eq!(
            inventory_string(&backend.inventory, &destination, "archive_sha256").as_deref(),
            Some("00")
        );
        assert!(!root.join(format!("{NATIVE_HOST}.was-run")).exists());
        // Change the bytes in place so the destination inode remains the same.
        fs::write(&destination, b"modified binary").unwrap();
        assert!(backend
            .post_verify(target)
            .unwrap_err()
            .contains("destination no longer matches the verified replacement"));
    }

    #[cfg(unix)]
    #[test]
    fn cerebellum_helpers_upgrade_in_the_module_transaction() {
        use crate::setup::UpgradeOperation;

        let root = fixture_dir("cerebellum-helper-upgrade");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let module = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum",
            module_id: Some("cerebellum"),
        };
        let native = UpgradeTarget {
            component: Component::Cerebellum,
            binary: NATIVE_HOST,
            module_id: None,
        };
        let pim = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum-pim",
            module_id: None,
        };
        let fda = UpgradeTarget {
            component: Component::Cerebellum,
            binary: "ck-cerebellum-fda",
            module_id: None,
        };
        let main_path = bin.join(module.binary);
        version_binary(&main_path, "0.1.0");
        let mut backend = managed_backend(&root, module, &main_path);
        backend.platform = AlphaTarget::DarwinArm64;
        let native_path = bin.join(NATIVE_HOST);
        fs::write(&native_path, b"old native host").unwrap();
        backend.inventory.record(
            "managed-binary",
            &native_path,
            Map::from_iter([(
                "sha256".into(),
                Value::String(super::super::upgrade_assets::sha256_file(&native_path).unwrap()),
            )]),
        );
        for target in [native, pim, fda] {
            backend.targets.insert(
                target.label().into(),
                ManagedUpgradeTarget {
                    target,
                    destination: bin.join(target.binary),
                    installed_version: if target == native {
                        "version not reported".into()
                    } else {
                        String::new()
                    },
                    installed_archive_sha256: None,
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            );
        }
        backend
            .new_companions
            .extend([pim.label().to_string(), fda.label().to_string()]);
        backend.inventory.save().unwrap();
        let index: ReleaseIndex = serde_json::from_value(serde_json::json!({
            "schema": 1,
            "channel": "alpha",
            "generated_at_ms": 0,
            "components": {
                "cerebellum": {
                    "release": "cerebellum-v0.2.0",
                    "version": "0.2.0",
                    "assets": {"darwin-arm64": {
                        "ck-cerebellum": {
                            "url": "https://example.invalid/ck-cerebellum.zip",
                            "sha256": "11",
                            "reports": "0.2.0"
                        },
                        "ck-cerebellum-native-host": {
                            "url": "https://example.invalid/ck-cerebellum-native-host.zip",
                            "sha256": "22"
                        },
                        "ck-cerebellum-pim": {
                            "url": "https://example.invalid/ck-cerebellum-pim.zip",
                            "sha256": "33"
                        },
                        "ck-cerebellum-fda": {
                            "url": "https://example.invalid/ck-cerebellum-fda.zip",
                            "sha256": "44"
                        }
                    }}
                }
            }
        }))
        .unwrap();
        backend.assets = ReleaseUpgradeAssetFetcher::from_index(index);
        let mut observed = UpgradeObserved::for_roster(vec![module, native, pim, fda]);
        observed.platform =
            super::super::model::PlatformObservation::Supported(AlphaTarget::DarwinArm64);
        observed.targets.insert(
            module.label().into(),
            UpgradeState::UpdateAvailable {
                from: "0.1.0".into(),
                to: "0.2.0".into(),
                reason: None,
            },
        );
        let plan = plan_upgrade(&observed);
        let replacements = plan
            .operations
            .iter()
            .filter_map(|operation| match operation {
                UpgradeOperation::ReplaceDestination { target } => Some(*target),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(replacements, [native, pim, fda, module]);
        let last_download = plan
            .operations
            .iter()
            .rposition(|operation| matches!(operation, UpgradeOperation::DownloadAndVerify { .. }))
            .unwrap();
        let first_replacement = plan
            .operations
            .iter()
            .position(|operation| matches!(operation, UpgradeOperation::ReplaceDestination { .. }))
            .unwrap();
        assert!(last_download < first_replacement);
        for target in [module, native, pim, fda] {
            if target == module {
                let candidate = root.join("main-candidate");
                version_binary(&candidate, "0.2.0");
                stage_candidate(&mut backend, &root, target, &fs::read(candidate).unwrap());
            } else {
                stage_candidate(
                    &mut backend,
                    &root,
                    target,
                    format!("new {}", target.binary).as_bytes(),
                );
            }
            backend.create_rollback_copy(target).unwrap();
            backend.replace_destination(target).unwrap();
            backend.warm_execute(target).unwrap();
        }
        assert!(backend.inventory.transaction_is_open());
        for target in [native, pim, fda, module] {
            backend.post_verify(target).unwrap();
            backend.finish_verified(target).unwrap();
        }
        assert!(!backend.inventory.transaction_is_open());
        for target in [module, native, pim, fda] {
            let path = bin.join(target.binary);
            assert!(path.is_file(), "missing {}", path.display());
            assert_eq!(path.parent(), main_path.parent());
            assert!(components::OWNED_BINARY_KINDS
                .iter()
                .any(|kind| backend.inventory.owns_path(kind, &path)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_tightens_existing_modes_only_on_owned_files() {
        use std::os::unix::fs::PermissionsExt;

        let root = fixture_dir("upgrade-mode-repair");
        let data_dir = root.join("cortexkit");
        let binary_dir = data_dir.join("bin");
        let config_dir = root.join(".config/cortexkit");
        let runtime_dir = root.join("Library/LaunchAgents");
        let claustrum_dir = data_dir.join("claustrum");
        let directories = [
            data_dir.clone(),
            binary_dir.clone(),
            config_dir.clone(),
            runtime_dir.clone(),
            claustrum_dir.clone(),
            data_dir.join("cmd"),
            data_dir.join("stores"),
        ];
        for directory in &directories {
            fs::create_dir_all(directory).unwrap();
        }
        let binary = binary_dir.join("ck-aft");
        let config = config_dir.join("subc.jsonc");
        let runtime = runtime_dir.join("cortexkit.subc.plist");
        let key = claustrum_dir.join("master.key");
        let manifest = data_dir.join("installer-manifest.json");
        let unrelated = data_dir.join("user-note.txt");
        for path in [&binary, &config, &runtime, &key, &unrelated] {
            fs::write(path, "contents").unwrap();
        }
        let mut inventory = Inventory::load(&manifest, "macos-arm64").unwrap();
        inventory.record("managed-binary", &binary, Map::new());
        inventory.record("configuration", &config, Map::new());
        inventory.record("runtime-definition", &runtime, Map::new());
        inventory.save().unwrap();

        for directory in &directories {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o777)).unwrap();
        }
        for path in [&binary, &config, &runtime, &key, &manifest, &unrelated] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o666)).unwrap();
        }
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o777)).unwrap();

        tighten_upgrade_permissions(&data_dir, &inventory).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data_dir), 0o700);
        assert_eq!(mode(&binary_dir), 0o755);
        assert_eq!(mode(&data_dir.join("cmd")), 0o755);
        assert_eq!(mode(&config_dir), 0o700);
        assert_eq!(mode(&runtime_dir), 0o755);
        assert_eq!(mode(&claustrum_dir), 0o700);
        assert_eq!(mode(&binary), 0o755);
        assert_eq!(mode(&config), 0o600);
        assert_eq!(mode(&runtime), 0o644);
        assert_eq!(mode(&key), 0o600);
        assert_eq!(mode(&manifest), 0o644);
        assert_eq!(mode(&unrelated), 0o666);
    }

    #[cfg(unix)]
    fn isolated_backend(root: &Path, target: UpgradeTarget) -> SystemUpgradeBackend {
        SystemUpgradeBackend {
            module_control: None,
            decision: None,
            platform: AlphaTarget::LinuxX64,
            runner: Box::new(crate::setup::runtime::SystemCommandRunner),
            core_cut: CoreCut::default(),
            plexus_admin_verified: false,
            grouped_placement: false,
            menu_before: None,
            health_before: health::HealthBefore::default(),
            app_hold: None,
            rollback_prompt: None,
            journal_activations: BTreeMap::new(),
            daemon_restarted_after: None,
            targets: [(
                target.label().to_string(),
                ManagedUpgradeTarget {
                    target,
                    destination: root.join(target.label()),
                    installed_version: "0.1.0".into(),
                    installed_archive_sha256: None,
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            )]
            .into_iter()
            .collect(),
            executable: root.join("ck"),
            subc: None,
            find_connection: Box::new(|| None),
            config_path: root.join("subc.jsonc"),
            assets: ReleaseUpgradeAssetFetcher::from_index(ReleaseIndex {
                schema: 1,
                channel: "alpha".into(),
                generated_at_ms: 0,
                components: BTreeMap::new(),
            }),
            index_published: false,
            inventory: Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap(),
            prepared: WaitingAssets::default(),
            activated_inodes: [(
                target.label().into(),
                destination_inode(&root.join(target.label())).unwrap(),
            )]
            .into_iter()
            .collect(),
            new_companions: BTreeSet::new(),
            expected_versions: [(target.label().to_string(), "0.1.0".into())]
                .into_iter()
                .collect(),
            planned_from: BTreeMap::new(),
            supervised_modules: BTreeSet::new(),
            left_stopped: BTreeSet::new(),
            keyring_is_closed: false,
            approval: approval::Approval::default(),
            rollback: RollbackRule::default(),
            in_place: Default::default(),
            nvidia_part_removed: false,
            lines: Lines::new(UpgradeOutput::Terminal),
        }
    }

    #[cfg(unix)]
    pub(super) fn daemon_build_backend(
        root: &Path,
        disk: Value,
        running: Value,
    ) -> SystemUpgradeBackend {
        write_executable(&root.join("ck-subc"), format!(
            "#!/bin/sh\nif [ \"$1\" = --build-info ]; then\n  echo '{disk}'\nelse\n  echo 'ck-subc 0.20.83'\nfi\n"
        ).as_bytes());
        write_executable(
            &root.join("ck"),
            format!("#!/bin/sh\necho '{running}'\n").as_bytes(),
        );
        let target = upgrade_target("ck-subc");
        let mut backend = isolated_backend(root, target);
        backend.set_expected_version(target, "0.20.83".to_string());
        let connection_path = root.join("connection.json");
        subc_transport::write_atomic(
            &connection_path,
            &subc_transport::ConnectionInfo {
                schema: subc_transport::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![subc_transport::Endpoint {
                    host: "127.0.0.1".to_string(),
                    port: 1,
                }],
                key: vec![7; 32],
                daemon_id: [8; 16],
                pid: 44,
                daemon_ver: "0.36.5".to_string(),
            },
        )
        .unwrap();
        backend.subc = Some(connection_path);
        backend
    }

    #[cfg(unix)]
    pub(super) fn core_build(sha: Option<&str>, lock: Option<&str>) -> Value {
        serde_json::json!({"core_version": "0.20.83", "build_git_sha": sha, "build_lock_digest": lock})
    }

    /// The build-identity read of a daemon this run replaced uses the bound for
    /// a binary setup placed. In this test the read is the script's first
    /// invocation, which sleeps past the short bound; the longer bound lets the
    /// simulated delay complete.
    #[cfg(unix)]
    #[test]
    fn daemon_build_outlasts_a_slow_first_run_of_the_replaced_daemon() {
        let root = fixture_dir("daemon-build-slow-first-run");
        let build = core_build(Some(&"a".repeat(40)), Some(&"1".repeat(64)));
        let backend = daemon_build_backend(root.path(), build.clone(), build.clone());
        let ledger = root.path().join("first-run-ledger");
        write_executable(
            &root.path().join("ck-subc"),
            format!(
                "#!/bin/sh\nif [ ! -e \"{ledger}\" ]; then\n  : > \"{ledger}\"\n  sleep 2.5\nfi\nif [ \"$1\" = --build-info ]; then\n  echo '{build}'\nelse\n  echo 'ck-subc 0.20.83'\nfi\n",
                ledger = ledger.display()
            )
            .as_bytes(),
        );
        let info = backend
            .daemon_build(upgrade_target("ck-subc"))
            .expect("a slow first run of the replaced daemon must not refuse its build read");
        assert_eq!(info.core_version, "0.20.83");
        assert!(ledger.exists(), "the slow first run happened");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_readiness_accepts_matching_core_build_with_library_0_36_5() {
        let root = fixture_dir("daemon-ready-core-build");
        let build = core_build(Some(&"a".repeat(40)), Some(&"1".repeat(64)));
        let backend = daemon_build_backend(root.path(), build.clone(), build);
        assert!(backend.daemon_ready().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn an_update_that_planned_before_the_service_ran_finds_it_after_the_restart() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let root = fixture_dir("daemon-ready-late-connection");
        let build = core_build(Some(&"a".repeat(40)), Some(&"1".repeat(64)));
        let mut backend = daemon_build_backend(root.path(), build.clone(), build);
        let path = backend.subc.take().unwrap();
        let written = std::sync::Arc::new(AtomicBool::new(false));
        let now = written.clone();
        backend.find_connection =
            Box::new(move || now.load(Ordering::SeqCst).then(|| path.clone()));
        assert!(!backend.daemon_ready().unwrap());
        written.store(true, Ordering::SeqCst);
        assert!(backend.daemon_ready().unwrap());
        backend.post_verify(upgrade_target("ck-subc")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn daemon_readiness_waits_for_old_build_with_same_library_version() {
        let root = fixture_dir("daemon-ready-old-build");
        let disk = core_build(Some(&"a".repeat(40)), Some(&"1".repeat(64)));
        let old = core_build(Some(&"b".repeat(40)), Some(&"1".repeat(64)));
        let backend = daemon_build_backend(root.path(), disk, old);
        assert!(!backend.daemon_ready().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn daemon_post_verify_accepts_matching_core_build_with_library_0_36_5() {
        let root = fixture_dir("daemon-post-core-build");
        let build = core_build(Some(&"a".repeat(40)), Some(&"1".repeat(64)));
        let mut backend = daemon_build_backend(root.path(), build.clone(), build);
        let evidence = backend.post_verify(upgrade_target("ck-subc")).unwrap();
        assert!(evidence.contains("version=0.20.83"), "{evidence}");
        assert!(evidence.contains("running-image=matched"), "{evidence}");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_post_verify_rejects_old_build_with_same_library_version() {
        let root = fixture_dir("daemon-post-old-build");
        let disk = core_build(Some(&"a".repeat(40)), Some(&"1".repeat(64)));
        let old = core_build(Some(&"b".repeat(40)), Some(&"1".repeat(64)));
        let mut backend = daemon_build_backend(root.path(), disk, old);
        let error = backend.post_verify(upgrade_target("ck-subc")).unwrap_err();
        assert!(error.contains("running"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_activation_never_accepts_absent_or_dirty_build_identity() {
        let root = fixture_dir("daemon-unverifiable-build");
        let sha = "a".repeat(40);
        let lock = "1".repeat(64);
        for disk in [
            core_build(None, Some(&lock)),
            core_build(Some("unavailable"), Some(&lock)),
            core_build(Some(&format!("{sha}-dirty")), Some(&lock)),
            core_build(Some(&sha), None),
        ] {
            let mut backend = daemon_build_backend(root.path(), disk.clone(), disk);
            assert!(backend
                .daemon_ready()
                .unwrap_err()
                .contains("build identity is unavailable"));
            assert!(backend
                .post_verify(upgrade_target("ck-subc"))
                .unwrap_err()
                .contains("build identity is unavailable"));
        }
        for running in [
            core_build(None, Some(&lock)),
            core_build(Some(&sha), None),
            core_build(Some(&sha), Some(&"2".repeat(64))),
        ] {
            let mut backend =
                daemon_build_backend(root.path(), core_build(Some(&sha), Some(&lock)), running);
            assert!(!backend.daemon_ready().unwrap());
            assert!(backend.post_verify(upgrade_target("ck-subc")).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn train_version_output_is_discovered_and_post_verified() {
        let root = ScratchDir::new("train-version-output");
        let target = upgrade_target("ck-mc");
        let version = "ck-mc-alpha.22464bf2";
        version_binary(&root.join("ck-mc"), version);
        assert_eq!(binary_version(&root.join("ck-mc")).unwrap(), version);
        let mut backend = isolated_backend(&root, target);
        backend.set_expected_version(target, version.into());
        assert!(backend.post_verify(target).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn post_verification_rejects_a_destination_changed_after_replacement() {
        let root = ScratchDir::new("changed-post-inode");
        let target = upgrade_target("ck-mc");
        let destination = root.join("ck-mc");
        version_binary(&destination, "0.1.0");
        let mut backend = isolated_backend(&root, target);
        let workspace = root.join("candidate");
        backend
            .inventory
            .record("managed-binary", &destination, serde_json::Map::new());
        fs::create_dir(&workspace).unwrap();
        let candidate = workspace.join("ck-mc");
        version_binary(&candidate, "0.1.0");
        backend.prepared.insert(
            target.label().into(),
            PreparedUpgradeAsset::test_candidate(candidate, target),
        );
        backend.create_rollback_copy(target).unwrap();
        backend.replace_destination(target).unwrap();
        assert!(backend.post_verify(target).is_ok());
        let rogue = root.join("rogue");
        version_binary(&rogue, "0.1.0");
        fs::rename(rogue, &destination).unwrap();
        let error = backend
            .post_verify(target)
            .expect_err("changed destination must fail");
        assert!(error.contains("destination inode mismatch"), "{error}");
    }

    /// A backend that owns one managed binary at `destination`, with the
    /// inventory kept outside the binary's directory so tests can compare that
    /// directory's whole listing. Builds on every platform: the destination
    /// need not be executable until something runs it.
    pub(in crate::setup) fn managed_backend(
        root: &Path,
        target: UpgradeTarget,
        destination: &Path,
    ) -> SystemUpgradeBackend {
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        inventory.record("managed-binary", destination, Map::new());
        inventory.save().unwrap();
        SystemUpgradeBackend {
            module_control: None,
            decision: None,
            platform: AlphaTarget::LinuxX64,
            runner: Box::new(crate::setup::runtime::SystemCommandRunner),
            core_cut: CoreCut::default(),
            plexus_admin_verified: false,
            grouped_placement: false,
            menu_before: None,
            health_before: health::HealthBefore::default(),
            app_hold: None,
            rollback_prompt: None,
            journal_activations: BTreeMap::new(),
            daemon_restarted_after: None,
            targets: BTreeMap::from([(
                target.label().to_string(),
                ManagedUpgradeTarget {
                    target,
                    destination: destination.to_path_buf(),
                    installed_version: "0.1.0".into(),
                    installed_archive_sha256: None,
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            )]),
            executable: root.join("ck"),
            subc: None,
            find_connection: Box::new(|| None),
            config_path: root.join("subc.jsonc"),
            assets: ReleaseUpgradeAssetFetcher::from_index(ReleaseIndex {
                schema: 1,
                channel: "alpha".into(),
                generated_at_ms: 0,
                components: BTreeMap::new(),
            }),
            index_published: false,
            inventory,
            prepared: WaitingAssets::default(),
            activated_inodes: BTreeMap::new(),
            new_companions: BTreeSet::new(),
            expected_versions: BTreeMap::from([(target.label().to_string(), "0.2.0".into())]),
            planned_from: BTreeMap::new(),
            supervised_modules: BTreeSet::new(),
            left_stopped: BTreeSet::new(),
            keyring_is_closed: false,
            approval: approval::Approval::default(),
            rollback: RollbackRule::default(),
            in_place: Default::default(),
            nvidia_part_removed: false,
            lines: Lines::new(UpgradeOutput::Terminal),
        }
    }

    /// Hands the backend a verified candidate with `bytes`, in its own
    /// workspace outside the binary's directory, as `download_and_verify` would.
    pub(in crate::setup) fn stage_candidate(
        backend: &mut SystemUpgradeBackend,
        root: &Path,
        target: UpgradeTarget,
        bytes: &[u8],
    ) {
        let workspace = root.join(format!("candidate-workspace-{}", target.label()));
        fs::create_dir(&workspace).unwrap();
        let candidate = workspace.join("candidate");
        #[cfg(unix)]
        write_executable(&candidate, bytes);
        #[cfg(not(unix))]
        fs::write(&candidate, bytes).unwrap();
        backend.prepared.insert(
            target.label().into(),
            PreparedUpgradeAsset::test_candidate(candidate, target),
        );
    }

    #[cfg(unix)]
    #[test]
    fn train_release_post_verifies_the_binarys_own_version() {
        let root = ScratchDir::new("train-post-verify");
        let target = upgrade_target("ck-mc");
        version_binary(&root.join("ck-mc"), "0.1.0");
        let mut backend = isolated_backend(&root, target);
        backend.assets = ReleaseUpgradeAssetFetcher::from_index(serde_json::from_value(serde_json::json!({
            "schema":1, "channel":"alpha", "generated_at_ms":0,
            "components":{"mc":{"release":"ck-mc-deadbeef", "version":null,
                "assets":{"linux-x64":{"ck-mc":{"url":"https://example.invalid/mc.zip", "sha256":"00", "reports":null}}}}}
        })).unwrap());
        backend.set_expected_version(target, "ck-mc-deadbeef".into());
        assert!(backend.post_verify(target).is_ok());
    }

    /// The release list names what the program prints. An update once compared the name
    /// of the release with the program's version, and no update of such a module ended well.
    #[cfg(unix)]
    #[test]
    fn an_update_checks_what_the_list_says_that_the_program_reports() {
        let root = ScratchDir::new("listed-reports");
        let target = upgrade_target("ck-mc");
        version_binary(&root.join("ck-mc"), "1.0.0-alpha0");
        let mut backend = isolated_backend(&root, target);
        backend.set_expected_version(target, "ck-mc-alpha.1".into());
        let mut verify = |reports: &str| {
            let platform = backend.platform.label();
            backend.assets = ReleaseUpgradeAssetFetcher::from_index(serde_json::from_value(serde_json::json!({
                "schema":1, "channel":"alpha", "generated_at_ms":0,
                "components":{"mc":{"release":"ck-mc-alpha.1", "version":null,
                    "assets":{platform:{"ck-mc":{"url":"https://example.invalid/mc.zip", "sha256":"00", "reports":reports}}}}}
            })).unwrap());
            backend.post_verify(target)
        };
        assert_eq!(verify("1.0.0-alpha0").map(|_| ()), Ok(()));
        let other = verify("1.0.0-alpha1").unwrap_err();
        assert!(other.contains("1.0.0-alpha1"), "{other}");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_uses_inventory_and_version_outputs_for_every_installed_component() {
        let root = fixture_dir("discovery");
        let ck = root.join("ck");
        let mcp = root.join("ck-subc-mcp");
        let aft = root.join("ck-aft");
        let daemon = root.join("ck-subc");
        let bus = root.join("ck-bus");
        let mc = root.join("ck-mc");
        version_binary(&ck, "1.0.0");
        version_binary(&mcp, "1.1.0");
        version_binary(&aft, "1.2.0");
        version_binary(&daemon, "1.3.0");
        version_binary(&bus, "1.4.0");
        version_binary(&mc, "99.0.0");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        for path in [&ck, &mcp, &aft, &daemon, &bus, &mc] {
            inventory.record("managed-binary", path, Map::new());
        }
        inventory.record("binary-placement", &ck, Map::new());

        let targets = discover_managed_upgrade_targets(
            &inventory,
            &ck,
            Some(&DaemonCatalogBuild {
                pid: 44,
                version: "0.36.5".to_string(),
            }),
        )
        .expect("discover targets");
        let mut expected = vec![
            "ck-nats-engine",
            "ck-nats-server",
            "ck-subc",
            "ck-subc-mcp",
            "ck-script-runner-bun",
            "ck-script-runner-python",
            "ck-bus",
            "ck-aft",
            "ck-mc",
        ];
        if super::super::desktop_session::current()
            == super::super::desktop_session::DesktopSession::Ready
        {
            expected.push(MENU_BINARY);
        }
        expected.push("ck");
        assert_eq!(
            targets
                .iter()
                .map(|item| item.target.label())
                .collect::<Vec<_>>(),
            expected
        );
        // Every version names its installed binary, not the daemon library.
        assert_eq!(targets[0].installed_version, "");
        assert_eq!(targets[1].installed_version, "");
        assert_eq!(targets[2].installed_version, "1.3.0");
        assert_eq!(targets[3].installed_version, "1.1.0");
        assert_eq!(targets[4].installed_version, "");
        assert_eq!(targets[5].installed_version, "");
        assert_eq!(targets[6].installed_version, "1.4.0");
        assert_eq!(targets[7].installed_version, "1.2.0");
        assert_eq!(targets[8].installed_version, "99.0.0");
        assert_eq!(targets.last().unwrap().installed_version, "1.0.0");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_uses_binary_core_release_instead_of_library_version() {
        let root = fixture_dir("discovery-core-release");
        let daemon = root.join("ck-subc");
        let mcp = root.join("ck-subc-mcp");
        version_binary(&daemon, "0.20.83");
        version_binary(&mcp, "0.1.38");
        let mut inventory = Inventory::load(root.join("inventory.json"), "linux-x64").unwrap();
        for path in [&daemon, &mcp] {
            inventory.record("managed-binary", path, Map::new());
        }
        let catalog = DaemonCatalogBuild {
            pid: 44,
            version: "0.36.5".to_string(),
        };
        for catalog in [Some(&catalog), None] {
            let targets =
                discover_managed_upgrade_targets(&inventory, &root.join("ck"), catalog).unwrap();
            assert_eq!(
                targets
                    .iter()
                    .find(|t| t.target.is_daemon())
                    .unwrap()
                    .installed_version,
                "0.20.83"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovery_reads_archive_digest_for_currency_not_binary_digest() {
        let root = fixture_dir("currency-digest");
        let ck = root.join("ck");
        let daemon = root.join("ck-subc");
        let mcp = root.join("ck-subc-mcp");
        version_binary(&ck, "1.0.0");
        version_binary(&daemon, "1.0.0");
        version_binary(&mcp, "0.1.0");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut fields = Map::new();
        fields.insert("sha256".to_string(), Value::String("ab".repeat(32)));
        fields.insert("archive_sha256".to_string(), Value::String("cd".repeat(32)));
        inventory.record("managed-binary", &mcp, fields);
        inventory.record("managed-binary", &daemon, Map::new());

        let targets = discover_managed_upgrade_targets(
            &inventory,
            &ck,
            Some(&DaemonCatalogBuild {
                pid: 44,
                version: "1.0.0".to_string(),
            }),
        )
        .expect("discover");
        let mcp_target = targets
            .iter()
            .find(|item| item.target == upgrade_target("ck-subc-mcp"))
            .expect("ck-subc-mcp");
        let archive = "cd".repeat(32);
        let binary = "ab".repeat(32);
        assert_eq!(
            mcp_target.installed_archive_sha256.as_deref(),
            Some(archive.as_str())
        );
        assert_ne!(
            mcp_target.installed_archive_sha256.as_deref(),
            Some(binary.as_str())
        );
    }

    /// A segment of `.`-separated numeric text is only a version component
    /// when it is non-empty ASCII digits: an empty segment ("1..2") or a
    /// non-ASCII digit (Arabic-Indic "١" below) must refuse, because the
    /// accepted text is recorded and rendered as the installed version.
    #[test]
    fn version_output_with_an_empty_segment_is_refused() {
        assert!(
            version_from_output(b"ck 1..2").is_err(),
            "an empty minor segment is not a version"
        );
        assert!(
            version_from_output(b"ck 1.2.").is_err(),
            "an empty patch segment is not a version"
        );
    }

    #[test]
    fn version_output_with_non_ascii_digits_is_refused() {
        assert!(
            version_from_output("ck ١.٢.٣".as_bytes()).is_err(),
            "non-ASCII digits are not a version"
        );
        assert!(
            version_from_output("ck 1.٢.3".as_bytes()).is_err(),
            "a single non-ASCII digit segment is not a version"
        );
    }

    #[test]
    fn release_versions_preserve_prerelease_and_build_suffixes() {
        assert_eq!(
            version_from_output(b"ck 0.18.0-rc.1+build.7").unwrap(),
            "0.18.0-rc.1+build.7"
        );
    }

    #[test]
    fn version_output_accepts_plain_and_prerelease_versions() {
        assert_eq!(
            version_from_output(b"ck 1.2.3").expect("plain version"),
            "1.2.3"
        );
        assert_eq!(
            version_from_output(b"ck 1.2.3-rc.1").expect("prerelease version"),
            "1.2.3-rc.1"
        );
    }

    #[test]
    fn missing_aft_archive_is_typed_release_incomplete() {
        let aft = upgrade_target("ck-aft");
        let target = ManagedUpgradeTarget {
            target: aft,
            destination: PathBuf::from("/managed/ck-aft"),
            installed_version: "1.0.0".to_string(),
            installed_archive_sha256: Some("ab".repeat(32)),
            registration_channel_missing: false,
            waiting_archive_sha256: None,
        };
        let mut metadata = UpdateMetadata {
            format_version: super::super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
            checked_at_unix_secs: 1,
            targets: BTreeMap::new(),
        };
        metadata.targets.insert(
            aft.label().to_string(),
            super::super::update_cache::CachedRelease {
                version: "2.0.0".to_string(),
                sha256: None,
                reports_release_version: true,
            },
        );
        let observed = observed_upgrade_targets(&metadata, &[target], Ok(BTreeSet::new()), None);
        assert!(matches!(
            observed.release(aft),
            super::super::model::ReleaseAvailability::Incomplete { .. }
        ));
    }

    #[test]
    fn upgrade_planner_uses_the_artifact_sources_same_signed_index_generation() {
        use super::super::release_index::fixture_component;

        let super::super::PlatformObservation::Supported(platform) =
            super::super::PlatformObservation::current()
        else {
            return;
        };
        let assets = |binary: &str, version: &str, digest: &str| {
            BTreeMap::from([(
                platform.label().to_string(),
                BTreeMap::from([(
                    binary.to_string(),
                    super::super::release_index::IndexAsset {
                        url: format!("https://example.invalid/{binary}.zip"),
                        source_url: None,
                        sha256: digest.to_string(),
                        bytes: 1,
                        reports: Some(version.to_string()),
                        executable_sha256: None,
                    },
                )]),
            )])
        };
        let mut index_components = BTreeMap::new();
        index_components.insert(
            "core".to_string(),
            fixture_component(
                "subc-core-v0.17.20",
                "0.17.20",
                assets("ck-subc", "0.17.20", "new-daemon"),
            ),
        );
        let mut aft = fixture_component("v1.0.0", "1.0.0", assets("ck-aft", "1.0.0", "new-aft"));
        aft.requires_core = Some("0.17.20".into());
        index_components.insert("aft".into(), aft);
        let index = ReleaseIndex {
            schema: 1,
            channel: "alpha".to_string(),
            generated_at_ms: 1,
            components: index_components,
        };
        let mut artifacts = ReleaseArtifactSource::from_index(index, platform);
        artifacts.ensure_index().expect("fixture index");
        let planning_index = artifacts.cloned_index().expect("same cached index");

        let daemon = upgrade_target("ck-subc");
        let aft = upgrade_target("ck-aft");
        let discovered = [
            ManagedUpgradeTarget {
                target: daemon,
                destination: PathBuf::from("/managed/ck-subc"),
                installed_version: "0.17.19".to_string(),
                installed_archive_sha256: Some("old-daemon".to_string()),
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            },
            ManagedUpgradeTarget {
                target: aft,
                destination: PathBuf::from("/managed/ck-aft"),
                installed_version: "0.9.0".to_string(),
                installed_archive_sha256: Some("old-aft".to_string()),
                registration_channel_missing: false,
                waiting_archive_sha256: None,
            },
        ];
        let mut metadata = UpdateMetadata {
            format_version: super::super::update_cache::UPDATE_CACHE_FORMAT_VERSION,
            checked_at_unix_secs: 1,
            targets: BTreeMap::new(),
        };
        for (target, version, digest) in
            [(daemon, "0.17.20", "new-daemon"), (aft, "1.0.0", "new-aft")]
        {
            metadata.targets.insert(
                target.label().to_string(),
                super::super::update_cache::CachedRelease {
                    version: version.to_string(),
                    sha256: Some(digest.to_string()),
                    reports_release_version: true,
                },
            );
        }
        let observed = observed_upgrade_targets(
            &metadata,
            &discovered,
            Ok(BTreeSet::from(["aft".to_string()])),
            Some(&planning_index),
        );
        let plan = plan_upgrade(&observed);

        assert_eq!(
            observed
                .requires_core
                .get(&Component::Aft)
                .map(String::as_str),
            Some("0.17.20")
        );
        assert!(plan.operations.iter().any(|operation| matches!(
            operation,
            super::super::model::UpgradeOperation::DownloadAndVerify { target } if *target == aft
        )));
        assert!(!plan.outcomes.iter().any(|outcome| matches!(
            outcome,
            super::super::model::PlanOutcome::TargetRefused { reason, .. } if reason.contains("aft")
        )));
    }

    #[cfg(unix)]
    #[test]
    fn initiate_module_restart_uses_module_id_not_binary_label() {
        let root = fixture_dir("initiate-restart-module-id");
        let aft = upgrade_target("ck-aft");
        let ck = root.join("ck");
        write_executable(
            &ck,
            r#"#!/bin/sh
if [ "$1" = "--json" ] && [ "$2" = "module" ] && [ "$3" = "restart" ]; then
    if [ "$4" = "aft" ]; then
        # A drain limit here would override the module's own.
        [ "$#" = 4 ] || { echo "unexpected arguments: $*" >&2; exit 2; }
        echo '{"applied":true}'
        exit 0
    else
        echo "unknown_module — module_id '$4' is not supervised" >&2
        exit 1
    fi
fi
exit 1
"#
            .as_bytes(),
        );

        let aft_path = root.join("ck-aft");
        write_executable(&aft_path, b"#!/bin/sh\necho 'ck-aft 1.0.0'\n");

        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        inventory.record("managed-binary", &aft_path, Map::new());

        let mut backend = SystemUpgradeBackend {
            module_control: None,
            decision: None,
            platform: AlphaTarget::LinuxX64,
            runner: Box::new(crate::setup::runtime::SystemCommandRunner),
            core_cut: CoreCut::default(),
            plexus_admin_verified: false,
            grouped_placement: false,
            menu_before: None,
            health_before: health::HealthBefore::default(),
            app_hold: None,
            rollback_prompt: None,
            journal_activations: BTreeMap::new(),
            daemon_restarted_after: None,
            targets: [(
                aft.label().to_string(),
                ManagedUpgradeTarget {
                    target: aft,
                    destination: aft_path,
                    installed_version: "1.0.0".to_string(),
                    installed_archive_sha256: None,
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            )]
            .into_iter()
            .collect(),
            executable: ck,
            subc: None,
            find_connection: Box::new(|| None),
            config_path: root.join("subc.jsonc"),
            assets: ReleaseUpgradeAssetFetcher::from_index(ReleaseIndex {
                schema: 1,
                channel: "alpha".to_string(),
                generated_at_ms: 0,
                components: BTreeMap::new(),
            }),
            index_published: false,
            inventory,
            prepared: WaitingAssets::default(),
            activated_inodes: BTreeMap::new(),
            new_companions: BTreeSet::new(),
            expected_versions: [(aft.label().to_string(), "2.0.0".to_string())]
                .into_iter()
                .collect(),
            planned_from: BTreeMap::new(),
            supervised_modules: ["aft".to_string()].into_iter().collect(),
            left_stopped: BTreeSet::new(),
            keyring_is_closed: false,
            approval: approval::Approval::default(),
            rollback: RollbackRule::default(),
            in_place: Default::default(),
            nvidia_part_removed: false,
            lines: Lines::new(UpgradeOutput::Terminal),
        };

        let result = backend.initiate_module_restart(aft);
        assert!(result.is_ok(), "initiate_module_restart failed: {result:?}");
    }

    /// The completion line is the planner's transition, not the binary's
    /// self-report: ck-subc-mcp prints its crate version 0.1.0, the planner
    /// leaves `from` empty for it, and the line must say "→ release", exactly
    /// as the dry-run did. The two lines are rendered by different code
    /// paths, so agreement between them is a test, not a consequence.
    #[cfg(unix)]
    #[test]
    fn completion_line_follows_the_planned_from_not_the_self_report() {
        let mcp = upgrade_target("ck-subc-mcp");
        let root = ScratchDir::new("completion-line");
        let inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut backend = SystemUpgradeBackend {
            module_control: None,
            decision: None,
            platform: AlphaTarget::LinuxX64,
            runner: Box::new(crate::setup::runtime::SystemCommandRunner),
            core_cut: CoreCut::default(),
            plexus_admin_verified: false,
            grouped_placement: false,
            menu_before: None,
            health_before: health::HealthBefore::default(),
            app_hold: None,
            rollback_prompt: None,
            journal_activations: BTreeMap::new(),
            daemon_restarted_after: None,
            targets: [(
                mcp.label().to_string(),
                ManagedUpgradeTarget {
                    target: mcp,
                    destination: root.join("ck-subc-mcp"),
                    installed_version: "0.1.0".to_string(),
                    installed_archive_sha256: None,
                    registration_channel_missing: false,
                    waiting_archive_sha256: None,
                },
            )]
            .into_iter()
            .collect(),
            executable: root.join("ck"),
            subc: None,
            find_connection: Box::new(|| None),
            config_path: root.join("subc.jsonc"),
            assets: ReleaseUpgradeAssetFetcher::from_index(ReleaseIndex {
                schema: 1,
                channel: "alpha".to_string(),
                generated_at_ms: 0,
                components: BTreeMap::new(),
            }),
            index_published: false,
            inventory,
            prepared: WaitingAssets::default(),
            activated_inodes: BTreeMap::new(),
            new_companions: BTreeSet::new(),
            expected_versions: [(mcp.label().to_string(), "0.17.36".to_string())]
                .into_iter()
                .collect(),
            planned_from: BTreeMap::new(),
            supervised_modules: BTreeSet::new(),
            left_stopped: BTreeSet::new(),
            keyring_is_closed: false,
            approval: approval::Approval::default(),
            rollback: RollbackRule::default(),
            in_place: Default::default(),
            nvidia_part_removed: false,
            lines: Lines::new(UpgradeOutput::Terminal),
        };

        // Without the planner's word, the line falls back to the self-report.
        assert_eq!(
            backend.completion_line(mcp),
            "upgraded ck-subc-mcp 0.1.0 → 0.17.36, restarted"
        );
        backend.set_planned_from(mcp, String::new());
        assert_eq!(
            backend.completion_line(mcp),
            "upgraded ck-subc-mcp → release 0.17.36, restarted"
        );
    }
}
