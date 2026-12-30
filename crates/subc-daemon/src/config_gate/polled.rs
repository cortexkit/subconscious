//! Polling clones a verified memory projection; only owner work refreshes it.
use super::super::{capture::CapturedFile, InputKey};
use super::*;
use std::path::PathBuf;
use std::sync::Arc;
use subc_control::config::ConfigStatus;

/// A status answers without files that take longer to read.
const PROJECT_FILES_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a settings file says the same as the approved one. A file that was
/// changed and taken back has the approved content but another date, and its
/// recorded state includes the date.
fn same_settings(
    key: &InputKey,
    current: &super::super::GateSnapshot,
    approved: &super::super::GateSnapshot,
) -> bool {
    matches!(key, InputKey::Daemon | InputKey::Layer { .. })
        && current
            .inputs
            .get(key)
            .zip(approved.inputs.get(key))
            .is_some_and(|(current, approved)| current.value == approved.value)
}

#[derive(Clone, Default)]
pub(super) struct Projection {
    pub status: subc_control::config::ConfigStatus,
    pub phone: Option<(ConnectionId, crate::daemon_config::ConfiguredModule)>,
    /// These two stay the same objects until a declaration changes, so that the
    /// polls copy no schema and can tell that nothing changed.
    pub config_declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
    /// `config_declarations` and `daemon_declaration`.
    pub(super) all_declarations: Arc<BTreeMap<String, ConfigDeclareRequest>>,
    pub(super) daemon_declaration: Option<ConfigDeclareRequest>,
    pub(super) authority_incarnation: Arc<()>,
    pub(super) project_tuples: BTreeSet<crate::config_store::Tuple>,
    pub approved: Arc<super::super::GateSnapshot>,
    pub channel_cutover_pending: bool,
    pub(super) recorded_changes: Arc<BTreeSet<InputKey>>,
    pub(super) approved_project_files: Arc<super::settings::projects::ApprovedProjectFiles>,
    /// Files that don't hold an approved change yet because the service hasn't
    /// written it.
    pub(super) unwritten_project_files: Arc<BTreeSet<PathBuf>>,
    pub(super) new_settings: Arc<BTreeMap<String, super::release_settings::NewSettings>>,
}

#[cfg(test)]
impl Projection {
    /// The first part in which two projections differ.
    pub(super) fn differs_from(&self, other: &Self) -> Option<&'static str> {
        let entry = |phone: &Option<(ConnectionId, crate::daemon_config::ConfiguredModule)>| {
            phone.as_ref().map(|(connection, _)| *connection)
        };
        [
            ("status", self.status == other.status),
            ("phone", entry(&self.phone) == entry(&other.phone)),
            (
                "declarations",
                self.config_declarations == other.config_declarations,
            ),
            (
                "service declaration",
                self.daemon_declaration == other.daemon_declaration,
            ),
            (
                "authority",
                Arc::ptr_eq(&self.authority_incarnation, &other.authority_incarnation),
            ),
            ("projects", self.project_tuples == other.project_tuples),
            ("approved inputs", self.approved == other.approved),
            (
                "cutover",
                self.channel_cutover_pending == other.channel_cutover_pending,
            ),
            (
                "recorded changes",
                self.recorded_changes == other.recorded_changes,
            ),
            (
                "approved project files",
                self.approved_project_files == other.approved_project_files,
            ),
            (
                "unwritten project files",
                self.unwritten_project_files == other.unwritten_project_files,
            ),
        ]
        .into_iter()
        .find_map(|(part, same)| (!same).then_some(part))
    }
}

impl RuntimeOwner {
    pub(crate) fn stamp_channel_cutover_pending(&self) -> bool {
        self.published
            .read()
            .map(|view| view.projection.channel_cutover_pending)
            .unwrap_or(true)
    }
    #[cfg(test)]
    pub(crate) fn polled_status(&self) -> Result<subc_control::config::ConfigStatus> {
        let snapshot = self.polled_snapshot()?;
        self.poll_status_settings(&snapshot)
            .map(|(status, ..)| status)
    }

    /// Whether these files are again what was approved. False while one can't
    /// be read.
    async fn project_files_are_approved(
        self: &Arc<Self>,
        approved: BTreeMap<PathBuf, subc_config::InputState>,
    ) -> bool {
        let mut roots = BTreeMap::<PathBuf, Vec<_>>::new();
        for (path, state) in approved {
            // `<root>/.cortexkit/<module>.jsonc`
            let Some(root) = path.parent().and_then(|directory| directory.parent()) else {
                return false;
            };
            roots.entry(root.into()).or_default().push((path, state));
        }
        let same = |files: Vec<(PathBuf, subc_config::InputState)>| {
            files.into_iter().all(|(path, state)| {
                CapturedFile::open(&path).is_ok_and(|file| {
                    let digest = file.bytes.as_deref().map(subc_config::raw_digest);
                    capture_plan::file_input(digest).state == state
                })
            })
        };
        let Some(pool) = self.capturer.projects.root_io() else {
            return self
                .on_blocking(move |_| Ok(roots.into_values().all(same)))
                .await
                .unwrap_or(false);
        };
        let read = async {
            for (root, files) in roots {
                let Ok(job) = pool.submit(root, move || same(files)) else {
                    return false;
                };
                if !job.wait().await.unwrap_or(false) {
                    return false;
                }
            }
            true
        };
        tokio::time::timeout(PROJECT_FILES_BUDGET, read)
            .await
            .unwrap_or(false)
    }

    pub(crate) async fn polled_status_from(
        self: &Arc<Self>,
        snapshot: Arc<Published>,
    ) -> Result<ConfigStatus> {
        let published = snapshot.clone();
        let (mut status, captured, mut recorded) = self
            .on_blocking(move |owner| owner.poll_status_settings(&published))
            .await?;
        // Without these the files of this computer and its workspaces count
        // nothing here, because one that is known to wait clears `recorded`.
        status.pending_proposals -= u64::from(!recorded.is_empty());
        if captured {
            self.report_project_settings_file_errors(&snapshot.projection, &mut status)
                .await;
            if status.state == "stamped" {
                status.waiting_project_files = self
                    .waiting_project_files(&snapshot.projection, &mut recorded)
                    .await;
            }
        }
        if !recorded.is_empty() && !self.project_files_are_approved(recorded).await {
            status.pending_proposals += 1;
        }
        status.pending_proposals += u64::from(!status.waiting_project_files.is_empty());
        status
            .file_errors
            .sort_by(|a, b| (&a.module_id, &a.project_id).cmp(&(&b.module_id, &b.project_id)));
        status.root_io = self.capturer.projects.root_io_health();
        Ok(status)
    }

    /// The status, whether it could read the settings files, and the project
    /// files that alone make it count a waiting change: they changed when they
    /// were last recorded and aren't read here.
    fn poll_status_settings(
        &self,
        snapshot: &Published,
    ) -> Result<(
        ConfigStatus,
        bool,
        BTreeMap<PathBuf, subc_config::InputState>,
    )> {
        if self.inner.is_poisoned() {
            return Err(GateError::new(
                "config_unavailable",
                "configuration owner lock is poisoned",
            ));
        }
        let view = &snapshot.projection;
        let mut status = view.status.clone();
        if status.state == "stamped" {
            match crate::config_gate::recovery_inventory::status(&self.settings_recovery_data) {
                Ok((count, rows)) => {
                    status.settings_recovery_copies = rows;
                    status.settings_recovery_copy_count = (count != 0).then_some(count);
                }
                Err(error) => status.warnings.push(error.detail),
            }
        }
        let mut settings = false;
        let mut project_files = BTreeMap::new();
        if matches!(status.state.as_str(), "stamped" | "unstamped") && !status.anchor_pending {
            let captured = self.capture_polled_settings(view.all_declarations.clone())?;
            let candidate = captured.proposal_snapshot(&view.approved);
            if status.state == "stamped" {
                self.log_user_file_observations(&captured);
                let changed = candidate.changed_keys(&view.approved).iter().any(|key| {
                    !key.is_program()
                        && !key.is_project()
                        && !same_settings(key, &candidate, &view.approved)
                });
                // The files as they are now decide, not what was recorded of
                // them: a change can have been taken back or approved since. A
                // recorded change counts on only where the file isn't read here
                // or can't be read.
                let mut waits = changed;
                for key in view.recorded_changes.iter() {
                    match key {
                        InputKey::ProjectFile { path, .. } => {
                            let approved = view.approved.inputs.get(key);
                            project_files.insert(
                                PathBuf::from(path),
                                approved.map_or(subc_config::InputState::Absent, |input| {
                                    input.state.clone()
                                }),
                            );
                        }
                        key if key.is_project() => waits = true,
                        key => waits |= key.module().is_some_and(|id| captured.has_error(id)),
                    }
                }
                status.pending_proposals = u64::from(waits || !project_files.is_empty());
                if waits {
                    project_files.clear();
                }
                super::release_settings::add_waiting(&view.new_settings, &captured, &mut status);
                status.waiting_programs = snapshot.admission.waiting_programs();
                status.pending_proposals += status.waiting_programs.len() as u64;
            } else {
                status_inputs::report_snapshot(&candidate, &mut status);
            }
            crate::config_gate::left_out::append_live_user_notes(&captured, &mut status);
            captured.report_errors(&mut status);
            settings = true;
        }
        status.root_io = self.capturer.projects.root_io_health();
        Ok((status, settings, project_files))
    }

    pub(crate) fn registration_declaration(&self, module: &str) -> Option<String> {
        self.polled_snapshot()
            .ok()?
            .registration_declaration(module)
    }

    /// A census reads one bounded regular file only when no approved store is in
    /// force. The caller runs this method on a blocking worker once per request.
    pub(crate) fn registration_declarations(&self) -> Result<BTreeMap<String, String>> {
        let snapshot = self.polled_snapshot()?;
        if let Some(declarations) = snapshot.admission.registration_declarations() {
            return Ok(declarations);
        }
        if !matches!(snapshot.approved_daemon, ApprovedDaemonView::NotStamped) {
            return Err(GateError::new(
                "config_unavailable",
                "approved declarations are unavailable",
            ));
        }
        #[cfg(test)]
        if let Some(probe) = self.census_probe.lock().unwrap().clone() {
            probe();
        }
        let candidate = self.capturer.capture_polled(&BTreeMap::new())?;
        if candidate
            .inputs
            .get(&super::super::InputKey::Daemon)
            .is_none_or(|input| !matches!(input.state, subc_config::InputState::Present { .. }))
        {
            return Err(GateError::new(
                "config_unavailable",
                "daemon configuration is unavailable",
            ));
        }
        Ok(candidate
            .modules()
            .into_iter()
            .map(|module| {
                let declaration =
                    super::super::registration::declaration(&candidate, &module).into();
                (module, declaration)
            })
            .collect())
    }

    pub(crate) fn polled_phone_entry(
        &self,
        connection: ConnectionId,
    ) -> Option<crate::daemon_config::ConfiguredModule> {
        let snapshot = self.polled_snapshot().ok()?;
        self.polled_phone_entry_from(snapshot.as_ref(), connection)
    }

    pub(crate) fn polled_phone_entry_from(
        &self,
        snapshot: &Published,
        connection: ConnectionId,
    ) -> Option<crate::daemon_config::ConfiguredModule> {
        if self.phone_is_withdrawing(connection) {
            return None;
        }
        snapshot
            .projection
            .phone
            .as_ref()
            .filter(|(id, _)| *id == connection)
            .map(|(_, entry)| entry.clone())
    }

    pub(super) fn status_projection(
        &self,
        state: &OwnerState,
        admission: &admission::AdmissionCache,
    ) -> Projection {
        #[cfg(test)]
        let _projection =
            crate::registration_cost::time(crate::registration_cost::Stage::Projection);
        let store = state.store.loaded_status();
        let mut snapshot = state.observed_snapshot.clone();
        let mut status = subc_control::config::ConfigStatus::default();
        status.state = match store.state {
            StoreState::Stamped => "stamped",
            StoreState::Unstamped => "unstamped",
            StoreState::StoreMissing => "store_missing",
            StoreState::StoreUnverified => "store_unverified",
        }
        .into();
        status.integrity = match store.integrity {
            crate::config_store::IntegrityMode::DigestOnly => "digest_only",
            crate::config_store::IntegrityMode::Sealed => "sealed",
        }
        .into();
        status.revision = store.revision;
        status.base_revision = store.base_revision;
        if store.state == StoreState::Stamped {
            status.pending_settings_card = state.pending_settings_card_at(store.base_revision);
            status.pending_settings_card_reason = state.pending_settings_card_reason.clone();
            status.pending_settings_card_code = state
                .pending_settings_card_reason
                .as_deref()
                .and_then(crate::config_gate::no_card::code)
                .map(str::to_owned);
            status.file_errors.clone_from(&state.settings_review_errors);
        }
        status.anchor_pending = store.anchor_pending;
        status.approval = status_inputs::approval(&state.store);
        status.approvers = approvers::loaded(&state.store, state.recovery_exit_hold)
            .map(crate::config_store::Approvers::counts);
        status.ungated_inputs = self.startup_overrides.clone();
        status.warnings = store.warnings;
        if state.recovery_exit_hold {
            // Actor admission can remain held after a restamp has replaced and
            // verified the store. That pending work does not revoke its trust.
            if store.state != StoreState::Stamped {
                status.state = "store_unverified".into();
            }
            status
                .warnings
                .push("approved recovery exit is waiting for reconciliation".into());
        }
        if state.stamp_channel_cutover {
            // The stamped snapshot already governs admission. Keep the warning
            // until processes launched with nonce-based registration have stopped
            // and their replacements have started or been parked by admission.
            status
                .warnings
                .push("approved stamp is waiting for registration channel cutover".into());
        }
        #[cfg(feature = "test-support")]
        if state.store.uses_config_gate_test_seam() {
            status
                .development_switches
                .push("SUBC_TEST_CONFIG_GATE".into());
        }
        if cfg!(feature = "dev-desktop-approval") {
            status
                .development_switches
                .push("dev-desktop-approval".into());
        }
        #[cfg(feature = "dev-desktop-approval")]
        if let Some(floor) = crate::operator_apps::development_floor_diagnostic() {
            status.development_switches.push(floor);
        }
        if cfg!(feature = "dev-placement") {
            status.development_switches.push("dev-placement".into());
        }
        if matches!(store.state, StoreState::Stamped | StoreState::Unstamped) {
            let (_, body) = state.store.loaded_admission_state();
            if body.stamped {
                snapshot = body
                    .approved
                    .parsed()
                    .ok()
                    .map(|approved| approved.whole.clone());
            }
            for entry in body
                .generations
                .values()
                .rev()
                .take_while(|entry| entry.keeps_placements())
            {
                if entry.kind != crate::config_store::CommitKind::Development {
                    continue;
                }
                status.warnings.push(format!(
                    "development generation {}: development placement (no approval)",
                    entry.generation.id
                ));
            }
            status.approval_channels = body
                .generations
                .iter()
                .map(|(id, entry)| {
                    let mut record = subc_control::config::ConfigApprovalRecord::new(
                        *id,
                        entry.generation.approval_channel,
                    );
                    record
                        .presence_skipped
                        .clone_from(&entry.generation.presence_skipped);
                    record
                })
                .chain(body.pruned.iter().map(|(id, entry)| {
                    subc_control::config::ConfigApprovalRecord::new(*id, entry.approval_channel)
                }))
                .collect();
            status
                .approval_channels
                .sort_by_key(|record| record.generation);
            status.pending_proposals = u64::from(body.settings_wait_for_approval());
            status.setting_notes = super::release_settings::status_notes(body);
            for (tuple, versions) in &body.versions {
                if let Some(generation) = versions.pending {
                    let entry = body.generations.get(&generation);
                    let transition = entry.and_then(|entry| {
                        super::super::apply::Transition::for_module(
                            &entry.generation.changeset,
                            &tuple.module,
                        )
                        .ok()
                    });
                    status.approved_but_inactive.push(serde_json::json!({
                        "module_id": tuple.module, "project_id": tuple.project, "generation": generation,
                        "digest": entry.map(|entry| &entry.generation.plan_digest),
                        "waiting_for": match transition {
                            Some(super::super::apply::Transition::DaemonRestart) => "daemon_restart",
                            Some(super::super::apply::Transition::NextSupervision) => "next_supervision",
                            _ => "delivery",
                        }
                    }));
                }
            }
        }
        let approved = snapshot.clone().unwrap_or_default();
        if let Some(snapshot) = snapshot {
            status_inputs::report_snapshot(&snapshot, &mut status);
        }
        status.gated_modules = admission.held_modules();
        let phone = (store.state == StoreState::Stamped
            && !store.anchor_pending
            && !state.recovery_exit_hold)
            .then(|| state.active_declarations.get("callosum").copied())
            .flatten()
            .and_then(|connection| {
                self.phone_entry_from_state(state, connection)
                    .ok()
                    .flatten()
                    .map(|entry| (connection, entry))
            });
        let (_, body) = state.store.loaded_admission_state();
        // Borrowed, because most publications change no declaration.
        let mut declarations: BTreeMap<&String, &ConfigDeclareRequest> = body
            .stamped
            .then(|| body.approved_delivery())
            .flatten()
            .map(|delivery| delivery.declarations.iter().collect())
            .unwrap_or_default();
        let new_settings = Arc::new(super::release_settings::NewSettings::of_all_modules(body));
        let recorded_changes = body.recorded_settings_changes();
        let approved_project_files = if body.stamped {
            self.approved_project_files(body, &approved)
        } else {
            Arc::default()
        };
        let unwritten_project_files = Arc::new(body.project_write_back.keys().cloned().collect());
        let project_tuples = if body.stamped {
            body.versions
                .iter()
                .filter(|(tuple, _)| tuple.project.is_some())
                .map(|(tuple, _)| tuple.clone())
                .collect()
        } else {
            BTreeSet::new()
        };
        for (module, connection) in &state.active_declarations {
            if let Some((_, declaration)) = state.declarations.get(connection) {
                declarations.insert(module, declaration);
            }
        }
        let previous = self.published.read().ok().map(|view| view.clone());
        let (config_declarations, all_declarations) = previous
            .as_ref()
            .map(|previous| &previous.projection)
            .filter(|previous| {
                previous
                    .config_declarations
                    .iter()
                    .eq(declarations.iter().map(|(module, known)| (*module, *known)))
                    && previous.daemon_declaration.as_ref() == Some(&state.daemon_declaration)
            })
            .map(|previous| {
                (
                    previous.config_declarations.clone(),
                    previous.all_declarations.clone(),
                )
            })
            .unwrap_or_else(|| {
                #[cfg(test)]
                self.declaration_copies
                    .fetch_add(declarations.len(), std::sync::atomic::Ordering::SeqCst);
                let config_declarations: BTreeMap<_, _> = declarations
                    .iter()
                    .map(|(module, known)| ((*module).clone(), (*known).clone()))
                    .collect();
                let mut all = config_declarations.clone();
                all.insert(
                    super::super::daemon_settings::DAEMON_SETTINGS_MODULE.into(),
                    state.daemon_declaration.clone(),
                );
                (Arc::new(config_declarations), Arc::new(all))
            });
        if store.state == StoreState::Stamped {
            // Include modules whose declarations or configuration views are
            // refused with config_gated, without refreshing the store or
            // allocating a delivery attempt.
            for (&connection, (module, _)) in &state.declarations {
                let reply = self.loaded_module_get(state, connection, module);
                if let Ok(reply) = &reply {
                    Self::report_declaration_pending(state, connection, module, reply, &mut status);
                }
                if reply.is_err_and(|error| error.code == "config_gated") {
                    status.gated_modules.push(module.clone());
                }
            }
            status.gated_modules.sort();
            status.gated_modules.dedup();
        }
        Projection {
            status,
            phone,
            config_declarations,
            all_declarations,
            daemon_declaration: Some(state.daemon_declaration.clone()),
            authority_incarnation: state.authority_incarnation.clone(),
            project_tuples,
            approved,
            channel_cutover_pending: state.stamp_channel_cutover,
            recorded_changes: Arc::new(recorded_changes),
            approved_project_files,
            unwritten_project_files,
            new_settings,
        }
    }
}
