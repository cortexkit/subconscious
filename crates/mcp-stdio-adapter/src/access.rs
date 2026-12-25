//! Access-specific start preparation. Sandboxing itself belongs to the launcher.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use crate::registry::{Access, ServerConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartRefusal {
    CwdOutsideFolders,
    AccessUnavailable,
    SandboxFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartPreparation {
    pub(crate) working_folder: Option<PathBuf>,
    /// Set only for limited Access, which must start through the launcher.
    pub(crate) confined: Option<ConfinedFolders>,
}

/// The only places a server with limited Access may write, besides the
/// package caches. Every path is resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfinedFolders {
    pub(crate) selected: Vec<PathBuf>,
    pub(crate) temporary: PathBuf,
}

/// `keep_temporary_files` says that another copy of the server still runs and
/// uses the private temporary folder.
pub(crate) fn prepare(
    server: &str,
    config: &ServerConfig,
    data_dir: &Path,
    keep_temporary_files: bool,
) -> Result<StartPreparation, StartRefusal> {
    if config.access == Access::Full {
        return Ok(StartPreparation {
            working_folder: config.cwd.clone(),
            confined: None,
        });
    }

    if cfg!(windows) {
        return Err(StartRefusal::AccessUnavailable);
    }

    {
        let folders = config
            .folders
            .iter()
            .map(|folder| canonical_folder(folder))
            .collect::<Result<Vec<_>, _>>()?;
        let selected_working_folder = if folders.is_empty() {
            if config.cwd.is_some() {
                return Err(StartRefusal::CwdOutsideFolders);
            }
            None
        } else if let Some(cwd) = &config.cwd {
            let cwd = canonical_folder(cwd)?;
            if !folders.iter().any(|folder| cwd.starts_with(folder)) {
                return Err(StartRefusal::CwdOutsideFolders);
            }
            Some(cwd)
        } else {
            Some(folders[0].clone())
        };

        let temporary_folder = private_temporary_folder(data_dir, server, keep_temporary_files)
            .map_err(|_| StartRefusal::SandboxFailed)?;
        let working_folder = selected_working_folder.unwrap_or_else(|| temporary_folder.clone());
        Ok(StartPreparation {
            working_folder: Some(working_folder),
            confined: Some(ConfinedFolders {
                selected: folders,
                temporary: temporary_folder,
            }),
        })
    }
}

fn canonical_folder(path: &Path) -> Result<PathBuf, StartRefusal> {
    let resolved = fs::canonicalize(path).map_err(|_| StartRefusal::CwdOutsideFolders)?;
    if resolved.is_dir() {
        Ok(resolved)
    } else {
        Err(StartRefusal::CwdOutsideFolders)
    }
}

fn private_temporary_folder(
    data_dir: &Path,
    server: &str,
    keep_files: bool,
) -> io::Result<PathBuf> {
    fs::create_dir_all(data_dir)?;
    let data_dir = fs::canonicalize(data_dir)?;
    let data = subc_os::open_directory_nofollow_all(&data_dir).map_err(io::Error::other)?;
    let servers = subc_os::open_or_create_private_directory_at(&data, OsStr::new("servers"))?;
    let server = subc_os::open_or_create_private_directory_at(&servers, OsStr::new(server))?;
    let temporary = subc_os::open_or_create_private_directory_at(&server, OsStr::new("tmp"))?;
    let path = subc_os::retained_directory_path(&temporary)?;
    if !keep_files {
        empty_directory(&path)?;
    }
    Ok(path)
}

fn empty_directory(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() && !kind.is_symlink() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use serde_json::{json, Value};

    use super::{prepare, StartRefusal};
    use crate::registry::{parse_document, Access, ServerConfig};

    fn config(access: Access, cwd: Option<&Path>, folders: &[PathBuf]) -> ServerConfig {
        let access = match access {
            Access::Full => "full",
            Access::FoldersInternet => "folders_internet",
            Access::FoldersOffline => "folders_offline",
        };
        let mut server = json!({
            "command": "unused",
            "access": access,
            "folders": folders,
        });
        if let Some(cwd) = cwd {
            server["cwd"] = Value::String(cwd.to_string_lossy().into_owned());
        }
        parse_document(
            Path::new("access-test.jsonc"),
            &json!({"servers":{"server":server}}).to_string(),
        )
        .unwrap()
        .0
        .servers()["server"]
            .clone()
    }

    #[test]
    fn full_access_leaves_the_working_folder_and_tmpdir_untouched() {
        let root = cortexkit_test_support::ScratchDir::new("mcp-full-access");
        let data = root.join("data");
        let config = config(
            Access::Full,
            Some(Path::new("relative-working-folder")),
            &[root.join("missing-folder")],
        );

        let prepared = prepare("server", &config, &data, false).unwrap();

        assert_eq!(
            prepared.working_folder,
            Some(PathBuf::from("relative-working-folder"))
        );
        assert_eq!(prepared.confined, None);
        assert!(!data.exists());
    }

    #[cfg(not(windows))]
    #[test]
    fn selected_folders_resolve_the_default_and_configured_working_folder() {
        let root = cortexkit_test_support::ScratchDir::new("mcp-selected-folders");
        let first = root.join("first");
        let nested = first.join("nested");
        let second = root.join("second");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(&second).unwrap();
        let folders = vec![first.clone(), second];
        let data = root.join("data");

        for access in [Access::FoldersInternet, Access::FoldersOffline] {
            let prepared =
                prepare("server", &config(access, None, &folders), &data, false).unwrap();
            assert_eq!(prepared.working_folder, Some(first.canonicalize().unwrap()));
            assert_eq!(
                prepared.confined.unwrap().selected,
                folders
                    .iter()
                    .map(|folder| folder.canonicalize().unwrap())
                    .collect::<Vec<_>>()
            );

            for cwd in [first.as_path(), nested.as_path()] {
                let prepared =
                    prepare("server", &config(access, Some(cwd), &folders), &data, false).unwrap();
                assert_eq!(prepared.working_folder, Some(cwd.canonicalize().unwrap()));
            }
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn no_folders_uses_a_private_empty_temporary_working_folder() {
        let root = cortexkit_test_support::ScratchDir::new("mcp-private-tmp");
        let data = root.join("data");
        let config = config(Access::FoldersOffline, None, &[]);

        let first = prepare("server", &config, &data, false).unwrap();
        let temporary = first.confined.clone().unwrap().temporary;
        assert_eq!(first.working_folder, Some(temporary.clone()));
        assert_eq!(
            temporary,
            data.canonicalize().unwrap().join("servers/server/tmp")
        );
        std::fs::write(temporary.join("stale"), "remove me").unwrap();
        std::fs::create_dir(temporary.join("stale-directory")).unwrap();

        let beside_another_copy = prepare("server", &config, &data, true).unwrap();
        assert_eq!(beside_another_copy, first);
        assert_eq!(std::fs::read_dir(&temporary).unwrap().count(), 2);

        let second = prepare("server", &config, &data, false).unwrap();

        assert_eq!(second, first);
        assert_eq!(std::fs::read_dir(&temporary).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&temporary).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn outside_missing_or_unsupported_working_folders_are_refused() {
        let root = cortexkit_test_support::ScratchDir::new("mcp-bad-cwd");
        let selected = root.join("selected");
        let outside = root.join("outside");
        std::fs::create_dir(&selected).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let folders = vec![selected];
        let file = root.join("file");
        std::fs::write(&file, "not a folder").unwrap();

        for cwd in [outside, root.join("missing"), file] {
            let error = prepare(
                "server",
                &config(Access::FoldersInternet, Some(&cwd), &folders),
                root.path(),
                false,
            )
            .unwrap_err();
            assert_eq!(error, StartRefusal::CwdOutsideFolders);
        }
        let error = prepare(
            "server",
            &config(Access::FoldersInternet, Some(&folders[0]), &[]),
            root.path(),
            false,
        )
        .unwrap_err();
        assert_eq!(error, StartRefusal::CwdOutsideFolders);
    }

    #[cfg(unix)]
    #[test]
    fn a_working_folder_symlink_cannot_escape_the_selected_folder() {
        let root = cortexkit_test_support::ScratchDir::new("mcp-cwd-symlink");
        let selected = root.join("selected");
        let outside = root.join("outside");
        std::fs::create_dir(&selected).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let link = selected.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let error = prepare(
            "server",
            &config(Access::FoldersInternet, Some(&link), &[selected]),
            root.path(),
            false,
        )
        .unwrap_err();

        assert_eq!(error, StartRefusal::CwdOutsideFolders);
    }

    #[cfg(windows)]
    #[test]
    fn restricted_access_is_unavailable_on_windows() {
        let root = cortexkit_test_support::ScratchDir::new("mcp-windows-access");
        let error = prepare(
            "server",
            &config(Access::FoldersInternet, None, &[]),
            root.path(),
            false,
        )
        .unwrap_err();
        assert_eq!(error, StartRefusal::AccessUnavailable);
    }
}
