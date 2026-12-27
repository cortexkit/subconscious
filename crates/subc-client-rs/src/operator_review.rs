use super::*;

pub use subc_protocol::operator_review::{
    OperatorReview, OperatorReviewEntry, OperatorReviewSection, OPERATOR_CONFIRM_REVIEW_CAPABILITY,
    OPERATOR_REVIEW_FORMAT,
};
pub(super) use subc_protocol::session::OPERATOR_REVIEW_READY_OP;
pub use subc_protocol::session::{
    OperatorReviewAnsweredOn, OperatorReviewReadyReply as OperatorReviewReady,
    PresenceReviewOutcome, PRESENCE_REQUEST_REVIEW_CAPABILITY,
};

/// A review-only confirmation. Neither binding field can be absent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OperatorReviewConfirmation {
    pub request_id: String,
    pub review_digest: String,
    pub answered_on: Option<OperatorReviewAnsweredOn>,
    pub device: Option<String>,
}

/// A review was not confirmed. No variant authorizes a fallback or a write.
/// A person's refusal of the review is
/// `NotConfirmed(OperatorConfirmError::Declined)`. A `Backoff` instead records
/// an earlier decline that kept this review from being shown; the other variants
/// do not report a person saying no.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OperatorReviewError {
    /// The SDK could not send or receive a usable confirmation, or the daemon
    /// returned a refusal shared with [`ModuleHandle::confirm_operator`].
    NotConfirmed(OperatorConfirmError),
    /// The daemon refused the review document itself or returned an unknown code.
    /// Only the code and a schema path limited to known fields and numeric array
    /// indexes are retained; this is not a person's refusal.
    Refused { code: String, path: Option<String> },
    /// No Desktop or paired device that could show the review was available.
    /// The daemon answered `operator_presence_unavailable` with `detail.reason`
    /// `review_unsupported`; nobody declined the review.
    NoReviewSurface,
}

impl fmt::Display for OperatorReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfirmed(error) => error.fmt(f),
            Self::Refused { code, .. } => write!(f, "operator review refused: {code}"),
            Self::NoReviewSurface => f.write_str("no operator review surface is available"),
        }
    }
}

impl Error for OperatorReviewError {}

impl From<OperatorConfirmError> for OperatorReviewError {
    fn from(error: OperatorConfirmError) -> Self {
        Self::NotConfirmed(error)
    }
}

impl ModuleHandle {
    /// Whether the current connection advertised `operator.confirm.review/v1`.
    /// The send checks again on the same connection it uses for the request.
    pub fn supports_operator_review(&self) -> bool {
        self.shared().supports_operator_review
    }

    /// Request a review of one unchanged write. The title is the wire summary;
    /// `operation` names the manifest operation, when applicable. This uses the
    /// same deadline and withdrawal on drop as [`Self::confirm_operator`].
    ///
    /// [`OperatorReviewError`] distinguishes review-document refusals and unknown
    /// codes from the same daemon failures returned by [`Self::confirm_operator`],
    /// including a person's decline. A reply without both binding fields and local
    /// send or receive failures are also errors. The SDK never retries or sends a
    /// summary-only request in place of a review.
    pub async fn confirm_operator_review(
        &self,
        review: OperatorReview,
        caller_route: &RouteHandle,
        operation: Option<&str>,
    ) -> Result<OperatorReviewConfirmation, OperatorReviewError> {
        self.confirm_operator_review_in_words(review, None, caller_route, operation)
            .await
    }

    /// [`Self::confirm_operator_review`] with the title also as a phrase object of
    /// `cortexkit-causes`, for the person's language; see [`OperatorQuestion::words`].
    pub async fn confirm_operator_review_in_words(
        &self,
        review: OperatorReview,
        words: Option<serde_json::Value>,
        caller_route: &RouteHandle,
        operation: Option<&str>,
    ) -> Result<OperatorReviewConfirmation, OperatorReviewError> {
        let shared = self.shared();
        if !shared.supports_operator_review {
            return Err(OperatorConfirmError::Unsupported.into());
        }
        if caller_route.connection_token() != shared.connection_token {
            return Err(OperatorConfirmError::NotPermitted.into());
        }
        if operation == Some("") {
            return Err(OperatorConfirmError::OperationInvalid.into());
        }
        let mut request = OperatorConfirmRequest::new(
            review.title.clone(),
            caller_route.channel,
            caller_route.epoch,
        )
        .with_kind(operation.map(|_| OperatorConfirmKind::Operation))
        .with_operation(operation.map(str::to_owned))
        .with_review(review);
        request.words = words;
        decode_confirmation(
            shared
                .send_operator_confirm(request, OPERATOR_CONFIRM_TIMEOUT)
                .await?,
        )
    }

    /// Read the daemon's current availability hints. They don't reserve a surface
    /// or guarantee that a paired device can show the review. Returns
    /// [`ScopeCallError`] for an unsupported operation, refusal or failed call.
    pub async fn operator_review_ready(&self) -> Result<OperatorReviewReady, ScopeCallError> {
        let shared = self.shared();
        live_upgrade::ScopeRequest::check_fence(&shared)?;
        if !shared.supports_operator_review_ready {
            return Err(ScopeCallError::NotSupported {
                op: OPERATOR_REVIEW_READY_OP,
            });
        }
        let request = serde_json::json!({"op": OPERATOR_REVIEW_READY_OP});
        match live_upgrade::ScopeRequest::call(&shared, OPERATOR_REVIEW_READY_OP, &request).await? {
            ModuleControlReply::OperatorReviewReady(reply) => Ok(reply),
            _ => Err(ScopeCallError::Protocol(
                "unexpected operator.review_ready response".into(),
            )),
        }
    }
}

fn decode_confirmation(reply: Frame) -> Result<OperatorReviewConfirmation, OperatorReviewError> {
    let invalid = OperatorConfirmError::ConnectionLost;
    match reply.header.ty {
        FrameType::Response => {
            let body: OperatorConfirmReply =
                serde_json::from_slice(&reply.body).map_err(|_| invalid)?;
            let request_id = body.request_id.filter(|id| !id.is_empty()).ok_or(invalid)?;
            let review_digest = body
                .review_digest
                .filter(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
                .ok_or(invalid)?;
            if body.outcome != "confirmed" {
                return Err(invalid.into());
            }
            Ok(OperatorReviewConfirmation {
                request_id,
                review_digest,
                answered_on: body.answered_on,
                device: body.device,
            })
        }
        FrameType::Error => {
            let body: ErrorBody = serde_json::from_slice(&reply.body).map_err(|_| invalid)?;
            let reason = body
                .detail
                .as_ref()
                .and_then(|detail| detail.get("reason"))
                .and_then(serde_json::Value::as_str);
            if body.code == error_codes::OPERATOR_PRESENCE_UNAVAILABLE
                && reason == Some("review_unsupported")
            {
                Err(OperatorReviewError::NoReviewSurface)
            } else if let Some(error) = classify_operator_confirm_error(&body) {
                Err(OperatorReviewError::NotConfirmed(error))
            } else {
                let path = body
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.get("path"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|path| structural_path(path))
                    .map(str::to_owned);
                Err(OperatorReviewError::Refused {
                    code: body.code,
                    path,
                })
            }
        }
        _ => Err(invalid.into()),
    }
}

// Review validation never reports a submitted key or a value. Keep only the
// schema's literal path components and numeric array indexes from an error.
fn structural_path(path: &str) -> bool {
    fn after_index(path: &str) -> Option<&str> {
        let (index, rest) = path.strip_prefix('[')?.split_once(']')?;
        index
            .parse::<usize>()
            .ok()
            .filter(|_| index.bytes().all(|b| b.is_ascii_digit()))?;
        Some(rest)
    }
    if matches!(
        path,
        "review" | "review.format" | "review.title" | "review.sections"
    ) {
        return true;
    }
    let Some(rest) = path.strip_prefix("review.sections").and_then(after_index) else {
        return false;
    };
    matches!(rest, "" | ".heading" | ".entries")
        || matches!(
            rest.strip_prefix(".entries").and_then(after_index),
            Some("" | ".label" | ".detail")
        )
}

impl ModuleHandleShared {
    pub(super) async fn send_operator_confirm(
        self: &Arc<Self>,
        mut request: OperatorConfirmRequest,
        duration: Duration,
    ) -> Result<Frame, OperatorConfirmError> {
        if !self.reads_question_words() {
            request.words = None;
        }
        // A slow writer must not extend the time a confirmation can remain live.
        let deadline = Instant::now() + duration;
        let lost = OperatorConfirmError::ConnectionLost;
        let body = serde_json::to_vec(&request).map_err(|_| lost)?;
        let (corr, writer, rx) = self.begin_operator_confirm()?;
        let mut guard = OperatorConfirmGuard {
            shared: Arc::clone(self),
            runtime: self.connection_runtime.clone(),
            writer: writer.clone(),
            corr,
            accepted: false,
            armed: true,
        };
        let frame = Frame::build_with_version(
            self.negotiated_ver,
            FrameType::Request,
            control_flags(),
            0,
            0,
            corr,
            body,
        )
        .map_err(|_| lost)?;
        tokio::select! {
            result = timeout_at(deadline, self.queue_request(&writer, frame)) => {
                result.map_err(|_| lost)?.map_err(|_| lost)?;
            }
            _ = self.close_token.cancelled() => return Err(lost),
        }
        guard.accepted = true;
        let reply = timeout_at(deadline, rx)
            .await
            .map_err(|_| lost)?
            .map_err(|_| lost)?;
        guard.armed = false;
        Ok(reply)
    }
}

#[cfg(test)]
mod tests;
