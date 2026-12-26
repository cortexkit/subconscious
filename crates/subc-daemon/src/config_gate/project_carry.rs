//! What the settings files of projects and workspaces said when Settings
//! protection went on goes on counting.
//!
//! Without protection every settings file counts as it stands. The approval
//! that turns protection on takes over the person's own files and names no
//! file of a project, so each of them would stop counting at that moment. The
//! service therefore notes, just before that approval is published, what these
//! files hold, and approves exactly that right after it, without asking again:
//! the yes was given while these files counted. A file that holds something
//! else by then waits for its own approval, like any changed file.

use std::path::PathBuf;

use crate::config_gate::{
    approval::SwitchApproval,
    capture_plan::{approved_user, file_input, file_key},
    project_registry::{layer_path, RegistryRevision, RegistryScope, RootSettings},
};
use crate::config_store::{CommitKind, ProjectFileLayer, StoreBody};

use super::*;

/// How long turning protection on waits for the folders of all projects.
const LOOK_BEFORE_SWITCH: Duration = Duration::from_secs(5);
/// How long one later look at these folders may take.
const LOOK_AGAIN: Duration = Duration::from_secs(10);

/// A module's settings file in the folder of a project or workspace.
pub(crate) type ProjectFile = (String, PathBuf);
/// By module, files and what each has to hold to be taken.
pub(super) type WantedFiles = BTreeMap<String, BTreeMap<PathBuf, Option<Digest>>>;

pub(crate) mod reasons {
    pub(crate) const CHANGED: &str = "changed_since_switch";
    pub(crate) const NOT_REGISTERED: &str = "not_registered";
    pub(crate) const NOT_RUNNING: &str = "module_not_running";
    pub(crate) const UNREADABLE: &str = "config_unavailable";
    pub(crate) const UNDECLARED: &str = "settings_not_approved";
}

struct Noted {
    /// `None` for a file that wasn't there.
    digest: Option<Digest>,
    projects: BTreeSet<String>,
}

/// What the settings files of projects held just before the switch.
#[derive(Default)]
pub(crate) struct NotedFiles {
    files: BTreeMap<ProjectFile, Noted>,
    /// Module and project of files that couldn't be read then. Nobody knows
    /// what they held, so they are never taken.
    unread: BTreeSet<(String, String)>,
}

impl NotedFiles {
    fn note(&mut self, module: &str, revision: &RegistryRevision) {
        for (path, digest) in revision.layer_digests() {
            let projects = revision.readers(&path);
            self.files
                .insert((module.into(), path), Noted { digest, projects });
        }
        for (path, settings) in revision.root_settings() {
            if settings == RootSettings::Unknown {
                for project in revision.readers(&path) {
                    self.unread.insert((module.into(), project));
                }
            }
        }
    }

    pub(crate) fn unread(&self) -> &BTreeSet<(String, String)> {
        &self.unread
    }

    /// The projects that read `file`.
    pub(crate) fn projects_of(&self, file: &ProjectFile) -> impl Iterator<Item = &String> {
        self.files
            .get(file)
            .into_iter()
            .flat_map(|file| &file.projects)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.unread.is_empty() && self.files.values().all(|file| file.digest.is_none())
    }
}

/// One look at what still has to be taken.
#[derive(Default)]
pub(crate) struct CarryLook {
    /// The plan for `takes`. `None` when nothing can be taken now.
    pub(crate) plan: Option<PreparedPlan>,
    /// The files in the plan, and whether each is a project's own file rather
    /// than one of its workspace.
    pub(crate) takes: BTreeMap<ProjectFile, bool>,
    /// The module of every file that the plan's reviews show.
    pub(crate) modules: BTreeMap<PathBuf, String>,
    /// The files that stay out, and why.
    pub(crate) out: BTreeMap<ProjectFile, String>,
    /// The files that count as they were at the switch.
    pub(crate) settled: BTreeSet<ProjectFile>,
}

/// Whether the approval `switch` is still the last one that turned protection
/// on or off.
fn still_on_since(state: &OwnerState, switch: u64) -> bool {
    let (store, body) = state.store.loaded_admission_state();
    store == StoreState::Stamped
        && !state.recovery_exit_hold
        && body
            .generations
            .iter()
            .rev()
            .find(|(_, entry)| matches!(entry.kind, CommitKind::Stamp | CommitKind::Unstamp))
            .is_some_and(|(id, _)| *id == switch)
}

impl RuntimeOwner {
    /// Note what the settings files of all projects hold, if the plan of
    /// `attempt` turns protection on now. Never fails and never takes longer
    /// than [`LOOK_BEFORE_SWITCH`] or a little more: turning protection on
    /// doesn't depend on any project.
    pub(crate) async fn note_project_files(
        self: &std::sync::Arc<Self>,
        attempt: u64,
    ) -> Option<NotedFiles> {
        if !self.project_capture_enabled || !self.capturer.projects.provider_configured() {
            return None;
        }
        #[cfg(test)]
        if self.project_carry_test.lock().unwrap().off {
            return None;
        }
        let modules = self
            .on_blocking(move |owner| {
                let state = owner.lock()?;
                let digest = state.gate.approval_digest(attempt)?;
                let plan = &state.gate.plans[&digest];
                let switches = plan.kind == PlanKind::Stamp
                    && !plan.recovery
                    && !state.recovery_exit_hold
                    && state.store.loaded_admission_state().0 == StoreState::Unstamped;
                // Also a module that is off now: its files count once it runs.
                Ok(switches.then(|| plan.snapshot.modules()))
            })
            .await
            .ok()??;
        let until = Instant::now() + LOOK_BEFORE_SWITCH;
        #[cfg(test)]
        let until = match self.project_carry_test.lock().unwrap().look {
            Some(look) => Instant::now() + look,
            None => until,
        };
        let scopes: BTreeMap<_, _> = modules
            .into_iter()
            .filter(|module| module != crate::config_gate::daemon_settings::DAEMON_SETTINGS_MODULE)
            .map(|module| (module, RegistryScope::all().ending_at(until)))
            .collect();
        if scopes.is_empty() {
            return None;
        }
        // The folders end at `until` by themselves, so that those that answered
        // count. This end is for a list of projects that doesn't come.
        let end = until + Duration::from_millis(500);
        let batch = self.capturer.projects.capture_batch(&scopes);
        let refused = match tokio::time::timeout_at(end.into(), batch).await {
            Ok(Ok((_, revisions))) => {
                let mut noted = NotedFiles::default();
                for (module, revision) in &revisions {
                    noted.note(module, revision);
                }
                return Some(noted).filter(|noted| !noted.is_empty());
            }
            Ok(Err(error)) => error,
            Err(_) => GateError::new("project_registry_unavailable", "it took too long"),
        };
        tracing::info!(code = %refused.code, detail = %refused.detail, "Settings protection goes on without the settings files of projects, because the list of projects is unavailable");
        None
    }

    /// Look at what of `noted` doesn't count yet, and plan what can be taken.
    /// `refused` stays out. `None` when protection went off or on again since
    /// the approval `switch`.
    pub(crate) async fn prepare_project_carry(
        self: &std::sync::Arc<Self>,
        switch: u64,
        noted: std::sync::Arc<NotedFiles>,
        running: Option<BTreeSet<String>>,
        refused: BTreeMap<ProjectFile, String>,
    ) -> Result<Option<CarryLook>> {
        #[cfg(test)]
        if let Some(fails) = &self.project_carry_test.lock().unwrap().fails {
            let _ = fails.send(());
            return Err(GateError::new("store_unverified", "the keychain is locked"));
        }
        let looked = noted.clone();
        let first = self
            .on_blocking(move |owner| {
                let mut state = owner.lock()?;
                if !still_on_since(&state, switch) {
                    return Ok(None);
                }
                Self::check_authority(&mut state, false)?;
                let body = state.store.body()?;
                let approved = crate::config_gate::GateSnapshot::from_store(&body.approved)?;
                let mut look = CarryLook::default();
                let mut wanted = WantedFiles::new();
                for (file, then) in &looked.files {
                    let (module, path) = file;
                    let counts = approved
                        .inputs
                        .get(&file_key(module, path))
                        .map_or(subc_config::InputState::Absent, |input| input.state.clone());
                    if counts == file_input(then.digest.clone()).state {
                        look.settled.insert(file.clone());
                    } else if let Some(code) = refused.get(file) {
                        look.out.insert(file.clone(), code.clone());
                    } else if body.project_write_back.contains_key(path) {
                        // A later approval gave this file another content.
                        look.out.insert(file.clone(), reasons::CHANGED.into());
                    } else if running
                        .as_ref()
                        .is_some_and(|running| !running.contains(module))
                    {
                        look.out.insert(file.clone(), reasons::NOT_RUNNING.into());
                    } else if !approved
                        .inputs
                        .contains_key(&super::super::InputKey::Declaration(module.clone()))
                    {
                        look.out.insert(file.clone(), reasons::UNDECLARED.into());
                    } else {
                        wanted
                            .entry(module.clone())
                            .or_default()
                            .insert(path.clone(), then.digest.clone());
                    }
                }
                Ok(Some((body.base_revision, look, wanted)))
            })
            .await?;
        let Some((base, mut look, wanted)) = first else {
            return Ok(None);
        };
        if wanted.is_empty() {
            return Ok(Some(look));
        }
        let until = Instant::now() + LOOK_AGAIN;
        let scopes = wanted
            .keys()
            .map(|module| (module.clone(), RegistryScope::all().ending_at(until)))
            .collect();
        let revisions = match self.capturer.projects.capture_batch(&scopes).await {
            Ok((_, revisions)) => revisions,
            Err(error) => {
                for (module, paths) in wanted {
                    for path in paths.into_keys() {
                        look.out.insert((module.clone(), path), error.code.clone());
                    }
                }
                return Ok(Some(look));
            }
        };
        self.on_blocking(move |owner| {
            let mut state = owner.lock()?;
            if !still_on_since(&state, switch) {
                return Ok(None);
            }
            Self::check_authority(&mut state, false)?;
            let body = state.store.loaded_admission_state().1;
            if body.base_revision != base {
                return Err(GateError::stale());
            }
            owner.plan_wanted_files(&state, revisions, wanted, &mut look)?;
            Ok(Some(look))
        })
        .await
    }

    /// Plan what of `wanted` can be taken, and say in `look` what stays out.
    /// Every file is taken only with the contents that are named for it.
    pub(super) fn plan_wanted_files(
        &self,
        state: &OwnerState,
        revisions: BTreeMap<String, RegistryRevision>,
        wanted: WantedFiles,
        look: &mut CarryLook,
    ) -> Result<()> {
        let body = state.store.loaded_admission_state().1;
        // Every other input stays as it is approved, whatever is on disk.
        let nobody = BTreeSet::new();
        let (candidate, ..) = self.capture_settings_users(state, Some(&nobody), None)?;
        let approved = crate::config_gate::GateSnapshot::from_store(&body.approved)?;
        let mut plan = CapturePlan::default();
        for (module, paths) in wanted {
            let Some(revision) = revisions.get(&module) else {
                return Err(capture_plan::changed());
            };
            let Some(captured) = candidate.modules.get(&module) else {
                for path in paths.into_keys() {
                    let file = (module.clone(), path);
                    look.out.insert(file, reasons::UNDECLARED.into());
                }
                continue;
            };
            let digests = revision.layer_digests();
            let mut unregistered: BTreeSet<_> = paths.keys().cloned().collect();
            for project in &revision.projects {
                for root in project.roots() {
                    unregistered.remove(&layer_path(&root.path, &module));
                }
            }
            let mut takes = BTreeSet::new();
            for (path, then) in paths {
                let file = (module.clone(), path);
                let code = match digests.get(&file.1) {
                    Some(now) if *now == then => {
                        takes.insert(file.1);
                        continue;
                    }
                    Some(_) => reasons::CHANGED,
                    None if unregistered.contains(&file.1) => reasons::NOT_REGISTERED,
                    None => reasons::UNREADABLE,
                };
                look.out.insert(file, code.into());
            }
            let files = ModuleFiles {
                body,
                approved: &approved,
                captured,
                revision,
            };
            take_module(&files, takes, &mut plan, look);
        }
        if plan.files.is_empty() {
            return Ok(());
        }
        for file in &plan.files {
            let target = file.target();
            let path = target.path().ok_or_else(capture_plan::changed)?;
            let own = matches!(target.layer, ProjectFileLayer::Project { .. });
            look.takes.insert((target.module.clone(), path), own);
        }
        for (tuple, review) in &plan.reviews {
            for path in review
                .approval
                .view
                .layers
                .iter()
                .filter_map(|layer| layer.path.as_ref())
            {
                look.modules.insert(path.into(), tuple.module.clone());
            }
        }
        look.plan = Some(self.plan_of_files(body, candidate, nobody, plan)?);
        Ok(())
    }

    /// Reserve the approval of a carry's plan. It is the one that turned
    /// protection on, so nobody is asked. No control request leads here.
    pub(crate) fn begin_project_carry(
        &self,
        digest: &Digest,
        switch: u64,
        facts: &ApprovalFacts,
        request: &ApprovalRequest,
    ) -> Result<ApplyChallenge> {
        let witness = self.recheck_settings_file_witness(digest)?;
        let mut state = self.lock()?;
        request.ensure_live()?;
        if !still_on_since(&state, switch) {
            return Err(capture_plan::changed());
        }
        Self::check_authority(&mut state, false)?;
        let entry = &state.store.body()?.generations[&switch];
        let approval = SwitchApproval {
            channel: entry.generation.approval_channel,
            presence_skipped: entry.generation.presence_skipped.clone(),
            approval_id: entry.approval_id.clone(),
        };
        let plan = state
            .gate
            .plans
            .get(digest)
            .filter(|plan| plan.settings_file_witness == witness)
            .ok_or_else(capture_plan::changed)?;
        let projects = plan
            .project_capture
            .as_ref()
            .ok_or_else(capture_plan::changed)?;
        let witnesses = projects.witnesses.inputs.clone();
        let (mut current, ..) =
            self.capture_settings_users(&state, Some(&BTreeSet::new()), None)?;
        current.diagnostic.inputs.extend(witnesses);
        let OwnerState { gate, store, .. } = &mut *state;
        let challenge =
            gate.begin_project_carry(digest, store, &current.diagnostic, facts, approval)?;
        state.reviewed(digest, Instant::now());
        Ok(challenge)
    }

    /// Forget a carry's plan that can't be approved.
    pub(crate) fn drop_project_carry(&self, digest: &Digest) -> Result<()> {
        let mut state = self.lock()?;
        Self::discard_settings_plan(&mut state, digest);
        Ok(())
    }
}

/// Reviews what is approved for one module together with some of its files.
struct ModuleFiles<'a> {
    body: &'a StoreBody,
    approved: &'a crate::config_gate::GateSnapshot,
    captured: &'a crate::config_gate::capture::CapturedModule,
    revision: &'a RegistryRevision,
}

impl ModuleFiles<'_> {
    /// A plan of the module for `takes` alone, the files that are left of them,
    /// and the projects that can't be read.
    fn plan(&self, takes: &BTreeSet<PathBuf>) -> Result<(CapturePlan, BTreeSet<PathBuf>)> {
        let module = &self.revision.module;
        let mut plan = CapturePlan::default();
        let roots = ModuleRoots::only(
            self.revision.clone(),
            self.approved,
            takes,
            &mut plan.skipped,
        )?;
        let left = roots.takes().cloned().collect();
        let authority = roots.review(
            self.body,
            self.approved,
            approved_user(self.body, module),
            self.captured,
            &mut plan.witnesses,
            &mut plan.reviews,
            &mut plan.files,
            &mut plan.refusals,
        )?;
        if let Some(authority) = authority {
            plan.context.authority.insert(module.clone(), authority);
        }
        Ok((plan, left))
    }

    /// The files that `project` reads: its own, or that of its workspace.
    fn paths_of(&self, project: &str, own: bool) -> BTreeSet<PathBuf> {
        let project = self.revision.project(project).ok();
        let roots = project.into_iter().flat_map(|project| {
            let own_roots = own.then_some(&project.project_roots).into_iter().flatten();
            own_roots.chain(project.workspace_root.iter().filter(|_| !own))
        });
        roots
            .map(|root| layer_path(&root.path, &self.revision.module))
            .collect()
    }
}

/// Add what can be taken of `takes` to `plan`. A file that is broken, or that
/// can't be combined with the others, stays out.
fn take_module(
    files: &ModuleFiles<'_>,
    mut takes: BTreeSet<PathBuf>,
    plan: &mut CapturePlan,
    look: &mut CarryLook,
) {
    let revision = files.revision;
    let module = &revision.module;
    let file = |path: &PathBuf| (module.clone(), path.clone());
    // A broken workspace file fails every project that reads it. Found by
    // itself, it isn't mistaken for a mistake in one of their own files.
    let shared: BTreeSet<_> = revision
        .projects
        .iter()
        .flat_map(|project| files.paths_of(&project.project_id, false))
        .filter(|path| takes.contains(path))
        .collect();
    for path in shared {
        let refusal = files
            .plan(&BTreeSet::from([path.clone()]))
            .map(|(alone, _)| {
                alone
                    .refusals
                    .into_iter()
                    .next()
                    .map(|refusal| refusal.code)
            })
            .unwrap_or_else(|error| Some(error.code));
        if let Some(code) = refusal {
            takes.remove(&path);
            look.out.insert(file(&path), code);
        }
    }
    while !takes.is_empty() {
        let (mut part, left) = match files.plan(&takes) {
            Ok(tried) => tried,
            Err(error) => {
                for path in &takes {
                    look.out.insert(file(path), error.code.clone());
                }
                return;
            }
        };
        for path in takes.difference(&left) {
            // Held because a project that reads it can't be read as a whole.
            let readers = revision.readers(path);
            let code = part
                .skipped
                .iter()
                .find(|notice| {
                    let project = notice.project_id.as_ref();
                    project.is_some_and(|project| readers.contains(project))
                })
                .map_or(reasons::UNREADABLE, |notice| notice.code.as_str());
            look.out.insert(file(path), code.to_owned());
        }
        takes = left;
        if part.refusals.is_empty() {
            plan.witnesses.inputs.extend(part.witnesses.inputs);
            plan.reviews.append(&mut part.reviews);
            plan.files.append(&mut part.files);
            plan.context.authority.append(&mut part.context.authority);
            return;
        }
        // The project's own file goes first. If the project still doesn't fit
        // together, the file of its workspace stays out, too.
        let before = takes.len();
        for refusal in part.refusals {
            let project = refusal.project_id.as_deref().unwrap_or_default();
            for own in [true, false] {
                let blamed: Vec<_> = files
                    .paths_of(project, own)
                    .intersection(&takes)
                    .cloned()
                    .collect();
                for path in &blamed {
                    takes.remove(path);
                    look.out.insert(file(path), refusal.code.clone());
                }
                if !blamed.is_empty() {
                    break;
                }
            }
        }
        if takes.len() == before {
            // The refusals are about projects whose files are out already.
            for path in std::mem::take(&mut takes) {
                look.out.insert(file(&path), reasons::UNREADABLE.into());
            }
        }
    }
}

/// What a test changes about the carry.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ProjectCarryTest {
    /// Turn protection on as a service without the carry did.
    pub(crate) off: bool,
    /// Wait for this before the first look after the switch.
    pub(crate) begins: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(crate) look: Option<Duration>,
    pub(crate) pause: Option<Duration>,
    pub(crate) limit: Option<Duration>,
    /// Every look fails as with a store that can't be read, and is told here.
    pub(crate) fails: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// Told when the job begins a wait, after it has looked which modules run:
    /// until when, and whether the start of a module can end it early.
    pub(crate) waits: Option<tokio::sync::mpsc::UnboundedSender<(tokio::time::Instant, bool)>>,
    /// Gets what the log says at the end.
    pub(crate) ended: Option<tokio::sync::mpsc::UnboundedSender<CarryReport>>,
}

/// What the log says at the end of a carry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CarryReport {
    pub(crate) files: usize,
    pub(crate) projects: usize,
    /// Module, project id and reason of what stayed out.
    pub(crate) out: BTreeSet<(String, String, String)>,
}
