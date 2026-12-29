//! Transfer the original setup pipes only after the installed ck is committed.

use std::{ffi::OsString, io, path::Path};

use super::{
    bootstrap_archive,
    bootstrap_error::{BootstrapError, BootstrapErrorClass},
    data_directory, desktop, desktop_bootstrap_preflight,
    first_app::{self, Refusal},
    install_journal::{
        bootstrap::{
            destination,
            installed::{self, is_recorded, Installed},
        },
        files, Journal,
    },
    kept_app,
    model::install_for_the_computers_processor,
    place_desktop_bootstrap,
    presentation::{SetupLog, SetupStream},
    DesktopBootstrapError as Failure, PlatformObservation, SetupBackend, SetupRequest,
};

#[cfg(unix)]
mod shell_profile;

/// `child_argv` builds the installed program's arguments. It gets the digest of
/// the archive that a first install placed, or none when setup continues on an
/// existing installation. `on_download` hears how far the download is; after
/// the installed program has started, it's never called.
pub fn run(
    allow_test_source: bool,
    child_argv: impl FnOnce(Option<&str>) -> Vec<OsString>,
    on_download: bootstrap_archive::OnDownload<'_>,
) -> Result<i32, Failure> {
    let root =
        data_directory().map_err(|error| Failure::NoChange(BootstrapError::unavailable(error)))?;
    let name_folder = |failure| match failure {
        Failure::NoChange(error) => Failure::NoChange(error.with_install_folder(&root)),
        Failure::Partial(error) => Failure::Partial(error.with_install_folder(&root)),
    };
    if let Err(refusal) = desktop_bootstrap_preflight(&root) {
        let sha256 = continue_install(&root, &refusal, allow_test_source, on_download)
            .map_err(name_folder)?;
        return launch(
            &destination(&root),
            child_argv(None),
            &sha256,
            allow_test_source,
            true,
        );
    }
    install_for_the_computers_processor();
    let prepared =
        bootstrap_archive::prepare(allow_test_source, on_download).map_err(Failure::NoChange)?;
    if prepared.metadata().lists_app {
        refuse_other_app(desktop::first_install_refusal()).map_err(Failure::NoChange)?;
    }
    let installed = place_desktop_bootstrap(&root, &prepared).map_err(name_folder)?;
    let metadata = prepared.metadata();
    let executable_sha256 = metadata.executable_sha256.clone();
    let args = child_argv(Some(&metadata.archive_sha256));
    let preserve_test_source = metadata.preserve_test_source;
    prepared.close().map_err(Failure::Partial)?;
    launch(
        &installed,
        args,
        &executable_sha256,
        preserve_test_source,
        true,
    )
}

/// Make sure that an installation of ours has an intact `ck` at least as new as
/// this one, and return that program's digest. Ordinary setup does the rest.
fn continue_install(
    root: &Path,
    refusal: &BootstrapError,
    allow_test_source: bool,
    on_download: bootstrap_archive::OnDownload<'_>,
) -> Result<String, Failure> {
    // An installation keeps its platform. Without a record of one, this is still
    // the first installation.
    if installed::recorded_platform(root).as_deref() != Some("windows-x64") {
        install_for_the_computers_processor();
    }
    let inspect = || installed::inspect(root, refusal).map_err(Failure::NoChange);
    let mut found = inspect()?;
    if found == (Installed::Replace { unfinished: true }) {
        if let PlatformObservation::Supported(target @ super::AlphaTarget::DarwinX64) =
            PlatformObservation::current()
        {
            let index =
                super::bootstrap_index::fetch(allow_test_source).map_err(Failure::NoChange)?;
            super::intel::check_bootstrap(&index, target, true).map_err(Failure::NoChange)?;
        }
        recover(root).map_err(|error| match error.class() {
            BootstrapErrorClass::SetupRunning => Failure::NoChange(error),
            _ => Failure::Partial(error),
        })?;
        found = inspect()?;
    }
    match found {
        Installed::HandOver { sha256 } => Ok(sha256),
        Installed::Replace { .. } => {
            let prepared = bootstrap_archive::prepare(allow_test_source, on_download)
                .map_err(Failure::NoChange)?;
            let sha256 = installed::replace(root, &prepared, refusal)?;
            prepared.close().map_err(Failure::Partial)?;
            Ok(sha256)
        }
    }
}

/// Finish or undo an interrupted install transaction the way every ordinary
/// setup does before it plans anything.
fn recover(root: &Path) -> Result<(), BootstrapError> {
    let executable = std::env::current_exe().map_err(|error| {
        BootstrapError::unavailable(format!("could not locate this ck: {error}"))
    })?;
    // The person's stream belongs to the setup that follows. Only the log
    // keeps what recovery reports.
    let log = SetupLog::create().ok();
    let stream = SetupStream::new(io::sink(), log, false, false);
    let _events = stream.event_scope();
    let mut request = SetupRequest::install(Vec::new());
    request.first_install = true;
    let recovered = SetupBackend::current_for_request(executable, &request, None).map(drop);
    match recovered {
        // Undoing a half-placed `ck` counts as an error there, because the
        // terminal installer has to run again. Here its replacement follows.
        Err(error) if Journal::exists(&root.join("installer-manifest.json")) != Ok(false) => {
            Err(BootstrapError::install(error))
        }
        _ => Ok(()),
    }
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
/// one is the program that the kept release list names, or the one that setup
/// recorded: setup keeps an installed `ck` that is older than the list.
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
    let index = kept_app::current_list_named(&root, pair).map_err(other)?;
    let expected = index
        .components
        .get("core")
        .and_then(|core| core.assets.get(target.label())?.get("ck"))
        .and_then(|asset| asset.executable_sha256.clone());
    let installed = destination(&root);
    let digest = files::digest(&installed)
        .ok()
        .flatten()
        .filter(|digest| expected.as_ref() == Some(digest) || is_recorded(&root, digest))
        .ok_or_else(|| other(format!("{} is another ck", installed.display())))?;
    launch(&installed, args, &digest, preserve_test_source, false)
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

#[cfg(unix)]
fn path_environment(installed: &Path) -> Vec<(&'static str, OsString)> {
    match shell_profile::checked(installed) {
        Ok((path, kind)) => vec![
            ("CK_BOOTSTRAP_PROFILE", path.into_os_string()),
            ("CK_BOOTSTRAP_PROFILE_KIND", kind.into()),
        ],
        Err(error) => {
            // A shell startup file should not prevent the app from being installed.
            if let Ok(mut log) = SetupLog::create() {
                let reason = error.replace(['\n', '\r'], " ");
                let _ = log.line(&format!("Skipped adding ck to PATH: {reason}"));
            }
            Vec::new()
        }
    }
}

#[cfg(windows)]
fn path_environment(_: &Path) -> Vec<(&'static str, OsString)> {
    vec![("CK_BOOTSTRAP_WINDOWS_PATH", "1".into())]
}

fn launch(
    path: &Path,
    args: Vec<OsString>,
    executable_sha256: &str,
    preserve_test_source: bool,
    add_to_path: bool,
) -> Result<i32, Failure> {
    let path_env = if add_to_path {
        path_environment(path)
    } else {
        Vec::new()
    };
    let command = platform::InstalledCommand::new(path, &args, preserve_test_source, path_env)
        .map_err(|error| {
            Failure::Partial(BootstrapError::unavailable(format!(
                "Could not prepare the launch of ck at {}: {error}",
                path.display()
            )))
        })?;
    if !path.is_absolute()
        || !matches!(files::digest(path), Ok(Some(digest)) if digest == executable_sha256)
    {
        return Err(Failure::Partial(BootstrapError::unavailable(format!(
            "Installed ck at {} failed verification before launch.",
            path.display()
        ))));
    }
    command.launch().map_err(|error| {
        Failure::Partial(BootstrapError::unavailable(format!(
            "Could not launch verified ck at {}: {error}. Run installed `ck setup --stream`.",
            path.display()
        )))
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
        pub(super) fn new(
            path: &Path,
            args: &[OsString],
            preserve: bool,
            path_env: Vec<(&'static str, OsString)>,
        ) -> io::Result<Self> {
            let executable = CString::new(path.as_os_str().as_bytes())?;
            let argv = std::iter::once(Ok(executable.clone()))
                .chain(args.iter().map(|arg| CString::new(arg.as_bytes())))
                .collect::<Result<_, _>>()?;
            let env = env::vars_os()
                .filter(|(key, _)| {
                    !super::excluded_environment(preserve).any(|name| key == OsStr::new(name))
                })
                .chain(path_env.into_iter().map(|(key, value)| (key.into(), value)))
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
        pub(super) fn new(
            path: &Path,
            args: &[OsString],
            preserve: bool,
            path_env: Vec<(&'static str, OsString)>,
        ) -> io::Result<Self> {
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
            command.envs(path_env);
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
