//! What a process of a supervised module may ask for. Its settings changes wait
//! for the person's card, and it can't make a question about settings approval
//! itself appear.

use super::*;
use crate::caller_placement::{Lineage, ModuleProcess, ProcessIdentity};
use crate::config_gate::runtime::RuntimeOwner;

const PERSON_ONLY: &str = "Only a person can turn settings protection on or off or go back to earlier settings, in Alfonso or in a terminal of their own.";

/// The app is the person's, but the service recognises only a released one for this.
const APP_NOT_RELEASED: &str = "This Alfonso isn't a released one, so it can't turn settings protection on or off or go back to earlier settings. Use a released Alfonso, or `ck config protect` in a terminal.";

impl ControlHandler {
    /// Whether the caller belongs to one of the supervised modules, or can't be
    /// placed. The Alfonso app never does, whoever started it, and neither does a
    /// program that it started for the person.
    pub(super) async fn caller_is_a_modules(&self, connection: ConnectionId) -> bool {
        if self
            .forwarding
            .module_endpoint_for_connection(connection)
            .is_ok_and(|endpoint| endpoint.is_some())
        {
            return true;
        }
        if self
            .config_desktop_identity(connection)
            .await
            .unwrap_or(false)
        {
            return false;
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(a_modules) = self
            .config_runtime
            .as_ref()
            .and_then(|owner| owner.caller_is_a_modules_for_tests())
        {
            return a_modules;
        }
        let opener = match self
            .route_openers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
        {
            Some(RouteOpenerConnection::Local(opener)) => opener.clone(),
            _ => None,
        };
        let supervisor = self.supervisor.clone();
        let lineage = tokio::task::spawn_blocking(move || {
            let mut modules = Vec::new();
            for module in supervisor.list() {
                // The launch record is locked for moments while a module starts
                // or ends.
                let mut launch = module.resource_launch();
                for _ in 0..20 {
                    if launch.is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    launch = module.resource_launch();
                }
                let launch = launch?;
                modules.push(ModuleProcess {
                    pid: launch.pid.filter(|_| launch.alive),
                    target: launch.target,
                });
            }
            Lineage::of(opener.as_ref(), &modules)
        })
        .await
        .ok()
        .flatten();
        let Some(lineage) = lineage else {
            return true;
        };
        let apps = self.recognised_apps(&lineage).await;
        tokio::task::spawn_blocking(move || lineage.is_a_modules(std::process::id(), &apps))
            .await
            .unwrap_or(true)
    }

    /// The processes above a caller that are an Alfonso app which the service
    /// recognises now, by the connections that they have to it.
    async fn recognised_apps(&self, lineage: &Lineage) -> Vec<ProcessIdentity> {
        let connections: Vec<_> = self
            .route_openers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter_map(|(connection, opener)| match opener {
                RouteOpenerConnection::Local(Some(process)) => {
                    Some((*connection, ProcessIdentity::of(process)?))
                }
                _ => None,
            })
            .filter(|(_, process)| lineage.includes(process))
            .collect();
        let mut apps = Vec::new();
        for (connection, process) in connections {
            if !apps.contains(&process)
                && self
                    .config_desktop_identity(connection)
                    .await
                    .unwrap_or(false)
            {
                apps.push(process);
            }
        }
        apps
    }

    /// Refuse a question that a module's process must not make appear.
    pub(super) async fn check_person_only(
        &self,
        connection: ConnectionId,
        runtime: &Arc<RuntimeOwner>,
        request: &ConfigControlRequest,
    ) -> std::result::Result<(), GateError> {
        let person_only = match request {
            // `config.stamp` only makes a plan. Whether a person is asked shows
            // when that plan is applied.
            ConfigControlRequest::Unstamp {} | ConfigControlRequest::Rollback { .. } => true,
            ConfigControlRequest::Apply { digest } => {
                let digest = digest.clone();
                config_work(runtime.clone(), ConfigWake::None, move |owner| {
                    owner.plan_needs_a_person(&digest)
                })
                .await?
            }
            _ => false,
        };
        if person_only && self.caller_is_a_modules(connection).await {
            if self.is_alfonso(connection).await {
                return Err(
                    GateError::new(subc_control::config::PERSON_ONLY, APP_NOT_RELEASED)
                        .with_wire_detail(serde_json::json!({
                            "reason": subc_control::config::APP_NOT_RELEASED,
                        })),
                );
            }
            return Err(GateError::new(
                subc_control::config::PERSON_ONLY,
                PERSON_ONLY,
            ));
        }
        Ok(())
    }

    /// Leave a module's change in the settings files, unapproved, where it gets
    /// on the person's next card. None if no card would come for the change, so
    /// that the plan needs an approval of its own.
    pub(super) async fn propose_for_a_module(
        &self,
        runtime: &Arc<RuntimeOwner>,
        digest: &subc_config::Digest,
        settings: Option<super::super::upgrade_in_place::SettingsPermit>,
    ) -> std::result::Result<Option<ConfigControlResponse>, GateError> {
        let checked = digest.clone();
        config_work(runtime.clone(), ConfigWake::None, move |owner| {
            owner.check_fits_a_card(&checked)
        })
        .await?;
        let cards_come = self.rescan.is_some()
            && self.operator_app_policy.phone_enabled
            && self.supervisor.is_configured("callosum");
        if !cards_come {
            return Ok(None);
        }
        let Some(proposal) = runtime.proposal(digest).await? else {
            return Ok(None);
        };
        runtime.propose(digest.clone(), proposal, settings).await?;
        Ok(Some(ConfigControlResponse::ApplyWaiting(
            subc_control::config::ConfigApplyWaiting::new(),
        )))
    }
}
