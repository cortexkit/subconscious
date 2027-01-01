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
    operator_prompt, settings_protection, setup_steps, CutOff, Unfinished,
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
#[derive(Clone, Copy)]
pub(in super::super) enum Installation {
    /// There is none, or a setup or an update works on it now.
    NothingToSay,
    CutOff,
    Installed {
        vault: bool,
    },
}

pub(in super::super) fn installation() -> Option<Installation> {
    let root = setup::data_directory().ok()?;
    from_files(setup::unfinished(&root).ok()?)
}

/// The same for the Setup that is starting: the `ck` that the installer has just
/// placed for it is no Setup that was cut off.
pub(in super::super) fn installation_at_setup() -> Option<Installation> {
    let root = setup::data_directory().ok()?;
    from_files(match setup::unfinished(&root).ok()? {
        Some(Unfinished::CutOff(CutOff::Setup)) if setup::waits_for_setup(&root).ok()? => None,
        unfinished => unfinished,
    })
}

fn from_files(unfinished: Option<Unfinished>) -> Option<Installation> {
    Some(match unfinished {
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

/// What one look found, if it could tell.
type Seen = Option<Option<LeftOver>>;

/// Everything is looked at side by side, and `ck` waits no longer than `limit`.
/// An empty list says that nothing is missing. `None` says that nobody knows:
/// there is no installation, a setup works on it now, or something couldn't be
/// read and nothing else was found.
pub(super) async fn look(
    connection: Option<&Path>,
    limit: Duration,
    vault_health: &mut Option<serde_json::Value>,
) -> Option<Vec<LeftOver>> {
    let deadline = Instant::now() + limit;
    let installation = in_time(deadline, on_thread(installation)).await?;
    look_at(installation, connection, deadline, vault_health, None).await
}

impl Installation {
    pub(in super::super) fn left_over(&self) -> Option<LeftOver> {
        match self {
            Self::CutOff => Some(LeftOver::CutOff),
            Self::Installed { vault: false } => Some(LeftOver::NoVault),
            _ => None,
        }
    }
}

pub(in super::super) async fn look_at(
    installation: Installation,
    connection: Option<&Path>,
    deadline: Instant,
    vault_health: &mut Option<serde_json::Value>,
    known_vault: Option<&Vault>,
) -> Option<Vec<LeftOver>> {
    if matches!(installation, Installation::NothingToSay) {
        return None;
    }
    let mut left: Vec<_> = installation.left_over().into_iter().collect();
    let protection = (app_protection::read() == Protection::Off).then(|| LeftOver::Protection {
        app: app_protection::app_is_installed(),
    });
    let time_left = deadline.saturating_duration_since(Instant::now());
    let account_deadline = deadline.into_std();
    let (confirm, limits, [vault, safety, models, settings], added, missing_parts) = tokio::join!(
        in_time(
            deadline,
            on_thread(|| Some(operator_prompt::missing().and_then(LeftOver::confirm)))
        ),
        in_time(deadline, on_thread(move || limits_within(time_left))),
        from_service(deadline, connection, vault_health, known_vault),
        // An account program that is older, offline or slow says nothing about it,
        // and that isn't worth a doubt about everything else.
        in_time(
            deadline,
            on_thread(move || subc_core::doctor::added_not_used(account_deadline))
        ),
        async {
            if setup::installation_use::OWN_APPS_OFFERED {
                in_time(
                    deadline,
                    on_thread(|| {
                        let root = setup::data_directory().ok()?;
                        setup::installation_use::missing_small_parts(&root).ok()
                    }),
                )
                .await
                .unwrap_or_default()
            } else {
                Vec::new()
            }
        },
    );
    let seen = [
        vault,
        confirm,
        Some(protection),
        limits,
        safety,
        models,
        settings,
    ];
    let everything = seen.iter().all(Option::is_some);
    left.extend(seen.into_iter().flatten().flatten());
    left.extend(added.map(|added| LeftOver::ComputerAdded { by: added.by }));
    let has_vault_missing = left.contains(&LeftOver::NoVault);
    left.extend(
        missing_parts
            .into_iter()
            .filter(|part| !has_vault_missing || *part != setup::Component::Claustrum)
            .map(LeftOver::MissingPart),
    );
    (everything || !left.is_empty()).then_some(left)
}

fn limits_within(limit: Duration) -> Seen {
    let started = std::time::Instant::now();
    let found = setup_steps::find_within(limit).map(|needed| needed.left_over());
    // An Agent Foundational Toolkit that was stopped for being slow looks like one that misses
    // nothing. It gets a little less than `limit`, so that it can be stopped.
    let stopped = started.elapsed() + setup_steps::TIME_TO_STOP >= limit;
    (found.is_some() || !stopped).then_some(found)
}

/// The vault, safety level, search models and Settings protection need a service.
async fn from_service(
    deadline: Instant,
    connection: Option<&Path>,
    vault_health: &mut Option<serde_json::Value>,
    known_vault: Option<&Vault>,
) -> [Seen; 4] {
    let named = connection.map(Path::to_owned);
    // Found once for all, so that each look reaches the same service.
    let found = on_thread(move || discover_connection_file_quiet(named.as_deref()).ok());
    let Some(connection) = in_time(deadline, found).await.map(|found| found.path) else {
        return [None, None, None, None];
    };
    let for_settings = connection.clone();
    let (vault, no_level, no_models, settings) = tokio::join!(
        in_time(deadline, vault(&connection, vault_health, known_vault)),
        in_time(deadline, async {
            Some(safety_cli::nobody_was_asked(Some(&connection)).await)
        }),
        in_time(deadline, async {
            Some(synapse::model_left_over(&connection).await)
        }),
        in_time(deadline, on_thread(move || settings(&for_settings))),
    );
    [
        vault,
        no_level.map(|missing| missing.then_some(LeftOver::SafetyLevel)),
        no_models,
        settings,
    ]
}

fn settings(connection: &Path) -> Seen {
    use settings_protection::Standing;

    // Standing asks for a plan only when status says protection has never been on.
    match settings_protection::standing(Some(connection)) {
        Standing::Ready => Some(Some(LeftOver::SettingsProtection)),
        Standing::Unknown => None,
        Standing::On { .. }
        | Standing::TurnedOff
        | Standing::NotStandard(_)
        | Standing::NobodyToAsk(_)
        | Standing::Unreadable => Some(None),
    }
}

async fn vault(
    connection: &Path,
    vault_health: &mut Option<serde_json::Value>,
    known: Option<&Vault>,
) -> Seen {
    let Some(program) = vault_lock::vault_program() else {
        return Some(None);
    };
    let looked;
    let state = match known {
        Some(state) => state,
        None => {
            let found = discover_connection_file_quiet(Some(connection)).ok()?;
            let mut client = CkClient::connect(found).await.ok()?;
            let (state, report) = vault_lock::answer_with_health(&mut client).await?;
            if state.is_closed() {
                *vault_health = Some(report);
            }
            looked = state;
            &looked
        }
    };
    match state {
        Vault::PasswordNeeded => Some(Some(LeftOver::VaultLocked)),
        Vault::Closed(summary) => Some(Some(LeftOver::VaultClosed(summary.clone()))),
        Vault::Open | Vault::New => Some(
            recovery::what_is_missing(&program, connection)
                .await
                .map(LeftOver::RecoveryKey),
        ),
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
