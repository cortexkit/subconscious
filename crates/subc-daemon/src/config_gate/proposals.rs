//! Settings changes that a module's process applies. They go into the settings
//! files as unapproved changes, and the person gets a card for them together
//! with everything else that waits.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use super::super::{
    capture::{parse_layer, CapturedFile, CONFIG_FILE_LIMIT},
    capture_plan, daemon_settings, GateError, InputKey, PendingPlan, PlanKind, Result,
};
use super::{edits, OwnerState, RuntimeOwner};
use crate::config_store::{ProjectFileApproval, ProjectFileLayer, ProjectWriteBackIntent};
use crate::control::upgrade_in_place::SettingsPermit;
use subc_config::Digest;

/// What a card holds at most. A larger change needs a review on the computer.
const CARD_MAX_CHANGES: usize = 64;

/// The settings files of a plan that a card would cover.
pub(crate) struct Proposal {
    users: BTreeSet<PathBuf>,
    workspaces: Vec<ProjectWriteBackIntent>,
    captured: BTreeSet<PathBuf>,
}

impl Proposal {
    /// The plan only describes changes that are in the files already.
    pub(crate) fn waits_already(&self) -> bool {
        self.users.is_empty() && self.workspaces.is_empty()
    }

    fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.users.iter().chain(&self.captured).cloned().chain(
            self.workspaces
                .iter()
                .filter_map(|intent| intent.target.path()),
        )
    }
}

/// Turning settings approval on or off, or going back to earlier settings, is
/// up to a person. Any other change can wait for a card.
///
/// A standard installation turns it on by itself, whoever runs its setup: a
/// setup without a terminal can't be told from a module's process.
fn needs_a_person(plan: &PendingPlan) -> bool {
    matches!(
        plan.kind,
        PlanKind::Stamp | PlanKind::Unstamp | PlanKind::Rollback(_)
    ) && !plan.is_standard()
}

/// Edits that a card would cover if they weren't too many for one.
fn too_many_for_a_card(plan: &PendingPlan) -> Option<usize> {
    let changes = plan.view.plan.changeset.fields.len();
    (changes > CARD_MAX_CHANGES && plan.edits.is_some() && covered_but_for_its_size(plan).is_some())
        .then_some(changes)
}

/// What a plan changes, if the card for personal and workspace files would cover
/// all of it. It never covers `subc.jsonc`, a project's own file, or what only the
/// computer itself may approve.
pub(in crate::config_gate) fn covered_by_a_card(plan: &PendingPlan) -> Option<Proposal> {
    (plan.view.plan.changeset.fields.len() <= CARD_MAX_CHANGES)
        .then(|| covered_but_for_its_size(plan))
        .flatten()
}

fn covered_but_for_its_size(plan: &PendingPlan) -> Option<Proposal> {
    let changes = &plan.view.plan.changeset;
    if plan.kind != PlanKind::Change
        || plan.recovery
        || plan.development_approval.is_some()
        || !plan.view.refusals.is_empty()
        || plan.desktop_only()
        || plan.decided_rows().next().is_some()
        || !changes.launch_manifests.is_empty()
        || plan.changed.is_empty()
        || !plan.changed.iter().all(|key| {
            matches!(
                key,
                InputKey::Layer { .. }
                    | InputKey::ProjectTuple { .. }
                    | InputKey::ProjectFile { .. }
            )
        })
        || plan
            .project_files
            .iter()
            .any(|file| !matches!(file.target().layer, ProjectFileLayer::Workspace { .. }))
    {
        return None;
    }
    let Some(edit) = &plan.edits else {
        return Some(Proposal {
            users: BTreeSet::new(),
            workspaces: Vec::new(),
            captured: super::pending_settings::plan_file_paths(plan),
        });
    };
    if edit.unstamped {
        return None;
    }
    Some(Proposal {
        users: edit.files.iter().map(|file| file.path.clone()).collect(),
        workspaces: plan
            .project_files
            .iter()
            .cloned()
            .map(|file| ProjectFileApproval::into_intent(file, 0))
            .collect::<Option<_>>()?,
        captured: BTreeSet::new(),
    })
}

impl RuntimeOwner {
    /// Whether applying the plan asks a question that no module's process may
    /// make appear.
    pub(crate) fn plan_needs_a_person(&self, digest: &Digest) -> Result<bool> {
        Ok(self
            .lock()?
            .gate
            .plans
            .get(digest)
            .is_some_and(needs_a_person))
    }

    /// Refuse a module's plan with more edits than one card can hold.
    pub(crate) fn check_fits_a_card(&self, digest: &Digest) -> Result<()> {
        let state = self.lock()?;
        match current_plan(&state, digest).and_then(too_many_for_a_card) {
            Some(changes) => Err(GateError::new(
                subc_protocol::error_codes::APPROVAL_PLAN_TOO_LARGE,
                format!("This plan changes {changes} settings. A person approves an agent's change on a card, and one card holds at most {CARD_MAX_CHANGES} settings. Nothing was changed. Make a plan for fewer settings at a time."),
            )),
            None => Ok(()),
        }
    }

    /// The plan's changes, if approval is on and a card would come for all of
    /// them. Otherwise the plan needs its own approval.
    pub(crate) async fn proposal(self: &Arc<Self>, digest: &Digest) -> Result<Option<Proposal>> {
        let digest = digest.clone();
        let proposal = self
            .on_blocking(move |owner| {
                let mut state = owner.lock()?;
                Self::check_authority(&mut state, false)?;
                Ok(current_plan(&state, &digest).and_then(covered_by_a_card))
            })
            .await?;
        let Some(proposal) = proposal else {
            return Ok(None);
        };
        // The files that are watched for changes are the ones that get a card.
        let Some((_, watched)) = self.pending_settings_fingerprints().await? else {
            return Ok(None);
        };
        let own = self.own_settings_path();
        let mut paths = proposal.paths().peekable();
        let covered =
            paths.peek().is_some() && paths.all(|path| path == own || watched.watches(&path));
        drop(paths);
        Ok(covered.then_some(proposal))
    }

    /// Put the plan's edits into the settings files, next to other changes that
    /// already wait there, and drop the plan.
    pub(crate) async fn propose(
        self: &Arc<Self>,
        digest: Digest,
        proposal: Proposal,
        settings: Option<SettingsPermit>,
    ) -> Result<()> {
        let mut workspaces = Vec::new();
        if !proposal.workspaces.is_empty() {
            workspaces = self
                .prepare_workspace_proposals(&digest, proposal.workspaces)
                .await?;
        }
        let user_digest = digest.clone();
        let permit = settings.clone();
        self.on_blocking(move |owner| {
            let _settings = permit;
            owner.write_user_proposals(&user_digest)
        })
        .await?;
        for (revisions, intent) in workspaces {
            let owner = self.clone();
            let permit = settings.clone();
            let job = self
                .on_blocking(move |_| owner.submit_project_write(&revisions, intent, permit, None))
                .await?;
            job.wait()
                .await
                .map_err(GateError::from)
                .and_then(|result| result)?;
        }
        self.on_blocking(move |owner| {
            let mut state = owner.lock()?;
            // The plan can be the one on the card that is out, or one that is
            // being put back. Neither belongs to this caller.
            let in_use = state.gate.has_open_approval(&digest)
                || state.gate.plans.get(&digest).is_some_and(|plan| {
                    plan.restoring || plan.decline_accepted || plan.kept_after_refused_decline
                });
            if !in_use {
                Self::discard_settings_plan(&mut state, &digest);
            }
            Ok(())
        })
        .await?;
        self.notify_delivery_changed();
        Ok(())
    }

    fn write_user_proposals(&self, digest: &Digest) -> Result<()> {
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        let plan = current_plan(&state, digest).ok_or_else(capture_plan::changed)?;
        crate::config_gate::fleet::binding::check(
            &plan.view.plan.changeset.apply_plan,
            state.store.loaded_fleet_settings(),
        )?;
        let Some(edit) = &plan.edits else {
            return Ok(());
        };
        let mut writes = Vec::new();
        for file in &edit.files {
            let disk = CapturedFile::open(&file.path)?;
            let bytes = edits::edit_text(
                disk.bytes.as_deref(),
                edit.user_edits
                    .get(&file.module)
                    .ok_or_else(capture_plan::changed)?,
            )?;
            if disk.bytes.as_deref() == Some(bytes.as_slice()) {
                continue;
            }
            self.check_proposed_file(&state, &file.module, &disk.path, bytes.clone())?;
            writes.push(edits::WriteBack {
                module: file.module.clone(),
                path: disk.path.clone(),
                expected: disk.state.clone(),
                bytes,
                plan_time_digest: None,
                skipped: false,
                edits: Vec::new(),
            });
        }
        for write in writes {
            write.write_back()?;
        }
        Ok(())
    }

    /// The file as a whole must be valid, or no card could come for it.
    fn check_proposed_file(
        &self,
        state: &OwnerState,
        module: &str,
        path: &std::path::Path,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let proposed = CapturedFile::retained(
            path.to_owned(),
            Some(bytes.clone()),
            subc_config::InputState::Present {
                digest: subc_config::raw_digest(&bytes),
            },
        );
        let declaration = if module == daemon_settings::DAEMON_SETTINGS_MODULE {
            daemon_settings::declaration(&self.capturer)
        } else {
            let (_, body) = state.store.loaded_admission_state();
            body.generations
                .get(&super::placement::last_approved_generation(body))
                .and_then(|entry| entry.delivery.as_ref()?.declarations.get(module))
                .cloned()
                .ok_or_else(capture_plan::changed)?
        };
        self.capturer
            .capture_module(module, &declaration, |_| Ok(proposed))
            .map(|_| ())
            .map_err(|mut error| {
                error.detail = format!(
                    "the settings file has another change that isn't valid: {}",
                    error.detail
                );
                error
            })
    }

    async fn prepare_workspace_proposals(
        self: &Arc<Self>,
        digest: &Digest,
        intents: Vec<ProjectWriteBackIntent>,
    ) -> Result<
        Vec<(
            BTreeMap<String, super::super::project_registry::RegistryRevision>,
            ProjectWriteBackIntent,
        )>,
    > {
        let digest = digest.clone();
        let (authority, edits) = self
            .on_blocking(move |owner| {
                let state = owner.lock()?;
                let plan = current_plan(&state, &digest).ok_or_else(capture_plan::changed)?;
                let authority = plan
                    .project_capture
                    .as_ref()
                    .ok_or_else(capture_plan::changed)?
                    .authority
                    .clone();
                let edit = plan.edits.as_ref().ok_or_else(capture_plan::changed)?;
                Ok((authority, edit.workspace_edits.clone()))
            })
            .await?;
        let scopes = authority
            .iter()
            .map(|(module, authority)| (module.clone(), authority.scope.clone()))
            .collect();
        let (_, revisions) = self.capturer.projects.capture_batch(&scopes).await?;
        for (module, authority) in &authority {
            authority.recheck(revisions.get(module).ok_or_else(capture_plan::changed)?)?;
        }
        intents
            .into_iter()
            .map(|mut intent| {
                let path = intent.target.path().ok_or_else(capture_plan::changed)?;
                let revision = revisions
                    .get(&intent.target.module)
                    .ok_or_else(capture_plan::changed)?;
                let reader = revision.write_authority(&intent.target)?;
                let (_, location) = revision.layer_location(reader, &intent.target.root)?;
                intent.bytes = edits::edit_text(
                    location.file.as_ref().map(|file| file.bytes.as_slice()),
                    edits.get(&path).ok_or_else(capture_plan::changed)?,
                )?;
                if intent.bytes.len() as u64 > CONFIG_FILE_LIMIT {
                    return Err(GateError::new(
                        "layer_too_large",
                        "configuration document exceeds the 1 MiB JSONC limit",
                    ));
                }
                parse_layer(&intent.bytes)?;
                intent.expected = location.expected_file();
                intent.missing_approved = false;
                intent.edits.clear();
                Ok((revisions.clone(), intent))
            })
            .collect()
    }
}

fn current_plan<'a>(state: &'a OwnerState, digest: &Digest) -> Option<&'a PendingPlan> {
    let (store, body) = state.store.loaded_admission_state();
    state.gate.plans.get(digest).filter(|plan| {
        store == crate::config_store::StoreState::Stamped
            && plan.view.base_revision == body.base_revision
    })
}
