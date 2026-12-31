//! The one card that a group of settings files has, from its plan to its end.
//!
//! The files of a person and of workspaces are one group, and those of each
//! project are one of their own. What happens to a card doesn't depend on the
//! group: a new one takes its place, a plan that is over withdraws it, and an
//! answer ends it. What a "no" does to the files is up to the plan.

use super::*;
use crate::config_gate::no_card;
use crate::config_gate::runtime::{
    RuntimeOwner, SettingsCardResult as Decision, SettingsEvent as Event, SettingsFiles,
    SettingsHistory, SettingsReviewResult as Review,
};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::task::Poll;
use subc_protocol::error_codes::{
    APPROVAL_DECLINED, APPROVAL_PLAN_TOO_LARGE, APPROVAL_SURFACE_UNAVAILABLE,
};

const SETTINGS_QUIET_PERIOD: Duration = Duration::from_secs(30);
/// Longer while somebody may be reading a card that a new one would replace.
const QUIET_PERIOD_WITH_A_CARD: Duration = Duration::from_secs(120);
/// A file that changes under its card takes the card back, and the next one makes
/// the phone ring again. After this many within an hour the service waits longer,
/// so that a program that keeps writing can't go on with that.
const CARDS_TAKEN_BACK: usize = 3;
const TAKEN_BACK_WITHIN: Duration = Duration::from_secs(60 * 60);
const QUIET_PERIOD_AFTER_MANY: Duration = Duration::from_secs(10 * 60);
const SURFACE_RETRY: Duration = Duration::from_secs(300);
/// The card's request ended because the person is asked here. The card stands, and
/// this is how soon the service listens to it again if the change still waits.
pub(super) const ASKED_HERE: &str = "settings_card_asked_here";
pub(super) const YIELDED: &str = "settings_card_yielded";
const ASKED_HERE_RETRY: Duration = Duration::from_secs(30);
/// Modules start together with the service. A card without the settings of one
/// that isn't ready yet would differ from the card a surface still keeps.
pub(super) const STARTUP_GRACE: Duration = Duration::from_secs(90);
// The phone's ConfigPlanCard decoder refuses plans with more than 64 changes.
const PHONE_CARD_MAX_CHANGES: usize = 64;
/// Its own settings decide who may approve, so no paired device approves them.
pub(super) const SURFACE_MODULE: &str = "callosum";
/// How long the surface may take to end a withdrawn request, so that another one
/// can have its place.
const PLACE_FREED: Duration = Duration::from_secs(1);

pub(super) type CardReply = std::result::Result<ConfigControlResponse, GateError>;

pub(super) struct AutomaticSettingsAttempt {
    pub(super) token: u64,
    pub(super) feedback: Option<tokio::sync::mpsc::UnboundedSender<CardFeedback>>,
    /// The digest of a waiting card whose place this one takes.
    pub(super) replaces: Option<subc_config::Digest>,
    /// Whether the card is about a project's own files. Such cards don't take
    /// turns with the one for personal and workspace files.
    pub(super) of_a_project: bool,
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

pub(super) struct OpenCard {
    pub(super) digest: subc_config::Digest,
    pub(super) token: u64,
    base: u64,
    pub(super) covered: Vec<PathBuf>,
    modules: BTreeMap<PathBuf, String>,
    /// What the files were when the card was made.
    files: SettingsFiles,
    /// Whether the surface keeps the card until somebody answers.
    keeps: bool,
    task: tokio::task::JoinHandle<CardReply>,
    feedback: tokio::sync::mpsc::UnboundedReceiver<CardFeedback>,
    filed: bool,
    pub(super) answered: bool,
    refused: bool,
    sent: Option<super::phone::SentCard>,
    /// The card that still stands if the surface refuses this one.
    replaced: Option<StandingCard>,
}

impl OpenCard {
    /// How the card's request ended, once it has.
    pub(super) fn poll_end(&mut self, cx: &mut std::task::Context<'_>) -> Poll<CardReply> {
        std::pin::Pin::new(&mut self.task).poll(cx).map(|ended| {
            ended.unwrap_or_else(|error| Err(GateError::new("config_unavailable", error)))
        })
    }

    pub(super) fn agrees(&self, base: u64, files: &SettingsFiles) -> bool {
        self.base == base && files.agrees_on(&self.files, &self.covered)
    }

    pub(super) fn sent_at(&self) -> Option<Instant> {
        self.sent.as_ref().map(|sent| sent.sent_at())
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
pub(super) struct StandingCard {
    digest: subc_config::Digest,
    base: u64,
    covered: Vec<PathBuf>,
    files: SettingsFiles,
    sent: super::phone::SentCard,
}

/// The plan of changes that no device can get a card for. It stays, so that Alfonso
/// on this computer can show them and take the answer.
pub(super) struct PlanHere {
    digest: subc_config::Digest,
    token: u64,
    base: u64,
    covered: Vec<PathBuf>,
    files: SettingsFiles,
}

/// The files of one module in a plan and how many changes they hold.
pub(super) struct Share {
    pub(super) turn: u64,
    pub(super) module: String,
    pub(super) paths: Vec<PathBuf>,
    pub(super) changes: usize,
}

/// Which files go on the next card if not all fit: as many modules as fit
/// beside `taken` changes, in order of their turn. Files that never fit on a
/// card come second, those that have to wait third.
pub(super) fn share_out(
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

/// Notices when a card that couldn't be shown before may be shown now.
#[derive(Default)]
pub(super) struct SurfaceWatch {
    /// The surface's connection for which waiting changes were taken up.
    connection: Option<ConnectionId>,
    /// How many cards had left the surface at the last look.
    places_freed: u64,
}

impl SurfaceWatch {
    /// Whether the surface can show a card now, and what that changes for the
    /// files that wait for it.
    pub(super) async fn look(
        &mut self,
        handler: &ControlHandler,
        runtime: &RuntimeOwner,
        now: Instant,
    ) -> (bool, Option<Event>) {
        let surface = handler.config_phone_surface_snapshot().await.is_some();
        // The registry names the connection. The surface is also away for a
        // moment while a withdrawn card leaves it, which is no new connection.
        let connection = handler
            .registry
            .get_module(SURFACE_MODULE)
            .ok()
            .flatten()
            .map(|registration| registration.connection_id);
        let anew = connection.is_some() && surface && self.connection != connection;
        if connection.is_none() || anew {
            self.connection = connection;
        }
        let places_freed = runtime.settings_places_freed();
        let freed = std::mem::replace(&mut self.places_freed, places_freed) != places_freed;
        let event = if anew {
            Some(Event::SurfaceConnected(now))
        } else {
            freed.then_some(Event::PlaceFreed(now))
        };
        (surface, event)
    }
}

/// One group of settings files and its card.
pub(super) struct OneCard {
    pub(super) handler: Arc<ControlHandler>,
    pub(super) runtime: Arc<RuntimeOwner>,
    /// The project whose own files these are.
    pub(super) project: Option<String>,
    pub(super) history: SettingsHistory,
    pub(super) open: Option<OpenCard>,
    pub(super) standing: Option<StandingCard>,
    pub(super) here: Option<PlanHere>,
    /// When cards were taken back lately because their files changed.
    taken_back: Vec<Instant>,
    /// Once triggered, the longer quiet time lasts until writing really stops.
    waiting_after_many_withdrawals: bool,
}

/// How the open card's request ended. Never returns without an open card.
pub(super) async fn card_end(open: &mut Option<OpenCard>) -> CardReply {
    match open {
        Some(card) => std::future::poll_fn(|cx| card.poll_end(cx)).await,
        None => std::future::pending().await,
    }
}

impl OneCard {
    pub(super) fn new(
        handler: Arc<ControlHandler>,
        runtime: Arc<RuntimeOwner>,
        project: Option<String>,
    ) -> Self {
        Self {
            handler,
            runtime,
            project,
            history: SettingsHistory::default(),
            open: None,
            standing: None,
            here: None,
            taken_back: Vec::new(),
            waiting_after_many_withdrawals: false,
        }
    }

    /// The store revision that approvals are based on now, or one that no card
    /// can have if settings approval is off.
    pub(super) fn current_base(&self, base: u64) -> u64 {
        self.runtime
            .stamped_settings_base()
            .unwrap_or(base.wrapping_add(1))
    }

    /// End the quiet times that are over.
    pub(super) fn elapse(&mut self, now: Instant) {
        self.taken_back
            .retain(|at| now.saturating_duration_since(*at) < TAKEN_BACK_WITHIN);
        if self.waiting_after_many_withdrawals || self.taken_back.len() >= CARDS_TAKEN_BACK {
            self.waiting_after_many_withdrawals = self
                .history
                .elapse_after_many_writes(now, QUIET_PERIOD_AFTER_MANY);
            return;
        }
        let quiet = if self.open.is_some() {
            QUIET_PERIOD_WITH_A_CARD
        } else {
            SETTINGS_QUIET_PERIOD
        };
        self.history.elapse(now, quiet);
    }

    pub(super) fn take_feedback(&mut self) {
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

    /// Take a card down that the surface keeps without a request, once its plan
    /// is over.
    pub(super) fn take_down_standing(&mut self, now: Option<(u64, &SettingsFiles)>) {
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

    /// Keep the plan for this computer in place of the one before.
    async fn keep_here(&mut self, plan: PlanHere) {
        let times = self.history.times(&plan.covered);
        let (digest, token) = (plan.digest.clone(), plan.token);
        let _ = config_work(self.runtime.clone(), ConfigWake::Delivery, move |owner| {
            // The request for the card is over, its plan isn't.
            owner.withdraw_settings_card(&digest, token, true)?;
            owner.set_settings_change_times(&digest, times)
        })
        .await;
        if let Some(earlier) = self.here.replace(plan) {
            self.discard_plan(earlier.digest, earlier.token).await;
        }
    }

    /// Let the plan for this computer go once it is over. If it went away by itself
    /// while its files still wait, they get another one.
    pub(super) async fn look_here(&mut self, now: Option<(u64, &SettingsFiles)>) {
        let Some(here) = &self.here else {
            return;
        };
        let agrees = now.is_some_and(|(base, files)| {
            here.base == base && files.agrees_on(&here.files, &here.covered)
        });
        let stands = agrees && {
            let (digest, token) = (here.digest.clone(), here.token);
            config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
                owner.keep_settings_plan(&digest, token)
            })
            .await
            .unwrap_or(true)
        };
        if !stands {
            let here = self.here.take().expect("looked at it just now");
            self.discard_plan(here.digest, here.token).await;
            if agrees {
                self.history.each(here.covered, Event::LookAgain);
            }
        }
    }

    pub(super) fn take_down_declined(&mut self, declined: &BTreeSet<PathBuf>) {
        if let Some(card) = self
            .standing
            .take_if(|card| card.covered.iter().any(|path| declined.contains(path)))
        {
            card.sent.withdraw(&self.runtime);
            self.runtime.free_settings_place();
        }
    }

    /// The plan on the open card is over: a file on it changed again, or the
    /// approved settings did.
    pub(super) async fn withdraw(&mut self) {
        self.take_feedback();
        let Some(mut card) = self.open.take() else {
            return;
        };
        let declined = self
            .runtime
            .settings_decline_accepted(&card.digest, card.token)
            .unwrap_or(false);
        self.discard_plan(card.digest.clone(), card.token).await;
        if card.sent.is_some() {
            self.runtime.free_settings_place();
            self.taken_back.push(Instant::now());
        }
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

    pub(super) async fn discard_plan(&self, digest: subc_config::Digest, token: u64) {
        let _ = config_work(self.runtime.clone(), ConfigWake::Delivery, move |owner| {
            owner.withdraw_settings_card(&digest, token, false)
        })
        .await;
    }

    /// Take in how the open card's request ended. Returns the store revision
    /// that the card was made for.
    pub(super) async fn card_ended(&mut self, result: CardReply) -> Option<u64> {
        self.take_feedback();
        let mut card = self.open.take()?;
        // A surface that refuses a card may have no place for any, so only an
        // answer tells that there is one now.
        if card.answered {
            self.runtime.free_settings_place();
        }
        let kept = self
            .runtime
            .settings_decline_accepted(&card.digest, card.token)
            .unwrap_or(true);
        if kept {
            self.end_covered(&card, Decision::Kept);
        }
        let asked_here = matches!(&result, Err(error) if error.code == ASKED_HERE);
        let now = Instant::now();
        let order = card.token;
        let ask_again = |after| Decision::WaitForDevice {
            order,
            retry_at: now + after,
        };
        match result {
            Err(error) if kept && error.code != "settings_card_declined" => {
                tracing::debug!(code = %error.code, "declined settings were not restored");
            }
            Ok(_) => self.end_covered(&card, Decision::Settled),
            Err(error) => {
                if card.answered && error.code != "settings_card_declined" {
                    // The person sees the same card again. Only this line says why.
                    tracing::warn!(
                        code = %error.code,
                        detail = %error.detail,
                        "an answered settings card changed nothing and goes on waiting"
                    );
                }
                // Only a person's "no" is an answer. Everything else leaves the
                // files as they are, and the change goes on waiting.
                self.standing = if card.refused {
                    card.replaced.take()
                } else if [APPROVAL_SURFACE_UNAVAILABLE, ASKED_HERE].contains(&error.code.as_str())
                {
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
                        self.end_covered(&card, ask_again(SURFACE_RETRY))
                    }
                    code if crate::operator_confirm::proof::is_refusal(code) => {
                        self.end_covered(&card, ask_again(SURFACE_RETRY))
                    }
                    ASKED_HERE => self.end_covered(&card, ask_again(ASKED_HERE_RETRY)),
                    APPROVAL_PLAN_TOO_LARGE => self.split(&card),
                    code => {
                        // The request noticed first that its plan is gone.
                        if card.sent.is_some() {
                            self.taken_back.push(now);
                        }
                        tracing::debug!(code, "settings file approval ended without applying");
                        self.end_covered(&card, Decision::Retry(now))
                    }
                }
            }
        }
        // Nobody but the person at this computer can answer now.
        if !asked_here && self.history.waits_here(&card.covered) {
            self.keep_here(PlanHere {
                digest: card.digest.clone(),
                token: card.token,
                base: card.base,
                covered: card.covered.clone(),
                files: std::mem::take(&mut card.files),
            })
            .await;
        } else {
            self.discard_plan(card.digest.clone(), card.token).await;
        }
        Some(card.base)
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
            self.end_covered(card, Decision::WaitForDesktop(no_card::ON_THIS_COMPUTER));
            return;
        }
        self.end_covered(card, Decision::Held);
        self.history.each(first, Event::OthersDecided);
    }

    pub(super) fn share_out_card(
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
            (never, Review::WaitForDesktop(no_card::TOO_LARGE)),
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
        let exchange = !self
            .runtime
            .other_settings_card_out(&card.digest)
            .unwrap_or(true);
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
        if card.sent.is_some() {
            self.taken_back.push(Instant::now());
        }
        self.end_covered(&card, Decision::Withdrawn);
        self.history
            .each(card.covered.iter().cloned(), Event::ReviewStarted { base });
        self.standing = card.leave_standing();
        if !exchange {
            // Both cards count on the surface until they are exchanged, and with
            // the card of another group it has no place left for that.
            if let Some(card) = self.standing.take() {
                card.sent.withdraw(&self.runtime);
                tokio::time::sleep(PLACE_FREED).await;
            }
        }
        true
    }

    /// End a project's turn without treating its unchanged files as a withdrawal
    /// caused by an edit. A response the request already received still counts.
    async fn give_turn(&mut self, exchange: bool) -> bool {
        self.take_feedback();
        let Some(card) = &mut self.open else {
            return true;
        };
        if card.answered {
            return false;
        }
        let keep = exchange
            && card.keeps
            && !self
                .runtime
                .other_settings_card_out(&card.digest)
                .unwrap_or(true);
        if !card.sent.as_mut().is_some_and(|sent| sent.give_place(keep)) {
            return false;
        }
        let result = card_end(&mut self.open).await;
        if !matches!(&result, Err(error) if error.code == YIELDED) {
            self.card_ended(result).await;
            return false;
        }
        let mut card = self.open.take().expect("the request gave up its place");
        self.discard_plan(card.digest.clone(), card.token).await;
        self.end_covered(&card, Decision::Withdrawn);
        self.standing = if keep {
            card.leave_standing()
        } else {
            self.runtime.free_settings_place();
            None
        };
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
        if let Some(here) = self
            .here
            .take_if(|here| here.covered.iter().all(|path| covered.contains(path)))
        {
            // The card has a plan of its own, also when both have the same digest.
            self.discard_plan(here.digest, here.token).await;
        }
        let times = self.history.times(&covered);
        let timed = digest.clone();
        // The status has one reason, for the files of the person and workspaces.
        let reason = self
            .project
            .is_none()
            .then(|| self.history.desktop_reason());
        let _ = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
            owner.set_settings_change_times(&timed, times)?;
            if let Some(reason) = reason {
                owner.set_pending_settings_card_reason(base, reason)?;
            }
            Ok(())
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
            of_a_project: self.project.is_some(),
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

    /// Ask for the reviewed plan of `view`: for the files in `new`, together with
    /// those on the open card. `modules` has the module of every file, and `now`
    /// looks at the files once more: the review can have taken a while.
    /// Returns whether another project's card gave its place to this one.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn ask(
        &mut self,
        view: subc_control::config::ConfigPlanView,
        files: SettingsFiles,
        new: BTreeSet<PathBuf>,
        modules: BTreeMap<PathBuf, String>,
        surface_seen: bool,
        now: impl Future<Output = Option<(u64, SettingsFiles)>>,
        rotation: Option<(&mut OneCard, bool)>,
    ) -> bool {
        let base = view.base_revision;
        let result = |current_base, result| Event::ReviewResult {
            base,
            current_base,
            result,
        };
        let current = self.current_base(base);
        if view.nothing_to_approve {
            self.history.each(new, result(current, Review::Kept));
            return false;
        }
        let open = self.open.as_ref().map(|card| card.digest.clone());
        let digest = view.digest.clone();
        let token = self.runtime.next_settings_request_order();
        // Of a surface that has only just come, the changes that waited for it are
        // missing here. The next look takes them together.
        let surface = self
            .handler
            .config_phone_surface()
            .await
            .filter(|_| surface_seen);
        let (claimed, project) = (digest.clone(), self.project.clone());
        let for_a_card = surface.is_some();
        let claimed = config_work(self.runtime.clone(), ConfigWake::None, move |owner| {
            owner.claim_automatic_settings_plan(&claimed, token, project, for_a_card)
        })
        .await;
        let Ok(covered) = claimed else {
            self.history
                .each(new, result(current, Review::Retry(Instant::now())));
            return false;
        };
        for path in &new {
            self.history.apply(
                path.clone(),
                Event::Capture {
                    covered: covered.contains(path),
                },
            );
        }
        let unchanged = now
            .await
            .is_some_and(|(revision, now)| revision == base && now.agrees_on(&files, &covered));
        let still_open = self.open.as_ref().map(|card| &card.digest) == open.as_ref();
        if !unchanged || !still_open {
            self.history.each(new, result(current, Review::Ready));
        } else if view.plan.changeset.fields.is_empty()
            && view.plan.changeset.launch_manifests.is_empty()
            // The file still needs approval even when its only changed line
            // is unused. The plan names the line without showing its value.
            && (self.project.is_some() || view.skipped.iter().all(|row| {
                row.project_id.is_some() || !matches!(row.code.as_str(),
                    subc_control::config::left_out_codes::UNKNOWN
                    | subc_control::config::left_out_codes::WAITING
                    | subc_control::config::setting_note_codes::MORE)
            }))
            && view
                .plan
                .changeset
                .policy_changes
                .iter()
                .all(|row| row["path"] == "reviewed_program")
        {
            self.history.each(new, result(current, Review::Kept));
        } else if let Some(surface) = surface {
            if view.plan.changeset.fields.len() > PHONE_CARD_MAX_CHANGES {
                self.share_out_card(base, &modules, new, &view.plan.changeset.fields);
                self.discard_plan(digest, token).await;
                return false;
            }
            if self.make_room(base).await {
                let mut rotated = false;
                let ready = if let Some((outgoing, exchange)) = rotation {
                    if outgoing.open.is_none() {
                        true
                    } else if outgoing
                        .give_turn(exchange && self.standing.is_none())
                        .await
                    {
                        self.standing = outgoing.standing.take().or(self.standing.take());
                        rotated = true;
                        true
                    } else {
                        false
                    }
                } else {
                    true
                };
                if ready {
                    self.open_card(base, files, covered, modules, digest, token, surface)
                        .await;
                    return rotated;
                }
            }
            self.history
                .each(new, result(self.current_base(base), Review::Ready));
        } else {
            let waits = Review::WaitForDevice {
                order: token,
                retry_at: Instant::now(),
            };
            self.history.each(new, result(current, waits));
            self.keep_here(PlanHere {
                digest,
                token,
                base,
                covered,
                files,
            })
            .await;
            return false;
        }
        self.discard_plan(digest, token).await;
        false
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
