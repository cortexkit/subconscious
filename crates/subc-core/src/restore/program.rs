use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, Command, Stdio},
    sync::mpsc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::wait::Quiet;
use cortexkit_restore::{
    answer::{self, Answer, MAX_LINE_BYTES},
    call::Call,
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
}

/// Call a module's program. It inherits what is open and not closed at an exec,
/// so a lock that the caller holds lasts until the last of its processes ends.
pub(super) async fn invoke(program: PathBuf, args: Vec<OsString>) -> Result<Answer, BadAnswer> {
    tokio::task::spawn_blocking(move || run(&program, &args, super::wait::limit()))
        .await
        .unwrap_or_else(|error| {
            Err(BadAnswer {
                why: error.to_string(),
                ..BadAnswer::default()
            })
        })
}

fn run(program: &Path, args: &[OsString], quiet: Duration) -> Result<Answer, BadAnswer> {
    let mut bad = BadAnswer::default();
    let mut errors = None;
    match answer(program, args, quiet, &mut bad, &mut errors) {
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
fn start(
    program: &Path,
    args: &[OsString],
    settings: &[(String, String)],
) -> Result<Started, String> {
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
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = Contained::spawn(&mut command).map_err(|error| text(&error))?;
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
) -> Option<(Vec<u8>, i32)> {
    let deadline = Instant::now() + limit;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut started = start(program, args, settings).ok()?;
    let mut said = Vec::new();
    loop {
        match started.lines.recv_timeout(left()) {
            Ok(Ok(line)) if said.len() + line.len() <= MAX_LINE_BYTES => said.extend(line),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            _ => return None,
        }
    }
    started.output.join().ok()?;
    let status = ended(&mut started.child, left).ok()?;
    Some((said, status.code()?))
}

/// Waits for the end of a program that has closed its output.
fn ended(
    child: &mut Contained,
    left: impl Fn() -> Duration,
) -> Result<std::process::ExitStatus, String> {
    loop {
        if let Some(status) = child.child.try_wait().map_err(|error| text(&error))? {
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
    quiet: Duration,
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
    } = start(program, &args, &[])?;
    *errors = said_errors;
    let mut work = Quiet::new(quiet);
    let mut answer = None;
    loop {
        match reader.recv_timeout(work.left()) {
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
                    work.saw((progress.done, progress.what.as_str().to_owned()));
                } else {
                    answer = Some(line);
                }
                if work.left().is_zero() {
                    return Err(too_quiet());
                }
            }
            Ok(Err(why)) => return Err(why),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(too_quiet()),
        }
    }
    let _ = output.join();
    let status = ended(&mut child, || work.left())?;
    said.exit_code = status.code();
    let exit_code = status.code().ok_or_else(|| status.to_string())?;
    let answer = answer.ok_or("it ended without an answer")?;
    answer::read_lines(answer.as_slice(), &call, exit_code)
        .map(|output| output.answer)
        .map_err(|error| text(&error))
}

struct Contained {
    child: Child,
    #[cfg(windows)]
    _job: subc_jobobject::JobObject,
    #[cfg(unix)]
    group: rustix::process::Pid,
}

impl Contained {
    fn spawn(command: &mut Command) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let child = command.process_group(0).spawn()?;
            let group = rustix::process::Pid::from_child(&child);
            Ok(Self { child, group })
        }
        #[cfg(windows)]
        {
            let contained = subc_jobobject::spawn_contained(command)?;
            Ok(Self {
                child: contained.child,
                _job: contained.job,
            })
        }
    }
}

impl Drop for Contained {
    fn drop(&mut self) {
        // Descendants can outlive the main process or keep its output open.
        #[cfg(unix)]
        let _ = rustix::process::kill_process_group(self.group, rustix::process::Signal::KILL);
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
