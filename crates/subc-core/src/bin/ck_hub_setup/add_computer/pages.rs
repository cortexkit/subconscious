//! The words of the pages that add this computer.

use ck_ui::setup::{AddCode, Page};

use super::super::super::stop_for_update::local_clock_time;
use super::{lines::Private, Added, Way};

pub(super) const ADD: &str = "Add this computer";
const CONNECT: &str = "Connect with your other computers";
pub(super) const NOT_FINISHED: &str = "Setup couldn't finish adding this computer.";
pub(super) const NOT_TAKEN_OUT: &str = "Setup couldn't take this computer out of the account.";
pub(super) const OUT: &str = "This computer is out of the account again.";
pub(super) const VERIFY_TO_UNDO: &str = "Verify it's you to undo this.";
pub(super) const VERIFY_TO_TAKE_OUT: &str =
    "Verify it's you to take this computer out of the other account.";
pub(super) const LAST_APPROVER: &str = "None of your other devices can add a computer after this.";
const VERIFY_EARLIER_WORK: &str = "This computer was in another account. Confirm that it's you to bring its chats, saved keys and permissions along.";
const WORK_STAYS_APART: &str = "Your earlier work on this computer stays apart. To bring it in, run `ck callosum use-shared-permissions`.";
const LISTED: usize = 8;

/// How far the program is, for the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Shows {
    Starting,
    Code {
        code: AddCode,
        expires_at_ms: u64,
    },
    Taken,
    Confirm {
        last_approver: bool,
    },
    EarlierWork,
    WaitsForDevice {
        by: Option<String>,
    },
    GoesOn,
    Added(Added),
    Link {
        address: Private,
        opened: bool,
        phrase: Option<String>,
    },
    SignedIn {
        account_name: Option<String>,
    },
    ApprovalCode {
        digits: Private,
    },
}

pub(super) fn title(connect_only: bool) -> &'static str {
    if connect_only {
        CONNECT
    } else {
        ADD
    }
}

/// The page while the program runs. `verify` is what "Verify it's you" is for when
/// the computer leaves an account.
pub(super) fn follow(way: Way, shows: &Shows, connect_only: bool, verify: &str) -> Page {
    let mut lines: Vec<String> = Vec::new();
    let mut page = Page::new(title(connect_only), &[], &[]);
    let choices: &[&str] = match (way, shows) {
        (_, Shows::Added(_)) | (Way::Accept | Way::Leave, _) => &[],
        (Way::Code, _) => &["Sign in instead", "Later"],
        (Way::SignIn, _) => &["Show a code instead", "Later"],
    };
    match shows {
        Shows::Starting => lines.push(
            match way {
                Way::Code => "Getting a code…",
                Way::SignIn => "Opening the sign-in…",
                Way::Accept => "Connecting with your other computers…",
                Way::Leave => "Taking this computer out of the account…",
            }
            .into(),
        ),
        Shows::Code { code, .. } => page.code = Some(code.clone()),
        Shows::Taken => lines.push("Now allow it on your device.".into()),
        Shows::Confirm { last_approver } if way == Way::Leave => {
            lines.push(verify.into());
            if *last_approver {
                lines.push(LAST_APPROVER.into());
            }
        }
        Shows::Confirm { .. } => lines.push("Verify it's you to show the code.".into()),
        Shows::EarlierWork => lines.push(VERIFY_EARLIER_WORK.into()),
        Shows::WaitsForDevice { by } => lines.push(format!(
            "Waiting for your {}. Open Alfonso there once more.",
            by.as_deref().unwrap_or("device")
        )),
        Shows::GoesOn => lines.push("Going on where this computer was added…".into()),
        Shows::Added(added) => {
            page.lead = Some(added_sentence(added));
            lines.push("Finishing…".into());
        }
        Shows::Link {
            address,
            opened,
            phrase,
        } => {
            lines.push(if *opened {
                "Sign in on the page that opens in your browser. Its address, only for you to read:"
                    .into()
            } else {
                "Open this address in a browser on this computer, and sign in there:".into()
            });
            lines.push(address.0.clone());
            if let Some(phrase) = phrase {
                lines.push(String::new());
                lines.push(format!("The page shows the same as here: {phrase}"));
            }
        }
        Shows::SignedIn { account_name } => lines.push(joins(account_name.as_deref())),
        Shows::ApprovalCode { digits } => {
            lines.push("On another device of yours, open Computers in Alfonso, look for this computer under Device approvals, and type this code:".into());
            lines.push(String::new());
            let groups: Vec<_> = (0..digits.0.len())
                .step_by(4)
                .filter_map(|at| digits.0.get(at..at + 4))
                .collect();
            lines.push(groups.join(" "));
        }
    }
    page.lines = lines;
    page.choices = choices.iter().map(|choice| (*choice).to_owned()).collect();
    page
}

fn joins(account_name: Option<&str>) -> String {
    format!("This computer joins {}.", account(account_name))
}

pub(super) fn one_moment(connect_only: bool) -> Page {
    Page::new(title(connect_only), &["One moment…"], &[])
}

fn account(name: Option<&str>) -> String {
    name.map_or_else(
        || "an account without a name".into(),
        |name| format!("{name}'s account"),
    )
}

fn added_sentence(added: &Added) -> String {
    let by = added
        .by
        .as_ref()
        .map_or_else(String::new, |by| format!(", allowed on {by}"));
    format!(
        "This computer is added to {}{by}.",
        account(added.account_name.as_deref())
    )
}

pub(super) fn waits_sentence(added: &Added) -> Option<String> {
    added.waits_until_ms.map(|at| {
        format!(
            "For your safety it works with your other computers from {}.",
            local_clock_time(at)
        )
    })
}

/// The page on which the person says that the account is theirs.
pub(super) fn last(added: &Added, connect_only: bool) -> Page {
    let mut page = Page::new(
        title(connect_only),
        &[],
        &["Continue", "That's wrong: undo it"],
    );
    page.lead = Some(added_sentence(added));
    if !added.accepted {
        page.lines
            .push("Continue only if this is your account. Until then nothing is shared.".into());
    }
    let waits = waits_sentence(added);
    let only_names = waits.is_some() || !added.accepted;
    if let Some(waits) = waits {
        page.lines.push(waits);
    }
    if added.works_with.is_empty() {
        return page;
    }
    page.lines.push(String::new());
    page.lines.push(
        if only_names {
            "It will work with:"
        } else {
            "It works with:"
        }
        .into(),
    );
    for (name, connected) in added.works_with.iter().take(LISTED) {
        page.lines.push(if only_names || *connected {
            format!("  {name}")
        } else {
            format!("  {name} (connects when it's on)")
        });
    }
    let more = added.works_with.len().saturating_sub(LISTED);
    if more > 0 {
        page.lines.push(format!("  and {more} more"));
    }
    // Computers that are added with a code connect with those added later, and
    // nobody is asked about each of them. So the yes on this page covers them too.
    page.lines.push("  and computers that you add later".into());
    page
}

pub(super) fn undo(added: &Added, had_own_keys: bool) -> Page {
    let from = added
        .account_name
        .as_ref()
        .map_or_else(|| "the account".into(), |name| format!("{name}'s account"));
    let mut page = Page::new(
        ADD,
        &[&format!("This takes the computer out of {from} again.")],
        &["Undo it", "Go back"],
    );
    if had_own_keys && added.accepted {
        page.lines.push(
            "Sign-ins and keys that your other computers got from this one stay there.".into(),
        );
    }
    page.selected = 1;
    page
}

pub(super) fn in_other_account() -> Page {
    let mut page = Page::new(
        ADD,
        &["This computer is in another account now. Adding it here takes it out of that one."],
        &["Take it out and add it here", "Leave it as it is"],
    );
    page.selected = 1;
    page
}

pub(super) fn already_in(account_name: Option<&str>) -> String {
    format!(
        "This computer is in {} already.",
        account_name.map_or_else(|| "your account".into(), |name| account(Some(name)))
    )
}

fn list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [name] => (*name).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The same for setup's last lines, once the person has said that the account is theirs.
pub(super) fn summary(added: &Added) -> String {
    let mut line = format!(
        "This computer is added to {}.",
        account(added.account_name.as_deref())
    );
    if added.work_stays_apart {
        line.push(' ');
        line.push_str(WORK_STAYS_APART);
    }
    if let Some(waits) = waits_sentence(added) {
        line.push_str(&format!(" {waits} It goes on by itself then."));
        return line;
    }
    let names = |connected| -> Vec<&str> {
        let computers = added.works_with.iter();
        computers
            .filter(|computer| computer.1 == connected)
            .map(|computer| computer.0.as_str())
            .collect()
    };
    let (on, off) = (names(true), names(false));
    if !on.is_empty() {
        line.push_str(&format!(" Works with {}.", list(&on)));
    }
    if !off.is_empty() {
        line.push_str(&format!(
            " {} {}.",
            list(&off),
            if off.len() == 1 {
                "connects when it's on"
            } else {
                "connect when they're on"
            }
        ));
    }
    line
}
