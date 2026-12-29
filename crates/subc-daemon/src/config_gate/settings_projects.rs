//! Owner settings projection for project tuples. Repository reads run on the
//! dedicated pool for project-directory I/O, outside the configuration owner lock.

use super::*;
use crate::config_gate::{
    capture::{parse_layer, CapturedFile, CapturedModule, SettingsCapture},
    capture_plan::{approved_files, tuple_layers},
    left_out,
    project_layers::ProjectLayerSchema,
    project_registry::{
        layer_path,
        live::{LiveProjectCapture, ProjectInputVersion},
        RegistryRevision, RegistryScope,
    },
    settings_fingerprint::ReadVersion,
};
use crate::config_store::{ProjectDeliveryState, Tuple};
use crate::control::ProjectWorkRegistration;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use subc_control::config::{
    ConfigFileError, ConfigFileErrorsIncomplete, ConfigSettingNote, ConfigStatus,
    ConfigStatusFileError, ConfigWaitingProjectFile,
};
use subc_protocol::config::{
    ConfigDeclarationPending, ConfigViewProblem, ConfigViewProblems, ConfigViewScope,
};

// Leave room within ck's 10-second wait to report a stalled project folder.
const STATUS_PROJECT_SCAN_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

fn key(module: &str, project: &str) -> Tuple {
    Tuple {
        module: module.into(),
        project: Some(project.into()),
    }
}

pub(in crate::config_gate::runtime) fn approved_project<'a>(
    body: &'a StoreBody,
    tuple: &Tuple,
) -> Option<&'a HistoryEntry> {
    body.generations
        .values()
        .rev()
        .find(|entry| entry.tuples.contains(tuple))
        .map(AsRef::as_ref)
}

pub(in crate::config_gate::runtime) fn project_view<'a>(
    entry: &'a HistoryEntry,
    tuple: &Tuple,
) -> Option<&'a ConfigView> {
    entry
        .delivery
        .as_ref()?
        .project_views
        .get(&tuple.module)?
        .get(tuple.project.as_deref()?)
}

fn pending_plan(state: &OwnerState, tuple: &Tuple) -> Option<Digest> {
    let base_revision = state.store.loaded_admission_state().1.base_revision;
    state
        .gate
        .plans
        .values()
        .filter(|plan| {
            plan.waits_as_a_change(base_revision)
                && plan.targets().is_ok_and(|targets| targets.contains(tuple))
        })
        .max_by_key(|plan| plan.shown_before())
        .map(|plan| plan.view.digest.clone())
}

fn declaration_pending(
    state: &OwnerState,
    tuple: &Tuple,
    approved: Option<&ConfigDeclareRequest>,
    current: Option<&ConfigDeclareRequest>,
) -> Option<ConfigDeclarationPending> {
    let (approved, current) = (approved?, current?);
    if approved == current {
        return None;
    }
    let mut marker = ConfigDeclarationPending::default();
    marker.plan_digest = state
        .gate
        .plans
        .values()
        .filter(|plan| {
            plan.delivery
                .as_ref()
                .and_then(|delivery| delivery.declarations.get(&tuple.module))
                == Some(current)
                && plan.targets().is_ok_and(|targets| targets.contains(tuple))
        })
        .max_by_key(|plan| plan.creation_sequence)
        .map(|plan| plan.view.digest.clone());
    Some(marker)
}

enum ShowBasis {
    Approved(Box<ShowView>),
    StampedFallback {
        pending_plan: Option<Digest>,
        file_error: Option<ConfigFileError>,
    },
    Unstamped(ConfigDeclareRequest),
}

impl RuntimeOwner {
    #[cfg(test)]
    pub(in crate::config_gate) fn settings_project_poll_counts(&self) -> (usize, usize, usize) {
        (
            self.settings_projects.reads.load(Ordering::Relaxed),
            self.live_settings_layers.reads.load(Ordering::Relaxed),
            self.settings_projects.parses.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(in crate::config_gate) async fn reset_settings_project_poll(&self) {
        *self.settings_projects.refresh.lock().await = Refresh::default();
        *self.settings_projects.cached.lock().unwrap() = None;
        *self.settings_projects.users.lock().unwrap() = Default::default();
        self.live_settings_layers.clear();
    }

    pub(crate) async fn settings_show_project(
        self: &Arc<Self>,
        known: BTreeSet<String>,
        module: String,
        project: String,
        through: Option<ConfigThrough>,
        present: &BTreeSet<String>,
        system: &str,
    ) -> Result<ConfigControlResponse> {
        if !self.project_settings_enabled() {
            return Err(GateError::new(
                "invalid_params",
                "project settings are not served",
            ));
        }
        let basis = self
            .on_blocking({
                let (known, module, project) = (known.clone(), module.clone(), project.clone());
                move |owner| owner.project_show_basis(known, &module, &project, through)
            })
            .await?;
        let show = match basis {
            ShowBasis::Approved(show) => *show,
            ShowBasis::StampedFallback { .. } => {
                let reply = self.capturer.projects.enumerate_live().await?;
                if !reply
                    .projects
                    .iter()
                    .any(|entry| entry.project_id == project)
                {
                    return Err(GateError::new(
                        "unknown_project",
                        "project is not registered",
                    ));
                }
                self.on_blocking({
                    let (module, project) = (module.clone(), project.clone());
                    move |owner| {
                        // Approval can race the enumeration. Prefer it to the fallback.
                        match owner.project_show_basis(known.clone(), &module, &project, through)? {
                            ShowBasis::Approved(show) => Ok(*show),
                            ShowBasis::StampedFallback {
                                pending_plan,
                                file_error,
                            } => {
                                let mut show = owner.user_show_view(known, &module)?;
                                show.pending_plan = pending_plan;
                                show.file_error = file_error.or(show.file_error);
                                Ok(show)
                            }
                            ShowBasis::Unstamped(_) => Err(GateError::capture_race()),
                        }
                    }
                })
                .await?
            }
            ShowBasis::Unstamped(declaration) => {
                let scope = RegistryScope::new(
                    BTreeSet::from([project.clone()]),
                    BTreeSet::new(),
                    BTreeSet::new(),
                );
                let revision = self
                    .capturer
                    .projects
                    .snapshot_scoped(&module, &scope)
                    .await?;
                self.on_blocking({
                    let (module, project) = (module.clone(), project.clone());
                    move |owner| {
                        let layers = read_layers(&module, &project, &revision)?;
                        let captured = owner.capturer.capture_module_settings(
                            &BTreeMap::from([(module.clone(), declaration.clone())]),
                            &BTreeSet::from([module.clone()]),
                        )?;
                        let user = captured.modules.get(&module).ok_or_else(|| {
                            GateError::new("config_gated", "module view is unavailable")
                        })?;
                        let schema = ProjectLayerSchema::new(user.schema.clone());
                        let view = unstamped_projects::live_view(
                            &module, &project, &schema, user, layers, through,
                        )?;
                        let notes = schema.notes(&module, &view, left_out::MOST_SHOWN);
                        let view = schema.for_show(&module, view);
                        Ok(ShowView {
                            declaration,
                            view,
                            stamped: false,
                            base_generation: 0,
                            file_error: None,
                            pending_plan: None,
                            declaration_pending: None,
                            notes,
                        })
                    }
                })
                .await?
            }
        };
        show.response(module, Some(project), through, present, system)
    }

    fn project_show_basis(
        &self,
        known: BTreeSet<String>,
        module: &str,
        project: &str,
        through: Option<ConfigThrough>,
    ) -> Result<ShowBasis> {
        let mut state = self.lock()?;
        state.check_authority_for_read()?;
        let (_, body) = state.store.loaded_admission_state();
        let tuple = key(module, project);
        if body.stamped {
            let file_error = self.project_settings_file_error(&state, &tuple)?;
            let pending_plan = pending_plan(&state, &tuple);
            if let Some(entry) = approved_project(body, &tuple) {
                let unavailable =
                    || GateError::new("config_gated", "approved project settings are unavailable");
                let delivery = entry.delivery.as_ref().ok_or_else(unavailable)?;
                let view = match through {
                    Some(ConfigThrough::User | ConfigThrough::Workspace) => {
                        let cutoffs = delivery
                            .project_cutoffs
                            .get(module)
                            .and_then(|cutoffs| cutoffs.get(project))
                            .ok_or_else(unavailable)?;
                        if through == Some(ConfigThrough::User) {
                            &cutoffs.user
                        } else {
                            &cutoffs.workspace
                        }
                    }
                    _ => project_view(entry, &tuple).ok_or_else(unavailable)?,
                };
                let declaration = delivery.declarations.get(module).ok_or_else(unavailable)?;
                let mut notes = super::release_settings::approved_notes(
                    body,
                    module,
                    declaration,
                    view,
                    Some(project),
                );
                let mut shown = view.clone();
                if let Some(schema) = super::runtime_fleet::view_schema(body, module, declaration) {
                    let schema = ProjectLayerSchema::new(schema);
                    // A note about the update says more about the same line.
                    let known: BTreeSet<_> = notes
                        .iter()
                        .filter(|note| {
                            note.code == subc_control::config::setting_note_codes::REMOVED
                        })
                        .map(|note| note.path.clone())
                        .collect();
                    notes.extend(
                        schema
                            .notes(module, view, left_out::MOST_SHOWN)
                            .into_iter()
                            .filter(|note| {
                                note.layer != Some(Layer::Project)
                                    || note.path.is_empty()
                                    || !known.contains(&note.path)
                            }),
                    );
                    shown = schema.for_show(module, shown);
                }
                let current = Self::loaded_declarations(&state);
                let mut show = ShowView {
                    declaration: declaration.clone(),
                    view: shown,
                    stamped: true,
                    base_generation: crate::config_gate::module_base_generation(body, module),
                    file_error,
                    pending_plan,
                    declaration_pending: declaration_pending(
                        &state,
                        &tuple,
                        Some(declaration),
                        current.get(module),
                    ),
                    notes,
                };
                let current = current.get(module).unwrap_or(declaration).clone();
                drop(state);
                if show.file_error.is_none() {
                    show.file_error = self.capturer.settings_file_error(module, &current)?;
                }
                return Ok(ShowBasis::Approved(Box::new(show)));
            }
            return Ok(ShowBasis::StampedFallback {
                pending_plan,
                file_error,
            });
        }
        let approved = GateSnapshot::from_store(&body.approved)?;
        let snapshot = self.settings_snapshot(&state, &approved, known)?;
        Ok(ShowBasis::Unstamped(snapshot.declaration(module)?.clone()))
    }
}

type Layers = Vec<ConfigLayerSnapshot>;

fn read_layers(module: &str, id: &str, revision: &RegistryRevision) -> Result<Layers> {
    let project = revision.project(id)?;
    tuple_layers(module, project, |root, path, layer| {
        revision.observed_layer_file(id, root, path, layer)
    })
}

#[derive(Default)]
pub(in crate::config_gate::runtime) struct ProjectObservations {
    refresh: tokio::sync::Mutex<Refresh>,
    cached: Mutex<Option<ProjectObservationsSnapshot>>,
    users: Mutex<[Option<CachedUsers>; 3]>,
    schemas: Mutex<BTreeMap<Digest, Arc<ProjectLayerSchema>>>,
    approved: Mutex<Option<KnownApprovedFiles>>,
    watches: Arc<AtomicUsize>,
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    parses: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct Refresh {
    full: Option<tokio::time::Instant>,
    partial: Option<tokio::time::Instant>,
}

pub(crate) struct ProjectSettingsWatch(Arc<AtomicUsize>);

impl Drop for ProjectSettingsWatch {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether both hold the same declarations. Until one changes they are one map,
/// and then no schema needs to be compared.
fn same_declarations(
    one: &Arc<BTreeMap<String, ConfigDeclareRequest>>,
    other: &Arc<BTreeMap<String, ConfigDeclareRequest>>,
) -> bool {
    Arc::ptr_eq(one, other) || one == other
}

struct CachedUsers {
    declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
    carried: crate::config_gate::fleet::layers::Carried,
    versions: BTreeMap<PathBuf, Option<ReadVersion>>,
    capture: Arc<SettingsCapture>,
    project: Arc<BTreeMap<String, ProjectUser>>,
}

struct ProjectUser {
    digest: Digest,
    schema: Option<Arc<ProjectLayerSchema>>,
}

type ProjectUserCapture = (Arc<SettingsCapture>, Arc<BTreeMap<String, ProjectUser>>);

pub(crate) struct DeclaredProjectScan {
    incarnation: Arc<()>,
    declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
    users: ProjectUserCapture,
}

fn project_user_digest(
    capture: &SettingsCapture,
    module: &str,
    declaration: &ConfigDeclareRequest,
) -> Digest {
    // Raw bytes affect formatting proposals even if the parsed value is equal.
    // A failed user observation also changes what the project views can serve.
    // A fleet layer comes before the user's, so one layer alone doesn't do.
    let raw = capture.configuration.modules.get(module).map(|user| {
        user.view
            .layers
            .iter()
            .map(|layer| (&layer.layer, &layer.digest))
            .collect::<Vec<_>>()
    });
    subc_config::raw_digest(
        &serde_json::to_vec(&serde_json::json!([
            declaration,
            raw,
            capture.file_errors.get(module),
            capture.view_problems.get(module),
        ]))
        .expect("user observation is JSON"),
    )
}

#[derive(Clone, PartialEq)]
struct ProjectFingerprint {
    project: ProjectInputVersion,
    user: Option<Digest>,
}

#[cfg(test)]
impl ProjectObservations {
    pub(in crate::config_gate::runtime) async fn pause_refresh(&self) -> impl Drop + '_ {
        self.refresh.lock().await
    }
}

struct ProjectObservationsSnapshot {
    incarnation: Arc<()>,
    rows: Arc<BTreeMap<Tuple, ProjectFiles>>,
    fingerprints: Arc<BTreeMap<Tuple, ProjectFingerprint>>,
    full_scan_declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
    incomplete: bool,
}

#[derive(Default)]
struct ProjectFileScan {
    registered: BTreeSet<String>,
    enumerated: bool,
    files: BTreeMap<Tuple, (Option<ProjectFingerprint>, ProjectFiles)>,
    track_reused: bool,
    reused: BTreeSet<Tuple>,
    incomplete: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ProjectFiles {
    workspace: Option<String>,
    paths: BTreeSet<PathBuf>,
    /// Those of `paths` that belong to the project and not to its workspace.
    own_paths: BTreeSet<PathBuf>,
    present: bool,
    read_failed: bool,
    // An invalid read is not evidence of a deletion. Keep the last complete
    // set of file digests until the paths can be read again.
    layers: Option<BTreeMap<String, LayerDigest>>,
    error: Option<ConfigFileError>,
    problem: Option<ConfigViewProblem>,
    /// What of the project's file isn't used.
    left_out: Vec<ConfigSettingNote>,
    user_basis: Option<Digest>,
}

/// The approved project files of a store at this base revision and newest
/// generation.
struct KnownApprovedFiles {
    version: (u64, u64),
    files: Arc<ApprovedProjectFiles>,
}

/// The approved files of projects and workspaces by module and path.
pub(in crate::config_gate::runtime) type ApprovedProjectFiles =
    BTreeMap<(String, PathBuf), LayerDigest>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::config_gate::runtime) struct LayerDigest {
    raw: Digest,
    parsed: Option<Digest>,
}

impl LayerDigest {
    fn new(bytes: &[u8]) -> Self {
        Self {
            raw: subc_config::raw_digest(bytes),
            parsed: parse_layer(bytes)
                .ok()
                .and_then(|value| subc_config::digest(subc_config::PURPOSE_SNAPSHOT, &value).ok()),
        }
    }

    pub(in crate::config_gate::runtime) fn raw(&self) -> &Digest {
        &self.raw
    }

    /// No file is the same as a file without any setting.
    pub(in crate::config_gate::runtime) fn of(bytes: Option<&[u8]>) -> Self {
        Self::new(bytes.unwrap_or(b"{}"))
    }

    /// Whether both have the same settings, whatever their layout and remarks.
    pub(in crate::config_gate::runtime) fn says_the_same(&self, other: &Self) -> bool {
        self.raw == other.raw || (self.parsed.is_some() && self.parsed == other.parsed)
    }
}

impl RuntimeOwner {
    pub(crate) fn begin_project_settings_watch(&self) -> impl Drop + use<> {
        let watches = self.settings_projects.watches.clone();
        watches.fetch_add(1, Ordering::Relaxed);
        ProjectSettingsWatch(watches)
    }

    pub(in crate::config_gate::runtime) fn capture_polled_settings(
        &self,
        declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
    ) -> Result<Arc<SettingsCapture>> {
        let slot = usize::from(declarations.contains_key(DAEMON_SETTINGS_MODULE));
        self.capture_polled_settings_slot(declarations, slot)
            .map(|(capture, _)| capture)
    }

    fn capture_polled_settings_slot(
        &self,
        declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
        slot: usize,
    ) -> Result<ProjectUserCapture> {
        let mut caches = self.settings_projects.users.lock().map_err(|_| {
            GateError::new(
                "config_unavailable",
                "user settings observations are unavailable",
            )
        })?;
        let users = &mut caches[slot];
        if let Some(users) = users.as_ref().filter(|users| {
            same_declarations(&users.declarations, &declarations)
                && users.carried == self.capturer.fleet.carried()
                && !users.capture.configuration.daemon_uses_script()
                && users.versions.iter().all(|(path, version)| {
                    version
                        .as_ref()
                        .is_some_and(|version| version.matches(path))
                })
        }) {
            return Ok((users.capture.clone(), users.project.clone()));
        }
        let mut versions = BTreeMap::new();
        let carried = self.capturer.fleet.carried();
        let mut capture = self
            .capturer
            .capture_settings_files(&declarations, |path| {
                #[cfg(test)]
                self.settings_projects
                    .reads
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (file, version) = ReadVersion::observe(path, || CapturedFile::open(path));
                versions.insert(path.to_owned(), file.as_ref().ok().and(version));
                file
            })?;
        drop(capture.configuration.take_handles());
        let capture = Arc::new(capture);
        let mut schemas = self.settings_projects.schemas.lock().unwrap();
        let mut project = BTreeMap::new();
        for (module, declaration) in declarations.iter() {
            let user = capture.configuration.modules.get(module);
            let schema = user.map(|user| {
                let kept = carried.get(module).map(|(_, kept)| kept);
                let digest = subc_config::raw_digest(
                    &serde_json::to_vec(&(&declaration.schema, kept)).expect("schema is JSON"),
                );
                if schemas.len() == 128 && !schemas.contains_key(&digest) {
                    schemas.pop_first();
                }
                schemas
                    .entry(digest)
                    .or_insert_with(|| Arc::new(ProjectLayerSchema::new(user.schema.clone())))
                    .clone()
            });
            let digest = project_user_digest(&capture, module, declaration);
            project.insert(module.clone(), ProjectUser { digest, schema });
        }
        let project = Arc::new(project);
        *users = Some(CachedUsers {
            declarations,
            carried,
            versions,
            capture: capture.clone(),
            project: project.clone(),
        });
        Ok((capture, project))
    }

    #[cfg(test)]
    pub(crate) async fn declared_view_problems(
        self: &Arc<Self>,
        module: String,
        declaration: ConfigDeclareRequest,
    ) -> ConfigViewProblems {
        let (problems, scan) = self
            .declared_view_problems_local(module.clone(), declaration)
            .await;
        match scan {
            Some(scan) => {
                self.scan_declared_view_problems(&module, problems, scan, None)
                    .await
            }
            None => problems,
        }
    }

    pub(crate) async fn declared_view_problems_local(
        self: &Arc<Self>,
        module: String,
        declaration: ConfigDeclareRequest,
    ) -> (ConfigViewProblems, Option<DeclaredProjectScan>) {
        let declarations = Arc::new(BTreeMap::from([(module.clone(), declaration.clone())]));
        let basis = self
            .on_blocking({
                let module = module.clone();
                let declarations = declarations.clone();
                move |owner| {
                    let incarnation = {
                        let state = owner.lock()?;
                        let (_, body) = state.store.loaded_admission_state();
                        if body.stamped {
                            return Ok((
                                owner.approved_view_problems(body, &module, &declaration),
                                None,
                            ));
                        }
                        state.authority_incarnation.clone()
                    };
                    let (settings, users) = owner.capture_polled_settings_slot(declarations, 2)?;
                    let problems = settings.view_problems.get(&module).cloned();
                    let mut result = ConfigViewProblems::default();
                    result.view_problems.extend(problems);
                    Ok((result, Some((incarnation, settings, users))))
                }
            })
            .await;
        let (mut problems, basis) = match basis {
            Ok(basis) => basis,
            Err(error) => {
                let mut problems = ConfigViewProblems::default();
                problems.view_problems.push(error.view_problem(None));
                problems.project_scan_incomplete = self.project_settings_enabled();
                return (problems, None);
            }
        };
        let Some((incarnation, settings, users)) =
            basis.filter(|_| self.project_settings_enabled())
        else {
            return (problems, None);
        };
        problems.project_scan_incomplete = true;
        (
            problems,
            Some(DeclaredProjectScan {
                incarnation,
                declarations,
                users: (settings, users),
            }),
        )
    }

    pub(crate) async fn scan_declared_view_problems(
        self: &Arc<Self>,
        module: &str,
        mut problems: ConfigViewProblems,
        basis: DeclaredProjectScan,
        registration: Option<Arc<ProjectWorkRegistration>>,
    ) -> ConfigViewProblems {
        let DeclaredProjectScan {
            incarnation,
            declarations,
            users,
        } = basis;
        let mut scan = ProjectFileScan {
            track_reused: true,
            ..Default::default()
        };
        let mut previous_rows = Arc::default();
        let deadline = tokio::time::Instant::now() + STATUS_PROJECT_SCAN_BUDGET;
        let Ok(_refresh) =
            tokio::time::timeout_at(deadline, self.settings_projects.refresh.lock()).await
        else {
            return problems;
        };
        let previous = self
            .settings_projects
            .cached
            .lock()
            .unwrap()
            .as_ref()
            .filter(|snapshot| Arc::ptr_eq(&snapshot.incarnation, &incarnation))
            .map(|snapshot| {
                previous_rows = snapshot.rows.clone();
                snapshot.fingerprints.clone()
            })
            .unwrap_or_default();
        let result = tokio::time::timeout_at(
            deadline,
            self.scan_project_settings(&declarations, users, None, previous, &mut scan),
        )
        .await;
        problems.project_scan_incomplete = !matches!(result, Ok(Ok(()))) || scan.incomplete;
        for project in &scan.registered {
            let tuple = key(module, project);
            let files = scan.files.get(&tuple).map(|(_, files)| files).or_else(|| {
                scan.reused
                    .contains(&tuple)
                    .then(|| previous_rows.get(&tuple))
                    .flatten()
            });
            if let Some(problem) = files.and_then(|files| files.problem.clone()) {
                super::super::view_problems::retain_problem(&mut problems, problem);
            }
        }
        // A replacement process may declare its schema while the old process
        // is still active. Only cache results for the declaration Settings displays.
        if scan.enumerated {
            let _ = tokio::time::timeout_at(
                deadline,
                self.publish_project_settings(incarnation, declarations, scan, false, registration),
            )
            .await;
        }
        problems
    }

    pub(crate) async fn refresh_settings_projects(self: &Arc<Self>, all: bool) -> Result<()> {
        self.refresh_settings_projects_inner(all, true).await
    }

    pub(crate) async fn refresh_project_watch_initial(self: &Arc<Self>) -> Result<()> {
        // A preceding user-only watch may have scanned just before a project
        // file was created. An initial project resync needs its own observation.
        self.refresh_settings_projects_inner(true, false).await
    }

    pub(in crate::config_gate::runtime) async fn refresh_settings_projects_inner(
        self: &Arc<Self>,
        all: bool,
        coalesce: bool,
    ) -> Result<()> {
        let request_time = tokio::time::Instant::now();
        let mut refresh = if all {
            tokio::time::timeout(
                STATUS_PROJECT_SCAN_BUDGET,
                self.settings_projects.refresh.lock(),
            )
            .await
            .map_err(|_| {
                GateError::new(
                    "config_unavailable",
                    "project settings refresh is still running",
                )
            })?
        } else {
            self.settings_projects.refresh.lock().await
        };
        let all = all || self.settings_projects.watches.load(Ordering::Relaxed) != 0;
        let started = tokio::time::Instant::now();
        let recent = |instant: tokio::time::Instant| {
            request_time.saturating_duration_since(instant) < unstamped::USER_FILE_POLL_INTERVAL
        };
        if coalesce
            && (refresh.full.is_some_and(recent) || (!all && refresh.partial.is_some_and(recent)))
        {
            return Ok(());
        }
        let snapshot = self.polled_snapshot()?;
        let view = &snapshot.projection;
        if !all && view.project_tuples.is_empty() {
            return Ok(());
        }
        let incarnation = view.authority_incarnation.clone();
        let declarations = view.all_declarations.clone();
        let previous = self
            .settings_projects
            .cached
            .lock()
            .unwrap()
            .as_ref()
            .filter(|snapshot| Arc::ptr_eq(&snapshot.incarnation, &incarnation))
            .map(|snapshot| snapshot.fingerprints.clone())
            .unwrap_or_default();
        let (settings, users) = self
            .on_blocking({
                let declarations = Arc::clone(&declarations);
                move |owner| {
                    let slot = usize::from(declarations.contains_key(DAEMON_SETTINGS_MODULE));
                    owner.capture_polled_settings_slot(declarations, slot)
                }
            })
            .await?;
        let mut scan = ProjectFileScan::default();
        let scan_pass = self.scan_project_settings(
            &declarations,
            (settings, users),
            (!all).then_some(&view.project_tuples),
            previous,
            &mut scan,
        );
        if all {
            match tokio::time::timeout(STATUS_PROJECT_SCAN_BUDGET, scan_pass).await {
                Ok(result) => result?,
                Err(_) => scan.incomplete = true,
            }
        } else {
            scan_pass.await?;
        }
        self.publish_project_settings(incarnation, declarations, scan, all, None)
            .await?;
        if all {
            refresh.full = Some(started);
        } else {
            refresh.partial = Some(started);
        }
        Ok(())
    }

    async fn scan_project_settings(
        self: &Arc<Self>,
        declarations: &BTreeMap<String, ConfigDeclareRequest>,
        users: ProjectUserCapture,
        only: Option<&BTreeSet<Tuple>>,
        previous: Arc<BTreeMap<Tuple, ProjectFingerprint>>,
        scan: &mut ProjectFileScan,
    ) -> Result<()> {
        let registry = &self.capturer.projects;
        if !registry.provider_configured() {
            // Without a module that knows projects there are none to check.
            scan.enumerated = true;
            return Ok(());
        }
        let reply = registry.enumerate_for_poll().await?;
        let pool = registry.root_io().ok_or_else(|| {
            GateError::new("config_unavailable", "registry capture worker stopped")
        })?;
        scan.registered = reply
            .projects
            .iter()
            .map(|project| project.project_id.clone())
            .collect();
        scan.enumerated = true;
        let requests = declarations
            .keys()
            .flat_map(|module| {
                scan.registered
                    .iter()
                    .map(move |project| (module.clone(), project.clone()))
            })
            .filter(|(module, project)| {
                only.is_none_or(|tuples| tuples.contains(&key(module, project)))
            })
            .collect::<Vec<_>>();
        let expected = requests.len();
        let mut capture =
            LiveProjectCapture::new(pool, &reply, requests, self.live_settings_layers.clone());
        let mut seen = 0;
        while let Some(((module, project), revision)) = capture.next().await {
            seen += 1;
            let tuple = key(&module, &project);
            let user = users.1.get(&module).map(|user| &user.digest);
            if previous.get(&tuple).is_some_and(|before| {
                before.user.as_ref() == user
                    && revision.as_ref().is_ok_and(|revision| {
                        revision.matches_live_input(&project, &before.project)
                    })
            }) {
                if scan.track_reused {
                    scan.reused.insert(tuple);
                }
                continue;
            }
            let fingerprint = revision.as_ref().ok().and_then(|revision| {
                Some(ProjectFingerprint {
                    project: revision.live_input_version(&project)?,
                    user: user.cloned(),
                })
            });
            let users = users.clone();
            let observed = self
                .on_blocking(move |_owner| {
                    #[cfg(test)]
                    _owner
                        .settings_projects
                        .parses
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut files = observe_project_files(
                        &module,
                        &project,
                        revision,
                        users
                            .0
                            .configuration
                            .modules
                            .get(&module)
                            .zip(users.1.get(&module).and_then(|user| user.schema.as_deref())),
                        users.0.file_errors.get(&module),
                        users.0.view_problems.get(&module),
                    );
                    files.user_basis = users.1.get(&module).map(|user| user.digest.clone());
                    Ok(files)
                })
                .await?;
            scan.incomplete |= observed.read_unavailable();
            scan.files.insert(tuple, (fingerprint, observed));
        }
        // A busy root may be skipped rather than replacing a watch's last row.
        scan.incomplete |= seen != expected;
        Ok(())
    }

    async fn publish_project_settings(
        self: &Arc<Self>,
        incarnation: Arc<()>,
        declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
        scan: ProjectFileScan,
        all: bool,
        registration: Option<Arc<ProjectWorkRegistration>>,
    ) -> Result<()> {
        self.on_blocking(move |owner| {
            let published = owner.polled_snapshot()?;
            if !Arc::ptr_eq(&published.projection.authority_incarnation, &incarnation) {
                return Ok(());
            }
            // A declaration's scan can outlive blocking I/O cancellation. Do
            // not publish it after that connection's declaration is retired.
            let _session = if let Some(registration) = registration {
                if !registration.is_current() {
                    return Ok(());
                }
                let state = owner.lock()?;
                if registration.is_cancelled()
                    || !Arc::ptr_eq(&state.authority_incarnation, &incarnation)
                    || !state
                        .declarations
                        .get(&registration.connection)
                        .is_some_and(|(module, request)| {
                            declarations.get(module) == Some(&**request)
                        })
                {
                    return Ok(());
                }
                Some(state)
            } else {
                None
            };
            // If a declaration changed during the capture, retry with its new
            // schema on the next tick rather than publishing obsolete errors.
            let current = published.projection.all_declarations.clone();
            let same = same_declarations(&current, &declarations);
            let mut cached = owner.settings_projects.cached.lock().map_err(|_| {
                GateError::new(
                    "config_unavailable",
                    "project settings observations are unavailable",
                )
            })?;
            let mut changed = cached
                .as_ref()
                .is_some_and(|snapshot| !Arc::ptr_eq(&snapshot.incarnation, &incarnation));
            if changed {
                *cached = None;
            }
            let snapshot = cached.get_or_insert_with(|| ProjectObservationsSnapshot {
                incarnation,
                rows: Arc::default(),
                fingerprints: Arc::default(),
                full_scan_declarations: Arc::default(),
                incomplete: true,
            });
            if all {
                changed |= !same_declarations(&snapshot.full_scan_declarations, &declarations);
                snapshot.full_scan_declarations = declarations.clone();
                changed |= snapshot.incomplete != scan.incomplete;
                snapshot.incomplete = scan.incomplete;
            } else if scan.incomplete && !snapshot.incomplete {
                snapshot.incomplete = true;
                changed = true;
            }
            let keep = |tuple: &Tuple| {
                (!scan.enumerated
                    || tuple
                        .project
                        .as_ref()
                        .is_some_and(|project| scan.registered.contains(project)))
                    && current.contains_key(&tuple.module)
            };
            let rows = Arc::make_mut(&mut snapshot.rows);
            rows.retain(|tuple, _| {
                let keep = keep(tuple);
                changed |= !keep;
                keep
            });
            let fingerprints = Arc::make_mut(&mut snapshot.fingerprints);
            fingerprints.retain(|tuple, _| keep(tuple));
            for (tuple, (fingerprint, mut files)) in scan.files {
                if !same && current.get(&tuple.module) != declarations.get(&tuple.module) {
                    continue;
                }
                if let Some(fingerprint) = fingerprint {
                    fingerprints.insert(tuple.clone(), fingerprint);
                } else {
                    fingerprints.remove(&tuple);
                }
                let old = rows.entry(tuple).or_default();
                if files.layers.is_none() {
                    files.present |= old.present;
                }
                if files.error.is_some() && old.layers.is_some() {
                    files.layers.clone_from(&old.layers);
                }
                if *old != files {
                    *old = files;
                    changed = true;
                }
            }
            if changed {
                owner
                    .settings_changed
                    .send_modify(|version| *version = version.wrapping_add(1));
            }
            Ok(())
        })
        .await
    }

    pub(in crate::config_gate::runtime) async fn report_project_settings_file_errors(
        self: &Arc<Self>,
        view: &polled::Projection,
        status: &mut ConfigStatus,
    ) {
        if !self.project_settings_enabled() || view.config_declarations.is_empty() {
            return;
        }
        let result = self.refresh_settings_projects(true).await;
        let (rows, incomplete) = (|| {
            let cached = self.settings_projects.cached.lock().ok()?;
            let snapshot = cached.as_ref().filter(|snapshot| {
                Arc::ptr_eq(&snapshot.incarnation, &view.authority_incarnation)
            })?;
            Some((snapshot.rows.clone(), snapshot.incomplete))
        })()
        .unwrap_or_else(|| (Arc::default(), true));
        for (tuple, files) in rows.iter() {
            if !files.left_out.is_empty() && view.config_declarations.contains_key(&tuple.module) {
                let notes = status
                    .setting_notes
                    .entry(tuple.module.clone())
                    .or_default();
                for note in &files.left_out {
                    if note.layer != Some(Layer::User) && !notes.contains(note) {
                        notes.push(note.clone());
                    }
                }
            }
        }
        status
            .file_errors
            .extend(rows.iter().filter_map(|(tuple, files)| {
                if !(files.present || files.read_failed) || files.read_unavailable() {
                    return None;
                }
                if !view.config_declarations.contains_key(&tuple.module) {
                    return None;
                }
                let mut row =
                    ConfigStatusFileError::new(tuple.module.clone(), files.error.clone()?);
                row.project_id.clone_from(&tuple.project);
                row.workspace_id.clone_from(&files.workspace);
                Some(row)
            }));
        let reason = match result {
            Ok(()) if !incomplete => return,
            Err(error) => error.code,
            _ => "config_unavailable".into(),
        };
        status.file_errors_incomplete = Some(ConfigFileErrorsIncomplete::new(reason));
    }

    /// The approved files that the status compares projects' files with.
    pub(in crate::config_gate::runtime) fn approved_project_files(
        &self,
        body: &crate::config_store::StoreBody,
        approved: &crate::config_gate::GateSnapshot,
    ) -> Arc<ApprovedProjectFiles> {
        let mut cached = self
            .settings_projects
            .approved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let version = (body.base_revision, body.last_generation);
        if let Some(known) = cached.as_ref().filter(|known| known.version == version) {
            return known.files.clone();
        }
        let modules: BTreeSet<_> = body
            .versions
            .iter()
            .filter(|(tuple, _)| tuple.project.is_some())
            .map(|(tuple, _)| tuple.module.as_str())
            .collect();
        let files = Arc::new(
            modules
                .into_iter()
                .flat_map(|module| {
                    approved_files(body, approved, module)
                        .into_iter()
                        .filter_map(move |(path, layer)| {
                            let bytes = layer.bytes.as_deref()?;
                            Some(((module.to_owned(), path), LayerDigest::new(bytes)))
                        })
                })
                .collect::<ApprovedProjectFiles>(),
        );
        *cached = Some(KnownApprovedFiles {
            version,
            files: files.clone(),
        });
        files
    }

    /// Projects' settings files that say something else than what was approved
    /// for them. The last scan of the projects finds them; each is then read
    /// once more, so a change that was taken back stops waiting at once.
    ///
    /// `recorded` holds files that differed when a plan last read them. Those
    /// of projects are looked at here, too, and taken out of it.
    pub(in crate::config_gate::runtime) async fn waiting_project_files(
        self: &Arc<Self>,
        view: &polled::Projection,
        recorded: &mut BTreeMap<PathBuf, subc_config::InputState>,
    ) -> Vec<ConfigWaitingProjectFile> {
        let deadline = tokio::time::Instant::now() + STATUS_PROJECT_SCAN_BUDGET;
        let mut waiting = Vec::new();
        for (file, root, approved) in self.changed_project_files(view, recorded) {
            let path = PathBuf::from(&file.path);
            let read = move || {
                CapturedFile::open(&path)
                    .ok()
                    .map(|file| LayerDigest::of(file.bytes.as_deref()))
            };
            let now = match self.capturer.projects.root_io() {
                Some(pool) => match pool.submit(root, read) {
                    Ok(job) => tokio::time::timeout_at(deadline, job.wait())
                        .await
                        .ok()
                        .and_then(std::result::Result::ok)
                        .flatten(),
                    Err(_) => None,
                },
                None => self.on_blocking(move |_| Ok(read())).await.ok().flatten(),
            };
            // A file that can't be read now is as the scan saw it.
            if now.is_none_or(|now| !now.says_the_same(&approved)) {
                waiting.push(file);
            }
        }
        waiting.sort();
        waiting
    }

    /// Such files as the last scan or `recorded` saw them, each with its root
    /// and what was approved for it.
    fn changed_project_files(
        &self,
        view: &polled::Projection,
        recorded: &mut BTreeMap<PathBuf, subc_config::InputState>,
    ) -> Vec<(ConfigWaitingProjectFile, PathBuf, LayerDigest)> {
        let rows = self
            .settings_projects
            .cached
            .lock()
            .ok()
            .and_then(|cached| {
                cached
                    .as_ref()
                    .filter(|snapshot| {
                        Arc::ptr_eq(&snapshot.incarnation, &view.authority_incarnation)
                    })
                    .map(|snapshot| snapshot.rows.clone())
            })
            .unwrap_or_default();
        let empty = LayerDigest::of(None);
        let mut changed = Vec::new();
        for (tuple, files) in rows.iter() {
            // A file with an error of its own is in `file_errors`.
            let (Some(project), Some(layers), None) = (&tuple.project, &files.layers, &files.error)
            else {
                continue;
            };
            if !view.config_declarations.contains_key(&tuple.module) {
                continue;
            }
            for path in &files.own_paths {
                // `<root>/.cortexkit/<module>.jsonc`
                let (Some(name), Some(root)) = (
                    path.to_str(),
                    path.parent().and_then(std::path::Path::parent),
                ) else {
                    continue;
                };
                let approved = view
                    .approved_project_files
                    .get(&(tuple.module.clone(), path.clone()))
                    .unwrap_or(&empty);
                let recorded = recorded.remove(path).is_some();
                if !view.unwritten_project_files.contains(path)
                    && (recorded || !layers.get(name).unwrap_or(&empty).says_the_same(approved))
                {
                    changed.push((
                        ConfigWaitingProjectFile::new(tuple.module.clone(), project.clone(), name),
                        root.to_path_buf(),
                        approved.clone(),
                    ));
                }
            }
        }
        changed
    }

    fn project_settings_observations(
        &self,
        state: &OwnerState,
    ) -> Result<Arc<BTreeMap<Tuple, ProjectFiles>>> {
        let cached = self.settings_projects.cached.lock().map_err(|_| {
            GateError::new(
                "config_unavailable",
                "project settings observations are unavailable",
            )
        })?;
        Ok(cached
            .as_ref()
            .filter(|snapshot| Arc::ptr_eq(&snapshot.incarnation, &state.authority_incarnation))
            .map(|snapshot| snapshot.rows.clone())
            .unwrap_or_default())
    }

    fn project_settings_file_error(
        &self,
        state: &OwnerState,
        tuple: &Tuple,
    ) -> Result<Option<ConfigFileError>> {
        Ok(self
            .project_settings_observations(state)?
            .get(tuple)
            .and_then(|files| files.error.clone()))
    }
}

impl ProjectFiles {
    fn read_unavailable(&self) -> bool {
        self.read_failed
            && self
                .error
                .as_ref()
                .is_some_and(|error| error.code == "config_unavailable")
    }
}

fn observe_project_files(
    module: &str,
    project: &str,
    revision: Result<RegistryRevision>,
    user: Option<(&CapturedModule, &ProjectLayerSchema)>,
    user_error: Option<&ConfigFileError>,
    user_problem: Option<&ConfigViewProblem>,
) -> ProjectFiles {
    let mut files = ProjectFiles::default();
    let result: Result<()> = (|| {
        let revision = revision?;
        let entry = revision.project(project)?;
        files.workspace.clone_from(&entry.workspace_id);
        files.paths = entry
            .roots()
            .map(|root| layer_path(&root.path, module))
            .collect();
        files.own_paths = entry
            .project_roots
            .iter()
            .map(|root| layer_path(&root.path, module))
            .collect();
        let layers = read_layers(module, project, &revision)?;
        files.present = !layers.is_empty();
        let user_layer =
            user.and_then(|(user, _)| crate::config_gate::fleet::layers::user_layer(&user.view));
        files.layers = Some(
            user_layer
                .into_iter()
                .chain(&layers)
                .filter_map(|layer| {
                    Some((
                        layer.path.clone()?,
                        LayerDigest::new(layer.bytes.as_deref()?),
                    ))
                })
                .collect(),
        );
        if let Some((user, schema)) = user {
            let view = unstamped_projects::live_view(module, project, schema, user, layers, None)?;
            files.left_out = schema.notes(module, &view, left_out::MOST_IN_STATUS);
        }
        Ok(())
    })();
    match result {
        Err(error) => {
            if error.code != "config_unavailable" {
                files.problem = Some(error.view_problem(Some(project.into())));
            }
            files.error = Some(error.into_settings_file_error());
        }
        Ok(()) => {
            files.error = user_error.cloned();
            files.problem = user_problem.cloned().map(|mut problem| {
                problem.scope = ConfigViewScope::Project;
                problem.project_id = Some(project.into());
                problem
            });
        }
    }
    files.read_failed = files.layers.is_none();
    files
}

impl RuntimeOwner {
    pub(super) fn live_settings_view_problems(
        &self,
        state: &OwnerState,
        module: &str,
        declaration: &ConfigDeclareRequest,
        captured: &SettingsCapture,
    ) -> ConfigViewProblems {
        let mut problems = ConfigViewProblems::default();
        problems
            .view_problems
            .extend(captured.view_problems.get(module).cloned());
        if self.project_settings_enabled() {
            let cached = self.settings_projects.cached.lock().unwrap();
            let snapshot = cached.as_ref().filter(|snapshot| {
                Arc::ptr_eq(&snapshot.incarnation, &state.authority_incarnation)
            });
            problems.project_scan_incomplete = snapshot.is_none_or(|snapshot| {
                snapshot.incomplete
                    || snapshot.full_scan_declarations.get(module) != Some(declaration)
            });
            if let Some(snapshot) = snapshot {
                let basis = project_user_digest(captured, module, declaration);
                for (tuple, files) in snapshot.rows.range(key(module, "")..) {
                    if tuple.module != module {
                        break;
                    }
                    if files.user_basis.as_ref() != Some(&basis) {
                        problems.project_scan_incomplete = true;
                    } else if let Some(problem) = files.problem.clone() {
                        super::super::view_problems::retain_problem(&mut problems, problem);
                    }
                }
            }
        }
        problems
    }

    pub(super) fn append_project_settings_rows(
        &self,
        state: &OwnerState,
        snapshot: &SettingsSnapshot,
        rereview: &BTreeMap<String, reviewed_build::Rereview>,
        user_write_back: &BTreeMap<String, String>,
        rows: &mut Vec<ConfigModule>,
    ) -> Result<()> {
        let (_, body) = state.store.loaded_admission_state();
        let observations = self.project_settings_observations(state)?;
        let mut tuples: BTreeSet<_> = observations.keys().cloned().collect();
        if snapshot.stamped {
            tuples.extend(
                body.versions
                    .iter()
                    .filter_map(|(tuple, _)| tuple.project.is_some().then_some(tuple.clone())),
            );
            for plan in state
                .gate
                .plans
                .values()
                .filter(|plan| plan.edits.is_none())
            {
                tuples.extend(
                    plan.targets()?
                        .into_iter()
                        .filter(|tuple| tuple.project.is_some()),
                );
            }
        }
        let users: BTreeMap<_, _> = rows
            .iter()
            .map(|row| (row.module_id.as_str(), row))
            .collect();
        let mut projects = Vec::new();
        for tuple in tuples {
            let Some(user) = users.get(tuple.module.as_str()) else {
                continue;
            };
            let Some(project) = tuple.project.as_ref() else {
                continue;
            };
            let files = observations.get(&tuple);
            let workspace_id = if snapshot.stamped {
                let Some(workspace) = body
                    .registry_membership
                    .as_ref()
                    .and_then(|list| list.projects.get(project))
                else {
                    continue;
                };
                workspace.clone()
            } else {
                files.and_then(|files| files.workspace.clone())
            };
            let entry = snapshot
                .stamped
                .then(|| approved_project(body, &tuple))
                .flatten();
            let plan = pending_plan(state, &tuple);
            if entry.is_none()
                && plan.is_none()
                && !files.is_some_and(|files| files.present || files.read_failed)
            {
                continue;
            }
            let versions = body.project_versions(&tuple);
            let failed = entry.is_some_and(|entry| {
                entry
                    .project_outcomes
                    .get(&tuple.module)
                    .and_then(|outcomes| outcomes.get(project))
                    .is_some_and(|outcome| outcome.state == ProjectDeliveryState::Failed)
            });
            let user_behind = entry.and_then(|entry| entry.project_basis(&tuple))
                == user.approved_generation
                && user_write_back.contains_key(&tuple.module);
            let behind = snapshot.stamped
                && (user_behind
                    || body.project_write_back.iter().any(|(path, intent)| {
                        intent.target.module == tuple.module
                            && (files.is_some_and(|files| files.paths.contains(path))
                                || entry
                                    .and_then(|entry| project_view(entry, &tuple))
                                    .is_some_and(|view| {
                                        view.layers.iter().any(|layer| {
                                            layer.path.as_deref().is_some_and(|name| {
                                                std::path::Path::new(name) == path
                                            })
                                        })
                                    }))
                    }));
            let (proposal, formatting) = if snapshot.stamped {
                let approved = match entry {
                    Some(entry) => project_view(entry, &tuple),
                    // Nothing was approved for the project alone, so it has
                    // the settings that count everywhere.
                    None => approved_entry(body, &tuple.module)
                        .and_then(|entry| entry.delivery.as_ref())
                        .and_then(|delivery| delivery.modules.get(&tuple.module)),
                };
                file_drift(files, approved)
            } else {
                (false, false)
            };
            let declaration_pending = declaration_pending(
                state,
                &tuple,
                entry.and_then(|entry| entry.delivery.as_ref()?.declarations.get(&tuple.module)),
                snapshot.declarations.get(&tuple.module),
            );
            let mut row = (*user).clone();
            // The module row already aggregates problems across scopes.
            row.problems = ConfigViewProblems::default();
            row.project_id = tuple.project.clone();
            row.workspace_id = workspace_id;
            row.approved_generation = if snapshot.stamped {
                entry.map(|entry| entry.generation.id)
            } else {
                Some(0)
            };
            row.active_generation = if snapshot.stamped {
                versions.and_then(|versions| versions.active)
            } else {
                Some(0)
            };
            row.file_error = files
                .and_then(|files| files.error.clone())
                .or_else(|| user.file_error.clone());
            row.pending_plan = plan;
            row.declaration_pending = declaration_pending;
            row.status = settings_status(
                row.gated,
                failed,
                rereview.contains_key(&tuple.module),
                versions.is_some_and(|versions| versions.pending.is_some()),
                behind,
                proposal || row.pending_plan.is_some(),
                formatting,
            )
            .into();
            row.status_reason = match row.status.as_str() {
                "failed_delivery" => entry
                    .map(|entry| format!("Generation {} failed delivery.", entry.generation.id)),
                "needs_rereview" => {
                    Some("The admitted program awaits configuration review.".into())
                }
                "write_back_behind" => {
                    Some("At least one settings file has not been written back.".into())
                }
                _ => None,
            };
            projects.push(row);
        }
        rows.extend(projects);
        rows.sort_by(|a, b| (&a.module_id, &a.project_id).cmp(&(&b.module_id, &b.project_id)));
        Ok(())
    }
}

fn file_drift(files: Option<&ProjectFiles>, approved: Option<&ConfigView>) -> (bool, bool) {
    let Some(observed) = files.and_then(|files| files.layers.as_ref()) else {
        return (false, false);
    };
    let approved: BTreeMap<_, _> = approved
        .into_iter()
        .flat_map(|view| &view.layers)
        .filter_map(|layer| {
            Some((
                layer.path.as_ref()?,
                (layer.digest.as_ref()?, layer.bytes.as_deref()?),
            ))
        })
        .collect();
    let empty = LayerDigest::of(None);
    let mut formatting = false;
    let paths: BTreeSet<_> = approved.keys().copied().chain(observed.keys()).collect();
    for path in paths {
        let (before, now) = (approved.get(path), observed.get(path));
        let same_bytes = before
            .zip(now)
            .is_some_and(|((raw, _), now)| *raw == &now.raw);
        if same_bytes {
            continue;
        }
        let was = LayerDigest::of(before.map(|(_, bytes)| *bytes));
        if !now.unwrap_or(&empty).says_the_same(&was) {
            return (true, false);
        }
        // A file without any setting that came or went isn't a change of the
        // layout of an approved file.
        formatting |= before.is_some() && now.is_some();
    }
    (false, formatting)
}
