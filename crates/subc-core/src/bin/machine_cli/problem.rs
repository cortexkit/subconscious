//! Why `ck machine` stopped, as a sentence for a person and as facts for an app.

use cortexkit_causes::{Cause, Causes, StaticCauseDefinition};
use serde_json::{json, Value};
use subc_client_rs::CallError;
use subc_control::{machine::MachineStatusReply, operator_prompt};
use subc_core::{
    causes::{self, machine as words},
    machine::Held,
};
use subc_protocol::{error_codes, ErrorBody};

use super::super::CkError;

#[derive(Debug)]
pub(super) struct Problem(Box<Details>);

#[derive(Debug)]
pub(super) struct Details {
    pub(super) code: String,
    pub(super) sentence: String,
    /// The command that helps, if one does.
    pub(super) next: Option<&'static str>,
    causes: Vec<Cause>,
    /// The state that the service reported, where it isn't the one asked about.
    status: Option<Value>,
}

impl std::ops::Deref for Problem {
    type Target = Details;

    fn deref(&self) -> &Details {
        &self.0
    }
}

impl Problem {
    pub(super) fn new(cause: StaticCauseDefinition, sentence: impl Into<String>) -> Self {
        Self(Box::new(Details {
            code: cause.code.into(),
            sentence: sentence.into(),
            next: None,
            causes: vec![causes::new(cause)],
            status: None,
        }))
    }

    pub(super) fn next(mut self, command: &'static str) -> Self {
        self.0.next = Some(command);
        self
    }

    pub(super) fn status(mut self, status: &MachineStatusReply) -> Self {
        self.0.status = serde_json::to_value(status).ok();
        self
    }

    /// The service couldn't be reached at all.
    pub(super) fn unreachable() -> Self {
        Self::new(
            words::SERVICE_UNREADABLE,
            "CortexKit's service doesn't answer, so nobody can say whether this computer was copied. Nothing was changed.",
        )
        .next("ck stack start")
    }

    pub(super) fn from_call(error: &CallError) -> Self {
        match error {
            CallError::Module(body) => Self::refused(body),
            _ => Self::new(
                words::SERVICE_UNREADABLE,
                "CortexKit's service didn't answer, so nobody knows whether it did this.",
            )
            .next("ck machine"),
        }
    }

    fn refused(body: &ErrorBody) -> Self {
        let reason = body
            .detail
            .as_ref()
            .and_then(|detail| detail["reason"].as_str());
        let not_known = body.code == "unsupported_control_frame";
        let definition = match body.code.as_str() {
            subc_control::machine::MACHINE_NOT_COPIED => words::NOT_WAITING,
            subc_daemon::MACHINE_USE_AGAIN_NOT_YET => words::USE_AGAIN_NOT_YET,
            _ if not_known => words::SERVICE_TOO_OLD,
            _ => words::STATE_CHANGED,
        };
        let text = subc_core::refusal_text(body);
        let (sentence, next) = match body.code.as_str() {
            error_codes::OPERATOR_DECLINED if reason == Some("person") => (
                "You said no when CortexKit asked whether it's you. Nothing was changed.".into(),
                None,
            ),
            _ if reason == Some("operator_prompt_setup_required") => (
                format!(
                    "{}. Nothing was changed.",
                    operator_prompt::SETUP_REQUIRED_REFUSAL
                ),
                Some("ck setup operator-prompt"),
            ),
            _ if not_known => (
                "The running CortexKit is too old to say whether this computer was copied. Update it: ck upgrade".into(),
                Some("ck upgrade"),
            ),
            subc_control::machine::MACHINE_NOT_COPIED => (
                "This CortexKit isn't waiting for a decision. Nothing was changed.".into(),
                Some("ck machine"),
            ),
            subc_control::machine::MACHINE_STATE_CHANGED => (
                "The decision has changed meanwhile, so nothing was done.".into(),
                Some("ck machine"),
            ),
            subc_daemon::MACHINE_USE_AGAIN_NOT_YET => (
                "This version can't use a computer again after another one took its place, because its Fonsos and their chats would be deleted. Nothing was changed. Go on with the other computer. An update brings a way back: ck upgrade".into(),
                Some("ck upgrade"),
            ),
            "machine_unavailable" => (
                "CortexKit couldn't save your choice. Try again in a moment.".into(),
                Some("ck machine"),
            ),
            _ => (as_sentence(&text), Some("ck machine")),
        };
        let own = Causes::from_object(body.detail.as_ref().unwrap_or(&Value::Null));
        Self(Box::new(Details {
            code: body.code.clone(),
            sentence,
            next,
            causes: match own {
                Some(own) => own.into_vec(),
                None => vec![causes::new(definition)],
            },
            status: None,
        }))
    }

    /// Whether this is only an older service that doesn't know the question.
    pub(super) fn is_older_service(&self) -> bool {
        self.code == "unsupported_control_frame"
    }

    /// The members of the stream's `error` line.
    pub(super) fn fields(&self) -> Value {
        let causes: Vec<_> = self.causes.iter().map(Cause::to_json_value).collect();
        let mut fields = json!({"code": self.code, "sentence": self.sentence, "causes": causes});
        if let Some(next) = self.next {
            fields["next"] = json!(next);
        }
        if let Some(status) = &self.status {
            fields["detail"] = json!({"status": status});
        }
        fields
    }
}

impl From<Problem> for CkError {
    fn from(problem: Problem) -> Self {
        let problem = *problem.0;
        let named = problem
            .next
            .filter(|command| !problem.sentence.contains(*command));
        CkError::Rejected {
            message: match named {
                Some(command) => format!("{}\nRun: {command}", problem.sentence),
                None => problem.sentence,
            },
            code: Some(problem.code),
        }
    }
}

/// A refusal of the service as a whole sentence.
fn as_sentence(text: &str) -> String {
    let text = text.trim();
    let mut letters = text.chars();
    let start: String = letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default();
    if start.ends_with(['.', '!', '?']) {
        start
    } else {
        format!("{start}.")
    }
}

/// The refusal of a command that can't do its work on a held computer.
pub(crate) fn held_refusal(held: Held) -> CkError {
    CkError::Rejected {
        message: held.line().into(),
        code: Some(held.code().into()),
    }
}
