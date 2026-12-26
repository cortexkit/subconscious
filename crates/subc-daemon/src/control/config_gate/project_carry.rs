//! Takes over the settings files of projects right after Settings protection
//! went on. `config_gate/project_carry.rs` says why, and decides what may be
//! taken. Here is the job that asks the modules and approves the plan.
//!
//! It runs once, after an approval that turned protection on, and exists in
//! memory only: a service that starts again doesn't go on with it. No control
//! operation starts it or changes what it does.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use super::*;
use crate::config_gate::runtime::{
    carry_reasons, CarryLook, CarryReport, NotedFiles, ProjectFile, RuntimeOwner,
};

/// How long to wait before trying again what stayed out.
const PAUSE: Duration = Duration::from_secs(5);
/// When to give up, counted from the end of the request that turned protection
/// on. What is left waits for an approval.
const LIMIT: Duration = Duration::from_secs(300);
/// A plan can become old while the modules check it, for example because
/// another approval was given. So often it is made anew at once.
const FRESH_TRIES: usize = 8;
/// The job has no connection. Its approvals use the number that no connection
/// gets, as those of the settings card do, with a correlation of their own.
const NO_CONNECTION: u64 = 0;
const CORRELATION: u64 = u64::MAX;
/// How many files that stayed out the log names.
const MOST_NAMED: usize = 40;

pub(super) struct ProjectCarry {
    handler: ControlHandler,
    runtime: Arc<RuntimeOwner>,
    noted: Arc<NotedFiles>,
    /// Closes when the request that turned protection on is over.
    apply_ended: tokio::sync::oneshot::Receiver<()>,
}

/// What is known of the files after the last look.
#[derive(Default)]
struct Progress {
    /// What counted as before without the job's doing.
    counted: Option<BTreeSet<ProjectFile>>,
    settled: BTreeSet<ProjectFile>,
    out: BTreeMap<ProjectFile, String>,
}

impl Progress {
    fn report(&self, noted: &NotedFiles) -> CarryReport {
        let counted = self.counted.clone().unwrap_or_default();
        let taken: Vec<_> = self.settled.difference(&counted).collect();
        let projects: BTreeSet<_> = taken
            .iter()
            .flat_map(|file| noted.projects_of(file))
            .collect();
        let mut out: BTreeSet<_> = noted
            .unread()
            .iter()
            .map(|(module, project)| {
                let code = carry_reasons::UNREADABLE.to_owned();
                (module.clone(), project.clone(), code)
            })
            .collect();
        for (file, code) in &self.out {
            for project in noted.projects_of(file) {
                out.insert((file.0.clone(), project.clone(), code.clone()));
            }
        }
        CarryReport {
            files: taken.len(),
            projects: projects.len(),
            out,
        }
    }
}

enum Round {
    /// Protection went off, or on again. Nothing is left to do.
    Over,
    Tried,
}

impl ControlHandler {
    /// Note the files of projects if `attempt` turns Settings protection on.
    /// The job begins when both its `start` was called and the second value is
    /// dropped, so that it doesn't get in the way of the switch.
    pub(super) async fn note_projects_before_switch(
        &self,
        runtime: &Arc<RuntimeOwner>,
        attempt: u64,
    ) -> (
        Option<ProjectCarry>,
        Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        let Some(noted) = runtime.note_project_files(attempt).await else {
            return (None, None);
        };
        let (ends, apply_ended) = tokio::sync::oneshot::channel();
        let carry = ProjectCarry {
            handler: self.clone(),
            runtime: runtime.clone(),
            noted: Arc::new(noted),
            apply_ended,
        };
        (Some(carry), Some(ends))
    }

    /// Approve a plan of the job with the approval `switch`.
    async fn apply_project_carry(
        &self,
        runtime: &Arc<RuntimeOwner>,
        digest: subc_config::Digest,
        switch: u64,
    ) -> Result<(), GateError> {
        let settings = self
            .upgrade_settings_guard()
            .map_err(|body| GateError::new(&body.code, body.message))?
            .map(Arc::new);
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let ctx = RouteCtx {
            connection_id: ConnectionId::new(NO_CONNECTION),
            egress: crate::router::FrameSink::new(sender),
        };
        let request_guard = runtime.claim_approval_request(ctx.connection_id, CORRELATION)?;
        let facts = self.config_apply_facts(&ctx, None, true).await;
        let request = request_guard.request.clone();
        let connection = ctx.connection_id;
        let (challenge, attempt_guard) =
            config_work(runtime.clone(), ConfigWake::None, move |owner| {
                let challenge = owner.begin_project_carry(&digest, switch, &facts, &request)?;
                let guard = phone::ApprovalAttemptGuard::new(&owner, challenge.attempt());
                owner.track_reserved_approval_request(
                    challenge.attempt(),
                    connection,
                    CORRELATION,
                    &request,
                )?;
                Ok((challenge, guard))
            })
            .await?;
        Box::pin(self.finish_config_apply(
            &ctx,
            runtime.clone(),
            challenge,
            attempt_guard,
            request_guard,
            ApplyReply::WithoutPresence,
            true,
            settings,
        ))
        .await
        .map(|_| ())
    }
}

impl ProjectCarry {
    /// Begin the job for the approval `switch`, which turned protection on.
    pub(super) fn start(self, switch: u64) {
        tokio::spawn(self.run(switch));
    }

    // The job approves with the same code that starts it, so its type is named
    // here instead of being derived from itself.
    fn run(self, switch: u64) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(self.work(switch))
    }

    async fn work(mut self, switch: u64) {
        // Turning protection on can start modules again, which takes its time.
        let _ = (&mut self.apply_ended).await;
        let (mut pause, mut limit) = (PAUSE, LIMIT);
        #[cfg(test)]
        {
            let begins = {
                let mut test = self.runtime.project_carry_test.lock().unwrap();
                pause = test.pause.unwrap_or(pause);
                limit = test.limit.unwrap_or(limit);
                test.begins.take()
            };
            if let Some(begins) = begins {
                let _ = begins.await;
            }
        }
        #[cfg(not(test))]
        let _ = (&mut pause, &mut limit);
        let end = Instant::now() + limit;
        let mut progress = Progress::default();
        loop {
            let looked = match self.round(switch, end, &mut progress).await {
                Ok(Round::Over) => break,
                Ok(Round::Tried) => true,
                Err(error) => {
                    tracing::debug!(code = %error.code, detail = %error.detail, "the settings files of projects can't be taken over now");
                    false
                }
            };
            // A file that has changed since waits for its own approval.
            let waits = progress.counted.is_none()
                || progress
                    .out
                    .values()
                    .any(|code| code != carry_reasons::CHANGED);
            let again = Instant::now() + pause;
            if !waits || again >= end {
                break;
            }
            if looked {
                self.wait(&progress, again).await;
            } else {
                // What is known of the files is from an earlier look. A module
                // that started since would end each wait at once.
                #[cfg(test)]
                self.tell_wait(again, false);
                tokio::time::sleep_until(again).await;
            }
        }
        self.finish(&progress);
    }

    #[cfg(test)]
    fn tell_wait(&self, until: Instant, ends_early: bool) {
        if let Some(waits) = &self.runtime.project_carry_test.lock().unwrap().waits {
            let _ = waits.send((until, ends_early));
        }
    }

    /// Wait until `until`, or until a module runs whose files stayed out
    /// because it didn't.
    async fn wait(&self, progress: &Progress, until: Instant) {
        let waiting: BTreeSet<&String> = progress
            .out
            .iter()
            .filter(|(_, code)| *code == carry_reasons::NOT_RUNNING)
            .map(|((module, _), _)| module)
            .collect();
        let Ok(mut changes) = self.handler.registry.subscribe_catalog_changes() else {
            return tokio::time::sleep_until(until).await;
        };
        loop {
            let running = self.handler.running_modules().ok().flatten();
            if running.is_some_and(|running| waiting.iter().any(|module| running.contains(*module)))
            {
                return;
            }
            #[cfg(test)]
            self.tell_wait(until, true);
            tokio::select! {
                _ = tokio::time::sleep_until(until) => return,
                changed = changes.changed() => if changed.is_err() {
                    return tokio::time::sleep_until(until).await;
                },
            }
        }
    }

    /// Take what can be taken now. What a module can't check or refuses stays
    /// out, and the rest is tried without it.
    async fn round(
        &self,
        switch: u64,
        end: Instant,
        progress: &mut Progress,
    ) -> Result<Round, GateError> {
        let mut refused = BTreeMap::new();
        let mut old_plans = 0;
        while Instant::now() < end {
            let running = self.handler.running_modules()?;
            let look = self
                .runtime
                .prepare_project_carry(switch, self.noted.clone(), running, refused.clone())
                .await;
            let mut look = match look {
                Ok(Some(look)) => look,
                Ok(None) => return Ok(Round::Over),
                Err(error) => {
                    again(&mut old_plans, error)?;
                    continue;
                }
            };
            progress.settled = std::mem::take(&mut look.settled);
            progress
                .counted
                .get_or_insert_with(|| progress.settled.clone());
            progress.out = std::mem::take(&mut look.out);
            let Some(plan) = look.plan.take() else {
                return Ok(Round::Tried);
            };
            let review = self
                .handler
                .review_config_plan(self.runtime.clone(), plan)
                .await;
            let error = match review {
                Ok(view) if Instant::now() < end => {
                    let digest = view.digest;
                    let applied = self
                        .handler
                        .apply_project_carry(&self.runtime, digest.clone(), switch)
                        .await;
                    match applied {
                        // The next look finds the files counting.
                        Ok(()) => continue,
                        Err(error) => {
                            let _ = config_work(self.runtime.clone(), ConfigWake::None, {
                                move |owner| owner.drop_project_carry(&digest)
                            })
                            .await;
                            error
                        }
                    }
                }
                Ok(view) => {
                    let digest = view.digest;
                    config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
                        owner.drop_project_carry(&digest)
                    })
                    .await?;
                    GateError::new("config_review_timeout", "the time for this is over")
                }
                Err(error) => {
                    let blamed = blamed(&look, &error);
                    if !blamed.is_empty() {
                        let blamed = blamed.into_iter().map(|file| (file, error.code.clone()));
                        refused.extend(blamed.clone());
                        // The next look says so, too, but the time can end before it.
                        progress.out.extend(blamed);
                        continue;
                    }
                    error
                }
            };
            // Until something else is known, this is why they stay out.
            progress.out.extend(
                look.takes
                    .into_keys()
                    .map(|file| (file, error.code.clone())),
            );
            again(&mut old_plans, error)?;
        }
        Ok(Round::Tried)
    }

    fn finish(&self, progress: &Progress) {
        let report = progress.report(&self.noted);
        let more = report.out.len().saturating_sub(MOST_NAMED);
        let left: Vec<_> = report
            .out
            .iter()
            .take(MOST_NAMED)
            .map(|(module, project, code)| format!("{module} in {project}: {code}"))
            .collect();
        info!(
            target: "control",
            files = report.files,
            projects = report.projects,
            left = %left.join("; "),
            more_left = more,
            "took over the settings files of projects after Settings protection went on"
        );
        #[cfg(test)]
        if let Some(ended) = &self.runtime.project_carry_test.lock().unwrap().ended {
            let _ = ended.send(report);
        }
    }
}

/// Count a plan that something else overtook. Any other error ends the round.
fn again(old_plans: &mut usize, error: GateError) -> Result<(), GateError> {
    *old_plans += 1;
    let overtaken = matches!(
        error.code.as_str(),
        "plan_stale" | "config_changed_since_review" | "plan_unknown"
    );
    if overtaken && *old_plans < FRESH_TRIES {
        Ok(())
    } else {
        Err(error)
    }
}

/// The files that stay out after `error` ended a review. A refusal is about
/// the files it names; of a project and its workspace, the project's own file
/// goes first. Any other error is about the module: it can't be asked now.
pub(super) fn blamed(look: &CarryLook, error: &GateError) -> Vec<ProjectFile> {
    let modules: BTreeSet<&String> = error
        .settings_review_paths
        .iter()
        .filter_map(|path| look.modules.get(path))
        .collect();
    let refusal = matches!(
        error.code.as_str(),
        "module_review_refused" | "value_invalid" | "schema_invalid"
    );
    let named: Vec<_> = look
        .takes
        .iter()
        .filter(|((_, path), _)| refusal && error.settings_review_paths.contains(path))
        .collect();
    let own = named.iter().any(|(_, own)| **own);
    let files: Vec<ProjectFile> = named
        .into_iter()
        .filter(|(_, is_own)| **is_own == own)
        .map(|(file, _)| file.clone())
        .collect();
    if !files.is_empty() {
        return files;
    }
    look.takes
        .keys()
        .filter(|(module, _)| modules.contains(module))
        .cloned()
        .collect()
}
