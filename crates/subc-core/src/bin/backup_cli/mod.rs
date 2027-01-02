//! `ck backup`: see, turn on and pause the cloud backup of this computer, also on one
//! without a screen.
//!
//! Everything it says about the backup comes from Backup and Restore. `ck` decides
//! nothing about accounts, keys or credit: it only names the step that the module's
//! state asks for.

mod now;
mod screen;
mod service;
mod state;
mod turn_on;
mod words;

use std::{ffi::OsString, path::Path};

use serde_json::json;

use self::{service::Service, state::Standing};
use super::{ckni::JsonForm, CkError, Command, JsonOutput};

/// As the backup service counts it.
const GIGABYTE: u64 = 1_000_000_000;
/// The most that the service allows at the start, and what somebody gets who names none.
const DEFAULT_LIMIT_GB: u64 = 50;

pub(super) const HELP: &str = "ck backup — see, turn on or pause the cloud backup of this computer

usage:
  ck [--json] backup
  ck backup on [--limit <GB>] [--yes]
  ck backup off
  ck backup now

  With no command, ck backup says whether backup is on, when the last backup was made,
  how much of the limit is used, and what to do next.
  on turns backup on, or goes on with a paused one. If your account already has backups,
  it asks your other computers to let this one in. It says first what happens, and asks.
  --limit sets how much the backups can take, from 1 to 50 GB (50 if you leave it out).
  --yes answers the question beforehand, for example in a script.
  off pauses backup. The backups made so far stay, and nothing is deleted.
  now makes a backup at once and shows how far it is.";

pub(super) enum Action {
    Status,
    On { limit_gb: Option<u64>, yes: bool },
    Off,
    Now,
}

impl Action {
    /// Whether "Verify it's you" can come up for it.
    pub(super) fn may_ask(&self) -> bool {
        matches!(self, Self::On { .. })
    }

    pub(super) fn json_form(&self) -> JsonForm {
        match self {
            Self::Status => JsonForm::Schema("ck.backup/v1"),
            Self::On { .. } => JsonForm::None("backup on"),
            Self::Off => JsonForm::None("backup off"),
            Self::Now => JsonForm::None("backup now"),
        }
    }
}

pub(super) fn parse(tail: &[OsString]) -> Result<Command, CkError> {
    let words: Vec<_> = tail
        .iter()
        .map(|word| word.to_string_lossy())
        .filter(|word| word != "--verbose")
        .collect();
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    if words
        .iter()
        .any(|word| matches!(*word, "help" | "--help" | "-h"))
    {
        return Ok(Command::Help(HELP.into()));
    }
    let action = match words.as_slice() {
        [] => Action::Status,
        ["on", options @ ..] => on(options)?,
        ["off"] => Action::Off,
        ["now"] => Action::Now,
        [verb @ ("off" | "now"), ..] => {
            return Err(usage(format_args!("ck backup {verb} takes nothing more")))
        }
        [verb, ..] => return Err(usage(format_args!("unknown command 'backup {verb}'"))),
    };
    Ok(Command::Backup(action))
}

fn on(mut options: &[&str]) -> Result<Action, CkError> {
    let (mut limit_gb, mut yes) = (None, false);
    loop {
        options = match options {
            [] => return Ok(Action::On { limit_gb, yes }),
            ["--yes", rest @ ..] => {
                yes = true;
                rest
            }
            ["--limit", limit, rest @ ..] => {
                let limit = limit
                    .parse()
                    .ok()
                    .filter(|limit| (1..=DEFAULT_LIMIT_GB).contains(limit))
                    .ok_or_else(|| {
                        usage(format_args!(
                            "--limit takes a whole number of GB from 1 to {DEFAULT_LIMIT_GB}"
                        ))
                    })?;
                limit_gb = Some(limit);
                rest
            }
            _ => {
                return Err(usage(format_args!(
                    "ck backup on takes --limit <GB> and --yes"
                )))
            }
        };
    }
}

fn usage(why: std::fmt::Arguments<'_>) -> CkError {
    CkError::Usage(format!("{why}. Run ck backup --help."))
}

pub(super) async fn run(
    action: Action,
    subc: Option<&Path>,
    output: JsonOutput,
    ckni: bool,
) -> Result<(), CkError> {
    let service = Service::reach(subc).await?;
    match action {
        Action::Status => {
            let overview = service.overview().await?;
            if output.enabled {
                return output.print(&overview.json());
            }
            println!("{}", overview.told().text());
            Ok(())
        }
        Action::On { limit_gb, yes } => {
            let wish = turn_on::Wish {
                limit_gb,
                yes,
                ckni,
            };
            turn_on::run(&service, &wish).await
        }
        Action::Off => off(&service).await,
        Action::Now => now::run(&service, ckni).await,
    }
}

async fn off(service: &Service) -> Result<(), CkError> {
    let overview = service.overview().await?;
    match overview.standing() {
        Standing::On => {
            service.change("backup.pause", json!({})).await?;
            println!("Backup is paused.");
        }
        Standing::Paused => println!("Backup is paused already."),
        Standing::WaitingForPerson | Standing::SettingUp => {
            return Err(CkError::Message(
                "Backup is still being turned on, so there is nothing to pause yet. To see how it goes, run: ck backup".into(),
            ))
        }
        _ => {
            println!("Backup isn't on here, so there is nothing to pause.");
            return Ok(());
        }
    }
    println!("The backups made so far stay, and nothing is deleted.\nTo go on, run: ck backup on");
    Ok(())
}
