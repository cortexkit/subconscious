//! One run of `ck upgrade`: the file that says what it does while it does it.
//!
//! The run holds a lock on its file for as long as its process lives. Whoever
//! wants to show the run reads the file; nobody is told anything directly, so
//! nobody has to be there. `subc_daemon::update_runs` reads the files.

use std::{
    fs::{self, File, TryLockError},
    io::{self, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use chrono::Utc;
#[cfg(test)]
use chrono::{DateTime, NaiveDateTime};
use cortexkit_causes::{Cause, Causes, Value as CauseValue};
use serde_json::{json, Value};
use subc_control::{UpdateRunResult, UpdateRunState};
use subc_daemon::update_runs::{self as records, Seen};

use crate::causes::{self, setup as words};

use super::{
    file_modes,
    install_journal::sync_parent,
    needs_approval::NEEDS_APPROVAL,
    owner_control::{PromptEvent, PromptWatcher},
    presentation::{sorted, technical_detail, SetupLog},
    upgrade_backup::now_ms,
    upgrade_preview::{name_waiting, plan_error_description, UpgradePreview},
    waiting_app::APP_NEEDS_NEWER_SYSTEM,
    Recovered,
};

mod follow;
mod recorder;
mod stopping;
#[cfg(test)]
mod tests;
mod worker;

pub use follow::{follow, refuse, wait_until_gone, Refusal};
pub use recorder::{AppState, Outcome, Recorder};
#[cfg(test)]
pub(crate) use stopping::request as accept_stop_for_test;
pub use stopping::{stop_run, STOPPED_SENTENCE};
pub use worker::{answer_starter, start_worker, Started};

/// How many run files stay.
const KEPT: usize = 5;
/// The longest text for a person.
const TEXT: usize = 300;
/// How long a start waits for another start.
const START_LIMIT: Duration = Duration::from_secs(20);
#[cfg(test)]
const STAMP: &str = "%Y%m%dT%H%M%SZ";

/// Why a run without an error changed nothing. `app_refused` says that the only
/// thing to update was an app that can't run on this computer.
fn unchanged_reason(app_refused: bool) -> &'static str {
    if app_refused {
        APP_NEEDS_NEWER_SYSTEM
    } else {
        "up_to_date"
    }
}

/// What a run is doing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Download(usize),
    Backup,
    Install,
    Restart,
    Check,
    Sharing,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Download(_) => "download",
            Self::Backup => "backup",
            Self::Install => "install",
            Self::Restart => "restart",
            Self::Check => "check",
            Self::Sharing => "sharing",
        }
    }

    fn text(self) -> String {
        match self {
            Self::Download(1) => "Downloading 1 part.".into(),
            Self::Download(count) => format!("Downloading {count} parts."),
            Self::Backup => "Saving a backup.".into(),
            Self::Install => "Installing.".into(),
            Self::Restart => "CortexKit restarts now. Your chats wait until it's back.".into(),
            Self::Check => "Checking that every part works.".into(),
            Self::Sharing => "Setting up sharing between your computers.".into(),
        }
    }
}

/// What a start found.
pub enum Begin {
    /// This process is the run from now on.
    Started(UpdateRun),
    /// Another process is.
    Running(Box<Seen>),
}

/// The run of this process. Clones share its file, and the last one lets go of
/// its lock.
#[derive(Clone)]
pub struct UpdateRun(Arc<Shared>);

struct Shared {
    id: String,
    unattended: bool,
    path: PathBuf,
    root: PathBuf,
    previous_partly: Option<Seen>,
    state: Mutex<State>,
}

struct State {
    file: File,
    written: u64,
    seq: u64,
    log: Option<SetupLog>,
    started: bool,
    ended: bool,
    phase: Option<Phase>,
    last_prompt: Option<PromptEvent>,
    prompt_causes: Option<Causes>,
    /// It first has to finish or undo what an earlier command left.
    recovering: bool,
    can_stop: bool,
    /// This run turned settings protection on.
    protected: bool,
    /// What the person reads about its failure.
    failure: Option<String>,
    /// How much of the file is surely on the disk.
    #[cfg(test)]
    synced: u64,
}

impl UpdateRun {
    /// Start a run in the install at `root`, unless one goes on already. Of two
    /// starts at the same moment, one waits for the other and then finds it.
    pub fn begin(root: &Path) -> Result<Begin, String> {
        Self::begin_if(root, false, None, || true).map(|begun| begun.expect("this start is wanted"))
    }

    /// Begin a run whose installer checks for a stop before it can change anything.
    pub fn begin_stoppable(root: &Path) -> Result<Begin, String> {
        Self::begin_if(root, true, None, || true).map(|begun| begun.expect("this start is wanted"))
    }

    /// Begin the daemon's intent once. A duplicate starter (including one in an
    /// earlier daemon's detached child) competes under the same lock as a local start.
    #[doc(hidden)]
    pub fn begin_unattended(
        root: &Path,
        id: &str,
        previous: Option<&str>,
    ) -> Result<Option<Self>, String> {
        if !records::is_run_id(id) {
            return Err("invalid update run id".into());
        }
        match Self::begin_if(root, true, Some((id, previous)), || true)? {
            Some(Begin::Started(run)) => Ok(Some(run)),
            _ => Ok(None),
        }
    }

    /// The same, unless `wanted` says no once it is this start's turn.
    fn begin_if(
        root: &Path,
        stoppable: bool,
        reserved: Option<(&str, Option<&str>)>,
        wanted: impl FnOnce() -> bool,
    ) -> Result<Option<Begin>, String> {
        let folder = records::folder(root);
        file_modes::create_private_directory(&folder)?;
        let _starting = lock_starts(&folder)?;
        if !wanted() {
            return Ok(None);
        }
        let ids = records::ids(root).map_err(|error| at(&folder, error))?;
        if let Some((id, previous)) = reserved {
            let latest = ids.last().map(String::as_str);
            if latest == Some(id) {
                // A crash before the first line left no work to duplicate. An
                // empty file held by a living worker is handled below as running.
                if fs::metadata(records::file(root, id)).is_ok_and(|file| file.len() != 0) {
                    return Ok(None);
                }
            } else if latest != previous || latest.is_some_and(|latest| latest >= id) {
                return Ok(None);
            }
        }
        let mut previous_partly = None;
        for id in ids.iter().rev() {
            if let Some(seen) = records::read(root, id)? {
                if seen.run.state == UpdateRunState::Running {
                    return Ok(Some(Begin::Running(Box::new(seen))));
                }
                if Some(id) == ids.last() && seen.run.result == Some(UpdateRunResult::Partly) {
                    previous_partly = Some(seen);
                }
            }
            // Its process ended before it wrote anything. The run that begins now
            // takes its place as the newest.
            if fs::metadata(records::file(root, id)).is_ok_and(|file| file.len() == 0) {
                remove(root, id);
            }
        }
        let id = match reserved {
            Some((id, _)) => id.to_owned(),
            None => records::next_id(ids.last().map(String::as_str), Utc::now())?,
        };
        let can_stop = stoppable && !super::upgrade_backup::recovery_pending(root)?;
        if reserved.is_some() {
            // A worker can also die after writing the stop decision but
            // before creating the run file. We hold the start lock and no
            // running worker or started journal for this id exists.
            match fs::remove_file(stopping::decision_path(root, &id)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(at(&folder, error)),
            }
        }
        stopping::initialize(root, &id, can_stop)?;
        let path = records::file(root, &id);
        let file = create_private(&path).map_err(|error| at(&path, error))?;
        subc_os::hold_readable_lock(&file).map_err(|error| at(&path, error))?;
        let kept = records::ids(root).map_err(|error| at(&folder, error))?;
        for old in kept.iter().rev().skip(KEPT) {
            remove(root, old);
        }
        #[cfg(not(test))]
        let log = SetupLog::create();
        // Never in the log folder of the person who runs the tests.
        #[cfg(test)]
        let log = SetupLog::at(root.join("logs").join(format!("{id}.log")));
        let log = log
            .map_err(|error| tracing::debug!(%error, "this update has no log"))
            .ok();
        Ok(Some(Begin::Started(Self(Arc::new(Shared {
            id,
            unattended: reserved.is_some(),
            path,
            root: root.to_owned(),
            previous_partly,
            state: Mutex::new(State {
                file,
                written: 0,
                seq: 0,
                log,
                started: false,
                ended: false,
                phase: None,
                last_prompt: None,
                prompt_causes: None,
                recovering: false,
                can_stop,
                protected: false,
                failure: None,
                #[cfg(test)]
                synced: 0,
            }),
        })))))
    }

    pub fn id(&self) -> &str {
        &self.0.id
    }

    pub(super) fn unattended(&self) -> bool {
        self.0.unattended
    }

    /// A retry can finish work that doesn't create another backup. In that case
    /// advertise only the earlier run's backup, and only if undo still selects it.
    #[doc(hidden)]
    pub fn finished_undo(
        &self,
        connection: Option<&Path>,
        current: Option<(String, u64)>,
    ) -> Option<(String, u64)> {
        let Some(previous) = &self.0.previous_partly else {
            return current;
        };
        let Some(id) = &previous.undo_id else {
            if current.is_some() {
                self.notice("Undo takes back only what this run changed; it leaves the changes from the earlier run in place.");
            }
            return current;
        };
        let windows = crate::window::Windows::at(&self.0.root, connection).ok();
        let older = || {
            windows
                .as_ref()?
                .retry_undo(id, current.as_ref().map(|(id, _)| id.as_str()))
        };
        if let Some((newer, _)) = &current {
            let names = |parts: &[String], otherwise: &str| {
                let names: Vec<_> = parts
                    .iter()
                    .filter_map(|part| {
                        super::Component::ALL
                            .into_iter()
                            .find(|item| item.label() == part)
                    })
                    .map(super::Component::person_name)
                    .collect();
                if names.is_empty() {
                    otherwise.to_owned()
                } else {
                    names.join(", ")
                }
            };
            let scope = windows
                .as_ref()
                .and_then(|windows| windows.undo_parts(newer))
                .unwrap_or_default();
            let scope = names(&scope, "the parts changed in this run");
            let earlier = previous.done.iter().cloned().collect::<Vec<_>>();
            let earlier = names(&earlier, "the parts changed in the earlier run");
            self.notice(&format!("Undo takes back this run's changes to {scope}; it leaves the earlier changes to {earlier} in place."));
            if older().is_some() {
                self.notice("Run Undo again afterwards to check whether the earlier changes can also be taken back.");
            }
            return current;
        }
        if let Some(finished) = older() {
            self.notice("Undo takes back the parts installed in the earlier run.");
            Some((id.clone(), finished))
        } else {
            self.notice("No undo is offered for the changes from the earlier run.");
            None
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn write(&self, kind: &str, fields: Value) {
        let mut state = self.state();
        if !state.started {
            drop(state);
            self.start(None, None);
            state = self.state();
        }
        state.write(kind, fields);
    }

    /// The first line. `version` is the one that CortexKit gets.
    pub fn start(&self, plan_digest: Option<&str>, version: Option<&str>) {
        let _ = self.write_start(plan_digest, version, None);
    }

    /// Write the first line before a service-started worker may plan or mutate anything.
    #[doc(hidden)]
    pub fn start_unattended(&self, plan_digest: &str, by: &str, issued_at_ms: &str) -> bool {
        self.write_start(Some(plan_digest), None, Some((by, issued_at_ms)))
    }

    fn write_start(
        &self,
        plan_digest: Option<&str>,
        version: Option<&str>,
        remote: Option<(&str, &str)>,
    ) -> bool {
        let mut state = self.state();
        if std::mem::replace(&mut state.started, true) {
            return false;
        }
        let log_path = state.log.as_ref().map(|log| log.path().to_owned());
        let mut fields = json!({
            "mode": "upgrade", "dry_run": false, "run_id": self.id(), "at_ms": now_ms(),
            "plan_digest": plan_digest, "version": version, "log_path": log_path,
        });
        if let Some((by, issued_at_ms)) = remote {
            fields["by"] = json!(by);
            fields["issued_at_ms"] = json!(issued_at_ms);
        }
        let written = state.write("start", fields);
        // A power loss while programs are exchanged must not erase this record,
        // or the run before it would count as the newest. A run writes this line
        // first, so this is done before anything changes.
        let kept = state
            .file
            .sync_all()
            .map_err(|error| at(&self.0.path, error))
            .and_then(|()| sync_parent(&self.0.path));
        let synced = kept.is_ok();
        match kept {
            #[cfg(test)]
            Ok(()) => state.synced = state.written,
            #[cfg(not(test))]
            Ok(()) => {}
            Err(error) => {
                if let Some(log) = state.log.as_mut() {
                    let _ = log.line(&format!("could not save the run file: {error}"));
                }
            }
        }
        written && synced
    }

    pub fn plan(&self, preview: &UpgradePreview) {
        let mut plan = json!({"parts": preview.rows(), "total_download_bytes": preview.total_download_bytes()});
        name_waiting(&mut plan, &preview.needs_approval);
        super::upgrade_chrome::name_pending(&mut plan, &preview.still_to_do);
        self.write("plan", plan);
    }

    /// Say what the run does now, unless that was the last thing it said.
    pub fn phase(&self, phase: Phase) {
        if self.state().phase.replace(phase) != Some(phase) {
            self.write(
                "phase",
                json!({"phase": phase.name(), "text": phase.text()}),
            );
        }
    }

    pub(crate) fn backup_progress(&self, progress: super::BackupProgress) {
        let phase = Phase::Backup;
        self.state().phase = Some(phase);
        let mut fields = json!({
            "phase": phase.name(), "text": phase.text(),
            "done_bytes": progress.done_bytes, "total_bytes": progress.total_bytes,
        });
        if let Some(component) = progress.component {
            fields["component"] = json!(component.label());
        }
        if let Some(elapsed) = progress.elapsed_ms {
            fields["elapsed_ms"] = json!(elapsed);
        }
        self.write("phase", fields);
    }

    /// `bytes` is how much of a download is there, and its size.
    pub fn working(&self, component: &str, text: &str, bytes: Option<(u64, u64)>) {
        let (done, total) = bytes.unzip();
        self.write(
            "part",
            json!({"component": component, "state": "working", "text": person_text(text),
                "done_bytes": done, "total_bytes": total}),
        );
    }

    pub(super) fn waiting(
        &self,
        part: &str,
        module_id: &str,
        drain: &subc_control::SupervisorDrain,
    ) {
        self.write(
            "waiting",
            json!({
                "part": part, "module_id": module_id,
                "waiting": drain.waiting.as_deref().unwrap_or_default(),
                "more": drain.more.unwrap_or(0), "ends_in_ms": drain.ends_in_ms,
            }),
        );
    }

    pub(super) fn waiting_over(&self, module_id: &str) {
        self.write("waiting_over", json!({"module_id": module_id}));
    }

    fn done(&self, component: &str, text: &str) {
        self.write(
            "part",
            json!({"component": component, "state": "done", "text": person_text(text)}),
        );
    }

    fn part_with_cause(&self, component: &str, state: &str, text: &str, cause: Cause) {
        self.write(
            "part",
            causes::one(cause).add_to_object(Some(
                json!({"component": component, "state": state, "text": person_text(text)}),
            )),
        );
    }

    /// The app stays at its version, because the new one can't run on this
    /// computer. `text` is the sentence for the person.
    fn app_needs_newer_system(&self, component: &str, text: &str) {
        self.write(
            "part",
            json!({"component": component, "state": "skipped", "text": person_text(text),
                "reason": APP_NEEDS_NEWER_SYSTEM,
                "causes": causes::wire(&causes::one(words::system_too_old("linux", None, None)))}),
        );
    }

    /// The part keeps its old version, because the service wouldn't start the
    /// new one.
    fn needs_approval(&self, component: &str, left: &super::needs_approval::NeedsApproval) {
        self.write(
            "part",
            json!({"component": component, "state": "skipped", "text": person_text(&left.sentence),
                "reason": NEEDS_APPROVAL, "causes": causes::wire(&causes::one(left.cause()))}),
        );
    }

    pub fn notice(&self, text: &str) {
        self.write("notice", json!({"text": person_text(text)}));
    }

    fn notice_with_causes(&self, text: &str, causes: &Causes) {
        self.write(
            "notice",
            causes.add_to_object(Some(json!({"text": person_text(text)}))),
        );
    }

    pub fn notice_app_system(&self, sentence: &str) {
        let cause = words::system_too_old("linux", None, None);
        self.notice_with_causes(sentence, &causes::one(cause));
    }

    /// `detail` is the technical cause. It is meant for a report, not for the
    /// person.
    pub fn error(
        &self,
        code: &str,
        sentence: &str,
        retry: bool,
        detail: Option<&str>,
        causes: &Causes,
    ) {
        self.write(
            "error",
            causes.add_to_object(Some(error(code, sentence, retry, detail))),
        );
        self.state().failure = Some(sentence.to_owned());
    }

    /// The same for a person at a terminal, with the reason and the file that has
    /// every step.
    pub fn failure_for_terminal(&self, reason: &str, verbose: bool) -> Option<String> {
        let state = self.state();
        let mut text = state.failure.clone()?;
        if verbose || super::download_clock::ClockWrong::from_sentence(&text).is_none() {
            text += &format!("\nReason: {}", reason.trim_start_matches("refusal: "));
        }
        if let Some(log) = &state.log {
            text += &format!("\nDetails: {}", log.path().display());
        }
        Some(text)
    }

    pub fn nothing_changed(&self, reason: &str) {
        self.write("nothing_changed", json!({"reason": reason}));
    }

    /// The last line, after the summary. Nothing can follow it.
    pub fn end(&self, outcome: &Outcome) {
        // Without the lock a late stop may be told "accepted" for a run that changed things.
        // Without the last line, everybody would take the finished run for a cut-off one.
        let _decision = lock_starts(self.0.path.parent().expect("run folder"))
            .map_err(|error| self.log(&error));
        if self.has_ended() {
            return;
        }
        let stopped = self.stop_requested();
        let cancelled = Outcome::new(1, UpdateRunResult::Stopped);
        let outcome = if stopped { &cancelled } else { outcome };
        let log_path = self.state().log.as_ref().map(|log| log.path().to_owned());
        self.write(
            "summary",
            json!({"settings_path": subc_daemon::daemon_config::default_config_path(),
                "log_path": log_path}),
        );
        let mut upgrade = json!({
            "result": outcome.result, "app": outcome.app, "undo": outcome.undo,
        });
        name_waiting(&mut upgrade, &outcome.needs_approval);
        super::upgrade_chrome::name_pending(&mut upgrade, &outcome.still_to_do);
        if !outcome.not_running.is_empty() {
            upgrade["not_running"] = json!(outcome.not_running);
        }
        if let Some(worse) = &outcome.worse {
            upgrade["worse"] = json!(worse);
            if let Some(well_before) = &outcome.well_before {
                upgrade["well_before"] = json!(well_before);
            }
        }
        if self.state().protected {
            upgrade["settings_protection"] = json!({"state": "on"});
        }
        let mut fields =
            json!({"exit_code": outcome.exit_code, "at_ms": now_ms(), "upgrade": upgrade});
        if stopped {
            fields["sentence"] = json!(STOPPED_SENTENCE);
        }
        let mut state = self.state();
        state.can_stop = false;
        state.ended = state.write("end", fields);
    }

    pub fn has_ended(&self) -> bool {
        self.state().ended
    }

    /// End a run that had nothing to do. `app_refused` is what the person reads
    /// when there is a version of the app that can't run on this computer.
    pub fn up_to_date(&self, app_refused: Option<&str>) {
        self.finish_up_to_date(app_refused, None);
    }

    #[doc(hidden)]
    pub fn up_to_date_after_retry(&self, app_refused: Option<&str>, connection: Option<&Path>) {
        self.finish_up_to_date(app_refused, self.finished_undo(connection, None));
    }

    fn finish_up_to_date(&self, app_refused: Option<&str>, undo: Option<(String, u64)>) {
        if let Some(sentence) = app_refused {
            self.notice_app_system(sentence);
        }
        self.nothing_changed(unchanged_reason(app_refused.is_some()));
        let (id, when) = undo.unzip();
        self.end(&Outcome::new(0, UpdateRunResult::NothingChanged).with_undo(id, when));
    }

    /// Say at the end that this run turned settings protection on.
    pub fn turned_protection_on(&self) {
        self.state().protected = true;
    }

    /// Whether this run is still busy with what an earlier command left.
    pub fn set_recovering(&self, recovering: bool) {
        self.state().recovering = recovering;
    }

    fn current_phase(&self) -> Option<Phase> {
        self.state().phase
    }

    /// End a run that stopped before the engine could say how far it got. `detail` is the
    /// technical cause. A "no" from the person is no error.
    pub fn stop_unfinished(&self, detail: Option<&str>) {
        if self.stop_requested() {
            self.end(&Outcome::new(1, UpdateRunResult::Stopped));
            return;
        }
        match self.last_prompt() {
            Some(PromptEvent::NotApproved) => {
                if let Some(detail) = detail {
                    self.log(detail);
                }
                let cause = causes::new(words::NOT_APPROVED);
                let prompt = self.state().prompt_causes.clone();
                let causes = Causes::pass_on(cause, prompt.as_ref(), "subc");
                if self.unattended() {
                    self.error(
                        "not_approved",
                        "The computer asked for approval and didn't receive it. Nothing was changed.",
                        true,
                        detail,
                        &causes,
                    );
                    self.end(&Outcome::new(2, UpdateRunResult::NothingChanged));
                    return;
                }
                self.write(
                    "nothing_changed",
                    causes.add_to_object(Some(json!({"reason": "not_approved"}))),
                );
                self.end(&Outcome::new(0, UpdateRunResult::NothingChanged));
            }
            Some(PromptEvent::CouldNotAsk) => {
                let mut cause = causes::new(words::CANNOT_VERIFY);
                let state = self.state();
                let unchanged = state.phase.is_none() && !state.recovering;
                if unchanged {
                    cause = cause.with_started("no");
                }
                let causes = Causes::pass_on(cause, state.prompt_causes.as_ref(), "subc");
                drop(state);
                let sentence = if self.unattended() {
                    "The computer couldn't ask for approval, so nothing was changed."
                } else {
                    "This computer couldn't ask you to verify it's you, so nothing was changed."
                };
                self.error("cannot_verify", sentence, true, detail, &causes);
                self.end(&Outcome::new(2, self.refused_result(unchanged)));
            }
            _ if detail.is_some_and(|cause| cause.starts_with("refusal: another installer")) => {
                self.stop(
                    "busy",
                    "CortexKit is being installed or changed right now. Try again when that is done.",
                    true,
                    detail,
                    causes::new(words::OTHER_INSTALLER_RUNNING).with_started("no"),
                );
            }
            _ if self.state().recovering => {
                self.error(
                    "update_failed",
                    "The update that was cut off couldn't be finished. Try again. If that doesn't help, send us the log.",
                    true,
                    detail,
                    &causes::one(causes::new(words::UPDATE_RECOVERY_FAILED)),
                );
                self.end(&Outcome::new(1, UpdateRunResult::Failed));
            }
            _ if matches!(self.current_phase(), Some(Phase::Backup)) => self.stop(
                "backup_not_possible",
                "The backup couldn't be saved, so nothing was changed.",
                true,
                detail,
                causes::new(words::BACKUP_NOT_POSSIBLE).with_started("no"),
            ),
            _ if self
                .current_phase()
                .is_some_and(|phase| !matches!(phase, Phase::Download(_))) =>
            {
                self.error(
                    "update_failed",
                    "The update stopped in the middle. Start it again to finish it.",
                    true,
                    detail,
                    &causes::one(causes::new(words::UPDATE_NOT_FINISHED)),
                );
                self.end(&Outcome::new(1, UpdateRunResult::Failed));
            }
            _ => self.stop(
                "update_failed",
                "The update couldn't start, so nothing was changed. Try again later.",
                true,
                detail,
                causes::new(words::UPDATE_DID_NOT_START).with_started("no"),
            ),
        }
    }

    /// End a run that refuses to change anything.
    pub fn stop(
        &self,
        code: &str,
        sentence: &str,
        retry: bool,
        detail: Option<&str>,
        cause: Cause,
    ) {
        self.error(code, sentence, retry, detail, &causes::one(cause));
        self.end(&Outcome::new(2, self.refused_result(true)));
    }

    /// End a run whose approved plan isn't the current one any more. `recovered`
    /// is what became of the part at which an earlier update was cut off.
    pub fn stop_stale(&self, recovered: Option<Recovered>) {
        let (sentence, recovered) = match recovered {
            None => (
                "The list of updates has changed since you looked at it, so nothing was changed. Look at the new list first.",
                None,
            ),
            Some(Recovered::Finished) => (
                "The part at which the last update was cut off is finished now. Look at what is left to update.",
                Some("finished"),
            ),
            Some(Recovered::PutBack) => (
                "The part at which the last update was cut off has its old version again. The list of updates has changed since, so look at it first.",
                Some("put_back"),
            ),
        };
        let mut fields = error("plan_stale", sentence, true, None);
        let mut cause = causes::new(words::PLAN_CHANGED);
        if let Some(recovered) = recovered {
            fields[records::RECOVERED] = json!(recovered);
            cause = cause
                .with_value("earlier_update", CauseValue::choice(recovered))
                .with_started("yes");
        } else {
            cause = cause.with_started("no");
        }
        fields["causes"] = causes::wire(&causes::one(cause));
        self.write("error", fields);
        self.end(&Outcome::new(2, self.refused_result(recovered.is_none())));
    }

    /// The result of a run that ends with an error. Another computer that started
    /// the run sees the result, but not the error's causes. If nothing was changed
    /// and the result didn't say so, it would tell the person that an update began
    /// here and didn't finish.
    fn refused_result(&self, unchanged: bool) -> UpdateRunResult {
        if unchanged && self.unattended() {
            UpdateRunResult::NothingChanged
        } else {
            UpdateRunResult::Failed
        }
    }

    /// End a run for which nothing can be planned. `code` is the one of the check
    /// report.
    pub fn stop_unplanned(&self, code: &str, detail: &str) {
        let retry = code == "offline";
        let (sentence, cause) = plan_error_description(code, detail);
        self.stop(
            code,
            &sentence,
            retry,
            Some(detail),
            cause.with_started("no"),
        );
    }

    /// Write a line to the log that the run names. It may be technical.
    pub fn log(&self, line: &str) {
        if let Some(log) = self.state().log.as_mut() {
            let _ = log.line(line);
        }
    }

    /// Direct installer details from this synchronous work to the update log.
    pub(super) fn with_log<T>(run: Option<&Self>, work: impl FnOnce() -> T) -> T {
        if let Some(run) = run {
            super::messages::with_update_log(run, work)
        } else {
            work()
        }
    }

    #[doc(hidden)]
    pub fn with_installer_output<T>(run: Option<&Self>, json: bool, work: impl FnOnce() -> T) -> T {
        Self::with_log(run, || super::with_upgrade_output(json, work))
    }

    /// Writes down every "Verify it's you" of this run.
    pub fn prompt_watcher(&self) -> PromptWatcher {
        let run = self.clone();
        Arc::new(move |event, origin| {
            let mut state = run.state();
            state.last_prompt = Some(event);
            state.prompt_causes = origin;
            drop(state);
            match event {
                PromptEvent::Asking { again } => {
                    let sentence = if again {
                        "CortexKit restarted during the update. Verify it's you once more to finish it."
                    } else {
                        "Verify it's you to update CortexKit."
                    };
                    run.write("prompt", json!({ "sentence": sentence }));
                }
                _ => run.write("prompt_end", json!({})),
            }
        })
    }

    /// How the last prompt ended, if there was one.
    pub fn last_prompt(&self) -> Option<PromptEvent> {
        self.state().last_prompt
    }
}

/// Remove journals with impossible names from the current installation, if present.
pub fn clean_invalid_ids() -> Result<(), String> {
    let Ok(root) = super::upgrade::load_current_inventory_root() else {
        return Ok(());
    };
    records::clean_invalid_ids(&root).map_err(|error| at(&records::folder(&root), error))
}

#[test]
fn ck_upgrade_can_start_past_planted_future_journals() {
    let scratch = cortexkit_test_support::ScratchDir::new("ck-upgrade-future-journals");
    let root = scratch.path();
    std::fs::create_dir(records::folder(root)).unwrap();
    let future = records::next_id(None, Utc::now() + chrono::TimeDelta::days(2)).unwrap();
    let impossible = "99991331T160000Z-0000";
    for id in [future.as_str(), impossible] {
        std::fs::write(records::file(root, id), b"").unwrap();
    }
    let id = records::next_id(None, Utc::now()).unwrap();
    let run = UpdateRun::begin_unattended(root, &id, None)
        .unwrap()
        .unwrap();
    assert_eq!(run.id(), id);
    records::clean_invalid_ids(root).unwrap();
    assert_eq!(records::ids(root).unwrap(), [id]);
    assert!(!records::file(root, &future).exists());
    assert!(!records::file(root, impossible).exists());
}

impl State {
    fn write(&mut self, kind: &str, mut fields: Value) -> bool {
        if self.ended {
            return false;
        }
        let seq = self.seq + 1;
        envelope(&mut fields, kind, seq);
        fields["can_stop"] = json!(self.can_stop);
        let line = line(fields);
        match self.file.write_all(&line).and_then(|()| self.file.flush()) {
            Ok(()) => {
                self.seq = seq;
                self.written += line.len() as u64;
                true
            }
            // The update goes on without this line, for example on a full disk.
            // A half-written one must not damage the next.
            Err(error) => {
                let _ = self.file.set_len(self.written);
                let _ = self.file.seek(SeekFrom::Start(self.written));
                if let Some(log) = self.log.as_mut() {
                    let _ = log.line(&format!("could not write to the run file: {error}"));
                }
                false
            }
        }
    }
}

/// Add recovery evidence without turning the interrupted run into a completed
/// update. The original process has exited, and the keeper owns the install lock.
pub(super) fn record_keeper_recovery(
    root: &Path,
    id: &str,
    recovered: Option<Recovered>,
) -> Result<(), String> {
    if !records::is_run_id(id) {
        return Ok(());
    }
    let _starting = lock_starts(&records::folder(root))?;
    if !records::read(root, id)?.is_some_and(|seen| seen.run.state == UpdateRunState::Interrupted) {
        return Ok(());
    }
    let path = records::file(root, id);
    let mut bytes = fs::read(&path).map_err(|error| at(&path, error))?;
    let Some(last) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(());
    };
    bytes.truncate(last + 1);
    let seq = bytes
        .rsplit(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find_map(|line| line["seq"].as_u64());
    let Some(seq) = seq.and_then(|seq| seq.checked_add(1)) else {
        return Ok(());
    };
    let text = match recovered {
        Some(Recovered::PutBack) => {
            "The interrupted change was put back. Start the update again to finish it."
        }
        Some(Recovered::Finished) => {
            "The interrupted change was completed. Start the update again to finish it."
        }
        None => "CortexKit recovered the interrupted change. Start the update again to finish it.",
    };
    let mut fields = json!({"text": text});
    envelope(&mut fields, "notice", seq);
    bytes.extend(line(fields));
    file_modes::write_atomic(&path, &bytes, 0o600, 0o600)
}

fn envelope(fields: &mut Value, kind: &str, seq: u64) {
    fields["schema"] = json!("ck.setup.event/v1");
    fields["seq"] = json!(seq);
    fields["type"] = json!(kind);
}

fn line(fields: Value) -> Vec<u8> {
    let mut line = sorted(fields).to_string().into_bytes();
    line.push(b'\n');
    line
}

fn error(code: &str, sentence: &str, retry: bool, detail: Option<&str>) -> Value {
    let mut fields = json!({"code": code, "sentence": person_text(sentence), "retry": retry});
    if let Some(detail) = detail {
        fields["detail"] = json!(technical_detail(detail));
    }
    fields
}

/// One line for the person, without control characters and not too long.
fn person_text(text: &str) -> String {
    super::presentation::plain(text, TEXT)
}

/// What a run says before it completes the record of an update that stopped
/// between two parts.
pub const FINISHING_LAST: &str =
    "The last update stopped halfway. Finishing it now; its undo copy is kept.";

/// The answer of `ck --json upgrade --last`.
pub fn last_answer(run: Option<Value>, app_placement: Option<Value>) -> Value {
    json!({"schema": "ck.upgrade.last/v1", "run": run, "app_placement": app_placement})
}

/// What a second start of an update says in a terminal.
pub fn running_sentence() -> &'static str {
    "An update is already running."
}

/// The start of a run, for one process at a time.
fn lock_starts(folder: &Path) -> Result<File, String> {
    lock_decisions(folder, Instant::now() + START_LIMIT)
}

fn lock_decisions(folder: &Path, deadline: Instant) -> Result<File, String> {
    let path = folder.join(".lock");
    let file = super::install_lock::open_lock_file(&path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err("another update is starting and doesn't come to an end".into())
            }
            Err(TryLockError::Error(error)) => return Err(at(&path, error)),
        }
    }
}

fn create_private(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(windows)]
    {
        subc_os::windows_acl::create_private_file(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

fn remove(root: &Path, id: &str) {
    let _ = fs::remove_file(stopping::decision_path(root, id));
    if let Err(error) = fs::remove_file(records::file(root, id)) {
        tracing::debug!(%error, id, "could not remove an old run file");
    }
}

fn at(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}
