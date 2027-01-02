use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use subc_control::restore::*;

use crate::{
    config_gate::runtime::RuntimeOwner,
    privileged_prompt::Question,
    restore::{
        self,
        seen::{CONNECTED_DEVICES, INVALID_REQUEST},
        Refusal, CREDENTIAL_VAULT, UNAVAILABLE,
    },
    supervise::SupervisorHandle,
};

use super::{
    control_error_body_frame, control_error_frame, control_flags, control_response_body_frame,
    response_version, ControlHandler, Frame, FrameType, RouteCtx, RouterError,
};

#[cfg(test)]
mod tests;
mod vault;
mod worker;

use vault::Vault;

const BACKUP_MODULE: &str = "engram";
/// How soon the driver asks again while modules are still stopping.
const WAIT_MS: u64 = 250;
/// How often the service looks whether an open restore has lost its worker.
const WORKER_INTERVAL: Duration = Duration::from_secs(10 * 60);
const RETENTION_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The worker gets time to finish its own stop, including ending a module
/// command, before the service kills the worker's entire process group.
const STOP_TIMEOUT: Duration = Duration::from_secs(5 * 60);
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
    RESTORE_SOURCE,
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
    RESTORE_BACKUP_SEEN,
    RESTORE_COMPUTERS_SEEN,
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
    record: String,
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
    pub(super) async fn confirm_restore_release(
        &self,
        ctx: &RouteCtx,
        frame: &Frame,
        module: &str,
        message: &str,
    ) -> Result<Result<(), Vec<Frame>>, RouterError> {
        if self
            .forwarding
            .module_id_for_connection(ctx.connection_id)
            .map_err(RouterError::Forwarding)?
            .is_some()
            || self
                .supervisor
                .registration_spawn(ctx.connection_id)
                .is_some()
            || self.claims.binding(ctx.connection_id).is_some()
        {
            return Ok(Err(refuse(frame, NOT_ALLOWED)?));
        }
        self.ask_restore(
            ctx,
            frame,
            Asked {
                op: subc_control::ops::SUPERVISOR_SET_ENABLED,
                title: "Start a module after a lost restore",
                label: "Start the module with its data as it is",
                record: "Confirm starting a module after a lost restore".into(),
                text: format!("{message} Start {module} anyway?"),
                more: Vec::new(),
            },
        )
        .await
    }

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
                    handler.start_workers(owner, connection_file).await;
                }))
            });
        let updates = self.updates.start_after_publication(connection_file);
        (updates, restore)
    }

    /// The one place that starts the worker of `ck`: after a yes, when the person
    /// lets a restore go on, after a restart of the service, and at once when a
    /// worker has ended without finishing.
    async fn start_workers(self, owner: Arc<RuntimeOwner>, connection_file: PathBuf) {
        let mut ticks = tokio::time::interval(WORKER_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut retention = tokio::time::interval(RETENTION_INTERVAL);
        retention.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut worker: Option<worker::Worker> = None;
        let mut stop_timer = None;
        let mut pending_worker_end = false;
        let mut wanted = false;
        let mut unreadable = false;
        loop {
            let mut count_time = false;
            let mut worker_ended = false;
            let deadline = stop_timer.as_ref().map(|(_, deadline)| *deadline);
            let ended = async {
                match worker.as_mut() {
                    Some(worker) => drop(worker.wait().await),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = ticks.tick() => wanted = true,
                _ = retention.tick() => count_time = true,
                () = owner.restore.wake.notified() => (),
                () = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => (),
                () = ended => {
                    worker = None;
                    worker_ended = true;
                    wanted = true;
                }
                () = tokio::time::sleep(Duration::from_secs(5)), if unreadable => (),
            }
            wanted |= owner.restore.worker_wanted();
            let _lifecycle = owner.restore.lifecycle.lock().await;
            if worker_ended {
                owner.restore.worker_ended();
                stop_timer = None;
                pending_worker_end = true;
            }
            let now = crate::clock::wall_now_ms();
            if let Some(module) = owner.restore.boot_start() {
                if !matches!(self.restore_vault(&owner), Vault::AvailableOrAbsent)
                    && edit(&owner, move |records| records.recover_start(&module))
                        .await
                        .is_err()
                {
                    unreadable = true;
                    continue;
                }
                owner.restore.boot_start_checked();
            }
            if count_time {
                let _ = edit(&owner, move |records| records.expire(now)).await;
            }
            if pending_worker_end {
                unreadable = edit(&owner, |records| records.stopped_worker_ended())
                    .await
                    .is_err();
                pending_worker_end = unreadable;
                if unreadable {
                    continue;
                }
            }
            if let Some(child) = worker.as_mut() {
                let target = blocking_read(&owner, |records| Ok(records.stop_target())).await;
                if let Ok(target) = target {
                    match target {
                        Some(target)
                            if stop_timer
                                .as_ref()
                                .is_some_and(|(active, _)| *active == target) =>
                        {
                            if deadline
                                .is_some_and(|deadline| deadline <= tokio::time::Instant::now())
                            {
                                stop_timer = None;
                                if child.end_group().is_err() {
                                    tracing::warn!("An unresponsive restore worker could not be stopped; the service will retry.");
                                    stop_timer = Some((
                                        target,
                                        tokio::time::Instant::now() + Duration::from_secs(5),
                                    ));
                                }
                            }
                        }
                        Some(target) => {
                            stop_timer = Some((target, tokio::time::Instant::now() + STOP_TIMEOUT))
                        }
                        None => stop_timer = None,
                    }
                } else if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
                    if let Some((_, deadline)) = stop_timer.as_mut() {
                        *deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    }
                }
                self.replay_restore_starts(&owner).await;
                continue;
            }
            self.replay_restore_starts(&owner).await;
            let launch = edit(&owner, move |records| records.launch(wanted, now)).await;
            // The store may be readable again soon.
            unreadable = launch.is_err();
            match launch {
                Ok(restore::Launch::Worker(run)) => {
                    wanted = false;
                    if let Some(program) = self.updates.ck() {
                        if let Ok((child, secret)) =
                            worker::Worker::spawn(program, &connection_file, &run).await
                        {
                            owner.restore.new_worker(run, secret);
                            worker = Some(child);
                        }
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
        // A second connection of a module, which it opened with a claim.
        let claimed = self.claims.binding(ctx.connection_id).is_some();
        let direct = module.is_none() && !registered_channel && !claimed;
        let allowed = match op {
            RESTORE_PREPARED | RESTORE_BACKUP_READY | RESTORE_BACKUP_SEEN => is_backup,
            RESTORE_COMPUTERS_SEEN => {
                module.as_deref() == Some(CONNECTED_DEVICES)
                    && self.reserved_module_launched(CONNECTED_DEVICES, ctx.connection_id)
            }
            RESTORE_RUN | RESTORE_ACTIVE | RESTORE_FORMATS => module.is_some() || claimed || direct,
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
            return refuse(&frame, restore::without_records(root));
        };
        if matches!(
            op,
            RESTORE_BACKUP_SEEN | RESTORE_COMPUTERS_SEEN | RESTORE_SOURCE
        ) {
            let result = (|| match op {
                RESTORE_BACKUP_SEEN => {
                    let request =
                        read::<RestoreBackupSeenRequest>(&frame).map_err(|_| INVALID_REQUEST)?;
                    owner.restore.seen().backup(request.backup)?;
                    ack(op)
                }
                RESTORE_COMPUTERS_SEEN => {
                    let request =
                        read::<RestoreComputersSeenRequest>(&frame).map_err(|_| INVALID_REQUEST)?;
                    owner
                        .restore
                        .seen()
                        .computers(request.account_id, request.computers)?;
                    ack(op)
                }
                _ => {
                    let request = read::<RestoreSourceRequest>(&frame)?;
                    let enabled = connected_devices_enabled(&self.supervisor);
                    let facts = owner.restore.seen().facts(
                        &request.backup,
                        self.machine_id.as_ref().map(|id| id.as_str()),
                        enabled,
                    )?;
                    value(facts.source)
                }
            })();
            return restore_response(&frame, result);
        }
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
        let enabled = connected_devices_enabled(&self.supervisor);
        let facts = match owner.restore.seen().confirm(
            &request.plan,
            self.machine_id.as_ref().map(|id| id.as_str()),
            enabled,
        ) {
            Ok(facts) => facts,
            Err(error) => return refuse(frame, error),
        };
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
        let prior_undo =
            match blocking_read(owner, |records| Ok(records.prior_undo_confirmed_at_ms())).await {
                Ok(prior) => prior,
                Err(error) => return refuse(frame, error),
            };
        let asked = Asked {
            op: RESTORE_BEGIN,
            title: "Bring back a computer",
            label: "Bring the backup back",
            record: restore::confirmation_record(&facts),
            text: restore::question(&request.plan, &facts, prior_undo),
            more: restore::review_sections(&request.plan, &facts),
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
        let check_first = match inspect_plan(
            owner.clone(),
            self.supervisor.clone(),
            root.clone(),
            request.plan.clone(),
        )
        .await
        {
            Ok(check_first) => check_first,
            Err(error) => return refuse(frame, error),
        };
        let source = owner.clone();
        let machine_id = self.machine_id.clone();
        let supervisor = self.supervisor.clone();
        let result = edit(owner, move |records| {
            let enabled = connected_devices_enabled(&supervisor);
            source.restore.seen().confirm(
                &request.plan,
                machine_id.as_ref().map(|id| id.as_str()),
                enabled,
            )?;
            restore::begin_folder(&root)?;
            let mut random = [0; 16];
            getrandom::getrandom(&mut random).map_err(|_| UNAVAILABLE)?;
            records.confirm_with_checks(
                &request.plan,
                &check_first,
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
            record: asked.record,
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
                    record: "Confirm taking back a restore".into(),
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
                let runtime = owner.clone();
                let blocks = owner.restore.fence_blocks_update();
                let (id, half_placed, waiting) = blocking_read(owner, move |records| {
                    let id = records.active_id().map(str::to_owned);
                    Ok((
                        id,
                        runtime.restore.half_placed(records),
                        records.waiting_modules(),
                    ))
                })
                .await
                // As for the status: without the settings record, the marks still say
                // whether a module's data may be half replaced.
                .map_err(|refusal| {
                    refusal.with_detail(serde_json::json!({ "blocks_update": blocks }))
                })?;
                let half_placed = half_placed?;
                let waiting = waiting?;
                let mut reply = RestoreActiveReply::new(id);
                // A module that lost its record and kept only its mark counts as half
                // placed, whatever a run says about it.
                let waiting = waiting.difference(&half_placed).cloned().collect();
                reply
                    .extra
                    .insert("half_placed".into(), half_placed.into_iter().collect());
                reply.extra.insert("waiting".into(), waiting);
                value(reply)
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
                status_snapshot(owner).await?.reply()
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
                let (run, rows, sentences) = request.into_rows();
                edit(owner, move |records| records.add_todo(run, rows, sentences)).await?;
                ack(op)
            }
            RESTORE_PROGRESS => {
                let request = read::<RestoreProgressRequest>(frame)?;
                require_driver(owner, ctx, &request.run)?;
                let (run, opening) = (request.run.clone(), request.opening);
                let (module, stop) =
                    blocking_read(owner, move |records| records.at_work(&run, opening)).await?;
                if let Some(module) = module {
                    owner.restore.progress(module, request);
                }
                value(RestoreProgressReply { stop })
            }
            RESTORE_DONE => {
                let request = read::<RestoreDoneRequest>(frame)?;
                require_driver(owner, ctx, &request.run)?;
                if let RestoreDoneResult::Refused { code, causes, .. } = &request.result {
                    if code != "stopped" && matches!(self.restore_vault(owner), Vault::Locked(_)) {
                        let retry = request.clone();
                        if edit(owner, move |records| records.retry_locked_start(&retry)).await? {
                            owner.restore.wake.notify_one();
                            return ack(op);
                        }
                    }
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
                edit(owner, move |records| records.done(request, now)).await?;
                owner.restore.wake.notify_one();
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
                let request = read::<RestoreDriveRequest>(frame).map_err(|_| NOT_ALLOWED)?;
                let id = request.run;
                if !owner.restore.worker_authenticates(&id, &request.secret) {
                    return Err(NOT_ALLOWED);
                }
                if !owner.restore.drives(ctx.connection_id, &id) {
                    if owner.restore.driven() {
                        return Err(ALREADY_DRIVEN);
                    }
                    let run = id.clone();
                    let locked = matches!(self.restore_vault(owner), Vault::Locked(_));
                    edit(owner, move |records| {
                        if locked {
                            records.recover_locked_start(&run)?;
                        }
                        records.drive(&run, request.journal_rows)
                    })
                    .await?;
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
                let worker_alive = owner.restore.has_worker(&id);
                let waiting = owner
                    .restore
                    .live()
                    .waiting_for_vault
                    .is_some_and(|(run, _)| run == id);
                let locked = matches!(self.restore_vault(owner), Vault::Locked(_));
                let release = edit(owner, move |records| {
                    let stopped_at_vault =
                        locked && (waiting || records.waiting_for_vault(&id, false)?);
                    let release = records.stop(&id, worker_alive, now)?;
                    if stopped_at_vault {
                        records.stopped_at_vault(&id)?;
                    }
                    Ok(release)
                })
                .await?;
                if !worker_alive {
                    self.apply_release(owner, release).await;
                }
                owner.restore.wake.notify_one();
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
            let vault = self.restore_vault(owner);
            let (might_wait, locked) = match &vault {
                Vault::Locked(_) => (true, true),
                Vault::Starting => (true, false),
                Vault::AvailableOrAbsent => (false, false),
            };
            let (run, install) = (id.clone(), root.clone());
            let storage_for_step = storage.clone();
            let next = edit(owner, move |records| {
                if might_wait && records.waiting_for_vault(&run, locked)? {
                    return Ok(None);
                }
                let storage =
                    |module: &str| Some(storage_for_step.as_ref()?.descriptor_for(module));
                records.next(&run, &install, storage, now).map(Some)
            })
            .await?;
            let Some(next) = next else {
                let (notice, why) = match vault {
                    Vault::Locked(summary) => (Some((id, summary)), WAITING_FOR_VAULT),
                    _ => (None, "vault_starting"),
                };
                owner.restore.vault_wait(notice);
                return Ok(RestoreNext::Wait {
                    ms: WAIT_MS,
                    why: why.into(),
                });
            };
            owner.restore.vault_wait(None);
            match next {
                restore::Next::Hold => self.hold_restore_modules(owner, &root, &id).await?,
                restore::Next::Stop(modules) => {
                    let stop = self.stop_restore_modules(modules);
                    owner.restore.stop_in_background(stop);
                }
                restore::Next::Ready(opening) => return Ok(RestoreNext::Ready { opening }),
                restore::Next::RetryStart(module) => {
                    if let Some(crate::daemon_config::StorageConfig::Sqlite { data_home }) = storage
                    {
                        let data = data_home.join("cortexkit").join(&module);
                        tokio::task::spawn_blocking(move || vault::clear_start_answer(&data))
                            .await.map_err(|_| UNAVAILABLE)?
                            .map_err(|error| {
                                tracing::warn!(%module, %error, "could not discard the answer to an earlier restore start");
                                UNAVAILABLE
                            })?;
                    }
                    let id = id.clone();
                    edit(owner, move |records| records.retried_start(&id, &module)).await?;
                }
                restore::Next::Step { step, start } => {
                    let start = BTreeSet::from_iter(start);
                    if self.start_restore_modules(owner, start).await {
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
                    let locked = matches!(self.restore_vault(owner), Vault::Locked(_));
                    edit(owner, move |records| {
                        if !locked || !records.retry_locked_start(&done)? {
                            records.done(done, now)?;
                        }
                        Ok(())
                    })
                    .await?;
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
    async fn start_restore_modules(
        &self,
        owner: &Arc<RuntimeOwner>,
        ids: BTreeSet<String>,
    ) -> bool {
        let mut started = true;
        let mut running = BTreeSet::new();
        for id in &ids {
            if let Some(module) = self.supervisor.get(id) {
                if self.supervisor.module_hold(id).is_some() {
                    started = false;
                    continue;
                }
                if !module.status().is_ok_and(|status| status.process_alive) {
                    started &= module.set_enabled(true).await.is_ok();
                }
                if module.status().is_ok_and(|status| status.process_alive) {
                    running.insert(id.clone());
                }
            }
        }
        if !running.is_empty() {
            let _ = edit(owner, move |records| {
                records.modules_started(&running);
                Ok(())
            })
            .await;
        }
        if !ids.is_empty() {
            let _ = self.registry.catalog_authority_changed();
        }
        started
    }

    async fn replay_restore_starts(&self, owner: &Arc<RuntimeOwner>) {
        if let Ok(ids) = blocking_read(owner, |records| Ok(records.modules_to_start())).await {
            if !self.start_restore_modules(owner, ids).await {
                tracing::warn!("A module couldn't start again after a restore.");
            }
        }
    }

    async fn apply_release(&self, owner: &Arc<RuntimeOwner>, release: restore::Release) {
        // A stop that is still going on would end a module that starts now.
        while let Some(None) = owner.restore.stopping().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !release.stop.is_empty() {
            let _ = self.stop_restore_modules(release.stop).await;
        }
        self.replay_restore_starts(owner).await;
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
                        if let Some(undo) = current.now.status.recent.first().filter(|row| {
                            row.state == RestoreStatusState::Undone
                                && owner.restore.has_worker(&row.run)
                                && last.as_ref().and_then(|last: &StatusSnapshot| {
                                    last.now.status.recent.first()
                                }) != Some(*row)
                        }) {
                            // The old data is recorded before releasing the parts. Before
                            // showing that result, give their enabled flags time to come back.
                            // Do not block a watch of another running restore.
                            if !current.now.status.run.as_ref().is_some_and(|run| {
                                run.run != undo.run && run.state == RestoreStatusState::Running
                            }) {
                                drop(
                                    tokio::time::timeout(
                                        Duration::from_secs(15),
                                        owner.restore.lifecycle.lock(),
                                    )
                                    .await,
                                );
                            }
                        }
                        let Ok(status) = current.json(&current.now) else {
                            break;
                        };
                        let event = serde_json::json!({ "kind": "status", "status": status });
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

fn connected_devices_enabled(supervisor: &SupervisorHandle) -> bool {
    supervisor.get(CONNECTED_DEVICES).map_or_else(
        || supervisor.is_configured(CONNECTED_DEVICES),
        |module| module.configured_enabled().unwrap_or(true),
    )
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
) -> restore::Result<BTreeSet<String>> {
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

/// A status with optional wire members added without changing the published structs.
#[derive(PartialEq)]
struct StatusSnapshot {
    now: RestoreStatusNow,
    backup_days: BTreeMap<String, u64>,
    sentences: restore::Sentences,
    waiting_for_vault: bool,
}

impl StatusSnapshot {
    fn reply(self) -> restore::Result<Value> {
        self.json(&RestoreStatusReply::from(self.now.clone()))
    }

    fn json(&self, status: &impl serde::Serialize) -> restore::Result<Value> {
        let mut status = value(status)?;
        let add = |row: &mut Value| {
            let day = row["run"].as_str().and_then(|id| self.backup_days.get(id));
            if let Some(day) = day {
                row["backup_made_at_ms"] = (*day).into();
            }
        };
        if let Some(run) = status.get_mut("run") {
            add(run);
            if self.waiting_for_vault {
                run["notice"] = WAITING_FOR_VAULT.into();
            }
            if let Some(sentence) = &self.sentences.run {
                run["sentence"] = sentence.as_str().into();
            }
            if let Some(rows) = run.get_mut("modules").and_then(Value::as_array_mut) {
                for row in rows {
                    let sentence = row["module"]
                        .as_str()
                        .and_then(|id| self.sentences.modules.get(id));
                    if let Some(sentence) = sentence {
                        row["sentence"] = sentence.as_str().into();
                    }
                }
            }
        }
        if let Some(rows) = status.get_mut("recent").and_then(Value::as_array_mut) {
            rows.iter_mut().for_each(add);
        }
        if let Some(rows) = status
            .get_mut("todo")
            .and_then(|todo| todo.get_mut("rows"))
            .and_then(Value::as_array_mut)
        {
            for row in rows {
                if let Some(sentence) = row["id"]
                    .as_str()
                    .and_then(|id| self.sentences.todo.get(id))
                {
                    row["sentence"] = sentence.as_str().into();
                }
            }
        }
        Ok(status)
    }
}

async fn status_snapshot(owner: &Arc<RuntimeOwner>) -> restore::Result<StatusSnapshot> {
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        owner
            .restore
            .status_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let live = owner.restore.live();
        let blocks = owner.restore.fence_blocks_update();
        let (mut now, backup_days, sentences) = owner
            .read_restore(|records| {
                let now = records.status(&live)?;
                let sentences = records.sentences(now.status.run.as_ref());
                Ok((now, records.backup_days()?, sentences))
            })
            // The settings record can be unreadable on just the computer that an update or
            // Setup repairs. The mark of a half-done module lies outside of that record.
            .map_err(|refusal| {
                refusal.with_detail(serde_json::json!({ "blocks_update": blocks }))
            })?;
        now.facts.blocks_update |= blocks;
        let waiting_for_vault = now.status.run.as_ref().is_some_and(|run| {
            run.state == RestoreStatusState::Running
                && live
                    .waiting_for_vault
                    .is_some_and(|(waiting, _)| run.run == waiting)
        });
        Ok(StatusSnapshot {
            now,
            backup_days,
            sentences,
            waiting_for_vault,
        })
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
