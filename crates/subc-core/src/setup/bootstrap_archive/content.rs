//! Stage the signed ck and its license texts, the only members its ZIP may have.

mod expand;
pub(in crate::setup) mod zip_layout;

use std::{
    fs::{self, File},
    io::{self, Read as _, Seek as _},
    path::{Path, PathBuf},
};

use super::{ArchiveMetadata, OnDownload, VerifiedArchive};
use crate::setup::{
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    file_modes,
    install_journal::files,
    release_notices,
};

pub const MAX_BOOTSTRAP_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;

/// Owns the private staging area that contains the verified executable.
#[derive(Debug)]
pub struct PreparedBootstrap {
    stage: Stage,
    metadata: ArchiveMetadata,
}

impl PreparedBootstrap {
    pub fn path(&self) -> PathBuf {
        self.stage.0.join(self.metadata.root_name)
    }

    pub fn metadata(&self) -> &ArchiveMetadata {
        &self.metadata
    }

    /// Remove staging after placement and before handing control to the installed ck.
    pub fn close(self) -> Result<(), BootstrapError> {
        self.stage.remove()
    }
}

/// Fetch and verify the signed core archive, then stage its one verified executable.
pub fn prepare(
    allow_test_source: bool,
    on_download: OnDownload<'_>,
) -> Result<PreparedBootstrap, BootstrapError> {
    prepare_in(Stage::create(&std::env::temp_dir())?, |archive| {
        super::fetch(archive, allow_test_source, on_download)
    })
}

fn prepare_in(
    stage: Stage,
    fetch: impl FnOnce(File) -> Result<VerifiedArchive, BootstrapError>,
) -> Result<PreparedBootstrap, BootstrapError> {
    let download = create_private_file(&stage.0.join("download.zip")).map_err(|error| {
        BootstrapError::from_io(
            format!("could not stage the bootstrap ZIP: {error}"),
            &error,
        )
    })?;
    let (mut archive, metadata) = fetch(download)?.into_parts();
    let layout = zip_layout::inspect(&mut archive, metadata.root_name)
        .map_err(|error| archive_io(format!("invalid bootstrap ZIP: {error}"), error))?;
    let path = stage.0.join(metadata.root_name);
    let mut file = create_private_file(&path).map_err(|error| {
        BootstrapError::from_io(
            format!("could not stage the bootstrap executable: {error}"),
            &error,
        )
    })?;
    let mut extract = |member: zip_layout::Member, to: &mut dyn io::Write| {
        archive.seek(io::SeekFrom::Start(member.data_at))?;
        expand::copy((&mut archive).take(member.compressed), member, to)
    };
    extract(layout.program, &mut file).map_err(|error| {
        archive_io(
            format!("could not extract the bootstrap executable: {error}"),
            error,
        )
    })?;
    // `release_notices` checks the text when it is placed beside the program.
    if let Some(notices) = layout.notices {
        create_private_file(&stage.0.join(release_notices::NAME))
            .and_then(|mut file| extract(notices, &mut file))
            .map_err(|error| {
                archive_io(
                    format!("could not extract the license texts: {error}"),
                    error,
                )
            })?;
    }
    drop(file);
    if files::digest(&path)
        .map_err(BootstrapError::local)?
        .as_deref()
        != Some(&metadata.executable_sha256)
    {
        return Err(BootstrapError::new(
            BootstrapErrorClass::DownloadDamaged,
            "the extracted ck does not match the signed executable digest",
        ));
    }
    file_modes::set_new_file_mode(&path, 0o755).map_err(BootstrapError::local)?;
    Ok(PreparedBootstrap { stage, metadata })
}

#[derive(Debug)]
struct Stage(PathBuf);

impl Stage {
    fn create(parent: &Path) -> Result<Self, BootstrapError> {
        let parent = parent.canonicalize().map_err(|error| {
            BootstrapError::from_io(
                format!("could not resolve the bootstrap temporary directory: {error}"),
                &error,
            )
        })?;
        let nonce = getrandom::u64().map_err(|error| {
            BootstrapError::unavailable(format!(
                "could not name the bootstrap staging directory: {error}"
            ))
        })?;
        let path = parent.join(format!("ck-bootstrap-{nonce:016x}"));
        subc_os::create_private_directory_exclusive(&path).map_err(|error| {
            BootstrapError::from_io(
                format!("could not create private bootstrap staging: {error}"),
                &error,
            )
        })?;
        Ok(Self(path))
    }

    fn remove(mut self) -> Result<(), BootstrapError> {
        fs::remove_dir_all(&self.0).map_err(|error| {
            BootstrapError::from_io(
                format!(
                    "could not remove bootstrap staging {}: {error}",
                    self.0.display()
                ),
                &error,
            )
        })?;
        self.0.clear();
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn archive_io(detail: String, error: io::Error) -> BootstrapError {
    if matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    ) {
        BootstrapError::new(BootstrapErrorClass::DownloadDamaged, detail)
    } else {
        BootstrapError::from_io(detail, &error)
    }
}

fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_file(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(path)
    }
}

#[cfg(test)]
mod tests;
