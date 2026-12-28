//! Files a card for each project whose own settings files a Fonso changed.
//!
//! It is a worker beside the one for personal and workspace files, because the
//! two kinds of card mean something else with "no": there the approved contents
//! go back into the files, and here nothing is written. A project's file belongs
//! to its repository. So a card holds the files of one project and never a file
//! of the other kind.

use super::one_card::{CardReply, OneCard, SurfaceWatch, STARTUP_GRACE};
use super::project_carry::blamed;
use super::*;
use crate::config_gate::runtime::{
    carry_reasons, unstamped::USER_FILE_POLL_INTERVAL, CarryLook, ProjectCardFiles, ProjectFile,
    RuntimeOwner, SettingsEvent as Event, SettingsFiles, SettingsReviewResult as Review,
};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::task::Poll;

/// How many waiting requests a surface takes at once, over all kinds of card.
const SURFACE_PLACES: usize = 2;
/// One place stays free for the card for personal and workspace files. The other
/// projects wait for their turn, the one that waited longest first.
const PROJECT_CARDS_AT_ONCE: usize = SURFACE_PLACES - 1;
/// A card can stand indefinitely unless another project is ready for its place.
const PROJECT_CARD_TURN: Duration = Duration::from_secs(8 * 60 * 60);

struct ProjectCard {
    card: OneCard,
    /// Since when a card for this project is due.
    due_since: Option<Instant>,
}

struct ProjectSettingsWorker {
    handler: Arc<ControlHandler>,
    runtime: Arc<RuntimeOwner>,
    poll: tokio::time::Interval,
    started: Instant,
    surface: SurfaceWatch,
    projects: BTreeMap<String, ProjectCard>,
}

/// Which project's request ended, and how. Never returns without an open card.
async fn a_card_ends(projects: &mut BTreeMap<String, ProjectCard>) -> (String, CardReply) {
    std::future::poll_fn(|cx| {
        for (id, project) in projects.iter_mut() {
            let ended = project.card.open.as_mut().map(|card| card.poll_end(cx));
            if let Some(Poll::Ready(ended)) = ended {
                return Poll::Ready((id.clone(), ended));
            }
        }
        Poll::Pending
    })
    .await
}

impl ProjectSettingsWorker {
    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                (project, result) = a_card_ends(&mut self.projects) => {
                    if let Some(project) = self.projects.get_mut(&project) {
                        project.card.card_ended(result).await;
                    }
                }
                _ = self.poll.tick() => self.look().await,
            }
        }
    }

    async fn look(&mut self) {
        // A card stays while nobody can say which projects there are: an approval
        // checks the files again before it commits.
        let Ok(observed) = self.runtime.project_card_files().await else {
            return;
        };
        let Some((base, mut observed)) = observed else {
            for project in self.projects.values_mut() {
                project.card.withdraw().await;
                project.card.take_down_standing(None);
                project.card.look_here(None).await;
            }
            self.projects.clear();
            return;
        };
        for id in observed.keys() {
            if !self.projects.contains_key(id) {
                let card =
                    OneCard::new(self.handler.clone(), self.runtime.clone(), Some(id.clone()));
                let project = ProjectCard {
                    card,
                    due_since: None,
                };
                self.projects.insert(id.clone(), project);
            }
        }
        let now = Instant::now();
        let (surface, event) = self.surface.look(&self.handler, &self.runtime, now).await;
        let mut due = Vec::new();
        for (id, project) in &mut self.projects {
            let files = observed.entry(id.clone()).or_default();
            let wanted = project
                .look(base, &files.files, now, surface, event.clone())
                .await;
            if !wanted.is_empty() {
                let since = *project.due_since.get_or_insert(now);
                due.push((since, id.clone(), wanted));
            }
        }
        self.projects.retain(|id, project| {
            !observed[id].files.is_empty()
                || project.card.open.is_some()
                || project.card.standing.is_some()
                || project.card.here.is_some()
        });
        due.sort();
        for (_, id, wanted) in due {
            let others = self
                .projects
                .iter()
                .filter(|(other, project)| **other != id && project.card.open.is_some())
                .count();
            let outgoing = (others >= PROJECT_CARDS_AT_ONCE && surface)
                .then(|| {
                    self.projects.iter().find_map(|(other, project)| {
                        let card = project.card.open.as_ref()?;
                        (other != &id
                            && !card.answered
                            && card.sent_at().is_some_and(|sent| {
                                now.saturating_duration_since(sent) >= PROJECT_CARD_TURN
                            }))
                        .then(|| other.clone())
                    })
                })
                .flatten();
            if others < PROJECT_CARDS_AT_ONCE || outgoing.is_some() {
                let files = observed.remove(&id).unwrap_or_default();
                self.file(&id, base, files, wanted, surface, outgoing).await;
            }
        }
    }

    /// Do `work` for the next card and go on watching those that are out: a
    /// change in a file on one of them withdraws it at once.
    async fn beside_cards<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        while self
            .projects
            .values()
            .any(|project| project.card.open.is_some())
        {
            tokio::select! {
                biased;
                done = &mut work => return done,
                _ = self.poll.tick() => {}
            }
            let Ok(observed) = self.runtime.project_card_files().await else {
                continue;
            };
            let (base, observed) = observed.unwrap_or_default();
            let nothing = ProjectCardFiles::default();
            for (id, project) in &mut self.projects {
                let files = observed.get(id).unwrap_or(&nothing);
                let over = project
                    .card
                    .open
                    .as_ref()
                    .is_some_and(|card| !card.answered && !card.agrees(base, &files.files));
                if over {
                    project.card.withdraw().await;
                }
            }
        }
        work.await
    }

    /// Plan the files in `due`, together with those on the project's open card.
    /// A module that isn't ready or refuses its file is left out, and the rest
    /// is tried without it.
    async fn review(
        &mut self,
        contents: BTreeMap<ProjectFile, Option<subc_config::Digest>>,
    ) -> std::result::Result<(CarryLook, Option<subc_control::config::ConfigPlanView>), GateError>
    {
        let mut refused = BTreeMap::new();
        loop {
            let running = self.handler.running_modules()?;
            let (runtime, wanted, out) = (self.runtime.clone(), contents.clone(), refused.clone());
            let mut look = self
                .beside_cards(
                    async move { runtime.prepare_project_card(wanted, running, out).await },
                )
                .await?;
            let Some(plan) = look.plan.take() else {
                return Ok((look, None));
            };
            let (handler, runtime) = (self.handler.clone(), self.runtime.clone());
            let reviewed = self
                .beside_cards(async move { handler.review_config_plan(runtime, plan).await })
                .await;
            let error = match reviewed {
                Ok(view) if view.refusals.is_empty() => return Ok((look, Some(view))),
                Ok(_) => GateError::new("plan_refused", "a project can't be planned"),
                Err(error) => error,
            };
            let blamed = blamed(&look, &error);
            if blamed.is_empty() {
                return Err(error);
            }
            refused.extend(blamed.into_iter().map(|file| (file, error.code.clone())));
        }
    }

    async fn file(
        &mut self,
        id: &str,
        base: u64,
        observed: ProjectCardFiles,
        due: BTreeSet<PathBuf>,
        surface_seen: bool,
        outgoing: Option<String>,
    ) {
        let ProjectCardFiles { files, contents } = observed;
        let project = &mut self.projects.get_mut(id).expect("a due project").card;
        let open = project.open.as_ref().map(|card| card.digest.clone());
        let on_card: BTreeSet<PathBuf> = project
            .open
            .iter()
            .flat_map(|card| card.covered.iter().cloned())
            .collect();
        project
            .history
            .each(due.iter().cloned(), Event::ReviewStarted { base });
        let wanted = contents
            .into_iter()
            .filter(|((_, path), _)| due.contains(path) || on_card.contains(path))
            .collect();
        let reviewed = self.review(wanted).await;
        let starting = self.started.elapsed() < STARTUP_GRACE;
        let project = &mut self.projects.get_mut(id).expect("a due project").card;
        let current_base = project.current_base(base);
        let result = |result| Event::ReviewResult {
            base,
            current_base,
            result,
        };
        let now = Instant::now();
        let (look, view) = match reviewed {
            Ok(reviewed) => reviewed,
            Err(error) => {
                tracing::debug!(code = %error.code, detail = %error.detail, "a project's settings files can't be reviewed now");
                project.history.each(due, result(Review::Retry(now)));
                return;
            }
        };
        let still_open = project.open.as_ref().map(|card| &card.digest) == open.as_ref();
        if current_base != base || !still_open {
            project.history.each(due, result(Review::Ready));
            return;
        }
        // Modules start together with the service. A card without one that isn't
        // ready yet would differ from the card that a surface still keeps. And a
        // file that is on the card that is out must not fall off the next one.
        let incomplete = look
            .out
            .iter()
            .any(|((_, path), code)| on_card.contains(path) || (starting && !is_refusal(code)));
        let modules: BTreeMap<PathBuf, String> = look
            .takes
            .keys()
            .map(|(module, path)| (path.clone(), module.clone()))
            .collect();
        for ((_, path), code) in &look.out {
            let next = if is_refusal(code) {
                Review::Settled
            } else if code == carry_reasons::CHANGED {
                Review::Ready
            } else {
                Review::Retry(now)
            };
            project.history.apply(path.clone(), result(next));
        }
        let new: BTreeSet<PathBuf> = due
            .into_iter()
            .filter(|path| modules.contains_key(path))
            .collect();
        if incomplete {
            project.history.each(new, result(Review::Retry(now)));
            return;
        }
        let Some(view) = view.filter(|_| !new.is_empty()) else {
            return;
        };
        let (runtime, of) = (self.runtime.clone(), id.to_owned());
        let latest = async move {
            let (base, mut projects) = runtime.project_card_files().await.ok()??;
            Some((base, projects.remove(&of)?.files))
        };
        let mut next = self.projects.remove(id).expect("a due project");
        let exchange = !self
            .projects
            .values()
            .any(|project| project.card.standing.is_some());
        let mut outgoing = outgoing.as_ref().and_then(|id| self.projects.get_mut(id));
        let rotated = next
            .card
            .ask(
                view,
                files,
                new,
                modules,
                surface_seen,
                latest,
                outgoing
                    .as_mut()
                    .map(|project| (&mut project.card, exchange)),
            )
            .await;
        if rotated {
            outgoing.expect("a rotated project").due_since = Some(Instant::now());
        }
        if next.card.open.is_some() {
            next.due_since = None;
        }
        self.projects.insert(id.to_owned(), next);
    }
}

/// Whether the file has to change before it can be on a card.
fn is_refusal(code: &str) -> bool {
    matches!(
        code,
        "module_review_refused"
            | "value_invalid"
            | "schema_invalid"
            | carry_reasons::UNDECLARED
            | carry_reasons::NOT_REGISTERED
    ) || code.starts_with("layer_")
}

impl ProjectCard {
    /// Take in what the project's files are now, and withdraw a card that is
    /// over. Returns the files that a card should be filed for.
    async fn look(
        &mut self,
        base: u64,
        files: &SettingsFiles,
        now: Instant,
        surface: bool,
        event: Option<Event>,
    ) -> BTreeSet<PathBuf> {
        let card = &mut self.card;
        card.take_feedback();
        card.history.observe(files, now, now_ms());
        if let Some(open) = &card.open {
            if open.answered {
                // The answer is being applied. The request's end says how it went.
                return BTreeSet::new();
            }
            let digest = open.digest.clone();
            let known = config_work(card.runtime.clone(), ConfigWake::None, move |owner| {
                owner.plan_get(&digest)
            })
            .await
            .is_ok();
            if !known || !open.agrees(base, files) {
                card.withdraw().await;
            }
        }
        card.history.keep_only(files);
        card.history.compare_with(base, files);
        card.take_down_standing(Some((base, files)));
        card.look_here(Some((base, files))).await;
        card.elapse(now);
        if let Some(event) = event {
            card.history.all(event);
        }
        card.history.due(files, now, surface, card.open.is_some())
    }
}

impl ControlHandler {
    pub(crate) fn spawn_project_settings_worker(
        self: &Arc<Self>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let runtime = self.config_runtime.clone()?;
        self.rescan.as_ref()?;
        let mut poll = tokio::time::interval(USER_FILE_POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let worker = ProjectSettingsWorker {
            handler: self.clone(),
            runtime,
            poll,
            started: Instant::now(),
            surface: SurfaceWatch::default(),
            projects: BTreeMap::new(),
        };
        Some(tokio::spawn(worker.run()))
    }
}
