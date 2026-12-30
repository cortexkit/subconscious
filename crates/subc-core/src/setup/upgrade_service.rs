//! Preflight for replacing the installed service. The installer needs the old
//! build's identity to verify that it has restored the old service on rollback.

use std::future::Future;

use serde_json::Value;

use super::{
    components::ProbeSubject, install_journal::activation, ManagedUpgradeTarget, UpgradeOperation,
    UpgradePlan,
};

pub const UNMANAGED_SERVICE: &str = "service_not_installed_by_setup";
pub(super) const UNMANAGED_SENTENCE: &str =
    "CortexKit Setup didn't install this service, so ck can't update it. Starting the update again won't help.";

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
