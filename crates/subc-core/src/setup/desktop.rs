//! Journaled placement of the Alfonso app, the programs beside it and its menu entry.
//!
//! macOS keeps one signed bundle, normally in `/Applications`. Windows keeps
//! three programs in `%LOCALAPPDATA%\Programs\Alfonso` and a Start menu entry.
//! Linux keeps the app and its helpers in the data folder and a desktop entry.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(not(target_os = "macos"))]
use serde_json::{Map, Value};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};

#[cfg(not(target_os = "macos"))]
use super::file_modes;
use super::{
    components::{
        self, ArtifactSource, FetchedCandidate, PlacementDigests, ReleaseArtifactSource,
        OWNED_BINARY_KINDS,
    },
    install_journal::files,
    inventory::Inventory,
    model::{AlphaTarget, Component},
    release_index::SignedIndex,
    waiting_app::{self, StillWaiting},
};

#[cfg(unix)]
mod bundle;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::forget_decline;
#[cfg(target_os = "linux")]
mod icon;
#[cfg(test)]
mod program_tests;
#[cfg(any(windows, test))]
mod shortcut;
#[cfg(all(test, target_os = "linux"))]
mod tests;
#[cfg(windows)]
pub(super) mod url_handler;
#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(unix)]
pub(super) use bundle::{remove_bundle, verify_bundle};

pub(super) const LAUNCHER_KIND: &str = "desktop-launcher";
const APP_ID: &str = Component::AlfonsoDesktop.label();

struct Helper {
    name: &'static str,
    /// Not used on macOS, where the bundle's signature covers the helpers.
    #[cfg_attr(target_os = "macos", expect(dead_code))]
    missing_error: Option<&'static str>,
}

const LINUX_HELPERS: &[Helper] = &[
    Helper {
        name: "alfonso-desktop-page-view",
        missing_error: Some("the Alfonso Desktop page view helper is missing"),
    },
    Helper {
        name: "alfonso-desktop-pdf",
        missing_error: None,
    },
    // Connects the app to the desktop. Without it no file or folder dialog
    // opens, so an app that lacks it counts as incomplete and is placed again.
    Helper {
        name: "alfonso-desktop-bus",
        missing_error: Some("the Alfonso app's helper for file and folder dialogs is missing"),
    },
    // The menu entry runs it. Unlike `ck app open`, it brings an open app to the
    // front, and it opens the app when the service doesn't run. Older apps don't
    // have it.
    Helper {
        name: LINUX_LAUNCHER,
        missing_error: None,
    },
];
const LINUX_LAUNCHER: &str = "alfonso-launcher";
const WINDOWS_LAUNCHER: &str = "alfonso-launcher.exe";
const WINDOWS_HELPERS: &[Helper] = &[
    Helper {
        name: WINDOWS_LAUNCHER,
        missing_error: Some("the Alfonso Desktop launcher is missing"),
    },
    Helper {
        name: "alfonso-desktop-pdf.exe",
        missing_error: Some("the Alfonso Desktop PDF helper is missing"),
    },
];

pub(super) const LAUNCHER: Option<&str> = if cfg!(windows) {
    Some(WINDOWS_LAUNCHER)
} else if cfg!(target_os = "linux") {
    Some(LINUX_LAUNCHER)
} else {
    None
};

/// The programs beside the main one where they aren't inside a bundle.
const HELPERS: &[Helper] = if cfg!(windows) {
    WINDOWS_HELPERS
} else {
    LINUX_HELPERS
};

/// The main program's file name at the root of the Linux and Windows archives.
pub(super) const PROGRAM: &str = if cfg!(windows) { "Alfonso.exe" } else { APP_ID };

#[cfg(not(target_os = "macos"))]
const ARCHIVE_ICON: &str = if cfg!(windows) {
    "Alfonso.ico"
} else {
    "alfonso.png"
};
#[cfg(windows)]
const SHORTCUT_ICON: &str = r"%LOCALAPPDATA%\Alfonso\app-icon.ico";
/// The name by which the app's windows go on one button of the taskbar. The app
/// gives itself the same one. Without it in the shortcut, a pinned Alfonso and an
/// open one are two buttons.
#[cfg(windows)]
const TASKBAR_ID: &str = "dev.cortexkit.alfonso";

/// The forms in which setup has written the entry in the menu.
#[cfg(not(target_os = "macos"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryForm {
    /// Named "Alfonso Desktop".
    #[cfg(target_os = "linux")]
    FirstName,
    /// It runs `ck app open`, as it does now for an app without a launcher.
    #[cfg(target_os = "linux")]
    ThroughCk,
    /// It runs the app's own launcher.
    #[cfg(target_os = "linux")]
    ThroughLauncher,
    #[cfg(target_os = "linux")]
    LinkThroughCk,
    #[cfg(target_os = "linux")]
    LinkThroughLauncher,
    /// Without [`TASKBAR_ID`].
    #[cfg(windows)]
    WithoutTaskbarId,
    #[cfg(windows)]
    Current,
}

#[cfg(not(target_os = "macos"))]
impl EntryForm {
    #[cfg(target_os = "linux")]
    const ALL: [Self; 5] = [
        Self::FirstName,
        Self::ThroughCk,
        Self::ThroughLauncher,
        Self::LinkThroughCk,
        Self::LinkThroughLauncher,
    ];
    #[cfg(windows)]
    const ALL: [Self; 2] = [Self::WithoutTaskbarId, Self::Current];
}

/// The fixed places setup uses for the app on this computer.
#[derive(Clone)]
pub(super) struct Place {
    /// The main program. The install manifest records the app under this path.
    pub(super) app: PathBuf,
    /// The entry in the Start menu or the desktop's application list.
    #[cfg(not(target_os = "macos"))]
    entry: PathBuf,
    #[cfg(not(target_os = "macos"))]
    icon: PathBuf,
    #[cfg(target_os = "linux")]
    ck: PathBuf,
}

/// The main program's path inside the app's folder on `target`.
pub(super) fn main_program(target: AlphaTarget) -> &'static str {
    match target {
        AlphaTarget::DarwinArm64 | AlphaTarget::DarwinX64 => "Contents/MacOS/alfonso-desktop",
        AlphaTarget::LinuxX64 | AlphaTarget::LinuxArm64 => APP_ID,
        AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64 => "Alfonso.exe",
    }
}

/// Whether `name` is placed inside the Linux or Windows app folder.
pub(super) fn is_program(target: AlphaTarget, name: &str) -> bool {
    let helpers = match target {
        AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64 => WINDOWS_HELPERS,
        _ => LINUX_HELPERS,
    };
    name == main_program(target) || helpers.iter().any(|helper| helper.name == name)
}

impl Place {
    /// Where this account's receipt says the app is, even if the app is missing.
    pub(super) fn installed(_inventory: &Inventory) -> Result<Self, String> {
        let place = Self::placement_default()?;
        #[cfg(target_os = "macos")]
        return Ok(Self::installed_between(
            _inventory,
            place,
            Self::home_placement,
        ));
        #[cfg(not(target_os = "macos"))]
        Ok(place)
    }

    #[cfg(target_os = "macos")]
    fn installed_between(
        inventory: &Inventory,
        system: Self,
        home: impl FnOnce() -> Result<Self, String>,
    ) -> Self {
        if owns_binary(inventory, &system.app) {
            return system;
        }
        match home() {
            Ok(home) if owns_binary(inventory, &home.app) => home,
            _ => system,
        }
    }

    /// Find the installed path without disturbing an install lock.
    pub(super) fn installed_at(_manifest: &Path) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        return Self::installed(&Inventory::load_snapshot(
            _manifest,
            &super::model::PlatformObservation::current().to_string(),
        )?);
        #[cfg(not(target_os = "macos"))]
        Self::placement_default()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn placement_default() -> Result<Self, String> {
        let paths = cortexkit_release_index::linux::LinuxPaths::from_env()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            app: paths.app_install_path(),
            entry: paths.launcher_path(),
            icon: paths
                .data_directory()
                .with_file_name("Alfonso")
                .join("app-icon.png"),
            ck: paths.ck_path(),
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn placement_default() -> Result<Self, String> {
        #[cfg(feature = "test-support")]
        if let Some(path) = std::env::var_os("CK_TEST_MACOS_APPLICATIONS") {
            return Ok(Self::at_applications(Path::new(&path)));
        }
        // A test with a home folder of its own must not touch this Mac's apps.
        #[cfg(feature = "test-support")]
        {
            let home = super::user_home()?;
            if subc_os::real_user_home_dir().is_ok_and(|real| real != home) {
                return Ok(Self::at_applications(&home.join("Applications")));
            }
        }
        Ok(Self::at_applications(Path::new("/Applications")))
    }

    #[cfg(target_os = "macos")]
    fn home_placement() -> Result<Self, String> {
        Ok(Self::at_applications(
            &super::user_home()?.join("Applications"),
        ))
    }

    #[cfg(target_os = "macos")]
    fn at_applications(path: &Path) -> Self {
        Self {
            app: super::app_bundle::AppBundle::Desktop.archive_executable(path),
        }
    }

    #[cfg(windows)]
    pub(super) fn placement_default() -> Result<Self, String> {
        let folder = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .ok_or_else(|| format!("{name} is unavailable for the Alfonso app"))
        };
        let local = folder("LOCALAPPDATA")?;
        Ok(Self {
            app: local.join("Programs").join("Alfonso").join(PROGRAM),
            entry: folder("APPDATA")?
                .join(r"Microsoft\Windows\Start Menu\Programs")
                .join("Alfonso.lnk"),
            icon: local.join("Alfonso").join("app-icon.ico"),
        })
    }

    #[cfg(target_os = "macos")]
    fn bundle(&self) -> &Path {
        super::app_bundle::AppBundle::Desktop
            .containing_bundle(&self.app)
            .expect("the app path is inside its bundle")
    }

    /// The folder that holds the whole app and nothing else. On macOS it is
    /// the bundle.
    pub(super) fn folder(&self) -> &Path {
        #[cfg(target_os = "macos")]
        return self.bundle();
        #[cfg(not(target_os = "macos"))]
        self.app.parent().expect("the app path has a folder")
    }

    /// The form for the app that lies in its place now.
    #[cfg(target_os = "linux")]
    fn entry_form(&self, with_links: bool) -> EntryForm {
        match (
            self.app.with_file_name(LINUX_LAUNCHER).is_file(),
            with_links,
        ) {
            (true, true) => EntryForm::LinkThroughLauncher,
            (true, false) => EntryForm::ThroughLauncher,
            (false, true) => EntryForm::LinkThroughCk,
            (false, false) => EntryForm::ThroughCk,
        }
    }

    #[cfg(windows)]
    fn entry_form(&self) -> EntryForm {
        EntryForm::Current
    }

    #[cfg(target_os = "linux")]
    fn entry_contents(&self, form: EntryForm, icon: icon::EntryIcon) -> Result<Vec<u8>, String> {
        let legacy;
        let icon = match icon {
            icon::EntryIcon::None => None,
            icon::EntryIcon::Legacy => {
                legacy = icon_string(&self.icon);
                legacy.as_deref()
            }
            icon::EntryIcon::Theme => Some(icon::NAME),
        };
        let opens_through_ck = format!(" app open {APP_ID}");
        let entry = match form {
            EntryForm::FirstName => {
                desktop_entry("Alfonso Desktop", &self.ck, &opens_through_ck, icon)
            }
            EntryForm::ThroughCk => desktop_entry("Alfonso", &self.ck, &opens_through_ck, icon),
            EntryForm::LinkThroughCk => {
                desktop_entry("Alfonso", &self.ck, &format!("{opens_through_ck} %u"), icon)
            }
            EntryForm::ThroughLauncher | EntryForm::LinkThroughLauncher => {
                let launcher = self.app.with_file_name(LINUX_LAUNCHER);
                let argument = if form == EntryForm::LinkThroughLauncher {
                    " %u"
                } else {
                    ""
                };
                desktop_entry("Alfonso", &launcher, argument, icon)
            }
        }?;
        let mut bytes = entry.into_bytes();
        if matches!(
            form,
            EntryForm::LinkThroughCk | EntryForm::LinkThroughLauncher
        ) {
            bytes.extend_from_slice(b"MimeType=x-scheme-handler/alfonso;\n");
        }
        Ok(bytes)
    }

    #[cfg(windows)]
    fn entry_contents(&self, form: EntryForm, icon: bool) -> Result<Vec<u8>, String> {
        // The variable keeps the shortcut plain ASCII whatever the person's
        // user name is. It names the same folder as `placement_default`.
        Ok(shortcut::to_program(
            r"%LOCALAPPDATA%\Programs\Alfonso",
            HELPERS[0].name,
            icon.then_some(SHORTCUT_ICON),
            (form == EntryForm::Current).then_some(TASKBAR_ID),
        ))
    }

    #[cfg(not(target_os = "macos"))]
    fn recognizes_entry(&self, bytes: &[u8]) -> Result<bool, String> {
        // The icon may have appeared or disappeared since setup wrote the
        // entry. Match the exact bytes of all forms setup has written.
        for form in EntryForm::ALL {
            #[cfg(target_os = "linux")]
            let icons = [icon::EntryIcon::None, icon::EntryIcon::Legacy];
            #[cfg(windows)]
            let icons = [false, true];
            for icon in icons {
                if self.entry_contents(form, icon)? == bytes {
                    return Ok(true);
                }
            }
            #[cfg(target_os = "linux")]
            if form != EntryForm::FirstName
                && self.entry_contents(form, icon::EntryIcon::Theme)? == bytes
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn remove_menu_icon(
        &self,
        entry: &Path,
        inventory: &mut Inventory,
    ) -> Result<Vec<PathBuf>, String> {
        if entry != self.entry {
            return Ok(Vec::new());
        }
        let mut removed = Vec::new();
        if remove_icon(&self.icon, inventory)? {
            removed.push(self.icon.clone());
        }
        #[cfg(target_os = "linux")]
        {
            let theme = self.theme_icon();
            if remove_icon(&theme, inventory)? {
                removed.push(theme);
            }
        }
        Ok(removed)
    }

    /// Something setup didn't install that is in the way of the app, if any.
    /// A first install passes no inventory: it owns nothing yet.
    pub(super) fn occupied(
        &self,
        inventory: Option<&Inventory>,
    ) -> Result<Option<PathBuf>, String> {
        #[cfg(target_os = "macos")]
        return macos::occupied(self, inventory);
        #[cfg(not(target_os = "macos"))]
        self.occupied_programs(inventory)
    }

    #[cfg(not(target_os = "macos"))]
    fn occupied_programs(&self, inventory: Option<&Inventory>) -> Result<Option<PathBuf>, String> {
        if !inventory.is_some_and(|inventory| owns_binary(inventory, &self.app)) {
            #[cfg(windows)]
            let paths = [self.folder().to_owned()];
            #[cfg(target_os = "linux")]
            let paths = std::iter::once(self.app.clone()).chain(helper_paths(&self.app));
            for path in paths {
                if in_the_way(&path)? {
                    return Ok(Some(path));
                }
            }
        }
        if !inventory.is_some_and(|inventory| inventory.owns_path(LAUNCHER_KIND, &self.entry))
            && in_the_way(&self.entry)?
        {
            match fs::read(&self.entry) {
                Ok(bytes) if self.recognizes_entry(&bytes)? => {}
                _ => return Ok(Some(self.entry.clone())),
            }
        }
        Ok(None)
    }

    /// Whether setup's own copy is complete and still the one it recorded.
    fn is_intact(&self, inventory: &Inventory) -> Result<bool, String> {
        let recorded = |path: &Path, key: &str| {
            OWNED_BINARY_KINDS
                .iter()
                .find_map(|kind| inventory.entry_for_path(kind, path)?.get(key)?.as_str())
                .map(str::to_owned)
        };
        let matches = |path: &Path| -> Result<bool, String> {
            let recorded = recorded(path, "sha256");
            Ok(recorded.is_some() && files::digest(path)? == recorded)
        };
        if !matches(&self.app)? {
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        return Ok(super::install_journal::bundle::tree_digest(self.bundle())?
            == recorded(&self.app, bundle::TREE_DIGEST));
        #[cfg(not(target_os = "macos"))]
        {
            Ok(self.damaged_companion(inventory, true)?.is_none())
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn damaged_companion(
        &self,
        inventory: &Inventory,
        require_listed_helpers: bool,
    ) -> Result<Option<&'static str>, String> {
        for helper in HELPERS {
            let path = self.app.with_file_name(helper.name);
            if !owns_binary(inventory, &path) {
                if require_listed_helpers && helper.missing_error.is_some() {
                    return Ok(Some(helper.name));
                }
                continue;
            }
            let recorded = super::upgrade::inventory_string(inventory, &path, "sha256");
            if recorded.is_none() || files::digest(&path)? != recorded {
                return Ok(Some(helper.name));
            }
        }
        Ok(None)
    }

    #[cfg(target_os = "macos")]
    fn put(
        &self,
        source: &mut ReleaseArtifactSource,
        inventory: &mut Inventory,
        fetched: &FetchedCandidate,
        may_ask: bool,
        retry: bool,
        stay: bool,
    ) -> Result<Self, String> {
        let staged = super::app_bundle::AppBundle::Desktop
            .containing_bundle(&fetched.candidate)
            .ok_or("the download did not contain Alfonso.app")?;
        bundle::check_layout(staged)?;
        let placement = if stay {
            // An update started elsewhere replaces the copy already installed.
            // Don't move it or record a declined administrator prompt.
            macos::Placement {
                place: self.clone(),
                move_folder: false,
                retire_home: false,
            }
        } else {
            macos::destination(self, inventory, &mut source.runner, may_ask, retry)?
        };
        let journal = transaction(inventory)?.journal();
        if placement.retire_home {
            // The old folder cannot be renamed on top of the one made by the
            // administrator. Keep the old app in the journal until commit.
            super::install_journal::bundle::remove(journal, self.bundle(), &mut source.runner)?;
        }
        super::install_journal::desktop_bundle::place(
            journal,
            placement.place.bundle(),
            placement.move_folder.then(|| self.bundle()),
            staged,
            &mut source.runner,
        )?;
        if placement.place.app == Self::placement_default()?.app {
            macos::forget_decline(inventory);
        }
        Ok(placement.place)
    }

    #[cfg(not(target_os = "macos"))]
    fn put(
        &self,
        _source: &mut ReleaseArtifactSource,
        inventory: &mut Inventory,
        fetched: &FetchedCandidate,
        _may_ask: bool,
        _retry: bool,
        _stay: bool,
    ) -> Result<Self, String> {
        let app = &self.app;
        let adopts = files::digest(app)?.is_some() && !owns_binary(inventory, app);
        if !adopts {
            transaction(inventory)?.replace(app, &fetched.candidate)?;
        } else if files::digest(&fetched.candidate)? != files::digest(app)? {
            return Err(super::text::unowned_binary_refusal(app));
        }
        place_helpers(inventory, app, &fetched.candidate)?;
        Ok(self.clone())
    }
}

fn transaction(
    inventory: &mut Inventory,
) -> Result<&mut super::install_journal::transaction::Transaction, String> {
    inventory
        .transaction()
        .ok_or_else(|| "Alfonso Desktop placement requires an install transaction".into())
}

/// Whether something other than an empty folder or setup's own unfinished
/// cleanup is at `path`.
fn in_the_way(path: &Path) -> Result<bool, String> {
    let error = |error: io::Error| format!("could not inspect {}: {error}", path.display());
    match fs::symlink_metadata(path) {
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(failed) => return Err(error(failed)),
        Ok(info) if !info.is_dir() => return Ok(true),
        Ok(_) => {}
    }
    for entry in fs::read_dir(path).map_err(error)? {
        let name = entry.map_err(error)?.file_name();
        if !name.to_string_lossy().starts_with(".ck-install-") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The sentence that stops a first install when an Alfonso from elsewhere is
/// where setup would put the app, read before anything on the computer changes.
pub(super) fn first_install_refusal() -> Result<Option<String>, String> {
    Ok(Place::placement_default()?
        .occupied(None)?
        .map(|path| super::text::unowned_binary_refusal_with_text(&path, true)))
}

pub(super) fn helper_paths(app: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    HELPERS.iter().map(|helper| app.with_file_name(helper.name))
}

/// Check the programs an extracted Linux or Windows archive has beside the app.
#[cfg(not(target_os = "macos"))]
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
    #[cfg(windows)]
    for entry in fs::read_dir(candidate.with_file_name("")).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if name != PROGRAM
            && !HELPERS.iter().any(|helper| name == helper.name)
            && !([ARCHIVE_ICON, super::release_notices::NAME]
                .iter()
                .any(|other| name == *other)
                && entry.path().is_file())
        {
            return Err(format!(
                "the Alfonso Desktop archive has an unexpected entry {}",
                name.to_string_lossy()
            ));
        }
    }
    Ok(())
}

/// Whether the app at setup's place is the one that setup put there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Managed {
    Yes,
    /// Setup has no record of an app there.
    NotInstalled,
    /// The person removed it.
    Missing,
    /// Another program is where setup's app was.
    Changed,
}

pub(super) fn managed(place: &Place, inventory: &Inventory) -> Result<Managed, String> {
    let app = &place.app;
    if !owns_binary(inventory, app) {
        return Ok(Managed::NotInstalled);
    }
    if !app.is_file() {
        return Ok(Managed::Missing);
    }
    let recorded = super::upgrade::inventory_string(inventory, app, "sha256");
    Ok(match recorded {
        // Records from older versions of setup don't name the program's checksum.
        Some(recorded) if files::digest(app)?.as_ref() != Some(&recorded) => Managed::Changed,
        _ => Managed::Yes,
    })
}

/// A genuine system copy owned by this account can be adopted even if an old
/// receipt no longer points at it. `installed` itself reads only the receipt.
pub(super) fn update_place(inventory: &Inventory) -> Result<(Place, Managed), String> {
    #[cfg(target_os = "macos")]
    let (place, adopt) =
        macos::current_for_install(inventory, &mut super::runtime::SystemCommandRunner)?;
    #[cfg(not(target_os = "macos"))]
    let (place, adopt) = (Place::installed(inventory)?, false);
    let state = if adopt {
        Managed::Yes
    } else {
        managed(&place, inventory)?
    };
    Ok((place, state))
}

fn owns_binary(inventory: &Inventory, path: &Path) -> bool {
    OWNED_BINARY_KINDS
        .iter()
        .any(|kind| inventory.owns_path(kind, path))
}

/// A shortcut may be useful for a trusted test build, but only the bytes
/// placed and verified by Setup may be registered as the system's opener.
#[cfg(not(target_os = "macos"))]
fn owns_release_image(inventory: &Inventory, app: &Path) -> Result<bool, String> {
    let recorded = OWNED_BINARY_KINDS.iter().find_map(|kind| {
        let row = inventory.entry_for_path(kind, app)?;
        row.get("archive_sha256")?.as_str()?;
        row.get("sha256")?.as_str()
    });
    Ok(recorded.is_some() && files::digest(app)?.as_deref() == recorded)
}

#[cfg(not(target_os = "macos"))]
fn owns_launcher_image(inventory: &Inventory, launcher: &Path) -> Result<bool, String> {
    let recorded = OWNED_BINARY_KINDS.iter().find_map(|kind| {
        let row = inventory.entry_for_path(kind, launcher)?;
        (row.get("component")?.as_str()? == APP_ID).then_some(row.get("sha256")?.as_str()?)
    });
    Ok(recorded.is_some() && files::digest(launcher)?.as_deref() == recorded)
}

/// When an app that is already in place is good enough.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Want {
    /// It is the one setup recorded.
    Intact,
    /// It is also the one in the release list.
    Listed,
    /// The same, and the caller needs its download to check it later.
    ListedAndDownload,
}

/// What [`install`] did.
pub(super) enum Installed {
    /// The installed app passed its checks without replacing it.
    Kept(Option<&'static str>),
    /// The app is good enough or was just placed. The download is there if the
    /// app was placed from it, or if `want` asks for it.
    InPlace {
        download: Option<FetchedCandidate>,
        changed: bool,
    },
    /// An intact app of another release stays, because it may be open. The
    /// download of the listed version is there unless that version already
    /// waits.
    Left(Option<FetchedCandidate>, StillWaiting),
    /// The listed app can't run on this computer, so nothing was changed. The
    /// text is for the person.
    NeedsNewerSystem(String, cortexkit_causes::Cause),
}

/// Install the app or repair it.
pub(super) fn install(
    source: &mut ReleaseArtifactSource,
    inventory: &mut Inventory,
    want: Want,
    may_ask: bool,
    retry: bool,
) -> Result<Installed, String> {
    #[cfg(target_os = "macos")]
    let (mut place, adopt) = macos::current_for_install(inventory, &mut source.runner)?;
    #[cfg(not(target_os = "macos"))]
    let (mut place, adopt) = (Place::installed(inventory)?, false);
    let component = Component::AlfonsoDesktop;
    let platform = source.target();
    let intact = place.is_intact(inventory)?;
    let mut kept = intact;
    #[cfg(target_os = "macos")]
    let move_home = retry && place.app != Place::placement_default()?.app;
    #[cfg(not(target_os = "macos"))]
    let move_home = false;
    #[cfg(any(windows, target_os = "linux"))]
    let mut companion_limit = None;
    #[cfg(not(any(windows, target_os = "linux")))]
    let companion_limit = None;
    #[cfg(any(windows, target_os = "linux"))]
    if want == Want::Intact && (intact || place.app.is_file()) {
        // A receipt can describe bytes that app.open would refuse. Conversely,
        // an explicitly trusted build need not match a Setup receipt.
        kept = match subc_daemon::app_open::check_setup_app_image(&place.app) {
            Ok(image) => {
                let evidence = if image.trusted_build {
                    "trusted build"
                } else {
                    "signed release"
                };
                let listed = listed_program(source.loaded_index()?, platform)
                    .is_ok_and(|digest| digest.eq_ignore_ascii_case(&image.digest));
                let damaged = if image.trusted_build {
                    None
                } else {
                    place.damaged_companion(inventory, listed)?
                };
                let kept = image.trusted_build
                    || !listed
                    || (owns_binary(inventory, &place.app) && damaged.is_none());
                if kept {
                    companion_limit = damaged;
                }
                super::presentation::log(format!(
                    "Alfonso: {} ({evidence}, {}).",
                    if kept {
                        "kept"
                    } else {
                        "checking placement and companion files"
                    },
                    &image.digest[..12]
                ));
                kept
            }
            Err(reason) => {
                let digest = files::digest(&place.app)?.unwrap_or_default();
                super::presentation::log(format!(
                    "Alfonso: could not keep the installed file ({}): {reason}",
                    digest.get(..12).unwrap_or("no digest")
                ));
                false
            }
        };
    }
    if intact && want != Want::Intact {
        let listed = source.lookup_app_asset()?.sha256;
        kept = OWNED_BINARY_KINDS.iter().any(|kind| {
            inventory
                .entry_for_path(kind, &place.app)
                .and_then(|row| row["archive_sha256"].as_str())
                .is_some_and(|archive| archive.eq_ignore_ascii_case(&listed))
        });
        let waits = inventory
            .manifest()
            .parent()
            .and_then(waiting_app::find)
            .is_some_and(|waiting| waiting.record.archive_sha256.eq_ignore_ascii_case(&listed));
        if let Some(why) = (!kept && waits)
            .then(|| waiting_app::in_the_way(&place))
            .flatten()
        {
            return Ok(Installed::Left(None, why));
        }
    }
    let mut placed = None;
    if !kept || move_home {
        listed_program(source.loaded_index()?, platform)?;
        // Linux adopts an app whose bytes are the release's.
        if !cfg!(target_os = "linux") {
            if let Some(path) = place.occupied(Some(inventory))? {
                return Err(super::text::unowned_binary_refusal(&path));
            }
        }
        let fetched = source.take_candidate(component, APP_ID)?;
        if let Some(unmet) = super::app_glibc::unmet_by(&fetched.candidate) {
            let cause = unmet.cause();
            let sentence = if intact {
                waiting_app::refuse(
                    inventory
                        .manifest()
                        .parent()
                        .ok_or("the install manifest has no folder")?,
                    version(source.loaded_index()?)?,
                    &fetched.archive_sha256,
                    unmet,
                )
            } else {
                super::apply::app_offer::note_too_old(
                    inventory,
                    &place.app,
                    &unmet,
                    &fetched.archive_sha256,
                );
                unmet.left_out()
            };
            return Ok(Installed::NeedsNewerSystem(sentence, cause));
        }
        let lock = if intact
            || adopt
            || move_home
            || (cfg!(any(windows, target_os = "linux"))
                && want == Want::Intact
                && place.app.is_file())
        {
            // A running app may still need files beside its main executable.
            match waiting_app::take_app(&place) {
                Ok(lock) => Some(lock),
                Err(why) => return Ok(Installed::Left(Some(fetched), why)),
            }
        } else {
            // The person asked for a repair, which also replaces an app that
            // runs.
            super::app_lock::AppLock::take_if_free()
        };
        if let Some(lock) = lock {
            transaction(inventory)?.hold_app(lock);
        }
        place = place.put(source, inventory, &fetched, may_ask, retry, false)?;
        record(&place, source, inventory, &fetched)?;
        placed = Some(fetched);
        kept = false;
    } else if want == Want::ListedAndDownload {
        placed = Some(source.take_candidate(component, APP_ID)?);
    }
    let index = source.loaded_index()?;
    if !kept {
        verify_digest(&place.app, index, platform)?;
        let digest = listed_program(index, platform)?;
        super::presentation::log(format!(
            "Alfonso: placed and checked against the signed release ({}).",
            digest.get(..12).unwrap_or(digest)
        ));
    }
    #[cfg(not(target_os = "macos"))]
    place_menu(
        &place,
        inventory,
        placed.as_ref().map(|fetched| fetched.candidate.as_path()),
    )?;
    transaction(inventory)?.finish_desktop();
    Ok(if kept && want == Want::Intact {
        Installed::Kept(companion_limit)
    } else {
        Installed::InPlace {
            download: placed,
            changed: !kept,
        }
    })
}

/// Record the app that was just put in place, with its notices.
fn record(
    place: &Place,
    source: &mut ReleaseArtifactSource,
    inventory: &mut Inventory,
    fetched: &FetchedCandidate,
) -> Result<(), String> {
    let app = &place.app;
    let component = Component::AlfonsoDesktop;
    let notices_path = super::release_notices::path(
        inventory
            .manifest()
            .parent()
            .ok_or("installer manifest has no parent")?,
        component,
        APP_ID,
    )?;
    super::release_notices::place(
        transaction(inventory)?,
        &notices_path,
        fetched.notices.as_deref(),
    )?;
    fault("placement")?;
    let acceptance = source.acceptance(component, APP_ID)?;
    source.verify(&place.app, &acceptance)?;
    let version = version(source.loaded_index()?)?;
    super::apply::app_offer::forget(inventory, app);
    // A missing file can leave an ownership row behind. Replace that
    // receipt with the digests of the image that was actually restored.
    for kind in OWNED_BINARY_KINDS {
        inventory.remove_owned_path(kind, app);
        #[cfg(target_os = "macos")]
        for old in [Place::home_placement()?, Place::placement_default()?] {
            if old.app != *app {
                inventory.remove_owned_path(kind, &old.app);
            }
        }
    }
    components::record_placement(
        component,
        APP_ID,
        app,
        PlacementDigests {
            binary_sha256: files::digest(app)?
                .ok_or("the installed Alfonso Desktop app is missing")?,
            archive_sha256: fetched.archive_sha256.clone(),
        },
        &Default::default(),
        Some(version),
        inventory,
    )?;
    #[cfg(target_os = "macos")]
    inventory.update_owned_string(
        "managed-binary",
        app,
        bundle::TREE_DIGEST,
        super::install_journal::bundle::tree_digest(place.bundle())?
            .ok_or("the installed Alfonso Desktop app is missing")?,
    )?;
    Ok(())
}

/// Put a new version in the place of setup's own app, in the inventory's open
/// transaction. The caller has made sure that only the menu launcher can be
/// running from the app's folder.
pub(super) fn replace(
    place: &Place,
    source: &mut ReleaseArtifactSource,
    inventory: &mut Inventory,
    fetched: &FetchedCandidate,
    may_ask: bool,
    stay: bool,
) -> Result<(), String> {
    let platform = source.target();
    listed_program(source.loaded_index()?, platform)?;
    let place = place.put(source, inventory, fetched, may_ask, false, stay)?;
    #[cfg(feature = "test-support")]
    super::install_journal::crash_hook("app-swapped");
    record(&place, source, inventory, fetched)?;
    verify_digest(&place.app, source.loaded_index()?, platform)?;
    #[cfg(not(target_os = "macos"))]
    place_menu(&place, inventory, Some(&fetched.candidate))?;
    transaction(inventory)?.finish_desktop();
    Ok(())
}

/// The names of the app's helper programs, for a process whose path is hidden.
pub(super) fn helper_names() -> impl Iterator<Item = &'static str> {
    HELPERS.iter().map(|helper| helper.name)
}

#[cfg(not(target_os = "macos"))]
fn place_helpers(inventory: &mut Inventory, app: &Path, candidate: &Path) -> Result<(), String> {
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

#[cfg(not(target_os = "macos"))]
fn place_helper(
    inventory: &mut Inventory,
    destination: &Path,
    source: &Path,
    digest: String,
) -> Result<(), String> {
    let installed = files::digest(destination)?;
    if installed.as_ref() != Some(&digest) {
        if installed.is_some() && !owns_binary(inventory, destination) {
            return Err(super::text::unowned_binary_refusal(destination));
        }
        // The journal renames a mapped Windows executable out of the way and
        // retains it for cleanup if the launcher is still using it.
        transaction(inventory)?.replace(destination, source)?;
    }
    if inventory.owns_path("managed-binary", destination) {
        return inventory.update_owned_string("managed-binary", destination, "sha256", digest);
    }
    inventory.record(
        "managed-binary",
        destination,
        Map::from_iter([
            ("component".into(), Value::String(APP_ID.into())),
            ("sha256".into(), Value::String(digest)),
        ]),
    );
    Ok(())
}

pub(super) fn version(index: &SignedIndex) -> Result<&str, String> {
    index
        .components
        .get(APP_ID)
        .and_then(|component| component.version.as_deref())
        .ok_or_else(|| "the signed index has no Alfonso Desktop version".into())
}

/// The checksum of the main program in the release list. Without it the service
/// refuses to open the app on Windows and Linux, so setup doesn't place such an
/// app on any system. Callers check this before they change anything.
pub(super) fn listed_program(
    index: &cortexkit_release_index::ReleaseIndex,
    platform: AlphaTarget,
) -> Result<&str, String> {
    index
        .components
        .get(APP_ID)
        .and_then(|entry| entry.assets.get(platform.label()))
        .and_then(|assets| assets.get(APP_ID))
        .and_then(|asset| asset.executable_sha256.as_deref())
        .filter(|digest| super::bootstrap_archive::is_sha256(digest))
        .ok_or_else(|| {
            "the release list has no usable checksum (executable_sha256) for the Alfonso app".into()
        })
}

fn verify_digest(app: &Path, index: &SignedIndex, platform: AlphaTarget) -> Result<(), String> {
    let expected = listed_program(index, platform)?;
    let actual = files::digest(app)?.ok_or("the installed Alfonso Desktop app is missing")?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("Alfonso Desktop executable_sha256 does not match the installed app".into());
    }
    Ok(())
}

/// Refresh desktop integration for an app that is already installed.
#[cfg(not(target_os = "macos"))]
pub(super) fn repair_menu(place: &Place, inventory: &mut Inventory) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    place_menu(place, inventory, None)?;
    #[cfg(windows)]
    register_url_handler(place, inventory)?;
    transaction(inventory)?.finish_desktop();
    Ok(())
}

/// An entry for the desktop's application list that runs `program`. `arguments`
/// start with a space.
#[cfg(target_os = "linux")]
fn desktop_entry(
    name: &str,
    program: &Path,
    arguments: &str,
    icon: Option<&str>,
) -> Result<String, String> {
    let path = program
        .to_str()
        .filter(|path| !path.chars().any(char::is_control))
        .filter(|_| program.is_absolute())
        .ok_or("the program of the menu entry must have an absolute UTF-8 path without control characters")?;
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
    let mut entry = format!("[Desktop Entry]\nType=Application\nName={name}\nExec=\"{quoted}\"{arguments}\nTerminal=false\n");
    if let Some(icon) = icon {
        entry.push_str("Icon=");
        entry.push_str(icon);
        entry.push('\n');
    }
    Ok(entry)
}

#[cfg(target_os = "linux")]
fn icon_string(icon: &Path) -> Option<String> {
    let path = icon.to_str().filter(|_| icon.is_absolute())?;
    let mut escaped = String::new();
    // Icon is a desktop-entry string, not an Exec argument.
    for ch in path.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\t' => escaped.push_str("\\t"),
            '\r' => escaped.push_str("\\r"),
            ' ' => escaped.push_str("\\s"),
            other if other.is_control() => return None,
            other => escaped.push(other),
        }
    }
    Some(escaped)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn place_menu(
    place: &Place,
    inventory: &mut Inventory,
    candidate: Option<&Path>,
) -> Result<(), String> {
    let path = &place.entry;
    #[cfg(target_os = "linux")]
    if let Some(recorded) = inventory
        .entry_for_path(LAUNCHER_KIND, path)
        .and_then(|row| row.get("sha256")?.as_str())
    {
        if files::digest(path)?.is_some_and(|digest| digest != recorded) {
            super::presentation::log("Alfonso: the desktop entry was changed; leaving it alone.");
            // The icon files are still ours, and the changed entry may show them.
            icon::place_icons(place, inventory, candidate)?;
            return Ok(());
        }
    }
    if !inventory.owns_path(LAUNCHER_KIND, path)
        && files::digest(path)?.is_some()
        && !place.recognizes_entry(&fs::read(path).map_err(|error| error.to_string())?)?
    {
        return Err(format!(
            "Alfonso Desktop launcher already exists without inventory ownership: {}",
            path.display()
        ));
    }
    #[cfg(target_os = "linux")]
    let icon = {
        inventory.record(LAUNCHER_KIND, path, Map::new());
        icon::place_icons(place, inventory, candidate)?
    };
    #[cfg(windows)]
    let icon = match place_icon(place, inventory, candidate)? {
        Ok(icon) => icon,
        Err(error) => {
            icon_notice(&place.icon, &error);
            false
        }
    };
    #[cfg(target_os = "linux")]
    let entry = {
        let launcher = place.app.with_file_name(LINUX_LAUNCHER);
        let with_links = owns_release_image(inventory, &place.app)?
            && (!launcher.is_file() || owns_launcher_image(inventory, &launcher)?);
        let bytes = place.entry_contents(place.entry_form(with_links), icon)?;
        if with_links
            || inventory
                .entry_for_path(LAUNCHER_KIND, path)
                .is_some_and(|row| row.get("sha256").is_some())
        {
            inventory.update_owned_string(
                LAUNCHER_KIND,
                path,
                "sha256",
                format!("{:x}", Sha256::digest(&bytes)),
            )?;
        }
        bytes
    };
    #[cfg(windows)]
    let entry = place.entry_contents(place.entry_form(), icon)?;
    // Applying a waiting app is a separate transaction from the upgrade that
    // downloaded it. The entry and icons roll back with that placement.
    files::place_local(
        transaction(inventory)?.journal(),
        path,
        files::Content::Bytes(&entry, 0o644),
    )?;
    #[cfg(target_os = "linux")]
    refresh_entry_database(path);
    #[cfg(windows)]
    {
        inventory.record(LAUNCHER_KIND, path, Map::new());
        register_url_handler(place, inventory)?;
    }
    Ok(())
}

#[cfg(windows)]
fn register_url_handler(place: &Place, inventory: &mut Inventory) -> Result<(), String> {
    let launcher = place.app.with_file_name(WINDOWS_LAUNCHER);
    if owns_release_image(inventory, &place.app)? && owns_launcher_image(inventory, &launcher)? {
        url_handler::register(inventory, &launcher)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn refresh_entry_database(entry: &Path) {
    use std::process::{Command, Stdio};

    if let Some(directory) = entry.parent() {
        // The entry is our only association. Never write a MIME default on
        // the person's behalf, including when another program is preferred.
        let _ = Command::new("update-desktop-database")
            .arg(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(target_os = "macos"))]
fn icon_notice(path: &Path, error: &str) {
    let line = format!(
        "could not use Alfonso's icon at {}: {error}",
        path.display()
    );
    if super::presentation::is_listening() {
        super::presentation::log(line);
    } else {
        eprintln!("{line}");
    }
}

#[cfg(windows)]
fn place_icon(
    place: &Place,
    inventory: &mut Inventory,
    candidate: Option<&Path>,
) -> Result<Result<bool, String>, String> {
    let target = &place.icon;
    if let Some(source) = candidate.map(|app| app.with_file_name(ARCHIVE_ICON)) {
        match fs::symlink_metadata(target) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::read(&source) {
                Ok(bytes) => {
                    if let Err(error) = files::create_only_local(
                        transaction(inventory)?.journal(),
                        target,
                        &bytes,
                        0o600,
                    )? {
                        return Ok(Err(error));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Ok(Err(format!("{}: {error}", source.display()))),
            },
            Err(error) => return Ok(Err(error.to_string())),
        }
    }
    match fs::metadata(target) {
        Ok(info) => Ok(Ok(info.is_file())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Ok(false)),
        Err(error) => Ok(Err(error.to_string())),
    }
}

#[cfg(not(target_os = "macos"))]
fn remove_icon(icon: &Path, inventory: &mut Inventory) -> Result<bool, String> {
    match fs::symlink_metadata(icon) {
        Ok(info) if info.is_file() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            prune_icon_parent(icon);
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        Err(error) if error.kind() == io::ErrorKind::NotADirectory && icon::is_theme_icon(icon) => {
            return Ok(false);
        }
        Err(error) => return Err(format!("could not inspect {}: {error}", icon.display())),
    }
    if let Some(transaction) = inventory.transaction() {
        files::place_local(transaction.journal(), icon, files::Content::Absent)?;
    } else {
        fs::remove_file(icon)
            .map_err(|error| format!("could not remove {}: {error}", icon.display()))?;
        #[cfg(target_os = "linux")]
        icon::refresh_theme(icon);
        prune_icon_parent(icon);
    }
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn prune_removed_icon_parent(path: &Path) {
    if Place::placement_default().is_ok_and(|place| {
        #[cfg(target_os = "linux")]
        if place.theme_icon() == path {
            return true;
        }
        place.icon == path
    }) {
        prune_icon_parent(path);
    }
}

#[cfg(target_os = "linux")]
pub(super) fn finish_theme_icon(path: &Path, prune: bool) {
    if icon::is_theme_icon(path)
        && Place::placement_default().is_ok_and(|place| place.theme_icon() == path)
    {
        if prune {
            icon::prune_theme_parents(path);
        }
        icon::refresh_theme(path);
    }
}

#[cfg(not(target_os = "macos"))]
fn prune_icon_parent(icon: &Path) {
    #[cfg(target_os = "linux")]
    if icon::prune_theme_parents(icon) {
        return;
    }
    // The app keeps logs and other data here. Never remove the tree.
    let _ = fs::remove_dir(icon.parent().expect("Alfonso icon has a parent"));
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
