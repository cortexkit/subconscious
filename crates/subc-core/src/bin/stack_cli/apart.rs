//! The `ck` that the person sees while a second one does the work. See
//! `subc_core::stack::RestartRequest` and `subc_core::window::UndoRequest`.

use std::{future::pending, time::Duration};

/// Stands before the token in the arguments of the process that does the work.
pub(in super::super) const DETACHED: &str = "detached";
const LOOK_EVERY: Duration = Duration::from_millis(100);
/// Ctrl-C, as a shell reports it.
pub(in super::super) const INTERRUPTED: i32 = 130;

/// Start the other process and `look` until it has an answer. `None` if the
/// person presses Ctrl-C before that.
pub(in super::super) async fn answer<W, A>(
    start: impl FnOnce() -> Result<W, A>,
    mut look: impl FnMut(&W) -> Option<A>,
) -> Option<A> {
    let work = async {
        let worker = match start() {
            Ok(worker) => worker,
            Err(refused) => return refused,
        };
        loop {
            if let Some(answer) = look(&worker) {
                return answer;
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
    };
    tokio::select! {
        // Waits for the signal before the work can begin.
        biased;
        () = interrupted() => None,
        answer = work => Some(answer),
    }
}

/// Until the person presses Ctrl-C. Where the signal can't be caught, it ends
/// this `ck` at once, and the work goes on all the same.
async fn interrupted() {
    if tokio::signal::ctrl_c().await.is_err() {
        pending::<()>().await;
    }
}
