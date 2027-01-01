//! The unpacked Chrome extension follows the installed Cerebellum program.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Serialize, Serializer};

use super::{
    apply::{
        extension,
        module_steps::{register_chrome_host, ChromeRegistration},
    },
    components::{self, NATIVE_HOST},
    install_lock::InstallHold,
    inventory::Inventory,
    model::{AlphaTarget, Component, PlatformObservation, UpgradeTarget},
    release_index::{IndexAsset, ReleaseIndex},
    runtime::{CommandRunner, RuntimePlatform, SystemCommandRunner},
    upgrade::{
        chrome_extension_refresh_needed, load_current_inventory, load_current_inventory_root,
    },
    IndexReleaseSource, ManagedUpgradeTarget, UpdateCache, UpgradeOperation, UpgradePlan,
};

pub(super) const PROGRAM: &str = "ck-cerebellum";
const PENDING: &str =
    "The next update also gives the extension for your own Chrome its new version.";
const CHECK_PENDING: &str =
    "Run `ck upgrade` to give the extension for your own Chrome its new version.";
const UPDATE_MESSAGE: &str = "The extension for your own Chrome needs its new version.";
const REMEDY: &str = "run `ck setup cerebellum`";
const EDITED: &str = "The extension for your own Chrome couldn't be checked or was changed by hand";
const UNDO_MISMATCH: &str = "The extension for your own Chrome doesn't match the earlier version; after the next update, run `ck setup cerebellum` if it still doesn't match.";
pub const RELOAD: &str = "If you use Browser and Computer Use in your own Chrome, restart Chrome, or click the extension's reload button in chrome://extensions, to use its new version.";

pub(super) const TARGET: UpgradeTarget = UpgradeTarget {
    component: Component::Cerebellum,
    binary: extension::ASSET,
    module_id: None,
};

#[derive(Clone, Debug, Serialize)]
pub struct StillToDo {
    code: &'static str,
    module_id: &'static str,
    name: &'static str,
    #[serde(serialize_with = "wire_sentence")]
    pub sentence: String,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    fix: Option<Fix>,
    #[serde(serialize_with = "wire_sentence")]
    message: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "fix", rename_all = "snake_case")]
enum Fix {
    Upgrade,
    Setup { part: &'static str },
}

fn wire_sentence<S: Serializer>(text: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&super::presentation::plain(text, 300))
}

impl StillToDo {
    pub(super) fn chrome(sentence: impl Into<String>) -> Self {
        let sentence = sentence.into();
        let (fix, message) = if sentence == PENDING || sentence == CHECK_PENDING {
            (Some(Fix::Upgrade), UPDATE_MESSAGE.to_owned())
        } else if let Some(message) = sentence
            .strip_suffix(&format!("; {REMEDY}."))
            .or_else(|| sentence.strip_suffix(&format!(", then {REMEDY}.")))
        {
            (
                Some(Fix::Setup { part: "cerebellum" }),
                format!("{message}."),
            )
        } else if sentence.contains(REMEDY) {
            (
                Some(Fix::Setup { part: "cerebellum" }),
                "The extension for your own Chrome needs attention.".into(),
            )
        } else {
            (None, sentence.clone())
        };
        Self {
            code: "chrome_extension",
            module_id: "cerebellum",
            name: "Browser and Computer Use",
            sentence,
            fix,
            message,
        }
    }
}

pub(super) fn name_pending(value: &mut serde_json::Value, notes: &[StillToDo]) {
    if !notes.is_empty() {
        value["still_to_do"] = serde_json::json!(notes);
    }
}

#[doc(hidden)]
#[derive(Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Finish {
    NothingToDo,
    Busy,
    Finished {
        changed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    Failed {
        error: String,
    },
}

/// Do only the pending work that matches the program already installed.
#[doc(hidden)]
pub fn finish() -> Finish {
    try_finish().unwrap_or_else(|error| Finish::Failed { error })
}

fn try_finish() -> Result<Finish, String> {
    let root = load_current_inventory_root()?;
    let manifest = root.join("installer-manifest.json");
    if !manifest.try_exists().map_err(|error| error.to_string())? {
        return Ok(Finish::NothingToDo);
    }
    let Some(_hold) = InstallHold::take_if_free(&manifest, "ck upgrade --finish")? else {
        return Ok(Finish::Busy);
    };
    if super::unfinished(&root)?.is_some() {
        return Err("An interrupted installation needs to be recovered first.".into());
    }
    let inventory = load_current_inventory()?;
    let program = program_path(&root);
    let Some(digest) = extension::program_digest(&inventory, &program) else {
        return Ok(Finish::NothingToDo);
    };
    let paths = extension::Paths::new(&root);
    if extension::refresh_pending(&paths, &inventory).is_some_and(|note| note != PENDING)
        || extension::check_ownership(&paths, &inventory).is_err()
    {
        return Ok(Finish::NothingToDo);
    }
    let source = IndexReleaseSource::for_review(&UpdateCache::from_environment(), &root);
    let index = source.cloned_index().map_err(|error| error.to_string())?;
    let Some(refresh) = Refresh::installed(&inventory, &index.index, &program)
        .filter(|refresh| refresh.note.sentence == PENDING)
    else {
        return Ok(Finish::NothingToDo);
    };
    let _archive = if let Some(zip) = &refresh.download {
        // The installed program cannot be swapped out between this check and
        // the extension swap: setup, upgrade and undo use the same lock.
        Some(super::upgrade_prefetch::prefetch_chrome(zip).map_err(|error| error.to_string())?)
    } else {
        None
    };
    let warning = keep_before_finish(&root, &inventory, &program, digest)?;
    let result = refresh.after_commit();
    match (result.note, result.record_error) {
        (Some(note), _) => Err(note.sentence),
        (None, Some(error)) => Err(error),
        (None, None) => Ok(Finish::Finished {
            changed: result.changed,
            warning,
        }),
    }
}

#[derive(Clone, Debug)]
pub struct Refresh {
    root: PathBuf,
    program: PathBuf,
    program_digest: String,
    installed_program: bool,
    pub(super) version: String,
    pub(super) download: Option<IndexAsset>,
    zip: IndexAsset,
    host_digest: Option<String>,
    pub note: StillToDo,
}

#[derive(Default)]
pub struct Refreshed {
    pub changed: bool,
    pub note: Option<StillToDo>,
    record_error: Option<String>,
}

fn release_assets(
    index: &ReleaseIndex,
    target: AlphaTarget,
) -> Option<(&IndexAsset, &IndexAsset, Option<&IndexAsset>)> {
    let assets = index
        .components
        .get(Component::Cerebellum.label())?
        .assets
        .get(target.label())?;
    Some((
        assets.get(PROGRAM)?,
        assets.get(extension::ASSET)?,
        assets.get(NATIVE_HOST),
    ))
}

impl Refresh {
    pub fn check_note(&self) -> Option<StillToDo> {
        self.installed_program.then(|| {
            if self.note.sentence == PENDING {
                StillToDo::chrome(CHECK_PENDING)
            } else {
                self.note.clone()
            }
        })
    }

    pub fn plan(
        plan: &UpgradePlan,
        discovered: &[ManagedUpgradeTarget],
        index: &ReleaseIndex,
    ) -> Option<Self> {
        // Exercise the handoff from an updater that predates the Chrome step.
        #[cfg(feature = "test-support")]
        if skip_during_upgrade() {
            return None;
        }
        Self::observe(
            plan,
            discovered,
            index,
            &load_current_inventory().ok()?,
            components::host_alpha_target(),
        )
    }

    pub(super) fn observe(
        plan: &UpgradePlan,
        discovered: &[ManagedUpgradeTarget],
        index: &ReleaseIndex,
        inventory: &Inventory,
        platform: AlphaTarget,
    ) -> Option<Self> {
        let item = discovered
            .iter()
            .find(|item| item.target.binary == PROGRAM)?;
        let places_program = plan.operations.iter().any(|op| {
            matches!(op, UpgradeOperation::ReplaceDestination { target } if *target == item.target)
        });
        if !plan.is_authorized() {
            return None;
        }
        Self::observe_program(
            inventory,
            index,
            platform,
            &item.destination,
            places_program,
            &item.installed_version,
        )
    }

    pub(super) fn installed(
        inventory: &Inventory,
        index: &ReleaseIndex,
        destination: &Path,
    ) -> Option<Self> {
        let platform = components::host_alpha_target();
        Self::observe_program(inventory, index, platform, destination, false, "")
    }

    fn observe_program(
        inventory: &Inventory,
        index: &ReleaseIndex,
        platform: AlphaTarget,
        destination: &Path,
        places_program: bool,
        installed_version: &str,
    ) -> Option<Self> {
        let (program, zip, host) = release_assets(index, platform)?;
        let installed_program =
            extension::program_digest(inventory, destination) == Some(program.sha256.as_str());
        if !places_program && !installed_program {
            return None;
        }
        if !(places_program && host.is_some())
            && !chrome_extension_refresh_needed(inventory, index, platform)
        {
            return None;
        }
        let root = inventory.manifest().parent()?;
        let paths = extension::Paths::new(root);
        let needs_zip = extension::plan(&paths, inventory, &zip.sha256);
        let note = extension::refresh_pending(&paths, inventory)
            .filter(|note| note != PENDING)
            .unwrap_or_else(|| {
                if needs_zip.is_err() {
                    edited()
                } else {
                    PENDING.into()
                }
            });
        Some(Self {
            root: root.into(),
            program: destination.into(),
            program_digest: program.sha256.clone(),
            installed_program,
            version: index.components[Component::Cerebellum.label()]
                .version
                .clone()
                .unwrap_or_else(|| installed_version.into()),
            download: matches!(needs_zip, Ok(true)).then(|| zip.clone()),
            zip: zip.clone(),
            host_digest: host.map(|asset| asset.sha256.clone()),
            note: StillToDo::chrome(note),
        })
    }

    /// Call only after the program update and its undo record have succeeded.
    pub fn after_commit(&self) -> Refreshed {
        match writable(&self.root) {
            Ok(mut inventory) => self.apply(
                &mut inventory,
                RuntimePlatform::current(),
                &mut SystemCommandRunner,
            ),
            Err(error) => {
                tracing::debug!(%error, "could not open the Chrome extension receipt");
                Refreshed {
                    note: Some(StillToDo::chrome(unavailable())),
                    ..Default::default()
                }
            }
        }
    }

    fn apply(
        &self,
        inventory: &mut Inventory,
        platform: RuntimePlatform,
        runner: &mut dyn CommandRunner,
    ) -> Refreshed {
        // A part may have been held back even though the rest of the update succeeded.
        if extension::program_digest(inventory, &self.program) != Some(self.program_digest.as_str())
        {
            return Refreshed::default();
        }
        let paths = extension::Paths::new(
            inventory
                .manifest()
                .parent()
                .expect("inventory has a parent"),
        );
        let mut refreshed = Refreshed::default();
        let result = (|| {
            let needs_zip =
                extension::plan(&paths, inventory, &self.zip.sha256).map_err(|error| {
                    tracing::debug!(%error, "could not check ownership of the Chrome extension");
                    edited()
                })?;
            // Record the retry before touching the directory. The tree and the
            // Chrome registration can be interrupted independently.
            if needs_zip || self.host_digest.is_some() {
                extension::record_refresh(&paths, inventory, Some(PENDING)).map_err(|error| {
                    tracing::debug!(%error, "could not record the Chrome extension retry");
                    unavailable()
                })?;
            }
            refreshed.changed = extension::ensure_prefetched(&paths, inventory, &self.zip.sha256)
                .map_err(|error| {
                tracing::debug!(%error, "could not install the Chrome extension");
                unavailable()
            })?;
            extension::bind_program(&paths, inventory, &self.program_digest).map_err(|error| {
                tracing::debug!(%error, "could not bind the Chrome extension to the program");
                unavailable()
            })?;
            if let Some(expected) = &self.host_digest {
                let bin = self
                    .program
                    .parent()
                    .expect("installed program has a folder");
                let host = components::desired_binary_path(bin, NATIVE_HOST);
                if extension::program_digest(inventory, &host) != Some(expected) {
                    return Err(format!("The native host for your own Chrome isn't installed for this version; {REMEDY}."));
                }
                register(bin, platform, runner)?;
            }
            Ok::<(), String>(())
        })();
        let note = result.err();
        if let Err(error) = extension::record_refresh(&paths, inventory, note.as_deref()) {
            tracing::debug!(%error, "could not record the Chrome extension result");
            refreshed.record_error = Some(error);
        }
        refreshed.note = note.map(StillToDo::chrome);
        refreshed
    }
}

fn unavailable() -> String {
    format!("The extension for your own Chrome couldn't be installed; {REMEDY}.")
}

fn edited() -> String {
    format!("{EDITED}; {REMEDY}.")
}

fn register(
    bin: &Path,
    platform: RuntimePlatform,
    runner: &mut dyn CommandRunner,
) -> Result<(), String> {
    match register_chrome_host(platform, bin, runner) {
        Ok(ChromeRegistration::Done | ChromeRegistration::Skipped) => Ok(()),
        Ok(ChromeRegistration::NeedsAttention(sentence)) if sentence.contains(REMEDY) => {
            Err(sentence)
        }
        Ok(ChromeRegistration::NeedsAttention(sentence)) => {
            tracing::debug!(%sentence, "could not register the Chrome native host");
            Err(format!(
                "The native host couldn't register with your own Chrome; {REMEDY}."
            ))
        }
        Err(error) => {
            tracing::debug!(%error, "could not register the Chrome native host");
            Err(format!(
                "The native host couldn't register with your own Chrome; {REMEDY}."
            ))
        }
    }
}

fn writable(root: &Path) -> Result<Inventory, String> {
    Inventory::load_locked(
        root.join("installer-manifest.json"),
        &PlatformObservation::current().to_string(),
        "ck upgrade Chrome extension",
        Duration::ZERO,
    )
}

pub(crate) fn program_path(root: &Path) -> PathBuf {
    components::desired_binary_path(&root.join("bin"), PROGRAM)
}

fn listed_zip(root: &Path, program_digest: &str) -> Option<String> {
    let list = super::kept_app::current_list(root).ok()?;
    let (program, zip, _) = release_assets(&list, components::host_alpha_target())?;
    (program.sha256 == program_digest).then(|| zip.sha256.clone())
}

fn backup_folder(window: &Path) -> PathBuf {
    window.join("chrome-extension")
}

fn keep_before_finish(
    root: &Path,
    inventory: &Inventory,
    program: &Path,
    current: &str,
) -> Result<Option<String>, String> {
    let result = (|| -> std::io::Result<()> {
        use crate::window::{
            journal::{self, Owner, State},
            update::{ChangeAction, ChangeState},
            Windows,
        };
        use std::io::Error;

        let windows = Windows::at(root, None).map_err(|error| Error::other(error.message))?;
        for (window, metadata) in windows.open_upgrade_updates().map_err(Error::other)? {
            let Some(metadata) = metadata else { continue };
            if metadata.unbacked
                || metadata.finished_ms.is_none()
                || window.state(Owner::liveness) != State::Open
            {
                continue;
            }
            let mut rows = std::collections::BTreeMap::new();
            for change in &metadata.changes {
                if let ChangeAction::Inventory {
                    row_kind,
                    path,
                    before,
                    after,
                } = &change.action
                {
                    if change.state == ChangeState::Done && path == program {
                        rows.entry(row_kind.as_str())
                            .and_modify(|pair: &mut (_, _)| pair.1 = after.as_ref())
                            .or_insert((before.as_ref(), after.as_ref()));
                    }
                }
            }
            let replaced = window
                .steps
                .iter()
                .any(|entry| entry.done && !entry.undone && entry.step.target == program);
            let mut owned = components::OWNED_BINARY_KINDS
                .iter()
                .filter_map(|kind| rows.get(kind));
            fn archive(row: &serde_json::Value) -> Option<&str> {
                row.get("archive_sha256")?.as_str()
            }
            // A replacement may move the receipt from one inventory kind to
            // another. Use the same ownership precedence as the live program.
            let after = owned
                .clone()
                .find_map(|(_, after)| *after)
                .and_then(archive);
            let Some(after) = after else {
                if replaced {
                    return Err(Error::other(
                        "the update didn't record the earlier Chrome program",
                    ));
                }
                continue;
            };
            if after != current {
                continue;
            }
            let Some(before) = owned.find_map(|(before, _)| *before).and_then(archive) else {
                return Err(Error::other(
                    "the update didn't record the earlier Chrome program",
                ));
            };
            let window = journal::dir(windows.root(), &window.id).map_err(Error::other)?;
            return extension::save_for_undo(
                &extension::Paths::new(root),
                inventory,
                &backup_folder(&window),
                before,
                listed_zip(root, before).as_deref(),
            );
        }
        Ok(())
    })();
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::StorageFull => Err(error.to_string()),
        Err(error) => Ok(Some(format!(
            "could not keep the previous Chrome extension for undo: {error}"
        ))),
        Ok(()) => Ok(None),
    }
}

pub(super) fn save_for_undo(root: &Path, window: &Path) -> Result<(), String> {
    #[cfg(feature = "test-support")]
    if skip_during_upgrade() {
        return Ok(());
    }
    let inventory = Inventory::load_snapshot(
        root.join("installer-manifest.json"),
        &PlatformObservation::current().to_string(),
    )?;
    let Some(program) = extension::program_digest(&inventory, &program_path(root)) else {
        return Ok(());
    };
    let paths = extension::Paths::new(root);
    extension::save_for_undo(
        &paths,
        &inventory,
        &backup_folder(window),
        program,
        listed_zip(root, program).as_deref(),
    )
    .map_err(|error| error.to_string())
}

#[cfg(feature = "test-support")]
fn skip_during_upgrade() -> bool {
    std::env::var_os("CK_TEST_UPGRADE_WITHOUT_CHROME").is_some()
}

pub(crate) fn restore_after_undo(root: &Path, window: &Path) -> Option<String> {
    let result = (|| {
        let mut inventory = writable(root)?;
        let paths = extension::Paths::new(root);
        let backup = backup_folder(window);
        let Some(program) =
            extension::program_digest(&inventory, &program_path(root)).map(str::to_owned)
        else {
            return Ok(None);
        };
        let zip = listed_zip(root, &program);
        if zip.is_none() && !inventory.owns_path(extension::KIND, &paths.live) && !backup.exists() {
            return Ok(None);
        }
        let matches = extension::restore_for_undo(&paths, &mut inventory, &backup, &program)?
            || extension::matches_program(&paths, &inventory, &program, zip.as_deref())?;
        if !matches {
            return Ok(Some(UNDO_MISMATCH.into()));
        }
        let bin = root.join("bin");
        let host = components::desired_binary_path(&bin, NATIVE_HOST);
        let note = extension::program_digest(&inventory, &host).and_then(|_| {
            register(&bin, RuntimePlatform::current(), &mut SystemCommandRunner).err()
        });
        extension::record_refresh(&paths, &mut inventory, note.as_deref())?;
        Ok::<_, String>(note)
    })();
    result.unwrap_or_else(|error| {
        tracing::debug!(%error, "could not restore the Chrome extension with its program");
        Some(UNDO_MISMATCH.into())
    })
}
