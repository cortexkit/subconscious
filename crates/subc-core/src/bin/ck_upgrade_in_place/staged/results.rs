use std::time::Duration;

use serde::Serialize;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    super::{prepare::Failure, reconcile::Completion},
    subc_control::DaemonPrepareUpgradeReply,
};

#[cfg(unix)]
pub(super) mod pipe;

const OUTPUT_WAIT: Duration = Duration::from_secs(1);
const UNKNOWN_EXIT: i32 = 5;

// Stay within the POSIX minimum atomic pipe-write size, including the newline.
const MAX_LINE_BYTES: usize = 512;

#[derive(Serialize)]
pub(super) struct Final {
    state: &'static str,
    phase: &'static str,
    outcome: &'static str,
    attempt_id: Option<String>,
    reason: Option<String>,
    #[serde(skip)]
    exit: i32,
}

impl Final {
    fn new(
        (phase, outcome, exit): (&'static str, &'static str, i32),
        attempt_id: Option<String>,
        reason: Option<String>,
    ) -> Self {
        Self {
            state: "final",
            phase,
            outcome,
            attempt_id,
            reason: reason.map(|reason| {
                let reason = reason.trim();
                if reason.is_empty() || reason.len() > 96 || reason.chars().any(char::is_control) {
                    "staged_upgrade_reason_unavailable".into()
                } else {
                    reason.into()
                }
            }),
            exit,
        }
    }

    pub(super) fn refused(reason: impl Into<String>) -> Self {
        Self::new(("prepare", "refused", 3), None, Some(reason.into()))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn prepare_failed(failure: Failure) -> Self {
        match failure {
            Failure::Refused(code) => Self::refused(code),
            Failure::Unknown(reason) => Self::new(
                ("prepare", "unknown", UNKNOWN_EXIT),
                None,
                Some(reason.into()),
            ),
        }
    }

    pub(super) async fn emit(self) -> i32 {
        self.emit_with(write_stdout).await
    }

    pub(super) async fn emit_with(self, write_line: impl AsyncFnOnce(Vec<u8>) -> bool) -> i32 {
        let Ok(mut line) = serde_json::to_vec(&self) else {
            return UNKNOWN_EXIT;
        };
        line.push(b'\n');
        if line.len() <= MAX_LINE_BYTES && write_line(line).await {
            self.exit
        } else {
            UNKNOWN_EXIT
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct Signalled(String);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Signalled {
    /// Capture the prepared id only after the complete approval line was written.
    pub(super) fn after_approved_line(approval: &DaemonPrepareUpgradeReply) -> Self {
        Self(approval.attempt_id().into())
    }

    pub(super) fn not_sent(self, reason: impl Into<String>) -> Final {
        Final::new(
            ("placement", "not_sent", 6),
            Some(self.0),
            Some(reason.into()),
        )
    }

    pub(super) fn reconciled(self, completion: Completion) -> Final {
        let (verdict, reason) = match completion {
            Completion::Rejected(code) => (("commit", "rejected", 7), Some(code)),
            Completion::HandoverFailed(stage) => (("handover", "failed", 4), Some(stage)),
            Completion::HealthFailed(reason) => (("health", "failed", 4), Some(reason.into())),
            Completion::Unknown(reason) => {
                (("commit", "unknown", UNKNOWN_EXIT), Some(reason.into()))
            }
            Completion::Upgraded => (("health", "upgraded", 0), None),
        };
        Final::new(verdict, Some(self.0), reason)
    }
}

#[cfg(unix)]
async fn write_stdout(line: Vec<u8>) -> bool {
    use std::{io::stdout, os::fd::AsFd};

    let deadline = tokio::time::Instant::now() + OUTPUT_WAIT;
    match pipe::Pipe::new(stdout().as_fd()) {
        Ok(pipe) => pipe.write_line(&line, deadline).await,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
async fn write_stdout(line: Vec<u8>) -> bool {
    use std::{io::Write, thread};

    // Only the unsupported-platform refusal can reach this path. Keep a stuck
    // stdout write off the runtime; the staged dispatcher exits on timeout.
    let (done, receiver) = tokio::sync::oneshot::channel();
    if thread::Builder::new()
        .spawn(move || {
            let mut out = std::io::stdout().lock();
            let _ = done.send(out.write_all(&line).and_then(|()| out.flush()).is_ok());
        })
        .is_err()
    {
        return false;
    }
    matches!(
        tokio::time::timeout(OUTPUT_WAIT, receiver).await,
        Ok(Ok(true))
    )
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
