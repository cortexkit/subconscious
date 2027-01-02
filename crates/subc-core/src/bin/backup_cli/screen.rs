//! What `ck backup` writes while it waits, and when it has to keep quiet.

use std::io::{self, IsTerminal as _, Write as _};

use tokio::sync::watch;

use super::super::{ck_terminal_confirm, CkError};

pub(super) struct Screen {
    /// Whether the progress line can be drawn over.
    redraws: bool,
    /// "Verify it's you" may come up in this terminal at any moment. It then belongs to
    /// the question: a line of `ck` would land in the middle of the password.
    question: bool,
    last_message: Option<String>,
    last_step: Option<(String, u64)>,
    progress_shown: bool,
}

impl Screen {
    pub(super) fn new(ckni: bool) -> Self {
        Self {
            redraws: !ckni && io::stdout().is_terminal(),
            question: false,
            last_message: None,
            last_step: None,
            progress_shown: false,
        }
    }

    /// Call it right before a request whose question may appear in this terminal.
    pub(super) fn leave_to_the_question(&mut self) {
        self.question = ck_terminal_confirm::asks_here_first();
    }

    /// No question comes up here any more.
    pub(super) fn take_back(&mut self) {
        ck_terminal_confirm::finish();
        self.question = false;
    }

    fn belongs_to_the_question(&self) -> bool {
        self.question || ck_terminal_confirm::is_asking()
    }

    /// One message, unless it's the one that stands there already.
    pub(super) fn say(&mut self, message: &str) {
        if self.belongs_to_the_question() || self.last_message.as_deref() == Some(message) {
            return;
        }
        self.clear_progress();
        println!("{message}");
        self.last_message = Some(message.to_owned());
    }

    /// How far a backup is: one line that is drawn over on a terminal. Elsewhere, a line
    /// whenever `step` changes.
    pub(super) fn progress(&mut self, text: &str, step: (String, u64)) {
        if self.belongs_to_the_question() {
            return;
        }
        if self.redraws {
            print!("\r\x1b[2K{text}");
            self.progress_shown = true;
        } else if self.last_step.as_ref() != Some(&step) {
            println!("{text}");
            self.last_step = Some(step);
        }
        let _ = io::stdout().flush();
    }

    pub(super) fn clear_progress(&mut self) {
        if std::mem::take(&mut self.progress_shown) {
            print!("\r\x1b[2K");
            let _ = io::stdout().flush();
        }
    }
}

/// Ctrl-C, from the moment this is made. A single wait for the key would miss one that is
/// pressed between two waits, and the system no longer ends the program then.
#[derive(Clone)]
pub(super) struct Interrupt(watch::Receiver<bool>);

impl Interrupt {
    pub(super) fn listen() -> Self {
        let (pressed, receiver) = watch::channel(false);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = pressed.send(true);
            }
            // While this is kept, `pressed` below waits instead of ending.
            pressed.closed().await;
        });
        Self(receiver)
    }

    pub(super) async fn pressed(&mut self) {
        if self.0.wait_for(|pressed| *pressed).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Whether somebody can answer a question of `ck` here.
pub(super) fn has_a_person(ckni: bool) -> bool {
    !ckni && io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// A plain question. `None` after Ctrl-C.
pub(super) async fn ask(
    question: &str,
    interrupt: &mut Interrupt,
) -> Result<Option<bool>, CkError> {
    print!("{question} [y/N] ");
    let _ = io::stdout().flush();
    let (send, answer) = tokio::sync::oneshot::channel();
    // Nothing can end a read of the terminal. This thread goes when `ck` ends.
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = send.send(io::stdin().read_line(&mut line).map(|_| line));
    });
    tokio::select! {
        () = interrupt.pressed() => {
            println!();
            Ok(None)
        }
        answer = answer => {
            let line = answer
                .map_err(io::Error::other)
                .and_then(|answer| answer)
                .map_err(|error| CkError::Message(error.to_string()))?;
            Ok(Some(matches!(line.trim().to_lowercase().as_str(), "y" | "yes")))
        }
    }
}
