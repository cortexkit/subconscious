//! Which consumer identity a control request carries on the wire.
//!
//! The daemon learns who a consumer is in one of two ways. A connection that
//! presented a claim when it was opened is bound to the claim's owner, and the
//! daemon refuses any request on it that also names an explicit identity,
//! even a correct one. A connection that presented no claim only knows the
//! caller from the `consumer_identity` field the request carries, which the
//! SDK fills from the supervised launch environment (module id plus launch
//! nonce).
//!
//! A consumer's connections can differ: a module that keeps running across an
//! in-place daemon upgrade may open its first connection without a claim and,
//! after resuming, reconnect with one. So the identity is chosen per request,
//! from the binding of the very connection that request is written to, and
//! never from a value prepared earlier or from process-wide state.

use super::*;

/// Message of the not-sent error for an explicit nonce identity on a
/// claim-bound connection. The route.open retry loop stops on it: reconnecting
/// would mint another claim, so retrying cannot help.
pub(super) const CONSUMER_IDENTITY_CONFLICT: &str =
    "consumer identity conflicts with connection binding";

impl Shared {
    /// Returns `body` (a JSON object) with the consumer identity that suits a
    /// connection whose claim binding is `claim_bound`. The caller passes the
    /// binding recorded for the same connection generation that supplies the
    /// writer, so a request racing a reconnect never pairs one connection's
    /// identity with another's socket.
    pub(super) fn control_body_with_identity(
        &self,
        body: &[u8],
        claim_bound: bool,
    ) -> Result<serde_json::Value, CallError> {
        let mut body: serde_json::Value = serde_json::from_slice(body)
            .map_err(|err| CallError::not_sent(format!("invalid control request: {err}")))?;
        let fields = body
            .as_object_mut()
            .ok_or_else(|| CallError::not_sent("control request must be a JSON object"))?;
        if claim_bound {
            // The claim already identifies the caller. An explicit identity is
            // refused by the daemon, so refuse it here before it is sent.
            if fields.contains_key("consumer_identity") {
                return Err(CallError::not_sent(CONSUMER_IDENTITY_CONFLICT));
            }
            return Ok(body);
        }
        // Operator-app connections must not even consult the launch environment:
        // the nonce accessor can consume an inherited credential descriptor.
        if self.identity_from_environment && !fields.contains_key("consumer_identity") {
            if let Some(identity) = consumer_identity_from_env() {
                fields.insert(
                    "consumer_identity".into(),
                    serde_json::to_value(identity).map_err(|err| {
                        CallError::not_sent(format!("failed to encode consumer identity: {err}"))
                    })?,
                );
            }
        }
        Ok(body)
    }
}

/// Encodes an activity read without identity; the identity is added when the
/// request is written, by [`Shared::control_body_with_identity`].
pub(super) fn activity_read_body(request: impl serde::Serialize) -> Result<Vec<u8>, CallError> {
    serde_json::to_vec(&request)
        .map_err(|err| CallError::not_sent(format!("failed to encode activity read: {err}")))
}

fn consumer_identity_from_env() -> Option<ConsumerIdentity> {
    let module_id = std::env::var(SUBC_MODULE_ID_ENV)
        .ok()
        .filter(|value| !value.is_empty())?;
    // Through the process's one cached accessor, never a second read of the
    // descriptor. An accessor error (for example a process a module spawned,
    // which inherits the descriptor variable but not the pipe) opens the
    // route without identity: it never falls back to the environment copy,
    // because presenting the module's nonce is exactly what such a process
    // must no longer be able to do.
    let launch_nonce = crate::launch_nonce()
        .ok()
        .flatten()
        .map(|nonce| nonce.value().to_string())?;
    Some(ConsumerIdentity {
        module_id,
        launch_nonce,
    })
}
