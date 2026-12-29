//! The runtime side of fleet settings: planning a setting record, applying
//! delivered records, and reporting what this computer did with them.
//!
//! On a stamped store, applying or removing a fleet value commits one
//! generation per changed module with approval channel `fleet_record`. Each
//! carries the approved files exactly as the last approved generation holds
//! them; only the module's views gain the new fleet layer. Pending, not yet
//! approved edits to settings files are never part of such a generation. On
//! an unstamped store the rows are kept and the live views merge them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use subc_config::{ApprovalChannel, Generation, GenerationState, Layer, Schema};
use subc_control::config::{
    ConfigEdit, ConfigEditAction, ConfigFleetPending, ConfigFleetPlan, ConfigFleetRenewal,
    ConfigFleetSubject,
};
use subc_protocol::config::{ConfigDeclareRequest, ConfigLayer, ConfigView};
use subc_protocol::fleet_settings::{FleetDeliverRequest, FleetDeliverResponse, FleetRecordState};

use super::*;
use crate::config_gate::fleet::{
    decide::{self, ModuleFacts, Modules},
    layers, plan,
    records::held_record_digest,
    subject,
};
use crate::config_gate::project_layers::ProjectLayerSchema;
use crate::config_store::{
    CommitKind, DeliverySnapshot, FleetSettings, HistoryEntry, StoreBody, Tuple,
};

/// How many times a recheck is tried when the store keeps moving.
const RECHECK_ATTEMPTS: u32 = 4;

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Modules that take no fleet settings, whatever their schema marks: the
/// service's own settings, and Connected Devices, because it is the registry of
/// the device keys that prove every fleet record. Any other module decides by
/// itself with `x-ck-fleet` which of its settings a fleet record may set.
fn takes_no_fleet_settings(module: &str) -> bool {
    [
        crate::config_gate::daemon_settings::DAEMON_SETTINGS_MODULE,
        crate::config_store::DAEMON_MODULE,
        "callosum",
    ]
    .contains(&module)
}

/// What module facts read outside the owner lock depend on: the store's
/// publications and the connected declarations. A module's user file only
/// decides how a kept value is reported, so it isn't part of the witness.
fn fleet_witness(state: &OwnerState) -> (u64, BTreeMap<String, ConnectionId>) {
    (
        state.store.loaded_status().revision,
        state.active_declarations.clone(),
    )
}

#[cfg(test)]
type FleetReadHook = Box<dyn Fn(&RuntimeOwner)>;

#[cfg(test)]
thread_local! {
    /// Makes building a fleet generation fail, as a module whose views can't
    /// take its fleet values would.
    pub(super) static FAIL_FLEET_GENERATION: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
thread_local! {
    /// Runs after unstamped facts are read and before their freshness is
    /// checked, so a test can change the store or a file meanwhile.
    pub(super) static AFTER_FLEET_READ: std::cell::RefCell<Option<FleetReadHook>> =
        const { std::cell::RefCell::new(None) };
}

fn schema_of(declaration: &ConfigDeclareRequest) -> Result<Schema> {
    Schema::new(declaration.schema.clone())
        .map_err(|_| GateError::new("config_unavailable", "approved schema is damaged"))
}

/// The approved schema of `module` with what its last update keeps from
/// before.
pub(super) fn approved_schema(
    body: &StoreBody,
    module: &str,
    declaration: &ConfigDeclareRequest,
) -> Result<Schema> {
    let schema = schema_of(declaration)?;
    Ok(match body.release_settings(module) {
        Some(settings) => schema.carrying(&settings.carried).unwrap_or(schema),
        None => schema,
    })
}

/// The schema of a stored view that belongs to `declaration`, which may be the
/// one before the module's last update.
pub(super) fn view_schema(
    body: &StoreBody,
    module: &str,
    declaration: &ConfigDeclareRequest,
) -> Option<Schema> {
    let schema =
        crate::config_gate::settings_fingerprint::normalized_schema(&declaration.schema).ok()?;
    let Some(releases) = body.releases.modules.get(module) else {
        return Some(schema);
    };
    let input = crate::config_gate::capture::declaration_input(module, declaration).ok()?;
    let subc_config::InputState::Present { digest } = input.state else {
        return Some(schema);
    };
    let kept = [&releases.settings, &releases.settings_before]
        .into_iter()
        .flatten()
        .find(|settings| settings.declaration == digest);
    Some(match kept {
        Some(settings) => schema.carrying(&settings.carried).unwrap_or(schema),
        None => schema,
    })
}

/// Take every `x-ck-fleet` hint out of `schema`, visiting schema positions only.
fn strip_marks(schema: &mut Value) {
    /// Keywords whose value is one schema or a list of schemas (`items` is
    /// either, by draft).
    const SCHEMAS: &[&str] = &[
        "items",
        "prefixItems",
        "additionalItems",
        "unevaluatedItems",
        "contains",
        "additionalProperties",
        "unevaluatedProperties",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
        "allOf",
        "anyOf",
        "oneOf",
        "contentSchema",
    ];
    /// Keywords whose value maps names to schemas. A `dependencies` entry may
    /// be a list of names instead, which holds no schema.
    const MAP: &[&str] = &[
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
        "dependencies",
    ];
    // Only schema positions are visited, never values such as `default`,
    // `const`, `enum` or `examples`, which may hold a key of the same name.
    // Each `$ref` to a pointer in this document is collected, so its target is
    // visited too, wherever it sits.
    fn strip(schema: &mut Value, refs: &mut Vec<String>) {
        let Value::Object(object) = schema else {
            return;
        };
        object.remove("x-ck-fleet");
        if let Some(Value::String(target)) = object.get("$ref") {
            if let Some(pointer) = target.strip_prefix('#') {
                refs.push(pointer.to_owned());
            }
        }
        for (keyword, value) in object.iter_mut() {
            let keyword = keyword.as_str();
            if SCHEMAS.contains(&keyword) {
                match value {
                    Value::Array(items) => items.iter_mut().for_each(|item| strip(item, refs)),
                    value => strip(value, refs),
                }
            } else if MAP.contains(&keyword) {
                if let Value::Object(members) = value {
                    members.values_mut().for_each(|member| strip(member, refs));
                }
            }
        }
    }
    let mut refs = Vec::new();
    strip(schema, &mut refs);
    let mut visited = std::collections::BTreeSet::new();
    while let Some(pointer) = refs.pop() {
        if !visited.insert(pointer.clone()) {
            continue;
        }
        if let Some(target) = schema.pointer_mut(&pointer) {
            strip(target, &mut refs);
        }
    }
}

/// A damaged approved schema with every `x-ck-fleet` mark taken out. An
/// approved schema is usually damaged because an earlier release accepted a
/// mark this one refuses; without its marks it parses, and with no fleet
/// layer the marks change nothing, so views merged under it equal the ones
/// the healthy schema would give.
fn schema_without_marks(declaration: &ConfigDeclareRequest) -> Result<Schema> {
    let mut schema = declaration.schema.clone();
    strip_marks(&mut schema);
    Schema::new(schema)
        .map_err(|_| GateError::new("config_unavailable", "approved schema is damaged"))
}

/// The last approved generation's delivery: cumulative across modules.
fn approved_delivery(body: &StoreBody) -> Option<(u64, &HistoryEntry, &DeliverySnapshot)> {
    let id = placement::last_approved_generation(body);
    let entry = body.generations.get(&id)?;
    Some((id, entry, entry.delivery.as_ref()?))
}

/// The facts of an approved module: its schema and its approved user settings.
fn stamped_facts(module: &str, delivery: &DeliverySnapshot) -> Result<ModuleFacts> {
    let declaration = delivery
        .declarations
        .get(module)
        .ok_or_else(|| GateError::new("config_unavailable", "approved declaration is missing"))?;
    let view = delivery
        .modules
        .get(module)
        .ok_or_else(|| GateError::new("config_unavailable", "approved view is missing"))?;
    let user = layers::user_layer(view)
        .and_then(|layer| layer.bytes.as_deref())
        .map(crate::config_gate::capture::parse_layer)
        .transpose()?;
    Ok(ModuleFacts {
        schema: schema_of(declaration)?,
        user,
    })
}

fn stamped_modules(body: &StoreBody) -> Modules {
    let mut modules = Modules::default();
    let Some((_, _, delivery)) = approved_delivery(body) else {
        return modules;
    };
    for module in delivery
        .modules
        .keys()
        .filter(|module| !takes_no_fleet_settings(module))
    {
        match stamped_facts(module, delivery) {
            Ok(facts) => {
                modules.facts.insert(module.clone(), facts);
            }
            Err(error) => {
                // A damaged approved module keeps its rows as they are; it
                // doesn't fail the call for every other module.
                tracing::warn!(module_id = %module, code = %error.code, "fleet settings can't read a module's approved settings");
                modules.unreadable.insert(module.clone());
                if delivery
                    .declarations
                    .get(module)
                    .is_some_and(|declaration| schema_of(declaration).is_err())
                {
                    modules.damaged.insert(module.clone());
                }
            }
        }
    }
    modules
}

impl RuntimeOwner {
    /// A connected module's facts: its declared schema and its live user
    /// settings file, read as the person wrote it, without any fleet value.
    fn live_facts(&self, module: &str, declaration: &ConfigDeclareRequest) -> Result<ModuleFacts> {
        let schema = schema_of(declaration)?;
        let path = self.capturer.module_settings_path(module, declaration)?;
        let file = crate::config_gate::capture::CapturedFile::open(&path)?;
        let user = file
            .bytes
            .as_deref()
            .map(crate::config_gate::capture::parse_layer)
            .transpose()?;
        Ok(ModuleFacts { schema, user })
    }

    /// The owner lock, with the facts of the modules a fleet setting can apply
    /// to: the approved modules of a stamped store, or the connected ones of an
    /// unstamped store. Unstamped facts read live user files without holding the
    /// owner. If the store or a declaration
    /// changed meanwhile they are read once more, and a second change answers
    /// `config_busy` rather than deciding on a schema that is out of date.
    fn fleet_facts_locked(&self) -> Result<(OwnerGuard<'_>, Modules)> {
        let mut retried = false;
        loop {
            let (witness, declarations) = {
                let mut state = self.lock()?;
                state.check_authority_for_read()?;
                match state.store.loaded_admission_state().0 {
                    StoreState::Stamped => {
                        let modules = stamped_modules(state.store.loaded_admission_state().1);
                        return Ok((state, modules));
                    }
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
                    .filter_map(|(module, connection)| {
                        let (_, declaration) = state.declarations.get(connection)?;
                        Some((module.clone(), declaration.clone()))
                    })
                    .collect();
                (fleet_witness(&state), declarations)
            };
            // Read the live user files without holding the owner.
            let mut modules = Modules::default();
            for (module, declaration) in &declarations {
                match self.live_facts(module, declaration) {
                    Ok(facts) => {
                        modules.facts.insert(module.clone(), facts);
                    }
                    Err(error) => {
                        tracing::debug!(module_id = %module, code = %error.code, "fleet settings can't read a module's settings file");
                        modules.unreadable.insert(module.clone());
                    }
                }
            }
            #[cfg(test)]
            AFTER_FLEET_READ.with(|hook| {
                if let Some(hook) = hook.borrow().as_ref() {
                    hook(self);
                }
            });
            let mut state = self.lock()?;
            state.check_authority_for_read()?;
            let moved = state.store.loaded_admission_state().0 != StoreState::Unstamped
                || fleet_witness(&state) != witness;
            if moved && !retried {
                retried = true;
                continue;
            }
            if moved {
                return Err(GateError::new(
                    "config_busy",
                    "the configuration store changed while fleet settings were checked",
                ));
            }
            modules
                .facts
                .retain(|module, _| !takes_no_fleet_settings(module));
            modules
                .unreadable
                .retain(|module| !takes_no_fleet_settings(module));
            return Ok((state, modules));
        }
    }

    /// `config.plan` with one edit on the `fleet` layer. Checks the value as a
    /// delivery of the planned record would (on its own, against the schema of
    /// the setting marked `x-ck-fleet`), and returns the unsigned record.
    /// Nothing is stored.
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
        if machine_id.is_none() {
            return Err(GateError::new(
                "config_unavailable",
                "this computer has no machine id",
            ));
        }
        let module = edit.module_id.as_str();
        let pointer = edit.path.as_str();
        let (state, mut modules) = self.fleet_facts_locked()?;
        let held = state.store.loaded_fleet_settings().cloned();
        drop(state);
        if modules.unreadable.contains(module) {
            return Err(GateError::new(
                "config_unavailable",
                "the module's settings can't be read",
            ));
        }
        let Some(current) = modules
            .facts
            .remove(module)
            .filter(|_| !takes_no_fleet_settings(module))
        else {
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
        let fleet_id = held
            .as_ref()
            .map(|held| held.fleet_id.clone())
            .ok_or_else(fleet_unavailable)?;
        check_planned_value(module, pointer, &value, &current.schema)?;
        plan::plan(
            plan::PlannedSetting {
                fleet_id: &fleet_id,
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
    /// The rows, the module views and the answers come from one decision and
    /// are committed together, or the call fails and nothing changes.
    pub(crate) fn fleet_deliver(
        &self,
        machine_id: Option<&str>,
        request: FleetDeliverRequest,
    ) -> Result<FleetDeliverResponse> {
        let machine_id = machine_id.ok_or_else(|| {
            GateError::new("config_unavailable", "this computer has no machine id")
        })?;
        let now = now_ms();
        let (state, modules) = self.fleet_facts_locked()?;
        let held = state.store.loaded_fleet_settings().cloned();
        // A project write in flight was checked against these subjects'
        // records: they keep them until it ends. A fleet switch would change
        // every record, so it waits as a whole.
        let frozen = self.fleet_bound_writes.subjects();
        let switching = held
            .as_ref()
            .is_some_and(|held| held.fleet_id != request.fleet_id);
        if switching && !frozen.is_empty() {
            return Err(GateError::new(
                "config_busy",
                "a settings write checked against this fleet's records is still running",
            ));
        }
        let decision = decide::decide(
            &request,
            held.as_ref(),
            machine_id,
            now,
            &modules,
            &takes_no_fleet_settings,
            &frozen,
        )?;

        if let Some(previous) = held
            .as_ref()
            .filter(|held| held.fleet_id != request.fleet_id)
        {
            tracing::info!(
                previous_fleet_id = %previous.fleet_id,
                fleet_id = %request.fleet_id,
                dropped_rows = previous.rows.len(),
                "fleet settings delivery names another fleet; the earlier fleet's values stop applying"
            );
        }
        if held.as_ref() != Some(&decision.rows) {
            self.publish_fleet_rows(state, held, decision.rows, now)?;
        }
        Ok(FleetDeliverResponse::new(decision.results))
    }

    /// Publish new fleet rows. On a stamped store each module whose fleet
    /// rows changed commits one generation, in the same publication as the
    /// rows; if any module's views can't be rebuilt, nothing is published.
    /// On an unstamped store the connected modules whose rows changed are
    /// told to fetch their view again.
    fn publish_fleet_rows(
        &self,
        mut state: OwnerGuard<'_>,
        held: Option<FleetSettings>,
        rows: FleetSettings,
        now: u64,
    ) -> Result<()> {
        let size = decide::encoded_bytes(&rows);
        if size > decide::MAX_FLEET_BYTES {
            return Err(GateError::new(
                "config_unavailable",
                format!("fleet rows would take {size} bytes, over their limit"),
            ));
        }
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
                let changed = changed_modules(held.as_ref(), &rows);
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
    /// changed: at declare, and after an approval. Without this a row that
    /// waited for the module would stay `waiting` until the next delivery,
    /// which may never come. Edits to this computer's own settings need no
    /// check: they never change which value is kept, only how it is reported.
    /// Publishes only when a row changed. Returns whether it published.
    ///
    /// `fitting` goes from one module's check to the next: the rows that were
    /// found to be within the caps. While the store holds the same rows, they
    /// aren't counted again.
    pub(crate) fn fleet_recheck(
        &self,
        module: &str,
        fitting: &mut Option<FleetSettings>,
    ) -> Result<bool> {
        let has_rows = {
            let turn = self.turn();
            let state = self.inner.lock().map_err(|_| {
                GateError::new("config_unavailable", "configuration owner lock is poisoned")
            })?;
            drop(turn);
            state
                .store
                .loaded_fleet_settings()
                .is_some_and(|held| held.rows.values().any(|row| row.module_id == module))
        };
        if !has_rows {
            return Ok(false);
        }
        let (state, modules) = self.fleet_facts_locked()?;
        let Some(loaded) = state.store.loaded_fleet_settings() else {
            return Ok(false);
        };
        let known = fitting.take().filter(|known| known == loaded);
        let mut fits = known.is_some();
        let held = known.unwrap_or_else(|| loaded.clone());
        // Subjects a project write in flight was checked against keep their
        // rows until it ends; its end checks the module again.
        let frozen = self.fleet_bound_writes.subjects();
        let Some(rows) = decide::recheck_module(
            &held,
            module,
            &modules,
            &takes_no_fleet_settings,
            &frozen,
            &mut fits,
        ) else {
            *fitting = fits.then_some(held);
            return Ok(false);
        };
        self.publish_fleet_rows(state, Some(held), rows, now_ms())?;
        Ok(true)
    }

    /// [`Self::fleet_recheck`], tried again when the store or a declaration
    /// kept moving while the module was read (`config_busy`): up to
    /// [`RECHECK_ATTEMPTS`] tries, waiting longer before each. The last
    /// failure is logged; a busy store must not leave a waiting record waiting
    /// until the next declare, approval or delivery.
    pub(crate) fn fleet_recheck_retrying(&self, module: &str, fitting: &mut Option<FleetSettings>) {
        let mut wait = std::time::Duration::from_millis(10);
        for attempt in 1..=RECHECK_ATTEMPTS {
            match self.fleet_recheck(module, fitting) {
                Ok(_) => return,
                Err(error) if error.code == "config_busy" && attempt < RECHECK_ATTEMPTS => {
                    std::thread::sleep(wait);
                    wait *= 4;
                }
                Err(error) => {
                    tracing::warn!(module_id = %module, code = %error.code, attempts = attempt, "fleet settings could not be checked again for a module");
                    return;
                }
            }
        }
    }

    /// Re-check every module that has held fleet rows; see
    /// [`Self::fleet_recheck_retrying`]. A module whose check fails is logged
    /// and skipped; the others still run.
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
        let mut fitting = None;
        for module in modules {
            self.fleet_recheck_retrying(&module, &mut fitting);
        }
        Ok(())
    }

    /// Hold `bindings` for a project write; when the write ends, check the
    /// held modules again on a thread of their own, so a promotion the hold
    /// put off isn't left waiting for the next delivery.
    pub(crate) fn fleet_hold(
        self: &std::sync::Arc<Self>,
        bindings: Vec<crate::config_gate::fleet::binding::FleetBinding>,
    ) -> crate::config_gate::fleet::binding::HoldRequest {
        let owner = std::sync::Arc::downgrade(self);
        let modules: BTreeSet<String> = bindings
            .iter()
            .map(|binding| binding.module_id.clone())
            .collect();
        crate::config_gate::fleet::binding::HoldRequest {
            writes: self.fleet_bound_writes.clone(),
            bindings,
            on_release: Box::new(move || {
                let spawned = std::thread::Builder::new()
                    .name("fleet-recheck".into())
                    .spawn(move || {
                        if let Some(owner) = owner.upgrade() {
                            let mut fitting = None;
                            for module in modules {
                                owner.fleet_recheck_retrying(&module, &mut fitting);
                            }
                        }
                    });
                if let Err(error) = spawned {
                    tracing::warn!(%error, "fleet settings couldn't check modules again after a settings write");
                }
            }),
        }
    }

    /// `config.fleet_status`: every held subject, or those of one module; see
    /// [`status_subjects`].
    pub(crate) fn fleet_status(&self, module: Option<String>) -> Result<Vec<ConfigFleetSubject>> {
        let (state, modules) = self.fleet_facts_locked()?;
        let held = state.store.loaded_fleet_settings().cloned();
        let subjects = status_subjects(
            state.store.loaded_admission_state().1,
            &modules,
            held.as_ref(),
            module.as_deref(),
        );
        drop(state);
        Ok(subjects)
    }

    /// `config.fleet_renew`: the values that apply here and that the key
    /// `signer` signed, as unsigned records for another key, and where the
    /// next call goes on; see [`plan::renewals`]. Nothing is stored.
    pub(crate) fn fleet_renew(
        &self,
        signer: &str,
        after: Option<&str>,
    ) -> Result<(Vec<ConfigFleetRenewal>, Option<String>)> {
        for (name, value, digits) in [("signer", Some(signer), 64), ("after", after, 32)] {
            let valid = |value: &str| {
                value.len() == digits
                    && value
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            };
            if !value.is_none_or(valid) {
                return Err(GateError::new(
                    "invalid_params",
                    format!("{name} must be {digits} lowercase hex digits"),
                ));
            }
        }
        let (state, modules) = self.fleet_facts_locked()?;
        let held = state.store.loaded_fleet_settings().cloned();
        drop(state);
        let held = held.ok_or_else(fleet_unavailable)?;
        plan::renewals(&held, &modules, signer, after, now_ms())
    }
}

fn fleet_unavailable() -> GateError {
    GateError::new(
        "fleet_unavailable",
        "this computer has not received the fleet's records yet",
    )
}

/// The subjects `config.fleet_status` reports: every held subject, or those
/// of `module`. The subjects of a module whose approved schema can't be
/// parsed carry the reason `schema_damaged`. Such a module's views can still
/// hold values no held record gives (an earlier fleet's, when they couldn't
/// be taken out); each is listed as `applied` with `schema_damaged`, its
/// pointer, and an empty record id.
fn status_subjects(
    body: &StoreBody,
    modules: &Modules,
    held: Option<&FleetSettings>,
    module: Option<&str>,
) -> Vec<ConfigFleetSubject> {
    let wanted = |module_id: &str| module.is_none_or(|module| module == module_id);
    let mut subjects: Vec<ConfigFleetSubject> = stale_fleet_values(body, modules, held)
        .into_iter()
        .filter(|(module_id, _)| wanted(module_id))
        .map(|(module_id, pointer)| {
            ConfigFleetSubject::new(
                module_id,
                pointer,
                String::new(),
                String::new(),
                0,
                FleetRecordState::Applied,
                Some(decide::REASON_SCHEMA_DAMAGED.to_owned()),
                Vec::new(),
            )
        })
        .collect();
    let Some(held) = held else {
        return subjects;
    };
    subjects.extend(
        held.rows
            .iter()
            .filter(|(_, row)| wanted(&row.module_id))
            .map(|(key, row)| {
                let overridden = match (&row.value, modules.get(&row.module_id)) {
                    (Some(_), Some(facts)) if row.applies() => facts.overridden(&row.pointer),
                    _ => Vec::new(),
                };
                let state = decide::shown_state(row, modules);
                let reason = if modules.damaged.contains(&row.module_id) {
                    Some(decide::REASON_SCHEMA_DAMAGED.to_owned())
                } else {
                    row.reason.clone()
                };
                let pending = row.pending.as_deref().map(|pending| {
                    ConfigFleetPending::new(
                        pending.record_id.clone(),
                        pending.generation,
                        pending.state,
                        pending.reason.clone(),
                    )
                    .with_record_digest(held_record_digest(pending))
                });
                ConfigFleetSubject::new(
                    row.module_id.clone(),
                    row.pointer.clone(),
                    key.clone(),
                    row.record_id.clone(),
                    row.generation,
                    state,
                    reason,
                    overridden,
                )
                .with_record_digest(held_record_digest(row))
                .with_pending(pending)
            }),
    );
    subjects
}

/// The values in a damaged module's approved view that came from a fleet
/// layer (their source is `fleet`) and that no applying held row covers:
/// `(module, pointer)`.
fn stale_fleet_values(
    body: &StoreBody,
    modules: &Modules,
    held: Option<&FleetSettings>,
) -> Vec<(String, String)> {
    let Some((_, _, delivery)) = approved_delivery(body) else {
        return Vec::new();
    };
    let mut stale = Vec::new();
    for module in &modules.damaged {
        let Some(view) = delivery.modules.get(module) else {
            continue;
        };
        let covered = |pointer: &str| {
            held.into_iter()
                .flat_map(|held| held.module_rows(module))
                .any(|row| {
                    pointer == row.pointer
                        || pointer
                            .strip_prefix(row.pointer.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
        };
        for (pointer, layer) in &view.sources {
            if *layer == subc_protocol::config::Layer::Fleet && !covered(pointer) {
                stale.push((module.clone(), pointer.clone()));
            }
        }
    }
    stale
}

/// The modules with a row that changed between `held` and `rows`, including
/// every module of an earlier fleet that `rows` replaces.
fn changed_modules(held: Option<&FleetSettings>, rows: &FleetSettings) -> BTreeSet<String> {
    let same = held.filter(|held| held.fleet_id == rows.fleet_id);
    let mut changed = BTreeSet::new();
    let keys: BTreeSet<&String> = same
        .into_iter()
        .flat_map(|held| held.rows.keys())
        .chain(rows.rows.keys())
        .collect();
    for key in keys {
        let before = same.and_then(|held| held.rows.get(key));
        let after = rows.rows.get(key);
        if before != after {
            if let Some(row) = after.or(before) {
                changed.insert(row.module_id.clone());
            }
        }
    }
    if let Some(earlier) = held.filter(|held| held.fleet_id != rows.fleet_id) {
        changed.extend(earlier.rows.values().map(|row| row.module_id.clone()));
    }
    changed
}

/// A planned value must pass the check a delivery of the planned record
/// makes, and its payload must fit the size a delivery accepts.
fn check_planned_value(
    module: &str,
    pointer: &str,
    value: &subject::FleetValue,
    schema: &Schema,
) -> Result<()> {
    let refused = |detail: String| {
        GateError::new("value_invalid", detail).with_settings_pointer(pointer.to_owned())
    };
    if decide::own_refusal(module, schema, pointer, value).is_some() {
        return Err(refused(format!("{pointer} is not valid here")));
    }
    let payload = serde_jcs::to_vec(&value.payload()).map_err(GateError::invalid)?;
    if payload.len() > decide::MAX_PAYLOAD_BYTES {
        return Err(refused(format!(
            "the value takes {} bytes, over the {} bytes a delivery accepts",
            payload.len(),
            decide::MAX_PAYLOAD_BYTES
        )));
    }
    Ok(())
}

/// One generation per module whose applying fleet values changed, each built
/// on the previous one's delivery, including a module whose value was
/// removed. A module whose approved schema can't be read is skipped; any
/// other module whose views can't take its new fleet layer fails the whole
/// publication, so rows and views never disagree.
fn fleet_generations(
    body: &StoreBody,
    held: Option<&FleetSettings>,
    rows: &FleetSettings,
) -> Result<Vec<HistoryEntry>> {
    let Some((_, base_entry, delivery)) = approved_delivery(body) else {
        return Ok(Vec::new());
    };
    let mut delivery = delivery.clone();
    let same_fleet = held.filter(|held| held.fleet_id == rows.fleet_id);
    let switched = held.is_some() && same_fleet.is_none();
    let mut entries = Vec::new();
    for module in changed_modules(held, rows) {
        // Rows that don't apply (waiting or refused) never change a view, so a
        // module whose applying values are the same needs no generation, and
        // its schema isn't even read: a damaged module can't block others.
        if applying(held, &module) == applying(Some(rows), &module) {
            continue;
        }
        // A module whose approved schema can't be read gets no new values (its
        // rows wait), but a removal, such as a fleet switch, still takes the
        // old values out of its views: they are merged again without a fleet
        // layer under the schema with its marks taken out. If even that fails,
        // its views stay as they are and `config.fleet_status` says so; it
        // must not fail the delivery for every other module.
        let damaged = delivery
            .declarations
            .get(&module)
            .is_some_and(|declaration| schema_of(declaration).is_err());
        if damaged && !applying(Some(rows), &module).is_empty() {
            tracing::warn!(module_id = %module, "fleet settings left a module's views as they are: its approved schema can't be read");
            continue;
        }
        let approval = if switched {
            format!("fleet:{}", rows.fleet_id)
        } else {
            let keys: BTreeSet<&String> = same_fleet
                .into_iter()
                .flat_map(|held| held.rows.keys())
                .chain(rows.rows.keys())
                .collect();
            keys.into_iter()
                .filter_map(|key| {
                    let before = same_fleet.and_then(|held| held.rows.get(key));
                    let after = rows.rows.get(key);
                    let row = after.or(before)?;
                    (row.module_id == module && before != after).then_some(row.record_id.as_str())
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        #[cfg(test)]
        if FAIL_FLEET_GENERATION.with(std::cell::Cell::get) {
            return Err(GateError::new(
                "config_unavailable",
                format!("{module}: a test made its views fail"),
            ));
        }
        if damaged {
            let stripped = delivery
                .declarations
                .get(&module)
                .ok_or_else(|| {
                    GateError::new("config_unavailable", "approved declaration is missing")
                })
                .and_then(schema_without_marks);
            let mut attempt = delivery.clone();
            match stripped.and_then(|schema| {
                module_generation(
                    body,
                    base_entry,
                    &mut attempt,
                    &module,
                    &schema,
                    rows,
                    &approval,
                )
            }) {
                Ok(entry) => {
                    delivery = attempt;
                    entries.extend(entry);
                }
                Err(error) => {
                    tracing::warn!(module_id = %module, code = %error.code, "fleet settings couldn't take an earlier fleet's values out of a module's views: its approved schema can't be read");
                }
            }
            continue;
        }
        let schema = delivery
            .declarations
            .get(&module)
            .map(|declaration| approved_schema(body, &module, declaration))
            .transpose()?;
        let entry = match schema {
            Some(schema) => module_generation(
                body,
                base_entry,
                &mut delivery,
                &module,
                &schema,
                rows,
                &approval,
            ),
            None => Ok(None),
        }
        .map_err(|error| {
            GateError::new(
                "config_unavailable",
                format!(
                    "{module}: its settings views can't take the fleet values: {}",
                    error.detail
                ),
            )
        })?;
        entries.extend(entry);
    }
    Ok(entries)
}

/// The values of `module` that apply in `rows`, by pointer.
fn applying<'a>(rows: Option<&'a FleetSettings>, module: &str) -> BTreeMap<&'a str, &'a Value> {
    rows.into_iter()
        .flat_map(|rows| rows.rows.values())
        .filter(|row| row.module_id == module && row.applies())
        .filter_map(|row| Some((row.pointer.as_str(), row.value.as_ref()?)))
        .collect()
}

/// The generation that gives `module` the fleet layer of `rows`, or `None`
/// when its views would not change. Updates `delivery` in place.
fn module_generation(
    body: &StoreBody,
    base_entry: &HistoryEntry,
    delivery: &mut DeliverySnapshot,
    module: &str,
    schema: &Schema,
    rows: &FleetSettings,
    approval_id: &str,
) -> Result<Option<HistoryEntry>> {
    let Some(view) = delivery.modules.get(module).cloned() else {
        return Ok(None);
    };
    let schema = schema.clone();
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
pub(super) fn rebuild_tuple_view(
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
            ConfigLayer::Workspace => recorded.push(
                schema
                    .record_file(Layer::Workspace, bytes)?
                    .for_workspace(layer.workspace_id.as_deref()),
            ),
            ConfigLayer::Project => recorded.push(schema.record_file(Layer::Project, bytes)?),
            _ => {}
        }
    }
    let reviewed = schema
        .review_tuple(module, project, fleet.cloned(), user, &recorded, None)?
        .tuple;
    let mut rebuilt = view.clone();
    rebuilt.effective = reviewed.effective;
    rebuilt.sources = reviewed.sources;
    rebuilt.layers = layers::with_fleet(module, &view.layers, fleet, Some(project))?;
    Ok(rebuilt)
}

#[cfg(test)]
#[path = "fleet_generation_tests.rs"]
mod tests;
