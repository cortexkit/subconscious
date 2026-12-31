//! On Linux the dock can reload a named icon from the user's theme. An
//! absolute icon path in the desktop entry can stay cached for the session.

use super::{
    files, icon_notice, icon_string, transaction, Inventory, Place, ARCHIVE_ICON, LAUNCHER_KIND,
};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

pub(super) const NAME: &str = "io.cortexkit.alfonso-desktop";
const FILE: &str = "io.cortexkit.alfonso-desktop.png";
const SIZE: &str = "256x256";
const LEGACY_DIGEST: &str = "legacy_icon_sha256";
const THEME_DIGEST: &str = "theme_icon_sha256";

#[derive(Clone, Copy)]
pub(super) enum EntryIcon {
    None,
    Legacy,
    Theme,
}

impl Place {
    pub(super) fn theme_icon(&self) -> PathBuf {
        self.icon
            .parent()
            .expect("Alfonso icon has a parent")
            .with_file_name("icons")
            .join("hicolor")
            .join(SIZE)
            .join("apps")
            .join(FILE)
    }
}

pub(super) fn place_icons(
    place: &Place,
    inventory: &mut Inventory,
    candidate: Option<&Path>,
) -> Result<EntryIcon, String> {
    let source = candidate.map(|app| app.with_file_name(ARCHIVE_ICON));
    let source = source.as_deref();
    let legacy = match place_legacy(place, inventory, source)? {
        Ok(true) => EntryIcon::Legacy,
        Ok(false) => EntryIcon::None,
        Err(error) => {
            icon_notice(&place.icon, &error);
            EntryIcon::None
        }
    };
    let theme = place.theme_icon();
    match place_theme(place, inventory, source, &theme)? {
        Ok(true) => Ok(EntryIcon::Theme),
        Ok(false) => Ok(legacy),
        Err(error) => {
            icon_notice(&theme, &error);
            Ok(legacy)
        }
    }
}

fn place_legacy(
    place: &Place,
    inventory: &mut Inventory,
    source: Option<&Path>,
) -> Result<Result<bool, String>, String> {
    let target = &place.icon;
    if matches!(fs::symlink_metadata(target), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        match archived_icon(source) {
            Ok(Some(bytes)) => match files::create_only_local(
                transaction(inventory)?.journal(),
                target,
                &bytes,
                0o600,
            )? {
                Ok(true) => remember(place, inventory, LEGACY_DIGEST, digest(&bytes))?,
                Ok(false) => {}
                Err(error) => return Ok(Err(error)),
            },
            Ok(None) => {}
            Err(error) => return Ok(Err(error)),
        }
    }
    match fs::metadata(target) {
        Ok(info) if info.is_file() && icon_string(target).is_none() => Ok(Err(
            "the desktop entry needs an absolute UTF-8 icon path".into(),
        )),
        Ok(info) => Ok(Ok(info.is_file())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Ok(false)),
        Err(error) => Ok(Err(error.to_string())),
    }
}

fn place_theme(
    place: &Place,
    inventory: &mut Inventory,
    source: Option<&Path>,
    target: &Path,
) -> Result<Result<bool, String>, String> {
    let expected = match fs::symlink_metadata(target) {
        Ok(info) if info.is_symlink() && target.is_file() => return Ok(Ok(true)),
        Ok(info) if info.is_file() => {
            let Some(written) = remembered(place, inventory, THEME_DIGEST) else {
                return Ok(Ok(true));
            };
            match files::digest(target) {
                Ok(None) => None,
                Ok(actual) if actual.as_deref() == Some(written) => actual,
                Ok(_) => return Ok(Ok(true)),
                Err(error) => return Ok(Err(error)),
            }
        }
        Ok(_) => return Ok(Err("the icon path is not a regular file".into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Ok(Err(error.to_string())),
    };
    let bytes = match theme_bytes(place, inventory, source, expected.is_none()) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(Ok(expected.is_some())),
        Err(error) => return Ok(Err(error)),
    };
    if let Err(error) = create_theme_parents(target) {
        return Ok(Err(error.to_string()));
    }
    match files::place_local_icon(
        transaction(inventory)?.journal(),
        target,
        expected.as_deref(),
        &bytes,
    )? {
        Ok(Some(written)) => {
            remember(place, inventory, THEME_DIGEST, written)?;
            refresh_theme(target);
        }
        Ok(None) => {}
        Err(error) => return Ok(Err(error)),
    }
    Ok(Ok(target.is_file()))
}

fn theme_bytes(
    place: &Place,
    inventory: &Inventory,
    source: Option<&Path>,
    missing: bool,
) -> Result<Option<Vec<u8>>, String> {
    // Older setup versions didn't record the legacy icon's digest. Treat an
    // unrecorded file as a possible color pick rather than replacing it with stock art.
    let legacy = if missing && place.icon.is_file() {
        let bytes = fs::read(&place.icon).map_err(|error| error.to_string())?;
        if remembered(place, inventory, LEGACY_DIGEST) != Some(digest(&bytes).as_str()) {
            return Ok(Some(bytes));
        }
        Some(bytes)
    } else {
        None
    };
    Ok(archived_icon(source)?.or(legacy))
}

fn archived_icon(source: Option<&Path>) -> Result<Option<Vec<u8>>, String> {
    let Some(source) = source else {
        return Ok(None);
    };
    match fs::read(source) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", source.display())),
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn remembered<'a>(place: &Place, inventory: &'a Inventory, key: &str) -> Option<&'a str> {
    inventory
        .entry_for_path(LAUNCHER_KIND, &place.entry)?
        .get(key)?
        .as_str()
}

fn remember(
    place: &Place,
    inventory: &mut Inventory,
    key: &str,
    digest: String,
) -> Result<(), String> {
    inventory.update_owned_string(LAUNCHER_KIND, &place.entry, key, digest)
}

fn create_theme_parents(target: &Path) -> io::Result<()> {
    let apps = target.parent().expect("theme icon has an apps folder");
    let size = apps.parent().expect("theme icon has a size folder");
    let hicolor = size.parent().expect("theme icon has a theme folder");
    let icons = hicolor.parent().expect("theme icon has an icons folder");
    for dir in [icons, hicolor, size, apps] {
        match fs::create_dir(dir) {
            Ok(()) => fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(super) fn refresh_theme(path: &Path) {
    if is_theme_icon(path) {
        // The icon cache watches hicolor, not the nested directory we changed.
        if let Some(hicolor) = path.ancestors().nth(3) {
            let _ = fs::File::open(hicolor).and_then(|dir| dir.set_modified(SystemTime::now()));
        }
    }
}

pub(super) fn is_theme_icon(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == FILE)
}

pub(super) fn prune_theme_parents(path: &Path) -> bool {
    if !is_theme_icon(path) {
        return false;
    }
    // The theme and icon directories are shared with other apps.
    for dir in path.ancestors().skip(1).take(2) {
        let _ = fs::remove_dir(dir);
    }
    true
}
