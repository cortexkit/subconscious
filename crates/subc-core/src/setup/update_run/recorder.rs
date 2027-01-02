//! Turns the stages that the upgrade engine goes through into the lines of a
//! run: phases, and what happens to each part.

use std::collections::{BTreeMap, BTreeSet};

use ck_ui::upgrade::{StageEvent, StageStatus, UpgradeEvent};
use cortexkit_causes::{Cause, Causes, Value as CauseValue, MAX_CAUSES, MAX_NAMES};
use serde::Serialize;
use subc_control::UpdateRunResult;

use super::{unchanged_reason, Phase, UpdateRun};
use crate::causes::{self, setup as words};
use crate::setup::{
    comeback::StillDown,
    model::{Component, UpgradeOperation},
    needs_approval::{NeedsApproval, NEEDS_APPROVAL},
    proxy,
    upgrade_executor::{KEEP_APP_STAGE, LOCAL_MCP_STAGE},
    upgrade_preview::{part_of, UpgradePreview},
    waiting_app, PartsOff, SystemUpgradeBackend, UpgradeExecutionBackend as _,
    UpgradeExecutionFailure, UpgradeExecutionReport, UpgradePlan,
};
use crate::window::sweep::DAY_MS;

const APP: &str = Component::AlfonsoDesktop.label();
const CORE: &str = Component::Core.label();
const CK_COMMAND: &str = "the ck command";

/// The app's own new version after a run.
#[derive(Clone, Debug, Serialize)]
pub struct AppState {
    pub version: String,
    /// `waiting` or `placed`.
    pub state: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct Undo {
    pub update_id: String,
    pub available_until_ms: u64,
}

/// What the last line says.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub exit_code: i32,
    pub result: UpdateRunResult,
    pub app: Option<AppState>,
    pub undo: Option<Undo>,
    /// Modules that kept their old version, because the service wouldn't start
    /// the new one.
    pub needs_approval: Vec<NeedsApproval>,
    /// Modules that don't run after the update, as before it.
    pub not_running: Vec<StillDown>,
    pub worse: Option<Vec<String>>,
    pub(super) well_before: Option<Vec<String>>,
    pub(super) still_to_do: Vec<super::super::upgrade_chrome::StillToDo>,
}

impl Outcome {
    pub fn new(exit_code: i32, result: UpdateRunResult) -> Self {
        Self {
            exit_code,
            result,
            app: None,
            undo: None,
            needs_approval: Vec::new(),
            not_running: Vec::new(),
            worse: None,
            well_before: None,
            still_to_do: Vec::new(),
        }
    }

    /// The backup under `update_id` stays until the new version has run well for a
    /// day, so an undo is possible for at least a day after `finished_ms`.
    pub fn with_undo(mut self, update_id: Option<String>, finished_ms: Option<u64>) -> Self {
        self.undo = update_id.zip(finished_ms).map(|(update_id, at)| Undo {
            update_id,
            available_until_ms: at.saturating_add(DAY_MS),
        });
        self
    }
}

/// What became of the part at which a run stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Failure {
    /// Nothing was replaced yet, because something couldn't be downloaded.
    Download,
    /// Its old version was never replaced.
    Untouched,
    /// The new file is there, but the person didn't approve its restart.
    NotApproved,
    /// The old version runs again.
    PutBack,
    /// The new version stays although it doesn't work.
    KeptNew {
        /// Its data was updated already, so the old version can't use it.
        data_updated: bool,
    },
    /// The service didn't say whether its new version took over. The next update
    /// finds out.
    Unknown,
}

impl Failure {
    fn cause(self, row: &Row) -> Cause {
        let module = |definition| {
            words::for_module(
                definition,
                row.module_id.as_deref().unwrap_or(&row.component),
                &row.name,
            )
        };
        match self {
            Self::Download => causes::new(words::DOWNLOAD_FAILED),
            Self::Untouched => causes::new(words::OLD_VERSION_KEPT),
            Self::NotApproved => causes::new(words::NOT_APPROVED),
            Self::PutBack => module(words::NEW_VERSION_PUT_BACK),
            Self::KeptNew { data_updated } => module(words::NEW_VERSION_NOT_RUNNING).with_value(
                "data_updated",
                CauseValue::choice(if data_updated { "yes" } else { "no" }),
            ),
            Self::Unknown => module(words::NEW_VERSION_NOT_PROVED),
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Download => "The download failed.",
            Self::Untouched => "not updated; the old version runs",
            Self::NotApproved => "not approved; the old version runs",
            Self::PutBack => "The new version didn't work here, so the old version runs again.",
            Self::KeptNew { data_updated: true } => "The new version is installed, but it doesn't run yet, and the old one can't use the data any more. Run the check of CortexKit to see why. If that doesn't help, send us the log.",
            Self::KeptNew { data_updated: false } => "The new version is installed, but it isn't running properly yet. Run the check of CortexKit to see why. If that doesn't help, send us the log.",
            Self::Unknown => "The new version is installed, but it didn't prove that it works. Start the update again. If that doesn't help, send us the log.",
        }
    }
}

/// The part that the error of a run begins with, by its row.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum StoppedAt {
    /// Its new version stays although it doesn't work.
    Broken(usize),
    /// Its old version is back.
    PutBack(usize),
    /// Nothing of its own is to be said about the part.
    #[default]
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Progress {
    Waiting,
    Installing,
    Done,
    /// The new service runs, but ck still needs its update.
    ServiceUpdated,
    /// It failed or was left out, and its last line says so.
    Settled,
}

struct Row {
    component: String,
    name: String,
    module_id: Option<String>,
    /// Programs that still have to prove that they work.
    unproved: BTreeSet<&'static str>,
    service_verified: bool,
    progress: Progress,
    /// Its module doesn't run, as before the update, in the words for that.
    still_down: Option<&'static str>,
    /// Another try wouldn't update it either.
    left_out: bool,
    download_bytes: u64,
    downloaded: u64,
}

/// Writes the lines of one run while the engine works.
pub struct Recorder {
    run: UpdateRun,
    rows: Vec<Row>,
    part_of: BTreeMap<&'static str, usize>,
    /// The program that is checked last.
    last_check: Option<&'static str>,
    /// Everything was downloaded before the engine started.
    prefetched: bool,
    /// Modules that are off and stay off.
    stay_off: BTreeSet<&'static str>,
    app_kept: bool,
    /// What the person reads when the app's new version can't run here.
    pub(super) app_refused: Option<String>,
    /// An earlier run found that, so the app isn't in this plan.
    app_held: bool,
    /// Modules that the engine passed over.
    pub(super) left_out: Vec<NeedsApproval>,
    pub(super) not_running: Vec<StillDown>,
    /// A sentence for each updated module that waits for another part.
    cannot_be_used: Vec<String>,
    /// What ran before an update that didn't work and is off now.
    pub(super) parts_off: Option<PartsOff>,
    /// What going back did to permissions.
    pub(super) permissions: Option<String>,
    chrome: super::super::upgrade_chrome::Refreshed,
}

impl Recorder {
    pub fn new(run: UpdateRun, plan: &UpgradePlan, preview: &UpgradePreview) -> Self {
        let part_of = part_of(&preview.parts);
        let proofs: Vec<_> = plan
            .operations
            .iter()
            .filter_map(|operation| match operation {
                UpgradeOperation::PostVerify { target } => Some(target.label()),
                _ => None,
            })
            .collect();
        let rows = preview
            .parts
            .iter()
            .enumerate()
            .map(|(at, part)| Row {
                component: part.component.clone(),
                name: part.name.clone(),
                module_id: part.module_id.clone(),
                unproved: proofs
                    .iter()
                    .copied()
                    .filter(|label| part_of.get(label) == Some(&at))
                    .collect(),
                service_verified: false,
                progress: Progress::Waiting,
                still_down: None,
                left_out: false,
                download_bytes: part.download_bytes,
                downloaded: 0,
            })
            .collect();
        Self {
            run,
            rows,
            last_check: proofs.last().copied(),
            part_of,
            prefetched: false,
            stay_off: BTreeSet::new(),
            app_kept: false,
            app_refused: None,
            app_held: false,
            left_out: Vec::new(),
            not_running: Vec::new(),
            cannot_be_used: Vec::new(),
            parts_off: None,
            permissions: None,
            chrome: Default::default(),
        }
    }

    /// Whether the plan leaves out a version of the app that can't run on this
    /// computer.
    pub fn holds_app(mut self, held: bool) -> Self {
        self.app_held = held;
        self
    }

    /// The engine finds every download done.
    pub fn downloaded_before(&mut self) {
        self.prefetched = true;
    }

    pub fn stays_off(&mut self, modules: impl IntoIterator<Item = &'static str>) {
        self.stay_off.extend(modules);
    }

    pub fn chrome_refreshed(&mut self, chrome: &super::super::upgrade_chrome::Refreshed) {
        self.chrome.changed = chrome.changed;
        self.chrome.note.clone_from(&chrome.note);
    }

    pub fn downloading(&mut self, part: usize, done: u64, total: u64) {
        let row = &mut self.rows[part];
        row.downloaded = done;
        self.run
            .working(&row.component, "downloading", Some((done, total)));
    }

    /// Everything the engine says. Only stages matter here.
    pub fn event(&mut self, event: &UpgradeEvent) {
        if let UpgradeEvent::Stage(event) = event {
            self.stage(event);
        }
    }

    fn stage(&mut self, event: &StageEvent) {
        self.run.log(&format!("{event:?}"));
        let part = self.part_of.get(event.target.as_str()).copied();
        let stage = event.stage.as_str();
        match &event.status {
            StageStatus::Started => self.started(stage, &event.target, part),
            StageStatus::Waiting(line) => {
                if let Some(row) = part.map(|part| &self.rows[part]) {
                    self.run.working(&row.component, line, None);
                }
            }
            StageStatus::Draining { .. } | StageStatus::DrainOver => {
                // Structured waiting events come from the drain observation,
                // not from the screen's rendering cadence.
            }
            StageStatus::Ok(detail) => self.finished(stage, &event.target, part, detail),
            StageStatus::Failed(_) => {}
        }
    }

    fn started(&mut self, stage: &str, target: &str, part: Option<usize>) {
        match stage {
            "download-and-verify" if !self.prefetched => {
                self.run.phase(Phase::Download(self.rows.len()));
                if let Some(part) = part {
                    let (done, total) =
                        (self.rows[part].downloaded, self.rows[part].download_bytes);
                    self.downloading(part, done, total);
                }
            }
            "rollback-copy"
            | "module-stop"
            | "destination-replacement"
            | "plexus-catalog"
            | LOCAL_MCP_STAGE => {
                let Some(row) = part.map(|part| &mut self.rows[part]) else {
                    return;
                };
                if row.progress == Progress::Waiting {
                    row.progress = Progress::Installing;
                    self.run.phase(Phase::Install);
                    self.run.working(&row.component, "installing", None);
                }
            }
            "service-manager-restart" => self.run.phase(Phase::Restart),
            "restart-initiation" | "module-start" => {
                if let Some(row) = part.map(|part| &self.rows[part]) {
                    self.run.working(&row.component, "restarting", None);
                }
            }
            "post-verification" if self.last_check == Some(target) => self.run.phase(Phase::Check),
            _ => {}
        }
    }

    fn finished(&mut self, stage: &str, target: &str, part: Option<usize>, detail: &str) {
        let Some(part) = part else { return };
        let row = &mut self.rows[part];
        match stage {
            "download-and-verify" if !self.prefetched => {
                // The sizes of single files aren't known here, so the row is
                // full once all of its files are there.
                row.downloaded = row.download_bytes;
            }
            "post-verification" => {
                row.unproved.remove(target);
                row.service_verified |= row.component == CORE && target == "ck-subc";
                row.still_down = row.still_down.or(StillDown::words_in(detail));
                if row.unproved.is_empty() {
                    self.done(part);
                }
            }
            LOCAL_MCP_STAGE => self.done(part),
            KEEP_APP_STAGE => self.app_kept = true,
            _ => {}
        }
    }

    fn done(&mut self, part: usize) {
        let row = &mut self.rows[part];
        if row.progress == Progress::Done {
            return;
        }
        row.progress = Progress::Done;
        let off = Component::ALL
            .into_iter()
            .find(|component| component.label() == row.component)
            .and_then(Component::module_id)
            .is_some_and(|module| self.stay_off.contains(module));
        let text = match row.still_down {
            Some(words) => format!("updated; it {words}"),
            None if off => "updated; it stays off".into(),
            None => "updated".into(),
        };
        self.run.done(&row.component, &text);
    }

    /// Write the last lines of a run in which the engine did its work.
    /// `update_id` and `finished_ms` name the backup, if there is one.
    pub fn finish(
        &mut self,
        result: &Result<UpgradeExecutionReport, UpgradeExecutionFailure>,
        backend: &mut SystemUpgradeBackend,
        update_id: Option<String>,
        finished_ms: Option<u64>,
    ) -> i32 {
        let has_app = self.rows.iter().any(|row| row.component == APP);
        let app = has_app.then(waiting_app::state).flatten();
        let report = result.as_ref().unwrap_or_else(|failure| &failure.report);
        let compared = if !report.nothing_changed() || self.chrome.changed {
            backend.worse_after_update(report.parts_off())
        } else {
            None
        };
        self.app_refused = report.app_needs_newer_system().map(str::to_owned);
        self.left_out = report.needs_approval().to_vec();
        self.not_running = report.still_down().to_vec();
        self.cannot_be_used = report.cannot_be_used_yet().to_vec();
        self.parts_off = report.parts_off().cloned();
        let result = match result {
            Ok(report)
                if report.nothing_changed()
                    && !self.chrome.changed
                    && report.app_failure().is_none() =>
            {
                self.unchanged()
            }
            Ok(report) => self.succeeded(app.as_ref(), report.app_failure()),
            Err(failure) => {
                let what = failure_of(failure, backend);
                self.permissions = backend.permissions_for_run();
                self.failed(failure.target.label(), what, &failure.to_string())
            }
        };
        let code = match result {
            UpdateRunResult::Updated | UpdateRunResult::NothingChanged => 0,
            _ => 1,
        };
        let mut outcome = Outcome::new(code, result).with_undo(update_id, finished_ms);
        outcome.app = app;
        outcome.needs_approval = std::mem::take(&mut self.left_out);
        outcome.not_running = std::mem::take(&mut self.not_running);
        if let Some(compared) = compared {
            outcome.worse = Some(compared.worse);
            outcome.well_before = Some(compared.well_before);
        }
        outcome.still_to_do.extend(self.chrome.note.take());
        self.run.end(&outcome);
        code
    }

    /// Say that the app stays at its version, if the new one can't run here.
    fn leave_app(&mut self) {
        let Some(sentence) = &self.app_refused else {
            return;
        };
        if let Some(row) = self.rows.iter_mut().find(|row| row.component == APP) {
            row.progress = Progress::Settled;
            self.run.app_needs_newer_system(APP, sentence);
        }
    }

    /// The engine had nothing to do, or passed over everything.
    pub(super) fn unchanged(&mut self) -> UpdateRunResult {
        self.leave_app();
        self.leave_out();
        self.name_not_running();
        self.run.nothing_changed(if self.left_out.is_empty() {
            unchanged_reason(self.app_refused.is_some() || self.app_held)
        } else {
            NEEDS_APPROVAL
        });
        UpdateRunResult::NothingChanged
    }

    /// Say which modules keep their old version for want of an approval. A row
    /// of which other programs were replaced is updated all the same, and a
    /// notice names the module.
    fn leave_out(&mut self) {
        for left in &self.left_out {
            let mut rows = left
                .targets
                .iter()
                .filter_map(|target| self.part_of.get(target.label()).copied())
                .collect::<Vec<_>>();
            rows.dedup();
            let whole = |at: &usize| {
                let row = &self.rows[*at];
                let left = |label: &str| left.targets.iter().any(|t| t.label() == label);
                row.progress == Progress::Waiting && row.unproved.iter().all(|label| left(label))
            };
            match rows.as_slice() {
                [at] if whole(at) => {
                    let row = &mut self.rows[*at];
                    row.progress = Progress::Settled;
                    row.left_out = true;
                    self.run.needs_approval(&row.component, left);
                }
                _ => {
                    for at in rows {
                        let row = &mut self.rows[at];
                        row.unproved
                            .retain(|label| !left.targets.iter().any(|t| t.label() == *label));
                    }
                    self.run
                        .notice_with_causes(&left.sentence, &causes::one(left.cause()));
                }
            }
        }
    }

    /// Name the modules that don't run or can't be used yet.
    fn name_not_running(&self) {
        for down in &self.not_running {
            self.run.notice_with_causes(&down.sentence, &down.causes());
        }
        for sentence in &self.cannot_be_used {
            self.run.notice_with_causes(
                sentence,
                &causes::one(causes::new(words::PART_CANNOT_BE_USED)),
            );
        }
        // The sentence of the error can already be as long as a line may be, so
        // this isn't added to it.
        if let Some(off) = &self.parts_off {
            let causes = Causes::new(off.causes().take(MAX_CAUSES).collect())
                .expect("at least one part is off");
            self.run
                .notice_with_causes(&off.sentence_for_app(), &causes);
        }
    }

    /// The engine has done everything. `app` is what became of the app's own new
    /// version, and `app_failure` is why it couldn't be downloaded.
    pub(super) fn succeeded(
        &mut self,
        app: Option<&AppState>,
        app_failure: Option<&str>,
    ) -> UpdateRunResult {
        let app_failed = app_failure.map(|reason| {
            if let Some(clock) = super::super::download_clock::ClockWrong::from_downloader(reason) {
                self.run.log(reason);
                return (clock.sentence(), clock.cause());
            }
            let sentence = match proxy::explained(reason) {
                Some(proxy) => format!("The download failed. {proxy}"),
                None => "The download failed. The next update tries again.".to_owned(),
            };
            (sentence, causes::new(words::DOWNLOAD_FAILED))
        });
        self.leave_app();
        self.leave_out();
        for part in 0..self.rows.len() {
            if self.rows[part].progress == Progress::Settled {
                continue;
            }
            if self.rows[part].component != APP {
                self.done(part);
                continue;
            }
            let row = &mut self.rows[part];
            let (text, progress) = match (app, &app_failed) {
                (_, Some((text, _))) => (text.as_str(), Progress::Settled),
                (
                    Some(AppState {
                        state: "placed", ..
                    }),
                    None,
                ) => ("updated", Progress::Done),
                _ => (
                    "ready; installed as soon as you close Alfonso",
                    Progress::Done,
                ),
            };
            row.progress = progress;
            if let Some((_, cause)) = &app_failed {
                self.run
                    .part_with_cause(&row.component, "failed", text, cause.clone());
            } else {
                self.run.done(&row.component, text);
            }
        }
        self.name_not_running();
        if app_failed.is_some() {
            self.unfinished(StoppedAt::Other, None, None)
        } else {
            UpdateRunResult::Updated
        }
    }

    /// The engine stopped at `target`. `detail` is the technical cause.
    pub(super) fn failed(
        &mut self,
        target: &str,
        failure: Failure,
        detail: &str,
    ) -> UpdateRunResult {
        self.run.log(detail);
        self.leave_app();
        self.leave_out();
        let part = self.part_of.get(target).copied();
        for (at, row) in self.rows.iter_mut().enumerate() {
            if matches!(row.progress, Progress::Done | Progress::Settled) {
                continue;
            }
            if row.service_verified && row.unproved.contains("ck") {
                row.progress = Progress::ServiceUpdated;
                self.run.part_with_cause(
                    &row.component,
                    "failed",
                    "The service is updated, but the ck command still has the old version.",
                    causes::new(words::CORE_UPDATE_INCOMPLETE),
                );
                continue;
            }
            if part == Some(at) {
                row.progress = Progress::Settled;
                self.run.part_with_cause(
                    &row.component,
                    "failed",
                    failure.text(),
                    failure.cause(row),
                );
            } else if row.component == APP && self.app_kept {
                row.progress = Progress::Done;
                self.run.done(
                    &row.component,
                    "ready; installed as soon as you close Alfonso",
                );
            } else {
                row.progress = Progress::Settled;
                self.run.part_with_cause(
                    &row.component,
                    "skipped",
                    "not updated",
                    causes::new(words::OLD_VERSION_KEPT),
                );
            }
        }
        self.name_not_running();
        let stopped_at = part
            .filter(|&at| self.rows[at].progress != Progress::ServiceUpdated)
            .map(|part| match failure {
                Failure::KeptNew { .. } | Failure::Unknown => StoppedAt::Broken(part),
                Failure::PutBack => StoppedAt::PutBack(part),
                _ => StoppedAt::Other,
            });
        if failure == Failure::Download
            && !self
                .rows
                .iter()
                .any(|row| matches!(row.progress, Progress::Done | Progress::ServiceUpdated))
        {
            let (cause, sentence) = why_no_download(detail);
            self.run.error(
                "download_failed",
                &sentence,
                true,
                Some(detail),
                &causes::one(cause.with_started("no")),
            );
            return UpdateRunResult::Failed;
        }
        let row_cause = part.map(|part| failure.cause(&self.rows[part]));
        self.unfinished(stopped_at.unwrap_or_default(), Some(detail), row_cause)
    }

    /// Write the error of a run that didn't update everything.
    fn unfinished(
        &self,
        stopped_at: StoppedAt,
        detail: Option<&str>,
        row_cause: Option<Cause>,
    ) -> UpdateRunResult {
        let split = self
            .rows
            .iter()
            .any(|row| row.progress == Progress::ServiceUpdated);
        let updated = |row: &Row| row.progress == Progress::Done;
        // The sentence begins with this part.
        let named = match stopped_at {
            StoppedAt::Broken(part) | StoppedAt::PutBack(part) => Some(part),
            StoppedAt::Other => None,
        };
        let rows = |wanted: bool| {
            self.rows
                .iter()
                .enumerate()
                .filter(move |(at, row)| named != Some(*at) && updated(row) == wanted)
                .map(|(_, row)| row)
        };
        let done = names(rows(true).map(|row| row.name.as_str()));
        let entries = |primary: Cause| {
            let permissions = self
                .permissions
                .as_ref()
                .map(|_| causes::new(words::PERMISSIONS_WENT_BACK));
            let all = std::iter::once(primary)
                .chain(row_cause.clone())
                .chain(permissions)
                .chain(self.parts_off.iter().flat_map(PartsOff::causes))
                .take(MAX_CAUSES)
                .collect();
            Causes::new(all).expect("an unfinished run has a cause of its own")
        };
        let permissions = self
            .permissions
            .as_ref()
            .map_or_else(String::new, |said| format!("{said} "));
        let mut sentence = match stopped_at {
            StoppedAt::Broken(part) => {
                format!("The new version of {} doesn't work. ", self.rows[part].name)
            }
            StoppedAt::PutBack(part) if done.is_none() && !split => {
                let sentence = format!(
                    "The new version of {} didn't work here, so every part has its old version again. {permissions}Try again later.",
                    self.rows[part].name
                );
                self.run.error(
                    "update_failed",
                    &sentence,
                    true,
                    detail,
                    &entries(causes::new(words::UPDATE_FAILED).with_started("yes")),
                );
                return UpdateRunResult::Failed;
            }
            StoppedAt::PutBack(part) => format!(
                "The new version of {name} didn't work here, so {name} has its old version again. ",
                name = self.rows[part].name
            ),
            StoppedAt::Other => String::new(),
        };
        sentence += &permissions;
        if done.is_none() && named.is_none() && !split {
            let sentence =
                "The update failed, and every part still has its old version. Try again later.";
            self.run.error(
                "update_failed",
                sentence,
                true,
                detail,
                &entries(causes::new(words::UPDATE_FAILED)),
            );
            return UpdateRunResult::Failed;
        }
        let refused =
            |row: &&Row| row.left_out || (row.component == APP && self.app_refused.is_some());
        let old = || {
            rows(false).filter(|row| !refused(row)).map(|row| {
                if row.progress == Progress::ServiceUpdated {
                    CK_COMMAND
                } else {
                    row.name.as_str()
                }
            })
        };
        let mut cause = causes::new(if split {
            words::CORE_UPDATE_INCOMPLETE
        } else {
            words::UPDATE_NOT_FINISHED
        })
        .with_started("yes");
        if split {
            let count = old().count();
            let (names, one) = if count > 3 {
                (format!("{CK_COMMAND} and {} other parts", count - 1), false)
            } else {
                names(old()).expect("the ck command still has its old version")
            };
            let has = if one { "has" } else { "have" };
            sentence = format!("The CortexKit service is updated, but the update isn't finished: {names} still {has} the old version. {sentence}");
        }
        if let Some((names, one)) = &done {
            sentence += &format!("{names} {} updated. ", if *one { "is" } else { "are" });
        }
        if let Some((names, one)) = (!split).then(|| names(old())).flatten() {
            let has = if one { "has" } else { "have" };
            sentence += &format!("{names} still {has} the old version. ");
        }
        sentence += "Start the update again to finish it.";
        for (name, value) in [
            (
                "updated",
                cause_names(rows(true).map(|row| row.name.as_str())),
            ),
            ("not_updated", cause_names(old())),
        ] {
            if let Some(value) = value {
                cause = cause.with_value(name, value);
            }
        }
        self.run
            .error("partly_updated", &sentence, true, detail, &entries(cause));
        UpdateRunResult::Partly
    }
}

/// The cause of a failed download, and what the person reads.
pub(super) fn why_no_download(detail: &str) -> (Cause, String) {
    if let Some(clock) = super::super::download_clock::ClockWrong::from_downloader(detail) {
        return (clock.cause(), clock.sentence());
    }
    if ran_out_of_room(detail) {
        let sentence = "There isn't enough room on the disk for the download, so nothing was changed. Free some space, then try again.";
        return (causes::new(words::DISK_TOO_FULL), sentence.to_owned());
    }
    let advice = proxy::explained(detail)
        .unwrap_or_else(|| "Check the network connection, then try again.".to_owned());
    let sentence = format!("The download failed, so nothing was changed. {advice}");
    (causes::new(words::DOWNLOAD_FAILED), sentence)
}

/// `curl` ends with 23 when it can't write what it receives. The others are the
/// words of the systems, and PowerShell's download passes on those of Windows.
fn ran_out_of_room(detail: &str) -> bool {
    [
        "curl: (23)",
        "No space left on device",
        "not enough space on the disk",
    ]
    .iter()
    .any(|words| detail.contains(words))
}

/// What became of the part at which the engine stopped.
fn failure_of(failure: &UpgradeExecutionFailure, backend: &SystemUpgradeBackend) -> Failure {
    let stage = |name: &str| {
        failure
            .report
            .evidence
            .iter()
            .find(|step| step.stage == name)
    };
    if failure.stage == "download-and-verify" {
        Failure::Download
    } else if backend.module_control_stopped() {
        Failure::NotApproved
    } else if stage("rollback").is_some_and(|step| !step.detail.starts_with("failed: ")) {
        Failure::PutBack
    } else if backend.is_left_open() {
        Failure::Unknown
    } else if stage("rollback").or(stage("rollback-offer")).is_some() {
        Failure::KeptNew {
            data_updated: backend.kept_new_because_of_data(),
        }
    } else {
        Failure::Untouched
    }
}

/// Join the names for a sentence. Count them instead if there are many.
fn names<'a>(names: impl Iterator<Item = &'a str>) -> Option<(String, bool)> {
    let names: Vec<_> = names.collect();
    let text = match names.as_slice() {
        [] => return None,
        [one] => (*one).to_owned(),
        [first @ .., last] if names.len() <= 3 => format!("{} and {last}", first.join(", ")),
        _ => format!("{} parts", names.len()),
    };
    Some((text, names.len() == 1))
}

fn cause_names<'a>(names: impl Iterator<Item = &'a str>) -> Option<CauseValue> {
    let names = names.collect::<Vec<_>>();
    (!names.is_empty())
        .then(|| CauseValue::names(names.iter().take(MAX_NAMES).copied(), names.len() as u64))
}
