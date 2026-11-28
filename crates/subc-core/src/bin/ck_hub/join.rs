use serde::{Deserialize, Serialize};

use super::{
    format_json_output, json, message, output_line, status, switch_failure, switch_hub,
    terminal_safe_string, time, CallFailure, CkError, Duration, Instant, ModuleCalls, Output,
    Value, Write, DEFAULT_WAIT, POLL_INTERVAL, REGISTRY, TIMEOUT_EXIT_CODE,
};

const REPORT: &str = "hub.join_report";
pub(super) const APPLY: &str = "hub.join_apply";
const STATUS: &str = "hub.join_status";
const REPORT_WAIT: Duration = Duration::from_secs(60);
const STILL_CONNECTING: &str = "This computer is still connecting to the hub. Try again shortly.";
const SAME_HUB: &str = "Not joined: already on the same hub.";
const REPORT_TIMEOUT: &str = "A computer that's already in the fleet must be awake and connected. Run `ck hub join` again then.";

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReportState {
    Review,
    Applying,
    Done,
}

#[derive(Deserialize)]
struct Report {
    state: ReportState,
    hub_id: String,
    report_digest: String,
    summary: Vec<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    Project,
    Agent,
}

#[derive(Deserialize, Serialize)]
struct IdChange {
    kind: ChangeKind,
    old_id: String,
    new_id: String,
}

#[derive(Deserialize)]
struct Applied {
    id_changes: Vec<IdChange>,
}

#[derive(Deserialize)]
struct JoinStatus {
    state: JoinState,
    hub_id: Option<String>,
    id_changes: Vec<IdChange>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum JoinState {
    None,
    Connecting,
    JoinPending,
    Applying,
    Done,
}

#[derive(Serialize)]
struct ResultSnapshot {
    hub_id: Option<String>,
    report: Option<Value>,
    id_changes: Vec<IdChange>,
    state: JoinState,
}

pub(super) async fn run(
    calls: &mut impl ModuleCalls,
    roster: &status::Roster,
    computer: &str,
    mut output: Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    let selected = roster.find(computer, false)?;
    let current = roster.hub_fingerprint()?;
    let unpaired = roster.unpaired_hub.as_ref();
    let fleet = selected
        .conflicting_hub()?
        .or(current)
        .or_else(|| unpaired.and_then(|hub| hub["fingerprint"].as_str()))
        .ok_or_else(|| message("Not joined: no fleet hub was reported."))?;
    let hub = roster.computer_by_fingerprint(fleet).ok_or_else(|| {
        let name = unpaired
            .filter(|hub| hub["fingerprint"] == fleet)
            .and_then(|hub| hub["name"].as_str())
            .unwrap_or(fleet);
        message(format!("Pair with {} first.", terminal_safe_string(name)))
    })?;
    let name = hub.display_name();
    let mut snapshot = ResultSnapshot {
        hub_id: None,
        report: None,
        id_changes: Vec::new(),
        state: JoinState::Connecting,
    };
    let result = if current == Some(fleet) {
        // A declined or timed-out join leaves the hub selected. Resume only
        // if the pending join belongs to the link we have now.
        let (id, state) = resume(calls).await?;
        snapshot.hub_id = Some(id);
        snapshot.state = state;
        join(calls, &name, None, &mut snapshot, &mut output).await
    } else {
        let previous = current.map(|fp| {
            roster.computer_by_fingerprint(fp).map_or_else(
                || fp.to_owned(),
                status::Computer::display_name_or_fingerprint,
            )
        });
        let old = status::old_hub_id(calls, "Not joined").await?;
        switch_hub(calls, json!({"fingerprint": fleet}))
            .await
            .map_err(|error| switch_failure("Not joined", &error))?;
        if let Some(id) = wait_for_link(calls, old.as_deref()).await {
            snapshot.hub_id = Some(id);
            snapshot.state = JoinState::JoinPending;
            join(
                calls,
                &name,
                previous.as_deref(),
                &mut snapshot,
                &mut output,
            )
            .await
        } else {
            timed_out(output.err, STILL_CONNECTING)
        }
    };
    if output.json_output.enabled {
        let value = output.json_output.value(&serde_json::to_value(&snapshot)?);
        output_line(output.out, format_args!("{}", format_json_output(&value)?))?;
    }
    result
}

async fn resume(calls: &mut impl ModuleCalls) -> Result<(String, JoinState), CkError> {
    let bus = status::read_bus(calls, None)
        .await
        .map_err(|_| message(STILL_CONNECTING))?;
    let id = bus.linked_id().ok_or_else(|| message(STILL_CONNECTING))?;
    let status = read_join_status(calls)
        .await
        .map_err(|_| message("Could not check whether a join is waiting. Try again shortly."))?;
    match status.state {
        JoinState::None | JoinState::Done => Err(message(SAME_HUB)),
        JoinState::JoinPending | JoinState::Applying if status.hub_id.as_deref() == Some(id) => {
            Ok((id.to_owned(), status.state))
        }
        _ => Err(message(STILL_CONNECTING)),
    }
}

async fn registry_call(
    calls: &mut impl ModuleCalls,
    method: &str,
    params: Value,
) -> Result<Value, CallFailure> {
    status::registry_result(calls.call(REGISTRY, method, params).await?)
}

async fn read_join_status(calls: &mut impl ModuleCalls) -> Result<JoinStatus, CallFailure> {
    serde_json::from_value(registry_call(calls, STATUS, json!({})).await?)
        .map_err(|_| CallFailure::NoReply)
}

struct Poll {
    deadline: Instant,
    ticker: time::Interval,
}

impl Poll {
    fn new(wait: Duration) -> Self {
        let mut ticker = time::interval(POLL_INTERVAL);
        ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        Self {
            deadline: Instant::now() + wait,
            ticker,
        }
    }

    async fn tick(&mut self) -> bool {
        time::timeout_at(self.deadline, self.ticker.tick())
            .await
            .is_ok()
            && Instant::now() < self.deadline
    }
}

async fn wait_for_link(calls: &mut impl ModuleCalls, old_id: Option<&str>) -> Option<String> {
    let mut poll = Poll::new(DEFAULT_WAIT);
    while poll.tick().await {
        let sample = time::timeout_at(poll.deadline, status::read_bus(calls, None))
            .await
            .ok()?;
        if let Some(id) = sample
            .as_ref()
            .ok()
            .and_then(|bus| bus.linked_id_if_changed(old_id))
        {
            return Some(id.to_owned());
        }
    }
    None
}

fn timed_out(err: &mut impl Write, text: &str) -> Result<(), CkError> {
    output_line(err, format_args!("{text}"))?;
    Err(CkError::RenderedExit {
        exit_code: TIMEOUT_EXIT_CODE,
    })
}

async fn await_report(
    calls: &mut impl ModuleCalls,
    hub_id: &str,
    previous: Option<&str>,
) -> Result<Option<(Report, Value)>, CkError> {
    let unreadable = || message("Could not read the join report. Try again shortly.");
    let mut poll = Poll::new(REPORT_WAIT);
    while poll.tick().await {
        let Ok(reply) =
            time::timeout_at(poll.deadline, registry_call(calls, REPORT, json!({}))).await
        else {
            break;
        };
        match reply {
            Ok(value) if value["state"] == "none" => continue,
            Ok(value) => {
                let report = Report::deserialize(&value).map_err(|_| unreadable())?;
                if report.hub_id != hub_id {
                    return Err(message("The join report is for a different hub. Check `ck hub status` before retrying."));
                }
                return Ok(Some((report, value)));
            }
            Err(CallFailure::Refused(refusal)) => match refusal.code.as_str() {
                "join_keys_pending" | "no_join_pending" => continue,
                "pending_writes" => return Err(pending_writes(&refusal, previous)),
                "hub_unavailable" => {
                    return Err(message(
                        "The fleet's hub did not answer. Try again when it reconnects.",
                    ))
                }
                _ => return Err(unreadable()),
            },
            Err(_) => return Err(unreadable()),
        }
    }
    Ok(None)
}

async fn join(
    calls: &mut impl ModuleCalls,
    name: &str,
    previous: Option<&str>,
    snapshot: &mut ResultSnapshot,
    output: &mut Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    let hub_id = snapshot.hub_id.as_deref().expect("linked hub");
    for refreshed in [false, true] {
        let Some((report, value)) = await_report(calls, hub_id, previous).await? else {
            output_line(output.err, format_args!("{REPORT_TIMEOUT}"))?;
            return timed_out(output.err, "This computer stays on the fleet's hub.");
        };
        snapshot.report = Some(value);
        if !output.json_output.enabled {
            output_line(output.out, format_args!("Joining the hub on {name}:"))?;
            for line in report.summary {
                output_line(output.out, format_args!("{line}"))?;
            }
            // The report must be visible before the confirmation prompt appears.
            output
                .out
                .flush()
                .map_err(|error| message(error.to_string()))?;
        }

        if !matches!(report.state, ReportState::Review) {
            snapshot.state = JoinState::Applying;
            break;
        }
        let reply =
            registry_call(calls, APPLY, json!({"report_digest": report.report_digest})).await;
        match reply {
            Ok(value) => {
                snapshot.state = JoinState::Applying;
                let applied: Applied = serde_json::from_value(value).map_err(|_| unconfirmed())?;
                snapshot.id_changes = applied.id_changes;
                break;
            }
            Err(CallFailure::Refused(refusal))
                if refusal.code == "join_report_changed" && !refreshed =>
            {
                continue
            }
            Err(error) => return Err(apply_failure(error, previous)),
        }
    }

    let Some(changes) = wait_for_completion(calls, hub_id).await else {
        return timed_out(output.err, "Stopped waiting. The join carries on by itself; run `ck hub status` to see its progress.");
    };
    snapshot.state = JoinState::Done;
    snapshot.id_changes = changes;
    if !output.json_output.enabled {
        let projects = snapshot
            .id_changes
            .iter()
            .filter(|change| change.kind == ChangeKind::Project)
            .count();
        let agents = snapshot.id_changes.len() - projects;
        output_line(
            output.out,
            format_args!("Project ID changes: {projects}; agent ID changes: {agents}."),
        )?;
        output_line(output.out, format_args!("done"))?;
    }
    Ok(())
}

fn unconfirmed() -> CkError {
    message("Could not confirm the join. Check `ck hub status` before retrying.")
}

fn apply_failure(error: CallFailure, previous: Option<&str>) -> CkError {
    let CallFailure::Refused(refusal) = error else {
        return unconfirmed();
    };
    message(match refusal.code.as_str() {
        "pending_writes" => return pending_writes(&refusal, previous),
        "no_join_pending" => "No join is waiting for confirmation. Run `ck hub status` to check the hub.",
        "join_report_changed" => "The join report changed again. Run `ck hub join` again to review it.",
        "operator_declined" => "Not joined. This computer is on the fleet's hub, but its shared records wait until you run `ck hub join` again.",
        "operator_presence_unavailable" => "The join confirmation prompt couldn't be shown. Try again when you can confirm the join on this computer.",
        _ => return unconfirmed(),
    })
}

fn pending_writes(refusal: &super::ErrorBody, previous: Option<&str>) -> CkError {
    let count = refusal
        .detail
        .as_ref()
        .and_then(|detail| detail["count"].as_u64())
        .map_or_else(String::new, |count| format!("{count} "));
    let switch_back = match previous {
        Some(previous) => format!("Switch back to it with `ck callosum hub set {previous}`"),
        None => "Switch back to the computer that was its hub before with `ck callosum hub set`"
            .to_owned(),
    };
    message(format!("This computer has {count}changes its previous hub hasn't confirmed yet. {switch_back}, wait a moment, then run `ck hub join` again."))
}

async fn wait_for_completion(calls: &mut impl ModuleCalls, hub_id: &str) -> Option<Vec<IdChange>> {
    let mut poll = Poll::new(DEFAULT_WAIT);
    while poll.tick().await {
        let sample = time::timeout_at(poll.deadline, read_join_status(calls))
            .await
            .ok()?;
        if let Ok(status) = sample {
            if status.state == JoinState::Done && status.hub_id.as_deref() == Some(hub_id) {
                return Some(status.id_changes);
            }
        }
    }
    None
}
