//! Review and follow a reconciliation on the main computer already selected.

use std::{borrow::Cow, collections::BTreeMap, path::Path, process::Stdio};

use serde::Deserialize;
use serde_json::{json, Value};
use subc_core::setup::{callosum, part_name, presentation::plain};

use super::super::{ck_terminal_confirm, running_executable, terminal_safe_string};
use super::{
    join::{self, Stop},
    message, refusal, status, CallFailure, CkError, Duration, Instant, ModuleCalls, POLL_INTERVAL,
};
use report::Report;

pub(super) mod permissions;
pub(super) mod report;
mod stream;
pub(super) mod terminal;
pub(super) use permissions::{resume_permissions, OVERRIDE};

pub(super) const STATUS: &str = "hub.reconcile_status";
pub(super) const REPORT: &str = "hub.reconcile_report";
pub(super) const APPLY: &str = "hub.reconcile_apply";
const COMPUTERS: &str = "callosum.computers_read";
const CHANGED: &str = "The lists changed since you looked. Review what is new.";
const BLOCKED: &str = "Something in these lists can't be joined automatically.";
const NOTHING_WAITS: &str = "No permissions are waiting to resume.";
/// How long a review waits for parts on this computer to pause their shared
/// permissions. Right after a start that takes seconds; a part that is too old
/// to pause never does, so waiting longer wouldn't help.
const PAUSE_WAIT: Duration = Duration::from_secs(10);

type Choices = BTreeMap<String, String>;

pub(super) trait Front {
    fn preview_split(&mut self, preview: Preview<'_>) -> Result<(), Stop>;
    fn ask_split(
        &mut self,
        report: &Report,
        retained: Choices,
        offline: &[String],
    ) -> Result<Choices, Stop>;
    fn ask_remove_again(&mut self, name: &str) -> Result<(), Stop>;
    fn split_phase(&mut self, phase: Phase<'_>, counts: Option<(u64, u64)>) -> Result<(), Stop>;
    fn split_started(&mut self) {}
    fn split_verified(&mut self) {}
    fn split_interrupted(&mut self) -> Result<(), Stop> {
        Ok(())
    }
    fn split_done(&mut self, backup: &str, paused: Option<Paused<'_>>) -> Result<(), Stop>;
    fn split_read_only(&self) -> bool;
    fn split_is_stream(&self) -> bool {
        false
    }
}

pub(super) struct Preview<'a> {
    pub(super) report: &'a Report,
    pub(super) previous: Option<&'a Report>,
    pub(super) blockers: &'a [String],
    pub(super) offline: &'a [String],
}

/// What a finished join still waits for before permissions count again.
#[derive(Clone, Copy)]
pub(super) struct Paused<'a> {
    pub(super) offline: &'a [String],
    /// Parts of CortexKit on this computer, by the names that people know.
    pub(super) blocked_parts: &'a [String],
}

#[derive(Clone, Copy)]
pub(super) enum Phase<'a> {
    Comparing,
    /// The names of the parts on this computer that haven't paused yet.
    WaitingForParts(&'a [String]),
    Confirming,
    Joining,
    WaitingPermissions,
    RemovingAgain,
}

impl Phase<'_> {
    fn description(self) -> (&'static str, Cow<'static, str>) {
        let (kind, text) = match self {
            Self::Comparing => ("comparing_lists", "Comparing the shared lists."),
            // Nothing is joined yet, so for an app this still belongs to the
            // comparison, which every app that shows split lists knows.
            Self::WaitingForParts(parts) => {
                let whose = if parts.len() == 1 { "its" } else { "their" };
                let text = format!(
                    "Waiting for {} to pause {whose} shared permissions.",
                    listed(parts)
                );
                return ("comparing_lists", text.into());
            }
            Self::Confirming => (
                "joining_lists",
                "Joining the shared lists. This computer may ask you to verify it's you.",
            ),
            Self::Joining => ("joining_lists", "Joining the shared lists."),
            Self::WaitingPermissions => ("waiting_permissions", "Waiting for permissions."),
            Self::RemovingAgain => (
                "comparing_lists",
                "Removing the computer again. This computer may ask you to verify it's you.",
            ),
        };
        (kind, text.into())
    }
}

#[derive(Deserialize)]
pub(super) struct Blocker {
    kind: String,
    action: Option<String>,
    removed_box_id: Option<String>,
    message: Option<String>,
    /// Names that other computers gave themselves. Any JSON is accepted, because
    /// a later kind of blocker may use this member for something else.
    #[serde(default)]
    computers: Value,
}

impl Blocker {
    fn remove_again(&self) -> Option<&str> {
        (self.kind == "member_removed_reopened"
            && self.action.as_deref() == Some("remove_again_now"))
        .then_some(self.removed_box_id.as_deref())
        .flatten()
    }

    fn sentence(&self, computers: &Computers) -> String {
        match self.kind.as_str() {
            "member_removed_reopened" if self.remove_again().is_some() => {
                let name = computers.name(self.remove_again().unwrap_or_default());
                format!("\"{name}\" was removed, but is on the list of your computers again.")
            }
            "membership_conflict" => {
                "Another change to the list of your computers is in the way.".into()
            }
            "authority_conflict" => {
                "Another computer changed permissions or ownership in the lost part.".into()
            }
            "open_moves_or_archives" => {
                "A Fonso is being moved, or an archive isn't finished. Wait for it, then try again."
                    .into()
            }
            "computers_too_old" => {
                let names: Vec<_> = app_texts(&self.computers)
                    .map(|name| format!("\"{name}\""))
                    .collect();
                match &self.message {
                    _ if !names.is_empty() => {
                        format!("CortexKit is too old on {}.", names.join(", "))
                    }
                    Some(message) => message.clone(),
                    None => "CortexKit is too old on one of your other computers.".into(),
                }
            }
            _ => self.message.clone().unwrap_or_else(|| BLOCKED.into()),
        }
    }
}

#[derive(Default, Deserialize)]
struct Computers {
    computers: Vec<Computer>,
}

#[derive(Deserialize)]
struct Computer {
    machine_id: String,
    fingerprint: String,
    name: Option<String>,
}

fn is_computer_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl Computers {
    async fn read(calls: &mut impl ModuleCalls) -> Self {
        callosum_call(calls, COMPUTERS, json!({}))
            .await
            .ok()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    fn find(&self, id: &str) -> Option<&Computer> {
        let mut rows = self.computers.iter().filter(|row| row.machine_id == id);
        let row = rows.next()?;
        (rows.next().is_none() && is_computer_id(id) && is_computer_id(&row.fingerprint))
            .then_some(row)
    }

    fn name(&self, id: &str) -> String {
        self.find(id)
            .and_then(|row| row.name.as_deref())
            .filter(|name| !name.trim().is_empty())
            .map_or_else(
                || {
                    if is_computer_id(id) {
                        id[..8].to_owned()
                    } else {
                        "an unnamed computer".into()
                    }
                },
                str::to_owned,
            )
    }

    fn names(&self, ids: &[String]) -> Vec<String> {
        ids.iter().map(|id| self.name(id)).collect()
    }
}

#[derive(Default, Deserialize)]
struct Recovery {
    phase: String,
    #[serde(default)]
    missing_witnesses: Vec<String>,
    /// IDs of the modules on this computer that haven't confirmed yet that they
    /// paused their shared permissions. They are asked to as soon as the split is
    /// found, and a join is refused while one of them is left. Older versions of
    /// the service leave this list out.
    #[serde(default)]
    blocked_modules: Value,
}

impl Recovery {
    fn released(&self) -> bool {
        matches!(self.phase.as_str(), "complete" | "overridden")
    }

    fn blocked_parts(&self) -> Vec<String> {
        part_names(&self.blocked_modules)
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    None,
    PendingReview,
    Running,
    WaitingPermissions,
    Done,
    Failed,
}

#[derive(Deserialize)]
struct Status {
    state: State,
    incident_id: Option<String>,
    phase: Option<String>,
    done: Option<u64>,
    total: Option<u64>,
    backup_path: Option<String>,
    permission_recovery: Option<Recovery>,
}

async fn read_status(calls: &mut impl ModuleCalls) -> Result<Status, CallFailure> {
    decode(join::registry_call(calls, STATUS, json!({})).await?)
}

pub(super) async fn needs_review(calls: &mut impl ModuleCalls) -> bool {
    read_status(calls)
        .await
        .is_ok_and(|status| matches!(status.state, State::PendingReview))
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, CallFailure> {
    serde_json::from_value(value).map_err(|_| CallFailure::NoReply)
}

fn refused_as(error: &CallFailure, code: &str) -> bool {
    matches!(error, CallFailure::Refused(error) if error.code == code)
}

fn unsupported(error: &CallFailure) -> bool {
    [
        "unknown_op",
        "unknown_operation",
        "unknown_method",
        "method_not_found",
    ]
    .iter()
    .any(|code| refused_as(error, code))
}

async fn callosum_call(
    calls: &mut impl ModuleCalls,
    method: &str,
    params: Value,
) -> Result<Value, CallFailure> {
    let value = calls.call(callosum::MODULE, method, params).await?;
    Ok(value.get("result").cloned().unwrap_or(value))
}

fn app_text(text: &str) -> String {
    plain(text, 160)
}

/// The texts in a list that another program wrote, without empty ones.
fn app_texts(list: &Value) -> impl Iterator<Item = String> + '_ {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(app_text)
        .filter(|text| !text.is_empty())
}

/// What people call the modules in a list of module IDs. A module that `ck` has
/// no name for keeps its ID, so that the person can at least ask about it.
fn part_names(modules: &Value) -> Vec<String> {
    app_texts(modules)
        .map(|id| part_name(&id).to_owned())
        .collect()
}

/// Names in a sentence: "A", "A and B" or "A, B and C".
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [name] => name.clone(),
        [names @ .., last] => format!("{} and {last}", names.join(", ")),
    }
}

/// Says which parts on this computer still hold up the permissions, as the
/// beginning of a sentence. Without names it speaks of a part in general.
pub(super) fn parts_not_paused(parts: &[String]) -> String {
    match parts {
        [] => "a part of CortexKit on this computer hasn't paused its shared permissions".into(),
        [part] => format!("{part} on this computer hasn't paused its shared permissions"),
        parts => format!(
            "{} on this computer haven't paused their shared permissions",
            listed(parts)
        ),
    }
}

pub(super) async fn try_named(
    calls: &mut impl ModuleCalls,
    roster: &status::Roster,
    computer: &str,
    front: &mut impl Front,
) -> Result<bool, Stop> {
    if roster.hub_fingerprint().ok().flatten().is_some_and(|hub| {
        join::target(roster, computer).is_ok_and(|target| target.fingerprint == hub)
    }) {
        try_join(calls, front, true).await
    } else {
        Ok(false)
    }
}

/// Only the service can say whether the selected main computer has a split to reconcile.
pub(super) async fn try_join(
    calls: &mut impl ModuleCalls,
    front: &mut impl Front,
    named: bool,
) -> Result<bool, Stop> {
    let status = match read_status(calls).await {
        Ok(status) => status,
        Err(error) if unsupported(&error) => return Ok(false),
        Err(error) => return Err(unread(error)),
    };
    // The service keeps a finished reconciliation. A join that began after it
    // is the one to follow.
    if matches!(status.state, State::Done) && join::is_waiting(calls).await? {
        return Ok(false);
    }
    match status.state {
        State::PendingReview if named => {
            let incident = status
                .incident_id
                .as_deref()
                .ok_or_else(|| unread(CallFailure::NoReply))?;
            review(calls, front, incident).await?;
        }
        State::Running | State::WaitingPermissions | State::Done => {
            watch(calls, front, status).await?
        }
        State::Failed => return Err(refusal::split_failed()),
        // A watcher has no computer to confirm against. Don't fall through to
        // ordinary join approval while this incident is awaiting review.
        State::PendingReview => return Err(Stop::AlreadyJoined(None)),
        State::None => return Ok(false),
    }
    Ok(true)
}

pub(super) async fn parted(calls: &mut impl ModuleCalls) -> Stop {
    match read_status(calls).await {
        Err(error) if unsupported(&error) => refusal::lists_parted(),
        Err(error) => unread(error),
        Ok(_) => refusal::split_retry(),
    }
}

fn unread(error: CallFailure) -> Stop {
    let origin = error.causes(super::REGISTRY);
    refusal::with_origin(refusal::split_unread(), origin)
}

async fn review(
    calls: &mut impl ModuleCalls,
    front: &mut impl Front,
    incident: &str,
) -> Result<(), Stop> {
    let mut previous = None;
    let mut choices = Choices::new();
    let mut stale = false;
    let mut removed: Vec<String> = Vec::new();
    let mut wait_until = None;
    front.split_phase(Phase::Comparing, None)?;
    loop {
        let value = join::registry_call(calls, REPORT, json!({}))
            .await
            .map_err(|error| {
                if unsupported(&error) {
                    refusal::lists_parted()
                } else {
                    unread(error)
                }
            })?;
        let report: Report = decode(value).map_err(unread)?;
        if report.incident_id != incident {
            return Err(refusal::split_retry());
        }
        let witnesses = report
            .permission_recovery
            .as_ref()
            .map_or(&[][..], |info| info.missing_witnesses.as_slice());
        let computers = if !witnesses.is_empty()
            || report
                .blockers
                .iter()
                .any(|blocker| blocker.remove_again().is_some())
        {
            Computers::read(calls).await
        } else {
            Computers::default()
        };
        let blockers: Vec<_> = report
            .blockers
            .iter()
            .map(|blocker| blocker.sentence(&computers))
            .collect();
        let offline = computers.names(witnesses);
        let removable = |id: &str| {
            computers
                .find(id)
                .filter(|_| !removed.iter().any(|old| old == id))
        };
        let parts = report
            .permission_recovery
            .as_ref()
            .map_or_else(Vec::new, Recovery::blocked_parts);
        // The service refuses the join while one of these parts hasn't paused, so
        // wait before anybody has to decide anything. Don't wait if nobody can
        // decide here, or if the join ends at this report for another reason.
        if !parts.is_empty()
            && !front.split_read_only()
            && !report.needs_unknown_choice()
            && !report
                .blockers
                .iter()
                .any(|blocker| blocker.remove_again().is_none())
            && report
                .blockers
                .first()
                .and_then(Blocker::remove_again)
                .is_none_or(|id| removable(id).is_some())
        {
            let until = match wait_until {
                Some(until) => until,
                None => {
                    front.split_phase(Phase::WaitingForParts(&parts), None)?;
                    *wait_until.insert(Instant::now() + PAUSE_WAIT)
                }
            };
            if Instant::now() >= until {
                return Err(refusal::guards_pending(&parts));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
            continue;
        }
        wait_until = None;
        front.preview_split(Preview {
            report: &report,
            previous: previous.as_ref(),
            blockers: &blockers,
            offline: &offline,
        })?;
        if front.split_read_only() {
            return Err(refusal::split_needs_terminal());
        }

        if let Some((blocker, sentence)) = report
            .blockers
            .iter()
            .zip(blockers)
            .find(|(blocker, _)| blocker.remove_again().is_none())
        {
            return Err(refusal::split_blocked(&sentence, &blocker.kind));
        }
        if report.needs_unknown_choice() {
            return Err(refusal::split_blocked(BLOCKED, "unknown"));
        }
        if let Some(blocker) = report.blockers.first() {
            let id = blocker
                .remove_again()
                .expect("only the remove-again blockers can remain");
            let name = computers.name(id);
            let Some(computer) = removable(id) else {
                return Err(refusal::split_remove_unavailable(&name));
            };
            front.ask_remove_again(&name)?;
            front.split_phase(Phase::RemovingAgain, None)?;
            let result = calls
                .remove_computer(&computer.fingerprint, front.split_is_stream())
                .await;
            front.split_verified();
            match result {
                Ok(0) => removed.push(id.to_owned()),
                Ok(code) => return Err(refusal::split_remove_exit(code)),
                Err(error) => return Err(refusal::split_remove_failed(error)),
            }
            if let Some(old) = &previous {
                report.retain_choices(old, &mut choices);
            }
            previous = Some(report);
            continue;
        }
        if let Some(old) = &previous {
            report.retain_choices(old, &mut choices);
        }
        choices = front.ask_split(&report, choices, &offline)?;
        let wire = report
            .wire_choices(&choices)
            .ok_or_else(|| refusal::split_blocked(BLOCKED, "unknown"))?;
        front.split_phase(Phase::Confirming, None)?;
        let reply = join::registry_call(
            calls,
            APPLY,
            json!({"report_digest": report.report_digest, "choices": wire}),
        )
        .await;
        front.split_verified();
        match reply {
            Err(error) if refused_as(&error, "reconcile_report_stale") => {
                if stale {
                    return Err(refusal::split_report_changed());
                }
                stale = true;
                previous = Some(report);
            }
            Err(error) if unsupported(&error) => return Err(refusal::lists_parted()),
            Err(error) if refused_as(&error, "permission_recovery_unavailable") => {
                return Err(refusal::permission_recovery_unavailable())
            }
            Err(CallFailure::Refused(error)) if error.code == "guards_pending" => {
                let parts = error
                    .detail
                    .map_or_else(Vec::new, |detail| part_names(&detail["modules"]));
                return Err(refusal::guards_pending(&parts));
            }
            Err(error) => return Err(refusal::split_apply_failure(error)),
            Ok(value) => {
                let status: Status = decode(value).map_err(unread)?;
                if status.incident_id.as_deref() != Some(incident) {
                    return Err(refusal::split_failed());
                }
                return watch(calls, front, status).await;
            }
        }
    }
}

async fn watch(
    calls: &mut impl ModuleCalls,
    front: &mut impl Front,
    status: Status,
) -> Result<(), Stop> {
    front.split_started();
    if front.split_is_stream() {
        wait(calls, front, status).await
    } else {
        tokio::select! {
            result = wait(calls, front, status) => result,
            Ok(()) = tokio::signal::ctrl_c() => {
                front.split_interrupted()?;
                Err(refusal::split_interrupted())
            },
        }
    }
}

async fn wait(
    calls: &mut impl ModuleCalls,
    front: &mut impl Front,
    mut status: Status,
) -> Result<(), Stop> {
    let incident = status
        .incident_id
        .clone()
        .ok_or_else(refusal::split_failed)?;
    let mut phase = None;
    let mut shown = false;
    loop {
        let counts = status.done.zip(status.total);
        match status.state {
            State::Running => {
                if !shown || phase != status.phase {
                    shown = true;
                    phase.clone_from(&status.phase);
                    front.split_phase(Phase::Joining, counts)?;
                }
            }
            State::WaitingPermissions => {
                front.split_phase(Phase::WaitingPermissions, counts)?;
                let backup = status
                    .backup_path
                    .as_deref()
                    .ok_or_else(refusal::split_failed)?;
                let recovery = status.permission_recovery.unwrap_or_default();
                let blocked_parts = recovery.blocked_parts();
                let offline = if recovery.missing_witnesses.is_empty() {
                    Vec::new()
                } else {
                    Computers::read(calls)
                        .await
                        .names(&recovery.missing_witnesses)
                };
                let paused = Paused {
                    offline: &offline,
                    blocked_parts: &blocked_parts,
                };
                return front.split_done(backup, (!recovery.released()).then_some(paused));
            }
            State::Done => {
                let backup = status
                    .backup_path
                    .as_deref()
                    .ok_or_else(refusal::split_failed)?;
                return front.split_done(backup, None);
            }
            State::None | State::PendingReview | State::Failed => {
                return Err(refusal::split_failed())
            }
        }
        let mut missed = 0;
        status = loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            match read_status(calls).await {
                Ok(status) if status.incident_id.as_deref() == Some(incident.as_str()) => {
                    break status
                }
                Err(CallFailure::NoReply | CallFailure::RouteRefused(_)) if missed < 2 => {
                    missed += 1
                }
                _ => return Err(refusal::split_status_lost()),
            }
        };
    }
}

/// Use the ordinary delegated command, with the same connection as the preview.
pub(super) async fn remove_computer(
    publication: &Path,
    fingerprint: &str,
    stream: bool,
) -> Result<i32, CkError> {
    ck_terminal_confirm::finish();
    let mut child = tokio::process::Command::new(running_executable()?);
    child.args(["callosum", "devices", "remove", fingerprint]);
    child.env("SUBC_CONNECTION_FILE", publication);
    if stream {
        child
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    let result = child
        .status()
        .await
        .map(|status| status.code().unwrap_or(1));
    ck_terminal_confirm::prepare_for_request();
    result.map_err(|error| message(format!("Could not run Connected Devices: {error}")))
}
