//! User-layer edits use approved documents when stamped and active files otherwise.

pub(super) use super::super::approved_edits::{edit_text, invalid, pointer};
use super::super::daemon_settings::DAEMON_SETTINGS_MODULE;
use super::super::{
    approved_edits::{self, ApprovedEdit},
    capture::{parse_layer, CapturedConfiguration, CapturedFile, CONFIG_FILE_LIMIT},
    fleet::binding::FleetBinding,
    tagged_branches, GateSnapshot, InputKey,
};
use super::*;
use crate::config_store::FleetSettings;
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
    pub write_all: bool,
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
    pub level_plan: Option<LevelPlan>,
    pub replaces_invalid_daemon_layer: Option<String>,
    /// The fleet records held for the settings marked `x-ck-fleet` that the
    /// edits touch.
    pub fleet_records: Vec<FleetBinding>,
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

pub(in crate::config_gate) fn patch(
    document: &mut Value,
    keys: &[String],
    action: &ConfigEditAction,
) -> Result<()> {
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

/// A reader setting a known group hasn't seen the unused members of it. Keep
/// them in the file but don't move hidden members to new positions in a list.
fn keep_unused_members(raw: &Value, fitted: &Value, set: &mut Value) {
    let (Some(raw), Some(fitted), Some(set)) =
        (raw.as_object(), fitted.as_object(), set.as_object_mut())
    else {
        return;
    };
    for (key, value) in raw {
        match fitted.get(key) {
            None => {
                set.entry(key.clone()).or_insert_with(|| value.clone());
            }
            Some(fitted) => {
                if let Some(set) = set.get_mut(key) {
                    keep_unused_members(value, fitted, set);
                }
            }
        }
    }
}

pub(in crate::config_gate) fn preserve_local_group(
    raw: &Value,
    fitted: &Value,
    edit: &ConfigEdit,
    fit: &impl Fn(&Value) -> Result<Value>,
) -> Result<ConfigEdit> {
    let mut preserved = edit.clone();
    if let (ConfigEditAction::Set { set }, Some(raw_group), Some(fitted_group)) = (
        &mut preserved.action,
        raw.pointer(&edit.path),
        fitted.pointer(&edit.path),
    ) {
        keep_unused_members(raw_group, fitted_group, set);
    }
    let ConfigEditAction::Set { set } = &preserved.action else {
        return Ok(preserved);
    };
    let ConfigEditAction::Set { set: explicit } = &edit.action else {
        unreachable!()
    };
    if set != explicit {
        let keys = pointer(&edit.path)?;
        let mut proposed = raw.clone();
        patch(&mut proposed, &keys, &preserved.action)?;
        let mut from_edit = raw.clone();
        patch(&mut from_edit, &keys, &edit.action)?;
        // Keeping the hidden members must not make any of them effective.
        if fit(&proposed)? != fit(&from_edit)? {
            return Ok(edit.clone());
        }
    }
    Ok(preserved)
}

/// The user-layer edits of each module that has more than one in this plan.
fn several_edits_of_one_file(edits: &[ConfigEdit]) -> BTreeMap<String, Vec<ConfigEdit>> {
    let mut by_module = BTreeMap::<String, Vec<ConfigEdit>>::new();
    for edit in edits {
        by_module
            .entry(edit.module_id.clone())
            .or_default()
            .push(edit.clone());
    }
    by_module.retain(|module, edits| module != "subc" && edits.len() > 1);
    by_module
}

fn check_target(edit: &ConfigEdit) -> Result<()> {
    if edit.module_id == "subc" {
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
    if edit.layer != "user" || edit.workspace_id.is_some() || edit.project_id.is_some() {
        return Err(invalid("a user edit cannot select a workspace or project"));
    }
    Ok(())
}

/// Put `edits`, all of one module's user file, into `candidate`, and check the
/// settings after the last of them. One change can need several edits, such as an
/// object whose members are all required. Refused edits leave `candidate` as it was.
fn take_user_edits(
    candidate: &mut CapturedConfiguration,
    held_fleet: Option<&FleetSettings>,
    fleet_records: &mut Vec<FleetBinding>,
    edits: &[ConfigEdit],
) -> Result<()> {
    let module = &edits[0].module_id;
    let captured = candidate.modules.get_mut(module).ok_or_else(|| {
        GateError::new(
            "unknown_module",
            "the module has no admitted settings schema",
        )
    })?;
    let mut document = captured.file.parse()?;
    let fleet = crate::config_gate::fleet::layers::view_document(&captured.view);
    let mut inputs: Vec<_> = crate::config_gate::fleet::layers::input(fleet.as_ref())
        .into_iter()
        .collect();
    let context = ValidationContext::new(module, None);
    let fit = |document: &Value| -> Result<Value> {
        if module == DAEMON_SETTINGS_MODULE {
            return Ok(document.clone());
        }
        captured
            .schema
            .fit_local_file(Layer::User, Some(module), &inputs, document, &context)
            .map_err(|error| {
                GateError::new(
                    super::super::capture::refusal_code(error.refusal.code),
                    super::super::refusal_rule::describe(&error.refusal, "user"),
                )
            })
            .map(|fit| fit.document)
    };
    let mut review_document = fit(&document)?;
    let mut raw_edits = Vec::with_capacity(edits.len());
    for edit in edits {
        let keys = pointer(&edit.path)?;
        for binding in crate::config_gate::fleet::binding::for_edit(
            &captured.schema,
            module,
            &edit.path,
            held_fleet,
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
        let raw = preserve_local_group(&document, &review_document, edit, &fit)?;
        patch(&mut document, &keys, &raw.action)?;
        patch(&mut review_document, &keys, &edit.action)?;
        raw_edits.push(raw);
    }
    crate::config_gate::value_diagnostics::check_canonical(&document, "")?;
    if let Some(error) = crate::config_gate::daemon_settings::check_proxy(module, &document) {
        return Err(error);
    }
    inputs.push(LayerValue::new(Layer::User, review_document));
    let refused = |refusal: subc_config::Refusal| {
        GateError::new(
            super::super::capture::refusal_code(refusal.code),
            super::super::refusal_rule::describe(&refusal, "user"),
        )
    };
    let mut reviewed = captured
        .schema
        .review_tuple(&inputs, &context)
        .map_err(refused)?;
    if module != DAEMON_SETTINGS_MODULE {
        // Explicit edits were checked before fitting. A set of the exact old
        // value still isn't a change to a line that waits for approval.
        let last = inputs.len() - 1;
        let fit = captured
            .schema
            .fit_local_file(
                Layer::User,
                Some(module),
                &inputs[..last],
                &inputs[last].value,
                &context,
            )
            .map_err(|error| refused(error.refusal))?;
        if !fit.is_complete() {
            inputs[last].value = fit.document;
            reviewed = captured
                .schema
                .review_tuple(&inputs, &context)
                .map_err(refused)?;
        }
    }
    let bytes = edit_text(captured.file.bytes.as_deref(), &raw_edits)?;
    let view = ConfigView::new(
        0,
        reviewed.effective,
        reviewed.sources,
        crate::config_gate::fleet::layers::with_fleet(
            module,
            &[ConfigLayerSnapshot::file(
                module,
                subc_protocol::config::ConfigLayer::User,
                captured.file.path.to_string_lossy(),
                Some(bytes.clone()),
            )],
            fleet.as_ref(),
            None,
        )?,
        ConfigStatus::Pending,
    );
    let recorded = RecordedValue::new(
        captured
            .schema
            .record(&document)
            .map_err(GateError::invalid)?,
    );
    if captured.file.bytes.as_deref() != Some(bytes.as_slice()) {
        captured.file.state = InputState::Present {
            digest: subc_config::raw_digest(&bytes),
        };
    }
    captured.file.bytes = Some(bytes);
    captured.view = view;
    let key = InputKey::Layer {
        module: module.clone(),
        path: captured.file.path.to_string_lossy().into_owned(),
    };
    let input = super::super::CapturedInput {
        state: captured.file.state.clone(),
        value: recorded,
    };
    candidate.diagnostic.inputs.insert(key, input);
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

/// By module: why its user file doesn't hold what was approved for it.
pub(super) fn loaded_write_back_status(state: &OwnerState) -> Result<BTreeMap<String, String>> {
    let (store, body) = state.store.loaded_admission_state();
    if store != StoreState::Stamped {
        return Ok(BTreeMap::new());
    }
    let mut behind: BTreeMap<_, _> = body
        .user_write_back
        .values()
        .map(|intent| {
            (
                intent.module.clone(),
                "the approved settings could not be safely written back".to_owned(),
            )
        })
        .collect();
    let Some(entry) = body
        .generations
        .get(&super::placement::last_approved_generation(body))
    else {
        return Ok(behind);
    };
    let Some(intents) = entry
        .generation
        .changeset
        .apply_plan
        .pointer("/edit_plan/write_back")
    else {
        return Ok(behind);
    };
    let intents: Vec<WriteBackIntent> = serde_json::from_value(intents.clone()).map_err(|_| {
        GateError::new(
            "config_unavailable",
            "approved write-back intents are invalid",
        )
    })?;
    for intent in intents {
        if let Some(reason) = behind.get_mut(&intent.module_id) {
            if let Some(note) = intent.note {
                *reason = note;
            }
            continue;
        }
        let disk = CapturedFile::open(&intent.path);
        let raw = disk
            .as_ref()
            .ok()
            .and_then(|file| file.bytes.as_deref())
            .map(subc_config::raw_digest);
        if raw.as_ref() == Some(&intent.candidate_digest)
            || holds_approved(
                disk.ok().and_then(|file| file.bytes.clone()).as_deref(),
                approved_file(body, &intent.module_id),
                &entry.generation.changeset,
                &intent.module_id,
            )
        {
            continue;
        }
        behind.insert(
            intent.module_id,
            "the file changed after this was approved".into(),
        );
    }
    Ok(behind)
}

/// Whether only other settings differ from the approved copy: the file has the
/// approved value of every setting that the approval changed.
fn holds_approved(
    disk: Option<&[u8]>,
    approved: Option<&[u8]>,
    changes: &subc_config::Changeset,
    module: &str,
) -> bool {
    let document = |bytes: Option<&[u8]>| bytes.map(parse_layer).transpose().ok().flatten();
    let (Some(disk), Some(approved)) = (document(disk), document(approved)) else {
        return false;
    };
    let mut changed = changes
        .fields
        .iter()
        .filter(|field| field.module_id == module && field.project_id.is_none())
        .peekable();
    disk != approved
        && changed.peek().is_some()
        && changed.all(|field| disk.pointer(&field.path) == approved.pointer(&field.path))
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
        self.prepare_edit_base_inner(base_generations, edits, touched, None, Vec::new())
    }

    pub(super) fn prepare_edit_base_inner(
        &self,
        base_generations: BTreeMap<String, u64>,
        mut edits: Vec<ConfigEdit>,
        touched: BTreeSet<String>,
        level_plan: Option<LevelPlan>,
        mut refusals: Vec<ConfigPlanRefusal>,
    ) -> Result<PreparedPlan> {
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        state.store.ensure_history_writable()?;
        self.write_user_files(&mut state, &[]);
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
        for (module, edits) in several_edits_of_one_file(&edits) {
            if edits.iter().all(|edit| check_target(edit).is_ok())
                && take_user_edits(
                    &mut candidate,
                    held_fleet.as_ref(),
                    &mut fleet_records,
                    &edits,
                )
                .is_ok()
            {
                accepted.insert(module, edits);
            }
        }
        // Whatever isn't right together is checked one after another, so that the
        // plan names the edits that are refused.
        edits.retain(|edit| !accepted.contains_key(&edit.module_id));
        for edit in edits {
            let result: Result<()> = (|| {
                check_target(&edit)?;
                take_user_edits(
                    &mut candidate,
                    held_fleet.as_ref(),
                    &mut fleet_records,
                    std::slice::from_ref(&edit),
                )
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
            let (file, base) = (
                &candidate.modules[&module].file,
                crate::config_gate::fleet::layers::user_layer(&bases[&module])
                    .and_then(|layer| layer.bytes.as_deref()),
            );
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
pub(super) fn approved_file<'a>(
    body: &'a crate::config_store::StoreBody,
    module: &str,
) -> Option<&'a [u8]> {
    let delivery = body
        .generations
        .get(&super::placement::last_approved_generation(body))?
        .delivery
        .as_ref()?;
    let layer = if module == "subc" {
        delivery.daemon.as_ref()?
    } else {
        crate::config_gate::fleet::layers::user_layer(delivery.modules.get(module)?)?
    };
    layer.bytes.as_deref()
}

impl WriteBack {
    fn unchanged(&self) -> Result<()> {
        check_unchanged(&self.path, &self.expected)
    }

    pub(super) fn write_back(&self) -> Result<()> {
        if self.skipped {
            self.unchanged()?;
            return Err(GateError::new(
                "file_has_unapplied_edits",
                "the user file contains unapproved edits",
            ));
        }
        replace_file(&self.path, &self.expected, &self.bytes)
    }
}

fn check_unchanged(path: &std::path::Path, expected: &InputState) -> Result<()> {
    if CapturedFile::open(path)?.state != *expected {
        return Err(GateError::new(
            "config_changed_since_review",
            "the user file changed since planning",
        ));
    }
    Ok(())
}

/// Use the daemon's normal atomic replacement for user-layer files. It keeps the
/// file's mode, but not explicit ACLs or extended attributes.
pub(super) fn replace_file(
    path: &std::path::Path,
    expected: &InputState,
    bytes: &[u8],
) -> Result<()> {
    use std::io::Write;
    check_unchanged(path, expected)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid("a user file needs a parent"))?;
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce)
        .map_err(|_| GateError::new("config_unavailable", "could not allocate a temporary file"))?;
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
        if let Ok(metadata) = std::fs::metadata(path) {
            file.set_permissions(metadata.permissions())
                .map_err(|_| invalid("could not preserve file permissions"))?;
        }
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| invalid("could not flush the replacement file"))?;
        drop(file);
        check_unchanged(path, expected)?;
        subc_os::durable_replace(&temporary, path)
            .map_err(|_| invalid("could not atomically replace the user file"))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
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
        let mut view = plan.view.clone();
        // A note can arrive after the plan was made.
        plan.changed_files
            .name_authors(&self.edit_notes(), &mut view);
        Ok(view)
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
        for file in &edit.files {
            file.write_back()?;
        }
        if edit.user_modules.contains(DAEMON_SETTINGS_MODULE) {
            self.refresh_daemon_settings(&mut state);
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
