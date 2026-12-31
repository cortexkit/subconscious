//! What still uses the app's files: the app itself, which holds a lock, and its
//! helper programs, which are found by their paths.

use std::path::{Path, PathBuf};

use subc_os::RunningProgram;

use super::{
    super::{
        app_lock::{self, AppLock, Refused},
        desktop::{self, Place},
    },
    StillWaiting,
};

/// Whether the app runs. A lock that says nothing counts as no.
pub fn app_is_running() -> bool {
    app_lock::look() == Err(Refused::Running)
}

/// Why the app can't be replaced right now, if something is in the way.
pub(in crate::setup) fn in_the_way(place: &Place) -> Option<StillWaiting> {
    match app_lock::look() {
        Err(refused) => Some(refused.into()),
        Ok(()) => helper_runs(place).then_some(StillWaiting::AppRunning),
    }
}

/// Take the app's lock to replace its files, unless something may use them.
pub(in crate::setup) fn take_app(place: &Place) -> Result<AppLock, StillWaiting> {
    let lock = AppLock::take()?;
    if helper_runs(place) {
        return Err(StillWaiting::AppRunning);
    }
    Ok(lock)
}

impl From<Refused> for StillWaiting {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Running => Self::AppRunning,
            Refused::Unknown(cause) => Self::AppStateUnknown(cause),
        }
    }
}

/// Whether a program other than the menu launcher still runs from the app's
/// folder. If the system can't list processes, assume a helper is still using it.
fn helper_runs(place: &Place) -> bool {
    match subc_os::running_programs() {
        Ok(programs) => any_runs(&programs, &real(place.folder())),
        Err(error) => {
            super::super::presentation::log(format!(
                "could not list the running programs: {error}"
            ));
            true
        }
    }
}

/// The path as the system reports it for a running program.
fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// The launcher waits for placement when it asks the service to open Alfonso.
/// Ignore only its exact installed path; a name alone doesn't prove it's safe.
pub(super) fn any_runs(programs: &[RunningProgram], folder: &Path) -> bool {
    let launcher = desktop::LAUNCHER.map(|name| folder.join(name));
    programs.iter().any(|program| match &program.path {
        Some(path) => {
            let path = real(path);
            path.starts_with(folder) && launcher.as_ref() != Some(&path)
        }
        None => desktop::helper_names().any(|name| program.is_named(name)),
    })
}
