//! Transfer the original setup pipes only after the installed ck is committed.

use std::{ffi::OsString, path::Path};

use super::{
    bootstrap_archive,
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    data_directory, desktop, desktop_bootstrap_preflight,
    first_app::{self, Refusal},
    install_journal::{bootstrap::destination, files},
    place_desktop_bootstrap, DesktopBootstrapError as Failure, PlatformObservation,
};

pub fn run(
    allow_test_source: bool,
    child_argv: impl FnOnce(&str) -> Vec<OsString>,
) -> Result<i32, Failure> {
    let root =
        data_directory().map_err(|error| Failure::NoChange(BootstrapError::unavailable(error)))?;
    desktop_bootstrap_preflight(&root).map_err(Failure::NoChange)?;
    let prepared = bootstrap_archive::prepare(allow_test_source).map_err(Failure::NoChange)?;
    if prepared.metadata().lists_app {
        refuse_other_app(desktop::first_install_refusal()).map_err(Failure::NoChange)?;
    }
    let installed = place_desktop_bootstrap(&root, &prepared)?;
    let metadata = prepared.metadata();
    let executable_sha256 = metadata.executable_sha256.clone();
    let args = child_argv(&metadata.archive_sha256);
    let preserve_test_source = metadata.preserve_test_source;
    prepared.close().map_err(Failure::Partial)?;
    launch(&installed, args, &executable_sha256, preserve_test_source)
}

fn refuse_other_app(found: Result<Option<String>, String>) -> Result<(), BootstrapError> {
    match found {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(BootstrapError::new(BootstrapErrorClass::OtherApp, refusal)),
        Err(error) => Err(BootstrapError::unavailable(error)),
    }
}

/// Hand a Continue over to the installed `ck`, which may be newer than this
/// one and reads its own records. This `ck` only makes sure that the installed
/// one is the program that the kept release list names.
pub fn continue_after_setup(
    pair: &str,
    args: Vec<OsString>,
    preserve_test_source: bool,
) -> Result<i32, Refusal> {
    let other = |cause: String| first_app::refuse(Refusal::NotThisInstall, cause);
    let root = data_directory().map_err(other)?;
    let PlatformObservation::Supported(target) = PlatformObservation::current() else {
        return Err(other("this computer has no supported release".into()));
    };
    let index = first_app::kept_list(&root, pair).map_err(other)?;
    let expected = index
        .components
        .get("core")
        .and_then(|core| core.assets.get(target.label())?.get("ck"))
        .and_then(|asset| asset.executable_sha256.clone())
        .ok_or_else(|| other("the kept release list names no ck for this computer".into()))?;
    let installed = destination(&root);
    if !matches!(files::digest(&installed), Ok(Some(digest)) if digest == expected) {
        return Err(other(format!("{} is another ck", installed.display())));
    }
    launch(&installed, args, &expected, preserve_test_source)
        .map_err(|error| first_app::refuse(Refusal::OpenFailed, error.to_string()))
}

fn excluded_environment(preserve_test_source: bool) -> impl Iterator<Item = &'static str> {
    let preserve = cfg!(feature = "test-support") && preserve_test_source;
    [
        "CK_BOOTSTRAP_PROFILE",
        "CK_BOOTSTRAP_PROFILE_KIND",
        "CK_BOOTSTRAP_WINDOWS_PATH",
    ]
    .into_iter()
    .chain(
        ["CK_RELEASE_INDEX_URL", "CK_TEST_RELEASE_INDEX_PUBKEY"]
            .into_iter()
            .filter(move |_| !preserve),
    )
}

fn launch(
    path: &Path,
    args: Vec<OsString>,
    executable_sha256: &str,
    preserve_test_source: bool,
) -> Result<i32, Failure> {
    let command =
        platform::InstalledCommand::new(path, &args, preserve_test_source).map_err(|error| {
            Failure::Partial(BootstrapError::from_io(
                format!(
                    "Could not prepare the launch of ck at {}: {error}",
                    path.display()
                ),
                &error,
            ))
        })?;
    if !path.is_absolute()
        || !matches!(files::digest(path), Ok(Some(digest)) if digest == executable_sha256)
    {
        return Err(Failure::Partial(BootstrapError::new(
            BootstrapErrorClass::DownloadDamaged,
            format!(
                "Installed ck at {} failed verification before launch.",
                path.display()
            ),
        )));
    }
    command.launch().map_err(|error| {
        Failure::Partial(BootstrapError::from_io(
            format!(
                "Could not launch verified ck at {}: {error}. Run installed `ck setup --stream`.",
                path.display()
            ),
            &error,
        ))
    })
}

#[cfg(unix)]
mod platform {
    use std::{
        env,
        ffi::{CString, OsStr, OsString},
        io,
        os::unix::ffi::{OsStrExt as _, OsStringExt as _},
        path::Path,
    };

    pub(super) struct InstalledCommand {
        executable: CString,
        argv: Vec<CString>,
        env: Vec<CString>,
    }

    impl InstalledCommand {
        pub(super) fn new(path: &Path, args: &[OsString], preserve: bool) -> io::Result<Self> {
            let executable = CString::new(path.as_os_str().as_bytes())?;
            let argv = std::iter::once(Ok(executable.clone()))
                .chain(args.iter().map(|arg| CString::new(arg.as_bytes())))
                .collect::<Result<_, _>>()?;
            let env = env::vars_os()
                .filter(|(key, _)| {
                    !super::excluded_environment(preserve).any(|name| key == OsStr::new(name))
                })
                .map(|(mut key, value)| {
                    key.push("=");
                    key.push(value);
                    CString::new(key.into_vec())
                })
                .collect::<Result<_, _>>()?;
            Ok(Self {
                executable,
                argv,
                env,
            })
        }

        pub(super) fn launch(self) -> io::Result<i32> {
            // execvp can fall back to a shell for an unrecognized image. Use
            // execve with the absolute path and preserve the original stdio.
            match nix::unistd::execve(&self.executable, &self.argv, &self.env) {
                Ok(never) => match never {},
                Err(error) => Err(error.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(windows)]
mod platform {
    use std::{
        ffi::OsString,
        io,
        os::windows::ffi::OsStrExt as _,
        path::Path,
        process::{Command, Stdio},
    };

    pub(super) struct InstalledCommand(Command);

    impl InstalledCommand {
        pub(super) fn new(path: &Path, args: &[OsString], preserve: bool) -> io::Result<Self> {
            // CreateProcessW needs the verbatim spelling once the path and its
            // terminating NUL no longer fit in MAX_PATH.
            const MAX_PATH: usize = 260;
            let extended = (path.as_os_str().encode_wide().count() >= MAX_PATH)
                .then(|| subc_os::windows_long_path(path))
                .transpose()?;
            let mut command = Command::new(extended.as_deref().unwrap_or(path));
            command
                .args(args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            for name in super::excluded_environment(preserve) {
                command.env_remove(name);
            }
            Ok(Self(command))
        }

        pub(super) fn launch(mut self) -> io::Result<i32> {
            let mut child = self.0.spawn()?;
            // The child owns the stream from spawn onward. Even if the wait fails,
            // report only an uncertain process status, not a second terminal event.
            const CHILD_STATUS_UNKNOWN: i32 = 4;
            Ok(child
                .wait()
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(CHILD_STATUS_UNKNOWN))
        }
    }
}
