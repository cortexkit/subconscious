//! Owns the update check schedule and the snapshots shared by status and watch.

mod child;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use subc_control::{
    UpdatesRefresh, UpdatesStatus, UpdatesStatusReply, UpgradeCheckApp, UpgradeCheckIndex,
    UpgradeCheckIndexState, UpgradeCheckReport, UpgradeCheckSchema, UpgradeCheckUnmanaged,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::{self, Instant};
use tracing::warn;

pub(crate) use child::resolve_ck_path;
use child::{run_check, CheckFailure};

const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const WATCH_CAPACITY: usize = 4;
const REPORT_FILE: &str = "updates-report.json";

pub(crate) struct Updates {
    ck: Option<PathBuf>,
    run_dir: Option<PathBuf>,
    wall_now_ms: fn() -> u64,
    state: Mutex<State>,
    wake: Notify,
}

struct State {
    phase: Phase,
    status: Arc<UpdatesStatus>,
    subscribers: Vec<mpsc::Sender<Arc<UpdatesStatus>>>,
}

enum Phase {
    Pending,
    Running,
    Idle { ended: Instant },
    Disabled,
}

impl State {
    fn publish(&mut self, status: UpdatesStatus) -> Arc<UpdatesStatus> {
        self.status = Arc::new(status);
        // Dropping a full sender lets its reader drain the queued changes
        // before reporting lag. No subscriber I/O runs under this lock.
        self.subscribers
            .retain(|sender| sender.try_send(Arc::clone(&self.status)).is_ok());
        Arc::clone(&self.status)
    }

    fn begin(&mut self) {
        self.phase = Phase::Running;
        if !self.status.refreshing {
            self.publish(UpdatesStatus::new(self.status.report.clone(), true));
        }
    }
}

impl Updates {
    pub(crate) fn new(
        ck: Option<PathBuf>,
        run_dir: Option<PathBuf>,
        wall_now_ms: fn() -> u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            ck,
            run_dir,
            wall_now_ms,
            state: Mutex::new(State {
                phase: Phase::Pending,
                status: Arc::new(UpdatesStatus::new(None, true)),
                subscribers: Vec::new(),
            }),
            wake: Notify::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> UpdatesStatus {
        self.status(false).status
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

    fn request_refresh(&self, state: &mut State) -> UpdatesRefresh {
        match state.phase {
            Phase::Pending | Phase::Disabled => UpdatesRefresh::Pending,
            Phase::Running => UpdatesRefresh::Running,
            Phase::Idle { ended } if ended.elapsed() < REFRESH_INTERVAL => {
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
        let Some(run_dir) = &self.run_dir else {
            let mut state = self.state.lock().unwrap();
            state.phase = Phase::Disabled;
            state.publish(UpdatesStatus::new(None, false));
            return None;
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
        loop {
            if stopped.try_recv() != Err(oneshot::error::TryRecvError::Empty) {
                return;
            }
            let next_check = {
                let mut state = self.state.lock().unwrap();
                match state.phase {
                    Phase::Idle { ended } if ended.elapsed() < CHECK_INTERVAL => {
                        Some(ended + CHECK_INTERVAL)
                    }
                    _ => {
                        state.begin();
                        None
                    }
                }
            };
            if let Some(deadline) = next_check {
                tokio::select! {
                    _ = &mut stopped => return,
                    _ = self.wake.notified() => {},
                    _ = time::sleep_until(deadline) => {},
                }
                continue;
            }

            let Some(result) = run_check(self.ck.as_deref(), &connection_file, &mut stopped).await
            else {
                return;
            };
            let ended = Instant::now();
            let report = match result {
                Ok(report) => {
                    observations.app.clone_from(&report.app);
                    observations.unmanaged.clone_from(&report.unmanaged);
                    report
                }
                Err(failure) => observations.failure_report(failure, (self.wall_now_ms)()),
            };
            let status = {
                let mut state = self.state.lock().unwrap();
                state.phase = Phase::Idle { ended };
                state.publish(UpdatesStatus::new(Some(report), false))
            };
            let path = report_file.clone();
            match tokio::task::spawn_blocking(move || {
                write_report(
                    &path,
                    status.report.as_ref().expect("finished check has a report"),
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
    unmanaged: Vec<UpgradeCheckUnmanaged>,
}

impl Observations {
    fn failure_report(&self, failure: CheckFailure, checked_at_ms: u64) -> UpgradeCheckReport {
        UpgradeCheckReport {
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
        }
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
