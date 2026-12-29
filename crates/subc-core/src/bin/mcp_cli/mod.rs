use super::*;
use std::collections::BTreeSet;
use subc_core::mcp_apps::{
    self,
    groups::{self, Group, ToolGroupApp},
    ChangeError, SETTINGS_MODULE,
};

mod settings;

pub(super) const HELP: &str = "ck mcp — Tools in outside apps\n\nusage:\n  ck mcp [--json]\n  ck mcp replace <app> <group>[,<group>...] [--json]\n  ck mcp give-back <app> [<group>...] [--json]\n\nReplace switches a group to CortexKit's tools. Give-back restores the app's own tools.\nUse ck mcp to see which groups each app can replace.\n";
const RESTART: &str = "Start the app again to use the new tools.";
const FILES_NOTE: &str = "Undo and backups cover only changes made with CortexKit's file tools.";
const NOTHING: &str = "There are no tool groups to give back.";
const BOTH: &str = "The app can have both sets of tools. Run the same command again to finish.";
const GROUPS: [Group; 3] = [Group::Files, Group::Commands, Group::Search];

#[derive(Debug)]
pub(super) enum Action {
    List,
    Change {
        app: &'static ToolGroupApp,
        groups: BTreeSet<Group>,
        replace: bool,
    },
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    let words = tail
        .iter()
        .map(|arg| arg.to_str().ok_or_else(|| CkError::Usage(HELP.into())))
        .collect::<Result<Vec<_>, _>>()?;
    if words
        .iter()
        .any(|word| matches!(*word, "help" | "-h" | "--help"))
    {
        return Ok(Command::Help(HELP.into()));
    }
    let action = match words.as_slice() {
        [] => Action::List,
        [verb @ ("replace" | "give-back"), name, items @ ..] => {
            let replace = *verb == "replace";
            let app = groups::APPS
                .iter()
                .find(|app| app.name == *name)
                .ok_or_else(|| no_app(name))?;
            if !GROUPS.iter().any(|group| app.supports(*group)) {
                return Err(no_app(name));
            }
            let groups = if items.is_empty() && !replace {
                BTreeSet::new()
            } else {
                if items.is_empty() || replace && items.len() != 1 {
                    return Err(CkError::Usage(HELP.into()));
                }
                items.iter().flat_map(|item| item.split(',')).map(|name| {
                    Group::parse(name).filter(|group| app.supports(*group)).ok_or_else(|| CkError::Usage(format!("{} cannot replace the {name} group. Run ck mcp to see its groups.", app.name)))
                }).collect::<Result<BTreeSet<_>, _>>()?
            };
            if app.coupled(cfg!(windows))
                && groups.contains(&Group::Commands) != groups.contains(&Group::Search)
            {
                return Err(CkError::Usage(format!(
                    "Use commands and search together for {}.",
                    app.name
                )));
            }
            Action::Change {
                app,
                groups,
                replace,
            }
        }
        _ => return Err(CkError::Usage(HELP.into())),
    };
    Ok(Command::Mcp(action))
}

fn no_app(app: &str) -> CkError {
    CkError::Usage(format!("You cannot replace tool groups for {app}. Run ck mcp to see which apps support replacement."))
}

pub(super) async fn run(
    action: Action,
    connection: Option<&Path>,
    output: JsonOutput,
) -> Result<(), CkError> {
    match action {
        Action::List => list(connection, output).await,
        Action::Change {
            app,
            groups,
            replace,
        } => {
            let mut client =
                CkClient::connect_config_local(discover_connection_file(connection)?).await?;
            if replace {
                required_app_state(&mut client, app).await?;
            }
            let view = settings::read(&mut client).await?;
            let groups = if groups.is_empty() {
                let requested = mcp_apps::requested(&view.effective, app.name);
                groups::resolve(Some(app), &requested, cfg!(windows)).0
            } else {
                groups
            };
            if groups.is_empty() {
                if output.enabled {
                    return output.print(&json!({"app": app.name, "groups": [], "restart_required": false, "message": NOTHING}));
                }
                println!("{NOTHING}");
                return Ok(());
            }
            let path = mcp_apps::replace_file(app)
                .map_err(|why| refused("mcp_app_settings", why.to_string()))?;
            let receipts =
                subc_daemon::daemon_config::default_data_home().join("cortexkit/mcp-receipts");
            let files =
                settings::update(&view.effective, app, &groups, replace).contains(&Group::Files);
            let verb = if replace { "replace" } else { "give-back" };
            let group_names = names(&groups);
            let repair = format!("ck mcp {verb} {} {}", app.name, group_names.join(","));
            mcp_apps::change(app, &path, &receipts, &groups, replace, || async {
                settings::change(&mut client, view, app, &groups, replace).await?;
                if replace && app.reloads_settings {
                    // The app could have started while the person was approving
                    // the settings. Leave its tools alone if it did.
                    if let Err(why) = require_idle(app, live_apps(&mut client).await.as_ref()) {
                        return Err(refused(
                            "mcp_both_tool_sets",
                            format!("CortexKit changed its settings. {why} Run {repair} again."),
                        ));
                    }
                }
                Ok(())
            })
            .await
            .map_err(|error| match error {
                ChangeError::App(why) => refused("mcp_app_settings", why.to_string()),
                ChangeError::Settings(why) => why,
                ChangeError::AppAfterSettings(why) => {
                    refused("mcp_both_tool_sets", format!("{why} {BOTH} Run {repair}."))
                }
                ChangeError::SettingsAfterApp(why @ CkError::OutcomeUnknown { .. }) => why,
                ChangeError::SettingsAfterApp(why) => {
                    refused("mcp_both_tool_sets", format!("{why} {BOTH} Run {repair}."))
                }
                ChangeError::Receipt(why) => refused(
                    "mcp_receipt",
                    format!("{why} Run {repair} again to check the change."),
                ),
            })?;
            if output.enabled {
                output.print(&change_value(app.name, &group_names, files))
            } else {
                if replace {
                    println!(
                        "{} is set to use CortexKit's tools for: {}.",
                        app.name,
                        group_names.join(", ")
                    );
                } else {
                    println!(
                        "{} is set to use its own tools for: {}.",
                        app.name,
                        group_names.join(", ")
                    );
                }
                println!("{RESTART}");
                if files {
                    println!("{FILES_NOTE}");
                }
                Ok(())
            }
        }
    }
}

fn change_value(app: &str, groups: &[&str], files: bool) -> Value {
    let mut value =
        json!({"app": app, "groups": groups, "restart_required": true, "message": RESTART});
    if files {
        value["files_notice"] = json!(FILES_NOTE);
    }
    value
}

async fn live_apps(client: &mut CkClient) -> Option<BTreeSet<String>> {
    let value = client
        .rpc_value(ClientControlRequest::SupervisorHealthProbe {
            module_id: SETTINGS_MODULE.into(),
        })
        .await
        .ok()?;
    Some(
        value
            .pointer("/metrics/outside_apps")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    )
}

fn require_idle(app: &ToolGroupApp, live: Option<&BTreeSet<String>>) -> Result<(), CkError> {
    if !app.reloads_settings {
        return Ok(());
    }
    match live {
        Some(live) if live.contains(app.name) => Err(refused(
            "mcp_app_is_running",
            format!("Close {} first: a running window would lose its own tools at once and get CortexKit's only after a restart.", app.display_name),
        )),
        Some(_) => Ok(()),
        None => Err(refused(
            "mcp_app_activity_unknown",
            format!("CortexKit could not tell whether {} is running. Check the MCP gateway and try again.", app.display_name),
        )),
    }
}

async fn required_app_state(client: &mut CkClient, app: &ToolGroupApp) -> Result<(), CkError> {
    let active = live_apps(client).await;
    require_idle(app, active.as_ref())?;
    if active.is_some_and(|apps| apps.contains(app.name))
        || mcp_apps::detect(app.name, env::current_dir().ok().as_deref()).configured == Some(true)
    {
        return Ok(());
    }
    Err(refused(
        "mcp_app_not_connected",
        format!(
            "Connect {} to CortexKit's MCP gateway with --harness {}{}.",
            app.display_name,
            app.name,
            if app.reloads_settings {
                ", close the app and try again"
            } else {
                ", or start the connected app and try again"
            }
        ),
    ))
}

async fn list(connection: Option<&Path>, output: JsonOutput) -> Result<(), CkError> {
    let (active, effective) = if let Ok(resolved) = discover_connection_file(connection) {
        if let Ok(mut client) = CkClient::connect_config_local(resolved).await {
            (
                live_apps(&mut client).await,
                settings::read(&mut client)
                    .await
                    .ok()
                    .map(|view| view.effective),
            )
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let cwd = env::current_dir().ok();
    let apps: BTreeSet<&str> = groups::APPS
        .iter()
        .map(|app| app.name)
        .chain(["opencode", "pi"])
        .chain(active.iter().flatten().map(String::as_str))
        .filter(|app| !app.is_empty())
        .collect();
    let mut entries = Vec::new();
    for app in apps {
        let detection = mcp_apps::detect(app, cwd.as_deref());
        let connected = active.as_ref().is_some_and(|active| active.contains(app))
            || detection.configured == Some(true);
        if !detection.installed && !connected {
            continue;
        }
        let connection = if connected {
            "connected"
        } else if detection.configured == Some(false) && active.is_some() {
            "not connected"
        } else {
            "can't tell"
        };
        let row = groups::for_harness(app);
        let requested = effective
            .as_ref()
            .map(|view| mcp_apps::requested(view, app));
        let replaced = requested
            .as_ref()
            .map(|groups| groups::resolve(row, groups, cfg!(windows)).0);
        let native = row
            .filter(|app| GROUPS.iter().any(|group| app.supports(*group)))
            .and_then(|app| {
                mcp_apps::replace_file(app)
                    .ok()
                    .and_then(|path| mcp_apps::app_groups_disabled(app, &path).ok())
            });
        let group_rows = listed_groups(row, replaced.as_ref(), native.as_ref());
        if !output.enabled {
            println!("{}: {connection}", terminal_safe_string(app));
            for group in &group_rows {
                let owner_words = match group.owner {
                    "app" => "app's tools",
                    "cortexkit" => "CortexKit's tools",
                    "both" => "both sets of tools",
                    "neither" => "neither set of tools",
                    _ => "can't tell",
                };
                let can_replace = if group.with.is_some() {
                    "replace commands and search together"
                } else if group.replaceable {
                    "can replace"
                } else {
                    "cannot replace"
                };
                println!("  {}: {owner_words}; {can_replace}", group.name);
            }
        }
        entries.push(json!({"app": app, "installed": detection.installed, "connection": connection, "groups": group_rows}));
    }
    if output.enabled {
        output.print(&json!({"entries": entries}))
    } else {
        if entries.is_empty() {
            println!("CortexKit found no outside apps.");
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct ListedGroup {
    name: &'static str,
    owner: &'static str,
    replaceable: bool,
    with: Option<&'static str>,
}

fn listed_groups(
    app: Option<&ToolGroupApp>,
    replaced: Option<&BTreeSet<Group>>,
    native_disabled: Option<&BTreeSet<Group>>,
) -> [ListedGroup; 3] {
    GROUPS.map(|group| {
        let replaceable = app.is_some_and(|app| app.supports(group));
        let coupled = app.is_some_and(|app| app.coupled(cfg!(windows)));
        let owner = match (
            replaced.map(|set| set.contains(&group)),
            native_disabled.map(|set| set.contains(&group)),
        ) {
            (_, _) if !replaceable => "app",
            (Some(true), Some(true)) => "cortexkit",
            (Some(true), Some(false)) => "both",
            (Some(false), Some(true)) => "neither",
            (Some(false), Some(false)) => "app",
            _ => "unknown",
        };
        let with = match (coupled, group) {
            (true, Group::Commands) => Some(Group::Search.name()),
            (true, Group::Search) => Some(Group::Commands.name()),
            _ => None,
        };
        ListedGroup {
            name: group.name(),
            owner,
            replaceable,
            with,
        }
    })
}

fn names(groups: &BTreeSet<Group>) -> Vec<&'static str> {
    groups.iter().map(|group| group.name()).collect()
}

fn refused(code: &str, message: String) -> CkError {
    CkError::Rejected {
        code: Some(code.into()),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> Result<Command, CkError> {
        parse(
            &args
                .iter()
                .map(|word| OsString::from(*word))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn mcp_command_rejects_an_unsupported_app_group_or_half_pair() {
        for args in [
            ["replace", "codex", "commands"],
            ["give-back", "codex", "search"],
            ["replace", "codex", "files"],
            ["replace", "cursor", "files"],
        ] {
            assert!(matches!(command(&args), Err(CkError::Usage(_))));
        }
        assert!(command(&["replace", "codex", "commands,search"]).is_ok());
        assert_eq!(
            command(&["replace", "claude-code", "commands"]).is_ok(),
            cfg!(windows)
        );
        assert!(command(&["give-back", "claude-code"]).is_ok());
    }

    #[test]
    fn mcp_replace_requires_an_idle_gateway_session_for_live_reloading_apps() {
        let claude = groups::for_harness("claude-code").unwrap();
        let codex = groups::for_harness("codex").unwrap();
        let live = ["claude-code".into(), "codex".into()].into();
        let error = require_idle(claude, Some(&live)).unwrap_err();
        assert!(
            matches!(error, CkError::Rejected { code: Some(ref code), .. } if code == "mcp_app_is_running")
        );
        assert!(require_idle(claude, None).is_err());
        assert!(require_idle(claude, Some(&BTreeSet::new())).is_ok());
        assert!(require_idle(codex, Some(&live)).is_ok());
    }

    #[test]
    fn mcp_change_json_matches_the_recorded_samples() {
        for (verb, files, sample) in [
            (
                "replace",
                true,
                include_str!("../../../../../vectors/ck-mcp-v1/replace.json"),
            ),
            (
                "give-back",
                false,
                include_str!("../../../../../vectors/ck-mcp-v1/give-back.json"),
            ),
        ] {
            let command = command(&[verb, "claude-code", "files"]).unwrap();
            let expected: Value = serde_json::from_str(sample).unwrap();
            for ckni in [false, true] {
                let output = JsonOutput::for_command(&command, true, ckni).unwrap();
                assert_eq!(
                    output.value(&change_value("claude-code", &["files"], files)),
                    expected
                );
            }
        }
    }

    #[test]
    fn mcp_list_json_matches_the_recorded_sample() {
        let app = groups::for_harness("codex");
        let shell = [Group::Commands, Group::Search].into();
        let groups = listed_groups(app, Some(&shell), Some(&shell));
        let list = json!({"entries": [{"app": "codex", "installed": true, "connection": "connected", "groups": groups}]});
        let output = JsonOutput::for_command(&command(&[]).unwrap(), true, false).unwrap();
        let expected = serde_json::from_str::<Value>(include_str!(
            "../../../../../vectors/ck-mcp-v1/apps.json"
        ))
        .unwrap();
        assert_eq!(output.value(&list), expected);
    }
}
