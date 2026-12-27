use super::*;
use serde::{de::DeserializeOwned, Serialize};
use subc_control::machine::*;

impl SubcConsumer {
    /// The service's computer decision. Safe to ask again after reconnecting.
    pub async fn machine_status(&self) -> Result<MachineStatusReply, CallError> {
        self.control_read(
            STATUS,
            &MachineStatusRequest::new(),
            Instant::now() + self.shared.opts.call_timeout,
        )
        .await
    }

    /// Ask the person whether to replace the old computer or keep both. Use a
    /// direct same-user local connection. A mutation is never sent twice: after
    /// a lost reply, read [`Self::machine_status`] to learn what persisted.
    pub async fn machine_begin(
        &self,
        decision: MachineDecision,
    ) -> Result<MachineBeginReply, CallError> {
        self.machine_change(
            &MachineBeginRequest::new(decision),
            OPERATOR_RESPONSE_BUDGET,
        )
        .await
    }

    /// Finish the replacement after the vault has been checked. The service
    /// commits the new fingerprint before it begins releasing enabled modules.
    pub async fn machine_finish(&self) -> Result<(), CallError> {
        self.machine_change::<MachineFinishReply>(&MachineFinishRequest::new(), Duration::ZERO)
            .await
            .map(drop)
    }

    /// Drop a pending vault step without releasing the hold.
    pub async fn machine_drop(&self) -> Result<(), CallError> {
        self.machine_change::<MachineDropReply>(&MachineDropRequest::new(), Duration::ZERO)
            .await
            .map(drop)
    }

    async fn machine_change<T: DeserializeOwned>(
        &self,
        request: &impl Serialize,
        extra: Duration,
    ) -> Result<T, CallError> {
        let body =
            serde_json::to_vec(request).map_err(|error| CallError::not_sent(error.to_string()))?;
        let deadline = Instant::now() + self.shared.opts.call_timeout + extra;
        match self.shared.control_call(body, deadline).await? {
            TerminalFrame::Response { body, .. } => serde_json::from_slice(&body)
                .map_err(|error| CallError::invalid_response(error.to_string())),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "a machine request returned StreamEnd".to_owned(),
            )),
        }
    }
}
