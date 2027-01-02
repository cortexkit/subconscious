use std::{
    fs, io,
    io::{Read, Write},
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
#[cfg(unix)]
use rustix::process::{kill_process, Pid, Signal};

const LIMIT: Duration = Duration::from_secs(25);
const PTY_SIZE: (u16, u16) = if cfg!(windows) { (150, 512) } else { (30, 180) };
type PtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

pub(super) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\r', "")
}

pub(super) struct Tty {
    child: Option<Box<dyn Child + Send + Sync>>,
    master: Option<Box<dyn MasterPty + Send>>,
    writer: Option<PtyWriter>,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<io::Result<()>>>,
    stdout: PathBuf,
}

impl Tty {
    pub(super) fn start(command: &Command) -> Self {
        let cwd = command.get_current_dir().unwrap();
        let stdout = cwd.join("stdout");
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: PTY_SIZE.0,
                cols: PTY_SIZE.1,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        #[cfg(unix)]
        let mut builder = {
            let mut builder = CommandBuilder::new("/bin/sh");
            builder.args(["-c", "exec \"$@\" > stdout", "terminal-test"]);
            builder
        };
        #[cfg(windows)]
        let mut builder = {
            let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_doctor-module-fixture"));
            builder.arg("--redirect-doctor-cli");
            builder
        };
        builder.arg(command.get_program());
        builder.args(command.get_args());
        builder.cwd(cwd);
        builder.env_clear();
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                builder.env(name, value);
            }
        }
        let writer = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        #[cfg(windows)]
        let console_input = Arc::clone(&writer);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let child = pair.slave.spawn_command(builder).unwrap();
        drop(pair.slave);
        let output = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&output);
        let reader = thread::spawn(move || {
            #[cfg(windows)]
            let mut answered_cursor_query = false;
            let mut block = [0; 4096];
            loop {
                match reader.read(&mut block) {
                    Ok(0) => break,
                    Ok(n) => {
                        captured.lock().unwrap().extend_from_slice(&block[..n]);
                        #[cfg(windows)]
                        if !answered_cursor_query
                            && captured
                                .lock()
                                .unwrap()
                                .windows(4)
                                .any(|bytes| bytes == b"\x1b[6n")
                        {
                            // The Windows pseudo-terminal waits for a cursor position before it emits the prompt.
                            answered_cursor_query = true;
                            let mut input = console_input.lock().unwrap();
                            input.write_all(b"\x1b[1;1R")?;
                            input.flush()?;
                        }
                    }
                    #[cfg(unix)]
                    Err(error)
                        if error.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) =>
                    {
                        break
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        });
        Self {
            child: Some(child),
            master: Some(pair.master),
            writer: Some(writer),
            output,
            reader: Some(reader),
            stdout,
        }
    }

    #[cfg(unix)]
    pub(super) fn pid(&self) -> Pid {
        Pid::from_raw(self.child.as_ref().unwrap().process_id().unwrap() as i32).unwrap()
    }

    #[cfg(unix)]
    pub(super) fn signal(&self, signal: Signal) {
        kill_process(self.pid(), signal).unwrap();
    }

    #[cfg(unix)]
    pub(super) fn foreground(&self) -> Option<u32> {
        self.master
            .as_ref()
            .unwrap()
            .process_group_leader()
            .and_then(Pid::from_raw)
            .map(|pid| pid.as_raw_pid() as u32)
    }

    /// Whether the terminal shows what is typed. It doesn't while a password is read.
    #[cfg(target_os = "linux")]
    pub(super) fn shows_typing(&self) -> bool {
        let name = self.master.as_ref().unwrap().tty_name().unwrap();
        let output = Command::new("stty")
            .arg("-F")
            .arg(name)
            .arg("-a")
            .output()
            .unwrap();
        text(&output.stdout)
            .split_whitespace()
            .any(|word| word == "echo")
    }

    pub(super) fn interrupt(&mut self) {
        #[cfg(unix)]
        self.signal(Signal::INT);
        #[cfg(windows)]
        self.send("\x03");
    }

    pub(super) fn read_terminal(&self) -> String {
        let output = self.output.lock().unwrap();
        #[cfg(unix)]
        {
            text(&output)
        }
        #[cfg(windows)]
        {
            let mut terminal = vt100::Parser::new(PTY_SIZE.0, PTY_SIZE.1, 0);
            terminal.process(&output);
            terminal.screen().contents()
        }
    }

    pub(super) fn expect(&self, needle: &str, count: usize) {
        let deadline = Instant::now() + LIMIT;
        loop {
            let dialogue = self.read_terminal();
            if dialogue.matches(needle).count() >= count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "did not see {count} x {needle:?}\nterminal:\n{dialogue}\nstdout:\n{}",
                fs::read_to_string(&self.stdout).unwrap_or_default(),
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn send(&mut self, answer: &str) {
        #[cfg(windows)]
        let answer = answer.replace('\n', "\r");
        self.writer
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
    }

    pub(super) fn finish(mut self, expected: u32) -> (String, String) {
        let deadline = Instant::now() + LIMIT;
        let status = loop {
            match self.child.as_mut().unwrap().try_wait() {
                Ok(Some(status)) => {
                    self.child.take();
                    break Ok(status);
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "terminal command did not exit",
                    ))
                }
                Err(error) => break Err(error),
            }
        };
        // Reap a timed-out child before a test assertion can begin unwinding.
        self.stop_child();
        self.close_console();
        self.reader
            .take()
            .unwrap()
            .join()
            .unwrap()
            .expect("read test console");
        let stdout = text(&fs::read(&self.stdout).unwrap());
        let dialogue = self.read_terminal();
        let status = status
            .unwrap_or_else(|error| panic!("{error}\nterminal:\n{dialogue}\nstdout:\n{stdout}"));
        assert_eq!(
            status.exit_code(),
            expected,
            "terminal:\n{dialogue}\nstdout:\n{stdout}"
        );
        (stdout, dialogue)
    }

    fn stop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn close_console(&mut self) {
        drop(self.writer.take());
        drop(self.master.take());
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        self.stop_child();
        self.close_console();
    }
}
