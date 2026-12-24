use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const TEXT: &str = "approve a request from module: write (requested by a local program)";
const QUICK: Duration = Duration::from_millis(1199);
const SLOW: Duration = Duration::from_millis(1200);

/// Counts how often the platform's own handle was withdrawn.
#[derive(Default)]
struct PlatformHandle(AtomicUsize);

impl Withdraw for PlatformHandle {
    fn withdraw(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// When the caller withdraws, relative to one attempt.
#[derive(Clone, Copy, PartialEq)]
enum CallerWithdraws {
    Never,
    BeforePrompt,
    WhileShown,
}

/// One scripted attempt of the system: how long it prepares, how long its
/// prompt stays up and how it ends.
struct Attempt {
    prepares: Duration,
    shown_for: Duration,
    outcome: Outcome,
    withdraws: CallerWithdraws,
}

fn attempt(shown_for: Duration, outcome: Outcome) -> Attempt {
    Attempt {
        prepares: Duration::ZERO,
        shown_for,
        outcome,
        withdraws: CallerWithdraws::Never,
    }
}

struct Run {
    outcome: Outcome,
    /// Attempts started, including one that ended before its prompt appeared.
    started: usize,
    /// The text of every prompt that appeared.
    shown: Vec<String>,
    /// Handles the caller received.
    published: usize,
    /// Withdrawals that reached each attempt's own handle.
    withdrawals: Vec<usize>,
}

/// Play the script. The clock moves only by what the attempts say, and
/// `time_limit` is the caller's deadline measured from the start.
fn run(script: Vec<Attempt>, time_limit: Option<Duration>) -> Run {
    let start = Instant::now();
    let clock = Cell::new(start);
    let advance = |by| clock.set(clock.get() + by);
    let received = Arc::new(Mutex::new(Vec::<Arc<dyn Withdraw>>::new()));
    let withdraw = || {
        let handle = Arc::clone(&received.lock().unwrap()[0]);
        handle.withdraw();
    };
    let mut script = VecDeque::from(script);
    let mut handles = Vec::new();
    let mut shown = Vec::new();

    let outcome = prompt_again_after_quick_decline(
        TEXT,
        time_limit.map(|limit| start + limit),
        &|| clock.get(),
        Box::new({
            let received = Arc::clone(&received);
            move |handle| received.lock().unwrap().push(handle)
        }),
        |text, before_prompt, publish| {
            let attempt = script.pop_front().expect("no further attempt expected");
            let own = Arc::new(PlatformHandle::default());
            handles.push(Arc::clone(&own));
            if attempt.withdraws == CallerWithdraws::BeforePrompt {
                withdraw();
            }
            publish(own);
            advance(attempt.prepares);
            if !before_prompt() {
                return Outcome::ProviderError;
            }
            shown.push(text.to_owned());
            advance(attempt.shown_for);
            if attempt.withdraws == CallerWithdraws::WhileShown {
                withdraw();
            }
            attempt.outcome
        },
    );
    let published = received.lock().unwrap().len();
    Run {
        outcome,
        started: handles.len(),
        shown,
        published,
        withdrawals: handles
            .iter()
            .map(|handle| handle.0.load(Ordering::Relaxed))
            .collect(),
    }
}

fn mac_error(failure: LocalAuthenticationFailure, code: isize) -> Outcome {
    Outcome::LocalAuthenticationError {
        failure,
        domain: "com.apple.LocalAuthentication".into(),
        code,
    }
}

#[test]
fn quick_decline_then_approval_approves() {
    for decline in [
        Outcome::Declined,
        mac_error(LocalAuthenticationFailure::Declined, -2),
    ] {
        let run = run(
            vec![attempt(QUICK, decline), attempt(QUICK, Outcome::Approved)],
            None,
        );
        assert_eq!(run.outcome, Outcome::Approved);
        assert_eq!(run.shown, [TEXT, TEXT]);
        assert_eq!(run.published, 1, "one handle covers both prompts");
    }
}

#[test]
fn second_quick_decline_is_final() {
    let second = mac_error(LocalAuthenticationFailure::Declined, -2);
    let run = run(
        vec![
            attempt(QUICK, Outcome::Declined),
            attempt(QUICK, second.clone()),
        ],
        None,
    );
    assert_eq!(run.outcome, second);
    assert_eq!(run.shown.len(), 2);
}

#[test]
fn slow_decline_is_an_answer() {
    let run = run(
        vec![
            attempt(SLOW, Outcome::Declined),
            attempt(QUICK, Outcome::Approved),
        ],
        None,
    );
    assert_eq!(run.outcome, Outcome::Declined);
    assert_eq!(run.started, 1);
}

#[test]
fn time_before_the_prompt_appears_does_not_make_a_decline_slow() {
    let run = run(
        vec![
            Attempt {
                prepares: Duration::from_secs(4),
                ..attempt(QUICK, Outcome::Declined)
            },
            attempt(QUICK, Outcome::Approved),
        ],
        None,
    );
    assert_eq!(run.outcome, Outcome::Approved);
}

#[test]
fn withdrawal_before_the_second_attempt_starts_none() {
    let run = run(
        vec![
            Attempt {
                withdraws: CallerWithdraws::WhileShown,
                ..attempt(QUICK, Outcome::Declined)
            },
            attempt(QUICK, Outcome::Approved),
        ],
        None,
    );
    assert_eq!(run.outcome, Outcome::Declined);
    assert_eq!(run.started, 1);
    assert_eq!(run.withdrawals, [1]);
}

#[test]
fn withdrawal_while_the_second_prompt_is_prepared_shows_none() {
    let run = run(
        vec![
            attempt(QUICK, Outcome::Declined),
            Attempt {
                withdraws: CallerWithdraws::BeforePrompt,
                ..attempt(QUICK, Outcome::Approved)
            },
        ],
        None,
    );
    assert_eq!(run.outcome, Outcome::Declined);
    assert_eq!(run.started, 2);
    assert_eq!(run.shown.len(), 1);
}

#[test]
fn withdrawal_reaches_the_second_prompt() {
    let run = run(
        vec![
            attempt(QUICK, Outcome::Declined),
            Attempt {
                withdraws: CallerWithdraws::WhileShown,
                ..attempt(QUICK, Outcome::ProviderError)
            },
        ],
        None,
    );
    assert_eq!(run.outcome, Outcome::ProviderError);
    assert_eq!(run.withdrawals, [0, 1]);
}

#[test]
fn second_prompt_needs_two_seconds_before_the_deadline() {
    let two_seconds = Duration::from_secs(2);
    for (left, prompts) in [
        (two_seconds - Duration::from_millis(1), 1),
        (two_seconds, 2),
    ] {
        let run = run(
            vec![
                attempt(QUICK, Outcome::Declined),
                attempt(QUICK, Outcome::Approved),
            ],
            Some(QUICK + left),
        );
        assert_eq!(run.started, prompts, "{left:?} left");
        assert_eq!(run.outcome == Outcome::Approved, prompts == 2);
    }
}

#[test]
fn slow_preparation_can_use_up_the_time_for_a_second_prompt() {
    let run = run(
        vec![
            attempt(QUICK, Outcome::Declined),
            Attempt {
                prepares: Duration::from_secs(4),
                ..attempt(QUICK, Outcome::Approved)
            },
        ],
        Some(Duration::from_secs(6)),
    );
    assert_eq!(run.outcome, Outcome::Declined);
    assert_eq!(run.started, 2);
    assert_eq!(run.shown.len(), 1);
}

#[test]
fn every_other_outcome_is_returned_at_once() {
    for outcome in [
        Outcome::Approved,
        Outcome::AuthorizedWithoutPrompt,
        Outcome::ProviderError,
        Outcome::ProviderErrorWithReason {
            reason: "root_user",
        },
        Outcome::NoPresence,
        Outcome::UnsupportedPlatform,
        Outcome::SetupRequired,
        mac_error(LocalAuthenticationFailure::NoPresence, -4),
        mac_error(LocalAuthenticationFailure::ProviderError, -9),
    ] {
        let run = run(
            vec![
                attempt(Duration::ZERO, outcome.clone()),
                attempt(QUICK, Outcome::Declined),
            ],
            None,
        );
        assert_eq!(run.outcome, outcome);
        assert_eq!(run.started, 1, "{outcome:?}");
    }
}

#[test]
fn decline_without_a_prompt_is_not_asked_again() {
    let mut started = 0;
    let outcome =
        prompt_again_after_quick_decline(TEXT, None, &Instant::now, Box::new(|_| {}), |_, _, _| {
            started += 1;
            Outcome::Declined
        });
    assert_eq!(outcome, Outcome::Declined);
    assert_eq!(started, 1);
}

/// Keeps the level and every field of each event.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Events {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {field}={value:?}"));
            }
        }
        let mut fields = Fields(event.metadata().level().to_string());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn asking_again_logs_one_debug_line_without_the_prompt_text() {
    let events = Events::default();
    // With a single listener, `tracing` asks only the thread that reaches a log
    // line first whether anyone wants it. If that's another test, which listens to
    // nothing, the line stays off for everyone. With two, all listeners are asked.
    let _second_listener = tracing::Dispatch::new(Events::default());
    tracing::subscriber::with_default(events.clone(), || {
        run(
            vec![
                attempt(QUICK, Outcome::Declined),
                attempt(QUICK, Outcome::Declined),
            ],
            None,
        );
        run(vec![attempt(SLOW, Outcome::Declined)], None);
    });
    let events = events.0.lock().unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].starts_with("DEBUG"), "{events:?}");
    assert!(events[0].contains("asking once more"), "{events:?}");
    assert!(events[0].contains("declined_after_ms=1199"), "{events:?}");
    assert!(!events[0].contains(TEXT), "{events:?}");
}
