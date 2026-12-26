use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use tokio::sync::mpsc;
use tokio::sync::oneshot;

use super::DaemonMarker;
use super::{JournalEntry, RETENTION};
use crate::line_file::LineFile;

const CAPACITY: usize = 64;
const STALL_BUDGET: Duration = Duration::from_secs(5);

enum Job {
    Append(JournalEntry),
    Marker(DaemonMarker),
    Flush(oneshot::Sender<Result<(), String>>),
}

pub(super) enum FlushError {
    MarkerWriteFailed(String),
    WriterStopped,
    TimedOut,
}

struct Progress {
    pending: usize,
    since: Instant,
    sequence: u64,
}

#[derive(Default)]
struct Failures(AtomicU64);

impl Failures {
    fn count(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) struct JournalWriter {
    send: mpsc::Sender<Job>,
    // Ordinary records cannot fill the slot reserved for the shutdown marker.
    marker: Mutex<Option<mpsc::OwnedPermit<Job>>>,
    progress: Arc<Mutex<Progress>>,
    failures: Arc<Failures>,
}

impl JournalWriter {
    pub(super) fn open(path: PathBuf, file_gate: Arc<Mutex<()>>) -> Self {
        let (send, mut receive) = mpsc::channel(CAPACITY + 1);
        let marker = Mutex::new(Some(send.clone().try_reserve_owned().expect("empty queue")));
        let progress = Arc::new(Mutex::new(Progress {
            pending: 1,
            since: Instant::now(),
            sequence: 0,
        }));
        let failures = Arc::new(Failures::default());
        let writer_progress = progress.clone();
        let writer_failures = failures.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("terminal-journal".into())
            .spawn(move || {
                subc_os::protect_current_thread().expect("protect terminal journal writer thread");
                let started = Instant::now();
                let now_ms = || started.elapsed().as_millis() as u64;
                let mut file = {
                    let _files = file_gate.lock().unwrap_or_else(|p| p.into_inner());
                    LineFile::open("terminal journal", path, RETENTION, now_ms())
                };
                complete(&writer_progress);
                // There is one marker per writer. Keep its failure for later
                // checkpoints even if a subsequent exit can be written again.
                let mut marker_error: Option<String> = None;
                while let Some(job) = receive.blocking_recv() {
                    let (what, line, is_marker) = match job {
                        Job::Append(entry) => {
                            let line = serde_json::to_vec(&entry);
                            (entry.module_id, line, false)
                        }
                        Job::Marker(marker) => {
                            ("daemon_shutdown".into(), serde_json::to_vec(&marker), true)
                        }
                        Job::Flush(ack) => {
                            let _ = ack.send(marker_error.clone().map_or(Ok(()), Err));
                            continue;
                        }
                    };
                    let result = line.map_err(io::Error::other).and_then(|line| {
                        let _files = file_gate.lock().unwrap_or_else(|p| p.into_inner());
                        file.ensure_open(now_ms())?;
                        file.write(&line)
                    });
                    if let Err(error) = result {
                        if is_marker {
                            marker_error = Some(error.to_string());
                        }
                        writer_failures.count();
                        file.lose(&what, &error);
                    }
                    complete(&writer_progress);
                }
            })
        {
            complete(&progress);
            tracing::warn!(%error, "could not start the terminal journal writer");
        }
        Self {
            send,
            marker,
            progress,
            failures,
        }
    }

    pub(super) fn append(&self, mut entry: JournalEntry) {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        entry.sequence = progress.sequence + 1;
        if Self::stalled(&progress) || self.send.try_send(Job::Append(entry)).is_err() {
            self.failures.count();
        } else {
            progress.sequence += 1;
            Self::submitted(&mut progress);
        }
    }

    pub(super) fn sequence(&self) -> u64 {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .sequence
    }

    pub(super) fn stamp_shutdown(&self, marker: DaemonMarker) {
        if let Some(permit) = self.marker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
            if self.send.is_closed() {
                self.failures.count();
            } else {
                permit.send(Job::Marker(marker));
                Self::submitted(&mut progress);
            }
        }
    }

    fn submitted(progress: &mut Progress) {
        if progress.pending == 0 {
            progress.since = Instant::now();
        }
        progress.pending += 1;
    }

    fn stalled(progress: &Progress) -> bool {
        progress.pending != 0 && progress.since.elapsed() > STALL_BUDGET
    }

    pub(super) fn is_stalled(&self) -> bool {
        Self::stalled(&self.progress.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub(super) fn failures(&self) -> u64 {
        self.failures.0.load(Ordering::Relaxed)
    }

    /// Wait for one FIFO checkpoint, not for the thread to exit. Exits
    /// observed during teardown can still be queued after a checkpoint.
    pub(super) async fn flush(&self, budget: Duration) -> Result<(), FlushError> {
        let (ack, result) = oneshot::channel();
        tokio::time::timeout(budget, async {
            self.send
                .send(Job::Flush(ack))
                .await
                .map_err(|_| FlushError::WriterStopped)?;
            result
                .await
                .map_err(|_| FlushError::WriterStopped)?
                .map_err(FlushError::MarkerWriteFailed)
        })
        .await
        .map_err(|_| FlushError::TimedOut)?
    }

    #[cfg(test)]
    pub(super) fn flush_for_test(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.progress.lock().unwrap().pending != 0 {
            assert!(Instant::now() < deadline, "journal writer failed to flush");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(test)]
    pub(super) fn age_pending_for_test(&self) {
        let mut progress = self.progress.lock().unwrap();
        assert!(progress.pending != 0);
        progress.since = Instant::now() - STALL_BUDGET - Duration::from_millis(1);
    }
}

fn complete(progress: &Mutex<Progress>) {
    let mut progress = progress.lock().unwrap_or_else(|p| p.into_inner());
    progress.pending -= 1;
    progress.since = Instant::now();
}
