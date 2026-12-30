use super::*;
use subc_control::approver::{
    ApproverList, ApproverOp, ApproverRequest, StartAnewReply, StartAnewRequest, StartAnewResult,
    LIST,
};

impl SubcConsumer {
    /// List the devices that can approve here or are still waiting for permission.
    /// Requires a direct connection over the owner's local socket.
    pub async fn approver_list(&self) -> Result<ApproverList, CallError> {
        let list = self
            .control_read(
                LIST,
                &ApproverRequest::List {},
                Instant::now() + self.shared.opts.call_timeout,
            )
            .await?;
        checked(list, ApproverOp::List)
    }

    /// Ask to allow an entry, or remove it without a question. Send the ID and
    /// revision from the same list. This request is not replayed after a lost reply.
    pub async fn approver_decide(
        &self,
        id: &str,
        allow: bool,
        revision: &str,
    ) -> Result<ApproverList, CallError> {
        let body = serde_json::to_vec(&ApproverRequest::Decide {
            id: id.into(),
            allow,
            revision: revision.into(),
        })
        .map_err(|error| CallError::not_sent(error.to_string()))?;
        let timeout = if allow {
            self.shared
                .opts
                .call_timeout
                .saturating_add(OPERATOR_RESPONSE_BUDGET)
        } else {
            self.shared.opts.call_timeout
        };
        match self
            .shared
            .control_call(body, Instant::now() + timeout)
            .await?
        {
            TerminalFrame::Response { body, .. } => checked(
                serde_json::from_slice(&body)
                    .map_err(|error| CallError::invalid_response(error.to_string()))?,
                ApproverOp::Decide,
            ),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "approver.decide returned StreamEnd".to_owned(),
            )),
        }
    }

    /// Start the approval list anew after Connected Devices gave this computer a new
    /// identity. The service asks whether it's you, in this program's terminal if it has
    /// one. When there is nothing to do, it answers without asking, so this can always be
    /// called. This request is not replayed after a lost reply.
    pub async fn approver_start_anew(&self) -> Result<StartAnewResult, CallError> {
        let body = serde_json::to_vec(&StartAnewRequest::new())
            .map_err(|error| CallError::not_sent(error.to_string()))?;
        let timeout = self
            .shared
            .opts
            .call_timeout
            .saturating_add(OPERATOR_RESPONSE_BUDGET);
        match self
            .shared
            .control_call(body, Instant::now() + timeout)
            .await?
        {
            TerminalFrame::Response { body, .. } => serde_json::from_slice(&body)
                .map(|reply: StartAnewReply| reply.result)
                .map_err(|error| CallError::invalid_response(error.to_string())),
            TerminalFrame::Error { body, .. } => Err(CallError::Module(body)),
            TerminalFrame::StreamEnd => Err(CallError::invalid_response(
                "approver.start_anew returned StreamEnd".to_owned(),
            )),
        }
    }
}

fn checked(list: ApproverList, op: ApproverOp) -> Result<ApproverList, CallError> {
    if list.op != op {
        return Err(CallError::invalid_response(
            "unexpected operation in approval list reply".to_owned(),
        ));
    }
    Ok(list)
}
