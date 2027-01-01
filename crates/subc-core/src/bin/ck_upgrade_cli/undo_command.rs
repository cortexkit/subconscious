//! `ck upgrade --undo` as the person sees it: the question, and the result of the
//! `ck` that does the work. See `subc_core::window::UndoRequest`.

use std::{
    ffi::OsString,
    io::{self, IsTerminal as _},
    path::{Path, PathBuf},
};

use subc_core::{
    setup::{own_apps::NextPlugin, presentation::SetupLog},
    window::{UndoAction, UndoAnswer, UndoProgress, UndoReport, UndoRequest},
};

use super::{
    super::{
        app_cli, connect_cli, running_executable,
        stack_cli::apart::{self, DETACHED},
    },
    in_place, progress, CkError, Undo,
};

/// The token in the arguments of the process that does the work. Only `ck` itself
/// writes this form.
pub(super) fn request_of(tail: &[OsString]) -> Option<String> {
    match tail {
        [undo, word, token] if undo == "--undo" && word == DETACHED => token
            .to_str()
            .filter(|token| UndoRequest::is_token(token))
            .map(str::to_owned),
        _ => None,
    }
}

fn worker_args(token: &str, connection: Option<&Path>) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    if let Some(connection) = connection {
        args.extend(["--subc".into(), connection.into()]);
    }
    args.extend(["upgrade", "--undo", DETACHED, token].map(OsString::from));
    args
}

pub(super) async fn run(subc: Option<&Path>, action: Undo, json: bool) -> Result<(), CkError> {
    // An implicit connection file may change when undo starts the restored
    // daemon. Leave discovery to each daemon query instead of pinning a path.
    let connection = subc.map(Path::to_path_buf);
    let read = |action| {
        blocking(move || UndoAnswer::from(&UndoReport::run(connection.as_deref(), action)))
    };
    let answer = match action {
        Undo::List => read(UndoAction::List).await?,
        Undo::Forget => read(UndoAction::Forget).await?,
        Undo::Restore => undo(subc, json).await?,
        Undo::Finish(token) => return finish(subc, token).await,
    };
    if json {
        println!("{}", answer.json);
    } else if answer.exit == 0 {
        println!("{}", answer.text);
    } else {
        eprintln!("{}", answer.text);
    }
    if answer.app_plugin_went_back {
        name_open_apps(subc, json).await;
    }
    if answer.exit == 0 {
        Ok(())
    } else {
        Err(CkError::RenderedExit {
            exit_code: answer.exit,
        })
    }
}

/// Name the person's own apps that run the undone plugin until they start again.
async fn name_open_apps(subc: Option<&Path>, json: bool) {
    let log = |reason: &str| {
        let written = SetupLog::create()
            .and_then(|mut log| log.line(reason).map_err(|error| error.to_string()));
        if let Err(error) = written {
            tracing::debug!(%error, %reason, "the undo has no log");
        }
    };
    for sentence in connect_cli::still_open(subc, NextPlugin::Earlier, log).await {
        if json {
            eprintln!("{sentence}");
        } else {
            println!("{sentence}");
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CkError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CkError::Message(error.to_string()))
}

async fn undo(subc: Option<&Path>, json: bool) -> Result<UndoAnswer, CkError> {
    let show_steps = !json && io::stdout().is_terminal();
    subc_core::restore::refuse_program_change(subc, false)
        .await
        .map_err(CkError::rejected)?;
    let connection = subc.map(Path::to_path_buf);
    // The question reads the terminal itself, and Ctrl-C ends `ck` there: nothing
    // has begun yet.
    let asked = blocking(move || {
        let connection = connection.as_deref();
        subc_core::setup::with_upgrade_output(json, || {
            UndoReport::ask(connection, in_place(connection))
        })
    })
    .await?;
    let request = match asked {
        Ok(request) => request,
        Err(answer) => return Ok(answer),
    };
    let _hold = if connect_cli::OFFERED && request.own_apps().is_some() {
        let root = subc_core::setup::data_directory().map_err(CkError::Message)?;
        Some(
            connect_cli::before_removal(
                &root,
                request.own_apps(),
                None,
                subc,
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                json,
            )
            .await?,
        )
    } else {
        None
    };
    let mut last_step = None;
    let mut steps = progress::Steps::new(io::stdout());
    let answer = apart::answer(
        || {
            let ck = running_executable()
                .map_err(|error| request.not_begun(&format!("the undo couldn't start: {error}")))?;
            request.start(&ck, |token| worker_args(token, subc))
        },
        |worker| match request.look(*worker) {
            UndoProgress::Working(step) => {
                if show_steps && step != last_step {
                    if let Some(step) = step {
                        steps.show(step);
                        last_step = Some(step);
                    }
                }
                None
            }
            UndoProgress::Done(answer) => Some(answer),
        },
    );
    let answer = answer.await;
    // Whatever comes next starts on a line of its own.
    steps.end();
    answer.ok_or_else(|| {
        eprintln!(
            "{}",
            if request.let_go() {
                "\nThe undo goes on. Run ck stack status to see how CortexKit is."
            } else {
                "\nNothing was undone."
            }
        );
        CkError::StackWindowExit {
            exit_code: apart::INTERRUPTED,
        }
    })
}

/// The process that does the work. Nobody reads its output; the answer goes into
/// a file.
async fn finish(subc: Option<&Path>, token: String) -> Result<(), CkError> {
    let connection: Option<PathBuf> = subc.map(Path::to_path_buf);
    let read = blocking(move || {
        let connection = connection.as_deref();
        UndoReport::work_for(&token, connection, || in_place(connection))
    })
    .await?
    .map_err(CkError::Message)?;
    if !read {
        // Whoever asked would have done this.
        app_cli::tell_service(subc).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worker_gets_the_token_and_the_connection() {
        let args = worker_args("1f-2a", Some(Path::new("/run/other.json")));
        assert_eq!(args[..3], ["--subc", "/run/other.json", "upgrade"]);
        assert_eq!(request_of(&args[3..]).as_deref(), Some("1f-2a"));
        // A person who types something like it gets the usual refusal.
        for wrong in [
            &["--undo", DETACHED][..],
            &["--undo", DETACHED, "../1"],
            &["--undo", "--list", "1f-2a"],
            &["--check", DETACHED, "1f-2a"],
        ] {
            let args: Vec<OsString> = wrong.iter().map(OsString::from).collect();
            assert!(super::super::parse(&args).is_err(), "{wrong:?}");
        }
    }
}
