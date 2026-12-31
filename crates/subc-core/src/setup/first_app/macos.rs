//! Finding and opening Alfonso on macOS, where `ck` opens the bundle itself.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use super::{App, Running};
use crate::setup::desktop::Place;

const OPEN_LIMIT: Duration = Duration::from_secs(30);

/// This account's bundle, as recorded by Setup.
pub struct MacApp {
    bundle: PathBuf,
}

impl MacApp {
    pub fn installed() -> Result<Self, String> {
        let root = crate::setup::data_directory()?;
        let place = Place::installed_at(&root.join("installer-manifest.json"))?;
        Ok(Self {
            bundle: place.folder().to_owned(),
        })
    }
}

impl App for MacApp {
    fn running(&mut self) -> Running {
        // The system reports programs under their real paths.
        let installed = self.bundle.canonicalize().ok();
        // Tests must not see an Alfonso that the person has open.
        #[cfg(feature = "test-support")]
        let within = std::env::var_os("CK_TEST_MACOS_APPS_UNDER")
            .and_then(|folder| PathBuf::from(folder).canonicalize().ok());
        let copies = subc_os::socket_peer::running_programs()
            .unwrap_or_default()
            .into_iter()
            .filter(|_program| {
                #[cfg(feature = "test-support")]
                return within
                    .as_ref()
                    .is_none_or(|folder| _program.starts_with(folder));
                #[cfg(not(feature = "test-support"))]
                true
            })
            .filter_map(|program| {
                let bundle = main_bundle(&program)?;
                is_alfonso(bundle).then(|| bundle.to_owned())
            })
            .collect::<Vec<_>>();
        if copies.iter().any(|copy| Some(copy) != installed.as_ref()) {
            Running::Elsewhere
        } else if copies.is_empty() {
            Running::No
        } else {
            Running::Installed
        }
    }

    fn check(&self) -> fn(&Path) -> Result<(), String> {
        |bundle| {
            #[cfg(feature = "test-support")]
            if let (Ok(requirement), Ok(floor)) = (
                std::env::var("CK_TEST_MACOS_APP_REQUIREMENT"),
                std::env::var("CK_TEST_MACOS_APP_FLOOR"),
            ) {
                let floor = floor.parse().map_err(|_| "invalid test floor")?;
                return subc_daemon::operator_apps::check_installed_bundle(
                    bundle,
                    &requirement,
                    &floor,
                );
            }
            subc_daemon::operator_apps::check_installed_release(bundle)
        }
    }

    fn open(&mut self) -> Result<(), String> {
        let program = "/usr/bin/open";
        // Tests must not open an app on the computer that runs them.
        #[cfg(feature = "test-support")]
        let test_program = std::env::var("CK_TEST_MACOS_OPEN");
        #[cfg(feature = "test-support")]
        let program = test_program.as_deref().unwrap_or(program);
        // A path opens this bundle. A name or identifier could open another.
        let mut child = Command::new(program)
            .arg(&self.bundle)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        let deadline = Instant::now() + OPEN_LIMIT;
        loop {
            match child.try_wait().map_err(|error| error.to_string())? {
                Some(status) if status.success() => return Ok(()),
                Some(status) => return Err(format!("the system could not open it ({status})")),
                None if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("the system did not open it in time".into());
                }
            }
        }
    }
}

/// The bundle whose main programs folder holds `program`.
fn main_bundle(program: &Path) -> Option<&Path> {
    let bundle = program.parent()?.parent()?.parent()?;
    (program.parent()?.ends_with("Contents/MacOS")
        && bundle
            .extension()
            .is_some_and(|extension| extension == "app"))
    .then_some(bundle)
}

fn is_alfonso(bundle: &Path) -> bool {
    plist::Value::from_file(bundle.join("Contents/Info.plist"))
        .ok()
        .and_then(|info| {
            info.as_dictionary()?
                .get("CFBundleIdentifier")?
                .as_string()
                .map(|id| id == subc_daemon::operator_apps::COMPILED_APP.macos_bundle_id)
        })
        .unwrap_or(false)
}
