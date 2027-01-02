//! A paired device's signed update approval does not authorize module control. It only
//! lets Connected Devices ask the service to start the approved plan.

use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::update;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{ffi::OsString, path::Path};
use subc_control::UpdatesStatus;
use subc_protocol::{approver::ListedState, update_consent::*};

use crate::{
    config_store::{
        approvers::{device_fingerprint, Key, WaitingKey},
        disk, Approvers,
    },
    update_runs,
};

mod launch;
mod record;
pub(crate) use record::{attribute_run, remove_approvals};
use record::{Kept, Record, Signer, Started};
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
/// The signature fits, and the service asks about the key at the same time.
const WAITING: (&str, &str) = (
    "approver_waiting",
    "Allow this device on the computer first. It asks there now.",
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

fn unavailable(error: &impl std::fmt::Display) -> ErrorBody {
    tracing::debug!(%error, "could not read or save update consent");
    refusal(UNAVAILABLE)
}

/// The keys of one pairing in this state. A key that a person took off the list is in none.
fn approver_keys<'a>(
    list: &'a Approvers,
    device: &'a str,
    pairing: &'a str,
    state: ListedState,
) -> impl Iterator<Item = (&'a String, &'a Key)> {
    list.keys.iter().filter(move |(_, key)| {
        key.kind.is_paired_device()
            && key.state == state
            && key.removed_ms.is_none()
            && key.pairing_id.as_deref() == Some(pairing)
            && device_fingerprint(key.device_key.as_deref()).as_deref() == Some(device)
    })
}

struct Issued {
    text: String,
    ms: u64,
}

fn decimal_ms(text: &str) -> Option<u64> {
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

fn is_device_fingerprint(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The key that signed the approval and may approve here, and when it did.
fn signed(request: &AcceptRequest, list: &Approvers) -> Result<(Signer, Issued), ErrorBody> {
    signed_by(request, list, ListedState::Taken)
}

fn signed_by(
    request: &AcceptRequest,
    list: &Approvers,
    state: ListedState,
) -> Result<(Signer, Issued), ErrorBody> {
    let mut keys = approver_keys(list, &request.device, &request.pairing_id, state).peekable();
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
    let signer = keys
        .find_map(|(id, key)| {
            let parsed = key.parse()?;
            (parsed.fingerprint() == *id
                && update::verify_approval(&statement, &signature, &asked, &parsed).is_ok())
            .then(|| {
                let (since_ms, enrollment) = key.approval_epoch();
                Signer {
                    key: id.clone(),
                    since_ms,
                    enrollment: enrollment.map(str::to_owned),
                }
            })
        })
        .ok_or_else(|| refusal(BAD_APPROVAL))?;
    Ok((signer, signed_time(&statement)?))
}

fn issued_from(request: &AcceptRequest) -> Result<Issued, ErrorBody> {
    let bytes = URL_SAFE_NO_PAD
        .decode(&request.approval.statement)
        .map_err(|_| refusal(BAD_APPROVAL))?;
    signed_time(&bytes)
}

fn signed_time(statement: &[u8]) -> Result<Issued, ErrorBody> {
    let fields: Value = serde_json::from_slice(statement).map_err(|_| refusal(BAD_APPROVAL))?;
    let text = fields["issued_at_ms"]
        .as_str()
        .ok_or_else(|| refusal(BAD_APPROVAL))?
        .to_owned();
    let ms = decimal_ms(&text).ok_or_else(|| refusal(BAD_APPROVAL))?;
    Ok(Issued { text, ms })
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

pub(crate) fn invalidate_plan(
    path: &Path,
    plan_digest: Option<&str>,
    apply: Option<&Value>,
    install: Option<&Path>,
) -> Result<(), ErrorBody> {
    let now = crate::clock::wall_now_ms();
    let mut record = Record::load(path, now)?;
    let runs = install.and_then(|install| update_runs::ids(install).ok());
    let pruned = record.prune(now, runs.as_deref());
    let started = apply.is_some_and(|run| record.observe_run(run));
    let ended = apply
        .and_then(|run| {
            Some(record.end_for_run(run["run_id"].as_str()?, run["plan_digest"].is_string()))
        })
        .unwrap_or(false);
    if record.retire_plans(plan_digest) || ended || started || pruned {
        record.save(path)?;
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

    pub(super) fn supports_update_consent(&self) -> bool {
        self.updates.consent_record().is_some() && self.updates.install_root().is_some()
    }

    /// Only show approvals that still authorize the current plan; the record is ordered by device.
    pub(super) fn kept_updates(&self, status: &UpdatesStatus) -> Vec<Value> {
        let Some((list, record)) = (|| {
            let list = self.config_runtime.as_ref()?.read_approvers()?;
            let record = Record::read_only(&self.consent_path().ok()?)?;
            Some((list, record))
        })() else {
            return Vec::new();
        };
        let now = crate::clock::wall_now_ms();
        record
            .devices
            .iter()
            .filter_map(|(device, entry)| {
                let kept = entry.kept.as_ref()?;
                if kept.request.device != *device
                    || kept.stale
                    || latest(status) != kept.previous_run.as_deref()
                    || plan(status) != Some(&kept.request.plan_digest)
                {
                    return None;
                }
                let issued = kept.verify(&list).ok()?;
                (!kept.expired(now, issued.ms)).then(|| {
                    json!({
                        "by": device,
                        "plan_digest": kept.request.plan_digest,
                        "good_until_ms": kept.good_until_ms(issued.ms),
                        "issued_at_ms": issued.text,
                    })
                })
            })
            .collect()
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
        let now = crate::clock::wall_now_ms();
        let mut record = Record::load(&path, now)?;
        let runs = self
            .updates
            .install_root()
            .map(update_runs::ids)
            .transpose()
            .map_err(|error| unavailable(&error))?;
        let pruned = record.prune(now, runs.as_deref());
        let started = status
            .apply
            .as_ref()
            .is_some_and(|run| record.observe_run(run));
        let ended = status
            .apply
            .as_ref()
            .and_then(|run| {
                Some(record.end_for_run(run["run_id"].as_str()?, run["plan_digest"].is_string()))
            })
            .unwrap_or(false);
        if pruned || ended || started {
            record.save(&path)?;
        }
        let list = self
            .config_runtime
            .as_ref()
            .and_then(|owner| owner.read_approvers());
        match op {
            ACCEPT_OP => {
                let request: AcceptRequest = decode(frame)?;
                let list = list.ok_or_else(|| refusal(NOT_APPROVER))?;
                // A key that only waits goes through the same checks, so that a bad or an old
                // signature can't make this computer ask anything.
                let (signer, issued, waiting) = match signed(&request, &list) {
                    Ok((signer, issued)) => (signer, issued, None),
                    Err(refused) => match signed_by(&request, &list, ListedState::Waits) {
                        Ok((signer, issued)) => {
                            let waiting = WaitingKey::new(&list, &signer.key)
                                .ok_or_else(|| refusal(NOT_APPROVER))?;
                            (signer, issued, Some(waiting))
                        }
                        // The device has no waiting key, so the first refusal says it all.
                        Err(none) if none.code == NOT_APPROVER.0 => return Err(refused),
                        Err(bad) => return Err(bad),
                    },
                };
                if issued.ms > now.saturating_add(SKEW_MS) {
                    return Err(refusal(CLOCKS));
                }
                if let Some(device) = record.devices.get(&request.device) {
                    if let Some(kept) = device.kept.as_ref().filter(|kept| {
                        kept.request.device == request.device
                            && kept.request.pairing_id == request.pairing_id
                            && kept.request.plan_digest == request.plan_digest
                            && kept.request.approval.statement == request.approval.statement
                            && kept.signer == signer
                            && !kept.expired(now, issued.ms)
                            && kept.verify(&list).is_ok()
                    }) {
                        if kept.stale || plan(&status) != Some(&request.plan_digest) {
                            return Err(refusal(STALE));
                        }
                        check_eligible(self, &status)?;
                        return Ok(json!(AcceptReply::new(
                            request.plan_digest,
                            kept.good_until_ms(issued.ms)
                        )));
                    }
                    if device
                        .highest_issued_at_ms
                        .is_some_and(|prior| issued.ms <= prior)
                    {
                        return Err(refusal(EXPIRED));
                    }
                }
                if issued.ms < now.saturating_sub(FRESH_MS + SKEW_MS)
                    || record.predates_record(issued.ms)
                {
                    return Err(refusal(EXPIRED));
                }
                if !self.supports_update_consent() {
                    return Err(refusal(UNAVAILABLE));
                }
                check_eligible(self, &status)?;
                if plan(&status) != Some(&request.plan_digest) {
                    return Err(refusal(STALE));
                }
                record.retire_unlisted(&list);
                record.make_room_for(&request.device)?;
                if record.predates_record(issued.ms) {
                    return Err(refusal(EXPIRED));
                }
                if let Some(waiting) = waiting {
                    // Nothing about this approval is saved, so the device can send the same
                    // one again after the person has allowed its key.
                    self.forwarding.operator_confirms().ask_about_waiting_key(
                        waiting,
                        &self.forwarding,
                        &self.registry,
                    );
                    return Err(refusal(WAITING));
                }
                let device = record.device_mut(&request.device)?;
                let reply = AcceptReply::new(
                    request.plan_digest.clone(),
                    issued.ms.min(now).saturating_add(KEEP_MS),
                );
                device.highest_issued_at_ms = Some(issued.ms);
                device.kept = Some(Kept {
                    request,
                    signer,
                    accepted_at_ms: now,
                    previous_run: latest(&status).map(str::to_owned),
                    run_id: None,
                    stale: false,
                });
                record.save(&path)?;
                Ok(json!(reply))
            }
            START_OP => {
                let request: StartRequest = decode(frame)?;
                let list = list.ok_or_else(|| refusal(NOT_ACCEPTED))?;
                let device = record
                    .devices
                    .get(&request.device)
                    .ok_or_else(|| refusal(NOT_ACCEPTED))?;
                let matches_party = |kept: &Kept| {
                    kept.request.device == request.device
                        && kept.request.pairing_id == request.pairing_id
                };
                let kept = device.kept.as_ref().filter(|kept| matches_party(kept));
                for started in [device.pending.as_ref(), device.last_started.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    let same_approval =
                        kept.is_none_or(|kept| kept.request == started.approval.request);
                    if same_approval
                        && matches_party(&started.approval)
                        && request.plan_digest == started.approval.request.plan_digest
                        && started.approval.verify(&list).is_ok()
                        && update_runs::is_run_id(&started.run_id)
                    {
                        if let Some(root) = self.updates.install_root() {
                            if update_runs::read(root, &started.run_id)
                                .map_err(|error| unavailable(&error))?
                                .is_some_and(|seen| started.matches_seen(&seen))
                            {
                                return Ok(json!(StartReply::new(
                                    started.run_id.clone(),
                                    request.plan_digest
                                )));
                            }
                        }
                    }
                }
                let Some(kept) = kept.cloned() else {
                    if status
                        .apply
                        .as_ref()
                        .is_some_and(|run| run["state"] == "running")
                    {
                        check_eligible(self, &status)?;
                    }
                    return Err(refusal(NOT_ACCEPTED));
                };
                if request.plan_digest != kept.request.plan_digest {
                    return Err(refusal(STALE));
                }
                let issued = kept.verify(&list).map_err(|error| {
                    if error.code == NOT_APPROVER.0 {
                        refusal(NOT_ACCEPTED)
                    } else {
                        error
                    }
                })?;
                if kept.expired(now, issued.ms) {
                    return Err(refusal(EXPIRED));
                }
                self.start_kept(connection, &path, &mut record, kept, &status, issued)
                    .await
                    .map(|reply| json!(reply))
            }
            WITHDRAW_OP => {
                let request: WithdrawRequest = decode(frame)?;
                let issued = request
                    .issued_at_ms
                    .as_deref()
                    .map(|text| decimal_ms(text).ok_or_else(|| refusal(BAD_REQUEST)))
                    .transpose()?;
                if issued.is_some_and(|issued| issued > now.saturating_add(SKEW_MS)) {
                    return Err(refusal(CLOCKS));
                }
                let mut changed = false;
                if let Some(issued) = issued.filter(|issued| {
                    is_device_fingerprint(&request.device)
                        && *issued >= now.saturating_sub(FRESH_MS + SKEW_MS)
                        && !record.predates_record(*issued)
                }) {
                    if let Some(list) = &list {
                        record.retire_unlisted(list);
                    }
                    record.make_room_for(&request.device)?;
                    let device = record.device_mut(&request.device)?;
                    if device
                        .highest_issued_at_ms
                        .is_none_or(|prior| prior < issued)
                    {
                        device.highest_issued_at_ms = Some(issued);
                        changed = true;
                    }
                }
                if let Some(device) = record.devices.get_mut(&request.device) {
                    if device.kept.as_ref().is_some_and(|kept| {
                        if let Some(issued) = issued {
                            // The retained approval is the device's last accepted statement;
                            // use its signed time, not the watermark just raised by a withdrawal.
                            issued_from(&kept.request).is_ok_and(|previous| previous.ms <= issued)
                        } else {
                            kept.request.plan_digest == request.plan_digest
                        }
                    }) {
                        device.kept = None;
                        changed = true;
                    }
                }
                if changed {
                    record.save(&path)?;
                }
                Ok(json!(WithdrawReply::new(changed)))
            }
            _ => Err(refusal(BAD_REQUEST)),
        }
    }

    async fn start_kept(
        &self,
        connection: ConnectionId,
        path: &Path,
        record: &mut Record,
        mut kept: Kept,
        status: &UpdatesStatus,
        issued: Issued,
    ) -> Result<StartReply, ErrorBody> {
        let root = self
            .updates
            .install_root()
            .ok_or_else(|| refusal(NOT_STARTED))?;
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
        if kept.stale || plan(status) != Some(&kept.request.plan_digest) {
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
        let id = match &kept.run_id {
            Some(id) if update_runs::is_run_id(id) => id.clone(),
            Some(_) => return Err(refusal(UNAVAILABLE)),
            None => update_runs::next_id(kept.previous_run.as_deref(), chrono::Utc::now())
                .map_err(|error| unavailable(&error))?,
        };
        kept.run_id = Some(id.clone());
        let started = Started {
            run_id: id.clone(),
            approval: kept.clone(),
        };
        // Reserve the id before handing it to the worker. If the service is
        // replaced by the update, the restarted service can still recognize it.
        let device = record.device_mut(&kept.request.device)?;
        device.kept = Some(kept.clone());
        device.pending = Some(started.clone());
        record.save(path)?;
        let mut args = Vec::new();
        if let Some(path) = self.updates.connection_file() {
            args.extend([OsString::from("--subc"), path.into()]);
        }
        args.extend(
            [
                "upgrade",
                "--plan",
                &kept.request.plan_digest,
                "--backup",
                update_runs::UNATTENDED_WORKER,
                &id,
                &kept.request.device,
                &issued.text,
                kept.previous_run.as_deref().unwrap_or("-"),
            ]
            .map(OsString::from),
        );
        let pid = match launch::detached(program, args).await {
            Ok(pid) => pid,
            Err(error) => {
                tracing::warn!(%error, "could not detach the update worker");
                if record.end_launch(&kept.request.device, &id, false) {
                    record.save(path)?;
                }
                return Err(refusal(NOT_DETACHED));
            }
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if update_runs::read(root, &id)
                .map_err(|error| unavailable(&error))?
                .is_some_and(|seen| started.matches_seen(&seen))
            {
                let started = record.end_launch(&kept.request.device, &id, true);
                if record.end_for_run(&id, true) || started {
                    record.save(path)?;
                }
                return Ok(StartReply::new(id, kept.request.plan_digest));
            }
            use subc_os::process_identity::{liveness, Liveness};
            let dead = liveness(pid, None) == Liveness::Dead;
            if dead || tokio::time::Instant::now() >= deadline {
                // The worker may have written its first line between the read
                // and the liveness check. Check once more before retiring the intent.
                if dead {
                    let wrote = update_runs::read(root, &id)
                        .map_err(|error| unavailable(&error))?
                        .is_some_and(|seen| started.matches_seen(&seen));
                    let changed = record.end_launch(&kept.request.device, &id, wrote);
                    if wrote {
                        record.end_for_run(&id, true);
                        record.save(path)?;
                        return Ok(StartReply::new(id, kept.request.plan_digest));
                    }
                    if changed {
                        record.save(path)?;
                    }
                }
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
