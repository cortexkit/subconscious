use std::{
    collections::HashMap,
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::recovery_key;
use crate::secret::Secret;
use cortexkit_restore::{
    answer::{self, Answer, MAX_LINE_BYTES},
    call::Call,
    manifest::How,
};

/// How much of a program's error output is kept.
const KEPT_ERRORS: usize = 4096;
/// How much of its answer is kept when that can't be used.
const KEPT_ANSWER: usize = 2048;

/// Why a program's answer can't be used, and what it said. Nobody but the
/// module's authors can do anything with it, so it only goes into the journal.
#[derive(Debug, Default, serde::Serialize)]
pub(super) struct BadAnswer {
    why: String,
    exit_code: Option<i32>,
    answer: String,
    errors: String,
    pub stopped: bool,
}

/// Call a module's program. It inherits what is open and not closed at an exec,
/// so a lock that the caller holds lasts until the last of its processes ends.
pub(super) async fn invoke(
    program: PathBuf,
    args: Vec<OsString>,
    settings: Vec<(String, String)>,
) -> Result<Answer, BadAnswer> {
    invoke_until(program, args, settings, std::future::pending()).await
}

/// What a part's program is told beyond [`PASSED_ON`]. The program of a running module
/// hands each call to that module, which answers only on the service with this
/// connection file. The others work on files. `None` if the path is no text.
pub(super) fn settings_for(how: How, connection: &Path) -> Option<Vec<(String, String)>> {
    if how == How::Running {
        recovery_key::for_service(Vec::new(), connection)
    } else {
        Some(Vec::new())
    }
}

/// [`invoke`] with `settings` in the program's environment, until `stop`.
pub(super) async fn invoke_until(
    program: PathBuf,
    args: Vec<OsString>,
    settings: Vec<(String, String)>,
    stop: impl std::future::Future<Output = ()>,
) -> Result<Answer, BadAnswer> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_stop = cancelled.clone();
    let mut work = tokio::task::spawn_blocking(move || {
        let limit = super::wait::command_limit();
        run_until(&program, &args, &settings, limit, &worker_stop)
    });
    let result = tokio::select! {
        result = &mut work => result,
        () = stop => {
            cancelled.store(true, Ordering::Relaxed);
            work.await
        }
    };
    result.unwrap_or_else(|error| {
        Err(BadAnswer {
            why: error.to_string(),
            ..BadAnswer::default()
        })
    })
}

fn run_until(
    program: &Path,
    args: &[OsString],
    settings: &[(String, String)],
    quiet: Duration,
    stop: &AtomicBool,
) -> Result<Answer, BadAnswer> {
    let mut bad = BadAnswer::default();
    let mut errors = None;
    match answer(program, args, settings, quiet, stop, &mut bad, &mut errors) {
        Ok(answer) => Ok(answer),
        Err(why) => {
            bad.why = why;
            bad.errors = errors.map(last_errors).unwrap_or_default();
            Err(bad)
        }
    }
}

/// The program's processes have ended by now. One that left its group could still
/// hold the pipe, so this doesn't wait long.
fn last_errors(reader: JoinHandle<Vec<u8>>) -> String {
    let started = Instant::now();
    while !reader.is_finished() && started.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(5));
    }
    if !reader.is_finished() {
        return String::new();
    }
    String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned()
}

fn keep_errors(mut stderr: ChildStderr) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut part = [0; 1024];
        while let Ok(length @ 1..) = stderr.read(&mut part) {
            kept.extend_from_slice(&part[..length]);
            let surplus = kept.len().saturating_sub(KEPT_ERRORS);
            kept.drain(..surplus);
        }
        kept
    })
}

/// The variables of `ck` that a module's program needs to find its folders.
/// A command of a module is a separate invocation, not the supervised child:
/// don't pass its caller's secrets, registration credentials, or loader overrides.
const PASSED_ON: [&str; 12] = [
    "HOME",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "SystemRoot",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "LANG",
];

struct Started {
    child: Contained,
    lines: mpsc::Receiver<Result<Vec<u8>, String>>,
    errors: Option<JoinHandle<Vec<u8>>>,
    output: JoinHandle<()>,
}

fn text(error: &dyn std::fmt::Display) -> String {
    error.to_string()
}

/// Start a module's program with nothing but [`PASSED_ON`] in its environment,
/// and `settings`, which never replace one of those.
fn spawn(
    program: &Path,
    args: &[OsString],
    settings: &[(String, String)],
    stdin: Stdio,
    stderr: Stdio,
    restore: bool,
) -> Result<Contained, String> {
    if !program.is_absolute() {
        return Err("the program's path is not absolute".into());
    }
    let mut command = Command::new(program);
    command.args(args).env_clear();
    for (name, value) in settings {
        if may_add(name) {
            command.env(name, value);
        }
    }
    for key in PASSED_ON {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    if let Some(parent) = program.parent() {
        command.current_dir(parent);
    }
    command.stdin(stdin).stdout(Stdio::piped()).stderr(stderr);
    Contained::spawn(&mut command, restore).map_err(|error| text(&error))
}

fn start(
    program: &Path,
    args: &[OsString],
    settings: &[(String, String)],
) -> Result<Started, String> {
    let mut child = spawn(program, args, settings, Stdio::null(), Stdio::piped(), true)?;
    let stdout = child.child.stdout.take().ok_or("no standard output")?;
    let errors = child.child.stderr.take().map(keep_errors);
    let (writer, lines) = mpsc::sync_channel(1);
    let output = std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            match (&mut stdout)
                .take((MAX_LINE_BYTES + 2) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => break,
                Ok(_) => {
                    let payload = line.strip_suffix(b"\n").unwrap_or(&line);
                    if payload.strip_suffix(b"\r").unwrap_or(payload).len() > MAX_LINE_BYTES {
                        let _ = writer.send(Err("a line is too long".to_owned()));
                        break;
                    }
                    if writer.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = writer.send(Err(error.to_string()));
                    break;
                }
            }
        }
    });
    Ok(Started {
        child,
        lines,
        errors,
        output,
    })
}

/// Whether a variable from a module's settings may join [`PASSED_ON`]. One that
/// loads other code into the program may not: these settings needn't be approved.
fn may_add(name: &str) -> bool {
    let own = PASSED_ON.iter().any(|key| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(name)
        } else {
            *key == name
        }
    });
    let loads_code =
        name.starts_with("DYLD_") || matches!(name, "LD_PRELOAD" | "LD_LIBRARY_PATH" | "LD_AUDIT");
    let usable = !name.is_empty() && !name.contains(['=', '\0']);
    usable && !own && !loads_code
}

/// Everything that a module's program prints, and its exit code. `None` when it
/// couldn't run or didn't end within `limit`. macOS may first ask the person to
/// unlock the keychain for the program, so `limit` has to leave time for that.
pub(crate) fn output(
    program: &Path,
    args: &[OsString],
    settings: &[(String, String)],
    limit: Duration,
    input: Option<Secret>,
    max_bytes: usize,
) -> Option<(Secret, i32)> {
    let deadline = Instant::now() + limit;
    let left = || deadline.saturating_duration_since(Instant::now());
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = spawn(program, args, settings, stdin, Stdio::null(), false).ok()?;
    let mut stdout = child.child.stdout.take()?;
    let (sent, received) = mpsc::channel();
    if let Some(input) = input {
        let mut stdin = child.child.stdin.take()?;
        let sent = sent.clone();
        // A program might write before reading. Neither pipe may block the deadline.
        std::thread::spawn(move || {
            let result = stdin.write_all(input.as_bytes());
            drop(input);
            drop(stdin);
            let _ = sent.send(result);
        });
    } else {
        sent.send(Ok(())).ok()?;
    }
    drop(sent);
    let (send_output, receive_output) = mpsc::channel();
    std::thread::spawn(move || {
        // Even a helper that mistakenly echoes the input must not leave it in memory.
        let said = Secret::read_bounded(&mut stdout, max_bytes);
        let _ = send_output.send(said);
    });
    let said = receive_output.recv_timeout(left()).ok()?.ok()?;
    // Even an accepted answer doesn't count if sending the input failed.
    received.recv_timeout(left()).ok()?.ok()?;
    let status = ended(&mut child, left).ok()?;
    Some((said, status.code()?))
}

/// Waits for the end of a program that has closed its output.
fn ended(
    child: &mut Contained,
    left: impl Fn() -> Duration,
) -> Result<std::process::ExitStatus, String> {
    loop {
        if let Some(status) = child.finished().map_err(|error| text(&error))? {
            return Ok(status);
        }
        let left = left();
        if left.is_zero() {
            return Err("it answered and didn't end".into());
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
}

fn answer(
    program: &Path,
    args: &[OsString],
    settings: &[(String, String)],
    quiet: Duration,
    stop: &AtomicBool,
    said: &mut BadAnswer,
    errors: &mut Option<JoinHandle<Vec<u8>>>,
) -> Result<Answer, String> {
    let too_quiet = || "no progress and no answer in time".to_owned();
    let call = Call::parse(args).map_err(|error| format!("{error:?}"))?;
    let args: Vec<_> = std::iter::once("restore".into())
        .chain(args.iter().cloned())
        .collect();
    let Started {
        mut child,
        lines: reader,
        errors: said_errors,
        output,
    } = start(program, &args, settings)?;
    *errors = said_errors;
    let mut work = CommandProgress::new(quiet);
    let mut answer = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            said.stopped = true;
            child.stop();
            return Err("the restore was asked to stop".into());
        }
        if work.left().is_zero() {
            return Err(too_quiet());
        }
        match reader.recv_timeout(work.left().min(Duration::from_millis(100))) {
            Ok(Ok(line)) => {
                if answer.is_some() {
                    return Err("more than one answer".into());
                }
                let kept = &line[..line.len().min(KEPT_ANSWER)];
                said.answer = String::from_utf8_lossy(kept).into_owned();
                let value: serde_json::Value =
                    serde_json::from_slice(&line).map_err(|error| text(&error))?;
                if let Some(progress) = value.get("progress") {
                    if value.get("result").is_some() {
                        return Err("progress and an answer in one line".into());
                    }
                    let progress: answer::ProgressStatus =
                        serde_json::from_value(progress.clone()).map_err(|error| text(&error))?;
                    if progress.what.as_str().is_empty() {
                        return Err("progress doesn't say of what".into());
                    }
                    work.saw(progress.what.as_str(), progress.done);
                } else {
                    answer = Some(line);
                }
                if work.left().is_zero() {
                    return Err(too_quiet());
                }
            }
            Ok(Err(why)) => return Err(why),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
    let _ = output.join();
    let status = loop {
        if stop.load(Ordering::Relaxed) {
            said.stopped = true;
            child.stop();
            return Err("the restore was asked to stop".into());
        }
        if let Some(status) = child.finished().map_err(|error| text(&error))? {
            break status;
        }
        if work.left().is_zero() {
            return Err(too_quiet());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    said.exit_code = status.code();
    let exit_code = status.code().ok_or_else(|| status.to_string())?;
    let answer = answer.ok_or("it ended without an answer")?;
    answer::read_lines(answer.as_slice(), &call, exit_code)
        .map(|output| output.answer)
        .map_err(|error| text(&error))
}

struct CommandProgress {
    limit: Duration,
    last: Instant,
    counters: HashMap<String, u64>,
}

impl CommandProgress {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            last: Instant::now(),
            counters: HashMap::new(),
        }
    }

    fn saw(&mut self, what: &str, done: u64) {
        if let Some(previous) = self.counters.get_mut(what) {
            if done <= *previous {
                return;
            }
            *previous = done;
        } else if self.counters.len() < 200 {
            self.counters.insert(what.to_owned(), done);
        } else {
            return;
        }
        self.last = Instant::now();
    }

    fn left(&self) -> Duration {
        self.limit.saturating_sub(self.last.elapsed())
    }
}

#[cfg(test)]
#[test]
fn restore_progress_needs_increasing_counts_and_limits_new_labels() {
    let mut progress = CommandProgress::new(Duration::from_secs(30));
    progress.saw("files", 100);
    for label in 1..200 {
        progress.saw(&format!("work {label}"), 1);
    }
    let last = progress.last;
    progress.saw("files", 99);
    progress.saw("files", 100);
    progress.saw("another label", 1);
    assert_eq!(progress.last, last);
    assert_eq!(progress.counters.len(), 200);
    progress.saw("files", 101);
    assert_eq!(progress.counters["files"], 101);
}

struct Contained {
    child: Child,
    #[cfg(windows)]
    job: subc_jobobject::JobObject,
    #[cfg(unix)]
    group: Option<rustix::process::Pid>,
}

impl Contained {
    fn spawn(command: &mut Command, _restore: bool) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let child = command.process_group(0).spawn()?;
            let group = rustix::process::Pid::from_child(&child);
            Ok(Self {
                child,
                group: Some(group),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_SUSPENDED: u32 = 0x0000_0004;
            let contained = if _restore {
                command.creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP);
                let job = subc_jobobject::JobObject::new()?;
                let child = command.spawn()?;
                let pid = child.id();
                subc_jobobject::ContainedChild::contain(child, job, pid)?
            } else {
                subc_jobobject::spawn_contained(command)?
            };
            Ok(Self {
                child: contained.child,
                job: contained.job,
            })
        }
    }

    fn finished(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        #[cfg(unix)]
        {
            if subc_os::child_exit::observe(self.child.id())?.is_some() {
                self.kill_group();
                return self.child.wait().map(Some);
            }
            Ok(None)
        }
        #[cfg(windows)]
        self.child.try_wait()
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group {
            if subc_os::child_exit::observe(self.child.id()).is_ok() {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
            }
        }
        #[cfg(windows)]
        let _ = subc_os::windows_console::break_child_group(&self.child);
        // Descendants may still be closing their files even if the group leader
        // exits first. Do not reap it before the last signal to its group.
        std::thread::sleep(Duration::from_secs(10));
        self.kill_group();
        let _ = self.child.wait();
    }

    fn kill_group(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            if subc_os::child_exit::observe(self.child.id()).is_ok() {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
        }
        #[cfg(windows)]
        let _ = self.job.terminate();
    }
}

impl Drop for Contained {
    fn drop(&mut self) {
        // Descendants can outlive the main process or keep its output open.
        self.kill_group();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn run(program: &Path, args: &[OsString], quiet: Duration) -> Result<Answer, BadAnswer> {
        run_until(program, args, &[], quiet, &AtomicBool::new(false))
    }

    fn module(root: &Path, script: &str) -> PathBuf {
        let program = root.join("fixture");
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        program
    }

    #[test]
    fn restore_command_uses_stdout_only_and_refuses_a_second_answer() {
        let root = tempfile::tempdir().unwrap();
        let answer = r#"printf '%s\n' '{"result":"nothing","code":"nothing","sentence":"Nothing is lost."}'"#;
        let fixture = module(
            root.path(),
            &format!("printf 'this is not JSON\\n' >&2\n{answer}"),
        );
        let args = [
            "--here".into(),
            "--run".into(),
            "rr_1".into(),
            "--json".into(),
        ];
        assert!(run(&fixture, &args, Duration::from_secs(2)).is_ok());
        let fixture = module(root.path(), &format!("{answer}\n{answer}"));
        assert!(run(&fixture, &args, Duration::from_secs(2)).is_err());
    }

    #[test]
    fn restore_command_with_no_work_is_ended() {
        let root = tempfile::tempdir().unwrap();
        let fixture = module(root.path(), "/bin/sleep 10");
        let started = Instant::now();
        let args = ["--here".into(), "--json".into()];
        assert!(run(&fixture, &args, Duration::from_millis(100)).is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn restore_stop_gives_the_owned_program_a_chance_to_close() {
        let root = tempfile::tempdir().unwrap();
        let fixture = module(root.path(), "trap 'printf closed > stopped; exit 0' TERM\nprintf ready > ready\nwhile :; do /bin/sleep 1; done");
        let ready = root.path().join("ready");
        let stop = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !ready.exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        };
        let args = vec!["--here".into(), "--json".into()];
        let answer = invoke_until(fixture, args, Vec::new(), stop)
            .await
            .unwrap_err();
        assert!(answer.stopped);
        assert_eq!(fs::read(root.path().join("stopped")).unwrap(), b"closed");
    }

    /// The module's authors have nothing else to find out why its program failed.
    #[test]
    fn restore_command_that_fails_leaves_what_it_said() {
        let root = tempfile::tempdir().unwrap();
        let args = ["--here".into(), "--json".into()];
        let bad = |script: &str| {
            let fixture = module(root.path(), script);
            run(&fixture, &args, Duration::from_secs(5)).unwrap_err()
        };

        let crashed = bad("printf 'The store is locked.\\n' >&2; exit 101");
        assert_eq!(crashed.exit_code, Some(101));
        assert_eq!(crashed.why, "it ended without an answer");
        assert_eq!(crashed.errors, "The store is locked.\n");

        let wrong =
            bad(r#"printf '%s\n' '{"result":"placed","code":"placed","sentence":"It is back."}'"#);
        assert_eq!(wrong.exit_code, Some(0));
        assert!(wrong.answer.contains("It is back."), "{wrong:?}");
        assert!(!wrong.why.is_empty());

        let much = bad("yes 'too much' | head -c 100000 >&2; printf 'the end' >&2; exit 1");
        assert_eq!(much.errors.len(), KEPT_ERRORS);
        assert!(much.errors.ends_with("the end"));
    }
}
