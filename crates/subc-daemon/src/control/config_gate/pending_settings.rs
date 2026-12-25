//! Files a card for settings files that were changed outside an approval.
//!
//! One card holds everything that waits. While it is out, the worker goes on
//! watching the files: a change in a file on the card withdraws it, and a change
//! in another file leads to a new card with everything, which takes its place.

use super::*;
use crate::config_gate::runtime::{
    unstamped::USER_FILE_POLL_INTERVAL, RuntimeOwner, SettingsCardResult as Decision,
    SettingsEvent as Event, SettingsFiles, SettingsHistory, SettingsReviewResult as Review,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use subc_protocol::error_codes::{
    APPROVAL_DECLINED, APPROVAL_PLAN_TOO_LARGE, APPROVAL_SURFACE_UNAVAILABLE,
};

const SETTINGS_QUIET_PERIOD: Duration = Duration::from_secs(30);
/// Longer while somebody may be reading a card that a new one would replace.
const QUIET_PERIOD_WITH_A_CARD: Duration = Duration::from_secs(120);
const SURFACE_RETRY: Duration = Duration::from_secs(300);
/// Modules start together with the service. A card without the settings of one
/// that isn't ready yet would differ from the card a surface still keeps.
const STARTUP_GRACE: Duration = Duration::from_secs(90);
// The phone's ConfigPlanCard decoder refuses plans with more than 64 changes.
const PHONE_CARD_MAX_CHANGES: usize = 64;
const PHONE_CARD_TOO_LARGE: &str = "too many changes for the phone card";
const NO_APPROVING_DEVICE: &str = "no approving device to send the card to";
const ON_THIS_COMPUTER: &str = "approve this change in Alfonso on this computer";
/// Its own settings decide who may approve, so no paired device approves them.
const SURFACE_MODULE: &str = "callosum";

type CardReply = std::result::Result<ConfigControlResponse, GateError>;

pub(super) struct AutomaticSettingsAttempt {
    pub(super) token: u64,
    pub(super) feedback: Option<tokio::sync::mpsc::UnboundedSender<CardFeedback>>,
    /// The digest of a waiting card whose place this one takes.
    pub(super) replaces: Option<subc_config::Digest>,
}

pub(super) enum CardFeedback {
    /// The approval is reserved; the card is about to be sent.
    Filed,
    Sent(super::phone::SentCard),
    /// The surface answered with an error: this card doesn't stand.
    Refused,
    /// A person said yes or no.
    Answered,
}

struct OpenCard {
    digest: subc_config::Digest,
    token: u64,
    base: u64,
    covered: Vec<PathBuf>,
    modules: BTreeMap<PathBuf, String>,
    /// What the files were when the card was made.
    files: SettingsFiles,
    /// Whether the surface keeps the card until somebody answers.
    keeps: bool,
    task: tokio::task::JoinHandle<CardReply>,
    feedback: tokio::sync::mpsc::UnboundedReceiver<CardFeedback>,
    filed: bool,
    answered: bool,
    refused: bool,
    sent: Option<super::phone::SentCard>,
    /// The card that still stands if the surface refuses this one.
    replaced: Option<StandingCard>,
}

impl OpenCard {
    fn agrees(&self, base: u64, files: &SettingsFiles) -> bool {
        self.base == base && files.agrees_on(&self.files, &self.covered)
    }

    /// The card that stands on the surface after this request ended without an
    /// answer, if the surface keeps cards.
    fn leave_standing(&mut self) -> Option<StandingCard> {
        match self.sent.take().filter(|_| self.keeps) {
            Some(sent) => Some(StandingCard {
                digest: self.digest.clone(),
                base: self.base,
                covered: self.covered.clone(),
                files: std::mem::take(&mut self.files),
                sent,
            }),
            // This card never reached the surface; the one before it may stand.
            None => self.replaced.take(),
        }
    }
}

impl Drop for OpenCard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A card that a surface keeps although no request waits for its answer.
struct StandingCard {
    digest: subc_config::Digest,
    base: u64,
    covered: Vec<PathBuf>,
    files: SettingsFiles,
    sent: super::phone::SentCard,
}

/// The files of one module in a plan and how many changes they hold.
struct Share {
    turn: u64,
    module: String,
    paths: Vec<PathBuf>,
    changes: usize,
}

/// Which files go on the next card if not all fit: as many modules as fit
/// beside `taken` changes, in order of their turn. Files that never fit on a
/// card come second, those that have to wait third.
fn share_out(
    mut shares: Vec<Share>,
    mut taken: usize,
) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    shares.sort_by(|a, b| (a.turn, &a.module).cmp(&(b.turn, &b.module)));
    let (mut next, mut never, mut wait) = (Vec::new(), Vec::new(), Vec::new());
    for share in shares {
        if share.changes > PHONE_CARD_MAX_CHANGES {
            never.extend(share.paths);
        } else if taken + share.changes <= PHONE_CARD_MAX_CHANGES {
            taken += share.changes;
            next.extend(share.paths);
        } else {
            wait.extend(share.paths);
        }
    }
    (next, never, wait)
}

fn review_file_path(row: &subc_control::config::ConfigStatusFileError) -> Option<PathBuf> {
    row.error.path.as_ref().map(PathBuf::from)
}

struct SettingsWorker {
    handler: Arc<ControlHandler>,
    runtime: Arc<RuntimeOwner>,
    poll: tokio::time::Interval,
    started: Instant,
    history: SettingsHistory,
    open: Option<OpenCard>,
    standing: Option<StandingCard>,
    /// The surface's connection for which waiting changes were taken up.
    surface: Option<ConnectionId>,
}

/// How the open card's request ended. Never returns without an open card.
async fn card_end(open: &mut Option<OpenCard>) -> CardReply {
    match open {
        Some(card) => (&mut card.task)
            .await
            .unwrap_or_else(|error| Err(GateError::new("config_unavailable", error))),
        None => std::future::pending().await,
    }
}

impl SettingsWorker {
    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                result = card_end(&mut self.open) => self.card_ended(result).await,
                _ = self.poll.tick() => self.look().await,
            }
        }
    }

    /// The store revision that approvals are based on now, or one that no card
    /// can have if settings approval is off.
    fn current_base(&self, base: u64) -> u64 {
        self.runtime
            .stamped_settings_base()
            .unwrap_or(base.wrapping_add(1))
    }

    fn take_feedback(&mut self) {
        let Some(card) = &mut self.open else {
            return;
        };
        while let Ok(feedback) = card.feedback.try_recv() {
            match feedback {
                CardFeedback::Filed => {
                    card.filed = true;
                    self.history.each(
                        card.covered.iter().cloned(),
                        Event::CardFiled {
                            digest: card.digest.clone(),
                            base: card.base,
                        },
                    );
                }
                CardFeedback::Sent(sent) => card.sent = Some(sent),
                CardFeedback::Refused => card.refused = true,
                CardFeedback::Answered => card.answered = true,
            }
        }
    }

    async fn look(&mut self) {
        self.take_feedback();
        // The card stays while the files can't be read as a whole: an approval
        // checks them again before it commits.
        let unwritten = self.runtime.retry_user_files().await;
        let Ok(observed) = self.runtime.pending_settings_fingerprints().await else {
            return;
        };
        let Some((base, files)) = observed else {
            self.withdraw().await;
            self.take_down_standing(None);
            self.history = SettingsHistory::default();
            return;
        };
        let now = Instant::now();
        let changed = self.history.observe(&files, now, now_ms());
        if let Some(card) = &self.open {
            let (digest, token) = (card.digest.clone(), card.token);
            let declined = self
                .runtime
                .settings_decline_accepted(&digest, token)
                .unwrap_or(false);
            if card.answered && !declined {
                // The yes is being applied, which changes the base itself.
                return;
            }
            let known = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
                owner.plan_get(&digest)
            })
            .await
            .is_ok();
            if !known || !card.agrees(base, &files) {
                self.withdraw().await;
            }
        }
        self.history.compare_with(base, &files);
        self.take_down_standing(Some((base, &files)));
        self.history.elapse(
            now,
            if self.open.is_some() {
                QUIET_PERIOD_WITH_A_CARD
            } else {
                SETTINGS_QUIET_PERIOD
            },
        );
        let surface = self.handler.config_phone_surface_snapshot().await.is_some();
        // The registry names the connection. The surface is also away for a
        // moment while a withdrawn card leaves it, which is no new connection.
        let connection = self
            .handler
            .registry
            .get_module(SURFACE_MODULE)
            .ok()
            .flatten()
            .map(|registration| registration.connection_id);
        if connection.is_none() {
            self.surface = None;
        } else if surface && self.surface != connection {
            self.surface = connection;
            self.history.all(Event::SurfaceConnected(now));
        }
        let mut due = self.history.due(&files, now, surface, self.open.is_some());
        // A file without what was approved for it would lead to a card that asks
        // to undo that. It gets its turn once the service has written it.
        let permit = self.handler.upgrade_settings_guard();
        if let (Ok(unwritten), Ok(permit)) = (unwritten, permit) {
            due.retain(|path| !unwritten.contains(path));
            if !due.is_empty() {
                let held = self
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
        let _ = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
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
        self.history.desktop_reason().or_else(|| {
            (self.open.is_none() && self.history.has_device_wait()).then_some(NO_APPROVING_DEVICE)
        })
    }

    async fn publish_reason(&self, base: u64) {
        let reason = self.waiting_reason();
        let _ = config_work(self.runtime.clone(), ConfigWake::Delivery, move |owner| {
            owner.set_pending_settings_card_reason(base, reason)
        })
        .await;
    }

    /// Take a card down that the surface keeps without a request, once its plan
    /// is over.
    fn take_down_standing(&mut self, now: Option<(u64, &SettingsFiles)>) {
        if self.standing.as_ref().is_some_and(|card| {
            now.is_none_or(|(base, files)| {
                card.base != base || !files.agrees_on(&card.files, &card.covered)
            })
        }) {
            if let Some(card) = self.standing.take() {
                card.sent.withdraw(&self.runtime);
            }
        }
    }

    /// The plan on the open card is over: a file on it changed again, or the
    /// approved settings did.
    async fn withdraw(&mut self) {
        self.take_feedback();
        let Some(mut card) = self.open.take() else {
            return;
        };
        let declined = self
            .runtime
            .settings_decline_accepted(&card.digest, card.token)
            .unwrap_or(false);
        self.discard_plan(card.digest.clone(), card.token).await;
        if !declined {
            // The request notices that its plan is gone and withdraws the card.
            // An accepted "no" goes on without the request.
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut card.task).await;
        }
        self.end_covered(
            &card,
            if declined {
                Decision::Kept
            } else {
                Decision::Withdrawn
            },
        );
    }

    fn end_covered(&mut self, card: &OpenCard, result: Decision) {
        let event = if card.filed {
            Event::CardDecided {
                digest: card.digest.clone(),
                result,
            }
        } else {
            // The files are still being reviewed as far as the history knows.
            Event::ReviewResult {
                base: card.base,
                current_base: self.current_base(card.base),
                result: match result {
                    Decision::Settled => Review::Settled,
                    Decision::Kept => Review::Kept,
                    Decision::Withdrawn => Review::Ready,
                    Decision::Held => Review::Held,
                    Decision::Unanswered => Review::Unfinished,
                    Decision::Retry(now) => Review::Retry(now),
                    Decision::WaitForDevice { order, retry_at } => {
                        Review::WaitForDevice { order, retry_at }
                    }
                    Decision::WaitForDesktop(reason) => Review::WaitForDesktop(reason),
                },
            }
        };
        self.history.each(card.covered.iter().cloned(), event);
    }

    async fn discard_plan(&self, digest: subc_config::Digest, token: u64) {
        let _ = config_work(self.runtime.clone(), ConfigWake::Delivery, move |owner| {
            owner.withdraw_settings_card(&digest, token, false)
        })
        .await;
    }

    async fn card_ended(&mut self, result: CardReply) {
        self.take_feedback();
        let Some(mut card) = self.open.take() else {
            return;
        };
        let kept = self
            .runtime
            .settings_decline_accepted(&card.digest, card.token)
            .unwrap_or(true);
        if kept {
            self.end_covered(&card, Decision::Kept);
        }
        let now = Instant::now();
        let ask_again = Decision::WaitForDevice {
            order: card.token,
            retry_at: now + SURFACE_RETRY,
        };
        match result {
            Err(error) if kept && error.code != "settings_card_declined" => {
                tracing::debug!(code = %error.code, "declined settings were not restored");
            }
            Ok(_) => self.end_covered(&card, Decision::Settled),
            Err(error) => {
                // Only a person's "no" is an answer. Everything else leaves the
                // files as they are, and the change goes on waiting.
                self.standing = if card.refused {
                    card.replaced.take()
                } else if error.code == APPROVAL_SURFACE_UNAVAILABLE {
                    // Only the request ended. The surface keeps the card.
                    card.leave_standing()
                } else {
                    None
                };
                match error.code.as_str() {
                    "settings_card_declined" => self.end_covered(&card, Decision::Settled),
                    "settings_card_expired" if !card.keeps => {
                        self.end_covered(&card, Decision::Unanswered)
                    }
                    "settings_card_expired" | APPROVAL_SURFACE_UNAVAILABLE | APPROVAL_DECLINED => {
                        self.end_covered(&card, ask_again)
                    }
                    APPROVAL_PLAN_TOO_LARGE => self.split(&card),
                    code => {
                        tracing::debug!(code, "settings file approval ended without applying");
                        self.end_covered(&card, Decision::Retry(now))
                    }
                }
            }
        }
        self.discard_plan(card.digest.clone(), card.token).await;
        self.publish_reason(card.base).await;
    }

    /// The surface can't show a card this large. The files of the first module
    /// get one of their own, or those of the card that still stands.
    fn split(&mut self, card: &OpenCard) {
        let first: BTreeSet<PathBuf> = match &self.standing {
            Some(standing) => standing.covered.iter().cloned().collect(),
            None => {
                let module = card.covered.first().and_then(|path| card.modules.get(path));
                card.covered
                    .iter()
                    .filter(|path| card.modules.get(*path) == module)
                    .cloned()
                    .collect()
            }
        };
        if card.covered.iter().all(|path| first.contains(path)) {
            self.end_covered(card, Decision::WaitForDesktop(ON_THIS_COMPUTER));
            return;
        }
        self.end_covered(card, Decision::Held);
        self.history.each(first, Event::OthersDecided);
    }

    /// Do `work` for the next card and go on watching the open one: a change in
    /// a file on it withdraws it at once.
    async fn beside_card<T>(&mut self, work: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(work);
        while self.open.is_some() {
            tokio::select! {
                biased;
                done = &mut work => return done,
                _ = self.poll.tick() => {}
            }
            let observed = self.runtime.pending_settings_fingerprints().await;
            if let (Some(card), Ok(observed)) = (&self.open, observed) {
                let agrees = observed.is_some_and(|(base, files)| card.agrees(base, &files));
                if !agrees && !card.answered {
                    self.withdraw().await;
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
        let open = self.open.as_ref().map(|card| card.digest.clone());
        let mut wanted = due.clone();
        if let Some(card) = &self.open {
            wanted.extend(card.covered.iter().cloned());
        }
        self.history
            .each(due.iter().cloned(), Event::ReviewStarted { base });
        let result = |current_base, result| Event::ReviewResult {
            base,
            current_base,
            result,
        };
        let runtime = self.runtime.clone();
        let witnesses = files.witnesses(&wanted);
        let captured = self
            .beside_card(async move { runtime.prepare_settings_attempt(Some(witnesses)).await })
            .await;
        let current = self.current_base(base);
        let still_open =
            |worker: &Self| worker.open.as_ref().map(|card| &card.digest) == open.as_ref();
        let capture = match captured {
            Ok(capture) => capture,
            Err(error) => {
                tracing::debug!(code = %error.code, "settings file capture unavailable");
                let now = Instant::now();
                // The service reads its own settings file without the project
                // registry, so a registry that is away doesn't hold it up.
                let own = self.runtime.own_settings_path();
                for path in due.iter().cloned() {
                    let alone = path == own && due.len() > 1;
                    let retry = if alone {
                        Review::Ready
                    } else {
                        Review::Retry(now)
                    };
                    self.history.apply(path, result(current, retry));
                }
                return;
            }
        };
        if current != base || !still_open(self) {
            self.history.each(due, result(current, Review::Ready));
            return;
        }
        let settled = capture.settled;
        self.history
            .each(settled.iter().cloned(), result(base, Review::Settled));
        let _ = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
            owner.clear_settings_review_success(base, &settled)
        })
        .await;
        let Some(prepared) = capture.plan else {
            self.history.each(due, Event::Capture { covered: false });
            return;
        };
        if prepared.settings_review_base() != base {
            let moved = prepared.settings_review_base();
            self.history.each(due, result(moved, Review::Ready));
            return;
        }
        let rows = prepared.settings_review_files();
        let modules: BTreeMap<PathBuf, String> = rows
            .iter()
            .filter_map(|row| Some((review_file_path(row)?, row.module_id.clone())))
            .collect();
        for path in &due {
            self.history.apply(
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
        if new.iter().any(|path| modules[path] == SURFACE_MODULE) {
            for path in new {
                let own = modules[&path] == SURFACE_MODULE;
                let next = if own {
                    Review::WaitForDesktop(ON_THIS_COMPUTER)
                } else {
                    Review::Ready
                };
                self.history.apply(path, result(base, next));
            }
            return;
        }
        let (handler, runtime) = (self.handler.clone(), self.runtime.clone());
        let reviewed = self
            .beside_card(async move { handler.review_config_plan(runtime, prepared).await })
            .await;
        let current = self.current_base(base);
        if current != base {
            self.history.each(new, result(current, Review::Ready));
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
        let digest = view.digest.clone();
        let token = self.runtime.next_settings_request_order();
        let claimed = digest.clone();
        if config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
            owner.claim_automatic_settings_plan(&claimed, token)
        })
        .await
        .is_err()
        {
            self.history
                .each(new, result(current, Review::Retry(Instant::now())));
            return;
        }
        let covered: Vec<PathBuf> = view
            .settings_file_change
            .iter()
            .flat_map(|change| change.files.iter().map(|file| file.path.clone()))
            .collect();
        for path in &new {
            self.history.apply(
                path.clone(),
                Event::Capture {
                    covered: covered.contains(path),
                },
            );
        }
        let unchanged = self
            .runtime
            .pending_settings_fingerprints()
            .await
            .is_ok_and(|now| {
                now.is_some_and(|(revision, now)| {
                    revision == base && now.agrees_on(&files, &covered)
                })
            });
        if !unchanged || !still_open(self) {
            self.history.each(new, result(current, Review::Ready));
        } else if view.plan.changeset.fields.len() > PHONE_CARD_MAX_CHANGES {
            self.share_out_card(base, &modules, new, &view.plan.changeset.fields);
        } else if let Some(surface) = self
            .handler
            .config_phone_surface()
            .await
            // Of a surface that has only just come, the changes that waited for
            // it are missing here. The next look takes them together.
            .filter(|_| surface_seen)
        {
            if self.make_room(base).await {
                self.open_card(base, files, covered, modules, digest, token, surface)
                    .await;
                return;
            }
            self.history
                .each(new, result(self.current_base(base), Review::Ready));
        } else {
            self.history.each(
                new,
                result(
                    current,
                    Review::WaitForDevice {
                        order: token,
                        retry_at: Instant::now(),
                    },
                ),
            );
        }
        self.discard_plan(digest, token).await;
    }

    fn share_out_card(
        &mut self,
        base: u64,
        modules: &BTreeMap<PathBuf, String>,
        new: BTreeSet<PathBuf>,
        fields: &[subc_config::FieldChange],
    ) {
        let on_card: BTreeSet<&String> = self
            .open
            .iter()
            .flat_map(|card| card.modules.values())
            .collect();
        let count = |wanted: &dyn Fn(&String) -> bool| {
            fields
                .iter()
                .filter(|field| wanted(&field.module_id))
                .count()
        };
        let mut shares = BTreeMap::<&String, Share>::new();
        for path in new {
            let module = &modules[&path];
            let turn = self.history.turn(&path);
            let share = shares.entry(module).or_insert_with(|| Share {
                turn,
                module: module.clone(),
                paths: Vec::new(),
                changes: count(&|id| id == module),
            });
            share.turn = share.turn.min(turn);
            share.paths.push(path);
        }
        let taken = count(&|id| on_card.contains(id));
        let (next, never, wait) = share_out(shares.into_values().collect(), taken);
        for (paths, review) in [
            (next, Review::Ready),
            (never, Review::WaitForDesktop(PHONE_CARD_TOO_LARGE)),
            (wait, Review::Held),
        ] {
            self.history.each(
                paths,
                Event::ReviewResult {
                    base,
                    current_base: base,
                    result: review,
                },
            );
        }
    }

    /// End the open card's request so that a new card can take its place.
    /// False if somebody answered it in the meantime.
    async fn make_room(&mut self, base: u64) -> bool {
        self.take_feedback();
        if self
            .open
            .as_ref()
            .is_some_and(|card| card.answered || card.task.is_finished())
        {
            return false;
        }
        let Some(mut card) = self.open.take() else {
            return true;
        };
        // Ending the request takes the card down on a surface that can't
        // exchange cards. One that can keeps it until the new card stands.
        card.task.abort();
        let _ = (&mut card.task).await;
        self.discard_plan(card.digest.clone(), card.token).await;
        let declined = self
            .runtime
            .settings_decline_accepted(&card.digest, card.token)
            .unwrap_or(true);
        if declined || self.current_base(base) != base {
            self.end_covered(
                &card,
                if declined {
                    Decision::Kept
                } else {
                    Decision::Withdrawn
                },
            );
            return false;
        }
        self.end_covered(&card, Decision::Withdrawn);
        self.history
            .each(card.covered.iter().cloned(), Event::ReviewStarted { base });
        self.standing = card.leave_standing();
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_card(
        &mut self,
        base: u64,
        files: SettingsFiles,
        covered: Vec<PathBuf>,
        modules: BTreeMap<PathBuf, String>,
        digest: subc_config::Digest,
        token: u64,
        surface: crate::config_gate::PhoneSurface,
    ) {
        let times = self.history.times(&covered);
        let timed = digest.clone();
        let reason = self.history.desktop_reason();
        let _ = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
            owner.set_settings_change_times(&timed, times)?;
            owner.set_pending_settings_card_reason(base, reason)
        })
        .await;
        let replaced = self
            .standing
            .take()
            .filter(|card| card.sent.connection().get() == surface.connection);
        let (send, feedback) = tokio::sync::mpsc::unbounded_channel();
        let attempt = AutomaticSettingsAttempt {
            token,
            feedback: Some(send),
            replaces: replaced
                .as_ref()
                .map(|card| card.digest.clone())
                .filter(|earlier| *earlier != digest),
        };
        let (handler, runtime, asked) =
            (self.handler.clone(), self.runtime.clone(), digest.clone());
        self.open = Some(OpenCard {
            digest,
            token,
            base,
            covered,
            modules,
            files,
            keeps: surface.keeps_cards,
            task: tokio::spawn(async move {
                handler
                    .request_pending_settings_approval(runtime, asked, attempt)
                    .await
            }),
            feedback,
            filed: false,
            answered: false,
            refused: false,
            sent: None,
            replaced,
        });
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
            self.history.apply(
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
        let accepted = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
            owner.set_settings_review_errors(base, refusals)
        })
        .await
        .unwrap_or(false);
        let current_base = self.current_base(base);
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
            self.history.apply(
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
            handler: self.clone(),
            runtime,
            poll,
            started: Instant::now(),
            history: SettingsHistory::default(),
            open: None,
            standing: None,
            surface: None,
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
        // supplies queue bookkeeping only; no reply is sent to a client.
        let (sender, _receiver) = tokio::sync::mpsc::channel(1);
        let ctx = RouteCtx {
            connection_id: ConnectionId::new(0),
            egress: crate::router::FrameSink::new(sender),
        };
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn share(turn: u64, module: &str, changes: usize) -> Share {
        Share {
            turn,
            module: module.into(),
            paths: vec![module.into()],
            changes,
        }
    }

    #[test]
    fn config_pending_settings_a_card_takes_as_many_modules_as_fit_in_64_changes() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            share_out(vec![share(u64::MAX, "a", 40), share(u64::MAX, "b", 24)], 0),
            (paths(&["a", "b"]), vec![], vec![])
        );
        assert_eq!(
            share_out(
                vec![
                    share(u64::MAX, "a", 40),
                    share(u64::MAX, "b", 40),
                    share(u64::MAX, "c", 65),
                    share(7, "d", 20),
                ],
                0
            ),
            (paths(&["d", "a"]), paths(&["c"]), paths(&["b"])),
            "the one that waited longest goes first, and 65 never fit"
        );
        assert_eq!(
            share_out(vec![share(u64::MAX, "a", 25)], 40),
            (vec![], vec![], paths(&["a"])),
            "the changes on the open card count"
        );
    }
}
