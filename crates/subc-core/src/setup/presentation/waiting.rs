//! Keeps a repeated question out of setup's log.
//!
//! A wait asks the service manager the same thing many times per second, and the
//! log of a failed start was thousands of equal lines. While a [`Wait`] lives,
//! the log gets a command only when its answer has changed.

use super::log;
use std::{cell::RefCell, collections::BTreeMap, time::Instant};

thread_local! {
    /// The last answer to each command, while this thread waits.
    static ANSWERS: RefCell<Option<BTreeMap<String, String>>> = const { RefCell::new(None) };
}

/// A wait for `what`, with a line in the log at its start and at its end.
pub(crate) struct Wait {
    what: String,
    started: Instant,
    /// A wait inside another one belongs to it and writes nothing itself.
    outermost: bool,
}

pub(crate) fn waiting(what: &str) -> Wait {
    let outermost = ANSWERS.with_borrow_mut(|answers| {
        let outermost = answers.is_none();
        answers.get_or_insert_default();
        outermost
    });
    if outermost {
        log(format!("waiting for {what}"));
    }
    Wait {
        what: what.to_owned(),
        started: Instant::now(),
        outermost,
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        if self.outermost {
            ANSWERS.set(None);
            log(format!(
                "the wait for {} ended after {:.1} seconds",
                self.what,
                self.started.elapsed().as_secs_f64()
            ));
        }
    }
}

/// Write a command and its output to the log. During a wait, an answer that
/// changed is logged without the lines it had before.
pub(super) fn log_command(command: &str, output: &str) {
    let news = ANSWERS.with_borrow_mut(|answers| {
        let Some(answers) = answers else {
            return Some(output.to_owned());
        };
        let before = answers.insert(command.to_owned(), output.to_owned());
        match before {
            None => Some(output.to_owned()),
            Some(before) if before == output => None,
            Some(before) => Some(
                output
                    .lines()
                    .filter(|line| !before.lines().any(|earlier| earlier == *line))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        }
    });
    if let Some(news) = news {
        log(format!("$ {command}"));
        log(news);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{with_test_sink, SetupEvent};
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_wait_logs_a_repeated_command_only_when_its_answer_changes() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&lines);
        with_test_sink(
            Arc::new(move |event, _, _| {
                if let SetupEvent::Log { line } = event {
                    seen.lock().unwrap().push(line);
                }
            }),
            || {
                {
                    let _wait = waiting("the CortexKit service");
                    for answer in ["active\n", "active\n", "active\n", "failed\n", "failed\n"] {
                        let _inner = waiting("something inside");
                        log_command("systemctl is-active", answer);
                    }
                }
                log_command("systemctl is-active", "failed\n");
            },
        );
        let lines = lines.lock().unwrap();
        assert_eq!(
            lines[..5],
            [
                "waiting for the CortexKit service",
                "$ systemctl is-active",
                "active\n",
                "$ systemctl is-active",
                "failed",
            ]
        );
        assert!(
            lines[5].starts_with("the wait for the CortexKit service ended after "),
            "{lines:?}"
        );
        // After the wait, every command is logged again.
        assert_eq!(lines[6..], ["$ systemctl is-active", "failed\n"]);
    }
}
