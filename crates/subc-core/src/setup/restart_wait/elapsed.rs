//! Terminal-only progress for work that may block without yielding a status.

use std::{
    cell::RefCell,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::SAY_AFTER;

struct Timing {
    subject: String,
    began: Instant,
    next: Instant,
    count: u32,
}

impl Timing {
    fn new(subject: String, now: Instant) -> Self {
        Self {
            subject,
            began: now,
            next: now + SAY_AFTER,
            count: 0,
        }
    }

    fn heard(&mut self, now: Instant) {
        self.next = now + SAY_AFTER;
        self.count = 0;
    }

    /// The next line, if one is due. While the terminal asks for the password, a line
    /// would land in the middle of the question, so the time starts again after it.
    fn line(&mut self, now: Instant, asking: bool) -> Option<String> {
        if asking {
            self.heard(now);
            return None;
        }
        if now < self.next {
            return None;
        }
        let delay = match self.count {
            0 => 10,
            1 => 15,
            2 => 30,
            _ => 60,
        };
        self.count = self.count.saturating_add(1);
        self.next = now + Duration::from_secs(delay);
        Some(format!(
            "Waiting for {} ({} s).",
            self.subject,
            (now - self.began).as_secs()
        ))
    }
}

#[derive(Default)]
struct State {
    step: Option<Timing>,
    inline: bool,
    ended: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

thread_local! {
    static ACTIVE: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

/// Whether a run says what it waits for. In a log of a whole update the lines help, too.
pub fn wanted(json: bool, only_looks: bool, terminal: bool) -> bool {
    !json && (terminal || !only_looks)
}

/// One writer per invocation. It does not go through the log or event stream.
pub struct TerminalWait {
    shared: Shared,
    writer: Option<JoinHandle<()>>,
}

impl TerminalWait {
    /// `asking` says whether the terminal asks for the account's password right now.
    pub fn start(asking: fn() -> bool) -> Option<Self> {
        // Tests that compare the whole output can't depend on how fast a computer is.
        #[cfg(feature = "test-support")]
        if std::env::var_os("CK_TEST_NO_WAIT_LINES").is_some() {
            return None;
        }
        let shared = Shared::default();
        let seen = shared.clone();
        let writer = thread::Builder::new()
            .name("upgrade-wait".into())
            .spawn(move || {
                watch(&seen, asking, |line, inline| {
                    let start = if inline { "\r\x1b[2K" } else { "" };
                    crate::cli_output::print(format_args!("{start}{line}\n"));
                });
            })
            .ok()?;
        ACTIVE.set(Some(shared.clone()));
        Some(Self {
            shared,
            writer: Some(writer),
        })
    }
}

impl Drop for TerminalWait {
    fn drop(&mut self) {
        ACTIVE.set(None);
        let (state, wake) = &*self.shared;
        state.lock().unwrap().ended = true;
        wake.notify_one();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn watch(shared: &Shared, asking: fn() -> bool, mut say: impl FnMut(&str, bool)) {
    let (state, wake) = &**shared;
    let mut state = state.lock().unwrap();
    while !state.ended {
        state = if let Some(step) = &mut state.step {
            let now = Instant::now();
            let line = step.line(now, asking());
            let delay = step.next.saturating_duration_since(now);
            if let Some(line) = line {
                say(&line, std::mem::take(&mut state.inline));
            }
            wake.wait_timeout(state, delay).unwrap().0
        } else {
            wake.wait(state).unwrap()
        };
    }
}

pub struct Step {
    slot: Option<(Shared, Option<Timing>)>,
}

pub fn step(subject: impl Into<String>) -> Step {
    replace(Some(subject))
}

/// A prompt or an interactive display already has the person's attention.
pub fn pause() -> Step {
    replace(None::<String>)
}

fn replace(subject: Option<impl Into<String>>) -> Step {
    let slot = ACTIVE.with_borrow(|active| {
        let shared = active.as_ref()?;
        let (state, wake) = &**shared;
        let prior = std::mem::replace(
            &mut state.lock().unwrap().step,
            subject.map(|subject| Timing::new(subject.into(), Instant::now())),
        );
        wake.notify_one();
        Some((shared.clone(), prior))
    });
    Step { slot }
}

pub fn heard() {
    heard_output(false);
}

pub fn heard_inline() {
    heard_output(true);
}

fn heard_output(inline: bool) {
    ACTIVE.with_borrow(|active| {
        if let Some(shared) = active {
            let (state, wake) = &**shared;
            let mut state = state.lock().unwrap();
            state.inline = inline;
            if let Some(step) = &mut state.step {
                step.heard(Instant::now());
            }
            wake.notify_one();
        }
    });
}

impl Drop for Step {
    fn drop(&mut self) {
        if let Some((shared, mut prior)) = self.slot.take() {
            let (state, wake) = &*shared;
            if let Some(step) = &mut prior {
                step.heard(Instant::now());
            }
            state.lock().unwrap().step = prior;
            wake.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piped_check_holds_nothing_but_its_result() {
        assert!(!wanted(false, true, false));
        assert!(wanted(false, true, true));
        assert!(wanted(false, false, false));
        assert!(!wanted(true, false, true));
    }

    #[test]
    fn upgrade_wait_names_the_step_at_growing_intervals_and_resets_after_output() {
        let began = Instant::now();
        let mut time = Timing::new("the Credential Vault to start".into(), began);
        let at = |s| began + Duration::from_secs(s);
        for (quiet, tick) in [(4, 5), (14, 15), (29, 30), (59, 60), (119, 120)] {
            assert_eq!(time.line(at(quiet), false), None);
            assert_eq!(
                time.line(at(tick), false).unwrap(),
                format!("Waiting for the Credential Vault to start ({tick} s).")
            );
        }
        time.heard(at(179));
        assert_eq!(time.line(at(183), false), None);
        assert!(time.line(at(184), false).is_some());
        // A password question that lasts longer than the next line's time.
        assert_eq!(time.line(at(195), true), None);
        assert_eq!(time.line(at(199), false), None);
        assert!(time.line(at(200), false).is_some());
    }
}
