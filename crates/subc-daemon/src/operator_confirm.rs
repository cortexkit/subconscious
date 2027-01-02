//! Operator confirmation policy and its blocking provider boundary.
//!
//! The forwarding lock precedes the state lock. Neither a provider call nor
//! an egress send holds either lock while waiting.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use subc_control::operator_prompt::{ACCOUNT_WITHOUT_PASSWORD, NOT_AUTHENTICATED};
use subc_protocol::{
    error_codes,
    manifest::{is_display_safe_char, validate_display_name},
    session::{OperatorConfirmAnswerAt, OperatorConfirmReply, OperatorConfirmRequest},
    ErrorBody, Flags, FrameType, Principal, Priority,
};
use tokio::{
    sync::{oneshot, Notify},
    time::{timeout_at, Instant},
};

use crate::{
    caller_identity::CallerIdentity,
    forwarding::{ModuleEndpointId, ModuleRouteKey, RouteBinding},
    privileged_prompt::Question,
    router::RouteCtx,
    ConnectionId, Frame,
};

mod any_device;
pub(crate) use any_device::AnyDeviceContext;
pub(crate) mod approver_questions;
pub(crate) mod attempt;
mod phone;
pub(crate) mod proof;
pub(crate) use phone::PhoneContext;
pub(crate) mod program;
pub use program::LocalProgram;
pub(crate) mod review;
pub(crate) mod review_devices;
pub(crate) mod review_watch;
mod shortcut;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod staged_upgrade;
pub(crate) use shortcut::ShortcutContext;

/// Person declines of privileged client requests that start a cooldown when
/// they all fall within `DECLINE_WINDOW` of the newest one.
const DECLINE_LIMIT: usize = 3;
const DECLINE_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Measured from the decline that started the cooldown. Refusals during the
/// cooldown are not declines by a person, so they never extend it.
const DECLINE_COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Monotonic time for the repeated-decline cooldown. Tests replace it so the
/// ten-minute window and cooldown can be crossed without waiting.
pub(crate) type CooldownClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Who repeated person declines of privileged requests are counted against.
/// The executable path keeps a reconnecting program under its cooldown; a
/// caller whose executable could not be resolved is counted per connection,
/// because nothing else the daemon owns ties its connections together.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DeclineKey {
    Executable(PathBuf),
    Connection(ConnectionId),
}

impl DeclineKey {
    pub(crate) fn for_caller(caller: &CallerIdentity, connection: ConnectionId) -> Self {
        match caller.executable() {
            Some(executable) => Self::Executable(executable.to_path_buf()),
            None => Self::Connection(connection),
        }
    }
}

impl std::fmt::Display for DeclineKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Executable(path) => write!(f, "{}", path.display()),
            Self::Connection(connection) => write!(
                f,
                "an unidentified local process on connection {}",
                connection.get()
            ),
        }
    }
}

/// A blocking provider publishes a withdraw handle as soon as one exists, then
/// returns only when its prompt has ended. Publishing is allowed to be delayed:
/// the daemon's timeout also covers setup and a delayed handle is still withdrawn.
pub trait OperatorProvider: Send + Sync + 'static {
    /// Whether this provider can attempt strict interactive configuration
    /// presence. Readiness is not approval; the prompt result is authoritative.
    fn config_gate_ready(&self) -> bool {
        false
    }
    /// Whether the person answers with the password of the account that runs this
    /// service, and with nothing else. Then the service first looks whether the
    /// account has one, and doesn't ask a question that nobody can answer.
    fn needs_account_password(&self) -> bool {
        false
    }
    fn prompt(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult;

    /// Configuration approval requires an interactive response. The default
    /// reuses `prompt`, which already refuses a grant made without a prompt;
    /// test providers override this to answer settings prompts separately.
    fn prompt_gate(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.prompt(text, publish)
    }

    /// Ask the question of `program`, the program on this computer that it
    /// belongs to. `None` if it belongs to none, or if that can't be proven.
    /// `gate` chooses [`Self::prompt_gate`]. The default ignores the program,
    /// as every system but Linux does.
    fn prompt_for(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        let _ = program;
        if gate {
            self.prompt_gate(text, publish)
        } else {
            self.prompt(text, publish)
        }
    }

    /// Like [`Self::prompt_for`], and says whether a person really answered.
    /// Only a provider that knows that it showed a prompt may override this.
    /// The default claims nothing, so a yes from a script or a test is never
    /// taken for a person's.
    fn ask(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.prompt_for(text, program, gate, publish).into()
    }

    /// Ask with words already written in the form the native window expects.
    fn ask_catalog(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.ask(text, program, gate, publish)
    }
}

/// A provider's result, with what it knows about how a yes came about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAnswer {
    pub result: ProviderResult,
    /// A person confirmed in a prompt that this computer really showed.
    pub interactive: bool,
}

impl From<ProviderResult> for ProviderAnswer {
    fn from(result: ProviderResult) -> Self {
        Self {
            result,
            interactive: false,
        }
    }
}

/// Called on a blocking thread, never while a daemon lock is held.
pub trait OperatorWithdraw: Send + Sync + 'static {
    fn withdraw(&self, reason: &str);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderResult {
    Approved,
    Declined,
    Unavailable,
    ProviderError {
        reason: &'static str,
    },
    UnsupportedPlatform,
    NoPresence,
    SetupRequired,
    LocalAuthenticationError {
        failure: OperatorOsErrorKind,
        domain: String,
        code: isize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorOsErrorKind {
    Declined,
    NoPresence,
    ProviderError,
}

#[derive(Debug, Clone, Copy)]
pub struct OperatorLimits {
    pub queue_wait: Duration,
    pub prompt_timeout: Duration,
    pub stuck_grace: Duration,
}

impl Default for OperatorLimits {
    fn default() -> Self {
        Self {
            queue_wait: Duration::from_secs(150),
            prompt_timeout: Duration::from_secs(120),
            stuck_grace: Duration::from_secs(10),
        }
    }
}

/// A module waits [`OperatorLimits::delivery_budget`] for the answer, counted from
/// when it asks, which is earlier than the service's count. So the question ends
/// this much before, or the module would never hear that nobody answered.
const ANSWER_MARGIN: Duration = Duration::from_secs(5);

impl OperatorLimits {
    fn question_budget(self) -> Duration {
        self.delivery_budget() - ANSWER_MARGIN
    }

    fn delivery_budget(self) -> Duration {
        self.queue_wait + self.prompt_timeout + self.stuck_grace + Duration::from_secs(10)
    }
}

struct OsProvider {
    /// How long after the prompt call the daemon withdraws. The prompt is told,
    /// so it doesn't ask a second time when no one could still answer.
    prompt_timeout: Duration,
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
struct OsWithdraw(Arc<dyn subc_presence::Withdraw>);
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
impl OperatorWithdraw for OsWithdraw {
    fn withdraw(&self, _: &str) {
        self.0.withdraw();
    }
}

impl OsProvider {
    fn ask_os(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        exact: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        {
            let deadline = std::time::Instant::now().checked_add(self.prompt_timeout);
            let publish: Box<dyn FnOnce(Arc<dyn subc_presence::Withdraw>) + Send> =
                Box::new(move |handle| publish(Arc::new(OsWithdraw(handle))));
            #[cfg(target_os = "linux")]
            if let Some(program) = program.and_then(LocalProgram::to_presence) {
                return os_answer(subc_presence::prompt_for_program(
                    text, &program, deadline, publish,
                ));
            }
            #[cfg(not(target_os = "linux"))]
            let _ = program;
            #[cfg(target_os = "macos")]
            if exact {
                return os_answer(subc_presence::prompt_with_system_reason(
                    text, deadline, publish,
                ));
            }
            #[cfg(not(target_os = "macos"))]
            let _ = exact;
            os_answer(subc_presence::prompt_with_deadline(
                text, None, deadline, publish,
            ))
        }
        #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
        {
            let _ = (text, program, exact, publish, self.prompt_timeout);
            ProviderResult::Unavailable.into()
        }
    }
}

impl OperatorProvider for OsProvider {
    fn config_gate_ready(&self) -> bool {
        cfg!(any(target_os = "macos", windows, target_os = "linux"))
    }

    fn needs_account_password(&self) -> bool {
        // Windows Hello works without a password, and Windows tells only after an
        // attempt that there is none.
        cfg!(target_os = "linux")
    }

    fn prompt(
        &self,
        text: &str,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.ask_os(text, None, false, publish).result
    }

    // The system's prompt is the same for a settings change and for a module's
    // question, so `gate` makes no difference here.
    fn prompt_for(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        _gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderResult {
        self.ask_os(text, program, false, publish).result
    }

    fn ask(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        _gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.ask_os(text, program, false, publish)
    }

    fn ask_catalog(
        &self,
        text: &str,
        program: Option<&LocalProgram>,
        _gate: bool,
        publish: Box<dyn FnOnce(Arc<dyn OperatorWithdraw>) + Send>,
    ) -> ProviderAnswer {
        self.ask_os(text, program, true, publish)
    }
}

/// Only the system's own "approved" means that a person answered its prompt.
/// It reports a yes from a policy rule as a different outcome.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn os_answer(outcome: subc_presence::Outcome) -> ProviderAnswer {
    ProviderAnswer {
        interactive: matches!(outcome, subc_presence::Outcome::Approved),
        result: os_outcome(outcome),
    }
}

/// Convert the operating-system prompt's result into the daemon's provider
/// result. Every confirmation means a person at this computer answered, so an
/// OS policy-rule grant made without showing a prompt (a site polkit rule on
/// Linux) is unavailable, not approval: a module's destructive action and a
/// settings change alike need someone to have seen the request. Keeping this
/// separate from the platform bindings lets tests on every host verify that
/// errors and unavailable providers never grant a write.
#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
fn os_outcome(outcome: subc_presence::Outcome) -> ProviderResult {
    match outcome {
        subc_presence::Outcome::Approved => ProviderResult::Approved,
        subc_presence::Outcome::AuthorizedWithoutPrompt => ProviderResult::Unavailable,
        subc_presence::Outcome::Declined => ProviderResult::Declined,
        subc_presence::Outcome::ProviderError => ProviderResult::Unavailable,
        subc_presence::Outcome::ProviderErrorWithReason { reason } => {
            ProviderResult::ProviderError { reason }
        }
        subc_presence::Outcome::NoPresence => ProviderResult::NoPresence,
        subc_presence::Outcome::SetupRequired => ProviderResult::SetupRequired,
        subc_presence::Outcome::UnsupportedPlatform => ProviderResult::UnsupportedPlatform,
        subc_presence::Outcome::LocalAuthenticationError {
            failure,
            domain,
            code,
        } => ProviderResult::LocalAuthenticationError {
            failure: match failure {
                subc_presence::LocalAuthenticationFailure::Declined => {
                    OperatorOsErrorKind::Declined
                }
                subc_presence::LocalAuthenticationFailure::NoPresence => {
                    OperatorOsErrorKind::NoPresence
                }
                subc_presence::LocalAuthenticationFailure::ProviderError => {
                    OperatorOsErrorKind::ProviderError
                }
            },
            domain,
            code,
        },
        // Future presence providers must fail closed until explicitly mapped.
        _ => ProviderResult::Unavailable,
    }
}

#[cfg(all(test, any(target_os = "macos", windows, target_os = "linux")))]
mod os_outcome_tests {
    use super::*;

    #[test]
    fn config_gate_os_outcomes_require_interactive_confirmation() {
        use crate::config_gate::PresenceDecision as Gate;
        use subc_presence::{LocalAuthenticationFailure as Failure, Outcome as Os};
        for (outcome, expected) in [
            (Os::Approved, Gate::InteractiveApproval),
            (Os::AuthorizedWithoutPrompt, Gate::Unavailable),
            (Os::Declined, Gate::Declined),
            (Os::NoPresence, Gate::Unavailable),
            (Os::SetupRequired, Gate::Unavailable),
            (Os::UnsupportedPlatform, Gate::Unavailable),
            (Os::ProviderError, Gate::Unavailable),
            (
                Os::ProviderErrorWithReason { reason: "no_agent" },
                Gate::Unavailable,
            ),
            (
                Os::ProviderErrorWithReason {
                    reason: subc_presence::NOT_AUTHENTICATED,
                },
                Gate::Declined,
            ),
            (
                Os::LocalAuthenticationError {
                    failure: Failure::Declined,
                    domain: "LA".into(),
                    code: -2,
                },
                Gate::Declined,
            ),
            (
                Os::LocalAuthenticationError {
                    failure: Failure::NoPresence,
                    domain: "LA".into(),
                    code: -4,
                },
                Gate::Unavailable,
            ),
            (
                Os::LocalAuthenticationError {
                    failure: Failure::ProviderError,
                    domain: "LA".into(),
                    code: -1,
                },
                Gate::Unavailable,
            ),
        ] {
            assert_eq!(
                Gate::from_operator_outcome(&Outcome::from_provider(os_outcome(outcome))),
                expected
            );
        }
        assert_eq!(
            Gate::from_operator_outcome(&Outcome::declined(Reason::Backoff)),
            Gate::Declined
        );
        assert_eq!(
            Gate::from_operator_outcome(&Outcome::unavailable(Reason::QueueFull)),
            Gate::Unavailable
        );
        // Nobody answered. The question itself stood on the screen.
        assert_eq!(
            Gate::from_operator_outcome(&Outcome::unavailable(Reason::Timeout)),
            Gate::Declined
        );
    }

    #[test]
    fn only_an_os_approval_counts_as_a_person_at_the_prompt() {
        use subc_presence::Outcome as Os;
        assert!(os_answer(Os::Approved).interactive);
        for outcome in [
            Os::AuthorizedWithoutPrompt,
            Os::Declined,
            Os::ProviderError,
            Os::NoPresence,
            Os::SetupRequired,
            Os::UnsupportedPlatform,
        ] {
            assert!(!os_answer(outcome.clone()).interactive, "{outcome:?}");
        }
    }

    #[test]
    fn policy_authorization_without_a_prompt_never_approves() {
        assert_eq!(
            os_outcome(subc_presence::Outcome::AuthorizedWithoutPrompt),
            ProviderResult::Unavailable
        );
    }

    #[test]
    fn only_an_os_approval_becomes_approved() {
        use subc_presence::Outcome as Os;
        assert_eq!(os_outcome(Os::Approved), ProviderResult::Approved);
        assert_eq!(os_outcome(Os::Declined), ProviderResult::Declined);
        assert_eq!(os_outcome(Os::ProviderError), ProviderResult::Unavailable);
        let root_error = os_outcome(Os::ProviderErrorWithReason {
            reason: "root_user",
        });
        assert_eq!(
            root_error,
            ProviderResult::ProviderError {
                reason: "root_user"
            }
        );
        let refusal = Outcome::from_provider(root_error);
        assert_eq!(refusal.code, error_codes::OPERATOR_PRESENCE_UNAVAILABLE);
        assert_eq!(refusal.reason(), Some("root_user"));
        assert_eq!(os_outcome(Os::NoPresence), ProviderResult::NoPresence);
        assert_eq!(os_outcome(Os::SetupRequired), ProviderResult::SetupRequired);
        // The presence crate and the texts for the person each name this reason.
        let refusal = Outcome::from_provider(os_outcome(Os::ProviderErrorWithReason {
            reason: subc_presence::ACCOUNT_WITHOUT_PASSWORD,
        }));
        assert_eq!(refusal.code, error_codes::OPERATOR_PRESENCE_UNAVAILABLE);
        assert_eq!(refusal.reason(), Some(ACCOUNT_WITHOUT_PASSWORD));
        let refusal = Outcome::from_provider(ProviderResult::SetupRequired);
        assert_eq!(refusal.code, error_codes::OPERATOR_PRESENCE_UNAVAILABLE);
        assert_eq!(refusal.reason(), Some("operator_prompt_setup_required"));
        assert_eq!(
            os_outcome(Os::UnsupportedPlatform),
            ProviderResult::UnsupportedPlatform
        );
        assert_eq!(
            os_outcome(Os::LocalAuthenticationError {
                failure: subc_presence::LocalAuthenticationFailure::NoPresence,
                domain: "com.apple.LocalAuthentication".into(),
                code: -4,
            }),
            ProviderResult::LocalAuthenticationError {
                failure: OperatorOsErrorKind::NoPresence,
                domain: "com.apple.LocalAuthentication".into(),
                code: -4,
            }
        );
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Reason {
    ModuleControlApproval,
    Person,
    NotAuthenticated,
    Backoff,
    Withdrawn(&'static str),
    Timeout,
    QueueWait,
    ProviderStuck,
    ModuleLimit,
    QueueFull,
    Busy,
    NoPresence,
    SetupRequired,
    AccountWithoutPassword,
    UnsupportedPlatform,
    RootUser,
    AppOnly,
    ProviderError,
    PhonePathUnavailable,
    ReviewUnsupported,
    CheckFailed,
    ApprovalProof(proof::Judgement),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    StagedUpgrade(StagedApprovalRefusal),
    External(Cow<'static, str>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StagedApprovalRefusal {
    Clock,
    PromptText,
    Expired,
    AlreadyApproved,
    Id,
    Body,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl StagedApprovalRefusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Clock => "approval_clock",
            Self::PromptText => "prompt_text",
            Self::Expired => "approval_expired",
            Self::AlreadyApproved => "already_approved",
            Self::Id => "approval_id",
            Self::Body => "approval_body",
        }
    }

    fn cause(self) -> Option<cortexkit_causes::Cause> {
        use crate::causes::*;
        Some(new(match self {
            Self::Expired => VERIFY_WITHDRAWN,
            Self::Clock | Self::PromptText | Self::Id | Self::Body => VERIFY_FAILED,
            Self::AlreadyApproved => return None,
        }))
    }
}

impl Reason {
    fn as_str(&self) -> &str {
        match self {
            Self::ModuleControlApproval => "module_control_approval",
            Self::Person => "person",
            Self::NotAuthenticated => NOT_AUTHENTICATED,
            Self::Backoff => "backoff",
            Self::Withdrawn(reason) => reason,
            Self::Timeout => "timeout",
            Self::QueueWait => "queue_wait",
            Self::ProviderStuck => "provider_stuck",
            Self::ModuleLimit => "module_limit",
            Self::QueueFull => "queue_full",
            Self::Busy => "busy",
            Self::NoPresence => "no_presence",
            Self::SetupRequired => "operator_prompt_setup_required",
            Self::AccountWithoutPassword => subc_control::operator_prompt::ACCOUNT_WITHOUT_PASSWORD,
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::RootUser => "root_user",
            Self::AppOnly => "app_only",
            Self::ProviderError => "provider_error",
            Self::PhonePathUnavailable => "phone_path_unavailable",
            Self::ReviewUnsupported => "review_unsupported",
            Self::CheckFailed => "check_failed",
            Self::ApprovalProof(judgement) => judgement.definition().code,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::StagedUpgrade(reason) => reason.as_str(),
            Self::External(reason) => reason,
        }
    }

    // Providers and connected devices already send free-form reason strings.
    // Preserve their words without treating an unfamiliar reason as a person's refusal.
    fn external(reason: impl Into<Cow<'static, str>>) -> Self {
        let reason = reason.into();
        match reason.as_ref() {
            "root_user" => Self::RootUser,
            subc_control::operator_prompt::ACCOUNT_WITHOUT_PASSWORD => Self::AccountWithoutPassword,
            _ => Self::External(reason),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Outcome {
    pub code: &'static str,
    reason: Option<Reason>,
    pub(crate) module_control_grant: Option<ModuleControlGrant>,
    retry_after_ms: Option<u64>,
    os_error_domain: Option<String>,
    os_error_code: Option<isize>,
    service_answered_on: Option<&'static str>,
    /// Set for a question that only this computer may answer: whether a person
    /// confirmed in a prompt it showed. `None` for every other question, whose
    /// reply must stay as it was.
    confirmed_here: Option<bool>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) staged_expires_at: Option<u64>,
}
/// The message of an approval that was refused without a question.
const TOO_MANY_DECLINES: &str = "Nobody was asked: too many recent declines.";

#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn backoff_detail(retry_after_ms: u64) -> serde_json::Value {
    crate::causes::with_cause(
        Some(legacy_backoff_detail(retry_after_ms)),
        backoff_cause(retry_after_ms, std::time::SystemTime::now()),
    )
    .expect("backoff detail is always present")
}

fn legacy_backoff_detail(retry_after_ms: u64) -> serde_json::Value {
    serde_json::json!({"reason": "backoff", "retry_after_ms": retry_after_ms})
}

fn backoff_cause(retry_after_ms: u64, now: std::time::SystemTime) -> cortexkit_causes::Cause {
    // The existing delay is relative; translated messages need an absolute time.
    let until = crate::stderr_tail::unix_ms(now)
        .saturating_add(retry_after_ms)
        .min((1 << 53) - 1);
    crate::causes::new(crate::causes::VERIFY_WAIT_A_MOMENT)
        .with_value("until", cortexkit_causes::Value::time(until))
}

impl Outcome {
    fn reason(&self) -> Option<&str> {
        self.reason.as_ref().map(Reason::as_str)
    }

    pub(crate) fn cause(&self, now: std::time::SystemTime) -> Option<cortexkit_causes::Cause> {
        use crate::causes::*;
        let definition = match &self.reason {
            None => {
                return (self.code == "dangerous_from_terminal").then(|| new(VERIFY_ONLY_IN_APP))
            }
            Some(reason) => match reason {
                Reason::ModuleControlApproval => return None,
                Reason::Person => VERIFY_DECLINED,
                Reason::NotAuthenticated => VERIFY_WRONG_PASSWORD,
                Reason::Backoff => {
                    return self.retry_after_ms.map(|delay| backoff_cause(delay, now))
                }
                Reason::Withdrawn(_) => VERIFY_WITHDRAWN,
                Reason::Timeout => VERIFY_TIMED_OUT,
                // The person never saw a question that waited too long for its turn.
                Reason::QueueWait
                | Reason::ProviderStuck
                | Reason::ModuleLimit
                | Reason::QueueFull
                | Reason::Busy => VERIFY_ANOTHER_OPEN,
                Reason::NoPresence => VERIFY_NOBODY_HERE,
                Reason::SetupRequired => VERIFY_NEEDS_SETUP,
                Reason::AccountWithoutPassword => VERIFY_NO_PASSWORD,
                Reason::RootUser => VERIFY_NOT_FOR_ROOT,
                Reason::UnsupportedPlatform => VERIFY_NOT_POSSIBLE,
                Reason::AppOnly => VERIFY_ONLY_IN_APP,
                Reason::ProviderError
                | Reason::PhonePathUnavailable
                | Reason::ReviewUnsupported
                | Reason::CheckFailed => VERIFY_FAILED,
                Reason::ApprovalProof(judgement) => judgement.definition(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                Reason::StagedUpgrade(reason) => return reason.cause(),
                Reason::External(raw) => match raw.as_ref() {
                    NOT_AUTHENTICATED => VERIFY_WRONG_PASSWORD,
                    "timeout" => VERIFY_TIMED_OUT,
                    "route_closed" | "module_closed" | "caller_cancelled" | "shutdown" => {
                        VERIFY_WITHDRAWN
                    }
                    "no_presence" => VERIFY_NOBODY_HERE,
                    "queue_wait" | "provider_stuck" | "module_limit" | "queue_full" | "busy" => {
                        VERIFY_ANOTHER_OPEN
                    }
                    "operator_prompt_setup_required" => VERIFY_NEEDS_SETUP,
                    "unsupported_platform" => VERIFY_NOT_POSSIBLE,
                    "app_only" | "dangerous_from_terminal" => VERIFY_ONLY_IN_APP,
                    _ => VERIFY_FAILED,
                },
            },
        };
        Some(new(definition))
    }

    fn presence_answer(&self) -> Option<subc_protocol::session::PresenceOutcome> {
        use subc_protocol::session::PresenceOutcome;
        match (self.code, self.reason()) {
            ("confirmed", _) => Some(PresenceOutcome::Verified),
            (error_codes::OPERATOR_DECLINED, Some("person")) => Some(PresenceOutcome::Declined),
            _ => None,
        }
    }

    /// For how long nobody is asked any more, if that is why this was refused.
    pub(crate) fn backoff_ms(&self) -> Option<u64> {
        self.retry_after_ms
            .filter(|_| self.reason() == Some("backoff"))
    }

    /// What a refused approval of settings tells in addition, for the answers that
    /// weren't a person's "no". An approval has an error code of its own.
    pub(crate) fn not_a_no(&self) -> Option<(&'static str, serde_json::Value)> {
        if let Some(retry_after_ms) = self.backoff_ms() {
            return Some((TOO_MANY_DECLINES, legacy_backoff_detail(retry_after_ms)));
        }
        match self.reason() {
            Some(NOT_AUTHENTICATED) => Some((
                "The password was wrong, or the question was closed.",
                serde_json::json!({"reason": NOT_AUTHENTICATED}),
            )),
            Some("timeout") => Some((
                "Nobody answered before the question ended.",
                serde_json::json!({"reason": "timeout"}),
            )),
            _ => None,
        }
    }

    /// The reason why nobody could be asked, with the sentence for the person,
    /// if there is one that tells what to do.
    pub(crate) fn what_to_change(&self) -> Option<(&str, &'static str)> {
        if self.code != error_codes::OPERATOR_PRESENCE_UNAVAILABLE {
            return None;
        }
        let reason = self.reason()?;
        Some((
            reason,
            subc_control::operator_prompt::refusal_sentence(reason)?,
        ))
    }

    pub(crate) fn declined_here(&self) -> bool {
        self.code == error_codes::OPERATOR_DECLINED
            && self.reason() == Some("person")
            && self.service_answered_on != Some("paired_device")
    }

    pub(crate) fn unavailable(reason: Reason) -> Self {
        Self {
            code: error_codes::OPERATOR_PRESENCE_UNAVAILABLE,
            reason: Some(reason),
            module_control_grant: None,
            retry_after_ms: None,
            os_error_domain: None,
            os_error_code: None,
            service_answered_on: None,
            confirmed_here: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            staged_expires_at: None,
        }
    }
    pub(crate) fn declined(reason: Reason) -> Self {
        Self {
            code: error_codes::OPERATOR_DECLINED,
            reason: Some(reason),
            module_control_grant: None,
            retry_after_ms: None,
            os_error_domain: None,
            os_error_code: None,
            service_answered_on: None,
            confirmed_here: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            staged_expires_at: None,
        }
    }
    fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }
    pub(crate) fn refusal(code: &'static str) -> Self {
        Self {
            code,
            reason: None,
            module_control_grant: None,
            retry_after_ms: None,
            os_error_domain: None,
            os_error_code: None,
            service_answered_on: None,
            confirmed_here: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            staged_expires_at: None,
        }
    }
    fn from_provider(result: ProviderResult) -> Self {
        match result {
            ProviderResult::Approved => Self {
                code: "confirmed",
                reason: None,
                module_control_grant: None,
                retry_after_ms: None,
                os_error_domain: None,
                os_error_code: None,
                service_answered_on: None,
                confirmed_here: None,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                staged_expires_at: None,
            },
            ProviderResult::Declined => Self::declined(Reason::Person),
            ProviderResult::Unavailable => Self::unavailable(Reason::ProviderError),
            // Somebody was asked and couldn't prove who they are. That is refused
            // like a decline, but only `person` counts as one.
            ProviderResult::ProviderError {
                reason: NOT_AUTHENTICATED,
            } => Self::declined(Reason::NotAuthenticated),
            ProviderResult::ProviderError { reason } => Self::unavailable(Reason::external(reason)),
            ProviderResult::UnsupportedPlatform => Self::unavailable(Reason::UnsupportedPlatform),
            ProviderResult::NoPresence => Self::unavailable(Reason::NoPresence),
            ProviderResult::SetupRequired => Self::unavailable(Reason::SetupRequired),
            ProviderResult::LocalAuthenticationError {
                failure,
                domain,
                code,
            } => {
                let mut outcome = match failure {
                    OperatorOsErrorKind::Declined => Self::declined(Reason::Person),
                    OperatorOsErrorKind::NoPresence => Self::unavailable(Reason::NoPresence),
                    OperatorOsErrorKind::ProviderError => Self::unavailable(Reason::ProviderError),
                };
                outcome.os_error_domain = Some(domain);
                outcome.os_error_code = Some(code);
                outcome
            }
        }
    }
    pub(crate) fn frame(self, request: &Frame) -> Frame {
        self.frame_at(request, std::time::SystemTime::now())
    }

    fn frame_at(self, request: &Frame, now: std::time::SystemTime) -> Frame {
        // A refusal is the daemon's own answer to the client's request, so
        // its ERROR carries the daemon-origin bit; a confirmation is a plain
        // response and keeps the control flags.
        let (ty, body, daemon_origin) = if self.code == "confirmed" {
            (
                FrameType::Response,
                serde_json::to_vec(&match self.confirmed_here {
                    Some(interactive) => {
                        OperatorConfirmReply::confirmed_at_this_computer(interactive)
                    }
                    None => OperatorConfirmReply::confirmed(),
                })
                .expect("serializable reply"),
                false,
            )
        } else {
            let mut error = ErrorBody::new(self.code, "operator confirmation refused");
            if let Some(reason) = self.reason() {
                let detail = match self.retry_after_ms {
                    Some(retry_after_ms) => {
                        serde_json::json!({"reason": reason, "retry_after_ms": retry_after_ms})
                    }
                    None => serde_json::json!({"reason": reason}),
                };
                error = error.with_detail(detail);
            }
            if let Some(cause) = self.cause(now) {
                error.detail = crate::causes::with_cause(error.detail, cause);
                if let Some(detail) = error.detail.as_mut() {
                    detail.sort_all_objects();
                }
            }
            let mut body = serde_json::to_vec(&error).expect("serializable error");
            // A device's free-form reason can fill a whole frame. Adding a cause
            // must not replace a refusal that previously fitted with a different one.
            if body.len() > subc_protocol::MAX_FRAME_BODY_LEN as usize {
                if let Some(detail) = error
                    .detail
                    .as_mut()
                    .and_then(serde_json::Value::as_object_mut)
                {
                    detail.remove("causes");
                }
                body = serde_json::to_vec(&error).expect("serializable error");
            }
            (FrameType::Error, body, true)
        };
        let flags = if daemon_origin {
            crate::router::daemon_error_flags()
        } else {
            Flags::new(false, Priority::Passive, false)
        };
        // A phone reason can fit in its reply but not in the larger error body.
        if body.len() > subc_protocol::MAX_FRAME_BODY_LEN as usize {
            return phone::unavailable().frame_at(request, now);
        }
        Frame::build_with_version(
            request.header.ver,
            ty,
            flags,
            0,
            0,
            request.header.corr,
            body,
        )
        .expect("bounded control reply")
    }
}

impl crate::config_gate::PresenceDecision {
    pub(crate) fn from_operator_outcome(outcome: &Outcome) -> Self {
        match outcome.code {
            "confirmed" => Self::InteractiveApproval,
            error_codes::OPERATOR_DECLINED => Self::Declined,
            // Keep the settings refusal code when an unanswered question ends.
            // The caller uses the outcome to explain that nobody declined it.
            _ if outcome.reason() == Some("timeout") => Self::Declined,
            _ => Self::Unavailable,
        }
    }
}

fn retry_after_ms(remaining: Duration) -> u64 {
    let whole_milliseconds = remaining.as_millis();
    let rounded_milliseconds =
        whole_milliseconds + u128::from(!remaining.subsec_nanos().is_multiple_of(1_000_000));
    u64::try_from(rounded_milliseconds).expect("operator confirmation backoff fits in u64")
}

/// Every refusal of this kind says when it is worth trying again.
fn backoff(remaining: Duration) -> Outcome {
    Outcome::declined(Reason::Backoff).with_retry_after_ms(retry_after_ms(remaining))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn audit(
    module_id: &str,
    summary: &str,
    principal: &str,
    outcome: &Outcome,
    wait: Duration,
    prompt: Duration,
    prompt_shown: bool,
    device: Option<&str>,
) {
    audit_with_presence(
        module_id,
        summary,
        principal,
        outcome,
        wait,
        prompt,
        prompt_shown,
        device,
        PresenceAudit::default(),
        None,
    );
}

#[derive(Default)]
struct PresenceAudit<'a> {
    any_device: any_device::Audit,
    winning_device: Option<&'a str>,
}

/// A question can name somebody's mail address, and people send logs along with an
/// error report. The rest of the sentence stays, because it says what was approved.
fn without_addresses(summary: &str) -> std::borrow::Cow<'_, str> {
    static ADDRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"[^\s"'“”<>(),;:]+@[^\s"'“”<>(),;:?!]*[^\s"'“”<>(),;:?!.]"#)
            .expect("valid address pattern")
    });
    ADDRESS.replace_all(summary, "[mail address]")
}

#[allow(clippy::too_many_arguments)]
fn audit_with_presence(
    module_id: &str,
    summary: &str,
    principal: &str,
    outcome: &Outcome,
    wait: Duration,
    prompt: Duration,
    prompt_shown: bool,
    device: Option<&str>,
    presence: PresenceAudit<'_>,
    asked_for: Option<ConnectionId>,
) {
    let reason = match (module_id, outcome.reason()) {
        (subc_control::ops::APP_OPEN, Some("backoff")) => "asked too often; wait for the cooldown",
        (_, reason) => reason.unwrap_or_default(),
    };
    let (any_device, any_device_outcome, any_device_reason) = presence.any_device.fields();
    let summary = without_addresses(summary);
    tracing::info!(target: "subc_daemon::operator_confirm", module_id, summary = ?summary,
        principal, outcome = outcome.code, reason,
        asked_for_connection = asked_for.map(ConnectionId::get),
        presence = if device.is_some() { "phone" } else { "computer" }, device,
        any_device, any_device_outcome, any_device_reason,
        decided_by = if presence.winning_device.is_some() || outcome.service_answered_on == Some("paired_device") { "device" } else { "local" },
        answered_on = outcome.service_answered_on,
        answer_at = outcome.confirmed_here.map(|_| "this_computer"), interactive = outcome.confirmed_here,
        approval_id = outcome.module_control_grant.map(|grant| grant.id),
        os_error_domain = ?outcome.os_error_domain, os_error_code = ?outcome.os_error_code,
        wait_ms = wait.as_millis() as u64, prompt_ms = prompt.as_millis() as u64,
        prompt_shown, "operator_confirm_audit");
}

fn principal_label(principal: &Principal) -> String {
    match principal {
        Principal::Direct => "direct".into(),
        Principal::Reserved { module_id } => format!("reserved:{module_id}"),
        Principal::Unverified => String::new(),
    }
}

/// What people call the desktop app, whose id is `alfonso-desktop`.
pub(crate) const ALFONSO_NAME: &str = "Alfonso";

pub(crate) struct PromptNames<'a> {
    requester: Option<&'a str>,
    opener_display_name: Option<&'a str>,
    opened_by_alfonso: bool,
    asked_over: Option<AskedOverPrompt>,
}

/// A second route supplies prompt context, not caller authority.
#[derive(Clone, Copy)]
pub(crate) struct AskedOverPrompt {
    pub route: ModuleRouteKey,
    pub program: ConnectionId,
    pub opened_by_alfonso: bool,
    pub terminal_refused: bool,
}

use crate::cortexkit_modules::GENERIC_MODULE_DISPLAY_NAME as GENERIC_MODULE_PROMPT_NAME;

impl<'a> PromptNames<'a> {
    pub(crate) fn new(
        requester_id: &'a str,
        requester_display_name: Option<&'a str>,
        opener_display_name: Option<&'a str>,
    ) -> Self {
        Self {
            requester: module_prompt_name(requester_id, requester_display_name),
            opener_display_name,
            opened_by_alfonso: false,
            asked_over: None,
        }
    }

    /// Whether the service has recognised the program behind the route's connection as
    /// Alfonso. The route itself only says so for a module that asks for it with a
    /// capability, and the person should read the same name for every module.
    pub(crate) fn opened_by_alfonso(mut self, recognised: bool) -> Self {
        self.opened_by_alfonso = recognised;
        self
    }

    pub(crate) fn asked_over(mut self, named: Option<AskedOverPrompt>) -> Self {
        self.asked_over = named;
        self
    }

    fn is_alfonso(&self, binding: &RouteBinding) -> bool {
        matches!(binding.principal, Principal::Direct)
            && (self.opened_by_alfonso
                || binding
                    .operator_app
                    .as_ref()
                    .is_some_and(crate::operator_apps::OperatorAppStamp::is_alfonso))
    }

    pub(crate) fn asked_by(&self) -> &'a str {
        self.requester.unwrap_or(GENERIC_MODULE_PROMPT_NAME)
    }
}

pub(crate) fn module_prompt_name<'a>(
    module_id: &'a str,
    display_name: Option<&'a str>,
) -> Option<&'a str> {
    crate::cortexkit_modules::presented_name(module_id, display_name)
        .filter(|name| validate_display_name(name).is_ok())
        .or_else(|| {
            validate_display_name(module_id)
                .is_ok()
                .then_some(module_id)
        })
}

pub(crate) fn valid_summary(summary: &str) -> bool {
    summary.trim() == summary
        && (1..=200).contains(&summary.chars().count())
        && summary.chars().all(is_display_safe_char)
}

const MODULE_CONTROL_GRANT_LIFETIME: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Copy, Debug)]
pub(crate) struct ModuleControlGrant {
    id: u64,
    expires: Instant,
}

impl ModuleControlGrant {
    pub(crate) fn remaining_ms(self) -> u64 {
        self.expires
            .saturating_duration_since(Instant::now())
            .as_millis() as u64
    }

    pub(crate) fn audit_operation(self, operation: &str, text: &str, caller: &str) {
        let outcome = Outcome {
            reason: Some(Reason::ModuleControlApproval),
            module_control_grant: Some(self),
            ..Outcome::from_provider(ProviderResult::Approved)
        };
        audit(
            operation,
            text,
            caller,
            &outcome,
            Duration::ZERO,
            Duration::ZERO,
            false,
            None,
        );
    }
}

enum ClientPrompt {
    Privileged,
    Presence,
    Approver,
    ModuleControlGrant,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    StagedUpgrade(staged_upgrade::Clock),
}

enum RequestKind {
    Module(ModuleRouteKey),
    Privileged {
        answer: Mutex<Option<oneshot::Sender<Outcome>>>,
        key: DeclineKey,
        prompt: ClientPrompt,
    },
}

struct Request {
    gate_presence: bool,
    /// The connection of the local program that the question belongs to.
    program_of: Option<ConnectionId>,
    asked_over: Option<AskedOverPrompt>,
    id: u64,
    module_id: String,
    /// A module's own words, or what the audit keeps of the service's question.
    summary: String,
    principal: String,
    /// The legacy text, also kept for paired devices.
    text: String,
    native: crate::prompt_words::NativeWords,
    presence_words: Option<serde_json::Value>,
    kind: RequestKind,
    ctx: RouteCtx,
    frame: Frame,
    arrived: Instant,
    /// When the question ends without an answer.
    question_deadline: Instant,
    // A handoff reserves its queue position before its outcome append finishes.
    prompt_ready: std::sync::atomic::AtomicBool,
    shortcut_audit: bool,
    phone: Option<PhoneContext>,
    any_device: Option<AnyDeviceContext>,
    /// Only this computer's own prompt may answer.
    answer_here: bool,
    approver_confirmation: Option<Box<crate::control::approver_ops::Confirmation>>,
    review: Option<Mutex<Option<review::ServiceReview>>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Request {
    fn is_staged_upgrade(&self) -> bool {
        matches!(
            self.kind,
            RequestKind::Privileged {
                prompt: ClientPrompt::StagedUpgrade(_),
                ..
            }
        )
    }
}

struct Active {
    request: Arc<Request>,
    started: Option<Instant>,
    local_scheduled: bool,
    handle: Option<Arc<dyn OperatorWithdraw>>,
    // The local provider can no longer decide. A Desktop handoff sets this
    // before the overall service review has an answer.
    committed: bool,
    withdrawn: Option<(Instant, &'static str)>,
    withdraw_started: bool,
    any_device: Option<any_device::Race>,
    any_device_audit: any_device::Audit,
    release_for_desktop: Option<oneshot::Sender<()>>,
}

impl Active {
    fn new(request: Arc<Request>) -> Self {
        Self {
            request,
            started: None,
            local_scheduled: false,
            handle: None,
            committed: false,
            withdrawn: None,
            withdraw_started: false,
            any_device: None,
            any_device_audit: any_device::Audit::NotAsked,
            release_for_desktop: None,
        }
    }

    fn finish_remote(&mut self, deadline_elapsed: bool) -> PresenceAudit<'static> {
        let was_pending = self
            .any_device
            .as_mut()
            .is_some_and(|race| race.cancel_remote.take().is_some());
        if was_pending && deadline_elapsed {
            self.any_device_audit =
                any_device::Audit::Asked(any_device::RemoteAudit::new("timeout"));
        }
        PresenceAudit {
            any_device: self.any_device_audit,
            winning_device: None,
        }
    }

    fn local_finished(&self) -> bool {
        self.any_device
            .as_ref()
            .is_some_and(|race| race.local_finished)
    }

    fn local_deadline(&self, timeout: Duration) -> Option<Instant> {
        if self
            .any_device
            .as_ref()
            .is_some_and(|race| race.local_failure.is_some())
        {
            return None;
        }
        self.started.map(|at| at + timeout)
    }
}

// After grace only the in-flight provider call needs tracking, not its queue slot.
struct StuckPrompt {
    id: u64,
    reason: &'static str,
    shown: bool,
    release_for_desktop: Option<oneshot::Sender<()>>,
}

#[cfg(test)]
impl StuckPrompt {
    fn for_test() -> Self {
        Self {
            id: 0,
            reason: "timeout",
            shown: false,
            release_for_desktop: None,
        }
    }
}

struct State {
    provider: Arc<dyn OperatorProvider>,
    words: Option<Arc<dyn crate::prompt_words::PromptWords>>,
    /// Whether this computer could ask, as `server.describe` tells it.
    readiness: Arc<crate::operator_prompt::Reader>,
    limits: OperatorLimits,
    queue: VecDeque<Arc<Request>>,
    modules: HashMap<String, u64>,
    warned_display_ids: HashSet<String>,
    backoff: HashMap<(String, String), Instant>,
    cooldown_clock: CooldownClock,
    /// Recent person declines of privileged requests, oldest first.
    declines: HashMap<DeclineKey, VecDeque<Instant>>,
    /// When each privileged caller's cooldown ends.
    cooldowns: HashMap<DeclineKey, Instant>,
    module_control_grants: HashMap<ConnectionId, ModuleControlGrant>,
    /// What was seen of each client connection when it was accepted.
    programs: HashMap<ConnectionId, program::ProgramEvidence>,
    prompt: Option<Active>,
    /// The question that a review in Alfonso asks in the system's window.
    review_prompt: Option<u64>,
    reviews: review::Reviews,
    stuck: Option<StuckPrompt>,
    running: bool,
    next_id: u64,
    shortcuts: HashMap<u64, shortcut::Pending>,
    phones: HashMap<u64, phone::Pending>,
    #[cfg(test)]
    deliveries: usize,
}

impl State {
    fn warn_unsuitable_display_id_once(&mut self, module_id: &str) {
        if self.warned_display_ids.insert(module_id.to_owned()) {
            tracing::warn!(
                module_id = %module_id.escape_default(),
                "module ID is not fit for display in an operator confirmation"
            );
        }
    }
}

pub(crate) struct OperatorConfirms {
    state: Mutex<State>,
    approver_store: Mutex<std::sync::Weak<crate::config_gate::runtime::RuntimeOwner>>,
    approver_questions: approver_questions::Questions,
    wake: Notify,
    #[cfg(test)]
    answer_processed: Notify,
}

struct WithdrawOnDrop {
    confirms: Arc<OperatorConfirms>,
    id: u64,
}

impl Drop for WithdrawOnDrop {
    fn drop(&mut self) {
        self.confirms
            .withdraw_matching(|request| request.id == self.id, "caller_cancelled");
    }
}
impl std::fmt::Debug for OperatorConfirms {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperatorConfirms").finish_non_exhaustive()
    }
}
impl Default for OperatorConfirms {
    fn default() -> Self {
        Self {
            approver_store: Mutex::default(),
            approver_questions: Default::default(),
            state: Mutex::new(State {
                provider: Arc::new(OsProvider {
                    prompt_timeout: OperatorLimits::default().prompt_timeout,
                }),
                words: None,
                readiness: Arc::default(),
                limits: OperatorLimits::default(),
                queue: VecDeque::new(),
                modules: HashMap::new(),
                warned_display_ids: HashSet::new(),
                backoff: HashMap::new(),
                cooldown_clock: Arc::new(Instant::now),
                declines: HashMap::new(),
                cooldowns: HashMap::new(),
                module_control_grants: HashMap::new(),
                programs: HashMap::new(),
                prompt: None,
                review_prompt: None,
                reviews: review::Reviews::default(),
                stuck: None,
                running: false,
                next_id: 0,
                shortcuts: HashMap::new(),
                phones: HashMap::new(),
                #[cfg(test)]
                deliveries: 0,
            }),
            wake: Notify::new(),
            #[cfg(test)]
            answer_processed: Notify::new(),
        }
    }
}
impl OperatorConfirms {
    pub(crate) fn config_gate_ready(&self) -> bool {
        let state = self.lock();
        state.stuck.is_none() && state.provider.config_gate_ready()
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub(crate) fn readiness(&self) -> Arc<crate::operator_prompt::Reader> {
        Arc::clone(&self.lock().readiness)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn is_asking_paired_devices_for_test(&self) -> bool {
        self.lock()
            .prompt
            .as_ref()
            .is_some_and(|active| active.any_device.is_some())
    }
    /// The result of a question that `provider` can't get an answer to, because
    /// the account has no password. `None` means to ask, also if that isn't known.
    async fn refused_before_asking(
        &self,
        provider: &dyn OperatorProvider,
    ) -> Option<ProviderResult> {
        if !provider.needs_account_password() {
            return None;
        }
        let readiness = self.readiness();
        let missing = readiness.password_missing().await;
        missing.then_some(ProviderResult::ProviderError {
            reason: ACCOUNT_WITHOUT_PASSWORD,
        })
    }
    pub(crate) fn configure(&self, provider: Arc<dyn OperatorProvider>, limits: OperatorLimits) {
        let mut state = self.lock();
        assert!(
            !state.running && state.stuck.is_none() && state.modules.is_empty(),
            "configure before serving"
        );
        state.provider = provider;
        state.limits = limits;
    }
    pub(crate) fn configure_bootstrap(&self, config: &crate::bootstrap::BootstrapConfig) {
        let provider: Arc<dyn OperatorProvider> = Arc::new(OsProvider {
            prompt_timeout: config.operator_timeout,
        });
        #[cfg(feature = "test-support")]
        let provider = {
            let selected = test_provider::select(
                Arc::clone(&provider),
                config.operator_script.as_deref(),
                config.operator_events.as_deref(),
                std::env::current_exe().ok().as_deref(),
            );
            // A script answers also on a computer that couldn't ask a person.
            if !Arc::ptr_eq(&provider, &selected) {
                self.lock().readiness = Arc::new(crate::operator_prompt::Reader::reading(
                    subc_control::operator_prompt::OperatorPrompt::ready,
                ));
            }
            selected
        };
        self.configure(
            provider,
            OperatorLimits {
                queue_wait: config.operator_queue_wait,
                prompt_timeout: config.operator_timeout,
                stuck_grace: config.operator_stuck_grace,
            },
        );
        self.lock().words.clone_from(&config.prompt_words);
    }

    fn window_text<'a>(
        &self,
        owner: &str,
        words: &crate::prompt_words::NativeWords,
        fallback: &'a str,
    ) -> crate::prompt_words::WindowText<'a> {
        let catalog = self.lock().words.clone();
        match catalog {
            Some(catalog) => crate::prompt_words::window_text(&*catalog, owner, words, fallback),
            None => crate::prompt_words::WindowText::Legacy(fallback),
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn configure_script(
        &self,
        script: &std::path::Path,
        events: Option<&std::path::Path>,
        limits: Option<OperatorLimits>,
    ) {
        let limits = limits.unwrap_or_default();
        let provider = test_provider::select(
            Arc::new(OsProvider {
                prompt_timeout: limits.prompt_timeout,
            }),
            Some(script),
            events,
            test_provider::current_executable().as_deref(),
        );
        self.configure(provider, limits);
    }

    /// Called while the forwarding read lock still protects this binding. All
    /// registration/nonce lookups must have finished before entering this method.
    #[cfg(test)]
    pub(crate) fn admit(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: Frame,
        module_id: String,
        nonce_proven: bool,
        request: OperatorConfirmRequest,
        binding: Option<&RouteBinding>,
    ) -> Vec<Frame> {
        self.admit_with_shortcut(
            ctx,
            frame,
            &module_id,
            nonce_proven,
            request,
            binding,
            PromptNames::new(&module_id, None, None),
            None,
            None,
            None,
            false,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn admit_with_shortcut(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: Frame,
        module_id: &str,
        nonce_proven: bool,
        request: OperatorConfirmRequest,
        binding: Option<&RouteBinding>,
        names: PromptNames<'_>,
        shortcut: Option<ShortcutContext>,
        phone: Option<PhoneContext>,
        any_device: Option<AnyDeviceContext>,
        app_only_refusal: bool,
        show_details: bool,
        approver_confirmation: Option<Box<crate::control::approver_ops::Confirmation>>,
    ) -> Vec<Frame> {
        let principal = binding
            .map(|b| principal_label(&b.principal))
            .unwrap_or_default();
        // The refusal is about requests from a terminal. A paired device's own
        // route isn't one, wherever its question must be answered.
        let app_only_refusal = (app_only_refusal && phone.is_none())
            || names.asked_over.is_some_and(|named| named.terminal_refused);
        let answer_here = request.answer_at == Some(OperatorConfirmAnswerAt::ThisComputer);
        let note = approver_confirmation
            .as_ref()
            .and_then(|confirmation| confirmation.sentence());
        // The person's question, and what the audit keeps of it.
        let summary = match note {
            Some((sentence, _)) => crate::prompt_words::with_note(&request.summary, sentence),
            None => request.summary.clone(),
        };
        // Without these contexts, the question can only join the queue of this
        // computer's prompt: no shortcut can approve it and no device sees it.
        let (shortcut, phone, any_device) = if answer_here {
            (None, None, None)
        } else if approver_confirmation.is_some() {
            (None, phone, any_device)
        } else {
            (shortcut, phone, any_device)
        };
        let mut state = self.lock();
        let now = Instant::now();
        state.backoff.retain(|_, until| *until > now);
        let refusal = if !nonce_proven
            || binding.is_none_or(|b| matches!(b.principal, Principal::Unverified))
        {
            Some(Outcome::refusal(
                error_codes::OPERATOR_REQUEST_NOT_PERMITTED,
            ))
        } else if !valid_summary(&request.summary) || !valid_summary(&summary) {
            Some(Outcome::refusal(error_codes::OPERATOR_SUMMARY_INVALID))
        } else if app_only_refusal {
            Some(Outcome::unavailable(Reason::AppOnly))
        } else if let Some(until) = state
            .backoff
            .get(&(module_id.to_owned(), principal.clone()))
            .copied()
            .filter(|_| shortcut.is_none())
        {
            Some(backoff(until - now))
        } else if shortcut.is_none()
            && phone.is_none()
            && state.stuck.is_some()
            && !AnyDeviceContext::had_ready_relay(any_device.as_ref())
        {
            Some(Outcome::unavailable(Reason::ProviderStuck))
        } else if state.modules.contains_key(module_id) {
            Some(Outcome::unavailable(Reason::ModuleLimit))
        } else if shortcut.is_none() && phone.is_none() && review::pending_queue_count(&state) >= 4
        {
            Some(Outcome::unavailable(Reason::QueueFull))
        } else {
            None
        };
        if let Some(mut outcome) = refusal {
            outcome.confirmed_here = answer_here.then_some(false);
            audit_with_presence(
                module_id,
                &request.summary,
                &principal,
                &outcome,
                Duration::ZERO,
                Duration::ZERO,
                false,
                phone.as_ref().map(PhoneContext::device),
                PresenceAudit::default(),
                names.asked_over.map(|named| named.program),
            );
            return vec![outcome.frame(&frame)];
        }
        let binding = binding.expect("permission checked");
        if names.requester.is_none() {
            state.warn_unsuitable_display_id_once(module_id);
        }
        let requester = names.asked_by();
        let opener = match (names.asked_over, &binding.principal) {
            (Some(named), _) if named.opened_by_alfonso => ALFONSO_NAME,
            (None, Principal::Direct) if names.is_alfonso(binding) => ALFONSO_NAME,
            (Some(_), _) | (None, Principal::Direct) => "a local program",
            (None, Principal::Reserved { module_id }) => {
                module_prompt_name(module_id, names.opener_display_name).unwrap_or_else(|| {
                    state.warn_unsuitable_display_id_once(module_id);
                    GENERIC_MODULE_PROMPT_NAME
                })
            }
            (None, Principal::Unverified) => unreachable!(),
        };
        let phrase = state
            .words
            .as_ref()
            .zip(request.words.as_ref())
            .and_then(|(catalog, raw)| {
                if show_details {
                    return None;
                }
                crate::prompt_words::module_phrase(&**catalog, module_id, &request.summary, raw)
            });
        let note_words = note.and_then(|(_, code)| crate::prompt_words::service_phrase(code));
        // The module's words never stand in the window without the service's sentence.
        let phrase = phrase.filter(|_| note.is_none() || note_words.is_some());
        let presence_words = crate::prompt_words::presence_words(phrase.as_ref(), module_id);
        state.next_id += 1;
        let pending = Arc::new(Request {
            id: state.next_id,
            text: format!("approve a request from {requester}: {summary} (requested by {opener})"),
            module_id: module_id.to_owned(),
            summary,
            native: crate::prompt_words::NativeWords {
                phrase,
                note: note_words,
                fallback: None,
            },
            presence_words,
            principal,
            gate_presence: false,
            // A module that opened the route is no program with a terminal.
            program_of: names.asked_over.map(|named| named.program).or_else(|| {
                matches!(binding.principal, Principal::Direct)
                    .then_some(binding.client_connection_id)
            }),
            asked_over: names.asked_over,
            kind: RequestKind::Module(ModuleRouteKey {
                endpoint: binding.module_endpoint,
                channel: binding.module_channel,
            }),
            ctx: ctx.clone(),
            frame,
            arrived: now,
            question_deadline: now + state.limits.question_budget(),
            prompt_ready: true.into(),
            shortcut_audit: shortcut.is_some(),
            phone,
            any_device,
            answer_here,
            approver_confirmation,
            review: None,
        });
        state.modules.insert(pending.module_id.clone(), pending.id);
        if let Some(shortcut) = shortcut {
            self.start_shortcut(&mut state, pending, shortcut);
        } else if pending.phone.is_some() {
            self.start_phone(&mut state, pending, None);
        } else {
            self.enqueue(&mut state, pending);
        }
        Vec::new()
    }

    /// Client-control approval shares the module confirmation queue and timers,
    /// but returns a decision to dispatch instead of sending an operator reply.
    /// A caller in its repeated-decline cooldown is refused before anything else
    /// is checked, without a prompt.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn approve_privileged_with_shortcut(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        operation: &str,
        question: Question,
        caller: String,
        key: DeclineKey,
        shortcut: Option<ShortcutContext>,
        review: Option<review::ServiceReview>,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            operation,
            question,
            caller,
            key,
            shortcut,
            ClientPrompt::Privileged,
            review,
            None,
        )
        .await
    }

    pub(crate) async fn approve_module_control_grant(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        question: Question,
        caller: String,
        key: DeclineKey,
        review: review::ServiceReview,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            subc_control::ops::SUPERVISOR_AUTHORIZE_MODULE_CONTROL,
            question,
            caller,
            key,
            None,
            ClientPrompt::ModuleControlGrant,
            Some(review),
            None,
        )
        .await
    }

    pub(crate) fn module_control_grant(
        &self,
        connection: ConnectionId,
    ) -> Option<ModuleControlGrant> {
        let mut state = self.lock();
        let grant = state.module_control_grants.get(&connection).copied()?;
        if grant.expires <= Instant::now() {
            state.module_control_grants.remove(&connection);
            return None;
        }
        Some(grant)
    }

    pub(crate) async fn approve_config_gate(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        (operation, question): (&'static str, Question),
        caller: String,
        key: DeclineKey,
        any_device: Option<AnyDeviceContext>,
    ) -> Outcome {
        // Never accept an operator-app shortcut as config review.
        self.approve_client(
            ctx,
            frame,
            operation,
            question,
            caller,
            key,
            None,
            ClientPrompt::Presence,
            None,
            any_device,
        )
        .await
    }

    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    pub(crate) async fn approve_app_trust(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        question: Question,
        caller: String,
        key: DeclineKey,
    ) -> Outcome {
        // A previously trusted app cannot approve a different build, nor can
        // an OS authorization that did not prompt the person.
        self.approve_client(
            ctx,
            frame,
            subc_control::ops::APP_TRUST,
            question,
            caller,
            key,
            None,
            ClientPrompt::Presence,
            None,
            None,
        )
        .await
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) async fn approve_app_launch(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        question: Question,
        caller: &CallerIdentity,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            subc_control::ops::APP_OPEN,
            question,
            caller.description(),
            DeclineKey::for_caller(caller, ctx.connection_id),
            None,
            ClientPrompt::Presence,
            None,
            None,
        )
        .await
    }

    pub(crate) async fn approve_app_confirm(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        question: Question,
        caller: String,
        key: DeclineKey,
    ) -> Outcome {
        // Recognizing the app identifies the asker, not the person's answer.
        self.approve_client(
            ctx,
            frame,
            subc_control::ops::APP_CONFIRM,
            question,
            caller,
            key,
            None,
            ClientPrompt::Presence,
            None,
            None,
        )
        .await
    }

    pub(crate) async fn approve_restore(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        operation: &str,
        question: Question,
        caller: &CallerIdentity,
        review: review::ServiceReview,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            operation,
            question,
            caller.description(),
            DeclineKey::for_caller(caller, ctx.connection_id),
            None,
            ClientPrompt::Presence,
            Some(review),
            None,
        )
        .await
    }

    pub(crate) async fn approve_machine_copy(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        text: &str,
        caller: &CallerIdentity,
    ) -> Outcome {
        self.approve_client(
            ctx,
            frame,
            subc_control::machine::BEGIN,
            text.into(),
            caller.description(),
            DeclineKey::for_caller(caller, ctx.connection_id),
            None,
            ClientPrompt::Presence,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn approve_client(
        self: &Arc<Self>,
        ctx: &RouteCtx,
        frame: &Frame,
        operation: &str,
        question: Question,
        caller: String,
        key: DeclineKey,
        shortcut: Option<ShortcutContext>,
        prompt: ClientPrompt,
        review: Option<review::ServiceReview>,
        any_device: Option<AnyDeviceContext>,
    ) -> Outcome {
        let (answer, receive) = oneshot::channel();
        let id = {
            let mut state = self.lock();
            if matches!(prompt, ClientPrompt::ModuleControlGrant) {
                // A new check revokes the existing grant even if the prompt cannot be shown.
                state.module_control_grants.remove(&ctx.connection_id);
            }
            let now = (state.cooldown_clock)();
            state.cooldowns.retain(|_, until| *until > now);
            state.declines.retain(|_, declines| {
                declines.retain(|at| now.saturating_duration_since(*at) < DECLINE_WINDOW);
                !declines.is_empty()
            });
            let refusal = if let Some(until) = state.cooldowns.get(&key) {
                Some(backoff(*until - now))
            } else if shortcut.is_none()
                && state.stuck.is_some()
                && !AnyDeviceContext::had_ready_relay(any_device.as_ref())
            {
                Some(Outcome::unavailable(Reason::ProviderStuck))
            } else if shortcut.is_none() && review::pending_queue_count(&state) >= 4 {
                Some(Outcome::unavailable(Reason::QueueFull))
            } else {
                None
            };
            if let Some(outcome) = refusal {
                audit(
                    operation,
                    &question.record,
                    &caller,
                    &outcome,
                    Duration::ZERO,
                    Duration::ZERO,
                    false,
                    None,
                );
                return outcome;
            }
            state.next_id += 1;
            let id = state.next_id;
            let now = Instant::now();
            let native = if state.words.is_some() {
                question.native
            } else {
                Default::default()
            };
            let presence_words = native
                .phrase
                .as_ref()
                .and_then(|phrase| crate::prompt_words::presence_words(Some(phrase), "subc"));
            let pending = Arc::new(Request {
                id,
                module_id: operation.into(),
                summary: question.record,
                principal: caller,
                text: question.shown,
                native,
                presence_words,
                gate_presence: matches!(prompt, ClientPrompt::Presence | ClientPrompt::Approver),
                // A question that the service asks by itself comes from connection 0, which
                // no program has.
                program_of: Some(ctx.connection_id),
                asked_over: None,
                kind: RequestKind::Privileged {
                    answer: Mutex::new(Some(answer)),
                    key,
                    prompt,
                },
                ctx: ctx.clone(),
                frame: frame.clone(),
                arrived: now,
                question_deadline: now + state.limits.question_budget(),
                prompt_ready: true.into(),
                shortcut_audit: shortcut.is_some(),
                phone: None,
                any_device,
                answer_here: false,
                approver_confirmation: None,
                review: review.map(|review| Mutex::new(Some(review))),
            });
            if let Some(shortcut) = shortcut {
                self.start_shortcut(&mut state, pending, shortcut);
            } else {
                self.enqueue(&mut state, pending);
            }
            id
        };
        let _withdraw = WithdrawOnDrop {
            confirms: Arc::clone(self),
            id,
        };
        receive
            .await
            .unwrap_or_else(|_| Outcome::unavailable(Reason::ProviderError))
    }

    fn enqueue(self: &Arc<Self>, state: &mut State, pending: Arc<Request>) {
        if state.review_prompt.is_none() && state.prompt.is_none() && state.queue.is_empty() {
            state.prompt = Some(Active::new(pending));
        } else {
            state.queue.push_back(pending);
        }
        if !state.running {
            state.running = true;
            tokio::spawn(Arc::clone(self).run());
        }
        self.wake.notify_one();
    }

    fn commit(
        self: &Arc<Self>,
        state: &mut State,
        request: Arc<Request>,
        outcome: Outcome,
        started: Option<Instant>,
        shown: bool,
    ) {
        self.commit_with_presence(
            state,
            request,
            outcome,
            started,
            shown,
            PresenceAudit::default(),
        );
    }

    fn commit_with_presence(
        self: &Arc<Self>,
        state: &mut State,
        request: Arc<Request>,
        mut outcome: Outcome,
        started: Option<Instant>,
        shown: bool,
        presence: PresenceAudit<'_>,
    ) {
        if let Some(unanswered) = presence.any_device.unanswered(&outcome) {
            outcome = unanswered;
        }
        if presence.winning_device.is_some() {
            outcome.service_answered_on = Some("paired_device");
        }
        let now = Instant::now();
        let wait = started.unwrap_or(now).duration_since(request.arrived);
        let prompt = started.map(|at| now.duration_since(at)).unwrap_or_default();
        if request.answer_here {
            // Only `returned` knows of a person at the prompt. Whatever else
            // ends the question says so with `false`.
            outcome.confirmed_here.get_or_insert(false);
        }
        let person_declined =
            outcome.code == error_codes::OPERATOR_DECLINED && outcome.reason() == Some("person");
        if request.review.is_some() && outcome.service_answered_on.is_none() {
            self.settle_local_service_review(state, request.id, &outcome);
            if started.is_some() && outcome.presence_answer().is_some() {
                outcome.service_answered_on = Some("local_prompt");
            }
        }
        if person_declined && matches!(request.kind, RequestKind::Module(_)) {
            state.backoff.insert(
                (request.module_id.clone(), request.principal.clone()),
                now + Duration::from_secs(30),
            );
        }
        if matches!(
            request.kind,
            RequestKind::Privileged {
                prompt: ClientPrompt::ModuleControlGrant,
                ..
            }
        ) {
            let connection = request.ctx.connection_id;
            if outcome.code == "confirmed" {
                let grant = ModuleControlGrant {
                    id: request.id,
                    expires: now + MODULE_CONTROL_GRANT_LIFETIME,
                };
                state.module_control_grants.insert(connection, grant);
                outcome.module_control_grant = Some(grant);
            } else {
                state.module_control_grants.remove(&connection);
            }
        }
        audit_with_presence(
            &request.module_id,
            if request.shortcut_audit {
                "Operator shortcut request"
            } else if request.review.is_some() {
                "Privileged confirmation"
            } else {
                &request.summary
            },
            &request.principal,
            &outcome,
            wait,
            prompt,
            shown,
            presence
                .winning_device
                .or_else(|| request.phone.as_ref().map(PhoneContext::device)),
            presence,
            request.asked_over.map(|named| named.program),
        );
        if let RequestKind::Privileged { answer, key, .. } = &request.kind {
            if let Some(answer) = answer.lock().unwrap_or_else(|p| p.into_inner()).take() {
                let _ = answer.send(outcome);
            }
            if person_declined {
                self.count_person_decline(state, key);
            }
            return;
        }
        let this = Arc::clone(self);
        #[cfg(test)]
        {
            state.deliveries += 1;
        }
        tokio::spawn(async move {
            if outcome.code == "confirmed" {
                if let Some(confirmation) = &request.approver_confirmation {
                    // Finish the key-list record before Connected Devices can
                    // act on the confirmation and offer the key.
                    if let Err(code) = confirmation.record(request.ctx.connection_id).await {
                        outcome = Outcome::refusal(code);
                    }
                }
            }
            let answer = outcome.frame(&request.frame);
            let deadline = request.question_deadline + ANSWER_MARGIN;
            match timeout_at(deadline, request.ctx.egress.send(answer)).await {
                Ok(Ok(())) => {}
                result => {
                    tracing::warn!(target: "subc_daemon::operator_confirm", module_id = request.module_id, ?result, "operator confirm answer dropped")
                }
            }
            let mut state = this.lock();
            #[cfg(test)]
            {
                state.deliveries -= 1;
            }
            if state.modules.get(&request.module_id) == Some(&request.id) {
                state.modules.remove(&request.module_id);
            }
        });
    }

    /// Only a person's decline at the prompt reaches here: withdrawals, timeouts
    /// and unavailability commit other reasons. The prompt that recorded the
    /// limit-reaching decline has already ended, so starting the cooldown only
    /// refuses this caller's requests still waiting in the queue.
    fn count_person_decline(self: &Arc<Self>, state: &mut State, key: &DeclineKey) {
        let now = (state.cooldown_clock)();
        let declines = state.declines.entry(key.clone()).or_default();
        declines.retain(|at| now.saturating_duration_since(*at) < DECLINE_WINDOW);
        declines.push_back(now);
        if declines.len() < DECLINE_LIMIT {
            return;
        }
        // Counting restarts after the cooldown instead of carrying old declines.
        state.declines.remove(key);
        state.cooldowns.insert(key.clone(), now + DECLINE_COOLDOWN);
        tracing::warn!(target: "subc_daemon::operator_confirm", caller = %key,
            cooldown_secs = DECLINE_COOLDOWN.as_secs(),
            "privileged requests refused without a prompt after repeated operator declines");
        let mut index = 0;
        while index < state.queue.len() {
            if matches!(&state.queue[index].kind,
                RequestKind::Privileged { key: queued, .. } if queued == key)
            {
                let request = state.queue.remove(index).expect("queue index");
                self.commit(state, request, backoff(DECLINE_COOLDOWN), None, false);
            } else {
                index += 1;
            }
        }
    }

    fn withdraw_matching(
        self: &Arc<Self>,
        predicate: impl Fn(&Request) -> bool,
        reason: &'static str,
    ) -> bool {
        let mut state = self.lock();
        let mut matched = false;
        let ids: Vec<_> = state
            .shortcuts
            .iter()
            .filter(|(_, pending)| predicate(&pending.request))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.end_shortcut(
                &mut state,
                id,
                Outcome::declined(Reason::Withdrawn(reason)),
                "withdrawn",
            );
            matched = true;
        }
        let ids: Vec<_> = state
            .phones
            .iter()
            .filter(|(_, pending)| predicate(&pending.request))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.end_phone(&mut state, id, Outcome::declined(Reason::Withdrawn(reason)));
            matched = true;
        }
        let mut index = 0;
        while index < state.queue.len() {
            if predicate(&state.queue[index]) {
                let request = state.queue.remove(index).expect("queue index");
                self.commit(
                    &mut state,
                    request,
                    Outcome::declined(Reason::Withdrawn(reason)),
                    None,
                    false,
                );
                matched = true;
            } else {
                index += 1;
            }
        }
        if let Some(active) = state
            .prompt
            .as_mut()
            .filter(|a| !a.committed && predicate(&a.request))
        {
            active.committed = true;
            let presence = active.finish_remote(false);
            if !active.local_finished() {
                active.withdrawn.get_or_insert((Instant::now(), reason));
            }
            let (request, started, shown) = (
                Arc::clone(&active.request),
                active.started,
                active.handle.is_some(),
            );
            self.commit_with_presence(
                &mut state,
                request,
                Outcome::declined(Reason::Withdrawn(reason)),
                started,
                shown,
                presence,
            );
            matched = true;
        }
        matched |= self.withdraw_service_reviews(&mut state, predicate, reason);
        self.wake.notify_one();
        matched
    }
    pub(crate) fn route_closed(self: &Arc<Self>, key: ModuleRouteKey) {
        self.withdraw_review_routes(|route| route == key, "route_closed");
        self.withdraw_matching(
            |r| {
                matches!(r.kind, RequestKind::Module(k) if k == key)
                    || r.asked_over.is_some_and(|named| named.route == key)
            },
            "route_closed",
        );
    }
    pub(crate) fn module_closed(self: &Arc<Self>, endpoint: ModuleEndpointId) {
        self.withdraw_review_routes(|route| route.endpoint == endpoint, "module_closed");
        self.withdraw_matching(
            |r| {
                matches!(r.kind, RequestKind::Module(k) if k.endpoint == endpoint)
                    || r.asked_over
                        .is_some_and(|named| named.route.endpoint == endpoint)
            },
            "module_closed",
        );
    }
    /// Remember which program a client connection belongs to.
    pub(crate) fn record_program(
        &self,
        connection: ConnectionId,
        evidence: program::ProgramEvidence,
    ) {
        self.lock().programs.insert(connection, evidence);
    }

    /// The connection turned out to be a module's own, not a person's program.
    pub(crate) fn forget_program(&self, connection: ConnectionId) {
        self.lock().programs.remove(&connection);
    }

    /// Prove the program behind a connection. Call it on a blocking thread.
    fn program(&self, connection: Option<ConnectionId>) -> Option<LocalProgram> {
        let evidence = self.lock().programs.get(&connection?).cloned()?;
        evidence.program()
    }

    pub(crate) fn connection_closed(self: &Arc<Self>, connection: crate::ConnectionId) {
        self.forget_program(connection);
        self.review_surfaces_closed(connection);
        self.withdraw_matching(
            |r| {
                matches!(r.kind, RequestKind::Privileged { .. })
                    && r.ctx.connection_id == connection
            },
            "caller_cancelled",
        );
        self.lock().module_control_grants.remove(&connection);
    }
    pub(crate) fn cancel(self: &Arc<Self>, connection: crate::ConnectionId, corr: u64) -> bool {
        if self.cancel_review(connection, corr) {
            return true;
        }
        self.withdraw_matching(
            |r| r.ctx.connection_id == connection && r.frame.header.corr == corr,
            "caller_cancelled",
        )
    }

    /// The system's window was withdrawn and hangs. Until its call returns, only
    /// paired devices can answer, so a question that none of them gets ends now.
    fn became_stuck(self: &Arc<Self>, state: &mut State, stuck: StuckPrompt) {
        state.stuck = Some(stuck);
        tracing::error!(target: "subc_daemon::operator_confirm", "operator provider stuck after withdraw");
        let mut index = 0;
        while index < state.queue.len() {
            if AnyDeviceContext::had_ready_relay(state.queue[index].any_device.as_ref()) {
                index += 1;
                continue;
            }
            let request = state.queue.remove(index).expect("queue index");
            self.commit(
                state,
                request,
                Outcome::unavailable(Reason::ProviderStuck),
                None,
                false,
            );
        }
    }

    fn publish(self: &Arc<Self>, id: u64, handle: Arc<dyn OperatorWithdraw>) {
        let mut state = self.lock();
        if let Some(active) = state.prompt.as_mut().filter(|a| a.request.id == id) {
            active.handle = Some(Arc::clone(&handle));
            if let Some((_, reason)) = active.withdrawn {
                active.withdraw_started = true;
                tokio::task::spawn_blocking(move || handle.withdraw(reason));
            }
        } else if let Some(stuck) = state.stuck.as_mut().filter(|stuck| stuck.id == id) {
            stuck.shown = true;
            let reason = stuck.reason;
            tokio::task::spawn_blocking(move || handle.withdraw(reason));
        }
        self.wake.notify_one();
    }
    fn returned(self: &Arc<Self>, id: u64, answer: ProviderAnswer) {
        let ProviderAnswer {
            result,
            interactive,
        } = answer;
        let mut state = self.lock();
        #[cfg(test)]
        self.answer_processed.notify_one();
        if let Some(stuck) = state.stuck.take_if(|stuck| stuck.id == id) {
            if let Some(released) = stuck.release_for_desktop {
                let _ = released.send(());
            }
            tracing::debug!(target: "subc_daemon::operator_confirm", ?result, "late operator provider result discarded");
            self.wake.notify_one();
            return;
        }
        let Some(mut active) = state.prompt.take() else {
            return;
        };
        assert_eq!(active.request.id, id);
        // A fast late return can beat the prompt task's wake-up. The decision
        // still requires a withdraw, even though the result is discarded.
        if !active.withdraw_started {
            if let (Some(handle), Some((_, reason))) = (active.handle.as_ref(), active.withdrawn) {
                let handle = Arc::clone(handle);
                tokio::task::spawn_blocking(move || handle.withdraw(reason));
            }
        }
        if let Some(released) = active.release_for_desktop.take() {
            let _ = released.send(());
        }
        if !active.committed {
            let expired = Instant::now() >= active.request.question_deadline
                || self.service_review_expired(&state, active.request.id);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let local_expired = active.request.is_staged_upgrade()
                && active
                    .local_deadline(state.limits.prompt_timeout)
                    .is_some_and(|at| at <= Instant::now());
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let local_expired = false;
            let mut outcome = if expired || local_expired {
                Outcome::unavailable(Reason::Timeout)
            } else {
                Outcome::from_provider(result)
            };
            if (active.request.approver_confirmation.is_some()
                || matches!(
                    active.request.kind,
                    RequestKind::Privileged {
                        prompt: ClientPrompt::Approver,
                        ..
                    }
                ))
                && !interactive
                && outcome.code == "confirmed"
            {
                outcome = Outcome::unavailable(Reason::NoPresence);
            }
            if active.request.answer_here {
                outcome.confirmed_here = Some(interactive && outcome.code == "confirmed");
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if outcome.code == "confirmed" {
                outcome.staged_expires_at = active.request.staged_expiry();
            }
            if !expired
                && outcome.presence_answer().is_none()
                && self.hold_for_service_review(
                    &mut state,
                    active.request.id,
                    active.handle.is_some(),
                    &outcome,
                )
            {
                self.wake.notify_one();
                return;
            }
            if let Some(race) = &mut active.any_device {
                // Once the local leg times out, a late provider answer cannot win.
                if let Some(local) = race.local_failure.as_ref().filter(|_| !expired) {
                    outcome = local.clone();
                }
                if !expired && outcome.presence_answer().is_none() && race.cancel_remote.is_some() {
                    race.local_failure = Some(outcome);
                    race.local_finished = true;
                    active.withdrawn = None;
                    state.prompt = Some(active);
                    self.wake.notify_one();
                    return;
                }
                race.record(&active.request, &outcome, None);
            }
            let presence = active.finish_remote(expired);
            self.commit_with_presence(
                &mut state,
                active.request,
                outcome,
                active.started,
                active.handle.is_some(),
                presence,
            );
        } else {
            tracing::debug!(target: "subc_daemon::operator_confirm", ?result, "late operator provider result discarded");
        }
        self.wake.notify_one();
    }

    async fn run(self: Arc<Self>) {
        loop {
            let deadline = {
                let mut state = self.lock();
                let now = Instant::now();
                let mut index = 0;
                while index < state.queue.len() {
                    if state.queue[index].arrived + state.limits.queue_wait <= now {
                        let request = state.queue.remove(index).expect("queue index");
                        self.commit(
                            &mut state,
                            request,
                            Outcome::unavailable(Reason::QueueWait),
                            None,
                            false,
                        );
                    } else {
                        index += 1;
                    }
                }
                let timeout = state.limits.prompt_timeout;
                if let Some(active) = state.prompt.as_mut().filter(|a| {
                    !a.committed
                        && (a.request.question_deadline <= now
                            || a.local_deadline(timeout).is_some_and(|at| at <= now))
                }) {
                    let timeout = Outcome::unavailable(Reason::Timeout);
                    if !active.local_finished() {
                        active.withdrawn.get_or_insert((now, "timeout"));
                    }
                    if let Some(race) = active.any_device.as_mut().filter(|race| {
                        now < active.request.question_deadline && race.cancel_remote.is_some()
                    }) {
                        race.local_failure = Some(timeout);
                    } else {
                        let outcome = active
                            .any_device
                            .as_mut()
                            .and_then(|race| race.local_failure.take())
                            .unwrap_or(timeout);
                        let (request, started, shown) = (
                            Arc::clone(&active.request),
                            active.started,
                            active.handle.is_some(),
                        );
                        active.committed = true;
                        let presence = active.finish_remote(now >= request.question_deadline);
                        // The local check has its own timeout. A delivered
                        // staged service review can still decide until the
                        // request's delivery deadline.
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        let keep_review = request.is_staged_upgrade()
                            && now < request.question_deadline
                            && self
                                .hold_for_service_review(&mut state, request.id, shown, &outcome);
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        let keep_review = false;
                        if !keep_review {
                            self.commit_with_presence(
                                &mut state, request, outcome, started, shown, presence,
                            );
                        }
                    }
                }
                let grace = state.limits.stuck_grace;
                if let Some(active) = state
                    .prompt
                    .as_mut()
                    .filter(|a| !a.withdraw_started && a.withdrawn.is_some() && a.handle.is_some())
                {
                    active.withdraw_started = true;
                    let handle = Arc::clone(active.handle.as_ref().expect("handle checked"));
                    let reason = active.withdrawn.expect("withdraw checked").1;
                    tokio::task::spawn_blocking(move || handle.withdraw(reason));
                }
                if let Some(active) = state.prompt.as_mut().filter(|a| {
                    a.local_scheduled
                        && !a.local_finished()
                        && a.withdrawn.is_some_and(|(at, _)| at + grace <= now)
                }) {
                    let stuck = StuckPrompt {
                        id: active.request.id,
                        reason: active.withdrawn.expect("withdraw checked").1,
                        shown: active.handle.is_some(),
                        release_for_desktop: active.release_for_desktop.take(),
                    };
                    if active.committed {
                        state.prompt = None;
                    } else if let Some(race) = &mut active.any_device {
                        // The current question stays open for devices, but only they can decide.
                        race.local_finished = true;
                    }
                    self.became_stuck(&mut state, stuck);
                }
                // A reserved prompt cancelled before setup needs no provider call.
                if state
                    .prompt
                    .as_ref()
                    .is_some_and(|a| (a.started.is_none() || a.local_finished()) && a.committed)
                {
                    state.prompt = None;
                }
                if state.review_prompt.is_none() && state.prompt.is_none() {
                    if let Some(request) = state.queue.pop_front() {
                        state.prompt = Some(Active::new(request));
                    }
                }
                let local_stuck = state.stuck.is_some();
                if let Some(active) = state.prompt.as_mut().filter(|a| {
                    a.started.is_none()
                        && !a.committed
                        && a.request
                            .prompt_ready
                            .load(std::sync::atomic::Ordering::Acquire)
                }) {
                    active.started = Some(now);
                    let request = Arc::clone(&active.request);
                    // This question never starts a local check if the provider
                    // becomes available again while its device leg is open.
                    let local_available = !local_stuck
                        && request
                            .any_device
                            .as_ref()
                            .is_none_or(AnyDeviceContext::local_available);
                    active.local_scheduled = local_available;
                    self.open_service_review(&mut state, &request, now);
                    let provider = Arc::clone(&state.provider);
                    let this = Arc::clone(&self);
                    tokio::spawn(async move {
                        this.start_any_device(&request);
                        let id = request.id;
                        if !local_available {
                            this.returned(id, ProviderResult::NoPresence.into());
                            return;
                        }
                        // Paired devices are asked already, and this result is
                        // final only if none of them can answer.
                        if let Some(refused) = this.refused_before_asking(&*provider).await {
                            this.returned(id, refused.into());
                            return;
                        }
                        let publish_to = Arc::clone(&this);
                        let answer = tokio::task::spawn_blocking(move || {
                            if publish_to.lock().prompt.as_ref().is_none_or(|active| {
                                active.request.id != id
                                    || active.committed
                                        && (active.any_device.is_some() || request.review.is_some())
                            }) {
                                return ProviderResult::Unavailable.into();
                            }
                            let program = publish_to.program(request.program_of);
                            let fallback =
                                request.native.fallback.as_deref().unwrap_or(&request.text);
                            let reason = if request.gate_presence {
                                // macOS adds its own period to the presence reason.
                                // Keep the full review text for audit and other surfaces.
                                fallback.strip_suffix('.').unwrap_or(fallback)
                            } else {
                                fallback
                            };
                            let owner = if matches!(request.kind, RequestKind::Module(_)) {
                                &request.module_id
                            } else {
                                "subc"
                            };
                            let window = publish_to.window_text(owner, &request.native, reason);
                            let publish = Box::new(move |handle| publish_to.publish(id, handle));
                            match window {
                                crate::prompt_words::WindowText::Legacy(text) => provider.ask(
                                    text,
                                    program.as_ref(),
                                    request.gate_presence,
                                    publish,
                                ),
                                crate::prompt_words::WindowText::Catalog(text) => provider
                                    .ask_catalog(
                                        &text,
                                        program.as_ref(),
                                        request.gate_presence,
                                        publish,
                                    ),
                            }
                        })
                        .await
                        .unwrap_or(ProviderResult::Unavailable.into());
                        this.returned(id, answer);
                    });
                }
                if state.prompt.is_none() && state.queue.is_empty() {
                    state.running = false;
                    return;
                }
                let mut deadline = state
                    .queue
                    .iter()
                    .map(|r| r.arrived + state.limits.queue_wait)
                    .min();
                if let Some(active) = &state.prompt {
                    let end = (!active.committed).then_some(active.request.question_deadline);
                    let local = (!active.committed)
                        .then(|| active.local_deadline(timeout))
                        .flatten();
                    let stuck = (active.local_scheduled && !active.local_finished())
                        .then(|| active.withdrawn.map(|(at, _)| at + grace))
                        .flatten();
                    for next in [end, local, stuck].into_iter().flatten() {
                        deadline = Some(deadline.map_or(next, |d| d.min(next)));
                    }
                }
                deadline
            };
            if let Some(at) = deadline {
                tokio::select! { _ = self.wake.notified() => {}, _ = tokio::time::sleep_until(at) => {} }
            } else {
                self.wake.notified().await;
            }
        }
    }
}

#[cfg(test)]
mod operator_review_desktop;
#[cfg(feature = "test-support")]
pub(crate) mod test_provider;
#[cfg(test)]
pub(crate) mod tests;
