use std::future::Future;
use std::io::{self, Write};
use std::process::Output;

use chrono::Local;
use tokio::time::{self, Instant};

use super::{
    import_question, listen_for_interrupt, Command, DateTime, Deserialize, Duration, KeyId, Offer,
    Question, Stdio, Summary, Utc, Value, CONFLICT, PENDING, STATUS_TIMEOUT,
};

const BEFORE: &str =
    "Confirm here first. Then approve on a device that you use with your other computer.";
const WAITING: &str =
    "Approve it on your phone or your other computer. Setup goes on by itself after two minutes.";
const MANUAL: &str =
    "Setup couldn't bring over the recovery key; use the 24 words or the password-protected file.";
const DECLINED: &str = "The recovery key request was declined.";
const EXPIRED: &str = "The recovery key request expired.";
const CANCELLED: &str = "The recovery key request was cancelled.";
const NO_APPROVER: &str = "Nobody can allow it on your other computer right now. Open Alfonso there (0.4.0 or newer), then try again.";
const NOT_REACHED: &str = "Setup couldn't reach your other computer. Switch it on and check that it's online, then try again.";
const NOT_VERIFIED: &str = "Verification wasn't approved on this computer.";
/// What the person can change right away, so that a second try makes sense.
const WORTH_ANOTHER_TRY: [&str; 4] = [NO_APPROVER, NOT_REACHED, NOT_VERIFIED, EXPIRED];
const POLL: Duration = Duration::from_secs(2);
const APPROVAL_WAIT: Duration = Duration::from_secs(120);
const FIND_REQUEST: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State {
    Requesting,
    Waiting,
    Approved,
    Committing,
    Stored,
    Declined,
    Expired,
    Cancelled,
    Interrupted,
    Failed,
    Unfinished,
    #[serde(other)]
    Unknown,
}

impl State {
    fn open(self) -> bool {
        matches!(
            self,
            Self::Requesting | Self::Waiting | Self::Approved | Self::Committing
        )
    }

    fn refusal(self) -> &'static str {
        match self {
            Self::Declined => DECLINED,
            Self::Expired => EXPIRED,
            Self::Cancelled => CANCELLED,
            Self::Interrupted => "The recovery key request was interrupted.",
            Self::Unfinished => PENDING,
            _ => MANUAL,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Transfer {
    request_id: String,
    state: State,
    expires_at_ms: i64,
}

#[derive(Deserialize)]
struct TransferStatus {
    recovery_key_id: KeyId,
    recovery_transfer: Option<Transfer>,
}

impl TransferStatus {
    fn confirms(&self, id: &str) -> bool {
        self.recovery_key_id.0.as_deref() == Some(id)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Receipt(Transfer),
    Stored,
    AlreadyKept,
    Unconfirmed(Option<String>),
    Refused(&'static str),
}

fn command_reply(success: bool, stdout: &[u8]) -> Reply {
    let Ok(result) = serde_json::from_slice::<Value>(stdout) else {
        return Reply::Refused(MANUAL);
    };
    if success {
        return match result["state"].as_str() {
            Some("stored") => Reply::Stored,
            Some("already_kept") => Reply::AlreadyKept,
            _ => match serde_json::from_value::<Transfer>(result) {
                Ok(transfer) if transfer.state.open() => Reply::Receipt(transfer),
                _ => Reply::Refused(MANUAL),
            },
        };
    }
    let line = match result["error"]["code"].as_str() {
        Some("recovery_transfer_unconfirmed") => {
            return Reply::Unconfirmed(result["request_id"].as_str().map(str::to_owned));
        }
        Some("recovery_no_approver") => NO_APPROVER,
        Some("recovery_peer_unreachable") => NOT_REACHED,
        Some(
            "recovery_no_offer"
            | "recovery_offer_unusable"
            | "recovery_offers_unknown"
            | "recovery_key_not_offered",
        ) => "Setup couldn't get the key from your other computer; open it or use the 24 words.",
        Some("transfer_computer_removed") => {
            "Your other computer was removed from Connected Devices."
        }
        Some("recovery_selection_required") => CONFLICT,
        Some("vault_not_running") => "The Credential Vault isn't running on this computer.",
        Some("vault_locked") => "The Credential Vault is locked on this computer.",
        Some("recovery_transfer_declined") => DECLINED,
        Some("recovery_transfer_expired") => EXPIRED,
        Some("recovery_transfer_cancelled") => CANCELLED,
        Some("recovery_change_unfinished") => PENDING,
        Some("store_error") => "This computer couldn't save the recovery key.",
        Some("recovery_key_exists") => "This computer already has a recovery key.",
        Some("recovery_key_unreadable") => "This computer couldn't read its recovery key.",
        Some("transfer_receiver_busy") => {
            "This computer is already working on a recovery key request."
        }
        Some("admin_refused") => NOT_VERIFIED,
        _ => MANUAL,
    };
    Reply::Refused(line)
}

pub(super) fn approval_deadline(expires: DateTime<Utc>, alfonso: bool) -> String {
    let local = expires.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z");
    let result = if alfonso {
        "Alfonso shows the result under Sign-ins & keys, or run \"ck auth status\"."
    } else {
        "Run \"ck auth status\" to see the result."
    };
    format!("Approve it on your phone or your other computer until {local}. {result}")
}

#[derive(Debug, PartialEq, Eq)]
enum Import {
    Words,
    File,
    Done(Summary),
}

fn transfer_is_offered(supported: bool, may_ask: bool, in_stream: bool) -> bool {
    supported && may_ask && !in_stream
}

fn offer_import(
    transfer: bool,
    mut ask: impl FnMut(Question) -> Result<Option<usize>, String>,
    mut start: impl FnMut() -> Result<Summary, &'static str>,
) -> Result<Import, String> {
    let (mut transfer, mut failed) = (transfer, None);
    let answer = loop {
        let answer = ask(import_question(transfer, failed))?;
        match answer {
            Some(0) if transfer => match start() {
                Ok(summary) => return Ok(Import::Done(summary)),
                Err(line) => (transfer, failed) = (WORTH_ANOTHER_TRY.contains(&line), Some(line)),
            },
            other if transfer => break other.map(|index| index - 1),
            other => break other,
        }
    };
    Ok(match answer {
        Some(0) => Import::Words,
        Some(1) => Import::File,
        _ => Import::Done(Summary::NotNow),
    })
}

impl Offer<'_> {
    pub(super) fn ask_import(&mut self, id: &str, transfer: bool) -> Result<Summary, String> {
        let picked = offer_import(
            transfer_is_offered(transfer, self.may_ask, self.session.stream().is_some()),
            |question| Self::ask_on_terminal(self.session, question),
            || self.start_transfer(id),
        )?;
        match picked {
            Import::Words => self.run_on_terminal(Some(id), false),
            Import::File => self.run_on_terminal(Some(id), true),
            Import::Done(summary) => Ok(summary),
        }
    }

    fn start_transfer(&self, id: &str) -> Result<Summary, &'static str> {
        let result = self.session.with_terminal(|| {
            let mut interrupt = listen_for_interrupt().map_err(|_| MANUAL)?;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(transfer_from_vault(
                    || self.ck(),
                    id,
                    interrupt.recv(),
                    |line| {
                        let _ = writeln!(io::stdout().lock(), "{line}");
                    },
                ))
            })
        });
        result
            .unwrap_or(Err(MANUAL))
            .inspect_err(|line| self.session.important(line))
    }
}

async fn transfer_from_vault(
    ck: impl Fn() -> Command,
    id: &str,
    interrupt: impl Future<Output = Option<()>>,
    mut tell: impl FnMut(&'static str),
) -> Result<Summary, &'static str> {
    let read = || read_status(ck());
    let before = time::timeout(STATUS_TIMEOUT, read()).await.ok().flatten();
    tell(BEFORE);
    let output = start_command(ck(), id).await.map_err(|_| MANUAL)?;
    let reply = command_reply(output.status.success(), &output.stdout);
    finish_reply(reply, id, before.as_ref(), read, interrupt, tell).await
}

async fn start_command(ck: Command, id: &str) -> io::Result<Output> {
    // Keep the terminal for the vault's password question, but don't show the JSON receipt.
    tokio::process::Command::from(ck)
        .args([
            "auth",
            "recovery-key",
            "import",
            "--from-other-computer",
            "--expect-id",
            id,
            "--json",
        ])
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?
        .wait_with_output()
        .await
}

async fn read_status(ck: Command) -> Option<TransferStatus> {
    let output = tokio::process::Command::from(ck)
        .args(["auth", "status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?
        .wait_with_output()
        .await
        .ok()?;
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())?
}

fn confirm(
    status: Option<&TransferStatus>,
    id: &str,
    summary: Summary,
) -> Result<Summary, &'static str> {
    status
        .filter(|status| status.confirms(id))
        .map(|_| summary)
        .ok_or(MANUAL)
}

async fn finish_reply<F: Future<Output = Option<TransferStatus>>>(
    reply: Reply,
    id: &str,
    before: Option<&TransferStatus>,
    mut read: impl FnMut() -> F,
    interrupt: impl Future<Output = Option<()>>,
    mut tell: impl FnMut(&'static str),
) -> Result<Summary, &'static str> {
    tokio::pin!(interrupt);
    let transfer = match reply {
        Reply::Refused(line) => return Err(line),
        Reply::Stored | Reply::AlreadyKept => {
            let status = time::timeout(STATUS_TIMEOUT, read()).await.ok().flatten();
            let summary = if reply == Reply::Stored {
                Summary::Imported
            } else {
                Summary::Kept
            };
            return confirm(status.as_ref(), id, summary);
        }
        Reply::Receipt(transfer) => transfer,
        Reply::Unconfirmed(request) => {
            let found = tokio::select! {
                biased;
                _ = &mut interrupt => return Ok(Summary::NotSetUp),
                found = poll(FIND_REQUEST, Duration::ZERO, &mut read, |status| {
                    let transfer = status.recovery_transfer.as_ref()?;
                    // Without a receipt, an older attempt could still be on the status page.
                    let matches_request = match request.as_deref() {
                        Some(request) => transfer.request_id == request,
                        None => before.is_some_and(|before| {
                            before.recovery_transfer.as_ref().is_none_or(|old| old.request_id != transfer.request_id)
                        }),
                    };
                    (matches_request && (transfer.state.open() || transfer.state == State::Stored)).then_some(status)
                }) => found,
            };
            let mut status = found.ok_or(MANUAL)?;
            let transfer = status
                .recovery_transfer
                .take()
                .expect("poll found a transfer");
            if transfer.state == State::Stored {
                return confirm(Some(&status), id, Summary::Imported);
            }
            transfer
        }
    };
    let mut expires = DateTime::from_timestamp_millis(transfer.expires_at_ms).ok_or(MANUAL)?;
    tell(WAITING);
    let outcome = tokio::select! {
        biased;
        _ = &mut interrupt => None,
        result = poll(APPROVAL_WAIT, POLL, read, |status| {
            let current = status.recovery_transfer.as_ref()?;
            if current.request_id != transfer.request_id {
                return None;
            }
            if current.state.open() {
                if let Some(new_expiry) = DateTime::from_timestamp_millis(current.expires_at_ms) {
                    expires = new_expiry;
                }
                None
            } else if current.state == State::Stored {
                Some(confirm(Some(&status), id, Summary::Imported))
            } else {
                Some(Err(current.state.refusal()))
            }
        }) => result,
    };
    outcome.unwrap_or(Ok(Summary::WaitingForApproval(expires)))
}

async fn poll<T, F: Future<Output = Option<TransferStatus>>>(
    limit: Duration,
    first: Duration,
    mut read: impl FnMut() -> F,
    mut check: impl FnMut(TransferStatus) -> Option<T>,
) -> Option<T> {
    let start = Instant::now();
    let deadline = start + limit;
    let mut ticks = time::interval_at(start + first, POLL);
    ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    time::timeout_at(deadline, async {
        loop {
            ticks.tick().await;
            if Instant::now() >= deadline {
                break None;
            }
            // A slow computer needs more than one pause for the answer.
            if let Some(result) = time::timeout(STATUS_TIMEOUT, read())
                .await
                .ok()
                .flatten()
                .and_then(&mut check)
            {
                break Some(result);
            }
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests;
