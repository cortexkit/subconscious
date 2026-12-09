use std::{fs, io, path::Path};

use async_trait::async_trait;
use serde_json::json;
use subc_client_rs::{HandlerOutcome, ModuleHandler, RequestCtx};
use subc_protocol::session::{HealthReport, HealthStatus};

use crate::{
    bootstrap::store::{ACCOUNT_FILE, FED_ACCOUNT_FILE, OWN_USERS_FILE},
    federation::hub::record::HUB_RECORD_FILE,
};

const CODE: &str = "bus_in_roaming_folder";
const SUMMARY: &str =
    "The message bus store is still in the Windows Roaming folder. Run `ck hub help windows-roaming`";

pub(super) struct RoamingStore;

pub(super) fn detect(local: &Path, roaming: &Path, overridden: bool) -> Option<RoamingStore> {
    (!overridden && !has_store(local) && has_store(roaming)).then_some(RoamingStore)
}

fn has_store(root: &Path) -> bool {
    // A folder alone is not a store. Count damaged or unreadable records as
    // existing state too; a failed read must not justify starting from scratch.
    [ACCOUNT_FILE, HUB_RECORD_FILE, FED_ACCOUNT_FILE, OWN_USERS_FILE]
        .iter()
        .any(|file| {
            !matches!(fs::symlink_metadata(root.join(file)), Err(e) if e.kind() == io::ErrorKind::NotFound)
        })
}

#[cfg(windows)]
pub(super) fn windows_refusal(local: &Path) -> Option<RoamingStore> {
    use std::{env, path::PathBuf};

    let env_path = |key| {
        env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let profile = env_path("USERPROFILE");
    // Check only the default Local App Data tier, not the shared resolver's
    // fallback to HOME when the Windows profile variables are missing.
    env_path("LOCALAPPDATA").or(profile.clone())?;
    let roaming =
        env_path("APPDATA").or_else(|| profile.map(|home| home.join("AppData").join("Roaming")))?;
    if !roaming.is_absolute() {
        return None;
    }
    detect(
        local,
        &roaming.join("cortexkit").join(crate::MODULE_ID),
        env_path("XDG_DATA_HOME").is_some(),
    )
}

impl RoamingStore {
    fn refuse(&self) -> HandlerOutcome {
        HandlerOutcome::ErrorWithDetail {
            code: CODE.into(),
            message: SUMMARY.into(),
            detail: json!({"class": "permanent"}),
        }
    }
}

#[async_trait]
impl ModuleHandler for RoamingStore {
    async fn handle(&self, _ctx: RequestCtx, _body: Vec<u8>) -> HandlerOutcome {
        self.refuse()
    }

    async fn health(&self) -> HealthReport {
        HealthReport {
            status: HealthStatus::Failing,
            detail: None,
            metrics: Some(json!({"startup_refusal": CODE})),
            summary: Some(SUMMARY.into()),
        }
    }
}

#[cfg(test)]
mod tests;
