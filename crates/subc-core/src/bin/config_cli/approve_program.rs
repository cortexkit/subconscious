use std::io::Write;

use subc_control::config::{ConfigPlanView, ConfigProgramChange};

use super::*;

const START_WAIT: Duration = Duration::from_secs(20);
const NOTHING: &str = "Nothing was approved.";

pub(super) async fn run(
    client: &mut CkClient,
    module: &str,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let response = client
        .rpc_value_with_timeout(
            Request::PlanProgram {
                module_id: module.into(),
            },
            PLAN_RESPONSE_TIMEOUT,
        )
        .await;
    let response = match response {
        Err(CkError::Rejected {
            code: Some(code),
            message,
        }) if code == "nothing_to_approve" => {
            let message = message
                .strip_prefix("nothing_to_approve — ")
                .unwrap_or(&message);
            if json_output.enabled {
                json_output.print(&json!({"module_id": module, "applied": false, "code": code, "message": message}))?;
            } else {
                println!("{message}");
            }
            return Ok(());
        }
        other => other?,
    };
    let plan: ConfigPlanView = serde_json::from_value(response["view"].clone())?;
    if plan.program_changes.is_empty() {
        return Err(CkError::Message(
            "The service did not list the program files to approve.".into(),
        ));
    }
    let lines = changes(&plan.program_changes);
    if json_output.enabled {
        eprint!("{lines}");
    } else {
        print!("{lines}");
        std::io::stdout()
            .flush()
            .map_err(|error| CkError::Message(error.to_string()))?;
    }
    let reply = client
        .rpc_value_with_timeout(
            Request::Apply {
                digest: plan.digest,
            },
            CONTROL_RESPONSE_TIMEOUT.saturating_add(OPERATOR_RESPONSE_BUDGET),
        )
        .await;
    ck_terminal_confirm::finish();
    let declined = match &reply {
        Err(CkError::ApprovalTimedOut) => true,
        Err(CkError::Rejected {
            code: Some(code), ..
        }) => code == "approval_declined",
        _ => false,
    };
    if declined {
        if json_output.enabled {
            json_output.print(&json!({"module_id": module, "applied": false, "code": "approval_declined", "message": NOTHING}))?;
        } else {
            println!("{NOTHING}");
        }
        return Err(CkError::RenderedExit { exit_code: 1 });
    }
    let applied = match reply {
        Err(CkError::ResponseTimeout { timeout }) => {
            return Err(CkError::OutcomeUnknown {
                operation: "program approval".into(),
                verify_command: "ck config status; ck config history".into(),
                timeout,
            });
        }
        other => other?,
    };
    let generation = applied["generation"].as_u64().ok_or_else(|| {
        CkError::Message(
            "The service did not confirm the program approval. Check ck config status.".into(),
        )
    })?;
    let running = wait_for_start(client, module).await;
    if json_output.enabled {
        json_output.print(&json!({
            "module_id": module, "applied": true, "generation": generation,
            "program_changes": plan.program_changes, "running": running,
        }))?;
    } else if running {
        println!("Approved. {module} is running.");
    } else {
        println!("Approved. {module} is not running after 20 seconds.");
    }
    Ok(())
}

fn changes(programs: &[ConfigProgramChange]) -> String {
    use std::fmt::Write as _;
    let mut lines = String::new();
    let short = |sha: &str| sha.chars().take(12).collect::<String>();
    for row in programs {
        let path = if row.path.chars().any(char::is_control) {
            std::borrow::Cow::Owned(row.path.escape_debug().to_string())
        } else {
            std::borrow::Cow::Borrowed(row.path.as_str())
        };
        let _ = match (&row.old, &row.new) {
            (Some(old), Some(new)) => writeln!(
                lines,
                "{path}: {} -> {}",
                short(&old.sha256),
                short(&new.sha256)
            ),
            (None, Some(new)) => writeln!(lines, "{path}: new file ({})", short(&new.sha256)),
            (Some(old), None) => writeln!(lines, "{path}: {} -> file gone", short(&old.sha256)),
            (None, None) => continue,
        };
    }
    lines
}

async fn wait_for_start(client: &mut CkClient, module: &str) -> bool {
    tokio::time::timeout(START_WAIT, async {
        loop {
            if let Ok(roster) = supervisor_list(client).await {
                if modules_array(&roster).iter().any(|entry| {
                    entry["module_id"] == module
                        && entry["state"] == "running"
                        && entry["live"] == true
                }) {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_control::config::ConfigProgram;

    #[test]
    fn config_approve_program_needs_an_interactive_ck() {
        let command = parse(&["approve-program".into(), "demo".into()]).unwrap();
        assert!(
            matches!(command, Command::Config(Action::ApproveProgram { ref module }) if module == "demo")
        );
        assert!(
            matches!(ck_terminal_confirm::prepare(&command, true), Err(CkError::Usage(message)) if message.contains("Run ck config approve-program in a terminal"))
        );
    }

    #[test]
    fn config_approve_program_previews_replaced_new_and_missing_files() {
        let program = |sha: &str| ConfigProgram::new("demo", "Demo", "/sample", 1, sha);
        let old = program("0123456789abxxxxxxxx");
        let new = program("fedcba987654xxxxxxxx");
        assert_eq!(
            changes(&[
                ConfigProgramChange::new("/module", Some(old.clone()), Some(new.clone())),
                ConfigProgramChange::new("/helper", None, Some(new)),
                ConfigProgramChange::new("/obsolete", Some(old), None),
            ]),
            "/module: 0123456789ab -> fedcba987654\n/helper: new file (fedcba987654)\n/obsolete: 0123456789ab -> file gone\n"
        );
    }
}
