//! `ck module restart`, and what a person reads when the service refuses it,
//! because it wouldn't start the module's program file again.

use subc_core::setup::Component;

use super::*;

pub(super) async fn module_restart(
    client: &mut CkClient,
    module_id: &str,
    drain_timeout_ms: Option<u64>,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    let ack = client
        .mutating_rpc_value(
            ClientControlRequest::SupervisorRestart {
                module_id: module_id.to_string(),
                drain_timeout_ms,
            },
            CONTROL_RESPONSE_TIMEOUT,
            format!("ck module restart {module_id}"),
            format!("ck module status {module_id}"),
        )
        .await;
    let ack = explained(client, module_id, ack).await?;
    print_ack_with_state(client, module_id, ack, "restart", json_output).await?;
    if !json_output.enabled {
        // The ack means INITIATED, not completed: the daemon drains and respawns
        // asynchronously, so that a caller that depends on this module can
        // settle instead of deadlocking the drain. The state column
        // above is therefore usually "restarting"; completion is a status read.
        println!("restart initiated; verify: ck module status {module_id}");
    }
    Ok(())
}

pub(super) async fn module_swap(
    client: &mut CkClient,
    module_id: &str,
    ready_timeout_ms: Option<u64>,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    // The daemon answers when the swap has cut over or failed, which can take
    // as long as the replacement's readiness budget, so the wait is sized
    // from that budget rather than from the ordinary control timeout.
    let ready_budget = ready_timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(subc_daemon::DEFAULT_SWAP_READY_TIMEOUT);
    let response_timeout = ready_budget + CONTROL_RESPONSE_TIMEOUT;
    let ack = client
        .mutating_rpc_value(
            ClientControlRequest::SupervisorSwap {
                module_id: module_id.to_string(),
                ready_timeout_ms,
            },
            response_timeout,
            format!("ck module restart {module_id} --swap"),
            format!("ck module status {module_id}"),
        )
        .await;
    let ack = explained(client, module_id, ack).await?;
    print_ack_with_state(client, module_id, ack, "swap", json_output).await?;
    if !json_output.enabled {
        // The reply means CUT OVER: new routes land on the replacement. The old
        // process drains after the reply, so its routes close over the next
        // drain budget.
        println!(
            "swap cut over; the old process is draining. verify: ck module status {module_id}"
        );
    }
    Ok(())
}

/// The answer to a restart. A refusal says as well whether the module keeps
/// running: the service refuses before it stops anything.
pub(super) async fn explained(
    client: &mut CkClient,
    module_id: &str,
    answer: Result<Value, CkError>,
) -> Result<Value, CkError> {
    let (message, code) = match answer {
        Err(CkError::Rejected { message, code }) if code.as_deref() == Some("config_gated") => {
            (message, code)
        }
        answer => return answer,
    };
    let runs = supervisor_list(client)
        .await
        .is_ok_and(|list| runs(&list, module_id));
    Err(CkError::Rejected {
        message: sentence(module_id, &message, runs),
        code,
    })
}

fn runs(list: &Value, module_id: &str) -> bool {
    modules_array(list)
        .iter()
        .any(|row| row["module_id"] == module_id && row["live"] == true)
}

fn sentence(module_id: &str, message: &str, runs: bool) -> String {
    let name = Component::module_name(None, module_id);
    let why = message.strip_prefix("config_gated — ").unwrap_or(message);
    if runs {
        format!("{name} wasn't restarted, so it keeps running as it is. {why}")
    } else {
        format!("{name} wasn't restarted. {why}")
    }
}

#[cfg(test)]
mod tests {
    use super::{runs, sentence};
    use serde_json::json;

    #[test]
    fn a_refused_restart_says_whether_the_module_still_runs() {
        let list = json!({"modules": [
            {"module_id": "aft", "live": true}, {"module_id": "insula", "live": false},
        ]});
        assert!(runs(&list, "aft"));
        assert!(!runs(&list, "insula") && !runs(&list, "other"));
        let why = "Settings protection is on, and the file isn't approved.";
        assert_eq!(
            sentence("aft", &format!("config_gated — {why}"), true),
            format!(
                "Agent Foundational Toolkit wasn't restarted, so it keeps running as it is. {why}"
            )
        );
        assert_eq!(
            sentence("insula", why, false),
            format!("Usage Limits wasn't restarted. {why}")
        );
    }
}
