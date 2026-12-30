//! Preflight for replacing the installed service. The installer needs the old
//! build's identity to verify that it has restored the old service on rollback.

use std::{future::Future, path::PathBuf};

use serde_json::Value;

use super::{
    components::ProbeSubject,
    install_journal::activation,
    model::RuntimeState,
    runtime::{self, RuntimePlatform, SystemCommandRunner},
    upgrade, ManagedUpgradeTarget, UpgradeOperation, UpgradePlan,
};

pub const UNMANAGED_SERVICE: &str = "service_not_installed_by_setup";
pub(super) const UNMANAGED_SENTENCE: &str =
    "CortexKit Setup didn't install this service, so ck can't update it. Starting the update again won't help.";
pub const EDITED_DEFINITION: &str = "service_definition_edited";

pub(super) fn edited_definition_sentence(path: &str) -> String {
    format!("Somebody changed the CortexKit service definition: {path}. Nothing was changed. No update files were downloaded. Take your change to this file back, then run ck upgrade again.")
}

pub fn touches_definition(plan: &UpgradePlan) -> bool {
    plan.is_authorized()
        && plan.operations.iter().any(|operation| {
            matches!(
                operation,
                UpgradeOperation::RestartDaemonViaServiceManager { .. }
            )
        })
}

/// Observe without authorization or a start. Only a proven edit is grounds to
/// stop early; the installation still checks ownership at the point of use.
pub fn edited_definition() -> Option<PathBuf> {
    let inventory = upgrade::load_current_inventory().ok()?;
    let root = inventory.manifest().parent()?;
    let platform = RuntimePlatform::current();
    let paths =
        runtime::session_runtime_paths(platform, &root.join("bin"), &super::user_home().ok()?)
            .ok()?;
    let runner = &mut SystemCommandRunner;
    let status = runtime::observe(platform, runner).ok()?;
    let RuntimeState::Unowned { reason } =
        runtime::definition_state(platform, &paths, status, runner, &inventory).ok()?
    else {
        return None;
    };
    runtime::definition_was_edited(&paths, &reason).then_some(paths.definition)
}

/// Report missing identity only when a probe actually returns a build record.
/// An unreachable service or an offline command that fails is not evidence.
pub async fn replacement_refusal(
    plan: &UpgradePlan,
    discovered: &[ManagedUpgradeTarget],
    running: impl Future<Output = Option<Value>>,
) -> Option<String> {
    if !plan.is_authorized() {
        return None;
    }
    let daemon = plan
        .operations
        .iter()
        .find_map(|operation| match operation {
            UpgradeOperation::ReplaceDestination { target } if target.is_daemon() => Some(target),
            _ => None,
        })?;
    let installed = discovered.iter().find(|item| item.target == *daemon)?;
    if let Some(detail) =
        activation::offline_daemon_build(&installed.destination, ProbeSubject::Unowned)
            .ok()
            .filter(|value| value.get("core_version").and_then(Value::as_str).is_some())
            .and_then(|value| activation::daemon_build(&value).err())
    {
        return Some(format!("installed service: {detail}"));
    }
    let running = running.await?;
    if running["op"] != "server.describe" {
        return None;
    }
    activation::daemon_build(&running)
        .err()
        .map(|detail| format!("running service: {detail}"))
}
