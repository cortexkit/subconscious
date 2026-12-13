//! The runtime side of fleet settings: planning a setting record, applying
//! delivered records, and reporting what this computer did with them.
//!
//! On a stamped store, applying or removing a fleet value commits one
//! generation per changed subject with approval channel `fleet_record`. Each
//! carries the approved files exactly as the last approved generation holds
//! them; only the module's views gain the new fleet layer. Pending, not yet
//! approved edits to settings files are never part of such a generation. On
//! an unstamped store the rows are kept and the live views merge them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use subc_config::{ApprovalChannel, Generation, GenerationState, Layer, Schema};
use subc_control::config::{ConfigEdit, ConfigEditAction, ConfigFleetPlan, ConfigFleetSubject};
use subc_protocol::config::{ConfigDeclareRequest, ConfigLayer, ConfigView};
use subc_protocol::fleet_settings::{FleetDeliverRequest, FleetDeliverResponse, FleetRecordState};

use super::*;
use crate::config_gate::fleet::{
    decide::{self, ModuleFacts, Modules},
    layers, plan, subject,
};
use crate::config_gate::project_layers::ProjectLayerSchema;
use crate::config_store::{
    CommitKind, DeliverySnapshot, FleetSettings, HistoryEntry, StoreBody, Tuple,
};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Module ids that never take fleet settings: the daemon's own settings.
fn reserved(module: &str) -> bool {
    module == crate::config_gate::daemon_settings::DAEMON_SETTINGS_MODULE
        || module == crate::config_store::DAEMON_MODULE
}

/// A module as this computer currently runs it: its schema and user view.
struct ModuleView {
    schema: Schema,
    view: ConfigView,
}

impl ModuleView {
    fn facts(&self) -> Result<ModuleFacts> {
        let user = layers::user_layer(&self.view)
            .and_then(|layer| layer.bytes.as_deref())
            .map(crate::config_gate::capture::parse_layer)
            .transpose()?;
        Ok(ModuleFacts {
            schema: self.schema.clone(),
            user,
            sources: self.view.sources.clone(),
        })
    }
}

fn schema_of(declaration: &ConfigDeclareRequest) -> Result<Schema> {
    Schema::new(declaration.schema.clone())
        .map_err(|_| GateError::new("config_unavailable", "approved schema is damaged"))
}

/// The last approved generation's delivery: cumulative across modules.
fn approved_delivery(body: &StoreBody) -> Option<(u64, &HistoryEntry, &DeliverySnapshot)> {
    let id = placement::last_approved_generation(body);
    let entry = body.generations.get(&id)?;
    Some((id, entry, entry.delivery.as_ref()?))
}

fn stamped_modules(body: &StoreBody) -> Result<BTreeMap<String, ModuleView>> {
    let Some((_, _, delivery)) = approved_delivery(body) else {
        return Ok(BTreeMap::new());
    };
    let mut modules = BTreeMap::new();
    for (module, view) in &delivery.modules {
        let Some(declaration) = delivery.declarations.get(module) else {
            continue;
        };
        if reserved(module) {
            continue;
        }
        modules.insert(
            module.clone(),
            ModuleView {
                schema: schema_of(declaration)?,
                view: view.clone(),
            },
        );
    }
    Ok(modules)
}

impl RuntimeOwner {
    /// Views of the modules a fleet setting can apply to right now: the
    /// approved ones on a stamped store, the connected ones otherwise.
    fn fleet_modules(&self) -> Result<(StoreState, BTreeMap<String, ModuleView>)> {
        let (store_state, declarations) = {
            let mut state = self.lock()?;
            state.check_authority_for_read()?;
            let (store_state, body) = state.store.loaded_admission_state();
            match store_state {
                StoreState::Stamped => return Ok((store_state, stamped_modules(body)?)),
                StoreState::Unstamped => {}
                _ => {
                    return Err(GateError::new(
                        "config_gated",
                        "configuration store is in recovery",
                    ))
                }
            }
            let declarations: BTreeMap<_, _> = state
                .active_declarations
                .iter()
                .filter(|(module, _)| !reserved(module))
                .filter_map(|(module, connection)| {
                    let (_, declaration) = state.declarations.get(connection)?;
                    Some((module.clone(), declaration.clone()))
                })
                .collect();
            (store_state, declarations)
        };
        // Read the live user files without holding the owner.
        let mut modules = BTreeMap::new();
        for (module, declaration) in declarations {
            let Ok(mut captured) = self.capturer.capture_module_settings(
                &BTreeMap::from([(module.clone(), declaration)]),
                &BTreeSet::from([module.clone()]),
            ) else {
                continue;
            };
            if let Some(captured) = captured.modules.remove(&module) {
                modules.insert(
                    module,
                    ModuleView {
                        schema: captured.schema,
                        view: captured.view,
                    },
                );
            }
        }
        Ok((store_state, modules))
    }

    /// `config.plan` with one edit on the `fleet` layer. Validates the edit
    /// against the module's schema and its current fleet layer, and returns the
    /// unsigned record. Nothing is stored.
    pub(crate) fn fleet_plan(
        &self,
        machine_id: Option<&str>,
        edits: Vec<ConfigEdit>,
    ) -> Result<ConfigFleetPlan> {
        let [edit] = <[ConfigEdit; 1]>::try_from(edits).map_err(|_| {
            GateError::new("invalid_params", "a fleet plan carries exactly one edit")
        })?;
        if edit.layer != crate::config_gate::fleet::FLEET_LAYER
            || edit.workspace_id.is_some()
            || edit.project_id.is_some()
        {
            return Err(GateError::new(
                "invalid_params",
                "a fleet edit names the fleet layer and no workspace or project",
            ));
        }
        let machine_id = machine_id.ok_or_else(|| {
            GateError::new("config_unavailable", "this computer has no machine id")
        })?;
        let module = edit.module_id.as_str();
        let pointer = edit.path.as_str();
        let (_, mut modules) = self.fleet_modules()?;
        let Some(current) = modules.remove(module).filter(|_| !reserved(module)) else {
            return Err(GateError::new(
                "unknown_module",
                "the module has no admitted settings schema",
            ));
        };
        if !subject::marked(&current.schema, pointer) {
            return Err(GateError::new(
                "layer_forbidden",
                format!("{pointer} is not a fleet setting"),
            )
            .with_settings_pointer(pointer.to_owned()));
        }
        let value = match edit.action {
            ConfigEditAction::Set { set } => subject::FleetValue::Set(set),
            ConfigEditAction::Remove { .. } => subject::FleetValue::Clear,
        };
        let held = {
            let state = self.lock()?;
            state.store.loaded_fleet_settings().cloned()
        };
        let fleet_id = held
            .as_ref()
            .map(|held| held.fleet_id.clone())
            .ok_or_else(|| {
                GateError::new(
                    "fleet_unavailable",
                    "this computer has not received the fleet's records yet",
                )
            })?;
        if let subject::FleetValue::Set(set) = &value {
            check_planned_value(module, pointer, set, &current, held.as_ref())?;
        }
        plan::plan(
            plan::PlannedSetting {
                fleet_id: &fleet_id,
                machine_id,
                module,
                pointer,
                value,
                issued_at_ms: now_ms(),
                id: plan::random_id()?,
            },
            held.as_ref(),
        )
    }

    /// Apply one `config.fleet_deliver` call and answer every named record.
    pub(crate) fn fleet_deliver(
        &self,
        machine_id: Option<&str>,
        request: FleetDeliverRequest,
    ) -> Result<FleetDeliverResponse> {
        let machine_id = machine_id.unwrap_or_default();
        let (_, views) = self.fleet_modules()?;
        let facts = views
            .iter()
            .map(|(module, view)| Ok((module.clone(), view.facts()?)))
            .collect::<Result<Modules>>()?;
        let now = now_ms();
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        let held = state.store.loaded_fleet_settings().cloned();
        let decision = decide::decide(&request, held.as_ref(), machine_id, now, &facts, &reserved)?;
        let response = FleetDeliverResponse::new(decision.results);
        if held.as_ref() != Some(&decision.rows) {
            self.publish_fleet_rows(state, held, decision.rows, &views, now)?;
        }
        Ok(response)
    }

    /// Publish new fleet rows. On a stamped store each changed subject commits
    /// a generation; on an unstamped store the connected modules whose fleet
    /// layer changed are told to fetch their view again.
    fn publish_fleet_rows(
        &self,
        mut state: OwnerGuard<'_>,
        held: Option<FleetSettings>,
        rows: FleetSettings,
        views: &BTreeMap<String, ModuleView>,
        now: u64,
    ) -> Result<()> {
        match state.store.loaded_admission_state().0 {
            StoreState::Stamped => {
                let body = state.store.body()?;
                let entries = fleet_generations(body, held.as_ref(), &rows)?;
                state
                    .store
                    .commit_fleet_settings(Some(rows), entries, now)?;
                drop(state);
            }
            StoreState::Unstamped => {
                let changed: Vec<_> = views
                    .iter()
                    .filter(|(module, view)| {
                        layers::module_document(held.as_ref(), module, &view.schema)
                            != layers::module_document(Some(&rows), module, &view.schema)
                    })
                    .map(|(module, _)| module.clone())
                    .collect();
                state
                    .store
                    .commit_fleet_settings(Some(rows), Vec::new(), now)?;
                for module in changed {
                    if let Some(connection) = state.active_declarations.get(&module).copied() {
                        state.unstamp_hints.insert(connection);
                    }
                }
                drop(state);
            }
            _ => {
                return Err(GateError::new(
                    "config_gated",
                    "configuration store is in recovery",
                ))
            }
        }
        self.notify_delivery_changed();
        Ok(())
    }

    /// Check `module`'s held fleet rows again after its settings declaration
    /// became known or changed: at declare, and after an approval that may
    /// have approved its declaration. Without this a row that waited for the
    /// module would stay `waiting` until the next delivery, which may never
    /// come. Publishes only when a row's state or reason changed. Returns
    /// whether it published.
    pub(crate) fn fleet_recheck(&self, module: &str) -> Result<bool> {
        if reserved(module) {
            return Ok(false);
        }
        let held = {
            let state = self.lock()?;
            state.store.loaded_fleet_settings().cloned()
        };
        if !held
            .as_ref()
            .is_some_and(|held| held.rows.values().any(|row| row.module_id == module))
        {
            return Ok(false);
        }
        let (_, views) = self.fleet_modules()?;
        let facts = views
            .iter()
            .filter(|(name, _)| name.as_str() == module)
            .map(|(name, view)| Ok((name.clone(), view.facts()?)))
            .collect::<Result<Modules>>()?;
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        // Re-read under the lock: a delivery may have published meanwhile.
        let Some(held) = state.store.loaded_fleet_settings().cloned() else {
            return Ok(false);
        };
        let rows = decide::recheck_module(&held, module, &facts, &reserved);
        if rows == held {
            return Ok(false);
        }
        self.publish_fleet_rows(state, Some(held), rows, &views, now_ms())?;
        Ok(true)
    }

    /// Re-check every module that has held fleet rows; see [`Self::fleet_recheck`].
    pub(crate) fn fleet_recheck_all(&self) -> Result<()> {
        let modules: BTreeSet<String> = {
            let state = self.lock()?;
            state
                .store
                .loaded_fleet_settings()
                .map(|held| {
                    held.rows
                        .values()
                        .map(|row| row.module_id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        for module in modules {
            self.fleet_recheck(&module)?;
        }
        Ok(())
    }

    /// `config.fleet_status`: every held subject, or those of one module.
    pub(crate) fn fleet_status(&self, module: Option<String>) -> Result<Vec<ConfigFleetSubject>> {
        let (_, views) = self.fleet_modules()?;
        let held = {
            let state = self.lock()?;
            state.store.loaded_fleet_settings().cloned()
        };
        let Some(held) = held else {
            return Ok(Vec::new());
        };
        Ok(held
            .rows
            .iter()
            .filter(|(_, row)| {
                module
                    .as_ref()
                    .is_none_or(|module| &row.module_id == module)
            })
            .map(|(key, row)| {
                let overridden = match (&row.value, views.get(&row.module_id)) {
                    (Some(_), Some(view)) if row.applies() => {
                        subject::overridden(&view.view.sources, &row.pointer)
                    }
                    _ => Vec::new(),
                };
                let state = match row.state {
                    FleetRecordState::Applied | FleetRecordState::AppliedOverridden
                        if row.value.is_some() =>
                    {
                        if overridden.is_empty() {
                            FleetRecordState::Applied
                        } else {
                            FleetRecordState::AppliedOverridden
                        }
                    }
                    state => state,
                };
                ConfigFleetSubject::new(
                    row.module_id.clone(),
                    row.pointer.clone(),
                    key.clone(),
                    row.record_id.clone(),
                    row.generation,
                    state,
                    row.reason.clone(),
                    overridden,
                )
            })
            .collect())
    }
}

/// A planned value must fit the module with the rest of its fleet layer in
/// place and this computer's own settings above it.
fn check_planned_value(
    module: &str,
    pointer: &str,
    value: &Value,
    current: &ModuleView,
    held: Option<&FleetSettings>,
) -> Result<()> {
    let refused = |detail: String| {
        GateError::new("value_invalid", detail).with_settings_pointer(pointer.to_owned())
    };
    if !subject::value_valid(&current.schema, module, pointer, value) {
        return Err(refused(format!("{pointer} is not valid here")));
    }
    let others = held
        .into_iter()
        .flat_map(|held| held.module_rows(module))
        .filter(|row| row.pointer != pointer)
        .filter_map(|row| Some((row.pointer.as_str(), row.value.as_ref()?)));
    let document = layers::assemble(
        others.chain(std::iter::once((pointer, value))),
        module,
        &current.schema,
    );
    layers::rebuild_user_view(module, &current.schema, &current.view, document.as_ref())
        .map_err(|_| refused(format!("{pointer} conflicts with this computer's settings")))?;
    Ok(())
}

/// One generation per subject whose applying value changed, in subject-key
/// order, each built on the previous one's delivery.
fn fleet_generations(
    body: &StoreBody,
    held: Option<&FleetSettings>,
    rows: &FleetSettings,
) -> Result<Vec<HistoryEntry>> {
    let Some((_, base_entry, delivery)) = approved_delivery(body) else {
        return Ok(Vec::new());
    };
    let mut delivery = delivery.clone();
    // The rows in effect so far: the held rows of this fleet, then each change.
    let mut current = held
        .filter(|held| held.fleet_id == rows.fleet_id)
        .cloned()
        .unwrap_or_else(|| FleetSettings {
            fleet_id: rows.fleet_id.clone(),
            rows: BTreeMap::new(),
        });
    let mut changes: Vec<(String, Option<String>)> = Vec::new();
    let keys: BTreeSet<_> = held
        .into_iter()
        .flat_map(|held| held.rows.keys())
        .chain(rows.rows.keys())
        .cloned()
        .collect();
    for key in keys {
        let before = held.and_then(|held| held.rows.get(&key));
        let after = rows.rows.get(&key);
        if before != after {
            changes.push((key, after.map(|row| row.record_id.clone())));
        }
    }
    // Values of an earlier fleet stop at once, even without a replacing record.
    let fleet_changed = held.is_some_and(|held| held.fleet_id != rows.fleet_id);
    let mut entries = Vec::new();
    if fleet_changed {
        let dropped = held.map(|held| held.rows.len()).unwrap_or_default();
        if dropped > 0 {
            let approval = format!("fleet:{}", rows.fleet_id);
            let mut affected = BTreeSet::new();
            for row in held.into_iter().flat_map(|held| held.rows.values()) {
                affected.insert(row.module_id.clone());
            }
            for module in affected {
                if let Some(entry) = module_generation(
                    body,
                    base_entry,
                    &mut delivery,
                    &module,
                    &current,
                    &approval,
                )? {
                    entries.push(entry);
                }
            }
        }
    }
    for (key, record) in changes {
        let module = rows
            .rows
            .get(&key)
            .or_else(|| held.and_then(|held| held.rows.get(&key)))
            .map(|row| row.module_id.clone());
        match rows.rows.get(&key) {
            Some(row) => {
                current.rows.insert(key.clone(), row.clone());
            }
            None => {
                current.rows.remove(&key);
            }
        }
        let (Some(module), Some(record)) = (module, record) else {
            continue;
        };
        if let Some(entry) =
            module_generation(body, base_entry, &mut delivery, &module, &current, &record)?
        {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// The generation that gives `module` the fleet layer of `rows`, or `None`
/// when its views would not change. Updates `delivery` in place.
fn module_generation(
    body: &StoreBody,
    base_entry: &HistoryEntry,
    delivery: &mut DeliverySnapshot,
    module: &str,
    rows: &FleetSettings,
    approval_id: &str,
) -> Result<Option<HistoryEntry>> {
    let (Some(view), Some(declaration)) = (
        delivery.modules.get(module).cloned(),
        delivery.declarations.get(module).cloned(),
    ) else {
        return Ok(None);
    };
    let schema = schema_of(&declaration)?;
    let document = layers::module_document(Some(rows), module, &schema);
    if layers::view_document(&view) == document {
        return Ok(None);
    }
    let rebuilt = layers::rebuild_user_view(module, &schema, &view, document.as_ref())?;
    let mut fields: Vec<_> = crate::config_gate::review::expected_fields(
        module,
        &schema,
        Some(&view),
        Some(&schema),
        &rebuilt,
    )?
    .into_values()
    .collect();
    delivery.modules.insert(module.to_owned(), rebuilt);
    let mut tuples = BTreeSet::from([Tuple {
        module: module.to_owned(),
        project: None,
    }]);
    let project_schema = ProjectLayerSchema::new(schema.clone());
    if let Some(projects) = delivery.project_views.get_mut(module) {
        for (project, view) in projects.iter_mut() {
            let rebuilt =
                rebuild_tuple_view(&project_schema, module, project, view, document.as_ref())?;
            fields.extend(
                crate::config_gate::review::expected_fields(
                    module,
                    &schema,
                    Some(view),
                    Some(&schema),
                    &rebuilt,
                )?
                .into_values(),
            );
            *view = rebuilt;
            tuples.insert(Tuple {
                module: module.to_owned(),
                project: Some(project.clone()),
            });
        }
    }
    if let Some(cutoffs) = delivery.project_cutoffs.get_mut(module) {
        for (project, cutoff) in cutoffs.iter_mut() {
            cutoff.user = rebuild_tuple_view(
                &project_schema,
                module,
                project,
                &cutoff.user,
                document.as_ref(),
            )?;
            cutoff.workspace = rebuild_tuple_view(
                &project_schema,
                module,
                project,
                &cutoff.workspace,
                document.as_ref(),
            )?;
        }
    }
    let mut changeset = subc_config::Changeset::new();
    changeset.fields = fields;
    // Delivery reads the module's transition from the bound apply plan, as
    // for any approved change.
    crate::config_gate::apply::bind_plan(&mut changeset)?;
    let plan_digest = subc_config::digest(
        subc_config::PURPOSE_PLAN,
        &serde_json::json!({
            "fleet_record": approval_id,
            "module_id": module,
            "fleet": document,
        }),
    )
    .map_err(GateError::invalid)?;
    let mut generation = Generation::new(
        0,
        ApprovalChannel::FleetRecord,
        plan_digest,
        base_entry.generation.input_vector.clone(),
        changeset,
    );
    generation
        .module_states
        .insert(module.to_owned(), GenerationState::Pending);
    if let Some(digest) = base_entry.generation.declaration_digests.get(module) {
        generation
            .declaration_digests
            .insert(module.to_owned(), digest.clone());
    }
    Ok(Some(HistoryEntry {
        generation,
        kind: CommitKind::Approved,
        approval_id: approval_id.to_owned(),
        outcome: "approved".into(),
        tuples,
        project_outcomes: BTreeMap::new(),
        configuration: body.approved.clone(),
        delivery: Some(delivery.clone()),
    }))
}

/// Re-review a project-scoped view (`[fleet?, user?, workspace?, project?]`)
/// with a new fleet document.
fn rebuild_tuple_view(
    schema: &ProjectLayerSchema,
    module: &str,
    project: &str,
    view: &ConfigView,
    fleet: Option<&Value>,
) -> Result<ConfigView> {
    let mut user = None;
    let mut recorded = Vec::new();
    for layer in &view.layers {
        let Some(bytes) = layer.bytes.as_deref() else {
            continue;
        };
        match layer.layer {
            ConfigLayer::User => user = Some(crate::config_gate::capture::parse_layer(bytes)?),
            ConfigLayer::Workspace => {
                recorded.push(schema.record_layer(Layer::Workspace, bytes, module)?)
            }
            ConfigLayer::Project => {
                recorded.push(schema.record_layer(Layer::Project, bytes, module)?)
            }
            _ => {}
        }
    }
    let reviewed = schema.review_tuple(module, project, fleet.cloned(), user, &recorded, None)?;
    let mut rebuilt = view.clone();
    rebuilt.effective = reviewed.effective;
    rebuilt.sources = reviewed.sources;
    rebuilt.layers = layers::with_fleet(module, &view.layers, fleet, Some(project))?;
    Ok(rebuilt)
}
