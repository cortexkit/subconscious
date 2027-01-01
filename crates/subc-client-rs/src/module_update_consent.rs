use serde::{de::DeserializeOwned, Serialize};
use subc_protocol::update_consent::{
    AcceptReply, AcceptRequest, StartReply, StartRequest, WithdrawReply, WithdrawRequest,
};

use crate::{ModuleHandle, ScopeCallError};

impl ModuleHandle {
    /// Keep a paired device's signed approval for this computer and plan. Only Connected Devices may call.
    /// `statement` and `signature` are base64url without padding.
    pub async fn updates_accept(
        &self,
        device: &str,
        pairing_id: &str,
        plan_digest: &str,
        statement: &str,
        signature: &str,
    ) -> Result<AcceptReply, ScopeCallError> {
        self.update_consent_call(&AcceptRequest::new(
            device,
            pairing_id,
            plan_digest,
            statement,
            signature,
        ))
        .await
    }

    /// Start the kept plan, or return the existing run for the same consent.
    pub async fn updates_start(
        &self,
        device: &str,
        pairing_id: &str,
        plan_digest: &str,
    ) -> Result<StartReply, ScopeCallError> {
        self.update_consent_call(&StartRequest::new(device, pairing_id, plan_digest))
            .await
    }

    /// Withdraw a kept approval. This does not stop a run that already started.
    pub async fn updates_withdraw(
        &self,
        device: &str,
        plan_digest: &str,
    ) -> Result<WithdrawReply, ScopeCallError> {
        self.update_consent_call(&WithdrawRequest::new(device, plan_digest))
            .await
    }

    async fn update_consent_call<T: DeserializeOwned>(
        &self,
        request: &impl Serialize,
    ) -> Result<T, ScopeCallError> {
        let value = self.control_value_call(request, "update consent").await?;
        serde_json::from_value(value).map_err(|error| {
            ScopeCallError::Protocol(format!("invalid update consent answer: {error}"))
        })
    }
}
