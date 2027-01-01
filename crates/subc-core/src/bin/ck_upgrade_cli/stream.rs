//! `ck upgrade --stream`, `--follow` and `--last`: an update that runs as a
//! process of its own, and how to watch it from anywhere.

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use subc_core::setup::{
    self,
    update_run::{self, Begin, Refusal, UpdateRun},
};
use subc_daemon::update_runs;

use super::{
    super::{ckni::JsonOutput, running_executable},
    Applying, CkError, Options, Report,
};

const STREAM: &str = "--stream";
const FOLLOW: &str = "--follow";
const STOP: &str = "--stop";
/// The flag of the process that `--stream` starts, followed by its token.
const WORKER: &str = "--stream-worker";
const PARENT_WINDOW: &str = "--parent-window";

/// What a streamed command was asked for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Start {
        plan: String,
        backup: bool,
    },
    Follow(String),
    Work {
        plan: String,
        backup: bool,
        token: String,
    },
    Unattended {
        plan: String,
        id: String,
        by: String,
        issued_at_ms: String,
        previous: Option<String>,
    },
}

/// Start the run of this process, unless another one goes on. `None` means that
/// the update has to do without its file, for example because there is no
/// installation yet.
pub(super) fn begin() -> Option<Begin> {
    let install = setup::current_install()?;
    UpdateRun::begin_stoppable(&install)
        .map_err(|error| tracing::debug!(%error, "this update can't be followed"))
        .ok()
}

/// Route before help and the ordinary parser, so that bad arguments get JSON
/// lines as well.
pub(in super::super) async fn invocation(argv: &[OsString], ckni: bool) -> Option<i32> {
    let mut args = argv.get(1..)?.to_vec();
    // It may stand anywhere, as for every other command.
    let subc = args
        .iter()
        .position(|arg| arg == "--subc")
        .filter(|at| at + 1 < args.len())
        .map(|at| PathBuf::from(args.drain(at..at + 2).nth(1).expect("the path of --subc")));
    let verb = args
        .iter()
        .position(|arg| !arg.to_string_lossy().starts_with('-'))?;
    if args[verb] != "upgrade" {
        return None;
    }
    let tail = &args[verb + 1..];
    if tail.iter().any(|arg| arg == "--help" || arg == "-h") {
        return None;
    }
    if tail.iter().any(|arg| arg == STOP) {
        return Some(stop(&args[..verb], tail).await);
    }
    if !tail.iter().any(|arg| {
        [STREAM, FOLLOW, WORKER, update_runs::UNATTENDED_WORKER]
            .iter()
            .any(|flag| arg == flag)
    }) {
        return None;
    }
    let mut out = io::stdout();
    let mut refuse = |refusal, detail: Option<&str>| {
        let plan = value(tail, "--plan").filter(|plan| is_digest(plan));
        update_run::refuse(&mut out, plan.as_deref(), refusal, detail)
    };
    if ckni {
        return Some(refuse(Refusal::Ckni, None));
    }
    // Flags before the command, such as --json, don't go with a stream.
    let Some(request) = (verb == 0).then(|| parse(tail)).flatten() else {
        // The lines on stdout are for a program. A person who typed this gets
        // the way to the help.
        let command = if tail.iter().any(|arg| arg == FOLLOW) {
            FOLLOW
        } else {
            STREAM
        };
        let typed: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        eprintln!(
            "`ck {}` isn't complete or has something that doesn't belong there. See `ck upgrade {command} --help`.",
            typed.join(" ")
        );
        return Some(refuse(Refusal::BadArgs, None));
    };
    let Some(install) = setup::current_install() else {
        return Some(refuse(Refusal::NotInstalled, None));
    };
    let follow = |id: &str| {
        update_run::follow(&install, id, &mut io::stdout())
            .map_err(|error| tracing::debug!(%error, "could not follow the run"))
            .ok()
            .flatten()
    };
    Some(match request {
        Request::Follow(id) => follow(&id).unwrap_or_else(|| refuse(Refusal::RunNotFound, None)),
        Request::Start { plan, backup } => {
            if let Some(old) = setup::macos_too_old() {
                return Some(refuse(Refusal::MacosTooOld(old), None));
            }
            let started = running_executable()
                .map_err(|error| error.to_string())
                .and_then(|ck| {
                    let args = worker_args(subc.as_deref(), &plan, backup);
                    update_run::start_worker(&install, &ck, &args)
                });
            match started {
                Ok(started) => {
                    started.introduce(&mut io::stdout());
                    follow(&started.run_id).unwrap_or(1)
                }
                Err(error) => refuse(Refusal::NotStarted, Some(&error)),
            }
        }
        Request::Work {
            plan,
            backup,
            token,
        } => {
            let Some(run) = update_run::answer_starter(&install, &token) else {
                return Some(0);
            };
            work(subc.as_deref(), &plan, backup, run, false).await
        }
        Request::Unattended {
            plan,
            id,
            by,
            issued_at_ms,
            previous,
        } => {
            let run = UpdateRun::begin_unattended(&install, &id, previous.as_deref());
            let Ok(Some(run)) = run else { return Some(2) };
            if !run.start_unattended(&plan, &by, &issued_at_ms) {
                return Some(2);
            }
            work(subc.as_deref(), &plan, true, run, true).await
        }
    })
}

fn stop_id<'a>(prefix: &[OsString], tail: &'a [OsString]) -> Option<(&'a str, bool)> {
    let mut json = false;
    for arg in prefix {
        if arg != "--json" || json {
            return None;
        }
        json = true;
    }
    let mut id = None;
    let mut tail = tail.iter();
    while let Some(arg) = tail.next() {
        match arg.to_str()? {
            "--json" if !json => json = true,
            STOP if id.is_none() => id = Some(tail.next()?.to_str()?),
            _ => return None,
        }
    }
    Some((id.filter(|id| update_runs::is_run_id(id))?, json))
}

async fn stop(prefix: &[OsString], tail: &[OsString]) -> i32 {
    let Some((id, json)) = stop_id(prefix, tail) else {
        let given = prefix
            .iter()
            .chain(tail)
            .filter(|arg| *arg != STOP && *arg != "--json")
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let sentence = format!(
            "Use ck upgrade --stop <run id> to stop one running update{}. See ck upgrade --stop --help.",
            if given.is_empty() {
                String::new()
            } else {
                format!(", not `{given}`")
            }
        );
        if prefix.iter().chain(tail).any(|arg| arg == "--json") {
            println!(
                "{}",
                serde_json::json!({"stopped": false, "code": "bad_args", "sentence": sentence})
            );
        } else {
            eprintln!("{sentence}");
        }
        return 2;
    };
    let id = id.to_owned();
    match tokio::task::spawn_blocking(move || {
        update_run::stop_run(
            setup::current_install().as_deref(),
            &id,
            json,
            &mut io::stdout(),
        )
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|result| result)
    {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Could not stop the update: {error}");
            2
        }
    }
}

/// Run the reviewed update with a backup in a process of its own, as `--stream`
/// does, and write its lines to `out`. Setup calls this for an installation that
/// is too old for it. Ending setup doesn't end the update.
pub(in super::super) fn run_reviewed(
    executable: &Path,
    subc: Option<&Path>,
    plan: &str,
    out: &mut impl io::Write,
) -> Result<i32, String> {
    let install = setup::current_install().ok_or("CortexKit isn't installed")?;
    let started = update_run::start_worker(&install, executable, &worker_args(subc, plan, true))?;
    if started.running.is_some() {
        // Another update goes on. Its lines belong to whoever started it.
        started.introduce(out);
        return Ok(2);
    }
    let code = update_run::follow(&install, &started.run_id, out)?
        .ok_or("the update ended without saying anything")?;
    if code == 0 {
        // Setup goes on with the same installation. If the update takes even
        // longer, setup finds its lock taken and says so.
        if let Err(error) = update_run::wait_until_gone(&install, &started.run_id) {
            setup::presentation::log(error);
        }
    }
    Ok(code)
}

fn worker_args(subc: Option<&Path>, plan: &str, backup: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    if let Some(subc) = subc {
        args.extend(["--subc".into(), subc.into()]);
    }
    let backup = if backup { "--backup" } else { "--no-backup" };
    args.extend(["upgrade", "--plan", plan, backup, WORKER].map(OsString::from));
    args
}

/// The run itself. Nobody reads its output or waits for it.
async fn work(
    subc: Option<&Path>,
    plan: &str,
    backup: bool,
    run: UpdateRun,
    unattended: bool,
) -> i32 {
    // The update replaces this program's file, so find it while it is there.
    let executable = match running_executable() {
        Ok(executable) => executable,
        Err(error) => {
            tracing::debug!(%error, "the update has no program");
            return 1;
        }
    };
    let log = run.clone();
    let _log = setup::presentation::listen(std::sync::Arc::new(move |event| {
        // What the installer says on its way is technical, or meant for a
        // terminal.
        use setup::presentation::SetupEvent;
        if let SetupEvent::Log { line }
        | SetupEvent::Notice { line }
        | SetupEvent::SummaryNote { line } = event
        {
            log.log(&line);
        }
    }));
    let options = Options {
        check: false,
        changes: false,
        verbose: false,
        dry_run: false,
        backup: Some(backup),
        json: true,
    };
    let applying = Applying {
        run: Some(&run),
        approved: Some(plan),
        look_before_vault: false,
        unattended,
    };
    let result = super::apply(&executable, subc, options, &mut Report::default(), applying).await;
    if let Err(error) = &result {
        run.log(&error.to_string());
    }
    result.err().map_or(0, |error| error.exit_code())
}

fn value(tail: &[OsString], flag: &str) -> Option<String> {
    let at = tail.iter().position(|arg| arg == flag)?;
    Some(tail.get(at + 1)?.to_str()?.to_owned())
}

fn is_digest(text: &str) -> bool {
    text.len() == 64 && lower_hex(text)
}

fn lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse(tail: &[OsString]) -> Option<Request> {
    if let [plan_flag, plan, backup, worker, id, by, issued, previous] = tail {
        if plan_flag == "--plan" && backup == "--backup" && worker == update_runs::UNATTENDED_WORKER
        {
            let previous = previous.to_str()?;
            let previous = if previous == "-" {
                None
            } else if update_runs::is_run_id(previous) {
                Some(previous.to_owned())
            } else {
                return None;
            };
            let issued = issued.to_str()?;
            issued.parse::<u64>().ok()?;
            return Some(Request::Unattended {
                plan: plan.to_str().filter(|plan| is_digest(plan))?.to_owned(),
                id: id
                    .to_str()
                    .filter(|id| update_runs::is_run_id(id))?
                    .to_owned(),
                by: by
                    .to_str()
                    .filter(|by| by.len() == 32 && lower_hex(by))?
                    .to_owned(),
                issued_at_ms: issued.to_owned(),
                previous,
            });
        }
    }
    if let [flag, id] = tail {
        if flag == FOLLOW {
            let id = id.to_str().filter(|id| update_runs::is_run_id(id))?;
            return Some(Request::Follow(id.into()));
        }
    }
    let (mut stream, mut plan, mut backup, mut window, mut token) =
        (false, None, None, false, None);
    let mut tail = tail.iter();
    while let Some(arg) = tail.next() {
        match arg.to_str()? {
            STREAM if !stream => stream = true,
            "--plan" if plan.is_none() => {
                plan = Some(tail.next()?.to_str().filter(|plan| is_digest(plan))?);
            }
            "--backup" if backup.is_none() => backup = Some(true),
            "--no-backup" if backup.is_none() => backup = Some(false),
            // The service shows "Verify it's you", and it can't be told about a
            // window. The flag is accepted for the day when it can.
            PARENT_WINDOW if !window => {
                super::super::ck_setup_cli::parent_window_value(tail.next()?)?;
                window = true;
            }
            WORKER if token.is_none() => {
                let plain = |byte: u8| byte.is_ascii_hexdigit() || byte == b'-';
                token = Some(tail.next()?.to_str().filter(|token| {
                    !token.is_empty() && token.len() <= 64 && token.bytes().all(plain)
                })?);
            }
            _ => return None,
        }
    }
    // The run asks nothing, so both answers have to be there.
    let (plan, backup) = (plan?.to_owned(), backup?);
    match token {
        None if stream => Some(Request::Start { plan, backup }),
        Some(token) if !stream && !window => Some(Request::Work {
            plan,
            backup,
            token: token.into(),
        }),
        _ => None,
    }
}

/// `ck upgrade --last`: the newest run, whoever started it.
pub(in super::super) fn last(output: JsonOutput, verbose: bool) -> Result<(), CkError> {
    let read = |error: String| CkError::Message(format!("could not read the last update: {error}"));
    let install = setup::current_install();
    let (run, app) = match &install {
        Some(install) => (
            update_runs::newest(install)
                .map_err(read)?
                .map(|seen| seen.run),
            setup::waiting_app::current_result(install),
        ),
        None => (None, None),
    };
    if output.enabled {
        let run = run
            .map(|run| update_runs::sorted(&run))
            .transpose()
            .map_err(|error| read(error.to_string()))?;
        println!("{}", update_run::last_answer(run, app));
        return Ok(());
    }
    let Some(run) = run else {
        println!("No update has run yet.");
        return Ok(());
    };
    use subc_control::UpdateRunState as State;
    let words = match (&run.state, run.reason.as_deref()) {
        (State::Running, _) => "It is running.",
        (_, Some("stopped")) => update_run::STOPPED_SENTENCE,
        (_, Some("up_to_date")) => "Everything was up to date.",
        (_, Some(setup::waiting_app::APP_NEEDS_NEWER_SYSTEM)) => {
            "The new version of Alfonso needs a newer Linux than this one. Everything else was up to date."
        }
        (_, Some(setup::needs_approval::NEEDS_APPROVAL)) => {
            "Nothing was updated, because the service wouldn't start the new version. ck upgrade says why."
        }
        (_, Some("not_approved")) => "Nothing was changed, because it wasn't approved.",
        (State::Succeeded, _) => "It succeeded.",
        _ => run
            .error
            .as_ref()
            .map_or("It failed.", |error| error.sentence.as_str()),
    };
    if let Some(started) = run.started_at_ms {
        let when = subc_core::window::local_time(started);
        println!("Last update: {when}. {words}");
    } else {
        println!("Last update: {words}");
    }
    if verbose {
        println!("Run ID: {}", run.run_id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(tail: &[&str]) -> Option<Request> {
        parse(&tail.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn a_stream_needs_the_plan_and_the_answer_about_the_backup() {
        let digest = "ab".repeat(32);
        let start = |backup| {
            Some(Request::Start {
                plan: digest.clone(),
                backup,
            })
        };
        assert_eq!(
            parsed(&["--stream", "--plan", &digest, "--backup"]),
            start(true)
        );
        assert_eq!(
            parsed(&[
                "--no-backup",
                "--parent-window",
                "42",
                "--plan",
                &digest,
                "--stream"
            ]),
            start(false)
        );
        for wrong in [
            &["--stream", "--backup"][..],
            &["--stream", "--plan", &digest],
            &["--plan", &digest, "--backup"],
            &["--stream", "--plan", "AB", "--backup"],
            &["--stream", "--plan", &digest, "--backup", "--no-backup"],
            &["--stream", "--plan", &digest, "--backup", "--verbose"],
            &["--stream", "--plan", &digest, "--backup", "--json"],
            &[
                "--stream",
                "--plan",
                &digest,
                "--backup",
                "--parent-window",
                "x",
            ],
            &[
                "--stream",
                "--plan",
                &digest,
                "--backup",
                "--stream-worker",
                "1-2",
            ],
            &["--plan", &digest, "--backup", "--stream-worker", "../1"],
            &["--follow", "../x"],
            &["--follow"],
        ] {
            assert_eq!(parsed(wrong), None, "{wrong:?}");
        }
        assert_eq!(
            parsed(&["--follow", "20261222T160000Z-4f9a"]),
            Some(Request::Follow("20261222T160000Z-4f9a".into()))
        );
        assert!(matches!(
            parsed(&["--plan", &digest, "--backup", "--stream-worker", "1f-2a"]),
            Some(Request::Work { .. })
        ));
    }
}
