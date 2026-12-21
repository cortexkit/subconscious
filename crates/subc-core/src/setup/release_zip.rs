//! Extract regular release ZIPs into an isolated staging workspace.

use super::release_notices;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};

pub(super) fn extract(
    archive: &Path,
    staging: &Path,
    binary: &str,
) -> Result<Option<String>, String> {
    extract_selected(archive, staging, binary, |_, _| Ok(true))
}

pub(in crate::setup) fn extract_selected(
    archive: &Path,
    staging: &Path,
    binary: &str,
    select: impl FnMut(&str, bool) -> io::Result<bool>,
) -> Result<Option<String>, String> {
    super::file_modes::create_private_directory(staging)?;
    extract_entries(archive, staging, binary, select).map_err(|error| error.to_string())
}

fn extract_entries(
    archive: &Path,
    staging: &Path,
    binary: &str,
    mut select: impl FnMut(&str, bool) -> io::Result<bool>,
) -> io::Result<Option<String>> {
    let mut archive = zip::ZipArchive::new(File::open(archive)?)?;
    let mut notices = None;
    let mut parents = fs::DirBuilder::new();
    parents.recursive(true);
    #[cfg(unix)]
    parents.mode(0o700);
    #[cfg(unix)]
    let mut directory_modes = Vec::new();

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name();
        if !select(name, entry.is_dir())? {
            continue;
        }
        let relative = entry.enclosed_name().filter(|path| {
            path.file_name().is_some()
                && !name.starts_with(['/', '\\'])
                && !name.contains(':')
                && !name.split(['/', '\\']).any(|part| part == "..")
        });
        let relative = relative.ok_or_else(|| invalid(format!("invalid entry path {name:?}")))?;
        if entry.is_symlink() {
            return Err(invalid(format!("symlink entry {name:?}")));
        }

        let path = staging.join(&relative);
        if relative == Path::new(release_notices::NAME) {
            let text = release_notices::read_entry(entry)?;
            // Reserve the archive path as for other files, so an alias or a
            // child entry still conflicts with it instead of being accepted.
            File::create_new(&path)?.write_all(text.as_bytes())?;
            notices = Some(text);
            continue;
        }
        if entry.is_dir() {
            if entry.size() != 0 {
                return Err(invalid(format!("directory entry {name:?} has contents")));
            }
            parents.create(&path)?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                directory_modes.push((path, mode));
            }
            continue;
        }

        parents.create(path.parent().expect("entry path has a filename"))?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path)?;
        let size = entry.size();
        let written = io::copy(&mut (&mut entry).take(size), &mut file)?;
        // Check the declared size and let the ZIP reader verify the checksum.
        if written != size || entry.read(&mut [0])? != 0 {
            return Err(invalid(format!("entry size does not match for {path:?}")));
        }
        #[cfg(unix)]
        {
            // Archives without Unix permissions still need an executable at
            // the root. Otherwise retain the archived access bits.
            let fallback = if relative == Path::new(binary) {
                0o755
            } else {
                0o600
            };
            let mode = entry.unix_mode().unwrap_or(fallback);
            file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
        }
    }

    #[cfg(unix)]
    {
        // A directory's final permissions may prevent adding its children.
        directory_modes.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
        for (path, mode) in directory_modes {
            fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    #[cfg(not(unix))]
    let _ = binary;
    Ok(notices)
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;
    use zip::{write::SimpleFileOptions, ZipWriter};

    #[test]
    fn release_notices_old_zip_with_extra_root_file_extracts_into_paths_with_apostrophes() {
        let temp = ScratchDir::new("release-zip-apostrophe");
        let archive = temp.join("O'Neil archive.zip");
        let staging = temp.join("O'Neil staging");
        let mut zip = ZipWriter::new(File::create(&archive).unwrap());
        zip.start_file("ck-executable", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"release payload").unwrap();
        zip.start_file("other.txt", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"an ordinary extra root file").unwrap();
        zip.finish().unwrap();

        assert_eq!(extract(&archive, &staging, "ck-executable").unwrap(), None);
        assert_eq!(
            fs::read(staging.join("ck-executable")).unwrap(),
            b"release payload"
        );
        assert_eq!(
            fs::read(staging.join("other.txt")).unwrap(),
            b"an ordinary extra root file"
        );
    }
}
