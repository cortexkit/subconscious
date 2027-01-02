use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    path::PathBuf,
};

use chrono::{DateTime, Local as LocalTime, Utc};
use cortexkit_restore::plan::Plan;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{
    backup, host::Local, minimum, one_line, part_names, plan, recovery_key, run_cli, Refusal,
};

enum Action {
    List { json: bool },
    Plan { backup: String, stream: bool },
    Start { backup: Option<String> },
    Run(run_cli::Action),
    Key(recovery_key::Input),
}

/// Released programs refuse `ck restore` as long as the service doesn't offer it.
/// The tests run it as it will be. It goes together with `hidden` in the help.
const OFFERED: bool = cfg!(test) || subc_daemon::RESTORES_OFFERED;
// Account removal cannot run as one step until the account service supports it.
const CAN_REMOVE_LOST_COMPUTER: bool = false;

struct Args {
    connection: Option<PathBuf>,
    action: Action,
}

/// Dispatch from ck's built-in help and command front door, before external
/// executable lookup. Other ck commands are left alone.
/// `before_asking` readies the terminal for "Verify it's you".
pub async fn dispatch(words: &[OsString], before_asking: fn()) -> Option<i32> {
    if matches!(words, [flag] if flag == "--causes") {
        return Some(match write_stdout(super::CAUSE_LIST.as_bytes()) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        });
    }
    let mut args = words.iter().peekable();
    let mut json = false;
    let mut connection = None;
    while let Some(word) = args.next() {
        match word.to_str()? {
            "--json" => json = true,
            "--subc" => connection = Some(PathBuf::from(args.next()?)),
            "restore" => break,
            _ => return None,
        }
        args.peek()?;
    }
    words.iter().find(|word| *word == "restore")?;
    if !OFFERED {
        eprintln!("This version of CortexKit can't bring a backup back yet. Your backups stay as they are.");
        return Some(1);
    }
    let tail: Vec<_> = args.cloned().collect();
    if tail
        .iter()
        .any(|arg| matches!(arg.to_str(), Some("--help" | "-h")))
    {
        // ck prints the help of every command itself.
        return None;
    }
    let args = match parse(&tail, connection, json) {
        Ok(args) => args,
        Err(word) => {
            match word {
                Some(word) => {
                    eprintln!("ck restore can't use {word} like this. Run ck restore --help.")
                }
                None => {
                    eprintln!("Choose one restore command and its options. Run ck restore --help.")
                }
            }
            return Some(2);
        }
    };
    let planning_stream = matches!(&args.action, Action::Plan { stream: true, .. });
    let interactive = matches!(
        &args.action,
        Action::List { json: false }
            | Action::Plan { stream: false, .. }
            | Action::Start { .. }
            | Action::Run(run_cli::Action::Continue(_))
    );
    let mut recovery = recovery_key::Prompt::new(interactive);
    let outcome = match recovery.is_terminal().then(recovery_key::Interrupts::new) {
        Some(Ok(mut interrupts)) => {
            tokio::select! {
                biased;
                code = interrupts.wait() => match recovery.interrupted() {
                    Some(reason) => Err(reason),
                    None => return Some(code),
                },
                result = run(args, before_asking, &recovery) => result,
            }
        }
        signals => {
            if signals.is_some() {
                recovery.disable();
            }
            run(args, before_asking, &recovery).await
        }
    };
    match outcome {
        Ok(code) => Some(code),
        Err(error) => {
            if planning_stream {
                let mut event = json!({"schema":"ck.restore.event/v1", "seq":1, "type":"ended", "outcome":"stopped", "changed":false,
                    "causes":error.cause_rows()});
                if let Some(sentence) = error.part_sentence {
                    event["code"] = error.code.into();
                    event["sentence"] = sentence.0.into();
                }
                emit(&event).ok()?;
            } else {
                eprintln!("{error}");
            }
            Some(1)
        }
    }
}

/// An error names the word that ck restore can't use, if it is only one.
fn parse(
    tail: &[OsString],
    mut connection: Option<PathBuf>,
    mut json: bool,
) -> Result<Args, Option<String>> {
    let mut args = tail.iter().peekable();
    let (mut list, mut plan, mut stream) = (false, false, false);
    let (mut backup, mut run) = (None, None);
    let (mut key_stdin, mut without_key, mut key_run) = (false, false, None);
    while let Some(arg) = args.next() {
        let unusable = || Some(one_line(&arg.to_string_lossy()));
        let value = |word: Option<&OsString>| {
            word.and_then(|word| word.to_str())
                .filter(|word| !word.is_empty() && !word.starts_with('-'))
                .map(str::to_owned)
                .ok_or_else(unusable)
        };
        match arg.to_str().ok_or_else(unusable)? {
            "--list" if !list => list = true,
            "--plan" if !plan => plan = true,
            "--stream" if !stream => stream = true,
            "--json" if !json => json = true,
            "--backup" if backup.is_none() => backup = Some(value(args.next())?),
            "--key-stdin" if !key_stdin => key_stdin = true,
            "--without-key" if !without_key => without_key = true,
            "--run" if key_run.is_none() => key_run = Some(value(args.next())?),
            "--status" if run.is_none() => {
                let id = args.next_if(|word| !word.as_encoded_bytes().starts_with(b"-"));
                let id = id.map(|word| value(Some(word))).transpose()?;
                run = Some(run_cli::Action::Status { id, json: false });
            }
            word @ ("--continue" | "--stop" | "--undo" | "--dismiss" | "--worker")
                if run.is_none() =>
            {
                let id = value(args.next())?;
                run = Some(match word {
                    "--continue" => run_cli::Action::Continue(id),
                    "--stop" => run_cli::Action::Stop(id),
                    "--undo" => run_cli::Action::Undo(id),
                    "--dismiss" => run_cli::Action::Dismiss(id),
                    "--worker" => run_cli::Action::Worker(id),
                    _ => return Err(unusable()),
                });
            }
            "--subc" if connection.is_none() => {
                connection = Some(PathBuf::from(
                    args.next()
                        .filter(|path| !path.as_encoded_bytes().starts_with(b"-"))
                        .ok_or_else(unusable)?,
                ))
            }
            _ => return Err(unusable()),
        }
    }
    let action = if key_stdin || without_key || key_run.is_some() {
        if list || plan || stream || backup.is_some() || run.is_some() {
            return Err(None);
        }
        Action::Key(match (key_stdin, without_key, key_run) {
            (true, false, run) => recovery_key::Input::Stdin { run },
            (false, true, Some(run)) => recovery_key::Input::Without { run },
            _ => return Err(None),
        })
    } else {
        parse_restore_action(list, plan, stream, json, backup, run)?
    };
    Ok(Args { connection, action })
}

fn parse_restore_action(
    list: bool,
    plan: bool,
    stream: bool,
    json: bool,
    backup: Option<String>,
    run: Option<run_cli::Action>,
) -> Result<Action, Option<String>> {
    Ok(match (list, plan, backup, run) {
        (true, false, None, None) if !stream => Action::List { json },
        // A plan in JSON is always a stream: reading a backup takes its time.
        (false, true, Some(backup), None) => Action::Plan {
            backup,
            stream: stream || json,
        },
        (false, false, None, Some(run_cli::Action::Status { id, .. })) if !stream => {
            Action::Run(run_cli::Action::Status { id, json })
        }
        (false, false, None, Some(run)) if !json && !stream => Action::Run(run),
        (false, false, backup, None) if !json && !stream => Action::Start { backup },
        _ => return Err(None),
    })
}

#[cfg(test)]
#[test]
fn restore_undo_has_no_cli_approval_flag() {
    let parse = |words: &[&str]| {
        parse(
            &words.iter().map(OsString::from).collect::<Vec<_>>(),
            None,
            false,
        )
    };
    let args = parse(&["--undo", "rr_example"]).unwrap();
    assert!(matches!(args.action, Action::Run(run_cli::Action::Undo(run)) if run == "rr_example"));
    assert!(parse(&["--undo", "rr_example", "--yes"]).is_err());
}

#[cfg(test)]
#[test]
fn a_restore_plan_in_json_is_a_stream() {
    for (words, streams) in [
        (&["--plan", "--backup", "b"][..], false),
        (&["--plan", "--backup", "b", "--json"], true),
        (&["--plan", "--backup", "b", "--stream"], true),
        (&["--plan", "--backup", "b", "--json", "--stream"], true),
    ] {
        let words: Vec<_> = words.iter().map(OsString::from).collect();
        let args = parse(&words, None, false).unwrap();
        assert!(matches!(args.action, Action::Plan { stream, .. } if stream == streams));
    }
}

#[cfg(test)]
#[test]
fn restore_commands_named_in_advice_parse() {
    // Help is handled before this parser; the CLI test exercises that path.
    for (command, check) in [
        ("", 0),
        ("--backup backup-1", 0),
        ("--list", 1),
        ("--status", 2),
        ("--stop rr_example", 3),
        ("--continue rr_example", 4),
        ("--undo rr_example", 5),
    ] {
        let words = command
            .split_whitespace()
            .map(OsString::from)
            .collect::<Vec<_>>();
        let action = parse(&words, None, false).unwrap().action;
        assert!(
            match (check, action) {
                (0, Action::Start { .. }) | (1, Action::List { .. }) => true,
                (
                    2,
                    Action::Run(run_cli::Action::Status {
                        id: None,
                        json: false,
                    }),
                ) => true,
                (3, Action::Run(run_cli::Action::Stop(run)))
                | (4, Action::Run(run_cli::Action::Continue(run)))
                | (5, Action::Run(run_cli::Action::Undo(run))) => run == "rr_example",
                _ => false,
            },
            "{command}"
        );
    }
    let message = backup::backup_refusal("run_unknown").message;
    assert!(message.contains("ck restore --status"));
}

async fn run(
    args: Args,
    before_asking: fn(),
    recovery: &recovery_key::Prompt,
) -> Result<i32, Refusal> {
    let action = match args.action {
        Action::Key(input) => return Ok(input.send(args.connection.as_deref()).await),
        action => action,
    };
    let host = Local::connect(args.connection.as_deref()).await?;
    let ends_or_goes_on = matches!(
        action,
        Action::Run(
            run_cli::Action::Worker(_) | run_cli::Action::Stop(_) | run_cli::Action::Status { .. }
        )
    );
    if !ends_or_goes_on {
        host.refuse_if_held().await?;
    }
    if let Action::Run(action) = action {
        return run_cli::action(&host, before_asking, action, recovery).await;
    }
    let backup_recovery = Some((recovery, &host));
    let sources = backup::sources(&host, backup_recovery).await?;
    match action {
        Action::List { json: true } => emit(&json!({"computers": sources})),
        Action::List { json: false } => write_stdout(list_text(&sources).as_bytes()),
        Action::Plan { backup: id, stream } => {
            let source = selection(&sources, &id)?;
            let (inventory, facts) =
                backup::confirmed_inventory(&host, source, backup_recovery).await?;
            let (machine_id, installed) = host.installed().await?;
            let plan = plan::build(&host, &machine_id, facts, &inventory, &installed).await?;
            minimum::check(&host, &plan.plan, &installed).await?;
            if stream {
                // RawValue keeps the crate's canonical bytes inside the stream envelope.
                let bytes = plan.canonical_bytes()?;
                let digest = format!("{:x}", Sha256::digest(&bytes));
                let raw = serde_json::value::RawValue::from_string(
                    String::from_utf8(bytes).map_err(|_| output_error())?,
                )
                .map_err(|_| output_error())?;
                let mut out = io::stdout().lock();
                let event = json!({"schema":"ck.restore.event/v1", "seq":1, "type":"plan", "plan_sha256":digest});
                let mut prefix = serde_json::to_string(&event).map_err(|_| output_error())?;
                prefix.pop();
                crate::cli_output::stdout_result(writeln!(out, "{prefix},\"plan\":{raw}}}\n{{\"schema\":\"ck.restore.event/v1\",\"seq\":2,\"type\":\"ended\",\"outcome\":\"planned\",\"changed\":false}}")).map_err(|_| output_error())
            } else {
                write_stdout(plan_text(&plan, prior_undo(&host).await, &source.name).as_bytes())
            }
        }
        Action::Start { backup } => {
            let source = if let Some(id) = backup {
                selection(&sources, &id)?
            } else {
                pick(&sources)?
            };
            let (inventory, facts) =
                backup::confirmed_inventory(&host, source, backup_recovery).await?;
            if !CAN_REMOVE_LOST_COMPUTER {
                if let Some(lost) = facts.lost.as_ref().filter(|lost| lost.account_device.is_some()) {
                    return Err(Refusal {
                         message: remove_lost_first(&lost.name).into(),
                        ..Refusal::new("remove_lost_unavailable", "")
                    });
                }
            }
            let (machine_id, installed) = host.installed().await?;
            let preview = plan::build(&host, &machine_id, facts, &inventory, &installed).await?;
            minimum::check(&host, &preview.plan, &installed).await?;
            write_stdout(plan_text(&preview, prior_undo(&host).await, &source.name).as_bytes())?;
            if preview.plan.modules.is_empty() {
                write_stdout(b"There is nothing in this backup to bring back here.\n")?;
                return Ok(0);
            }
            if let Some(line) = named_backup(&preview.plan, &source.name) {
                write_stdout(line.as_bytes())?;
            }
            return run_cli::begin(&host, before_asking, preview.plan, recovery).await;
        }
        Action::Run(_) | Action::Key(_) => unreachable!("these actions don't read the backup list"),
    }.map(|()| 0)
}

async fn prior_undo(host: &Local) -> Option<u64> {
    let value = host.client.restore_status().await.ok()?;
    let status: subc_control::restore::RestoreStatusNow = serde_json::from_value(value).ok()?;
    status.facts.prior_undo_confirmed_at_ms
}

fn pick(sources: &[backup::Source]) -> Result<&backup::Source, Refusal> {
    let selection_needed = || {
        Refusal::new(
            "backup_needed",
            "No backup was chosen. Run ck restore --list, then use --backup with the backup ID.",
        )
    };
    if sources.is_empty() || !io::stdin().is_terminal() {
        return Err(selection_needed());
    }
    for (index, source) in sources.iter().enumerate() {
        crate::cli_output::println!(
            "  {}. {} — {}",
            index + 1,
            source_name(source),
            date(source.newest.made_at_ms)
        );
    }
    crate::cli_output::println!(
        "Which backup should come back? Enter its number, or press Enter to stop."
    );
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|_| selection_needed())?;
    answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| sources.get(index))
        .ok_or_else(selection_needed)
}

fn selection<'a>(sources: &'a [backup::Source], id: &str) -> Result<&'a backup::Source, Refusal> {
    let mut matches = sources
        .iter()
        .filter(|source| source.newest.manifest_id == id);
    match (matches.next(), matches.next()) {
        (Some(source), None) => Ok(source),
        _ => Err(backup::stale()),
    }
}

fn output_error() -> Refusal {
    Refusal::new(
        "output_unavailable",
        "CortexKit could not print the restore details.",
    )
}

pub(super) fn emit(json: &serde_json::Value) -> Result<(), Refusal> {
    write_stdout(format!("{json}\n").as_bytes())
}

pub(super) fn write_stdout(bytes: &[u8]) -> Result<(), Refusal> {
    crate::cli_output::stdout_result(io::stdout().lock().write_all(bytes))
        .map_err(|_| output_error())
}

pub(super) fn date(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || "unknown time".into(),
            |date| {
                date.with_timezone(&LocalTime)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            },
        )
}

/// The day and time as in the question that the service asks.
fn spoken_date(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || "an unknown day".into(),
            |date| {
                date.with_timezone(&LocalTime)
                    .format("%-d %B %Y, %H:%M")
                    .to_string()
            },
        )
}

pub(super) fn backup_day(ms: u64) -> Option<String> {
    let date = DateTime::<Utc>::from_timestamp_millis(i64::try_from(ms).ok()?)?;
    Some(
        date.with_timezone(&LocalTime)
            .format("%-d %B %Y")
            .to_string(),
    )
}

/// The name with what tells this row from another one with the same name.
fn source_name(source: &backup::Source) -> String {
    let name = one_line(&source.name);
    match (source.this_computer, source.removed) {
        (false, false) => name,
        (true, false) => format!("{name} (this computer)"),
        (false, true) => format!("{name} (removed from the backup)"),
        (true, true) => format!("{name} (this computer, removed from the backup)"),
    }
}

pub(super) fn list_text(sources: &[backup::Source]) -> String {
    if sources.is_empty() {
        return "There are no backups in this account.\n".into();
    }
    let mut text = String::from("Computers with a backup\n\n");
    for source in sources {
        let size = source.newest.download_bytes.map_or_else(
            || "size unknown".into(),
            crate::setup::presentation::rough_size,
        );
        let _ = writeln!(
            text,
            "{} — {}, {size}\n  Backup: {}",
            source_name(source),
            date(source.newest.made_at_ms),
            one_line(&source.newest.manifest_id)
        );
        if let Some(entry) = &source.account_device {
            let _ = writeln!(text, "  Account entry: {}", one_line(entry));
        }
    }
    text
}

pub(super) fn part(module: &str) -> &str {
    crate::setup::Component::module_display_name(module).unwrap_or("Another part of CortexKit")
}

/// What happens to `count` things that a part named as lost. A backup of this
/// computer itself may have an older state of them, and the part can't always tell.
fn fate(count: u64, this_computer: bool) -> &'static str {
    match (this_computer, count) {
        (false, _) => "will be deleted",
        (true, 1) => "may be newer than the backup. It goes back to how it was, or is deleted if the backup doesn't have it",
        (true, _) => "may be newer than the backup. They go back to how they were, or are deleted if the backup doesn't have them",
    }
}

fn noun(what: &str, count: u64) -> &str {
    let plural = match what {
        "fonsos" => "Fonsos",
        "chats" => "chats",
        "quick_sessions" => "quick sessions",
        "automations" => "automations",
        "profiles" | "projects" | "workspaces" | "packages" | "connections" | "permissions"
        | "answers" | "removals" | "devices" | "credentials" | "memories" | "notes" | "records"
        | "settings" | "files" => what,
        "sign_ins" => "sign-ins",
        _ => "other data",
    };
    if count != 1 {
        return plural;
    }
    match plural {
        "memories" => "memory",
        _ => plural.strip_suffix('s').unwrap_or(plural),
    }
}

/// What the lost computer is called, or nothing. Without an entry in the account the name
/// is only what the backup list says.
fn shown_name(plan: &Plan, backup_name: &str) -> String {
    let lost = plan.lost.as_ref().map_or("", |lost| lost.name.as_str());
    let name = if !plan.removes_lost_computer() && lost.is_empty() {
        backup::display_name(backup_name)
    } else {
        lost.to_owned()
    };
    one_line(&name)
}

/// The last line before the question. Nothing confirms the name in a backup, so the
/// service's own question leaves it out. Somebody with two backups of one day still has to
/// see which computer they say yes to.
pub(super) fn named_backup(plan: &Plan, backup_name: &str) -> Option<String> {
    let name = shown_name(plan, backup_name);
    (!plan.this_computer && !name.is_empty()).then(|| {
        format!(
            "\nNext, confirm that the backup of {name} from {}, comes back onto this computer.\n",
            spoken_date(plan.backup.made_at_ms)
        )
    })
}

fn remove_lost_first(name: &str) -> String {
    let name = backup::display_name(name);
    if name.is_empty() || name.starts_with('-') {
        let shown = if name.is_empty() {
            "The old computer"
        } else {
            &name
        };
        return format!("{shown} is still in your account. Remove it before you start: in Alfonso under Computers, or with `ck account devices remove` using its key ID from `ck account devices list`.");
    }
    // PowerShell doubles apostrophes inside a literal. POSIX shells escape one between literals.
    let argument = if cfg!(windows) {
        name.replace('\'', "''")
    } else {
        name.replace('\'', "'\\''")
    };
    format!("{name} is still in your account. Remove it before you start: in Alfonso under Computers, or with `ck account devices remove '{argument}'`.")
}

#[cfg(test)]
#[test]
fn restore_removal_instruction_quotes_the_name_as_one_shell_argument() {
    let text = remove_lost_first("Sloe's $(clock)");
    let command = if cfg!(windows) {
        "`ck account devices remove 'Sloe''s $(clock)'`"
    } else {
        r"`ck account devices remove 'Sloe'\''s $(clock)'`"
    };
    assert!(text.contains(command), "{text}");
    assert!(remove_lost_first("--help").contains("using its key ID"));
}

pub(super) fn plan_text(
    preview: &plan::Preview,
    prior_undo: Option<u64>,
    backup_name: &str,
) -> String {
    let plan = &preview.plan;
    let name = shown_name(plan, backup_name);
    let when = spoken_date(plan.backup.made_at_ms);
    let heading = if plan.this_computer {
        format!("Bring back this computer from its backup of {when}")
    } else if name.is_empty() {
        format!("Bring back the backup of {when}, onto this computer")
    } else {
        format!("Bring back the backup of {name} from {when}, onto this computer")
    };
    let mut text = format!("{heading}\nNothing has changed.\n");
    let _ = writeln!(text, "{}", subc_control::restore::SET_ASIDE_NOTICE);
    if let Some(ms) = prior_undo {
        let day = i64::try_from(ms)
            .ok()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map_or_else(
                || "an unknown day".into(),
                |date| date.with_timezone(&LocalTime).format("%-d %B").to_string(),
            );
        let _ = writeln!(text, "{}", subc_control::restore::prior_undo_notice(&day));
    }
    if plan.removes_lost_computer() {
        if CAN_REMOVE_LOST_COMPUTER {
            let _ = writeln!(
                text,
                "{} leaves your account and can't read new backups.",
                if name.is_empty() {
                    "The old computer"
                } else {
                    &name
                },
            );
        } else {
            let _ = writeln!(text, "{}", remove_lost_first(&name));
        }
    } else if !plan.this_computer && !name.is_empty() {
        let _ = writeln!(text, "{name} isn't in your account any more.");
    } else if !plan.this_computer {
        text.push_str("Nobody knows which computer of your account this backup is from. Nothing leaves your account; you can remove the old computer under Computers.\n");
    } else {
        text.push_str("No computer will leave your account.\n");
    }
    if !plan.modules.is_empty() {
        text.push_str("\nWhat comes back\n");
    }
    for row in &plan.modules {
        let _ = writeln!(text, "  {}", part(&row.module));
        if let Some(sentence) = row
            .extra
            .get("warning")
            .and_then(|warning| warning["sentence"].as_str())
        {
            let _ = writeln!(text, "    {sentence}");
        }
        for count in &row.comes_back {
            let _ = writeln!(
                text,
                "    {}",
                subc_control::restore::returning_count(
                    count.what.as_str(),
                    count.count,
                    count
                        .extra
                        .get("unreadable")
                        .and_then(serde_json::Value::as_u64)
                )
            );
        }
        if row.replaces == cortexkit_restore::manifest::Replaces::Entries {
            text.push_str("    What the backup doesn't have stays as it is.\n");
        }
    }
    let unknown = part_names(preview.unknown.iter().map(String::as_str));
    match preview.unknown.len() {
        0 => (),
        1 => {
            let _ = writeln!(text, "\nCortexKit doesn't know how much room {unknown} needs. If there isn't enough, that part stays as it is, and the others go on.");
        }
        _ => {
            let _ = writeln!(
                text,
                "\nCortexKit doesn't know yet how much room these parts need: {unknown}."
            );
        }
    }
    if plan.space.iter().any(|row| row.at_least == Some(true)) && preview.unknown.is_empty() {
        text.push_str("\nCortexKit doesn't know how much room the total download needs.\n");
    }
    if plan.modules.iter().any(|row| !row.lost_here.is_empty()) {
        text.push_str("\nWhat changes on this computer\n");
        // Several parts can report the same item, with different sets of names.
        let mut kinds = BTreeMap::<&str, (BTreeMap<&str, &str>, u64)>::new();
        let mut order = Vec::new();
        for (row, lost) in plan
            .modules
            .iter()
            .flat_map(|row| row.lost_here.iter().map(move |lost| (row, lost)))
        {
            if lost.what.as_str() == "unreadable" {
                let _ = writeln!(text, "  What's in {} here can't be read. It's kept for 30 days, and the backup takes its place.", part(&row.module));
                continue;
            }
            let (ids, unnamed) = kinds.entry(lost.what.as_str()).or_insert_with(|| {
                order.push(lost.what.as_str());
                Default::default()
            });
            for (index, id) in lost.ids.iter().enumerate() {
                let name = lost
                    .names
                    .as_ref()
                    .map_or("", |names| names[index].as_str());
                let stored = ids.entry(id.as_str()).or_default();
                if stored.is_empty() {
                    *stored = name;
                }
            }
            *unnamed += lost
                .count
                .unwrap_or_default()
                .saturating_sub(lost.ids.len() as u64);
        }
        for kind in order {
            let (ids, unnamed) = &kinds[kind];
            let count = ids.len() as u64 + unnamed;
            let names: Vec<_> = ids.values().filter(|name| !name.is_empty()).collect();
            if names.is_empty() {
                let _ = writeln!(
                    text,
                    "  {count} {} {}.",
                    noun(kind, count),
                    fate(count, plan.this_computer)
                );
            } else {
                let demonstrative = if count == 1 { "This" } else { "These" };
                let _ = writeln!(
                    text,
                    "  {demonstrative} {} {}:",
                    noun(kind, count),
                    fate(count, plan.this_computer)
                );
                let more = count - names.len() as u64;
                for name in names {
                    let _ = writeln!(text, "    {}", one_line(name));
                }
                if more > 0 {
                    let _ = writeln!(text, "    and {more} more");
                }
            }
        }
    }
    if plan.settings.is_none() {
        text.push_str("\nYour settings stay as they are.\n");
    }
    if !plan.left_out.is_empty() {
        text.push_str("\nWhat doesn't come back\n");
        for row in &plan.left_out {
            let why = match row.code.as_str() {
                "not_installed" => "isn't installed here",
                "this_computer_only" => "has data that can only go back onto its original computer",
                "restore_dependency_cycle" => {
                    "can't be brought back in the order its release asks for"
                }
                "data_on_other_disk" => "keeps its data as it is because it uses another disk",
                _ => "isn't included in this restore",
            };
            let _ = writeln!(text, "  {} {why}.", part(&row.module));
        }
    }
    text.push_str("\nWhile the backup comes back, you can't chat on this computer.\n");
    text
}
