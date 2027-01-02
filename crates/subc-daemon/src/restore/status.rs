use std::collections::BTreeMap;

use subc_control::restore::{
    manifest::How, Phase, RestoreAction, RestoreLostComputer, RestoreModuleState,
    RestoreModuleStatus, RestoreRecentComputer, RestoreRecentRun, RestoreRunStatus, RestoreStatus,
    RestoreStatusFacts, RestoreStatusNow, RestoreStatusState, RestoreStatusStep,
    RESTORE_START_LIMIT, STEP_REMOVE_LOST, STEP_SETTINGS,
};
use subc_protocol::session::Causes;

use super::{
    lifecycle::lost_name,
    record::{Records, Run, RECENT_LIMIT},
    Result,
};

/// What the driver says while it works. It's never kept.
#[derive(Clone, Default)]
pub(crate) struct Live {
    pub(super) driven: bool,
    /// Done and total bytes of a module's download.
    pub(super) bytes: BTreeMap<String, (Option<u64>, Option<u64>)>,
    pub(super) waiting_for_command: Option<String>,
    pub(super) waiting_for_start: Option<(String, u64)>,
    pub(crate) waiting_for_vault: Option<(String, String)>,
}

#[derive(Default, PartialEq)]
pub(crate) struct Sentences {
    pub(crate) run: Option<String>,
    pub(crate) modules: BTreeMap<String, String>,
    pub(crate) todo: BTreeMap<String, String>,
}

impl Records {
    pub(crate) fn sentences(&self, run: Option<&RestoreRunStatus>) -> Sentences {
        let run = run.and_then(|run| self.runs.get(&run.run));
        Sentences {
            run: run.and_then(|run| run.sentence.clone()),
            modules: run
                .iter()
                .flat_map(|run| &run.parts)
                .filter_map(|(id, part)| {
                    part.sentence
                        .as_ref()
                        .map(|sentence| (id.clone(), sentence.clone()))
                })
                .collect(),
            todo: self.todo_sentences.clone(),
        }
    }

    pub(crate) fn prior_undo_confirmed_at_ms(&self) -> Option<u64> {
        self.runs
            .values()
            .filter(|run| run.actions().contains(&RestoreAction::Undo))
            .map(|run| run.confirmed_at_ms)
            .max()
    }

    /// When the backup of each kept run was made. The published status types can't get
    /// another member, so the service adds this while it writes the JSON.
    pub(crate) fn backup_days(&self) -> Result<BTreeMap<String, u64>> {
        self.runs
            .values()
            .map(|run| Ok((run.id.clone(), run.plan()?.backup.made_at_ms)))
            .collect()
    }

    pub(crate) fn status(&self, live: &Live) -> Result<RestoreStatusNow> {
        // First the one that needs somebody: it runs, or it holds modules.
        let chosen = self.runs.values().max_by_key(|run| {
            let waits = !run.holds.is_empty();
            (run.running(), waits, run.confirmed_at_ms, &run.id)
        });
        let run = chosen.map(|run| run.status(live)).transpose()?;
        let mut recent = self.recent.clone();
        for run in self.runs.values() {
            if let Some(ended_at_ms) = run.ended_at_ms {
                recent.push(RestoreRecentRun {
                    run: run.id.clone(),
                    state: run.state.clone(),
                    lost: RestoreRecentComputer {
                        name: lost_name(&run.plan()?),
                    },
                    started_at_ms: run.started_at_ms,
                    ended_at_ms,
                    changed: run.changed(),
                    lost_removed: run.lost_removed,
                });
            }
        }
        recent.sort_by(|a, b| {
            b.ended_at_ms
                .cmp(&a.ended_at_ms)
                .then_with(|| b.run.cmp(&a.run))
        });
        recent.truncate(RECENT_LIMIT);
        let todo = self
            .todo
            .as_ref()
            .filter(|list| list.rows.iter().any(|row| !row.done))
            .cloned();
        let blocks_update = self
            .runs
            .values()
            .any(|run| run.running() || run.has_half_module());
        Ok(RestoreStatusNow {
            facts: RestoreStatusFacts {
                blocks_update,
                prior_undo_confirmed_at_ms: self.prior_undo_confirmed_at_ms(),
            },
            status: RestoreStatus { run, recent, todo },
        })
    }
}

impl Run {
    fn status(&self, live: &Live) -> Result<RestoreRunStatus> {
        let plan = self.plan()?;
        let live = if self.running() {
            live.clone()
        } else {
            Live::default()
        };
        let left_out = self.left_out(&plan);
        let step = self.step().filter(|_| {
            self.running() && self.open.as_ref().is_some_and(|open| !open.marker_pending)
        });
        let unanswered = step
            .filter(|step| step.phase == Phase::Start)
            .and_then(|step| {
                let (run, opening) = live.waiting_for_start.as_ref()?;
                (run == &self.id && self.open.as_ref()?.number == *opening)
                    .then_some(step.module.as_str())
            });
        let modules = plan
            .modules
            .iter()
            .map(|row| {
                let id = row.module.as_str();
                let part = &self.parts[id];
                let phase = step.filter(|step| step.module == id).map(|step| step.phase);
                let held = self.holds.contains(id);
                let out = left_out.contains(id);
                let state = match phase {
                    Some(Phase::Prepare) => RestoreModuleState::Preparing,
                    Some(Phase::Place | Phase::Start) => RestoreModuleState::Placing,
                    _ if held && (out || !self.running()) => RestoreModuleState::Held,
                    _ if part.back => RestoreModuleState::Back,
                    _ if part.undone => RestoreModuleState::AsBefore,
                    _ if out || row.how == How::Nothing => RestoreModuleState::LeftOut,
                    _ if !self.running() => RestoreModuleState::AsBefore,
                    _ if part.prepared => RestoreModuleState::Prepared,
                    _ if held => RestoreModuleState::Held,
                    _ => RestoreModuleState::Waiting,
                };
                let (done_bytes, total_bytes) = live.bytes.get(id).copied().unwrap_or_default();
                RestoreModuleStatus {
                    module: id.into(),
                    state,
                    done_bytes,
                    total_bytes,
                    causes: self
                        .failed
                        .get(id)
                        .and_then(|causes| Causes::new(causes.clone()).ok()),
                }
            })
            .collect();
        let step = step.map(|step| {
            let special = matches!(step.module.as_str(), STEP_REMOVE_LOST | STEP_SETTINGS)
                && step.phase != Phase::Undo;
            RestoreStatusStep {
                phase: if special {
                    step.module.clone()
                } else {
                    step.phase.as_str().into()
                },
                module: (!special).then(|| step.module.clone()),
            }
        });
        let name = lost_name(&plan);
        let summary = match self.state {
            RestoreStatusState::Running if live.waiting_for_vault.as_ref().is_some_and(|(run, _)| run == &self.id) => {
                live.waiting_for_vault.map(|(_, summary)| summary)
            }
            RestoreStatusState::Stopped if self.sentence.as_deref() == Some(super::STOPPED_AT_VAULT) => self.sentence.clone(),
            RestoreStatusState::Running if unanswered.is_some() => unanswered.map(|module| {
                let name = crate::cortexkit_modules::display_name(module)
                    .unwrap_or("Another part of CortexKit");
                let minutes = match RESTORE_START_LIMIT.as_secs() / 60 {
                    5 => "five minutes".into(),
                    1 => "one minute".into(),
                    count => format!("{count} minutes"),
                };
                format!("{name} hasn't answered yet. CortexKit waits up to {minutes}.")
            }),
            RestoreStatusState::Running => live.waiting_for_command.as_ref().filter(|module| {
                step.as_ref().and_then(|step| step.module.as_ref()) == Some(*module)
            }).map(|module| format!("The restore command for {module} is still running. Nothing goes on until it ends.")),
            RestoreStatusState::Expired => Some("The restore expired.".into()),
            RestoreStatusState::Partial => Some("Some parts didn't come back.".into()),
            RestoreStatusState::Stopped if self.changed_here() => {
                Some("The restore stopped after making changes.".into())
            }
            RestoreStatusState::Stopped if self.lost_removed => {
                let lost = if name.is_empty() { "The lost computer".into() } else { format!("‹{name}›") };
                Some(format!("The restore stopped. Nothing on this computer changed. {lost} has left your account."))
            }
            RestoreStatusState::Stopped => Some("The restore stopped. Nothing changed.".into()),
            _ => None,
        };
        Ok(RestoreRunStatus {
            run: self.id.clone(),
            state: self.state.clone(),
            lost: RestoreLostComputer {
                name,
                this_computer: plan.this_computer,
            },
            started_at_ms: self.started_at_ms,
            confirmed_at_ms: self.confirmed_at_ms,
            ended_at_ms: self.ended_at_ms,
            expires_at_ms: self.expires_at_ms(),
            step,
            changed: self.changed(),
            lost_removed: self.lost_removed,
            alive: live.driven,
            undoing: self.undoing,
            can: self.actions(),
            modules,
            causes: self.causes.clone(),
            summary,
        })
    }
}
