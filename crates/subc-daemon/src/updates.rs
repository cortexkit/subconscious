//! Owns the schedule of the update check and of the clean-up after updates, and the snapshots shared by status and watch.

mod child;
#[cfg(test)]
mod tests;
mod worse;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use subc_control::{
    UpdateRunState, UpdatesRefresh, UpdatesStatus, UpdatesStatusReply, UpgradeCheckApp,
    UpgradeCheckIndex, UpgradeCheckIndexState, UpgradeCheckReport, UpgradeCheckSchema,
    UpgradeCheckUnmanaged,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tracing::warn;

pub(crate) use child::{ck_places, run_ck};
use child::{run_check, run_clean_up, run_finish, run_hub_join, CheckFailure};

use crate::{bootstrap::KeyListSource, supervise::SupervisorHandle, update_runs, waiting_app};
use worse::{Following, RunStatus};

const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const FINISH_RETRY: Duration = Duration::from_secs(60 * 60);
const WATCH_CAPACITY: usize = 4;
const REPORT_FILE: &str = "updates-report.json";

pub(crate) struct Updates {
    ck: Vec<PathBuf>,
    run_dir: Option<PathBuf>,
    wall_now_ms: fn() -> u64,
    state: Mutex<State>,
    wake: Notify,
    /// Where `ck` keeps its records about its runs and a waiting app version.
    install: OnceLock<PathBuf>,
    supervisor: OnceLock<SupervisorHandle>,
    /// Keep a slower journal read from replacing a newer health projection.
    journal: tokio::sync::Mutex<()>,
    connection_file: OnceLock<PathBuf>,
    consent_record: OnceLock<PathBuf>,
    /// Take this before the configuration store lock when changing update consent or its keys.
    pub(crate) consent_lock: Arc<tokio::sync::Mutex<()>>,
    restore_cleanup: OnceLock<Arc<crate::restore::UndoCleanup>>,
    /// CortexKit's signing keys come from the same server as the releases, so
    /// each check asks for a newer list of them, too.
    key_list: OnceLock<Arc<dyn KeyListSource>>,
}

struct State {
    phase: Phase,
    status: Arc<UpdatesStatus>,
    subscribers: Vec<mpsc::Sender<Arc<UpdatesStatus>>>,
    /// Someone asked for news about this computer: read `ck`'s records.
    read_records: bool,
    /// A request came too soon after the last check: check once more when the
    /// minimum time between two checks is over.
    check_again: bool,
    /// An update ended after the last check, so what that check listed may be
    /// installed by now. Check without waiting for the minimum time.
    check_now: bool,
    /// The newest run of `ck upgrade` that was followed by such a check. Each
    /// run gets one, so a clock that was set back can't cause check after check.
    followed_run: Option<String>,
    following_health: Option<Following>,
}

enum Phase {
    Pending,
    Running,
    Idle { ended: Instant },
    Disabled,
}

impl State {
    fn publish(&mut self, mut status: UpdatesStatus) -> Arc<UpdatesStatus> {
        // A release check may have read the journal earlier; its static
        // verdict must not undo newer health information for the same run.
        if let Some(following) = &self.following_health {
            if status.apply.as_ref().and_then(run_id) <= run_id(&following.apply) {
                set_apply(&mut status, Some(following.apply.clone()));
            } else {
                self.following_health = None;
            }
        }
        if *self.status == status {
            return Arc::clone(&self.status);
        }
        self.status = Arc::new(status);
        // Dropping a full sender lets its reader drain the queued changes
        // before reporting lag. No subscriber I/O runs under this lock.
        self.subscribers
            .retain(|sender| sender.try_send(Arc::clone(&self.status)).is_ok());
        Arc::clone(&self.status)
    }

    fn begin(&mut self) {
        self.phase = Phase::Running;
        self.check_again = false;
        self.read_records = false;
        if !self.status.refreshing {
            let mut status = (*self.status).clone();
            status.refreshing = true;
            self.publish(status);
        }
    }
}

impl Updates {
    pub(crate) fn new(
        ck: impl IntoIterator<Item = PathBuf>,
        run_dir: Option<PathBuf>,
        wall_now_ms: fn() -> u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            ck: ck.into_iter().collect(),
            run_dir,
            wall_now_ms,
            state: Mutex::new(State {
                phase: Phase::Pending,
                status: Arc::new(UpdatesStatus::new(None, true)),
                subscribers: Vec::new(),
                read_records: false,
                check_again: false,
                check_now: false,
                followed_run: None,
                following_health: None,
            }),
            wake: Notify::new(),
            install: OnceLock::new(),
            supervisor: OnceLock::new(),
            journal: tokio::sync::Mutex::new(()),
            connection_file: OnceLock::new(),
            consent_record: OnceLock::new(),
            consent_lock: Arc::new(tokio::sync::Mutex::new(())),
            restore_cleanup: OnceLock::new(),
            key_list: OnceLock::new(),
        })
    }

    /// Set where `ck` keeps its records. Only the first call counts.
    pub(crate) fn read_app_records_in(&self, install: PathBuf) {
        let _ = self.install.set(install);
    }

    pub(crate) fn follow_supervised_health(&self, supervisor: SupervisorHandle) {
        let _ = self.supervisor.set(supervisor);
    }

    pub(crate) async fn refresh_followed_health(&self) {
        let active = self
            .state
            .lock()
            .unwrap()
            .following_health
            .as_mut()
            .is_some_and(|run| run.active((self.wall_now_ms)()));
        if active {
            self.status_with_current_run(false).await;
        }
    }

    fn project_run(&self, state: &mut State, run: Option<RunStatus>) -> Option<serde_json::Value> {
        let was_following = state.following_health.is_some();
        let apply = if let Some(run) = run {
            Some(Following::record(
                &mut state.following_health,
                run,
                self.supervisor.get(),
                (self.wall_now_ms)(),
            ))
        } else {
            state.following_health = None;
            None
        };
        if was_following || state.following_health.is_some() {
            let mut status = (*state.status).clone();
            set_apply(&mut status, apply.clone());
            state.publish(status);
        }
        apply
    }

    pub(crate) fn install_root(&self) -> Option<&Path> {
        self.install.get().map(PathBuf::as_path)
    }

    pub(crate) fn connection_file(&self) -> Option<&Path> {
        self.connection_file.get().map(PathBuf::as_path)
    }

    pub(crate) fn use_consent_record(&self, path: PathBuf) {
        let _ = self.consent_record.set(path);
    }

    pub(crate) fn consent_record(&self) -> Option<&Path> {
        self.consent_record.get().map(PathBuf::as_path)
    }

    async fn publish_check(
        &self,
        mut report: UpgradeCheckReport,
        ended: Instant,
    ) -> Arc<UpdatesStatus> {
        // A different plan must invalidate a kept approval before it becomes
        // visible, even when no device reads the report before the plan changes again.
        let _consent = self.consent_lock.lock().await;
        let path = self.consent_record.get().cloned();
        let install = self.install.get().cloned();
        let plan = report.plan_digest.clone();
        let valid_plan = report.index.state == subc_control::UpgradeCheckIndexState::Ok;
        let mut apply = report.apply_value().cloned();
        if path.is_some() || apply.is_some() {
            let result = tokio::task::spawn_blocking(move || {
                // An older ck can report a journal with an impossible or
                // far-future date. Use the newest valid journal instead.
                if apply.as_ref().is_some_and(|run| {
                    run["run_id"]
                        .as_str()
                        .is_some_and(|id| !update_runs::is_visible_id(id))
                }) {
                    apply = install.as_deref().and_then(|install| {
                        update_runs::newest_status_value(install).ok().flatten()
                    });
                }
                if let Some(run) = &mut apply {
                    crate::control::update_consent::attribute_run(path.as_deref(), run);
                }
                let result = path
                    .filter(|_| valid_plan)
                    .map(|path| {
                        crate::control::update_consent::invalidate_plan(
                            &path,
                            plan.as_deref(),
                            apply.as_ref(),
                            install.as_deref(),
                        )
                    })
                    .transpose();
                (apply, result)
            })
            .await;
            let apply = match result {
                Ok((apply, Ok(_))) => apply,
                Ok((apply, Err(error))) => {
                    warn!(?error, "could not retire an outdated update approval");
                    apply
                }
                Err(error) => {
                    warn!(%error, "could not inspect the last update approval");
                    None
                }
            };
            report.set_apply(apply);
        }
        let mut state = self.state.lock().unwrap();
        state.phase = Phase::Idle { ended };
        state.publish(UpdatesStatus::new(Some(report), false))
    }

    /// Set whose list of signing keys each check refreshes. Only the first call counts.
    pub(crate) fn refresh_key_list_of(&self, source: Arc<dyn KeyListSource>) {
        let _ = self.key_list.set(source);
    }

    pub(crate) fn set_restore_cleanup(&self, cleanup: crate::restore::UndoCleanup) {
        let _ = self.restore_cleanup.set(Arc::new(cleanup));
    }

    /// Whether `ck upgrade` or `ck setup` is changing this install right now,
    /// also while it waits for the person. Without an install, or when its
    /// records can't be read, the answer is no.
    pub(crate) async fn run_in_progress(&self) -> bool {
        let Some(install) = self.install.get().cloned() else {
            return false;
        };
        let newest = tokio::task::spawn_blocking(move || update_runs::newest(&install))
            .await
            .map_err(|error| error.to_string())
            .and_then(|newest| newest);
        match newest {
            Ok(seen) => seen.is_some_and(|seen| seen.run.state == UpdateRunState::Running),
            Err(error) => {
                warn!(%error, "could not read whether an update is running");
                false
            }
        }
    }

    /// The installed `ck`, if the daemon knows where it is. Ask for each run:
    /// setup can move it from an older place while the service runs. When no
    /// place has it, the answer is the first one, whose run then says so.
    pub(crate) fn ck(&self) -> Option<&Path> {
        self.ck
            .iter()
            .find(|place| place.is_file())
            .or_else(|| self.ck.first())
            .map(PathBuf::as_path)
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> UpdatesStatus {
        self.status(false).status
    }

    #[cfg(all(test, feature = "test-support"))]
    pub(crate) async fn set_test_report(&self, report: UpgradeCheckReport) {
        self.publish_check(report, Instant::now()).await;
    }

    pub(crate) fn status(&self, refresh: bool) -> UpdatesStatusReply {
        let mut state = self.state.lock().unwrap();
        let refresh = refresh.then(|| self.request_refresh(&mut state));
        let status = Arc::clone(&state.status);
        drop(state);
        UpdatesStatusReply {
            status: Arc::unwrap_or_clone(status),
            refresh,
        }
    }

    /// The release check may be cached, but the decision to stop a run is not.
    pub(crate) async fn status_with_current_run(&self, refresh: bool) -> UpdatesStatusReply {
        let mut reply = self.status(refresh);
        if let Some(install) = self.install.get().cloned() {
            let _journal = self.journal.lock().await;
            let consent = self.consent_record.get().cloned();
            let run = match tokio::task::spawn_blocking(move || {
                attributed_run(&install, consent.as_deref())
            })
            .await
            {
                Ok(Ok(run)) => self.project_run(&mut self.state.lock().unwrap(), run),
                _ => {
                    // A stale true is unsafe if the run file cannot be read.
                    let mut run = reply.status.apply.take();
                    if let Some(fields) = run.as_mut().and_then(serde_json::Value::as_object_mut) {
                        fields.insert("can_stop".into(), false.into());
                        fields.remove("by");
                        fields.remove("issued_at_ms");
                    }
                    run
                }
            };
            set_apply(&mut reply.status, run);
        }
        reply
    }

    fn request_refresh(&self, state: &mut State) -> UpdatesRefresh {
        match state.phase {
            Phase::Pending | Phase::Disabled => UpdatesRefresh::Pending,
            Phase::Running => {
                // The running check may have looked at this computer already.
                state.read_records = true;
                UpdatesRefresh::Running
            }
            Phase::Idle { ended } if ended.elapsed() < REFRESH_INTERVAL => {
                state.read_records = true;
                state.check_again = true;
                self.wake.notify_one();
                UpdatesRefresh::Throttled
            }
            Phase::Idle { .. } => {
                state.begin();
                self.wake.notify_one();
                UpdatesRefresh::Started
            }
        }
    }

    /// A closed receiver means lag while the caller still owns the service.
    pub(crate) fn subscribe(&self) -> (Arc<UpdatesStatus>, mpsc::Receiver<Arc<UpdatesStatus>>) {
        let mut state = self.state.lock().unwrap();
        let (send, receive) = mpsc::channel(WATCH_CAPACITY);
        state.subscribers.retain(|sender| !sender.is_closed());
        state.subscribers.push(send);
        (Arc::clone(&state.status), receive)
    }

    /// Called once, with the path that was successfully published by bootstrap.
    pub(crate) fn start_after_publication(
        self: &Arc<Self>,
        connection_file: PathBuf,
    ) -> Option<RunningChecks> {
        let _ = self.connection_file.set(connection_file.clone());
        let Some(run_dir) = &self.run_dir else {
            let mut state = self.state.lock().unwrap();
            state.phase = Phase::Disabled;
            state.publish(UpdatesStatus::new(None, false));
            let cleanup = self.restore_cleanup.get()?.clone();
            let (stop, mut stopped) = oneshot::channel();
            let task = tokio::spawn(async move {
                let mut tick = time::interval(CHECK_INTERVAL);
                tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        _ = tick.tick() => cleanup.run().await,
                    }
                }
            });
            return Some(RunningChecks { stop, task });
        };
        let report_file = run_dir.join(REPORT_FILE);
        let service = Arc::clone(self);
        let (stop, stopped) = oneshot::channel();
        let task =
            tokio::spawn(async move { service.run(connection_file, report_file, stopped).await });
        Some(RunningChecks { stop, task })
    }

    async fn run(
        &self,
        connection_file: PathBuf,
        report_file: PathBuf,
        mut stopped: oneshot::Receiver<()>,
    ) {
        let mut observations = Observations::default();
        let mut last_finish_failure: Option<Instant> = None;
        loop {
            if stopped.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
                return;
            }
            let (next_check, read_records) = {
                let mut state = self.state.lock().unwrap();
                let interval = if state.check_now {
                    Duration::ZERO
                } else if state.check_again {
                    REFRESH_INTERVAL
                } else {
                    CHECK_INTERVAL
                };
                match state.phase {
                    Phase::Idle { ended } if ended.elapsed() < interval => (
                        Some(ended + interval),
                        std::mem::take(&mut state.read_records),
                    ),
                    _ => {
                        state.begin();
                        (None, false)
                    }
                }
            };
            if read_records {
                self.refresh_records(&mut observations, &report_file).await;
                continue;
            }
            if let Some(deadline) = next_check {
                tokio::select! {
                    _ = &mut stopped => return,
                    _ = self.wake.notified() => {},
                    _ = time::sleep_until(deadline) => {},
                }
                continue;
            }

            // The check may take a while. What `ck` wrote down shows at once.
            self.refresh_records(&mut observations, &report_file).await;
            // This check comes after every update that those records know.
            let follows_update = std::mem::take(&mut self.state.lock().unwrap().check_now);
            let Some(result) = run_check(self.ck(), &connection_file, &mut stopped).await else {
                return;
            };
            let ended = Instant::now();
            let report = match result {
                Ok(report) => {
                    observations.record(&report);
                    observations.unmanaged.clone_from(&report.unmanaged);
                    report
                }
                Err(failure) => observations.failure_report(failure, (self.wall_now_ms)()),
            };
            let finishable = has_finishable_work(&report);
            let status = self.publish_check(report, ended).await;
            save_report(status, &report_file).await;
            if finishable
                && last_finish_failure.is_none_or(|failed| failed.elapsed() >= FINISH_RETRY)
            {
                if follows_update {
                    // Give Undo the first chance at the installer lock after an
                    // update, but don't wait for the full check interval.
                    self.state.lock().unwrap().check_again = true;
                } else if !self.run_in_progress().await {
                    // The running update may have ended while the check was
                    // reading the list. Give its follow-up check the same grace.
                    self.refresh_records(&mut observations, &report_file).await;
                    if self.state.lock().unwrap().check_now {
                        continue;
                    }
                    let Some(finished) = run_finish(self.ck(), &mut stopped).await else {
                        return;
                    };
                    if !finished {
                        last_finish_failure = Some(Instant::now());
                    }
                    // Even a failed refresh may have left a different next step
                    // for the person. If rereading fails, keep the good report.
                    let Some(result) = run_check(self.ck(), &connection_file, &mut stopped).await
                    else {
                        return;
                    };
                    if let Ok(report) = result {
                        observations.record(&report);
                        observations.unmanaged.clone_from(&report.unmanaged);
                        let status = self.publish_check(report, Instant::now()).await;
                        save_report(status, &report_file).await;
                    }
                }
            }
            if let Some(source) = self.key_list.get().cloned() {
                // A list that doesn't come is asked for again after the next check;
                // until then the stored one counts. The source says so in the log.
                let refresh = tokio::task::spawn_blocking(move || {
                    source.refresh();
                });
                tokio::select! {
                    _ = &mut stopped => return,
                    _ = refresh => {},
                }
            }
            // Right after an update nothing is old enough to go, and a clean-up
            // would only stand in the way of `ck upgrade --undo`.
            if follows_update {
                continue;
            }
            // Whatever the check found, and also when it failed.
            if run_clean_up(self.ck(), &mut stopped).await.is_none() {
                return;
            }
            if let Some(cleanup) = self.restore_cleanup.get() {
                cleanup.run().await;
            }
            if self.retry_hub_join(&mut stopped).await.is_none() {
                return;
            }
        }
    }

    async fn retry_hub_join(&self, stopped: &mut oneshot::Receiver<()>) -> Option<()> {
        use crate::hub_join_later::{Retry, FILE};

        if self
            .install
            .get()
            .is_some_and(|root| Retry::due(&root.join(FILE), (self.wall_now_ms)()))
        {
            return run_hub_join(self.ck(), stopped).await;
        }
        Some(())
    }

    /// Bring what the held report says about the app and the newest run of
    /// `ck upgrade` up to date from `ck`'s records. They are facts on this
    /// computer, so this needs no network and has no minimum time between two
    /// reads. It is shown, never acted on.
    async fn refresh_records(&self, observations: &mut Observations, report_file: &Path) {
        let Some(install) = self.install.get().cloned() else {
            return;
        };
        let journal = self.journal.lock().await;
        let consent = self.consent_record.get().cloned();
        let read = tokio::task::spawn_blocking(move || {
            Ok::<_, String>((
                waiting_app::find(&install)?,
                waiting_app::last_result(&install)?,
                attributed_run(&install, consent.as_deref())?,
            ))
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|read| read);
        let (waiting, placement, apply) = match read {
            Ok(facts) => facts,
            Err(error) => {
                warn!(%error, "could not read the records of the last update");
                return;
            }
        };
        let status = {
            let mut state = self.state.lock().unwrap();
            let apply = self.project_run(&mut state, apply);
            let Some(mut report) = state.status.report.clone() else {
                return;
            };
            let Some(app) = &mut report.app else {
                return;
            };
            app.staged = waiting.map(|waiting| waiting.staged());
            app.restart_needed = app.staged.is_some();
            let ended = ended_after(apply.as_ref(), report.checked_at_ms);
            if ended.is_some() && ended != state.followed_run.as_deref() {
                state.followed_run = ended.map(str::to_owned);
                state.check_now = true;
            }
            report.set_app_placement(placement);
            report.set_apply(apply);
            observations.record(&report);
            if state.status.report.as_ref() == Some(&report) {
                return;
            }
            let refreshing = state.status.refreshing;
            state.publish(UpdatesStatus::new(Some(report), refreshing))
        };
        drop(journal);
        save_report(status, report_file).await;
    }
}

fn attributed_run(install: &Path, consent: Option<&Path>) -> Result<Option<RunStatus>, String> {
    let Some(mut seen) = update_runs::newest(install)? else {
        return Ok(None);
    };
    let well_before = seen.well_before.take();
    let mut apply = update_runs::sorted(&seen.into_status()).map_err(|error| error.to_string())?;
    crate::control::update_consent::attribute_run(consent, &mut apply);
    Ok(Some(RunStatus { apply, well_before }))
}

fn set_apply(status: &mut UpdatesStatus, apply: Option<serde_json::Value>) {
    status.apply.clone_from(&apply);
    if let Some(report) = &mut status.report {
        report.set_apply(apply);
    }
}

fn run_id(run: &serde_json::Value) -> Option<&str> {
    run["run_id"].as_str()
}

fn has_finishable_work(report: &UpgradeCheckReport) -> bool {
    report
        .extra
        .get("still_to_do")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|notes| {
            notes
                .iter()
                .any(|note| note.get("fix").and_then(serde_json::Value::as_str) == Some("upgrade"))
        })
}

/// The run in `apply`, a run's record as `ck` writes it, if it ended after
/// `checked_at_ms`.
fn ended_after(apply: Option<&serde_json::Value>, checked_at_ms: u64) -> Option<&str> {
    let run = apply?;
    (run["finished_at_ms"].as_u64()? > checked_at_ms).then(|| run["run_id"].as_str())?
}

async fn save_report(status: Arc<UpdatesStatus>, report_file: &Path) {
    let path = report_file.to_owned();
    match tokio::task::spawn_blocking(move || {
        write_report(
            &path,
            status.report.as_ref().expect("a saved status has a report"),
        )
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(path = %report_file.display(), %error, "could not write update check report")
        }
        Err(error) => {
            warn!(path = %report_file.display(), %error, "update check report writer failed")
        }
    }
}

pub(crate) struct RunningChecks {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl RunningChecks {
    pub(crate) async fn shutdown(self) {
        let _ = self.stop.send(());
        if let Err(error) = self.task.await {
            warn!(%error, "update check task failed");
        }
    }
}

#[derive(Default)]
struct Observations {
    app: Option<UpgradeCheckApp>,
    app_placement: Option<serde_json::Value>,
    apply: Option<serde_json::Value>,
    unmanaged: Vec<UpgradeCheckUnmanaged>,
}

impl Observations {
    /// Keep what `report` says about this computer for a later failed check.
    fn record(&mut self, report: &UpgradeCheckReport) {
        self.app.clone_from(&report.app);
        self.app_placement = report.app_placement_value().cloned();
        self.apply = report.apply_value().cloned();
    }

    fn failure_report(&self, failure: CheckFailure, checked_at_ms: u64) -> UpgradeCheckReport {
        let mut report = UpgradeCheckReport {
            schema: UpgradeCheckSchema::V1,
            checked_at_ms,
            index: UpgradeCheckIndex {
                state: UpgradeCheckIndexState::Unavailable,
                signed_at_ms: None,
                reason: Some(failure.reason()),
                extra: Default::default(),
            },
            plan_digest: None,
            updates: Vec::new(),
            held: Vec::new(),
            app: self.app.clone(),
            unmanaged: self.unmanaged.clone(),
            extra: Default::default(),
        };
        report.set_app_placement(self.app_placement.clone());
        report.set_apply(self.apply.clone());
        report
    }
}

fn write_report(path: &Path, report: &UpgradeCheckReport) -> io::Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_file_name(format!(
        ".{REPORT_FILE}.{}.{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let written = serde_json::to_writer(&mut file, report);
    let result = written.map_err(io::Error::from).and_then(|()| file.flush());
    drop(file);
    let result = result.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
