//! `ck machine`: which of two computers counts after CortexKit was copied, and
//! the id under which every module knows this installation.

mod decide;
mod id;
mod problem;
mod running;
pub(super) mod stream;
mod terminal;
#[cfg(test)]
mod tests;
mod view;

use std::{ffi::OsString, path::Path, time::Duration};

use serde_json::{json, Value};
use subc_control::machine::MachineStatusReply;
use subc_core::machine::Held;

use self::{
    decide::{Choice, Outcome, Seen, Service as _, TAKEN_BACK},
    problem::Problem,
    running::{InstalledVault, Running},
    terminal::Terminal,
};
use super::{ckni::JsonForm, CkClient, CkError, Command, JsonOutput};
pub(super) use problem::held_refusal;

/// How long the line above the health may take.
const LOOK: Duration = Duration::from_secs(2);

pub(super) const HELP: &str =
    "ck machine — which computer counts after CortexKit was copied, and this computer's id

usage:
  ck [--json] machine
  ck machine replaces-old
  ck machine use-again
  ck machine keep-both
  ck [--json] machine undecide
  ck [--json] machine show
  ck [--json] machine adopt <id> [--force]

  With no command, ck machine says whether this CortexKit was copied from another
  computer, or whether another computer took this one's place, and what you can do.
  replaces-old lets this computer replace the old one. use-again takes the place
  back after another computer replaced this one. Both ask whether it's you, check
  that your saved keys open here, and then start CortexKit's parts. Run the same
  command again if it was cut off.
  undecide takes back a choice that isn't finished.
  show prints the id stored in <data home>/cortexkit/machine-id and the id the
  running service serves, and says when they differ.
  adopt replaces the stored id with <id> (32 lowercase hex characters), for
  restoring a machine's identity. It takes effect at the next service start, and
  every module on this machine then reports the new id. It refuses while the
  service is running unless --force is given; even then the running service keeps
  serving its current id until it restarts.";

pub(super) enum Action {
    Status,
    Decide { choice: Choice, seen: Seen },
    KeepBoth,
    Undecide,
    Show,
    Adopt { id: String, force: bool },
}

impl Action {
    /// Whether the service may ask "Verify it's you" for it.
    pub(super) fn may_ask(&self) -> bool {
        matches!(self, Self::Decide { .. })
    }

    pub(super) fn json_form(&self) -> JsonForm {
        match self {
            Self::Status | Self::Undecide => JsonForm::Schema("ck.machine.status/v1"),
            Self::Show => JsonForm::Schema("ck.machine.show/v1"),
            Self::Adopt { .. } => JsonForm::Schema("ck.machine.adopt/v1"),
            Self::Decide {
                choice: Choice::ReplacesOld,
                ..
            } => JsonForm::None("machine replaces-old"),
            Self::Decide {
                choice: Choice::UseAgain,
                ..
            } => JsonForm::None("machine use-again"),
            Self::KeepBoth => JsonForm::None("machine keep-both"),
        }
    }
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    // A help request anywhere is a help request, so `ck machine adopt --help`
    // explains itself instead of adopting.
    if tail
        .iter()
        .any(|arg| arg == "-h" || arg == "--help" || arg == "help")
    {
        return Ok(Command::Help(HELP.into()));
    }
    let words = tail
        .iter()
        .filter(|arg| arg.as_os_str() != "--verbose")
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let Some((verb, rest)) = words.split_first() else {
        return Ok(Command::Machine(Action::Status));
    };
    let alone = |action| {
        if rest.is_empty() {
            Ok(action)
        } else {
            Err(usage(format_args!("ck machine {verb} takes nothing more")))
        }
    };
    let action = match verb.as_str() {
        "show" => alone(Action::Show)?,
        "undecide" => alone(Action::Undecide)?,
        "keep-both" => alone(Action::KeepBoth)?,
        "replaces-old" | "use-again" => Action::Decide {
            choice: if verb == "use-again" {
                Choice::UseAgain
            } else {
                Choice::ReplacesOld
            },
            seen: seen(rest).ok_or_else(|| {
                usage(format_args!(
                    "ck machine {verb} takes --from copied, or --from replaced --replaced-at <ms>"
                ))
            })?,
        },
        "adopt" => {
            let force = rest.iter().any(|arg| arg == "--force");
            let operands = rest
                .iter()
                .filter(|arg| arg.as_str() != "--force")
                .collect::<Vec<_>>();
            match operands.as_slice() {
                [id] if !id.starts_with('-') => Action::Adopt {
                    id: (*id).clone(),
                    force,
                },
                [] => return Err(usage(format_args!("ck machine adopt needs a machine id"))),
                _ => {
                    return Err(usage(format_args!(
                        "ck machine adopt takes one machine id and optionally --force"
                    )))
                }
            }
        }
        _ => return Err(usage(format_args!("unknown verb 'machine {verb}'"))),
    };
    Ok(Command::Machine(action))
}

fn usage(why: std::fmt::Arguments<'_>) -> CkError {
    CkError::Usage(format!("{why}\n\n{HELP}"))
}

/// `--from <state>` and, with `replaced`, `--replaced-at <ms>`.
fn seen(flags: &[String]) -> Option<Seen> {
    let mut seen = Seen::default();
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        let value = flags.next()?;
        match flag.as_str() {
            "--from" if seen.state.is_none() && ["copied", "replaced"].contains(&&**value) => {
                seen.state = Some(value.clone());
            }
            "--replaced-at" if seen.replaced_at.is_none() => {
                seen.replaced_at = Some(value.parse().ok()?);
            }
            _ => return None,
        }
    }
    let complete = match seen.state.as_deref() {
        Some("replaced") => seen.replaced_at.is_some(),
        _ => seen.replaced_at.is_none(),
    };
    complete.then_some(seen)
}

pub(super) async fn run(
    action: Action,
    subc: Option<&Path>,
    output: JsonOutput,
    ckni: bool,
) -> Result<(), CkError> {
    match action {
        Action::Show => id::show(subc, output).await,
        Action::Adopt { id, force } => id::adopt(subc, &id, force, output).await,
        Action::Status => {
            let status = Running::reach(subc).await?.status().await?;
            print_status(&status, output)
        }
        Action::Undecide => undecide(subc, output).await,
        Action::KeepBoth | Action::Decide { .. } if output.enabled => Err(CkError::Usage(
            "ck machine replaces-old and use-again need --stream with --json; keep-both has no JSON form".into(),
        )),
        Action::KeepBoth => Err(keep_both_not_yet().into()),
        Action::Decide { seen, .. } => {
            let outcome = decide::decide(
                &seen,
                &mut Running::reach(subc).await?,
                &mut InstalledVault,
                &mut Terminal {
                    asks: terminal::has_a_person(ckni),
                },
            )
            .await;
            tell(outcome)
        }
    }
}

fn status_json(status: &MachineStatusReply) -> Result<Value, CkError> {
    let mut value = serde_json::to_value(status)?;
    value["choices"] = json!(view::choices(&status.state));
    value["can"] = json!(view::CAN);
    if status.state.needs_sign_in() {
        value["next"] = json!(["sign_in", "undecide"]);
    }
    Ok(value)
}

fn print_status(status: &MachineStatusReply, output: JsonOutput) -> Result<(), CkError> {
    if output.enabled {
        return output.print(&status_json(status)?);
    }
    println!("{}", view::text(status));
    Ok(())
}

async fn undecide(subc: Option<&Path>, output: JsonOutput) -> Result<(), CkError> {
    let mut service = Running::reach(subc).await?;
    let before = service.status().await?;
    // It changes nothing where no choice waits.
    service.drop_decision().await?;
    let status = service.status().await?;
    if !output.enabled && Held::from_state(&status.state).is_some() {
        println!(
            "{}\n",
            if before.pending.is_some() {
                "Your choice is taken back. Nothing else was changed."
            } else {
                "There was no choice to take back. Nothing was changed."
            }
        );
    }
    print_status(&status, output)
}

fn keep_both_not_yet() -> Problem {
    Problem::new(
        subc_core::causes::machine::KEEP_BOTH_NOT_YET,
        "This CortexKit can't do that yet. Nothing was changed. You can leave this computer as it is: nothing of CortexKit runs here, and the other computer goes on as before. An update brings it: ck upgrade",
    )
}

/// What the person reads at the end.
fn tell(outcome: Outcome) -> Result<(), CkError> {
    match outcome {
        Outcome::Counts { modules } => {
            println!("{}\n", view::COUNTS);
            println!("{}", modules.human(false));
            match modules.exit {
                0 => Ok(()),
                exit => Err(CkError::RenderedExit {
                    exit_code: exit.into(),
                }),
            }
        }
        Outcome::SignIn { modules } => {
            println!("{}\n", view::READY_FOR_SIGN_IN);
            println!("{}", modules.human(false));
            println!("\n{}", view::FINISH_SIGN_IN);
            Ok(())
        }
        Outcome::Refused(problem) | Outcome::Waits(problem) => Err(problem.into()),
        Outcome::TakenBack { reason } => Err(CkError::Message(format!(
            "{} {TAKEN_BACK}",
            decide::closed_because(&reason)
        ))),
        Outcome::Interrupted { go_on } => {
            eprintln!("Your choice stays. To go on: {go_on}");
            Err(CkError::RenderedExit { exit_code: 130 })
        }
    }
}

/// Says as the first line that nothing runs here, and names `ck machine`. Returns
/// whether it did.
pub(super) fn say_first(modules: &[Value]) -> bool {
    let held = Held::in_list(modules);
    if let Some(held) = held {
        println!("{}", held.line());
    }
    held.is_some()
}

/// [`say_first`] for a command that another program carries out, such as `ck auth`: it
/// can't know why no module answers it. Only a person at a terminal reads the line, so
/// a script doesn't wait for it.
pub(super) async fn say_before_another_program(subc: Option<&Path>) {
    use std::io::IsTerminal as _;
    if !std::io::stderr().is_terminal() {
        return;
    }
    // Before the sign-in, the commands of the vault and of the account do work.
    if let Some(held @ (Held::Copied | Held::Replaced)) = subc_core::machine::look(subc).await {
        eprintln!("{}\n", held.line());
    }
}

/// [`say_first`] above the health of all modules. The service doesn't name the
/// reason in its health rows, so this asks it, unless every module is well.
pub(super) async fn say_above_health(client: &mut CkClient, rows: &[Value]) {
    if let Some(held) = held_with_health(client, rows).await {
        println!("{}", held.line());
    }
}

async fn held_with_health(client: &mut CkClient, rows: &[Value]) -> Option<Held> {
    if rows.iter().all(|row| row["status"] == "ok") {
        return None;
    }
    held(client).await
}

/// Whether the service starts nothing on this computer, over an open connection.
pub(super) async fn held(client: &mut CkClient) -> Option<Held> {
    let request = subc_control::machine::MachineStatusRequest::new();
    let status = client.rpc_value_with_timeout(request, LOOK).await.ok()?;
    Held::from_state(&serde_json::from_value(status["state"].clone()).ok()?)
}

/// The same for a table that scripts read: it stands beside the table, because its
/// first line has to stay the header.
pub(super) fn say_beside_table(modules: &[Value]) {
    if let Some(held) = Held::in_list(modules) {
        eprintln!("{}", held.line());
    }
}

pub(super) async fn say_beside_health(client: &mut CkClient, rows: &[Value]) {
    if let Some(held) = held_with_health(client, rows).await {
        eprintln!("{}", held.line());
    }
}

/// Refuses a command that can't do its work while nothing may run here.
pub(super) async fn refuse_if_held(subc: Option<&Path>) -> Result<(), CkError> {
    match subc_core::machine::look(subc).await {
        Some(held) => Err(held_refusal(held)),
        None => Ok(()),
    }
}
