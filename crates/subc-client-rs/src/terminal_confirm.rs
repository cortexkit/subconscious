//! Lets "Verify it's you" ask in the terminal of a command, on Linux.
//!
//! On a Linux computer without a screen, the account's password typed into the
//! terminal is what confirms a request. polkit asks for it through its own
//! `pkttyagent`, and only in the terminal of the command that the request belongs
//! to. A command that may lead to such a question calls [`enable`] first:
//!
//! ```no_run
//! // On the main thread, before the request goes out.
//! let confirm = subc_client_rs::terminal_confirm::enable();
//! // … connect, send the request, wait for the answer …
//! drop(confirm); // The question is gone, and the terminal shows typing again.
//! ```
//!
//! Everywhere else, and when this command has no terminal of its own, it does
//! nothing. It never fails: without it the question goes to the desktop's window
//! or a paired phone, or the service refuses the request with its reason.
//!
//! What a command has to do:
//!
//! * Call [`enable`] on the **main thread**. The kernel ends the agent together
//!   with the thread that started it. With `#[tokio::main]`, the body of `main`
//!   runs there, but a spawned task doesn't.
//! * Connect to the service from the **same process**. The question is asked
//!   about the process that opened the connection, not about its parent.
//! * Connect with [`SubcConsumer::connect_local`](crate::consumer::SubcConsumer::connect_local)
//!   if the command hides itself from other programs of the same account
//!   (`PR_SET_DUMPABLE` 0), as one that holds secrets should. Over TCP, the
//!   service finds the other end in `/proc`, where Linux then shows it nothing;
//!   at the local socket, the kernel names it.
//! * **Not read the terminal, nor draw on it, while a request is open.** Both
//!   programs would get parts of what the person types.
//! * Keep the returned value until the answer is there, then drop it before
//!   printing. After `exec`, the agent stays until the new program ends. It also
//!   ends when the command is killed.
//!
//! The agent only carries the question. Nothing here can confirm anything: polkit
//! checks the password itself, and the service accepts only polkit's answer.

/// Set for a program that takes over this process with `exec` and finds the
/// agent already running. The value is the process that it belongs to.
pub const AGENT_ENV: &str = "CORTEXKIT_TERMINAL_CONFIRM";

/// Part of the same package as polkit itself. Never looked up in `PATH`: this
/// program gets to see the password.
const PKTTYAGENT: &str = "/usr/bin/pkttyagent";

/// Keeps the terminal ready for a question. See the [module documentation](self).
#[must_use = "the question can only appear while this value exists"]
#[derive(Default)]
pub struct TerminalConfirm {
    #[cfg(target_os = "linux")]
    agent: Option<linux::Agent>,
}

/// So that a command can end the question with `drop` on every system without a
/// warning that dropping does nothing.
#[cfg(not(target_os = "linux"))]
impl Drop for TerminalConfirm {
    fn drop(&mut self) {}
}

impl TerminalConfirm {
    /// Whether a question about this command can appear in this terminal. On a
    /// desktop, its window still comes first.
    pub fn can_ask_here(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.agent.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }
}

impl TerminalConfirm {
    /// Whether the question will appear in this terminal for certain, because no
    /// desktop window can take it. A command that draws a full screen must then
    /// give the terminal back while it waits.
    pub fn asks_here_first(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .agent
            .as_ref()
            .is_some_and(|agent| agent.placement == linux::Placement::Terminal);
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Whether the password is being asked for right now. Whatever is printed
    /// meanwhile lands in the middle of the question.
    pub fn is_asking(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .agent
            .as_ref()
            .is_some_and(|agent| agent.terminal.is_reading_password());
        #[cfg(not(target_os = "linux"))]
        false
    }
}

/// Get this command's terminal ready for "Verify it's you", if it has one.
/// Usually takes a few hundredths of a second, and at most three seconds.
pub fn enable() -> TerminalConfirm {
    enable_with_agent(std::path::Path::new(PKTTYAGENT))
}

/// [`enable`] with a stand-in for polkit's agent, for tests.
#[doc(hidden)]
pub fn enable_with_agent(program: &std::path::Path) -> TerminalConfirm {
    #[cfg(not(target_os = "linux"))]
    let _ = program;
    TerminalConfirm {
        #[cfg(target_os = "linux")]
        agent: linux::Agent::start(program),
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        ffi::OsString,
        io,
        os::fd::{AsFd, AsRawFd},
        path::Path,
        process::{Command, Stdio},
        time::Duration,
    };

    use subc_os::{
        login_session::has_graphical_session,
        terminal_agent::{wait_until_closed, BoundHelper, ForegroundTerminal},
    };

    const READY_LIMIT: Duration = Duration::from_secs(3);

    pub(super) struct Agent {
        /// `None` when the program before `exec` started it. It then ends with
        /// this process.
        helper: Option<BoundHelper>,
        pub(super) terminal: ForegroundTerminal,
        pub(super) placement: Placement,
    }

    impl Agent {
        pub(super) fn start(program: &Path) -> Option<Self> {
            // Root is never asked. After `sudo ck …`, polkit would say yes to
            // anything, so the service refuses instead.
            if subc_os::effective_uid() == 0 {
                return None;
            }
            let terminal = ForegroundTerminal::open()?;
            let placement = Placement::choose(
                |name| std::env::var_os(name),
                || has_graphical_session(subc_os::effective_uid()),
            );
            let started_before =
                std::env::var(super::AGENT_ENV).is_ok_and(|pid| belongs_here(&pid));
            let helper = if started_before {
                None
            } else {
                Some(register(program, placement)?)
            };
            Some(Self {
                helper,
                terminal,
                placement,
            })
        }
    }

    impl Drop for Agent {
        fn drop(&mut self) {
            self.terminal.discard_unsent_password();
            if let Some(helper) = &mut self.helper {
                helper.stop();
            }
            // polkit before 0.117 leaves the echo off when its agent is stopped
            // while it reads a password.
            self.terminal.restore_echo();
        }
    }

    pub(super) fn belongs_here(pid: &str) -> bool {
        pid.parse() == Ok(std::process::id())
    }

    /// How the agent is registered with polkit.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Placement {
        /// The terminal asks.
        Terminal,
        /// The desktop's window asks, and the terminal only if there is none.
        WindowFirst,
    }

    impl Placement {
        /// The two SSH variables only choose *where* the question appears. They
        /// never decide whether something is allowed, so it doesn't matter that
        /// anyone can set them.
        ///
        /// polkit ignores an agent registered as `--fallback` for a process
        /// without any session. So that is used only when there is a graphical
        /// session, which then is the one polkit finds.
        pub(super) fn choose(
            variable: impl Fn(&str) -> Option<OsString>,
            graphical: impl FnOnce() -> bool,
        ) -> Self {
            let over_ssh = ["SSH_CONNECTION", "SSH_TTY"]
                .iter()
                .any(|name| variable(name).is_some_and(|value| !value.is_empty()));
            if over_ssh || !graphical() {
                Self::Terminal
            } else {
                Self::WindowFirst
            }
        }
    }

    /// Start the agent for this process and wait until polkit knows it.
    fn register(program: &Path, placement: Placement) -> Option<BoundHelper> {
        let (ready, notify) = io::pipe().ok()?;
        let pid = std::process::id();
        let start_time = subc_os::start_time(pid)?;
        let mut command = Command::new(program);
        command
            .arg("--process")
            .arg(format!("{pid},{start_time}"))
            .arg("--notify-fd")
            .arg(notify.as_raw_fd().to_string())
            // It opens the terminal itself. Its own error texts are for people
            // who know polkit.
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if placement == Placement::WindowFirst {
            command.arg("--fallback");
        }
        let mut helper = BoundHelper::spawn(command, &[notify.as_fd()]).ok()?;
        drop(notify);
        if !wait_until_closed(&ready.into(), READY_LIMIT) {
            return None;
        }
        // It closes the descriptor when it is registered, and so does the kernel
        // when it gives up and ends. The end follows within moments.
        for _ in 0..10 {
            if helper.has_ended() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Some(helper)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_terminal_asks_over_ssh_and_without_a_graphical_session() {
            let choose = |set: &'static [(&str, &str)], graphical| {
                Placement::choose(
                    |name| {
                        set.iter()
                            .find(|(key, _)| *key == name)
                            .map(|(_, value)| value.into())
                    },
                    || graphical,
                )
            };
            assert_eq!(choose(&[], false), Placement::Terminal);
            assert_eq!(choose(&[], true), Placement::WindowFirst);
            assert_eq!(
                choose(&[("SSH_CONNECTION", "10.0.0.2 1 10.0.0.1 22")], true),
                Placement::Terminal
            );
            assert_eq!(
                choose(&[("SSH_TTY", "/dev/pts/3")], true),
                Placement::Terminal
            );
            assert_eq!(choose(&[("SSH_TTY", "")], true), Placement::WindowFirst);
        }

        #[test]
        fn only_this_processs_own_agent_counts_as_running() {
            assert!(belongs_here(&std::process::id().to_string()));
            for other in ["1", "", "x"] {
                assert!(!belongs_here(other), "{other}");
            }
        }
    }
}
