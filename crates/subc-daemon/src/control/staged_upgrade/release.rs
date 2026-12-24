//! `daemon.prepare_upgrade` with `release: true`: a published CortexKit
//! release replaces the daemon without a question.

use super::ControlHandler;
use crate::control::upgrade_in_place::Runtime;
use std::sync::{atomic::AtomicU64, Arc};
use subc_control::{
    upgrade_in_place::{release_refusals, UPGRADE_RELEASE_REFUSED},
    DaemonPrepareUpgradeRequest,
};
use subc_protocol::ErrorBody;

pub(super) fn refused(reason: &str) -> ErrorBody {
    ErrorBody::new(
        UPGRADE_RELEASE_REFUSED,
        "the candidate isn't a CortexKit release that may replace the running service",
    )
    .with_detail(serde_json::json!({"reason": reason}))
}

impl ControlHandler {
    /// Look the candidate up in the signed release lists on this computer.
    /// `Ok` names the release.
    pub(super) async fn admit_release(
        &self,
        runtime: &Runtime,
        request: &DaemonPrepareUpgradeRequest,
    ) -> Result<String, &'static str> {
        if let Some(reason) = runtime.release_refusal() {
            return Err(reason);
        }
        let owner = self
            .config_runtime
            .as_ref()
            .ok_or(release_refusals::NO_CURRENT_LIST)?;
        let digest = request.executable_sha256().to_owned();
        let running = runtime.core_version().to_owned();
        let comes_back = runtime
            .replaced_program()
            .is_some_and(|replaced| replaced.to_string() == digest);
        owner
            .on_blocking(move |owner| Ok(owner.service_release(&digest, &running, comes_back)))
            .await
            .unwrap_or(Err(release_refusals::NO_CURRENT_LIST))
    }

    /// The date of the newest release list that this daemon has seen.
    pub(crate) fn newest_release_list(&self) -> Arc<AtomicU64> {
        self.config_runtime
            .as_ref()
            .map(|owner| owner.newest_list_ms().clone())
            .unwrap_or_default()
    }

    /// Whether this computer asks before every start and stop of a program.
    /// Settings that can't be read count as yes.
    pub(super) fn confirms_every_restart(&self) -> bool {
        self.active_daemon_settings()
            .is_none_or(|settings| settings.confirm_module_control)
    }
}
