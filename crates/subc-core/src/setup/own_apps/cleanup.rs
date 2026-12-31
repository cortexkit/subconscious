//! Only the installed owners of the old stores remove their data. An unknown
//! profile, operation, or binary is not a reason to guess what is safe.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;

use super::{
    back, back_pages as copy,
    connection::Parts,
    discovery, driver,
    entries::{self, App},
    journal::{self, Locked},
    live_settings::Live,
    pages::{self, Presentation},
    protocol::{self, Refusal},
    run::{self, Connect},
    work, Transport,
};
use crate::setup::{inventory::Inventory, runtime::RuntimePlatform, InstallHold};

#[derive(Clone, Copy)]
enum Asset {
    Aft,
    ContextModel,
}

impl Asset {
    fn binary(self) -> &'static str {
        match self {
            Self::Aft => "ck-aft",
            _ => "ck-mc",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Aft => &["cache", "clean-local-model"],
            Self::ContextModel => &["clean-local-model"],
        }
    }

    fn recognizes(self, name: &str) -> bool {
        match self {
            Self::Aft => matches!(name, "model" | "runtime" | "vectors"),
            Self::ContextModel => name == "model",
        }
    }
}

#[derive(Deserialize)]
struct Item {
    what: String,
    bytes: u64,
}

#[derive(Deserialize)]
struct Kept {
    what: String,
}

#[derive(Deserialize)]
struct Preview {
    /// `ck-aft` calls the list `would_remove` as long as nothing is deleted.
    #[serde(alias = "would_remove")]
    removed: Vec<Item>,
    kept: Vec<Kept>,
    freed_bytes: u64,
    old_database: Option<OldDatabase>,
}

#[derive(Deserialize)]
struct OldDatabase {
    bytes: u64,
}

fn unknown(found: &'static str) -> Refusal {
    Refusal::new("clean_up_unavailable", copy::CLEAN_UNKNOWN).found(found)
}

trait Owner {
    async fn clean(&self, asset: Asset, yes: bool) -> Result<Option<Preview>, Refusal>;
}

struct Installed(Inventory);

impl Owner for Installed {
    async fn clean(&self, asset: Asset, yes: bool) -> Result<Option<Preview>, Refusal> {
        let name = format!("{}{}", asset.binary(), std::env::consts::EXE_SUFFIX);
        let paths: BTreeSet<PathBuf> = crate::setup::components::OWNED_BINARY_KINDS
            .into_iter()
            .flat_map(|kind| self.0.paths_for_kind(kind))
            .filter(|path| {
                path.is_absolute() && path.file_name().is_some_and(|file| file == name.as_str())
            })
            .collect();
        let [program]: [PathBuf; 1] = paths
            .into_iter()
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| unknown("the installation doesn't name the program exactly once"))?;
        let pinned = crate::setup::components::OWNED_BINARY_KINDS
            .iter()
            .find_map(|kind| {
                self.0
                    .entry_for_path(kind, &program)?
                    .get("sha256")?
                    .as_str()
            })
            .ok_or_else(|| unknown("the installation has no digest of the program"))?;
        // On a Mac, `bin/` has a link into the part's app. What it leads to is what
        // runs, and its digest is compared below.
        #[cfg(unix)]
        let program = std::fs::canonicalize(&program)
            .map_err(|_| unknown("the program's file can't be read"))?;
        let metadata = std::fs::symlink_metadata(&program)
            .map_err(|_| unknown("the program's file can't be read"))?;
        if !metadata.file_type().is_file() {
            return Err(unknown("the program isn't a file"));
        }
        if crate::setup::install_journal::files::digest(&program)
            .map_err(|_| unknown("the program's digest can't be read"))?
            .as_deref()
            != Some(pinned)
        {
            return Err(unknown("the program isn't the installed one"));
        }
        let mut command = tokio::process::Command::new(program);
        command
            .args(asset.args())
            .arg("--json")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if yes {
            command.arg("--yes");
        }
        let result = tokio::time::timeout(Duration::from_secs(60), command.output())
            .await
            .map_err(|_| unknown("the program gave no answer in time"))?
            .map_err(|_| unknown("the program didn't start"))?;
        if result.status.code() == Some(2) {
            return Ok(None);
        }
        if !result.status.success() || result.stdout.len() > 64 * 1024 {
            return Err(unknown("the program refused"));
        }
        let report: Preview = serde_json::from_slice(&result.stdout)
            .map_err(|_| unknown("the program's answer can't be read"))?;
        if report
            .removed
            .iter()
            .any(|row| !asset.recognizes(&row.what))
            || report.kept.iter().any(|row| !asset.recognizes(&row.what))
        {
            return Err(unknown("the program names something that isn't its own"));
        }
        Ok(Some(report))
    }
}

fn unchanged(text: impl Into<String>) -> Connect {
    Connect::new("unchanged", 0, None, text.into(), None)
}

pub async fn clean_up(
    root: &Path,
    yes: bool,
    wire: &mut impl Transport,
    ui: &impl Presentation,
) -> Result<Connect, Refusal> {
    let result = look_and_clean(root, yes, wire, ui).await;
    if let Some(found) = result.as_ref().err().and_then(|refusal| refusal.found) {
        wire.note("clean-up", found);
    }
    result
}

async fn look_and_clean(
    root: &Path,
    yes: bool,
    wire: &mut impl Transport,
    ui: &impl Presentation,
) -> Result<Connect, Refusal> {
    super::offered()?;
    if !yes && !ui.can_ask() {
        return Err(Refusal::new(
            "connect_requires_yes",
            "Run this command in a terminal, or add `--yes`.",
        ));
    }
    let mut lock = Locked::acquire(root).map_err(run::lock_error)?;
    if let Some(back) = &lock.current().back {
        return Err(copy::pending(&back.apps));
    }
    if lock.current().active.is_some() {
        return Err(unknown("a connection is under way"));
    }
    let mut parts = Parts::look_in(wire, ui.terminal()).await;
    back::retry_notices(&mut lock, &mut parts).await?;
    if !lock.current().went_back.is_empty() || lock.current().completed.is_empty() {
        return Err(unknown(
            "no app is connected, or one that went back isn't settled",
        ));
    }
    let inventory = protocol::personal_apps(&mut parts, ui.terminal()).await?;
    let home = crate::mcp_apps::user_home().ok_or_else(|| unknown("no home folder"))?;
    let files = "the old search model, runtime and indexes, and the old database.";
    let oc_settings = entries::settings_file(App::OpenCode, &home, |name| std::env::var_os(name))
        .map_err(|_| unknown("the app's settings file can't be found"))?;
    if oc_settings.parent().is_none_or(discovery::open_code_one)
        || inventory
            .apps
            .iter()
            .filter(|row| row.app() == Some(App::OpenCode))
            .any(|row| discovery::open_code_one(&row.config_dir))
    {
        return Ok(unchanged(copy::clean_kept("OpenCode 1", files)));
    }
    if discovery::oh_my_pi(&home, |name| std::env::var_os(name)) {
        return Ok(unchanged(copy::clean_kept("Oh My Pi", files)));
    }
    let mut folders = discovery::project_folders();
    folders.extend(discovery::running_folders(&inventory));
    if !discovery::project_plugins(folders).is_empty() {
        return Ok(unchanged(copy::clean_kept("another app", files)));
    }
    let mut have_aft = false;
    let mut have_context = false;
    for done in &lock.current().completed {
        let source: driver::Work =
            driver::load(&journal::directory(root).join(&done.id).join("work.json"))?
                .ok_or_else(driver::recovery_error)?;
        for app in &done.apps {
            let row = work::app_rows(&inventory, *app)?;
            let target = source
                .targets
                .iter()
                .find(|row| row.app == *app)
                .ok_or_else(|| unknown("the record of the connection lacks the app"))?;
            if row.entry.file != target.settings || row.entry.value != target.source {
                return Err(unknown(
                    "the app's plugin entry isn't the one that was made",
                ));
            }
            have_aft |= target.parts.aft;
            have_context |= target.parts.magic_context;
        }
    }
    for row in &inventory.apps {
        let Some(app) = row.app() else { continue };
        driver::validate_entry(root, app, row)?;
        let bytes = entries::read(&row.entry.file)
            .map_err(|_| unknown("the app's settings can't be read"))?;
        let (old, loader) = entries::inspect(bytes.as_deref(), app, &row.entry.value)
            .map_err(|_| unknown("the app's settings aren't understood"))?;
        if old.aft
            || old.magic_context
            || !loader
                && lock
                    .current()
                    .completed
                    .iter()
                    .any(|done| done.apps.contains(&app))
        {
            return Ok(unchanged(copy::clean_old(app)));
        }
    }
    let manifest = root.join("installer-manifest.json");
    let owner = Installed(
        Inventory::load_snapshot(&manifest, RuntimePlatform::current().identifier())
            .map_err(|_| unknown("the list of installed parts can't be read"))?,
    );
    let models = [
        have_aft.then_some(Asset::Aft),
        have_context.then_some(Asset::ContextModel),
    ];
    let mut plans = Vec::new();
    let mut bytes = 0u64;
    for asset in models.into_iter().flatten() {
        let Some(preview) = owner.clean(asset, false).await? else {
            return Ok(unchanged(copy::CLEAN_UPDATE));
        };
        if !preview.kept.is_empty() {
            let reason = if matches!(asset, Asset::Aft) {
                "search with the small model"
            } else {
                "another app"
            };
            pages::notice(
                ui,
                copy::clean_kept(
                    reason,
                    &preview
                        .kept
                        .into_iter()
                        .map(|row| row.what)
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            );
        }
        if matches!(asset, Asset::ContextModel) {
            if let Some(database) = preview.old_database {
                pages::notice(ui, copy::database_stays(database.bytes));
            }
        }
        if !preview.removed.is_empty() {
            for item in preview.removed {
                bytes = bytes.saturating_add(item.bytes);
            }
            plans.push(asset);
        }
    }
    if bytes == 0 {
        return Ok(unchanged(copy::CLEAN_UNKNOWN));
    }
    if !yes && ui.ask(copy::clean_question(bytes)).await.as_deref() != Some(&[0]) {
        return Ok(unchanged("Not now"));
    }
    if plans.is_empty() {
        return Ok(unchanged("Not now"));
    }
    let config = subc_daemon::daemon_config::default_config_home().join("cortexkit");
    let mut live = Live {
        setup_search: false,
        wire: parts,
        root,
        manifest: &manifest,
        config: &config,
        ui,
        yes,
        key_left_in: None,
        missing_keys: BTreeSet::new(),
        projects_left: Vec::new(),
    };
    if !live.consolidate().await? {
        return Ok(unchanged("Not now"));
    }
    // Re-read before deletion: the questions may have been open for a while.
    let latest = protocol::personal_apps(&mut live.wire, ui.terminal()).await?;
    if discovery::oh_my_pi(&home, |name| std::env::var_os(name))
        || oc_settings.parent().is_none_or(discovery::open_code_one)
        || latest
            .apps
            .iter()
            .filter(|row| row.app() == Some(App::OpenCode))
            .any(|row| discovery::open_code_one(&row.config_dir))
    {
        return Err(unknown("an older app has appeared"));
    }
    for row in &latest.apps {
        let Some(app) = row.app() else { continue };
        driver::validate_entry(root, app, row)?;
        let bytes = entries::read(&row.entry.file)
            .map_err(|_| unknown("the app's settings can't be read"))?;
        let (old, loader) = entries::inspect(bytes.as_deref(), app, &row.entry.value)
            .map_err(|_| unknown("the app's settings aren't understood"))?;
        if old.aft
            || old.magic_context
            || !loader
                && lock
                    .current()
                    .completed
                    .iter()
                    .any(|done| done.apps.contains(&app))
        {
            return Ok(unchanged(copy::clean_old(app)));
        }
    }
    let _hold = InstallHold::take_now(&manifest, "ck connect --clean-up")
        .map_err(|_| run::lock_error(journal::LockError::Busy(None)))?;
    let mut freed = 0u64;
    for asset in plans {
        let Ok(Some(report)) = owner.clean(asset, true).await else {
            return Err(Refusal::with_code("clean_up_incomplete"));
        };
        freed = freed.saturating_add(report.freed_bytes);
    }
    if freed == 0 {
        return Ok(unchanged(copy::CLEAN_UNKNOWN));
    }
    Ok(Connect::new(
        "cleaned",
        0,
        None,
        copy::clean_done(freed),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `ck-aft` and `ck-mc` print, before and after they delete something.
    #[test]
    fn both_owners_answers_are_read() {
        for (answer, freed) in [
            (
                r#"{"would_remove":[{"what":"model","bytes":750}],"kept":[{"what":"runtime","reason":"in use"}],"freed_bytes":750}"#,
                750,
            ),
            (
                r#"{"removed":[{"what":"model","bytes":750}],"kept":[],"freed_bytes":750}"#,
                750,
            ),
            (
                r#"{"dry_run":true,"removed":[{"what":"model","bytes":750}],"kept":[],"freed_bytes":0,"old_database":{"path":"/a/context.db","bytes":9}}"#,
                0,
            ),
        ] {
            let read: Preview = serde_json::from_str(answer).unwrap();
            assert_eq!(read.removed[0].what, "model", "{answer}");
            assert_eq!(read.removed[0].bytes, 750, "{answer}");
            assert_eq!(read.freed_bytes, freed, "{answer}");
        }
    }
}
