use std::collections::{BTreeMap, BTreeSet};

use cortexkit_causes::{Group, Value, MAX_NAMES};
use serde_json::json;

use crate::{
    setup::{presentation::part_name, vault_password::waits_for_vault, Component},
    window::{
        journal::{Action, Liveness, Snapshot, State},
        sweep::{legacy_title, SweepReport, DAY_MS},
        update::UpdateMetadata,
    },
};

use super::{
    report::{Finding, Layer, Offer, Severity},
    run::Check,
};

pub(crate) type WindowRow = (Result<Snapshot, (String, String)>, Option<Liveness>);

#[derive(Default)]
pub(crate) struct WindowScan {
    pub(crate) rows: Vec<WindowRow>,
    pub(crate) metadata: BTreeMap<String, UpdateMetadata>,
    pub(crate) intentionally_stopped: bool,
}

#[derive(Default)]
pub(super) struct WindowFindings {
    pub(super) findings: Vec<Finding>,
    pub(super) offer: Option<Offer>,
    pub(super) undo: UndoReasons,
    pub(super) blocker: Option<(&'static str, String)>,
}

/// Why the undo of the newest update is offered.
#[derive(Default)]
pub(super) struct UndoReasons {
    /// The update, or an undo of it, stopped halfway. Then the programs on this
    /// computer don't belong together, whatever the parts say.
    pub(super) unfinished: bool,
    /// The parts that fail since the update and were well before it. The service
    /// itself is `daemon`.
    pub(super) parts: BTreeSet<String>,
}

pub(super) fn classify(
    scan: WindowScan,
    sweep: Check<Result<SweepReport, String>>,
    now_ms: u64,
) -> WindowFindings {
    let WindowScan {
        rows,
        metadata,
        intentionally_stopped,
    } = scan;
    let mut result = WindowFindings::default();
    let offer_allowed = rows.iter().all(|(row, _)| row.is_ok());
    result.findings.extend(sweep_finding(sweep, offer_allowed));
    let mut newer = Vec::new();
    for (row, liveness) in rows {
        let snapshot = match row {
            Ok(snapshot) => snapshot,
            Err((id, error)) => {
                let finding_id = "window.unreadable";
                result
                    .blocker
                    .get_or_insert_with(|| (finding_id, id.clone()));
                result.findings.push(
                    Finding::new(
                        finding_id,
                        Layer::Window,
                        Severity::Error,
                        "An update record is unreadable; recover it by hand",
                        json!({"window_id": id, "error": error}),
                    )
                    .for_subject(id),
                );
                continue;
            }
        };
        let state = snapshot.state(|_| liveness.unwrap_or(Liveness::Unreadable));
        let meta = metadata.get(&snapshot.id);
        let at_ms = meta
            .and_then(UpdateMetadata::recorded_finish)
            .unwrap_or(snapshot.began_ms);
        let parts = meta.map_or(&[][..], |meta| meta.parts.as_slice());
        let newest = newer.is_empty();
        let mut failing = BTreeSet::new();
        if let Some(meta) = meta {
            if state == State::Open && snapshot.unfinished().is_none() && meta.finished_ms.is_some()
            {
                for (module, sample) in &meta.health {
                    // An undo helps only where the update made a module worse, and
                    // that has to be known. It restores old programs, which parts
                    // installed since may not work with, and costs what was saved.
                    let worse = sample.failing && meta.was_better(module) == Some(true);
                    if let Some(sampled_ms) = sample.first_unhealthy_ms.filter(|_| worse) {
                        let finding = Finding::new(
                            "window.unhealthy_update", Layer::Window, Severity::Warning,
                            format!("{module} was unhealthy after an update ({})", meta.title),
                            json!({"window_id": snapshot.id, "title": meta.title, "module": module, "first_unhealthy_ms": sampled_ms}),
                        ).for_subject(format!("{}:{module}", snapshot.id));
                        result
                            .findings
                            .push(with_update_facts(finding, at_ms, parts));
                        failing.insert(module.clone());
                    }
                    if module == "daemon"
                        && !intentionally_stopped
                        && sample.status == crate::window::update::Health::Unknown
                    {
                        failing.insert(module.clone());
                    }
                }
            }
            if state == State::Kept && meta.close_reason.as_deref() == Some("low-space") {
                if let Some(closed_ms) = meta
                    .closed_ms
                    .filter(|closed| now_ms.checked_sub(*closed).is_some_and(|age| age < DAY_MS))
                {
                    let finding = Finding::new(
                        "window.closed_low_space", Layer::Window, Severity::Info,
                        format!("{} closed early to free disk space", meta.title),
                        json!({"window_id": snapshot.id, "title": meta.title, "closed_ms": closed_ms}),
                    ).for_subject(snapshot.id.clone());
                    result
                        .findings
                        .push(with_update_facts(finding, at_ms, parts));
                }
            }
        }
        if state.terminal() {
            continue;
        }
        let title = meta.map_or_else(|| legacy_title(&snapshot), |meta| meta.title.clone());
        newer.push(title.clone());
        let unfinished = snapshot.unfinished().map(|(index, _)| index);
        let unfinished_update = meta.is_some_and(|meta| meta.finished_ms.is_none());
        let state = if state == State::Open
            && unfinished.is_none()
            && unfinished_update
            && liveness.is_none_or(|owner| owner == Liveness::Gone)
        {
            State::Interrupted
        } else {
            state
        };
        let halfway = matches!(state, State::Interrupted | State::RevertInterrupted);
        if newest
            && offer_allowed
            && meta.is_none_or(|meta| !meta.unbacked)
            && (halfway || !failing.is_empty())
        {
            result.undo = UndoReasons {
                unfinished: halfway,
                parts: failing,
            };
            result.offer = Some(Offer {
                command: "ck upgrade --undo".into(),
                window_id: snapshot.id.clone(),
            });
        }
        let count = snapshot.steps.len();
        let (id, severity, summary) = match state {
            State::Interrupted => (
                "window.interrupted",
                Severity::Error,
                match unfinished {
                    Some(step) => format!("The update “{title}” stopped at step {step} of {count}"),
                    None => format!("The update “{title}” stopped before it finished"),
                },
            ),
            State::RevertInterrupted => (
                "window.revert_interrupted",
                Severity::Error,
                format!("Undoing the update “{title}” was interrupted"),
            ),
            State::Reverting if liveness == Some(Liveness::Alive) => (
                "window.reverting",
                Severity::Info,
                format!("The update “{title}” is being undone"),
            ),
            State::Reverting => (
                "window.reverting",
                Severity::Warning,
                format!("The update “{title}” may still be undoing changes; its owner couldn't be confirmed"),
            ),
            State::Open if unfinished.is_some() || unfinished_update => (
                "window.update_in_progress",
                Severity::Info,
                format!("The update “{title}” is still running"),
            ),
            _ => continue,
        };

        if matches!(state, State::Reverting | State::RevertInterrupted) {
            result
                .blocker
                .get_or_insert_with(|| (id, snapshot.id.clone()));
        }
        let steps: Vec<_> = snapshot
            .steps
            .iter()
            .map(|entry| {
                let action = match entry.step.action {
                    Action::File { .. } => "file",
                    Action::Bundle { .. } => "bundle",
                    Action::Store { .. } => "store",
                    Action::Activation { .. } => "activation",
                };
                json!({"action": action, "target": entry.step.target.to_string_lossy()})
            })
            .collect();
        let liveness = liveness.map(|liveness| match liveness {
            Liveness::Alive => "alive",
            Liveness::Gone => "gone",
            Liveness::Unreadable => "unreadable",
        });
        let state = state.to_string().replace('-', "_");
        let finding = Finding::new(
            id,
            Layer::Window,
            severity,
            summary,
            json!({
                "window_id": snapshot.id,
                "title": title,
                "state": state,
                "began_ms": snapshot.began_ms,
                "step_count": count,
                "unfinished_index": unfinished,
                "steps": steps,
                "owner_liveness": liveness,
            }),
        )
        .for_subject(snapshot.id);
        result
            .findings
            .push(with_update_facts(finding, at_ms, parts));
    }
    result
}

fn with_update_facts(finding: Finding, at_ms: u64, parts: &[String]) -> Finding {
    let finding = finding.with_fact("at", Value::time(at_ms));
    let names: Vec<_> = parts
        .iter()
        .filter_map(|part| {
            Component::ALL
                .into_iter()
                .find(|component| component.label() == part.as_str())
                .map(part_name)
        })
        .collect();
    if names.is_empty() {
        finding
    } else {
        finding.with_fact(
            "parts",
            Value::names(
                names.iter().take(MAX_NAMES).map(String::as_str),
                names.len() as u64,
            ),
        )
    }
}

fn sweep_finding(
    sweep: Check<Result<SweepReport, String>>,
    rows_readable: bool,
) -> Option<Finding> {
    let error = match sweep {
        Check::Finished(Ok(report)) => {
            let blocked = report.low_space_blocked?;
            let finding = Finding::new(
                "window.low_space_blocked", Layer::Window, Severity::Info,
                format!("Disk space is low, but the oldest open update ({}) can't close yet", blocked.title),
                json!({"window_id": blocked.id, "title": blocked.title, "free_bytes": blocked.free_bytes}),
            ).for_subject(blocked.id);
            return Some(with_update_facts(finding, blocked.at_ms, &blocked.parts));
        }
        Check::Finished(Err(error)) if rows_readable => error,
        Check::Finished(Err(_)) => return None,
        Check::Failed => "The sweep worker stopped unexpectedly".into(),
        Check::TimedOut => {
            return Some(Finding::new(
                "window.sweep_timed_out",
                Layer::Window,
                Severity::Warning,
                "Saved update cleanup was attempted but did not finish before its deadline",
                json!({}),
            ));
        }
    };
    Some(Finding::new(
        "window.sweep_failed",
        Layer::Window,
        Severity::Warning,
        format!("Couldn't check saved updates: {error}"),
        json!({"error": error}),
    ))
}

/// The parts whose trouble an older program wouldn't end, by what they say
/// themselves:
///
/// * the part's own doctor found an error and has a repair for it, or
/// * the part names the disk (a damaged database, no free space), the locked vault or
///   a missing sign-in as the cause, and not an update, or
/// * it needs the vault, which waits for its password.
///
/// An error without a cause and without a repair says nothing about the program, so
/// such a part stays a reason for an undo.
pub(super) fn explained_by_part(findings: &[Finding]) -> BTreeSet<String> {
    let vault_locked = findings.iter().any(|finding| finding.id == "vault.locked");
    let outside_the_program = |finding: &Finding| {
        let groups: Vec<_> = finding
            .causes
            .iter()
            .flat_map(|causes| causes.iter())
            .map(|cause| cause.group_for_reader())
            .collect();
        !groups.contains(&Group::UPDATE)
            && [Group::DISK, Group::VAULT_LOCKED, Group::SIGN_IN]
                .iter()
                .any(|group| groups.contains(group))
    };
    findings
        .iter()
        .filter(|finding| {
            matches!(finding.layer, Layer::Module | Layer::ModuleProgram)
                && finding.severity == Severity::Error
                && finding.owner != "ck"
        })
        .filter(|finding| {
            finding.stream_fix().is_some()
                || outside_the_program(finding)
                || (vault_locked && waits_for_vault(&finding.owner))
        })
        .map(|finding| finding.owner.clone())
        .collect()
}

/// Leaves `explained` parts out of the reasons for an undo, and takes the offer away
/// if none is left. What the update had to do with such a part is only a note then:
/// the part's own finding says what to do.
pub(super) fn leave_out_of_undo(
    explained: &BTreeSet<String>,
    findings: &mut [Finding],
    offer: &mut Option<Offer>,
    undo: &mut UndoReasons,
) {
    undo.parts.retain(|part| !explained.contains(part));
    if !undo.unfinished && undo.parts.is_empty() {
        *offer = None;
    }
    for finding in findings {
        if finding.id == "window.unhealthy_update"
            && finding.evidence["module"]
                .as_str()
                .is_some_and(|module| explained.contains(module))
        {
            finding.severity = Severity::Info;
        }
    }
}

/// An update that can't be taken back by itself any more, because a newer one
/// followed, is only a note once the module it troubled is well again: nobody
/// has to do anything.
pub(super) fn settle_older_updates(findings: &mut [Finding], offer: Option<&Offer>) {
    let troubled: BTreeSet<_> = findings
        .iter()
        .filter(|finding| finding.layer != Layer::Window && finding.severity != Severity::Info)
        .map(|finding| finding.owner.clone())
        .collect();
    for finding in findings {
        if finding.id == "window.unhealthy_update"
            && offer.is_none_or(|offer| finding.evidence["window_id"] != offer.window_id)
            && finding.evidence["module"]
                .as_str()
                .is_some_and(|module| !troubled.contains(module))
        {
            finding.severity = Severity::Info;
        }
    }
}
