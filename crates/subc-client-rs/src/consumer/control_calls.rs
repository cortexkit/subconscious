use super::*;

impl Shared {
    pub(super) async fn control_call(
        self: &Arc<Self>,
        body: Vec<u8>,
        deadline: Instant,
    ) -> Result<TerminalFrame, CallError> {
        self.ensure_connected_for_call(deadline).await?;
        self.send_request(RequestSend::control(body, deadline))
            .await
    }

    pub(super) async fn activity_read_call(
        self: &Arc<Self>,
        body: Vec<u8>,
        deadline: Instant,
    ) -> Result<TerminalFrame, CallError> {
        self.ensure_connected_for_call(deadline).await?;
        self.send_request_with_slot_and_identity(
            RequestSend::control(body, deadline),
            None,
            None,
            ControlRequestKind::ActivityRead,
            None,
        )
        .await
    }
}
