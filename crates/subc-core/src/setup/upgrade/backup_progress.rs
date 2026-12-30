use std::{
    path::Path,
    sync::{mpsc, Mutex},
    thread,
    time::{Duration, Instant},
};

use crate::{
    setup::{update_run::UpdateRun, Component},
    window::upgrade_recording::backup_file_bytes,
};

const INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub struct BackupProgress {
    pub component: Option<Component>,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub elapsed_ms: Option<u64>,
}

pub(super) struct Reporter<'a> {
    total: u64,
    started: Instant,
    run: Option<&'a UpdateRun>,
    state: Mutex<State<'a>>,
}

struct State<'a> {
    done: u64,
    shown: (Option<Component>, u64),
    last: Instant,
    output: Box<dyn FnMut(BackupProgress) + Send + 'a>,
}

impl<'a> Reporter<'a> {
    pub(super) fn new(
        total: u64,
        component: Option<Component>,
        run: Option<&'a UpdateRun>,
        output: impl FnMut(BackupProgress) + Send + 'a,
    ) -> Self {
        let started = Instant::now();
        let mut state = State {
            done: 0,
            shown: (component, 0),
            last: started,
            output: Box::new(output),
        };
        report(run, &mut state, component, total, None);
        Self {
            total,
            started,
            run,
            state: Mutex::new(state),
        }
    }

    pub(super) fn item(&self, component: Option<Component>, bytes: u64) -> FileProgress<'_, 'a> {
        let base = self.state.lock().unwrap().done;
        self.update(component, base);
        FileProgress {
            reporter: self,
            component,
            base,
            bytes,
        }
    }

    fn update(&self, component: Option<Component>, done: u64) {
        let mut state = self.state.lock().unwrap();
        state.done = state.done.max(done.min(self.total));
        let shown = (component, state.done);
        if state.last.elapsed() >= INTERVAL && state.shown != shown {
            state.last = Instant::now();
            state.shown = shown;
            report(self.run, &mut state, component, self.total, None);
        }
    }

    pub(super) fn complete(self) {
        let mut state = self.state.into_inner().unwrap();
        state.done = self.total;
        let elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        report(self.run, &mut state, None, self.total, Some(elapsed_ms));
    }
}

fn report(
    run: Option<&UpdateRun>,
    state: &mut State<'_>,
    component: Option<Component>,
    total_bytes: u64,
    elapsed_ms: Option<u64>,
) {
    let progress = BackupProgress {
        component,
        done_bytes: state.done,
        total_bytes,
        elapsed_ms,
    };
    if let Some(run) = run {
        run.backup_progress(progress);
    }
    (state.output)(progress);
}

pub(crate) struct FileProgress<'a, 'b> {
    reporter: &'a Reporter<'b>,
    component: Option<Component>,
    base: u64,
    bytes: u64,
}

impl FileProgress<'_, '_> {
    fn copied(&self, bytes: u64) {
        // A growing source must not take over the budget of the next copy.
        let done = self.base.saturating_add(bytes.min(self.bytes));
        self.reporter.update(self.component, done);
    }

    pub(super) fn complete(self) {
        self.copied(self.bytes);
    }

    /// Sample the private output while a copy runs. This also covers SQLite and
    /// the platform bundle copier, which do not report the bytes they write.
    pub(crate) fn watch<T>(progress: Option<&Self>, path: &Path, copy: impl FnOnce() -> T) -> T {
        let Some(progress) = progress.filter(|progress| progress.bytes > 0) else {
            return copy();
        };
        thread::scope(|scope| {
            let (finished, wait) = mpsc::channel::<()>();
            let _ = thread::Builder::new().spawn_scoped(scope, move || {
                while wait.recv_timeout(INTERVAL) == Err(mpsc::RecvTimeoutError::Timeout) {
                    if let Ok(bytes) = backup_file_bytes(path) {
                        progress.copied(bytes);
                    }
                }
            });
            let result = copy();
            drop(finished);
            result
        })
    }
}

pub(super) fn component_for_module(module: &str) -> Option<Component> {
    Component::ALL
        .into_iter()
        .find(|component| component.module_id() == Some(module))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_progress_counts_each_copy_up_to_its_planned_size() {
        let mut seen = Vec::new();
        let reporter = Reporter::new(10, Some(Component::Core), None, |progress| {
            seen.push((
                progress.done_bytes,
                progress.total_bytes,
                progress.component,
            ));
        });
        let ready = || reporter.state.lock().unwrap().last -= INTERVAL;
        let first = reporter.item(Some(Component::Core), 4);
        ready();
        first.copied(3);
        ready();
        first.copied(40);
        first.complete();
        let second = reporter.item(Some(Component::Claustrum), 6);
        ready();
        second.copied(2);
        second.complete();
        reporter.complete();
        assert_eq!(
            seen,
            [
                (0, 10, Some(Component::Core)),
                (3, 10, Some(Component::Core)),
                (4, 10, Some(Component::Core)),
                (6, 10, Some(Component::Claustrum)),
                (10, 10, None),
            ]
        );
    }
}
