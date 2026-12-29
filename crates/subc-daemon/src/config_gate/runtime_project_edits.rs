//! Plan repository edits by physical file, then review every module and project that reads each file.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use subc_config::{raw_digest, Digest, Layer, LayerValue, ValidationContext};
use subc_control::config::{ConfigEdit, ConfigEditAction, ConfigPlanRefusal};
use subc_protocol::config::{ConfigLayer, ConfigStatus};

use crate::config_store::{
    ExpectedProjectFile, ProjectFileApproval, ProjectFileLayer, ProjectFileTarget, StoreBody, Tuple,
};

use super::{edits, PreparedPlan, RuntimeOwner};
use crate::config_gate::{
    approved_edits,
    capture::{parse_layer, CONFIG_FILE_LIMIT},
    capture_plan::{self, CaptureAuthority, CapturePlan},
    fleet::layers as fleet_layers,
    program,
    project_layers::ProjectLayerSchema,
    project_registry::{
        layer_path, FileWritten, RegistryProject, RegistryRevision, RegistryRoot, RegistryScope,
    },
    reviewed_build, GateError, GateSnapshot, InputKey, Result,
};

#[derive(Clone, PartialEq, Eq)]
struct Selection {
    layer: ProjectFileLayer,
    reader: String,
    root: RegistryRoot,
}

fn within(outer: &str, inner: &str) -> bool {
    inner
        .strip_prefix(outer)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The edits of `project`'s file whose value would be left out.
fn unused_edits(
    schema: &ProjectLayerSchema,
    module: &str,
    project: &RegistryProject,
    review: &capture_plan::CaptureReview,
    edits: &[&ConfigEdit],
) -> Vec<ConfigPlanRefusal> {
    let Some(fit) = review.fit.as_ref().filter(|fit| !fit.is_complete()) else {
        return Vec::new();
    };
    edits
        .iter()
        .filter(|edit| edit.project_id.as_deref() == Some(project.project_id.as_str()))
        .filter_map(|edit| {
            let part = fit
                .left_out
                .iter()
                .find(|part| within(&part.path, &edit.path) || within(&edit.path, &part.path));
            let error = match part {
                Some(part) => schema.refused_part(module, &fit.document, part),
                None if fit.document.pointer(&edit.path).is_some() => return None,
                None => GateError::new(
                    "value_invalid",
                    format!("{} is not valid here (value_invalid)", edit.path),
                ),
            };
            Some(capture_plan::notice(
                module,
                Some(project),
                String::new(),
                error,
            ))
        })
        .collect()
}

fn refused(edit: &ConfigEdit, code: &str, detail: &str) -> ConfigPlanRefusal {
    let mut refusal = edits::refused(edit, code, detail);
    refusal.project_id.clone_from(&edit.project_id);
    refusal.workspace_id.clone_from(&edit.workspace_id);
    refusal
}

fn unknown_workspace() -> GateError {
    GateError::new(
        "unknown_workspace",
        "a registered workspace with a root and members is required",
    )
}

fn select(edit: &ConfigEdit, revision: &RegistryRevision) -> Result<Selection> {
    let project = edit
        .project_id
        .as_deref()
        .map(|id| revision.project(id))
        .transpose()?;
    let mismatch = || {
        GateError::new(
            "workspace_mismatch",
            "the project does not belong to the selected workspace",
        )
    };
    if edit.layer == "workspace" {
        let from_project = project
            .map(|p| p.workspace_id.as_ref().ok_or_else(unknown_workspace))
            .transpose()?;
        if let (Some(expected), Some(actual)) = (&edit.workspace_id, from_project) {
            if expected != actual {
                return Err(mismatch());
            }
        }
        let workspace =
            edit.workspace_id.as_ref().or(from_project).ok_or_else(|| {
                edits::invalid("a workspace edit must select a workspace or project")
            })?;
        let reader = project
            .or_else(|| {
                revision
                    .projects
                    .iter()
                    .find(|p| p.workspace_id.as_ref() == Some(workspace))
            })
            .ok_or_else(unknown_workspace)?;
        let root = reader
            .workspace_root
            .clone()
            .ok_or_else(unknown_workspace)?;
        return Ok(Selection {
            layer: ProjectFileLayer::Workspace {
                workspace_id: workspace.clone(),
            },
            reader: reader.project_id.clone(),
            root,
        });
    }
    let project = project.ok_or_else(|| edits::invalid("a project edit must select a project"))?;
    if edit.workspace_id.is_some() && edit.workspace_id != project.workspace_id {
        return Err(mismatch());
    }
    let roots = &project.project_roots;
    let no_root = || GateError::new("layer_root_invalid", "the project has no eligible root");
    let ambiguous = || {
        GateError::new(
            "layer_root_ambiguous",
            "the project layer cannot be assigned to a single root",
        )
    };
    if roots.is_empty() {
        return Err(no_root());
    }
    let mut present = None;
    for root in roots {
        if revision
            .layer_location(&project.project_id, &root.path)?
            .1
            .file
            .is_some()
            && present.replace(root).is_some()
        {
            return Err(ambiguous());
        }
    }
    let root = present
        .or_else(|| (roots.len() == 1).then(|| &roots[0]))
        .ok_or_else(ambiguous)?;
    Ok(Selection {
        layer: ProjectFileLayer::Project {
            project_id: project.project_id.clone(),
        },
        reader: project.project_id.clone(),
        root: root.clone(),
    })
}

fn add_scope(scope: &mut RegistryScope, edit: &ConfigEdit) {
    scope.projects.extend(edit.project_id.clone());
    if edit.layer == "workspace" {
        scope.workspaces.extend(edit.workspace_id.clone());
    }
}

impl RuntimeOwner {
    pub(crate) async fn prepare_control_edits(
        self: &Arc<Self>,
        base: BTreeMap<String, u64>,
        edits: Vec<ConfigEdit>,
    ) -> Result<PreparedPlan> {
        if !self.project_settings_enabled() || edits.is_empty() {
            return self
                .on_blocking(move |owner| owner.prepare_edits(base, edits))
                .await;
        }
        let (layers, user): (Vec<_>, Vec<_>) = edits
            .into_iter()
            .partition(|edit| matches!(edit.layer.as_str(), "workspace" | "project"));
        let touched = layers
            .iter()
            .chain(&user)
            .map(|edit| edit.module_id.clone())
            .collect();
        let prepared = self
            .on_blocking(move |owner| owner.prepare_edit_base(base, user, touched))
            .await?;
        self.complete_control_edits(prepared, layers).await
    }

    pub(super) async fn complete_control_edits(
        self: &Arc<Self>,
        mut prepared: PreparedPlan,
        layers: Vec<ConfigEdit>,
    ) -> Result<PreparedPlan> {
        use super::super::daemon_settings::DAEMON_SETTINGS_MODULE;
        let edit_plan = prepared.edits.as_mut().expect("prepared an edit plan");
        let mut scopes = BTreeMap::<String, RegistryScope>::new();
        if !edit_plan.unstamped {
            for write in &edit_plan.files {
                if write.module != DAEMON_SETTINGS_MODULE {
                    scopes.insert(write.module.clone(), RegistryScope::all());
                }
            }
        }
        for edit in &layers {
            if edit.module_id == DAEMON_SETTINGS_MODULE {
                edit_plan.refusals.push(refused(
                    edit,
                    "layer_forbidden",
                    "daemon settings allow only the user layer",
                ));
            } else if !prepared.candidate.modules.contains_key(&edit.module_id) {
                edit_plan.refusals.push(refused(
                    edit,
                    "unknown_module",
                    "the module has no admitted settings schema",
                ));
            } else {
                add_scope(scopes.entry(edit.module_id.clone()).or_default(), edit);
            }
        }
        if edit_plan.unstamped && edit_plan.files.len() > 1 {
            return Err(GateError::new(
                "edit_spans_files",
                "an unstamped edit plan can touch only one file",
            ));
        }
        if scopes.is_empty() {
            return Ok(prepared);
        }
        let (mut enumeration, mut revisions) =
            self.capturer.projects.capture_batch(&scopes).await?;
        let mut selected = BTreeMap::<PathBuf, (Selection, Vec<ConfigEdit>)>::new();
        for edit in layers {
            let Some(revision) = revisions.get(&edit.module_id) else {
                continue;
            };
            match select(&edit, revision) {
                Ok(selection) => {
                    let path = layer_path(&selection.root.path, &edit.module_id);
                    let scope = scopes
                        .get_mut(&edit.module_id)
                        .expect("selected module was scoped");
                    scope.paths.insert(path.clone());
                    scope.projects.insert(selection.reader.clone());
                    if let ProjectFileLayer::Workspace { workspace_id } = &selection.layer {
                        scope.workspaces.insert(workspace_id.clone());
                    }
                    selected
                        .entry(path)
                        .or_insert_with(|| (selection, Vec::new()))
                        .1
                        .push(edit);
                }
                Err(error) if error.code.starts_with("layer_") => {
                    edit_plan
                        .refusals
                        .push(refused(&edit, &error.code, &error.detail))
                }
                Err(error) => return Err(error),
            }
        }
        if edit_plan.unstamped && edit_plan.files.len() + selected.len() > 1 {
            return Err(GateError::new(
                "edit_spans_files",
                "an unstamped edit plan can touch only one file",
            ));
        }
        // Selection can use an absent eligible root. Expand by physical path to
        // find all its readers, including projects outside the named workspace.
        if !selected.is_empty() {
            let (reply, expanded) = self.capturer.projects.capture_batch(&scopes).await?;
            for (selection, edits) in selected.values() {
                for edit in edits {
                    let before = select(edit, &revisions[&edit.module_id])?;
                    let after = select(edit, &expanded[&edit.module_id])?;
                    if before != after || before.root.path != selection.root.path {
                        return Err(capture_plan::changed());
                    }
                }
            }
            enumeration = reply;
            revisions = expanded;
        }
        let unstamped = edit_plan.unstamped;
        edit_plan.workspace_edits = selected
            .iter()
            .map(|(path, (_, edits))| (path.clone(), edits.clone()))
            .collect();
        self.on_blocking(move |owner| {
            let mut state = owner.lock()?;
            Self::check_authority(&mut state, false)?;
            if state.store.status().base_revision != prepared.base_revision {
                return Err(capture_plan::changed());
            }
            if let Some(reply) = enumeration.as_ref().filter(|_| !unstamped) {
                state.store.replace_registry_membership(Ok(reply))?;
            }
            let body = state.store.body()?;
            let approved = GateSnapshot::from_store(&body.approved)?;
            let mut project_plan = CapturePlan::default();
            for (module, revision) in revisions {
                let scope = scopes.remove(&module).expect("revision was requested");
                let writes = selected
                    .iter()
                    .filter(|(_, (_, edits))| edits[0].module_id == module);
                plan_module(
                    body,
                    &approved,
                    &mut prepared,
                    &mut project_plan,
                    revision,
                    scope,
                    writes,
                )?;
            }
            // Workspace and project edits inside a fleet setting bind its
            // record as user edits do: a copy of the shared value in a project
            // file must not be written once the shared value changed.
            let held = state.store.loaded_fleet_settings();
            let mut bindings = Vec::new();
            for (_, edits) in selected.values() {
                for edit in edits {
                    if let Some(captured) = prepared.candidate.modules.get(&edit.module_id) {
                        bindings.extend(crate::config_gate::fleet::binding::for_edit(
                            &captured.schema,
                            &edit.module_id,
                            &edit.path,
                            held,
                        ));
                    }
                }
            }
            if let Some(edit_plan) = prepared.edits.as_mut() {
                for binding in bindings {
                    if !edit_plan.fleet_records.contains(&binding) {
                        edit_plan.fleet_records.push(binding);
                    }
                }
            }
            prepared.project_capture = Some(project_plan);
            Ok(prepared)
        })
        .await
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_module<'a>(
    body: &StoreBody,
    approved: &GateSnapshot,
    prepared: &mut PreparedPlan,
    plan: &mut CapturePlan,
    revision: RegistryRevision,
    scope: RegistryScope,
    writes: impl Iterator<Item = (&'a PathBuf, &'a (Selection, Vec<ConfigEdit>))>,
) -> Result<()> {
    let module = &revision.module;
    let edit_plan = prepared
        .edits
        .as_ref()
        .expect("project edits need a user baseline");
    let unstamped = edit_plan.unstamped;
    let user_changed = edit_plan.files.iter().any(|write| &write.module == module);
    let captured = &prepared.candidate.modules[module];
    let approved_files = capture_plan::approved_files(body, approved, module);
    let mut proposed = BTreeMap::new();
    let mut project_values = Vec::new();
    let mut workspace_values = Vec::new();
    for (path, (selection, edits_for_file)) in writes {
        project_values.extend(edits_for_file.iter().filter(|edit| {
            edit.layer == "project" && matches!(edit.action, ConfigEditAction::Set { .. })
        }));
        if let ProjectFileLayer::Workspace { workspace_id } = &selection.layer {
            workspace_values.extend(
                edits_for_file
                    .iter()
                    .filter(|edit| matches!(edit.action, ConfigEditAction::Set { .. }))
                    .map(|edit| (workspace_id, edit)),
            );
        }
        let staged = (|| {
            let (_, location) = revision.layer_location(&selection.reader, &selection.root.path)?;
            let baseline = if unstamped {
                location.file.as_ref().map(|file| file.bytes.as_slice())
            } else {
                approved_files
                    .get(path)
                    .and_then(|layer| layer.bytes.as_deref())
            };
            let retained_view = body.generations.values().rev().find_map(|entry| {
                entry
                    .delivery
                    .as_ref()?
                    .project_views
                    .get(module)?
                    .get(&selection.reader)
            });
            let effective = retained_view.map_or(&captured.view.effective, |view| &view.effective);
            for edit in edits_for_file {
                edits::schema_path(
                    captured.schema.normalized(),
                    Some(effective),
                    &edits::pointer(&edit.path)?,
                    false,
                )?;
            }
            let raw_edits;
            let edits_to_write =
                if let (ProjectFileLayer::Workspace { workspace_id }, Some(baseline)) =
                    (&selection.layer, baseline)
                {
                    let context = ValidationContext::new(module, Some(selection.reader.clone()));
                    let fleet = fleet_layers::view_document(&captured.view);
                    let mut lower: Vec<_> =
                        fleet_layers::input(fleet.as_ref()).into_iter().collect();
                    let refused = |error: subc_config::AttributedRefusal| {
                        ProjectLayerSchema::new(captured.schema.clone()).refused(
                            module,
                            error.refusal,
                            error.layer,
                        )
                    };
                    if let Some(bytes) = fleet_layers::user_layer(&captured.view)
                        .and_then(|layer| layer.bytes.as_deref())
                    {
                        let user = parse_layer(bytes)?;
                        let fit = captured
                            .schema
                            .fit_local_file(Layer::User, Some(module), &lower, &user, &context)
                            .map_err(refused)?;
                        lower.push(LayerValue::new(Layer::User, fit.document));
                    }
                    let fit = |document: &serde_json::Value| {
                        captured
                            .schema
                            .fit_local_file(
                                Layer::Workspace,
                                Some(workspace_id),
                                &lower,
                                document,
                                &context,
                            )
                            .map(|fit| fit.document)
                            .map_err(refused)
                    };
                    let mut raw = parse_layer(baseline)?;
                    let mut replacement = Vec::with_capacity(edits_for_file.len());
                    for edit in edits_for_file {
                        let preserved = edits::preserve_local_group(&raw, &fit(&raw)?, edit, &fit)?;
                        edits::patch(&mut raw, &edits::pointer(&edit.path)?, &preserved.action)?;
                        replacement.push(preserved);
                    }
                    raw_edits = replacement;
                    &raw_edits
                } else {
                    edits_for_file
                };
            let bytes = edits::edit_text(baseline, edits_to_write)?;
            if bytes.len() as u64 > CONFIG_FILE_LIMIT {
                return Err(GateError::new(
                    "layer_too_large",
                    "configuration document exceeds the 1 MiB JSONC limit",
                ));
            }
            parse_layer(&bytes)?;
            let on_disk = location.expected_file();
            let root_identity = selection
                .root
                .file_id
                .clone()
                .ok_or_else(capture_plan::changed)?;
            let prior = body
                .project_write_back
                .get(path)
                .filter(|old| !old.missing_approved && old.target.root_identity == root_identity);
            let expected = if prior.is_some_and(|old| old.expected == on_disk) {
                on_disk.clone()
            } else {
                match (baseline, &on_disk) {
                    (None, _) => ExpectedProjectFile::Absent,
                    (Some(bytes), ExpectedProjectFile::Present { identity, .. }) => {
                        ExpectedProjectFile::Present {
                            identity: identity.clone(),
                            digest: raw_digest(bytes),
                        }
                    }
                    // No current leaf can match the approved present file. Keep
                    // the expected state from a prior attempt when available.
                    (Some(_), ExpectedProjectFile::Absent) => prior
                        .map(|old| old.expected.clone())
                        .unwrap_or(ExpectedProjectFile::Absent),
                }
            };
            let target = ProjectFileTarget {
                module: module.clone(),
                layer: selection.layer.clone(),
                registry_revision: revision.digest_for_project(&selection.reader)?,
                root: selection.root.path.clone(),
                root_identity,
                relative_path: PathBuf::from(".cortexkit").join(format!("{module}.jsonc")),
            };
            // Without settings approval the plan writes only over the file that
            // it was made from.
            let planned = if unstamped {
                Vec::new()
            } else {
                approved_edits::planned(
                    location.file.as_ref().map(|file| file.bytes.as_slice()),
                    baseline,
                    edits_for_file,
                )?
            };
            Ok((
                target,
                expected,
                bytes,
                baseline.is_some()
                    && matches!(on_disk, ExpectedProjectFile::Absent)
                    && prior.is_none(),
                planned,
            ))
        })();
        match staged {
            Ok((target, expected, bytes, missing_approved, edits)) => {
                proposed.insert(path.clone(), bytes.clone());
                plan.witnesses.inputs.insert(
                    capture_plan::file_key(module, path),
                    capture_plan::file_input(Some(raw_digest(&bytes))),
                );
                plan.files.push(ProjectFileApproval::Write {
                    target,
                    expected,
                    bytes,
                    missing_approved,
                    edits,
                });
            }
            Err(error) if error.code == "config_unavailable" => return Err(error),
            Err(error) => {
                for edit in edits_for_file {
                    plan.refusals
                        .push(refused(edit, &error.code, &error.detail));
                }
            }
        }
    }
    if proposed.is_empty() && !user_changed {
        return Ok(());
    }
    let schema = ProjectLayerSchema::new(captured.schema.clone());
    let build = reviewed_build::active(body, module)?
        .map(Digest::try_from)
        .transpose()
        .map_err(GateError::invalid)?
        .unwrap_or_else(|| program::approved_base(approved, module));
    for project in &revision.projects {
        let id = &project.project_id;
        if !user_changed
            && !project
                .roots()
                .any(|root| proposed.contains_key(&layer_path(&root.path, module)))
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
        let delivery = previous.and_then(|entry| entry.delivery.as_ref());
        let mut base = delivery
            .and_then(|delivery| delivery.project_views.get(module)?.get(id))
            .cloned();
        if let (Some(base), Some(previous)) = (&mut base, previous) {
            base.generation = previous.generation.id;
            base.status =
                if body.versions.iter().any(|(key, versions)| {
                    *key == tuple && versions.active == Some(base.generation)
                }) {
                    ConfigStatus::Active
                } else {
                    ConfigStatus::Pending
                };
        }
        let layers = capture_plan::tuple_layers(module, project, |root, path, _layer| {
            let (_, location) = revision.layer_location(id, root)?;
            plan.context.edit_observations.inputs.insert(
                capture_plan::file_key(module, path),
                capture_plan::file_input(location.file.as_ref().map(|file| file.digest.clone())),
            );
            if let Some(bytes) = proposed.get(path) {
                return Ok(Some(bytes.clone()));
            }
            if unstamped {
                return Ok(location.file.as_ref().map(|file| file.bytes.clone()));
            }
            if let Some(base) = &base {
                return Ok(base
                    .layers
                    .iter()
                    .find(|layer| {
                        layer.layer != ConfigLayer::User && layer.path.as_deref() == path.to_str()
                    })
                    .and_then(|layer| layer.bytes.clone()));
            }
            Ok(approved_files
                .get(path)
                .and_then(|layer| layer.bytes.clone()))
        });
        let review = layers.and_then(|layers| {
            if layers.is_empty() && base.is_none() {
                return Ok(None);
            }
            let mut user = crate::config_gate::fleet::layers::user_layer(&captured.view)
                .cloned()
                .ok_or_else(|| GateError::new("config_unavailable", "user layer is missing"))?;
            user.project_id = Some(id.clone());
            capture_plan::build_review(
                module,
                id,
                captured,
                &schema,
                build.clone(),
                base,
                delivery.and_then(|delivery| delivery.declarations.get(module)),
                std::iter::once(user).chain(layers).collect(),
            )
            .map(Some)
        });
        // A line that somebody writes with this service is refused at once when
        // it doesn't fit, instead of being written and then left out.
        if let Ok(Some(review)) = &review {
            let mut refusals = unused_edits(&schema, module, project, review, &project_values);
            if let Some((_, fit)) = schema
                .fits_of(module, &review.approval.view)
                .into_iter()
                .find(|(layer, fit)| *layer == subc_config::Layer::Workspace && !fit.is_complete())
            {
                for (id, edit) in &workspace_values {
                    if project.workspace_id.as_ref() != Some(*id) {
                        continue;
                    }
                    let ConfigEditAction::Set { set } = &edit.action else {
                        continue;
                    };
                    let part = fit.left_out.iter().find(|part| {
                        within(&part.path, &edit.path)
                            || (within(&edit.path, &part.path)
                                && set.pointer(&part.path[edit.path.len()..]).is_some())
                    });
                    if let Some(part) = part {
                        let error = schema.refused(
                            module,
                            part.refusal.clone(),
                            Some(subc_config::Layer::Workspace),
                        );
                        refusals.push(refused(edit, &error.code, &error.detail));
                    } else if fit.unnamed != 0 && fit.document.pointer(&edit.path) != Some(set) {
                        refusals.push(refused(
                            edit,
                            "value_invalid",
                            &format!("{} is not valid here (value_invalid)", edit.path),
                        ));
                    }
                }
            }
            if !refusals.is_empty() {
                plan.refusals.extend(refusals);
                continue;
            }
        }
        match review {
            Ok(Some(mut review)) if !unstamped => {
                review.counts_now = capture_plan::counts_without_own(body, module, id)?;
                review.approval.registry_identity = Some(revision.digest_for_project(id)?);
                plan.witnesses.inputs.insert(
                    InputKey::ProjectTuple {
                        module: module.clone(),
                        project: id.clone(),
                    },
                    capture_plan::file_input(Some(review.approval.approval_digest()?)),
                );
                plan.reviews.insert(tuple, review);
            }
            Ok(Some(review)) => {
                // An unstamped plan writes without a module review, so the
                // daemon lists the tuple's changed fields itself, comparing
                // the view the files give now with the view after the edit.
                let before = capture_plan::tuple_layers(module, project, |root, _, _| {
                    let (_, location) = revision.layer_location(id, root)?;
                    Ok(location.file.as_ref().map(|file| file.bytes.clone()))
                })
                .and_then(|layers| {
                    let mut user = crate::config_gate::fleet::layers::user_layer(&captured.view)
                        .cloned()
                        .ok_or_else(|| {
                            GateError::new("config_unavailable", "user layer is missing")
                        })?;
                    user.project_id = Some(id.clone());
                    capture_plan::build_review(
                        module,
                        id,
                        captured,
                        &schema,
                        build.clone(),
                        None,
                        None,
                        std::iter::once(user).chain(layers).collect(),
                    )
                });
                let before = match before {
                    Ok(before) => Some(before.approval.view),
                    Err(error) if error.code == "config_unavailable" => return Err(error),
                    // The current files are not a valid view, so there is no
                    // old value to show: every field is listed as new.
                    Err(_) => None,
                };
                plan.unreviewed_fields.extend(
                    crate::config_gate::review::expected_fields(
                        module,
                        &review.schema,
                        before.as_ref(),
                        before.as_ref().map(|_| &captured.schema),
                        &review.approval.view,
                    )?
                    .into_values(),
                );
            }
            Ok(_) => {}
            Err(error) if error.code == "config_unavailable" => return Err(error),
            Err(error) => plan.refusals.push(capture_plan::notice(
                module,
                Some(project),
                String::new(),
                error,
            )),
        }
    }
    plan.context
        .authority
        .insert(module.clone(), CaptureAuthority::for_edit(scope, revision));
    Ok(())
}

impl RuntimeOwner {
    pub(crate) async fn apply_control_edits(
        self: &Arc<Self>,
        digest: Digest,
        settings: Option<crate::control::upgrade_in_place::SettingsPermit>,
    ) -> Result<Option<u64>> {
        let witness = self
            .on_blocking({
                let digest = digest.clone();
                move |owner| {
                    let state = owner.lock()?;
                    let Some(plan) = state.gate.plans.get(&digest) else {
                        return Ok(None);
                    };
                    if let Some(context) = &plan.project_capture {
                        if let Some(pool) = owner.capturer.projects.root_io() {
                            for authority in context.authority.values() {
                                authority.check_busy(pool)?;
                            }
                        }
                    }
                    let Some(edit) = plan
                        .edits
                        .as_ref()
                        .filter(|edit| edit.unstamped && !plan.project_files.is_empty())
                    else {
                        return Ok(None);
                    };
                    debug_assert!(edit.files.is_empty());
                    if !plan.view.refusals.is_empty() {
                        return Err(GateError::new(
                            "plan_refused",
                            "the plan contains refused edits",
                        ));
                    }
                    let context = plan
                        .project_capture
                        .clone()
                        .ok_or_else(capture_plan::changed)?;
                    Ok(Some(context.authority))
                }
            })
            .await?;
        let Some(witness) = witness else {
            return self
                .on_blocking(move |owner| {
                    let _settings = settings;
                    owner.apply_unstamped_edits(&digest)
                })
                .await;
        };
        let scopes = witness
            .iter()
            .map(|(module, authority)| (module.clone(), authority.scope.clone()))
            .collect();
        let (_, revisions) = self.capturer.projects.capture_batch(&scopes).await?;
        for (module, authority) in &witness {
            authority.recheck(revisions.get(module).ok_or_else(capture_plan::changed)?)?;
        }
        let job = self
            .on_blocking(move |owner| {
                let mut state = owner.lock()?;
                Self::check_authority(&mut state, false)?;
                let status = state.store.status();
                let plan = state
                    .gate
                    .plans
                    .get(&digest)
                    .ok_or_else(capture_plan::changed)?;
                if status.state != crate::config_store::StoreState::Unstamped
                    || status.base_revision != plan.view.base_revision
                {
                    return Err(capture_plan::changed());
                }
                let apply_plan = &plan.view.plan.changeset.apply_plan;
                crate::config_gate::fleet::binding::check(
                    apply_plan,
                    state.store.loaded_fleet_settings(),
                )?;
                // The write runs after the lock is released; until it ends, a
                // fleet change to these records waits (`config_busy`).
                let bindings = crate::config_gate::fleet::binding::of_plan(apply_plan)?;
                let intent = plan.project_files[0]
                    .clone()
                    .into_intent(0)
                    .ok_or_else(capture_plan::changed)?;
                let job = owner.submit_project_write(
                    &revisions,
                    intent,
                    settings,
                    (!bindings.is_empty()).then(|| owner.fleet_hold(bindings)),
                )?;
                state.gate.expire_plan(&digest);
                state.plan_deadlines.remove(&digest);
                state.retained_plan_files.remove(&digest);
                Ok(job)
            })
            .await?;
        let result = job
            .wait()
            .await
            .map_err(GateError::from)
            .and_then(|result| result);
        self.notify_delivery_changed();
        result.map(|_| Some(0))
    }

    pub(super) fn submit_project_write(
        &self,
        revisions: &BTreeMap<String, RegistryRevision>,
        intent: crate::config_store::ProjectWriteBackIntent,
        settings: Option<crate::control::upgrade_in_place::SettingsPermit>,
        fleet: Option<crate::config_gate::fleet::binding::HoldRequest>,
    ) -> Result<crate::config_gate::root_io::RootIoJob<Result<FileWritten>>> {
        let pool = self.capturer.projects.root_io().ok_or_else(|| {
            GateError::new("config_unavailable", "registry root I/O is unavailable")
        })?;
        let revision = revisions
            .get(&intent.target.module)
            .ok_or_else(capture_plan::changed)?;
        revision.submit_write(
            pool,
            intent,
            settings,
            fleet,
            #[cfg(test)]
            self.project_write_hook.lock().unwrap().clone(),
        )
    }

    pub(crate) async fn write_approved_project_files(
        self: &Arc<Self>,
        generation: u64,
        authority: super::CaptureApply,
        settings: Option<crate::control::upgrade_in_place::SettingsPermit>,
    ) {
        let Ok(paths) = self
            .on_blocking(move |owner| {
                let mut state = owner.lock()?;
                Ok(state
                    .store
                    .body()?
                    .project_write_back
                    .iter()
                    .filter(|(_, intent)| intent.generation == generation)
                    .map(|(path, _)| path.clone())
                    .collect::<Vec<_>>())
            })
            .await
        else {
            return;
        };
        let revisions = Arc::new(authority.revisions);
        for path in paths {
            let revisions = revisions.clone();
            let settings = settings.clone();
            let job = self
                .on_blocking({
                    let path = path.clone();
                    move |owner| {
                        let mut state = owner.lock()?;
                        let intent = state
                            .store
                            .body()?
                            .project_write_back
                            .get(&path)
                            .filter(|intent| intent.generation == generation);
                        intent
                            .cloned()
                            .map(|intent| {
                                owner.submit_project_write(&revisions, intent, settings, None)
                            })
                            .transpose()
                    }
                })
                .await;
            if let Ok(Some(job)) = job {
                if let Ok(Ok(written)) = job.wait().await {
                    let _ = self.record_project_write(path, generation, written).await;
                }
            }
        }
        #[cfg(test)]
        if let Some(waiter) = self.project_write_waiter_done.lock().unwrap().take() {
            let _ = waiter.send(());
        }
    }

    pub(super) async fn record_project_write(
        self: &Arc<Self>,
        path: PathBuf,
        generation: u64,
        written: FileWritten,
    ) -> Result<()> {
        if written == FileWritten::Approved {
            return self
                .record_project_write_adoptions(BTreeMap::from([(path, generation)]))
                .await;
        }
        self.on_blocking(move |owner| {
            if owner
                .lock()?
                .store
                .end_project_write_back(&path, generation)?
            {
                owner.notify_delivery_changed();
            }
            Ok(())
        })
        .await
    }

    pub(in crate::config_gate) async fn record_project_write_adoptions(
        self: &Arc<Self>,
        matches: BTreeMap<PathBuf, u64>,
    ) -> Result<()> {
        if matches.is_empty() {
            return Ok(());
        }
        self.on_blocking(move |owner| {
            if owner
                .lock()?
                .store_update(|store| store.adopt_project_write_backs(&matches))?
            {
                owner.notify_delivery_changed();
            }
            Ok(())
        })
        .await
    }
}

pub(in crate::config_gate) fn reconciliation_scopes(
    intents: &BTreeMap<PathBuf, crate::config_store::ProjectWriteBackIntent>,
) -> BTreeMap<String, RegistryScope> {
    let mut scopes = BTreeMap::<String, RegistryScope>::new();
    for (path, intent) in intents {
        let scope = scopes.entry(intent.target.module.clone()).or_default();
        scope.paths.insert(path.clone());
        match &intent.target.layer {
            ProjectFileLayer::Workspace { workspace_id } => {
                scope.workspaces.insert(workspace_id.clone());
            }
            ProjectFileLayer::Project { project_id } => {
                scope.projects.insert(project_id.clone());
            }
        }
    }
    scopes
        .into_iter()
        .map(|(module, scope)| (module, scope.targets_only()))
        .collect()
}

pub(in crate::config_gate) fn matching_project_writes(
    intents: &BTreeMap<PathBuf, crate::config_store::ProjectWriteBackIntent>,
    revisions: &BTreeMap<String, RegistryRevision>,
) -> BTreeMap<PathBuf, u64> {
    intents
        .iter()
        .filter_map(|(path, intent)| {
            let revision = revisions.get(&intent.target.module)?;
            let reader = revision.write_authority(&intent.target).ok()?;
            let (_, location) = revision.layer_location(reader, &intent.target.root).ok()?;
            (location.file.as_ref()?.bytes == intent.bytes)
                .then(|| (path.clone(), intent.generation))
        })
        .collect()
}
