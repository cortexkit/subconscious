//! `ck stack restart` as the person sees it: the question, and the result of the
//! `ck` that does the work. See `subc_core::stack::RestartRequest`.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use subc_core::stack::{
    RestartAnswer, RestartProgress, RestartRequest, RestartWorker, Stack, StackResult,
};

use super::{
    super::{running_executable, CkError, JsonOutput},
    apart::{self, DETACHED},
};

pub(super) async fn run(
    timeout: Duration,
    connection: Option<PathBuf>,
    output: JsonOutput,
) -> Result<(), CkError> {
    // The question reads the terminal itself, and Ctrl-C ends `ck` there: nothing
    // has begun yet.
    let for_question = connection.clone();
    let requested = tokio::task::spawn_blocking(move || {
        Stack::current(for_question.as_deref())
            .map_err(|error| RestartAnswer::from(&StackResult::refused(error)))
            .and_then(|stack| crate::stack_cli::request_restart(&stack))
    })
    .await
    .map_err(|error| CkError::Message(format!("stack command did not finish: {error}")))?;
    let answer = match requested {
        Err(refused) => refused,
        Ok(request) => {
            let answer = apart::answer(
                || start(&request, timeout, connection.as_deref()),
                |worker| match request.look(*worker) {
                    RestartProgress::Working => None,
                    RestartProgress::Done(answer) => Some(answer),
                },
            );
            let Some(answer) = answer.await else {
                eprintln!(
                    "{}",
                    if request.let_go() {
                        "\nThe restart goes on. Run ck stack status to see how CortexKit is."
                    } else {
                        "\nNothing was restarted."
                    }
                );
                return Err(CkError::StackWindowExit {
                    exit_code: apart::INTERRUPTED,
                });
            };
            answer
        }
    };
    output.completion(&answer.result, answer.exit.into(), || answer.text.clone())
}

fn start(
    request: &RestartRequest,
    timeout: Duration,
    connection: Option<&Path>,
) -> Result<RestartWorker, RestartAnswer> {
    let ck = running_executable().map_err(|error| {
        request.let_go();
        RestartAnswer::from(&StackResult::refused(format!("Nothing was done: {error}.")))
    })?;
    request.start(&ck, |token| worker_args(token, timeout, connection))
}

fn worker_args(token: &str, timeout: Duration, connection: Option<&Path>) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    if let Some(connection) = connection {
        args.extend(["--subc".into(), connection.into()]);
    }
    args.extend(["stack", "restart", DETACHED, token, "--timeout"].map(OsString::from));
    args.push(timeout.as_secs().to_string().into());
    args
}

#[cfg(test)]
mod tests {
    use super::super::{Action, Command, Restart};
    use super::*;

    #[test]
    fn the_worker_gets_the_token_the_time_and_the_connection() {
        let connection = Path::new("/run/other.json");
        let args = worker_args("1f-2a", Duration::from_secs(7), Some(connection));
        assert_eq!(args[..3], ["--subc", "/run/other.json", "stack"]);
        let Ok(Command::Stack(Action::Restart(Restart { timeout, detached }))) =
            super::super::parse(&args[3..])
        else {
            panic!("{args:?}");
        };
        assert_eq!(timeout, Duration::from_secs(7));
        assert_eq!(detached.as_deref(), Some("1f-2a"));
        // A person who types something like it gets the usual refusal.
        for wrong in [
            &["restart", DETACHED][..],
            &["restart", DETACHED, "../1"],
            &["restart", "now", "1f-2a"],
            &["stop", DETACHED, "1f-2a"],
        ] {
            let args: Vec<OsString> = wrong.iter().map(OsString::from).collect();
            assert!(super::super::parse(&args).is_err(), "{wrong:?}");
        }
    }
}
