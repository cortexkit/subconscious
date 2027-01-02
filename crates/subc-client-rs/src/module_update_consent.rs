use serde::{de::DeserializeOwned, Serialize};
use subc_protocol::update_consent::{
    AcceptReply, AcceptRequest, StartReply, StartRequest, WithdrawReply, WithdrawRequest,
    ACCEPT_OP, START_OP, WITHDRAW_OP,
};

use crate::{ModuleHandle, ScopeCallError};

impl ModuleHandle {
    /// Whether this connection's service advertised support for keeping and rechecking update approvals.
    pub fn supports_update_consent(&self) -> bool {
        self.shared().supports_update_consent
    }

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
        self.update_consent_call(
            ACCEPT_OP,
            &AcceptRequest::new(device, pairing_id, plan_digest, statement, signature),
        )
        .await
    }

    /// Start the kept plan, or return the existing run for the same consent.
    pub async fn updates_start(
        &self,
        device: &str,
        pairing_id: &str,
        plan_digest: &str,
    ) -> Result<StartReply, ScopeCallError> {
        self.update_consent_call(
            START_OP,
            &StartRequest::new(device, pairing_id, plan_digest),
        )
        .await
    }

    /// Withdraw a kept approval. This does not stop a run that already started.
    pub async fn updates_withdraw(
        &self,
        device: &str,
        plan_digest: &str,
    ) -> Result<WithdrawReply, ScopeCallError> {
        self.update_consent_call(WITHDRAW_OP, &WithdrawRequest::new(device, plan_digest))
            .await
    }

    /// Withdraw the approval signed at this time, even if it hasn't arrived yet.
    pub async fn updates_withdraw_at(
        &self,
        device: &str,
        plan_digest: &str,
        issued_at_ms: &str,
    ) -> Result<WithdrawReply, ScopeCallError> {
        let request = WithdrawRequest::new(device, plan_digest).with_issued_at_ms(issued_at_ms);
        self.update_consent_call(WITHDRAW_OP, &request).await
    }

    async fn update_consent_call<T: DeserializeOwned>(
        &self,
        op: &'static str,
        request: &impl Serialize,
    ) -> Result<T, ScopeCallError> {
        let shared = self.shared();
        if !shared.supports_update_consent {
            return Err(ScopeCallError::NotSupported { op });
        }
        let value = Self::control_value_call_on(shared, request, "update consent").await?;
        serde_json::from_value(value).map_err(|error| {
            ScopeCallError::Protocol(format!("invalid update consent answer: {error}"))
        })
    }
}
