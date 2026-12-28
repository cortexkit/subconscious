use super::*;
use serde_json::Value;
use subc_protocol::session::PresenceReviewAnswer;

/// A review-bearing request from the daemon. The handler must verify the
/// canonical payload and compare its header to the frame before relaying it.
#[non_exhaustive]
pub enum PresenceReviewRequest {
    /// Ask only the device that opened the route.
    Device(PresenceRequest),
    /// Ask any eligible paired device on a local route.
    AnyDevice(AnyDevicePresenceRequest),
}

impl fmt::Debug for PresenceReviewRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device(_) => f.write_str("PresenceReviewRequest::Device(..)"),
            Self::AnyDevice(_) => f.write_str("PresenceReviewRequest::AnyDevice(..)"),
        }
    }
}

impl PresenceReviewRequest {
    pub(super) fn has_review_fields(body: &Value) -> bool {
        ["review", "review_digest", "opened_by"]
            .iter()
            .any(|field| body.get(field).is_some())
    }

    pub(super) fn decode(
        body: &Value,
        bytes: &[u8],
        handle: &ModuleHandle,
    ) -> Result<Self, ErrorBody> {
        if !handle.supports_operator_review() {
            return Err(ErrorBody::new(
                "unsupported_op",
                "presence reviews were not negotiated",
            ));
        }
        let invalid = || ErrorBody::new("bad_request", "invalid presence review body");
        if body.get("any_device").is_some() {
            let request: AnyDevicePresenceRequest =
                serde_json::from_slice(bytes).map_err(|_| invalid())?;
            if request.review.is_none()
                || request.review_digest.is_none()
                || request.opened_by.is_none()
            {
                return Err(invalid());
            }
            Ok(Self::AnyDevice(request))
        } else {
            let request: PresenceRequest = serde_json::from_slice(bytes).map_err(|_| invalid())?;
            if request.review.is_none()
                || request.review_digest.is_none()
                || request.opened_by.is_none()
                || request.computer_name.is_none()
            {
                return Err(invalid());
            }
            Ok(Self::Device(request))
        }
    }

    pub(super) async fn serve<H: ModuleHandler>(
        self,
        handler: &H,
        cancel: CancellationToken,
    ) -> PresenceReviewAnswer {
        let (id, digest) = match &self {
            Self::Device(request) => (&request.request_id, &request.review_digest),
            Self::AnyDevice(request) => (&request.request_id, &request.review_digest),
        };
        let id = id.clone();
        let digest = digest
            .clone()
            .expect("decoded presence reviews carry a digest");
        let (outcome, proof) = handler
            .presence_review_request_with_proof(self, cancel)
            .await;
        let mut answer = PresenceReviewAnswer::new(id, digest, outcome);
        answer.proof = proof;
        answer
    }
}

#[cfg(test)]
mod tests;
