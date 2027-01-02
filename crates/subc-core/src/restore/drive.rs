//! The worker: it asks the service what to do, does it, and says how it went.
//! It never works out an order, a retry or what is left to do.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{BufRead as _, Read as _},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use cortexkit_restore::{
    answer::{Answer, AnswerResult},
    folder::{FolderError, Restored, RestoredStatus, PROGRESS_NAME, REFUSED_NAME, RESTORED_NAME},
    manifest::How,
    plan::{Plan, PlanModule},
    run::{Phase, Step},
};
use serde_json::json;
use subc_client_rs::SubcConsumer;
use subc_control::restore::{
    CauseGroup, RestoreDriveAnswer, RestoreDriveRequest, RestoreFormatsRequest, RestoreNext,
    RestoreOpenStep, RestoreOutcome, RestoreTodoRow, WAITING_FOR_RESTORE_START,
};

use super::{
    backup_run::{self, Preparation},
    control, copy,
    cut::cut,
    host::Local,
    journal::{DataBinding, Journal},
    plan::{Host as _, Installed},
    program,
    wait::{limit, Quiet},
    Refusal,
};

struct Worker<'a> {
    host: &'a Local,
    service: &'a SubcConsumer,
    journal: Journal,
    run: &'a str,
    folder: PathBuf,
    plan: Plan,
    installed_check: bool,
    record_lost: bool,
    /// Whether there was room for everything that is still missing. From then on, each
    /// download checks its own room.
    room_checked: bool,
    installed: BTreeMap<String, Installed>,
}

/// What a wait looks at: the opening it belongs to, and whether anything moves.
struct Wait {
    opening: u64,
    quiet: Quiet<String>,
}

/// The refusals below that come again however often the restore goes on, because they are
/// about the confirmed plan: it has to be taken back or planned anew. A new refusal whose
/// sentence says so belongs here, too.
pub(super) const NEEDS_NEW_PLAN: &[&str] = &[
    "loss_changed",
    "programs_changed",
    "remove_lost_unavailable",
    "settings_unavailable",
    "update_first",
];
/// What says that the plan no longer shows all that would be lost. The last two come from
/// a part. As long as nothing has changed here, `ck` doesn't go on after one of them.
pub(super) const LOSS_DIFFERS: &[&str] = &["loss_changed", "plan_changed", "undelivered"];

const START_NOTICE_AFTER: Duration = Duration::from_secs(60);

fn start_notice(answered: bool, elapsed: Duration, after: Duration) -> Option<&'static str> {
    (!answered && elapsed >= after).then_some(WAITING_FOR_RESTORE_START)
}

#[test]
fn restore_repairs_announces_silence_only_after_the_wait_and_until_the_part_answers() {
    let wait = Duration::from_millis(12);
    assert_eq!(start_notice(false, wait / 2, wait), None);
    assert_eq!(
        start_notice(false, wait, wait),
        Some("waiting_for_restore_start")
    );
    assert_eq!(start_notice(true, wait, wait), None);
}

pub(super) async fn work(host: &Local, run: &str) -> Result<(), Refusal> {
    let refused = || {
        Refusal::new(
            "restore_sender_not_allowed",
            "This connection can't make that restore request.",
        )
    };
    let mut secret = String::new();
    std::io::stdin()
        .lock()
        .take(65)
        .read_line(&mut secret)
        .map_err(|_| refused())?;
    let secret = secret.strip_suffix('\n').ok_or_else(refused)?;
    if secret.len() != 64
        || !secret
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(refused());
    }
    // The worker before this one may still be moving a file, and an update may
    // be under way. Neither takes long.
    let (_install, journal) = alone(host, run).await?;
    let service = &host.client;
    cut();
    let RestoreDriveAnswer { drive, record_lost } = service
        .restore_drive_run(
            &RestoreDriveRequest::new(run.into()).with_worker(secret.into(), journal.rows()),
        )
        .await
        .map_err(control::explain)?;
    cut();
    let (_, installed) = host.runtime_installation(drive.installed_check).await?;
    let folder = host.root.join("restores").join(run);
    crate::setup::file_modes::create_private_directory(&folder).map_err(|_| bad_folder())?;
    let mut worker = Worker {
        host,
        service,
        record_lost,
        room_checked: false,
        journal,
        run,
        folder,
        plan: drive.plan,
        installed_check: drive.installed_check,
        installed,
    };
    if worker.journal.rows() == 0 {
        let bindings = worker
            .plan
            .modules
            .iter()
            .map(|row| {
                let path = worker
                    .installed
                    .get(&row.module)
                    .and_then(|part| part.data.as_deref());
                let binding = path
                    .map(DataBinding::read)
                    .transpose()
                    .map_err(|_| bad_folder())?;
                Ok((row.module.as_str(), binding))
            })
            .collect::<Result<_, Refusal>>()?;
        worker
            .journal
            .bind_data(run, &drive.plan_sha256, &bindings)?;
    }
    let result = worker.go_on().await;
    if let Err(error) = &result {
        // This doesn't end the run. The service starts another worker.
        let causes = error.cause_rows();
        worker
            .journal
            .event("error", json!({"run":run,"causes":causes}))?;
    }
    result
}

async fn alone(host: &Local, run: &str) -> Result<(crate::setup::InstallHold, Journal), Refusal> {
    let quiet = Quiet::<()>::new(limit());
    loop {
        let busy = match super::run_cli::hold(host) {
            Ok(hold) => match Journal::open(&host.root, run) {
                Ok(journal) => return Ok((hold, journal)),
                Err(error) => error,
            },
            Err(error) => error,
        };
        let passes = matches!(busy.code.as_str(), "installer_busy" | "restore_running");
        if !passes || quiet.left().is_zero() {
            return Err(busy);
        }
        tokio::time::sleep(control::LOOK_AGAIN).await;
    }
}

impl Worker<'_> {
    async fn go_on(&mut self) -> Result<(), Refusal> {
        loop {
            match control::next(self.service, self.run)
                .await
                .map_err(control::explain)?
            {
                // `control::next` has waited already.
                RestoreNext::Wait { .. } => (),
                RestoreNext::Ready { opening } => {
                    self.ready(opening).await?;
                }
                RestoreNext::Step { step } => {
                    let lost = self.record_lost
                        && (step.step.phase == Phase::Undo
                            || (step.step.phase == Phase::Place && step.attempt > 1));
                    let done = if lost {
                        Err(Refusal::new("record_lost", "CortexKit has lost the record of what was moved in this restore. Nothing else was moved."))
                    } else {
                        self.step(&step).await
                    };
                    if let Err(refusal) = &done {
                        // Keep the worker's own diagnosis even when only the code goes to the service.
                        let _ = self.journal.event(
                            "refused",
                            json!({"module":step.step.module, "phase":step.step.phase,
                                "code":refusal.code, "said":refusal.message}),
                        );
                    }
                    self.done(step.opening, done.as_ref().err()).await?;
                }
                RestoreNext::End { outcome } => {
                    self.journal
                        .event("ended", json!({"run":self.run,"outcome":outcome}))?;
                    if outcome != RestoreOutcome::Stopped {
                        // The restore is over, whether or not Backup and Restore hears it.
                        let _ = backup_run::finish(self.host, self.run).await;
                    }
                    return Ok(());
                }
            }
        }
    }

    async fn done(&self, opening: u64, refusal: Option<&Refusal>) -> Result<(), Refusal> {
        control::done(
            self.service,
            self.run,
            opening,
            self.journal.rows(),
            refusal,
        )
        .await
        .map_err(control::explain)
    }

    fn wait(&self, opening: u64) -> Wait {
        Wait {
            opening,
            quiet: Quiet::new(limit()),
        }
    }

    /// Say that work goes on, and pause before the next look. A refusal means that
    /// the wait is over: the person wants to stop, or nothing has moved for too long.
    async fn look(
        &self,
        wait: &mut Wait,
        bytes: (Option<u64>, Option<u64>),
        what: Option<&str>,
        sign: String,
        quiet: impl FnOnce() -> Refusal,
    ) -> Result<(), Refusal> {
        wait.quiet.saw(sign);
        let stop = control::progress(self.service, self.run, wait.opening, bytes, what)
            .await
            .map_err(control::explain)?;
        if stop {
            return Err(Refusal::new("stopped", "The restore was asked to stop."));
        }
        if wait.quiet.left().is_zero() {
            return Err(quiet());
        }
        tokio::time::sleep(control::LOOK_AGAIN).await;
        Ok(())
    }

    /// Backup and Restore tells the service itself that the backup is ready.
    /// That can arrive later than its answer here.
    async fn ready(&self, opening: u64) -> Result<(), Refusal> {
        let mut wait = self.wait(opening);
        let mut refused = backup_run::ready(self.host, self.run).await.err();
        loop {
            match control::done(
                self.service,
                self.run,
                opening,
                self.journal.rows(),
                refused.as_ref(),
            )
            .await
            {
                Err(error)
                    if refused.is_none()
                        && control::error_body(&error)
                            .is_some_and(|body| body.code == "backup_not_ready") =>
                {
                    refused = self
                        .look(&mut wait, (None, None), None, String::new(), || {
                            backup_run::not_ready()
                        })
                        .await
                        .err();
                }
                done => return done.map_err(control::explain),
            }
        }
    }

    async fn step(&mut self, open: &RestoreOpenStep) -> Result<(), Refusal> {
        let step = &open.step;
        let Some(row) = self.plan.module(&step.module).cloned() else {
            return Err(match step.module.as_str() {
                "settings" => Refusal::new("settings_unavailable", "This CortexKit can't apply the settings in that restore plan. Make a new plan before continuing."),
                _ => removal_unavailable(),
            });
        };
        let mut wait = self.wait(open.opening);
        match step.phase {
            Phase::Here => {
                let _writing = self.writing(&mut wait).await?;
                self.here(&row, open.opening).await
            }
            Phase::Prepare => self.prepare(&row, step, &mut wait).await,
            Phase::Check => {
                let _writing = self.writing(&mut wait).await?;
                self.check(&row, step, open.opening).await
            }
            Phase::Place => {
                let _writing = self.writing(&mut wait).await?;
                self.place(&row, step, open.opening).await
            }
            Phase::Start => self.started(&row, &mut wait).await,
            Phase::Undo => {
                let _writing = self.writing(&mut wait).await?;
                self.undo(&row, step, open.opening).await
            }
        }
    }

    /// Nobody else writes to a module's files while this is held. A module's
    /// program inherits it, so it also lasts while such a program outlives the
    /// worker that called it.
    async fn writing(&self, wait: &mut Wait) -> Result<File, Refusal> {
        let unavailable = || {
            Refusal::new("still_writing", "A program of an earlier attempt still works on this part. Nothing else was changed. Try again when it has ended.")
        };
        let path = self.folder.join("writing.lock");
        let file = crate::setup::install_lock::open_lock_file(&path).map_err(|_| unavailable())?;
        let mut waited = false;
        while file.try_lock().is_err() {
            waited = true;
            self.look(
                wait,
                (None, None),
                Some(subc_control::restore::WAITING_FOR_RESTORE_COMMAND),
                String::new(),
                unavailable,
            )
            .await?;
        }
        if waited {
            let stop = control::progress(self.service, self.run, wait.opening, (None, None), None)
                .await
                .map_err(control::explain)?;
            if stop {
                return Err(Refusal::new("stopped", "The restore was asked to stop."));
            }
        }
        #[cfg(unix)]
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).map_err(|_| unavailable())?;
        Ok(file)
    }

    fn part(&self, row: &PlanModule) -> Result<&Installed, Refusal> {
        self.installed.get(&row.module).ok_or_else(|| {
            Refusal::new(
                "not_installed",
                if self.installed_check {
                    "This part isn't installed any more. Install it again, then continue."
                } else {
                    "This part isn't installed any more. Install it again, then take the restore back."
                },
            )
            .in_module(&row.module)
        })
    }

    /// The program that the plan was made for. Data that was confirmed for one
    /// version isn't given to another.
    fn checked_program(&mut self, row: &PlanModule) -> Result<PathBuf, Refusal> {
        let part = self.part(row)?;
        let hash = crate::setup::upgrade_assets::sha256_file(&part.program).ok();
        if let Some(known) = self.journal.program(&row.module) {
            if hash.as_deref() != Some(known) {
                return Err(Refusal::new("programs_changed", "The programs on this computer changed since this restore began. Take it back, then make a new plan.").in_module(&row.module));
            }
            return Ok(part.program.clone());
        }
        let listed = part.release.as_ref().is_some_and(|release| {
            release.version == row.version && release.executable_sha256 == hash
        });
        let Some(hash) = hash.filter(|_| listed) else {
            return Err(Refusal::new("update_first", "The programs on this computer don't match this plan. Update CortexKit and make a new plan.").in_module(&row.module));
        };
        let program = part.program.clone();
        self.journal
            .event("program", json!({"module":row.module,"sha256":hash}))?;
        Ok(program)
    }

    /// Whether what would be deleted here is still what the person confirmed.
    async fn here(&mut self, row: &PlanModule, opening: u64) -> Result<(), Refusal> {
        if row.how == How::Copy {
            return Ok(());
        }
        let program = self.checked_program(row)?;
        let answer = command(
            &mut self.journal,
            &program,
            row,
            self.run,
            Phase::Here,
            (None, None),
            (self.host, self.service, opening),
        )
        .await?;
        if self.plan.may_delete(&row.module, &answer.here_now).is_err() {
            return Err(Refusal::new(
                "loss_changed",
                "What would be lost has changed since you saw the plan. Make a new plan.",
            )
            .in_module(&row.module));
        }
        Ok(())
    }

    async fn prepare(
        &mut self,
        row: &PlanModule,
        _step: &Step,
        wait: &mut Wait,
    ) -> Result<(), Refusal> {
        let prepared = backup_run::prepared_bytes(self.host, self.run, &row.module).await?;
        if !self.room_checked {
            let others =
                backup_run::missing_of_others(self.host, self.run, &self.plan.modules, &row.module)
                    .await;
            let missing =
                others.saturating_add(backup_run::missing_bytes(row.bytes.unwrap_or(0), prepared));
            let free = self.host.download_disk()?.free_bytes;
            if missing > free {
                return Err(no_room(&row.module, missing, free));
            }
            self.room_checked = true;
        }
        loop {
            let (done, total) = match backup_run::prepare(self.host, self.run, &row.module).await? {
                Preparation::Prepared { .. } => return Ok(()),
                Preparation::Preparing {
                    bytes_done,
                    bytes_total,
                } => (bytes_done, bytes_total),
            };
            if let Some((done, total)) = done.zip(total) {
                let free = self.host.download_disk()?.free_bytes;
                let remaining = total.saturating_sub(done);
                if remaining > free {
                    return Err(no_room(&row.module, remaining, free));
                }
            }
            let sign = format!("{done:?} {total:?}");
            self.look(wait, (done, total), None, sign, || {
                Refusal::new("download_timed_out", "The download didn't go on for five minutes. Check your connection, then continue.").in_module(&row.module)
            })
            .await?;
        }
    }

    fn handoff(
        &self,
        row: &PlanModule,
        step: &Step,
    ) -> Result<cortexkit_restore::folder::Handoff, Refusal> {
        let handoff = copy::handoff(
            step.folder.as_deref().ok_or_else(bad_folder)?,
            undo_folder(step)?,
            self.run,
            row,
            step.document_sha256.as_deref().ok_or_else(bad_folder)?,
        )?;
        copy::check_source(&handoff, &self.plan)?;
        Ok(handoff)
    }

    async fn check(&mut self, row: &PlanModule, step: &Step, opening: u64) -> Result<(), Refusal> {
        let program = self.checked_program(row)?;
        if row.how == How::Copy {
            return self.checked_copy(row, step).await.map(drop);
        }
        self.handoff(row, step)?;
        let folder = step.folder.as_deref();
        let undo = step.undo.as_deref();
        let answer = command(
            &mut self.journal,
            &program,
            row,
            self.run,
            Phase::Check,
            (folder, undo),
            (self.host, self.service, opening),
        )
        .await?;
        self.journal.event(
            "checked",
            json!({"module":row.module,"needs_bytes":answer.needs_bytes}),
        )?;
        Ok(())
    }

    async fn checked_copy(
        &self,
        row: &PlanModule,
        step: &Step,
    ) -> Result<(copy::Checked, PathBuf), Refusal> {
        let data = self.part(row)?.data.clone().ok_or_else(bad_folder)?;
        check_storage(step, row, &data)?;
        let formats = self
            .service
            .restore_formats(&RestoreFormatsRequest::new())
            .await
            .map_err(control::explain)?;
        let installed = formats
            .modules
            .into_iter()
            .find(|part| part.module == row.module && part.version == row.version)
            .ok_or_else(|| Refusal::new("update_first", "CortexKit could not verify the installed data formats. Update CortexKit and make a new plan.").in_module(&row.module))?;
        let formats = installed
            .formats
            .into_iter()
            .chain(installed.stores)
            .map(|(name, number)| (name, u64::from(number)))
            .collect();
        let checked = copy::check(self.handoff(row, step)?, row, &formats)?;
        let folder = step.folder.as_deref().ok_or_else(bad_folder)?;
        let bytes = super::host::old_bytes(folder).map_err(|_| bad_folder())?;
        let free = super::host::disk_at(&data)?.free_bytes;
        if bytes > free {
            return Err(no_room(&row.module, bytes, free));
        }
        Ok((checked, data))
    }

    async fn place(&mut self, row: &PlanModule, step: &Step, opening: u64) -> Result<(), Refusal> {
        self.check_bound_data(row, step)?;
        let program = self.checked_program(row)?;
        let undo = made_undo_folder(step)?;
        if row.how != How::Running && self.journal.active_placement(&row.module).is_some() {
            return Err(journal_differs());
        }
        if row.how == How::Copy {
            let (checked, data) = self.checked_copy(row, step).await?;
            return checked.place(&mut self.journal, self.run, &data, undo);
        }
        self.handoff(row, step)?;
        if let Some((needed, data)) = self
            .journal
            .checked_bytes(&row.module)
            .zip(self.part(row)?.data.as_deref())
        {
            let free = super::host::disk_at(data)?.free_bytes;
            if needed > free {
                return Err(no_room(&row.module, needed, free));
            }
        }
        if row.how == How::Command {
            self.journal.placement(&row.module)?;
        }
        let folder = step.folder.as_deref();
        let answer = command(
            &mut self.journal,
            &program,
            row,
            self.run,
            Phase::Place,
            (folder, Some(undo)),
            (self.host, self.service, opening),
        )
        .await?;
        let nothing = answer.result == AnswerResult::Nothing;
        let sentence = (nothing && !answer.todo.is_empty()).then_some(&answer.sentence);
        self.journal.event(
            "place_answer",
            json!({"module":row.module,"nothing":nothing,"sentence":sentence}),
        )?;
        let mut sentences = BTreeMap::new();
        let tasks = answer.todo.into_iter().enumerate().map(|(index, cause)| {
            let module = cause.module.unwrap_or_else(|| row.module.clone());
            let code = &cause.code;
            let id = task_id(&format!("{}\n{module}\n{index}\n{code}", self.run));
            if let Some(sentence) = answer
                .extra
                .get("todo_sentences")
                .and_then(|words| words.get(code))
                .and_then(serde_json::Value::as_str)
                .and_then(subc_control::restore::refusal_sentence)
            {
                sentences.insert(id.clone(), sentence);
            }
            RestoreTodoRow {
                id,
                module,
                code: cause.code,
                group: cause.group,
                values: cause.values,
                done: false,
            }
        });
        let tasks = tasks.collect();
        self.add_tasks(tasks, sentences).await
    }

    /// Wait until the module that the service has just started is back: it runs,
    /// and it has taken its data over.
    async fn started(&mut self, row: &PlanModule, wait: &mut Wait) -> Result<(), Refusal> {
        let data = self.part(row)?.data.clone();
        let let_go = Instant::now();
        let mut answered = false;
        loop {
            let live = self.host.running(&row.module).await?;
            let status = match data.as_deref() {
                Some(data) => Some(read_start_status(data).await?),
                None => None,
            };
            let sign = match status {
                None | Some(RestoredStatus::TakenOver) if live => break,
                Some(RestoredStatus::Refused { code }) => {
                    // The code decides; without the rest the restore ends the same way.
                    let more = data
                        .as_deref()
                        .and_then(|data| Restored::refusal(data).ok().flatten());
                    return Err(Refusal::from_module(
                        &code,
                        "This part could not start with the backup's data.",
                        &row.module,
                    )
                    .with_the_parts_facts(
                        more.as_ref().map(|refusal| json!(refusal.values)),
                        more.as_ref().and_then(|refusal| refusal.causes.as_ref()),
                    ));
                }
                Some(RestoredStatus::Pending { progress }) => {
                    answered |= progress.is_some();
                    format!("{live} {progress:?}")
                }
                Some(RestoredStatus::TakenOver) => {
                    answered = true;
                    String::new()
                }
                _ => String::new(),
            };
            let what = start_notice(answered, let_go.elapsed(), START_NOTICE_AFTER);
            self.look(wait, (None, None), what, sign, || {
                Refusal::new(
                    "start_timed_out",
                    "This part didn't finish starting with the backup's data.",
                )
                .in_module(&row.module)
            })
            .await?;
        }
        let tasks = follow_up(&row.module, &self.plan)
            .iter()
            .map(|(code, group)| RestoreTodoRow {
                id: task_id(&format!("{}\n{code}", self.run)),
                module: super::CAUSE_OWNER.into(),
                code: (*code).into(),
                group: CauseGroup::from(*group),
                values: BTreeMap::new(),
                done: false,
            })
            .collect();
        self.add_tasks(tasks, BTreeMap::new()).await
    }

    /// A list of tasks that the service doesn't take is no reason to undo a restore.
    async fn add_tasks(
        &mut self,
        tasks: Vec<RestoreTodoRow>,
        sentences: BTreeMap<String, String>,
    ) -> Result<(), Refusal> {
        if tasks.is_empty() {
            return Ok(());
        }
        if let Err(error) = control::todo_add(self.service, self.run, tasks, sentences).await {
            let code = control::explain(error).code;
            self.journal.event("tasks_refused", json!({"code":code}))?;
        }
        Ok(())
    }

    async fn undo(&mut self, row: &PlanModule, step: &Step, opening: u64) -> Result<(), Refusal> {
        let Some(placement) = self.journal.active_placement(&row.module) else {
            // Without a placement nothing was moved, whatever the folders look like.
            // An undo that was cut off right after the last move only lacks its sign.
            return self.tell_undone(row);
        };
        let undo = undo_folder(step)?;
        self.check_bound_data(row, step)?;
        let part = self.part(row)?;
        if row.how == How::Copy {
            let data = part.data.clone().ok_or_else(bad_folder)?;
            check_storage(step, row, &data)?;
            let roots = copy::roots(&data, undo, self.run, placement)?;
            // Afterwards, nothing shows any more whether the module ran on the restored data.
            if let Some(restored) = self.journal.restored_at(placement) {
                if self.journal.untold_undo(&row.module).is_none()
                    && copy::was_taken_over(&data).map_err(|_| bad_folder())?
                {
                    self.journal.event(
                        "undo_to_tell",
                        json!({"module":row.module,"restored_at_ms":restored}),
                    )?;
                }
            }
            self.journal
                .undo_placement(&row.module, placement, &roots)?;
            return self.tell_undone(row);
        }
        made_undo_folder(step)?;
        let program = part.program.clone();
        let data = part.data.clone();
        if !self.journal.command_undone(placement) {
            command(
                &mut self.journal,
                &program,
                row,
                self.run,
                Phase::Undo,
                (None, Some(undo)),
                (self.host, self.service, opening),
            )
            .await?;
            self.journal
                .event("command_undone", json!({"placement":placement}))?;
        }
        if let Some(data) = &data {
            copy::put_answers_aside(data, undo).map_err(|_| bad_folder())?;
        }
        self.journal
            .event("placement_undone", json!({"module":row.module}))?;
        Ok(())
    }

    /// The module's old data is back in its folder, but it would take its next start for
    /// an ordinary one and catch up what the restored data may have done already.
    fn tell_undone(&mut self, row: &PlanModule) -> Result<(), Refusal> {
        let Some(restored) = self.journal.untold_undo(&row.module) else {
            return Ok(());
        };
        if let Some(data) = self.part(row)?.data.clone() {
            copy::leave_undone(&data, self.run, restored).map_err(|_| bad_folder())?;
        }
        self.journal
            .event("undo_told", json!({"module":row.module}))?;
        Ok(())
    }

    fn check_bound_data(&self, row: &PlanModule, step: &Step) -> Result<(), Refusal> {
        let data = self.part(row)?.data.as_deref();
        self.journal.check_data(&row.module, data)?;
        if let Some(data) = data.filter(|_| step.storage.is_some()) {
            check_storage(step, row, data)?;
        }
        Ok(())
    }
}

fn undo_folder(step: &Step) -> Result<&Path, Refusal> {
    step.undo.as_deref().ok_or_else(bad_folder)
}

fn made_undo_folder(step: &Step) -> Result<&Path, Refusal> {
    let path = undo_folder(step)?;
    subc_os::open_directory_nofollow_all(path).map_err(|_| bad_folder())?;
    Ok(path)
}

fn task_id(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("todo_{}", &format!("{:x}", Sha256::digest(text))[..32])
}

fn journal_differs() -> Refusal {
    Refusal::new("restore_record_unreadable", "CortexKit's own record of this restore doesn't say what was moved. Leave the data folders where they are and try again.")
}

fn check_storage(step: &Step, module: &PlanModule, data: &Path) -> Result<(), Refusal> {
    let storage = step.storage.as_ref().ok_or_else(bad_folder)?;
    if step.module != module.module
        || storage["module_id"] != module.module
        || storage["storage_namespace"]
            .as_str()
            .is_none_or(str::is_empty)
        || storage["isolation"]["kind"] != "module"
        || storage["backend"]["backend"] != "sqlite"
    {
        return Err(bad_folder());
    }
    let path = storage["backend"]["path"]
        .as_str()
        .map(Path::new)
        .ok_or_else(bad_folder)?;
    if !data.is_absolute()
        || super::host::resolve_data_root(path.parent().ok_or_else(bad_folder)?)
            .as_deref()
            .ok()
            != Some(data)
    {
        return Err(super::journal::data_moved(&module.module));
    }
    Ok(())
}

async fn command(
    journal: &mut Journal,
    program: &Path,
    row: &PlanModule,
    run: &str,
    phase: Phase,
    (folder, undo): (Option<&Path>, Option<&Path>),
    (host, service, opening): (&Local, &SubcConsumer, u64),
) -> Result<Answer, Refusal> {
    let bad_answer = || {
        Refusal::new(
            "module_restore_failed",
            "A part of CortexKit didn't give a complete restore answer.",
        )
        .in_module(&row.module)
    };
    let mut args = Vec::<OsString>::new();
    match phase {
        Phase::Here => args.push("--here".into()),
        Phase::Check | Phase::Place => {
            args.push(folder.ok_or_else(bad_answer)?.as_os_str().into());
            if phase == Phase::Check {
                args.push("--check".into());
            }
        }
        Phase::Undo => {
            args.push("--undo".into());
            args.push(undo.ok_or_else(bad_answer)?.as_os_str().into());
        }
        _ => return Err(bad_answer()),
    }
    args.extend(["--run".into(), run.into(), "--json".into()]);
    let settings = program::settings_for(row.how, &host.connection).ok_or_else(bad_answer)?;
    let stop = async {
        loop {
            if matches!(
                control::progress(service, run, opening, (None, None), None).await,
                Ok(true)
            ) {
                return;
            }
            tokio::time::sleep(control::LOOK_AGAIN).await;
        }
    };
    let answer = match program::invoke_until(program.into(), args, settings, stop).await {
        Ok(answer) => answer,
        Err(said) if said.stopped => {
            return Err(Refusal::new("stopped", "The restore was asked to stop."))
        }
        Err(said) => {
            let said = json!({"module":row.module, "phase":phase, "said":said});
            journal.event("bad_answer", said)?;
            return Err(bad_answer());
        }
    };
    if answer.result == AnswerResult::Refused {
        let mut error = Refusal::from_module(
            &answer.code,
            "A part of CortexKit refused to bring data back.",
            &row.module,
        )
        .with_the_parts_facts(
            answer.extra.get("values").cloned(),
            answer.extra.get("causes"),
        );
        if let Some(sentence) = subc_control::restore::refusal_sentence(&answer.sentence) {
            error.message = sentence.into();
            error.in_its_words = true;
        }
        return Err(error);
    }
    let expected = match phase {
        Phase::Here => AnswerResult::Nothing,
        Phase::Check => AnswerResult::WouldPlace,
        Phase::Place => AnswerResult::Placed,
        Phase::Undo => AnswerResult::Undone,
        _ => return Err(bad_answer()),
    };
    let fits = answer.result == expected
        // Also at the check: a second restore of the same backup may find that everything is here already.
        || (matches!(phase, Phase::Check | Phase::Place) && answer.result == AnswerResult::Nothing);
    // After an undo a program may also name where it put what it took back.
    let taken_back = undo
        .filter(|_| phase == Phase::Undo)
        .map(|undo| undo.join("taken-back"));
    let same_folder =
        answer.undo.is_none() || answer.undo.as_deref() == undo || answer.undo == taken_back;
    if !fits || !same_folder {
        let why = if fits {
            "it names another undo folder"
        } else {
            "its result doesn't belong to this step"
        };
        let said = json!({"why":why, "answer":answer});
        journal.event(
            "bad_answer",
            json!({"module":row.module, "phase":phase, "said":said}),
        )?;
        return Err(bad_answer());
    }
    Ok(answer)
}

/// What is left to do for the person after a module runs with the backup's data.
pub(super) fn follow_up(module: &str, plan: &Plan) -> &'static [(&'static str, &'static str)] {
    match module {
        "callosum" if plan.this_computer => &[],
        // The backup doesn't say which computer it came from, so nothing could remove that
        // computer from the account. It may still be there.
        "callosum" if plan.lost.is_none() => &[
            ("pair_phone", "sign_in"),
            ("remove_lost_computer", "sign_in"),
        ],
        "callosum" => &[("pair_phone", "sign_in")],
        "cingulate" => &[("look_at_permissions", "permission")],
        _ => &[],
    }
}

pub(super) fn removal_unavailable() -> Refusal {
    Refusal::new("remove_lost_unavailable", "This CortexKit can't yet remove a lost computer from your account during a restore. Remove it under Computers first, then start again.")
}

fn bad_folder() -> Refusal {
    Refusal::new(
        "folder_unreadable",
        "CortexKit could not verify the prepared backup files. Nothing was moved.",
    )
}

async fn read_start_status(data: &Path) -> Result<RestoredStatus, Refusal> {
    use tokio::time::{sleep_until, Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match RestoredStatus::read(data) {
            Ok(status) => return Ok(status),
            Err(FolderError::Io { path, message }) if cfg!(windows) => {
                let Some(marker) = [RESTORED_NAME, REFUSED_NAME, PROGRESS_NAME]
                    .into_iter()
                    .find(|name| path == data.join(name))
                else {
                    return Err(bad_folder());
                };
                // Windows can briefly reject reads while a CortexKit part replaces or deletes a marker.
                let now = Instant::now();
                if now < deadline {
                    sleep_until(deadline.min(now + Duration::from_millis(50))).await;
                    continue;
                }
                let reason = format!("CortexKit waited to read {marker} after this part started, but Windows still could not read it: {message}");
                let reason = crate::terminal_text::one_line(&reason);
                let mut refusal = bad_folder();
                refusal.values.insert(
                    "reason".into(),
                    json!(subc_control::restore::CauseValue::name(
                        reason
                            .chars()
                            .take(cortexkit_causes::MAX_VALUE_TEXT_CHARS)
                            .collect::<String>()
                    )),
                );
                refusal.message = reason.into();
                return Err(refusal);
            }
            Err(_) => return Err(bad_folder()),
        }
    }
}

fn no_room(module: &str, needed: u64, free: u64) -> Refusal {
    let mut error = Refusal::new(
        "no_room",
        "There isn't enough room to bring this data back. Free up space and try again.",
    )
    .in_module(module);
    error.values = BTreeMap::from([
        ("needed_bytes".into(), json!(needed)),
        ("free_bytes".into(), json!(free)),
    ]);
    error
}

#[cfg(all(test, windows))]
mod start_status_tests {
    use std::{fs, os::windows::fs::OpenOptionsExt as _};

    use tokio::time::{timeout, Duration};

    use super::*;

    fn locked_refusal(data: &Path) -> File {
        Restored::refuse_in(data, "fixture_refused").unwrap();
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(data.join(REFUSED_NAME))
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn restore_start_retries_a_sharing_violation_without_ignoring_a_refusal() {
        let data = tempfile::tempdir().unwrap();
        let held = locked_refusal(data.path());
        let status = read_start_status(data.path());
        tokio::pin!(status);
        assert!(timeout(Duration::from_millis(1), &mut status)
            .await
            .is_err());
        drop(held);
        assert_eq!(
            status.await.unwrap(),
            RestoredStatus::Refused {
                code: "fixture_refused".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn restore_start_reports_the_marker_and_error_if_it_stays_unreadable() {
        let data = tempfile::tempdir().unwrap();
        let _held = locked_refusal(data.path());
        let Err(FolderError::Io { message, .. }) = RestoredStatus::read(data.path()) else {
            panic!("the marker must be locked for reading");
        };
        assert!(message.contains("(os error 32)"), "{message}");
        let error = read_start_status(data.path()).await.unwrap_err();
        let causes = error.cause_rows();
        let cause = &causes[0];
        assert_eq!(cause.code, "folder_unreadable");
        let reason = format!("CortexKit waited to read {REFUSED_NAME} after this part started, but Windows still could not read it: {message}");
        assert_eq!(
            cause.values["reason"],
            subc_control::restore::CauseValue::name(reason)
        );
    }
}
