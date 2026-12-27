use std::{collections::BTreeSet, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use subc_control::restore::*;

use crate::{
    config_gate::runtime::RuntimeOwner,
    privileged_prompt::Question,
    restore::{self, Refusal, UNAVAILABLE},
    supervise::SupervisorHandle,
};

use super::{
    control_error_body_frame, control_error_frame, control_flags, control_response_body_frame,
    response_version, ControlHandler, Frame, FrameType, RouteCtx, RouterError,
};

#[cfg(test)]
mod tests;

const BACKUP_MODULE: &str = "engram";
const CREDENTIAL_VAULT: &str = "claustrum";
/// How soon the driver asks again while modules are still stopping.
const WAIT_MS: u64 = 250;
/// How often the service looks whether an open restore has lost its worker.
const WORKER_INTERVAL: Duration = Duration::from_secs(10 * 60);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UNDO_TITLE: &str = "Take back a restore";
const PHONE_BRIDGE: &str = "callosum";
const NOT_ALLOWED: Refusal = Refusal::new(
    "restore_sender_not_allowed",
    "This connection can't make that restore request.",
);
const NOT_THE_DRIVER: Refusal = Refusal::new(
    "not_the_driver",
    "This connection doesn't drive the restore.",
);
const ALREADY_DRIVEN: Refusal = Refusal::new(
    "restore_running",
    "Another connection already drives this restore.",
);
const REVIEW_TOO_LONG: Refusal = Refusal::new(
    "review_too_long",
    "This restore would delete more here than one question can show.",
);
const BAD_REQUEST: Refusal =
    Refusal::new("invalid_control_body", "This restore request is not valid.");
const QUESTION_OPEN: Refusal =
    Refusal::new("restore_open", "A restore is already being confirmed.");

pub(super) const CLIENT_OPS: &[&str] = &[
    RESTORE_BEGIN,
    RESTORE_DRIVE,
    RESTORE_NEXT,
    RESTORE_PROGRESS,
    RESTORE_DONE,
    RESTORE_STOP,
    RESTORE_UNDO,
    RESTORE_RUN,
    RESTORE_ACTIVE,
    RESTORE_FORMATS,
    RESTORE_STATUS,
    RESTORE_WATCH,
    RESTORE_TODO_ADD,
    RESTORE_TODO,
    RESTORE_DISMISS,
    RESTORE_RESUME,
];

pub(super) const MODULE_OPS: &[&str] = &[
    RESTORE_RUN,
    RESTORE_ACTIVE,
    RESTORE_FORMATS,
    RESTORE_PREPARED,
    RESTORE_BACKUP_READY,
    RESTORE_TODO,
    RESTORE_STATUS,
    RESTORE_WATCH,
];

pub(super) fn is_op(op: &str) -> bool {
    crate::RESTORES_OFFERED && (CLIENT_OPS.contains(&op) || MODULE_OPS.contains(&op))
}

/// What a person is asked, on this computer and on a device that shows a review.
struct Asked {
    op: &'static str,
    title: &'static str,
    label: &'static str,
    record: &'static str,
    text: String,
    more: Vec<subc_protocol::operator_review::OperatorReviewSection>,
}

pub(crate) struct WorkerStarter(tokio::task::JoinHandle<()>);

impl Drop for WorkerStarter {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ControlHandler {
    /// Whether this service offers restores to its callers.
    pub(super) fn offers_restores(&self) -> bool {
        crate::RESTORES_OFFERED && self.config_runtime.is_some()
    }

    pub(crate) fn start_checks(
        &self,
        connection_file: PathBuf,
    ) -> (Option<crate::updates::RunningChecks>, Option<WorkerStarter>) {
        let restore = self
            .config_runtime
            .as_ref()
            .filter(|_| self.offers_restores())
            .zip(crate::waiting_app::install_root())
            .map(|(owner, root)| {
                self.updates
                    .set_restore_cleanup(restore::UndoCleanup::new(owner.clone(), root.clone()));
                let (handler, owner) = (self.clone(), owner.clone());
                let connection_file = connection_file.clone();
                WorkerStarter(tokio::spawn(async move {
                    handler.start_workers(owner, root, connection_file).await;
                }))
            });
        let updates = self.updates.start_after_publication(connection_file);
        (updates, restore)
    }

    /// The one place that starts the worker of `ck`: after a yes, when the person
    /// lets a restore go on, after a restart of the service, and at once when a
    /// worker has ended without finishing.
    async fn start_workers(
        self,
        owner: Arc<RuntimeOwner>,
        root: PathBuf,
        connection_file: PathBuf,
    ) {
        let mut ticks = tokio::time::interval(WORKER_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut worker: Option<tokio::process::Child> = None;
        let mut wanted = false;
        let mut unreadable = false;
        loop {
            let ended = async {
                match worker.as_mut() {
                    Some(worker) => drop(worker.wait().await),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = ticks.tick() => wanted = true,
                () = owner.restore.wake.notified() => (),
                () = ended => {
                    worker = None;
                    wanted = true;
                }
                () = tokio::time::sleep(Duration::from_secs(5)), if unreadable => (),
            }
            wanted |= owner.restore.worker_wanted();
            let _lifecycle = owner.restore.lifecycle.lock().await;
            let now = crate::clock::wall_now_ms();
            let _ = edit(&owner, move |records| records.expire(now)).await;
            if owner.restore.driven() {
                // The connection of a worker that has just ended closes a little later.
                wanted &= worker.is_none();
                continue;
            }
            // A worker that lost its connection may still be moving a file.
            let start = wanted && worker.is_none();
            let install = root.clone();
            let launch = edit(&owner, move |records| records.launch(&install, start, now)).await;
            // The store may be readable again soon.
            unreadable = launch.is_err();
            match launch {
                Ok(restore::Launch::Worker(run)) => {
                    wanted = false;
                    if let Some(program) = self.updates.ck() {
                        let mut command = tokio::process::Command::new(program);
                        #[cfg(windows)]
                        command.creation_flags(CREATE_NO_WINDOW);
                        command
                            .arg("--subc")
                            .arg(&connection_file)
                            .args(["restore", "--worker", &run])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        worker = subc_os::child_spawn::tokio_spawn(&mut command).ok();
                    }
                }
                Ok(restore::Launch::Stopped(release)) => {
                    wanted = false;
                    self.apply_release(&owner, release).await;
                }
                Ok(restore::Launch::Nothing) => wanted &= worker.is_some(),
                Err(_) => (),
            }
        }
    }

    pub(super) async fn handle_restore(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
    ) -> Result<Vec<Frame>, RouterError> {
        self.handle_restore_in(ctx, frame, op, crate::waiting_app::install_root())
            .await
    }

    async fn handle_restore_in(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        op: &str,
        root: Option<PathBuf>,
    ) -> Result<Vec<Frame>, RouterError> {
        let module = self
            .forwarding
            .module_id_for_connection(ctx.connection_id)
            .map_err(RouterError::Forwarding)?;
        let registered_channel = self
            .supervisor
            .registration_spawn(ctx.connection_id)
            .is_some();
        let is_backup = module.as_deref() == Some(BACKUP_MODULE)
            && self.reserved_module_launched(BACKUP_MODULE, ctx.connection_id);
        let is_vault = module.as_deref() == Some(CREDENTIAL_VAULT)
            && self.reserved_module_launched(CREDENTIAL_VAULT, ctx.connection_id);
        let is_phone_bridge = module.as_deref() == Some(PHONE_BRIDGE)
            && self.reserved_module_launched(PHONE_BRIDGE, ctx.connection_id);
        let direct = module.is_none()
            && !registered_channel
            && self.claims.binding(ctx.connection_id).is_none();
        let allowed = match op {
            RESTORE_PREPARED | RESTORE_BACKUP_READY => is_backup,
            RESTORE_RUN | RESTORE_ACTIVE | RESTORE_FORMATS => module.is_some() || direct,
            RESTORE_STATUS | RESTORE_WATCH => direct || is_phone_bridge,
            RESTORE_TODO => direct || module.is_some(),
            _ => direct,
        };
        if !allowed {
            return refuse(&frame, NOT_ALLOWED);
        }
        if matches!(op, RESTORE_BEGIN | RESTORE_NEXT) {
            if let Some(hold) = self.machine_restore_refusal() {
                return refuse(&frame, hold);
            }
        }
        let Some(owner) = self.config_runtime.as_ref() else {
            return refuse(&frame, UNAVAILABLE);
        };
        let Some(root) = root else {
            return refuse(&frame, UNAVAILABLE);
        };
        match op {
            RESTORE_BEGIN => self.restore_begin(ctx, &frame, owner, root).await,
            RESTORE_UNDO => self.restore_undo(ctx, &frame, owner).await,
            RESTORE_WATCH => self.restore_watch(ctx, frame, owner.clone()),
            RESTORE_RUN => {
                let result = async {
                    let request = read::<RestoreRunRequest>(&frame)?;
                    let module = if is_backup { None } else { module };
                    let reply = blocking_read(owner, move |records| {
                        if is_vault {
                            records.lookup_for_vault(&request.run, CREDENTIAL_VAULT)
                        } else {
                            records.lookup(&request.run, module.as_deref())
                        }
                    })
                    .await?;
                    run_reply_body(&reply).map_err(|_| UNAVAILABLE)
                }
                .await;
                restore_response(&frame, result)
            }
            RESTORE_TODO => {
                let result = async {
                    // A person marks any row, here or on a phone. A module marks its own.
                    if let Some(module) = module.filter(|_| !is_phone_bridge) {
                        let request = read::<RestoreOwnTodoRequest>(&frame)?;
                        edit(owner, move |records| {
                            records.mark_own_todo(
                                &module,
                                &request.run,
                                &request.code,
                                request.done,
                            )
                        })
                        .await?;
                    } else {
                        let request = read::<RestoreTodoRequest>(&frame)?;
                        edit(owner, move |records| {
                            records.mark_todo(&request.id, request.done)
                        })
                        .await?;
                    }
                    ack(op)
                }
                .await;
                restore_response(&frame, result)
            }
            _ => {
                let result = self.restore_operation(ctx, &frame, op, owner, root).await;
                restore_response(&frame, result)
            }
        }
    }

    async fn restore_begin(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        owner: &Arc<RuntimeOwner>,
        root: PathBuf,
    ) -> Result<Vec<Frame>, RouterError> {
        let Ok(request) = read::<RestoreBeginRequest>(frame) else {
            return refuse(frame, restore::PLAN_FORM);
        };
        let Ok(_one_question) = owner.restore.confirmation.try_lock() else {
            return refuse(frame, QUESTION_OPEN);
        };
        let started_at_ms = crate::clock::wall_now_ms();
        if let Err(error) = inspect_plan(
            owner.clone(),
            self.supervisor.clone(),
            root.clone(),
            request.plan.clone(),
        )
        .await
        {
            return refuse(frame, error);
        }
        if let Some(machine_id) = &self.machine_id {
            if request.plan.here.machine_id != machine_id.as_str() {
                return refuse(frame, restore::PLAN_FORM);
            }
        }
        let asked = Asked {
            op: RESTORE_BEGIN,
            title: "Bring back a computer",
            label: "Bring the backup back",
            record: "Confirm a restore run",
            text: restore::question(&request.plan),
            more: restore::review_sections(&request.plan),
        };
        if let Err(refused) = self.ask_restore(ctx, frame, asked).await? {
            return Ok(refused);
        }
        // The account can replace this computer while the question is open.
        let _machine = self.lock_machine_decision().await;
        if let Some(hold) = self.machine_restore_refusal() {
            return refuse(frame, hold);
        }
        let _lifecycle = owner.restore.lifecycle.lock().await;
        let _upgrade_guard = match self.upgrade_settings_guard() {
            Ok(guard) => guard,
            Err(error) => return Ok(vec![control_error_body_frame(frame, error)?]),
        };
        // The plan must still describe the installed executables when the answer is used.
        if let Err(error) = inspect_plan(
            owner.clone(),
            self.supervisor.clone(),
            root.clone(),
            request.plan.clone(),
        )
        .await
        {
            return refuse(frame, error);
        }
        let result = edit(owner, move |records| {
            restore::begin_folder(&root)?;
            let mut random = [0; 16];
            getrandom::getrandom(&mut random).map_err(|_| UNAVAILABLE)?;
            records.confirm(
                &request.plan,
                format!("rr_{:032x}", u128::from_be_bytes(random)),
                started_at_ms,
                crate::clock::wall_now_ms(),
            )
        })
        .await;
        if result.is_ok() {
            owner.restore.want_worker();
        }
        restore_response(frame, result.and_then(value))
    }

    fn machine_restore_refusal(&self) -> Option<Refusal> {
        let hold = self.supervisor.machine_copy.as_ref()?.hold()?;
        Some(Refusal::new(hold.code(), hold.message()))
    }

    async fn lock_machine_decision(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        Some(
            self.supervisor
                .machine_copy
                .as_ref()?
                .operation
                .lock()
                .await,
        )
    }

    /// Ask the person. The inner error is the answer to send: no, or no answer.
    async fn ask_restore(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        asked: Asked,
    ) -> Result<Result<(), Vec<Frame>>, RouterError> {
        let caller = self.resolve_caller(ctx.connection_id).await;
        let mut review = self
            .service_review(ctx.connection_id, None, &caller, self.question_details())
            .await;
        let document = &mut review.document;
        document.title = asked.title.into();
        document.sections[0].entries[0].label = asked.label.into();
        document.sections[0].entries[0].detail = Some(asked.text.clone());
        document.sections.splice(1..1, asked.more);
        if serde_json::to_vec(&document).map_or(true, |bytes| {
            bytes.len() > subc_protocol::operator_review::MAX_CANONICAL_REVIEW_BYTES
        }) {
            return Ok(Err(refuse(frame, REVIEW_TOO_LONG)?));
        }
        let question = Question {
            shown: asked.text,
            record: asked.record.into(),
            asked_by: None,
            native: Default::default(),
        };
        let answer = self
            .forwarding
            .operator_confirms()
            .approve_restore(ctx, frame, asked.op, question, &caller, review)
            .await;
        Ok(if answer.code == "confirmed" {
            Ok(())
        } else {
            Err(vec![answer.frame(frame)])
        })
    }

    async fn restore_undo(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        owner: &Arc<RuntimeOwner>,
    ) -> Result<Vec<Frame>, RouterError> {
        let id = match read::<RestoreUndoRequest>(frame) {
            Ok(request) => request.run,
            Err(error) => return refuse(frame, error),
        };
        let Ok(_one_question) = owner.restore.confirmation.try_lock() else {
            return refuse(frame, QUESTION_OPEN);
        };
        let run = id.clone();
        match blocking_read(owner, move |records| records.undo_question(&run)).await {
            Ok(Some(text)) => {
                let asked = Asked {
                    op: RESTORE_UNDO,
                    title: UNDO_TITLE,
                    label: "Take back the restored data",
                    record: "Confirm taking back a restore",
                    text,
                    more: Vec::new(),
                };
                if let Err(refused) = self.ask_restore(ctx, frame, asked).await? {
                    return Ok(refused);
                }
            }
            Ok(None) => (),
            Err(error) => return refuse(frame, error),
        }
        let _lifecycle = owner.restore.lifecycle.lock().await;
        let _upgrade_guard = match self.upgrade_settings_guard() {
            Ok(guard) => guard,
            Err(error) => return Ok(vec![control_error_body_frame(frame, error)?]),
        };
        let enabled = self.enabled_modules();
        let result = edit(owner, move |records| records.undo(&id, &enabled)).await;
        if result.is_ok() {
            let _ = self.registry.catalog_authority_changed();
            owner.restore.want_worker();
        }
        restore_response(frame, result.and_then(|()| ack(RESTORE_UNDO)))
    }

    async fn restore_operation(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        op: &str,
        owner: &Arc<RuntimeOwner>,
        root: PathBuf,
    ) -> restore::Result<Value> {
        let now = crate::clock::wall_now_ms();
        match op {
            RESTORE_ACTIVE => {
                read::<RestoreActiveRequest>(frame)?;
                let id = blocking_read(owner, |records| Ok(records.active_id().map(str::to_owned)))
                    .await?;
                value(RestoreActiveReply::new(id))
            }
            RESTORE_FORMATS => {
                read::<RestoreFormatsRequest>(frame)?;
                let supervisor = self.supervisor.clone();
                let formats = tokio::task::spawn_blocking(move || {
                    restore::installed_formats(&supervisor, &root)
                })
                .await
                .map_err(|_| UNAVAILABLE)??;
                value(RestoreFormatsReply::new(formats))
            }
            RESTORE_STATUS => {
                read::<RestoreStatusRequest>(frame)?;
                value(RestoreStatusReply::new(status_snapshot(owner).await?))
            }
            RESTORE_BACKUP_READY => {
                let request = read::<RestoreBackupReadyRequest>(frame)?;
                edit(owner, move |records| {
                    records.backup_ready(&request.run, &request.manifest_id, &request.commit_hash)
                })
                .await?;
                ack(op)
            }
            RESTORE_PREPARED => {
                let request = read::<RestorePreparedRequest>(frame)?;
                edit(owner, move |records| {
                    restore::verify_prepared(
                        &root,
                        &request.run,
                        &request.module,
                        &request.document_sha256,
                    )?;
                    records.prepared(
                        &request.run,
                        &request.module,
                        &request.folder,
                        request.document_sha256,
                    )
                })
                .await?;
                ack(op)
            }
            RESTORE_TODO_ADD => {
                let request = read::<RestoreTodoAddRequest>(frame)?;
                require_driver(owner, ctx, &request.run)?;
                edit(owner, move |records| {
                    records.add_todo(request.run, request.rows)
                })
                .await?;
                ack(op)
            }
            RESTORE_PROGRESS => {
                let request = read::<RestoreProgressRequest>(frame)?;
                require_driver(owner, ctx, &request.run)?;
                let (module, stop) = blocking_read(owner, move |records| {
                    records.at_work(&request.run, request.opening)
                })
                .await?;
                if let Some(module) = module {
                    owner.restore.progress(module, request.done, request.total);
                }
                value(RestoreProgressReply { stop })
            }
            RESTORE_DONE => {
                let request = read::<RestoreDoneRequest>(frame)?;
                require_driver(owner, ctx, &request.run)?;
                if let RestoreDoneResult::Refused { code, causes, .. } = &request.result {
                    let causes: Vec<_> =
                        causes.iter().flat_map(|causes| causes.as_slice()).collect();
                    tracing::warn!(
                        run = request.run,
                        opening = request.opening,
                        code,
                        ?causes,
                        "a restore step ended without its result"
                    );
                }
                edit(owner, move |records| records.done(request, &root, now)).await?;
                ack(op)
            }
            _ => {
                let _machine = if op == RESTORE_NEXT {
                    let machine = self.lock_machine_decision().await;
                    if let Some(hold) = self.machine_restore_refusal() {
                        return Err(hold);
                    }
                    machine
                } else {
                    None
                };
                let _lifecycle = owner.restore.lifecycle.lock().await;
                let _upgrade_guard = self.upgrade_settings_guard().map_err(|_| UNAVAILABLE)?;
                self.restore_lifecycle(ctx, frame, op, owner, root, now)
                    .await
            }
        }
    }

    async fn restore_lifecycle(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        op: &str,
        owner: &Arc<RuntimeOwner>,
        root: PathBuf,
        now: u64,
    ) -> restore::Result<Value> {
        match op {
            RESTORE_DRIVE => {
                let id = read::<RestoreDriveRequest>(frame)?.run;
                if !owner.restore.drives(ctx.connection_id, &id) {
                    if owner.restore.driven() {
                        return Err(ALREADY_DRIVEN);
                    }
                    let run = id.clone();
                    edit(owner, move |records| records.drive(&run, &root)).await?;
                    owner.restore.bind_driver(ctx.connection_id, &id);
                    // The connection may have ended before it was the driver's.
                    if ctx.egress.is_closed() {
                        owner.restore.connection_closed(ctx.connection_id);
                    }
                }
                value(blocking_read(owner, move |records| records.drive_reply(&id)).await?)
            }
            RESTORE_NEXT => {
                let id = read::<RestoreNextRequest>(frame)?.run;
                require_driver(owner, ctx, &id)?;
                value(self.next_restore_step(owner, root, id, now).await?)
            }
            RESTORE_STOP => {
                let id = read::<RestoreStopRequest>(frame)?.run;
                let driven = owner.restore.driven();
                let release =
                    edit(owner, move |records| records.stop(&id, &root, driven, now)).await?;
                self.apply_release(owner, release).await;
                ack(op)
            }
            RESTORE_RESUME => {
                let id = read::<RestoreResumeRequest>(frame)?.run;
                edit(owner, move |records| records.resume(&id, &root)).await?;
                owner.restore.want_worker();
                ack(op)
            }
            RESTORE_DISMISS => {
                let id = read::<RestoreDismissRequest>(frame)?.run;
                let release = edit(owner, move |records| records.dismiss(&id, now)).await?;
                self.apply_release(owner, release).await;
                ack(op)
            }
            _ => Err(BAD_REQUEST),
        }
    }

    async fn next_restore_step(
        &self,
        owner: &Arc<RuntimeOwner>,
        root: PathBuf,
        id: String,
        now: u64,
    ) -> restore::Result<RestoreNext> {
        loop {
            match owner.restore.stopping().await {
                Some(None) => {
                    return Ok(RestoreNext::Wait {
                        ms: WAIT_MS,
                        why: "stopping".into(),
                    })
                }
                Some(Some(stopped)) => {
                    let run = id.clone();
                    edit(owner, move |records| records.modules_stopped(&run, stopped)).await?;
                }
                None => (),
            }
            let storage = self.start_settings.get().storage_config.clone();
            let (run, install) = (id.clone(), root.clone());
            let next = edit(owner, move |records| {
                let storage = |module: &str| Some(storage.as_ref()?.descriptor_for(module));
                records.next(&run, &install, storage, now)
            })
            .await?;
            match next {
                restore::Next::Hold => self.hold_restore_modules(owner, &root, &id).await?,
                restore::Next::Stop(modules) => {
                    let stop = self.stop_restore_modules(modules);
                    owner.restore.stop_in_background(stop);
                }
                restore::Next::Ready(opening) => return Ok(RestoreNext::Ready { opening }),
                restore::Next::Step { step, start } => {
                    let start = BTreeSet::from_iter(start);
                    if self.start_restore_modules(start).await {
                        return Ok(RestoreNext::Step { step });
                    }
                    // This code stands in `ck`'s list of causes, so the cause names `ck` as its owner.
                    let cause = Cause::new("module_start_failed", "defect").with_module("ck");
                    let refused = RestoreDoneResult::Refused {
                        code: cause.code.clone(),
                        values: Default::default(),
                        causes: subc_protocol::session::Causes::new(vec![cause]).ok(),
                    };
                    let done = RestoreDoneRequest::new(id.clone(), step.opening, refused);
                    let install = root.clone();
                    edit(owner, move |records| records.done(done, &install, now)).await?;
                }
                restore::Next::End(outcome, release) => {
                    self.apply_release(owner, release).await;
                    owner.restore.release_driver();
                    return Ok(RestoreNext::End { outcome });
                }
            }
        }
    }

    async fn hold_restore_modules(
        &self,
        owner: &Arc<RuntimeOwner>,
        root: &std::path::Path,
        id: &str,
    ) -> restore::Result<()> {
        let (supervisor, lists) = (self.supervisor.clone(), owner.clone());
        let (root, id) = (root.to_owned(), id.to_owned());
        let installed = tokio::task::spawn_blocking(move || {
            restore::installed_releases(&supervisor, &root, lists.restore_release_floor()?)
        })
        .await
        .map_err(|_| UNAVAILABLE)??;
        let enabled = self.enabled_modules();
        edit(owner, move |records| {
            records.hold(&id, &installed, &enabled)
        })
        .await?;
        let _ = self.registry.catalog_authority_changed();
        Ok(())
    }

    /// The modules that the person has switched on, in the settings and by hand.
    fn enabled_modules(&self) -> BTreeSet<String> {
        self.supervisor
            .list()
            .into_iter()
            .filter(|module| {
                module.configured_enabled().unwrap_or(false)
                    && module.status().is_ok_and(|status| status.enabled)
            })
            .map(|module| module.module_id().into())
            .collect()
    }

    fn stop_restore_modules(&self, ids: BTreeSet<String>) -> tokio::task::JoinHandle<bool> {
        let modules: Vec<_> = ids
            .iter()
            .filter_map(|id| self.supervisor.get(id))
            .collect();
        tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for module in modules {
                tasks.spawn(async move { module.stop_for_restore().await });
            }
            let mut stopped = true;
            while let Some(result) = tasks.join_next().await {
                stopped &= matches!(result, Ok(Ok(())));
            }
            stopped
        })
    }

    /// False if a module can't be started at all.
    async fn start_restore_modules(&self, ids: BTreeSet<String>) -> bool {
        let mut started = true;
        for id in &ids {
            if let Some(module) = self.supervisor.get(id) {
                started &= module.set_enabled(true).await.is_ok();
            }
        }
        if !ids.is_empty() {
            let _ = self.registry.catalog_authority_changed();
        }
        started
    }

    async fn apply_release(&self, owner: &Arc<RuntimeOwner>, release: restore::Release) {
        // A stop that is still going on would end a module that starts now.
        while let Some(None) = owner.restore.stopping().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !release.stop.is_empty() {
            let _ = self.stop_restore_modules(release.stop).await;
        }
        if !self.start_restore_modules(release.start).await {
            tracing::warn!("A module couldn't start again after a restore.");
        }
    }

    pub(super) fn restore_restart_refusal(&self) -> Option<subc_protocol::ErrorBody> {
        self.config_runtime
            .as_ref()
            .filter(|owner| owner.restore.running())
            .map(|_| {
                subc_protocol::ErrorBody::new(
                    "restore_open",
                    "The service can't restart or update while a restore is running.",
                )
            })
    }

    fn restore_watch(
        &self,
        ctx: &RouteCtx,
        frame: Frame,
        owner: Arc<RuntimeOwner>,
    ) -> Result<Vec<Frame>, RouterError> {
        if read::<RestoreWatchRequest>(&frame).is_err() {
            return refuse(&frame, BAD_REQUEST);
        }
        // All snapshot watches share the correlation id namespace on a connection.
        let key = (ctx.connection_id, frame.header.corr);
        let mut streams = self
            .updates_streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        streams.retain(|_, task| !task.is_finished());
        if streams.contains_key(&key) {
            return Ok(vec![control_error_frame(
                &frame,
                "duplicate_subscription",
                "This correlation id already has a watch.",
            )?]);
        }
        let sink = ctx.egress.clone();
        let work = sink.detached_control_work(frame.header.corr);
        let mut changes = owner.restore.changes();
        let task = tokio::spawn(async move {
            let _work = work;
            let mut last = None;
            loop {
                // Mark the current revision before reading. An edit during the read
                // or while sending the frame still wakes the next iteration.
                changes.borrow_and_update();
                match status_snapshot(&owner).await {
                    Ok(current) if last.as_ref() != Some(&current) => {
                        let event = RestoreWatchEvent::Status {
                            status: current.clone(),
                        };
                        let Ok(bytes) = serde_json::to_vec(&event) else {
                            break;
                        };
                        let Ok(event) = Frame::build_with_version(
                            response_version(&frame),
                            FrameType::StreamData,
                            control_flags(),
                            0,
                            0,
                            frame.header.corr,
                            bytes,
                        ) else {
                            break;
                        };
                        if sink.send_flushed(event).await.is_err() {
                            break;
                        }
                        last = Some(current);
                    }
                    Ok(_) => (),
                    Err(error) => {
                        if let Ok(frame) = control_error_body_frame(&frame, error.body()) {
                            let _ = sink.send(frame).await;
                        }
                        break;
                    }
                }
                if changes.changed().await.is_err() {
                    break;
                }
            }
        });
        streams.insert(key, task.abort_handle());
        Ok(Vec::new())
    }
}

fn restore_response(
    frame: &Frame,
    result: restore::Result<Value>,
) -> Result<Vec<Frame>, RouterError> {
    match result {
        Ok(value) => Ok(vec![control_response_body_frame(
            frame,
            &value,
            "restore reply",
        )?]),
        Err(error) => refuse(frame, error),
    }
}

async fn inspect_plan(
    owner: Arc<RuntimeOwner>,
    supervisor: SupervisorHandle,
    root: PathBuf,
    plan: plan::Plan,
) -> restore::Result<()> {
    tokio::task::spawn_blocking(move || {
        owner.read_restore(|records| records.require_alone(None))?;
        let floor = owner.restore_release_floor()?;
        restore::validate_plan(
            &plan,
            &restore::installed_releases(&supervisor, &root, floor)?,
        )
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

async fn edit<T: Send + 'static>(
    owner: &Arc<RuntimeOwner>,
    work: impl FnOnce(&mut restore::Records) -> restore::Result<T> + Send + 'static,
) -> restore::Result<T> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || owner.edit_restore(work))
        .await
        .map_err(|_| UNAVAILABLE)?
}

async fn blocking_read<T: Send + 'static>(
    owner: &Arc<RuntimeOwner>,
    work: impl FnOnce(&restore::Records) -> restore::Result<T> + Send + 'static,
) -> restore::Result<T> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || owner.read_restore(work))
        .await
        .map_err(|_| UNAVAILABLE)?
}

async fn status_snapshot(owner: &Arc<RuntimeOwner>) -> restore::Result<RestoreStatus> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        owner
            .restore
            .status_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let live = owner.restore.live();
        owner.read_restore(|records| records.status(&live))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

/// Keeps two workers, and a stray program, from mixing their steps. It's no border
/// against the person's own programs, which can do what `ck` can.
fn require_driver(owner: &Arc<RuntimeOwner>, ctx: &RouteCtx, run: &str) -> restore::Result<()> {
    if owner.restore.drives(ctx.connection_id, run) {
        Ok(())
    } else {
        Err(NOT_THE_DRIVER)
    }
}

fn read<T: DeserializeOwned>(frame: &Frame) -> restore::Result<T> {
    // Deserialization errors can contain a name or other data from a plan.
    serde_json::from_slice(&frame.body).map_err(|_| BAD_REQUEST)
}

fn refuse(frame: &Frame, error: Refusal) -> Result<Vec<Frame>, RouterError> {
    Ok(vec![control_error_body_frame(frame, error.body())?])
}

fn value(reply: impl Serialize) -> restore::Result<Value> {
    serde_json::to_value(reply).map_err(|_| UNAVAILABLE)
}
fn ack(op: &str) -> restore::Result<Value> {
    value(RestoreMutationReply { op: op.into() })
}
