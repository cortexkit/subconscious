//! Making the installation's apps known to macOS.
//!
//! macOS asks the person before a program may reach computers in the home
//! network. It takes the name and the sentence in that window from the app, but
//! only from an app that it knows, and it doesn't look for apps below hidden
//! folders such as `~/.local`. Tried on macOS 27: of two such apps, the known one
//! asked as "Connected Devices" with its own sentence, the other one as
//! "ck-callosum" with a general one.

use super::AppBundle;
use crate::setup::{file_modes, is_module_app, presentation, runtime::CommandRunner};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Tell macOS about `app`. Without it, CortexKit works all the same and only
/// a name in a window is another one, so a failure goes to the log alone.
///
/// Only for the account's own installation: a test's home must not make its apps
/// known to the whole computer. Returns whether macOS has taken it in.
pub(in crate::setup) fn make_known<R: CommandRunner>(
    app: &Path,
    account_home: Option<&Path>,
    runner: &mut R,
) -> bool {
    let own = account_home.is_some_and(|home| app.starts_with(home.join(".local/share/cortexkit")));
    if !own || !app.is_dir() {
        return false;
    }
    let args = ["-f".to_string(), app.to_string_lossy().into_owned()];
    let failed = match runner.run(LSREGISTER, &args) {
        Ok(result) if result.success => return true,
        Ok(result) => result.explanation(),
        Err(error) => error,
    };
    presentation::log(format!(
        "macOS could not take in {}: {failed}",
        app.display()
    ));
    false
}

/// Introduce the installed apps that this `ck` hasn't introduced yet. An older
/// `ck` that makes an update knows nothing of this, and it is `ck` itself that
/// comes last in an update. So the clean-up looks, which the service starts every
/// ten minutes: the names are right soon after the update, without another one.
#[cfg(target_os = "macos")]
pub(crate) fn introduce_new(data: &Path) {
    let cache = crate::setup::UpdateCache::from_environment();
    let Some(memory) = cache.beside("known-apps.json") else {
        return;
    };
    let account_home = subc_os::real_user_home_dir().ok();
    introduce(
        data,
        &memory,
        account_home.as_deref(),
        &mut crate::setup::runtime::SystemCommandRunner,
    );
}

/// `memory` names each introduced app with the digest of its `Info.plist`, which
/// holds what macOS shows and is another one in each version.
fn introduce<R: CommandRunner>(
    data: &Path,
    memory: &Path,
    account_home: Option<&Path>,
    runner: &mut R,
) {
    let before: BTreeMap<String, String> = fs::read(memory)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut known = BTreeMap::new();
    for app in installed(data) {
        let Ok(info) = fs::read(app.join("Contents/Info.plist")) else {
            continue;
        };
        let digest = format!("{:x}", Sha256::digest(info));
        let name = app.to_string_lossy().into_owned();
        if before.get(&name) == Some(&digest) || make_known(&app, account_home, runner) {
            known.insert(name, digest);
        }
    }
    if known == before {
        return;
    }
    let kept = memory
        .parent()
        .ok_or_else(|| "the memory has no folder".to_owned())
        .and_then(|folder| file_modes::ensure_owned_directory(folder, 0o700))
        .and_then(|()| serde_json::to_vec(&known).map_err(|error| error.to_string()))
        .and_then(|bytes| file_modes::write_atomic(memory, &bytes, 0o600, 0o600));
    if let Err(error) = kept {
        // Then the next clean-up introduces them once more, which does no harm.
        tracing::debug!(%error, "could not remember the apps that macOS knows");
    }
}

/// The menu app and the modules' apps, below `data`.
pub(in crate::setup) fn installed(data: &Path) -> Vec<PathBuf> {
    let menu = data.join("bin").join(AppBundle::Menu.name());
    menu.is_dir()
        .then_some(menu)
        .into_iter()
        .chain(module_apps(data))
        .collect()
}

/// The modules' apps below `<data>/apps/<module id>/`.
fn module_apps(data: &Path) -> Vec<PathBuf> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::runtime::CommandResult;

    #[derive(Default)]
    struct Macos {
        refuses: bool,
        introduced: Vec<String>,
    }

    impl CommandRunner for Macos {
        fn run(&mut self, program: &str, args: &[String]) -> Result<CommandResult, String> {
            assert_eq!(program, LSREGISTER);
            self.introduced.push(args[1].clone());
            Ok(CommandResult {
                success: !self.refuses,
                ..Default::default()
            })
        }
    }

    #[test]
    fn an_app_that_an_older_ck_placed_is_introduced_once_for_each_version() {
        let home = cortexkit_test_support::ScratchDir::new("apps-introduced");
        let data = home.join(".local/share/cortexkit");
        let memory = home.join(".cache/cortexkit/known-apps.json");
        let app = data.join("apps/callosum/Connected Devices.app");
        let place = |version: &str| {
            fs::create_dir_all(app.join("Contents")).unwrap();
            fs::write(app.join("Contents/Info.plist"), version).unwrap();
        };
        let look = |refuses, account_home: &Path| {
            let mut macos = Macos {
                refuses,
                ..Macos::default()
            };
            introduce(&data, &memory, Some(account_home), &mut macos);
            macos.introduced
        };
        let named = [app.to_str().unwrap().to_owned()];
        assert!(look(false, home.path()).is_empty(), "no app is there yet");
        place("1");
        assert!(look(false, Path::new("/Users/ada")).is_empty());
        assert_eq!(look(true, home.path()), named);
        assert_eq!(look(false, home.path()), named, "macOS refused it before");
        assert!(look(false, home.path()).is_empty());
        place("2");
        assert_eq!(look(false, home.path()), named);
        assert!(look(false, home.path()).is_empty());
    }
}
