//! Tool replacement in a person's MCP apps.

mod discovery;
mod edits;
#[path = "../../subc-mcp/src/app_tool_groups.rs"]
pub mod groups;
mod receipt;

use groups::{Group, Replacement, ToolGroupApp};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub use discovery::{detect, Detection};
pub use receipt::{change, ChangeError};

pub const SETTINGS_MODULE: &str = "subc-mcp";

pub fn app_dir(app: &str, home: &Path, env: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let (variable, fallback) = match app {
        "claude-code" => ("CLAUDE_CONFIG_DIR", ".claude"),
        "codex" => ("CODEX_HOME", ".codex"),
        "cursor" => ("", ".cursor"),
        _ => return None,
    };
    Some(
        (!variable.is_empty())
            .then(|| env(variable))
            .flatten()
            .filter(|path| !path.is_empty())
            .map_or_else(|| home.join(fallback), PathBuf::from),
    )
}

pub fn user_home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

pub fn replace_file(app: &ToolGroupApp) -> io::Result<PathBuf> {
    let home = user_home()
        .ok_or_else(|| io::Error::other("CortexKit could not find your home folder."))?;
    let name = match app.replacement {
        Replacement::Deny { .. } => "settings.json",
        Replacement::ShellFeature => "config.toml",
        Replacement::None => {
            return Err(io::Error::other(
                "This app does not support tool replacement.",
            ))
        }
    };
    let dir = app_dir(app.name, &home, |name| std::env::var_os(name))
        .expect("replaceable app has a directory");
    if !dir.is_absolute() {
        return Err(io::Error::other(
            "Use a full path for the app's settings folder.",
        ));
    }
    Ok(dir.join(name))
}

pub fn settings_entry<'a>(
    effective: &'a serde_json::Value,
    app: &str,
) -> Option<(&'a str, &'a [serde_json::Value])> {
    let prefixed = format!("mcp:{app}");
    effective
        .get("harness")?
        .as_object()?
        .iter()
        .filter_map(|(name, value)| {
            let full = name.eq_ignore_ascii_case(&prefixed);
            if !full && !name.eq_ignore_ascii_case(app) {
                return None;
            }
            Some((
                full,
                name.as_str(),
                value.get("replace_groups")?.as_array()?.as_slice(),
            ))
        })
        .max_by_key(|(full, name, _)| (*full, *name))
        .map(|(_, name, groups)| (name, groups))
}

pub fn requested(effective: &serde_json::Value, app: &str) -> Vec<String> {
    settings_entry(effective, app).map_or_else(Vec::new, |(_, groups)| {
        groups
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

pub fn app_groups_disabled(app: &ToolGroupApp, path: &Path) -> io::Result<BTreeSet<Group>> {
    match read_settings_text(path)? {
        Some(contents) => edits::disabled(app, &contents),
        None => Ok(BTreeSet::new()),
    }
}

fn read_settings_text(path: &Path) -> io::Result<Option<String>> {
    let file = match subc_os::open_regular_nofollow(path) {
        Ok(file) => file,
        Err(subc_os::OpenRegularError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    const LIMIT: u64 = 1024 * 1024;
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::other("The app's settings file is too large."));
    }
    Ok(Some(text))
}
