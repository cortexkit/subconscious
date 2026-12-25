use super::super::{capture::SettingsWitness, program::ProgramObservation};
use super::*;
use crate::daemon_config::{ActivityConfig, DaemonConfig};

// `ck module rescan --dry-run` waits 10s (the Rust client defaults to 30s).
// Leave room for the separate 5s config read and for planning and sending the reply.
// The connection reader waits for the preview inline, so a closed connection
// can be noticed only after the budget expires.
const PROGRAM_OBSERVATION_BUDGET: std::time::Duration = std::time::Duration::from_secs(4);
static PROGRAM_OBSERVATION_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn observation_timeout() -> GateError {
    GateError::new(
        "rescan_program_observation_timeout",
        "timed out observing module programs for the rescan preview; retry the preview",
    )
}

#[derive(Clone)]
pub(crate) enum ApprovedDaemonView {
    NotStamped,
    Unavailable,
    Approved {
        generation: u64,
        config: std::sync::Arc<DaemonConfig>,
        policy_root_checkpoint: Option<serde_json::Value>,
    },
}

impl ApprovedDaemonView {
    #[cfg(test)]
    pub(super) fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::NotStamped, Self::NotStamped) | (Self::Unavailable, Self::Unavailable) => true,
            (
                Self::Approved {
                    generation: left, ..
                },
                Self::Approved {
                    generation: right, ..
                },
            ) => left == right,
            _ => false,
        }
    }

    pub(super) fn from_store(store: &ConfigStore, recovering: bool, previous: &Self) -> Self {
        let (state, body) = store.loaded_admission_state();
        if recovering || store.loaded_anchor_pending() {
            return Self::Unavailable;
        }
        match state {
            StoreState::Unstamped => return Self::NotStamped,
            StoreState::StoreMissing | StoreState::StoreUnverified => return Self::Unavailable,
            StoreState::Stamped => {}
        }
        if matches!(previous, Self::Approved { generation, .. } if *generation == body.last_generation)
        {
            return previous.clone();
        }
        body.approved_delivery()
            .and_then(|delivery| store.daemon_config(delivery))
            .map(|config| Self::Approved {
                generation: body.last_generation,
                config,
                policy_root_checkpoint: crate::policy_root::ledger::last_checkpoint(body)
                    .map(|(_, value)| value.clone()),
            })
            .unwrap_or(Self::Unavailable)
    }
}

pub(super) fn parse_daemon(snapshot: &DeliverySnapshot) -> Result<DaemonConfig> {
    let layer = snapshot
        .daemon
        .as_ref()
        .ok_or_else(|| GateError::new("config_gated", "approved daemon configuration is absent"))?;
    let bytes = layer.bytes.as_deref().ok_or_else(GateError::stale)?;
    let path = layer.path.as_deref().ok_or_else(GateError::stale)?;
    let doc = std::str::from_utf8(bytes).map_err(GateError::invalid)?;
    crate::daemon_config::parse_with_activity(doc, std::path::Path::new(path))
        .map(|(config, _): (DaemonConfig, ActivityConfig)| config)
        .map_err(|error| GateError::new("invalid_daemon_config", error.to_string()))
}

impl RuntimeOwner {
    /// Test readers inspect the published approved daemon view without consulting the store.
    #[cfg(test)]
    pub(crate) fn approved_daemon_view(&self) -> ApprovedDaemonView {
        if self.inner.is_poisoned() {
            return ApprovedDaemonView::Unavailable;
        }
        self.published
            .read()
            .map(|view| view.approved_daemon.clone())
            .unwrap_or(ApprovedDaemonView::Unavailable)
    }

    /// A file snapshot is proposal data only. Candidate previews must not call
    /// this path because their text belongs to the client, not the filesystem.
    pub(crate) fn observe_file_proposal(&self) -> Result<()> {
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        if !state.recovery_exit_hold && !state.store.status().anchor_pending {
            self.observe_proposal(&mut state)?;
        }
        Ok(())
    }

    /// Preview only: no admission or approval decisions use this observation.
    pub(crate) async fn preview_file_proposal(
        self: &std::sync::Arc<Self>,
    ) -> Result<Option<DaemonConfig>> {
        use tokio::{
            sync::oneshot,
            time::{timeout_at, Instant},
        };

        let deadline = Instant::now() + PROGRAM_OBSERVATION_BUDGET;
        let permit = timeout_at(deadline, PROGRAM_OBSERVATION_SLOT.acquire())
            .await
            .map_err(|_| observation_timeout())?
            .expect("program observation slot never closes");
        let (send, receive) = oneshot::channel();
        let owner = self.clone();
        std::thread::Builder::new()
            .name("rescan-program-observation".into())
            .spawn(move || {
                subc_os::protect_current_thread()
                    .expect("protect rescan program observation thread");
                let _permit = permit;
                let result = owner.preview_file_proposal_checked(
                    &|| {
                        if send.is_closed() || Instant::now() >= deadline {
                            Err(observation_timeout())
                        } else {
                            Ok(())
                        }
                    },
                    || {},
                );
                let _ = send.send(result);
            })
            .map_err(|error| {
                GateError::new(
                    "rescan_failed",
                    format!("could not start module program observation: {error}"),
                )
            })?;
        let result = timeout_at(deadline, receive)
            .await
            .map_err(|_| observation_timeout())?;
        if Instant::now() >= deadline {
            return Err(observation_timeout());
        }
        result.map_err(|_| {
            GateError::new("rescan_failed", "module program observation worker stopped")
        })?
    }

    pub(super) fn preview_file_proposal_checked(
        &self,
        check: &dyn Fn() -> Result<()>,
        mut before_record: impl FnMut(),
    ) -> Result<Option<DaemonConfig>> {
        for _ in 0..2 {
            check()?;
            let (store, declarations) = {
                let mut state = self.lock()?;
                Self::check_authority(&mut state, false)?;
                if state.store.loaded_admission_state().0 != StoreState::Stamped
                    || state.recovery_exit_hold
                    || state.store.loaded_anchor_pending()
                {
                    // Unstamped previews use the live daemon config without
                    // recording a proposal or opening module programs.
                    return Self::approved_daemon_configuration_locked(&mut state);
                }
                let declarations = Self::declarations(&mut state)?;
                (store_witness(&state.store), declarations)
            };

            let mut programs = ProgramObservation::new(check);
            let mut settings = SettingsWitness::default();
            let captured = match self.capturer.capture_file_proposal(
                &declarations,
                &mut programs,
                &mut settings,
            ) {
                Ok(captured) => captured,
                Err(error) if error.is_capture_race() => continue,
                Err(error) => return Err(error),
            };
            before_record();
            check()?;
            let mut state = self.lock()?;
            Self::check_authority(&mut state, false)?;
            if store_witness(&state.store) != store
                || state.recovery_exit_hold
                || Self::loaded_declarations(&state) != declarations
                || !settings.unchanged()
                || !programs.unchanged()
            {
                continue;
            }
            check()?;
            Self::record_proposal(&mut state, &captured)?;
            return Self::approved_daemon_configuration_locked(&mut state);
        }
        check()?;
        Err(GateError::new(
            "rescan_proposal_changed",
            "configuration or a module program changed during the rescan preview; retry the preview",
        ))
    }

    pub(super) fn observe_proposal(
        &self,
        state: &mut OwnerState,
    ) -> Result<super::super::capture::SettingsCapture> {
        let captured = self.capturer.capture_status(&Self::declarations(state)?)?;
        Self::record_proposal(state, &captured)?;
        Ok(captured)
    }

    fn record_proposal(
        state: &mut OwnerState,
        captured: &super::super::capture::SettingsCapture,
    ) -> Result<()> {
        let body = state.store.body()?;
        let approved = super::super::GateSnapshot::from_store(&body.approved)?;
        let mut proposal = captured.proposal_snapshot(&approved);
        proposal.carry_project_inputs(&super::super::GateSnapshot::from_store(
            body.observed.as_ref().unwrap_or(&body.approved),
        )?);
        state.store.observe(proposal.to_store()?)?;
        state.observed_snapshot = Some(proposal.into());
        Ok(())
    }

    /// A daemon that booted from a restart intent is serving. Recording that
    /// readiness makes its generation the daemon's active generation.
    pub(crate) fn record_daemon_ready(&self) -> Result<()> {
        let mut state = self.lock()?;
        state.store.record_daemon_ready()?;
        Ok(())
    }

    /// The operator is restarting the daemon: durably name the approved
    /// generation the next start may warm up, before this daemon exits.
    pub(crate) fn assign_daemon_restart(&self) -> Result<Option<u64>> {
        let mut state = self.lock()?;
        if state.store.loaded_admission_state().0 != StoreState::Stamped {
            return Ok(None);
        }
        Self::check_authority(&mut state, false)?;
        Ok(state.store.assign_daemon_restart()?)
    }

    /// An upgrade starts: remove the announced restart it saw, so the new image
    /// boots the active generation. `false` if there is another record now.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn withdraw_daemon_restart(
        &self,
        seen: Option<crate::config_store::RestartIntent>,
    ) -> Result<bool> {
        let mut state = self.lock()?;
        if seen.is_none() {
            let (_, body) = state.store.loaded_admission_state();
            return Ok(body.daemon.restart.is_none());
        }
        Self::check_authority(&mut state, false)?;
        Ok(state.store.withdraw_daemon_restart(seen)?)
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn recorded_daemon_restart_for_test(
        &self,
    ) -> Option<crate::config_store::RestartIntent> {
        let state = self.lock().unwrap();
        state.store.loaded_admission_state().1.daemon.restart
    }

    pub(crate) fn approved_daemon_configuration(&self) -> Result<Option<DaemonConfig>> {
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        Self::approved_daemon_configuration_locked(&mut state)
    }

    fn approved_daemon_configuration_locked(
        state: &mut OwnerState,
    ) -> Result<Option<DaemonConfig>> {
        if state.store.status().state != StoreState::Stamped {
            return Ok(None);
        }
        state.store.delivery_ready()?;
        state
            .store
            .body()?
            .approved_delivery()
            .ok_or_else(|| GateError::new("config_gated", "approved daemon snapshot is absent"))
            .and_then(parse_daemon)
            .map(Some)
    }

    pub(crate) fn generation_daemon_configurations(
        &self,
        generation: u64,
    ) -> Result<Option<(DaemonConfig, DaemonConfig)>> {
        let mut state = self.lock()?;
        Self::check_authority(&mut state, false)?;
        let body = state.store.body()?;
        let Some(next) = body.generations.get(&generation) else {
            return Err(GateError::stale());
        };
        if next.kind == crate::config_store::CommitKind::Stamp {
            return Ok(None);
        }
        // A release that only recorded its declarations changed no setting.
        let Some(previous) = body
            .generations
            .range(..generation)
            .rev()
            .find(|(_, entry)| !(entry.is_release() && entry.delivery.is_none()))
            .and_then(|(_, entry)| entry.delivery.as_ref())
        else {
            return Ok(None);
        };
        let next = next.delivery.as_ref().ok_or_else(GateError::stale)?;
        Ok(Some((parse_daemon(previous)?, parse_daemon(next)?)))
    }
}
