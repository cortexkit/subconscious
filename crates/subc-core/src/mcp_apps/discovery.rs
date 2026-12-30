use super::{app_dir, read_settings_text, user_home};
use serde_json::Value;
use std::{env, path::Path};
use toml_edit::Item;

#[derive(Default)]
pub struct Detection {
    pub installed: bool,
    pub configured: Option<bool>,
}

pub fn detect(app: &str, cwd: Option<&Path>) -> Detection {
    let executables: &[&str] = match app {
        "claude-code" => &["claude"],
        "codex" => &["codex"],
        "cursor" => &["cursor", "cursor-agent"],
        "opencode" => &["opencode"],
        "pi" => &["pi"],
        _ => return Detection::default(),
    };
    let mut installed = env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            executables.iter().any(|exe| {
                dir.join(exe).is_file()
                    || cfg!(windows)
                        && ["exe", "cmd", "bat"]
                            .iter()
                            .any(|ext| dir.join(format!("{exe}.{ext}")).is_file())
            })
        })
    });
    if cfg!(target_os = "macos") {
        installed |= match app {
            "cursor" => Path::new("/Applications/Cursor.app").is_dir(),
            "codex" => Path::new("/Applications/Codex.app").is_dir(),
            _ => false,
        };
    }
    let Some(home) = user_home() else {
        return Detection {
            installed,
            configured: None,
        };
    };
    let Some(dir) = app_dir(app, &home, |name| env::var_os(name)) else {
        return Detection {
            installed,
            configured: None,
        };
    };
    installed |= dir.is_dir();
    let mut checks = Vec::new();
    match app {
        "claude-code" => {
            let user = if env::var_os("CLAUDE_CONFIG_DIR").is_some_and(|dir| !dir.is_empty()) {
                dir.join(".claude.json")
            } else {
                home.join(".claude.json")
            };
            checks.push(json_file(&user, |config| {
                json_bridge(config.get("mcpServers"), app)
                    || cwd.is_some_and(|cwd| {
                        cwd.ancestors().any(|root| {
                            json_bridge(
                                config
                                    .get("projects")
                                    .and_then(|projects| {
                                        projects.get(root.to_string_lossy().as_ref())
                                    })
                                    .and_then(|entry| entry.get("mcpServers")),
                                app,
                            )
                        })
                    })
            }));
            if let Some(cwd) = cwd {
                for root in cwd.ancestors() {
                    checks.push(json_file(&root.join(".mcp.json"), |config| {
                        json_bridge(config.get("mcpServers"), app)
                    }));
                }
            }
        }
        "codex" => {
            checks.push(codex_file(&dir.join("config.toml")));
            if let Some(cwd) = cwd {
                for root in cwd.ancestors() {
                    checks.push(codex_file(&root.join(".codex/config.toml")));
                }
            }
        }
        "cursor" => {
            checks.push(json_file(&dir.join("mcp.json"), |config| {
                json_bridge(config.get("mcpServers"), app)
            }));
            if let Some(cwd) = cwd {
                for root in cwd.ancestors() {
                    checks.push(json_file(&root.join(".cursor/mcp.json"), |config| {
                        json_bridge(config.get("mcpServers"), app)
                    }));
                }
            }
        }
        _ => (),
    }
    let configured = if checks.contains(&Some(true)) {
        Some(true)
    } else if checks.is_empty() || checks.contains(&None) {
        None
    } else {
        Some(false)
    };
    Detection {
        installed,
        configured,
    }
}

fn json_file(path: &Path, inspect: impl FnOnce(Value) -> bool) -> Option<bool> {
    match read_settings_text(path) {
        Ok(Some(text)) => {
            let json = subc_jsonc::jsonc_to_json(&text).ok()?;
            Some(inspect(serde_json::from_str(&json).ok()?))
        }
        Ok(None) => Some(false),
        Err(_) => None,
    }
}

fn json_bridge(servers: Option<&Value>, app: &str) -> bool {
    servers.and_then(Value::as_object).is_some_and(|servers| {
        servers.values().any(|server| {
            server.get("enabled").and_then(Value::as_bool) != Some(false)
                && server.get("disabled").and_then(Value::as_bool) != Some(true)
                && gateway_command(
                    server.get("command").and_then(Value::as_str),
                    server
                        .get("args")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str),
                    app,
                )
        })
    })
}

fn codex_file(path: &Path) -> Option<bool> {
    match read_settings_text(path) {
        Ok(Some(text)) => {
            let settings: toml_edit::DocumentMut = text.parse().ok()?;
            let servers = settings.get("mcp_servers").and_then(Item::as_table_like);
            Some(servers.is_some_and(|servers| {
                servers.iter().any(|(_, server)| {
                    let Some(server) = server.as_table_like() else {
                        return false;
                    };
                    server.get("enabled").and_then(Item::as_bool) != Some(false)
                        && gateway_command(
                            server.get("command").and_then(Item::as_str),
                            server
                                .get("args")
                                .and_then(Item::as_array)
                                .into_iter()
                                .flat_map(|args| args.iter())
                                .filter_map(toml_edit::Value::as_str),
                            "codex",
                        )
                })
            }))
        }
        Ok(None) => Some(false),
        Err(_) => None,
    }
}

fn gateway_command<'a>(
    command: Option<&str>,
    args: impl Iterator<Item = &'a str>,
    app: &str,
) -> bool {
    let Some(leaf) = command.and_then(|path| path.rsplit(['/', '\\']).next()) else {
        return false;
    };
    let command = leaf.to_ascii_lowercase();
    let command = command.strip_suffix(".exe").unwrap_or(&command);
    let words: Vec<_> = args.collect();
    match command {
        "ck" if words.starts_with(&["subc-mcp", "shim"]) => (),
        "ck-subc-mcp" if words.first() == Some(&"shim") => (),
        _ => return false,
    }
    // Replacement applies to sessions using the app's harness settings. A
    // generic entry would still hide the groups after the app gives them up.
    super::groups::for_harness(app).is_none_or(|app| {
        words
            .windows(2)
            .any(|pair| pair[0] == "--harness" && super::groups::for_harness(pair[1]) == Some(app))
    })
}
