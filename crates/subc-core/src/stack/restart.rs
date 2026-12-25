//! `ck stack restart` in a process of its own; see [`crate::apart`].

use std::{ffi::OsString, path::Path, time::Duration};

use serde::{Deserialize, Serialize};

use super::{
    RealClock, Stack, StackResult, SystemCommandRunner, SystemPresence, WindowCheck,
    RESTART_COMMAND,
};
use crate::apart::{self, Progress, Request, Seen};

const PREFIX: &str = "stack-restart-";

/// What the restart came to, ready to print.
#[derive(Debug, Deserialize, Serialize)]
pub struct RestartAnswer {
    pub result: serde_json::Value,
    pub text: String,
    pub exit: u8,
}

impl From<&StackResult> for RestartAnswer {
    fn from(result: &StackResult) -> Self {
        Self {
            result: serde_json::to_value(result).expect("a stack result is plain data"),
            text: result.human_restart(),
            exit: result.exit,
        }
    }
}

/// How far the second process is.
#[derive(Debug)]
pub enum RestartProgress {
    Working,
    Done(RestartAnswer),
}

/// A restart that the person has agreed to.
#[derive(Clone, Debug)]
pub struct RestartRequest(Request);

impl RestartRequest {
    /// Whether `token` can stand in a file name.
    pub fn is_token(token: &str) -> bool {
        apart::is_token(token)
    }

    /// Start `ck` with `args`, to which `for_token` adds the token, as a process
    /// of its own.
    pub fn start(
        &self,
        ck: &Path,
        for_token: impl FnOnce(&str) -> Vec<OsString>,
    ) -> Result<Seen, RestartAnswer> {
        self.0.start(ck, for_token).map_err(|error| {
            RestartAnswer::from(&StackResult::refused(format!(
                "Nothing was done: the restart couldn't start: {error}."
            )))
        })
    }

    /// Look once whether `worker` has finished the restart.
    pub fn look(&self, worker: Seen) -> RestartProgress {
        RestartProgress::Done(match self.0.look(worker) {
            Progress::Working => return RestartProgress::Working,
            Progress::Done(answer) => answer,
            Progress::Ended { began } => ended(began),
        })
    }

    /// Nobody waits any longer. Returns whether the restart goes on; otherwise it
    /// hasn't begun, and doesn't begin any more.
    pub fn let_go(&self) -> bool {
        self.0.let_go()
    }
}

/// The answer in place of one that the second process didn't leave.
fn ended(began: bool) -> RestartAnswer {
    RestartAnswer::from(&if began {
        StackResult {
            exit: 1,
            message: Some(
                "The restart ended before it was finished. Run ck stack status to see whether CortexKit runs."
                    .into(),
            ),
            ..StackResult::default()
        }
    } else {
        StackResult::refused("Nothing was done: the restart ended before it began.")
    })
}

impl Stack {
    /// Ask the person, and leave a request for the process that does the work.
    /// The error is what `ck` prints instead of a restart. Nothing was started
    /// then.
    pub fn request_restart(&self) -> Result<RestartRequest, RestartAnswer> {
        self.approve_restart(&mut SystemPresence, &mut SystemCommandRunner)
            .map_err(|refused| RestartAnswer::from(&*refused))?;
        self.leave_restart_request()
    }

    /// [`request_restart`](Self::request_restart) for a fixture, without the
    /// question.
    #[cfg(feature = "test-support")]
    pub fn request_restart_unasked(&self) -> Result<RestartRequest, RestartAnswer> {
        self.lock(RESTART_COMMAND)
            .map(drop)
            .map_err(|error| RestartAnswer::from(&StackResult::refused(error)))?;
        self.leave_restart_request()
    }

    fn leave_restart_request(&self) -> Result<RestartRequest, RestartAnswer> {
        Request::create(self.root(), PREFIX, &())
            .map(RestartRequest)
            .map_err(|error| {
                RestartAnswer::from(&StackResult::refused(format!("Nothing was done: {error}.")))
            })
    }

    /// The process that does the work: restart CortexKit if the request with
    /// `token` still waits, and leave the answer for whoever made it.
    pub fn restart_for(
        &self,
        token: &str,
        timeout: Duration,
        window: impl FnOnce() -> WindowCheck,
    ) {
        let request = Request::of(self.root(), PREFIX, token);
        let apart = apart::leave_service_group(self.platform.identifier(), "restart");
        if request.take::<()>().is_none() {
            return;
        }
        let result = match apart {
            Ok(()) => self.restart_locked(&mut SystemCommandRunner, |locked, runner| {
                match self.engine() {
                    Ok(mut host) => {
                        locked.restart_steps(&RealClock::new(), timeout, window, &mut host, runner)
                    }
                    Err(error) => StackResult::refused(error),
                }
            }),
            Err(reason) => StackResult::refused(format!(
                "Nothing was done: {reason}. Run {RESTART_COMMAND} in a terminal."
            )),
        };
        request.answer(&RestartAnswer::from(&result));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_that_ends_without_an_answer_says_whether_it_began() {
        for began in [false, true] {
            let answer = ended(began);
            assert_eq!(answer.exit, if began { 1 } else { 2 });
            assert_eq!(answer.text.contains("Nothing was done"), !began);
        }
    }
}
