//! Making the installation's apps known to macOS.
//!
//! macOS asks the person before a program may reach computers in the home
//! network. It takes the name and the sentence in that window from the app, but
//! only from an app that it knows, and it doesn't look for apps below hidden
//! folders such as `~/.local`. Tried on macOS 27: of two such apps, the known one
//! asked as "Connected Devices" with its own sentence, the other one as
//! "ck-callosum" with a general one.

use crate::setup::{is_module_app, presentation, runtime::CommandRunner};
use std::{
    fs,
    path::{Path, PathBuf},
};

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Tell macOS about `app`. Without it, CortexKit works all the same and only
/// a name in a window is another one, so a failure goes to the log alone.
///
/// Only for the account's own installation: a test's home must not make its apps
/// known to the whole computer.
pub(in crate::setup) fn make_known<R: CommandRunner>(
    app: &Path,
    account_home: Option<&Path>,
    runner: &mut R,
) {
    let own =
        account_home.is_some_and(|home| app.starts_with(home.join(".local/share/cortexkit")));
    if !own || !app.is_dir() {
        return;
    }
    let args = ["-f".to_string(), app.to_string_lossy().into_owned()];
    let failed = match runner.run(LSREGISTER, &args) {
        Ok(result) if result.success => return,
        Ok(result) => result.explanation(),
        Err(error) => error,
    };
    presentation::log(format!(
        "macOS could not take in {}: {failed}",
        app.display()
    ));
}

/// The modules' apps below `<data>/apps/<module id>/`.
pub(in crate::setup) fn installed_module_apps(data: &Path) -> Vec<PathBuf> {
    let entries = |folder: &Path| {
        fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
    };
    let mut apps: Vec<_> = entries(&data.join("apps"))
        .flat_map(|module| entries(&module))
        .filter(|app| is_module_app(app) && app.is_dir())
        .collect();
    apps.sort();
    apps
}
