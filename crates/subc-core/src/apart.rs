//! Work that has to be finished once it has begun, in a process of its own. The
//! person's terminal, or the module whose shell runs the command, can end while
//! the service is stopped; the service has to start all the same. So the command
//! that the person sees asks the question and shows the result, and a second `ck`
//! does the work.
//!
//! The two talk through files in the install home. The first `ck` puts a request
//! there. The second one takes it by renaming it, so that exactly one of the two
//! decides whether the work begins, and leaves its answer beside it.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{
    de::{DeserializeOwned, IgnoredAny},
    Deserialize, Serialize,
};

use crate::{
    setup::write_update_metadata,
    stack::host::{self, ProcessReading},
};

const REQUESTED: &str = "requested";
const TAKEN: &str = "taken";
const ANSWER: &str = "answer";
const STEP: &str = "step";
/// Files that nobody took or read, because a process was ended.
const OLD: Duration = Duration::from_secs(60 * 60);
#[cfg(target_os = "linux")]
const SCOPE_LIMIT: Duration = Duration::from_secs(3);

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

/// How far the second process is.
#[derive(Debug)]
pub(crate) enum Progress<A> {
    Working,
    Done(A),
    /// It ended without an answer.
    Ended {
        /// It had taken the request by then.
        began: bool,
    },
}

/// What a request says: who asks, and what the second process has to know.
#[derive(Deserialize, Serialize)]
struct Asked<N> {
    asker: Seen,
    note: N,
}

/// Whether `token` can stand in a file name.
pub(crate) fn is_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// The files of one request. The token in their names is the only thing that the
/// second process gets from the first.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    root: PathBuf,
    /// How the files' names begin. It says what is asked for.
    prefix: &'static str,
    token: String,
}

impl Request {
    fn file(&self, state: &str) -> PathBuf {
        self.root
            .join(format!("{}{}.{state}", self.prefix, self.token))
    }

    pub(crate) fn create(
        root: &Path,
        prefix: &'static str,
        note: &impl Serialize,
    ) -> Result<Self, String> {
        forget_old(root, prefix);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let request = Self {
            root: root.to_owned(),
            prefix,
            token: format!("{:x}-{nanos:x}", std::process::id()),
        };
        let asked = Asked {
            asker: Seen::new(std::process::id()),
            note,
        };
        let asked = serde_json::to_vec(&asked).map_err(|error| error.to_string())?;
        write_update_metadata(&request.file(REQUESTED), &asked)?;
        Ok(request)
    }

    /// The request with `token` that another process made.
    pub(crate) fn of(root: &Path, prefix: &'static str, token: &str) -> Self {
        Self {
            root: root.to_owned(),
            prefix,
            token: token.to_owned(),
        }
    }

    /// Start `ck` with `args`, to which `for_token` adds the token, as a process
    /// of its own.
    pub(crate) fn start(
        &self,
        ck: &Path,
        for_token: impl FnOnce(&str) -> Vec<OsString>,
    ) -> Result<Seen, String> {
        subc_os::spawn_detached(ck, &for_token(&self.token))
            .map(Seen::new)
            .map_err(|error| {
                self.remove();
                error.to_string()
            })
    }

    /// Look once whether `worker` has finished.
    pub(crate) fn look<A: DeserializeOwned>(&self, worker: Seen) -> Progress<A> {
        // Look before reading: what an ended process wrote is all there then.
        let ended = worker.ended();
        let answer = fs::read(self.file(ANSWER))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if let Some(answer) = answer {
            self.remove();
            return Progress::Done(answer);
        }
        if !ended {
            return Progress::Working;
        }
        let began = self.file(TAKEN).exists();
        self.remove();
        Progress::Ended { began }
    }

    /// Nobody waits any longer. Returns whether the work goes on; otherwise it
    /// hasn't begun, and doesn't begin any more.
    pub(crate) fn let_go(&self) -> bool {
        fs::remove_file(self.file(REQUESTED)).is_err()
    }

    /// Take the request, if it still waits, and return its note.
    pub(crate) fn take<N: DeserializeOwned>(&self) -> Option<N> {
        self.claim().map(|asked: Asked<N>| asked.note)
    }

    /// Take a request made by an installer, but don't return it for work until
    /// the exact process that made it is gone. If that process removed the
    /// request before, it ended by itself and there is nothing to do.
    pub(crate) fn take_after_asker<N: DeserializeOwned>(&self) -> Option<N> {
        let asked = self.claim::<N>()?;
        let known = asked.asker.pid != 0 && asked.asker.start.is_some_and(|start| start != 0);
        if known {
            while !asked.asker.ended() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let wanted = self.file(TAKEN).exists();
        self.remove();
        (known && wanted).then_some(asked.note)
    }

    fn claim<N: DeserializeOwned>(&self) -> Option<Asked<N>> {
        fs::rename(self.file(REQUESTED), self.file(TAKEN)).ok()?;
        let asked = self.asked::<N>();
        if asked.is_none() {
            // Whoever asked finds that the work ended before it began.
            self.remove();
        }
        asked
    }

    fn asked<N: DeserializeOwned>(&self) -> Option<Asked<N>> {
        serde_json::from_slice(&fs::read(self.file(TAKEN)).ok()?).ok()
    }

    /// Leave the current step for the waiting process without changing the answer.
    pub(crate) fn report_step(&self, step: &impl Serialize) {
        let bytes = serde_json::to_vec(step).expect("a step is plain data");
        if let Err(error) = write_update_metadata(&self.file(STEP), &bytes) {
            tracing::debug!(%error, "could not leave progress for the waiting process");
        }
    }

    pub(crate) fn step<S: DeserializeOwned>(&self) -> Option<S> {
        serde_json::from_slice(&fs::read(self.file(STEP)).ok()?).ok()
    }

    /// Leave the answer for the process that asked. Returns whether that process
    /// is still there.
    pub(crate) fn answer(&self, answer: &impl Serialize) -> bool {
        let gone = self
            .asked::<IgnoredAny>()
            .is_some_and(|asked| asked.asker.ended());
        let bytes = serde_json::to_vec(answer).expect("an answer is plain data");
        if !gone {
            match write_update_metadata(&self.file(ANSWER), &bytes) {
                Ok(()) => return true,
                Err(error) => tracing::debug!(%error, "could not leave an answer"),
            }
        }
        self.remove();
        false
    }

    pub(crate) fn remove(&self) {
        for state in [REQUESTED, TAKEN, ANSWER, STEP] {
            let _ = fs::remove_file(self.file(state));
        }
    }
}

fn forget_old(root: &Path, prefix: &str) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(prefix);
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

/// systemd ends every process in the control group of the service `unit` with the
/// service, also this one if a module started it. A scope of its own takes it out.
/// `work` stands in the name of the scope. The error is why the work can't begin.
#[cfg(target_os = "linux")]
pub(crate) fn leave_service_group(unit: &str, work: &str) -> Result<(), String> {
    let scope = format!("cortexkit-{work}-{}.scope", std::process::id());
    if let Err(error) = subc_os::user_scope::enter(&scope, SCOPE_LIMIT) {
        tracing::debug!(%error, "could not enter an own scope");
    }
    match fs::read_to_string("/proc/self/cgroup") {
        Ok(groups) if is_in_unit(&groups, unit) => {
            Err("this command runs inside CortexKit and would end with it".into())
        }
        Ok(_) => Ok(()),
        // Without control groups, nothing is ended by them.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "couldn't tell whether this command would end with CortexKit: {error}"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn leave_service_group(_: &str, _: &str) -> Result<(), String> {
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

    fn asked_for(root: &Path) -> Request {
        Request::create(root, "some-work-", &"a note").unwrap()
    }

    fn take(request: &Request) -> bool {
        let note = request.take::<String>();
        assert!(note.as_ref().is_none_or(|note| note == "a note"));
        note.is_some()
    }

    fn files(root: &Path) -> usize {
        fs::read_dir(root).unwrap().count()
    }

    #[test]
    fn a_request_is_taken_once_or_withdrawn() {
        let root = ScratchDir::new("restart-request");
        let request = asked_for(&root);
        assert!(is_token(&request.token));
        assert!(!request.let_go(), "nobody had taken it");
        assert!(!take(&request), "it was withdrawn");
        assert_eq!(files(&root), 0);

        let request = asked_for(&root);
        assert!(take(&request));
        assert!(!take(&request));
        assert!(request.let_go(), "the restart goes on");
    }

    #[test]
    fn the_answer_is_read_once_and_leaves_no_files() {
        let root = ScratchDir::new("restart-answer");
        let request = asked_for(&root);
        assert!(take(&request));
        let me = Seen::new(std::process::id());
        assert!(matches!(request.look::<String>(me), Progress::Working));
        assert!(request.answer(&"done"));
        // The other process may have ended by then.
        let Progress::Done(read) = request.look::<String>(nobody()) else {
            panic!("the answer is there");
        };
        assert_eq!(read, "done");
        assert_eq!(files(&root), 0);

        // Whoever asked has gone.
        let request = asked_for(&root);
        assert!(take(&request));
        let asked = Asked {
            asker: nobody(),
            note: "a note",
        };
        fs::write(request.file(TAKEN), serde_json::to_vec(&asked).unwrap()).unwrap();
        assert!(!request.answer(&"done"));
        assert_eq!(files(&root), 0);
    }

    #[test]
    fn a_worker_that_ends_without_an_answer_is_not_waited_for() {
        let root = ScratchDir::new("restart-no-answer");
        for began in [false, true] {
            let request = asked_for(&root);
            assert_eq!(began && take(&request), began);
            let Progress::Ended { began: said } = request.look::<String>(nobody()) else {
                panic!("the process is gone");
            };
            assert_eq!(said, began);
            assert_eq!(files(&root), 0);
        }
    }

    #[test]
    fn work_whose_process_cannot_start_is_not_asked_for_any_more() {
        let root = ScratchDir::new("apart-no-program");
        let request = asked_for(&root);
        let started = request.start(&root.join("no-such-ck"), |token| vec![token.into()]);
        assert!(started.is_err());
        assert_eq!(files(&root), 0);
        assert!(!take(&request));
    }

    #[test]
    fn a_token_cannot_name_another_folder() {
        for token in ["", "../1", "1/2", "g", &"a".repeat(65)] {
            assert!(!is_token(token), "{token:?}");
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
