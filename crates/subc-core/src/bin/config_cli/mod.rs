use super::*;
use subc_control::config::ConfigControlRequest as Request;

mod approve_program;
mod approvers;
mod fleet;
mod plan;
mod protect;
mod result;
mod show;
mod status;

// The daemon bounds config.plan to 25 seconds; allow time for the reply to arrive.
const PLAN_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

const RESTART_HINT: &str =
    "The change counts after a restart. Run `ck stack restart` to restart CortexKit and its parts.";

pub(super) const HELP: &str = "ck config — CortexKit's settings and who may change them\n\nusage:\n  ck config protect on|off\n  ck config status|plan|stamp|unstamp|history\n  ck config approvers [--json]\n  ck config approvers allow|remove <id or name> [--json]\n  ck config approvers start-anew [--json]\n  ck config show <module>\n  ck config fleet [<module>]\n  ck config apply <digest>\n  ck config approve-program <module> [--json]\n  ck config revert <digest>\n  ck config rollback <generation>\n  ck config place-program <module> <path> <sha256> [<manifest-json>]\n\nWith settings protection on, a changed settings file or program counts only\nafter you have approved it. Protect turns that on or off, and asks whether\nit's you when it turns it off.\nStatus says whether settings protection is on and what waits for your approval.\nApprovers lists the devices that can approve here and those still waiting.\nAllow asks for your approval. Remove takes a device off the list without asking.\nStart-anew empties the list after Connected Devices gave this computer a new\nidentity, and asks for your approval. Otherwise it changes and asks nothing.\nShow lists a module's settings, where each value comes from, and what its last\nupdate means for them. With --json both print every detail the service reports.\nFleet lists settings for all computers without changing them.\nPlan, stamp (settings protection on), unstamp (off) and rollback only prepare a\nplan. Apply its digest to ask for the approval; terminal output is not approval.\nApprove-program shows changed programs of your own module and asks for approval.\nRevert restores the approved settings files covered by a pending plan.\nplace-program is available only with the service's dev-placement feature.\n";

impl CkClient {
    pub(super) async fn connect_config_local(
        resolved: ResolvedConnection,
    ) -> Result<Self, CkError> {
        Self::connect_owner_local(resolved, "config").await
    }

    pub(super) async fn connect_owner_local(
        resolved: ResolvedConnection,
        domain: &str,
    ) -> Result<Self, CkError> {
        let failure = |source: String| CkError::Connection {
            path: resolved.path.clone(),
            source,
        };
        // Read the endpoint and key from one owner-checked file. TCP possession of
        // that key is not the kernel-observed identity owner-local operations need.
        let read = connection_file::read_for_client_with_local_endpoint(&resolved.path)
            .map_err(|error| failure(error.to_string()))?;
        let endpoint = read.local_endpoint.ok_or_else(|| failure(format!("the service published no local endpoint (its local listener may have failed); {domain} commands need it; check `ck daemon` and the service log, then retry")))?;
        let mut stream = time::timeout(CONNECT_TIMEOUT, subc_transport::connect_local(&endpoint)).await
            .map_err(|_| failure(format!("local connect {endpoint:?}: timed out after {CONNECT_TIMEOUT:?}")))?
            .map_err(|error| failure(format!("local connect {endpoint:?}: {error}; check `ck daemon` and the service log, then retry")))?;
        authenticate_client(&mut stream, &read.info, AUTH_DEADLINE)
            .await
            .map_err(|error| {
                failure(super::connection_choice::authentication_failure(
                    "local authenticate",
                    error,
                    &resolved.others,
                ))
            })?;
        Ok(Self {
            path: resolved.path,
            info: read.info,
            stream,
            next_corr: 1,
        })
    }
}

#[derive(Debug)]
pub(super) enum Action {
    /// One request to the service, with its reply shown.
    Ask(Request),
    Protect {
        on: bool,
    },
    ApproveProgram {
        module: String,
    },
    Approvers {
        decision: Option<(bool, String)>,
    },
    StartApproversAnew,
}

/// A digest as people copy it: with or without its `sha256:` in front.
fn sha256<T: serde::de::DeserializeOwned>(typed: &str) -> Result<T, serde_json::Error> {
    let hex = typed.strip_prefix("sha256:").unwrap_or(typed);
    serde_json::from_value(json!(format!("sha256:{hex}")))
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    let strings: Vec<_> = tail.iter().map(|arg| arg.to_string_lossy()).collect();
    let words: Vec<_> = strings.iter().map(|arg| arg.as_ref()).collect();
    let request = match words.as_slice() {
        [] | ["help" | "-h" | "--help"] => return Ok(Command::Help(HELP.into())),
        ["protect", state @ ("on" | "off")] => {
            return Ok(Command::Config(Action::Protect { on: *state == "on" }))
        }
        ["approve-program", module] if !module.starts_with('-') => {
            return Ok(Command::Config(Action::ApproveProgram {
                module: (*module).into(),
            }))
        }
        ["approvers"] => return Ok(Command::Config(Action::Approvers { decision: None })),
        ["approvers", "start-anew"] => return Ok(Command::Config(Action::StartApproversAnew)),
        ["approvers", verb @ ("allow" | "remove"), selector] if !selector.is_empty() => {
            return Ok(Command::Config(Action::Approvers {
                decision: Some((*verb == "allow", (*selector).into())),
            }));
        }
        ["fleet"] => Request::FleetStatus { module_id: None },
        ["fleet", module] if !module.starts_with('-') => Request::FleetStatus {
            module_id: Some((*module).to_owned()),
        },
        ["show", module] if !module.starts_with('-') => Request::Show {
            module_id: (*module).to_owned(),
            project_id: None,
            through: None,
        },
        [verb] => match *verb {
            "status" => Request::Status {},
            "plan" => Request::Plan {
                base_generations: None,
                edits: None,
            },
            "stamp" => Request::Stamp {},
            "unstamp" => Request::Unstamp {},
            "history" => Request::History {},
            _ => return Err(CkError::Usage(HELP.into())),
        },
        [verb @ ("apply" | "revert"), digest] => {
            let digest = sha256(digest).map_err(|_| {
                CkError::Usage(format!(
                    "\"{digest}\" isn't the digest of a plan. ck config plan shows the whole \
                     command, ready to copy."
                ))
            })?;
            if *verb == "revert" {
                Request::Revert { digest }
            } else {
                Request::Apply { digest }
            }
        }
        [verb, generation] if *verb == "rollback" => Request::Rollback {
            generation: generation
                .parse()
                .map_err(|_| CkError::Usage(HELP.into()))?,
        },
        [verb, module, path, digest, rest @ ..] if *verb == "place-program" && rest.len() <= 1 => {
            Request::PlaceProgram {
                module_id: module.to_string(),
                path: path.to_string(),
                sha256: sha256(digest)
                    .map_err(|error| CkError::Usage(format!("invalid sha256: {error}\n{HELP}")))?,
                manifest: rest
                    .first()
                    .map(|value| serde_json::from_str(value))
                    .transpose()
                    .map_err(|error| {
                        CkError::Usage(format!("invalid manifest: {error}\n{HELP}"))
                    })?,
            }
        }
        _ => return Err(CkError::Usage(HELP.into())),
    };
    Ok(Command::Config(Action::Ask(request)))
}

pub(super) async fn run(
    client: &mut CkClient,
    action: Action,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let request = match action {
        Action::Ask(request) => request,
        Action::Protect { on } => return protect::run(client, on, json_output).await,
        Action::ApproveProgram { module } => {
            return approve_program::run(client, &module, json_output).await
        }
        Action::Approvers { decision } => {
            return approvers::run(client, decision, json_output).await
        }
        Action::StartApproversAnew => return approvers::start_anew(client, json_output).await,
    };
    if let Request::FleetStatus { module_id } = request {
        return fleet::run(client, module_id, json_output).await;
    }
    let applies = matches!(request, Request::Apply { .. });
    let places = matches!(request, Request::PlaceProgram { .. });
    let plans = matches!(request, Request::Plan { .. });
    let terminal = !json_output.enabled && std::io::stdout().is_terminal();
    let prepared = terminal
        .then(|| result::Prepared::from_request(&request))
        .flatten();
    let words: Option<fn(&Value) -> Option<String>> = match request {
        Request::Status {} => Some(status::text),
        Request::Show { .. } => Some(show::text),
        // A plan that is piped or saved stays what it always was.
        Request::Plan { .. } if terminal => Some(plan::text),
        Request::Apply { .. } if terminal => Some(result::applied),
        Request::Revert { .. } if terminal => Some(result::reverted),
        _ => None,
    };
    let timeout = if applies {
        CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET)
    } else if plans {
        PLAN_RESPONSE_TIMEOUT
    } else {
        CONTROL_RESPONSE_TIMEOUT
    };
    let reply = if applies {
        response_budget::person(client, request, timeout).await
    } else {
        client.rpc_value_with_timeout(request, timeout).await
    };
    let reply = match reply {
        Err(CkError::ResponseTimeout { timeout }) if applies || places => {
            return Err(CkError::OutcomeUnknown {
                operation: "configuration commit".into(),
                verify_command: "ck config status; ck config history".into(),
                timeout,
            });
        }
        Err(CkError::Rejected {
            code: Some(code), ..
        }) if terminal && applies && code == "approval_declined" => {
            return Err(CkError::Rejected {
                code: Some(code),
                message: "Not approved. Nothing has changed.".into(),
            });
        }
        result => result?,
    };
    if let Some(prepared) = prepared {
        print!("{}", prepared.text(&reply));
        return Ok(());
    }
    if let Some(text) = words
        .filter(|_| !json_output.enabled)
        .and_then(|words| words(&reply))
    {
        print!("{text}");
        return Ok(());
    }
    if applies && !json_output.enabled {
        if let Some(text) = waiting_text(&reply) {
            println!("{text} {WHERE_IT_SHOWS}");
            return Ok(());
        }
    }
    // Keep the complete daemon view visible, including new diagnostic fields.
    // A summary must not hide files included in the daemon's program-identity
    // check, or any protection gap, from the person reviewing the plan.
    let restart = applies && reply["restart_required"] == true;
    let waiting = if plans && !json_output.enabled {
        left_out_text(&reply["view"])
    } else {
        Vec::new()
    };
    print_json(&reply_view(reply, json_output))?;
    for line in waiting {
        // Beside the reply, like the hint below.
        eprintln!("{line}");
    }
    if restart && !json_output.enabled {
        // Beside the reply, which stays JSON for whoever reads it.
        eprintln!("{RESTART_HINT}");
    }
    Ok(())
}

/// A sentence for each module whose changed settings the plan leaves out, and one
/// more if nothing else changed.
fn left_out_text(view: &Value) -> Vec<String> {
    let rows = view["waiting_modules"].as_array().into_iter().flatten();
    let mut lines: Vec<_> = rows
        .filter_map(|row| {
            let message = row["message"].as_str()?;
            Some(match (row["state"].as_str(), row["module_id"].as_str()) {
                (Some("off" | "stopped" | "failed"), Some(module)) => {
                    format!("{message} Start it with: ck module start {module}")
                }
                _ => message.to_owned(),
            })
        })
        .collect();
    if view["nothing_to_approve"] == true {
        lines.push("Nothing else changed, so there is nothing to approve now.".into());
    }
    lines
}

/// `ck` adds this for a reader at a terminal.
pub(super) const WHERE_IT_SHOWS: &str = "`ck config status` shows when it counts.";

/// What to say when the change waits for the person instead of being applied.
fn waiting_text(reply: &Value) -> Option<&str> {
    (reply["waiting"] == true && reply["applied"] == false)
        .then(|| reply["message"].as_str())
        .flatten()
}

fn reply_view(mut reply: Value, json_output: JsonOutput) -> Value {
    if !json_output.enabled {
        human_channels(&mut reply);
    }
    reply
}

fn human_channels(value: &mut Value) {
    if let Some(generations) = value.get_mut("generations").and_then(Value::as_array_mut) {
        for generation in generations {
            describe_channel(generation.get_mut("approval_channel"));
        }
    }
    if let Some(records) = value
        .pointer_mut("/status/approval_channels")
        .and_then(Value::as_array_mut)
    {
        for record in records {
            describe_channel(record.get_mut("channel"));
        }
    }
}

fn describe_channel(value: Option<&mut Value>) {
    if let Some(value) = value {
        if let Ok(channel) =
            serde_json::from_value::<subc_control::config::ApprovalChannel>(value.clone())
        {
            *value = json!(channel.description());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn config_cli_plan_receives_delayed_typed_refusal() {
        let (stream, mut server) = tokio::io::duplex(1024);
        let mut client = CkClient {
            path: PathBuf::from("scripted-connection.json"),
            info: ConnectionInfo {
                schema: connection_file::SCHEMA_VERSION,
                wire_version: Some(subc_protocol::PROTOCOL_VERSION),
                endpoints: vec![],
                key: connection_file::generate_key().unwrap(),
                daemon_id: connection_file::generate_daemon_id().unwrap(),
                pid: std::process::id(),
                daemon_ver: "scripted-test-daemon".into(),
            },
            stream: Box::new(stream),
            next_corr: 1,
        };
        let daemon = async {
            let request = read_frame(&mut server).await.unwrap().unwrap();
            let body: Request = serde_json::from_slice(&request.body).unwrap();
            assert!(matches!(body, Request::Plan { .. }));
            // The daemon can use its full 25-second budget before sending the error.
            time::sleep(Duration::from_secs(26)).await;
            let reply = Frame::build(
                FrameType::Error,
                request.header.flags,
                0,
                0,
                request.header.corr,
                serde_json::to_vec(
                    &json!({"code":"config_review_timeout","message":"plan timed out"}),
                )
                .unwrap(),
            )
            .unwrap();
            write_frame(&mut server, &reply).await.unwrap();
        };
        let Command::Config(action) = parse(&["plan".into()]).unwrap() else {
            panic!("expected a config.plan request");
        };
        let (result, ()) = tokio::join!(run(&mut client, action, true.into()), daemon);
        assert!(
            matches!(result, Err(CkError::Rejected { code: Some(ref code), .. }) if code == "config_review_timeout"),
            "{result:?}"
        );
    }

    #[test]
    fn config_cli_apply_says_that_a_change_waits() {
        let waiting = subc_control::config::ConfigApplyWaiting::new();
        let reply = serde_json::to_value(&waiting).unwrap();
        assert_eq!(
            waiting_text(&reply),
            Some("This change waits for approval. The person gets one card for everything that waits.")
        );
        assert_eq!(reply["applied"], false);
        assert_eq!(reply["waiting"], true);
        let applied = json!({"op":"config.apply","generation":3,"restart_required":false});
        assert_eq!(waiting_text(&applied), None);
    }

    #[test]
    fn config_cli_plan_names_each_module_whose_settings_wait() {
        let row = |module: &str, state: &str, message: &str| {
            json!({"module_id": module, "name": "Example", "state": state,
            "files": ["/home/example/.config/cortexkit/example.jsonc"], "message": message})
        };
        let mut view = json!({"digest": "sha256:0", "waiting_modules": [
            row("occipital", "off", "Chat Views is off, so its changed settings wait until it runs again."),
            row("insula", "starting", "Voice and Media is still starting, so its changed settings wait until it runs."),
        ]});
        let lines = [
            "Chat Views is off, so its changed settings wait until it runs again. Start it with: ck module start occipital",
            "Voice and Media is still starting, so its changed settings wait until it runs.",
        ];
        assert_eq!(left_out_text(&view), lines);
        view["nothing_to_approve"] = json!(true);
        assert_eq!(
            left_out_text(&view).last().unwrap(),
            "Nothing else changed, so there is nothing to approve now."
        );
        assert!(left_out_text(&json!({"digest": "sha256:0"})).is_empty());
    }

    #[test]
    fn config_cli_parses_revert_with_exactly_one_digest() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let parsed = parse(&["revert".into(), digest.clone().into()]).unwrap();
        assert!(
            matches!(parsed, Command::Config(Action::Ask(Request::Revert { digest: got }))
            if got.to_string() == digest)
        );
        // The bare digits, as somebody copies them out of the line, mean the same plan.
        for verb in ["apply", "revert"] {
            let parsed = parse(&[verb.into(), "a".repeat(64).into()]).unwrap();
            let Command::Config(Action::Ask(
                Request::Apply { digest: got } | Request::Revert { digest: got },
            )) = parsed
            else {
                panic!("{verb} asks for one plan");
            };
            assert_eq!(got.to_string(), digest);
        }
        assert!(parse(&["revert".into()]).is_err());
        let Err(error) = parse(&["revert".into(), "bad".into()]) else {
            panic!("\"bad\" isn't a digest");
        };
        assert!(
            error.to_string().contains("ck config plan shows"),
            "{error}"
        );
        assert!(parse(&["revert".into(), digest.into(), "extra".into()]).is_err());
    }

    #[test]
    fn origins_placement_cli_carries_exact_manifest() {
        let manifest = json!({"module_id":"demo", "hosts_third_party_code":false,
            "provider_declarations":{"provider":{"items":["one","two"]}},
            "provenance":{"build_git_sha":"a".repeat(40)}});
        let args = [
            "place-program".to_owned(),
            "demo".into(),
            "/a path/program".into(),
            "b".repeat(64),
            manifest.to_string(),
        ];
        let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
        let Command::Config(Action::Ask(Request::PlaceProgram {
            manifest: Some(carried),
            ..
        })) = parse(&args).unwrap()
        else {
            panic!("missing placement manifest")
        };
        assert_eq!(carried, manifest);
    }

    #[test]
    fn config_cli_parses_protect_on_and_off() {
        let on = |word: &str| match parse(&["protect".into(), word.into()]) {
            Ok(Command::Config(Action::Protect { on })) => Some(on),
            _ => None,
        };
        assert_eq!(
            (on("on"), on("off"), on("maybe")),
            (Some(true), Some(false), None)
        );
        assert!(parse(&["protect".into()]).is_err());
    }

    #[test]
    fn config_cli_parses_all_operations_strictly() {
        let digest = format!("sha256:{}", "a".repeat(64));
        for args in [
            vec!["status"],
            vec!["plan"],
            vec!["stamp"],
            vec!["unstamp"],
            vec!["history"],
            vec!["apply", &digest],
            vec!["rollback", "4"],
            vec!["show", "aft"],
            vec!["place-program", "demo", "/a path/program", &digest],
        ] {
            let args: Vec<_> = args.into_iter().map(OsString::from).collect();
            let Command::Config(Action::Ask(request)) = parse(&args).unwrap() else {
                panic!("not config")
            };
            assert!(request.op().starts_with("config."));
            let mut extra = args;
            extra.push("extra".into());
            assert!(parse(&extra).is_err());
        }
        for args in [
            vec!["apply", "bad"],
            vec!["rollback", "-1"],
            vec!["place-program"],
        ] {
            assert!(parse(&args.into_iter().map(OsString::from).collect::<Vec<_>>()).is_err());
        }
    }

    #[test]
    fn config_cli_human_history_names_unapproved_placement() {
        let mut value = json!({"generations":[{"approval_channel":"development_placement"}], "status":{"approval_channels":[{"channel":"development_placement"}]}});
        human_channels(&mut value);
        assert_eq!(
            value["generations"][0]["approval_channel"],
            "development placement (no approval)"
        );
        assert_eq!(
            value["status"]["approval_channels"][0]["channel"],
            "development placement (no approval)"
        );
    }

    #[test]
    fn config_cli_status_shows_project_file_layer_and_path_in_both_modes() {
        let path = "/home/example/workspace/.cortexkit/demo.jsonc";
        let reply = json!({"op":"config.status","status":{"file_errors":[
            {"module_id":"demo","project_id":"p","code":"value_invalid",
             "message":"invalid settings","layer":"workspace","path":path}
        ]}});
        for json_output in [false, true] {
            let view = reply_view(reply.clone(), json_output.into());
            let error = &view["status"]["file_errors"][0];
            assert_eq!(error["layer"], "workspace");
            assert_eq!(error["path"], path);
        }
    }
}
