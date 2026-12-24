use std::{
    io::{self, ErrorKind},
    os::fd::AsFd,
    time::Duration,
};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use serde::Serialize;
use subc_control::DaemonCommitUpgradeRequest;
use tokio::time::{self, Instant};

use super::{
    prepare::{self, Failure, PinnedClient, Prepared},
    reconcile,
    results::{pipe::Pipe, Final, Signalled, CONNECTION_FILE_CHANGED, CONNECTION_LOST},
    serving::{Installation, Serving},
    Options,
};

const COMMIT_LINE: &[u8; 7] = b"commit\n";
const WATCH_INTERVAL: Duration = Duration::from_millis(50);
const EXPIRED: &str = "staged_approval_expired";

pub(super) async fn run(options: Options) -> Final {
    let (Ok(input), Ok(output)) = (
        Pipe::input(io::stdin().as_fd()),
        Pipe::new(io::stdout().as_fd()),
    ) else {
        // Without a pipe on stdout the final line can't be written at all, so
        // the parent would see only an exit code. Say why where it can be read.
        eprintln!(
            "ck: staged upgrade refused (staged_upgrade_requires_pipes): stdin and stdout must \
             both be pipes, not sockets, files or a terminal"
        );
        return Final::refused("staged_upgrade_requires_pipes");
    };
    if let Err(reason) = check_output(&output) {
        return Final::refused(reason);
    }
    let mut installation = None;
    let result =
        match prepare::prepare(options, &mut installation, parent_gone(&input, &output)).await {
            Ok(prepared) => drive(prepared, &input, &output, &prepare::approval_clock).await,
            Err(failure) => Final::prepare_failed(failure),
        };
    name_what_is_running(result, installation.as_ref()).await
}

/// The issuing connection is closed by now. A line that isn't a success ends
/// with one more read-only look at the service.
async fn name_what_is_running(result: Final, installation: Option<&Installation>) -> Final {
    match installation {
        Some(installation) if !result.succeeded() => {
            result.with_serving(installation.serving().await)
        }
        // The service was never identified, so there is nothing to compare with.
        _ => result.with_serving(Serving::Unknown),
    }
}

/// Resolves once the parent has closed its end of stdin or stdout.
async fn parent_gone(input: &Pipe, output: &Pipe) -> &'static str {
    loop {
        if let Err(reason) = check_output(output).and_then(|()| check_input(input)) {
            return reason;
        }
        time::sleep(WATCH_INTERVAL).await;
    }
}

async fn drive(
    mut prepared: Prepared,
    input: &Pipe,
    output: &Pipe,
    clock: &impl Fn() -> Result<u64, &'static str>,
) -> Final {
    let expires = prepared.approval.expires_at_monotonic_ns();
    let grant = async {
        let deadline = Deadline::new(expires, clock)?;
        signal_approval(&prepared, output, &deadline).await?;
        Ok(deadline)
    }
    .await;
    let deadline = match grant {
        Ok(deadline) => deadline,
        Err(reason) => return Final::prepare_failed(Failure::Unknown(reason)),
    };
    let signalled = Signalled::after_approved_line(&prepared.approval);
    if let Err(reason) = wait_for_commit(input, output, &prepared.client, &deadline).await {
        return signalled.not_sent(reason);
    }
    match dispatch(&mut prepared, Some(output), &deadline).await {
        Ok((corr, called_at_ms)) => {
            signalled.reconciled(reconcile::after_dispatch(prepared, corr, called_at_ms).await)
        }
        Err(reason) => signalled.not_sent(reason),
    }
}

#[derive(Serialize)]
struct Approved<'a> {
    state: &'static str,
    attempt_id: &'a str,
    executable_sha256: &'a str,
}

async fn signal_approval(
    prepared: &Prepared,
    output: &Pipe,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(), &'static str> {
    let mut line = serde_json::to_vec(&Approved {
        state: "approved",
        attempt_id: prepared.approval.attempt_id(),
        executable_sha256: prepared.approval.executable_sha256(),
    })
    .map_err(|_| "invalid_staged_output")?;
    line.push(b'\n');
    check_live(&prepared.client, Some(output), deadline)?;
    output
        .write_line_checked(&line, deadline.until, EXPIRED, || {
            check_binding(&prepared.client, Some(output), deadline)
        })
        .await
}

async fn wait_for_commit(
    input: &Pipe,
    output: &Pipe,
    client: &PinnedClient,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(), &'static str> {
    let mut line = [0; COMMIT_LINE.len()];
    let mut used = 0;
    while used < line.len() {
        check_live(client, Some(output), deadline)?;
        let n = input
            .read_some(&mut line[used..], deadline.next_check())
            .await
            .map_err(|_| "staged_input_unavailable")?;
        match n {
            None => (),
            Some(0) => return Err("staged_input_eof"),
            Some(n) => {
                used += n;
                if line[..used] != COMMIT_LINE[..used] {
                    return Err("invalid_staged_commit_input");
                }
            }
        }
    }
    Ok(())
}

/// Send the commit once. `output` is the parent's pipe, if there is a parent
/// that may have gone.
async fn dispatch(
    prepared: &mut Prepared,
    output: Option<&Pipe>,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(u64, u64), &'static str> {
    let client = &mut prepared.client;
    let request = DaemonCommitUpgradeRequest::new(
        prepared.approval.attempt_id(),
        prepared.approval.executable_sha256(),
    )
    .map_err(|_| "invalid_staged_commit")?;
    let frame = client
        .request_frame(&request)
        .map_err(|_| "invalid_staged_commit")?;
    // The frame was validated by request_frame. Keep the first write explicit
    // so readiness cannot defer it past the last binding and deadline checks.
    let mut bytes = frame.header.encode().to_vec();
    bytes.extend_from_slice(&frame.body);
    loop {
        check_live(client, output, deadline)?;
        match time::timeout_at(deadline.next_check(), client.stream.writable()).await {
            Err(_) => continue,
            Ok(Err(_)) => return Err(CONNECTION_LOST),
            Ok(Ok(())) => (),
        }
        check_binding(client, output, deadline)?;
        let called_at_ms = super::super::unix_ms();
        deadline.check()?;
        match client.stream.try_write(&bytes) {
            Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
            Ok(n) if n > 0 => finish_write(client, &bytes[n..], deadline).await,
            _ => (),
        }
        // Only WouldBlock proves no bytes went out. After any other result,
        // the caller checks what happened without sending another commit.
        return Ok((frame.header.corr, called_at_ms));
    }
}

async fn finish_write(
    client: &PinnedClient,
    mut remaining: &[u8],
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) {
    while !remaining.is_empty() {
        let ready = time::timeout_at(deadline.until, client.stream.writable()).await;
        if !matches!(ready, Ok(Ok(()))) || deadline.check().is_err() {
            return;
        }
        match client.stream.try_write(remaining) {
            Ok(n) if n > 0 => remaining = &remaining[n..],
            Err(err) if err.kind() == ErrorKind::WouldBlock => (),
            _ => return,
        }
    }
}

fn check_binding(
    client: &PinnedClient,
    output: Option<&Pipe>,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(), &'static str> {
    client.check_record().map_err(|_| CONNECTION_FILE_CHANGED)?;
    check_live(client, output, deadline)
}

fn check_live(
    client: &PinnedClient,
    output: Option<&Pipe>,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(), &'static str> {
    // After the prepare reply and before sending commit, no reply is due.
    // Treat incoming data, EOF or an error as a loss of the idle connection.
    if !poll_events(PollFd::new(&client.stream, PollFlags::IN))
        .is_some_and(|events| events.is_empty())
    {
        return Err(CONNECTION_LOST);
    }
    if let Some(output) = output {
        check_output(output)?;
    }
    deadline.check()
}

/// Send the commit for a caller in this process, on the clock of the approval.
pub(super) async fn commit(prepared: &mut Prepared) -> Result<(u64, u64), &'static str> {
    let expires = prepared.approval.expires_at_monotonic_ns();
    let deadline = Deadline::new(expires, &prepare::approval_clock)?;
    dispatch(prepared, None, &deadline).await
}

fn check_output(output: &Pipe) -> Result<(), &'static str> {
    // Darwin needs an event interest to report a closed pipe reader. An open
    // but full pipe may not be writable, so only reject its error/close flags.
    let failed = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
    poll_events(PollFd::new(output, PollFlags::OUT))
        .is_some_and(|events| !events.intersects(failed))
        .then_some(())
        .ok_or("staged_output_unavailable")
}

/// Input that arrives early stays in the pipe for later. Only a closed writer
/// counts here, because no commit can follow it.
fn check_input(input: &Pipe) -> Result<(), &'static str> {
    let failed = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
    poll_events(PollFd::new(input, PollFlags::IN))
        .is_some_and(|events| !events.intersects(failed))
        .then_some(())
        .ok_or("staged_input_eof")
}

fn poll_events(fd: PollFd<'_>) -> Option<PollFlags> {
    let mut fds = [fd];
    poll(&mut fds, Some(&Timespec::default())).ok()?;
    Some(fds[0].revents())
}

struct Deadline<'a, C> {
    expires: u64,
    until: Instant,
    clock: &'a C,
}

impl<'a, C: Fn() -> Result<u64, &'static str>> Deadline<'a, C> {
    fn new(expires: u64, clock: &'a C) -> Result<Self, &'static str> {
        let start = Instant::now();
        let remaining = expires.checked_sub(clock()?).ok_or(EXPIRED)?;
        let until = start
            .checked_add(Duration::from_nanos(remaining))
            .ok_or(EXPIRED)?;
        let deadline = Self {
            expires,
            until,
            clock,
        };
        deadline.check()?;
        Ok(deadline)
    }

    fn check(&self) -> Result<(), &'static str> {
        if (self.clock)()? >= self.expires || Instant::now() >= self.until {
            return Err(EXPIRED);
        }
        Ok(())
    }

    fn next_check(&self) -> Instant {
        self.until.min(Instant::now() + WATCH_INTERVAL)
    }
}

#[cfg(test)]
mod tests;
