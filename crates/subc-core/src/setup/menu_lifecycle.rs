//! Installer-side calls to the menu's headless controls. The menu owns its
//! login preference and state; the installer must not rewrite them on upgrade.

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use super::{
    components::{self, MENU_BINARY, OWNED_BINARY_KINDS},
    desktop_session::{self, DesktopSession},
    inventory::Inventory,
};

mod fallback;

#[derive(Clone, Copy, Debug, serde::Deserialize)]
pub(crate) struct QuitState {
    pub was_running: bool,
    pub login_entry_present: bool,
}

enum ControlError {
    Spawn(io::Error),
    Ran(String),
}

fn control(path: &Path, args: &[&str]) -> Result<Vec<u8>, ControlError> {
    if !path.is_absolute() {
        return Err(ControlError::Ran(
            "the installed menu path is not absolute".into(),
        ));
    }
    let child = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(ControlError::Spawn)?;
    let output = child
        .wait_with_output()
        .map_err(|error| ControlError::Ran(error.to_string()))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(ControlError::Ran(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "could not start ck-menu: {error}"),
            Self::Ran(reason) => f.write_str(reason),
        }
    }
}

pub(crate) fn quit(path: &Path) -> Result<QuitState, String> {
    let bytes = control(path, &["--quit"]).map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid ck-menu --quit report: {error}"))
}

pub(crate) fn forget(path: &Path) -> Result<(), String> {
    let reason = match control(path, &["--forget"]) {
        Ok(_) => return Ok(()),
        Err(ControlError::Spawn(error)) => match fallback::forget() {
            Ok(()) => return Ok(()),
            Err(cleanup) => format!("could not start ck-menu: {error}; {cleanup}"),
        },
        Err(error) => error.to_string(),
    };
    Err(format!("The CortexKit menu was left in place: {reason}"))
}

pub(super) fn deregister_login(
    platform: super::runtime::RuntimePlatform,
    runner: &mut impl super::runtime::CommandRunner,
) -> Result<(), String> {
    if platform != super::runtime::RuntimePlatform::Macos {
        return Ok(());
    }
    // The menu removes its login file, but launchd keeps the job until asked.
    let job = format!("gui/{}/io.cortexkit.menu", super::runtime::current_uid());
    let result = runner.run("launchctl", &["bootout".into(), job.clone()])?;
    let missing = |stderr: &str| {
        ["Could not find", "No such file", "No such process"]
            .iter()
            .any(|message| stderr.contains(message))
    };
    if result.success || missing(&result.stderr) {
        return Ok(());
    }
    // bootout may report a generic error for a menu that wasn't loaded.
    if runner
        .run("launchctl", &["print".into(), job])
        .is_ok_and(|status| !status.success && missing(&status.stderr))
    {
        return Ok(());
    }
    Err(format!(
        "Could not remove the CortexKit menu from login: {}",
        result.stderr.trim()
    ))
}

pub(super) fn setup(binary_home: &Path, inventory: &Inventory) {
    if desktop_session::current() != DesktopSession::Ready {
        return;
    }
    let path = components::desired_binary_path(binary_home, MENU_BINARY);
    if path.is_file()
        && OWNED_BINARY_KINDS
            .iter()
            .any(|kind| inventory.owns_path(kind, &path))
    {
        if let Some(message) = initialize_and_launch(&path) {
            super::presentation::emit_with_stream(
                super::presentation::SetupEvent::Notice { line: message },
                super::presentation::SetupEvent::Notice {
                    line: "The CortexKit menu was installed but couldn't start. See the log for details.".into(),
                },
            );
        }
    }
}

pub(super) fn initialize_and_launch(path: &Path) -> Option<String> {
    if let Err(error) = control(path, &["--open-at-login", "init"]) {
        return Some(format!(
            "The CortexKit menu was installed but not started: could not initialize Open at login: {error}. {}",
            manual_launch(path)
        ));
    }
    launch_warning(path)
}

pub(super) fn launch_warning(path: &Path) -> Option<String> {
    launch(path).err().map(|error| {
        format!(
            "Could not start the CortexKit menu: {error}. {}",
            manual_launch(path)
        )
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn restart_after_quit(path: &Path, before: QuitState) -> Option<String> {
    let warning = if before.was_running && desktop_session::current() == DesktopSession::Ready {
        launch_warning(path)?
    } else {
        manual_launch(path)
    };
    if before.login_entry_present {
        // Preserve the usual sign-in notice, but leave the actual launch failure in the log.
        tracing::debug!(%warning, "menu not restarted");
        Some("The CortexKit menu was not started. It opens at the next sign-in.".into())
    } else {
        Some(warning)
    }
}

pub(super) fn manual_launch(path: &Path) -> String {
    let command = launch_command(path);
    let words = std::iter::once(command.get_program()).chain(command.get_args());
    let command = words.map(quote).collect::<Vec<_>>().join(" ");
    format!("To start the CortexKit menu, run {command}.")
}

fn quote(word: &OsStr) -> String {
    let word = word.to_string_lossy();
    #[cfg(windows)]
    let quoted = format!("\"{word}\"");
    #[cfg(not(windows))]
    let quoted = if word
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"/-_.".contains(&c))
    {
        word.into_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    };
    quoted
}

fn launch_command(path: &Path) -> Command {
    #[cfg(target_os = "macos")]
    if let Some(bundle) = menu_bundle(path) {
        let mut command = Command::new("/usr/bin/open");
        command.arg("-g").arg(bundle);
        return command;
    }
    #[cfg_attr(windows, allow(unused_mut))]
    let mut command = Command::new(path);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

/// The menu outlives `ck`. An ordinary child on Windows gets every handle that
/// `ck` inherited, so a script that reads the output of `ck upgrade` through a
/// pipe would wait until somebody quits the menu.
#[cfg(windows)]
fn launch(path: &Path) -> Result<(), String> {
    subc_os::spawn_detached(path, &[])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(not(windows))]
fn launch(path: &Path) -> Result<(), String> {
    let mut command = launch_command(path);
    #[cfg(target_os = "linux")]
    desktop_session::prepare_launch(&mut command).map_err(|error| error.to_string())?;
    #[cfg(target_os = "macos")]
    if menu_bundle(path).is_some() {
        let output = command
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        return if output.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        };
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    // Setup can also run inside the long-lived terminal app. Reap the child
    // without holding up either that app or the CLI.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(unix)]
pub(super) fn menu_bundle(path: &Path) -> Option<&Path> {
    super::app_bundle::AppBundle::Menu.containing_bundle(path)
}

pub(crate) fn is_menu_program(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == components::platform_binary(MENU_BINARY).as_str())
}

/// The menu's program, if `path` is its place. The apps of several modules are
/// called `CortexKit.app`, too, and lie under `apps/`.
pub(crate) fn program_at_removal(path: &Path, bundle: bool) -> Option<PathBuf> {
    if bundle {
        if super::app_bundle::is_module_app(path) {
            return None;
        }
        let kind = super::app_bundle::AppBundle::Menu;
        let parent = path.parent()?;
        (path.file_name()? == kind.name()).then(|| kind.destination(parent))
    } else {
        is_menu_program(path).then(|| path.to_owned())
    }
}
