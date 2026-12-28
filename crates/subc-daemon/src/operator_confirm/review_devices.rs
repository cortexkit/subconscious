//! Directed review RPCs to the registered Connected Devices module.

use super::{
    phone::{ready_presence_connection_with, PresenceRpc},
    review::{
        FrozenReview, PairedProofQuestion, PairedReviewDecision, ReviewSurface, ReviewTarget,
    },
    OperatorConfirms,
};
use crate::{forwarding::ModuleControlRpcOutcome, ConnectionId, ForwardingTable, Registry};
use std::sync::Arc;
use subc_protocol::session::{
    AnyDevicePresenceRequest, PresenceRequest, PresenceReviewAnswer, PresenceReviewOutcome,
    ANY_DEVICE_PRESENCE_CAPABILITY, PRESENCE_REQUEST_CAPABILITY,
    PRESENCE_REQUEST_REVIEW_CAPABILITY, PRESENCE_REVIEW_ANSWER_OP,
};
use tokio::sync::oneshot;

pub(crate) fn ready_connection(registry: &Registry, capability: &str) -> Option<ConnectionId> {
    ready_presence_connection_with(registry, &[capability, PRESENCE_REQUEST_REVIEW_CAPABILITY])
}

/// Called during admission. The worker starts with identifiers only and
/// cannot offer the document until the admission locks have been released.
pub(super) fn start(
    confirms: &Arc<OperatorConfirms>,
    forwarding: &Arc<ForwardingTable>,
    registry: &Arc<Registry>,
    id: &str,
    data: &FrozenReview,
) -> Option<(ReviewSurface, oneshot::Sender<()>)> {
    let (capability, local) = match &data.route {
        ReviewTarget::Local => (ANY_DEVICE_PRESENCE_CAPABILITY, true),
        ReviewTarget::Device {
            fingerprint: Some(_),
        } => (PRESENCE_REQUEST_CAPABILITY, false),
        ReviewTarget::Device { fingerprint: None } => return None,
    };
    let connection = ready_connection(registry, capability)?;
    let proves = super::proof::connected_devices_proves(registry, connection);
    let surface = ReviewSurface::Paired {
        connection,
        local,
        device: !local,
    };
    let (cancel, cancelled) = oneshot::channel();
    let confirms = Arc::clone(confirms);
    let forwarding = Arc::clone(forwarding);
    let registry = Arc::clone(registry);
    let id = id.to_owned();
    let deadline = data.deadline;
    tokio::spawn(async move {
        let Some((mut rpc, reply)) =
            PresenceRpc::begin(&forwarding, connection, deadline, PRESENCE_REVIEW_ANSWER_OP)
        else {
            confirms.offer_review(surface, &id, |_, _| false);
            return;
        };

        let mut attempt = None;
        let mut question = None;
        if !confirms.offer_review(surface, &id, |data, serial| {
            attempt = serial;
            question = Some(PairedProofQuestion::new(data));
            ready_connection(&registry, capability) == Some(connection)
                && request_body(
                    &id,
                    data,
                    super::phone::supports_words(&registry, connection, capability),
                )
                .is_some_and(|body| rpc.try_send_request(body))
        }) {
            return;
        }

        let reply = tokio::select! {
            biased;
            _ = cancelled => return,
            reply = reply => reply.ok(),
        };
        if let Some(reply) = &reply {
            rpc.received(reply);
        }
        let answer = match reply {
            Some(ModuleControlRpcOutcome::RawResponse(bytes))
                if ready_connection(&registry, capability) == Some(connection) =>
            {
                serde_json::from_slice::<PresenceReviewAnswer>(&bytes).ok()
            }
            _ => None,
        };
        let decision = answer.as_ref().and_then(decision);
        let list = confirms.approver_list();
        let proof = answer.as_ref().and_then(|answer| answer.proof.as_ref());
        let device = decision.as_ref().map(|decision| decision.device);
        confirms.finish_paired_review_checked(
            surface,
            &id,
            attempt.expect("delivered paired review has an attempt"),
            decision,
            || {
                let result = super::proof::check_presence(
                    list.as_deref(),
                    proof,
                    question
                        .as_ref()
                        .expect("delivered review has a question")
                        .for_yes(&id, device.expect("decision has a device")),
                    proves,
                );
                if let Err(judgement) = result {
                    if let Some(waiting) =
                        super::proof::waiting_key(judgement, list.as_deref(), proof)
                    {
                        confirms.ask_about_waiting_key(waiting, &forwarding, &registry);
                    }
                }
                result
            },
        );
    });
    Some((surface, cancel))
}

fn request_body(id: &str, data: &FrozenReview, words_supported: bool) -> Option<Vec<u8>> {
    let review = data.canonical.encode();
    let digest = data.canonical.digest().to_owned();
    let words = if words_supported {
        data.words.clone()
    } else {
        None
    };
    match &data.route {
        ReviewTarget::Local => {
            let mut request = AnyDevicePresenceRequest::new(
                id.to_owned(),
                data.computer_name.clone(),
                data.summary.clone(),
                data.asked_by.clone(),
                data.expires_at_ms,
            )
            .with_review(review, digest, data.opened_by.clone());
            request.words = words;
            serde_json::to_vec(&request).ok()
        }
        ReviewTarget::Device { fingerprint } => {
            let mut request = PresenceRequest::new(
                id.to_owned(),
                fingerprint.clone()?,
                data.summary.clone(),
                data.asked_by.clone(),
                data.expires_at_ms,
            )
            .with_review(
                review,
                digest,
                data.computer_name.clone(),
                data.opened_by.clone(),
            );
            request.words = words;
            serde_json::to_vec(&request).ok()
        }
    }
}

fn decision(answer: &PresenceReviewAnswer) -> Option<PairedReviewDecision<'_>> {
    let (approve, device) = match &answer.outcome {
        PresenceReviewOutcome::Verified { device } => (true, device),
        PresenceReviewOutcome::Declined { device } => (false, device),
        _ => return None,
    };
    Some(PairedReviewDecision {
        request_id: &answer.request_id,
        digest: &answer.review_digest,
        device,
        approve,
    })
}
