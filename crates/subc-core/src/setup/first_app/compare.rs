//! Compare an installed app with the archive it came from, reading both and
//! writing nothing.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use super::{
    super::{bootstrap_archive::content::zip_layout, desktop, model::AlphaTarget},
    Stamp,
};

/// Far above any release of the app, and small enough to refuse an archive
/// built to exhaust memory or time.
const MAX_ENTRIES: usize = 20_000;
const MAX_NAME: usize = 1024;
const MAX_EXPANDED: u64 = 2 * 1024 * 1024 * 1024;
/// How many paths a refusal names.
const MAX_NAMED: usize = 5;

pub(crate) enum Compared {
    /// Everything matches. This is the main program that was compared.
    Equal(Stamp),
    /// Up to five paths that differ, relative to the app's folder.
    Different(Vec<String>),
}

enum Expected {
    Folder,
    File {
        index: usize,
        /// Who may run it, where the archive and the system record that.
        executable: Option<u32>,
    },
    Link(String),
}

/// Compare `folder` with the app in `zip`: the same folders, files and links,
/// none missing and none extra, with the same bytes and the same executable
/// bits. Names must match exactly. An error means the archive can't be used.
pub(crate) fn compare_installed_app(
    zip: &mut File,
    folder: &Path,
    target: AlphaTarget,
) -> Result<Compared, String> {
    let entries = zip_layout::entry_count(zip).map_err(|error| error.to_string())?;
    if entries > MAX_ENTRIES {
        return Err("the app archive has too many entries".into());
    }
    let mut archive = zip::ZipArchive::new(zip).map_err(|error| error.to_string())?;
    if archive.len() != entries {
        return Err("the app archive names an entry twice".into());
    }
    let expected = expected(&mut archive, target)?;
    let main = desktop::main_program(target);
    if !matches!(expected.get(main), Some(Expected::File { .. })) {
        return Err(format!("the app archive has no {main}"));
    }

    let mut different = BTreeSet::new();
    let mut found = BTreeSet::new();
    let walked = walk(folder, "", &mut found);
    different.extend(
        found
            .iter()
            .filter(|name| !expected.contains_key(*name))
            .cloned(),
    );
    different.extend(
        expected
            .keys()
            .filter(|name| !found.contains(*name))
            .cloned(),
    );
    let mut program = None;
    for (name, entry) in &expected {
        if different.len() >= MAX_NAMED {
            break;
        }
        if different.contains(name) {
            continue;
        }
        let path = folder.join(name);
        let same = match entry {
            Expected::Folder => fs::symlink_metadata(&path).is_ok_and(|info| is_folder(&info)),
            Expected::Link(to) => {
                stays_inside(name, to)
                    && fs::read_link(&path).is_ok_and(|actual| actual.as_os_str() == to.as_str())
            }
            Expected::File { index, executable } => {
                match same_file(&mut archive, *index, *executable, &path)? {
                    Some(stamp) => {
                        if name == main {
                            program = Some(stamp);
                        }
                        true
                    }
                    None => false,
                }
            }
        };
        if !same {
            different.insert(name.clone());
        }
    }
    if let (Err(error), true) = (walked, different.is_empty()) {
        eprintln!("ck app open: could not read {}: {error}", folder.display());
        different.insert(main.to_owned());
    }
    match program {
        Some(program) if different.is_empty() => Ok(Compared::Equal(program)),
        _ => Ok(Compared::Different(
            different.into_iter().take(MAX_NAMED).collect(),
        )),
    }
}

fn expected(
    archive: &mut zip::ZipArchive<&mut File>,
    target: AlphaTarget,
) -> Result<BTreeMap<String, Expected>, String> {
    let main = desktop::main_program(target);
    let bundle = target == AlphaTarget::DarwinArm64;
    let linux = matches!(target, AlphaTarget::LinuxX64 | AlphaTarget::LinuxArm64);
    let mut entries = BTreeMap::new();
    let mut expanded = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        let name = entry.name().trim_end_matches('/').to_owned();
        let parts = name.split('/').collect::<Vec<_>>();
        if name.len() > MAX_NAME
            || name.contains(['\\', '\0'])
            || parts.iter().any(|part| matches!(*part, "" | "." | ".."))
        {
            return Err(format!("the app archive has an invalid name {name:?}"));
        }
        expanded = expanded.saturating_add(entry.size());
        if expanded > MAX_EXPANDED {
            return Err("the app archive is too large when expanded".into());
        }
        let name = if bundle {
            // The Mac archiver stores extended attributes as extra entries. The
            // extractor turns them back into attributes, which the signature
            // covers where they matter.
            if parts[0] == "__MACOSX" || parts.last().is_some_and(|part| part.starts_with("._")) {
                continue;
            }
            match name.strip_prefix("Alfonso.app") {
                Some("") => continue,
                Some(inside) if inside.starts_with('/') => inside[1..].to_owned(),
                _ => return Err(format!("{name:?} is outside the app in its archive")),
            }
        } else if desktop::is_program(target, &name) {
            name
        } else {
            // Only programs go in this folder. The optional menu icon lives
            // separately so the app can customize it without changing its image.
            continue;
        };
        for (at, _) in name.match_indices('/') {
            entries
                .entry(name[..at].to_owned())
                .or_insert(Expected::Folder);
        }
        let value = if entry.is_dir() {
            Expected::Folder
        } else if entry.is_symlink() {
            let mut to = String::new();
            (&mut entry)
                .take(MAX_NAME as u64 + 1)
                .read_to_string(&mut to)
                .map_err(|error| error.to_string())?;
            if to.is_empty() || to.len() > MAX_NAME {
                return Err(format!("the app archive has an invalid link {name:?}"));
            }
            Expected::Link(to)
        } else {
            Expected::File {
                index,
                executable: if linux || name == main {
                    // Setup makes these programs executable itself, whatever
                    // the archive says.
                    (linux || bundle).then_some(0o111)
                } else if bundle {
                    entry.unix_mode().map(|mode| mode & 0o111)
                } else {
                    None
                },
            }
        };
        // A folder can be listed after something inside it, but nothing else
        // may use a name twice.
        if !matches!(
            (entries.insert(name.clone(), value), entries.get(&name)),
            (None, _) | (Some(Expected::Folder), Some(Expected::Folder))
        ) {
            return Err(format!("the app archive names {name:?} twice"));
        }
    }
    Ok(entries)
}

/// Collect the names below `folder` without following links.
fn walk(folder: &Path, prefix: &str, found: &mut BTreeSet<String>) -> io::Result<()> {
    if prefix.is_empty() && !is_folder(&fs::symlink_metadata(folder)?) {
        return Err(io::Error::other("the app's folder is not a folder"));
    }
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        // A name that isn't text can't be in the archive. It stays readable
        // enough to point at the file.
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if found.len() > MAX_ENTRIES || name.len() > MAX_NAME * 4 {
            return Err(io::Error::other("the app's folder has too many files"));
        }
        let info = fs::symlink_metadata(entry.path())?;
        found.insert(name.clone());
        if is_folder(&info) {
            walk(&entry.path(), &format!("{name}/"), found)?;
        }
    }
    Ok(())
}

fn is_folder(info: &fs::Metadata) -> bool {
    info.is_dir() && !super::super::install_journal::is_reparse_point(info)
}

/// Whether a link at `name` that points to `to` ends inside the app's folder.
fn stays_inside(name: &str, to: &str) -> bool {
    let mut depth = name.matches('/').count() as i64;
    if to.starts_with('/') {
        return false;
    }
    for part in to.split('/') {
        match part {
            "" | "." => {}
            ".." => depth -= 1,
            _ => depth += 1,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

/// The file's identity if it has the archived bytes and executable bit. Only a
/// damaged archive is an error.
fn same_file(
    archive: &mut zip::ZipArchive<&mut File>,
    index: usize,
    executable: Option<u32>,
    path: &Path,
) -> Result<Option<Stamp>, String> {
    let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
    let Ok(mut file) = subc_os::open_regular_nofollow(path) else {
        return Ok(None);
    };
    let Ok(stamp) = Stamp::of_file(&file) else {
        return Ok(None);
    };
    #[cfg(unix)]
    if let Some(executable) = executable {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = file.metadata().map(|info| info.permissions().mode());
        if !mode.is_ok_and(|mode| mode & 0o111 == executable) {
            return Ok(None);
        }
    }
    #[cfg(not(unix))]
    let _ = executable;
    if stamp.bytes != entry.size() {
        return Ok(None);
    }
    let (mut left, mut right) = ([0; 32 * 1024], [0; 32 * 1024]);
    let mut remaining = entry.size();
    loop {
        // Read one byte past the declared size, so a longer entry is noticed.
        let want = left.len().min((remaining + 1) as usize);
        let read = entry
            .read(&mut left[..want])
            .map_err(|error| error.to_string())?;
        if read == 0 {
            return if remaining == 0 {
                Ok(file
                    .read(&mut right)
                    .is_ok_and(|more| more == 0)
                    .then_some(stamp))
            } else {
                Err("the app archive ends early".into())
            };
        }
        remaining = remaining
            .checked_sub(read as u64)
            .ok_or("an entry in the app archive is longer than it says")?;
        if file.read_exact(&mut right[..read]).is_err() || left[..read] != right[..read] {
            return Ok(None);
        }
    }
}
