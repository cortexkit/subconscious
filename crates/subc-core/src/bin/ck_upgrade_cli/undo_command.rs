//! `ck upgrade --undo` as the person sees it: the question, and the result of the
//! `ck` that does the work. See `subc_core::window::UndoRequest`.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use subc_core::window::{UndoAction, UndoAnswer, UndoProgress, UndoReport, UndoRequest};

use super::{
    super::{
        app_cli, running_executable,
        stack_cli::apart::{self, DETACHED},
    },
    in_place, CkError, Undo,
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
        Undo::Restore => undo(subc).await?,
        Undo::Finish(token) => return finish(subc, token).await,
    };
    if json {
        println!("{}", answer.json);
    } else if answer.exit == 0 {
        println!("{}", answer.text);
    } else {
        eprintln!("{}", answer.text);
    }
    if answer.exit == 0 {
        Ok(())
    } else {
        Err(CkError::RenderedExit {
            exit_code: answer.exit,
        })
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, CkError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| CkError::Message(error.to_string()))
}

async fn undo(subc: Option<&Path>) -> Result<UndoAnswer, CkError> {
    let connection = subc.map(Path::to_path_buf);
    // The question reads the terminal itself, and Ctrl-C ends `ck` there: nothing
    // has begun yet.
    let asked = blocking(move || {
        let connection = connection.as_deref();
        UndoReport::ask(connection, in_place(connection))
    })
    .await?;
    let request = match asked {
        Ok(request) => request,
        Err(answer) => return Ok(answer),
    };
    let answer = apart::answer(
        || {
            let ck = running_executable()
                .map_err(|error| request.not_begun(&format!("the undo couldn't start: {error}")))?;
            request.start(&ck, |token| worker_args(token, subc))
        },
        |worker| match request.look(*worker) {
            UndoProgress::Working => None,
            UndoProgress::Done(answer) => Some(answer),
        },
    );
    answer.await.ok_or_else(|| {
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
