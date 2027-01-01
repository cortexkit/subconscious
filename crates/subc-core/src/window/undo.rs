use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use super::{
    journal::{self, durable, id, Action, Liveness, Owner, Record, Role, Snapshot, State},
    permissions,
    sweep::{closed_by_sweep, EXPIRED},
    update::{ChangeAction, ChangeState, UpdateMetadata},
    RevertResult, Windows,
};
use crate::{
    apart::{self, Progress, Request, Seen},
    setup::{
        self, callosum,
        install_journal::Journal,
        path_for_people,
        runtime::RuntimePlatform,
        waiting_app::{self, Removal, UndoApp},
    },
};

pub(super) mod kept;
mod last_app;

const PREFIX: &str = "upgrade-undo-";
/// A queue is in the copy as it was. The module may already have sent what
/// waited there, and it can't always tell.
const WAITING_AGAIN: &str =
    "A message or job that was waiting then can be sent or run a second time.";
pub(super) const CHANGED: &str =
    "The newest update changed while waiting for confirmation; run `ck upgrade --undo` again.";

const MUST_VERIFY_NOW: &str = "Nothing was undone: since you answered, undoing an update needs \"Verify it's you\". Run `ck upgrade --undo` again.";

/// The parts whose data goes back are listed before this sentence.
const CHANGES_UNDONE: &str = "Changes you made in these parts since the update are undone, too.";
/// Pairings are in the database of Connected Devices, so an older copy pairs a
/// device again that the person has unpaired since.
const PAIR_AGAIN: &str = "If you unpaired a device, do it again.";

/// What an undo came to, ready to print.
#[derive(Debug, Deserialize, Serialize)]
pub struct UndoAnswer {
    pub json: String,
    pub text: String,
    pub exit: i32,
    /// Whether the plugin that CortexKit gives to a person's own apps went back
    /// with this undo. Only the `ck` that asked reads it, and nobody prints it.
    #[serde(default)]
    pub app_plugin_went_back: bool,
}

impl From<&UndoReport> for UndoAnswer {
    fn from(report: &UndoReport) -> Self {
        Self {
            json: serde_json::to_string(report).expect("an undo report is plain data"),
            text: report.human(),
            exit: report.exit(),
            app_plugin_went_back: report.app_plugin_went_back,
        }
    }
}

/// What the person has agreed to: the undo of one update.
///
/// It lies in a file of the install home for a moment, and the process that does
/// the work believes it. That gives nobody a new power: whoever can write there
/// can also replace CortexKit's programs, which is all that an undo does.
#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Confirmed {
    update: String,
    /// The question. It names all that the undo does and everything that gets lost.
    pub(super) question: String,
    /// Whether the person proved that it's them, or only said yes.
    pub(super) verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) own_apps: Option<setup::own_apps::BackSummary>,
}

impl Confirmed {
    /// A yes to another question is none to this one, and a plain yes isn't enough
    /// if the setting that asks for more was switched on in the meantime.
    pub(super) fn covers(&self, question: &str, must_verify: bool) -> Result<(), String> {
        if self.question != question {
            Err(CHANGED.into())
        } else if must_verify && !self.verified {
            Err(MUST_VERIFY_NOW.into())
        } else {
            Ok(())
        }
    }
}

/// An undo that waits for the process that does the work.
#[derive(Debug)]
pub struct UndoRequest {
    request: Request,
    connection: Option<PathBuf>,
    own_apps: Option<setup::own_apps::BackSummary>,
}

/// How far that process is.
#[derive(Debug)]
pub enum UndoProgress {
    Working(Option<UndoStep>),
    Done(UndoAnswer),
}

/// A step the undo worker has actually reached.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum UndoStep {
    Stopping,
    Restoring { current: usize, total: usize },
    Starting,
    HandingBack,
    WaitingForHealth,
}

impl UndoRequest {
    pub fn own_apps(&self) -> Option<&setup::own_apps::BackSummary> {
        self.own_apps.as_ref()
    }

    /// Whether `token` can stand in a file name.
    pub fn is_token(token: &str) -> bool {
        apart::is_token(token)
    }

    /// Start `ck` with `args`, to which `for_token` adds the token, as a process
    /// of its own.
    pub fn start(
        &self,
        ck: &Path,
        for_token: impl FnOnce(&str) -> Vec<OsString>,
    ) -> Result<Seen, UndoAnswer> {
        self.request
            .start(ck, for_token)
            .map_err(|error| self.not_begun(&format!("the undo couldn't start: {error}")))
    }

    /// The answer when no process can do the work. Nothing has changed then.
    pub fn not_begun(&self, reason: &str) -> UndoAnswer {
        self.request.let_go();
        self.refused(format!("Nothing was undone: {reason}."))
    }

    /// Look once whether `worker` has finished the undo.
    pub fn look(&self, worker: Seen) -> UndoProgress {
        UndoProgress::Done(match self.request.look(worker) {
            Progress::Working => return UndoProgress::Working(self.request.step()),
            Progress::Done(answer) => answer,
            Progress::Ended { began: true } => self.refused(
                "The undo ended before it was finished. Run ck upgrade --undo again to finish it."
                    .into(),
            ),
            Progress::Ended { began: false } => self.not_begun("the undo ended before it began"),
        })
    }

    /// Nobody waits any longer. Returns whether the undo goes on; otherwise it
    /// hasn't begun, and doesn't begin any more.
    pub fn let_go(&self) -> bool {
        self.request.let_go()
    }

    fn refused(&self, message: String) -> UndoAnswer {
        UndoAnswer::from(&UndoReport::refused(self.connection.as_deref(), message))
    }
}

/// Which part of an undo this process does.
#[derive(Clone, Copy)]
enum Part<'a> {
    /// Only the question, for another process that does the rest.
    Ask,
    /// The rest.
    Work(&'a Confirmed, Option<&'a Request>),
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UndoAction {
    Undo,
    List,
    Forget,
}

#[derive(Serialize)]
pub struct UndoReport {
    schema: &'static str,
    action: UndoAction,
    updates: Vec<Update>,
    pub(super) restored: Vec<PathBuf>,
    error: Option<UndoError>,
    /// The version of the desktop app that waits until the app is closed.
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_app: Option<String>,
    /// The version whose waiting download this undo deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_app_removed: Option<String>,
    /// The version this update brought that was already installed before undo.
    #[serde(skip_serializing_if = "Option::is_none")]
    app_unchanged: Option<String>,
    #[serde(skip)]
    message: Option<String>,
    #[serde(skip)]
    last_app_notice: Option<String>,
    #[serde(skip)]
    app_notice_was_asked: bool,
    #[serde(skip)]
    abandoned: bool,
    #[serde(skip)]
    app_plugin_went_back: bool,
    #[serde(skip)]
    exit: i32,
}

#[derive(Serialize)]
struct UndoError {
    code: &'static str,
    message: String,
}

#[derive(Serialize)]
struct Update {
    id: String,
    title: String,
    finished: Option<u64>,
    state: String,
    modules: Vec<String>,
    stores: Vec<SavedStore>,
    /// What the person has to know about the data that goes back.
    #[serde(skip)]
    changes_undone: Option<String>,
}

#[derive(Serialize)]
struct SavedStore {
    path: PathBuf,
    snapshot_time: u64,
    #[serde(skip)]
    module: Option<String>,
    #[serde(skip)]
    change: StoreChange,
}

enum StoreChange {
    Restore,
    /// There was no store at backup time, so undo moves the new one aside.
    Remove,
    Unchanged,
}

impl SavedStore {
    fn goes_back(&self) -> bool {
        !matches!(self.change, StoreChange::Unchanged)
    }
}

pub(super) struct UndoCandidate {
    pub snapshot: Snapshot,
    pub metadata: Option<UpdateMetadata>,
    pub holders: permissions::Holders,
    pub last_app: Option<String>,
}

impl UndoCandidate {
    pub(super) fn modules_with_stores_to_put_back(&self) -> std::collections::BTreeSet<String> {
        self.stores()
            .into_iter()
            .filter(SavedStore::goes_back)
            .filter_map(|store| store.module)
            .collect()
    }

    pub fn state(&self, liveness: impl Fn(&Owner) -> Liveness) -> &'static str {
        match self.snapshot.state(&liveness) {
            State::Reverting => "reverting",
            State::RevertInterrupted => "revert-interrupted",
            State::Interrupted => "interrupted",
            _ if self.snapshot.unfinished().is_some() => "recording",
            _ if self
                .metadata
                .as_ref()
                .is_some_and(|m| m.finished_ms.is_none()) =>
            {
                if self
                    .metadata
                    .as_ref()
                    .and_then(|m| m.owner.as_ref())
                    .is_some_and(|o| liveness(o) != Liveness::Gone)
                {
                    "recording"
                } else {
                    "interrupted"
                }
            }
            _ => "open",
        }
    }

    pub fn require_idle(&self, liveness: impl Fn(&Owner) -> Liveness) -> Result<(), String> {
        if self.metadata.as_ref().is_some_and(|meta| meta.unbacked) {
            return Err(
                "An upgrade without a backup was interrupted; run `ck upgrade` to finish recovery."
                    .into(),
            );
        }
        match self.state(liveness) {
            "recording" => Err("Another upgrade is running; try again after it finishes.".into()),
            "reverting" => Err("Another undo is running; try again after it finishes.".into()),
            _ => Ok(()),
        }
    }

    fn title(&self) -> String {
        self.metadata.as_ref().map_or_else(
            || format!("Restart window from {}", local_time(self.snapshot.began_ms)),
            |item| item.title.clone(),
        )
    }

    /// `in_place` says that the running service hands over to the earlier one.
    pub fn prompt(&self, windows: bool, person_stopped: bool, in_place: bool) -> String {
        let intent = if windows {
            "This interrupts running work."
        } else {
            "This interrupts running work, except in parts that can go on with it."
        };
        let title = what_is_undone(&self.title());
        let mut text = if person_stopped {
            format!("Undo {title}? CortexKit will remain stopped.")
        } else if in_place {
            format!("Undo {title}? Your chats go on if the running service can hand over to the earlier version. If it can't, CortexKit restarts, and that interrupts running work.")
        } else {
            format!("Undo {title} and restart CortexKit? {intent}")
        };
        if let Some(version) = &self.last_app {
            text =
                format!("Alfonso {version} stays. This takes back the update before it:\n{text}");
        }
        let mut stores = self.stores();
        stores.retain(SavedStore::goes_back);
        if !stores.is_empty() {
            text.push_str(
                "\nWhat was saved after these copies were made won't be in CortexKit any more:",
            );
            append_stores(&mut text, &stores);
            text.push_str(
                "\nThe files that are replaced stay in a folder, which is named at the end.",
            );
            text.push('\n');
            text.push_str(WAITING_AGAIN);
            if stores
                .iter()
                .any(|store| store.module.as_deref() == Some("claustrum"))
            {
                // A renewed sign-in replaces its predecessor at the provider, so
                // the one in the older copy may no longer work.
                text.push_str("\nSign-ins renewed since then may need to be done again.");
            }
            if let Some(changes) = self.changes_undone(&stores) {
                text.push('\n');
                text.push_str(&changes);
            }
            if stores.iter().any(|store| {
                store.module.as_deref() == Some("claustrum")
                    && matches!(store.change, StoreChange::Restore)
            }) {
                text.push_str("\nIf you made a new recovery key since the update, the old one counts again. Make a new one afterwards.");
            }
        }
        text
    }

    fn changes_undone(&self, stores: &[SavedStore]) -> Option<String> {
        let back = || stores.iter().filter(|store| store.goes_back());
        back().next()?;
        let modules = back().filter_map(|store| store.module.as_deref());
        let mut changes = CHANGES_UNDONE.to_owned();
        if modules.clone().any(|module| module == callosum::MODULE) {
            changes.push(' ');
            changes.push_str(PAIR_AGAIN);
        }
        let mut lines = vec![changes.as_str()];
        lines.extend(permissions::sentences(modules, &self.holders));
        Some(lines.join("\n"))
    }

    fn stores(&self) -> Vec<SavedStore> {
        self.snapshot
            .steps
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                if !matches!(entry.step.action, Action::Store { .. }) {
                    return None;
                }
                let captured = self.metadata.as_ref().and_then(|m| {
                    m.changes.iter().find_map(|change| match change.action {
                        ChangeAction::Snapshot {
                            index, captured_ms, ..
                        } if index == i + 1 => Some((change.state, captured_ms)),
                        _ => None,
                    })
                });
                match captured {
                    Some((ChangeState::Done, snapshot_time)) => Some(SavedStore {
                        path: entry.step.target.clone(),
                        snapshot_time,
                        module: entry.step.module.clone(),
                        change: StoreChange::Restore,
                    }),
                    Some(_) => None,
                    None => Some(SavedStore {
                        path: entry.step.target.clone(),
                        snapshot_time: self.snapshot.began_ms,
                        module: entry.step.module.clone(),
                        change: StoreChange::Restore,
                    }),
                }
            })
            .chain(
                self.metadata
                    .iter()
                    .flat_map(|m| &m.changes)
                    .filter_map(|change| match &change.action {
                        ChangeAction::AbsentStore {
                            data_folder,
                            relative,
                            module,
                            captured_ms,
                            ..
                        } if change.state == ChangeState::Done => Some(SavedStore {
                            change: if data_folder.join(relative).exists() {
                                StoreChange::Remove
                            } else {
                                StoreChange::Unchanged
                            },
                            path: data_folder.join(relative),
                            snapshot_time: *captured_ms,
                            module: Some(module.clone()),
                        }),
                        _ => None,
                    }),
            )
            .collect()
    }

    fn summary(&self) -> Update {
        let stores = self.stores();
        Update {
            id: self.snapshot.id.clone(),
            title: self.title(),
            finished: self.metadata.as_ref().and_then(|item| item.finished_ms),
            state: self.state(Owner::liveness).into(),
            modules: self.metadata.as_ref().map_or_else(
                || {
                    self.snapshot
                        .steps
                        .iter()
                        .filter_map(|entry| entry.step.module.clone())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect()
                },
                |item| item.modules.clone(),
            ),
            changes_undone: self.changes_undone(&stores),
            stores,
        }
    }

    pub fn require_same(&self, current: Option<&Self>) -> Result<(), String> {
        let plan_metadata = |candidate: &Self| {
            let mut metadata = candidate.metadata.clone();
            if let Some(item) = &mut metadata {
                // The service's clean-up looks at a still-open update every ten
                // minutes, also while the question of an undo is open. What it saw
                // doesn't change what the undo will restore.
                item.health.clear();
                item.newly_not_ready.clear();
                item.seen_running_ms = 0;
                item.last_look = None;
            }
            serde_json::to_value(metadata).ok()
        };
        if current.is_some_and(|current| {
            self.snapshot.id == current.snapshot.id
                && self.snapshot.record_count == current.snapshot.record_count
                && plan_metadata(self) == plan_metadata(current)
        }) {
            Ok(())
        } else {
            Err(CHANGED.into())
        }
    }
}

impl Windows {
    pub(super) fn undo_candidates(&self) -> Result<Vec<UndoCandidate>, String> {
        self.open_upgrade_updates().map(|items| {
            let holders = permissions::holders(&self.root);
            items
                .into_iter()
                .map(|(snapshot, metadata)| UndoCandidate {
                    last_app: metadata
                        .as_ref()
                        .map_or(Some(snapshot.began_ms), |m| m.finished_ms)
                        .and_then(|finished| last_app::after(&self.root, Some(finished))),
                    snapshot,
                    metadata,
                    holders: holders.clone(),
                })
                .collect()
        })
    }

    /// Why the newest update can't be undone any more, if CortexKit itself has
    /// deleted what an undo would put back.
    fn copies_deleted(&self) -> Option<String> {
        let newest = self.ensure_readable().ok()?.into_iter().flatten().next()?;
        if !matches!(
            newest.state(Owner::liveness),
            State::Kept | State::Abandoned
        ) {
            return None;
        }
        let directory = journal::dir(&self.root, &newest.id).ok()?;
        let metadata = UpdateMetadata::read(&directory).ok().flatten()?;
        let since = if metadata.close_reason.as_deref() == Some(EXPIRED) {
            "it is more than a week old"
        } else {
            "the new version has run well for a day"
        };
        closed_by_sweep(&metadata).then(|| {
            format!("The last update can no longer be undone: {since}, so CortexKit has deleted the old programs.")
        })
    }

    pub(crate) fn undo_offered_update(&self, id: &str) -> RevertResult {
        let candidate = self.undo_candidates().and_then(|candidates| {
            candidates
                .into_iter()
                .next()
                .filter(|candidate| candidate.snapshot.id == id)
                .ok_or_else(|| "The newest update changed; run `ck doctor` again.".to_owned())
        });
        match candidate {
            Ok(candidate) => {
                let mut restored = Vec::new();
                let mut result = self.undo_revert(&candidate, None, None, |_| {}, &mut restored);
                result.set_undo_title(candidate.title());
                for path in restored {
                    if !result.report.restored.contains(&path) {
                        result.report.restored.push(path);
                    }
                }
                result
            }
            Err(message) => RevertResult::undo_refusal(message),
        }
    }
}

impl UndoReport {
    fn new(action: UndoAction) -> Self {
        Self {
            schema: "ck.upgrade.undo/v1",
            action,
            updates: Vec::new(),
            restored: Vec::new(),
            error: None,
            waiting_app: None,
            waiting_app_removed: None,
            app_unchanged: None,
            message: None,
            last_app_notice: None,
            app_notice_was_asked: false,
            abandoned: false,
            app_plugin_went_back: false,
            exit: 0,
        }
    }

    /// List the open updates or forget them. An undo goes through
    /// [`ask`](Self::ask) and [`work_for`](Self::work_for).
    pub fn run(connection: Option<&Path>, action: UndoAction) -> Self {
        debug_assert!(!matches!(action, UndoAction::Undo));
        let mut report = Self::new(action);
        if let Err(error) = report.execute(connection, None, Part::Ask) {
            report.refuse("refused", error);
        }
        report
    }

    /// Both halves of an undo in one process.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn undo_here(connection: Option<&Path>) -> Self {
        let mut asked = Self::new(UndoAction::Undo);
        let confirmed = match asked.execute(connection, None, Part::Ask) {
            Ok(Some(confirmed)) => confirmed,
            Ok(None) => return asked,
            Err(error) => {
                asked.refuse("refused", error);
                return asked;
            }
        };
        let mut report = Self::new(UndoAction::Undo);
        if let Err(error) = report.execute(connection, None, Part::Work(&confirmed, None)) {
            report.refuse("refused", error);
        }
        report
    }

    /// Ask the person about the undo of the newest update, and leave a request
    /// for the process that does it. The error is the answer to print instead.
    /// Nothing has stopped or changed then, unless the newest update was a
    /// version of the app that waits: that only takes a moment, so it is undone
    /// here.
    pub fn ask(
        connection: Option<&Path>,
        in_place: Option<Box<dyn setup::in_place::InPlaceService>>,
    ) -> Result<UndoRequest, UndoAnswer> {
        let mut report = Self::new(UndoAction::Undo);
        if let Some(held) = crate::machine::look_blocking(connection) {
            report.refuse("refused", held.line().into());
            return Err(UndoAnswer::from(&report));
        }
        let requested = report
            .execute(connection, in_place, Part::Ask)
            .and_then(|confirmed| {
                confirmed
                    .map(|confirmed| {
                        Request::create(&setup::data_directory()?, PREFIX, &confirmed)
                            .map(|request| (request, confirmed.own_apps))
                            .map_err(|error| format!("Nothing was undone: {error}."))
                    })
                    .transpose()
            });
        match requested {
            Ok(Some((request, own_apps))) => Ok(UndoRequest {
                request,
                connection: connection.map(Path::to_owned),
                own_apps,
            }),
            Ok(None) => Err(UndoAnswer::from(&report)),
            Err(error) => {
                report.refuse("refused", error);
                Err(UndoAnswer::from(&report))
            }
        }
    }

    /// The process that does the work: undo the update that the request with
    /// `token` names, if it still waits, and leave the answer. Returns whether
    /// somebody waits for that.
    pub fn work_for(
        token: &str,
        connection: Option<&Path>,
        in_place: impl FnOnce() -> Option<Box<dyn setup::in_place::InPlaceService>>,
    ) -> Result<bool, String> {
        let request = Request::of(&setup::data_directory()?, PREFIX, token);
        let apart = apart::leave_service_group(RuntimePlatform::current().identifier(), "undo");
        let Some(confirmed) = request.take::<Confirmed>() else {
            return Ok(true);
        };
        let report = match apart {
            Ok(()) => {
                let mut report = Self::new(UndoAction::Undo);
                if let Err(error) = report.execute(
                    connection,
                    in_place(),
                    Part::Work(&confirmed, Some(&request)),
                ) {
                    report.refuse("refused", error);
                }
                report
            }
            Err(reason) => Self::refused(
                connection,
                format!("Nothing was undone: {reason}. Run ck upgrade --undo in a terminal."),
            ),
        };
        Ok(request.answer(&UndoAnswer::from(&report)))
    }

    /// The report of an undo that another process didn't do.
    fn refused(connection: Option<&Path>, message: String) -> Self {
        let mut report = Self::new(UndoAction::Undo);
        let newest = Windows::discover(connection)
            .ok()
            .and_then(|windows| windows.undo_candidates().ok())
            .and_then(|candidates| candidates.first().map(UndoCandidate::summary));
        report.updates.extend(newest);
        report.refuse("refused", message);
        report
    }

    fn execute(
        &mut self,
        connection: Option<&Path>,
        in_place: Option<Box<dyn setup::in_place::InPlaceService>>,
        part: Part<'_>,
    ) -> Result<Option<Confirmed>, String> {
        let root = setup::data_directory()?;
        let candidates;
        let windows = match root.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                candidates = Vec::new();
                None
            }
            _ => {
                let windows = Windows::at(&root, connection).map_err(|error| error.message)?;
                if matches!((&self.action, &part), (UndoAction::Undo, Part::Ask)) {
                    windows.wait_for_store_refresh()?;
                }
                candidates = windows.undo_candidates()?;
                Some(windows)
            }
        };
        if matches!(self.action, UndoAction::List) {
            self.updates = candidates.iter().map(UndoCandidate::summary).collect();
            self.waiting_app = waiting_app::waiting_version(&root);
            return Ok(None);
        }
        if matches!(self.action, UndoAction::Undo) {
            if let Some(version) = kept_by_itself(&root, candidates.first()) {
                if matches!(part, Part::Work(..)) {
                    return Err(CHANGED.into());
                }
                return self
                    .keep_app_as_it_is(&root, &version, !candidates.is_empty())
                    .map(|()| None);
            }
        }
        let (Some(windows), Some(newest)) = (&windows, candidates.first()) else {
            let deleted = windows
                .as_ref()
                .filter(|_| matches!(self.action, UndoAction::Undo))
                .and_then(Windows::copies_deleted);
            self.refuse(
                "none_open",
                deleted.unwrap_or_else(|| "No open update.".into()),
            );
            if matches!((&self.action, &part), (UndoAction::Undo, Part::Ask)) {
                self.last_app_notice = last_app::after(&root, None).map(|version| {
                    format!("Your last update changed only Alfonso ({version}). An undo doesn't change Alfonso.")
                });
            }
            return Ok(None);
        };
        self.updates.push(newest.summary());
        newest.require_idle(Owner::liveness)?;
        match self.action {
            UndoAction::Undo => {
                require_installer_idle(windows.root())?;
                let update = &newest.snapshot.id;
                let Part::Work(confirmed, request) = part else {
                    let (question, verified, own_apps) =
                        windows.ask_undo(newest, in_place, &mut self.restored)?;
                    return Ok(Some(Confirmed {
                        update: update.clone(),
                        question,
                        verified,
                        own_apps,
                    }));
                };
                if confirmed.update != *update {
                    return Err(CHANGED.into());
                }
                let result = windows.undo_revert(
                    newest,
                    in_place,
                    Some(confirmed),
                    |step| {
                        if let Some(request) = request {
                            request.report_step(&step);
                        }
                    },
                    &mut self.restored,
                );
                if result.exit() != 0 {
                    // The clean-up can come first until the undo has its lock.
                    let message = windows.copies_deleted().or(result.report.message);
                    self.refuse(
                        "refused",
                        message.unwrap_or_else(|| "Could not undo the update.".into()),
                    );
                } else {
                    self.message = result.report.message;
                    self.app_notice_was_asked = newest.last_app.is_some();
                    let part = setup::Component::Thalamus.module_id();
                    self.app_plugin_went_back = newest.snapshot.steps.iter().any(|entry| {
                        entry.step.role == Some(Role::Binary)
                            && entry.step.module.as_deref() == part
                            && self.restored.contains(&entry.step.target)
                    });
                    match result.app {
                        Some(UndoApp::Removed(version)) => self.waiting_app_removed = Some(version),
                        Some(UndoApp::Unchanged(version)) => self.app_unchanged = Some(version),
                        None => {}
                    }
                }
            }
            UndoAction::Forget => self.forget(windows, newest, confirm_forget)?,
            UndoAction::List => unreachable!(),
        }
        Ok(None)
    }

    /// Undo an update that only downloaded a new version of the app. Nothing is
    /// restored or restarted, so nobody has to confirm it.
    fn keep_app_as_it_is(&mut self, root: &Path, version: &str, older: bool) -> Result<(), String> {
        match waiting_app::remove_alone(root, version, setup::install_lock::WAIT)? {
            Removal::Removed => {
                let mut message = format!(
                    "Alfonso {version} won't be installed. Nothing else changed. The next update offers it again."
                );
                if older {
                    message
                        .push_str("\nTo undo the update before it, run ck upgrade --undo again.");
                }
                self.message = Some(message);
                self.waiting_app_removed = Some(version.to_owned());
            }
            Removal::AlreadyInstalled => {
                self.app_unchanged = Some(version.to_owned());
            }
            Removal::Changed => {
                return Err("The newest update changed; run `ck upgrade --undo` again.".into());
            }
        }
        Ok(())
    }

    fn forget(
        &mut self,
        windows: &Windows,
        newest: &UndoCandidate,
        confirm: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        windows
            .recheck_protection()
            .map_err(|error| error.message)?;
        let abandoned = newest.state(Owner::liveness) != "open";
        let copies = if abandoned {
            "Its saved copies stay on disk."
        } else {
            "Its saved copies will be deleted."
        };
        confirm(&format!("Forget {} without restoring anything? {copies} Older open updates will close too. [y/N]", newest.title().escape_debug()))?;
        let _lock = windows.update_lock()?;
        let candidates = windows.undo_candidates()?;
        newest.require_same(candidates.first())?;
        for candidate in &candidates {
            candidate.require_idle(Owner::liveness)?;
        }
        let current = candidates.first().expect("confirmed newest update");
        if abandoned != (current.state(Owner::liveness) != "open") {
            return Err("The newest update changed while waiting for confirmation.".into());
        }
        windows
            .recheck_protection()
            .map_err(|error| error.message)?;
        self.updates.extend(
            candidates
                .iter()
                .skip(1)
                .filter(|update| update.state(Owner::liveness) == "open")
                .map(UndoCandidate::summary),
        );
        let now = id::now_ms();
        for (i, candidate) in candidates.into_iter().enumerate().rev() {
            let abandon = i == 0 && abandoned;
            if !abandon && candidate.state(Owner::liveness) != "open" {
                continue;
            }
            let mut locked = windows
                .lock(&candidate.snapshot.id, candidate.snapshot.record_count)
                .map_err(|error| error.message)?;
            let title = candidate.title();
            let mut metadata = candidate
                .metadata
                .unwrap_or_else(|| UpdateMetadata::new(title, None));
            metadata.close_reason = Some(
                if abandon {
                    "abandoned"
                } else if i == 0 {
                    "forgotten"
                } else {
                    "cascade"
                }
                .into(),
            );
            metadata.closed_ms = Some(now);
            metadata.write(locked.directory())?;
            let record = if abandon {
                Record::Abandoned
            } else {
                locked.snapshot().keeping()
            };
            if let Some(warning) = locked.append(record)? {
                eprintln!("{warning}");
            }
            if !abandon {
                durable::remove_artifact(&locked.directory().join("saved"))?;
            }
        }
        self.abandoned = abandoned;
        Ok(())
    }

    fn refuse(&mut self, code: &'static str, message: String) {
        self.error = Some(UndoError { code, message });
        self.exit = 2;
    }

    pub fn exit(&self) -> i32 {
        self.exit
    }

    pub fn human(&self) -> String {
        if let Some(error) = &self.error {
            return self.last_app_notice.as_ref().map_or_else(
                || error.message.clone(),
                |notice| format!("{notice}\n{}", error.message),
            );
        }
        let mut text = String::new();
        if let Some(version) = &self.waiting_app {
            text.push_str(&format!(
                "Alfonso {version} is downloaded and is installed when Alfonso closes."
            ));
        }
        match self.action {
            UndoAction::List if self.updates.is_empty() && text.is_empty() => {
                text.push_str("No open updates.")
            }
            UndoAction::List => {
                for item in &self.updates {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("{} ({})", item.title.escape_debug(), item.state));
                    append_stores(&mut text, &item.stores);
                }
            }
            UndoAction::Undo if self.updates.is_empty() => {
                text.push_str(self.message.as_deref().unwrap_or_default());
            }
            UndoAction::Undo => {
                let item = &self.updates[0];
                text.push_str(&format!("Undone: {}.", what_is_undone(&item.title)));
                let files = self
                    .restored
                    .iter()
                    .filter(|path| !item.stores.iter().any(|store| store.path == **path))
                    .count();
                match files {
                    0 => {}
                    1 => text.push_str("\n1 file is as it was before the update."),
                    files => {
                        text.push_str(&format!(
                            "\n{files} files are as they were before the update."
                        ));
                    }
                }
                if !item.stores.is_empty() {
                    text.push_str("\nData that is back as it was then:");
                }
                append_stores(&mut text, &item.stores);
                if let Some(changes) = &item.changes_undone {
                    text.push('\n');
                    text.push_str(changes);
                }
                if let Some(message) = &self.message {
                    text.push('\n');
                    text.push_str(message);
                }
                if self.waiting_app_removed.is_some() {
                    text.push_str("\nThe new Alfonso that waited was removed.");
                }
            }
            UndoAction::Forget => {
                text.push_str(&format!(
                    "Kept as it is: {}. Older open updates were also closed.",
                    self.updates[0].title.escape_debug()
                ));
                if self.abandoned {
                    text.push_str(" The interrupted update’s saved copies remain on disk.");
                }
            }
        }
        if let Some(version) = self
            .app_unchanged
            .as_ref()
            .filter(|_| !self.app_notice_was_asked)
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!(
                "Alfonso stays at {version}. An undo doesn't change it."
            ));
        }
        text
    }
}

/// The waiting version of the app, if an update later than `newest` brought it.
/// An update that didn't finish is undone first, with everything it brought.
fn kept_by_itself(root: &Path, newest: Option<&UndoCandidate>) -> Option<String> {
    let ended = match newest {
        None => None,
        Some(update) => Some(match &update.metadata {
            Some(metadata) => metadata.finished_ms?,
            None => update.snapshot.began_ms,
        }),
    };
    waiting_app::kept_after(root, ended)
}

pub(super) fn require_installer_idle(root: &Path) -> Result<(), String> {
    let manifest = root.join("installer-manifest.json");
    if Journal::exists(&manifest)? {
        return Err(setup::unfinished_install(&manifest));
    }
    Ok(())
}

fn confirm_forget(prompt: &str) -> Result<(), String> {
    if !io::stdin().is_terminal() {
        return Err("Forgetting an update requires confirmation in a terminal.".into());
    }
    eprint!("{prompt} ");
    io::stderr().flush().map_err(|error| error.to_string())?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err("Did not forget the update.".into())
    }
}

pub fn local_time(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map_or_else(
            || format!("{ms} ms since Unix epoch"),
            |time| {
                time.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M:%S %:z")
                    .to_string()
            },
        )
}

/// The title of an update as the object of a sentence: "Updated Automations at
/// 10:24" becomes "the update of Automations at 10:24". A title that somebody
/// else gave is quoted.
fn what_is_undone(title: &str) -> String {
    match title.strip_prefix("Updated ") {
        Some(rest) => format!("the update of {}", rest.escape_debug()),
        None => format!("\"{}\"", title.escape_debug()),
    }
}

fn append_stores(text: &mut String, stores: &[SavedStore]) {
    for store in stores {
        text.push_str(&format!(
            "\n  {} ({})",
            path_for_people(&store.path),
            local_time(store.snapshot_time)
        ));
    }
}

#[cfg(test)]
mod tests;
