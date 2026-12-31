//! Orders recovery separately from the work each step performs. A step may be
//! entered again after its side effect, even when its last call timed out.

use std::future::Future;

use super::{
    entries::App,
    journal::{Active, Completed, Locked, Position, Step},
    protocol::Refusal,
    settings::Approved,
};

#[cfg(test)]
mod tests;

pub(super) enum Failure {
    /// There is no unconfirmed irreversible write. Undo can begin.
    Refused(Refusal),
    /// It is not safe to undo yet. The next invocation must confirm whether
    /// the irreversible operation happened, such as a move marked switched.
    Uncertain(Refusal),
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        if refusal.is_unconfirmed() {
            Self::Uncertain(refusal)
        } else {
            Self::Refused(refusal)
        }
    }
}

#[derive(Debug)]
pub(super) enum Outcome {
    Completed,
    RolledBack(Option<Refusal>),
    Interrupted(Position),
    Pending(Refusal),
    JournalWriteFailed,
}

pub(super) trait Actions {
    fn previous_settings(&mut self, _approved: Option<&Approved>) {}

    /// Applies a step at its journaled position. Any write must be repeatable
    /// and have its own undo material in place before it becomes visible.
    async fn apply(
        &mut self,
        step: Step,
        active: &Active,
        lock: &mut Locked,
    ) -> Result<(), Failure>;

    /// For an interrupted finish, resolve the irreversible `switched` call
    /// before even considering an undo. Never repeat a previous approval.
    async fn finish_committed(&mut self, active: &Active) -> Result<bool, Refusal>;

    /// Undoes even a partly applied step. Never overwrites edits made later
    /// by the person. A failure leaves the undo position in the journal.
    async fn undo(&mut self, step: Step, active: &Active) -> Result<(), Refusal>;

    /// Releases the legacy-plugin lease on a controlled stop. A crash leaves
    /// the lease to expire by itself.
    async fn pause(&mut self, _active: &Active) -> Result<(), Refusal> {
        Ok(())
    }

    fn completed(&mut self, active: &Active) -> Result<Completed, Refusal>;

    fn approved_settings(&self) -> Option<Approved> {
        None
    }

    fn note_failure(&mut self, _step: Step, _error: &Refusal) {}
}

async fn or_interrupt<T>(
    signal: std::pin::Pin<&mut impl Future<Output = ()>>,
    work: impl Future<Output = T>,
) -> Result<T, ()> {
    tokio::select! {
        biased;
        () = signal => Err(()),
        result = work => Ok(result),
    }
}

pub(super) async fn run(
    lock: &mut Locked,
    requested: Vec<App>,
    actions: &mut impl Actions,
    interrupt: impl Future<Output = ()>,
    mut finish_before_stopping: impl FnMut(),
) -> Outcome {
    let mut interrupt = std::pin::pin!(interrupt);
    actions.previous_settings(lock.current().approved_settings.as_ref());
    let mut interrupted = false;
    let mut recovering_finish = false;
    let mut active = if let Some(active) = &lock.current().active {
        recovering_finish = active.position == Position::Before(Step::Finish);
        active.clone()
    } else {
        let Ok(id) = super::journal::new_id() else {
            return Outcome::JournalWriteFailed;
        };
        let active = Active {
            id,
            requested,
            position: Position::Before(Step::Look),
        };
        if lock
            .update(|journal| journal.active = Some(active.clone()))
            .is_err()
        {
            return Outcome::JournalWriteFailed;
        }
        active
    };

    let mut failure = None;
    loop {
        let next = match active.position {
            Position::Before(step) => {
                let perform = async {
                    if step == Step::Finish && recovering_finish {
                        // The proof may have been interrupted or the app may have
                        // opened after it. Only a committed move can skip re-proof.
                        if !actions
                            .finish_committed(&active)
                            .await
                            .map_err(Failure::Uncertain)?
                        {
                            actions.apply(Step::Prove, &active, lock).await?;
                        }
                    }
                    actions.apply(step, &active, lock).await
                };
                let result = if step.number() >= Step::Switch.number() {
                    let mut work = std::pin::pin!(perform);
                    if !interrupted {
                        match or_interrupt(interrupt.as_mut(), work.as_mut()).await {
                            Err(()) => {
                                interrupted = true;
                                finish_before_stopping();
                                Ok(work.await)
                            }
                            result => result,
                        }
                    } else {
                        Ok(work.await)
                    }
                } else {
                    or_interrupt(interrupt.as_mut(), perform).await
                };
                match result {
                    Err(()) => {
                        return match actions.pause(&active).await {
                            Ok(()) => Outcome::Interrupted(active.position),
                            Err(error) => Outcome::Pending(error),
                        };
                    }
                    Ok(Ok(())) => Some(Position::After(step)),
                    Ok(Err(Failure::Uncertain(error))) => {
                        actions.note_failure(step, &error);
                        return Outcome::Pending(error);
                    }
                    Ok(Err(Failure::Refused(error))) => {
                        actions.note_failure(step, &error);
                        failure = Some(error);
                        step.undo().map(Position::Undo)
                    }
                }
            }
            Position::After(Step::Finish) => {
                let done = match actions.completed(&active) {
                    Ok(done) => done,
                    Err(error) => return Outcome::Pending(error),
                };
                return match lock.update(|journal| {
                    journal.completed.push(done);
                    journal.active = None;
                }) {
                    Ok(()) => Outcome::Completed,
                    Err(()) => Outcome::JournalWriteFailed,
                };
            }
            Position::After(step) => step.next().map(Position::Before),
            Position::Undo(step) => {
                let result = if interrupted {
                    Ok(actions.undo(step, &active).await)
                } else if step == Step::Switch {
                    let mut work = std::pin::pin!(actions.undo(step, &active));
                    match or_interrupt(interrupt.as_mut(), work.as_mut()).await {
                        Err(()) => {
                            interrupted = true;
                            finish_before_stopping();
                            Ok(work.await)
                        }
                        result => result,
                    }
                } else {
                    or_interrupt(interrupt.as_mut(), actions.undo(step, &active)).await
                };
                match result {
                    Err(()) => return Outcome::Interrupted(active.position),
                    Ok(Err(error)) => {
                        actions.note_failure(step, &error);
                        return Outcome::Pending(error);
                    }
                    Ok(Ok(())) => Some(Position::Undone(step)),
                }
            }
            Position::Undone(step) => step.next_undo().map(Position::Undo),
        };
        let Some(next) = next else {
            return match lock.update(|journal| journal.active = None) {
                Ok(()) => Outcome::RolledBack(failure),
                Err(()) => Outcome::JournalWriteFailed,
            };
        };
        active.position = next;
        let approved = (next == Position::After(Step::Settings))
            .then(|| actions.approved_settings())
            .flatten();
        if lock
            .update(|journal| {
                journal.active = Some(active.clone());
                if approved.is_some() {
                    journal.approved_settings = approved;
                }
            })
            .is_err()
        {
            return Outcome::JournalWriteFailed;
        }
    }
}
