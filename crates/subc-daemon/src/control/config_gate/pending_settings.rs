//! Files a card for settings files that were changed outside an approval.
//!
//! One card holds everything that waits. While it is out, the worker goes on
//! watching the files: a change in a file on the card withdraws it, and a change
//! in another file leads to a new card with everything, which takes its place.

use super::one_card::{
    card_end, AutomaticSettingsAttempt, CardReply, OneCard, SurfaceWatch, STARTUP_GRACE,
    SURFACE_MODULE,
};
use super::*;
use crate::config_gate::no_card;
use crate::config_gate::runtime::{
    unstamped::USER_FILE_POLL_INTERVAL, RuntimeOwner, SettingsEvent as Event, SettingsFiles,
    SettingsHistory, SettingsReviewResult as Review,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const FIRST_PROJECT_CORRELATION: u64 = 1 << 32;

fn review_file_path(row: &subc_control::config::ConfigStatusFileError) -> Option<PathBuf> {
    row.error.path.as_ref().map(PathBuf::from)
}

struct SettingsWorker {
    card: OneCard,
    poll: tokio::time::Interval,
    started: Instant,
    surface: SurfaceWatch,
}

impl SettingsWorker {
    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                result = card_end(&mut self.card.open) => self.card_ended(result).await,
                _ = self.poll.tick() => self.look().await,
            }
        }
    }

    async fn card_ended(&mut self, result: CardReply) {
        if let Some(base) = self.card.card_ended(result).await {
            self.publish_reason(base).await;
        }
    }

    async fn look(&mut self) {
        self.card.take_feedback();
        // The card stays while the files can't be read as a whole: an approval
        // checks them again before it commits.
        let unwritten = self.card.runtime.retry_user_files().await;
        let Ok(observed) = self.card.runtime.pending_settings_fingerprints().await else {
            return;
        };
        let Some((base, files)) = observed else {
            self.card.withdraw().await;
            self.card.take_down_standing(None);
            self.card.look_here(None).await;
            self.card.history = SettingsHistory::default();
            return;
        };
        let now = Instant::now();
        let changed = self.card.history.observe(&files, now, now_ms());
        if let Some(card) = &self.card.open {
            let (digest, token) = (card.digest.clone(), card.token);
            let declined = self
                .card
                .runtime
                .settings_decline_accepted(&digest, token)
                .unwrap_or(false);
            if card.answered && !declined {
                // The yes is being applied, which changes the base itself.
                return;
            }
            let known = config_work(self.card.runtime.clone(), ConfigWake::None, move |owner| {
                owner.plan_get(&digest)
            })
            .await
            .is_ok();
            if !known || !card.agrees(base, &files) {
                self.card.withdraw().await;
            }
        }
        self.card.history.compare_with(base, &files);
        self.card.take_down_standing(Some((base, &files)));
        self.card.look_here(Some((base, &files))).await;
        self.card.elapse(now);
        let (surface, event) = self
            .surface
            .look(&self.card.handler, &self.card.runtime, now)
            .await;
        if let Some(event) = event {
            self.card.history.all(event);
        }
        let declined = self.card.runtime.settings_declined_here(&files);
        // Without a device the plan stays for another try at this computer.
        if let Ok(declined) = declined.map(|paths| surface.then_some(paths)) {
            let declined = declined.unwrap_or_default();
            self.card.take_down_declined(&declined);
            self.card.history.each(declined, Event::DeclinedHere);
        }
        let mut due = self
            .card
            .history
            .due(&files, now, surface, self.card.open.is_some());
        // A file without what was approved for it would lead to a card that asks
        // to undo that. It gets its turn once the service has written it.
        let permit = self.card.handler.upgrade_settings_guard();
        if let (Ok(unwritten), Ok(permit)) = (unwritten, permit) {
            due.retain(|path| !unwritten.contains(path));
            if !due.is_empty() {
                let held = self
                    .card
                    .runtime
                    .retry_workspace_files(&due, permit.map(Arc::new))
                    .await;
                due.retain(|path| !held.contains(path));
            }
        } else {
            due.clear();
        }
        // For files that are reviewed now, the reason is published afterwards.
        let reason = due.is_empty().then(|| self.waiting_reason());
        let watched = files.all_paths();
        let _ = config_work(self.card.runtime.clone(), ConfigWake::None, move |owner| {
            owner.clear_changed_settings_review_errors(&changed, watched.as_ref())?;
            if let Some(reason) = reason {
                owner.set_pending_settings_card_reason(base, reason)?;
            }
            Ok(())
        })
        .await;
        if !due.is_empty() {
            self.file(base, files, due, surface).await;
            self.publish_reason(base).await;
        }
    }

    fn waiting_reason(&self) -> Option<&'static str> {
        self.card.history.desktop_reason().or_else(|| {
            (self.card.open.is_none() && self.card.history.has_device_wait())
                .then_some(no_card::NO_APPROVING_DEVICE)
        })
    }

    async fn publish_reason(&self, base: u64) {
        let reason = self.waiting_reason();
        let _ = config_work(
            self.card.runtime.clone(),
            ConfigWake::Delivery,
            move |owner| owner.set_pending_settings_card_reason(base, reason),
        )
        .await;
    }

    /// Do `work` for the next card and go on watching the open one: a change in
    /// a file on it withdraws it at once.
    async fn beside_card<T>(&mut self, work: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(work);
        while self.card.open.is_some() {
            tokio::select! {
                biased;
                done = &mut work => return done,
                _ = self.poll.tick() => {}
            }
            let observed = self.card.runtime.pending_settings_fingerprints().await;
            if let (Some(card), Ok(observed)) = (&self.card.open, observed) {
                let agrees = observed.is_some_and(|(base, files)| card.agrees(base, &files));
                if !agrees && !card.answered {
                    self.card.withdraw().await;
                }
            }
        }
        work.await
    }

    /// Review the files in `due`, together with those on the open card, and file
    /// one card for all of them.
    async fn file(
        &mut self,
        base: u64,
        files: SettingsFiles,
        due: BTreeSet<PathBuf>,
        surface_seen: bool,
    ) {
        let open = self.card.open.as_ref().map(|card| card.digest.clone());
        let mut wanted = due.clone();
        if let Some(card) = &self.card.open {
            wanted.extend(card.covered.iter().cloned());
        }
        self.card
            .history
            .each(due.iter().cloned(), Event::ReviewStarted { base });
        let result = |current_base, result| Event::ReviewResult {
            base,
            current_base,
            result,
        };
        let runtime = self.card.runtime.clone();
        let witnesses = files.witnesses(&wanted);
        let captured = self
            .beside_card(async move { runtime.prepare_settings_attempt(Some(witnesses)).await })
            .await;
        let current = self.card.current_base(base);
        let still_open =
            |worker: &Self| worker.card.open.as_ref().map(|card| &card.digest) == open.as_ref();
        let capture = match captured {
            Ok(capture) => capture,
            Err(error) => {
                tracing::debug!(code = %error.code, "settings file capture unavailable");
                let now = Instant::now();
                // The service reads its own settings file without the project
                // registry, so a registry that is away doesn't hold it up.
                let own = self.card.runtime.own_settings_path();
                for path in due.iter().cloned() {
                    let alone = path == own && due.len() > 1;
                    let retry = if alone {
                        Review::Ready
                    } else {
                        Review::Retry(now)
                    };
                    self.card.history.apply(path, result(current, retry));
                }
                return;
            }
        };
        if current != base || !still_open(self) {
            self.card.history.each(due, result(current, Review::Ready));
            return;
        }
        let settled = capture.settled;
        self.card
            .history
            .each(settled.iter().cloned(), result(base, Review::Settled));
        let _ = config_work(self.card.runtime.clone(), ConfigWake::None, move |owner| {
            owner.clear_settings_review_success(base, &settled)
        })
        .await;
        let Some(prepared) = capture.plan else {
            self.card
                .history
                .each(due, Event::Capture { covered: false });
            return;
        };
        if prepared.settings_review_base() != base {
            let moved = prepared.settings_review_base();
            self.card.history.each(due, result(moved, Review::Ready));
            return;
        }
        let rows = prepared.settings_review_files();
        let modules: BTreeMap<PathBuf, String> = rows
            .iter()
            .filter_map(|row| Some((review_file_path(row)?, row.module_id.clone())))
            .collect();
        for path in &due {
            self.card.history.apply(
                path.clone(),
                Event::Capture {
                    covered: modules.contains_key(path),
                },
            );
        }
        let new: BTreeSet<PathBuf> = due
            .iter()
            .filter(|path| modules.contains_key(*path))
            .cloned()
            .collect();
        if new.is_empty() {
            return;
        }
        if surface_seen && new.iter().any(|path| modules[path] == SURFACE_MODULE) {
            for path in new {
                let own = modules[&path] == SURFACE_MODULE;
                let next = if own {
                    Review::WaitForDesktop(no_card::ON_THIS_COMPUTER)
                } else {
                    Review::Ready
                };
                self.card.history.apply(path, result(base, next));
            }
            return;
        }
        let (handler, runtime) = (self.card.handler.clone(), self.card.runtime.clone());
        let reviewed = self
            .beside_card(async move { handler.review_config_plan(runtime, prepared).await })
            .await;
        let current = self.card.current_base(base);
        if current != base {
            self.card.history.each(new, result(current, Review::Ready));
            return;
        }
        let view = match reviewed {
            Ok(view) if view.refusals.is_empty() => view,
            Ok(view) => {
                let refused = rows
                    .into_iter()
                    .filter(|row| {
                        view.refusals.iter().any(|refusal| {
                            refusal.module_id == row.module_id
                                && refusal.workspace_id.as_ref().is_none_or(|workspace| {
                                    Some(workspace) == row.workspace_id.as_ref()
                                })
                        })
                    })
                    .collect();
                self.refused(base, new, refused).await;
                return;
            }
            Err(error) => {
                self.review_failed(base, new, rows, error).await;
                return;
            }
        };
        let runtime = self.card.runtime.clone();
        let now = async move { runtime.pending_settings_fingerprints().await.ok().flatten() };
        self.card
            .ask(view, files, new, modules, surface_seen, now, None)
            .await;
    }

    async fn review_failed(
        &mut self,
        base: u64,
        new: BTreeSet<PathBuf>,
        rows: Vec<subc_control::config::ConfigStatusFileError>,
        error: GateError,
    ) {
        tracing::debug!(code = %error.code, "settings file review unavailable");
        let failed = &error.settings_review_paths;
        if matches!(
            error.code.as_str(),
            "module_review_refused" | "value_invalid" | "schema_invalid"
        ) {
            let refused = rows
                .into_iter()
                .filter(|row| review_file_path(row).is_some_and(|path| failed.contains(&path)))
                .collect();
            return self.refused(base, new, refused).await;
        }
        let together =
            self.started.elapsed() < STARTUP_GRACE || !failed.iter().any(|path| new.contains(path));
        let now = Instant::now();
        for path in new {
            let result = if error.code == "settings_decline_kept" {
                Review::Kept
            } else if together || failed.contains(&path) {
                Review::Retry(now)
            } else {
                Review::Unfinished
            };
            self.card.history.apply(
                path,
                Event::ReviewResult {
                    base,
                    current_base: base,
                    result,
                },
            );
        }
    }

    async fn refused(
        &mut self,
        base: u64,
        new: BTreeSet<PathBuf>,
        refusals: Vec<subc_control::config::ConfigStatusFileError>,
    ) {
        let refused: BTreeSet<_> = refusals.iter().filter_map(review_file_path).collect();
        let accepted = config_work(self.card.runtime.clone(), ConfigWake::None, move |owner| {
            owner.set_settings_review_errors(base, refusals)
        })
        .await
        .unwrap_or(false);
        let current_base = self.card.current_base(base);
        // Without a refused file among the new ones, the next try would end in
        // the same way.
        let none_refused = refused.is_disjoint(&new);
        for path in new {
            let result = if accepted && refused.contains(&path) {
                Review::Settled
            } else if accepted && none_refused {
                Review::Retry(Instant::now())
            } else {
                Review::Unfinished
            };
            self.card.history.apply(
                path,
                Event::ReviewResult {
                    base,
                    current_base,
                    result,
                },
            );
        }
    }
}

impl ControlHandler {
    pub(crate) fn spawn_pending_settings_worker(
        self: &Arc<Self>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let runtime = self.config_runtime.clone()?;
        self.rescan.as_ref()?;
        let mut poll = tokio::time::interval(USER_FILE_POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let worker = SettingsWorker {
            card: OneCard::new(self.clone(), runtime, None),
            poll,
            started: Instant::now(),
            surface: SurfaceWatch::default(),
        };
        Some(tokio::spawn(worker.run()))
    }

    pub(super) async fn request_pending_settings_approval(
        &self,
        runtime: Arc<RuntimeOwner>,
        digest: subc_config::Digest,
        automatic: AutomaticSettingsAttempt,
    ) -> CardReply {
        // Connection zero is not allocated to ingress. The placeholder frame
        // supplies queue bookkeeping only; no reply is sent to a client. Cards of
        // projects are out beside each other, so each has a number of its own.
        let correlation = if automatic.of_a_project {
            FIRST_PROJECT_CORRELATION + automatic.token
        } else {
            1
        };
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let ctx = RouteCtx {
            connection_id: ConnectionId::new(0),
            egress: crate::router::FrameSink::new(sender),
        };
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            correlation,
            Vec::new(),
        )
        .map_err(|error| GateError::new("config_unavailable", error))?;
        Box::pin(self.execute_config_request_from(
            &ctx,
            &frame,
            runtime,
            ConfigControlRequest::Apply { digest },
            Some(automatic),
        ))
        .await
    }

    pub(super) async fn revert_config_plan(
        &self,
        runtime: &Arc<RuntimeOwner>,
        digest: subc_config::Digest,
    ) -> std::result::Result<Vec<subc_control::config::ConfigRevertFile>, GateError> {
        let operation = self.supervisor.operation_lock().lock_owned().await;
        let runtime = runtime.clone();
        // Once files can be moved aside, finish the transaction and publish
        // any recovery paths even if the requesting client disconnects.
        tokio::spawn(async move {
            let _operation = operation;
            runtime.revert_capture_plan(digest).await
        })
        .await
        .map_err(|error| GateError::new("config_unavailable", error))?
    }
}
