//! Recover the transaction left by an installer, without resuming its plan.

use super::{
    apply::user_home,
    install_journal::system::{self, KeeperRecovery},
    install_lock::{self, InstallHold},
    protected::Decision,
    runtime::{session_runtime_paths, RuntimePlatform, SystemCommandRunner},
    update_run::{self, UpdateRun},
    upgrade, upgrade_backup, ModuleControl,
};
use crate::apart::{self, Request};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};
use subc_daemon::update_runs as records;

const PREFIX: &str = ".keeper-";

#[derive(Serialize, Deserialize)]
struct Work {
    run: Option<String>,
    connection: Option<PathBuf>,
    ck: Option<PathBuf>,
}

fn lock_wait() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("CK_TEST_KEEPER_LOCK_WAIT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    install_lock::WAIT
}

pub fn is_token(token: &str) -> bool {
    apart::is_token(token)
}

/// The keeper of an update that runs. It acts only if the update's process ends
/// before [`Self::let_go`].
#[must_use]
pub struct Keeper(Option<Request>);

impl Keeper {
    /// The update has ended by itself, well or not, and has said so. What it left
    /// open is for the next command: a keeper that still tried then would only be
    /// in the way of whoever looks next.
    pub fn let_go(self) {
        if let Some(request) = self.0 {
            request.remove();
        }
    }
}

pub fn start(
    connection: Option<&Path>,
    run: Option<&UpdateRun>,
    args: impl FnOnce(&str) -> Vec<OsString>,
) -> Keeper {
    #[cfg(feature = "test-support")]
    if std::env::var_os("CK_TEST_NO_KEEPER").is_some() {
        return Keeper(None);
    }
    let Some(root) = upgrade::current_install() else {
        return Keeper(None);
    };
    let Ok(Some(ck)) = upgrade::installed_ck(&root) else {
        return Keeper(None);
    };
    if !ck.is_file() {
        return Keeper(None);
    }
    let work = Work {
        run: run.map(|run| run.id().to_owned()),
        connection: connection.and_then(|path| std::path::absolute(path).ok()),
        ck: Some(ck.clone()),
    };
    let started = Request::create(&root, PREFIX, &work).and_then(|request| {
        // Use the installed name, which the installer can rename even while it
        // runs. If a Windows job won't let the keeper leave and kills it too,
        // the next command still recovers the installation as before.
        request.start(&ck, args).map(|_| request)
    });
    Keeper(match started {
        Ok(request) => Some(request),
        Err(error) => {
            tracing::debug!(%error, "could not start the install keeper");
            None
        }
    })
}

pub fn run(token: &str, vault_locked: impl Fn(Option<&Path>) -> bool) -> Result<(), String> {
    if !is_token(token) {
        return Ok(());
    }
    let Ok(root) = upgrade::load_current_inventory_root() else {
        return Ok(());
    };
    #[cfg(feature = "test-support")]
    if let Some(marker) = std::env::var_os("CK_TEST_KEEPER_PID") {
        let _ = std::fs::write(marker, format!("{}\n", std::process::id()));
    }
    let request = Request::of(&root, PREFIX, token);
    let Some(work) = request.take_after_asker::<Work>() else {
        return Ok(());
    };
    let manifest = root.join("installer-manifest.json");
    if !upgrade_backup::recovery_pending(&root)? {
        return Ok(());
    }
    #[cfg(feature = "test-support")]
    if let Some(gate) = std::env::var_os("CK_TEST_KEEPER_LOCK_GATE").map(PathBuf::from) {
        use std::{fs, thread, time::Instant};
        let deadline = Instant::now() + Duration::from_secs(30);
        fs::write(&gate, []).map_err(|error| error.to_string())?;
        while !gate.with_extension("go").exists() {
            if Instant::now() >= deadline {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    let Ok(_hold) = InstallHold::take_installed_within(&manifest, "install recovery", lock_wait())
    else {
        return Ok(());
    };
    if !upgrade_backup::recovery_pending(&root)? {
        return Ok(());
    }
    if let Some(id) = work.run.as_deref() {
        let newest = records::ids(&root).map_err(|error| error.to_string())?;
        if newest.last().map(String::as_str) != Some(id) {
            return Ok(());
        }
    }
    let connection = work.connection.as_deref();
    if vault_locked(connection) {
        return Ok(());
    }

    let mut recovered = None;
    let recovery = system::keeper_recovery(&manifest)?;
    if matches!(recovery, KeeperRecovery::Bootstrap) {
        return Ok(());
    }
    if let KeeperRecovery::Journal { controls_modules } = recovery {
        // The manifest itself may be between renames. In that case the keeper
        // still knows the installed path recorded before the change began.
        let Some(ck) = upgrade::installed_ck(&root).ok().flatten().or(work.ck) else {
            return Ok(());
        };
        let platform = RuntimePlatform::current();
        let paths = session_runtime_paths(platform, &root.join("bin"), &user_home()?)?;
        let mut runner = SystemCommandRunner;
        let decision = Decision::before_upgrade(&root, platform, &paths, &mut runner)?;
        let control = ModuleControl::for_keeper(connection)?;
        if controls_modules && !decision.person_stopped() && control.check_keeper().is_err() {
            // Do not touch the part's journal if its recovery might ask. Bring
            // the service back if it was not deliberately stopped.
            if !decision.is_running() {
                let _ = decision.start_for_preflight(platform, &paths, &mut runner, None);
            }
            return Ok(());
        }
        upgrade::recover_upgrade_with_control(
            &ck,
            || control.connection().or(work.connection),
            Some((decision, control.clone())),
            &mut recovered,
        )?;
    } else {
        upgrade_backup::recover(&root, || Ok(()))?;
    }
    upgrade_backup::finish_stopped_halfway(&root)?;
    if let Some(id) = work.run {
        update_run::record_keeper_recovery(&root, &id, recovered)?;
    }
    Ok(())
}
