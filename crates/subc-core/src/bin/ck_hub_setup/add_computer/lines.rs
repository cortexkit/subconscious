//! What `ck account` says while it adds this computer, one JSON object a line.

use std::fmt;

use ck_ui::setup::AddCode;
use serde_json::Value;

use super::super::super::terminal_safe_string;

const DIGITS: usize = 12;

/// Text that is for the person's eyes only and must not reach a log.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Private(pub(super) String);

impl fmt::Debug for Private {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(private)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// The code to show until `expires_at_ms`.
    Add {
        code: AddCode,
        expires_at_ms: u64,
        connect_only: bool,
    },
    /// A device has read the code, which is used up now.
    Taken,
    Confirm {
        /// Once this computer is out of the account, no other device of the person can
        /// add a computer.
        last_approver: bool,
    },
    ConfirmEarlierWork,
    WaitsForDevice {
        by: Option<String>,
    },
    /// An earlier run came as far as the account, and this one goes on there.
    Resumed,
    Added(Added),
    /// The person's "Continue" counts from now on.
    Accepted {
        asks: bool,
    },
    Done(Added),
    Refused(Refusal),
    /// The browser gets `open`. `url` is where it leads.
    Link {
        url: Private,
        open: Private,
        phrase: Option<String>,
    },
    SignedIn {
        account_name: Option<String>,
    },
    /// The digits that approve a computer that signed in.
    ApprovalCode(Private),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in super::super) struct Added {
    pub(in super::super) account_name: Option<String>,
    /// The device that allowed it.
    pub(in super::super) by: Option<String>,
    /// The person's other computers, and whether each is connected.
    pub(in super::super) works_with: Vec<(String, bool)>,
    /// When the other computers let this one in, if they don't do so at once.
    pub(in super::super) waits_until_ms: Option<u64>,
    /// Whether a person on this computer has said that the account is theirs.
    pub(in super::super) accepted: bool,
    pub(in super::super) work_stays_apart: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) code: String,
    pub(super) message: String,
    pub(super) retry_after_s: Option<u64>,
    pub(super) account_name: Option<String>,
}

fn text(line: &Value, name: &str) -> Option<String> {
    line[name]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(terminal_safe_string)
}

fn added(line: &Value) -> Added {
    let works_with = line["works_with"].as_array().into_iter().flatten();
    Added {
        account_name: text(line, "account_name"),
        by: text(line, "by"),
        works_with: works_with
            .filter_map(|computer| Some((text(computer, "name")?, computer["connected"] == true)))
            .collect(),
        waits_until_ms: line["waits_until_ms"].as_u64(),
        // A program that doesn't ask for it has nothing to wait for.
        accepted: line["accepted"].as_bool().unwrap_or(true),
        work_stays_apart: false,
    }
}

/// Reads one line. `Ok(None)` is an event that this version doesn't know, and `Err`
/// a line that this program can't have meant.
pub(super) fn parse(line: &[u8]) -> Result<Option<Event>, ()> {
    let line: Value = serde_json::from_slice(line).map_err(|_| ())?;
    if !line.is_object() {
        return Err(());
    }
    let twelve = |name: &str| {
        line[name]
            .as_str()
            .filter(|code| code.len() == DIGITS && code.bytes().all(|b| b.is_ascii_digit()))
            .ok_or(())
    };
    Ok(Some(match line["event"].as_str() {
        Some("add") => Event::Add {
            code: AddCode::new(twelve("digits")?, line["qr"].as_str().ok_or(())?),
            expires_at_ms: line["expires_at_ms"].as_u64().ok_or(())?,
            connect_only: line["connect_only"] == true,
        },
        Some("taken") => Event::Taken,
        Some("confirm") if line["for"] == "earlier_work" => Event::ConfirmEarlierWork,
        Some("confirm") => Event::Confirm {
            last_approver: line["last_approver"] == true,
        },
        Some("waiting") if line["for"] == "device" => Event::WaitsForDevice {
            by: text(&line, "by"),
        },
        Some("resumed") => Event::Resumed,
        Some("added") => Event::Added(added(&line)),
        Some("accepted") => Event::Accepted {
            asks: line["asks"] == true,
        },
        Some("done") => Event::Done(Added {
            work_stays_apart: line["work_stays_apart"] == true,
            ..added(&line)
        }),
        Some("refused") => Event::Refused(Refusal {
            code: line["code"].as_str().unwrap_or_default().to_owned(),
            message: text(&line, "message").ok_or(())?,
            retry_after_s: line["retry_after_s"].as_u64(),
            account_name: text(&line, "account_name"),
        }),
        Some("link") => Event::Link {
            url: Private(text(&line, "url").ok_or(())?),
            open: Private(text(&line, "open").ok_or(())?),
            phrase: text(&line, "comparison_phrase"),
        },
        Some("signed_in") => Event::SignedIn {
            account_name: text(&line, "account_name"),
        },
        Some("code") => Event::ApprovalCode(Private(twelve("code")?.to_owned())),
        _ => return Ok(None),
    }))
}
