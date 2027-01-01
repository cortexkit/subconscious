//! The program that adds this computer, `ck account`, while setup reads its lines.
//!
//! It must not outlive setup. Its input is a pipe that only setup holds, and the
//! program ends when that closes. So it also ends where setup has no chance to end
//! it, for example when somebody kills setup.

use std::{
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

/// A longer line is no answer of this program.
const LONGEST_LINE: usize = 64 * 1024;
const LOOK_AGAIN: Duration = Duration::from_millis(20);
/// How long the program has to end by itself once its input is closed, and then
/// after it was told to.
const ENDS_WITHIN: Duration = Duration::from_secs(5);
const STOPS_WITHIN: Duration = Duration::from_secs(2);
const METHODS_WITHIN: Duration = Duration::from_secs(10);

/// Starts `ck` with the service that this setup works with.
#[derive(Clone)]
pub(super) struct Caller {
    program: PathBuf,
    subc: Option<PathBuf>,
}

impl Caller {
    pub(super) fn new(program: &Path, subc: Option<&Path>) -> Self {
        Self {
            program: program.to_owned(),
            subc: subc.map(Path::to_owned),
        }
    }

    pub(super) fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        if let Some(path) = &self.subc {
            // External commands discover their own daemon; they don't receive ck's global options.
            command.env("SUBC_CONNECTION_FILE", path);
        }
        command.args(args);
        command
    }

    /// Whether `ck account` can show a code that another device reads, and the account
    /// service takes such codes. `--new` lets it ask the service; without it, the line
    /// comes at once and never names the code. A version from before that refuses the
    /// option, and then there is no code.
    pub(super) fn knows_the_code(&self) -> bool {
        let (send, answer) = mpsc::channel();
        let command = self.command(&["account", "login", "--methods", "--new"]);
        let read = move |line: Option<&[u8]>| {
            let known = line
                .and_then(|line| serde_json::from_slice::<Value>(line).ok())
                .is_some_and(|methods| methods["new_computer"] == 1);
            let _ = send.send(known);
            false
        };
        let Ok(mut program) = Program::start(command, read) else {
            return false;
        };
        let known = answer.recv_timeout(METHODS_WITHIN) == Ok(true);
        known && program.stop() == Some(0)
    }

    pub(super) fn account_status(&self) -> Option<Value> {
        let (send, answer) = mpsc::channel();
        let mut bytes = Vec::new();
        let read = move |line: Option<&[u8]>| match line {
            Some(line) if bytes.len() + line.len() < LONGEST_LINE => {
                bytes.extend_from_slice(line);
                bytes.push(b'\n');
                true
            }
            Some(_) => false,
            None => {
                let status = serde_json::from_slice::<Value>(&bytes).ok();
                let _ = send.send(status);
                false
            }
        };
        let mut program =
            Program::start(self.command(&["account", "status", "--json"]), read).ok()?;
        let status = answer.recv_timeout(METHODS_WITHIN).ok()??;
        (program.stop() == Some(0)).then_some(status)
    }

    pub(super) fn is_running_program(&self) -> bool {
        let command = self.command(&["account", "--version"]);
        Program::start(command, |_| true).is_ok_and(|mut program| program.stop() == Some(0))
    }
}

pub(super) struct Program {
    child: Child,
    /// Kills the whole tree when it is closed: `ck` runs `ck account` as a program
    /// of its own on Windows, so ending `ck` alone would leave that one.
    #[cfg(windows)]
    job: subc_jobobject::JobObject,
}

impl Program {
    /// Starts `command`. `read` gets each line without its line break, on another
    /// thread, and `None` once when there are no more: the program ended, or it
    /// wrote a line that is too long. When `read` returns false, it gets nothing more.
    pub(super) fn start(
        mut command: Command,
        mut read: impl FnMut(Option<&[u8]>) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // It can't go to the terminal, which shows setup, nor to the log,
            // because nobody has promised that no code is in it.
            .stderr(Stdio::null());
        #[cfg(not(windows))]
        let mut child = command.spawn()?;
        #[cfg(windows)]
        let subc_jobobject::ContainedChild { mut child, job } =
            subc_jobobject::spawn_contained(&mut command)?;
        let output = child.stdout.take().expect("piped output");
        let program = Self {
            child,
            #[cfg(windows)]
            job,
        };
        thread::Builder::new()
            .name("ck-setup-add-computer".into())
            .spawn(move || {
                let mut output = BufReader::new(output);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let most = LONGEST_LINE as u64 + 1;
                    let read_all = (&mut output).take(most).read_until(b'\n', &mut line);
                    let ended = !matches!(read_all, Ok(1..));
                    if line.last() == Some(&b'\n') {
                        line.pop();
                    }
                    if ended || line.len() > LONGEST_LINE {
                        read(None);
                        return;
                    }
                    if !read(Some(&line)) {
                        return;
                    }
                }
            })?;
        Ok(program)
    }

    /// Ends the program and returns its exit code. Closing its input is enough for
    /// one that works.
    pub(super) fn stop(&mut self) -> Option<i32> {
        drop(self.child.stdin.take());
        if !self.ended_within(ENDS_WITHIN) {
            #[cfg(unix)]
            {
                use rustix::process::{kill_process, Pid, Signal};
                let _ = kill_process(Pid::from_child(&self.child), Signal::TERM);
                self.ended_within(STOPS_WITHIN);
            }
            #[cfg(windows)]
            {
                let _ = self.job.terminate();
                self.ended_within(STOPS_WITHIN);
            }
            let _ = self.child.kill();
        }
        self.child.wait().ok().and_then(|status| status.code())
    }

    fn ended_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            match self.child.try_wait() {
                Ok(None) if Instant::now() < deadline => thread::sleep(LOOK_AGAIN),
                Ok(status) => return status.is_some(),
                Err(_) => return false,
            }
        }
    }

    #[cfg(all(test, unix))]
    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.stop();
    }
}
