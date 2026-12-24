use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::super::ck_terminal_confirm::why_not_asked;
use super::{
    format_json_output, json, message, output_line, status, switch_failure, switch_hub,
    terminal_safe_string, time, CallFailure, CkError, Duration, Instant, ModuleCalls, Output,
    Value, Write, DEFAULT_WAIT, POLL_INTERVAL, REGISTRY, TIMEOUT_EXIT_CODE,
};

const REPORT: &str = "hub.join_report";
pub(super) const APPLY: &str = "hub.join_apply";
pub(super) const CANCEL: &str = "hub.join_cancel";
const STATUS: &str = "hub.join_status";
/// A first computer can take more than a minute to bring its projects and
/// Fonsos here, after both computers are on the hub.
const REPORT_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long the message bus may take to reach a hub that is chosen already.
const LINK_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long a computer that was paired a moment ago may take to name its hub.
const HUB_CLAIM_WAIT: Duration = Duration::from_secs(60);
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
    #[serde(default)]
    agents: Vec<CarriedAgent>,
    #[serde(default)]
    staying: Vec<StayingAgent>,
    residence: Option<Residence>,
}

#[derive(Deserialize)]
struct CarriedAgent {
    name: String,
    #[serde(default)]
    returning: bool,
}

#[derive(Deserialize)]
struct StayingAgent {
    name: String,
    holder: String,
    holder_name: Option<String>,
}

#[derive(Deserialize)]
struct Residence {
    read_at_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum IdChange {
    Project {
        old_id: String,
        new_id: String,
    },
    Agent {
        old_id: String,
        new_id: String,
    },
    AgentName {
        agent_id: String,
        old_name: String,
        new_name: String,
    },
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

/// The hub that joining `computer` leads to, once one of the two named it.
fn fleet_hub<'a>(roster: &'a status::Roster, computer: &str) -> Result<Option<&'a str>, CkError> {
    let claimed = roster.find(computer, false)?.conflicting_hub()?;
    let unpaired = roster.unpaired_hub.as_ref();
    Ok(claimed
        .or(roster.hub_fingerprint()?)
        .or_else(|| unpaired.and_then(|hub| hub["fingerprint"].as_str())))
}

pub(super) async fn run(
    calls: &mut impl ModuleCalls,
    mut roster: status::Roster,
    computer: &str,
    mut output: Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    // Right after a pairing, the other computer hasn't said yet which hub it uses.
    let mut poll = Poll::new(HUB_CLAIM_WAIT);
    let mut told = false;
    while fleet_hub(&roster, computer)?.is_none() && poll.tick().await {
        if !told {
            told = true;
            let name = roster.find(computer, false)?.display_name();
            output_line(output.err, format_args!("Waiting for {name}…"))?;
        } else if let Ok(read) = status::read_roster(calls).await {
            roster = read;
        }
    }
    let roster = &roster;
    let current = roster.hub_fingerprint()?;
    let unpaired = roster.unpaired_hub.as_ref();
    let fleet = fleet_hub(roster, computer)?.ok_or_else(|| {
        message("Not joined: the other computer hasn't named its hub yet. Check that it's on and connected, then try again.")
    })?;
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
        // A declined or timed-out join leaves the hub selected, and Connected
        // Devices can select it by itself after a pairing. A pending join is
        // resumed only if it belongs to the link we have now.
        let (id, state) = resume(calls, &name, output.err).await?;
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

pub(super) async fn cancel(
    calls: &mut impl ModuleCalls,
    output: Output<'_, impl Write, impl Write>,
    verbose: bool,
) -> Result<(), CkError> {
    const UNCONFIRMED: &str =
        "Could not confirm the cancellation; check `ck hub status` before retrying.";
    let result = match registry_call(calls, CANCEL, json!({})).await {
        Ok(result) => result,
        Err(CallFailure::Refused(refusal)) => {
            let code = refusal.code.as_str();
            let not_asked = (code == "operator_presence_unavailable")
                .then(|| why_not_asked(refusal.detail.as_ref()))
                .flatten()
                .map(|why| format!("Nothing was cancelled: {why}."));
            let reason = match code {
                "no_join_pending" => "No confirmed hub join is waiting, so there is nothing to cancel.",
                "join_not_cancellable" => "The join has already started changing keys or records and can only finish now. Run `ck hub status` to follow it.",
                "operator_declined" => "The join continues: it wasn't confirmed that it's you (the question was declined or closed, or the password was wrong).",
                "operator_presence_unavailable" => match &not_asked {
                    Some(why) => why,
                    None => "Nothing was cancelled. Verifying it's you didn't complete.",
                },
                "hub_unavailable" => "The hub connection isn't ready yet; try again shortly.",
                _ => UNCONFIRMED,
            };
            if output.json_output.enabled {
                let value = output
                    .json_output
                    .value(&json!({"code": code, "message": reason}));
                output_line(output.out, format_args!("{}", format_json_output(&value)?))?;
            } else if verbose {
                output_line(output.err, format_args!("{reason}"))?;
            } else {
                return Err(message(reason));
            }
            if verbose {
                let code = terminal_safe_string(code);
                output_line(output.err, format_args!("Refusal code: {code}"))?;
            }
            return Err(CkError::RenderedExit { exit_code: 1 });
        }
        Err(_) => return Err(message(UNCONFIRMED)),
    };
    let hub_id = result["hub_id"]
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let Some(hub_id) = hub_id.filter(|_| result["cancelled"] == true) else {
        return Err(message(UNCONFIRMED));
    };
    if output.json_output.enabled {
        let value = output
            .json_output
            .value(&json!({"cancelled": true, "hub_id": hub_id}));
        output_line(output.out, format_args!("{}", format_json_output(&value)?))
    } else {
        output_line(output.out, format_args!("Hub join cancelled. This computer keeps using its current hub records; run `ck hub status` to check."))
    }
}

/// The join that belongs to the hub this computer is on. Connected Devices
/// chooses a hub by itself right after a pairing, and the message bus then needs
/// up to a minute to get there.
async fn resume(
    calls: &mut impl ModuleCalls,
    name: &str,
    err: &mut impl Write,
) -> Result<(String, JoinState), CkError> {
    let mut poll = Poll::new(LINK_WAIT);
    let mut told = false;
    while poll.tick().await {
        if let Some(found) = resume_now(calls).await? {
            return Ok(found);
        }
        if !told {
            told = true;
            output_line(err, format_args!("Connecting to the hub on {name}…"))?;
        }
    }
    Err(message(STILL_CONNECTING))
}

/// `None` while this computer is still on its way to the hub.
async fn resume_now(calls: &mut impl ModuleCalls) -> Result<Option<(String, JoinState)>, CkError> {
    let Ok(bus) = status::read_bus(calls, None).await else {
        return Ok(None);
    };
    let Some(id) = bus.linked_id() else {
        return Ok(None);
    };
    let status = read_join_status(calls)
        .await
        .map_err(|_| message("Could not check whether a join is waiting. Try again shortly."))?;
    match status.state {
        JoinState::None | JoinState::Done => {
            if status::has_records_of(calls, id).await {
                Err(message(SAME_HUB))
            } else {
                Ok(Some((id.to_owned(), JoinState::Connecting)))
            }
        }
        JoinState::JoinPending | JoinState::Applying if status.hub_id.as_deref() == Some(id) => {
            Ok(Some((id.to_owned(), status.state)))
        }
        _ => Ok(None),
    }
}

async fn registry_call(
    calls: &mut impl ModuleCalls,
    method: &str,
    params: Value,
) -> Result<Value, CallFailure> {
    status::result(calls.call(REGISTRY, method, params).await?)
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

/// How the wait for a join report ended.
enum Awaited {
    Report(Box<Report>, Value),
    /// This computer had no projects or Fonsos of its own, so there was nothing
    /// to merge: Agents and Projects took over the fleet's records by itself and
    /// never writes a report.
    Arrived,
    TimedOut,
}

async fn await_report(
    calls: &mut impl ModuleCalls,
    hub_id: &str,
    previous: Option<&str>,
) -> Result<Awaited, CkError> {
    let unreadable = || message("Could not read the join report. Try again shortly.");
    let mut poll = Poll::new(REPORT_WAIT);
    while poll.tick().await {
        let Ok(reply) =
            time::timeout_at(poll.deadline, registry_call(calls, REPORT, json!({}))).await
        else {
            break;
        };
        match reply {
            Ok(value) if value["state"] == "none" => {}
            Ok(value) => {
                let report = Report::deserialize(&value).map_err(|_| unreadable())?;
                if report.hub_id != hub_id {
                    return Err(message("The join report is for a different hub. Check `ck hub status` before retrying."));
                }
                return Ok(Awaited::Report(Box::new(report), value));
            }
            Err(CallFailure::Refused(refusal)) => match refusal.code.as_str() {
                "join_keys_pending" => continue,
                "no_join_pending" => {}
                "pending_writes" => return Err(pending_writes(&refusal, previous)),
                "hub_unavailable" => {
                    return Err(message(
                        "The fleet's hub did not answer. Try again when it reconnects.",
                    ))
                }
                code => return Err(join_refusal(code).map_or_else(unreadable, message)),
            },
            Err(_) => return Err(unreadable()),
        }
        if time::timeout_at(poll.deadline, status::has_records_of(calls, hub_id)).await == Ok(true)
        {
            return Ok(Awaited::Arrived);
        }
    }
    Ok(Awaited::TimedOut)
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
        let (report, value) = match await_report(calls, hub_id, previous).await? {
            Awaited::Report(report, value) => (*report, value),
            Awaited::Arrived => {
                snapshot.state = JoinState::Done;
                if !output.json_output.enabled {
                    let text = "The projects and Fonsos of your other computers are here now.";
                    output_line(output.out, format_args!("Joined the hub on {name}. {text}"))?;
                }
                return Ok(());
            }
            Awaited::TimedOut => {
                output_line(output.err, format_args!("{REPORT_TIMEOUT}"))?;
                return timed_out(output.err, "This computer stays on the fleet's hub.");
            }
        };
        snapshot.report = Some(value);
        if !output.json_output.enabled {
            write_report(output.out, name, &report)?;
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
        write_id_changes(output.out, &snapshot.id_changes)?;
        output_line(output.out, format_args!("done"))?;
    }
    Ok(())
}

fn write_report(out: &mut impl Write, name: &str, report: &Report) -> Result<(), CkError> {
    output_line(out, format_args!("Joining the hub on {name}:"))?;
    for line in &report.summary {
        output_line(out, format_args!("{line}"))?;
    }
    if !report.agents.is_empty() {
        if let Some(residence) = &report.residence {
            let age = location_age(residence.read_at_ms, SystemTime::now());
            output_line(
                out,
                format_args!("Fonsos carried (location checked {age}):"),
            )?;
        } else {
            output_line(out, format_args!("Fonsos carried:"))?;
        }
        for agent in &report.agents {
            let name = terminal_safe_string(&agent.name);
            let returning = if agent.returning { " (returning)" } else { "" };
            output_line(out, format_args!("  {name}{returning}"))?;
        }
    }
    if !report.staying.is_empty() {
        output_line(out, format_args!("These Fonsos stay in the old fleet:"))?;
        for agent in &report.staying {
            let name = terminal_safe_string(&agent.name);
            let holder =
                terminal_safe_string(agent.holder_name.as_deref().unwrap_or(&agent.holder));
            output_line(out, format_args!("  {name} (held by {holder})"))?;
        }
    }
    Ok(())
}

fn location_age(read_at_ms: u64, now: SystemTime) -> String {
    let age = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(Duration::from_millis(read_at_ms))
        .as_secs();
    match age {
        0 => "just now".to_owned(),
        1..=59 => format!("{age} sec ago"),
        60..=3_599 => format!("{} min ago", age / 60),
        3_600..=86_399 => format!("{} hr ago", age / 3_600),
        86_400..=172_799 => "1 day ago".to_owned(),
        _ => format!("{} days ago", age / 86_400),
    }
}

pub(super) fn write_id_changes(out: &mut impl Write, changes: &[IdChange]) -> Result<(), CkError> {
    let mut projects = 0;
    let mut agents = 0;
    for change in changes {
        match change {
            IdChange::Project { .. } => projects += 1,
            IdChange::Agent { .. } => agents += 1,
            IdChange::AgentName { .. } => {}
        }
    }
    output_line(
        out,
        format_args!("Project ID changes: {projects}; Fonso ID changes: {agents}."),
    )?;
    for change in changes {
        if let IdChange::AgentName {
            old_name, new_name, ..
        } = change
        {
            let old = terminal_safe_string(old_name);
            let new = terminal_safe_string(new_name);
            output_line(out, format_args!("Fonso {old} is renamed {new}"))?;
        }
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
        "operator_presence_unavailable" => {
            return message(match why_not_asked(refusal.detail.as_ref()) {
                Some(why) => format!("Not joined: {why}. Run `ck hub join` again when you can verify it's you on this computer."),
                None => "Not joined. Verifying it's you didn't complete. Try again when you can verify it's you on this computer.".into(),
            })
        }
        code => return join_refusal(code).map_or_else(unconfirmed, message),
    })
}

fn join_refusal(code: &str) -> Option<&'static str> {
    Some(match code {
        "join_residence_unknown" => "This computer hasn't confirmed where its Fonsos run yet, so run `ck hub join` again shortly.",
        "join_agent_retired_in_fleet" => "A Fonso that's live on this computer is already retired in the selected fleet.",
        "join_agent_conflict" => "A Fonso's role or relationships conflict with the selected fleet's records.",
        "join_agent_held_in_fleet" => "Another computer in the selected fleet already holds a Fonso this computer would carry.",
        "join_agent_name_unavailable" => "There is no available name for one of the Fonsos in the selected fleet.",
        "join_record_refused" => "The selected fleet would not accept one of this computer's records.",
        "join_hub_replaced" => "The hub has changed, so switch back to the hub this join was for before trying again.",
        "join_not_cancellable" => "The join has already started changing this computer and can only finish.",
        "join_member_removed" => "This computer was removed from that fleet and must be readmitted there before it can join.",
        _ => return None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_age_uses_the_report_timestamp_in_milliseconds() {
        let now = UNIX_EPOCH + Duration::from_millis(182_000);
        assert_eq!(location_age(700, now), "3 min ago");
        assert_eq!(location_age(180_900, now), "1 sec ago");
        assert_eq!(location_age(185_000, now), "just now");
    }
}
