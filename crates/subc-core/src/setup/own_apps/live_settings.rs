use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{
    connection::{Parts, SettingsControl, Transport},
    discovery,
    driver::{self, Search, SettingsParts, SettingsPlan},
    engine,
    entries::{self, App},
    journal,
    machine::Failure,
    pages::{self, Choice, Presentation, Question, Survey},
    protocol::{self, OldSettings, OwnAppsParts, Refusal},
    record::Claim,
    settings::{
        self,
        transaction::{ModuleEdit, Staged},
        Approved, FileEdit,
    },
    vault::{self, LegacyKey},
};

const AFT: &str = "aft";
const CONTEXT: &str = "magic-context";
const APP_SETTINGS: &str = "thalamus-harness";
const ROUTING: &str = "striatum";

pub(super) struct Live<'a, T, P> {
    pub(super) wire: Parts<'a, T>,
    pub(super) root: &'a Path,
    pub(super) manifest: &'a Path,
    pub(super) config: &'a Path,
    pub(super) ui: &'a P,
    pub(super) yes: bool,
    pub(super) setup_search: bool,
    pub(super) key_left_in: Option<String>,
    pub(super) missing_keys: BTreeSet<String>,
    pub(super) projects_left: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Work {
    transaction: Staged,
    aft_keys: BTreeMap<String, String>,
    context_keys: BTreeMap<String, String>,
    key_left_in: Option<PathBuf>,
    #[serde(default)]
    missing_keys: BTreeSet<String>,
}

impl<T: Transport, P> OwnAppsParts for Live<'_, T, P> {
    fn service_environment(&self) -> bool {
        self.wire.service_environment()
    }

    fn note_failure(&mut self, step: super::journal::Step, error: &Refusal) {
        self.wire.note_failure(step, error);
    }

    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Refusal> {
        self.wire.call(module, method, params, timeout).await
    }
}

impl<T: Transport, P: Presentation> SettingsParts for Live<'_, T, P> {
    fn disabled_tools(&self) -> Result<(bool, bool), Refusal> {
        let doc = read_doc(&self.file(AFT, false))?;
        let disabled = |tool: &str| {
            doc["disabled_tools"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == tool))
        };
        Ok((disabled("bash"), disabled("apply_patch")))
    }
    async fn survey(&mut self, claims: &[Claim], moves_data: bool) -> Result<Survey, Refusal> {
        let apps: Vec<_> = claims.iter().map(|row| row.app).collect();
        let mut survey = Survey::default();
        if moves_data {
            let report = protocol::old_settings(&mut self.wire, &apps, None).await?;
            self.unreadable_notice(&report)?;
            if let Some(lost) = report.report["lost"].as_array() {
                survey.conditional_notes = lost.iter().any(|row| row == "conditional_notes");
                survey.pi_todos = lost.iter().any(|row| row == "pi_todo");
                survey.small_model = lost.iter().any(|row| row == "local_embedding");
            }
            // Without settings of its own, the old plugin searches with its
            // built-in model.
            survey.small_model |= report.report.is_null();
        }
        if claims.iter().any(|claim| claim.parts.aft) {
            survey.small_model |= aft_has_small_model(&read_doc(&self.current_file(AFT)?)?);
        }
        if survey.small_model {
            survey.engine = engine::models(&mut self.wire)
                .await?
                .map(|models| models.offer());
        }
        Ok(survey)
    }

    async fn settings(&mut self, plan: SettingsPlan<'_>) -> Result<Option<Approved>, Failure> {
        let path = self.work_path(plan.id);
        let mut work = match driver::load(&path)? {
            Some(work) => work,
            None => {
                let work = self.prepare(&plan).await?;
                if work.transaction.files.is_empty() {
                    return match plan.previous {
                        Some(previous) if previous.matches_files()? => Ok(Some(previous.clone())),
                        _ => Ok(None),
                    };
                }
                driver::save(&path, &work)?;
                // The recovery file contains the ids, but never the credentials.
                // Only deposit a key once its id can be recovered after a crash.
                work
            }
        };
        if work.transaction.is_prepared() {
            self.deposit(&mut work).await?;
            driver::save(&path, &work)?;
        }
        let Work {
            transaction,
            aft_keys,
            context_keys,
            key_left_in,
            missing_keys,
        } = &mut work;
        let receipt = transaction
            .apply(
                &mut SettingsControl {
                    wire: self.wire.wire,
                    manifest: self.manifest,
                    waiting: |text: &str| pages::notice(self.ui, text),
                    changed: |path: &Path| pages::changed(self.ui, path),
                },
                |transaction| {
                    driver::save(
                        &path,
                        &Saved {
                            transaction,
                            aft_keys,
                            context_keys,
                            key_left_in,
                            missing_keys,
                        },
                    )
                },
            )
            .await?;
        self.key_left_in = key_left_in
            .as_ref()
            .map(|path| protocol::terminal_name(&path.to_string_lossy()));
        self.missing_keys = missing_keys.clone();
        if self.missing_keys.len() == aft_keys.len() + context_keys.len() {
            self.key_left_in = None;
        }
        Ok(Some(receipt))
    }

    async fn undo_unapproved_settings(&mut self, id: &str) -> Result<(), Refusal> {
        let path = self.work_path(id);
        let Some(mut work) = driver::load::<Work>(&path)? else {
            return Ok(());
        };
        let Work {
            transaction,
            aft_keys,
            context_keys,
            key_left_in,
            missing_keys,
        } = &mut work;
        let mut edited = false;
        let restored = transaction
            .undo_unapproved(
                &mut SettingsControl {
                    wire: self.wire.wire,
                    manifest: self.manifest,
                    waiting: |text: &str| pages::notice(self.ui, text),
                    changed: |path: &Path| {
                        edited = true;
                        pages::changed(self.ui, path);
                    },
                },
                |transaction| {
                    driver::save(
                        &path,
                        &Saved {
                            transaction,
                            aft_keys,
                            context_keys,
                            key_left_in,
                            missing_keys,
                        },
                    )
                },
            )
            .await?;
        if restored && !edited && !transaction.created_keys.is_empty() {
            let auth = vault::adjacent()?;
            for id in &transaction.created_keys {
                vault::remove_created(&auth, id).await?;
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct Saved<'a> {
    transaction: &'a Staged,
    aft_keys: &'a BTreeMap<String, String>,
    context_keys: &'a BTreeMap<String, String>,
    key_left_in: &'a Option<PathBuf>,
    missing_keys: &'a BTreeSet<String>,
}

impl<T: Transport, P: Presentation> Live<'_, T, P> {
    fn work_path(&self, id: &str) -> PathBuf {
        journal::directory(self.root).join(id).join("settings.json")
    }

    fn back_path(&self, id: &str) -> PathBuf {
        journal::directory(self.root)
            .join(id)
            .join("back-settings.json")
    }

    pub(super) async fn consolidate(&mut self) -> Result<bool, Refusal> {
        let path = self.clean_up_path();
        let mut transaction = if let Some(transaction) = driver::load::<Staged>(&path)? {
            if transaction.is_approved() {
                return Ok(true);
            }
            transaction
        } else {
            let mut files = Vec::new();
            for module in [AFT, CONTEXT] {
                let alternate = self.file(module, true);
                let Some(converted) = FileEdit::read(&alternate)? else {
                    continue;
                };
                let original = self.file(module, false);
                let before = FileEdit::read(&original)?;
                let before_backup = if let Some(bytes) = before.as_ref() {
                    let backup = self.config.join(format!("{module}.jsonc.before-clean-up"));
                    match FileEdit::read(&backup)? {
                        Some(saved) if saved == *bytes => (),
                        Some(_) => return Err(settings::io()),
                        None => entries::apply(&backup, None, bytes).map_err(|_| settings::io())?,
                    }
                    Some(settings::SavedFile::new(backup, bytes))
                } else {
                    None
                };
                files.push(ModuleEdit {
                    module: module.into(),
                    alternate: false,
                    edit: FileEdit {
                        path: original,
                        before: None,
                        after: Some(converted.clone()),
                        before_backup,
                        after_backup: None,
                    },
                });
                files.push(ModuleEdit {
                    module: module.into(),
                    alternate: true,
                    edit: FileEdit {
                        path: alternate,
                        before: Some(converted),
                        after: None,
                        before_backup: None,
                        after_backup: None,
                    },
                });
            }
            if files.is_empty() {
                return Ok(true);
            }
            let transaction = Staged::new(files, Vec::new());
            driver::save(&path, &transaction)?;
            transaction
        };
        let mut control = SettingsControl {
            wire: self.wire.wire,
            manifest: self.manifest,
            waiting: |text: &str| pages::notice(self.ui, text),
            changed: |path: &Path| super::back_pages::changed_settings(self.ui, path),
        };
        let save = |transaction: &Staged| driver::save(&path, transaction);
        let approved = match transaction.apply(&mut control, save).await {
            Ok(_) => true,
            Err(_) => !transaction.undo_unapproved(&mut control, save).await?,
        };
        if !approved {
            let bytes = entries::read(&path)
                .map_err(|_| settings::io())?
                .ok_or_else(settings::io)?;
            entries::apply_delete(&path, &bytes).map_err(|_| settings::io())?;
        }
        Ok(approved)
    }

    fn clean_up_path(&self) -> PathBuf {
        journal::directory(self.root).join("clean-up-settings.json")
    }

    pub(super) fn back_settings_kept(&self, id: &str) -> Result<bool, Refusal> {
        Ok(driver::load::<BackSettings>(&self.back_path(id))?
            .is_some_and(|work| work.kept == Some(true)))
    }

    pub(super) async fn go_back(
        &mut self,
        id: &str,
        jobs: &[journal::SettingsBack],
    ) -> Result<bool, Refusal> {
        let path = self.back_path(id);
        let mut work = match driver::load::<BackSettings>(&path)? {
            Some(work) => work,
            None => {
                let mut files = BTreeMap::<PathBuf, ModuleEdit>::new();
                let mut keys = BTreeSet::new();
                let consolidation =
                    driver::load::<Staged>(&self.clean_up_path())?.filter(Staged::is_approved);
                for job in jobs.iter().rev() {
                    let Some(old) = driver::load::<Work>(&self.work_path(&job.move_id))? else {
                        continue;
                    };
                    let source: driver::Work = driver::load(
                        &journal::directory(self.root)
                            .join(&job.move_id)
                            .join("work.json"),
                    )?
                    .ok_or_else(driver::recovery_error)?;
                    let profiles = source
                        .profiles
                        .iter()
                        .filter(|(app, _)| job.apps.contains(app))
                        .map(|(_, id)| id.as_str())
                        .collect();
                    keys.extend(
                        old.transaction
                            .created_keys
                            .into_iter()
                            .filter(|id| !old.missing_keys.contains(id)),
                    );
                    for row in old.transaction.files {
                        let member = match row.module.as_str() {
                            AFT if !job.aft => continue,
                            AFT if row.alternate => "",
                            AFT => "semantic",
                            CONTEXT if row.alternate => "",
                            APP_SETTINGS => "personal_apps",
                            ROUTING => "personal_models",
                            _ => return Err(settings::io()),
                        };
                        let path = &row.edit.path;
                        if path != &self.file(&row.module, true)
                            && path != &self.file(&row.module, false)
                        {
                            return Err(settings::io());
                        }
                        let current = if let Some(prior) = files.get(path) {
                            prior.edit.after.clone()
                        } else {
                            FileEdit::read(path)?
                        };
                        if row.alternate && current.is_none() {
                            // Clean-up moved the alternate into the ordinary
                            // file. The old bytes are in its pinned backup.
                            let original = self.file(&row.module, false);
                            if let Some(moved) = consolidation.as_ref().and_then(|stage| {
                                stage.files.iter().find(|edit| {
                                    edit.edit.path == original && edit.edit.after == row.edit.after
                                })
                            }) {
                                let current = FileEdit::read(&original)?;
                                if current == moved.edit.after {
                                    files.entry(original.clone()).or_insert_with(|| ModuleEdit {
                                        module: row.module.clone(),
                                        alternate: false,
                                        edit: FileEdit {
                                            path: original,
                                            before: current,
                                            after: None,
                                            before_backup: None,
                                            after_backup: moved.edit.before_backup.clone(),
                                        },
                                    });
                                } else {
                                    super::back_pages::changed_settings(self.ui, &original);
                                }
                                continue;
                            }
                        }
                        let (after, changed) = settings::inverse::revert(
                            &row.edit,
                            current.clone(),
                            member,
                            &profiles,
                        )?;
                        if changed {
                            super::back_pages::changed_settings(self.ui, path);
                        }
                        if current == after {
                            continue;
                        }
                        if let Some(prior) = files.get_mut(path) {
                            prior.edit.after = after;
                        } else {
                            files.insert(
                                path.clone(),
                                ModuleEdit {
                                    module: row.module,
                                    alternate: row.alternate,
                                    edit: FileEdit {
                                        path: path.clone(),
                                        before: current,
                                        after,
                                        before_backup: None,
                                        after_backup: None,
                                    },
                                },
                            );
                        }
                    }
                }
                for id in &keys {
                    super::back_pages::key(self.ui, id);
                }
                let files = files
                    .into_values()
                    .filter(|row| {
                        row.edit.before != row.edit.after || row.edit.after_backup.is_some()
                    })
                    .collect();
                let work = BackSettings {
                    transaction: Staged::new(files, Vec::new()),
                    kept: None,
                };
                driver::save(&path, &work)?;
                work
            }
        };
        if let Some(kept) = work.kept {
            return Ok(!kept);
        }
        if work.transaction.files.is_empty() {
            return Ok(true);
        }
        let mut control = SettingsControl {
            wire: self.wire.wire,
            manifest: self.manifest,
            waiting: |text: &str| pages::notice(self.ui, text),
            changed: |path: &Path| super::back_pages::changed_settings(self.ui, path),
        };
        let mut save = |transaction: &Staged| {
            driver::save(
                &path,
                &SavedBackSettings {
                    transaction,
                    kept: None,
                },
            )
        };
        let applied = match work.transaction.apply(&mut control, &mut save).await {
            Ok(_) => true,
            Err(_) => {
                // A refusal must not undo the app edits. If the approval is
                // still unresolved, leave its staged plan for a later retry.
                match work.transaction.undo_unapproved(&mut control, save).await {
                    Ok(restored) => !restored,
                    Err(_) => false,
                }
            }
        };
        work.kept = Some(!applied);
        driver::save(&path, &work)?;
        Ok(applied)
    }

    fn file(&self, module: &str, alternate: bool) -> PathBuf {
        settings_file(self.config, module, alternate)
    }

    fn current_file(&self, module: &str) -> Result<PathBuf, Refusal> {
        current_file(self.config, module)
    }

    /// What Magic Context leaves to the app in the person's own chats. It comes from the
    /// settings file as it is now, so a continued run says it, too.
    pub(super) fn own_chats_sentence(&self) -> Option<&'static str> {
        let file = self.current_file(CONTEXT).ok()?;
        own_chats_sentence(&read_doc(&file).ok()?)
    }

    fn unreadable_notice(&self, old: &OldSettings) -> Result<(), Refusal> {
        if let Some(unreadable) = &old.unreadable {
            if unreadable.file != self.file(CONTEXT, false) {
                return Err(settings::bad_report());
            }
            let path = protocol::terminal_name(&unreadable.file.to_string_lossy());
            pages::notice(self.ui, format!("CortexKit can't read {path}, so nothing from it is brought over. The old plugin couldn't read it either."));
        }
        Ok(())
    }

    async fn prepare(&mut self, plan: &SettingsPlan<'_>) -> Result<Work, Failure> {
        let mut files = Vec::new();
        let mut context_keys = BTreeMap::new();
        let mut aft_keys = BTreeMap::new();
        let mut key_left_in = None;
        let apps: Vec<_> = plan.profiles.iter().map(|(app, _)| *app).collect();
        let moves_aft = plan.claims.iter().any(|claim| claim.parts.aft);
        let old = if plan.claims.iter().any(|claim| claim.parts.magic_context) {
            let old =
                protocol::old_settings(&mut self.wire, &apps, plan.moves_data.then_some(plan.id))
                    .await?;
            self.unreadable_notice(&old)?;
            Some(old)
        } else {
            None
        };
        if let Some(old) = &old {
            let project_folders = old
                .projects
                .iter()
                .flat_map(|project| project.folders.iter().cloned());
            pages::project_notes(
                self.ui,
                self.yes,
                discovery::project_plugins(project_folders),
            )
            .await?;
        }
        let project_choices = match &old {
            Some(old) if !old.report.is_null() => projects(self.ui, self.yes, old).await?,
            _ => ProjectChoices::default(),
        };
        self.projects_left = project_choices.left;
        let search = self.prepare_search(plan.search).await?;
        if let Some(old) = &old {
            if !old.report.is_null() {
                let profiles = plan
                    .profiles
                    .iter()
                    .map(|(app, id)| settings::Profile {
                        app: *app,
                        id,
                        default_model: plan.default_models.get(app).map(String::as_str),
                    })
                    .collect::<Vec<_>>();
                let moved =
                    settings::model_profiles(&old.report, &profiles, &project_choices.approved)?;
                if !moved.is_empty() {
                    add(
                        &mut files,
                        ROUTING,
                        false,
                        FileEdit::setting(
                            self.current_file(ROUTING)?,
                            "personal_models",
                            |previous| settings::merge_models(previous, moved),
                        )?,
                    );
                }
            }
            let alternate = self.file(CONTEXT, true);
            if let Some(body) = old.report.get("settings") {
                if FileEdit::read(&alternate)?.is_none() {
                    let mut migrated = body.clone();
                    if !migrated.is_object() {
                        return Err(settings::bad_report().into());
                    }
                    if let Some(keys) = old.report.get("keys") {
                        for key in keys.as_array().ok_or_else(settings::bad_report)? {
                            let slot = key.as_str().ok_or_else(settings::bad_report)?;
                            let location = context_slot(slot).ok_or_else(settings::bad_report)?;
                            let section = migrated
                                .get_mut(location)
                                .and_then(Value::as_object_mut)
                                .ok_or_else(settings::bad_report)?;
                            if section.get("api_key").is_some_and(|key| {
                                key["vault"].as_str().is_some_and(|id| !id.is_empty())
                            }) {
                                continue;
                            }
                            let id = vault::reserve(slot)?;
                            section.insert("api_key".into(), json!({"vault":&id}));
                            context_keys.insert(slot.into(), id);
                        }
                    }
                    add(
                        &mut files,
                        CONTEXT,
                        true,
                        FileEdit::alternate(alternate, &migrated)?,
                    );
                }
            }
        }
        let plugin = old.as_ref().and_then(|row| row.report.get("plugin"));
        if let Some(plugin) = plugin {
            let path = self.current_file(APP_SETTINGS)?;
            add(
                &mut files,
                APP_SETTINGS,
                false,
                FileEdit::setting(path, "personal_apps", |previous| {
                    merge_apps(previous, plugin, plan.profiles)
                })?,
            );
        }
        if moves_aft {
            let current = self.current_file(AFT)?;
            let original = self.file(AFT, false);
            let doc = read_doc(&current)?;
            for (slot, _) in vault::aft_keys(&doc)? {
                aft_keys.insert(slot.into(), vault::reserve(slot)?);
            }
            let migrate_search = aft_has_small_model(&doc) && !matches!(search, Search::Keep);
            if !aft_keys.is_empty()
                || (migrate_search && plan.old_plugin_stays && original == current)
            {
                // The original still belongs to the old plugin, especially when it
                // holds a literal key. The alternate replaces it without copying a key.
                if current != original && !aft_keys.is_empty() {
                    return Err(settings::io().into());
                }
                if !aft_keys.is_empty() {
                    key_left_in = Some(original);
                }
                let mut alternate = vault::aft_alternate(doc, |slot| aft_keys.get(slot).cloned())?;
                if migrate_search {
                    alternate["semantic"] = search_setting(alternate.get("semantic"), search)?;
                }
                add(
                    &mut files,
                    AFT,
                    true,
                    FileEdit::alternate(self.file(AFT, true), &alternate)?,
                );
            } else if migrate_search {
                add(
                    &mut files,
                    AFT,
                    false,
                    FileEdit::setting(current, "semantic", |previous| {
                        search_setting(previous, search)
                    })?,
                );
            }
        } else if self.setup_search && matches!(search, Search::SmallModel) {
            let current = self.current_file(AFT)?;
            let alternate = current == self.file(AFT, true);
            add(
                &mut files,
                AFT,
                alternate,
                FileEdit::setting(current, "semantic", |previous| {
                    search_setting(previous, search)
                })?,
            );
        }
        if !context_keys.is_empty() && key_left_in.is_none() {
            key_left_in = Some(self.file(CONTEXT, false));
        }
        let created_keys = aft_keys
            .values()
            .chain(context_keys.values())
            .cloned()
            .collect();
        Ok(Work {
            transaction: Staged::new(files, created_keys),
            aft_keys,
            context_keys,
            key_left_in,
            missing_keys: BTreeSet::new(),
        })
    }

    async fn prepare_search(&mut self, search: Search) -> Result<Search, Refusal> {
        if !matches!(search, Search::LocalEngine) {
            return Ok(search);
        }
        let result = match engine::models(&mut self.wire).await {
            Ok(Some(models)) => engine::download(&mut self.wire, self.ui, models).await,
            Ok(None) => {
                if self.setup_search {
                    pages::notice(self.ui, "This computer can't run the Local AI Engine. Search by meaning uses the small model instead.");
                }
                return Ok(Search::SmallModel);
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => Ok(Search::LocalEngine),
            Err(error) if self.setup_search => {
                self.wire
                    .note_failure(super::journal::Step::Settings, &error);
                pages::notice(self.ui, "The model for the Local AI Engine couldn't be downloaded. Search by meaning uses the small model for now.");
                Ok(Search::SmallModel)
            }
            Err(error) => Err(error),
        }
    }

    async fn deposit(&self, work: &mut Work) -> Result<(), Refusal> {
        if work.aft_keys.is_empty() && work.context_keys.is_empty() {
            return Ok(());
        }
        let auth = vault::adjacent()?;
        if !work.aft_keys.is_empty() {
            let doc = read_doc(&self.file(AFT, false))?;
            let mut keys: BTreeMap<_, _> = vault::aft_keys(&doc)?.into_iter().collect();
            for (slot, id) in &work.aft_keys {
                let key = keys
                    .remove(slot.as_str())
                    .ok_or_else(settings::bad_report)?;
                if !work.missing_keys.contains(id)
                    && !vault::ensure(&auth, id, key, self.ui, self.yes).await?
                {
                    work.missing_keys.insert(id.clone());
                }
            }
        }
        if !work.context_keys.is_empty() {
            let doc = read_doc(&self.file(CONTEXT, false))?;
            for (slot, id) in &work.context_keys {
                let location = context_slot(slot).ok_or_else(settings::bad_report)?;
                let key =
                    LegacyKey::read(&doc[location]["api_key"])?.ok_or_else(settings::bad_report)?;
                if !work.missing_keys.contains(id)
                    && !vault::ensure(&auth, id, key, self.ui, self.yes).await?
                {
                    work.missing_keys.insert(id.clone());
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct BackSettings {
    transaction: Staged,
    kept: Option<bool>,
}

#[derive(Serialize)]
struct SavedBackSettings<'a> {
    transaction: &'a Staged,
    kept: Option<bool>,
}

fn context_slot(slot: &str) -> Option<&'static str> {
    match slot {
        "embedding" => Some("embedding"),
        "rerank" => Some("rerank"),
        _ => None,
    }
}

fn add(files: &mut Vec<ModuleEdit>, module: &str, alternate: bool, edit: Option<FileEdit>) {
    if let Some(edit) = edit {
        files.push(ModuleEdit {
            module: module.into(),
            alternate,
            edit,
        });
    }
}

fn settings_file(config: &Path, module: &str, alternate: bool) -> PathBuf {
    let suffix = if alternate { "module.jsonc" } else { "jsonc" };
    config.join(format!("{module}.{suffix}"))
}

fn current_file(config: &Path, module: &str) -> Result<PathBuf, Refusal> {
    let alternate = settings_file(config, module, true);
    Ok(if FileEdit::read(&alternate)?.is_some() {
        alternate
    } else {
        settings_file(config, module, false)
    })
}

/// Checks the configured old plugin, not just whether its default model is small.
pub fn legacy_small_model() -> bool {
    let Some(home) = crate::mcp_apps::user_home() else {
        return false;
    };
    let has_plugin = [App::OpenCode, App::Pi].into_iter().any(|app| {
        let Ok(path) = super::entries::settings_file(app, &home, |name| std::env::var_os(name))
        else {
            return false;
        };
        let Ok(Some(bytes)) = super::entries::read(&path) else {
            return false;
        };
        super::entries::inspect(Some(&bytes), app, "").is_ok_and(|(parts, _)| parts.aft)
    });
    let config = subc_daemon::daemon_config::default_config_home().join("cortexkit");
    has_plugin
        && current_file(&config, AFT)
            .and_then(|path| read_doc(&path))
            .is_ok_and(|doc| aft_has_small_model(&doc))
}

fn read_doc(path: &Path) -> Result<Value, Refusal> {
    let Some(text) = FileEdit::read(path)? else {
        return Ok(json!({}));
    };
    let json = subc_jsonc::jsonc_to_json(&text).map_err(|_| settings::io())?;
    let value: Value = serde_json::from_str(&json).map_err(|_| settings::io())?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(settings::io())
    }
}

/// Whether AFT's old plugin searches with its small built-in model, which it
/// does unless its settings say otherwise. Older files name the switch
/// `semantic_search`.
fn own_chats_sentence(doc: &Value) -> Option<&'static str> {
    match doc["own_chats"]["manage"].as_str()? {
        "memories" => Some("In your own chats, Magic Context adds your memories and project documents, as before, and leaves long chats to the app. You can change this in Settings, Magic Context, \"Magic Context in your own chats\"."),
        "nothing" => Some("Magic Context stays out of your own chats, as before. You can change this in Settings, Magic Context, \"Magic Context in your own chats\"."),
        _ => None,
    }
}

fn aft_has_small_model(doc: &Value) -> bool {
    let on = [&doc["indexes"]["semantic"], &doc["semantic_search"]]
        .into_iter()
        .find_map(Value::as_bool)
        .unwrap_or(true);
    on && matches!(
        doc["semantic"]["backend"].as_str(),
        None | Some("fastembed")
    )
}

fn search_setting(previous: Option<&Value>, search: Search) -> Result<Value, Refusal> {
    let mut semantic = match previous {
        Some(value) => value.as_object().cloned().ok_or_else(settings::io)?,
        None => Map::new(),
    };
    match search {
        Search::LocalEngine => {
            semantic.remove("backend");
            semantic.remove("model");
        }
        Search::SmallModel => {
            semantic.insert("backend".into(), "fastembed".into());
        }
        Search::Keep => (),
    }
    Ok(Value::Object(semantic))
}

fn merge_apps(
    previous: Option<&Value>,
    plugin: &Value,
    profiles: &[(App, String)],
) -> Result<Value, Refusal> {
    let mut out = match previous {
        Some(value) => value
            .as_object()
            .cloned()
            .ok_or_else(settings::bad_report)?,
        None => Map::new(),
    };
    for (app, id) in profiles {
        let row = out
            .entry(id.clone())
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(settings::bad_report)?;
        for field in [
            "guidance",
            "guidance_skip_marks",
            "background_extensions",
            "projects",
        ] {
            if field == "background_extensions" && *app != App::Pi {
                continue;
            }
            if let Some(value) = plugin.get(field) {
                row.entry(field).or_insert_with(|| value.clone());
            }
        }
    }
    Ok(Value::Object(out))
}

#[derive(Default)]
struct Project<'a> {
    apps: BTreeSet<App>,
    details: BTreeSet<String>,
    folder: Option<String>,
    id: &'a str,
}

#[derive(Default)]
struct ProjectChoices {
    approved: BTreeSet<(App, String)>,
    left: Vec<String>,
}

async fn projects(
    ui: &impl Presentation,
    yes: bool,
    old: &OldSettings,
) -> Result<ProjectChoices, Refusal> {
    let rows = old.report["choices"]["projects"]
        .as_array()
        .ok_or_else(settings::bad_report)?;
    let mut projects = BTreeMap::<_, Project<'_>>::new();
    let display_folder = |id| {
        old.projects
            .iter()
            .find(|row| row.project_id == id)
            .and_then(|row| {
                let folder = row.folders.first().filter(|path| path.is_absolute())?;
                let name = clean_path(folder);
                Some(if row.folders.len() > 1 {
                    format!("{name} and {} more", row.folders.len() - 1)
                } else {
                    name
                })
            })
    };
    for row in rows.iter().filter(|row| row["set_by"] == "project_file") {
        let id = row["project_id"]
            .as_str()
            .ok_or_else(settings::bad_report)?;
        let app = match row["app"].as_str() {
            Some("opencode2") => App::OpenCode,
            Some("pi") => App::Pi,
            _ => continue,
        };
        let project = projects.entry(id).or_default();
        project.id = id;
        project.apps.insert(app);
        if project.folder.is_none() {
            project.folder = display_folder(id);
        }
        for choice in row["choices"].as_array().ok_or_else(settings::bad_report)? {
            let task = match choice["consumer"].as_str() {
                Some("magic-context.summary") => "Summaries",
                Some(consumer) if consumer.starts_with("magic-context.dream") => "nightly work",
                _ => continue,
            };
            let models = choice["order"]
                .as_array()
                .ok_or_else(settings::bad_report)?
                .iter()
                .filter_map(|row| row["model"].as_str())
                .map(protocol::terminal_name)
                .collect::<Vec<_>>();
            if !models.is_empty() {
                project
                    .details
                    .insert(format!("{task}: {}", models.join(", ")));
            }
        }
    }
    let projects: Vec<_> = projects.into_values().collect();
    let displayable: Vec<_> = projects.iter().filter(|p| p.folder.is_some()).collect();
    let answer = if yes || !ui.can_ask() || displayable.is_empty() {
        Vec::new()
    } else {
        ui.ask(Question {
            kind: "connect_projects",
            title: "Use the models that these projects name?",
            body: vec!["These projects have a settings file of their own that names models. Such a file can come from somebody else. Tick the projects whose models you want to use.".into()],
            choices: displayable.iter().filter_map(|row| Some(Choice {
                label: row.folder.clone()?,
                detail: row.details.iter().cloned().collect(),
            })).collect(),
            select_many: true,
        }).await.unwrap_or_default()
    };
    let selected: BTreeSet<_> = answer
        .into_iter()
        .filter_map(|index| displayable.get(index).map(|p| p.id))
        .collect();
    let mut approved = BTreeSet::new();
    let mut left = BTreeSet::new();
    for project in projects {
        if selected.contains(project.id) {
            approved.extend(
                project
                    .apps
                    .into_iter()
                    .map(|app| (app, project.id.to_owned())),
            );
        } else {
            left.insert(
                project
                    .folder
                    .unwrap_or_else(|| protocol::terminal_name(project.id)),
            );
        }
    }
    if let Some(rows) = old.report["choices"]["left"].as_array() {
        for row in rows
            .iter()
            .filter(|row| row["setting"] == "project" && row["reason"] == "no_counterpart")
        {
            if let Some(id) = row["project_id"].as_str() {
                left.insert(display_folder(id).unwrap_or_else(|| protocol::terminal_name(id)));
            }
        }
    }
    let left: Vec<_> = left.into_iter().collect();
    if !left.is_empty() {
        ui.event(pages::Event::ConnectProjectsLeft {
            projects: left.clone(),
        });
    }
    Ok(ProjectChoices { approved, left })
}

fn clean_path(path: &Path) -> String {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(short) = home
        .as_deref()
        .and_then(|home| path.strip_prefix(home).ok())
    {
        protocol::terminal_name(&Path::new("~").join(short).to_string_lossy())
    } else {
        protocol::terminal_name(&path.to_string_lossy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aft_searches_with_its_small_model_unless_the_settings_say_otherwise() {
        for (doc, small) in [
            (json!({}), true),
            (json!({"semantic":{"backend":"fastembed"}}), true),
            (json!({"semantic":{"model":"tiny"}}), true),
            (json!({"semantic_search":true}), true),
            (json!({"indexes":{"trigram":false}}), true),
            (json!({"semantic":{"backend":"ollama"}}), false),
            (json!({"semantic":{"backend":"openai_compatible"}}), false),
            (json!({"semantic":{"backend":"synapse"}}), false),
            (json!({"indexes":{"semantic":false}}), false),
            (json!({"semantic_search":false}), false),
            (
                json!({"semantic_search":true, "indexes":{"semantic":false}}),
                false,
            ),
        ] {
            assert_eq!(aft_has_small_model(&doc), small, "{doc}");
        }
    }

    /// Magic Context's own examples of its report; Setup writes `settings` as the new file.
    #[test]
    fn the_last_page_says_what_magic_context_leaves_to_the_app() {
        for (report, start) in [
            (
                include_str!(
                    "../../../tests/fixtures/old-plugin-report-v2/own-chats-memories.json"
                ),
                "In your own chats, Magic Context adds your memories",
            ),
            (
                include_str!("../../../tests/fixtures/old-plugin-report-v2/own-chats-nothing.json"),
                "Magic Context stays out of your own chats, as before.",
            ),
        ] {
            let report: Value = serde_json::from_str(report).unwrap();
            let sentence = own_chats_sentence(&report["settings"]).unwrap();
            assert!(sentence.starts_with(start), "{sentence}");
        }
        for doc in [
            json!({}),
            json!({"own_chats": {}}),
            json!({"own_chats": {"manage": "context"}}),
        ] {
            assert_eq!(own_chats_sentence(&doc), None, "{doc}");
        }
    }
}
