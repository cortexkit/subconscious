use std::time::Duration;

use serde::Serialize;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    super::{prepare::Failure, reconcile::Completion, serving::Serving},
    subc_control::DaemonPrepareUpgradeReply,
};

#[cfg(unix)]
pub(super) mod pipe;

/// Both name a service that may no longer be the one that approved.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) const CONNECTION_LOST: &str = "staged_connection_lost";
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) const CONNECTION_FILE_CHANGED: &str = "connection_file_changed";

const OUTPUT_WAIT: Duration = Duration::from_secs(1);
const UNKNOWN_EXIT: i32 = 5;

#[cfg(any(target_os = "linux", target_os = "macos"))]
const NOT_SENT: (&str, &str, i32) = ("placement", "not_sent", 6);

// Stay within the POSIX minimum atomic pipe-write size, including the newline.
const MAX_LINE_BYTES: usize = 512;

#[derive(Serialize)]
pub(super) struct Final {
    state: &'static str,
    phase: &'static str,
    outcome: &'static str,
    attempt_id: Option<String>,
    reason: Option<String>,
    /// The service's own `detail.reason`, when it sent one with its error code.
    detail: Option<String>,
    /// What runs now. Null only on success.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    serving: Option<Serving>,
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    serving: &'static str,
    #[serde(skip)]
    exit: i32,
    /// The connection or its file changed after approval, so the service may
    /// have been restarted into the placed file. Only finding the original
    /// program still running proves that nothing happened.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[serde(skip)]
    service_may_have_changed: bool,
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
            detail: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            serving: (exit != 0).then_some(Serving::Unknown),
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            serving: "unknown",
            exit,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            service_may_have_changed: false,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn succeeded(&self) -> bool {
        self.exit == 0
    }

    /// Add what is running now to a line that isn't a success.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn with_serving(mut self, serving: Serving) -> Self {
        if self.succeeded() {
            return self;
        }
        self.serving = Some(serving);
        if self.service_may_have_changed && serving == Serving::Original {
            (self.phase, self.outcome, self.exit) = NOT_SENT;
        }
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn with_detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail;
        self
    }

    pub(super) fn refused(reason: impl Into<String>) -> Self {
        Self::new(("prepare", "refused", 3), None, Some(reason.into()))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn prepare_failed(failure: Failure) -> Self {
        match failure {
            Failure::Refused { code, detail } => Self::refused(code).with_detail(detail),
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

    pub(super) fn not_sent(self, reason: &'static str) -> Final {
        let service_may_have_changed = matches!(reason, CONNECTION_LOST | CONNECTION_FILE_CHANGED);
        let verdict = if service_may_have_changed {
            ("placement", "unknown", UNKNOWN_EXIT)
        } else {
            NOT_SENT
        };
        Final {
            service_may_have_changed,
            ..Final::new(verdict, Some(self.0), Some(reason.into()))
        }
    }

    pub(super) fn reconciled(self, completion: Completion) -> Final {
        let mut detail = None;
        let (verdict, reason) = match completion {
            Completion::Rejected {
                code,
                detail: cause,
            } => {
                detail = cause;
                (("commit", "rejected", 7), Some(code))
            }
            Completion::HandoverFailed(stage) => (("handover", "failed", 4), Some(stage)),
            Completion::HealthFailed(reason) => (("health", "failed", 4), Some(reason.into())),
            Completion::Unknown(reason) => {
                (("commit", "unknown", UNKNOWN_EXIT), Some(reason.into()))
            }
            Completion::Upgraded => (("health", "upgraded", 0), None),
        };
        Final::new(verdict, Some(self.0), reason).with_detail(detail)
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
