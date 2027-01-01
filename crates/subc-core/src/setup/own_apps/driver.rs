//! Connect's individual steps. The machine owns the cursor; the driver owns
//! the small recovery records that make individual writes repeatable.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::{
    discovery,
    entries::{self, App},
    journal::{self, Active, Completed, Step},
    machine::{Actions, Failure},
    pages::Survey,
    protocol::{self, MoveRequest, MoveState, Movement, OwnAppsParts, Refusal},
    record::{self, Claim, Lease, Marker},
    selection::{self, Candidate},
    settings::Approved,
    switch_files::{self, Edit, Target},
    work::{self, Waiting},
};
use crate::setup::{file_modes::SyncedTemporary, install_lock::InstallHold};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Search {
    SmallModel,
    LocalEngine,
    Keep,
}

pub(super) const ALREADY_CONNECTED: &str = "already_connected";

pub(super) trait Interaction {
    fn terminal(&self) -> bool;
    async fn project_notes(&mut self, _notes: BTreeSet<String>) -> Result<(), Refusal> {
        Ok(())
    }
    async fn choose(
        &mut self,
        apps: &[Claim],
        choices: Option<Search>,
        survey: Survey,
    ) -> Result<Search, Refusal>;
    fn waiting(&mut self, blocked: &[Waiting]);
    async fn ask_to_stop(&mut self) -> bool {
        false
    }
    fn notice(&mut self, _sentence: &str) {}
    fn progress(&mut self, movement: &Movement);
    fn changed(&mut self, path: &Path);
}

pub(super) trait SettingsParts: OwnAppsParts {
    async fn survey(&mut self, _apps: &[Claim], _moves_data: bool) -> Result<Survey, Refusal> {
        Ok(Survey::default())
    }

    fn disabled_tools(&self) -> Result<(bool, bool), Refusal> {
        Ok((false, false))
    }

    /// Returns only after the plan is approved (or, with protection off, in
    /// use). A lost reply must be resolved from the service before another ask.
    async fn settings(&mut self, plan: SettingsPlan<'_>) -> Result<Option<Approved>, Failure>;
    async fn undo_unapproved_settings(&mut self, id: &str) -> Result<(), Refusal>;
}

pub(super) struct SettingsPlan<'a> {
    pub(super) id: &'a str,
    pub(super) profiles: &'a [(App, String)],
    pub(super) search: Search,
    pub(super) moves_data: bool,
    pub(super) old_plugin_stays: bool,
    pub(super) previous: Option<&'a Approved>,
    pub(super) default_models: &'a BTreeMap<App, String>,
    pub(super) claims: &'a [Claim],
}

pub(super) struct Driver<'a, P, I> {
    pub(super) root: &'a Path,
    pub(super) manifest: &'a Path,
    pub(super) parts: &'a mut P,
    pub(super) ui: &'a mut I,
    pub(super) search: Option<Search>,
    pub(super) wait_minutes: u32,
    pub(super) lease: Option<Lease>,
    pub(super) approved: Option<Approved>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Work {
    pub(super) targets: Vec<Target>,
    pub(super) claims: Vec<Claim>,
    waits_for_closed: bool,
    moves_data: bool,
    old_plugin_stays: bool,
    search: Option<Search>,
    pub(super) profiles: Vec<(App, String)>,
    #[serde(default)]
    default_models: BTreeMap<App, String>,
}

impl Work {
    fn apps(&self) -> Vec<App> {
        self.claims.iter().map(|claim| claim.app).collect()
    }
}

pub(super) fn recovery_error() -> Refusal {
    Refusal::new(
        "unreadable_connect_work",
        "CortexKit couldn't read or save its notes about this move.",
    )
}

pub(super) fn validate_entry(
    root: &Path,
    app: App,
    row: &protocol::PersonalApp,
) -> Result<(), Refusal> {
    let expected = root.join("thalamus-harness/personal/app").join(app.wire());
    let filename = row.entry.file.file_name().and_then(|name| name.to_str());
    let valid = match app {
        App::OpenCode => {
            row.entry.key == "plugins"
                && matches!(filename, Some("opencode.jsonc" | "opencode.json"))
        }
        App::Pi => row.entry.key == "packages" && filename == Some("settings.json"),
    };
    if valid
        && row.config_dir.is_absolute()
        && row.entry.file.parent() == Some(&row.config_dir)
        && Path::new(&row.entry.value) == expected
    {
        Ok(())
    } else {
        Err(Refusal::new(
            "invalid_app_entry",
            "Third-Party Harnesses named a settings file that doesn't belong to this app. Nothing was changed.",
        ))
    }
}

pub(super) fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, Refusal> {
    entries::read(path)
        .map_err(|_| recovery_error())?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| recovery_error()))
        .transpose()
}

pub(super) fn save<T: Serialize + ?Sized>(path: &Path, work: &T) -> Result<(), Refusal> {
    let json = serde_json::to_vec(work).map_err(|_| recovery_error())?;
    SyncedTemporary::write_private(path, &json)
        .map_err(|_| recovery_error())?
        .replace(path)
        .map_err(|_| recovery_error())
}

impl<P: SettingsParts, I: Interaction> Driver<'_, P, I> {
    fn work_path(&self, active: &Active, file: &str) -> PathBuf {
        journal::directory(self.root).join(&active.id).join(file)
    }

    fn work(&self, active: &Active) -> Result<Work, Refusal> {
        load(&self.work_path(active, "work.json"))?.ok_or_else(recovery_error)
    }

    fn hold(&self) -> Result<InstallHold, Refusal> {
        InstallHold::take_now(self.manifest, "ck connect").map_err(|_| {
            Refusal::new(
                "install_busy",
                "Another command is changing this CortexKit installation.",
            )
        })
    }

    async fn look(&mut self, active: &Active) -> Result<(), Refusal> {
        let inventory = protocol::personal_apps(self.parts, self.ui.terminal()).await?;
        let (mut targets, mut claims, mut candidates) = (Vec::new(), Vec::new(), Vec::new());
        let mut old_plugin_stays = crate::mcp_apps::user_home()
            .is_some_and(|home| discovery::oh_my_pi(&home, |name| std::env::var_os(name)));
        for row in inventory.apps {
            let Some(app) = row.app() else { continue };
            if !row.supported {
                if active.requested.contains(&app) {
                    return Err(Refusal::with_code(
                        row.reason.as_deref().unwrap_or("app_unavailable"),
                    ));
                }
                candidates.push(Candidate {
                    app,
                    supported: false,
                    already_connected: false,
                    aft: false,
                    magic_context: false,
                });
                continue;
            }
            validate_entry(self.root, app, &row)?;
            let old = entries::read(&row.entry.file).map_err(|_| recovery_error())?;
            let (mut parts, installed) = entries::inspect(old.as_deref(), app, &row.entry.value)
                .map_err(|_| recovery_error())?;
            if app == App::OpenCode {
                old_plugin_stays |= discovery::open_code_one(&row.config_dir);
                if parts.aft {
                    (parts.bash_off, parts.apply_patch_off) = self.parts.disabled_tools()?;
                }
            }
            let marker = record::marker(self.root, app)?;
            candidates.push(Candidate {
                app,
                supported: true,
                already_connected: installed
                    && marker == Some(Marker::NewPlugin)
                    && !parts.aft
                    && !parts.magic_context,
                aft: parts.aft,
                magic_context: parts.magic_context,
            });
            claims.push(Claim {
                app,
                config_dir: row.config_dir,
                parts,
            });
            targets.push(Target {
                app,
                settings: row.entry.file,
                source: row.entry.value,
                parts,
                pin: switch_files::pin(old.as_deref()),
            });
        }
        let selected = selection::select(&candidates, &active.requested)?;
        if selected.apps.is_empty() {
            let connected: Vec<_> = candidates
                .iter()
                .filter(|row| row.already_connected)
                .filter(|row| active.requested.is_empty() || active.requested.contains(&row.app))
                .map(|row| work::app_name(row.app))
                .collect();
            if !connected.is_empty() {
                let verb = if connected.len() == 1 { "uses" } else { "use" };
                return Err(Refusal::new(
                    ALREADY_CONNECTED,
                    &format!(
                        "{} already {verb} the new CortexKit plugin.",
                        connected.join(" and ")
                    ),
                ));
            }
            return Err(Refusal::new(
                "no_app_to_connect",
                "There is no app to connect.",
            ));
        }
        claims.retain(|row| selected.apps.contains(&row.app));
        targets.retain(|row| selected.apps.contains(&row.app));
        save(
            &self.work_path(active, "work.json"),
            &Work {
                targets,
                claims,
                waits_for_closed: selected.waits_for_closed,
                moves_data: selected.moves_data,
                old_plugin_stays: selected.old_plugin_stays || old_plugin_stays,
                search: None,
                profiles: Vec::new(),
                default_models: BTreeMap::new(),
            },
        )
    }

    fn renew(&mut self, work: &Work, active: &Active) -> Result<(), Refusal> {
        if work.waits_for_closed {
            if let Some(lease) = &self.lease {
                lease.check()?;
            } else {
                let _hold = self.hold()?;
                self.lease = Some(Lease::begin(
                    self.root.to_owned(),
                    active.id.clone(),
                    work.claims.clone(),
                )?);
            }
        }
        Ok(())
    }

    async fn settings(&mut self, active: &Active, mut work: Work) -> Result<(), Failure> {
        if work.profiles.len() != work.claims.len() {
            let terminal = self.ui.terminal();
            let inventory = protocol::personal_apps(self.parts, terminal).await?;
            for claim in &work.claims {
                if work.profiles.iter().any(|(app, _)| *app == claim.app) {
                    continue;
                }
                let row = inventory
                    .apps
                    .iter()
                    .find(|row| {
                        row.supported
                            && row.app() == Some(claim.app)
                            && row.config_dir == claim.config_dir
                    })
                    .ok_or_else(recovery_error)?;
                let id = {
                    let _hold = self.hold()?;
                    protocol::ensure_profile(self.parts, row, terminal)
                        .await?
                        .profile_id
                };
                work.profiles.push((claim.app, id));
                if let Some(model) = &row.default_model {
                    work.default_models.insert(claim.app, model.name());
                }
                save(&self.work_path(active, "work.json"), &work)?;
            }
        }
        let approved = self
            .parts
            .settings(SettingsPlan {
                id: &active.id,
                profiles: &work.profiles,
                search: work.search.ok_or_else(recovery_error)?,
                moves_data: work.moves_data,
                old_plugin_stays: work.old_plugin_stays,
                previous: self.approved.as_ref(),
                default_models: &work.default_models,
                claims: &work.claims,
            })
            .await?;
        if approved.is_some() {
            self.approved = approved;
        }
        Ok(())
    }
}

impl<P: SettingsParts, I: Interaction> Actions for Driver<'_, P, I> {
    fn note_failure(&mut self, step: Step, error: &Refusal) {
        self.parts.note_failure(step, error);
    }

    fn previous_settings(&mut self, approved: Option<&Approved>) {
        self.approved = approved.cloned();
    }

    async fn apply(
        &mut self,
        step: Step,
        active: &Active,
        lock: &mut super::journal::Locked,
    ) -> Result<(), Failure> {
        if step == Step::Look {
            return self.look(active).await.map_err(Into::into);
        }
        let mut work = self.work(active)?;
        if matches!(
            step,
            Step::Record
                | Step::Move
                | Step::Settings
                | Step::LookAgain
                | Step::Switch
                | Step::Prove
        ) {
            // After a power cut the legacy-plugin lease may have expired. Keep
            // renewing it whenever a recovered operation proceeds.
            if step == Step::Record && work.waits_for_closed {
                work::require_closed(
                    self.parts,
                    &work.apps(),
                    self.ui.terminal(),
                    work.waits_for_closed,
                )
                .await?;
            }
            self.renew(&work, active)?;
        }
        match step {
            Step::Look => unreachable!(),
            Step::Ask => {
                if work.search.is_none() {
                    let survey = self.parts.survey(&work.claims, work.moves_data).await?;
                    work.search = Some(self.ui.choose(&work.claims, self.search, survey).await?);
                    let mut folders = discovery::project_folders();
                    let inventory = protocol::personal_apps(self.parts, self.ui.terminal()).await?;
                    folders.extend(discovery::running_folders(&inventory));
                    self.ui
                        .project_notes(discovery::project_plugins(folders))
                        .await?;
                    save(&self.work_path(active, "work.json"), &work)?;
                }
            }
            Step::Close if work.waits_for_closed => {
                work::wait_closed(
                    self.parts,
                    &work.apps(),
                    lock,
                    self.ui,
                    self.wait_minutes,
                    "ck connect",
                )
                .await?;
            }
            Step::Move if work.moves_data => {
                let result = work::start_move(self.parts, &active.id, &work.apps(), |step| {
                    self.ui.progress(step)
                })
                .await;
                match result {
                    Err(error) if error.code == "no_old_store" => {
                        work.moves_data = false;
                        save(&self.work_path(active, "work.json"), &work)?;
                    }
                    result => {
                        result?;
                    }
                }
            }
            Step::Settings => return self.settings(active, work).await,
            Step::LookAgain if work.moves_data => {
                work::recheck(
                    self.parts,
                    &active.id,
                    &work.apps(),
                    self.ui.terminal(),
                    |step| self.ui.progress(step),
                )
                .await?;
            }
            Step::Switch => {
                work::require_closed(
                    self.parts,
                    &work.apps(),
                    self.ui.terminal(),
                    work.waits_for_closed,
                )
                .await?;
                let path = self.work_path(active, "entries.json");
                let _hold = self.hold()?;
                let edits: Vec<Edit> = if let Some(edits) = load(&path)? {
                    edits
                } else {
                    let edits = work
                        .targets
                        .into_iter()
                        .map(Target::prepare)
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|error| edit_refusal(&error))?;
                    save(&path, &edits)?;
                    edits
                };
                switch_files::apply_all(&edits).map_err(|error| edit_refusal(&error))?;
            }
            Step::Prove => {
                work::prove(
                    self.parts,
                    &work.profiles,
                    self.ui.terminal(),
                    work.waits_for_closed,
                )
                .await?;
            }
            Step::Finish => {
                if work.moves_data {
                    let status = protocol::movement(self.parts, &active.id, MoveRequest::Status)
                        .await
                        .map_err(Failure::Uncertain)?;
                    if status.state != MoveState::Switched {
                        work::require_closed(
                            self.parts,
                            &work.apps(),
                            self.ui.terminal(),
                            work.waits_for_closed,
                        )
                        .await?;
                        status.check_account()?;
                        if status.state != MoveState::Ready || status.checked_at_ms.is_none() {
                            return Err(Refusal::new(
                                "move_not_checked",
                                "The move isn't ready to switch.",
                            )
                            .into());
                        }
                        let reply =
                            match protocol::movement(self.parts, &active.id, MoveRequest::Switched)
                                .await
                            {
                                Err(error) if error.code == "already_switched" => {
                                    protocol::movement(self.parts, &active.id, MoveRequest::Status)
                                        .await
                                        .map_err(Failure::Uncertain)?
                                }
                                reply => reply?,
                            };
                        if reply.state != MoveState::Switched {
                            return Err(Failure::Uncertain(Refusal::new(
                                "switch_unconfirmed",
                                "CortexKit couldn't confirm that the move was switched.",
                            )));
                        }
                    }
                } else if !self
                    .finish_committed(active)
                    .await
                    .map_err(Failure::Uncertain)?
                {
                    work::require_closed(
                        self.parts,
                        &work.apps(),
                        self.ui.terminal(),
                        work.waits_for_closed,
                    )
                    .await?;
                }
                self.lease = None;
                let _hold = self.hold().map_err(Failure::Uncertain)?;
                record::publish_switch(self.root, &active.id, &work.claims, work.moves_data)
                    .map_err(Failure::Uncertain)?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn finish_committed(&mut self, active: &Active) -> Result<bool, Refusal> {
        let work = self.work(active)?;
        if work.moves_data {
            let status = protocol::movement(self.parts, &active.id, MoveRequest::Status).await?;
            Ok(status.state == MoveState::Switched)
        } else {
            for app in work.apps() {
                if record::marker(self.root, app)? == Some(Marker::NewPlugin) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }

    async fn undo(&mut self, step: Step, active: &Active) -> Result<(), Refusal> {
        let work = self.work(active)?;
        match step {
            Step::Switch => {
                if let Some(edits) = load::<Vec<Edit>>(&self.work_path(active, "entries.json"))? {
                    let _hold = self.hold()?;
                    let mut failure = None;
                    for edit in edits.iter().rev() {
                        if let Err(error) = edit.undo() {
                            if error.reason == entries::Refusal::Changed {
                                self.ui.changed(&error.path);
                            } else {
                                failure = Some(edit_refusal(&error));
                            }
                        }
                    }
                    if let Some(error) = failure {
                        return Err(error);
                    }
                }
            }
            Step::Settings => {
                // This call is scoped to the current move. Settings approved
                // already belong to the person and are kept for the next try.
                self.parts.undo_unapproved_settings(&active.id).await?;
            }
            Step::Move if work.moves_data => work::give_up(self.parts, &active.id).await?,
            Step::Record => {
                self.lease = None;
                let _hold = self.hold()?;
                record::erase_moving(self.root, &active.id, &work.claims)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn completed(&mut self, active: &Active) -> Result<Completed, Refusal> {
        let work = self.work(active)?;
        Ok(Completed {
            id: active.id.clone(),
            apps: work.apps(),
            moved_data: work.moves_data,
        })
    }

    fn approved_settings(&self) -> Option<Approved> {
        self.approved.clone()
    }

    async fn pause(&mut self, active: &Active) -> Result<(), Refusal> {
        if active.position.step().number() >= Step::Record.number() {
            let work = self.work(active)?;
            self.lease = None;
            let _hold = self.hold()?;
            record::erase_moving(self.root, &active.id, &work.claims)?;
        }
        Ok(())
    }
}

pub(super) fn edit_refusal(error: &switch_files::Problem) -> Refusal {
    let path = protocol::terminal_name(&error.path.to_string_lossy());
    if error.reason == entries::Refusal::Changed {
        Refusal::new(
            "app_file_changed",
            &format!("{path} changed while CortexKit was working."),
        )
    } else {
        Refusal::new(
            "app_file_unavailable",
            &format!("CortexKit couldn't update {path}."),
        )
    }
}
