//! One question to the person before a write, with everything that may go with it.

use super::*;

use subc_protocol::{approver::ApproverListChange, session::OPERATOR_CONFIRM_WORDS_CAPABILITY};

/// What [`ModuleHandle::ask_operator`] asks.
#[derive(Debug, Clone)]
pub struct OperatorQuestion {
    summary: String,
    words: Option<serde_json::Value>,
    kind: Option<OperatorConfirmKind>,
    operation: Option<String>,
    pub(super) at_this_computer: bool,
    pairing: Option<subc_protocol::approver::ApproverPairing>,
    key: Option<String>,
    list_change: Option<ApproverListChange>,
}

impl OperatorQuestion {
    /// The question as one English sentence. Every service can show it.
    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            words: None,
            kind: None,
            operation: None,
            at_this_computer: false,
            pairing: None,
            key: None,
            list_change: None,
        }
    }

    /// The same question as a phrase object of `cortexkit-causes`, so that it can be
    /// shown in the person's language. Its English text must be exactly the summary;
    /// otherwise the summary is shown. A service that doesn't read phrases isn't sent any.
    #[must_use]
    pub fn words(mut self, words: serde_json::Value) -> Self {
        self.words = Some(words);
        self
    }

    /// Name the management operation, as [`ModuleHandle::confirm_operation`] does.
    #[must_use]
    pub fn operation(mut self, operation: impl Into<String>) -> Self {
        self.kind = Some(OperatorConfirmKind::Operation);
        self.operation = Some(operation.into());
        self
    }

    /// Ask about pairing or enrolling, as [`ModuleHandle::confirm_enrollment`] does.
    #[must_use]
    pub fn enrollment(mut self) -> Self {
        self.kind = Some(OperatorConfirmKind::Enrollment);
        self.operation = None;
        self
    }

    /// Only a person at this computer may answer, as with
    /// [`ModuleHandle::confirm_at_this_computer`].
    #[must_use]
    pub fn at_this_computer(mut self) -> Self {
        self.at_this_computer = true;
        self
    }

    /// The pairing that the person confirms with this enrollment. The yes opens a place for
    /// the first approval key of this device. Only for a service for which
    /// [`ModuleHandle::supports_approver_keys`] is true; another one isn't sent it.
    #[must_use]
    pub fn approver_pairing(mut self, pairing: subc_protocol::approver::ApproverPairing) -> Self {
        self.pairing = Some(pairing);
        self
    }

    /// The fingerprint of the approval key of an app on this computer that the person
    /// confirms with this enrollment: the SHA-256 of its bytes, 64 lowercase hex digits.
    /// Offer the key right after the yes. Rules as for [`Self::approver_pairing`].
    #[must_use]
    pub fn approver_key(mut self, fingerprint: String) -> Self {
        self.key = Some(fingerprint);
        self
    }

    /// The yes gives this computer a new identity and also starts the service's list of
    /// approval keys anew: the next take-over with another `computer` is answered with an
    /// empty list and asks nobody. The service adds a sentence about that to the summary,
    /// and both together have at most 200 characters. Only a person at this computer can
    /// answer. Not together with [`Self::approver_pairing`] or [`Self::approver_key`].
    ///
    /// A service for which [`ModuleHandle::supports_approver_list_start_anew`] is false isn't
    /// sent this. It asks the question as it stands, and asks again after the take-over.
    #[must_use]
    pub fn start_approver_list_anew(mut self) -> Self {
        self.list_change = Some(ApproverListChange::StartAnew);
        self
    }

    /// The yes lets another computer or a phone add this computer with a code, and the device
    /// that does may then approve what this computer asks for: within 30 minutes, the service
    /// accepts one [`ModuleHandle::approver_place`]. The service adds a sentence about that to
    /// the summary, and both together have at most 200 characters. Only a person at this
    /// computer can answer. Not together with [`Self::approver_pairing`],
    /// [`Self::approver_key`] or [`Self::start_approver_list_anew`]; the last of these two
    /// changes of the list counts.
    ///
    /// A service for which [`ModuleHandle::supports_approver_list_place_adder`] is false isn't
    /// sent this. It asks the question as it stands.
    #[must_use]
    pub fn place_adder(mut self) -> Self {
        self.list_change = Some(ApproverListChange::PlaceAdder);
        self
    }

    fn request(self, route: &RouteHandle) -> OperatorConfirmRequest {
        let mut request = OperatorConfirmRequest::new(self.summary, route.channel, route.epoch)
            .with_kind(self.kind)
            .with_operation(self.operation);
        request.words = self.words;
        request.approver_pairing = self.pairing;
        request.approver_key = self.key;
        request.approver_list = self.list_change;
        if self.at_this_computer {
            request = request.with_answer_at_this_computer();
        }
        request
    }
}

impl ModuleHandle {
    /// Ask the person to authorise one in-flight, unchanged write.
    ///
    /// This does what [`Self::confirm_operator`], [`Self::confirm_operation`],
    /// [`Self::confirm_enrollment`] and [`Self::confirm_at_this_computer`] do, depending on
    /// what the question names, and can carry phrases for the person's language. The
    /// deadline, the withdrawal on drop and the errors are the same.
    pub async fn ask_operator(
        &self,
        question: OperatorQuestion,
        caller_route: &RouteHandle,
    ) -> Result<OperatorConfirmation, OperatorConfirmError> {
        self.ask_operator_within(question, caller_route, OPERATOR_CONFIRM_TIMEOUT)
            .await
    }

    pub(super) async fn ask_operator_within(
        &self,
        question: OperatorQuestion,
        caller_route: &RouteHandle,
        duration: Duration,
    ) -> Result<OperatorConfirmation, OperatorConfirmError> {
        let shared = self.shared();
        if question.at_this_computer && !shared.supports_confirm_at_this_computer() {
            return Err(OperatorConfirmError::Unsupported);
        }
        if question.operation.as_deref() == Some("") {
            return Err(OperatorConfirmError::OperationInvalid);
        }
        let mut question = question;
        if !shared.supports_approver_keys {
            (question.pairing, question.key) = (None, None);
        }
        question
            .list_change
            .take_if(|change| !shared.understands_list_change(change));
        let request = question.request(caller_route);
        let reply = self
            .send_confirm(&shared, request, caller_route, duration)
            .await?;
        Ok(OperatorConfirmation {
            answered_at: reply.answered_at,
            interactive: reply.interactive.unwrap_or(false),
        })
    }
}

impl ModuleHandleShared {
    /// Whether this connection's service reads phrases beside the summary.
    pub(super) fn reads_question_words(&self) -> bool {
        self.daemon_capabilities
            .iter()
            .any(|capability| capability == OPERATOR_CONFIRM_WORDS_CAPABILITY)
    }
}
