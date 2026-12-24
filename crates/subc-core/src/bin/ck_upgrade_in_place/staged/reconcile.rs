use std::{
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
};

use serde_json::Value;
use subc_control::{
    upgrade_in_place::{
        UPGRADE_BUSY, UPGRADE_EXECUTABLE_MISMATCH, UPGRADE_FAILED, UPGRADE_IN_PLACE_UNSUPPORTED,
        UPGRADE_NOT_PREPARED, UPGRADE_SIGNATURE_MISMATCH, UPGRADE_TARGET_INCOMPATIBLE,
    },
    ClientControlRequest, DaemonUpgradeExpectedBuild, DaemonUpgradeReceipt,
};
use subc_protocol::{ErrorBody, Frame, FrameType};
use tokio::{
    io::AsyncRead,
    time::{self, Instant},
};

use super::super::super::CONTROL_RESPONSE_TIMEOUT;
use super::super::{
    cohort_live, read, unix_ms, ModuleDisposition, POLL_INTERVAL, POLL_WAIT, REPLY_WAIT,
};
use super::prepare::{
    bounded_code, detail_reason, read_correlated, round_trip, PinnedClient, Prepared,
    StartupIdentity,
};

mod strict_json;

#[derive(Debug, PartialEq, Eq)]
pub(in super::super::super) enum Completion {
    Rejected {
        code: String,
        detail: Option<String>,
    },
    HandoverFailed(String),
    HealthFailed(&'static str),
    Unknown(&'static str),
    Upgraded,
}

/// What a matching receipt promised: the build to expect, and every module the
/// service was keeping or restarting when it handed over.
#[derive(Clone)]
struct Promise {
    build: DaemonUpgradeExpectedBuild,
    cohort: BTreeSet<String>,
}

enum ReplyEvidence {
    Receipt(Promise),
    Final(Completion),
}

struct Commit<'a> {
    attempt_id: &'a str,
    digest: &'a str,
    original: &'a StartupIdentity,
    called_at_ms: u64,
    promise: Option<Promise>,
}

/// A commit whose result isn't known yet, for a caller that can wait longer
/// than one round of polls.
pub(super) struct Sent {
    path: PathBuf,
    attempt_id: String,
    digest: String,
    original: StartupIdentity,
    called_at_ms: u64,
    promise: Option<Promise>,
}

impl Sent {
    /// Read the reply. A final one says all there is to know.
    pub(super) async fn after_dispatch(
        mut prepared: Prepared,
        commit_corr: u64,
        called_at_ms: u64,
    ) -> Result<Self, Completion> {
        let attempt_id = prepared.approval.attempt_id().to_owned();
        let reply = receive_reply(&mut prepared.client.stream, commit_corr, &attempt_id).await;
        let promise = match reply {
            Some(ReplyEvidence::Final(completion)) => return Err(completion),
            Some(ReplyEvidence::Receipt(promise)) => Some(promise),
            None => None,
        };
        Ok(Self {
            path: prepared.client.path().to_owned(),
            attempt_id,
            digest: prepared.approval.executable_sha256().to_owned(),
            original: prepared.identity,
            called_at_ms,
            promise,
        })
    }

    /// One round of polls, about a minute.
    pub(super) async fn poll(&self) -> Completion {
        let commit = Commit {
            attempt_id: &self.attempt_id,
            digest: &self.digest,
            original: &self.original,
            called_at_ms: self.called_at_ms,
            promise: self.promise.clone(),
        };
        poll_until(&self.path, &commit).await
    }
}

/// Reconcile once the commit write may have begun, even when it returned an error.
/// `called_at_ms` is the wall-clock time recorded immediately before the sole write.
pub(in super::super::super) async fn after_dispatch(
    prepared: Prepared,
    commit_corr: u64,
    called_at_ms: u64,
) -> Completion {
    match Sent::after_dispatch(prepared, commit_corr, called_at_ms).await {
        Ok(sent) => sent.poll().await,
        Err(completion) => completion,
    }
}

async fn receive_reply(
    stream: &mut (impl AsyncRead + Unpin),
    corr: u64,
    attempt_id: &str,
) -> Option<ReplyEvidence> {
    let deadline = Instant::now() + REPLY_WAIT;
    let frame = time::timeout_at(deadline, read_correlated(stream, corr, deadline))
        .await
        .ok()?
        .ok()?;
    if Instant::now() >= deadline {
        return None;
    }
    reply_evidence(&frame, attempt_id)
}

fn reply_evidence(frame: &Frame, attempt_id: &str) -> Option<ReplyEvidence> {
    match frame.header.ty {
        FrameType::Response => {
            let receipt: DaemonUpgradeReceipt = serde_json::from_slice(&frame.body).ok()?;
            if receipt.attempt_id() != attempt_id
                || receipt.expected.core_version.trim().is_empty()
                || receipt
                    .expected
                    .build_git_sha
                    .as_ref()
                    .is_some_and(|sha| sha.trim().is_empty())
            {
                return None;
            }
            Some(ReplyEvidence::Receipt(Promise {
                build: receipt.expected,
                cohort: receipt
                    .carried
                    .into_iter()
                    .chain(receipt.restarting)
                    .collect(),
            }))
        }
        FrameType::Error => {
            let body = strict_json::decode(&frame.body)?;
            if body["detail"]["attempt_id"] != attempt_id {
                return None;
            }
            let error: ErrorBody = read(&body)?;
            if !bounded_code(&error.code) {
                return None;
            }
            let detail = detail_reason(&error);
            let completion = if error.code == UPGRADE_FAILED {
                Completion::HandoverFailed(reason(&body["detail"]["stage"], UPGRADE_FAILED))
            } else if refused_before_handover(&error.code, detail.as_deref()) {
                Completion::Rejected {
                    code: error.code,
                    detail,
                }
            } else {
                return None;
            };
            Some(ReplyEvidence::Final(completion))
        }
        _ => None,
    }
}

/// Whether the service sends this error only before a hand-over can begin, so
/// that nothing more can happen to the attempt. Everything else must be polled
/// for: another upgrade or a shutdown is already replacing or ending the
/// service, and an error `ck` doesn't know may describe a hand-over that began.
fn refused_before_handover(code: &str, detail: Option<&str>) -> bool {
    match code {
        UPGRADE_BUSY => matches!(
            detail,
            Some("settings" | "module_lifecycle" | "retained_children" | "correlation")
        ),
        UPGRADE_NOT_PREPARED
        | UPGRADE_IN_PLACE_UNSUPPORTED
        | UPGRADE_EXECUTABLE_MISMATCH
        | UPGRADE_SIGNATURE_MISMATCH
        | UPGRADE_TARGET_INCOMPATIBLE
        | "unsupported_control_frame"
        | "config_gated" => true,
        _ => false,
    }
}

fn reason(stage: &Value, fallback: &str) -> String {
    stage
        .as_str()
        .filter(|stage| bounded_code(stage))
        .unwrap_or(fallback)
        .into()
}

enum PollEvidence {
    Final(Completion),
    /// The new program runs, but it holds at least one module back. A held
    /// module can still recover, so this isn't final before the deadline.
    Blocked,
    CheckRoster(Vec<ModuleDisposition>),
}

enum Poll {
    Final(Completion),
    Blocked,
    Pending,
}

async fn poll_until(path: &Path, commit: &Commit<'_>) -> Completion {
    let deadline = crate::ck_upgrade_in_place::staged_clock::deadline(POLL_WAIT);
    // What the last finished poll saw.
    let mut blocked = false;
    let result = time::timeout_at(deadline, async {
        while Instant::now() < deadline {
            blocked = match poll_once(path, commit).await.unwrap_or(Poll::Pending) {
                Poll::Final(completion) => return Some(completion),
                Poll::Blocked => true,
                Poll::Pending => false,
            };
            time::sleep(POLL_INTERVAL).await;
        }
        None
    })
    .await;
    if Instant::now() < deadline {
        if let Ok(Some(completion)) = result {
            return completion;
        }
    }
    if blocked {
        Completion::HealthFailed("blocked")
    } else {
        Completion::Unknown("upgrade_completion_unconfirmed")
    }
}

async fn poll_once(path: &Path, commit: &Commit<'_>) -> Option<Poll> {
    // Exec can replace both the address and authentication data. Only the path
    // remains pinned; connect reads that file anew and tries its first endpoint.
    let mut client = PinnedClient::connect(path.to_owned()).await.ok()?;
    let described = observation(&mut client, ClientControlRequest::ServerDescribe {}).await?;
    match describe_evidence(&described, commit, unix_ms())? {
        PollEvidence::Final(completion) => Some(Poll::Final(completion)),
        PollEvidence::Blocked => Some(Poll::Blocked),
        PollEvidence::CheckRoster(cohort) => {
            let roster = observation(&mut client, ClientControlRequest::SupervisorList {}).await?;
            roster_live(&cohort, &roster).then_some(Poll::Final(Completion::Upgraded))
        }
    }
}

pub(super) async fn observation(
    client: &mut PinnedClient,
    request: ClientControlRequest,
) -> Option<Value> {
    let frame = client.request_frame(&request).ok()?;
    let reply = round_trip(&mut client.stream, &frame, CONTROL_RESPONSE_TIMEOUT)
        .await
        .ok()?;
    observation_body(&reply)
}

fn observation_body(reply: &Frame) -> Option<Value> {
    if reply.header.ty != FrameType::Response {
        return None;
    }
    strict_json::decode(&reply.body)
}

fn roster_live(cohort: &[ModuleDisposition], roster: &Value) -> bool {
    let Some(rows) = roster["modules"].as_array() else {
        return false;
    };
    let mut ids = HashSet::new();
    roster["op"] == "supervisor.list"
        && rows
            .iter()
            .all(|row| row["module_id"].as_str().is_some_and(|id| ids.insert(id)))
        && cohort_live(cohort, &roster["modules"])
}

fn describe_evidence(described: &Value, commit: &Commit<'_>, now_ms: u64) -> Option<PollEvidence> {
    let counters = &described["counters"];
    let attempt = &counters["last_upgrade"];
    if described["op"] != "server.describe" || attempt["attempt_id"] != commit.attempt_id {
        return None;
    }

    let pid: u32 = read(&described["pid"])?;
    if pid == 0 {
        return None;
    }
    let stage = &attempt["stage"];
    let outcome = attempt["outcome"].as_str()?;
    if stage == "daemon_restarted_cold" {
        let started_at = now_ms.checked_sub(described["uptime_ms"].as_u64()?)?;
        return (outcome == "failed"
            && pid != commit.original.pid
            && started_at >= commit.called_at_ms)
            .then(|| {
                PollEvidence::Final(Completion::HandoverFailed("daemon_restarted_cold".into()))
            });
    }
    if pid != commit.original.pid {
        return None;
    }
    match outcome {
        "failed" => {
            return Some(PollEvidence::Final(Completion::HandoverFailed(reason(
                stage,
                UPGRADE_FAILED,
            ))))
        }
        "upgraded" => (),
        _ => return None,
    }

    // Establish which program answers before believing what it says about its
    // modules: until then the report could belong to another program.
    let identity: StartupIdentity = read(&counters["daemon_identity"])?;
    let same_image = identity.pid == commit.original.pid
        && identity.executable == commit.original.executable
        && identity.executable_sha256 == commit.digest;
    let expected_build = commit.promise.as_ref().is_none_or(|Promise { build, .. }| {
        identity.core_version == build.core_version && identity.build_git_sha == build.build_git_sha
    });
    if !same_image || !expected_build {
        return None;
    }

    let modules: Vec<ModuleDisposition> = read(&attempt["modules"])?;
    let mut ids = HashSet::new();
    if !modules.iter().all(|module| ids.insert(&module.id)) {
        return None;
    }
    if modules.iter().any(|module| module.disposition == "blocked") {
        return Some(PollEvidence::Blocked);
    }
    // A module the service was still running at the hand-over must come out of
    // it running too. Kept modules may have been restarted instead. The roster
    // check that follows covers only modules in this report, so one missing
    // here would otherwise be forgotten.
    let accounted_for = commit
        .promise
        .as_ref()
        .is_none_or(|Promise { cohort, .. }| {
            cohort.iter().all(|id| {
                modules.iter().any(|module| {
                    module.id == *id && matches!(&*module.disposition, "resumed" | "restarted")
                })
            })
        });
    accounted_for.then_some(PollEvidence::CheckRoster(modules))
}

#[cfg(test)]
mod tests;
