//! User-layer edits use approved documents when stamped and active files otherwise.

pub(super) use super::super::approved_edits::{edit_text, invalid, pointer};
use super::super::daemon_settings::DAEMON_SETTINGS_MODULE;
use super::super::{
    approved_edits::{self, ApprovedEdit},
    capture::{parse_layer, CapturedFile, CONFIG_FILE_LIMIT},
    tagged_branches, GateSnapshot, InputKey,
};
use super::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use subc_config::{
    child_schema, Digest, InputState, Layer, LayerValue, RecordedValue, ValidationContext,
};
use subc_control::config::{
    ConfigEdit, ConfigEditAction, ConfigPlanRefusal, ConfigPlanView, SafetyLevel,
};
use subc_protocol::config::{ConfigLayerSnapshot, ConfigStatus, ConfigView};

/// The safety level a plan applies, and the one that was in force when it was made.
#[derive(Clone, Copy)]
pub(crate) struct LevelPlan {
    pub level: SafetyLevel,
    /// The level that every setting matched, if one did.
    pub matched: Option<SafetyLevel>,
    /// Otherwise the level that the settings came closest to.
    pub nearest: Option<SafetyLevel>,
}

#[derive(Clone)]
pub(crate) struct EditPlan {
    pub baseline: GateSnapshot,
    pub unstamped: bool,
    pub refusals: Vec<ConfigPlanRefusal>,
    pub files: Vec<WriteBack>,
    /// The accepted edits by module, and those in workspace and project files by
    /// file, for writing them next to other changes that wait there.
    pub user_edits: BTreeMap<String, Vec<ConfigEdit>>,
    pub workspace_edits: BTreeMap<std::path::PathBuf, Vec<ConfigEdit>>,
    pub user_modules: BTreeSet<String>,
    pub policy_root: Option<crate::policy_root::Change>,
    pub level_plan: Option<LevelPlan>,
    pub replaces_invalid_daemon_layer: Option<String>,
    /// The fleet records held for the settings marked `x-ck-fleet` that the
    /// edits touch.
    pub fleet_records: Vec<crate::config_gate::fleet::binding::FleetBinding>,
}

impl EditPlan {
    pub(in crate::config_gate) fn check_level_files(&self) -> Result<()> {
        if self.level_plan.is_some() {
            for file in &self.files {
                file.unchanged().map_err(|_| {
                    GateError::new(
                        "config_changed_since_review",
                        "a user file changed since the level plan was reviewed",
                    )
                })?;
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct WriteBack {
    pub module: String,
    pub path: std::path::PathBuf,
    pub expected: InputState,
    pub bytes: Vec<u8>,
    pub plan_time_digest: Option<Digest>,
    /// The file can't be read as settings, so nothing can be written into it.
    pub skipped: bool,
    /// What the plan changes in this file, for a file that has other changes.
    pub edits: Vec<ApprovedEdit>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct WriteBackIntent {
    pub module_id: String,
    pub path: std::path::PathBuf,
    pub expected: InputState,
    pub plan_time_digest: Option<Digest>,
    pub candidate_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl WriteBack {
    pub(crate) fn intent(&self) -> WriteBackIntent {
        WriteBackIntent {
            module_id: self.module.clone(),
            path: self.path.clone(),
            expected: self.expected.clone(),
            plan_time_digest: self.plan_time_digest.clone(),
            candidate_digest: subc_config::raw_digest(&self.bytes),
            note: self
                .skipped
                .then(|| "the file has edits that aren't approved yet".into()),
        }
    }
}

pub(super) fn refused(edit: &ConfigEdit, code: &str, message: &str) -> ConfigPlanRefusal {
    ConfigPlanRefusal {
        module_id: edit.module_id.clone(),
        path: edit.path.clone(),
        code: code.into(),
        message: message.into(),
        project_id: None,
        workspace_id: None,
    }
}

fn patch(document: &mut Value, keys: &[String], action: &ConfigEditAction) -> Result<()> {
    let (key, parents) = keys
        .split_last()
        .ok_or_else(|| invalid("an edit must name a key"))?;
    let mut object = document;
    for parent in parents {
        let map = object
            .as_object_mut()
            .ok_or_else(|| invalid("arrays must be set whole; a parent must be an object"))?;
        if !map.contains_key(parent) {
            if matches!(action, ConfigEditAction::Remove { .. }) {
                return Ok(());
            }
            map.insert(parent.clone(), json!({}));
        }
        object = map.get_mut(parent).expect("parent exists");
    }
    let map = object
        .as_object_mut()
        .ok_or_else(|| invalid("arrays must be set whole; a parent must be an object"))?;
    match action {
        ConfigEditAction::Set { set } => {
            map.insert(key.clone(), set.clone());
        }
        ConfigEditAction::Remove { remove: true } => {
            map.remove(key);
        }
        _ => return Err(invalid("remove must be true")),
    }
    Ok(())
}

pub(super) fn schema_path<'a>(
    mut schema: &'a Value,
    mut effective: Option<&Value>,
    keys: &[String],
    user_only: bool,
) -> Result<&'a Value> {
    for key in keys {
        if schema.get("type").and_then(Value::as_str) == Some("array") {
            return Err(invalid("arrays must be set whole"));
        }
        if let Some(branches) = tagged_branches(schema) {
            schema = branches
                .iter()
                .find(|branch| {
                    branch
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|properties| {
                            properties.iter().any(|(name, property)| {
                                property.get("const").is_some_and(|tag| {
                                    effective.and_then(|value| value.get(name)) == Some(tag)
                                })
                            })
                        })
                })
                .ok_or_else(|| {
                    GateError::new("value_invalid", "the path has no selected schema variant")
                })?;
        }
        schema = child_schema(schema, key)
            .or_else(|| {
                schema
                    .get("additionalProperties")
                    .filter(|value| value.is_object())
            })
            .ok_or_else(|| {
                GateError::new(
                    "value_invalid",
                    "the path is not declared by the admitted schema",
                )
            })?;
        effective = effective.and_then(|value| value.get(key));
        if user_only
            && schema
                .get("x-ck-layers")
                .and_then(Value::as_array)
                .is_some_and(|layers| !layers.iter().any(|layer| layer == "user"))
        {
            return Err(GateError::new(
                "layer_forbidden",
                "the field does not allow the user layer",
            ));
        }
    }
    Ok(schema)
}

pub(super) fn loaded_write_back_status(state: &OwnerState) -> Result<BTreeMap<String, String>> {
    let (store, body) = state.store.loaded_admission_state();
    if store != StoreState::Stamped {
        return Ok(BTreeMap::new());
    }
    let entry = body
        .generations
        .get(&super::placement::last_approved_generation(body));
    let Some(entry) = entry else {
        return Ok(BTreeMap::new());
    };
    let Some(intents) = entry
        .generation
        .changeset
        .apply_plan
        .pointer("/edit_plan/write_back")
    else {
        return Ok(BTreeMap::new());
    };
    let intents: Vec<WriteBackIntent> = serde_json::from_value(intents.clone()).map_err(|_| {
        GateError::new(
            "config_unavailable",
            "approved write-back intents are invalid",
        )
    })?;
    let mut behind = BTreeMap::new();
    for intent in intents {
        let disk = CapturedFile::open(&intent.path);
        let raw = disk
            .as_ref()
            .ok()
            .and_then(|file| file.bytes.as_deref())
            .map(subc_config::raw_digest);
        if raw.as_ref() == Some(&intent.candidate_digest) {
            continue;
        }
        let reason = if let Some(note) = intent.note {
            note
        } else if disk.is_ok() && raw == intent.plan_time_digest {
            let bytes = entry
                .delivery
                .as_ref()
                .and_then(|delivery| {
                    if intent.module_id == policy_root::DAEMON {
                        delivery.daemon.as_ref()
                    } else {
                        crate::config_gate::fleet::layers::user_layer(
                            delivery.modules.get(&intent.module_id)?,
                        )
                    }
                })
                .and_then(|layer| layer.bytes.clone());
            if let Some(bytes) =
                bytes.filter(|bytes| subc_config::raw_digest(bytes) == intent.candidate_digest)
            {
                let file = WriteBack {
                    module: intent.module_id.clone(),
                    path: intent.path,
                    expected: intent.expected,
                    bytes,
                    plan_time_digest: intent.plan_time_digest,
                    skipped: false,
                    edits: Vec::new(),
                };
                if file.write_back().is_ok() {
                    continue;
                }
            }
            "the approved settings could not be safely written back".into()
        } else {
            "the file changed after this was approved".into()
        };
        behind.insert(intent.module_id, reason);
    }
    Ok(behind)
}

impl RuntimeOwner {
    #[cfg(test)]
    pub fn write_back_status(&self) -> Result<BTreeMap<String, String>> {
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        loaded_write_back_status(&state)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn module_base_generation_for_test(&self, module: &str) -> u64 {
        let state = self.lock().unwrap();
        crate::config_gate::module_base_generation(state.store.loaded_admission_state().1, module)
    }

    pub(super) fn edit_baseline(
        &self,
        state: &mut OwnerState,
        modules: Option<&BTreeSet<String>>,
    ) -> Result<CapturedConfiguration> {
        if state.store.status().state == StoreState::Unstamped {
            return match modules {
                Some(modules) => self.capture_modules(state, modules),
                None => self.capture(state),
            };
        }
        let admitted = modules.map(|_| Self::declarations(state)).transpose()?;
        let body = state.store.body()?;
        let target = GateSnapshot::from_store(&body.approved)?;
        let delivery = body
            .generations
            .get(&super::placement::last_approved_generation(body))
            .and_then(|entry| entry.delivery.as_ref())
            .ok_or_else(|| {
                GateError::new(
                    "approved_schema_unavailable",
                    "approved layer documents are unavailable",
                )
            })?;
        if let (Some(modules), Some(admitted)) = (modules, admitted) {
            let mut declarations = delivery.declarations.clone();
            for module in modules {
                if declarations.contains_key(module) {
                    if let Some(declaration) = admitted.get(module) {
                        declarations.insert(module.clone(), declaration.clone());
                    }
                }
            }
            self.capturer
                .capture_retained_declared(&target, delivery, &declarations)
        } else {
            self.capturer.capture_retained(&target, delivery)
        }
    }

    pub(crate) fn prepare_edits(
        &self,
        base_generations: BTreeMap<String, u64>,
        edits: Vec<ConfigEdit>,
    ) -> Result<PreparedPlan> {
        if edits.is_empty() {
            return Err(invalid("edits must not be empty"));
        }
        let touched = edits.iter().map(|edit| edit.module_id.clone()).collect();
        self.prepare_edit_base(base_generations, edits, touched)
    }

    pub(super) fn prepare_edit_base(
        &self,
        base_generations: BTreeMap<String, u64>,
        edits: Vec<ConfigEdit>,
        touched: BTreeSet<String>,
    ) -> Result<PreparedPlan> {
        self.prepare_edit_base_inner(base_generations, edits, touched, None, None, Vec::new())
    }

    pub(super) fn prepare_policy_root_edit(
        &self,
        movement: crate::policy_root::Move,
    ) -> Result<PreparedPlan> {
        self.prepare_edit_base_inner(
            BTreeMap::new(),
            Vec::new(),
            BTreeSet::new(),
            Some(movement),
            None,
            Vec::new(),
        )
    }

    pub(super) fn prepare_edit_base_inner(
        &self,
        base_generations: BTreeMap<String, u64>,
        mut edits: Vec<ConfigEdit>,
        touched: BTreeSet<String>,
        movement: Option<crate::policy_root::Move>,
        level_plan: Option<LevelPlan>,
        mut refusals: Vec<ConfigPlanRefusal>,
    ) -> Result<PreparedPlan> {
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        state.store.ensure_history_writable()?;
        let unstamped = state.store.status().state == StoreState::Unstamped;
        let user_modules: BTreeSet<_> = edits.iter().map(|edit| edit.module_id.clone()).collect();
        let approved = self.edit_baseline(&mut state, unstamped.then_some(&touched))?;
        for module in &touched {
            let wanted = base_generations
                .get(module)
                .ok_or_else(|| invalid("every touched module needs a base generation"))?;
            let actual = crate::config_gate::module_base_generation(state.store.body()?, module);
            if *wanted != actual {
                return Err(GateError::new(
                    "config_changed_since_review",
                    "a touched module's approved generation changed",
                ));
            }
        }
        let mut bases = BTreeMap::new();
        let mut base_schemas = BTreeMap::new();
        for module in &touched {
            if let Some(captured) = approved.modules.get(module) {
                let mut view = captured.view.clone();
                view.generation = base_generations[module];
                bases.insert(module.clone(), view);
                base_schemas.insert(module.clone(), captured.schema.clone());
            }
        }
        let mut candidate = if unstamped {
            approved
        } else {
            self.edit_baseline(&mut state, Some(&user_modules))?
        };
        let policy_root = movement
            .map(|movement| self.check_policy_root_move(&state, &candidate, movement, unstamped))
            .transpose()?;
        if let Some(change) = &policy_root {
            edits.push(policy_root::edit_for(Some(json!(&change.next))));
        }
        let daemon_base = policy_root.as_ref().map(|_| candidate.daemon.bytes.clone());
        let mut baseline = candidate.diagnostic.clone();
        baseline.strip_daemon_authority();
        let replaces_invalid_daemon_layer =
            if !unstamped && user_modules.contains(DAEMON_SETTINGS_MODULE) {
                candidate.daemon_file_error.take().map(|error| {
                    let module = candidate
                        .modules
                        .get_mut(DAEMON_SETTINGS_MODULE)
                        .expect("retained daemon layer");
                    module.file =
                        CapturedFile::retained(module.file.path.clone(), None, InputState::Absent);
                    error.detail
                })
            } else {
                None
            };
        let mut accepted: BTreeMap<String, Vec<ConfigEdit>> = BTreeMap::new();
        let mut fleet_records = Vec::new();
        let held_fleet = state.store.loaded_fleet_settings().cloned();
        for edit in edits {
            let result: Result<()> = (|| {
                if edit.module_id == "subc" {
                    if policy_root.is_some() && edit.path == crate::policy_root::POINTER {
                        return policy_root::patch_daemon(&mut candidate, edit.clone());
                    }
                    return Err(GateError::new(
                        "value_invalid",
                        "subc.jsonc settings cannot be edited through config.plan",
                    ));
                }
                if matches!(edit.layer.as_str(), "workspace" | "project") {
                    if edit.module_id == DAEMON_SETTINGS_MODULE {
                        return Err(GateError::new(
                            "layer_forbidden",
                            "daemon settings allow only the user layer",
                        ));
                    }
                    return Err(GateError::new(
                        "layer_not_served",
                        "workspace and project settings are not served yet",
                    ));
                }
                if edit.layer != "user" || edit.workspace_id.is_some() || edit.project_id.is_some()
                {
                    return Err(invalid("a user edit cannot select a workspace or project"));
                }
                let keys = pointer(&edit.path)?;
                let captured = candidate.modules.get_mut(&edit.module_id).ok_or_else(|| {
                    GateError::new(
                        "unknown_module",
                        "the module has no admitted settings schema",
                    )
                })?;
                for binding in crate::config_gate::fleet::binding::for_edit(
                    &captured.schema,
                    &edit.module_id,
                    &edit.path,
                    held_fleet.as_ref(),
                ) {
                    if !fleet_records.contains(&binding) {
                        fleet_records.push(binding);
                    }
                }
                schema_path(
                    captured.schema.normalized(),
                    Some(&captured.view.effective),
                    &keys,
                    true,
                )?;
                let mut document = captured.file.parse()?;
                patch(&mut document, &keys, &edit.action)?;
                crate::config_gate::value_diagnostics::check_canonical(&document, "")?;
                if let Some(error) =
                    crate::config_gate::daemon_settings::check_proxy(&edit.module_id, &document)
                {
                    return Err(error);
                }
                let fleet = crate::config_gate::fleet::layers::view_document(&captured.view);
                let mut inputs: Vec<_> = crate::config_gate::fleet::layers::input(fleet.as_ref())
                    .into_iter()
                    .collect();
                inputs.push(LayerValue::new(Layer::User, document.clone()));
                let reviewed = captured
                    .schema
                    .review_tuple(&inputs, &ValidationContext::new(&edit.module_id, None))
                    .map_err(|refusal| {
                        GateError::new(
                            super::super::capture::refusal_code(refusal.code),
                            super::super::refusal_rule::describe(&refusal, "user"),
                        )
                    })?;
                let bytes = edit_text(captured.file.bytes.as_deref(), std::slice::from_ref(&edit))?;
                if captured.file.bytes.as_deref() != Some(bytes.as_slice()) {
                    captured.file.state = InputState::Present {
                        digest: subc_config::raw_digest(&bytes),
                    };
                }
                captured.file.bytes = Some(bytes.clone());
                captured.view = ConfigView::new(
                    0,
                    reviewed.effective,
                    reviewed.sources,
                    crate::config_gate::fleet::layers::with_fleet(
                        &edit.module_id,
                        &[ConfigLayerSnapshot::file(
                            &edit.module_id,
                            subc_protocol::config::ConfigLayer::User,
                            captured.file.path.to_string_lossy(),
                            Some(bytes),
                        )],
                        fleet.as_ref(),
                        None,
                    )?,
                    ConfigStatus::Pending,
                );
                let key = InputKey::Layer {
                    module: edit.module_id.clone(),
                    path: captured.file.path.to_string_lossy().into_owned(),
                };
                candidate.diagnostic.inputs.insert(
                    key,
                    super::super::CapturedInput {
                        state: captured.file.state.clone(),
                        value: RecordedValue::new(
                            captured
                                .schema
                                .record(&document)
                                .map_err(GateError::invalid)?,
                        ),
                    },
                );
                Ok(())
            })();
            match result {
                Ok(()) => accepted
                    .entry(edit.module_id.clone())
                    .or_default()
                    .push(edit),
                Err(error) => refusals.push(refused(&edit, &error.code, &error.detail)),
            }
        }
        let mut files = Vec::new();
        let mut observed_handles = Vec::new();
        let user_edits = accepted.clone();
        for (module, accepted_edits) in accepted {
            let (file, base) = if module == policy_root::DAEMON {
                (
                    &candidate.daemon,
                    daemon_base.as_ref().and_then(|bytes| bytes.as_deref()),
                )
            } else {
                (
                    &candidate.modules[&module].file,
                    crate::config_gate::fleet::layers::user_layer(&bases[&module])
                        .and_then(|layer| layer.bytes.as_deref()),
                )
            };
            let mut disk = match CapturedFile::open(&file.path) {
                Ok(disk) => disk,
                Err(error) if level_plan.is_some() => {
                    refusals.push(refused(&accepted_edits[0], &error.code, &error.detail));
                    continue;
                }
                Err(error) => return Err(error),
            };
            // The file may hold other changes, which this plan doesn't approve.
            // The edits go in beside them.
            let other_changes = disk.bytes.as_deref() != base;
            if level_plan.is_some() && other_changes {
                refusals.push(refused(
                    &accepted_edits[0],
                    "file_has_unapplied_edits",
                    "the user file contains unapproved edits",
                ));
            }
            let approved_edits =
                approved_edits::planned(disk.bytes.as_deref(), base, &accepted_edits)
                    .unwrap_or_default();
            let beside = (other_changes && !unstamped && level_plan.is_none())
                .then(|| beside_other_changes(disk.bytes.as_deref(), &accepted_edits))
                .and_then(Result::ok);
            let skipped = other_changes && beside.is_none();
            let bytes = beside.unwrap_or_else(|| file.bytes.clone().unwrap_or_default());
            files.push(WriteBack {
                module,
                path: disk.path.clone(),
                expected: disk.state.clone(),
                bytes,
                plan_time_digest: disk.bytes.as_deref().map(subc_config::raw_digest),
                skipped,
                edits: approved_edits,
            });
            observed_handles.append(&mut disk.take_handles());
        }
        let active_generations = if unstamped {
            BTreeMap::new()
        } else {
            state
                .store
                .body()?
                .versions
                .iter()
                .filter(|(tuple, _)| touched.contains(&tuple.module))
                .map(|(tuple, versions)| (tuple.clone(), versions.active))
                .collect()
        };
        let read_set = baseline.read_set(&touched)?;
        let program_keys = baseline
            .inputs
            .keys()
            .filter(|key| {
                key.is_program() && key.module().is_some_and(|module| touched.contains(module))
            })
            .cloned()
            .collect();
        let review_modules = if unstamped && self.project_capture_enabled && level_plan.is_none() {
            BTreeSet::new()
        } else {
            user_modules
                .iter()
                .filter(|module| {
                    module.as_str() != DAEMON_SETTINGS_MODULE
                        && candidate.modules.contains_key(*module)
                })
                .cloned()
                .collect()
        };
        Ok(PreparedPlan {
            projects: None,
            project_capture: None,
            settings_users: None,
            programs: Default::default(),
            module_names: Default::default(),
            standard: None,
            evidence: None,
            candidate,
            bases,
            base_schemas,
            kind: PlanKind::Change,
            review_modules,
            rereview_modules: BTreeSet::new(),
            base_revision: state.store.status().base_revision,
            active_generations,
            touched_modules: touched,
            read_set,
            program_keys,
            observed_handles,
            edits: Some(EditPlan {
                baseline,
                unstamped,
                refusals,
                files,
                user_edits,
                workspace_edits: BTreeMap::new(),
                user_modules,
                policy_root,
                level_plan,
                replaces_invalid_daemon_layer,
                fleet_records,
            }),
        })
    }
}

/// The user's file as it is, with the edits of a plan in it.
fn beside_other_changes(disk: Option<&[u8]>, edits: &[ConfigEdit]) -> Result<Vec<u8>> {
    disk.map(parse_layer).transpose()?;
    let bytes = edit_text(disk, edits)?;
    if bytes.len() as u64 > CONFIG_FILE_LIMIT {
        return Err(invalid("the settings file would be too large"));
    }
    Ok(bytes)
}

/// What the approved copy of a module's user file says.
fn approved_file<'a>(body: &'a crate::config_store::StoreBody, module: &str) -> Option<&'a [u8]> {
    let delivery = body
        .generations
        .get(&super::placement::last_approved_generation(body))?
        .delivery
        .as_ref()?;
    let layer = if module == policy_root::DAEMON {
        delivery.daemon.as_ref()?
    } else {
        crate::config_gate::fleet::layers::user_layer(delivery.modules.get(module)?)?
    };
    layer.bytes.as_deref()
}

impl WriteBack {
    /// Write the approved edits, also if the file changed after the plan.
    pub(super) fn write_approved(&self, body: &crate::config_store::StoreBody) -> Result<()> {
        if self.write_back().is_ok() {
            return Ok(());
        }
        let disk = CapturedFile::open(&self.path)?;
        let merged = approved_edits::merge(
            disk.bytes.as_deref(),
            approved_file(body, &self.module),
            &self.edits,
        )?;
        if disk.bytes.as_deref().unwrap_or(b"{}\n") == merged.bytes {
            return Ok(());
        }
        WriteBack {
            expected: disk.state.clone(),
            bytes: merged.bytes,
            skipped: false,
            ..self.clone()
        }
        .write_back()
    }

    fn unchanged(&self) -> Result<()> {
        if CapturedFile::open(&self.path)?.state != self.expected {
            return Err(GateError::new(
                "config_changed_since_review",
                "the user file changed since planning",
            ));
        }
        Ok(())
    }

    /// Use the daemon's normal atomic replacement for user-layer files. It
    /// keeps the file's mode, but not explicit ACLs or extended attributes.
    pub(super) fn write_back(&self) -> Result<()> {
        use std::io::Write;
        self.unchanged()?;
        if self.skipped {
            return Err(GateError::new(
                "file_has_unapplied_edits",
                "the user file contains unapproved edits",
            ));
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("a user file needs a parent"))?;
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce).map_err(|_| {
            GateError::new("config_unavailable", "could not allocate a temporary file")
        })?;
        let name: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let temporary = parent.join(format!(".config-{name}.tmp"));
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temporary)
                .map_err(|_| invalid("could not create the replacement file"))?;
            if let Ok(metadata) = std::fs::metadata(&self.path) {
                file.set_permissions(metadata.permissions())
                    .map_err(|_| invalid("could not preserve file permissions"))?;
            }
            file.write_all(&self.bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| invalid("could not flush the replacement file"))?;
            drop(file);
            self.unchanged()?;
            subc_os::durable_replace(&temporary, &self.path)
                .map_err(|_| invalid("could not atomically replace the user file"))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
}

impl RuntimeOwner {
    pub(crate) fn plan_get(&self, digest: &Digest) -> Result<ConfigPlanView> {
        let mut state = self.lock()?;
        let base_revision = state.store.status().base_revision;
        let plan = state
            .gate
            .plans
            .get(digest)
            .ok_or_else(|| GateError::new("unknown_plan", "the plan is no longer pending"))?;
        if base_revision != plan.view.base_revision {
            return Err(GateError::new(
                "unknown_plan",
                "the plan has been superseded",
            ));
        }
        Ok(plan.view.clone())
    }

    pub(crate) fn plan_discard(&self, digest: &Digest) -> Result<()> {
        let mut state = self.lock()?;
        let base_revision = state.store.status().base_revision;
        if !state
            .gate
            .plans
            .get(digest)
            .is_some_and(|plan| plan.view.base_revision == base_revision)
        {
            return Err(GateError::new(
                "unknown_plan",
                "the plan is no longer pending",
            ));
        }
        if state.gate.has_open_approval(digest) || state.gate.plans[digest].restoring {
            return Err(GateError::new(
                "plan_in_review",
                "the plan is being approved",
            ));
        }
        state.gate.expire_plan(digest);
        state.plan_deadlines.remove(digest);
        state.retained_plan_files.remove(digest);
        state.desktop_views.retain(|_, (shown, _)| shown != digest);
        Ok(())
    }

    /// Returns generation zero only for unstamped edit plans. No approval or
    /// approved-store write takes place while files remain authoritative.
    pub(crate) fn apply_unstamped_edits(&self, digest: &Digest) -> Result<Option<u64>> {
        self.apply_unstamped_edits_after_presence(digest, false, 0, || Ok(()))
    }

    pub(crate) fn apply_unstamped_edits_after_presence(
        &self,
        digest: &Digest,
        presence: bool,
        now_ms: u64,
        before_write: impl FnOnce() -> Result<()>,
    ) -> Result<Option<u64>> {
        let mut state = self.lock()?;
        let Some(plan) = state.gate.plans.get(digest) else {
            return Ok(None);
        };
        if plan.edits.is_none() {
            return Ok(None);
        }
        if !plan.view.refusals.is_empty() {
            return Err(GateError::new(
                "plan_refused",
                "the plan contains refused edits",
            ));
        }
        let Some(edit) = plan.edits.as_ref().filter(|edit| edit.unstamped).cloned() else {
            return Ok(None);
        };
        if !plan.project_files.is_empty() {
            return Err(GateError::new(
                "config_unavailable",
                "project edit requires registry recheck",
            ));
        }
        let base_revision = plan.view.base_revision;
        let apply_plan = plan.view.plan.changeset.apply_plan.clone();
        Self::check_authority(&mut state, false)?;
        let status = state.store.status();
        if status.state != StoreState::Unstamped || status.base_revision != base_revision {
            return Err(GateError::new(
                "config_changed_since_review",
                "configuration authority changed since planning",
            ));
        }
        for file in &edit.files {
            file.unchanged()?;
        }
        crate::config_gate::fleet::binding::check(
            &apply_plan,
            state.store.loaded_fleet_settings(),
        )?;
        if let Some(change) = &edit.policy_root {
            if !presence {
                return Err(GateError::new(
                    "approval_surface_unavailable",
                    "policy root changes need you to verify it's you on this computer",
                ));
            }
            if !self.unstamped_root_matches(change)? {
                return Err(GateError::stale());
            }
            if edit.files.iter().any(|file| file.skipped) {
                return Err(GateError::stale());
            }
            before_write()?;
            self.publish_policy_root_ledger(change, now_ms, None, false)?;
        }
        for file in &edit.files {
            file.write_back()?;
        }
        if edit.user_modules.contains(DAEMON_SETTINGS_MODULE) {
            self.refresh_daemon_settings(&mut state);
        }
        if let Some(change) = edit.policy_root {
            self.replace_unstamped_root(Ok(Some(change.next)));
        }
        state.gate.expire_plan(digest);
        state.plan_deadlines.remove(digest);
        state.retained_plan_files.remove(digest);
        self.notify_delivery_changed();
        Ok(Some(0))
    }
}

impl PreparedPlan {
    pub(crate) fn is_edit_plan(&self) -> bool {
        self.edits.is_some()
    }
    pub(crate) fn add_edit_refusals(&mut self, refusals: Vec<ConfigPlanRefusal>) {
        if let Some(edits) = &mut self.edits {
            edits.refusals.extend(refusals);
        }
    }
}

impl PreparedPlan {
    /// Changed fields of an edit plan that no module review supplies. An
    /// unstamped install writes accepted edits without asking the module to
    /// review them, but the person approving the plan still has to see every
    /// changed field, so the daemon computes these from the before and after
    /// views, with the same redaction as reviewed fields.
    pub(crate) fn unreviewed_fields(&self) -> Result<Vec<subc_config::FieldChange>> {
        let Some(edit) = &self.edits else {
            return Ok(Vec::new());
        };
        let mut fields = Vec::new();
        let written: BTreeSet<_> = edit.files.iter().map(|file| &file.module).collect();
        for module in written {
            if module != DAEMON_SETTINGS_MODULE
                && !self.review_modules.contains(module)
                && self.candidate.modules.contains_key(module)
            {
                fields.extend(self.refused_fields(module)?);
            }
        }
        if let Some(capture) = &self.project_capture {
            fields.extend(capture.unreviewed_fields.iter().cloned());
        }
        Ok(fields)
    }

    pub(crate) fn refused_fields(&self, module: &str) -> Result<Vec<subc_config::FieldChange>> {
        let candidate = self.candidate.modules.get(module).ok_or_else(|| {
            GateError::new(
                "unknown_module",
                "the module has no admitted settings schema",
            )
        })?;
        super::super::review::expected_fields(
            module,
            &candidate.schema,
            self.bases.get(module),
            self.base_schemas.get(module),
            &candidate.view,
        )
        .map(|fields| fields.into_values().collect())
    }
}
