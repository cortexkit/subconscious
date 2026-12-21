use std::{collections::HashSet, path::Path};

use serde_json::Value;
use subc_control::{
    upgrade_in_place::UPGRADE_FAILED, ClientControlRequest, DaemonUpgradeExpectedBuild,
    DaemonUpgradeReceipt,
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
    bounded_code, read_correlated, round_trip, PinnedClient, Prepared, StartupIdentity,
};

mod strict_json;

#[derive(Debug, PartialEq, Eq)]
pub(in super::super::super) enum Completion {
    Rejected(String),
    HandoverFailed(String),
    HealthFailed(&'static str),
    Unknown(&'static str),
    Upgraded,
}

enum ReplyEvidence {
    Receipt(DaemonUpgradeExpectedBuild),
    Final(Completion),
}

struct Commit<'a> {
    attempt_id: &'a str,
    digest: &'a str,
    original: &'a StartupIdentity,
    called_at_ms: u64,
    expected: Option<DaemonUpgradeExpectedBuild>,
}

/// Reconcile once the commit write may have begun, even when it returned an error.
/// `called_at_ms` is the wall-clock time recorded immediately before the sole write.
pub(in super::super::super) async fn after_dispatch(
    mut prepared: Prepared,
    commit_corr: u64,
    called_at_ms: u64,
) -> Completion {
    let attempt_id = prepared.approval.attempt_id();
    let reply = receive_reply(&mut prepared.client.stream, commit_corr, attempt_id).await;
    let expected = match reply {
        Some(ReplyEvidence::Final(completion)) => return completion,
        Some(ReplyEvidence::Receipt(build)) => Some(build),
        None => None,
    };
    let path = prepared.client.path().to_owned();
    drop(prepared.client);
    let commit = Commit {
        attempt_id,
        digest: prepared.approval.executable_sha256(),
        original: &prepared.identity,
        called_at_ms,
        expected,
    };
    poll_until(&path, &commit).await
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
            Some(ReplyEvidence::Receipt(receipt.expected))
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
            let completion = if error.code == UPGRADE_FAILED {
                Completion::HandoverFailed(reason(&body["detail"]["stage"], UPGRADE_FAILED))
            } else {
                Completion::Rejected(error.code)
            };
            Some(ReplyEvidence::Final(completion))
        }
        _ => None,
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
    CheckRoster(Vec<ModuleDisposition>),
}

async fn poll_until(path: &Path, commit: &Commit<'_>) -> Completion {
    let deadline = crate::ck_upgrade_in_place::staged_clock::deadline(POLL_WAIT);
    let result = time::timeout_at(deadline, async {
        while Instant::now() < deadline {
            if let Some(completion) = poll_once(path, commit).await {
                return Some(completion);
            }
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
    Completion::Unknown("upgrade_completion_unconfirmed")
}

async fn poll_once(path: &Path, commit: &Commit<'_>) -> Option<Completion> {
    // Exec can replace both the address and authentication data. Only the path
    // remains pinned; connect reads that file anew and tries its first endpoint.
    let mut client = PinnedClient::connect(path.to_owned()).await.ok()?;
    let described = observation(&mut client, ClientControlRequest::ServerDescribe {}).await?;
    match describe_evidence(&described, commit, unix_ms())? {
        PollEvidence::Final(completion) => Some(completion),
        PollEvidence::CheckRoster(cohort) => {
            let roster = observation(&mut client, ClientControlRequest::SupervisorList {}).await?;
            roster_live(&cohort, &roster).then_some(Completion::Upgraded)
        }
    }
}

async fn observation(client: &mut PinnedClient, request: ClientControlRequest) -> Option<Value> {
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

    let modules: Vec<ModuleDisposition> = read(&attempt["modules"])?;
    let mut ids = HashSet::new();
    if !modules.iter().all(|module| ids.insert(&module.id)) {
        return None;
    }
    if modules.iter().any(|module| module.disposition == "blocked") {
        return Some(PollEvidence::Final(Completion::HealthFailed("blocked")));
    }
    let identity: StartupIdentity = read(&counters["daemon_identity"])?;
    let same_image = identity.pid == commit.original.pid
        && identity.executable == commit.original.executable
        && identity.executable_sha256 == commit.digest;
    let expected_build = commit.expected.as_ref().is_none_or(|build| {
        identity.core_version == build.core_version && identity.build_git_sha == build.build_git_sha
    });
    (same_image && expected_build).then_some(PollEvidence::CheckRoster(modules))
}

#[cfg(test)]
mod tests;
