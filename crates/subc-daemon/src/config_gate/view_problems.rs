use super::*;
use crate::config_gate::{capture::CapturedFile, project_layers::ProjectLayerSchema};
use crate::config_store::StoreBody;
use subc_protocol::config::{ConfigLayer, ConfigViewProblem, ConfigViewProblems};

const MAX_PROBLEMS: usize = 16;

pub(super) fn retain_problem(problems: &mut ConfigViewProblems, problem: ConfigViewProblem) {
    if problems.view_problems.len() < MAX_PROBLEMS {
        problems.view_problems.push(problem);
    } else {
        *problems.more_view_problems.get_or_insert(0) += 1;
    }
}

impl RuntimeOwner {
    /// Validate approved input bytes, not today's on-disk proposal or the old
    /// effective JSON (which also includes defaults from the old declaration).
    pub(super) fn approved_view_problems(
        &self,
        body: &StoreBody,
        module: &str,
        declaration: &ConfigDeclareRequest,
    ) -> ConfigViewProblems {
        let mut problems = ConfigViewProblems::default();
        let Some(user_entry) = body
            .user_versions(module)
            .and_then(|versions| versions.pending.or(versions.active))
            .and_then(|generation| body.generations.get(&generation))
            .and_then(|entry| entry.delivery.as_ref())
        else {
            return problems;
        };
        let project_schema = std::cell::OnceCell::new();
        let mut users = BTreeMap::new();
        let mut check = |view: Option<&ConfigView>, project: Option<&str>| -> Result<()> {
            let view =
                view.ok_or_else(|| GateError::new("config_gated", "approved view is absent"))?;
            let saved = view
                .layers
                .iter()
                .find(|layer| layer.layer == ConfigLayer::User);
            // Many project views inherit the same immutable user snapshot.
            let user = users
                .entry(saved.and_then(|layer| layer.digest.clone()))
                .or_insert_with(|| {
                    self.capturer
                        .capture_module(module, declaration, |path| {
                            let bytes = saved.and_then(|layer| layer.bytes.clone());
                            let state = match saved.and_then(|layer| layer.digest.clone()) {
                                Some(digest) => subc_config::InputState::Present { digest },
                                None => subc_config::InputState::Absent,
                            };
                            Ok(CapturedFile::retained(path.into(), bytes, state))
                        })
                        .map(|(user, _)| user)
                })
                .as_ref()
                .map_err(Clone::clone)?;
            if let Some(project) = project {
                let schema =
                    project_schema.get_or_init(|| ProjectLayerSchema::new(user.schema.clone()));
                let layers = view
                    .layers
                    .iter()
                    .filter(|layer| {
                        matches!(layer.layer, ConfigLayer::Workspace | ConfigLayer::Project)
                            && layer.bytes.is_some()
                    })
                    .cloned()
                    .collect();
                unstamped_projects::live_view(module, project, schema, user, layers, None)?;
            }
            Ok(())
        };
        let user_error = if user_entry.declarations.get(module) == Some(declaration) {
            None
        } else {
            check(user_entry.modules.get(module), None).err()
        };
        if let Some(error) = &user_error {
            retain_problem(&mut problems, error.view_problem(None));
        }
        if !self.project_settings_enabled() {
            return problems;
        }
        let Some(membership) = &body.registry_membership else {
            problems.project_scan_incomplete = self.capturer.projects.provider_configured();
            return problems;
        };
        let project_entries: BTreeMap<_, _> = body
            .versions
            .iter()
            .filter_map(|(tuple, versions)| {
                let project = tuple
                    .project
                    .as_deref()
                    .filter(|_| tuple.module == module)?;
                let generation = versions.pending.or(versions.active)?;
                let delivery = body.generations.get(&generation)?.delivery.as_ref()?;
                Some((project, delivery))
            })
            .collect();
        for project in membership.projects.keys() {
            let problem = match project_entries.get(project.as_str()) {
                Some(entry) if entry.declarations.get(module) == Some(declaration) => None,
                Some(entry) => check(
                    entry
                        .project_views
                        .get(module)
                        .and_then(|views| views.get(project)),
                    Some(project),
                )
                .err()
                .map(|error| error.view_problem(Some(project.clone()))),
                None => user_error
                    .as_ref()
                    .map(|error| error.view_problem(Some(project.clone()))),
            };
            if let Some(problem) = problem {
                retain_problem(&mut problems, problem);
            }
        }
        problems
    }
}
