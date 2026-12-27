use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use super::wait::Quiet;
use cortexkit_restore::{
    answer::{self, Answer, MAX_LINE_BYTES},
    call::Call,
};

/// Call a module's program. It inherits what is open and not closed at an exec,
/// so a lock that the caller holds lasts until the last of its processes ends.
pub(super) async fn invoke(program: PathBuf, args: Vec<OsString>) -> Result<Answer, ()> {
    tokio::task::spawn_blocking(move || run(&program, &args, super::wait::limit()))
        .await
        .map_err(|_| ())?
}

fn run(program: &Path, args: &[OsString], quiet: Duration) -> Result<Answer, ()> {
    let call = Call::parse(args).map_err(|_| ())?;
    if !program.is_absolute() {
        return Err(());
    }
    let mut command = Command::new(program);
    command.arg("restore").args(args).env_clear();
    // A restore command is a separate invocation, not the supervised child:
    // don't pass its caller's secrets, registration credentials, or loader overrides.
    for key in [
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
    ] {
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
        .stderr(Stdio::null());
    let mut child = Contained::spawn(&mut command)?;
    let stdout = child.child.stdout.take().ok_or(())?;
    let (writer, reader) = mpsc::sync_channel(1);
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
                        let _ = writer.send(Err(()));
                        break;
                    }
                    if writer.send(Ok(line)).is_err() {
                        break;
                    }
                }
                _ => {
                    let _ = writer.send(Err(()));
                    break;
                }
            }
        }
    });
    let mut work = Quiet::new(quiet);
    let mut answer = None;
    loop {
        match reader.recv_timeout(work.left()) {
            Ok(Ok(line)) if answer.is_none() => {
                let value: serde_json::Value = serde_json::from_slice(&line).map_err(|_| ())?;
                if let Some(progress) = value.get("progress") {
                    if value.get("result").is_some() {
                        return Err(());
                    }
                    let progress: answer::ProgressStatus =
                        serde_json::from_value(progress.clone()).map_err(|_| ())?;
                    if progress.what.as_str().is_empty() {
                        return Err(());
                    }
                    work.saw((progress.done, progress.what.as_str().to_owned()));
                } else {
                    answer = Some(line);
                }
                if work.left().is_zero() {
                    return Err(());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            _ => return Err(()),
        }
    }
    output.join().map_err(|_| ())?;
    let status = loop {
        if let Some(status) = child.child.try_wait().map_err(|_| ())? {
            break status;
        }
        let left = work.left();
        if left.is_zero() {
            return Err(());
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    };
    answer::read_lines(
        answer.ok_or(())?.as_slice(),
        &call,
        status.code().ok_or(())?,
    )
    .map(|output| output.answer)
    .map_err(|_| ())
}

struct Contained {
    child: Child,
    #[cfg(windows)]
    _job: subc_jobobject::JobObject,
    #[cfg(unix)]
    group: rustix::process::Pid,
}

impl Contained {
    fn spawn(command: &mut Command) -> Result<Self, ()> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let child = command.process_group(0).spawn().map_err(|_| ())?;
            let group = rustix::process::Pid::from_child(&child);
            Ok(Self { child, group })
        }
        #[cfg(windows)]
        {
            let contained = subc_jobobject::spawn_contained(command).map_err(|_| ())?;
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
}
