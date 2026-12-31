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
    inventory::Inventory,
    model::{AlphaTarget, Component, PlatformObservation, UpgradeTarget},
    release_index::{IndexAsset, ReleaseIndex},
    runtime::{CommandRunner, RuntimePlatform, SystemCommandRunner},
    upgrade::{chrome_extension_refresh_needed, load_current_inventory},
    ManagedUpgradeTarget, UpgradeOperation, UpgradePlan,
};

const PROGRAM: &str = "ck-cerebellum";
const PENDING: &str =
    "The next update also gives the extension for your own Chrome its new version.";
const REMEDY: &str = "run `ck setup cerebellum`";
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
}

fn wire_sentence<S: Serializer>(text: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&super::presentation::plain(text, 300))
}

impl StillToDo {
    pub(super) fn chrome(sentence: impl Into<String>) -> Self {
        Self {
            code: "chrome_extension",
            module_id: "cerebellum",
            name: "Browser and Computer Use",
            sentence: sentence.into(),
        }
    }
}

pub(super) fn name_pending(value: &mut serde_json::Value, notes: &[StillToDo]) {
    if !notes.is_empty() {
        value["still_to_do"] = serde_json::json!(notes);
    }
}

#[derive(Clone, Debug)]
pub struct Refresh {
    root: PathBuf,
    program: PathBuf,
    program_digest: String,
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
    pub fn check_note(&self) -> StillToDo {
        if self.note.sentence == PENDING {
            StillToDo::chrome(
                "Run `ck upgrade` to give the extension for your own Chrome its new version.",
            )
        } else {
            self.note.clone()
        }
    }

    pub fn plan(
        plan: &UpgradePlan,
        discovered: &[ManagedUpgradeTarget],
        index: &ReleaseIndex,
    ) -> Option<Self> {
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
        let (program, zip, host) = release_assets(index, platform)?;
        let places_program = plan.operations.iter().any(|op| {
            matches!(op, UpgradeOperation::ReplaceDestination { target } if *target == item.target)
        });
        if !plan.is_authorized()
            || (!places_program
                && extension::program_digest(inventory, &item.destination)
                    != Some(program.sha256.as_str()))
        {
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
        let note = extension::refresh_pending(&paths, inventory).unwrap_or_else(|| PENDING.into());
        Some(Self {
            root: root.into(),
            program: item.destination.clone(),
            program_digest: program.sha256.clone(),
            version: index.components[Component::Cerebellum.label()]
                .version
                .clone()
                .unwrap_or_else(|| item.installed_version.clone()),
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
            let needs_zip = extension::plan(&paths, inventory, &self.zip.sha256).map_err(|error| {
                tracing::debug!(%error, "could not check ownership of the Chrome extension");
                format!("The extension for your own Chrome couldn't be checked or was changed by hand; {REMEDY}.")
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
        }
        refreshed.note = note.map(StillToDo::chrome);
        refreshed
    }
}

fn unavailable() -> String {
    format!("The extension for your own Chrome couldn't be installed; {REMEDY}.")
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

pub(super) fn save_for_undo(root: &Path, window: &Path) -> Result<(), String> {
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
