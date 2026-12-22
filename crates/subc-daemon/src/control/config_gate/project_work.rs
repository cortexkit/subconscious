use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
};

use tokio::{sync::mpsc, task::JoinSet};

use super::*;
use crate::forwarding::CutoverTask;

// Keep a small burst of requests without retaining an unbounded backlog behind
// a slow registry. One additional item can be executing on the worker.
pub(crate) const MAX_QUEUED_PROJECT_WORK: usize = 8;

type Job = Pin<Box<dyn Future<Output = Result<Vec<Frame>, RouterError>> + Send>>;
type TrackedJob = (
    CutoverTask<Arc<ForwardingTable>>,
    crate::control::staged_upgrade::ControlWork,
    Job,
);

#[derive(Default)]
pub(crate) struct ModuleProjectWork {
    sender: Option<mpsc::Sender<TrackedJob>>,
    registration: Option<Arc<ProjectWorkRegistration>>,
    pub(crate) worker: JoinSet<Result<(), RouterError>>,
}

pub(crate) struct ProjectWorkRegistration {
    registry: Arc<crate::Registry>,
    module: String,
    pub(crate) connection: ConnectionId,
    cancelled: AtomicBool,
}

impl ProjectWorkRegistration {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn is_current(&self) -> bool {
        // Check the candidate first: promotion can move it to the active slot
        // between the two lookups, but not the other way around.
        !self.is_cancelled()
            && (self
                .registry
                .get_candidate(&self.module)
                .is_ok_and(|entry| {
                    entry.is_some_and(|entry| entry.connection_id == self.connection)
                })
                || self.registry.get_module(&self.module).is_ok_and(|entry| {
                    entry.is_some_and(|entry| entry.connection_id == self.connection)
                }))
    }
}

struct CancelOnDrop(Arc<ProjectWorkRegistration>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Release);
    }
}

impl ModuleProjectWork {
    pub(crate) fn registration_ended(&self) -> bool {
        self.registration
            .as_ref()
            .is_some_and(|registration| !registration.is_current())
    }

    pub(crate) async fn shutdown(&mut self) {
        if let Some(registration) = self.registration.take() {
            registration.cancelled.store(true, Ordering::Release);
        }
        self.sender = None;
        self.worker.shutdown().await;
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn saturate_for_test(
        &mut self,
        control: &ControlHandler,
        ctx: &RouteCtx,
        module: &str,
    ) {
        // A declaration is otherwise needed before a get can occupy the worker.
        let (started, running) = tokio::sync::oneshot::channel();
        self.try_reserve(control, ctx, module)
            .unwrap()
            .send(ctx, 1, async move {
                started.send(()).unwrap();
                std::future::pending().await
            });
        running.await.unwrap();
        for _ in 0..MAX_QUEUED_PROJECT_WORK {
            self.try_reserve(control, ctx, module)
                .unwrap()
                .send(ctx, 2, async { unreachable!() });
        }
    }

    pub(super) fn try_reserve(
        &mut self,
        control: &ControlHandler,
        ctx: &RouteCtx,
        module: &str,
    ) -> Option<ProjectWorkSlot> {
        if self.sender.is_none() {
            let registry = Arc::clone(&control.registry);
            let mut changes = registry.subscribe_module_changes(module).ok()?;
            let registration = Arc::new(ProjectWorkRegistration {
                registry,
                module: module.to_owned(),
                connection: ctx.connection_id,
                cancelled: AtomicBool::new(false),
            });
            self.registration = Some(registration.clone());
            let cancel = CancelOnDrop(registration.clone());
            let ctx = ctx.clone();
            let (sender, mut receiver) = mpsc::channel::<TrackedJob>(MAX_QUEUED_PROJECT_WORK);
            self.sender = Some(sender);
            self.worker.spawn(async move {
                let _cancel = cancel;
                let lost_registration = async {
                    while registration.is_current() {
                        if changes.changed().await.is_err() {
                            break;
                        }
                    }
                };
                let run = async {
                    while let Some((_cutover, _correlation, job)) = receiver.recv().await {
                        let replies = match job.await {
                            Ok(replies) => replies,
                            Err(error) => match error.to_error_frame() {
                                Some(reply) => vec![reply],
                                None => return Err(error),
                            },
                        };
                        if !registration.is_current() {
                            break;
                        }
                        for reply in replies {
                            ctx.egress.send(reply).await?;
                        }
                    }
                    Ok(())
                };
                tokio::select! {
                    biased;
                    _ = lost_registration => Ok(()),
                    result = run => result,
                }
            });
        }
        let registration = self.registration.as_ref()?.clone();
        if !registration.is_current() {
            return None;
        }
        self.sender
            .as_ref()?
            .clone()
            .try_reserve_owned()
            .ok()
            .map(|permit| ProjectWorkSlot {
                permit,
                registration,
                forwarding: Arc::clone(&control.forwarding),
            })
    }
}

pub(super) struct ProjectWorkSlot {
    permit: mpsc::OwnedPermit<TrackedJob>,
    pub(super) registration: Arc<ProjectWorkRegistration>,
    forwarding: Arc<ForwardingTable>,
}

impl ProjectWorkSlot {
    pub(super) fn send(
        self,
        ctx: &RouteCtx,
        corr: u64,
        job: impl Future<Output = Result<Vec<Frame>, RouterError>> + Send + 'static,
    ) {
        // Count queued work as well as running work, but not the idle worker.
        let cutover = CutoverTask::new(self.forwarding, |table| &table.upgrade_refusals.tasks);
        self.permit.send((
            cutover,
            ctx.egress.detached_control_work(corr),
            Box::pin(job),
        ));
    }
}
