//! Projects' own settings files that wait because a Fonso changed them.
//!
//! A change from a commit, another branch or an editor waits, too, but nobody is
//! asked about it. So this looks only at files that a note or a row names, and
//! the other files of all projects cost nothing here.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::project_carry::WantedFiles;
use super::settings::projects::LayerDigest;
use super::settings_observation::SettingsFiles;
use super::*;
use crate::config_gate::{
    capture::CapturedFile,
    edit_notes::FileBytes,
    project_changes::{Asked, ProjectChanges},
    project_registry::{layer_path, project_root_paths, RegistryScope},
};
use crate::config_store::ProjectFileApproval;

/// How long the folders of all projects may take when a card is made.
const LOOK_AT_FOLDERS: Duration = Duration::from_secs(10);
/// Its settings decide who may approve, so they get no card.
const NEVER_ON_A_CARD: &str = "callosum";

/// The files of one project that a card is due for.
#[derive(Default)]
pub(crate) struct ProjectCardFiles {
    pub(crate) files: SettingsFiles,
    /// What each file holds, and `None` for one that was removed.
    pub(crate) contents: BTreeMap<ProjectFile, Option<Digest>>,
}

/// A file that a note or a row is about.
struct Candidate {
    path: PathBuf,
    project: String,
    module: String,
}

/// The digest of a file's bytes, and of what it says.
fn contents_of(path: &Path) -> Result<(FileBytes, LayerDigest)> {
    let bytes = CapturedFile::open(path)?.bytes;
    Ok((
        bytes.as_deref().map(subc_config::raw_digest),
        LayerDigest::of(bytes.as_deref()),
    ))
}

impl RuntimeOwner {
    pub(super) fn with_project_changes<T>(&self, work: impl FnOnce(&mut ProjectChanges) -> T) -> T {
        let mut changes = self
            .project_changes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changes =
            changes.get_or_insert_with(|| ProjectChanges::read(&self.settings_recovery_data));
        let result = work(changes);
        changes.save();
        result
    }

    /// Whether `path` is the settings file of one of `modules` in the folder of an
    /// accepted project.
    pub(super) fn is_a_projects_file(
        roots: &BTreeMap<PathBuf, String>,
        modules: &BTreeSet<String>,
        path: &Path,
    ) -> bool {
        candidate(roots, modules, path).is_some()
    }

    /// Forget what only a running service knows about who changed a file.
    #[cfg(all(test, unix))]
    pub(crate) fn forget_memory_of_edits_for_test(&self) {
        self.edit_notes().clear();
        *self.project_changes.lock().unwrap() = None;
    }

    /// Two scans within one poll interval count as one.
    #[cfg(all(test, unix))]
    pub(crate) async fn forget_project_scans_for_test(&self) {
        self.reset_settings_project_poll().await;
    }

    /// The person said no to what the plan's files hold.
    pub(super) fn keep_approved_project_files(
        &self,
        plan: &super::super::PendingPlan,
        project: &str,
    ) {
        self.with_project_changes(|changes| {
            for file in &plan.project_files {
                if let ProjectFileApproval::Adopt {
                    target,
                    observed_digest,
                } = file
                {
                    changes.keep(project, &target.module, observed_digest);
                }
            }
        });
    }

    /// By project, the files that a person has to be asked about now, with the
    /// store revision that they were compared with. `None` while Settings
    /// protection is off.
    pub(crate) async fn project_card_files(
        self: &Arc<Self>,
    ) -> Result<Option<(u64, BTreeMap<String, ProjectCardFiles>)>> {
        let noted = self.edit_notes().files();
        let rows = self
            .on_blocking(|owner| Ok(owner.with_project_changes(|changes| changes.rows().to_vec())))
            .await?;
        if !self.project_capture_enabled || (noted.is_empty() && rows.is_empty()) {
            let base = self.stamped_settings_base();
            return Ok(base.map(|base| (base, BTreeMap::new())));
        }
        let (watched, off) = self
            .on_blocking(|owner| {
                let state = owner.lock()?;
                let off = state.store.loaded_admission_state().0 == StoreState::Unstamped;
                Ok((owner.watched_modules(&state)?, off))
            })
            .await?;
        let Some((base, mut modules, declared)) = watched else {
            if off {
                // What the person said was about files that didn't count.
                self.on_blocking(|owner| {
                    owner.with_project_changes(|changes| changes.forget(|_| true));
                    Ok(())
                })
                .await?;
            }
            return Ok(None);
        };
        modules.remove(NEVER_ON_A_CARD);
        let reply = self.capturer.projects.enumerate_for_poll().await?;
        let roots = project_root_paths(&reply);
        let mut candidates: BTreeMap<PathBuf, Candidate> = noted
            .iter()
            .filter_map(|path| candidate(&roots, &modules, path))
            .map(|candidate| (candidate.path.clone(), candidate))
            .collect();
        for row in rows.iter().filter(|row| modules.contains(&row.module_id)) {
            for (root, _) in roots.iter().filter(|(_, id)| **id == row.project_id) {
                let path = layer_path(root, &row.module_id);
                candidates.entry(path.clone()).or_insert(Candidate {
                    path,
                    project: row.project_id.clone(),
                    module: row.module_id.clone(),
                });
            }
        }
        let known: BTreeSet<String> = reply
            .projects
            .iter()
            .map(|project| project.project_id.clone())
            .collect();
        let mut by_root = BTreeMap::<PathBuf, Vec<PathBuf>>::new();
        for path in candidates.keys() {
            if let Some(root) = path.parent().and_then(Path::parent) {
                by_root.entry(root.into()).or_default().push(path.clone());
            }
        }
        let (looks, _) = self
            .in_folders(by_root, |paths| {
                paths
                    .into_iter()
                    .map(|path| (contents_of(&path), path))
                    .collect::<Vec<_>>()
            })
            .await?;
        let mut read: BTreeMap<PathBuf, Result<(FileBytes, LayerDigest)>> = looks
            .into_iter()
            .flatten()
            .map(|(contents, path)| (path, contents))
            .collect();
        self.on_blocking(move |owner| {
            let view = owner.polled_snapshot()?;
            let view = &view.projection;
            if view.status.state != "stamped" || view.status.base_revision != base {
                return Err(GateError::stale());
            }
            let mut projects = BTreeMap::<String, ProjectCardFiles>::new();
            let mut names = BTreeMap::new();
            let nothing = LayerDigest::of(None);
            owner.with_project_changes(|changes| {
                changes.forget(|row| !known.contains(&row.project_id));
                let mut held = BTreeMap::<(String, String), BTreeSet<FileBytes>>::new();
                let mut unread = BTreeSet::new();
                for (path, file) in candidates {
                    let Candidate {
                        project, module, ..
                    } = file;
                    let of_the_module = (project.clone(), module.clone());
                    let contents = read
                        .remove(&path)
                        .unwrap_or_else(|| Err(GateError::capture_race()));
                    let (contents, says) = match contents {
                        Ok(read) => read,
                        Err(error) => {
                            unread.insert(of_the_module);
                            let files = projects.entry(project).or_default();
                            files.files.record_contents(path, Err(error));
                            continue;
                        }
                    };
                    held.entry(of_the_module)
                        .or_default()
                        .insert(contents.clone());
                    let approved = view
                        .approved_project_files
                        .get(&(module.clone(), path.clone()));
                    let is_approved = says.says_the_same(approved.unwrap_or(&nothing));
                    let approved = approved.map(|approved| approved.raw().clone());
                    changes.forget(|row| {
                        row.project_id == project
                            && row.module_id == module
                            && (row.contents == approved
                                || (is_approved && row.contents == contents))
                    });
                    // A file that lacks approved settings would lead to a card that
                    // asks to undo them.
                    if is_approved || view.unwritten_project_files.contains(&path) {
                        continue;
                    }
                    let notes = owner.edit_notes();
                    if notes.name(&path, &contents) {
                        let who = notes.who_changed(&path, &approved, &contents);
                        changes.due(&project, &module, &contents, &who);
                    }
                    drop(notes);
                    if changes.asked(&project, &module, &contents) != Some(Asked::Due) {
                        continue;
                    }
                    let row = changes.rows().iter().find(|row| {
                        row.project_id == project
                            && row.module_id == module
                            && row.contents == contents
                    });
                    if let Some(row) = row {
                        names.insert((path.clone(), contents.clone()), row.who());
                    }
                    let files = projects.entry(project).or_default();
                    files
                        .files
                        .record_contents(path.clone(), Ok(contents.clone()));
                    if let Some(declared) = declared.get(&module) {
                        files.files.declare(path.clone(), declared.clone());
                    }
                    files.contents.insert((module, path), contents);
                }
                // The file holds something else now that nobody noted. What a person
                // said no to can come back with another branch, so that row stays.
                changes.forget(|row| {
                    let of_the_module = (row.project_id.clone(), row.module_id.clone());
                    row.asked == Asked::Due
                        && !unread.contains(&of_the_module)
                        && held
                            .get(&of_the_module)
                            .is_some_and(|held| !held.contains(&row.contents))
                });
            });
            owner.edit_notes().remember(names);
            Ok(Some((base, projects)))
        })
        .await
    }

    /// A plan for exactly these contents of one project's files. What can't be
    /// taken is in `out` with its reason, and so are the files of `refused`.
    pub(crate) async fn prepare_project_card(
        self: &Arc<Self>,
        contents: BTreeMap<ProjectFile, Option<Digest>>,
        running: Option<BTreeSet<String>>,
        refused: BTreeMap<ProjectFile, String>,
    ) -> Result<CarryLook> {
        let mut look = CarryLook::default();
        let mut wanted = WantedFiles::new();
        for (file, digest) in contents {
            if let Some(code) = refused.get(&file) {
                look.out.insert(file, code.clone());
            } else if running
                .as_ref()
                .is_some_and(|running| !running.contains(&file.0))
            {
                look.out.insert(file, carry_reasons::NOT_RUNNING.into());
            } else {
                wanted.entry(file.0).or_default().insert(file.1, digest);
            }
        }
        if wanted.is_empty() {
            return Ok(look);
        }
        let base = self.stamped_settings_base().ok_or_else(GateError::stale)?;
        let until = Instant::now() + LOOK_AT_FOLDERS;
        let scopes = wanted
            .keys()
            .map(|module| (module.clone(), RegistryScope::all().ending_at(until)))
            .collect();
        let (_, revisions) = self.capturer.projects.capture_batch(&scopes).await?;
        self.on_blocking(move |owner| {
            let mut state = owner.lock()?;
            Self::check_authority(&mut state, false)?;
            let (store, body) = state.store.loaded_admission_state();
            if store != StoreState::Stamped || body.base_revision != base {
                return Err(GateError::stale());
            }
            owner.plan_wanted_files(&state, revisions, wanted, &mut look)?;
            Ok(look)
        })
        .await
    }
}

fn candidate(
    roots: &BTreeMap<PathBuf, String>,
    modules: &BTreeSet<String>,
    path: &Path,
) -> Option<Candidate> {
    let root = path.parent().and_then(Path::parent)?;
    let project = roots.get(root)?;
    let module = path.file_stem()?.to_str()?;
    (modules.contains(module) && layer_path(root, module) == path).then(|| Candidate {
        path: path.to_owned(),
        project: project.clone(),
        module: module.to_owned(),
    })
}
