use std::sync::Arc;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_approval_statement::{presence, settings, ApprovalKey};
use subc_protocol::approver::{ApprovalProof, ApproverKind, ListedState, KEYS_V1};

use super::OperatorConfirms;
use crate::{
    config_gate::runtime::RuntimeOwner,
    config_store::{
        approvers::{valid_fingerprint, WaitingKey},
        Approvers,
    },
    supervise::ACCOUNT_BRIDGE,
    ConnectionId, Registry,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Judgement {
    Fits,
    NoProof,
    UnknownKey,
    WaitingKey,
    WrongKind,
    Settings(settings::Refusal),
    Presence(presence::Refusal),
}

pub(crate) fn waiting_key(
    judgement: Judgement,
    list: Option<&Approvers>,
    proof: Option<&ApprovalProof>,
) -> Option<WaitingKey> {
    if judgement != Judgement::WaitingKey {
        return None;
    }
    WaitingKey::new(list?, &proof?.key)
}

impl From<settings::Refusal> for Judgement {
    fn from(refusal: settings::Refusal) -> Self {
        Self::Settings(refusal)
    }
}

impl Judgement {
    pub(crate) fn definition(self) -> cortexkit_causes::StaticCauseDefinition {
        use crate::causes::*;
        match self {
            Self::UnknownKey => APPROVAL_KEY_UNKNOWN,
            Self::WaitingKey => APPROVAL_KEY_WAITS,
            _ => APPROVAL_PROOF_INVALID,
        }
    }
}

pub(crate) fn counts(judgement: Judgement, connected_devices_proves: bool) -> bool {
    !connected_devices_proves || judgement == Judgement::Fits
}

pub(crate) fn is_refusal(code: &str) -> bool {
    use crate::causes::*;
    [
        APPROVAL_KEY_UNKNOWN,
        APPROVAL_KEY_WAITS,
        APPROVAL_PROOF_INVALID,
    ]
    .iter()
    .any(|definition| definition.code == code)
}

pub(crate) fn connected_devices_proves(registry: &Registry, connection: ConnectionId) -> bool {
    // A replaced registration does not show that the peer ran an older version of Connected Devices.
    !matches!(
        registry.grants_control_op(ACCOUNT_BRIDGE, connection, KEYS_V1),
        Ok(Some(false))
    )
}

pub(crate) fn advertises_proofs(registry: &Registry, connection: ConnectionId) -> bool {
    matches!(
        registry.grants_control_op(ACCOUNT_BRIDGE, connection, KEYS_V1),
        Ok(Some(true))
    )
}

pub(crate) fn log(
    surface: &'static str,
    judgement: Judgement,
    list: Option<&Approvers>,
    proof: Option<&ApprovalProof>,
    proves: bool,
) {
    let fingerprint = proof
        .map(|p| p.key.as_str())
        .filter(|key| valid_fingerprint(key));
    let kind = fingerprint
        .and_then(|id| list?.keys.get(id))
        .map(|key| key.kind);
    tracing::info!(
        target: "subc_daemon::operator_confirm",
        surface,
        ?judgement,
        ?kind,
        legacy = !proves,
        counts = counts(judgement, proves),
        key = fingerprint.map(|key| &key[..8]),
        "approval proof checked"
    );
}

impl OperatorConfirms {
    pub(crate) fn attach_approver_store(&self, store: &Arc<RuntimeOwner>) {
        *self
            .approver_store
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(store);
    }

    pub(super) fn approver_list(&self) -> Option<Arc<Approvers>> {
        let store = self.approver_store.lock().ok()?.upgrade()?;
        store.read_approvers()
    }
}

fn key_material<'a>(
    list: Option<&'a Approvers>,
    proof: Option<&'a ApprovalProof>,
) -> Result<
    (
        &'a Approvers,
        &'a crate::config_store::approvers::Key,
        &'a ApprovalProof,
        ApprovalKey,
    ),
    Judgement,
> {
    let proof = proof.ok_or(Judgement::NoProof)?;
    let list = list.ok_or(Judgement::UnknownKey)?;
    let key = list.keys.get(&proof.key).ok_or(Judgement::UnknownKey)?;
    let parsed = key.parse().ok_or(Judgement::UnknownKey)?;
    if parsed.fingerprint() != proof.key {
        return Err(Judgement::UnknownKey);
    }
    Ok((list, key, proof, parsed))
}

pub(super) fn device_fingerprint(static_key: Option<&str>) -> Option<String> {
    let static_key = static_key.filter(|key| valid_fingerprint(key))?;
    let bytes = hex::decode(static_key).ok()?;
    // Paired routes use the first sixteen hash bytes of the static key, not
    // the fingerprint of the separate key that signs an approval.
    Some(subc_config::raw_digest(&bytes).as_str()[7..39].to_owned())
}

pub(crate) struct Card<'a> {
    pub(crate) plan_digest: &'a subc_config::Digest,
    pub(crate) base_revision: u64,
    pub(crate) first_sent_ms: u64,
    pub(crate) now_ms: u64,
}

pub(crate) fn settings_yes(
    list: Option<&Approvers>,
    proof: Option<&ApprovalProof>,
    card: &Card<'_>,
    last_used_ms: Option<u64>,
) -> Result<u64, Judgement> {
    let (list, key, proof, parsed) = key_material(list, proof)?;
    let statement = URL_SAFE_NO_PAD
        .decode(&proof.statement)
        .map_err(|_| settings::Refusal::Form)?;
    let signature = URL_SAFE_NO_PAD
        .decode(&proof.signature)
        .map_err(|_| settings::Refusal::Signature)?;
    let base_revision = card.base_revision.to_string();
    let asked = settings::Asked {
        computer: &list.computer,
        plan_digest: card.plan_digest.as_str(),
        base_revision: &base_revision,
        card: None,
        // The verifier applies the 30-second allowance at both ends.
        issued_ms: card.first_sent_ms..=card.now_ms.max(card.first_sent_ms),
    };
    let statement = settings::verify_approval(&statement, &signature, &asked, |signer| {
        match signer {
            settings::Signer::Local { key_fingerprint } if key.kind == ApproverKind::Local => {
                if key_fingerprint != &proof.key {
                    return Err(Judgement::Settings(settings::Refusal::Key));
                }
            }
            settings::Signer::Paired {
                device_fingerprint: device,
                pairing_id,
            } if key.kind.is_paired_device() => {
                if key.pairing_id.as_ref() != Some(pairing_id)
                    || device_fingerprint(key.device_key.as_deref()).as_ref() != Some(device)
                {
                    return Err(Judgement::Settings(settings::Refusal::Key));
                }
            }
            _ => return Err(Judgement::WrongKind),
        }
        Ok(Some(parsed))
    })?;
    if last_used_ms.is_some_and(|last| statement.issued_at_ms <= last) {
        return Err(Judgement::Settings(settings::Refusal::Time));
    }
    if key.state != ListedState::Taken {
        return Err(Judgement::WaitingKey);
    }
    Ok(statement.issued_at_ms)
}

pub(super) struct PresenceQuestion<'a> {
    pub(super) question: presence::Question<'a>,
    pub(super) device: Option<&'a str>,
    pub(super) kind: Option<ApproverKind>,
    pub(super) request_id: &'a str,
    pub(super) expires_at_ms: u64,
}

fn presence_yes(
    list: Option<&Approvers>,
    proof: Option<&ApprovalProof>,
    request: &PresenceQuestion<'_>,
    now_ms: u64,
) -> Result<(), Judgement> {
    let (list, key, proof, parsed) = key_material(list, proof)?;
    if !key.kind.is_paired_device() || request.kind.is_some_and(|kind| kind != key.kind) {
        return Err(Judgement::WrongKind);
    }
    let bad_value = Judgement::Presence(presence::Refusal::Value);
    let device = device_fingerprint(key.device_key.as_deref()).ok_or(bad_value)?;
    if request.device != Some(device.as_str()) || now_ms >= request.expires_at_ms {
        return Err(bad_value);
    }
    let asked = presence::Asked {
        question: request.question,
        computer: &list.computer,
        device_fingerprint: &device,
        pairing_id: key.pairing_id.as_deref().ok_or(bad_value)?,
        request_id: request.request_id,
        expires_at_ms: request.expires_at_ms,
    };
    let statement = URL_SAFE_NO_PAD
        .decode(&proof.statement)
        .map_err(|_| Judgement::Presence(presence::Refusal::Members))?;
    let signature = URL_SAFE_NO_PAD
        .decode(&proof.signature)
        .map_err(|_| Judgement::Presence(presence::Refusal::Signature))?;
    match presence::verify(&statement, &signature, &parsed, &asked).map_err(Judgement::Presence)? {
        presence::Answer::Approve if key.state == ListedState::Taken => Ok(()),
        presence::Answer::Approve => Err(Judgement::WaitingKey),
        presence::Answer::Decline => Err(bad_value),
    }
}

pub(super) fn check_presence(
    list: Option<&Approvers>,
    proof: Option<&ApprovalProof>,
    request: PresenceQuestion<'_>,
    proves: bool,
) -> Result<(), Judgement> {
    check_presence_at(
        list,
        proof,
        request,
        proves,
        crate::config_store::wall_time_ms(),
    )
}

fn check_presence_at(
    list: Option<&Approvers>,
    proof: Option<&ApprovalProof>,
    request: PresenceQuestion<'_>,
    proves: bool,
    now_ms: u64,
) -> Result<(), Judgement> {
    let judgement = presence_yes(list, proof, &request, now_ms)
        .err()
        .unwrap_or(Judgement::Fits);
    let surface = match request.question {
        presence::Question::Device { .. } => "presence_device",
        presence::Question::AnyDevice { .. } => "presence_any_device",
        presence::Question::Review { .. } => "presence_review",
    };
    log(surface, judgement, list, proof, proves);
    if counts(judgement, proves) {
        Ok(())
    } else {
        Err(judgement)
    }
}
