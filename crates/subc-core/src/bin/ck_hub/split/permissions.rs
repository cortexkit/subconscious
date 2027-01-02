use std::{collections::BTreeSet, io::Write};

use serde::Deserialize;
use serde_json::json;

use super::super::{message, output_line, refusal, CkError, ModuleCalls, Output};
use super::{
    app_text, callosum_call, decode, is_computer_id, read_status, refused_as, terminal,
    unsupported, Computers, Recovery, State, NOTHING_WAITS,
};

pub(in super::super) const STATUS: &str = "callosum.permission_recovery_status";
pub(in super::super) const PREVIEW: &str = "callosum.permission_recovery_preview";
pub(in super::super) const OVERRIDE: &str = "callosum.permission_recovery_override";

#[derive(Deserialize)]
struct Preview {
    incident_id: String,
    preview_digest: String,
    missing: Vec<Missing>,
}

#[derive(Deserialize)]
struct Missing {
    machine_id: String,
    state: MissingState,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum MissingState {
    Offline,
    RemovedWithoutReceipt,
}

fn nothing_waits(output: &mut Output<'_, impl Write, impl Write>) -> Result<(), CkError> {
    if output.json_output.enabled || output.json_output.ckni {
        terminal::output_json(output, json!({"permissions":"on", "text":NOTHING_WAITS}))
    } else {
        output_line(output.out, format_args!("{NOTHING_WAITS}"))
    }
}

fn unavailable() -> CkError {
    refusal::permission_recovery_unavailable().into_terminal()
}

pub(in super::super) async fn resume_permissions(
    calls: &mut impl ModuleCalls,
    output: Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    let interactive = terminal::interactive(&output);
    resume(calls, output, interactive).await
}

pub(in super::super) async fn resume(
    calls: &mut impl ModuleCalls,
    mut output: Output<'_, impl Write, impl Write>,
    interactive: bool,
) -> Result<(), CkError> {
    let status = match read_status(calls).await {
        Ok(status) => status,
        Err(error) if unsupported(&error) => return nothing_waits(&mut output),
        Err(error) => return Err(super::unread(error).into_terminal()),
    };
    let Some(incident) = status.incident_id.as_deref() else {
        return nothing_waits(&mut output);
    };
    loop {
        let recovery: Recovery =
            match callosum_call(calls, STATUS, json!({"incident_id": incident})).await {
                Ok(value) => decode(value).map_err(|_| unavailable())?,
                Err(error) if refused_as(&error, "recovery_unknown") => {
                    return nothing_waits(&mut output)
                }
                Err(_) => return Err(unavailable()),
            };
        if recovery.released() {
            return nothing_waits(&mut output);
        }
        if !matches!(status.state, State::WaitingPermissions) {
            return Err(message("Permissions can't be resumed before this computer is in sync again. Check with `ck hub join` and the name of your main computer."));
        }
        if !matches!(recovery.phase.as_str(), "holding" | "waiting" | "refilling") {
            return Err(unavailable());
        }
        let blocked_parts = recovery.blocked_parts();
        let preview: Preview = match callosum_call(calls, PREVIEW, json!({"incident_id": incident}))
            .await
        {
            Ok(value) => decode(value).map_err(|_| unavailable())?,
            Err(error) if refused_as(&error, "recovery_not_ready") => {
                let awaited = Computers::read(calls)
                    .await
                    .awaited(&recovery.missing_witnesses);
                if !awaited.others.is_empty() {
                    output_line(
                        output.err,
                        format_args!(
                            "Permissions stay paused until these computers have reported: {}.",
                            terminal::escaped_names(&awaited.others)
                        ),
                    )?;
                }
                if let Some(sentence) = terminal::blocked_sentence(&blocked_parts) {
                    output_line(output.err, format_args!("{sentence}"))?;
                }
                return Err(message(if awaited.only_here {
                    "This computer hasn't reported yet. Wait a moment, then try again."
                } else {
                    "The other computers may still be reporting. Wait for them, then try again."
                }));
            }
            Err(error) if refused_as(&error, "recovery_preview_too_large") => {
                return Err(message("Too many computers are waiting to report. Nothing was changed. Wait for them, then try again."));
            }
            Err(_) => return Err(unavailable()),
        };
        let mut ids = BTreeSet::new();
        if preview.incident_id != incident
            || preview.missing.is_empty()
            || preview.preview_digest.is_empty()
            || preview
                .missing
                .iter()
                .any(|row| !is_computer_id(&row.machine_id) || !ids.insert(&row.machine_id))
        {
            return Err(unavailable());
        }
        let computers = Computers::read(calls).await;
        let others = preview
            .missing
            .iter()
            .filter(|row| !computers.is_own(&row.machine_id))
            .map(|row| (computers.name(&row.machine_id), &row.state))
            .collect::<Vec<_>>();
        if output.json_output.ckni || output.json_output.enabled {
            let mut value = json!({"split": {"offline": others.iter().map(|(name, _)| app_text(name)).collect::<Vec<_>>()}, "permissions":"paused"});
            if !blocked_parts.is_empty() {
                value["split"]["blocked_parts"] = json!(blocked_parts);
            }
            terminal::output_json(&mut output, value)?;
        } else {
            let waits = if others.is_empty() {
                "Permissions are waiting for this computer."
            } else {
                "Permissions are waiting for:"
            };
            output_line(output.out, format_args!("{waits}"))?;
            for (name, state) in &others {
                let state = match state {
                    MissingState::Offline => "offline",
                    MissingState::RemovedWithoutReceipt => {
                        "removed before its permission changes were checked"
                    }
                };
                output_line(
                    output.out,
                    format_args!("  {} ({state})", super::terminal_safe_string(name)),
                )?;
            }
            if let Some(sentence) = terminal::blocked_sentence(&blocked_parts) {
                output_line(output.out, format_args!("{sentence}"))?;
            }
            output
                .out
                .flush()
                .map_err(|error| message(error.to_string()))?;
        }
        if !interactive {
            return Err(message(
                "Resuming permissions needs a terminal. Nothing was changed.",
            ));
        }
        match callosum_call(
            calls,
            OVERRIDE,
            json!({"incident_id": incident, "preview_digest": preview.preview_digest}),
        )
        .await
        {
            Ok(value) if value.is_object() => {
                return output_line(
                    output.out,
                    format_args!("Permissions resumed on this computer."),
                );
            }
            Err(error) if refused_as(&error, "recovery_preview_changed") => {
                output_line(
                    output.out,
                    format_args!("The computers we're waiting for changed. Nothing was released."),
                )?;
            }
            Err(error) if refused_as(&error, "operator_declined") => {
                return Err(message("Permissions stay paused. Nothing was changed."));
            }
            _ => return Err(unavailable()),
        }
    }
}
