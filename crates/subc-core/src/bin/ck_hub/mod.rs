use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use serde_json::{json, Value};
use subc_core::setup::callosum;
use subc_protocol::ErrorBody;
use tokio::time::{self, Instant};

use super::{
    discover_connection_file, format_json_output, policy_root_cli, response_budget,
    terminal_safe_string, CkClient, CkError, Command, JsonOutput, CONTROL_RESPONSE_TIMEOUT,
};

mod status;
#[cfg(test)]
mod tests;

pub(super) const HELP: &str = "ck hub — move or inspect the message-bus hub\n\nUsage:\n  ck hub move <computer> [--wait <minutes>] [--json]\n  ck hub status [--json]\n\nUse a computer name or fingerprint. Callosum asks you to approve the move.\nThe CLI waits for progress for 15 minutes by default; the move continues after it exits.";

const HUB_SET: &str = "callosum.hub_set";
const REGISTRY: &str = "entorhinal";
const ADMIT: &str = "hub.admit_move";
const CANCEL: &str = "hub.cancel_move";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const TIMEOUT_EXIT_CODE: i32 = 2;
const HOSTED_UNAVAILABLE: &str = "The hosted hub isn't available yet.";

pub(super) enum Action {
    Move { computer: String, wait: Duration },
    Status,
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    if tail.is_empty()
        || tail.first().is_some_and(|verb| verb == "help")
        || tail.iter().any(|arg| arg == "--help" || arg == "-h")
    {
        return Ok(Command::Help(HELP.into()));
    }
    let help = || CkError::Usage(HELP.into());
    let action = match tail {
        [verb] if verb == "status" => Action::Status,
        [verb, target, rest @ ..] if verb == "move" => {
            let computer = target
                .to_str()
                .filter(|target| !target.is_empty() && !target.starts_with('-'))
                .ok_or_else(help)?
                .to_owned();
            let wait = match rest {
                [] => Duration::from_secs(15 * 60),
                [flag, minutes] if flag == "--wait" => minutes
                    .to_str()
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|minutes| *minutes > 0)
                    .map(|minutes| Duration::from_secs(u64::from(minutes) * 60))
                    .ok_or_else(|| {
                        CkError::Usage("--wait needs a positive whole number of minutes.".into())
                    })?,
                _ => return Err(help()),
            };
            Action::Move { computer, wait }
        }
        _ => return Err(help()),
    };
    Ok(Command::Hub(action))
}

#[derive(Debug)]
enum CallFailure {
    RouteUnavailable,
    NoReply,
    Refused(ErrorBody),
}

impl From<CkError> for CallFailure {
    fn from(_: CkError) -> Self {
        Self::NoReply
    }
}

impl CallFailure {
    fn route_unavailable(&self) -> bool {
        match self {
            Self::RouteUnavailable => true,
            Self::Refused(refusal) => refusal.code == "fed_target_unavailable",
            Self::NoReply => false,
        }
    }
}

trait ModuleCalls {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure>;
}

impl ModuleCalls for CkClient {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        let route = policy_root_cli::open_management(self, module, "hub")
            .await
            .map_err(|error| match error {
                CkError::Rejected { .. } => CallFailure::RouteUnavailable,
                _ => CallFailure::NoReply,
            })?;
        let timeout = if method == HUB_SET {
            CONTROL_RESPONSE_TIMEOUT + response_budget::operator()
        } else {
            CONTROL_RESPONSE_TIMEOUT
        };
        let reply = self
            .route_request_value_with_error(
                route,
                json!({"method": method, "params": params}),
                timeout,
                |body| {
                    serde_json::from_slice(body).map_or(CallFailure::NoReply, CallFailure::Refused)
                },
            )
            .await;
        self.route_goodbye(route).await;
        reply
    }
}

fn message(message: impl Into<String>) -> CkError {
    CkError::Message(message.into())
}

fn admit_failure(error: CallFailure) -> CkError {
    let reason = match error {
        CallFailure::Refused(refusal) => match refusal.code.as_str() {
            "agent_move_open" => {
                let moves = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["moves"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(terminal_safe_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                if moves.is_empty() {
                    return message("Agent moves are still open; finish or abort them first.");
                }
                return message(format!(
                    "These agent moves are still open: {moves}; finish or abort them first"
                ));
            }
            "backfill_incomplete" => {
                "This computer hasn't caught up with the shared registry yet; retry shortly."
            }
            "invalid_request" | "invalid_params" => {
                "Entorhinal rejected the move request. Check that ck and Entorhinal are up to date."
            }
            _ => "Entorhinal refused to prepare for the hub move.",
        },
        _ => "Entorhinal did not answer the request to prepare for the hub move.",
    };
    message(reason)
}

fn switch_failure(error: &CallFailure) -> &'static str {
    match error {
        CallFailure::Refused(refusal) => match refusal.code.as_str() {
            "fed_operator_confirmation_refused" => "Not moved: the change was declined.",
            "fed_operator_confirmation_backoff" => {
                "Not moved: Callosum is waiting before it can ask again."
            }
            "fed_bad_request" => "Not moved: Callosum did not accept the request.",
            "fed_not_ready" => "Not moved: Callosum isn't ready. Try again shortly.",
            "fed_not_authorized" => "Not moved: Callosum did not authorize this computer.",
            "fed_not_paired" => "Not moved: the target is not a verified paired computer.",
            "fed_target_unavailable" => {
                "Not moved: the target is unavailable. Try again when it reconnects."
            }
            _ => "Not moved: Callosum refused the hub change.",
        },
        CallFailure::RouteUnavailable => "Not moved: the Callosum route is unavailable.",
        CallFailure::NoReply => {
            "Callosum did not confirm the hub change. Check `ck hub status` before retrying."
        }
    }
}

pub(super) async fn run(
    action: Action,
    subc: Option<&Path>,
    json_output: JsonOutput,
) -> Result<(), CkError> {
    if matches!(&action, Action::Move { computer, .. } if computer == "hosted") {
        return Err(message(HOSTED_UNAVAILABLE));
    }
    let mut calls = CkClient::connect(discover_connection_file(subc)?).await?;
    run_with(
        &mut calls,
        action,
        json_output,
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await
}

async fn run_with(
    calls: &mut impl ModuleCalls,
    action: Action,
    json_output: JsonOutput,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), CkError> {
    let roster = status::read_roster(calls).await?;
    let current_hub = roster.hub_fingerprint()?;
    let Action::Move { computer, wait } = action else {
        let progress = status::read_progress(calls, &roster, current_hub, None, None).await;
        return progress.render(json_output, out);
    };
    let target = roster.find(&computer)?;
    if current_hub == Some(&target.fingerprint) {
        let name = target.display_name();
        if json_output.enabled {
            output_line(err, format_args!("{name} is already the hub."))?;
            let progress = status::read_progress(calls, &roster, current_hub, None, None).await;
            return progress.render(json_output, out);
        }
        return output_line(out, format_args!("{name} is already the hub."));
    }

    let old_hub_id = status::old_hub_id(calls).await?;
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random)
        .map_err(|_| message("Could not generate a hub move request key."))?;
    let request_key = format!("{:032x}", u128::from_be_bytes(random));
    let admitted = calls
        .call(REGISTRY, ADMIT, json!({"request_key": request_key}))
        .await
        .map_err(admit_failure)?;
    if admitted["result"]["admitted"] != true
        || admitted["result"]["hold_until_ms"].as_i64().is_none()
    {
        return Err(message(
            "Entorhinal did not confirm that the hub move was admitted.",
        ));
    }
    let params = if target.this_computer {
        json!({"self": true})
    } else {
        json!({"fingerprint": target.fingerprint})
    };
    let switch = calls
        .call(callosum::MODULE, HUB_SET, params)
        .await
        .and_then(|reply| {
            if reply.as_object().is_some_and(|body| body.is_empty()) {
                Ok(())
            } else {
                Err(CallFailure::NoReply)
            }
        });
    if let Err(error) = switch {
        // Only a refusal tells us that the switch didn't take place. If the
        // answer was lost, keep the hold so agent moves cannot race the switch.
        if matches!(
            error,
            CallFailure::Refused(_) | CallFailure::RouteUnavailable
        ) && calls.call(REGISTRY, CANCEL, json!({})).await.is_err()
        {
            output_line(
                err,
                format_args!("Could not release the hold on agent moves. It expires on its own."),
            )?;
        }
        let reason = switch_failure(&error);
        if let CallFailure::Refused(refusal) = &error {
            if refusal.code == "fed_operator_confirmation_backoff" {
                if let Some(ms) = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["retry_after_ms"].as_u64())
                {
                    return Err(message(format!(
                        "{reason} Try again in {} seconds.",
                        ms.div_ceil(1000)
                    )));
                }
            }
        }
        return Err(message(reason));
    }

    let output = Output {
        json_output,
        out,
        err,
    };
    monitor(calls, target, old_hub_id.as_deref(), wait, &roster, output).await
}

struct Output<'a, O, E> {
    json_output: JsonOutput,
    out: &'a mut O,
    err: &'a mut E,
}

async fn monitor(
    calls: &mut impl ModuleCalls,
    target: &status::Computer,
    old_hub_id: Option<&str>,
    wait: Duration,
    initial_roster: &status::Roster,
    output: Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    let deadline = Instant::now() + wait;
    let mut ticker = time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut last: Option<status::Progress> = None;
    while time::timeout_at(deadline, ticker.tick()).await.is_ok() && Instant::now() < deadline {
        let sample = time::timeout_at(deadline, async {
            let roster = status::read_roster(calls).await?;
            Ok::<_, CkError>(
                status::read_progress(
                    calls,
                    &roster,
                    Some(&target.fingerprint),
                    old_hub_id,
                    last.as_ref()
                        .and_then(|sample| sample.new_hub_id.as_deref()),
                )
                .await,
            )
        })
        .await;
        let progress = match sample {
            Ok(Ok(progress)) => progress,
            Ok(Err(_)) => continue,
            Err(_) => break,
        };
        if !output.json_output.enabled {
            progress.render_changes(last.as_ref(), output.out)?;
        }
        if progress.complete() {
            if output.json_output.enabled {
                return progress.render(output.json_output, output.out);
            }
            let offline = progress.offline();
            if !offline.is_empty() {
                output_line(output.out, format_args!("Offline: {}", offline.join(", ")))?;
            }
            return Ok(());
        }
        last = Some(progress);
    }
    last.unwrap_or_else(|| status::Progress::unknown(initial_roster))
        .render(output.json_output, output.out)?;
    output_line(output.err, format_args!("Stopped waiting. The move carries on by itself; run `ck hub status` to see its progress."))?;
    Err(CkError::RenderedExit {
        exit_code: TIMEOUT_EXIT_CODE,
    })
}

fn output_line(out: &mut impl Write, text: std::fmt::Arguments<'_>) -> Result<(), CkError> {
    writeln!(out, "{text}").map_err(|error| message(error.to_string()))
}
