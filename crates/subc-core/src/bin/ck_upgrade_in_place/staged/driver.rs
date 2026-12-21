use std::{
    io::{self, ErrorKind},
    os::fd::AsFd,
    time::Duration,
};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use serde::Serialize;
use subc_control::DaemonCommitUpgradeRequest;
use subc_os::child_spawn::monotonic_ns;
use tokio::time::{self, Instant};

use super::{
    prepare::{self, Failure, PinnedClient, Prepared},
    reconcile,
    results::{pipe::Pipe, Final, Signalled},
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
        return Final::refused("staged_upgrade_requires_pipes");
    };
    if let Err(reason) = check_output(&output) {
        return Final::refused(reason);
    }
    match prepare::prepare(options).await {
        Ok(prepared) => {
            drive(prepared, &input, &output, &|| {
                monotonic_ns().map_err(|_| "monotonic_clock_unavailable")
            })
            .await
        }
        Err(failure) => Final::prepare_failed(failure),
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
    match dispatch(&mut prepared, output, &deadline).await {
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
    check_live(&prepared.client, output, deadline)?;
    output
        .write_line_checked(&line, deadline.until, EXPIRED, || {
            check_binding(&prepared.client, output, deadline)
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
        check_live(client, output, deadline)?;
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

async fn dispatch(
    prepared: &mut Prepared,
    output: &Pipe,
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
            Ok(Err(_)) => return Err("staged_connection_lost"),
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
    output: &Pipe,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(), &'static str> {
    client
        .check_record()
        .map_err(|_| "connection_file_changed")?;
    check_live(client, output, deadline)
}

fn check_live(
    client: &PinnedClient,
    output: &Pipe,
    deadline: &Deadline<'_, impl Fn() -> Result<u64, &'static str>>,
) -> Result<(), &'static str> {
    // After the prepare reply and before sending commit, no reply is due.
    // Treat incoming data, EOF or an error as a loss of the idle connection.
    if !poll_events(PollFd::new(&client.stream, PollFlags::IN))
        .is_some_and(|events| events.is_empty())
    {
        return Err("staged_connection_lost");
    }
    check_output(output)?;
    deadline.check()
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

#[cfg(all(test, target_os = "linux"))]
mod tests;
