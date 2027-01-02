use std::{path::Path, time::Duration};

use cortexkit_restore::folder::{PROGRESS_NAME, REFUSED_NAME};

use super::{ControlHandler, RuntimeOwner, CREDENTIAL_VAULT};
use crate::supervise::ModuleState;

const FIRST_REPORT: Duration = Duration::from_secs(30);

pub(super) enum Vault {
    AvailableOrAbsent,
    Starting,
    Locked(String),
}

impl ControlHandler {
    pub(super) fn restore_vault(&self, owner: &RuntimeOwner) -> Vault {
        let Some(vault) = self.supervisor.get(CREDENTIAL_VAULT) else {
            return Vault::AvailableOrAbsent;
        };
        let Ok(status) = vault.status() else {
            return Vault::AvailableOrAbsent;
        };
        let health = status.health;
        if status.process_alive {
            if let Some(reason) = health
                .metrics
                .as_ref()
                .and_then(|metrics| metrics["locked"].as_str())
            {
                return Vault::Locked(wait_sentence(reason, health.summary.as_deref()));
            }
        }
        // Boot registers configured modules before starting them. Give an enabled
        // vault a chance to answer once, but not a vault that has stopped or failed.
        if owner.restore.started_at.elapsed() < FIRST_REPORT
            && health.last_probe_ms.is_none()
            && vault.configured_enabled().unwrap_or(false)
            && !status.stopped_on_request
            && (status.process_alive
                || matches!(
                    status.state,
                    ModuleState::Starting | ModuleState::Restarting
                )
                || (status.spawned_at_ms.is_none() && status.state == ModuleState::Stopped))
        {
            return Vault::Starting;
        }
        Vault::AvailableOrAbsent
    }
}

fn wait_sentence(reason: &str, summary: Option<&str>) -> String {
    if reason == "password_needed" {
        return "The Credential Vault is locked. Enter its password with `ck auth unlock`. The restore then goes on by itself.".into();
    }
    let closed = summary.map_or_else(
        || format!("The Credential Vault is closed on this computer ({reason})."),
        str::to_owned,
    );
    format!("{closed} The restore goes on by itself when the vault is open.")
}

/// Discard the old answer while the restore holds the part stopped. Preserve
/// the handoff that tells the next process to take over the restored data.
pub(super) fn clear_start_answer(data: &Path) -> std::io::Result<()> {
    let folder = match subc_os::open_directory_nofollow_all(data) {
        Ok(folder) => folder,
        Err(subc_os::OpenRegularError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(())
        }
        Err(error) => return Err(std::io::Error::other(error)),
    };
    for name in [REFUSED_NAME, PROGRESS_NAME] {
        #[cfg(unix)]
        let removed = rustix::fs::unlinkat(&folder, name, rustix::fs::AtFlags::empty())
            .map_err(std::io::Error::from);
        #[cfg(windows)]
        let removed = std::fs::remove_file(subc_os::retained_directory_path(&folder)?.join(name));
        if let Err(error) = removed {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
    }
    Ok(())
}
