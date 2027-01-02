use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use super::{
    apply::extension,
    callosum,
    components::digest_file,
    config, install_journal,
    inventory::Inventory,
    model::Component,
    runtime::{self, CommandRunner, RuntimePaths, RuntimePlatform},
};

const CHROME_MANIFEST_NOTE: &str = "Chrome native-messaging manifest left in place: ~/Library/Application Support/Google/Chrome/NativeMessagingHosts/com.cortexkit.cerebellum.json";
const CHROME_MANIFEST: &str =
    "Library/Application Support/Google/Chrome/NativeMessagingHosts/com.cortexkit.cerebellum.json";
const CHROME_MANIFEST_FILE: &str = "com.cortexkit.cerebellum.json";
const CHROME_REGISTRY_KEY: &str =
    r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.cortexkit.cerebellum";

/// What the native host wrote for Chrome on this computer, as names for a
/// person. The host can't take its entry back, so removal leaves it.
fn chrome_registrations(platform: RuntimePlatform) -> Vec<String> {
    let folder = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let home = super::apply::user_home().ok();
    let config = match platform {
        RuntimePlatform::Macos => home,
        RuntimePlatform::Linux => folder("XDG_CONFIG_HOME").or_else(|| Some(home?.join(".config"))),
        RuntimePlatform::Windows => folder("LOCALAPPDATA"),
    };
    config
        .map(|config| registrations_in(platform, &config))
        .unwrap_or_default()
}

fn registrations_in(platform: RuntimePlatform, folder: &Path) -> Vec<String> {
    let paths = match platform {
        RuntimePlatform::Macos => vec![folder.join(CHROME_MANIFEST)],
        RuntimePlatform::Linux => ["google-chrome", "chromium"]
            .map(|browser| {
                folder
                    .join(browser)
                    .join("NativeMessagingHosts")
                    .join(CHROME_MANIFEST_FILE)
            })
            .to_vec(),
        RuntimePlatform::Windows => vec![folder
            .join("CortexKit")
            .join("cerebellum")
            .join(CHROME_MANIFEST_FILE)],
    };
    paths
        .into_iter()
        .filter(|path| fs::symlink_metadata(path).is_ok())
        .map(|path| match platform {
            RuntimePlatform::Windows => format!("{} and {CHROME_REGISTRY_KEY}", path.display()),
            _ => path.display().to_string(),
        })
        .map(|place| format!("Chrome native-messaging manifest left in place: {place}"))
        .collect()
}

/// A full uninstall names the macOS entry even when it isn't there. The other
/// systems name only what exists, because most installations never had it.
fn uninstall_registration_notes(platform: RuntimePlatform) -> Vec<String> {
    if platform == RuntimePlatform::Macos {
        vec![CHROME_MANIFEST_NOTE.to_string()]
    } else {
        let notes = chrome_registrations(platform);
        #[cfg(target_os = "linux")]
        let notes: Vec<_> = notes
            .into_iter()
            .chain(super::operator_prompt::left_behind())
            .collect();
        notes
            .into_iter()
            .chain(
                super::setup_steps::powershell_left_behind()
                    .map(|program| format!("Kept, because other programs may use it: {program}")),
            )
            .collect()
    }
}

pub(super) fn component_retention_notes(
    component: Component,
    platform: RuntimePlatform,
    binary_home: &Path,
    data_dir: &Path,
    inventory: &Inventory,
) -> Vec<String> {
    let paths = match component {
        Component::Callosum => callosum::owned_profiles(inventory)
            .chain(std::iter::once(
                subc_daemon::config_gate::standard::device_profile(binary_home),
            ))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|path| ("Connected Devices profile", path))
            .collect(),
        Component::Cerebellum => {
            vec![("Chrome extension", extension::Paths::new(data_dir).live)]
        }
        Component::Plexus => vec![("Plexus catalog", super::plexus_catalog::path(data_dir))],
        _ => Vec::new(),
    };
    paths
        .into_iter()
        .filter(|(_, path)| fs::symlink_metadata(path).is_ok())
        .map(|(name, path)| format!("{name} left in place: {}", path.display()))
        .chain(
            (component == Component::Cerebellum)
                .then(|| chrome_registrations(platform))
                .into_iter()
                .flatten(),
        )
        .collect()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UninstallReport {
    pub removed: Vec<PathBuf>,
    pub retained: Vec<String>,
    retained_apps: BTreeMap<PathBuf, Option<&'static str>>,
    parts: BTreeMap<Component, PartRemoval>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PartRemoval {
    removed: bool,
    kept: BTreeSet<PathBuf>,
}

impl UninstallReport {
    pub(super) fn keep_changed_app(&mut self, path: &Path, name: Option<&'static str>) {
        self.retained.push(format!(
            "modified managed destination retained: {}",
            path.display()
        ));
        self.retained_apps.insert(path.to_owned(), name);
    }

    pub(super) fn kept_app_lines(&self) -> impl Iterator<Item = String> + '_ {
        self.retained_apps.iter().map(|(path, name)| {
            let name = name
                .or_else(|| path.file_stem().and_then(|name| name.to_str()))
                .unwrap_or("the app");
            let shown = super::components::display_home_path(path);
            format!("Kept {name} because it was changed: {shown}")
        })
    }

    pub(super) fn part_result(&self, component: Component) -> String {
        match self.parts.get(&component) {
            Some(part) if !part.kept.is_empty() => {
                let paths: Vec<_> = part
                    .kept
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect();
                let prefix = if part.removed {
                    "partly removed; kept"
                } else {
                    "kept"
                };
                format!("{prefix}: {}", paths.join(", "))
            }
            Some(part) if part.removed => super::presentation::REMOVED.into(),
            _ => "no managed program to remove".into(),
        }
    }
}

/// What the person should know before CortexKit goes. The vault stays, but nothing
/// here can use it any more.
#[doc(hidden)]
pub const BEFORE_REMOVAL: &str = "Sign in to your services on another computer first if you still need them there, and remove this computer from your account with `ck account devices remove`.";

pub(super) fn kept_data_sentence(vault: bool) -> &'static str {
    if vault {
        "Your chats, settings and vault stay on this computer."
    } else {
        "Your chats and settings stay on this computer."
    }
}

pub(super) fn kept_folder_lines(
    data_dir: &Path,
    config_dir: Option<&Path>,
    state_dir: Option<&Path>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let folders: Vec<_> = [Some(data_dir), config_dir, state_dir]
        .into_iter()
        .flatten()
        .filter(|path| path.is_dir() && seen.insert(*path))
        .collect();
    if folders.is_empty() {
        return Vec::new();
    }
    let vault = vault_folders(data_dir)
        .iter()
        .any(|(_, path)| path.is_dir());
    let (these, go) = if folders.len() == 1 {
        ("this folder", "it")
    } else {
        ("these folders", "them")
    };
    let what = if vault {
        "Your chats and every saved key"
    } else {
        "Your chats"
    };
    let mut lines = vec![kept_data_sentence(vault).into()];
    lines.extend(
        folders
            .into_iter()
            .map(|path| format!("  {}", super::components::display_home_path(path))),
    );
    lines.push(format!(
        "To delete them too, delete {these}. {what} go with {go}."
    ));
    lines
}

const DOWNLOADED_MODELS: &str = "downloaded models";
const MODEL_SIZE_LIMIT: Duration = Duration::from_secs(2);

fn vault_folders(data_dir: &Path) -> [(&'static str, PathBuf); 2] {
    [
        ("Credential Vault", config::claustrum_data_dir(data_dir)),
        (
            "key of the Credential Vault",
            config::claustrum_key_dir(data_dir),
        ),
    ]
}

/// The data that an uninstall leaves in the data folder, with names for the person.
pub(super) fn kept_data(data_dir: &Path) -> Vec<(&'static str, PathBuf)> {
    let models = data_dir.join("models");
    let models = models.is_dir().then_some((DOWNLOADED_MODELS, models));
    std::iter::once((
        "all data, with your chats and memories",
        data_dir.to_owned(),
    ))
    .chain(vault_folders(data_dir))
    .filter(|(_, path)| fs::symlink_metadata(path).is_ok())
    .chain(models)
    .collect()
}

fn retained_data_line(name: &str, path: &Path, size_limit: Duration) -> String {
    let size = (name == DOWNLOADED_MODELS)
        .then(|| model_size_within(path.to_owned(), size_limit))
        .flatten();
    match size {
        Some(bytes) => format!(
            "{name}, {}: {}",
            super::presentation::rough_size(bytes),
            path.display()
        ),
        None => format!("{name}: {}", path.display()),
    }
}

fn model_size_within(path: PathBuf, limit: Duration) -> Option<u64> {
    let deadline = Instant::now() + limit;
    // A filesystem operation can block past the deadline. The report doesn't
    // wait for the worker in that case, and the walk stops once it can run again.
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = send.send(model_size(&path, deadline));
        })
        .ok()?;
    receive
        .recv_timeout(deadline.checked_duration_since(Instant::now())?)
        .ok()
        .flatten()
}

fn model_size(path: &Path, deadline: Instant) -> Option<u64> {
    let mut bytes = 0u64;
    let mut dirs = vec![fs::read_dir(path).ok()?];
    while let Some(dir) = dirs.last_mut() {
        if Instant::now() >= deadline {
            return None;
        }
        let Some(entry) = dir.next() else {
            dirs.pop();
            continue;
        };
        let entry = entry.ok()?;
        // DirEntry::metadata doesn't follow links, so files outside the model
        // folder don't count and links to ancestors can't make a loop.
        let metadata = entry.metadata().ok()?;
        if metadata.is_dir() {
            dirs.push(fs::read_dir(entry.path()).ok()?);
        } else if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    (Instant::now() < deadline).then_some(bytes)
}

/// Remove only paths named by the ownership inventory. Configuration and `kept`
/// data are deliberately retention-only categories, even when setup created them.
pub fn uninstall<R: CommandRunner>(
    platform: RuntimePlatform,
    runtime_paths: &RuntimePaths,
    daemon_pid: Option<u32>,
    runner: &mut R,
    inventory: &mut Inventory,
    config_path: &Path,
    kept: &[(&str, PathBuf)],
) -> Result<UninstallReport, String> {
    use super::{components::OWNED_BINARY_KINDS, menu_lifecycle};

    let mut menus = std::collections::BTreeSet::new();
    for kind in OWNED_BINARY_KINDS {
        for path in inventory.paths_for_kind(kind) {
            if !menu_lifecycle::is_menu_program(&path) {
                continue;
            }
            match fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    let expected = inventory
                        .entry_for_path(kind, &path)
                        .and_then(|row| row.get("sha256"))
                        .and_then(serde_json::Value::as_str);
                    if !metadata.is_file() || Some(digest_file(&path)?.as_str()) != expected {
                        return Err(format!(
                            "The CortexKit menu at {} changed after installation. Restore the original menu or move the changed menu aside, then run `ck setup --uninstall` again.",
                            path.display()
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    #[cfg(unix)]
                    if let Some(bundle) = menu_lifecycle::menu_bundle(&path).filter(|bundle| {
                        platform == RuntimePlatform::Macos && bundle.symlink_metadata().is_ok()
                    }) {
                        return Err(format!(
                            "The CortexKit menu app at {} is missing its executable. Restore the original app or move the damaged app aside, then run `ck setup --uninstall` again.",
                            bundle.display()
                        ));
                    }
                }
                Err(error) => return Err(format!("could not inspect {}: {error}", path.display())),
            }
            menus.insert(path);
        }
    }
    for menu in &menus {
        menu_lifecycle::forget(menu)?;
    }
    if !menus.is_empty() {
        menu_lifecycle::deregister_login(platform, runner)?;
    }
    let mut report = uninstall_user_data(platform, inventory, config_path, kept)?;
    if inventory.owns_path("runtime-registration", &runtime_paths.definition) {
        if let Some(transaction) = inventory.transaction() {
            let mut service = super::install_journal::registration::Service {
                platform,
                lifecycle: Default::default(),
                paths: runtime_paths,
                runner,
            };
            let path = &runtime_paths.definition;
            let registered = runtime::observe(platform, service.runner)?.registered;
            let before = service.record(
                path,
                registered,
                super::install_journal::files::digest(path)?,
            );
            let after = service.record(path, false, None);
            if before.registered {
                let journal = transaction.journal();
                let index = service.prepare(journal, before, after)?;
                service.replay(journal.step(index))?;
                journal.done(index)?;
            }
        } else {
            runtime::deregister(platform, runtime_paths, daemon_pid, runner)?;
        }
        inventory.remove_owned_path("runtime-registration", &runtime_paths.definition);
    }
    remove_owned_path(
        "runtime-definition",
        &runtime_paths.definition,
        inventory,
        &mut report,
    )?;

    let mut programs = Vec::new();
    for kind in ["managed-link", "managed-binary", "binary-placement"] {
        for path in inventory.paths_for_kind(kind) {
            let component = (kind != "managed-link")
                .then(|| inventory.entry_for_path(kind, &path))
                .flatten()
                .and_then(|row| row["component"].as_str())
                .and_then(|label| {
                    super::model::Component::ALL
                        .into_iter()
                        .find(|c| c.label() == label)
                });
            if let Some(component) = component {
                programs.push((component, kind, path.clone()));
            }
            #[cfg(unix)]
            if super::app_bundle::AppBundle::Desktop
                .containing_bundle(&path)
                .is_some()
            {
                super::desktop::remove_bundle(kind, &path, inventory, runner, &mut report)?;
                if let Some(component) = component.filter(|_| !inventory.owns_path(kind, &path)) {
                    super::release_notices::remove_for_program(inventory, component, &path)?;
                }
                continue;
            }
            #[cfg(unix)]
            if platform == RuntimePlatform::Macos {
                if let Some(bundle) = super::daemon_bundle::containing_bundle(&path)
                    .or_else(|| menu_lifecycle::menu_bundle(&path))
                {
                    if inventory.transaction_is_open() && path.is_file() {
                        if let Some(expected) = inventory
                            .entry_for_path(kind, &path)
                            .and_then(|row| row.get("sha256"))
                            .and_then(serde_json::Value::as_str)
                        {
                            if digest_file(&path)? != expected {
                                report.keep_changed_app(bundle, None);
                                continue;
                            }
                        }
                        super::install_journal::bundle::remove(
                            inventory.transaction().unwrap().journal(),
                            bundle,
                            runner,
                        )?;
                        if let Some(component) = component {
                            super::release_notices::remove_for_program(
                                inventory, component, &path,
                            )?;
                        }
                        inventory.remove_owned_path(kind, &path);
                        report.removed.push(bundle.to_owned());
                        continue;
                    }
                }
            }
            #[cfg(unix)]
            if remove_module_app(kind, &path, inventory, runner, &mut report)? {
                if let Some(component) = component.filter(|_| !inventory.owns_path(kind, &path)) {
                    super::release_notices::remove_for_program(inventory, component, &path)?;
                }
                continue;
            }
            remove_owned_path(kind, &path, inventory, &mut report)?;
            if let Some(component) = component.filter(|_| !inventory.owns_path(kind, &path)) {
                super::release_notices::remove_for_program(inventory, component, &path)?;
            }
        }
    }

    remove_desktop_launchers(inventory, &mut report)?;
    super::apply::app_offer::forget_all(inventory);
    #[cfg(target_os = "macos")]
    super::desktop::forget_decline(inventory);
    super::apply::joining::forget(inventory);
    if let Some(data_dir) = inventory.manifest().parent() {
        super::hub_join_later::remove_from(data_dir)?;
    }

    // A changed program keeps its inventory record. A removed bundle is reported
    // by its directory, which contains the program named in the record.
    for (component, kind, path) in programs {
        let part = report.parts.entry(component).or_default();
        if inventory.owns_path(kind, &path) {
            part.kept.insert(path);
        } else if report
            .removed
            .iter()
            .any(|removed| path.starts_with(removed))
        {
            part.removed = true;
        }
    }
    if report.removed.contains(&runtime_paths.definition) {
        report.parts.entry(Component::Core).or_default().removed = true;
    }

    Ok(report)
}

pub(super) fn remove_desktop(
    inventory: &mut Inventory,
    runner: &mut impl CommandRunner,
    report: &mut UninstallReport,
) -> Result<(), String> {
    let app = super::desktop::Place::installed(inventory)?.app;
    let app_was_owned = super::components::OWNED_BINARY_KINDS
        .iter()
        .any(|kind| inventory.owns_path(kind, &app));
    for path in std::iter::once(app.clone()).chain(super::desktop::helper_paths(&app)) {
        for kind in super::components::OWNED_BINARY_KINDS {
            #[cfg(target_os = "macos")]
            if path == app && inventory.owns_path(kind, &path) {
                super::desktop::remove_bundle(kind, &path, inventory, runner, report)?;
            }
            #[cfg(not(target_os = "macos"))]
            let _ = &runner;
            remove_owned_path(kind, &path, inventory, report)?;
        }
    }
    if app_was_owned
        && !super::components::OWNED_BINARY_KINDS
            .iter()
            .any(|kind| inventory.owns_path(kind, &app))
    {
        super::release_notices::remove(
            inventory,
            super::model::Component::AlfonsoDesktop,
            super::model::Component::AlfonsoDesktop.label(),
        )?;
        if let Some(root) = inventory.manifest().parent() {
            super::waiting_app::forget(root);
        }
    }
    remove_desktop_launchers(inventory, report)
}

fn remove_desktop_launchers(
    inventory: &mut Inventory,
    report: &mut UninstallReport,
) -> Result<(), String> {
    #[cfg(windows)]
    super::desktop::url_handler::unregister(inventory)?;
    for path in inventory.paths_for_kind(super::desktop::LAUNCHER_KIND) {
        remove_owned_path(super::desktop::LAUNCHER_KIND, &path, inventory, report)?;
        #[cfg(target_os = "linux")]
        if !inventory.owns_path(super::desktop::LAUNCHER_KIND, &path) {
            super::desktop::refresh_entry_database(&path);
        }
        #[cfg(not(target_os = "macos"))]
        if !inventory.owns_path(super::desktop::LAUNCHER_KIND, &path) {
            report.removed.extend(
                super::desktop::Place::installed(inventory)?.remove_menu_icon(&path, inventory)?,
            );
        }
    }
    Ok(())
}

pub(super) fn uninstall_user_data(
    platform: RuntimePlatform,
    inventory: &mut Inventory,
    config_path: &Path,
    kept: &[(&str, PathBuf)],
) -> Result<UninstallReport, String> {
    let mut report = UninstallReport::default();
    report
        .retained
        .push(format!("configuration: {}", config_path.display()));
    for (name, path) in kept {
        report
            .retained
            .push(retained_data_line(name, path, MODEL_SIZE_LIMIT));
    }
    for path in callosum::owned_profiles(inventory) {
        remove_owned_path(
            callosum::LEGACY_PROFILE_RECEIPT,
            &path,
            inventory,
            &mut report,
        )?;
    }
    uninstall_extension(inventory, &mut report)?;
    report
        .retained
        .extend(uninstall_registration_notes(platform));
    Ok(report)
}

fn extension_paths(inventory: &Inventory) -> extension::Paths {
    let data_dir = inventory
        .manifest()
        .parent()
        .expect("inventory has a parent");
    extension::Paths::new(data_dir)
}

/// Report paths left by an uninstall that found no managed destinations.
pub(super) fn unmanaged_uninstall_notes(
    platform: RuntimePlatform,
    inventory: &Inventory,
) -> Vec<String> {
    let paths = extension_paths(inventory);
    [&paths.live, &paths.new, &paths.old]
        .into_iter()
        .filter_map(|path| extension_retention_note(path))
        .chain(uninstall_registration_notes(platform))
        .collect()
}

fn uninstall_extension(
    inventory: &mut Inventory,
    report: &mut UninstallReport,
) -> Result<(), String> {
    let paths = extension_paths(inventory);
    if inventory
        .entry_for_path(extension::KIND, &paths.live)
        .is_some_and(|row| row.get("pending_zip_sha256").is_some())
    {
        if let Err(reason) = extension::recover(&paths, inventory) {
            report
                .retained
                .push(format!("Chrome extension swap not recovered: {reason}"));
            report.retained.extend(
                [&paths.live, &paths.new, &paths.old]
                    .into_iter()
                    .filter_map(|path| extension_retention_note(path)),
            );
            return Ok(());
        }
    }

    report.retained.extend(
        [&paths.new, &paths.old]
            .into_iter()
            .filter_map(|path| extension_retention_note(path)),
    );
    let row = inventory.entry_for_path(extension::KIND, &paths.live);
    match extension::tree_digest(&paths.live) {
        Ok(None) => {}
        Ok(Some(digest))
            if row.and_then(|row| row.get("tree_digest").and_then(serde_json::Value::as_str))
                == Some(digest.as_str()) =>
        {
            fs::remove_dir_all(&paths.live).map_err(|error| {
                format!(
                    "could not remove Chrome extension {}: {error}",
                    paths.live.display()
                )
            })?;
            install_journal::sync_parent(&paths.live)?;
            report.removed.push(paths.live.clone());
        }
        Ok(Some(_)) => {
            report
                .retained
                .extend(extension_retention_note(&paths.live));
            return Ok(());
        }
        Err(reason) => {
            report.retained.push(format!(
                "Chrome extension left in place: {} ({reason})",
                paths.live.display()
            ));
            return Ok(());
        }
    }
    if row.is_some() {
        inventory.drop_retained(extension::KIND, &paths.live)?;
    }
    Ok(())
}

fn extension_retention_note(path: &Path) -> Option<String> {
    (!fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound))
        .then(|| format!("Chrome extension path left in place: {}", path.display()))
}

/// Remove a module's program that lies in an app: the link and the app. `false`
/// if the program at `path` isn't in one.
#[cfg(unix)]
pub(super) fn remove_module_app(
    kind: &str,
    path: &Path,
    inventory: &mut Inventory,
    runner: &mut impl CommandRunner,
    report: &mut UninstallReport,
) -> Result<bool, String> {
    let Some(installed) = super::app_bundle::linked_app(path) else {
        return Ok(false);
    };
    if !inventory.owns_path(kind, path) {
        return Ok(true);
    }
    let row = inventory
        .entry_for_path(kind, path)
        .cloned()
        .unwrap_or_default();
    let actual = install_journal::files::program_digest(path)?;
    let changed = super::app_bundle::damage(path, &row)?
        == Some(super::app_bundle::AppDamage::Changed)
        || actual
            .as_deref()
            .zip(row["sha256"].as_str())
            .is_some_and(|(actual, recorded)| actual != recorded);
    if changed {
        report.keep_changed_app(&installed.bundle, None);
        return Ok(true);
    }
    let transaction = inventory
        .transaction()
        .ok_or("removing a module's app requires an install transaction")?;
    install_journal::program::remove(transaction.journal(), path, runner)?;
    inventory.remove_owned_path(kind, path);
    report.removed.extend([path.to_owned(), installed.bundle]);
    Ok(true)
}

fn remove_owned_path(
    kind: &str,
    path: &Path,
    inventory: &mut Inventory,
    report: &mut UninstallReport,
) -> Result<(), String> {
    if !inventory.owns_path(kind, path) {
        return Ok(());
    }
    if let Some(targets) = inventory
        .entry_for_path(kind, path)
        .and_then(super::ckni::recorded_symlink_targets)
    {
        return remove_owned_symlink(kind, path, &targets, inventory, report);
    }
    if path.exists() {
        let entry = inventory.entry_for_path(kind, path);
        if let Some(expected) = entry
            .and_then(|entry| entry.get("sha256"))
            .and_then(|digest| digest.as_str())
        {
            let actual = digest_file(path)?;
            if actual != expected {
                if entry.and_then(|row| row["component"].as_str())
                    == Some(Component::AlfonsoDesktop.label())
                {
                    report.keep_changed_app(path, Component::AlfonsoDesktop.display_name());
                } else {
                    report.retained.push(format!(
                        "modified managed destination retained: {}",
                        path.display()
                    ));
                }
                return Ok(());
            }
        }
        if path.is_dir() {
            return Err(format!(
                "refusal: inventory-owned {} is a directory and will not be removed: {}",
                kind,
                path.display()
            ));
        }
        if let Some(transaction) = inventory.transaction() {
            transaction.remove(path)?;
            report.removed.push(path.to_owned());
            inventory.remove_owned_path(kind, path);
            return Ok(());
        }
        fs::remove_file(path).map_err(|error| {
            format!(
                "could not remove inventory-owned {}: {error}",
                path.display()
            )
        })?;
        report.removed.push(path.to_path_buf());
    }
    inventory.remove_owned_path(kind, path);
    Ok(())
}

/// Removes a symlink setup recorded, judging the link itself rather than
/// the file it points at: a row for a symlink carries no digest, so the
/// link's own target is the only evidence it is still setup's. A link that
/// still points where setup pointed it is removed even when that target is
/// already gone. Anything else at the path (a regular file, or a link
/// pointing elsewhere) was put there by someone else and is kept, reported
/// the way a modified copy is.
fn remove_owned_symlink(
    kind: &str,
    path: &Path,
    targets: &[PathBuf],
    inventory: &mut Inventory,
    report: &mut UninstallReport,
) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "could not inspect inventory-owned {}: {error}",
                path.display()
            ))
        }
        Ok(metadata) => {
            let ours = if !metadata.file_type().is_symlink() {
                false
            } else {
                fs::read_link(path).is_ok_and(|target| targets.contains(&target))
            };
            if !ours {
                report.retained.push(format!(
                    "modified managed destination retained: {}",
                    path.display()
                ));
                return Ok(());
            }
            #[cfg(unix)]
            if let Some(transaction) = inventory.transaction() {
                super::install_journal::symlink::place(transaction.journal(), path, None)?;
                report.removed.push(path.to_owned());
                inventory.remove_owned_path(kind, path);
                return Ok(());
            }
            fs::remove_file(path).map_err(|error| {
                format!(
                    "could not remove inventory-owned {}: {error}",
                    path.display()
                )
            })?;
            report.removed.push(path.to_path_buf());
        }
    }
    inventory.remove_owned_path(kind, path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Map;

    use super::*;
    use cortexkit_test_support::ScratchDir;

    #[derive(Default)]
    struct SuccessfulRunner;
    impl CommandRunner for SuccessfulRunner {
        fn run(
            &mut self,
            _program: &str,
            _args: &[String],
        ) -> Result<super::super::runtime::CommandResult, String> {
            Ok(super::super::runtime::CommandResult {
                success: true,
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn fixture_dir(name: &str) -> ScratchDir {
        ScratchDir::new(name)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn catalog_link_uninstall_removes_only_the_owned_desktop_entry() {
        use sha2::{Digest, Sha256};

        let root = fixture_dir("uninstall-catalog-link");
        let own = root.join("alfonso.desktop");
        let replaced = root.join("replaced.desktop");
        let unrelated = root.join("other.desktop");
        let contents =
            b"[Desktop Entry]\nExec=alfonso-launcher %u\nMimeType=x-scheme-handler/alfonso;\n";
        let foreign =
            b"[Desktop Entry]\nExec=other-opener %u\nMimeType=x-scheme-handler/alfonso;\n";
        fs::write(&own, contents).unwrap();
        fs::write(&replaced, foreign).unwrap();
        fs::write(&unrelated, foreign).unwrap();
        let mut inventory = Inventory::empty(root.join("inventory.json"), "test");
        for path in [&own, &replaced] {
            inventory.record(
                super::super::desktop::LAUNCHER_KIND,
                path,
                Map::from_iter([(
                    "sha256".into(),
                    serde_json::Value::String(format!("{:x}", Sha256::digest(contents))),
                )]),
            );
        }
        let mut report = UninstallReport::default();
        remove_desktop_launchers(&mut inventory, &mut report).unwrap();
        assert!(report.removed.contains(&own));
        assert!(!own.exists());
        assert_eq!(fs::read(&replaced).unwrap(), foreign);
        assert_eq!(fs::read(&unrelated).unwrap(), foreign);
    }

    fn seed_extension(path: &Path, contents: &str) -> String {
        fs::create_dir(path).unwrap();
        fs::write(path.join("manifest.json"), contents).unwrap();
        extension::tree_digest(path).unwrap().unwrap()
    }

    fn mac_inventory(manifest: &Path) -> Inventory {
        Inventory::load_locked(
            manifest,
            "darwin-arm64",
            "test uninstall",
            std::time::Duration::ZERO,
        )
        .unwrap()
    }

    #[test]
    fn uninstall_recovers_both_swap_rename_cuts_and_keeps_user_data() {
        for published in [false, true] {
            let root = fixture_dir(if published {
                "uninstall-published"
            } else {
                "uninstall-rename-gap"
            });
            let manifest = root.join("installer-manifest.json");
            let paths = extension::Paths::new(&root);
            // Both interruption points occur after renaming live to .old.
            // Before the second rename, only .new has the pending digest;
            // after it, live does.
            let old = seed_extension(&paths.old, "old tree");
            let pending = seed_extension(
                if published { &paths.live } else { &paths.new },
                "pending tree",
            );
            let mut seed = mac_inventory(&manifest);
            seed.persist_retained(
                extension::KIND,
                &paths.live,
                Map::from_iter([
                    ("zip_sha256".into(), "11".repeat(32).into()),
                    ("tree_digest".into(), old.into()),
                    ("pending_zip_sha256".into(), "22".repeat(32).into()),
                    ("pending_tree_digest".into(), pending.into()),
                ]),
            )
            .unwrap();

            let broca = root.join("broca.jsonc");
            let fusiform = root.join("fusiform.jsonc");
            let simulated_vault = root.join("vault");
            let preserved = [
                (&broca, "broca settings"),
                (&fusiform, "fusiform settings"),
                (&simulated_vault, "vault records and grants"),
            ];
            for (path, bytes) in preserved {
                fs::write(path, bytes).unwrap();
            }
            seed.persist_retained(
                "broca-key-intent",
                &broca,
                Map::from_iter([("deployment_key_id".into(), "42".into())]),
            )
            .unwrap();
            seed.record("settings-receipt", &fusiform, Map::new());
            seed.save().unwrap();
            drop(seed);

            let mut inventory = mac_inventory(&manifest);
            let runtime_paths = RuntimePaths {
                definition: root.join("unit"),
                daemon: root.join("ck-subc"),
                config_store_root: root.join("config-store"),
            };
            let report = uninstall(
                RuntimePlatform::Macos,
                &runtime_paths,
                None,
                &mut SuccessfulRunner,
                &mut inventory,
                &root.join("subc.jsonc"),
                &[],
            )
            .unwrap();
            assert_eq!(report.removed.as_slice(), std::slice::from_ref(&paths.live));
            assert!(report
                .retained
                .iter()
                .any(|line| line == CHROME_MANIFEST_NOTE));
            assert!(!paths.live.exists());
            assert!(!paths.new.exists());
            assert!(!paths.old.exists());
            for (path, bytes) in preserved {
                assert_eq!(fs::read_to_string(path).unwrap(), bytes);
            }
            let disk = Inventory::load_snapshot(&manifest, "darwin-arm64").unwrap();
            assert!(!disk.owns_path(extension::KIND, &paths.live));
            assert!(disk.owns_path("broca-key-intent", &broca));
            assert!(disk.owns_path("settings-receipt", &fusiform));
        }
    }

    #[test]
    fn removal_names_the_chrome_entries_that_exist_on_linux_and_windows() {
        for (platform, places, key) in [
            (
                RuntimePlatform::Linux,
                &[
                    "google-chrome/NativeMessagingHosts",
                    "chromium/NativeMessagingHosts",
                ][..],
                false,
            ),
            (
                RuntimePlatform::Windows,
                &["CortexKit/cerebellum"][..],
                true,
            ),
        ] {
            let root = fixture_dir("uninstall-chrome-entries");
            assert!(registrations_in(platform, &root).is_empty());
            for place in places {
                fs::create_dir_all(root.join(place)).unwrap();
                fs::write(root.join(place).join(CHROME_MANIFEST_FILE), "{}").unwrap();
            }
            let notes = registrations_in(platform, &root);
            assert_eq!(notes.len(), places.len());
            for note in notes {
                assert!(note.starts_with("Chrome native-messaging manifest left in place: "));
                assert!(note.contains(CHROME_MANIFEST_FILE), "{note}");
                assert_eq!(note.contains(CHROME_REGISTRY_KEY), key, "{note}");
            }
        }
    }

    #[test]
    fn uninstall_removes_the_native_host_and_the_extension_on_linux_and_windows() {
        for platform in [RuntimePlatform::Linux, RuntimePlatform::Windows] {
            let root = fixture_dir("uninstall-chrome-parts");
            let mut inventory = mac_inventory(&root.join("installer-manifest.json"));
            let host = root.join("ck-cerebellum-native-host");
            fs::write(&host, "host").unwrap();
            inventory.record(
                "managed-binary",
                &host,
                Map::from_iter([("sha256".into(), digest_file(&host).unwrap().into())]),
            );
            let live = extension::Paths::new(&root).live;
            let tree = seed_extension(&live, "extension");
            inventory
                .persist_retained(
                    extension::KIND,
                    &live,
                    Map::from_iter([
                        ("zip_sha256".into(), "11".repeat(32).into()),
                        ("tree_digest".into(), tree.into()),
                    ]),
                )
                .unwrap();
            uninstall(
                platform,
                &RuntimePaths {
                    definition: root.join("unit"),
                    daemon: root.join("ck-subc"),
                    config_store_root: root.join("config-store"),
                },
                None,
                &mut SuccessfulRunner,
                &mut inventory,
                &root.join("subc.jsonc"),
                &[],
            )
            .unwrap();
            assert!(!host.exists());
            assert!(!live.exists());
        }
    }

    #[test]
    fn uninstall_keeps_unverifiable_extension_paths_but_drops_an_absent_live_row() {
        let root = fixture_dir("uninstall-unverifiable-extension");
        let mut inventory = mac_inventory(&root.join("manifest.json"));
        let paths = extension::Paths::new(&root);
        let digest = seed_extension(&paths.live, "original");
        assert!(
            unmanaged_uninstall_notes(RuntimePlatform::Macos, &inventory)
                .iter()
                .any(|line| line.contains(paths.live.to_str().unwrap()))
        );
        let report = uninstall_user_data(
            RuntimePlatform::Macos,
            &mut inventory,
            &root.join("config"),
            &[],
        )
        .unwrap();
        assert!(
            report.removed.is_empty(),
            "an unowned tree must not be removed"
        );
        let kept = |p: &Path, report: &UninstallReport| {
            report.retained.contains(&format!(
                "Chrome extension path left in place: {}",
                p.display()
            ))
        };
        assert!(kept(&paths.live, &report));

        inventory
            .persist_retained(
                extension::KIND,
                &paths.live,
                Map::from_iter([
                    ("zip_sha256".into(), "11".repeat(32).into()),
                    ("tree_digest".into(), digest.into()),
                ]),
            )
            .unwrap();
        fs::create_dir(paths.live.join("empty-new-directory")).unwrap();
        seed_extension(&paths.new, "user's staging sibling");
        seed_extension(&paths.old, "user's backup sibling");
        let report = uninstall_user_data(
            RuntimePlatform::Macos,
            &mut inventory,
            &root.join("config"),
            &[],
        )
        .unwrap();
        assert!(report.removed.is_empty());
        for path in [&paths.live, &paths.new, &paths.old] {
            assert!(
                path.is_dir() && kept(path, &report),
                "{} should be kept",
                path.display()
            );
        }
        assert!(inventory.owns_path(extension::KIND, &paths.live));

        fs::remove_dir_all(&paths.live).unwrap();
        let report = uninstall_user_data(
            RuntimePlatform::Macos,
            &mut inventory,
            &root.join("config"),
            &[],
        )
        .unwrap();
        assert!(report.removed.is_empty());
        assert!(!inventory.owns_path(extension::KIND, &paths.live));
        assert!(paths.new.exists() && paths.old.exists());
    }

    #[test]
    fn uninstall_removes_only_inventory_paths_and_retains_configuration_and_stores() {
        let root = fixture_dir("owned-only");
        let managed = root.join("ck-subc");
        let unrelated = root.join("notes.txt");
        let config = root.join("subc.jsonc");
        let store = root.join("store.sqlite");
        fs::write(&managed, "managed").expect("managed binary");
        fs::write(&unrelated, "user data").expect("user data");
        fs::write(&config, "user config").expect("config");
        fs::write(&store, "user store").expect("store");
        let runtime_paths = RuntimePaths {
            definition: root.join("unit"),
            daemon: managed.clone(),
            config_store_root: root.join("config-store"),
        };
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut fields = Map::new();
        fields.insert(
            "sha256".to_string(),
            serde_json::Value::String(digest_file(&managed).expect("digest")),
        );
        inventory.record("managed-binary", &managed, fields);

        let report = uninstall(
            RuntimePlatform::Linux,
            &runtime_paths,
            None,
            &mut SuccessfulRunner,
            &mut inventory,
            &config,
            &[("store", store.clone())],
        )
        .expect("uninstall");
        assert!(!managed.exists());
        assert!(unrelated.exists());
        assert!(config.exists());
        assert!(store.exists());
        assert!(report
            .retained
            .iter()
            .any(|line| line.contains("configuration")));
        assert!(report.retained.iter().any(|line| line.contains("store")));
    }

    /// An uninstall named a folder in which nothing of the vault is.
    #[test]
    fn uninstall_names_the_folders_in_which_the_vault_and_its_key_stay() {
        let data = fixture_dir("uninstall-kept-data");
        let vault = data.join("claustrum");
        let key = data.join("claustrum-key");
        let kept = || {
            let mut inventory = mac_inventory(&data.join("installer-manifest.json"));
            let config = data.join("subc.jsonc");
            let kept = kept_data(&data);
            let report =
                uninstall_user_data(RuntimePlatform::Linux, &mut inventory, &config, &kept);
            report.unwrap().retained[1..].to_vec()
        };
        let all = format!("all data, with your chats and memories: {}", data.display());
        assert!(kept().starts_with(std::slice::from_ref(&all)));
        assert!(!kept().iter().any(|line| line.contains("claustrum")));
        fs::create_dir(&vault).unwrap();
        fs::create_dir(&key).unwrap();
        let lines = [
            all,
            format!("Credential Vault: {}", vault.display()),
            format!("key of the Credential Vault: {}", key.display()),
        ];
        assert!(kept().starts_with(&lines), "{:?}", kept());
        assert!(!kept().iter().any(|line| line.contains("stores")));
    }

    #[test]
    fn uninstall_summary_lists_only_existing_folders_and_warns_about_their_data() {
        use super::super::components::display_home_path;

        let root = fixture_dir("uninstall-folder-summary");
        let data = root.join("Data");
        let settings = root.join("Settings");
        let state = root.join("State");
        assert!(kept_folder_lines(&data, Some(&settings), Some(&state)).is_empty());

        fs::create_dir(&data).unwrap();
        fs::write(&settings, "not a folder").unwrap();
        assert_eq!(
            kept_folder_lines(&data, Some(&settings), Some(&data)),
            [
                "Your chats and settings stay on this computer.".to_owned(),
                format!("  {}", display_home_path(&data)),
                "To delete them too, delete this folder. Your chats go with it.".into(),
            ]
        );

        fs::remove_file(&settings).unwrap();
        for path in [&settings, &state, &data.join("claustrum-key")] {
            fs::create_dir(path).unwrap();
        }
        assert_eq!(kept_folder_lines(&data, Some(&settings), Some(&state)), [
            "Your chats, settings and vault stay on this computer.".to_owned(),
            format!("  {}", display_home_path(&data)),
            format!("  {}", display_home_path(&settings)),
            format!("  {}", display_home_path(&state)),
            "To delete them too, delete these folders. Your chats and every saved key go with them.".into(),
        ]);
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_boots_out_the_macos_menus_job_even_after_the_login_file_is_gone() {
        use std::os::unix::fs::PermissionsExt;

        struct Launchctl<'a> {
            login_file: &'a Path,
            menu: &'a Path,
            calls: Vec<Vec<String>>,
            already_gone: bool,
        }

        impl CommandRunner for Launchctl<'_> {
            fn run(
                &mut self,
                program: &str,
                args: &[String],
            ) -> Result<runtime::CommandResult, String> {
                assert_eq!(program, "launchctl");
                assert!(!self.login_file.exists(), "--forget removes the file first");
                assert!(
                    self.menu.exists(),
                    "unload the job before removing its program"
                );
                self.calls.push(args.to_vec());
                let (success, stderr) = match (self.already_gone, args[0].as_str()) {
                    (true, "bootout") => (false, "Boot-out failed: 5: Input/output error"),
                    (true, "print") => (false, "Could not find service"),
                    _ => (true, ""),
                };
                Ok(runtime::CommandResult {
                    success,
                    exit_code: Some(if success { 0 } else { 1 }),
                    stdout: String::new(),
                    stderr: stderr.into(),
                })
            }
        }

        for (platform, already_gone) in [
            (RuntimePlatform::Macos, false),
            (RuntimePlatform::Macos, true),
            (RuntimePlatform::Linux, false),
        ] {
            let root = fixture_dir("uninstall-menu-job");
            let menu = root.join("ck-menu");
            let entry = root.join("io.cortexkit.menu.plist");
            fs::write(&entry, "login entry").unwrap();
            fs::write(&menu, "#!/bin/sh\ntest \"$1\" = --forget && /bin/rm \"${0%/*}/io.cortexkit.menu.plist\"\n").unwrap();
            fs::set_permissions(&menu, fs::Permissions::from_mode(0o700)).unwrap();
            let mut inventory = mac_inventory(&root.join("installer-manifest.json"));
            let fields = Map::from_iter([("sha256".into(), digest_file(&menu).unwrap().into())]);
            inventory.record("managed-binary", &menu, fields);
            let paths = RuntimePaths {
                definition: root.join("service"),
                daemon: root.join("ck-subc"),
                config_store_root: root.join("config-store"),
            };
            let mut runner = Launchctl {
                login_file: &entry,
                menu: &menu,
                calls: Vec::new(),
                already_gone,
            };
            uninstall(
                platform,
                &paths,
                None,
                &mut runner,
                &mut inventory,
                &root.join("subc.jsonc"),
                &[],
            )
            .unwrap();
            let job = format!("gui/{}/io.cortexkit.menu", runtime::current_uid());
            let expected = match (platform, already_gone) {
                (RuntimePlatform::Macos, true) => vec![vec!["bootout", &job], vec!["print", &job]],
                (RuntimePlatform::Macos, false) => vec![vec!["bootout", &job]],
                _ => Vec::new(),
            };
            assert_eq!(runner.calls, expected);
            assert!(!entry.exists() && !menu.exists());
        }
    }

    #[test]
    fn uninstall_names_downloaded_models_and_only_reports_the_size_in_time() {
        let data = fixture_dir("uninstall-kept-models");
        let models = data.join("models");
        assert!(!kept_data(&data).iter().any(|(_, path)| *path == models));
        fs::create_dir_all(models.join("weights")).unwrap();
        for path in [models.join("model"), models.join("weights").join("part")] {
            fs::File::create(path)
                .unwrap()
                .set_len(1_200_000_000)
                .unwrap();
        }
        let mut inventory = mac_inventory(&data.join("installer-manifest.json"));
        let report = uninstall_user_data(
            RuntimePlatform::Linux,
            &mut inventory,
            &data.join("subc.jsonc"),
            &kept_data(&data),
        )
        .unwrap();
        assert!(report
            .retained
            .contains(&format!("downloaded models, 2.4 GB: {}", models.display())));
        assert_eq!(
            retained_data_line("downloaded models", &models, Duration::ZERO),
            format!("downloaded models: {}", models.display())
        );
    }

    #[test]
    fn uninstall_retains_modified_bytes_even_when_archive_digest_matches() {
        let root = fixture_dir("archive-digest-is-not-ownership");
        let managed = root.join("ck-subc");
        fs::write(&managed, "placed-bytes").expect("managed binary");
        let runtime_paths = RuntimePaths {
            definition: root.join("unit"),
            daemon: managed.clone(),
            config_store_root: root.join("config-store"),
        };
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let on_disk = digest_file(&managed).expect("on-disk digest");
        let mut fields = Map::new();
        fields.insert(
            "sha256".to_string(),
            serde_json::Value::String("ff".repeat(32)),
        );
        fields.insert(
            "archive_sha256".to_string(),
            serde_json::Value::String(on_disk),
        );
        inventory.record("managed-binary", &managed, fields);

        let report = uninstall(
            RuntimePlatform::Linux,
            &runtime_paths,
            None,
            &mut SuccessfulRunner,
            &mut inventory,
            &root.join("subc.jsonc"),
            &[],
        )
        .expect("uninstall");

        assert!(
            managed.exists(),
            "ownership uses the extracted-binary digest; a matching archive digest must not delete changed bytes"
        );
        assert!(report
            .retained
            .iter()
            .any(|line| line.contains("modified managed destination retained")));
    }

    #[test]
    fn uninstall_row_reports_the_kept_program_of_a_partly_removed_module() {
        let root = fixture_dir("uninstall-partly-removed");
        let kept = root.join("ck-basal");
        let removed = root.join("ck-basal-worker");
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").unwrap();
        for path in [&kept, &removed] {
            fs::write(path, "original bytes").unwrap();
            let fields = serde_json::json!({
                "sha256": digest_file(path).unwrap(),
                "component": Component::Basal.label(),
            });
            inventory.record("managed-binary", path, fields.as_object().unwrap().clone());
        }
        fs::write(&kept, "modified bytes").unwrap();
        let paths = RuntimePaths {
            definition: root.join("unit"),
            daemon: root.join("ck-subc"),
            config_store_root: root.join("config-store"),
        };
        let report = uninstall(
            RuntimePlatform::Linux,
            &paths,
            None,
            &mut SuccessfulRunner,
            &mut inventory,
            &root.join("subc.jsonc"),
            &[],
        )
        .unwrap();
        assert!(kept.exists());
        assert!(!removed.exists());
        assert_eq!(
            report.part_result(Component::Basal),
            format!("partly removed; kept: {}", kept.display())
        );
    }

    /// A `ck` and a `ckni` symlink row as setup records them, with whatever
    /// `place` puts at the `ckni` path.
    #[cfg(unix)]
    fn uninstall_ckni(
        name: &str,
        place: impl FnOnce(&Path, &Path),
    ) -> (ScratchDir, PathBuf, UninstallReport, Inventory) {
        use super::super::ckni::CKNI_KIND;
        let root = fixture_dir(name);
        let ck = root.join("ck");
        let ckni = root.join("ckni");
        place(&ck, &ckni);
        let mut inventory =
            Inventory::load(root.join("installer-manifest.json"), "linux-x64").expect("inventory");
        let mut fields = Map::new();
        fields.insert(
            "mechanism".into(),
            serde_json::Value::String("symlink".into()),
        );
        fields.insert(
            "links_to".into(),
            serde_json::Value::String(ck.to_string_lossy().into_owned()),
        );
        inventory.record(CKNI_KIND, &ckni, fields);
        let runtime_paths = RuntimePaths {
            definition: root.join("unit"),
            daemon: root.join("ck-subc"),
            config_store_root: root.join("config-store"),
        };
        let report = uninstall(
            RuntimePlatform::Linux,
            &runtime_paths,
            None,
            &mut SuccessfulRunner,
            &mut inventory,
            &root.join("subc.jsonc"),
            &[],
        )
        .expect("uninstall");
        (root, ckni, report, inventory)
    }

    #[cfg(unix)]
    fn retained(report: &UninstallReport, path: &Path) -> bool {
        report.retained.contains(&format!(
            "modified managed destination retained: {}",
            path.display()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_keeps_a_regular_file_that_replaced_the_ckni_link() {
        let (_root, ckni, report, inventory) =
            uninstall_ckni("ckni-replaced-by-file", |ck, ckni| {
                fs::write(ck, "ck").unwrap();
                fs::write(ckni, "someone's own ckni").unwrap();
            });
        assert_eq!(fs::read_to_string(&ckni).unwrap(), "someone's own ckni");
        assert!(retained(&report, &ckni), "{report:?}");
        assert!(!report.removed.contains(&ckni));
        assert!(inventory.owns_path(super::super::ckni::CKNI_KIND, &ckni));
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_keeps_a_ckni_link_that_points_somewhere_else() {
        let (root, ckni, report, _) = uninstall_ckni("ckni-points-elsewhere", |ck, ckni| {
            fs::write(ck, "ck").unwrap();
            let elsewhere = ck.with_file_name("elsewhere");
            fs::write(&elsewhere, "another program").unwrap();
            std::os::unix::fs::symlink(&elsewhere, ckni).unwrap();
        });
        assert_eq!(fs::read_link(&ckni).unwrap(), root.join("elsewhere"));
        assert!(retained(&report, &ckni), "{report:?}");
        assert!(!report.removed.contains(&ckni));
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_removes_a_dangling_ckni_link_that_still_points_at_ck() {
        // ck is already gone, so the link dangles; it is still setup's link.
        let (_root, ckni, report, inventory) = uninstall_ckni("ckni-dangling", |_ck, ckni| {
            std::os::unix::fs::symlink("ck", ckni).unwrap();
        });
        assert!(
            fs::symlink_metadata(&ckni).is_err(),
            "the dangling link remains"
        );
        assert_eq!(report.removed, std::slice::from_ref(&ckni));
        assert!(!retained(&report, &ckni));
        assert!(!inventory.owns_path(super::super::ckni::CKNI_KIND, &ckni));
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_removes_a_ckni_link_to_ck_and_leaves_ck_for_its_own_row() {
        let (root, ckni, report, _) = uninstall_ckni("ckni-live", |ck, ckni| {
            fs::write(ck, "ck").unwrap();
            std::os::unix::fs::symlink(ck, ckni).unwrap();
        });
        assert!(fs::symlink_metadata(&ckni).is_err());
        assert_eq!(report.removed, std::slice::from_ref(&ckni));
        // Nothing owns ck in this fixture, so it stays.
        assert!(root.join("ck").exists());
    }
}
