//! Confirmations that only a person at this computer may give.

use super::*;

pub use subc_protocol::session::OperatorConfirmAnswerAt;
use subc_protocol::session::OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY;

/// A confirmed write, with what the service said about the answer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OperatorConfirmation {
    /// Where the question was answered. `None` if the service didn't say.
    pub answered_at: Option<OperatorConfirmAnswerAt>,
    /// A person confirmed in a prompt that the computer really showed. `false`
    /// also when the service didn't say.
    pub interactive: bool,
}

impl OperatorConfirmation {
    /// Whether the service says that a person at this computer confirmed in a
    /// prompt. Check this before you do anything that must stand for a person,
    /// such as signing: a confirmation alone can also come from a test setting.
    pub fn is_from_person_at_this_computer(&self) -> bool {
        self.interactive && self.answered_at == Some(OperatorConfirmAnswerAt::ThisComputer)
    }
}

impl ModuleHandle {
    /// Whether the current connection advertised `operator-confirm-answer-at/v1`.
    /// [`Self::confirm_at_this_computer`] checks again on the connection that
    /// it uses for the request.
    pub fn supports_confirm_at_this_computer(&self) -> bool {
        self.shared().supports_confirm_at_this_computer()
    }

    /// Ask a person at this computer to authorise one in-flight, unchanged write.
    ///
    /// Only this computer's own prompt can answer. No paired phone or desktop
    /// is asked, and no confirmation shortcut applies. `operation` names the
    /// manifest operation, when there is one; the person is asked even if the
    /// manifest lists it in `confirm_operations`.
    ///
    /// `Ok` authorises the write like [`Self::confirm_operator`] does, with the
    /// same deadline, withdrawal on drop and errors. To know that a person said
    /// yes, check [`OperatorConfirmation::is_from_person_at_this_computer`].
    ///
    /// A service that doesn't advertise `operator-confirm-answer-at/v1` gets no
    /// request, and the call returns [`OperatorConfirmError::Unsupported`]. Don't
    /// fall back to another confirmation: it may be answered elsewhere.
    pub async fn confirm_at_this_computer(
        &self,
        summary: &str,
        caller_route: &RouteHandle,
        operation: Option<&str>,
    ) -> Result<OperatorConfirmation, OperatorConfirmError> {
        let shared = self.shared();
        if !shared.supports_confirm_at_this_computer() {
            return Err(OperatorConfirmError::Unsupported);
        }
        if operation == Some("") {
            return Err(OperatorConfirmError::OperationInvalid);
        }
        let request =
            OperatorConfirmRequest::new(summary, caller_route.channel, caller_route.epoch)
                .with_kind(operation.map(|_| OperatorConfirmKind::Operation))
                .with_operation(operation.map(str::to_owned))
                .with_answer_at_this_computer();
        let reply = self
            .send_confirm(&shared, request, caller_route, OPERATOR_CONFIRM_TIMEOUT)
            .await?;
        Ok(OperatorConfirmation {
            answered_at: reply.answered_at,
            interactive: reply.interactive.unwrap_or(false),
        })
    }
}

impl ModuleHandleShared {
    fn supports_confirm_at_this_computer(&self) -> bool {
        self.supports_operator_confirm
            && self
                .daemon_capabilities
                .iter()
                .any(|capability| capability == OPERATOR_CONFIRM_ANSWER_AT_CAPABILITY)
    }
}
