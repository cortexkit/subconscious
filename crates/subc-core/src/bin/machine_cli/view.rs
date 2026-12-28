//! What `ck machine` says about each state.

use chrono::{DateTime, Local, Utc};
use subc_control::machine::{MachineState, MachineStatusReply, MachineStep};

use super::decide::state_word;

/// The desktop app Alfonso shows the same words for the two choices.
pub(super) const REPLACES_OLD: &str = "This computer replaces the old one. Your work goes on here. Some providers may ask you to sign in again. Don't use CortexKit on the old one again, and erase it before you give it away.";
pub(super) const KEEP_BOTH: &str = "Keep both computers. This one starts empty and joins the old one, like any further computer. Your Fonsos stay there, and you can move them. What was copied is moved aside, not deleted.";
const USE_AGAIN: &str = "Use this computer again. Your work goes on here. Some providers may ask you to sign in again. Don't use CortexKit on the other one again.";
const REPLACEMENT_HAS_ITS_OWN_KEY: &str =
    "Do this only if you've removed the other one from your account.";
const KEEP_BOTH_AFTER_REPLACEMENT: &str = "Keep both computers. This one starts empty and joins the other one, like any further computer. Your Fonsos stay there, and you can move them. What is here is moved aside, not deleted.";
const NOT_YET: &str = "This CortexKit can't do that yet.";

pub(super) const COUNTS: &str = "This computer counts now.";
pub(super) const ACCOUNT_PENDING: &str =
    "This computer counts. Your account hears it as soon as Connected Devices is signed in.";
pub(super) const READY_FOR_SIGN_IN: &str = "This computer is ready for your sign-in.";
pub(super) const SIGN_IN: &str = "ck account login --pair";
pub(super) const FINISH_SIGN_IN: &str = "One step is left: sign in with ck account login --pair. Until then nothing else runs here, and your other computer goes on.";

/// What the person can decide in this state, and what this `ck` can carry out.
pub(super) fn choices(state: &MachineState) -> &'static [&'static str] {
    match state {
        MachineState::Copied => &["replaces_old", "keep_both"],
        MachineState::Replaced => &["use_again", "keep_both"],
        _ => &[],
    }
}

/// The command that goes on with a choice that isn't finished.
pub(super) fn go_on(state: &MachineState) -> &'static str {
    match state {
        MachineState::Replaced => "ck machine use-again",
        _ => "ck machine replaces-old",
    }
}

pub(super) const CAN: &[&str] = &["replaces_old", "use_again"];

pub(super) fn text(status: &MachineStatusReply) -> String {
    let undecided_vault = status
        .pending
        .is_some_and(|pending| pending.step == MachineStep::Vault);
    let account = status
        .pending
        .is_some_and(|pending| pending.step == MachineStep::Account);
    match status.state {
        MachineState::Copied | MachineState::Replaced if undecided_vault => {
            let chosen = if status.state == MachineState::Copied {
                "You chose that this computer replaces the old one, but that isn't finished. Nothing runs here until then."
            } else {
                "You chose to use this computer again, but that isn't finished. Nothing runs here until then."
            };
            format!(
                "{chosen}\n\n  Go on:         {}\n  Decide again:  ck machine undecide",
                go_on(&status.state)
            )
        }
        MachineState::Copied => [
            "This CortexKit was copied from another computer. Nothing runs here until you say which one counts.".to_owned(),
            choice("replaces-old", REPLACES_OLD, &[]),
            choice("keep-both", KEEP_BOTH, &[NOT_YET]),
        ]
        .join("\n\n"),
        MachineState::Replaced => {
            let when = status
                .replaced
                .and_then(|replaced| day(replaced.at_ms))
                .map_or_else(String::new, |day| format!(" on {day}"));
            let own_key = status.replaced.is_some_and(|replaced| !replaced.same_key);
            let warning: &[&str] = if own_key {
                &[REPLACEMENT_HAS_ITS_OWN_KEY]
            } else {
                &[]
            };
            [
                format!("Another computer took this one's place{when}. Nothing runs here."),
                choice("use-again", USE_AGAIN, warning),
                choice("keep-both", KEEP_BOTH_AFTER_REPLACEMENT, &[NOT_YET]),
            ]
            .join("\n\n")
        }
        MachineState::Ok if account => {
            format!("{ACCOUNT_PENDING}\nmachine id: {}", status.machine_id)
        }
        _ if status.state.needs_sign_in() => [
            "One step is left before CortexKit runs here.".to_owned(),
            command(SIGN_IN, "Your other computer goes on until you have signed in here. Then it stops, and everything starts here.", &[]),
            choice("undecide", "Leave it as it was: the other computer counts.", &[]),
        ].join("\n\n"),
        _ => format!("machine id: {}", status.machine_id),
    }
}

fn choice(verb: &str, sentences: &str, more: &[&str]) -> String {
    command(&format!("ck machine {verb}"), sentences, more)
}

fn command(command: &str, sentences: &str, more: &[&str]) -> String {
    let text = std::iter::once(sentences)
        .chain(more.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    let mut lines = vec![format!("  {command}")];
    let columns = terminal_size::terminal_size().map_or(80, |(width, _)| usize::from(width.0));
    lines.extend(wrapped(&text, columns.clamp(40, 100) - 6).map(|line| format!("      {line}")));
    lines.join("\n")
}

fn wrapped(text: &str, columns: usize) -> impl Iterator<Item = String> {
    let mut lines = vec![String::new()];
    for word in text.split(' ') {
        let line = lines.last_mut().expect("there is always a line");
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > columns {
            lines.push(word.to_owned());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    lines.into_iter()
}

fn day(at_ms: u64) -> Option<String> {
    let at = DateTime::<Utc>::from_timestamp_millis(i64::try_from(at_ms).ok()?)?;
    Some(at.with_timezone(&Local).format("%-d %B %Y").to_string())
}

/// The one more line of `ck machine show`.
pub(super) fn state_line(status: &MachineStatusReply) -> String {
    let word = match &status.state {
        MachineState::Ok => "this computer counts".to_owned(),
        MachineState::Copied => "copied from another computer; run ck machine".to_owned(),
        MachineState::Replaced => "another computer took its place; run ck machine".to_owned(),
        state if state.needs_sign_in() => {
            subc_control::machine::COMPUTER_NEEDS_SIGN_IN_SENTENCE.into()
        }
        MachineState::NoSystemId => {
            "this computer has no lasting id of its own, so a copy can't be noticed".to_owned()
        }
        other => state_word(other),
    };
    format!("state:    {word}")
}
