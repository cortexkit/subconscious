//! Read and retain the notices shipped with an individual release asset.

use super::{
    file_modes,
    install_journal::{files, is_reparse_point, transaction::Transaction},
    inventory::Inventory,
    model::Component,
};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub(in crate::setup) const NAME: &str = "THIRD-PARTY-NOTICES.md";
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

pub(in crate::setup) fn read_entry<R: Read>(
    entry: zip::read::ZipFile<'_, R>,
) -> io::Result<String> {
    if !entry.is_file() || !matches!(entry.unix_mode().unwrap_or(0) & 0o170000, 0 | 0o100000) {
        return Err(invalid("must be a regular file, not a link"));
    }
    read_bounded(entry.size(), entry)
}

pub(super) fn read_file(path: &Path) -> Result<Option<String>, String> {
    let file = match subc_os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(format!("invalid {NAME}: {error}")),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.nlink() != 1 {
            return Err(invalid("must not be a hard link").to_string());
        }
    }
    read_bounded(metadata.len(), file)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn read_bounded(size: u64, reader: impl Read) -> io::Result<String> {
    if size > MAX_BYTES {
        return Err(invalid("exceeds 8 MiB"));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    reader.take(size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(invalid("size does not match"));
    }
    String::from_utf8(bytes).map_err(|_| invalid("must be valid UTF-8"))
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid {NAME}: {reason}"),
    )
}

pub(super) fn directory_exists(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !is_reparse_point(&metadata) => Ok(true),
        Ok(_) => Err(format!(
            "refusal: {} is not a plain directory",
            path.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

pub(super) fn path(root: &Path, component: Component, asset: &str) -> Result<PathBuf, String> {
    let component = component.label();
    if !safe_part(component) || !safe_part(asset) {
        return Err("refusal: unsafe release component or asset name".into());
    }
    Ok(root
        .join("licenses")
        .join(component)
        .join(format!("{asset}.md")))
}

fn safe_part(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !matches!(name, "con" | "prn" | "aux" | "nul")
        && !(name.len() == 4
            && (name.starts_with("com") || name.starts_with("lpt"))
            && name.as_bytes()[3].is_ascii_digit())
}

fn ensure_parents(target: &Path, create: bool) -> Result<bool, String> {
    let component = target.parent().expect("license component directory");
    let licenses = component.parent().expect("licenses directory");
    for directory in [licenses, component] {
        if !directory_exists(directory)? {
            if !create {
                return Ok(false);
            }
            file_modes::ensure_owned_directory(directory, DIR_MODE)?;
        }
    }
    Ok(true)
}

pub(super) fn place(
    transaction: &mut Transaction,
    target: &Path,
    notices: Option<&str>,
) -> Result<(), String> {
    if !ensure_parents(target, notices.is_some())? {
        return Ok(());
    }
    if let Some(notices) = notices {
        transaction.write(target, notices.as_bytes(), FILE_MODE)
    } else if files::digest(target)?.is_some() {
        transaction.remove(target)
    } else {
        Ok(())
    }
}

pub(super) fn remove(
    inventory: &mut Inventory,
    component: Component,
    asset: &str,
) -> Result<(), String> {
    let root = inventory
        .manifest()
        .parent()
        .ok_or("installer manifest has no parent")?;
    let target = path(root, component, asset)?;
    if let Some(transaction) = inventory.transaction() {
        place(transaction, &target, None)
    } else {
        write_unjournaled(&target, None)
    }
}

pub(super) fn remove_for_program(
    inventory: &mut Inventory,
    component: Component,
    program: &Path,
) -> Result<(), String> {
    let Some(leaf) = program.file_name().and_then(|name| name.to_str()) else {
        return Ok(());
    };
    let asset = if component == Component::AlfonsoDesktop && leaf == super::desktop::PROGRAM {
        // On Windows the app's file name isn't its asset name.
        component.label()
    } else {
        leaf.strip_suffix(".exe").unwrap_or(leaf)
    };
    // The inventory also contains companion files such as DLLs. Only a
    // program's stable asset name can own a notices file.
    if safe_part(asset) {
        remove(inventory, component, asset)?;
    }
    Ok(())
}

/// Keep the license texts that were unpacked beside `source`, the `ck` that was
/// just placed in an installation of ours. A first installation may hold nothing
/// but `ck` before it is recorded, so this comes after that. `ck` works without
/// them, and the next update writes them again, so a failure doesn't count.
pub(in crate::setup) fn keep_for_placed_ck(root: &Path, source: &Path) {
    let _ = read_file(&source.with_file_name(NAME)).and_then(|notices| {
        let target = path(root, Component::Core, "ck")?;
        write_unjournaled(&target, notices.as_deref())
    });
}

pub(super) fn write_unjournaled(target: &Path, notices: Option<&str>) -> Result<(), String> {
    if !ensure_parents(target, notices.is_some())? {
        return Ok(());
    }
    let parent = target.parent().expect("license component directory");
    if let Some(notices) = notices {
        file_modes::SyncedTemporary::write(target, notices.as_bytes(), FILE_MODE)?
            .replace(target)
            .map_err(|error| format!("could not write {}: {error}", target.display()))
    } else {
        if files::digest(target)?.is_some() {
            fs::remove_file(target)
                .map_err(|error| format!("could not remove {}: {error}", target.display()))?;
        }
        prune(parent);
        Ok(())
    }
}

pub(super) fn prune_for_path(root: &Path, file: &Path) {
    let licenses = root.join("licenses");
    let Ok(relative) = file.strip_prefix(&licenses) else {
        return;
    };
    let mut parts = relative.components();
    let (
        Some(std::path::Component::Normal(component)),
        Some(std::path::Component::Normal(asset)),
        None,
    ) = (parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    let parent = licenses.join(component);
    if component.to_str().is_some_and(safe_part)
        && asset
            .to_str()
            .and_then(|asset| asset.strip_suffix(".md"))
            .is_some_and(safe_part)
        && directory_exists(&licenses) == Ok(true)
        && directory_exists(&parent) == Ok(true)
    {
        prune(&parent);
    }
}

fn prune(component_directory: &Path) {
    // An empty directory can be removed without touching another asset's copy.
    let _ = fs::remove_dir(component_directory);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_notices_paths_refuse_unsafe_names_on_every_platform() {
        for unsafe_asset in [
            "",
            ".",
            "..",
            "../outside",
            r"a\b",
            "a/b",
            "a:b",
            "ck ",
            "con",
            "com1",
            "lpt9",
            "NuL",
        ] {
            assert!(path(Path::new("install"), Component::Core, unsafe_asset).is_err());
        }
        assert_eq!(
            path(Path::new("install"), Component::Mc, "ck-mc").unwrap(),
            Path::new("install/licenses/mc/ck-mc.md")
        );
    }

    #[test]
    fn release_notices_size_limit_accepts_exactly_eight_mibibytes() {
        let data = vec![b'x'; MAX_BYTES as usize];
        assert_eq!(
            read_bounded(MAX_BYTES, data.as_slice()).unwrap().as_bytes(),
            data
        );
        assert!(read_bounded(MAX_BYTES + 1, data.as_slice()).is_err());
    }
}
