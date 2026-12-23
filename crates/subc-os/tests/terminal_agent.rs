//! A command, its terminal and the helper that asks there, on a real terminal.
#![cfg(target_os = "linux")]
#![allow(unsafe_code)]

use std::{
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const FIXTURE: &str = env!("CARGO_BIN_EXE_subc-os-terminal-fixture");

struct Terminal {
    /// The side that a person sees.
    screen: File,
    slave: OwnedFd,
    seen: String,
    child: Child,
}

impl Terminal {
    fn run(mode: &str, foreground: bool) -> Self {
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: both descriptors are written before the call returns 0, and
        // nobody else owns them.
        let (screen, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                0
            );
            (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        let tty = slave.as_raw_fd();
        let mut command = Command::new(FIXTURE);
        command
            .arg(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                libc::setsid();
                libc::ioctl(tty, libc::TIOCSCTTY as _, 0);
                if !foreground {
                    // A shell's background job: another group of the session,
                    // while the terminal stays with the first one.
                    if libc::fork() != 0 {
                        libc::sleep(5);
                        libc::_exit(0);
                    }
                    libc::setpgid(0, 0);
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        Self {
            screen,
            slave,
            seen: String::new(),
            child,
        }
    }

    /// Read the screen until `word` and its line are there; return what follows.
    fn wait_for(&mut self, word: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some((_, rest)) = self.seen.split_once(word) {
                if let Some((line, _)) = rest.split_once('\n') {
                    return line.trim().to_owned();
                }
            }
            assert!(Instant::now() < deadline, "no {word}: {:?}", self.seen);
            let mut fds = libc::pollfd {
                fd: self.screen.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            if unsafe { libc::poll(&mut fds, 1, 100) } == 1 {
                let mut bytes = [0; 4096];
                let count = self.screen.read(&mut bytes).unwrap_or(0);
                self.seen += &String::from_utf8_lossy(&bytes[..count]);
            }
        }
    }

    fn shows_typing(&self) -> bool {
        let mut now = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: read only after the call filled it.
        unsafe {
            assert_eq!(libc::tcgetattr(self.slave.as_raw_fd(), now.as_mut_ptr()), 0);
            now.assume_init().c_lflag & libc::ECHO != 0
        }
    }

    fn unread_input(&self) -> i32 {
        let mut count = 0;
        // SAFETY: FIONREAD writes one int.
        unsafe {
            // A half-typed line isn't readable yet. Leaving line mode shows it.
            let mut now = std::mem::zeroed::<libc::termios>();
            libc::tcgetattr(self.slave.as_raw_fd(), &mut now);
            now.c_lflag &= !libc::ICANON;
            libc::tcsetattr(self.slave.as_raw_fd(), libc::TCSANOW, &now);
            libc::ioctl(self.slave.as_raw_fd(), libc::FIONREAD, &mut count);
        }
        count
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until_gone(pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while subc_os::start_time(pid.parse().unwrap()).is_some() {
        assert!(Instant::now() < deadline, "{pid} outlived its command");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_helper_survives_exec_and_ends_with_the_new_program() {
    let mut terminal = Terminal::run("exec", true);
    let program = terminal.wait_for("PROGRAM ");
    let helper = terminal.wait_for("HELPER ");
    assert_eq!(program, terminal.child.id().to_string());
    std::thread::sleep(Duration::from_millis(100));
    assert!(subc_os::start_time(helper.parse().unwrap()).is_some());
    drop(terminal.child.stdin.take());
    terminal.child.wait().unwrap();
    wait_until_gone(&helper);
}

#[test]
fn the_helper_is_gone_after_the_command_is_killed() {
    let mut terminal = Terminal::run("wait", true);
    let helper = terminal.wait_for("HELPER ");
    terminal.child.kill().unwrap();
    wait_until_gone(&helper);
}

#[test]
fn ending_the_question_shows_typing_again_and_forgets_half_a_password() {
    let mut terminal = Terminal::run("end", true);
    let helper = terminal.wait_for("HELPER ");
    assert!(!terminal.shows_typing());
    terminal.screen.write_all(b"half a pass").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    drop(terminal.child.stdin.take());
    terminal.wait_for("ENDED");
    assert!(terminal.child.wait().unwrap().success());
    wait_until_gone(&helper);
    assert!(terminal.shows_typing());
    assert_eq!(terminal.unread_input(), 0);
    assert!(!terminal.seen.contains("half a pass"));
}

#[test]
fn a_helper_is_never_bound_to_a_thread_that_may_end_first() {
    let mut terminal = Terminal::run("thread", true);
    assert_eq!(terminal.wait_for("REFUSED "), "true");
}

#[test]
fn a_background_job_has_no_terminal_to_ask_in() {
    let mut terminal = Terminal::run("background", false);
    assert_eq!(terminal.wait_for("OPENED "), "false");
}
