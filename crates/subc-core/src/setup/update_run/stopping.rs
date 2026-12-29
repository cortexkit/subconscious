//! The decision to stop and the first change use the same lock, including
//! when the two commands are in different processes.

use super::{
    at, create_private, lock_decisions, lock_starts, records, sync_parent, Refusal, UpdateRun,
};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use subc_control::{UpdateRunResult, UpdateRunState};

pub const STOPPED_SENTENCE: &str = "The update was stopped. Nothing was changed.";
const FINISHING: &str = "The stop was accepted. The update is still finishing.";
const WAIT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(100);

const OPEN: u8 = b'O';
const CLOSED: u8 = b'C';
const STOP: u8 = b'S';

pub(super) fn decision_path(root: &Path, id: &str) -> PathBuf {
    records::stop_file(root, id)
}

pub(super) fn initialize(root: &Path, id: &str, can_stop: bool) -> Result<(), String> {
    let path = decision_path(root, id);
    let mut file = create_private(&path).map_err(|error| at(&path, error))?;
    let state = if can_stop { OPEN } else { CLOSED };
    file.write_all(&[state]).map_err(|error| at(&path, error))?;
    file.sync_all().map_err(|error| at(&path, error))?;
    sync_parent(&path)
}

fn decision(path: &Path) -> Result<u8, String> {
    match fs::read(path) {
        Ok(bytes) => match bytes.as_slice() {
            [state @ (OPEN | CLOSED | STOP)] => Ok(*state),
            _ => Err(at(path, "invalid update stop decision")),
        },
        // A run from an older version does not accept a stop.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CLOSED),
        Err(error) => Err(at(path, error)),
    }
}

/// No truncate: a reader polling the decision must never see an empty file.
fn decide(path: &Path, state: u8) -> Result<(), String> {
    let error = |error| at(path, error);
    let mut file = OpenOptions::new().write(true).open(path).map_err(error)?;
    file.write_all(&[state]).map_err(error)?;
    file.sync_all().map_err(error)
}

impl UpdateRun {
    fn decision_path(&self) -> PathBuf {
        self.0.path.with_extension("stop")
    }

    pub fn stop_requested(&self) -> bool {
        decision(&self.decision_path()) == Ok(STOP)
    }

    pub fn check_stop(&self) -> Result<(), String> {
        if self.stop_requested() {
            return Err(STOPPED_SENTENCE.into());
        }
        Ok(())
    }

    pub async fn until_stopped(run: Option<&Self>) {
        let Some(run) = run else {
            return std::future::pending().await;
        };
        while !run.stop_requested() {
            tokio::time::sleep(POLL).await;
        }
    }

    /// Publish that the stop point has passed before letting a mutation proceed.
    /// If this fails, the caller must not make the change.
    pub fn before_change(&self) -> Result<(), String> {
        let _lock = lock_starts(self.0.path.parent().expect("run folder"))?;
        let path = self.decision_path();
        let old = decision(&path)?;
        if old == STOP {
            return Err(STOPPED_SENTENCE.into());
        }
        if !self.state().started {
            self.start(None, None);
        }
        let mut state = self.state();
        if state.seq == 0 {
            return Err(at(&self.0.path, "could not record the start of the update"));
        }
        if old == CLOSED && !state.can_stop {
            return Ok(());
        }
        state.can_stop = false;
        if !state.write("can_stop", json!({})) {
            state.can_stop = true;
            return Err(at(&self.0.path, "could not record the update stop point"));
        }
        state
            .file
            .sync_all()
            .map_err(|error| at(&self.0.path, error))?;
        decide(&path, CLOSED)
    }
}

/// Make the stop decision without waiting for the run, under the same lock
/// that guards publication of the boundary and of the final result.
#[cfg(test)]
pub(crate) fn request(root: &Path, id: &str) -> Result<Result<(), Refusal>, String> {
    request_until(root, id, Instant::now() + WAIT)
}

fn request_until(root: &Path, id: &str, deadline: Instant) -> Result<Result<(), Refusal>, String> {
    if !records::is_run_id(id) || !records::folder(root).exists() {
        return Ok(Err(Refusal::RunNotFound));
    }
    let _lock = lock_decisions(&records::folder(root), deadline)?;
    let Some(seen) = records::read(root, id)? else {
        return Ok(Err(Refusal::RunNotFound));
    };
    let path = decision_path(root, id);
    let old = decision(&path)?;
    if old == STOP || seen.run.result == Some(UpdateRunResult::Stopped) {
        return Ok(Ok(()));
    }
    if seen.run.state != UpdateRunState::Running {
        return Ok(Err(Refusal::AlreadyEnded));
    }
    if old == CLOSED {
        return Ok(Err(Refusal::TooLate));
    }
    decide(&path, STOP)?;
    Ok(Ok(()))
}

pub fn stop_run(
    root: Option<&Path>,
    id: &str,
    json: bool,
    out: &mut impl Write,
) -> Result<i32, String> {
    let deadline = Instant::now() + WAIT;
    let refusal = match root {
        Some(root) => request_until(root, id, deadline)?,
        None => Err(Refusal::RunNotFound),
    };
    let (answer, sentence, code) = if let Err(refusal) = refusal {
        let (code, sentence) = refusal.words();
        let mut answer =
            json!({"stopped": false, "run_id": id, "code": code, "sentence": sentence});
        if let Some(cause) = refusal.cause() {
            answer["causes"] = Value::Array(vec![cause.to_json_value()]);
        }
        (answer, sentence, 2)
    } else if wait_for_stop(root.expect("accepted on an installation"), id, deadline)? {
        (
            json!({"stopped": true, "run_id": id}),
            STOPPED_SENTENCE.into(),
            0,
        )
    } else {
        (
            json!({"stopped": false, "accepted": true, "run_id": id, "sentence": FINISHING}),
            FINISHING.into(),
            2,
        )
    };
    if json {
        writeln!(out, "{}", super::sorted(answer))
    } else {
        writeln!(out, "{sentence}")
    }
    .map_err(|error| error.to_string())?;
    Ok(code)
}

fn wait_for_stop(root: &Path, id: &str, deadline: Instant) -> Result<bool, String> {
    let Some(file) = records::open(root, id)? else {
        return Ok(false);
    };
    while subc_os::is_readable_lock_held(&file).map_err(|error| error.to_string())? {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(POLL);
    }
    Ok(records::read(root, id)?
        .is_some_and(|seen| seen.run.result == Some(UpdateRunResult::Stopped)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setup::update_run::{Begin, Outcome};
    use cortexkit_test_support::ScratchDir;
    use std::sync::mpsc;

    fn begin(root: &Path) -> UpdateRun {
        let Begin::Started(run) = UpdateRun::begin_stoppable(root).unwrap() else {
            panic!("a new run")
        };
        run.start(None, None);
        run
    }

    #[test]
    fn update_stop_and_first_change_both_wait_for_the_decision_lock() {
        for stopping in [true, false] {
            let root = ScratchDir::new("update-stop-lock");
            let run = begin(&root);
            let locked = lock_starts(&records::folder(&root)).unwrap();
            thread::scope(|scope| {
                let (ready, entered) = mpsc::channel();
                let (done, answered) = mpsc::channel();
                let root = root.path();
                let run = &run;
                scope.spawn(move || {
                    ready.send(()).unwrap();
                    if stopping {
                        assert_eq!(request(root, run.id()).unwrap(), Ok(()));
                    } else {
                        run.before_change().unwrap();
                    }
                    let _ = done.send(());
                });
                entered.recv().unwrap();
                let early = answered.recv_timeout(Duration::from_millis(250));
                drop(locked);
                assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
                answered.recv().unwrap();
            });
        }
    }

    #[test]
    fn update_stop_cannot_win_after_the_first_change() {
        let root = ScratchDir::new("update-stop-too-late");
        let run = begin(&root);
        run.before_change().unwrap();
        fs::write(root.join("installed"), b"new").unwrap();
        assert_eq!(request(&root, run.id()).unwrap(), Err(Refusal::TooLate));
        run.end(&Outcome::new(0, UpdateRunResult::Updated));
        assert_eq!(
            records::read(&root, run.id()).unwrap().unwrap().run.result,
            Some(UpdateRunResult::Updated)
        );
        assert_eq!(
            request(&root, run.id()).unwrap(),
            Err(Refusal::AlreadyEnded)
        );
    }

    #[test]
    fn update_can_stop_is_false_before_the_first_change_is_visible() {
        let root = ScratchDir::new("update-can-stop");
        let run = begin(&root);
        let observe = || {
            records::read(&root, run.id())
                .unwrap()
                .unwrap()
                .run
                .can_stop
        };
        assert!(observe());
        run.before_change().unwrap();
        fs::write(root.join("installed"), b"new").unwrap();
        assert!(!observe());
        let stream = fs::read_to_string(records::file(&root, run.id())).unwrap();
        let rows: Vec<Value> = stream
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["can_stop"], true);
        assert_eq!(rows[1]["type"], "can_stop");
        assert_eq!(rows[1]["can_stop"], false);
    }

    #[test]
    fn update_stop_for_another_run_id_leaves_the_running_update_alone() {
        let root = ScratchDir::new("update-stop-another-id");
        let first = begin(&root);
        let ended = first.id().to_owned();
        first.up_to_date(None);
        drop(first);
        let now = begin(&root);
        assert_eq!(request(&root, &ended).unwrap(), Err(Refusal::AlreadyEnded));
        assert_eq!(
            request(&root, "20210101T000000Z-abcd").unwrap(),
            Err(Refusal::RunNotFound)
        );
        assert!(!now.stop_requested());
        now.before_change().unwrap();
    }

    #[test]
    fn update_stop_is_not_offered_at_the_start_of_recovery() {
        use crate::setup::install_journal::Journal;

        let root = ScratchDir::new("update-stop-recovery");
        let journal = Journal::create(&root.join("installer-manifest.json")).unwrap();
        drop(journal);
        let run = begin(&root);
        assert!(
            !records::read(&root, run.id())
                .unwrap()
                .unwrap()
                .run
                .can_stop
        );
        assert_eq!(request(&root, run.id()).unwrap(), Err(Refusal::TooLate));
    }
}
