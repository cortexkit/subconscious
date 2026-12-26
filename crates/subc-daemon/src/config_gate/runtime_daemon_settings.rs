use super::*;
use crate::config_gate::capture::{CapturedFile, UserFileMetadata};
use crate::config_gate::daemon_settings::{self, ActiveDaemonSettings, DAEMON_SETTINGS_MODULE};
use crate::daemon_config::ScreenReaderActions;
use subc_control::config::ConfigPlanRefusal;

#[cfg(test)]
#[path = "daemon_settings_tests.rs"]
mod tests;

impl PreparedPlan {
    pub(super) fn daemon_review_fields(&self) -> Result<Vec<subc_config::FieldChange>> {
        let module = DAEMON_SETTINGS_MODULE;
        let Some(candidate) = self
            .candidate
            .modules
            .get(module)
            .filter(|_| self.touched_modules.contains(module))
        else {
            return Ok(Vec::new());
        };
        let schema = daemon_settings::schema();
        let defaults = daemon_settings::default_view();
        let base = self.bases.get(module).unwrap_or(&defaults);
        let fields = super::super::review::expected_fields(
            module,
            schema,
            Some(base),
            Some(schema),
            &candidate.view,
        )?
        .into_values()
        .collect();
        super::super::review::checked_fields(
            module,
            schema,
            Some(base),
            Some(schema),
            &candidate.view,
            subc_protocol::config::ConfigReviewReply::new(fields, Vec::new()),
        )
    }

    pub(super) fn daemon_capture_refusals(&self) -> Vec<ConfigPlanRefusal> {
        let Some(error) = &self.candidate.daemon_file_error else {
            return Vec::new();
        };
        let message = match self.kind {
            PlanKind::Stamp => error.detail.clone(),
            PlanKind::Rollback(id) => format!("Rollback target {id} holds settings the service can't read. Change them with an ordinary edit instead."),
            _ => return Vec::new(),
        };
        vec![ConfigPlanRefusal {
            module_id: DAEMON_SETTINGS_MODULE.into(),
            path: error.settings_pointer().unwrap_or_default().to_owned(),
            code: error.code.clone(),
            message,
            project_id: None,
            workspace_id: None,
        }]
    }
}

impl RuntimeOwner {
    /// Enforcement reads the active values without waiting for store or file I/O.
    pub fn active_daemon_settings(&self) -> ActiveDaemonSettings {
        self.published.read().map_or_else(
            |_| daemon_settings::active_settings(None),
            |view| view.daemon_settings,
        )
    }

    pub(crate) fn active_screen_reader_actions(&self) -> ScreenReaderActions {
        self.published.read().map_or_else(
            |_| daemon_settings::screen_reader_actions(None),
            |view| view.screen_reader_actions,
        )
    }

    pub(crate) fn active_question_details(&self) -> bool {
        self.published
            .read()
            .is_ok_and(|view| view.question_details)
    }

    /// Whether the plan changes a setting of the service that a module gets only at
    /// its next start. A stamp approves what is in force already.
    pub(crate) fn plan_waits_for_module_starts(&self, digest: &subc_config::Digest) -> bool {
        self.lock().is_ok_and(|state| {
            state.gate.plans.get(digest).is_some_and(|plan| {
                plan.kind != PlanKind::Stamp
                    && plan.view.plan.changeset.fields.iter().any(|field| {
                        field.module_id == DAEMON_SETTINGS_MODULE
                            && field.apply == subc_config::ApplyKind::NextSupervision
                    })
            })
        })
    }

    pub(super) fn refresh_daemon_settings(&self, state: &mut OwnerState) {
        let (store_state, body) = state.store.loaded_admission_state();
        let view = match store_state {
            StoreState::Stamped => {
                state.daemon_watch = None;
                daemon_settings::approved_view(&self.capturer, body)
            }
            StoreState::Unstamped => {
                state.daemon_watch = None;
                self.capturer
                    .capture_module(
                        DAEMON_SETTINGS_MODULE,
                        &state.daemon_declaration,
                        CapturedFile::open,
                    )
                    .map(|(module, _)| module.view)
            }
            StoreState::StoreMissing | StoreState::StoreUnverified => return,
        };
        Self::set_daemon_settings(state, view);
    }

    fn set_daemon_settings(state: &mut OwnerState, view: Result<ConfigView>) {
        match view {
            Ok(mut view) => {
                view.status = ConfigStatus::Active;
                state.gate.daemon_view = Some(view);
                state.daemon_file_error = None;
            }
            Err(error) => {
                let error = error.into_settings_file_error();
                if state.daemon_file_error.as_ref() != Some(&error) {
                    tracing::warn!(code = %error.code, reason = %error.message, "daemon settings refused; keeping active values");
                }
                state.daemon_file_error = Some(error);
            }
        }
    }

    pub(super) fn acknowledge_daemon_settings(&self, state: &mut OwnerState) {
        if let Some((tuple, generation)) = daemon_settings_to_acknowledge(state) {
            // This tuple is already in force in-process. If a durable ACK is
            // temporarily unavailable, retry it on the next settings poll.
            let _ = state.store.record_delivery(&tuple, generation, true);
        }
    }

    /// Returns the owner's state, so that a caller that goes on with it doesn't
    /// wait for it a second time.
    pub(super) fn poll_daemon_settings(&self) -> Result<OwnerGuard<'_>> {
        let mut state = self.lock()?;
        if state.store.loaded_admission_state().0 == StoreState::Stamped {
            if daemon_settings_to_acknowledge(&state).is_some() {
                self.acknowledge_daemon_settings(&mut state);
            }
        } else {
            self.reread_unstamped_daemon_settings(&mut state);
        }
        Ok(state)
    }

    /// Without Settings protection the file itself counts. Read it again if it changed.
    /// An unchanged file leaves the guard's state untouched, so nothing is published.
    pub(super) fn reread_unstamped_daemon_settings(&self, state: &mut OwnerGuard<'_>) {
        if state.store.loaded_admission_state().0 != StoreState::Unstamped
            || state.authority_exit.is_some()
        {
            return;
        }
        let path = daemon_settings::path(&self.capturer);
        let metadata = UserFileMetadata::read(&path);
        if let Ok(metadata) = &metadata {
            if state.daemon_watch.as_ref() == Some(metadata) {
                return;
            }
        }
        let captured = self.capturer.capture_module(
            DAEMON_SETTINGS_MODULE,
            &state.daemon_declaration,
            CapturedFile::open,
        );
        if metadata.is_ok() && UserFileMetadata::read(&path).ok() != metadata.clone().ok() {
            return;
        }
        Self::set_daemon_settings(state, captured.map(|(module, _)| module.view));
        state.daemon_watch = metadata.ok().filter(|metadata| {
            metadata
                .as_ref()
                .is_none_or(UserFileMetadata::has_content_digest)
        });
    }
}

/// The approved settings of the service itself that wait for its
/// acknowledgement.
fn daemon_settings_to_acknowledge(state: &OwnerState) -> Option<(crate::config_store::Tuple, u64)> {
    let (store, body) = state.store.loaded_admission_state();
    if store != StoreState::Stamped || state.daemon_file_error.is_some() {
        return None;
    }
    let (tuple, versions) = body
        .versions
        .iter()
        .find(|(tuple, _)| tuple.module == DAEMON_SETTINGS_MODULE && tuple.project.is_none())?;
    let generation = versions.pending?;
    let delivery = body.generations.get(&generation)?.delivery.as_ref()?;
    (!delivery.declarations.contains_key(DAEMON_SETTINGS_MODULE))
        .then(|| (tuple.clone(), generation))
}
