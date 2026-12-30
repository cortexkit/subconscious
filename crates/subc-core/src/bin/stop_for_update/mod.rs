//! `ck module stop <id> --for-update [--within <duration>]`: stop a module so
//! its program can be replaced, through `supervisor.stop_for_update`, so callers
//! that try the module while it is down are told it is coming back.

use std::ffi::OsString;

use serde_json::Value;
use subc_control::{
    ClientControlRequest, SupervisorStopForUpdateReply, SupervisorStopForUpdateRequest,
    STOP_ENDS_HELPERS_CAPABILITY,
};

use super::{
    duration_flag, module_drain_response_timeout, print_ack_with_state, CkClient, CkError,
    JsonOutput, MODULE_HELP,
};

/// `--for-update` and `--within <duration>` on `ck module stop`. Returns
/// whether the stop is for an update and the window to request, `None` when
/// `--within` is absent so the daemon's default applies. A window of zero or
/// longer than the daemon accepts is refused here, before anything stops.
pub(super) fn parse(tail: &[OsString]) -> Result<(bool, Option<u64>, bool), CkError> {
    let for_update = tail.iter().any(|t| t == "--for-update");
    let end_helpers = tail.iter().any(|t| t == "--end-helpers");
    if end_helpers && !for_update {
        return Err(CkError::Usage(format!(
            "--end-helpers applies only to --for-update\n\n{MODULE_HELP}"
        )));
    }
    let mut within_ms = None;
    let mut iter = tail.iter();
    while let Some(token) = iter.next() {
        if token == "--within" {
            let value = iter.next().ok_or_else(|| {
                CkError::Usage(format!(
                    "--within needs a duration such as 10m\n\n{MODULE_HELP}"
                ))
            })?;
            let duration = duration_flag::parse("--within", &value.to_string_lossy())?;
            within_ms = Some(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        }
    }
    match within_ms {
        Some(_) if !for_update => Err(CkError::Usage(format!(
            "--within applies only to --for-update\n\n{MODULE_HELP}"
        ))),
        Some(0) => Err(CkError::Usage("--within must be longer than zero".into())),
        Some(ms) if ms > subc_control::STOP_FOR_UPDATE_MAX_WITHIN_MS => Err(CkError::Usage(
            "--within can be at most 30m: a module stopped for longer should be reported as gone"
                .into(),
        )),
        within_ms => Ok((for_update, within_ms, end_helpers)),
    }
}

pub(super) async fn run(
    client: &mut CkClient,
    module_id: &str,
    within_ms: Option<u64>,
    end_helpers: bool,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    // A daemon without the op would refuse it as unknown after nothing
    // happened; asking first gives a plain answer and a way forward.
    let described = client
        .rpc_value(ClientControlRequest::ServerDescribe {})
        .await?;
    if end_helpers
        && !described["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|cap| cap == STOP_ENDS_HELPERS_CAPABILITY))
    {
        return Err(CkError::rejected("This version of CortexKit cannot check that the programs the module started have ended. Update CortexKit first.".into()));
    }
    if !daemon_offers_op(&described, SupervisorStopForUpdateRequest::OP) {
        return Err(CkError::rejected(format!(
            "the CortexKit service cannot stop a module for an update (it has no supervisor.stop_for_update); \
             upgrade the service, or run `ck module stop {module_id}`, which callers see as the module being gone"
        )));
    }
    let response_timeout = module_drain_response_timeout(client, module_id)
        .await?
        .saturating_add(if end_helpers {
            std::time::Duration::from_secs(5)
        } else {
            std::time::Duration::ZERO
        });
    let reply = client
        .mutating_rpc_value(
            SupervisorStopForUpdateRequest::new(module_id, within_ms).with_end_helpers(end_helpers),
            response_timeout,
            format!(
                "ck module stop {module_id} --for-update{}",
                if end_helpers { " --end-helpers" } else { "" }
            ),
            format!("ck module status {module_id}"),
        )
        .await?;
    let until_ms = reply.get("until_ms").and_then(Value::as_u64);
    if end_helpers
        && !serde_json::from_value::<SupervisorStopForUpdateReply>(reply.clone())
            .is_ok_and(|reply| reply.proves_helpers_ended(module_id))
    {
        return Err(CkError::rejected("CortexKit did not confirm that the programs the module started have ended. Do not replace its data.".into()));
    }
    print_ack_with_state(client, module_id, reply, "stop", json_output).await?;
    if !json_output.enabled {
        if end_helpers {
            println!("No carried programs are still running.");
        }
        let until = until_ms.map_or_else(|| "-".to_string(), local_clock_time);
        println!(
            "stopped for update until {until}; callers are told it is coming back. Start it with: ck module start {module_id}"
        );
    }
    Ok(())
}

fn daemon_offers_op(described: &Value, op: &str) -> bool {
    described["subc_ops"]
        .as_array()
        .is_some_and(|ops| ops.iter().any(|offered| offered == op))
}

/// Unix milliseconds as this computer's local `HH:MM`.
pub(super) fn local_clock_time(unix_ms: u64) -> String {
    i64::try_from(unix_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

#[cfg(test)]
mod tests {
    use super::super::{module_status_text, parse_command, Command, ModuleCommand};
    use super::*;

    fn tail(tokens: &[&str]) -> Vec<OsString> {
        tokens.iter().map(OsString::from).collect()
    }

    #[test]
    fn for_update_is_opt_in_and_leaves_the_default_window_to_the_daemon() {
        assert_eq!(
            parse(&tail(&["stop", "aft"])).unwrap(),
            (false, None, false)
        );
        assert_eq!(
            parse(&tail(&["stop", "aft", "--for-update"])).unwrap(),
            (true, None, false)
        );
        assert_eq!(
            parse(&tail(&["stop", "aft", "--for-update", "--within", "5m"])).unwrap(),
            (true, Some(300_000), false)
        );
        assert_eq!(
            parse(&tail(&["stop", "aft", "--for-update", "--within", "30m"])).unwrap(),
            (true, Some(1_800_000), false)
        );
        assert_eq!(
            parse(&tail(&["stop", "aft", "--for-update", "--end-helpers"])).unwrap(),
            (true, None, true)
        );
        assert!(matches!(
            parse_command("module", &tail(&["stop", "aft", "--for-update"])),
            Ok(Command::Module(ModuleCommand::Stop {
                for_update: true,
                within_ms: None,
                ..
            }))
        ));
    }

    #[test]
    fn a_window_out_of_bounds_or_without_for_update_is_refused() {
        for tokens in [
            &["stop", "aft", "--for-update", "--within", "31m"][..],
            &["stop", "aft", "--for-update", "--within", "0s"],
            &["stop", "aft", "--for-update", "--within", "10"],
            &["stop", "aft", "--for-update", "--within"],
            &["stop", "aft", "--within", "5m"],
            &["stop", "aft", "--end-helpers"],
        ] {
            assert!(
                matches!(parse(&tail(tokens)), Err(CkError::Usage(_))),
                "{tokens:?}"
            );
        }
    }

    #[test]
    fn a_module_stopped_for_update_says_so_in_its_status() {
        let module = serde_json::json!({"state": "disabled", "enabled": false,
            "update_hold_until_ms": 1_800_000_600_000_u64});
        let text = module_status_text(&module);
        assert!(text.starts_with("stopped for update (until "), "{text}");
        let plain = serde_json::json!({"state": "disabled", "enabled": false});
        assert_eq!(module_status_text(&plain), "stopped");
    }
}
