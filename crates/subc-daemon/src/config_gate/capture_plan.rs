//! A file scan records pending changes separately from the inputs a plan can approve.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use subc_config::{Digest, InputState, Layer, Plan, RecordedValue, Schema};
use subc_control::config::{ConfigPlanRefusal, ConfigPlanView, ConfigWaitingModule};
use subc_protocol::config::{ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView};

use crate::config_store::{
    ProjectCutoffs, ProjectFileApproval, ProjectFileLayer, ProjectFileTarget, StoreBody, Tuple,
};

use super::{
    capture::{CapturedConfiguration, CapturedFile, CapturedModule},
    project_layers::ProjectLayerSchema,
    project_registry::{layer_path, RegistryProject, RegistryRevision, RegistryScope},
    targets::ProjectReview,
    CapturedInput, GateError, GateSnapshot, InputKey, Result,
};

pub(super) struct ModuleRoots {
    pub(super) settled_settings: BTreeSet<PathBuf>,
    revision: RegistryRevision,
    skipped: BTreeSet<String>,
    held: BTreeSet<PathBuf>,
    physical: BTreeMap<PathBuf, Option<Digest>>,
    settings_only: bool,
    /// Set for a plan that takes only these files. Every other one is held.
    only: Option<BTreeSet<PathBuf>>,
}

#[derive(Clone)]
pub(super) struct CaptureAuthority {
    pub scope: RegistryScope,
    saved: RegistryRevision,
    held: BTreeSet<PathBuf>,
    readers: BTreeSet<String>,
}

impl CaptureAuthority {
    pub(super) fn read_reviewed_workspace(
        &self,
        target: &ProjectFileTarget,
    ) -> Result<crate::config_store::ExpectedProjectFile> {
        self.saved.read_reviewed_workspace(target)
    }
    pub(super) fn readers_of(&self, path: &Path) -> BTreeSet<String> {
        self.saved.readers(path)
    }

    pub(super) fn restore_file(
        &self,
        target: &ProjectFileTarget,
        approved: Option<Vec<u8>>,
    ) -> Result<super::restore::ProjectRestore> {
        let reader = self.saved.write_authority(target)?;
        let (_, location) = self.saved.layer_location(reader, &target.root)?;
        Ok(super::restore::ProjectRestore {
            target: target.clone(),
            expected: location.expected_file(),
            directory_id: location.directory_id.clone(),
            permissions: location.file.as_ref().map(|file| file.permissions.clone()),
            approved,
        })
    }

    pub fn for_edit(scope: RegistryScope, saved: RegistryRevision) -> Self {
        Self {
            scope: scope.targets_only(),
            saved,
            held: BTreeSet::new(),
            readers: BTreeSet::new(),
        }
    }

    pub fn revision_digest(&self) -> Result<Digest> {
        self.saved.digest()
    }

    pub fn check_busy(&self, pool: &super::root_io::RootIoPool) -> Result<()> {
        if self
            .saved
            .projects
            .iter()
            .flat_map(RegistryProject::roots)
            .any(|root| pool.is_busy(&root.path))
        {
            return Err(GateError::from(super::root_io::RootIoError::RootBusy));
        }
        Ok(())
    }

    pub fn recheck(&self, current: &RegistryRevision) -> Result<()> {
        self.saved.recheck(current, &self.scope)?;
        for project in &current.projects {
            if !self.readers.contains(&project.project_id) {
                continue;
            }
            for root in project.roots() {
                if self.held.contains(&layer_path(&root.path, &current.module)) {
                    continue;
                }
                let (_, then) = self.saved.layer_location(&project.project_id, &root.path)?;
                let (_, now) = current
                    .layer_location(&project.project_id, &root.path)
                    .map_err(|error| {
                        if error.code.starts_with("layer_") {
                            changed()
                        } else {
                            error
                        }
                    })?;
                if !then.same_identity(now)
                    || then.file.as_ref().map(|file| &file.digest)
                        != now.file.as_ref().map(|file| &file.digest)
                {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }
}

pub(super) fn changed() -> GateError {
    GateError::new(
        "config_changed_since_review",
        "reviewed configuration changed; plan again",
    )
}

pub(super) fn registry_retry(error: GateError) -> GateError {
    if error.code == "project_registry_unavailable" {
        GateError::new(
            &error.code,
            format!(
                "the project list is unavailable, try again: {}",
                error.detail
            ),
        )
    } else {
        error
    }
}

pub(super) fn known_projects(body: &StoreBody) -> bool {
    body.registry_membership
        .as_ref()
        .is_some_and(|membership| membership.ever_had_projects || !membership.projects.is_empty())
        || body
            .versions
            .iter()
            .any(|(tuple, _)| tuple.project.is_some())
}

pub(super) fn notice(
    module: &str,
    project: Option<&RegistryProject>,
    path: String,
    error: GateError,
) -> ConfigPlanRefusal {
    ConfigPlanRefusal {
        module_id: module.into(),
        project_id: project.map(|project| project.project_id.clone()),
        workspace_id: project.and_then(|project| project.workspace_id.clone()),
        path,
        code: error.code,
        message: error.detail,
    }
}

pub(super) fn file_key(module: &str, path: &Path) -> InputKey {
    InputKey::ProjectFile {
        module: module.into(),
        path: path.to_string_lossy().into_owned(),
    }
}

pub(super) fn file_input(digest: Option<Digest>) -> CapturedInput {
    CapturedInput {
        state: digest.map_or(InputState::Absent, |digest| InputState::Present { digest }),
        value: RecordedValue::new(serde_json::Value::Null),
    }
}

impl ModuleRoots {
    pub fn new(
        revision: RegistryRevision,
        approved: &GateSnapshot,
        notices: &mut Vec<ConfigPlanRefusal>,
    ) -> Result<Self> {
        Self::holding(revision, approved, BTreeSet::new(), notices)
    }

    /// Take only the files in `only`; all others count as they were approved
    /// last. A file of `only` can still be held because a project that reads it
    /// can't be read. [`Self::takes`] says what is left.
    pub(super) fn only(
        revision: RegistryRevision,
        approved: &GateSnapshot,
        only: &BTreeSet<PathBuf>,
        notices: &mut Vec<ConfigPlanRefusal>,
    ) -> Result<Self> {
        let held = revision
            .projects
            .iter()
            .flat_map(RegistryProject::roots)
            .map(|root| layer_path(&root.path, &revision.module))
            .filter(|path| !only.contains(path))
            .collect();
        let mut roots = Self::holding(revision, approved, held, notices)?;
        roots.only = Some(only.difference(&roots.held).cloned().collect());
        Ok(roots)
    }

    pub(super) fn takes(&self) -> impl Iterator<Item = &PathBuf> {
        self.only.iter().flatten()
    }

    fn holding(
        revision: RegistryRevision,
        approved: &GateSnapshot,
        mut held: BTreeSet<PathBuf>,
        notices: &mut Vec<ConfigPlanRefusal>,
    ) -> Result<Self> {
        let mut skipped = BTreeSet::new();
        for project in &revision.projects {
            if let Err(error) = revision.project_layers(&project.project_id) {
                if error.code != "config_unavailable" && !error.code.starts_with("layer_") {
                    return Err(error);
                }
                notices.push(notice(
                    &revision.module,
                    Some(project),
                    String::new(),
                    error,
                ));
                skipped.insert(project.project_id.clone());
                held.extend(
                    project
                        .roots()
                        .map(|root| layer_path(&root.path, &revision.module)),
                );
            }
        }
        // Substituting an approved held file can restore a second project
        // layer that was absent on disk. Defer that reader and propagate its
        // hold before deriving the publishable physical-file changes.
        loop {
            let mut newly_skipped = Vec::new();
            for project in &revision.projects {
                if skipped.contains(&project.project_id) {
                    continue;
                }
                let present = project
                    .project_roots
                    .iter()
                    .filter(|root| {
                        let path = layer_path(&root.path, &revision.module);
                        if held.contains(&path) {
                            return approved
                                .inputs
                                .get(&file_key(&revision.module, &path))
                                .is_some_and(|input| {
                                    matches!(input.state, InputState::Present { .. })
                                });
                        }
                        revision
                            .layer_location(&project.project_id, &root.path)
                            .is_ok_and(|(_, location)| location.file.is_some())
                    })
                    .take(2)
                    .count();
                if present > 1 {
                    newly_skipped.push(project);
                }
            }
            if newly_skipped.is_empty() {
                break;
            }
            for project in newly_skipped {
                notices.push(notice(&revision.module, Some(project), String::new(), GateError::new(
                    "layer_root_ambiguous", "more than one project root supplies a layer when held files use approved bytes",
                )));
                skipped.insert(project.project_id.clone());
                held.extend(
                    project
                        .roots()
                        .map(|root| layer_path(&root.path, &revision.module)),
                );
            }
        }
        let physical = revision.layer_digests();
        Ok(Self {
            revision,
            skipped,
            held,
            physical,
            settings_only: false,
            only: None,
            settled_settings: BTreeSet::new(),
        })
    }

    pub(super) fn settings(
        revision: RegistryRevision,
        body: &StoreBody,
        approved: &GateSnapshot,
        captured: &CapturedModule,
        confirmed: Option<&BTreeMap<PathBuf, InputState>>,
    ) -> Self {
        let module = &revision.module;
        let approved = approved_files(body, approved, module);
        let schema = ProjectLayerSchema::new(captured.schema.clone());
        // Project-layer proposals stay visible as pending badges by design.
        let mut held: BTreeSet<_> = revision
            .projects
            .iter()
            .flat_map(|project| &project.project_roots)
            .map(|root| layer_path(&root.path, module))
            .collect();
        let mut physical = BTreeMap::new();
        let mut skipped = BTreeSet::new();
        let mut settled_settings = BTreeSet::new();
        for project in &revision.projects {
            if project.roots().any(|root| {
                revision
                    .layer_location(&project.project_id, &root.path)
                    .is_err()
            }) {
                skipped.insert(project.project_id.clone());
                continue;
            }
            let Some(root) = &project.workspace_root else {
                continue;
            };
            let path = layer_path(&root.path, module);
            if confirmed.is_some_and(|paths| !paths.contains_key(&path)) && !held.contains(&path) {
                skipped.insert(project.project_id.clone());
                held.insert(path);
                continue;
            }
            if held.contains(&path) {
                continue;
            }
            let changed = (|| {
                let (_, location) = revision.layer_location(&project.project_id, &root.path)?;
                let live = location.file.as_ref();
                if let Some(expected) = confirmed.and_then(|paths| paths.get(&path)) {
                    let observed = match live {
                        Some(file) => file.fingerprint.clone(),
                        None => InputState::Absent,
                    };
                    if *expected != observed {
                        return Err(GateError::capture_race());
                    }
                }
                let old = approved.get(&path).and_then(|layer| layer.bytes.as_deref());
                let record = |bytes: &[u8]| -> Result<_> {
                    schema.record_layer(Layer::Workspace, bytes, module)?;
                    super::capture::parse_layer(bytes)
                };
                let before = old
                    .map(record)
                    .transpose()?
                    .unwrap_or_else(|| serde_json::json!({}));
                let after = live
                    .map(|file| record(&file.bytes))
                    .transpose()?
                    .unwrap_or_else(|| serde_json::json!({}));
                Ok::<_, GateError>((before != after).then(|| live.map(|file| file.digest.clone())))
            })();
            match changed {
                Ok(Some(digest)) => {
                    physical.insert(path, digest);
                }
                Ok(None) => {
                    settled_settings.insert(path.clone());
                    held.insert(path);
                }
                Err(_) => {
                    held.insert(path);
                }
            }
        }
        physical.retain(|path, _| !held.contains(path));
        Self {
            revision,
            skipped,
            held,
            physical,
            settings_only: true,
            only: None,
            settled_settings,
        }
    }

    pub fn holds_user(&self) -> bool {
        !self.skipped.is_empty()
    }

    /// The files of projects and workspaces that aren't the approved ones.
    fn changed_files(&self, approved: &GateSnapshot) -> Vec<PathBuf> {
        self.physical
            .iter()
            .filter(|(path, digest)| {
                file_input((*digest).clone()).state
                    != approved
                        .inputs
                        .get(&file_key(&self.revision.module, path))
                        .map_or(InputState::Absent, |input| input.state.clone())
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    pub fn observe(
        &self,
        approved: &GateSnapshot,
        observed: &mut GateSnapshot,
        notices: &mut Vec<ConfigPlanRefusal>,
    ) {
        let module = &self.revision.module;
        for (path, digest) in &self.physical {
            let key = file_key(module, path);
            if digest.is_none()
                && !approved.inputs.contains_key(&key)
                && !observed.inputs.contains_key(&key)
            {
                continue;
            }
            let input = file_input(digest.clone());
            if self.held.contains(path)
                && input.state
                    != approved
                        .inputs
                        .get(&key)
                        .map_or(InputState::Absent, |input| input.state.clone())
            {
                notices.push(held_notice(module, path));
            }
            observed.inputs.insert(key, input);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn review(
        &self,
        body: &StoreBody,
        approved: &GateSnapshot,
        previous_user: Option<&ConfigView>,
        captured: &CapturedModule,
        candidate: &mut GateSnapshot,
        reviews: &mut BTreeMap<Tuple, CaptureReview>,
        files: &mut Vec<ProjectFileApproval>,
        refusals: &mut Vec<ConfigPlanRefusal>,
    ) -> Result<Option<CaptureAuthority>> {
        let module = &self.revision.module;
        let schema = ProjectLayerSchema::new(captured.schema.clone());
        let approved_files = approved_files(body, approved, module);
        let user_snapshot = crate::config_gate::fleet::layers::user_layer(&captured.view);
        let user_changed =
            previous_user.and_then(crate::config_gate::fleet::layers::user_layer) != user_snapshot;
        let build = super::reviewed_build::active(body, module)?
            .map(Digest::try_from)
            .transpose()
            .map_err(GateError::invalid)?
            .unwrap_or_else(|| super::program::approved_base(approved, module));
        let mut scope = RegistryScope::default();
        let mut readers = BTreeSet::new();
        if user_changed && (!self.holds_user() || self.settings_only) {
            if !self.settings_only || self.skipped.is_empty() {
                scope.include_all();
            }
            readers.extend(
                self.revision
                    .projects
                    .iter()
                    .map(|project| project.project_id.clone())
                    .filter(|project| !self.skipped.contains(project)),
            );
            if self.settings_only && !self.skipped.is_empty() {
                scope.projects.extend(readers.iter().cloned());
            }
        }
        for (path, digest) in &self.physical {
            let key = file_key(module, path);
            let input = file_input(digest.clone());
            if self.held.contains(path)
                || (!body.project_write_back.contains_key(path)
                    && input.state
                        == approved
                            .inputs
                            .get(&key)
                            .map_or(InputState::Absent, |input| input.state.clone()))
            {
                continue;
            }
            let Some((project, root)) = self.revision.projects.iter().find_map(|project| {
                project
                    .roots()
                    .find(|root| layer_path(&root.path, module) == *path)
                    .map(|root| (project, root))
            }) else {
                continue;
            };
            scope.paths.insert(path.clone());
            for project in &self.revision.projects {
                if project
                    .workspace_root
                    .as_ref()
                    .is_some_and(|root| layer_path(&root.path, module) == *path)
                {
                    scope.workspaces.extend(project.workspace_id.clone());
                }
            }
            let layer = if project
                .project_roots
                .iter()
                .any(|project_root| project_root.path == root.path)
            {
                ProjectFileLayer::Project {
                    project_id: project.project_id.clone(),
                }
            } else {
                ProjectFileLayer::Workspace {
                    workspace_id: project
                        .workspace_id
                        .clone()
                        .expect("workspace root has an id"),
                }
            };
            files.push(ProjectFileApproval::Adopt {
                target: ProjectFileTarget {
                    module: module.clone(),
                    layer,
                    registry_revision: self.revision.digest_for_project(&project.project_id)?,
                    root: root.path.clone(),
                    root_identity: root.file_id.clone().ok_or_else(changed)?,
                    relative_path: Path::new(".cortexkit").join(format!("{module}.jsonc")),
                },
                observed_digest: digest.clone(),
            });
            candidate.inputs.insert(key, input);
        }
        for project in &self.revision.projects {
            let id = &project.project_id;
            let reads = |only: &BTreeSet<PathBuf>| {
                project
                    .roots()
                    .any(|root| only.contains(&layer_path(&root.path, module)))
            };
            if self.skipped.contains(id)
                || self.only.as_ref().is_some_and(|only| !reads(only))
                || (self.settings_only
                    && !user_changed
                    && !project.workspace_root.as_ref().is_some_and(|root| {
                        self.physical.contains_key(&layer_path(&root.path, module))
                    }))
            {
                continue;
            }
            let tuple = Tuple {
                module: module.clone(),
                project: Some(id.clone()),
            };
            let previous = body
                .generations
                .values()
                .rev()
                .find(|entry| entry.tuples.contains(&tuple));
            let base_delivery = previous.and_then(|entry| entry.delivery.as_ref());
            let mut base = base_delivery
                .and_then(|d| d.project_views.get(module)?.get(id))
                .cloned();
            if let (Some(base), Some(previous)) = (&mut base, previous) {
                base.generation = previous.generation.id;
                base.status = if body
                    .versions
                    .iter()
                    .any(|(key, v)| *key == tuple && v.active == Some(base.generation))
                {
                    ConfigStatus::Active
                } else {
                    ConfigStatus::Pending
                };
            }
            let base_declaration = base_delivery.and_then(|d| d.declarations.get(module));
            let layers = self.layers(project, &approved_files)?;
            if base.is_none() && layers.is_empty() {
                continue;
            }
            let mut snapshots = vec![user_snapshot
                .cloned()
                .ok_or_else(|| GateError::new("config_unavailable", "user layer is missing"))?];
            snapshots[0].project_id = Some(id.clone());
            snapshots.extend(layers);
            let candidate_review = build_review(
                module,
                id,
                captured,
                &schema,
                build.clone(),
                base,
                base_declaration,
                snapshots,
            );
            match candidate_review {
                Ok(mut review) => {
                    review.counts_now = counts_without_own(body, module, id)?;
                    review.approval.registry_identity = Some(self.revision.digest_for_project(id)?);
                    let digest = review.approval.approval_digest()?;
                    let prior =
                        base_delivery.and_then(|d| d.project_approval_digests.get(module)?.get(id));
                    if prior == Some(&digest) {
                        continue;
                    }
                    let key = InputKey::ProjectTuple {
                        module: module.clone(),
                        project: id.clone(),
                    };
                    candidate.inputs.insert(key, file_input(Some(digest)));
                    scope.projects.insert(id.clone());
                    readers.insert(id.clone());
                    reviews.insert(tuple, review);
                }
                Err(error) => refusals.push(notice(module, Some(project), String::new(), error)),
            }
        }
        readers.extend(
            scope
                .paths
                .iter()
                .flat_map(|path| self.revision.readers(path)),
        );
        if scope.paths.is_empty() && scope.projects.is_empty() && !user_changed {
            return Ok(None);
        }
        Ok(Some(CaptureAuthority {
            scope,
            saved: self.revision.clone(),
            held: self.held.clone(),
            readers,
        }))
    }

    fn layers(
        &self,
        project: &RegistryProject,
        approved: &BTreeMap<PathBuf, &ConfigLayerSnapshot>,
    ) -> Result<Vec<ConfigLayerSnapshot>> {
        let mut layers = tuple_layers(&self.revision.module, project, |root, path, _layer| {
            if self.held.contains(path) {
                Ok(approved.get(path).and_then(|layer| layer.bytes.clone()))
            } else {
                let (_, location) = self.revision.layer_location(&project.project_id, root)?;
                Ok(location.file.as_ref().map(|file| file.bytes.clone()))
            }
        })?;
        if self.settings_only {
            if let Some(root) = &project.workspace_root {
                let path = layer_path(&root.path, &self.revision.module);
                if self.physical.get(&path) == Some(&None) && !self.held.contains(&path) {
                    let mut absent = ConfigLayerSnapshot::file(
                        &self.revision.module,
                        ConfigLayer::Workspace,
                        path.to_string_lossy(),
                        None,
                    );
                    absent.project_id = Some(project.project_id.clone());
                    absent.workspace_id.clone_from(&project.workspace_id);
                    layers.insert(0, absent);
                }
            }
        }
        Ok(layers)
    }
}

pub(super) fn tuple_layers(
    module: &str,
    project: &RegistryProject,
    mut bytes: impl FnMut(&Path, &Path, &ConfigLayer) -> Result<Option<Vec<u8>>>,
) -> Result<Vec<ConfigLayerSnapshot>> {
    let mut input = |root: &Path, layer| -> Result<Option<ConfigLayerSnapshot>> {
        let path = layer_path(root, module);
        let bytes = bytes(root, &path, &layer)?;
        Ok(bytes.map(|bytes| {
            let mut snapshot =
                ConfigLayerSnapshot::file(module, layer, path.to_string_lossy(), Some(bytes));
            snapshot.project_id = Some(project.project_id.clone());
            if snapshot.layer == ConfigLayer::Workspace {
                snapshot.workspace_id.clone_from(&project.workspace_id);
            }
            snapshot
        }))
    };
    let mut higher = None;
    for root in &project.project_roots {
        if let Some(layer) = input(&root.path, ConfigLayer::Project)? {
            if higher.is_some() {
                return Err(GateError::new(
                    "layer_root_ambiguous",
                    "more than one approved project root supplies a layer",
                ));
            }
            higher = Some(layer);
        }
    }
    let lower = project
        .workspace_root
        .as_ref()
        .map(|root| input(&root.path, ConfigLayer::Workspace))
        .transpose()?
        .flatten();
    Ok(lower
        .filter(|lower| {
            higher
                .as_ref()
                .is_none_or(|higher| higher.path != lower.path)
        })
        .into_iter()
        .chain(higher)
        .collect())
}

pub(super) fn approved_files<'a>(
    body: &'a StoreBody,
    approved: &GateSnapshot,
    module: &str,
) -> BTreeMap<PathBuf, &'a ConfigLayerSnapshot> {
    body.generations.values().filter_map(|entry| {
        entry.delivery.as_ref()?.project_views.get(module)
    }).flat_map(|projects| projects.values()).flat_map(|view| &view.layers)
        .filter(|layer| layer.layer != ConfigLayer::User)
        .filter_map(|layer| {
            let path = PathBuf::from(layer.path.as_ref()?);
            let input = approved.inputs.get(&file_key(module, &path))?;
            matches!(&input.state, InputState::Present { digest } if Some(digest) == layer.digest.as_ref())
                .then_some((path, layer))
        }).collect()
}

fn held_notice(module: &str, path: &Path) -> ConfigPlanRefusal {
    notice(
        module,
        None,
        path.to_string_lossy().into_owned(),
        GateError::new(
            "config_unavailable",
            "file change held because a project that reads it was skipped",
        ),
    )
}

pub(crate) struct CaptureReview {
    pub approval: ProjectReview,
    pub schema: Schema,
    pub base: Option<ConfigView>,
    pub base_schema: Option<Schema>,
    /// What the module uses in this project while no settings were approved for
    /// the project itself: the approved settings of the whole computer.
    pub counts_now: Option<(ConfigView, Schema)>,
    /// What of the project's file can be used.
    pub fit: Option<subc_config::ProjectFit>,
}

impl CaptureReview {
    /// What the plan's rows compare the new view with. A project's first plan
    /// has no base. Compared with nothing it would name every setting of the
    /// module, although a yes changes only a few.
    pub(super) fn compared_with(&self) -> (Option<&ConfigView>, Option<&Schema>) {
        match (&self.base, &self.counts_now) {
            (None, Some((view, schema))) => (Some(view), Some(schema)),
            _ => (self.base.as_ref(), self.base_schema.as_ref()),
        }
    }

    /// The approved view and the new one as the module gets them.
    pub(crate) fn for_module(&self, module: &str) -> (Option<ConfigView>, ConfigView) {
        let view = |schema: &Schema, view: &ConfigView| {
            ProjectLayerSchema::new(schema.clone()).for_module(module, view.clone())
        };
        (
            self.base
                .as_ref()
                .map(|base| view(self.base_schema.as_ref().unwrap_or(&self.schema), base)),
            view(&self.schema, &self.approval.view),
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_review(
    module: &str,
    project: &str,
    captured: &CapturedModule,
    schema: &ProjectLayerSchema,
    reviewed_build: Digest,
    base: Option<ConfigView>,
    base_declaration: Option<&subc_protocol::config::ConfigDeclareRequest>,
    layers: Vec<ConfigLayerSnapshot>,
) -> Result<CaptureReview> {
    let base_schema = base_declaration
        .map(|declaration| {
            Schema::new(declaration.schema.clone()).map_err(|_| {
                GateError::new(
                    "approved_schema_unavailable",
                    "approved project schema is damaged",
                )
            })
        })
        .transpose()?;
    let user = captured
        .file
        .bytes
        .as_deref()
        .map(super::capture::parse_layer)
        .transpose()?;
    let recorded = layers[1..]
        .iter()
        .filter_map(|layer| Some((layer, layer.bytes.as_deref()?)))
        .map(|(layer, bytes)| {
            let kind = if layer.layer == ConfigLayer::Workspace {
                Layer::Workspace
            } else {
                Layer::Project
            };
            schema.record_layer(kind, bytes, module)
        })
        .collect::<Result<Vec<_>>>()?;
    let fleet = super::fleet::layers::view_document(&captured.view);
    let reviewed = schema.review_tuple(
        module,
        project,
        fleet.clone(),
        user.clone(),
        &recorded,
        base_schema.as_ref().zip(base.as_ref()),
    )?;
    let workspace_end = if layers
        .get(1)
        .is_some_and(|layer| layer.layer == ConfigLayer::Workspace)
    {
        2
    } else {
        1
    };
    let present_workspace = usize::from(workspace_end == 2 && layers[1].bytes.is_some());
    let prefix = schema
        .review_tuple(
            module,
            project,
            fleet.clone(),
            user,
            &recorded[..present_workspace],
            None,
        )?
        .tuple;
    let view = |reviewed: subc_config::ReviewedTuple, layers: Vec<ConfigLayerSnapshot>| {
        let mut view = ConfigView::new(
            0,
            reviewed.effective,
            reviewed.sources,
            super::fleet::layers::with_fleet(module, &layers, fleet.as_ref(), Some(project))?,
            ConfigStatus::Pending,
        );
        view.project_id = Some(project.into());
        Ok::<_, GateError>(view)
    };
    let mut user = captured.view.clone();
    user.project_id = Some(project.into());
    // The user cutoff keeps the user view's own layers: the fleet layer, when
    // there is one, and the user file.
    user.layers
        .retain(|layer| matches!(layer.layer, ConfigLayer::Fleet | ConfigLayer::User));
    for layer in &mut user.layers {
        layer.project_id = Some(project.into());
    }
    let workspace = view(prefix, layers[..workspace_end].to_vec())?;
    Ok(CaptureReview {
        approval: ProjectReview {
            view: view(reviewed.tuple, layers)?,
            cutoffs: ProjectCutoffs { user, workspace },
            declaration: captured.declaration.clone(),
            reviewed_build,
            registry_identity: None,
        },
        schema: captured.schema.clone(),
        base,
        base_schema,
        counts_now: None,
        fit: reviewed.fit,
    })
}

#[derive(Clone, Default)]
pub(super) struct ProjectCapture {
    pub authority: BTreeMap<String, CaptureAuthority>,
    pub held_user: BTreeSet<String>,
    /// Modules that nobody could ask when the plan was made. Their files count
    /// as the approved ones, also if a module starts before the plan is applied.
    pub not_running: BTreeSet<String>,
    pub witnesses: GateSnapshot,
    pub edit_observations: GateSnapshot,
}

#[derive(Default)]
pub(super) struct CapturePlan {
    pub witnesses: GateSnapshot,
    pub context: ProjectCapture,
    pub reviews: BTreeMap<Tuple, CaptureReview>,
    pub files: Vec<ProjectFileApproval>,
    pub skipped: Vec<ConfigPlanRefusal>,
    pub refusals: Vec<ConfigPlanRefusal>,
    /// Modules that can't check their changed files because they don't run.
    pub waiting: Vec<ConfigWaitingModule>,
    /// Changed fields of project tuples an unstamped plan writes without asking
    /// the module to review them; the daemon computes them from the before
    /// and after views so the person still sees what changes.
    pub unreviewed_fields: Vec<subc_config::FieldChange>,
}

impl CapturePlan {
    /// Name `files` as left out. Whoever knows the modules adds the words.
    fn leave_out(&mut self, module: &str, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        match self.waiting.iter_mut().find(|row| row.module_id == module) {
            Some(row) => row.files.extend(files),
            None => self
                .waiting
                .push(ConfigWaitingModule::new(module, "", "", files, "")),
        }
    }

    /// `captured` holds the approved user files of the modules that don't run.
    /// Record what is on disk instead, so that the change stays a pending one,
    /// and name the files that differ. A file that can't be used is left out,
    /// too: nobody has to repair it before the others can be approved.
    pub(super) fn leave_out_user_files(
        &mut self,
        capturer: &super::capture::ConfigCapturer,
        previous: &GateSnapshot,
        captured: &CapturedConfiguration,
        observed: &mut GateSnapshot,
    ) {
        for module in self.context.not_running.clone() {
            let Some(approved) = captured.modules.get(&module) else {
                continue;
            };
            let path = &approved.file.path;
            if CapturedFile::open(path).is_ok_and(|live| live.bytes == approved.file.bytes) {
                continue;
            }
            let key = InputKey::Layer {
                module: module.clone(),
                path: path.to_string_lossy().into_owned(),
            };
            let live = capturer
                .capture_module(&module, &approved.declaration, CapturedFile::open)
                .ok()
                .map(|(_, input)| input)
                .or_else(|| previous.inputs.get(&key).cloned());
            if let Some(input) = live {
                observed.inputs.insert(key, input);
            }
            self.leave_out(&module, vec![path.clone()]);
        }
    }

    pub fn refused_view(
        &self,
        incarnation: &str,
        revision: u64,
        generation: u64,
        read_set: subc_config::InputVector,
    ) -> Result<ConfigPlanView> {
        let mut changeset = subc_config::Changeset::new();
        changeset.apply_plan = serde_json::json!({"project_refusals": self.refusals});
        super::debug_assert_classified_apply_plan(&changeset.apply_plan);
        let mut view = ConfigPlanView::new(Plan::new(
            revision,
            generation,
            incarnation,
            read_set,
            changeset,
        ))
        .map_err(GateError::invalid)?;
        view.refusals.clone_from(&self.refusals);
        view.skipped.clone_from(&self.skipped);
        view.waiting_modules.clone_from(&self.waiting);
        Ok(view)
    }
}

pub(super) fn retained_user_files<'a>(
    body: &StoreBody,
    approved: &GateSnapshot,
    declarations: &BTreeMap<String, subc_protocol::config::ConfigDeclareRequest>,
    held_user: impl IntoIterator<Item = &'a String>,
) -> BTreeMap<PathBuf, CapturedFile> {
    let mut files = BTreeMap::new();
    for module in held_user {
        let Some(declaration) = declarations.get(module) else {
            continue;
        };
        let path = &declaration.user_file;
        let key = InputKey::Layer {
            module: module.clone(),
            path: path.clone(),
        };
        let state = approved
            .inputs
            .get(&key)
            .map_or(InputState::Absent, |input| input.state.clone());
        let bytes = approved_user(body, module).and_then(|view| {
            crate::config_gate::fleet::layers::user_layer(view)?
                .bytes
                .clone()
        });
        files.insert(
            path.into(),
            CapturedFile::retained(path.into(), bytes, state),
        );
    }
    files
}

/// The approved settings of the whole computer as `project` gets them while it
/// has none of its own.
pub(super) fn counts_without_own(
    body: &StoreBody,
    module: &str,
    project: &str,
) -> Result<Option<(ConfigView, Schema)>> {
    let Some((view, declaration)) = body.generations.values().rev().find_map(|entry| {
        let delivery = entry.delivery.as_ref()?;
        Some((
            delivery.modules.get(module)?,
            delivery.declarations.get(module)?,
        ))
    }) else {
        return Ok(None);
    };
    let schema = Schema::new(declaration.schema.clone()).map_err(|_| {
        GateError::new(
            "approved_schema_unavailable",
            "the approved settings schema is damaged",
        )
    })?;
    let mut view = view.clone();
    view.project_id = Some(project.into());
    Ok(Some((view, schema)))
}

pub(super) fn approved_user<'a>(body: &'a StoreBody, module: &str) -> Option<&'a ConfigView> {
    body.generations
        .values()
        .rev()
        .find_map(|entry| entry.delivery.as_ref()?.modules.get(module))
}

pub(super) fn capture_projects(
    capturer: &super::capture::ConfigCapturer,
    body: &StoreBody,
    approved: &GateSnapshot,
    captured: &CapturedConfiguration,
    roots: &BTreeMap<String, ModuleRoots>,
    mut plan: CapturePlan,
) -> Result<(CapturePlan, GateSnapshot)> {
    let mut observed = captured.proposal_snapshot(approved);
    let previous = body
        .observed
        .as_ref()
        .map(|observed| GateSnapshot::from_store(observed))
        .transpose()?
        .unwrap_or_else(|| approved.clone());
    observed.carry_project_inputs(&previous);
    plan.leave_out_user_files(capturer, &previous, captured, &mut observed);
    for (module, roots) in roots {
        let Some(module_capture) = captured.modules.get(module) else {
            continue;
        };
        let runs = !plan.context.not_running.contains(module);
        if roots.holds_user() && runs {
            let path = &module_capture.file.path;
            let key = InputKey::Layer {
                module: module.clone(),
                path: path.to_string_lossy().into_owned(),
            };
            if let Ok((live, input)) =
                capturer.capture_module(module, &module_capture.declaration, CapturedFile::open)
            {
                if live.file.bytes != module_capture.file.bytes {
                    plan.skipped.push(held_notice(module, path));
                    observed.inputs.insert(key, input);
                } else if let Some(input) = approved.inputs.get(&key) {
                    observed.inputs.insert(key, input.clone());
                } else {
                    observed.inputs.remove(&key);
                }
            } else if let Some(input) = previous.inputs.get(&key) {
                observed.inputs.insert(key, input.clone());
                plan.skipped.push(held_notice(module, path));
            }
        }
        roots.observe(approved, &mut observed, &mut plan.skipped);
        if !runs {
            plan.leave_out(module, roots.changed_files(approved));
            continue;
        }
        if let Some(authority) = roots.review(
            body,
            approved,
            approved_user(body, module),
            module_capture,
            &mut plan.witnesses,
            &mut plan.reviews,
            &mut plan.files,
            &mut plan.refusals,
        )? {
            plan.context.authority.insert(module.clone(), authority);
        }
    }
    Ok((plan, observed))
}
