use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
};

use serde_json::Value;

use super::{
    entries::{self, App},
    protocol,
    work::app_name,
};

pub(super) fn project_folders() -> BTreeSet<PathBuf> {
    let Some(home) = crate::mcp_apps::user_home() else {
        return BTreeSet::new();
    };
    let Ok(cwd) = std::env::current_dir() else {
        return BTreeSet::new();
    };
    let mut roots = BTreeSet::new();
    for folder in cwd.ancestors() {
        if folder == home || folder.parent().is_none() {
            break;
        }
        roots.insert(folder.to_owned());
        if folder.join(".git").exists() {
            break;
        }
    }
    roots
}

pub(super) fn running_folders(
    inventory: &protocol::Inventory,
) -> impl Iterator<Item = PathBuf> + '_ {
    inventory
        .apps
        .iter()
        .filter(|row| row.app().is_some())
        .flat_map(|row| row.running.iter().flatten())
        .filter_map(|run| run.folder.as_deref().map(PathBuf::from))
}

pub(super) fn project_plugins(folders: impl IntoIterator<Item = PathBuf>) -> BTreeSet<String> {
    let mut lines = BTreeSet::new();
    for folder in folders.into_iter().filter(|path| path.is_absolute()) {
        for (app, relative, member) in [
            (App::OpenCode, "opencode.jsonc", "plugins"),
            (App::OpenCode, "opencode.json", "plugins"),
            (App::OpenCode, "opencode.jsonc", "plugin"),
            (App::OpenCode, "opencode.json", "plugin"),
            (App::OpenCode, ".opencode/opencode.jsonc", "plugins"),
            (App::OpenCode, ".opencode/opencode.json", "plugins"),
            (App::OpenCode, ".opencode/opencode.jsonc", "plugin"),
            (App::OpenCode, ".opencode/opencode.json", "plugin"),
            (App::Pi, ".pi/settings.json", "packages"),
        ] {
            let file = folder.join(relative);
            if let Ok(Some(bytes)) = entries::read(&file) {
                for line in entries::old_plugin_lines(app, &bytes, member) {
                    lines.insert(format!("{}, line {line}, also loads an old CortexKit plugin. `ck` doesn't change files in a project. Remove the line, or chats in this project have both.", clean_path(&file)));
                }
            }
        }
    }
    lines
}

pub(super) fn open_code_one(settings_dir: &Path) -> bool {
    ["opencode.jsonc", "opencode.json", "tui.jsonc", "tui.json"]
        .into_iter()
        .any(|file| match entries::read(&settings_dir.join(file)) {
            Ok(Some(bytes)) => {
                !entries::old_plugin_lines(App::OpenCode, &bytes, "plugin").is_empty()
            }
            Ok(None) => false,
            Err(_) => true,
        })
}

pub(super) fn oh_my_pi(home: &Path, env: impl Fn(&str) -> Option<OsString>) -> bool {
    let profile = env("OMP_PROFILE")
        .or_else(|| env("PI_PROFILE"))
        .and_then(|value| value.into_string().ok());
    let profile = profile.as_deref().map(str::trim).filter(|name| {
        *name != "default"
            && name.len() <= 64
            && name
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name.bytes().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
            })
    });
    let value = |name| {
        env(name)
            .and_then(|value| value.into_string().ok())
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    // OMP's named profiles stay under the profile root even if the agent
    // directory has been set by the shell or inherited from a Pi process.
    let in_profile = |parent: PathBuf| {
        profile.map_or(parent.clone(), |profile| {
            parent.join("profiles").join(profile)
        })
    };
    let config = in_profile(home.join(value("PI_CONFIG_DIR").unwrap_or_else(|| ".omp".into())));
    let xdg = (cfg!(unix) && (profile.is_some() || value("PI_CODING_AGENT_DIR").is_none()))
        .then(|| value("XDG_DATA_HOME"))
        .flatten()
        .map(|root| in_profile(PathBuf::from(root).join("omp")))
        .filter(|candidate| candidate.exists());
    let lock = xdg
        .as_ref()
        .unwrap_or(&config)
        .join("plugins/omp-plugins.lock.json");
    let bytes = match entries::read(&lock) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return false,
        Err(_) => return true,
    };
    let Ok(lock) = serde_json::from_slice::<Value>(&bytes) else {
        return true;
    };
    let Some(plugins) = lock["plugins"].as_object() else {
        return true;
    };
    ["@cortexkit/pi-magic-context", "@cortexkit/aft-pi"]
        .into_iter()
        .any(|id| {
            plugins
                .get(id)
                .is_some_and(|plugin| plugin["enabled"] != false)
        })
}

pub(super) fn clean_path(path: &Path) -> String {
    if let Some(home) = crate::mcp_apps::user_home() {
        if let Ok(short) = path.strip_prefix(home) {
            return protocol::terminal_name(&Path::new("~").join(short).to_string_lossy());
        }
    }
    protocol::terminal_name(&path.to_string_lossy())
}

pub(super) fn running_folder(app: App, folder: &str) -> String {
    format!("{} in {}", app_name(app), clean_path(Path::new(folder)))
}
