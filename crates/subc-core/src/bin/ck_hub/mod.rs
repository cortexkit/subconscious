use std::{
    ffi::OsString,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use cortexkit_causes::Started;
use serde_json::{json, Value};
use subc_core::causes::{self, hub};
use subc_core::setup::callosum;
use subc_protocol::ErrorBody;
use tokio::time::{self, Instant};

use super::{
    connection_choice, discover_connection_file, format_json_output, response_budget,
    terminal_safe_string, BindIdentity, CkClient, CkError, ClientControlRequest,
    ClientControlResponse, Command, FrameType, JsonOutput, RouteHandle, RouteTarget, CK_HARNESS,
    CONTROL_RESPONSE_TIMEOUT,
};

pub(super) use join::{already_uses_hub, follow_unasked, FollowUnasked};
#[cfg(test)]
pub(super) use status::SetupHubTarget;
pub(super) use status::{first_computer_sentence, setup_hub, SetupHub};

mod before;
mod join;
mod refusal;
mod roaming_help;
mod split;
mod status;
pub(super) mod stream;
#[cfg(test)]
mod tests;

pub(super) const HELP: &str = "ck hub — show or change your main computer, through which your computers stay in sync\n\nUsage:\n  ck hub move <computer> [--wait <minutes>] [--json]\n  ck hub join <computer> [--json]\n  ck hub join --cancel [--json]\n  ck hub join --resume-permissions [--json]\n  ck hub join <computer> --stream [--yes-if-empty]\n  ck hub join --stream --resume\n  ck hub status [--json]\n  ck hub help windows-roaming\n\nUse a computer name or fingerprint. Connected Devices asks you to approve the change.\nRun join on the computer that should use the other one as its main computer, then review the report before confirming.\n--cancel stops a pending join and makes this computer its own main computer again on supported versions.\n--resume-permissions reviews computers that have not reported and asks before resuming here.\nWith --stream, join prints one JSON object a line for a program and reads the answers from stdin.\n--yes-if-empty doesn't ask if this computer has nothing of its own; --resume goes on with a join.\nThe CLI waits for move progress for 15 minutes by default; the move continues after it exits.";

/// How `ck setup join` starts the join after a pairing that it has just made. It is in
/// no help text, because Connected Devices leaves its question out only right then.
pub(super) const AFTER_PAIRING: &str = "--after-pairing";
const HUB_SET: &str = "callosum.hub_set";
const REGISTRY: &str = "entorhinal";
const ADMIT: &str = "hub.admit_move";
const CANCEL: &str = "hub.cancel_move";
/// Connected Devices moves the hub as one step: it asks, holds back Fonso moves,
/// and writes the choice only if the main computer is still the one that was shown.
const MOVE_CAPABILITY: &str = "hub-move/v1";
/// Something on this computer didn't answer Connected Devices, or has changed since
/// the person saw it. For the operations that change the main computer, it never says
/// that the other computer can't be reached.
const TARGET_UNAVAILABLE: &str = "fed_target_unavailable";
const HUB_MOVE: &str = "callosum.hub_move";
const HUB_MOVE_READ: &str = "callosum.hub_move_read";
const HUB_LEAVE_CAPABILITY: &str = "hub-leave/v1";
const HUB_LEAVE: &str = "callosum.hub_leave";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_WAIT: Duration = Duration::from_secs(15 * 60);
const TIMEOUT_EXIT_CODE: i32 = 2;
const HOSTED_UNAVAILABLE: &str = "A main computer hosted by CortexKit isn't available yet.";

pub(super) enum Action {
    Move {
        computer: String,
        wait: Duration,
    },
    Join {
        computer: String,
        /// A person has just confirmed the pairing, so don't ask again if this
        /// computer has nothing of its own.
        after_pairing: bool,
    },
    CancelJoin,
    ResumePermissions,
    Status,
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    if let [verb, topic] = tail {
        if verb == "help" && topic == "windows-roaming" {
            return Ok(Command::Help(roaming_help::steps()));
        }
    }
    if tail.is_empty()
        || tail.first().is_some_and(|verb| verb == "help")
        || tail.iter().any(|arg| arg == "--help" || arg == "-h")
    {
        return Ok(Command::Help(HELP.into()));
    }
    let help = || CkError::Usage(HELP.into());
    let computer = |target: &OsString| {
        target
            .to_str()
            .filter(|target| !target.is_empty() && !target.starts_with('-'))
            .map(str::to_owned)
            .ok_or_else(help)
    };
    let action = match tail {
        [verb] if verb == "status" => Action::Status,
        [verb, flag] if verb == "join" && flag == "--resume-permissions" => {
            Action::ResumePermissions
        }
        [verb, flag] if verb == "join" && flag == "--cancel" => Action::CancelJoin,
        [verb, flag, option] if verb == "join" && flag == "--cancel" && option == "--verbose" => {
            Action::CancelJoin
        }
        [verb, target] if verb == "join" => Action::Join {
            computer: computer(target)?,
            after_pairing: false,
        },
        [verb, target, flag] if verb == "join" && flag == AFTER_PAIRING => Action::Join {
            computer: computer(target)?,
            after_pairing: true,
        },
        [verb, target, rest @ ..] if verb == "move" => {
            let computer = computer(target)?;
            let wait = match rest {
                [] => DEFAULT_WAIT,
                [flag, minutes] if flag == "--wait" => minutes
                    .to_str()
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|minutes| *minutes > 0)
                    .map(|minutes| Duration::from_secs(u64::from(minutes) * 60))
                    .ok_or_else(|| {
                        CkError::Usage("--wait needs a positive whole number of minutes.".into())
                    })?,
                _ => return Err(help()),
            };
            Action::Move { computer, wait }
        }
        _ => return Err(help()),
    };
    Ok(Command::Hub(action))
}

#[derive(Debug)]
enum CallFailure {
    RouteRefused(Option<ErrorBody>),
    NoReply,
    Refused(ErrorBody),
}

impl From<CkError> for CallFailure {
    fn from(_: CkError) -> Self {
        Self::NoReply
    }
}

impl CallFailure {
    fn route_unavailable(&self) -> bool {
        match self {
            Self::RouteRefused(_) => true,
            Self::Refused(refusal) => refusal.code == "fed_target_unavailable",
            Self::NoReply => false,
        }
    }

    fn causes(&self, module: &str) -> Vec<Value> {
        match self {
            Self::RouteRefused(Some(error)) => hub::relayed(error.detail.as_ref(), "subc"),
            Self::Refused(error) => hub::relayed(error.detail.as_ref(), module),
            _ => Vec::new(),
        }
    }
}

trait ModuleCalls {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure>;

    /// Whether `module` declares `capability` in `capabilities.provides`.
    async fn provides(&mut self, module: &str, capability: &str) -> bool;

    async fn remove_computer(&mut self, _fingerprint: &str, _stream: bool) -> Result<i32, CkError> {
        Err(message("Run `ck callosum devices` to remove the computer."))
    }

    /// The ID under which the modules know this computer, from the service itself.
    async fn own_id(&mut self) -> Option<String>;

    /// Reads something that can be left out. It takes at most `limit`, and an
    /// answer that comes later disturbs no other request.
    async fn read_within(
        &mut self,
        limit: Duration,
        module: &str,
        method: &str,
        params: Value,
    ) -> Option<Value>;
}

/// How long `ck` waits for an answer. A report is read from the main computer, and
/// Entorhinal gives that 25 seconds: through a relay, a group with some history takes
/// more than ten.
fn patience(method: &str) -> Duration {
    match method {
        HUB_SET
        | HUB_MOVE
        | HUB_LEAVE
        | join::APPLY
        | join::CANCEL
        | split::APPLY
        | split::OVERRIDE => CONTROL_RESPONSE_TIMEOUT + response_budget::operator(),
        join::REPORT | split::REPORT => Duration::from_secs(30),
        _ => CONTROL_RESPONSE_TIMEOUT,
    }
}

impl ModuleCalls for CkClient {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        let route = open_hub_route(self, module).await?;
        let timeout = patience(method);
        let reply = self
            .route_request_value_with_error(
                route,
                json!({"method": method, "params": params}),
                timeout,
                |body| {
                    serde_json::from_slice(body).map_or(CallFailure::NoReply, CallFailure::Refused)
                },
            )
            .await;
        self.route_goodbye(route).await;
        reply
    }

    async fn provides(&mut self, module: &str, capability: &str) -> bool {
        self.catalog_list().await.is_ok_and(|modules| {
            modules
                .into_iter()
                .filter(|entry| entry.module_id == module)
                .filter_map(|entry| entry.capabilities)
                .any(|declared| declared.provides.iter().any(|name| name == capability))
        })
    }

    async fn remove_computer(&mut self, fingerprint: &str, stream: bool) -> Result<i32, CkError> {
        split::remove_computer(&self.path, fingerprint, stream).await
    }

    async fn read_within(
        &mut self,
        limit: Duration,
        module: &str,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        time::timeout(limit, async {
            let mut aside = connect_aside(&self.path).await?;
            aside.call(module, method, params).await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    async fn own_id(&mut self) -> Option<String> {
        let describe = time::timeout(CONTROL_RESPONSE_TIMEOUT, async {
            let mut aside = connect_aside(&self.path).await?;
            aside
                .rpc_value(ClientControlRequest::ServerDescribe {})
                .await
                .ok()
        })
        .await
        .ok()
        .flatten()?;
        describe["machine_id"].as_str().map(str::to_owned)
    }
}

/// A connection of its own can be dropped in the middle of an answer.
async fn connect_aside(path: &Path) -> Option<CkClient> {
    let file = connection_choice::discover_connection_file_quiet(Some(path)).ok()?;
    CkClient::connect(file).await.ok()
}

async fn open_hub_route(client: &mut CkClient, module: &str) -> Result<RouteHandle, CallFailure> {
    let request = ClientControlRequest::RouteOpen {
        busy_refusals: None,
        target: RouteTarget::ManagementSurface {
            module_id: module.to_owned(),
        },
        identity: BindIdentity::new(CK_HARNESS, "hub"),
        consumer_identity: None,
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: None,
    };
    let frame = client
        .rpc_frame_with_timeout(request, CONTROL_RESPONSE_TIMEOUT)
        .await?;
    if frame.header.ty == FrameType::Error {
        return Err(CallFailure::RouteRefused(
            serde_json::from_slice(&frame.body).ok(),
        ));
    }
    match serde_json::from_slice(&frame.body) {
        Ok(ClientControlResponse::RouteOpen {
            route_channel,
            route_epoch,
            ..
        }) => Ok(RouteHandle {
            channel: route_channel,
            epoch: route_epoch,
        }),
        _ => Err(CallFailure::NoReply),
    }
}

fn message(message: impl Into<String>) -> CkError {
    CkError::Message(message.into())
}

fn admit_failure(error: CallFailure) -> CkError {
    let reason = match error {
        CallFailure::Refused(refusal) => match refusal.code.as_str() {
            "agent_move_open" => {
                let moves = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["moves"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(terminal_safe_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                if moves.is_empty() {
                    return message("Fonso moves are still open; finish or abort them first.");
                }
                return message(format!(
                    "These Fonso moves are still open: {moves}; finish or abort them first"
                ));
            }
            "backfill_incomplete" => {
                "This computer isn't in sync with your main computer yet; try again shortly."
            }
            "hub_move_held" => {
                "The main computer is being changed already. Check `ck hub status`, and try again in a few minutes."
            }
            "invalid_request" | "invalid_params" => {
                "Fonsos and Projects rejected the move request. Check that ck and Fonsos and Projects are up to date."
            }
            _ => "Fonsos and Projects refused to prepare for the change of main computer.",
        },
        _ => "Fonsos and Projects did not answer the request to prepare for the change of main computer.",
    };
    message(reason)
}

/// What Connected Devices says itself about a refusal that `ck` has no words for. All of
/// these are whole sentences for a person.
fn said_by(refusal: &ErrorBody) -> Option<String> {
    let said = subc_core::terminal_text::one_line(refusal.message.trim());
    // Connected Devices up to 0.1.24 has a few inside words with this code.
    let for_a_person = refusal.code != TARGET_UNAVAILABLE
        || (said.starts_with(char::is_uppercase) && said.ends_with('.'));
    (!said.is_empty() && for_a_person).then_some(said)
}

fn switch_failure(action: &str, error: &CallFailure) -> CkError {
    let reason = match error {
        CallFailure::Refused(refusal) => match refusal.code.as_str() {
            "fed_operator_confirmation_refused" => "the change was declined.",
            "fed_operator_confirmation_backoff" => {
                let reason = "Connected Devices is waiting before it can ask again.";
                if let Some(ms) = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["retry_after_ms"].as_u64())
                {
                    return message(format!(
                        "{action}: {reason} Try again in {} seconds.",
                        ms.div_ceil(1000)
                    ));
                }
                reason
            }
            "fed_bad_request" => "Connected Devices did not accept the request.",
            "fed_not_ready" => "Connected Devices isn't ready. Try again shortly.",
            "fed_not_authorized" => "Connected Devices did not authorize this computer.",
            "fed_not_paired" => "the target is not a verified paired computer.",
            _ => match said_by(refusal) {
                Some(said) => return message(format!("{action}: {said}")),
                None => "Connected Devices refused the change of main computer.",
            },
        },
        CallFailure::RouteRefused(_) => "the Connected Devices route is unavailable.",
        CallFailure::NoReply => {
            return message(
                "Connected Devices did not confirm the change of main computer. Check `ck hub status` before retrying.",
            );
        }
    };
    message(format!("{action}: {reason}"))
}

/// Whether this computer has no projects, workspaces or Fonsos of its own, so that a
/// join changes nothing for anybody. Not knowing it counts as no.
async fn is_empty(calls: &mut impl ModuleCalls) -> bool {
    before::read(calls).await.is_some_and(|before| before.empty)
}

/// The same for `ck setup join`, which leaves its own question out then.
pub(super) async fn has_nothing(calls: &mut CkClient) -> bool {
    is_empty(calls).await
}

async fn switch_hub(calls: &mut impl ModuleCalls, params: Value) -> Result<(), CallFailure> {
    let reply = calls.call(callosum::MODULE, HUB_SET, params).await?;
    if reply.as_object().is_some_and(|body| body.is_empty()) {
        Ok(())
    } else {
        Err(CallFailure::NoReply)
    }
}

pub(super) async fn run(
    action: Action,
    subc: Option<&Path>,
    json_output: JsonOutput,
    verbose: bool,
) -> Result<(), CkError> {
    if matches!(&action, Action::Move { computer, .. } if computer == "hosted") {
        return Err(message(HOSTED_UNAVAILABLE));
    }
    let mut calls = CkClient::connect(discover_connection_file(subc)?).await?;
    run_with(
        &mut calls,
        action,
        json_output,
        verbose,
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await
}

async fn run_with(
    calls: &mut impl ModuleCalls,
    action: Action,
    json_output: JsonOutput,
    verbose: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), CkError> {
    if matches!(action, Action::ResumePermissions) {
        return split::resume_permissions(
            calls,
            Output {
                json_output,
                out,
                err,
            },
        )
        .await;
    }
    if matches!(action, Action::CancelJoin) {
        let can_leave = calls.provides(callosum::MODULE, HUB_LEAVE_CAPABILITY).await;
        let output = Output {
            json_output,
            out,
            err,
        };
        return join::cancel(calls, can_leave, output, verbose).await;
    }
    let roster = status::read_roster(calls).await?;
    let action = match action {
        Action::Join {
            computer,
            after_pairing,
        } => {
            let unasked = after_pairing && is_empty(calls).await;
            let output = Output {
                json_output,
                out,
                err,
            };
            return join::run(calls, roster, &computer, unasked, output).await;
        }
        action => action,
    };
    let current_hub = roster.hub_fingerprint()?;
    let Action::Move { computer, wait } = action else {
        let progress = status::read_progress(
            calls,
            &roster,
            current_hub,
            None,
            None,
            status::ProgressContext::Status,
        )
        .await;
        return progress.render(json_output, out);
    };
    let target = roster.find(&computer, true)?;
    if current_hub == Some(&target.fingerprint) {
        let name = target.display_name();
        if json_output.enabled {
            output_line(err, format_args!("{name} is already the main computer."))?;
            let progress = status::read_progress(
                calls,
                &roster,
                current_hub,
                None,
                None,
                status::ProgressContext::AlreadySelectedMove,
            )
            .await;
            return progress.render(json_output, out);
        }
        return output_line(out, format_args!("{name} is already the main computer."));
    }

    let old_hub_id = status::old_hub_id(calls, "Not moved").await?;
    let selector = if target.this_computer {
        json!({"self": true})
    } else {
        json!({"fingerprint": target.fingerprint})
    };
    let moved = calls.provides(callosum::MODULE, MOVE_CAPABILITY).await
        && move_in_one_step(calls, &roster, current_hub, &selector).await?;
    if !moved {
        move_in_three_steps(calls, selector, err).await?;
    }

    let output = Output {
        json_output,
        out,
        err,
    };
    monitor(calls, target, old_hub_id.as_deref(), wait, &roster, output).await
}

/// Lets Connected Devices do all of the move. `false` means that it can't, and
/// that it has neither asked anybody nor started anything.
async fn move_in_one_step(
    calls: &mut impl ModuleCalls,
    roster: &status::Roster,
    shown: Option<&str>,
    selector: &Value,
) -> Result<bool, CkError> {
    let changed = |now: Option<&str>| {
        let now = now
            .and_then(|fingerprint| roster.computer_by_fingerprint(fingerprint))
            .map_or_else(String::new, |computer| {
                format!(" It is {} now.", computer.display_name())
            });
        message(format!(
            "Not moved: the main computer was changed in the meantime.{now} Run the command again if you still want to change it."
        ))
    };
    let choice = calls
        .call(callosum::MODULE, HUB_MOVE_READ, json!({}))
        .await
        .map_err(|error| switch_failure("Not moved", &error))?;
    let now = choice["fingerprint"].as_str();
    let Some(shown_main) = choice["shown_main"].as_str() else {
        return Err(message(
            "Not moved: Connected Devices did not say which computer is the main computer.",
        ));
    };
    // Without a shown hub, the recorded choice may be one that can't be used now.
    if shown.is_some() && now != shown {
        return Err(changed(now));
    }
    let mut params = selector.clone();
    params["shown_main"] = json!(shown_main);
    let refusal = match calls.call(callosum::MODULE, HUB_MOVE, params).await {
        Ok(reply) if reply.as_object().is_some_and(serde_json::Map::is_empty) => return Ok(true),
        Ok(_) => return Err(switch_failure("Not moved", &CallFailure::NoReply)),
        Err(CallFailure::Refused(refusal)) => refusal,
        Err(error) => return Err(switch_failure("Not moved", &error)),
    };
    match refusal.code.as_str() {
        "hub_move_unavailable" => Ok(false),
        "hub_choice_changed" => Err(changed(
            refusal
                .detail
                .as_ref()
                .and_then(|detail| detail["fingerprint"].as_str()),
        )),
        "agent_move_open" | "backfill_incomplete" | "hub_move_held" => {
            Err(admit_failure(CallFailure::Refused(refusal)))
        }
        // These sentences say why nobody confirmed, and whether the main computer is unchanged or
        // may have changed, which the code alone doesn't tell.
        "fed_operator_confirmation_refused"
        | "fed_operator_confirmation_backoff"
        | "fed_operator_app_only"
        | "fed_target_unavailable" => Err(message(subc_core::terminal_text::one_line(
            &refusal.message,
        ))),
        _ => Err(switch_failure("Not moved", &CallFailure::Refused(refusal))),
    }
}

/// The move with a Connected Devices that has no operation for all of it.
async fn move_in_three_steps(
    calls: &mut impl ModuleCalls,
    selector: Value,
    err: &mut impl Write,
) -> Result<(), CkError> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random)
        .map_err(|_| message("Could not prepare the change of main computer."))?;
    let request_key = format!("{:032x}", u128::from_be_bytes(random));
    let admitted = calls
        .call(REGISTRY, ADMIT, json!({"request_key": request_key}))
        .await
        .map_err(admit_failure)?;
    if admitted["result"]["admitted"] != true
        || admitted["result"]["hold_until_ms"].as_i64().is_none()
    {
        return Err(message(
            "Fonsos and Projects did not confirm that the main computer may be changed.",
        ));
    }
    let switch = switch_hub(calls, selector).await;
    if let Err(error) = switch {
        // Only a refusal tells us that the switch didn't take place. If the
        // answer was lost, keep the hold so Fonso moves cannot race the switch.
        if matches!(
            error,
            CallFailure::Refused(_) | CallFailure::RouteRefused(_)
        ) && calls.call(REGISTRY, CANCEL, json!({})).await.is_err()
        {
            output_line(
                err,
                format_args!("Could not release the hold on Fonso moves. It expires on its own."),
            )?;
        }
        return Err(switch_failure("Not moved", &error));
    }
    Ok(())
}

struct Output<'a, O, E> {
    json_output: JsonOutput,
    out: &'a mut O,
    err: &'a mut E,
}

async fn monitor(
    calls: &mut impl ModuleCalls,
    target: &status::Computer,
    old_hub_id: Option<&str>,
    wait: Duration,
    initial_roster: &status::Roster,
    output: Output<'_, impl Write, impl Write>,
) -> Result<(), CkError> {
    let deadline = Instant::now() + wait;
    let mut ticker = time::interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut last: Option<status::Progress> = None;
    while time::timeout_at(deadline, ticker.tick()).await.is_ok() && Instant::now() < deadline {
        let sample = time::timeout_at(deadline, async {
            let roster = status::read_roster(calls).await?;
            Ok::<_, CkError>(
                status::read_progress(
                    calls,
                    &roster,
                    Some(&target.fingerprint),
                    old_hub_id,
                    last.as_ref()
                        .and_then(|sample| sample.new_hub_id.as_deref()),
                    status::ProgressContext::Move,
                )
                .await,
            )
        })
        .await;
        let progress = match sample {
            Ok(Ok(progress)) => progress,
            Ok(Err(_)) => continue,
            Err(_) => break,
        };
        if !output.json_output.enabled {
            progress.render_changes(last.as_ref(), output.out)?;
        }
        if progress.complete() {
            if output.json_output.enabled {
                return progress.render(output.json_output, output.out);
            }
            let offline = progress.offline();
            if !offline.is_empty() {
                output_line(output.out, format_args!("Offline: {}", offline.join(", ")))?;
            }
            return Ok(());
        }
        last = Some(progress);
    }
    let mut last = last.unwrap_or_else(|| status::Progress::unknown(initial_roster));
    let cause = match initial_roster.main_computer() {
        Some(old) if last.waits_for_join() => old.cause(hub::MOVE_WAITS_FOR_JOIN),
        _ => causes::new(hub::MOVE_WAIT_EXPIRED),
    };
    last.causes = Some(cause.with_started(Started::YES).into());
    last.render(output.json_output, output.out)?;
    match initial_roster.main_computer() {
        // A move asks nobody to join, so this doesn't end by itself.
        Some(old) if last.waits_for_join() => output_line(
            output.err,
            format_args!(
                "The move can't finish: the new main computer doesn't know yet that your computers belong together. Nothing is lost. To go back, run: ck hub move {}",
                old.in_command(&initial_roster.computers)
            ),
        )?,
        _ => output_line(output.err, format_args!("Stopped waiting. The move carries on by itself; run `ck hub status` to see its progress."))?,
    }
    Err(CkError::RenderedExit {
        exit_code: TIMEOUT_EXIT_CODE,
    })
}

fn output_line(out: &mut impl Write, text: std::fmt::Arguments<'_>) -> Result<(), CkError> {
    writeln!(out, "{text}").map_err(|error| message(error.to_string()))
}
