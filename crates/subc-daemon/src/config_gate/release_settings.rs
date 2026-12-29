//! What a genuine release changes in a module's settings while settings
//! approval is on. The release may bring values for settings that didn't exist
//! before. It may not change or widen anything that was in force: a changed
//! built-in value is a suggestion, and lines of a settings file that only the
//! new version understands wait for an approval.
//!
//! The rule runs when the new version has declared its settings, before it
//! gets the first values, so it starts with one complete set of them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use subc_config::{
    setting_path, ApplyKind, CarriedSettings, Digest, FieldChange, IgnoredSetting, InputState,
    Layer, MisfitKind, Schema,
};
use subc_control::config::{
    setting_note_codes as codes, ConfigEdit, ConfigEditAction, ConfigSettingNote,
};
use subc_protocol::config::{ConfigDeclareRequest, ConfigLayer, ConfigView};

use super::runtime_fleet::{approved_schema, rebuild_tuple_view};
use super::*;
use crate::config_gate::{
    apply::Transition,
    capture::{self, CapturedFile},
    fleet::layers,
    project_layers::ProjectLayerSchema,
    review, reviewed_build, tightening, CapturedInput, GateSnapshot, InputKey,
};
use crate::config_store::{
    local_file_id, CommitKind, DeliverySnapshot, DueSettings, HistoryEntry, ReleaseRecords,
    ReleaseSettings, ReplacedSetting, Snapshot, StoreBody, SuspendedLocal, Tuple,
};

/// Leaving out a line can make another one invalid, so the check runs again
/// after each. With more invalid lines than this the check stops, and the new
/// settings wait for an approval.
const MOST_IGNORED: usize = 256;

/// By module: what its approved settings keep from before a release.
pub(crate) fn carried_settings(
    store: &ConfigStore,
) -> BTreeMap<String, (ConfigDeclareRequest, CarriedSettings)> {
    let (state, body) = store.loaded_admission_state();
    if state != StoreState::Stamped || body.releases.modules.is_empty() {
        return BTreeMap::new();
    }
    let Some(delivery) = approved_delivery(body) else {
        return BTreeMap::new();
    };
    body.releases
        .modules
        .keys()
        .filter_map(|module| {
            let carried = &body.release_settings(module)?.carried;
            let declaration = delivery.declarations.get(module)?;
            (*carried != CarriedSettings::default())
                .then(|| (module.clone(), (declaration.clone(), carried.clone())))
        })
        .collect()
}

/// The generation that adopts a new version's settings.
struct Adoption {
    entry: HistoryEntry,
    approved: Snapshot,
    observed: Snapshot,
    records: ReleaseRecords,
}

impl RuntimeOwner {
    /// Let a release that just declared its settings start with them. When
    /// they can't be adopted, the module runs with the settings approved last
    /// and the new ones wait for an approval.
    pub(super) fn adopt_release_settings(
        &self,
        state: &mut OwnerState,
        connection: ConnectionId,
        module: &str,
    ) {
        if let Err(error) = self.try_adopt_release_settings(state, connection, module) {
            tracing::warn!(module_id = module, code = %error.code, detail = %error.detail, "the settings of a new version wait for an approval");
        }
    }

    fn try_adopt_release_settings(
        &self,
        state: &mut OwnerState,
        connection: ConnectionId,
        module: &str,
    ) -> Result<()> {
        let (store, body) = state.store.loaded_admission_state();
        if store != StoreState::Stamped {
            return Ok(());
        }
        let due = body
            .releases
            .modules
            .get(module)
            .and_then(|releases| releases.settings_due.clone());
        let first = first_settings_due(state, connection, module);
        let is_first = first.is_some();
        let Some(due) = first.or(due) else {
            return Ok(());
        };
        let Some((_, declaration)) = state
            .declarations
            .get(&connection)
            .filter(|(id, _)| id == module)
            .cloned()
        else {
            return Ok(());
        };
        // A process of the version before can declare its settings again, for
        // example after the service was updated in place.
        let admitted = admission::AdmissionCache::from_state(state).admitted_program(module);
        if admitted.is_none() || state.delivery.program_of(connection) != admitted.as_ref() {
            return Ok(());
        }
        state.store.delivery_ready()?;
        let body = state.store.body()?;
        let known = body
            .generations
            .get(&placement::last_approved_generation(body))
            .and_then(|entry| entry.delivery.as_ref())
            .and_then(|delivery| delivery.declarations.get(module))
            == Some(&*declaration);
        if known {
            let mut records = body.releases.clone();
            if let Some(releases) = records.modules.get_mut(module) {
                releases.settings_due = None;
            }
            return Ok(state.store.record_releases(records)?);
        }
        let adoption = Update::new(self, body, module, &declaration, &due, is_first)?.adopt()?;
        let source = adoption.entry.approval_id.clone();
        let committed = state.store.commit_admitted_programs(
            adoption.entry,
            adoption.approved,
            adoption.observed,
            module,
            adoption.records,
        );
        self.capturer.fleet.refresh(&state.store);
        let generation = committed?;
        tracing::info!(module_id = module, %source, generation, "a new version starts with its new settings");
        Ok(())
    }
}

/// Whether [`RuntimeOwner::adopt_release_settings`] has anything to look at.
pub(super) fn adoption_due(state: &OwnerState, connection: ConnectionId, module: &str) -> bool {
    let (store, body) = state.store.loaded_admission_state();
    store == StoreState::Stamped
        && (body
            .releases
            .modules
            .get(module)
            .is_some_and(|releases| releases.settings_due.is_some())
            || first_settings_due(state, connection, module).is_some())
}

/// A module that was just added says which settings it has when it runs for the
/// first time, and that is after its entry was approved. If a release of ours
/// says it, that needs no question: the module starts with its built-in values.
/// Once a declaration is approved, another one waits like any change.
fn first_settings_due(
    state: &OwnerState,
    connection: ConnectionId,
    module: &str,
) -> Option<DueSettings> {
    let (_, body) = state.store.loaded_admission_state();
    let has_declaration = approved_delivery(body)?.declarations.contains_key(module)
        || body
            .approved
            .parsed()
            .ok()?
            .whole
            .inputs
            .contains_key(&InputKey::Declaration(module.into()));
    (!has_declaration && state.delivery.is_release(connection)).then(|| DueSettings {
        source: format!(
            "CortexKit release: {}",
            crate::config_gate::standard::plain_name(module)
        ),
        version: None,
        restored: false,
    })
}

/// What counts of a settings file that lay here before its module was added,
/// for example from an earlier installation: only what Setup writes itself. The
/// other lines are a change of the file that waits for an approval.
fn standard_lines(file: CapturedFile, module: &str) -> Result<CapturedFile> {
    let written = crate::config_gate::standard::settings_file(module)
        .map(|text| document(Some(text.as_bytes())))
        .transpose()?;
    let found = document(file.bytes.as_deref()).ok();
    if file.bytes.is_none() || found.is_some() && found == written {
        return Ok(file);
    }
    let mut kept = json!({});
    if let Some((written, found)) = written.zip(found) {
        keep_common(&mut kept, &written, &found);
    }
    let bytes = (kept != json!({})).then(|| kept.to_string().into_bytes());
    let state = bytes
        .as_deref()
        .map_or(InputState::Absent, |bytes| InputState::Present {
            digest: subc_config::raw_digest(bytes),
        });
    Ok(CapturedFile::retained(file.path.clone(), bytes, state))
}

/// Copy into `kept` what two documents have in common.
fn keep_common(kept: &mut Value, written: &Value, found: &Value) {
    for (key, value) in written.as_object().into_iter().flatten() {
        let other = &found[key];
        if value == other {
            kept[key] = value.clone();
        } else if value.is_object() && other.is_object() {
            let mut inside = json!({});
            keep_common(&mut inside, value, other);
            if inside != json!({}) {
                kept[key] = inside;
            }
        }
    }
}

/// The approved settings before the release.
struct Before {
    schema: Schema,
    view: ConfigView,
}

/// All views of a module under one schema.
struct Views {
    schema: Schema,
    user: ConfigView,
    input: CapturedInput,
    projects: BTreeMap<String, ConfigView>,
    cutoffs: BTreeMap<String, crate::config_store::ProjectCutoffs>,
}

/// Settings files whose merge failed, lowest layer first.
type Documents = Vec<(Layer, Value)>;

/// Why the views can't be built as they are.
enum Unfit {
    /// Files that don't fit together.
    Files(GateError, Documents),
    /// Lines of projects' files that were in force and that the new version
    /// doesn't accept.
    Lines(Vec<IgnoredSetting>),
}

struct Update<'a> {
    owner: &'a RuntimeOwner,
    body: &'a StoreBody,
    module: &'a str,
    declaration: &'a ConfigDeclareRequest,
    due: &'a DueSettings,
    base: &'a HistoryEntry,
    delivery: &'a DeliverySnapshot,
    approved: GateSnapshot,
    declaration_input: CapturedInput,
    declared: Schema,
    layer: InputKey,
    file: CapturedFile,
    before: Option<Before>,
    record: ReleaseSettings,
    /// The version the last update replaced came back, with what it kept then.
    restored: bool,
    /// These are the first settings of a module that was just added.
    first: bool,
    /// Places whose built-in value from before the new version doesn't accept.
    dropped: BTreeSet<String>,
    /// By project: pieces of its file that the version before didn't use.
    never_used: BTreeMap<String, Vec<String>>,
    resumed_local: Vec<SuspendedLocal>,
}

fn waits(detail: impl ToString) -> GateError {
    GateError::new("settings_not_approved", detail)
}

fn document(bytes: Option<&[u8]>) -> Result<Value> {
    bytes.map_or_else(|| Ok(json!({})), capture::parse_layer)
}

fn wire_layer(layer: &ConfigLayer) -> Option<Layer> {
    match layer {
        ConfigLayer::User => Some(Layer::User),
        ConfigLayer::Workspace => Some(Layer::Workspace),
        ConfigLayer::Project => Some(Layer::Project),
        _ => None,
    }
}

impl<'a> Update<'a> {
    fn new(
        owner: &'a RuntimeOwner,
        body: &'a StoreBody,
        module: &'a str,
        declaration: &'a ConfigDeclareRequest,
        due: &'a DueSettings,
        first: bool,
    ) -> Result<Self> {
        let base = body
            .generations
            .get(&placement::last_approved_generation(body))
            .ok_or_else(|| waits("no approved generation"))?;
        let delivery = base
            .delivery
            .as_ref()
            .ok_or_else(|| waits("approved settings are unavailable"))?;
        let approved = GateSnapshot::from_store(&body.approved)?;
        let declared = capture::declared_schema(module, declaration)?;
        let declaration_input = capture::declaration_input(module, declaration)?;
        let InputState::Present { digest } = &declaration_input.state else {
            return Err(waits("the declaration has no digest"));
        };
        let path = owner.capturer.module_settings_path(module, declaration)?;
        let layer = InputKey::Layer {
            module: module.into(),
            path: path.to_string_lossy().into_owned(),
        };
        let (before, file) = match delivery.declarations.get(module) {
            Some(old) => {
                let view = delivery
                    .modules
                    .get(module)
                    .ok_or_else(|| waits("the approved view is unavailable"))?;
                let state = approved
                    .inputs
                    .get(&layer)
                    .ok_or_else(|| waits("the settings file moved"))?
                    .state
                    .clone();
                let bytes = layers::user_layer(view).and_then(|layer| layer.bytes.clone());
                let before = Before {
                    schema: approved_schema(body, module, old)?,
                    view: view.clone(),
                };
                (Some(before), CapturedFile::retained(path, bytes, state))
            }
            None => {
                // The module had no approved settings. A file that is already
                // there could hold values that some version used, and nobody
                // approved them.
                let file = CapturedFile::open(&path)?;
                if first {
                    (None, standard_lines(file, module)?)
                } else if file.bytes.is_some() {
                    return Err(waits(
                        "the module's first approved settings have a settings file",
                    ));
                } else {
                    (None, CapturedFile::retained(path, None, InputState::Absent))
                }
            }
        };
        let earlier = body
            .releases
            .modules
            .get(module)
            .and_then(|releases| releases.settings_before.as_ref())
            .filter(|earlier| due.restored && earlier.declaration == *digest);
        let restored = earlier.is_some();
        let mut record = earlier
            .cloned()
            .unwrap_or_else(|| ReleaseSettings::new(digest.clone()));
        if !restored {
            record.version.clone_from(&due.version);
        }
        Ok(Self {
            owner,
            body,
            module,
            declaration,
            due,
            base,
            delivery,
            approved,
            declaration_input,
            declared,
            layer,
            file,
            before,
            record,
            restored,
            first,
            dropped: BTreeSet::new(),
            never_used: BTreeMap::new(),
            resumed_local: Vec::new(),
        })
    }

    fn adopt(mut self) -> Result<Adoption> {
        if !self.restored {
            self.compare()?;
        }
        self.keep_left_out()?;
        self.keep_local_lines();
        let mut views = self.settle()?;
        if !self.restored && self.start_unused_lines(&views)? {
            views = self.settle()?;
        }
        let mut fields = self.rows(None, &views)?;
        for project in views.projects.keys() {
            fields.extend(self.rows(Some(project), &views)?);
        }
        if !self.restored {
            self.check(&fields, &views)?;
        }
        // The release may leave a formerly known value out. Its note names
        // the setting, but the history need not reveal the unused value.
        fields.retain(|row| {
            let (old, new) = match &row.project_id {
                Some(project) => (
                    self.project_views().get(project).copied(),
                    &views.projects[project],
                ),
                None => (self.before.as_ref().map(|before| &before.view), &views.user),
            };
            !old.is_some_and(|old| {
                self.without_local_lines(old, &self.record.suspended_local, &row.path)
                    != old.effective.pointer(&row.path).cloned()
                    && self.without_local_lines(old, &self.record.suspended_local, &row.path)
                        == self.without_local_lines(new, &self.resumed_local, &row.path)
            })
        });
        if self.first {
            // Every setting is new. Saying so of each would tell nothing.
            self.record.added.clear();
        }
        self.commit(fields, views)
    }

    /// Keep every built-in value from before that the new version changes.
    fn compare(&mut self) -> Result<()> {
        let nothing = Schema::new(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object", "unevaluatedProperties": false, "properties": {},
        }))
        .map_err(|_| waits("an empty schema is invalid"))?;
        let before = self
            .before
            .as_ref()
            .map_or(&nothing, |before| &before.schema);
        let changes = self.declared.changes_since(before);
        self.record.added = changes.added;
        for change in changes.built_in {
            if self.set_by_person(&change.place) {
                continue;
            }
            // Without a value, a setting stays unset only when the new version
            // can do without one.
            if change.before.is_none()
                && self
                    .declared
                    .normalized()
                    .pointer(&change.place)
                    .is_none_or(|node| node["x-ck-required"] != json!(false))
            {
                self.dropped.insert(change.place);
                continue;
            }
            self.record
                .carried
                .built_in
                .insert(change.place, change.before);
        }
        self.carry_unused_lines()
    }

    /// The person's own value hides the built-in one, so the new one can wait
    /// behind it.
    fn set_by_person(&self, place: &str) -> bool {
        let (Some(before), Some(path)) = (&self.before, setting_path(place)) else {
            return false;
        };
        before.view.sources.get(&path) == Some(&Layer::User)
            && before
                .view
                .effective
                .pointer(&path)
                .is_some_and(|value| !value.is_object())
    }

    /// A line that an earlier update left unused must not start to work
    /// because the setting exists again.
    fn carry_unused_lines(&mut self) -> Result<()> {
        let Some(earlier) = self.body.release_settings(self.module) else {
            return Ok(());
        };
        let documents = self.all_documents()?;
        for line in &earlier.carried.ignored {
            if line.file.is_some() {
                if !self.record.carried.ignored.contains(line) {
                    self.record.carried.ignored.push(line.clone());
                }
                continue;
            }
            for (layer, document) in &documents {
                let Some(value) = line.applies_to(*layer, document) else {
                    continue;
                };
                let known = self
                    .declared
                    .setting_places(document)
                    .contains_key(&line.path);
                let line = if known {
                    IgnoredSetting::exact(*layer, &line.path, value)
                        .ok_or_else(|| waits("an unused line has no digest"))?
                } else {
                    line.clone()
                };
                if !self.record.carried.ignored.contains(&line) {
                    self.record.carried.ignored.push(line);
                }
            }
        }
        Ok(())
    }

    /// An approved file can contain both settings the person saw and unknown
    /// settings they did not see. A release must never treat the latter as
    /// approved values, even if an older service rewrote the release record.
    fn keep_local_lines(&mut self) {
        let Some(before) = &self.before else {
            return;
        };
        let old_schema = ProjectLayerSchema::new(before.schema.clone());
        let schema = self
            .declared
            .carrying(&self.record.carried)
            .unwrap_or_else(|_| self.declared.clone());
        let new_schema = ProjectLayerSchema::new(schema);
        let earlier = self.body.release_settings(self.module);
        let mut files = BTreeSet::new();
        let mut suspended = Vec::new();
        let mut resumed = Vec::new();
        let mut waiting = Vec::new();
        for old in std::iter::once(&before.view).chain(self.project_views().into_values()) {
            let old_fits: BTreeMap<_, _> =
                old_schema.fits_of(self.module, old).into_iter().collect();
            for (layer, new_fit) in new_schema.fits_of(self.module, old) {
                let Some(file) = old
                    .layers
                    .iter()
                    .find(|file| file.layer.known_layer() == Some(layer))
                else {
                    continue;
                };
                let (Some(id), Some(digest), Some(file_path)) = (
                    local_file_id(self.module, file),
                    file.digest.as_ref(),
                    file.path.as_ref(),
                ) else {
                    continue;
                };
                if !files.insert((layer, id.to_owned())) {
                    continue;
                }
                let Some(old_fit) = old_fits.get(&layer) else {
                    continue;
                };
                let prior = earlier
                    .into_iter()
                    .flat_map(|settings| &settings.suspended_local)
                    .filter(|marker| {
                        marker.line.layer == layer
                            && marker.line.file.as_deref() == Some(id)
                            && &marker.file_digest == digest
                            && &marker.file_path == file_path
                    });
                for marker in prior.clone() {
                    if new_fit.document.pointer(&marker.line.path).is_none() {
                        suspended.push(marker.clone());
                    }
                }
                omitted_members(
                    &old_fit.document,
                    &new_fit.document,
                    "",
                    &mut |path, value| {
                        if self.record.carried.ignored.iter().any(|line| {
                            line.layer == layer
                                && within(&line.path, &path)
                                && line.file.as_deref().is_none_or(|file| file == id)
                        }) {
                            return;
                        }
                        if let Some(line) =
                            SuspendedLocal::tag(IgnoredSetting::removed(layer, path), value)
                        {
                            let marker = SuspendedLocal {
                                file_path: file_path.clone(),
                                file_digest: digest.clone(),
                                line: line.in_file(id),
                            };
                            if !suspended.contains(&marker) {
                                suspended.push(marker);
                            }
                        }
                    },
                );
                omitted_members(
                    &new_fit.document,
                    &old_fit.document,
                    "",
                    &mut |path, value| {
                        let Some(line) =
                            IgnoredSetting::exact(layer, path, value).map(|line| line.in_file(id))
                        else {
                            return;
                        };
                        // Legacy ignored user values have their own update rules.
                        // Only a scoped line or a formerly undeclared member is
                        // subject to the local-file approval rule.
                        if earlier.is_some_and(|settings| {
                            settings.carried.ignored.iter().any(|old| {
                                old.file.is_none() && old.layer == layer && old.path == line.path
                            })
                        }) {
                            return;
                        }
                        let tagged = SuspendedLocal::tag(line.clone(), value);
                        if let Some(marker) = prior
                            .clone()
                            .find(|marker| Some(&marker.line) == tagged.as_ref())
                        {
                            resumed.push(marker.clone());
                        } else if !self.record.carried.ignored.contains(&line) {
                            waiting.push(line);
                        }
                    },
                );
            }
        }
        self.record.suspended_local = suspended;
        self.resumed_local = resumed;
        self.record.carried.ignored.extend(waiting);
    }

    /// A project's file was approved with lines that the version before didn't
    /// use, for example because it didn't know the setting. Nobody saw them in
    /// a change, so they must not start to work with the new version.
    fn keep_left_out(&mut self) -> Result<()> {
        let Some(before) = &self.before else {
            return Ok(());
        };
        let schema = ProjectLayerSchema::new(before.schema.clone());
        // An undo must bring back lines that only the update stopped using.
        let by_update: BTreeSet<&str> = self
            .body
            .release_settings(self.module)
            .into_iter()
            .flat_map(|settings| &settings.carried.ignored)
            .filter(|line| line.layer == Layer::Project)
            .map(|line| line.path.as_str())
            .collect();
        for (project, view) in self.project_views() {
            let Some(fit) = schema.fit_of(self.module, view) else {
                continue;
            };
            if fit.unnamed != 0 {
                return Err(waits("too many lines of a project's file aren't used"));
            }
            if fit.left_out.is_empty() {
                continue;
            }
            for (_, document) in self
                .documents(view)?
                .iter()
                .filter(|(layer, _)| *layer == Layer::Project)
            {
                let places = self.declared.setting_places(document);
                for part in &fit.left_out {
                    if by_update.contains(part.path.as_str()) || !places.contains_key(&part.path) {
                        continue;
                    }
                    let line = document
                        .pointer(&part.path)
                        .and_then(|value| IgnoredSetting::exact(Layer::Project, &part.path, value))
                        .ok_or_else(|| waits("an unused line has no digest"))?;
                    if !self.record.carried.ignored.contains(&line) {
                        if self.record.carried.ignored.len() >= MOST_IGNORED {
                            return Err(waits("too many lines of a project's file aren't used"));
                        }
                        self.record.carried.ignored.push(line);
                    }
                }
            }
            self.never_used.insert(
                project.clone(),
                fit.left_out.into_iter().map(|part| part.path).collect(),
            );
        }
        Ok(())
    }

    /// Lines of `project`'s file in `view` that the new version leaves out
    /// although they were in force.
    fn newly_left_out(
        &self,
        schema: &ProjectLayerSchema,
        project: &str,
        view: &ConfigView,
    ) -> Result<Vec<IgnoredSetting>> {
        let Some(fit) = schema.fit_of(self.module, view) else {
            return Ok(Vec::new());
        };
        if fit.unnamed != 0 {
            return Err(waits("too many lines of a project's file aren't used"));
        }
        let never_used = self.never_used.get(project);
        let documents = self.documents(view)?;
        let document = documents
            .iter()
            .find(|(layer, _)| *layer == Layer::Project)
            .map(|(_, document)| document);
        Ok(fit
            .left_out
            .iter()
            .filter(|part| {
                !never_used.is_some_and(|paths| paths.iter().any(|path| within(path, &part.path)))
            })
            .filter_map(|part| {
                if part.kind == MisfitKind::Unknown && part.refusal.path == part.path {
                    Some(IgnoredSetting::removed(Layer::Project, &part.path))
                } else {
                    IgnoredSetting::exact(
                        Layer::Project,
                        &part.path,
                        document?.pointer(&part.path)?,
                    )
                }
            })
            .filter(|line| !self.record.carried.ignored.contains(line))
            .collect())
    }

    /// The approved settings files of the module, each once per reader.
    fn all_documents(&self) -> Result<Documents> {
        let mut documents = vec![(Layer::User, document(self.file.bytes.as_deref())?)];
        for view in self.project_views().into_values() {
            documents.extend(
                self.documents(view)?
                    .into_iter()
                    .filter(|(layer, _)| *layer != Layer::User),
            );
        }
        Ok(documents)
    }

    fn project_views(&self) -> BTreeMap<&'a String, &'a ConfigView> {
        self.delivery
            .project_views
            .get(self.module)
            .into_iter()
            .flatten()
            .collect()
    }

    fn documents(&self, view: &ConfigView) -> Result<Documents> {
        view.layers
            .iter()
            .filter_map(|layer| Some((wire_layer(&layer.layer)?, layer)))
            .map(|(layer, file)| {
                let bytes = if layer == Layer::User {
                    self.file.bytes.as_deref()
                } else {
                    file.bytes.as_deref()
                };
                Ok((layer, document(bytes)?))
            })
            .collect()
    }

    /// Build all views, leaving out what the new version doesn't accept.
    fn settle(&mut self) -> Result<Views> {
        loop {
            let schema = match self.declared.carrying(&self.record.carried) {
                Ok(schema) => schema,
                Err(refusal) => {
                    if self.record.carried.built_in.remove(&refusal.path).is_none() {
                        return Err(waits(format!("{} isn't valid", refusal.path)));
                    }
                    self.dropped.insert(refusal.path);
                    continue;
                }
            };
            match self.views(schema)? {
                Ok(views) => return Ok(views),
                Err(Unfit::Files(error, documents)) => {
                    if !self.leave_out(&error, &documents) {
                        return Err(error);
                    }
                }
                Err(Unfit::Lines(lines)) => {
                    let ignored = &mut self.record.carried.ignored;
                    if ignored.len() + lines.len() > MOST_IGNORED {
                        return Err(waits("too many lines of a project's file aren't used"));
                    }
                    ignored.extend(lines);
                }
            }
        }
    }

    /// The module's views, or the files that don't fit together.
    fn views(&self, schema: Schema) -> Result<std::result::Result<Views, Unfit>> {
        let captured = self.owner.capturer.capture_module_with(
            self.module,
            self.declaration,
            schema.clone(),
            |path| {
                Ok(CapturedFile::retained(
                    path.into(),
                    self.file.bytes.clone(),
                    self.file.state.clone(),
                ))
            },
        );
        let (captured, input) = match captured {
            Ok(captured) => captured,
            Err(error) => {
                let user = (Layer::User, document(self.file.bytes.as_deref())?);
                return Ok(Err(Unfit::Files(error, vec![user])));
            }
        };
        let fleet = layers::view_document(&captured.view);
        let user_layer = layers::user_layer(&captured.view);
        let project_schema = ProjectLayerSchema::new(schema.clone());
        let rebuild = |project: &str, view: &ConfigView| {
            let mut view = view.clone();
            if let Some(user) = user_layer {
                for layer in &mut view.layers {
                    if layer.layer == ConfigLayer::User {
                        *layer = user.clone();
                        layer.project_id = Some(project.into());
                    }
                }
            }
            rebuild_tuple_view(&project_schema, self.module, project, &view, fleet.as_ref())
        };
        let mut projects = BTreeMap::new();
        for (project, view) in self.project_views() {
            match rebuild(project, view) {
                Ok(view) => {
                    let lines = self.newly_left_out(&project_schema, project, &view)?;
                    if !lines.is_empty() {
                        return Ok(Err(Unfit::Lines(lines)));
                    }
                    projects.insert(project.clone(), view);
                }
                Err(error) => return Ok(Err(Unfit::Files(error, self.documents(view)?))),
            }
        }
        let mut cutoffs = self
            .delivery
            .project_cutoffs
            .get(self.module)
            .cloned()
            .unwrap_or_default();
        for (project, cutoff) in &mut cutoffs {
            for view in [&mut cutoff.user, &mut cutoff.workspace] {
                match rebuild(project, view) {
                    Ok(rebuilt) => *view = rebuilt,
                    Err(error) => return Ok(Err(Unfit::Files(error, self.documents(view)?))),
                }
            }
        }
        Ok(Ok(Views {
            schema,
            user: captured.view,
            input,
            projects,
            cutoffs,
        }))
    }

    /// Leave out what `error` is about. Returns false when nothing in the
    /// files is the reason, such as a required setting without a value.
    fn leave_out(&mut self, error: &GateError, documents: &Documents) -> bool {
        let ignored = &mut self.record.carried.ignored;
        if ignored.len() >= MOST_IGNORED {
            return false;
        }
        let mut pointer = error.settings_pointer().unwrap_or_default();
        let rule = error.settings_field.as_ref().and_then(|field| field.rule);
        if rule == Some("required") {
            let place = self
                .record
                .carried
                .built_in
                .iter()
                .find(|(place, value)| {
                    value.is_none() && setting_path(place).as_deref() == Some(pointer)
                })
                .map(|(place, _)| place.clone());
            if let Some(place) = place {
                self.record.carried.built_in.remove(&place);
                self.dropped.insert(place);
                return true;
            }
            // The feature that needs the missing value stays off.
            pointer = pointer.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        if pointer.is_empty() && error.code != "layer_forbidden" {
            return false;
        }
        let layer = error.settings_file.as_ref().map(|file| file.layer);
        for (layer, document) in documents
            .iter()
            .rev()
            .filter(|(candidate, _)| layer.is_none_or(|layer| layer == *candidate))
        {
            let Some(path) = line_at(document, pointer) else {
                continue;
            };
            let line = if rule == Some("undeclared") && path == pointer {
                Some(IgnoredSetting::removed(*layer, path))
            } else {
                document
                    .pointer(path)
                    .and_then(|value| IgnoredSetting::exact(*layer, path, value))
            };
            if let Some(line) = line.filter(|line| !ignored.contains(line)) {
                ignored.push(line);
                return true;
            }
        }
        false
    }

    /// Take lines out of the approved copy of the user's file that the new
    /// version would accept again. The file on disk still has them, so they
    /// are a change that waits for an approval. Returns whether there were any.
    fn start_unused_lines(&mut self, views: &Views) -> Result<bool> {
        let Some(bytes) = self.file.bytes.clone() else {
            return Ok(false);
        };
        let user = document(Some(&bytes))?;
        let places = views.schema.setting_places(&user);
        let earlier = self
            .body
            .release_settings(self.module)
            .map(|earlier| earlier.carried.ignored.clone())
            .unwrap_or_default();
        let mut removed = Vec::new();
        for line in self.record.carried.ignored.clone() {
            if line.layer != Layer::User
                || line.file.is_some()
                || !places.contains_key(&line.path)
                || !earlier
                    .iter()
                    .any(|earlier| earlier.layer == line.layer && earlier.path == line.path)
            {
                continue;
            }
            let mut without = self.record.carried.clone();
            without.ignored.retain(|other| *other != line);
            let accepted = self
                .declared
                .carrying(&without)
                .ok()
                .map(|schema| self.views(schema))
                .transpose()?
                .is_some_and(|views| views.is_ok());
            if accepted {
                self.record.carried = without;
                removed.push(ConfigEdit {
                    module_id: self.module.into(),
                    layer: "user".into(),
                    workspace_id: None,
                    project_id: None,
                    path: line.path,
                    action: ConfigEditAction::Remove { remove: true },
                });
            }
        }
        if removed.is_empty() {
            return Ok(false);
        }
        let bytes = edits::edit_text(Some(&bytes), &removed)?;
        let state = InputState::Present {
            digest: subc_config::raw_digest(&bytes),
        };
        self.file = CapturedFile::retained(self.file.path.clone(), Some(bytes), state);
        Ok(true)
    }

    fn rows(&self, project: Option<&String>, views: &Views) -> Result<Vec<FieldChange>> {
        let (old, new) = match project {
            Some(project) => (
                self.project_views().get(project).copied(),
                &views.projects[project],
            ),
            None => (self.before.as_ref().map(|before| &before.view), &views.user),
        };
        let mut rows: Vec<_> = review::expected_fields(
            self.module,
            &views.schema,
            old,
            self.before.as_ref().map(|before| &before.schema),
            new,
        )?
        .into_values()
        .collect();
        for row in &mut rows {
            // The module starts with these values, so no running process has
            // to take them over.
            row.apply = ApplyKind::Live;
        }
        Ok(rows)
    }

    /// Only new settings may have new values, and only settings whose value
    /// the new version refuses may have another one. Whatever would widen what
    /// the module may do waits for a person.
    fn check(&mut self, rows: &[FieldChange], views: &Views) -> Result<()> {
        let mut replaced = Vec::new();
        for row in rows {
            let (old_view, new_view) = match &row.project_id {
                Some(project) => (
                    self.project_views().get(project).copied(),
                    &views.projects[project],
                ),
                None => (self.before.as_ref().map(|before| &before.view), &views.user),
            };
            let path = row.path.as_str();
            let old = old_view.and_then(|view| view.effective.pointer(path));
            let new = new_view.effective.pointer(path);
            // Rows of the settings inside say what changed in a group.
            if old == new || (old.is_none_or(Value::is_object) && new.is_none_or(Value::is_object))
            {
                continue;
            }
            // A saved value needn't be approved again just because it spent
            // some time outside the schema. Compare the rest of the setting
            // too: a list may contain changes other than the restored member.
            if old_view.is_some_and(|old_view| {
                self.without_local_lines(old_view, &self.record.suspended_local, path)
                    == self.without_local_lines(new_view, &self.resumed_local, path)
            }) {
                continue;
            }
            let places = views.schema.setting_places(&new_view.effective);
            let place = places.get(path);
            let is_new =
                place.is_some_and(|place| self.record.added.iter().any(|new| within(new, place)));
            let is_refused = place
                .is_some_and(|place| self.dropped.iter().any(|dropped| within(dropped, place)))
                || self.record.carried.ignored.iter().any(|line| {
                    line.value.is_some() && (within(&line.path, path) || within(path, &line.path))
                });
            let refuse = |why: &str| Err(waits(format!("{path} {why}")));
            match (old, new) {
                (None, Some(value)) if is_new => {
                    // The first values of a module widen nothing: before it was
                    // added, it did nothing at all.
                    if stricter(self.module)
                        && !self.first
                        && !place
                            .and_then(|place| views.schema.normalized().pointer(place))
                            .is_some_and(|node| tightest(node, value))
                    {
                        return refuse("is new, and its built-in value could allow more");
                    }
                }
                (Some(old), new) if is_refused => {
                    let bounded = |schema: &Schema, value: &Value| {
                        review::has_directional_bound(schema, value, path)
                    };
                    let widens = match new {
                        Some(new) => {
                            (stricter(self.module) || bounded(&views.schema, &new_view.effective))
                                && tightening::value_direction(
                                    &views.schema,
                                    &new_view.effective,
                                    path,
                                    old,
                                    new,
                                ) != Some(subc_control::config::FieldDirection::Tightens)
                        }
                        None => {
                            stricter(self.module)
                                || self.before.as_ref().zip(old_view).is_some_and(
                                    |(before, view)| bounded(&before.schema, &view.effective),
                                )
                        }
                    };
                    if widens {
                        return refuse("isn't valid any more, and the new value could allow more");
                    }
                    let known = replaced.iter().any(|known: &ReplacedSetting| {
                        known.path == path
                            && known.project_id.is_none()
                            && known.previous == row.old
                    });
                    if !known {
                        replaced.push(ReplacedSetting {
                            path: path.into(),
                            project_id: row.project_id.clone(),
                            previous: row.old.clone(),
                        });
                    }
                }
                // The setting is gone.
                (Some(_), None) if place.is_none() => {}
                // It had no value, and the new version can't do without one.
                (None, Some(_)) if is_refused && !stricter(self.module) => {
                    replaced.push(ReplacedSetting {
                        path: path.into(),
                        project_id: row.project_id.clone(),
                        previous: row.old.clone(),
                    });
                }
                _ => return refuse("would change although it isn't new"),
            }
        }
        self.record.replaced = replaced;
        Ok(())
    }

    fn without_local_lines(
        &self,
        view: &ConfigView,
        lines: &[SuspendedLocal],
        path: &str,
    ) -> Option<Value> {
        let mut value = view.effective.pointer(path)?.clone();
        for marker in lines {
            let line = &marker.line;
            let (relative, source_path) = if within(&line.path, path) {
                ("", path)
            } else if within(path, &line.path) {
                (&line.path[path.len()..], line.path.as_str())
            } else {
                continue;
            };
            if review::source(&view.sources, source_path) != Some(line.layer)
                || !view.layers.iter().any(|file| {
                    file.digest.as_ref() == Some(&marker.file_digest)
                        && file.path.as_deref() == Some(&marker.file_path)
                        && local_file_id(self.module, file) == line.file.as_deref()
                })
            {
                continue;
            }
            if let Some((parent, key)) = relative.rsplit_once('/') {
                if let Some(object) = value.pointer_mut(parent).and_then(Value::as_object_mut) {
                    object.remove(&key.replace("~1", "/").replace("~0", "~"));
                }
            } else {
                return None;
            }
        }
        Some(value)
    }

    fn commit(self, fields: Vec<FieldChange>, views: Views) -> Result<Adoption> {
        let module = self.module.to_owned();
        let declaration_key = InputKey::Declaration(module.clone());
        let mut next = self.approved.clone();
        next.inputs
            .insert(declaration_key.clone(), self.declaration_input.clone());
        next.inputs.insert(self.layer.clone(), views.input.clone());

        let mut observed =
            GateSnapshot::from_store(self.body.observed.as_ref().unwrap_or(&self.body.approved))?;
        observed
            .inputs
            .insert(declaration_key, self.declaration_input.clone());
        let was = self.approved.inputs.get(&self.layer);
        match observed.inputs.get_mut(&self.layer) {
            // The approved copy of the file changed, but not the file itself.
            Some(input) if was.is_some_and(|was| was.state == input.state) => {
                input.value.clone_from(&views.input.value);
            }
            Some(_) => {}
            None => {
                observed
                    .inputs
                    .insert(self.layer.clone(), views.input.clone());
            }
        }

        let notes = setting_notes(
            &self.record,
            &self.declared,
            &views.schema,
            &views.user,
            None,
        );
        let mut changeset = daemon_review(&self.approved, &next)?;
        changeset.fields = fields;
        changeset.apply_plan = json!({
            "module_transitions": {
                &module: {"transition": Transition::Live, "deferred_live_fields": []},
            },
            "setting_notes": notes,
        });
        if let Some(reviewed) = self
            .base
            .generation
            .changeset
            .apply_plan
            .get(reviewed_build::REVIEWED_PROGRAMS)
        {
            changeset.apply_plan[reviewed_build::REVIEWED_PROGRAMS] = reviewed.clone();
        }
        crate::config_gate::apply::bind_plan(&mut changeset)?;
        crate::config_gate::debug_assert_classified_apply_plan(&changeset.apply_plan);

        let digest: Digest =
            subc_config::raw_digest(&serde_json::to_vec(&changeset).map_err(GateError::invalid)?);
        let mut generation = subc_config::Generation::new(
            0,
            subc_config::ApprovalChannel::Release,
            digest,
            next.read_set(&BTreeSet::from([module.clone()]))?,
            changeset,
        );
        generation
            .module_states
            .insert(module.clone(), subc_config::GenerationState::Pending);
        generation
            .declaration_digests
            .insert(module.clone(), self.record.declaration.clone());

        let mut delivery = self.delivery.clone();
        delivery.modules.insert(module.clone(), views.user);
        delivery
            .declarations
            .insert(module.clone(), self.declaration.clone());
        let mut tuples = BTreeSet::from([Tuple {
            module: module.clone(),
            project: None,
        }]);
        tuples.extend(views.projects.keys().map(|project| Tuple {
            module: module.clone(),
            project: Some(project.clone()),
        }));
        if !views.projects.is_empty() {
            delivery
                .project_views
                .insert(module.clone(), views.projects);
        }
        if !views.cutoffs.is_empty() {
            delivery
                .project_cutoffs
                .insert(module.clone(), views.cutoffs);
        }

        let mut records = self.body.releases.clone();
        let releases = records.modules.entry(module.clone()).or_default();
        releases.settings_before = match self.body.release_settings(&module) {
            Some(earlier) => Some(earlier.clone()),
            None => match self
                .approved
                .inputs
                .get(&InputKey::Declaration(module.clone()))
                .map(|input| &input.state)
            {
                Some(InputState::Present { digest }) => Some(ReleaseSettings::new(digest.clone())),
                _ => None,
            },
        };
        releases.settings = Some(self.record);
        releases.settings_due = None;

        let configuration = next.to_store()?;
        Ok(Adoption {
            entry: HistoryEntry {
                generation,
                kind: CommitKind::Approved,
                approval_id: self.due.source.clone(),
                outcome: "approved".into(),
                tuples,
                project_outcomes: BTreeMap::new(),
                configuration: configuration.clone().into(),
                delivery: Some(delivery),
            },
            approved: configuration,
            observed: observed.to_store()?,
            records,
        })
    }
}

/// The settings of Connected Devices (`callosum`) decide which phones and
/// computers may control this one. So the person approves a change of them only
/// in Alfonso, our desktop app, on this computer, and an update may not widen them.
pub(super) fn stricter(module: &str) -> bool {
    module == "callosum"
}

/// The line of `document` that `pointer` lies in: the setting itself, or the
/// whole list when it is inside one.
fn line_at<'a>(document: &Value, pointer: &'a str) -> Option<&'a str> {
    let mut end = 0;
    let mut current = document;
    while end < pointer.len() {
        if current.is_array() {
            break;
        }
        let rest = &pointer[end + 1..];
        let length = rest.find('/').unwrap_or(rest.len());
        current = current.pointer(&pointer[end..end + 1 + length])?;
        end += 1 + length;
    }
    Some(&pointer[..end])
}

/// Whether `value` is the one that allows least of all.
pub(super) fn tightest(node: &Value, value: &Value) -> bool {
    let highest = match node["x-ck-bound"].as_str() {
        Some("raise_only") => true,
        Some("lower_only") => false,
        Some("subset_only") => return value.as_array().is_some_and(Vec::is_empty),
        _ => return false,
    };
    let end = match node["x-ck-ordering"].as_array() {
        Some(order) if highest => order.last(),
        Some(order) => order.first(),
        None => node.get(if highest { "maximum" } else { "minimum" }),
    };
    end.is_some_and(|end| {
        end == value
            || end
                .as_f64()
                .zip(value.as_f64())
                .is_some_and(|(end, value)| end == value)
    })
}

/// The notes of `config.show` for an approved view.
pub(super) fn approved_notes(
    body: &StoreBody,
    module: &str,
    declaration: &ConfigDeclareRequest,
    view: &ConfigView,
    project: Option<&str>,
) -> Vec<ConfigSettingNote> {
    let Some((settings, declared, schema)) = approved_release(body, module, declaration) else {
        return Vec::new();
    };
    setting_notes(settings, &declared, &schema, view, project)
}

fn approved_release<'a>(
    body: &'a StoreBody,
    module: &str,
    declaration: &ConfigDeclareRequest,
) -> Option<(&'a ReleaseSettings, Schema, Schema)> {
    let settings = body.release_settings(module)?;
    let declared = capture::declared_schema(module, declaration).ok()?;
    let schema = declared.carrying(&settings.carried).ok()?;
    Some((settings, declared, schema))
}

/// The new settings of a module, to compare with the user's file on disk.
pub(super) struct NewSettings {
    settings: ReleaseSettings,
    schema: Schema,
    approved: Value,
}

impl NewSettings {
    /// `None` when the module's last update brought no new setting.
    pub(super) fn read(
        body: &StoreBody,
        module: &str,
        declaration: &ConfigDeclareRequest,
        view: &ConfigView,
    ) -> Option<Self> {
        let (settings, _, schema) = approved_release(body, module, declaration)
            .filter(|(settings, ..)| !settings.added.is_empty())?;
        let approved = layers::user_layer(view).and_then(|layer| layer.bytes.as_deref());
        Some(Self {
            settings: settings.clone(),
            schema,
            approved: document(approved).ok()?,
        })
    }

    pub(super) fn of_all_modules(body: &StoreBody) -> BTreeMap<String, Self> {
        let delivery = approved_delivery(body);
        body.releases
            .modules
            .keys()
            .filter_map(|module| {
                let delivery = delivery?;
                let new = Self::read(
                    body,
                    module,
                    delivery.declarations.get(module)?,
                    delivery.modules.get(module)?,
                )?;
                Some((module.clone(), new))
            })
            .collect()
    }

    /// Lines of `disk`, the user's file, that already set one of them.
    pub(super) fn waiting(&self, disk: Option<&[u8]>) -> Vec<ConfigSettingNote> {
        document(disk).map_or_else(
            |_| Vec::new(),
            |disk| waiting_notes(&self.settings, &self.schema, &self.approved, &disk),
        )
    }
}

/// Name the lines of settings files that wait because the setting is new.
pub(super) fn add_waiting(
    new: &BTreeMap<String, NewSettings>,
    captured: &capture::SettingsCapture,
    status: &mut subc_control::config::ConfigStatus,
) {
    for (module, new) in new {
        let Some(user) = captured.configuration.modules.get(module) else {
            continue;
        };
        let notes = new.waiting(user.file.bytes.as_deref());
        if !notes.is_empty() {
            status
                .setting_notes
                .entry(module.clone())
                .or_default()
                .extend(notes);
        }
    }
}

fn approved_delivery(body: &StoreBody) -> Option<&DeliverySnapshot> {
    body.generations
        .get(&placement::last_approved_generation(body))?
        .delivery
        .as_ref()
        .filter(|_| body.stamped)
}

/// What `config.status` says about settings a person may want to look at. New
/// settings aren't among them.
pub(super) fn status_notes(body: &StoreBody) -> BTreeMap<String, Vec<ConfigSettingNote>> {
    let Some(delivery) = approved_delivery(body) else {
        return BTreeMap::new();
    };
    delivery
        .modules
        .iter()
        .filter(|(module, _)| {
            module.as_str() != crate::config_gate::daemon_settings::DAEMON_SETTINGS_MODULE
        })
        .filter_map(|module| {
            let (module, view) = module;
            let declaration = delivery.declarations.get(module)?;
            let projects = delivery
                .project_views
                .get(module)
                .into_iter()
                .flat_map(|views| views.values());
            if !body.releases.modules.contains_key(module)
                && !crate::config_gate::left_out::may_omit_user(view)
                && !projects.clone().any(|view| {
                    view.layers.iter().any(|file| {
                        file.layer == subc_protocol::config::ConfigLayer::Workspace
                            && file.bytes.is_some()
                    })
                })
            {
                return None;
            }
            let mut notes = approved_notes(body, module, declaration, view, None);
            notes.retain(|note| [codes::KEPT, codes::REPLACED].contains(&note.code.as_str()));
            if let Some(schema) = super::runtime_fleet::view_schema(body, module, declaration) {
                let schema = ProjectLayerSchema::new(schema);
                notes.extend(schema.notes(
                    module,
                    view,
                    crate::config_gate::left_out::MOST_IN_STATUS,
                ));
                let projects = delivery
                    .project_views
                    .get(module)
                    .into_iter()
                    .flat_map(|views| views.values());
                for view in projects {
                    for note in
                        schema.notes(module, view, crate::config_gate::left_out::MOST_IN_STATUS)
                    {
                        if note.layer == Some(Layer::Workspace) && !notes.contains(&note) {
                            notes.push(note);
                        }
                    }
                }
            }
            (!notes.is_empty()).then(|| (module.clone(), notes))
        })
        .collect()
}

#[path = "setting_notes.rs"]
mod setting_notes;
pub(super) use setting_notes::all_waiting;
use setting_notes::{setting_notes, waiting_notes, within};

/// A fit keeps list indices stable. Find omitted object members even when
/// there are too many to name in one reply.
fn omitted_members(
    full: &Value,
    fitted: &Value,
    path: &str,
    omitted: &mut impl FnMut(String, &Value),
) {
    match (full, fitted) {
        (Value::Object(full), Value::Object(fitted)) => {
            for (key, value) in full {
                let path = format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"));
                match fitted.get(key) {
                    Some(fitted) => omitted_members(value, fitted, &path, omitted),
                    None => omitted(path, value),
                }
            }
        }
        (Value::Array(full), Value::Array(fitted)) => {
            for (index, (value, fitted)) in full.iter().zip(fitted).enumerate() {
                omitted_members(value, fitted, &format!("{path}/{index}"), omitted);
            }
        }
        _ => {}
    }
}
