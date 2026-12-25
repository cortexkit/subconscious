//! What a setup left undone on this computer, for `ck stack status`: at any time
//! later, without starting a setup. Each look is the one that setup itself makes
//! before it takes the thing up.
//!
//! Nobody is asked, nothing is written, and no program is started that could open a
//! window. What isn't known in time is left out.

use std::{future::Future, path::Path, time::Duration};

use subc_core::setup::{
    self,
    app_protection::{self, Protection},
    left_over::LeftOver,
    operator_prompt, setup_steps, CutOff, Unfinished,
};
use tokio::{
    sync::oneshot,
    time::{timeout_at, Instant},
};

use super::super::{
    ck_setup_cli::{recovery, synapse},
    connection_choice::discover_connection_file_quiet,
    safety_cli,
    vault_lock::{self, Vault},
    CkClient,
};

/// What the installation's own files say.
enum Installation {
    /// There is none, or a setup or an update works on it now.
    NothingToSay,
    CutOff,
    Installed {
        vault: bool,
    },
}

fn installation() -> Option<Installation> {
    let root = setup::data_directory().ok()?;
    Some(match setup::unfinished(&root).ok()? {
        Some(Unfinished::CutOff(CutOff::Setup)) => Installation::CutOff,
        // `ck upgrade` says what became of an update.
        Some(_) => Installation::NothingToSay,
        None if setup::dashboard_installed_binaries().ok()?.is_empty() => {
            Installation::NothingToSay
        }
        None => Installation::Installed {
            vault: vault_lock::vault_program().is_some(),
        },
    })
}

/// Everything is looked at side by side, and `ck` waits no longer than `limit`.
pub(super) async fn look(connection: Option<&Path>, limit: Duration) -> Vec<LeftOver> {
    let deadline = Instant::now() + limit;
    let mut left = Vec::new();
    match in_time(deadline, on_thread(installation)).await {
        None | Some(Installation::NothingToSay) => return left,
        Some(Installation::CutOff) => left.push(LeftOver::CutOff),
        Some(Installation::Installed { vault: false }) => left.push(LeftOver::NoVault),
        Some(Installation::Installed { vault: true }) => {}
    }
    let protection = (app_protection::read() == Protection::Off).then(|| LeftOver::Protection {
        app: app_protection::app_is_installed(),
    });
    let time_left = deadline.saturating_duration_since(Instant::now());
    let (confirm, limits, [vault, safety, models]) = tokio::join!(
        in_time(
            deadline,
            on_thread(|| operator_prompt::missing().and_then(LeftOver::confirm))
        ),
        in_time(
            deadline,
            on_thread(move || setup_steps::find_within(time_left).map(|_| LeftOver::Limits))
        ),
        from_service(deadline, connection),
    );
    left.extend(
        [vault, confirm, protection, limits, safety, models]
            .into_iter()
            .flatten(),
    );
    left
}

/// The vault, the safety level and the search models. Nothing without a service.
async fn from_service(deadline: Instant, connection: Option<&Path>) -> [Option<LeftOver>; 3] {
    let named = connection.map(Path::to_owned);
    // Found once for all, so that each look reaches the same service.
    let found = on_thread(move || discover_connection_file_quiet(named.as_deref()).ok());
    let Some(connection) = in_time(deadline, found).await.map(|found| found.path) else {
        return [None, None, None];
    };
    let (vault, no_level, no_models) = tokio::join!(
        in_time(deadline, vault(&connection)),
        in_time(deadline, async {
            Some(safety_cli::nobody_was_asked(Some(&connection)).await)
        }),
        in_time(deadline, async {
            Some(synapse::models_are_missing(Some(&connection)).await)
        }),
    );
    [
        vault,
        (no_level == Some(true)).then_some(LeftOver::SafetyLevel),
        (no_models == Some(true)).then_some(LeftOver::SearchModels),
    ]
}

async fn vault(connection: &Path) -> Option<LeftOver> {
    let program = vault_lock::vault_program()?;
    let found = discover_connection_file_quiet(Some(connection)).ok()?;
    let mut client = CkClient::connect(found).await.ok()?;
    match vault_lock::answer(&mut client).await? {
        Vault::Locked => Some(LeftOver::VaultLocked),
        Vault::Open => recovery::what_is_missing(&program, connection)
            .await
            .map(LeftOver::RecoveryKey),
        Vault::Unknown => None,
    }
}

async fn in_time<T>(deadline: Instant, look: impl Future<Output = Option<T>>) -> Option<T> {
    timeout_at(deadline, look).await.ok().flatten()
}

/// A look that blocks. `ck` doesn't wait for its thread when it ends.
async fn on_thread<T: Send + 'static>(
    look: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (send, answer) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = send.send(look());
    });
    answer.await.ok().flatten()
}
