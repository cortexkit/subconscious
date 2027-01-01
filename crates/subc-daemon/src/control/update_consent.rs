//! A paired device's signed update approval does not authorize module control. It only
//! lets Connected Devices ask the service to start the approved plan.

use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::update;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::{ffi::OsString, path::Path};
use subc_control::{computer::AcceptedUpdate, UpdatesStatus};
use subc_protocol::{approver::ListedState, update_consent::*};

use crate::{
    config_store::{approvers::device_fingerprint, disk, Approvers},
    update_runs,
};

mod launch;
#[cfg(all(test, feature = "test-support"))]
mod tests;

/// A phone and a computer can be minutes apart. A yes counts only once, for one
/// plan on one computer, so this room costs little.
const SKEW_MS: u64 = 5 * 60_000;
const FRESH_MS: u64 = 10 * 60_000;
const KEEP_MS: u64 = 2 * 60 * 60_000;
const SENDER: (&str, &str) = (
    "updates_sender_not_allowed",
    "Only the current start of Connected Devices can use an update approval.",
);
const NOT_APPROVER: (&str, &str) = (
    "not_an_approver",
    "That device can't approve updates on the computer for this pairing.",
);
const BAD_APPROVAL: (&str, &str) = (
    "bad_approval",
    "The signed approval doesn't match the device, pairing and plan for the computer.",
);
const EXPIRED: (&str, &str) = (
    "approval_expired",
    "The approval is too old. Ask again for the update. If that doesn't help, check the time on both devices.",
);
const CLOCKS: (&str, &str) = (
    "clocks_differ",
    "The clocks of the two devices differ too much. Check the time on both, then ask again for the update.",
);
const NOT_ACCEPTED: (&str, &str) = (
    "not_accepted",
    "The computer doesn't have a kept approval for this update.",
);
const STALE: (&str, &str) = (
    "plan_stale",
    "The update plan changed. Read it again and ask again for the update.",
);
const NOT_DETACHED: (&str, &str) = (
    "not_detached",
    "CortexKit couldn't start the update as a program of its own on this computer. Start it there.",
);
const UNAVAILABLE: (&str, &str) = (
    "update_consent_unavailable",
    "The computer couldn't read or save its update approval. Try again there.",
);
const NOT_STARTED: (&str, &str) = (
    "not_started",
    "The update didn't start. Check the computer and try again.",
);
const BAD_REQUEST: (&str, &str) = (
    "invalid_control_body",
    "The update approval request is not valid.",
);

fn refusal(words: (&str, &str)) -> ErrorBody {
    ErrorBody::new(words.0, words.1)
}

#[derive(Debug, Deserialize, Serialize)]
struct Kept {
    plan_digest: String,
    by: String,
    pairing_id: String,
    signing_key: String,
    computer: String,
    issued_at_ms: String,
    accepted_at_ms: u64,
    good_until_ms: u64,
    statement_digest: String,
    /// An intervening local update invalidates an approval even if it leaves the same plan.
    previous_run: Option<String>,
    /// Written before attempting the launch, reused after a service crash.
    run_id: Option<String>,
    #[serde(default)]
    withdrawn: bool,
    #[serde(default)]
    stale: bool,
}

impl Kept {
    fn read(path: &Path) -> Result<Option<Self>, ErrorBody> {
        disk::read(path)
            .map_err(|error| unavailable(&error))?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(|error| unavailable(&error)))
            .transpose()
    }

    fn save(&self, path: &Path) -> Result<(), ErrorBody> {
        let bytes = serde_json::to_vec(self).map_err(|error| unavailable(&error))?;
        disk::publish(path, &bytes, |_| Ok(())).map_err(|error| unavailable(&error))
    }

    fn expired(&self, now: u64) -> bool {
        now > self.good_until_ms || now.saturating_add(SKEW_MS) < self.accepted_at_ms
    }

    fn accept_reply(&self) -> AcceptReply {
        AcceptReply::new(self.plan_digest.clone(), self.good_until_ms)
    }

    fn matches_run(&self, seen: &update_runs::Seen) -> bool {
        self.run_id.as_deref() == Some(&seen.run.run_id)
            && seen.run.plan_digest.as_deref() == Some(&self.plan_digest)
            && seen.run.extra.get("by").and_then(Value::as_str) == Some(&self.by)
            && seen.run.extra.get("issued_at_ms").and_then(Value::as_str)
                == Some(&self.issued_at_ms)
    }
}

fn unavailable(error: &impl std::fmt::Display) -> ErrorBody {
    tracing::debug!(%error, "could not read or save update consent");
    refusal(UNAVAILABLE)
}

fn approver_keys<'a>(
    list: &'a Approvers,
    device: &'a str,
    pairing: &'a str,
) -> impl Iterator<Item = (&'a String, &'a crate::config_store::approvers::Key)> {
    list.keys.iter().filter(move |(_, key)| {
        key.kind.is_paired_device()
            && key.state == ListedState::Taken
            && key.removed_ms.is_none()
            && key.pairing_id.as_deref() == Some(pairing)
            && device_fingerprint(key.device_key.as_deref()).as_deref() == Some(device)
    })
}

fn may_start(list: Option<&Approvers>, kept: &Kept) -> bool {
    list.is_some_and(|list| {
        list.computer == kept.computer
            && approver_keys(list, &kept.by, &kept.pairing_id)
                .any(|(id, _)| id == &kept.signing_key)
    })
}

fn signed(request: &AcceptRequest, list: &Approvers, now: u64) -> Result<Kept, ErrorBody> {
    let mut keys = approver_keys(list, &request.device, &request.pairing_id).peekable();
    if keys.peek().is_none() {
        return Err(refusal(NOT_APPROVER));
    }
    let statement = URL_SAFE_NO_PAD
        .decode(&request.approval.statement)
        .map_err(|_| refusal(BAD_APPROVAL))?;
    let signature = URL_SAFE_NO_PAD
        .decode(&request.approval.signature)
        .map_err(|_| refusal(BAD_APPROVAL))?;
    // Verify the signed approval before looking for a replay. Time and the current
    // plan are deliberately checked later, only for a new statement.
    let asked = update::Asked::new(
        &list.computer,
        &request.pairing_id,
        &request.plan_digest,
        &request.device,
        None,
    );
    let signing_key = keys
        .find_map(|(id, key)| {
            let key = key.parse()?;
            (key.fingerprint() == *id
                && update::verify_approval(&statement, &signature, &asked, &key).is_ok())
            .then(|| id.clone())
        })
        .ok_or_else(|| refusal(BAD_APPROVAL))?;
    let fields: Value = serde_json::from_slice(&statement).map_err(|_| refusal(BAD_APPROVAL))?;
    let issued_at_ms = fields["issued_at_ms"]
        .as_str()
        .ok_or_else(|| refusal(BAD_APPROVAL))?
        .to_owned();
    Ok(Kept {
        plan_digest: request.plan_digest.clone(),
        by: request.device.clone(),
        pairing_id: request.pairing_id.clone(),
        signing_key,
        computer: list.computer.clone(),
        issued_at_ms,
        accepted_at_ms: now,
        good_until_ms: now.saturating_add(KEEP_MS),
        statement_digest: format!("{:x}", Sha256::digest(statement)),
        previous_run: None,
        run_id: None,
        withdrawn: false,
        stale: false,
    })
}

fn decode<T: DeserializeOwned>(frame: &Frame) -> Result<T, ErrorBody> {
    serde_json::from_slice(&frame.body).map_err(|_| refusal(BAD_REQUEST))
}

fn plan(status: &UpdatesStatus) -> Option<&str> {
    status
        .report
        .as_ref()
        .and_then(|report| report.plan_digest.as_deref())
}

fn latest(status: &UpdatesStatus) -> Option<&str> {
    status.apply.as_ref()?.get("run_id")?.as_str()
}

fn check_eligible(handler: &ControlHandler, status: &UpdatesStatus) -> Result<(), ErrorBody> {
    let eligibility = handler.update_from_here(status);
    match (eligibility.code, eligibility.sentence) {
        (Some(code), Some(message)) => {
            let detail = if code == "update_running" {
                latest(status).map(|id| json!({"run_id": id}))
            } else {
                None
            };
            Err(ErrorBody {
                code,
                message,
                detail,
            })
        }
        _ => Ok(()),
    }
}

pub(crate) fn invalidate_plan(path: &Path, plan_digest: Option<&str>) -> Result<(), ErrorBody> {
    if let Some(mut kept) =
        Kept::read(path)?.filter(|kept| !kept.stale && plan_digest != Some(&kept.plan_digest))
    {
        // Keep the receipt for idempotent accept/start replies, but never let
        // a plan that went away grant permission if it comes back later.
        kept.stale = true;
        kept.save(path)?;
    }
    Ok(())
}

impl ControlHandler {
    pub(super) fn consent_path(&self) -> Result<PathBuf, ErrorBody> {
        self.config_runtime
            .as_ref()
            .ok_or_else(|| refusal(UNAVAILABLE))?
            .update_approvers(|store| Ok(store.update_consent_file()))
            .map_err(|_| refusal(UNAVAILABLE))
    }

    /// The approval that waits here, and the time that was signed, as its text.
    pub(super) fn kept_update(&self, status: &UpdatesStatus) -> Option<(AcceptedUpdate, String)> {
        let kept = Kept::read(&self.consent_path().ok()?).ok()??;
        if kept.stale
            || kept.withdrawn
            || kept.expired(crate::clock::wall_now_ms())
            || latest(status) != kept.previous_run.as_deref()
            || plan(status) != Some(&kept.plan_digest)
        {
            return None;
        }
        let update = AcceptedUpdate {
            plan_digest: kept.plan_digest,
            by: kept.by,
            good_until_ms: kept.good_until_ms,
        };
        Some((update, kept.issued_at_ms))
    }

    pub(super) async fn handle_update_consent(
        &self,
        connection: ConnectionId,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        let result = if frame.header.channel != 0 || !self.approver_sender_allowed(connection) {
            Err(refusal(SENDER))
        } else {
            let _guard = self.updates.consent_lock.lock().await;
            self.update_consent_op(connection, &frame, op).await
        };
        Ok(vec![match result {
            Ok(mut value) => {
                value["op"] = op.into();
                control_response_body_frame(&frame, &value, "update consent")?
            }
            Err(error) => control_error_body_frame(&frame, error)?,
        }])
    }

    async fn update_consent_op(
        &self,
        connection: ConnectionId,
        frame: &Frame,
        op: &str,
    ) -> Result<Value, ErrorBody> {
        // Status samples the persisted run as well as the cached plan. An
        // earlier Connected Devices connection may be replaced during that read.
        let status = self.updates.status_with_current_run(false).await.status;
        if !self.approver_sender_allowed(connection) {
            return Err(refusal(SENDER));
        }
        let path = self.consent_path()?;
        let kept = Kept::read(&path)?;
        let now = crate::clock::wall_now_ms();
        let approvers = || {
            self.config_runtime
                .as_ref()
                .and_then(|owner| owner.read_approvers())
        };
        match op {
            ACCEPT_OP => {
                let request = decode(frame)?;
                let list = approvers().ok_or_else(|| refusal(NOT_APPROVER))?;
                let mut next = signed(&request, &list, now)?;
                if let Some(kept) = &kept {
                    if next.statement_digest == kept.statement_digest {
                        return Ok(json!(kept.accept_reply()));
                    }
                }
                let issued = next
                    .issued_at_ms
                    .parse::<u64>()
                    .map_err(|_| refusal(BAD_APPROVAL))?;
                if issued > now.saturating_add(SKEW_MS) {
                    return Err(refusal(CLOCKS));
                }
                // An earlier yes of the same device can't take the place of its
                // later one. The clocks of two devices say nothing about order.
                if issued < now.saturating_sub(FRESH_MS + SKEW_MS)
                    || kept.as_ref().is_some_and(|kept| {
                        !kept.expired(now)
                            && kept.by == next.by
                            && kept
                                .issued_at_ms
                                .parse::<u64>()
                                .is_ok_and(|prior| issued <= prior)
                    })
                {
                    return Err(refusal(EXPIRED));
                }
                check_eligible(self, &status)?;
                if plan(&status) != Some(&next.plan_digest) {
                    return Err(refusal(STALE));
                }
                next.previous_run = latest(&status).map(str::to_owned);
                next.save(&path)?;
                Ok(json!(next.accept_reply()))
            }
            START_OP => {
                let request: StartRequest = decode(frame)?;
                let kept = kept
                    .filter(|kept| {
                        kept.by == request.device && kept.pairing_id == request.pairing_id
                    })
                    .ok_or_else(|| refusal(NOT_ACCEPTED))?;
                if !may_start(approvers().as_deref(), &kept) {
                    return Err(refusal(NOT_ACCEPTED));
                }
                if request.plan_digest != kept.plan_digest {
                    return Err(refusal(STALE));
                }
                self.start_kept(connection, &path, kept, &status, now)
                    .await
                    .map(|reply| json!(reply))
            }
            WITHDRAW_OP => {
                let request: WithdrawRequest = decode(frame)?;
                if let Some(mut kept) = kept.filter(|kept| {
                    !kept.withdrawn
                        && kept.by == request.device
                        && kept.plan_digest == request.plan_digest
                }) {
                    // Remember a withdrawn statement until the next acceptance so
                    // that replaying its signed bytes can't reinstate permission.
                    kept.withdrawn = true;
                    kept.save(&path)?;
                }
                Ok(json!(WithdrawReply::default()))
            }
            _ => Err(refusal(BAD_REQUEST)),
        }
    }

    async fn start_kept(
        &self,
        connection: ConnectionId,
        path: &Path,
        mut kept: Kept,
        status: &UpdatesStatus,
        now: u64,
    ) -> Result<StartReply, ErrorBody> {
        let root = self
            .updates
            .install_root()
            .ok_or_else(|| refusal(NOT_STARTED))?;
        let reply = |id: &str| StartReply::new(id.to_owned(), kept.plan_digest.clone());
        if let Some(id) = kept
            .run_id
            .as_deref()
            .filter(|id| update_runs::is_run_id(id))
        {
            if update_runs::read(root, id)
                .map_err(|error| unavailable(&error))?
                .is_some_and(|seen| kept.matches_run(&seen))
            {
                return Ok(reply(id));
            }
        }
        if kept.withdrawn {
            return Err(refusal(NOT_ACCEPTED));
        }
        if kept.expired(now) {
            return Err(refusal(EXPIRED));
        }
        if latest(status) != kept.previous_run.as_deref()
            && latest(status) != kept.run_id.as_deref()
        {
            if status
                .apply
                .as_ref()
                .is_some_and(|run| run["state"] == "running")
            {
                check_eligible(self, status)?;
            }
            return Err(refusal(NOT_ACCEPTED));
        }
        if kept.stale || plan(status) != Some(&kept.plan_digest) {
            return Err(refusal(STALE));
        }
        // An empty journal for this intent may be left by a crash before its
        // first line. Only that intent can be retried under the existing id.
        let mut eligibility = status.clone();
        if kept.run_id.is_some()
            && latest(status) == kept.run_id.as_deref()
            && status
                .apply
                .as_ref()
                .is_some_and(|run| run["plan_digest"].is_null())
        {
            eligibility.apply = None;
        }
        check_eligible(self, &eligibility)?;
        let program = launch::installed_ck(root).map_err(|error| {
            tracing::debug!(%error, "could not locate the installed ck");
            refusal(NOT_STARTED)
        })?;
        if !self.approver_sender_allowed(connection) {
            return Err(refusal(SENDER));
        }
        if !may_start(
            self.config_runtime
                .as_ref()
                .and_then(|owner| owner.read_approvers())
                .as_deref(),
            &kept,
        ) {
            return Err(refusal(NOT_ACCEPTED));
        }
        let id = match &kept.run_id {
            Some(id) if update_runs::is_run_id(id) => id.clone(),
            Some(_) => return Err(refusal(UNAVAILABLE)),
            None => {
                let id = update_runs::next_id(kept.previous_run.as_deref(), chrono::Utc::now())
                    .map_err(|error| unavailable(&error))?;
                kept.run_id = Some(id.clone());
                kept.save(path)?;
                id
            }
        };
        let mut args = Vec::new();
        if let Some(path) = self.updates.connection_file() {
            args.extend([OsString::from("--subc"), path.into()]);
        }
        args.extend(
            [
                "upgrade",
                "--plan",
                &kept.plan_digest,
                "--backup",
                update_runs::UNATTENDED_WORKER,
                &id,
                &kept.by,
                &kept.issued_at_ms,
                kept.previous_run.as_deref().unwrap_or("-"),
            ]
            .map(OsString::from),
        );
        let pid = launch::detached(program, args).await.map_err(|error| {
            tracing::warn!(%error, "could not detach the update worker");
            refusal(NOT_DETACHED)
        })?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if update_runs::read(root, &id)
                .map_err(|error| unavailable(&error))?
                .is_some_and(|seen| kept.matches_run(&seen))
            {
                return Ok(StartReply::new(id, kept.plan_digest));
            }
            use subc_os::process_identity::{liveness, Liveness};
            if liveness(pid, None) == Liveness::Dead || tokio::time::Instant::now() >= deadline {
                let fresh = self.updates.status_with_current_run(false).await.status;
                if latest(&fresh) != Some(id.as_str()) {
                    check_eligible(self, &fresh)?;
                }
                return Err(refusal(NOT_STARTED));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}
