//! Settings reads separate admitted schema metadata from approved delivery values.

use super::settings_observation::{SettingsFiles, SettingsObservation};
use super::*;
use crate::config_gate::daemon_settings::{self, DAEMON_SETTINGS_MODULE};
use crate::config_gate::{
    left_out, project_layers::ProjectLayerSchema, reviewed_build, value_diagnostics, GateSnapshot,
    InputKey,
};
use crate::config_store::{HistoryEntry, StoreBody};
use serde_json::Value;
use subc_config::{Layer, Schema, ValidationContext};
use subc_control::config::{
    ConfigControlResponse, ConfigModule, ConfigSettingDependency, ConfigSettingProvider,
    ConfigSettingsLayer, ConfigShowReply, ConfigThrough,
};

#[path = "settings_projects.rs"]
pub(super) mod projects;

/// Owner inputs that can change a settings row without a file or catalog edit.
/// The publication separately compares the ungated module IDs from `config.status`.
#[derive(PartialEq, Eq)]
pub(super) struct SettingsVersion {
    store: (StoreState, u64),
    active: Vec<(ConnectionId, Option<u64>)>,
    plans: (u64, usize),
    live_projects: u64,
}

impl SettingsVersion {
    pub(super) fn from_state(state: &OwnerState) -> Self {
        Self {
            store: (
                state.store.loaded_admission_state().0,
                state.store.publication_sequence(),
            ),
            // Declarations are immutable per connection. Track their identity
            // and fallback acknowledgement without comparing the schemas.
            active: state
                .active_declarations
                .values()
                .map(|connection| {
                    (
                        *connection,
                        state.delivery.fallback_applied.get(connection).copied(),
                    )
                })
                .collect(),
            // Insertion (including replacement) advances the sequence; removal
            // alone changes the count. Neither requires inspecting plan bodies.
            plans: (state.gate.next_plan_sequence, state.gate.plans.len()),
            live_projects: state.delivery.live_projects.settings_revision,
        }
    }
}

struct SettingsSnapshot {
    declaration_pending: BTreeMap<String, subc_protocol::config::ConfigDeclarationPending>,
    fallback_applied: BTreeSet<String>,
    stamped: bool,
    declarations: BTreeMap<String, ConfigDeclareRequest>,
    pending: BTreeMap<String, Digest>,
    known: BTreeSet<String>,
}

#[derive(Default)]
struct ModuleApproval {
    approved: Option<u64>,
    active: Option<u64>,
    pending: bool,
    failed: Option<u64>,
}

impl RuntimeOwner {
    pub(crate) fn subscribe_settings(&self) -> tokio::sync::watch::Receiver<u64> {
        self.settings_changed.subscribe()
    }

    pub(crate) fn settings_projection_stale(&self) -> bool {
        // A disconnect can remove a declaration before a new version is published.
        self.projection_stale
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn settings_snapshot(
        &self,
        state: &OwnerState,
        approved: &GateSnapshot,
        mut known: BTreeSet<String>,
    ) -> Result<SettingsSnapshot> {
        let (_, body) = state.store.loaded_admission_state();
        let declarations = Self::loaded_declarations(state);
        known.extend(approved.inputs.keys().filter_map(|key| match key {
            InputKey::Entry(module) | InputKey::Declaration(module) => Some(module.clone()),
            _ => None,
        }));
        known.extend(declarations.keys().cloned());
        // The polling projection also knows configured modules without schemas.
        if !body.stamped {
            known.extend(
                self.polled_snapshot()?
                    .projection
                    .status
                    .ungated_modules
                    .iter()
                    .cloned(),
            );
        }
        let base_revision = state.store.loaded_admission_state().1.base_revision;
        let pending = known
            .iter()
            .filter_map(|module| {
                state
                    .gate
                    .pending_file_plan(module, base_revision)
                    .map(|digest| (module.clone(), digest))
            })
            .collect();
        let declaration_pending = declarations
            .iter()
            .filter(|(module, _)| module.as_str() != DAEMON_SETTINGS_MODULE)
            .filter_map(|(module, declaration)| {
                Self::declaration_pending(state, module, declaration)
                    .map(|marker| (module.clone(), marker))
            })
            .collect();
        let fallback_applied = state
            .active_declarations
            .iter()
            .filter_map(|(module, connection)| {
                let generation = state.delivery.fallback_applied.get(connection)?;
                body.versions
                    .iter()
                    .any(|(tuple, versions)| {
                        tuple.module == *module
                            && tuple.project.is_none()
                            && versions.active == Some(*generation)
                    })
                    .then(|| module.clone())
            })
            .collect();
        Ok(SettingsSnapshot {
            declaration_pending,
            fallback_applied,
            stamped: body.stamped,
            declarations,
            pending,
            known,
        })
    }

    pub(crate) fn settings_modules(
        &self,
        known: BTreeSet<String>,
    ) -> Result<ConfigControlResponse> {
        self.observe_settings_modules(known)?
            .ok_or_else(GateError::capture_race)
    }

    fn observe_settings_modules(
        &self,
        known: BTreeSet<String>,
    ) -> Result<Option<ConfigControlResponse>> {
        Ok(self
            .observe_settings(known, false)?
            .map(|observation| observation.response))
    }

    // None means that concurrent edits prevented a consistent observation, not
    // that a settings file is invalid. Watches retain their previous rows.
    pub(crate) fn observe_settings(
        &self,
        known: BTreeSet<String>,
        watch_files: bool,
    ) -> Result<Option<SettingsObservation>> {
        self.observe_settings_rows(known, watch_files, false)
    }

    pub(crate) fn observe_settings_rows(
        &self,
        known: BTreeSet<String>,
        watch_files: bool,
        projects: bool,
    ) -> Result<Option<SettingsObservation>> {
        #[cfg(test)]
        if let Some(hook) = self.settings_projection_hook.lock().unwrap().as_mut() {
            hook()?;
        }
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        if !state
            .store
            .loaded_admission_state()
            .1
            .user_write_back
            .is_empty()
        {
            self.write_user_files(&mut state, &[]);
        }
        let (_, body) = state.store.loaded_admission_state();
        let approved = GateSnapshot::from_store(&body.approved)?;
        let snapshot = self.settings_snapshot(&state, &approved, known)?;
        let mut observation = None;
        for _ in 0..3 {
            let write_back = edits::loaded_write_back_status(&state)?;
            #[cfg(test)]
            if let Some(hook) = self.settings_status_hook.lock().unwrap().as_mut() {
                hook()?;
            }
            let mut files = SettingsFiles::default();
            let captured = if watch_files {
                self.capturer
                    .capture_settings_with(&snapshot.declarations, |path| files.capture(path))?
            } else {
                self.capturer.capture_settings(&snapshot.declarations)?
            };
            // External editors can still write while the daemon holds its lock.
            // Compare status on either side of capture using the same approval.
            if write_back == edits::loaded_write_back_status(&state)? {
                files.write_back_pending = !write_back.is_empty();
                observation = Some((write_back, captured, files));
                break;
            }
        }
        let Some((write_back, captured, files)) = observation else {
            return Ok(None);
        };
        if projects && snapshot.stamped {
            self.log_user_file_observations(&captured);
        }
        let rereview = if snapshot.stamped {
            reviewed_build::shown(
                body,
                snapshot
                    .declarations
                    .keys()
                    .filter(|module| module.as_str() != DAEMON_SETTINGS_MODULE),
            )?
        } else {
            BTreeMap::new()
        };
        let mut approvals = BTreeMap::new();
        for module in &snapshot.known {
            if module == DAEMON_SETTINGS_MODULE {
                let generation = crate::config_gate::module_base_generation(body, module);
                approvals.insert(
                    module.as_str(),
                    ModuleApproval {
                        approved: Some(generation),
                        active: Some(
                            state
                                .gate
                                .daemon_view
                                .as_ref()
                                .map_or(0, |view| view.generation),
                        ),
                        ..ModuleApproval::default()
                    },
                );
                continue;
            }
            let entry = approved_entry(body, module);
            let versions = body.versions.iter().find_map(|(tuple, versions)| {
                (tuple.module == *module && tuple.project.is_none()).then_some(versions)
            });
            approvals.insert(
                module.as_str(),
                ModuleApproval {
                    approved: entry.map(|entry| entry.generation.id),
                    active: versions.and_then(|versions| versions.active),
                    pending: versions.is_some_and(|versions| versions.pending.is_some()),
                    failed: entry
                        .filter(|entry| entry.generation.never_redeliver.contains(module))
                        .map(|entry| entry.generation.id),
                },
            );
        }
        let project_state = projects.then_some(&*state);
        let observed = snapshot
            .stamped
            .then(|| captured.proposal_snapshot(&approved));
        let mut modules = Vec::new();
        for module in &snapshot.known {
            let mut row = ConfigModule::default();
            row.module_id = module.clone();
            row.gated = snapshot.declarations.contains_key(module);
            let mut module_error = captured.module_errors.get(module).cloned();
            if module == DAEMON_SETTINGS_MODULE || module_error.is_none() {
                if let Some(declaration) = snapshot.declarations.get(module) {
                    match schema_with_digest(declaration) {
                        Ok((schema, digest)) => {
                            row.display_name = schema
                                .normalized()
                                .get("title")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            row.schema_digest = Some(digest);
                        }
                        Err(error) => module_error = Some(error),
                    }
                }
            }
            let approval = &approvals[module.as_str()];
            row.approved_generation = approval.approved;
            row.active_generation = approval.active;
            if !snapshot.stamped && row.gated && module_error.is_none() {
                row.approved_generation = Some(0);
                row.active_generation = Some(0);
            }
            row.pending_plan = snapshot.pending.get(module).cloned();
            row.declaration_pending = snapshot.declaration_pending.get(module).cloned();
            if module != DAEMON_SETTINGS_MODULE {
                if let Some(declaration) = snapshot.declarations.get(module) {
                    row.problems = if snapshot.stamped {
                        self.approved_view_problems(body, module, declaration)
                    } else {
                        self.live_settings_view_problems(&state, module, declaration, &captured)
                    };
                }
            }
            row.file_error = if module == DAEMON_SETTINGS_MODULE {
                state.daemon_file_error.clone()
            } else {
                None
            }
            .or_else(|| captured.file_errors.get(module).cloned());
            let mut proposal = false;
            let mut formatting = false;
            if let Some(observed) = observed.as_ref().filter(|_| row.file_error.is_none()) {
                for key in approved.changed_keys(observed).into_iter().filter(|key| {
                    key.module() == Some(module.as_str())
                        && !key.is_program()
                        && !key.is_project()
                        && !key.is_legacy_daemon_authority()
                }) {
                    if approved.inputs.get(key).map(|input| &input.value)
                        == observed.inputs.get(key).map(|input| &input.value)
                    {
                        formatting = true;
                    } else {
                        proposal = true;
                    }
                }
            }
            let behind = write_back.get(module).cloned();
            row.status = settings_status(
                row.gated,
                approval.failed.is_some(),
                rereview.contains_key(module),
                approval.pending,
                behind.is_some(),
                proposal,
                formatting,
            )
            .into();
            row.status_reason = match row.status.as_str() {
                "failed_delivery" => approval
                    .failed
                    .map(|generation| format!("Generation {generation} failed delivery.")),
                "needs_rereview" => {
                    Some("The admitted program awaits configuration review.".into())
                }
                "write_back_behind" => behind,
                _ => None,
            };
            if row.declaration_pending.is_some() && snapshot.fallback_applied.contains(module) {
                row.status = "active".into();
                row.status_reason =
                    Some("Running last approved settings; declaration awaits approval.".into());
            }
            if let Some(error) = module_error {
                row.status = error.code;
                row.status_reason = Some(error.detail);
            }
            modules.push(row);
        }
        if let Some(state) = project_state {
            self.append_project_settings_rows(
                state,
                &snapshot,
                &rereview,
                &write_back,
                &mut modules,
            )?;
        }
        Ok(Some(SettingsObservation {
            response: ConfigControlResponse::Modules {
                modules,
                stamped: snapshot.stamped,
            },
            files,
        }))
    }

    pub(crate) fn settings_schema(
        &self,
        known: BTreeSet<String>,
        module: String,
        present: &BTreeSet<String>,
        system: &str,
    ) -> Result<ConfigControlResponse> {
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        let (_, body) = state.store.loaded_admission_state();
        let approved = GateSnapshot::from_store(&body.approved)?;
        let snapshot = self.settings_snapshot(&state, &approved, known)?;
        drop(state);
        let declaration = snapshot.declaration(&module)?;
        value_diagnostics::check_canonical(&declaration.schema, "/schema")?;
        let (schema, schema_digest) = schema_with_digest(declaration)?;
        Ok(ConfigControlResponse::Schema {
            module_id: module,
            schema_digest,
            schema: schema.normalized().clone(),
            dependencies: setting_dependencies(&schema, present, system),
        })
    }

    pub(crate) fn settings_show(
        &self,
        known: BTreeSet<String>,
        module: String,
        through: Option<ConfigThrough>,
        present: &BTreeSet<String>,
        system: &str,
    ) -> Result<ConfigControlResponse> {
        self.user_show_view(known, &module)?
            .response(module, None, through, present, system)
    }

    pub(crate) fn settings_for_remote_update(&self) -> Option<Value> {
        let view = self
            .user_show_view(BTreeSet::new(), DAEMON_SETTINGS_MODULE)
            .ok()?;
        view.file_error.is_none().then_some(view.view.effective)
    }

    fn user_show_view(&self, known: BTreeSet<String>, module: &str) -> Result<ShowView> {
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        let (_, body) = state.store.loaded_admission_state();
        let approved = GateSnapshot::from_store(&body.approved)?;
        let snapshot = self.settings_snapshot(&state, &approved, known)?;
        let declaration = snapshot.declaration(module)?;
        let mut notes = Vec::new();
        if module == DAEMON_SETTINGS_MODULE {
            let view = state
                .gate
                .daemon_view
                .clone()
                .unwrap_or_else(daemon_settings::default_view);
            let base_generation = crate::config_gate::module_base_generation(body, module);
            let mut file_error = state.daemon_file_error.clone();
            if file_error.is_none() {
                file_error = self.capturer.settings_file_error(module, declaration)?;
            }
            return Ok(ShowView {
                declaration: declaration.clone(),
                view,
                stamped: snapshot.stamped,
                base_generation,
                file_error,
                pending_plan: snapshot.pending.get(module).cloned(),
                declaration_pending: None,
                notes,
            });
        }
        let (generation, view, approved_declaration) = if snapshot.stamped {
            let entry = approved_entry(body, module).ok_or_else(|| {
                GateError::new("config_gated", "module has no approved configuration")
            })?;
            let delivery = entry.delivery.as_ref().ok_or_else(|| {
                GateError::new("config_gated", "approved delivery is unavailable")
            })?;
            let view = delivery.modules.get(module).cloned().ok_or_else(|| {
                GateError::new("config_gated", "approved module view is unavailable")
            })?;
            let declaration =
                delivery.declarations.get(module).cloned().ok_or_else(|| {
                    GateError::new("config_gated", "approved schema is unavailable")
                })?;
            let generation = crate::config_gate::module_base_generation(body, module);
            notes = release_settings::approved_notes(body, module, &declaration, &view, None);
            let view = if let Some(schema) =
                super::runtime_fleet::view_schema(body, module, &declaration)
            {
                let schema = ProjectLayerSchema::new(schema);
                notes.extend(schema.notes(module, &view, left_out::MOST_SHOWN));
                schema.for_show(module, view)
            } else {
                view
            };
            if snapshot.declaration_pending.contains_key(module) {
                notes.push(release_settings::all_waiting());
            }
            let disk = self
                .capturer
                .module_settings_path(module, &declaration)
                .and_then(|path| crate::config_gate::capture::CapturedFile::open(&path));
            let new = release_settings::NewSettings::read(body, module, &declaration, &view);
            if let (Ok(disk), Some(new)) = (disk, new) {
                notes.extend(new.waiting(disk.bytes.as_deref()));
            }
            drop(state);
            (generation, view, declaration)
        } else {
            drop(state);
            let captured = self.capturer.capture_module_settings(
                &BTreeMap::from([(module.into(), declaration.clone())]),
                &BTreeSet::from([module.into()]),
            )?;
            let captured = captured
                .modules
                .get(module)
                .ok_or_else(|| GateError::new("config_gated", "module view is unavailable"))?;
            let schema = ProjectLayerSchema::new(captured.schema.clone());
            notes.extend(schema.notes(module, &captured.view, left_out::MOST_SHOWN));
            (
                0,
                schema.for_show(module, captured.view.clone()),
                declaration.clone(),
            )
        };
        let file_error = if snapshot.stamped {
            self.capturer.settings_file_error(module, declaration)?
        } else {
            None
        };
        Ok(ShowView {
            declaration: approved_declaration,
            view,
            stamped: snapshot.stamped,
            base_generation: generation,
            file_error,
            pending_plan: snapshot.pending.get(module).cloned(),
            declaration_pending: snapshot.declaration_pending.get(module).cloned(),
            notes,
        })
    }
}

struct ShowView {
    declaration: ConfigDeclareRequest,
    view: ConfigView,
    stamped: bool,
    base_generation: u64,
    file_error: Option<subc_control::config::ConfigFileError>,
    pending_plan: Option<Digest>,
    declaration_pending: Option<subc_protocol::config::ConfigDeclarationPending>,
    notes: Vec<subc_control::config::ConfigSettingNote>,
}

impl ShowView {
    fn response(
        self,
        module: String,
        project_id: Option<String>,
        through: Option<ConfigThrough>,
        present: &BTreeSet<String>,
        system: &str,
    ) -> Result<ConfigControlResponse> {
        let schema = schema(&self.declaration)?;
        let defaults =
            (through == Some(ConfigThrough::Default)).then(|| schema.settings_defaults());
        let mut layers = Vec::new();
        if project_id.is_none() {
            let document = defaults
                .as_ref()
                .map_or_else(|| schema.defaults(), |view| view.effective.clone());
            layers.push(ConfigSettingsLayer::new(Layer::Default, document));
        }
        for layer in &self.view.layers {
            let layer_name = match layer.layer {
                subc_protocol::config::ConfigLayer::Fleet => Layer::Fleet,
                subc_protocol::config::ConfigLayer::User => Layer::User,
                subc_protocol::config::ConfigLayer::Workspace => Layer::Workspace,
                subc_protocol::config::ConfigLayer::Project => Layer::Project,
                _ => {
                    return Err(GateError::new(
                        "config_gated",
                        "approved layer is unsupported",
                    ))
                }
            };
            if !included(layer_name, through) {
                continue;
            }
            if project_id.is_some() && layer.bytes.is_none() {
                continue;
            }
            let document = match &layer.bytes {
                Some(bytes) => subc_config::parse_layer(bytes).map_err(|error| {
                    value_diagnostics::layer_error(error, GateError::invalid, |error| error)
                })?,
                None => serde_json::json!({}),
            };
            let mut document = ConfigSettingsLayer::new(layer_name, document);
            if project_id.is_none() || layer_name == Layer::Workspace {
                document.workspace_id.clone_from(&layer.workspace_id);
            }
            if project_id.is_none() || layer_name == Layer::Project {
                document.project_id.clone_from(&layer.project_id);
            }
            layers.push(document);
        }
        layers.sort_by_key(|layer| match layer.layer {
            Layer::Default => 0,
            Layer::Fleet => 1,
            Layer::User => 2,
            Layer::Workspace => 3,
            Layer::Project => 4,
            _ => 5,
        });
        let (effective, sources) = if let Some(defaults) = defaults {
            (defaults.effective, defaults.sources)
        } else if through == Some(ConfigThrough::Fleet) {
            let fleet = layers.iter().find(|layer| layer.layer == Layer::Fleet);
            let context = ValidationContext::new(&module, project_id.clone());
            let preview = schema
                .settings_through_fleet(fleet.map(|layer| &layer.document), &context)
                .map_err(|refusal| {
                    GateError::new(
                        "config_gated",
                        format!("{module}: fleet settings no longer fit: {}", refusal.path),
                    )
                })?;
            (preview.effective, preview.sources)
        } else {
            let documents: Vec<_> = layers
                .iter()
                .map(|layer| (layer.layer, &layer.document))
                .collect();
            let sources =
                schema.settings_sources(&self.view.effective, &documents, self.view.sources);
            (self.view.effective, sources)
        };
        // The notes are about the values in force, not about a preview of the
        // layers below them.
        let notes = if through.is_none() {
            self.notes
        } else {
            Vec::new()
        };
        let show = ConfigControlResponse::Show {
            module_id: module,
            project_id,
            through,
            stamped: self.stamped,
            base_generation: self.base_generation,
            effective,
            sources,
            layers,
            file_error: self.file_error,
            pending_plan: self.pending_plan,
            declaration_pending: self.declaration_pending,
            dependencies: setting_dependencies(&schema, present, system),
        };
        Ok(if notes.is_empty() {
            show
        } else {
            ConfigControlResponse::ShowWithNotes(ConfigShowReply::new(show, notes))
        })
    }
}

fn setting_dependencies(
    schema: &Schema,
    present: &BTreeSet<String>,
    system: &str,
) -> Vec<ConfigSettingDependency> {
    fn row(
        node: &Value,
        path: &str,
        value: Option<&str>,
        present: &BTreeSet<String>,
        system: &str,
    ) -> Option<ConfigSettingDependency> {
        let unmet_requires = node["x-ck-requires"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|role| !present.contains(*role))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let wrong_system = node["x-ck-platforms"]
            .as_array()
            .is_some_and(|platforms| !platforms.iter().any(|platform| platform == system));
        if unmet_requires.is_empty() && !wrong_system {
            return None;
        }
        let mut row = ConfigSettingDependency::new(path.to_owned());
        row.value = value.map(str::to_owned);
        row.provided_by = crate::cortexkit_modules::providers_for(&unmet_requires)
            .map(|(id, name)| ConfigSettingProvider::new(id.to_owned(), name.to_owned()))
            .collect();
        row.unmet_requires = unmet_requires;
        row.not_on_this_system = wrong_system.then_some(true);
        Some(row)
    }

    fn visit(
        node: &Value,
        path: &str,
        present: &BTreeSet<String>,
        system: &str,
        rows: &mut Vec<ConfigSettingDependency>,
    ) {
        rows.extend(row(node, path, None, present, system));
        if node["x-ck-kind"] == "json" || node["x-ck-kind"] == "credential_ref" {
            return;
        }
        if let Some(branches) = node["oneOf"].as_array() {
            if node["type"] == "string" {
                for branch in branches {
                    if let Some(value) = branch["const"].as_str() {
                        rows.extend(row(branch, path, Some(value), present, system));
                    }
                }
            }
        } else if node["type"] == "object" {
            if let Some(properties) = node["properties"].as_object() {
                // Keep reply order independent of serde_json's preserve_order feature.
                for (key, child) in properties.iter().collect::<BTreeMap<_, _>>() {
                    let child_path =
                        format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                    visit(child, &child_path, present, system, rows);
                }
            }
        }
    }

    let mut rows = Vec::new();
    visit(schema.normalized(), "", present, system, &mut rows);
    rows
}

impl SettingsSnapshot {
    fn declaration(&self, module: &str) -> Result<&ConfigDeclareRequest> {
        if !self.known.contains(module) {
            return Err(GateError::new("unknown_module", "module is unknown"));
        }
        self.declarations.get(module).ok_or_else(|| {
            GateError::new("module_ungated", "module declares no configuration schema")
        })
    }
}

pub(super) fn schema(declaration: &ConfigDeclareRequest) -> Result<Schema> {
    crate::config_gate::settings_fingerprint::normalized_schema(&declaration.schema)
        .map_err(|_| GateError::new("schema_invalid", "admitted schema is invalid"))
}

fn schema_with_digest(declaration: &ConfigDeclareRequest) -> Result<(Schema, Digest)> {
    let schema = schema(declaration)?;
    let digest = schema.digest().map_err(|error| {
        value_diagnostics::canonical_error(error, schema.normalized(), "/schema")
    })?;
    Ok((schema, digest))
}

pub(super) fn approved_entry<'a>(body: &'a StoreBody, module: &str) -> Option<&'a HistoryEntry> {
    body.generations
        .values()
        .rev()
        .find(|entry| {
            !matches!(
                entry.kind,
                crate::config_store::CommitKind::Development
                    | crate::config_store::CommitKind::DeclarationApproval
            ) && entry
                .tuples
                .iter()
                .any(|tuple| tuple.module == module && tuple.project.is_none())
        })
        .map(AsRef::as_ref)
}

fn included(layer: Layer, through: Option<ConfigThrough>) -> bool {
    match through {
        Some(ConfigThrough::Default) => layer == Layer::Default,
        Some(ConfigThrough::Fleet) => matches!(layer, Layer::Default | Layer::Fleet),
        Some(ConfigThrough::User) => matches!(layer, Layer::Default | Layer::Fleet | Layer::User),
        Some(ConfigThrough::Workspace) => layer != Layer::Project,
        Some(_) => false,
        None => true,
    }
}

/// Inability to run approved settings outranks file drift; a real proposal
/// outranks a formatting-only change. Ungated modules never claim adoption.
#[allow(clippy::too_many_arguments)]
fn settings_status(
    gated: bool,
    failed: bool,
    rereview: bool,
    activation: bool,
    write_back: bool,
    proposal: bool,
    formatting: bool,
) -> &'static str {
    if !gated {
        "ungated"
    } else if failed {
        "failed_delivery"
    } else if rereview {
        "needs_rereview"
    } else if activation {
        "pending_activation"
    } else if write_back {
        "write_back_behind"
    } else if proposal {
        "pending_proposal"
    } else if formatting {
        "formatting_only"
    } else {
        "adopted"
    }
}

#[cfg(test)]
#[path = "settings_tests.rs"]
pub(crate) mod tests;
