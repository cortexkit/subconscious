//! `ck stack restart` in a process of its own. The person's terminal, or the
//! module whose shell runs the command, can end between the stop and the start;
//! the service has to start all the same. So the command that the person sees
//! asks the question and shows the result, and a second `ck` does the work.
//!
//! The two talk through files in the install home. The first `ck` puts a request
//! there. The second one takes it by renaming it, so that exactly one of the two
//! decides whether the restart begins, and leaves its answer beside it.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{
    host::{self, ProcessReading},
    RealClock, Stack, StackResult, SystemCommandRunner, SystemPresence, WindowCheck,
};
use crate::setup::write_update_metadata;

const PREFIX: &str = "stack-restart-";
const REQUESTED: &str = "requested";
const TAKEN: &str = "taken";
const ANSWER: &str = "answer";
/// Files that nobody took or read, because a process was ended.
const OLD: Duration = Duration::from_secs(60 * 60);
#[cfg(target_os = "linux")]
const SCOPE_LIMIT: Duration = Duration::from_secs(3);

/// What the restart came to, ready to print.
#[derive(Debug, Deserialize, Serialize)]
pub struct RestartAnswer {
    pub result: serde_json::Value,
    pub text: String,
    pub exit: u8,
}

impl From<&StackResult> for RestartAnswer {
    fn from(result: &StackResult) -> Self {
        Self {
            result: serde_json::to_value(result).expect("a stack result is plain data"),
            text: result.human_restart(),
            exit: result.exit,
        }
    }
}

/// How far the second process is.
#[derive(Debug)]
pub enum RestartProgress {
    Working,
    Done(RestartAnswer),
}

/// A process that can't be mistaken for a later one with the same id.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Seen {
    pid: u32,
    /// `None` if it was gone or couldn't be read.
    start: Option<u64>,
}

impl Seen {
    fn new(pid: u32) -> Self {
        let start = match host::process(pid) {
            ProcessReading::Alive(start) => Some(start),
            _ => None,
        };
        Self { pid, start }
    }

    fn ended(self) -> bool {
        match (host::process(self.pid), self.start) {
            (ProcessReading::Gone, _) => true,
            (ProcessReading::Alive(now), Some(start)) => now != start,
            _ => false,
        }
    }
}

/// The files of one restart. The token in their names is the only thing that the
/// second process gets from the first.
#[derive(Clone, Debug)]
pub struct RestartRequest {
    root: PathBuf,
    token: String,
}

impl RestartRequest {
    fn file(&self, state: &str) -> PathBuf {
        self.root.join(format!("{PREFIX}{}.{state}", self.token))
    }

    /// Whether `token` can stand in a file name.
    pub fn is_token(token: &str) -> bool {
        !token.is_empty()
            && token.len() <= 64
            && token
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    }

    fn create(root: &Path) -> Result<Self, String> {
        forget_old(root);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let request = Self {
            root: root.to_owned(),
            token: format!("{:x}-{nanos:x}", std::process::id()),
        };
        let asker = serde_json::to_vec(&Seen::new(std::process::id()))
            .map_err(|error| error.to_string())?;
        write_update_metadata(&request.file(REQUESTED), &asker)?;
        Ok(request)
    }

    /// Start `ck` with `args`, to which `for_token` adds the token, as a process
    /// of its own.
    pub fn start(
        &self,
        ck: &Path,
        for_token: impl FnOnce(&str) -> Vec<OsString>,
    ) -> Result<Seen, RestartAnswer> {
        subc_os::spawn_detached(ck, &for_token(&self.token))
            .map(Seen::new)
            .map_err(|error| {
                self.remove();
                RestartAnswer::from(&StackResult::refused(format!(
                    "Nothing was done: the restart couldn't start: {error}."
                )))
            })
    }

    /// Look once whether `worker` has finished the restart.
    pub fn look(&self, worker: Seen) -> RestartProgress {
        // Look before reading: what an ended process wrote is all there then.
        let ended = worker.ended();
        let answer = fs::read(self.file(ANSWER))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if let Some(answer) = answer {
            self.remove();
            return RestartProgress::Done(answer);
        }
        if !ended {
            return RestartProgress::Working;
        }
        let began = self.file(TAKEN).exists();
        self.remove();
        RestartProgress::Done(RestartAnswer::from(&if began {
            StackResult {
                exit: 1,
                message: Some(
                    "The restart ended before it was finished. Run ck stack status to see whether CortexKit runs."
                        .into(),
                ),
                ..StackResult::default()
            }
        } else {
            StackResult::refused("Nothing was done: the restart ended before it began.")
        }))
    }

    /// Nobody waits any longer. Returns whether the restart goes on; otherwise it
    /// hasn't begun, and doesn't begin any more.
    pub fn let_go(&self) -> bool {
        fs::remove_file(self.file(REQUESTED)).is_err()
    }

    fn take(&self) -> bool {
        fs::rename(self.file(REQUESTED), self.file(TAKEN)).is_ok()
    }

    /// Leave the answer for the process that asked, if it is still there.
    fn answer(&self, answer: &RestartAnswer) {
        let asker = fs::read(self.file(TAKEN))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Seen>(&bytes).ok());
        let gone = asker.is_some_and(Seen::ended);
        let bytes = serde_json::to_vec(answer).expect("an answer is plain data");
        if !gone {
            match write_update_metadata(&self.file(ANSWER), &bytes) {
                Ok(()) => return,
                Err(error) => tracing::debug!(%error, "could not leave the answer of a restart"),
            }
        }
        self.remove();
    }

    fn remove(&self) {
        for state in [REQUESTED, TAKEN, ANSWER] {
            let _ = fs::remove_file(self.file(state));
        }
    }
}

fn forget_old(root: &Path) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(PREFIX);
        let old = || {
            entry
                .metadata()
                .and_then(|info| info.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > OLD))
        };
        if ours && old() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl Stack {
    /// Ask the person, and leave a request for the process that does the work.
    /// The error is what `ck` prints instead of a restart. Nothing was started
    /// then.
    pub fn request_restart(&self) -> Result<RestartRequest, RestartAnswer> {
        self.approve_restart(&mut SystemPresence, &mut SystemCommandRunner)
            .map_err(|refused| RestartAnswer::from(&*refused))?;
        self.leave_restart_request()
    }

    /// [`request_restart`](Self::request_restart) for a fixture, without the
    /// question.
    #[cfg(feature = "test-support")]
    pub fn request_restart_unasked(&self) -> Result<RestartRequest, RestartAnswer> {
        self.lock(super::RESTART_COMMAND)
            .map(drop)
            .map_err(|error| RestartAnswer::from(&StackResult::refused(error)))?;
        self.leave_restart_request()
    }

    fn leave_restart_request(&self) -> Result<RestartRequest, RestartAnswer> {
        RestartRequest::create(self.root()).map_err(|error| {
            RestartAnswer::from(&StackResult::refused(format!("Nothing was done: {error}.")))
        })
    }

    /// The process that does the work: restart CortexKit if the request with
    /// `token` still waits, and leave the answer for whoever made it.
    pub fn restart_for(
        &self,
        token: &str,
        timeout: Duration,
        window: impl FnOnce() -> WindowCheck,
    ) {
        let request = RestartRequest {
            root: self.root().to_owned(),
            token: token.to_owned(),
        };
        let apart = leave_service_group(self.platform.identifier());
        if !request.take() {
            return;
        }
        let result = match apart {
            Ok(()) => self.restart_locked(&mut SystemCommandRunner, |locked, runner| {
                match self.engine() {
                    Ok(mut host) => {
                        locked.restart_steps(&RealClock::new(), timeout, window, &mut host, runner)
                    }
                    Err(error) => StackResult::refused(error),
                }
            }),
            Err(refusal) => StackResult::refused(refusal),
        };
        request.answer(&RestartAnswer::from(&result));
    }
}

/// systemd ends every process in the service's control group with the service,
/// also this one if a module started it. A scope of its own takes it out.
#[cfg(target_os = "linux")]
fn leave_service_group(unit: &str) -> Result<(), String> {
    let scope = format!("cortexkit-restart-{}.scope", std::process::id());
    if let Err(error) = subc_os::user_scope::enter(&scope, SCOPE_LIMIT) {
        tracing::debug!(%error, "could not enter an own scope");
    }
    match fs::read_to_string("/proc/self/cgroup") {
        Ok(groups) if is_in_unit(&groups, unit) => Err(
            "Nothing was done: this command runs inside CortexKit and would end with it. Run ck stack restart in a terminal."
                .into(),
        ),
        Ok(_) => Ok(()),
        // Without control groups, nothing is ended by them.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Nothing was done: couldn't tell whether this command would end with CortexKit: {error}."
        )),
    }
}

#[cfg(not(target_os = "linux"))]
fn leave_service_group(_: &str) -> Result<(), String> {
    Ok(())
}

/// Whether a control group in the text of `/proc/<pid>/cgroup` belongs to `unit`.
#[cfg(any(target_os = "linux", test))]
fn is_in_unit(groups: &str, unit: &str) -> bool {
    groups.lines().any(|line| {
        line.splitn(3, ':')
            .nth(2)
            .is_some_and(|path| path.split('/').any(|name| name == unit))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    /// No process has this id: it is above every system's limit.
    fn nobody() -> Seen {
        Seen::new(i32::MAX as u32)
    }

    fn answer(text: &str) -> RestartAnswer {
        RestartAnswer {
            result: serde_json::json!({"exit": 0}),
            text: text.into(),
            exit: 0,
        }
    }

    fn files(root: &Path) -> usize {
        fs::read_dir(root).unwrap().count()
    }

    #[test]
    fn a_request_is_taken_once_or_withdrawn() {
        let root = ScratchDir::new("restart-request");
        let request = RestartRequest::create(&root).unwrap();
        assert!(RestartRequest::is_token(&request.token));
        assert!(!request.let_go(), "nobody had taken it");
        assert!(!request.take(), "it was withdrawn");
        assert_eq!(files(&root), 0);

        let request = RestartRequest::create(&root).unwrap();
        assert!(request.take());
        assert!(!request.take());
        assert!(request.let_go(), "the restart goes on");
    }

    #[test]
    fn the_answer_is_read_once_and_leaves_no_files() {
        let root = ScratchDir::new("restart-answer");
        let request = RestartRequest::create(&root).unwrap();
        assert!(request.take());
        let me = Seen::new(std::process::id());
        assert!(matches!(request.look(me), RestartProgress::Working));
        request.answer(&answer("Stack restarted."));
        // The other process may have ended by then.
        let RestartProgress::Done(read) = request.look(nobody()) else {
            panic!("the answer is there");
        };
        assert_eq!(read.text, "Stack restarted.");
        assert_eq!(files(&root), 0);

        // Whoever asked has gone.
        let request = RestartRequest::create(&root).unwrap();
        assert!(request.take());
        let nobody = serde_json::to_vec(&nobody()).unwrap();
        fs::write(request.file(TAKEN), nobody).unwrap();
        request.answer(&answer("Stack restarted."));
        assert_eq!(files(&root), 0);
    }

    #[test]
    fn a_worker_that_ends_without_an_answer_is_not_waited_for() {
        let root = ScratchDir::new("restart-no-answer");
        for began in [false, true] {
            let request = RestartRequest::create(&root).unwrap();
            assert_eq!(began && request.take(), began);
            let RestartProgress::Done(answer) = request.look(nobody()) else {
                panic!("the process is gone");
            };
            assert_eq!(answer.exit, if began { 1 } else { 2 });
            assert_eq!(answer.text.contains("Nothing was done"), !began);
            assert_eq!(files(&root), 0);
        }
    }

    #[test]
    fn a_token_cannot_name_another_folder() {
        for token in ["", "../1", "1/2", "g", &"a".repeat(65)] {
            assert!(!RestartRequest::is_token(token), "{token:?}");
        }
    }

    #[test]
    fn only_the_services_own_group_counts_as_inside() {
        const UNIT: &str = "cortexkit-subc.service";
        let user = "0::/user.slice/user-1000.slice/user@1000.service/app.slice";
        for (group, inside) in [
            (format!("{user}/{UNIT}\n"), true),
            (format!("{user}/{UNIT}/modules/aft\n"), true),
            (format!("1:name=systemd:/x/{UNIT}/aft\n0::/\n"), true),
            (format!("{user}/cortexkit-restart-12.scope\n"), false),
            (format!("{user}/other-{UNIT}\n"), false),
            (
                "0::/user.slice/user-1000.slice/session-3.scope\n".into(),
                false,
            ),
            (String::new(), false),
        ] {
            assert_eq!(is_in_unit(&group, UNIT), inside, "{group}");
        }
    }
}
