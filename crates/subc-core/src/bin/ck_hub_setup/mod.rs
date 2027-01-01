use std::{
    io::{self, BufRead, Write},
    path::Path,
    time::Duration,
};

use ck_ui::computer::Rendezvous;
use serde::Serialize;
use serde_json::{json, Value};
use subc_control::ClientControlRequest;
use subc_core::setup::{
    self,
    callosum::{self, Hub},
    presentation, Component, SetupComputer,
};
use subc_core::stack::STATUS_TIMEOUT;
use subc_protocol::ErrorBody;
use tokio::time::{self, Instant};

use super::{
    ck_terminal_confirm::why_not_asked, discover_connection_file, machine_cli, open_management,
    CkClient, CkError, CONTROL_RESPONSE_TIMEOUT,
};

mod add_computer;
mod join;
pub(super) use add_computer::{AddCode, Adding};
pub(super) use join::{continue_join, join_other_computers, JOIN_REMINDER};

const HUB_SKIPPED: &str = "Message-bus hub: not set — run `ck setup --first-computer` on your first computer, or `ck setup join` to join your other computers.";
const HUB_COMPLETED: &str =
    "Message-bus hub: this computer is the hub; the shared registry is enabled.";
const BUS_NOT_INSTALLED: &str = "Message-bus hub: skipped — the message bus is not installed.";
const BUS_UNAVAILABLE: &str = "Message-bus hub: skipped — the message bus did not answer.";
const DEVICES_UNAVAILABLE: &str = "Message-bus hub: skipped — Connected Devices did not answer.";

const HUB_SET: &str = "callosum.hub_set";
const REGISTRY_ENABLE: &str = "identity_log.enable";
const REGISTRY_STATUS: &str = "identity_log.status";
const REGISTRY_MODULE: &str = "entorhinal";
const HUB_REMEDY: (&str, &str) = (
    "Run `ck callosum hub set self` later.",
    "Try setting up the message hub again later.",
);
// Another computer is paired with this one and probably has the hub already. A hub of
// its own would part this computer from it.
const PAIRED_REMEDY: (&str, &str) = ("Run `ck setup join`.", "Run `ck setup join` in a terminal.");
// A Windows computer upgraded from a build that kept the bus store in Roaming
// needs the folder moved by hand; the app points at the same steps in the docs.
const ROAMING_REMEDY: (&str, &str) = (
    "Run `ck hub help windows-roaming`.",
    "Move it to the Local folder with the steps under \"Windows: message hub still in the Roaming folder\" in the CortexKit docs.",
);
const REGISTRY_REMEDY: (&str, &str) = (
    "Run `ck projects log enable` later.",
    "Try turning on the shared registry again later.",
);

/// Said instead of asking: the person starts the command when they are at the computer, and
/// expects its question then.
const REGISTRY_NEEDS_PERSON: &str = "The shared list of Fonsos and projects isn't on yet. Run `ck projects log enable`; it asks you once to verify it's you.";

const HUB_SET_WINDOW: Duration = Duration::from_secs(45);
const HUB_READY_WINDOW: Duration = Duration::from_secs(120);
// Long enough for the vault's own next try to reach a hub that has just started.
// On a clean computer that came 35 seconds after the hub was ready.
const REGISTRY_WINDOW: Duration = Duration::from_secs(150);
const HEALTH_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_millis(250);
const VAULT_RETRY_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug)]
enum CallFailure {
    Unavailable,
    Refused(ErrorBody),
}

impl From<CkError> for CallFailure {
    fn from(_: CkError) -> Self {
        Self::Unavailable
    }
}

impl CallFailure {
    fn from_frame(body: &[u8]) -> Self {
        serde_json::from_slice(body).map_or(Self::Unavailable, Self::Refused)
    }
}

trait ModuleCalls {
    async fn hub_health(&mut self) -> Result<Value, CallFailure>;

    /// Whether the person hasn't said yet which of two computers counts.
    async fn nothing_runs_here(&mut self) -> bool {
        false
    }

    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure>;
}

impl ModuleCalls for CkClient {
    async fn nothing_runs_here(&mut self) -> bool {
        machine_cli::held(self).await.is_some()
    }

    async fn hub_health(&mut self) -> Result<Value, CallFailure> {
        // A live probe avoids relying on the supervisor's cached, size-capped metrics.
        Ok(self
            .rpc_value(ClientControlRequest::SupervisorHealthProbe {
                module_id: "ckbus".into(),
            })
            .await?)
    }

    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        let route = open_management(self, module, "setup-hub").await?;
        let timeout = if method == REGISTRY_ENABLE {
            REGISTRY_WINDOW
        } else {
            CONTROL_RESPONSE_TIMEOUT
        };
        let reply = self
            .route_request_value_with_error(
                route,
                json!({"method": method, "params": params}),
                timeout,
                CallFailure::from_frame,
            )
            .await;
        self.route_goodbye(route).await;
        reply
    }
}

#[derive(Debug)]
struct NotDone {
    step: Step,
    reason: String,
    remedy: (&'static str, &'static str),
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Hub,
    Registry,
}

impl NotDone {
    fn summary(&self, app: bool) -> String {
        let unfinished = match self.step {
            Step::Hub => "the message hub isn't ready yet",
            Step::Registry => "the shared Fonsos and projects registry isn't on yet",
        };
        let remedy = if app { self.remedy.1 } else { self.remedy.0 };
        format!("installed; {unfinished}: {}. {remedy}", self.reason)
    }
}

impl std::fmt::Display for NotDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Message-bus hub: not done — {}. {}",
            self.reason, self.remedy.0
        )
    }
}

fn unavailable(step: Step) -> NotDone {
    let (module, remedy) = match step {
        Step::Hub => ("Connected Devices", HUB_REMEDY),
        Step::Registry => ("Fonsos and Projects", REGISTRY_REMEDY),
    };
    NotDone {
        step,
        reason: format!("{module} did not answer"),
        remedy,
    }
}

async fn read_devices(calls: &mut impl ModuleCalls) -> Result<Value, NotDone> {
    calls
        .call(callosum::MODULE, callosum::DEVICES_READ, json!({}))
        .await
        .map_err(|_| unavailable(Step::Hub))
}

fn read_hub(body: &Value) -> Result<Hub, NotDone> {
    callosum::hub(body).map_err(|reason| NotDone {
        step: Step::Hub,
        reason: reason.into(),
        remedy: HUB_REMEDY,
    })
}

fn retry_delay(method: &str, refusal: &ErrorBody) -> Option<Duration> {
    match (method, refusal.code.as_str()) {
        (HUB_SET, "fed_not_ready")
        | (
            REGISTRY_ENABLE,
            "hub_not_ready" | "hub_unavailable" | "identity_log_contended" | "agents_not_imported",
        ) => Some(RETRY_INTERVAL),
        // The vault makes this computer's registry key, and it can only do so once it
        // has reached the hub, which it tries in intervals of its own.
        (REGISTRY_ENABLE, "epoch_key_unavailable") => Some(VAULT_RETRY_INTERVAL),
        (HUB_SET, "fed_operator_confirmation_backoff") => Some(
            refusal
                .detail
                .as_ref()
                .and_then(|detail| detail["retry_after_ms"].as_u64())
                .map(Duration::from_millis)
                .unwrap_or_default()
                .max(RETRY_INTERVAL),
        ),
        _ => None,
    }
}

async fn retry(
    calls: &mut impl ModuleCalls,
    module: &str,
    method: &str,
    params: Value,
) -> Result<Value, CallFailure> {
    let registry = method == REGISTRY_ENABLE;
    let deadline = Instant::now()
        + if registry {
            REGISTRY_WINDOW
        } else {
            HUB_SET_WINDOW
        };
    let mut last_refusal = None;
    loop {
        let call = calls.call(module, method, params.clone());
        let result = if registry {
            match time::timeout_at(deadline, call).await {
                Ok(result) => result,
                Err(_) => return Err(last_refusal.unwrap_or(CallFailure::Unavailable)),
            }
        } else {
            call.await
        };
        if let Err(CallFailure::Refused(refusal)) = result {
            presentation::log(format!(
                "{method} refused ({}): {}",
                refusal.code, refusal.message
            ));
            if let Some(delay) = retry_delay(method, &refusal) {
                if delay < deadline.saturating_duration_since(Instant::now()) {
                    time::sleep(delay).await;
                    if Instant::now() < deadline {
                        last_refusal = Some(CallFailure::Refused(refusal));
                        continue;
                    }
                }
            }
            return Err(CallFailure::Refused(refusal));
        }
        return result.map_err(|error| last_refusal.unwrap_or(error));
    }
}

fn hub_failure(error: CallFailure) -> NotDone {
    let CallFailure::Refused(refusal) = error else {
        return unavailable(Step::Hub);
    };
    let reason = match refusal.code.as_str() {
        "fed_operator_confirmation_refused" => {
            let why = why_not_asked(refusal.detail.as_ref())
                .map(|why| format!(" ({why})"))
                .unwrap_or_default();
            format!("hub approval was declined or unavailable{why}")
        }
        "fed_hub_confirmation_required" => {
            return NotDone {
                step: Step::Hub,
                reason: "this computer and the one that it's paired with don't use one hub yet"
                    .into(),
                remedy: PAIRED_REMEDY,
            };
        }
        // Older Callosum versions reject `only_if_lone`, the flag that makes
        // Callosum refuse unless no other computer is in its roster. Do not retry
        // without it: an unattended install must never prompt, and must never
        // make a member of an existing fleet its own hub.
        "fed_bad_request" => {
            "Connected Devices could not set the hub without checking for other computers".into()
        }
        "fed_not_ready" | "fed_operator_confirmation_backoff" => {
            "Connected Devices was not ready to set the hub".into()
        }
        _ => "Connected Devices could not set the hub; see the setup log".into(),
    };
    NotDone {
        step: Step::Hub,
        reason,
        remedy: HUB_REMEDY,
    }
}

fn registry_failure(error: CallFailure) -> NotDone {
    let CallFailure::Refused(refusal) = error else {
        return unavailable(Step::Registry);
    };
    let reason = match refusal.code.as_str() {
        "agents_not_imported" => {
            return NotDone {
                step: Step::Registry,
                reason: "Agent Coordination has not started yet".into(),
                remedy: (
                    "Start Agent Coordination once, then run `ck projects log enable`.",
                    "Start Agent Coordination, then turn on the shared registry.",
                ),
            };
        }
        "operator_declined" => "shared registry approval was declined".into(),
        "operator_presence_unavailable" => why_not_asked(refusal.detail.as_ref())
            .unwrap_or_else(|| "verifying it's you didn't complete".into()),
        "hub_not_ready" => "Fonsos and Projects could not get access to the message hub yet".into(),
        "hub_unavailable" => "Fonsos and Projects could not reach the message hub".into(),
        "identity_log_contended" => "another change to the shared registry was in progress".into(),
        "epoch_key_unavailable" => {
            "this computer is missing a key needed for the shared registry".into()
        }
        _ => "Fonsos and Projects could not turn it on; see the setup log".into(),
    };
    NotDone {
        step: Step::Registry,
        reason,
        remedy: REGISTRY_REMEDY,
    }
}

async fn wait_for_hub(calls: &mut impl ModuleCalls) -> Result<(), NotDone> {
    let mut last_metrics = Value::Null;
    // The hub server reports `fed.hub_setup=ready` once its credentials and streams
    // are in place. Hub credentials for modules are issued only after this
    // computer's own leaf has linked to it (`fed.hub_state=ok`), which can come
    // tens of seconds later, so the registry step waits for both.
    let result = time::timeout(HUB_READY_WINDOW, async {
        loop {
            if let Ok(mut health) = calls.hub_health().await {
                let metrics = health["metrics"].take();
                if metrics["startup_refusal"] == "bus_in_roaming_folder" {
                    return Err(NotDone {
                        step: Step::Hub,
                        reason: "the message bus store is still in the Windows Roaming folder"
                            .into(),
                        remedy: ROAMING_REMEDY,
                    });
                }
                if metrics["fed.hub_setup"] == "ready" && metrics["fed.hub_state"] == "ok" {
                    return Ok(());
                }
                last_metrics = metrics;
            }
            time::sleep(HEALTH_INTERVAL).await;
        }
    })
    .await;
    if let Ok(result) = result {
        return result;
    }
    presentation::log(format!(
        "Message hub readiness timed out (fed.hub_setup={}, fed.hub_setup_error={}, fed.hub_state={})",
        last_metrics["fed.hub_setup"], last_metrics["fed.hub_setup_error"], last_metrics["fed.hub_state"]
    ));
    Err(NotDone {
        step: Step::Registry,
        reason: "the message hub did not finish starting".into(),
        remedy: REGISTRY_REMEDY,
    })
}

/// Turns the shared list on without ever asking the person, as nobody may be there during an
/// update. `None` once it is on, or the step to report.
///
/// Agents and Projects would ask when this computer already has projects or Fonsos, because
/// they become the start of the shared list. With `only_if_empty` it refuses instead.
async fn enable_registry_unasked(
    calls: &mut impl ModuleCalls,
    says: Says,
) -> Result<Result<(), NotDone>, HubStep> {
    let params = json!({"only_if_empty": true});
    match retry(calls, REGISTRY_MODULE, REGISTRY_ENABLE, params).await {
        Ok(reply) => Ok(registry_enabled(calls, reply).await),
        Err(CallFailure::Refused(refusal)) if retry_delay(REGISTRY_ENABLE, &refusal).is_none() => {
            // `enable_needs_confirmation`, or a version of Agents and Projects from before
            // `only_if_empty`. Calling that one without it could raise the question.
            Err(skip(REGISTRY_NEEDS_PERSON, says))
        }
        Err(error) => Ok(Err(registry_failure(error))),
    }
}

/// Whether the shared list is on. Fonsos and Projects can answer that it is still on
/// its way, and then goes on by itself. It has more than one word for that, and newer
/// versions may add others, so only "enabled" and "disabled" end the wait.
async fn registry_enabled(calls: &mut impl ModuleCalls, reply: Value) -> Result<(), NotDone> {
    let state = |reply: &Value| reply.get("result").unwrap_or(reply)["state"].clone();
    let mut last = state(&reply);
    let deadline = Instant::now() + REGISTRY_WINDOW;
    while last != "enabled" && last != "disabled" && Instant::now() < deadline {
        time::sleep(HEALTH_INTERVAL).await;
        // One question that gets no answer says nothing about the list.
        if let Ok(reply) = calls
            .call(REGISTRY_MODULE, REGISTRY_STATUS, json!({}))
            .await
        {
            last = state(&reply);
        }
    }
    if last == "enabled" {
        return Ok(());
    }
    presentation::log(format!("the shared registry's last state was {last}"));
    Err(NotDone {
        step: Step::Registry,
        reason: "Fonsos and Projects did not report the shared registry as enabled".into(),
        remedy: REGISTRY_REMEDY,
    })
}

/// A computer that is its own hub but whose shared list never came on, because the hub or the
/// vault wasn't ready when setup tried. `None` if there is nothing to do or the state can't be
/// read: a person can't turn the list off, so only `disabled` and `enabling` mean "never on".
async fn finish_registry(
    calls: &mut impl ModuleCalls,
    says: Says,
    starting: impl FnOnce(),
    before_change: impl FnOnce() -> bool,
) -> Option<HubStep> {
    let status = calls
        .call(REGISTRY_MODULE, REGISTRY_STATUS, json!({}))
        .await
        .ok()?;
    let state = &status.get("result").unwrap_or(&status)["state"];
    if state != "disabled" && state != "enabling" {
        return None;
    }
    starting();
    if let Err(error) = wait_for_hub(calls).await {
        return Some(report(Err(error), says, true));
    }
    if !before_change() {
        return None;
    }
    Some(match enable_registry_unasked(calls, says).await {
        Ok(result) => report(result, says, true),
        Err(step) => step,
    })
}

async fn make_first_hub(
    calls: &mut impl ModuleCalls,
    hub: Hub,
    may_ask: bool,
) -> Result<(), NotDone> {
    presentation::working(Component::Core, "setting up the message hub");
    if hub != Hub::ThisComputer {
        retry(
            calls,
            callosum::MODULE,
            HUB_SET,
            json!({"self": true, "only_if_lone": true}),
        )
        .await
        .map_err(hub_failure)?;
    }
    wait_for_hub(calls).await?;
    presentation::working(
        Component::Core,
        "turning on the shared Fonsos and projects registry",
    );
    let params = if may_ask {
        json!({})
    } else {
        json!({"only_if_empty": true})
    };
    let reply = retry(calls, REGISTRY_MODULE, REGISTRY_ENABLE, params)
        .await
        .map_err(registry_failure)?;
    registry_enabled(calls, reply).await
}

async fn first_computer(calls: &mut impl ModuleCalls) -> Result<(), NotDone> {
    let body = read_devices(calls).await?;
    let hub = read_hub(&body)?;
    make_first_hub(calls, hub, true).await
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum HubStep {
    Completed { message: &'static str },
    Skipped { message: &'static str },
    Failed { message: String },
}

#[cfg(test)]
async fn automatic_hub(
    calls: &mut impl ModuleCalls,
    devices_installed: bool,
    json: bool,
    starting: impl FnOnce(),
) -> Option<HubStep> {
    automatic_hub_guarded(
        calls,
        devices_installed,
        json.into(),
        starting,
        || true,
        true,
    )
    .await
}

async fn automatic_hub_guarded(
    calls: &mut impl ModuleCalls,
    devices_installed: bool,
    says: Says,
    starting: impl FnOnce(),
    before_change: impl FnOnce() -> bool,
    may_ask: bool,
) -> Option<HubStep> {
    let body = match read_devices(calls).await {
        Ok(body) => body,
        // Without Connected Devices there is no hub to set up, and nothing to say.
        Err(_) if !devices_installed => return None,
        // Nothing runs on a copied computer until the person has said which one counts.
        // Then the hub is what it was.
        Err(_) if calls.nothing_runs_here().await => return None,
        Err(_) => return Some(skip(DEVICES_UNAVAILABLE, says)),
    };
    let hub = match read_hub(&body) {
        Ok(hub) => hub,
        Err(error) => return Some(report(Err(error), says, true)),
    };
    match hub {
        Hub::Missing => {}
        Hub::ThisComputer => return finish_registry(calls, says, starting, before_change).await,
        _ => return None,
    }
    let health = match calls.hub_health().await {
        Ok(health) => health,
        Err(_) => return Some(skip(BUS_UNAVAILABLE, says)),
    };
    let metrics = &health["metrics"];
    // Not set up can also mean the previous hub choice was removed. An older
    // bus that doesn't report its link history cannot distinguish those cases.
    if metrics["fed.hub_state"] != "not_set_up" || metrics["fed.hub_never_linked"] != true {
        return None;
    }
    starting();
    if !before_change() {
        return None;
    }
    Some(report(
        make_first_hub(calls, hub, may_ask).await,
        says,
        true,
    ))
}

/// Whether a computer that the person wants to join to others is still alone: no
/// hub, neither its own nor another one, and paired with no computer. Without an
/// answer it is, because making it a hub now would be wrong.
async fn still_to_join(calls: &mut impl ModuleCalls) -> bool {
    let Ok(body) = read_devices(calls).await else {
        return true;
    };
    !matches!(callosum::hub(&body), Ok(Hub::ThisComputer | Hub::Other))
        && callosum::has_other_computer(&body) != Ok(true)
}

/// Whether this computer belongs to others already: another one is its hub, or it is
/// paired with one. Without an answer it isn't, so Setup asks the person.
pub(super) async fn has_joined_others(subc: Option<&Path>) -> bool {
    let look = async { joined_others(&mut connect(subc).await.ok()?).await };
    let answer = tokio::time::timeout(STATUS_TIMEOUT, look).await;
    matches!(answer, Ok(Some(true)))
}

async fn joined_others(calls: &mut impl ModuleCalls) -> Option<bool> {
    let body = calls
        .call(callosum::MODULE, callosum::DEVICES_READ, json!({}))
        .await
        .ok()?;
    Some(
        matches!(callosum::hub(&body), Ok(Hub::Other))
            || callosum::has_other_computer(&body) == Ok(true),
    )
}

/// Whether Connected Devices says that this computer belongs to no account.
pub(super) async fn nobody_is_signed_in(subc: Option<&Path>) -> bool {
    let look = async {
        let mut calls = connect(subc).await.ok()?;
        let devices = calls.call(callosum::MODULE, callosum::DEVICES_READ, json!({}));
        Some(Rendezvous::from_devices(&devices.await.ok()?))
    };
    let answer = tokio::time::timeout(STATUS_TIMEOUT, look).await;
    matches!(answer, Ok(Some(Rendezvous::NotEnrolled)))
}

async fn connect(subc: Option<&Path>) -> Result<CkClient, CkError> {
    CkClient::connect(discover_connection_file(subc)?).await
}

/// Who tells the person how the hub step ended.
#[derive(Clone, Copy)]
enum Says {
    /// This module, on the page or in the terminal.
    Here,
    /// This module, on stderr, because stdout has JSON.
    OnStderr,
    /// The caller, in a sentence of its own.
    Caller,
}

impl From<bool> for Says {
    fn from(json: bool) -> Self {
        if json {
            Self::OnStderr
        } else {
            Self::Here
        }
    }
}

fn skip(message: &'static str, says: Says) -> HubStep {
    match says {
        Says::Here => presentation::important(message),
        Says::OnStderr => eprintln!("{message}"),
        Says::Caller => presentation::log(message),
    }
    HubStep::Skipped { message }
}

fn report(result: Result<(), NotDone>, says: Says, automatic: bool) -> HubStep {
    match &result {
        Ok(()) => presentation::done(Component::Core, "installed, running"),
        Err(error) => {
            use presentation::{PartState, SetupEvent};
            let event = |app| SetupEvent::Part {
                component: Component::Core,
                state: PartState::Limited {
                    reason: error.summary(app),
                },
            };
            presentation::emit_with_stream(event(false), event(true));
        }
    }
    let step = match result {
        Ok(()) => HubStep::Completed {
            message: HUB_COMPLETED,
        },
        Err(error) => HubStep::Failed {
            message: error.to_string(),
        },
    };
    let message = match &step {
        HubStep::Completed { message } => message,
        HubStep::Failed { message } => message.as_str(),
        HubStep::Skipped { message } => message,
    };
    match says {
        Says::OnStderr => eprintln!("{message}"),
        Says::Caller => presentation::log(message),
        Says::Here if automatic && matches!(step, HubStep::Completed { .. }) => {
            presentation::important(message);
        }
        Says::Here => presentation::notice(message),
    }
    step
}

/// The hub question, as both the plain prompt and the setup screen ask it.
pub(super) const HUB_QUESTION: &str =
    "Is this your first CortexKit computer, or are you adding one to computers you already have?";

/// The setup screen's answers to [`HUB_QUESTION`], in the order it lists them.
pub(super) const HUB_CHOICES: [&str; 2] = [
    "This is my first CortexKit computer",
    "Add this computer to my other computers",
];

/// The answer the choice at `index` of [`HUB_CHOICES`] stands for.
pub(super) fn hub_choice(index: usize) -> Option<SetupComputer> {
    match index {
        0 => Some(SetupComputer::First),
        1 => Some(SetupComputer::Additional),
        _ => None,
    }
}

/// The place in [`HUB_CHOICES`] at which the question starts.
pub(super) fn hub_answer_before() -> usize {
    usize::from(setup::joins_other_computers())
}

/// Asks until the answer is "first" or "add". With `joins`, the person has said
/// "add" before, and nothing typed means that again. Only end of input (no terminal
/// answer at all) returns `None`, which skips the hub step; a typo never does.
fn ask_computer(
    joins: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<Option<SetupComputer>> {
    writeln!(output, "{HUB_QUESTION}")?;
    let before = if joins { " [add]" } else { "" };
    loop {
        write!(output, "Type first or add{before}: ")?;
        output.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            return Ok(None);
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "first" => return Ok(Some(SetupComputer::First)),
            "add" | "adding" => return Ok(Some(SetupComputer::Additional)),
            "" if joins => return Ok(Some(SetupComputer::Additional)),
            other => writeln!(output, "\"{other}\" is not one of the answers.")?,
        }
    }
}

/// Asks the hub question as plain lines on the terminal.
pub(super) fn ask_on_terminal() -> Option<SetupComputer> {
    let joins = setup::joins_other_computers();
    ask_computer(joins, &mut io::stdin().lock(), &mut io::stdout().lock())
        .ok()
        .flatten()
}

/// Provisions the first computer's hub only when requested.
/// Returns whether nothing went wrong.
pub(super) async fn run_first_computer(subc: Option<&Path>, first: bool) -> bool {
    if first {
        !failed(Some(report(
            match connect(subc).await {
                Ok(mut calls) => first_computer(&mut calls).await,
                Err(_) => Err(unavailable(Step::Hub)),
            },
            Says::Here,
            false,
        )))
    } else {
        presentation::notice(HUB_SKIPPED);
        true
    }
}

/// A computer without a hub step has nothing that could have failed.
pub(super) fn failed(step: Option<HubStep>) -> bool {
    matches!(step, Some(HubStep::Failed { .. }))
}

pub(super) async fn run_automatic(
    subc: Option<&Path>,
    bus_installed: bool,
    devices_installed: bool,
    json: bool,
) -> Option<HubStep> {
    run_automatic_with(subc, bus_installed, devices_installed, json, || {}).await
}

/// The same. `starting` is called if this computer becomes the hub now, which
/// can take minutes.
pub(super) async fn run_automatic_with(
    subc: Option<&Path>,
    bus_installed: bool,
    devices_installed: bool,
    json: bool,
    starting: impl FnOnce(),
) -> Option<HubStep> {
    run_automatic_guarded(
        subc,
        bus_installed,
        devices_installed,
        json,
        starting,
        || true,
    )
    .await
}

pub(super) async fn run_automatic_guarded(
    subc: Option<&Path>,
    bus_installed: bool,
    devices_installed: bool,
    json: bool,
    starting: impl FnOnce(),
    mut before_change: impl FnMut() -> bool,
) -> Option<HubStep> {
    if !bus_installed {
        return Some(skip(BUS_NOT_INSTALLED, json.into()));
    }
    let mut calls = connect(subc).await.ok()?;
    if setup::joins_other_computers() {
        if still_to_join(&mut calls).await {
            presentation::log(
                "This computer joins the person's other computers, so it doesn't get a hub.",
            );
            return None;
        }
        // From here on the computer is what Connected Devices says.
        if !before_change() {
            return None;
        }
        setup::remember_computer(SetupComputer::First);
    }
    automatic_hub_guarded(
        &mut calls,
        devices_installed,
        json.into(),
        starting,
        before_change,
        true,
    )
    .await
}

/// The same for a computer that was to join others, whose account turned out to have
/// no other computer. From now on it counts as the first one, also when this doesn't
/// work now: then the next update tries again. The caller says how it ended.
async fn run_alone(
    subc: Option<&Path>,
    bus_installed: bool,
    starting: impl FnOnce(),
    may_ask: bool,
) -> Option<HubStep> {
    setup::remember_computer(SetupComputer::First);
    if !bus_installed {
        return Some(skip(BUS_NOT_INSTALLED, Says::Caller));
    }
    let mut calls = connect(subc).await.ok()?;
    let step =
        automatic_hub_guarded(&mut calls, true, Says::Caller, starting, || true, may_ask).await;
    if step.is_some() || may_ask {
        return step;
    }
    // On a repeat invocation, an already enabled registry needs no work.
    let devices = read_devices(&mut calls).await.ok()?;
    if read_hub(&devices).ok() != Some(Hub::ThisComputer) {
        return None;
    }
    let status = calls
        .call(REGISTRY_MODULE, REGISTRY_STATUS, json!({}))
        .await
        .ok()?;
    (status.get("result").unwrap_or(&status)["state"] == "enabled").then_some(HubStep::Completed {
        message: HUB_COMPLETED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeModules {
        requests: Vec<String>,
        hub: Value,
        devices: Value,
        eligibility_health: Option<Value>,
        set_failure: Option<ErrorBody>,
        health_states: VecDeque<&'static str>,
        registry_failures: VecDeque<&'static str>,
        registry_delay: Duration,
        registry_state: Option<&'static str>,
        /// What the call that turns the list on answers, then each question about it.
        enabling: VecDeque<Option<&'static str>>,
    }

    impl Default for FakeModules {
        fn default() -> Self {
            Self {
                requests: Vec::new(),
                hub: Value::Null,
                devices: json!({"self":{"fingerprint":"local"},"devices":[]}),
                eligibility_health: None,
                set_failure: None,
                health_states: VecDeque::new(),
                registry_failures: VecDeque::new(),
                registry_delay: Duration::ZERO,
                registry_state: None,
                enabling: VecDeque::new(),
            }
        }
    }

    impl ModuleCalls for FakeModules {
        async fn hub_health(&mut self) -> Result<Value, CallFailure> {
            self.requests.push("ckbus/health".into());
            if let Some(health) = self.eligibility_health.take() {
                return Ok(json!({"metrics":health}));
            }
            let state = self.health_states.pop_front().unwrap_or("ready");
            if state == "roaming" {
                return Ok(
                    json!({"status":"failing","metrics":{"startup_refusal":"bus_in_roaming_folder"}}),
                );
            }
            // A ready hub server with this computer's leaf linked, as ck-bus reports it;
            // "ready_unlinked" is a ready server whose leaf hasn't linked yet.
            let (setup, linked) = match state {
                "ready" => ("ready", "ok"),
                "ready_unlinked" => ("ready", "not_set_up"),
                other => (other, "not_set_up"),
            };
            Ok(json!({"status":"ok","metrics":{"fed.hub_setup":setup,"fed.hub_state":linked}}))
        }

        async fn call(
            &mut self,
            module: &str,
            method: &str,
            params: Value,
        ) -> Result<Value, CallFailure> {
            self.requests.push(format!("{module}/{method}"));
            assert_eq!(
                params,
                match method {
                    HUB_SET => json!({"self":true,"only_if_lone":true}),
                    // Only the step that found the list off may promise not to ask.
                    REGISTRY_ENABLE if self.registry_state.is_some() =>
                        json!({"only_if_empty":true}),
                    _ => json!({}),
                }
            );
            Ok(match method {
                "callosum.devices_read" => {
                    let mut body = self.devices.clone();
                    body["hub"] = self.hub.clone();
                    body
                }
                "callosum.hub_set" => {
                    if let Some(refusal) = self.set_failure.take() {
                        return Err(CallFailure::Refused(refusal));
                    }
                    json!({})
                }
                "identity_log.enable" => {
                    time::sleep(self.registry_delay).await;
                    if let Some(code) = self.registry_failures.pop_front() {
                        return Err(CallFailure::Refused(ErrorBody::new(
                            code,
                            "fixture refusal",
                        )));
                    }
                    let state = self.enabling.pop_front().flatten();
                    json!({"state":state.unwrap_or("enabled")})
                }
                "identity_log.status" => {
                    if let Some(state) = self.enabling.pop_front() {
                        let state = state.ok_or(CallFailure::Unavailable)?;
                        return Ok(json!({"state":state}));
                    }
                    let Some(state) = self.registry_state else {
                        return Err(CallFailure::Unavailable);
                    };
                    json!({"state":state,"lastAppliedPosition":0})
                }
                _ => panic!("unexpected method {method}"),
            })
        }
    }

    #[tokio::test]
    async fn already_self_skips_hub_set() {
        let mut calls = FakeModules {
            hub: json!({"source": "self"}),
            ..FakeModules::default()
        };
        first_computer(&mut calls).await.unwrap();
        assert_eq!(
            calls.requests,
            [
                "callosum/callosum.devices_read",
                "ckbus/health",
                "entorhinal/identity_log.enable"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn first_on_a_fresh_computer_sets_hub_and_enables_registry() {
        let mut calls = FakeModules {
            health_states: VecDeque::from(["setting_up", "ready"]),
            ..FakeModules::default()
        };
        first_computer(&mut calls).await.unwrap();
        assert_eq!(
            calls.requests,
            [
                "callosum/callosum.devices_read",
                "callosum/callosum.hub_set",
                "ckbus/health",
                "ckbus/health",
                "entorhinal/identity_log.enable"
            ]
        );
    }

    #[tokio::test]
    async fn a_paired_computer_is_led_to_the_others_and_not_to_a_hub_of_its_own() {
        let mut calls = FakeModules {
            set_failure: Some(ErrorBody::new(
                "fed_hub_confirmation_required",
                "a computer was paired; confirm the hub choice",
            )),
            ..FakeModules::default()
        };
        let error = first_computer(&mut calls).await.unwrap_err();
        for text in [error.summary(false), error.summary(true), error.to_string()] {
            assert!(text.contains("ck setup join"), "{text}");
            assert!(!text.contains("hub set self"), "{text}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn setup_waits_while_the_shared_list_is_still_coming_on() {
        let first = |states: &[Option<&'static str>]| FakeModules {
            hub: json!({"source": "self"}),
            enabling: states.iter().copied().collect(),
            ..FakeModules::default()
        };
        let mut calls = first(&[
            Some("enabling"),
            None,
            Some("hub_switch_waiting"),
            Some("enabled"),
        ]);
        first_computer(&mut calls).await.unwrap();
        assert_eq!(
            calls.requests[2..],
            [
                "entorhinal/identity_log.enable",
                "entorhinal/identity_log.status",
                "entorhinal/identity_log.status",
                "entorhinal/identity_log.status"
            ]
        );
        // It doesn't come on after all, or never says so.
        for states in [
            vec![Some("enabling"), Some("disabled")],
            vec![Some("enabling"); 200],
        ] {
            let error = first_computer(&mut first(&states)).await.unwrap_err();
            assert!(matches!(error.step, Step::Registry), "{error:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn registry_waits_for_this_computers_link_after_the_hub_is_ready() {
        let mut calls = FakeModules {
            health_states: VecDeque::from(["ready_unlinked", "ready_unlinked", "ready"]),
            ..FakeModules::default()
        };
        first_computer(&mut calls).await.unwrap();
        assert_eq!(
            calls.requests,
            [
                "callosum/callosum.devices_read",
                "callosum/callosum.hub_set",
                "ckbus/health",
                "ckbus/health",
                "ckbus/health",
                "entorhinal/identity_log.enable"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn windows_roaming_refusal_stops_waiting_for_the_hub() {
        let mut calls = FakeModules {
            hub: json!({"source": "self"}),
            health_states: VecDeque::from(["roaming"]),
            ..FakeModules::default()
        };
        let started = Instant::now();
        let error = first_computer(&mut calls).await.unwrap_err();
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(error
            .summary(false)
            .contains("`ck hub help windows-roaming`"));
        assert!(!error.summary(true).contains("ck hub"));
        assert_eq!(
            calls.requests,
            ["callosum/callosum.devices_read", "ckbus/health"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hub_readiness_timeout_does_not_send_registry_enable() {
        let mut calls = FakeModules {
            health_states: VecDeque::from(vec!["setting_up"; 121]),
            ..FakeModules::default()
        };
        let started = Instant::now();
        let error = first_computer(&mut calls).await.unwrap_err();
        assert_eq!(started.elapsed(), HUB_READY_WINDOW);
        assert!(error
            .summary(false)
            .contains("the message hub did not finish starting"));
        assert!(!calls
            .requests
            .iter()
            .any(|request| request == "entorhinal/identity_log.enable"));
    }

    #[tokio::test(start_paused = true)]
    async fn registry_deadline_preserves_the_last_refusal_when_a_retry_takes_too_long() {
        let mut calls = FakeModules {
            registry_failures: VecDeque::from(["hub_unavailable"]),
            registry_delay: REGISTRY_WINDOW / 2 + Duration::from_secs(1),
            ..FakeModules::default()
        };
        let started = Instant::now();
        let error = first_computer(&mut calls).await.unwrap_err();
        assert_eq!(started.elapsed(), REGISTRY_WINDOW);
        assert!(error
            .summary(false)
            .contains("could not reach the message hub"));
    }

    #[tokio::test]
    async fn registry_bootstrap_waits_for_the_hub_and_first_agent_import() {
        let mut calls = FakeModules {
            registry_failures: VecDeque::from(["hub_not_ready", "agents_not_imported"]),
            ..FakeModules::default()
        };
        first_computer(&mut calls).await.unwrap();
        assert_eq!(&calls.requests[3..], ["entorhinal/identity_log.enable"; 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn registry_waits_until_the_vault_has_reached_the_new_hub() {
        let mut calls = FakeModules {
            registry_failures: VecDeque::from(["epoch_key_unavailable"; 20]),
            ..FakeModules::default()
        };
        let started = Instant::now();
        first_computer(&mut calls).await.unwrap();
        assert_eq!(started.elapsed(), VAULT_RETRY_INTERVAL * 20);

        let mut calls = FakeModules {
            registry_failures: VecDeque::from(["epoch_key_unavailable"; 100]),
            ..FakeModules::default()
        };
        let started = Instant::now();
        let error = first_computer(&mut calls).await.unwrap_err();
        assert!(started.elapsed() <= REGISTRY_WINDOW);
        assert!(error.summary(false).contains("is missing a key"));
    }

    #[test]
    fn an_approval_that_nobody_could_give_names_what_is_missing() {
        super::super::ck_terminal_confirm::MISSING_HERE.set(Some(
            subc_control::operator_prompt::OperatorPrompt::rule_missing(),
        ));
        for error in [
            registry_failure(CallFailure::Refused(ErrorBody::new(
                "operator_presence_unavailable",
                "fixture refusal",
            ))),
            hub_failure(CallFailure::Refused(ErrorBody::new(
                "fed_operator_confirmation_refused",
                "fixture refusal",
            ))),
        ] {
            let summary = error.summary(false);
            assert!(summary.contains("ck setup operator-prompt"), "{summary}");
        }
    }

    #[test]
    fn missing_key_has_a_plain_registry_reason_and_remedy() {
        let error = registry_failure(CallFailure::Refused(ErrorBody::new(
            "epoch_key_unavailable",
            "the vault has no fleet epoch key",
        )));
        assert_eq!(error.summary(false), "installed; the shared Fonsos and projects registry isn't on yet: this computer is missing a key needed for the shared registry. Run `ck projects log enable` later.");
        assert_eq!(error.summary(true), "installed; the shared Fonsos and projects registry isn't on yet: this computer is missing a key needed for the shared registry. Try turning on the shared registry again later.");
    }

    #[test]
    fn agent_import_timeout_says_to_start_prefrontal_before_enabling() {
        let error = registry_failure(CallFailure::Refused(ErrorBody::new(
            "agents_not_imported",
            "fixture refusal",
        )));
        assert!(error.summary(false).contains(
            "Agent Coordination has not started yet. Start Agent Coordination once, then run `ck projects log enable`."
        ));
        assert!(error.summary(true).contains(
            "Agent Coordination has not started yet. Start Agent Coordination, then turn on the shared registry."
        ));
    }

    #[tokio::test]
    async fn hub_confirmation_backoff_is_honoured_without_exceeding_the_window() {
        let refusal = |retry_after_ms| {
            ErrorBody::new("fed_operator_confirmation_backoff", "fixture refusal")
                .with_detail(json!({"retry_after_ms": retry_after_ms}))
        };
        let mut calls = FakeModules {
            set_failure: Some(refusal(350)),
            ..FakeModules::default()
        };
        let start = Instant::now();
        first_computer(&mut calls).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(350));
        assert_eq!(&calls.requests[1..3], ["callosum/callosum.hub_set"; 2]);

        let mut calls = FakeModules {
            set_failure: Some(refusal(HUB_SET_WINDOW.as_millis() as u64 + 1)),
            ..FakeModules::default()
        };
        first_computer(&mut calls).await.unwrap_err();
        assert_eq!(
            calls.requests,
            [
                "callosum/callosum.devices_read",
                "callosum/callosum.hub_set"
            ]
        );
    }

    #[tokio::test]
    async fn older_callosum_refusal_does_not_fall_back_to_an_interactive_hub_set() {
        let mut calls = FakeModules {
            set_failure: Some(ErrorBody::new("fed_bad_request", "unknown member")),
            ..FakeModules::default()
        };
        let error = first_computer(&mut calls).await.unwrap_err();
        assert!(error
            .to_string()
            .contains("Run `ck callosum hub set self` later."));
        assert_eq!(
            calls.requests,
            [
                "callosum/callosum.devices_read",
                "callosum/callosum.hub_set"
            ]
        );
    }

    #[tokio::test]
    async fn automatic_hub_leaves_a_hub_on_another_computer_alone() {
        let mut calls = FakeModules {
            hub: json!({"source":"peer"}),
            registry_state: Some("disabled"),
            ..FakeModules::default()
        };
        assert!(automatic_hub(&mut calls, true, false, || {})
            .await
            .is_none());
        assert_eq!(calls.requests, ["callosum/callosum.devices_read"]);
    }

    #[tokio::test]
    async fn an_own_hub_whose_list_is_on_or_unreadable_is_left_alone() {
        for registry_state in [
            None,
            Some("enabled"),
            Some("stalled"),
            Some("hub_switch_waiting"),
        ] {
            let mut calls = FakeModules {
                hub: json!({"source":"self"}),
                registry_state,
                ..FakeModules::default()
            };
            let starting = || panic!("nothing starts");
            assert!(automatic_hub(&mut calls, true, false, starting)
                .await
                .is_none());
            assert_eq!(
                calls.requests,
                [
                    "callosum/callosum.devices_read",
                    "entorhinal/identity_log.status"
                ]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_own_hub_whose_list_never_came_on_gets_it_without_a_question() {
        for state in ["disabled", "enabling"] {
            let mut calls = FakeModules {
                hub: json!({"source":"self"}),
                registry_state: Some(state),
                health_states: VecDeque::from(["ready_unlinked", "ready"]),
                registry_failures: VecDeque::from(["epoch_key_unavailable"]),
                ..FakeModules::default()
            };
            let mut started = false;
            let step = automatic_hub(&mut calls, true, false, || started = true).await;
            assert!(matches!(step, Some(HubStep::Completed { .. })), "{step:?}");
            assert!(started);
            assert_eq!(
                calls.requests,
                [
                    "callosum/callosum.devices_read",
                    "entorhinal/identity_log.status",
                    "ckbus/health",
                    "ckbus/health",
                    "entorhinal/identity_log.enable",
                    "entorhinal/identity_log.enable"
                ]
            );
        }
    }

    /// The person starts the command, and its question, when they are there. The second code
    /// is from an Agents and Projects that doesn't know `only_if_empty` yet.
    #[tokio::test]
    async fn a_list_that_needs_the_person_is_named_and_not_asked_for() {
        for code in ["enable_needs_confirmation", "invalid_params"] {
            let mut calls = FakeModules {
                hub: json!({"source":"self"}),
                registry_state: Some("disabled"),
                registry_failures: VecDeque::from([code]),
                ..FakeModules::default()
            };
            let Some(HubStep::Skipped { message }) =
                automatic_hub(&mut calls, true, false, || {}).await
            else {
                panic!("{code}");
            };
            assert!(message.contains("`ck projects log enable`"), "{message}");
            let enables = calls
                .requests
                .iter()
                .filter(|r| r.ends_with(REGISTRY_ENABLE));
            assert_eq!(enables.count(), 1);
        }
    }

    #[tokio::test]
    async fn a_missing_connected_devices_is_only_named_when_it_should_be_there() {
        struct NoDevices {
            held: bool,
        }
        impl ModuleCalls for NoDevices {
            async fn nothing_runs_here(&mut self) -> bool {
                self.held
            }
            async fn hub_health(&mut self) -> Result<Value, CallFailure> {
                panic!("without devices the bus isn't asked")
            }
            async fn call(&mut self, _: &str, _: &str, _: Value) -> Result<Value, CallFailure> {
                Err(CallFailure::Unavailable)
            }
        }
        for (held, devices_installed) in [(false, false), (true, true)] {
            assert!(
                automatic_hub(&mut NoDevices { held }, devices_installed, false, || {})
                    .await
                    .is_none()
            );
        }
        let mut missing = NoDevices { held: false };
        let Some(HubStep::Skipped { message }) =
            automatic_hub(&mut missing, true, false, || {}).await
        else {
            panic!("an installed module that doesn't answer is named");
        };
        assert_eq!(message, DEVICES_UNAVAILABLE);
    }

    #[tokio::test]
    async fn automatic_hub_requires_both_not_set_up_and_positive_evidence_of_no_history() {
        for health in [
            json!({"fed.hub_state":"not_set_up","fed.hub_never_linked":false}),
            json!({"fed.hub_state":"not_set_up"}),
            json!({"fed.hub_state":"moving","fed.hub_never_linked":true}),
        ] {
            let mut calls = FakeModules {
                eligibility_health: Some(health),
                ..FakeModules::default()
            };
            assert!(automatic_hub(&mut calls, true, false, || {})
                .await
                .is_none());
            assert_eq!(
                calls.requests,
                ["callosum/callosum.devices_read", "ckbus/health"]
            );
        }
    }

    #[test]
    fn the_screen_choices_map_to_first_and_additional() {
        assert_eq!(HUB_CHOICES[0], "This is my first CortexKit computer");
        assert_eq!(hub_choice(0), Some(SetupComputer::First));
        assert_eq!(HUB_CHOICES[1], "Add this computer to my other computers");
        assert_eq!(hub_choice(1), Some(SetupComputer::Additional));
        assert_eq!(hub_choice(HUB_CHOICES.len()), None);
    }

    #[test]
    fn setup_asks_the_hub_question_once() {
        let mut prompt = Vec::new();
        let answer = ask_computer(false, &mut &b"adding\n"[..], &mut prompt).unwrap();
        assert_eq!(answer, Some(SetupComputer::Additional));
        assert_eq!(String::from_utf8(prompt).unwrap(), "Is this your first CortexKit computer, or are you adding one to computers you already have?\nType first or add: ");
    }

    #[test]
    fn setup_hub_question_asks_again_after_an_unknown_answer() {
        let mut prompt = Vec::new();
        let answer = ask_computer(false, &mut &b"sdf\nfirst\n"[..], &mut prompt).unwrap();
        assert_eq!(answer, Some(SetupComputer::First));
        let prompt = String::from_utf8(prompt).unwrap();
        assert!(
            prompt.contains("\"sdf\" is not one of the answers."),
            "{prompt}"
        );
        assert_eq!(prompt.matches("Type first or add: ").count(), 2, "{prompt}");
        // End of input without an answer skips the hub step instead of guessing.
        assert_eq!(
            ask_computer(false, &mut &b""[..], &mut Vec::new()).unwrap(),
            None
        );
    }

    #[test]
    fn an_answer_given_before_is_offered_and_can_be_changed() {
        for (typed, expected) in [
            ("\n", SetupComputer::Additional),
            ("first\n", SetupComputer::First),
        ] {
            let mut prompt = Vec::new();
            let answer = ask_computer(true, &mut typed.as_bytes(), &mut prompt).unwrap();
            assert_eq!(answer, Some(expected));
            let prompt = String::from_utf8(prompt).unwrap();
            assert!(prompt.ends_with("Type first or add [add]: "), "{prompt}");
        }
        // Without an earlier answer, nothing typed is no answer.
        let answer = ask_computer(false, &mut &b"\n"[..], &mut Vec::new()).unwrap();
        assert_eq!(answer, None);
    }

    #[tokio::test]
    async fn only_a_hub_or_another_computer_ends_the_answer_to_join() {
        let other = |class: &str| {
            json!({"self":{"fingerprint":"local"},
                "devices":[{"fingerprint":"other", "device_class":class}]})
        };
        let alone = json!({"self":{"fingerprint":"local"},"devices":[]});
        for (hub, devices, waits, joined) in [
            (Value::Null, alone.clone(), true, false),
            // A paired phone is no computer to join.
            (Value::Null, other("phone"), true, false),
            (Value::Null, other("computer"), false, true),
            (json!({"source":"peer"}), alone.clone(), false, true),
            // A hub without other computers can still be a mistake, so Setup asks again.
            (json!({"source":"self"}), alone, false, false),
            (json!({"source":"self"}), other("computer"), false, true),
        ] {
            let context = format!("{hub} {devices}");
            let mut calls = FakeModules {
                hub,
                devices,
                ..FakeModules::default()
            };
            assert_eq!(still_to_join(&mut calls).await, waits, "{context}");
            assert_eq!(calls.requests, ["callosum/callosum.devices_read"]);
            assert_eq!(joined_others(&mut calls).await, Some(joined), "{context}");
        }
    }
}
