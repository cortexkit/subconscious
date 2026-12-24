//! Starts servers with limited Access through the shared sandbox launcher, and
//! finds out which Access choices this computer can enforce.
//!
//! The adapter never applies a sandbox to itself or a child. It describes the
//! confinement, hands that to `ck-sandbox-launch`, and starts nothing when the
//! launcher is missing or reports a failure.

#[cfg(unix)]
mod launch;
#[cfg(unix)]
mod profile;

#[cfg(unix)]
pub(crate) use profile::ServerPlaces;

#[cfg(unix)]
use std::path::Path;
use std::{
    ffi::OsString,
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::Serialize;

use crate::{adapter::Changes, registry::Access, sandbox_lists};

/// The launcher's file name beside the adapter's own executable.
const LAUNCHER_FILE_NAME: &str = "ck-sandbox-launch";

/// The launcher exits with this when it did not start the program.
pub(crate) const LAUNCHER_FAILED_EXIT_CODE: i32 = cortexkit_sandbox::SANDBOX_UNAVAILABLE_EXIT_CODE;

/// How long the launcher may take to report success or a reason. Applying a
/// sandbox takes milliseconds; a launcher still silent after this is stuck.
const LAUNCH_REPORT_BUDGET: Duration = Duration::from_secs(10);

/// Looks up one variable of the adapter's own environment.
pub type EnvironmentLookup = Arc<dyn Fn(&str) -> Option<OsString> + Send + Sync>;

/// What confinement needs to know about this computer. Production uses
/// [`SandboxHost::current`]; tests build one that points at their own folders.
#[derive(Clone)]
pub struct SandboxHost {
    /// Where the launcher must be. The file may be missing.
    pub launcher: Option<PathBuf>,
    /// The home folder in use, then any other home folder of the same person.
    pub homes: Vec<PathBuf>,
    /// The adapter's own environment, which can move private files.
    pub environment: EnvironmentLookup,
    /// CortexKit's data and settings folders as the adapter resolved them.
    pub cortexkit_folders: Vec<PathBuf>,
    /// The per-user folder that holds the desktop session's sockets on Linux.
    pub runtime_folders: Vec<PathBuf>,
    /// The daemon's connection file, which holds the key to connect to it.
    pub connection_file: Option<PathBuf>,
    pub launch_report_budget: Duration,
    /// Whether every server runs as the person here, as on Windows, where
    /// nothing can limit a server's Access.
    pub runs_servers_as_the_person: bool,
}

impl SandboxHost {
    /// This computer, as the running adapter sees it.
    pub fn current() -> Self {
        let mut homes: Vec<PathBuf> = std::env::var_os("HOME")
            .map(PathBuf::from)
            .into_iter()
            .collect();
        // A changed `HOME` must not leave the account's own keys readable.
        #[cfg(unix)]
        homes.extend(subc_os::real_user_home_dir());
        homes.retain(|home| home.is_absolute());
        homes.dedup();
        let resolved = [
            cortexkit_store_types::resolve_data_home(),
            cortexkit_store_types::resolve_config_home(),
        ]
        .map(|home| PathBuf::from(home).join("cortexkit"));
        #[cfg(target_os = "linux")]
        let runtime_folders = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|folder| folder.is_absolute())
            .into_iter()
            .chain([PathBuf::from(format!(
                "/run/user/{}",
                subc_os::effective_uid()
            ))])
            .collect();
        #[cfg(not(target_os = "linux"))]
        let runtime_folders = Vec::new();
        Self {
            launcher: launcher_beside_this_program(),
            homes,
            environment: Arc::new(|name| std::env::var_os(name)),
            cortexkit_folders: resolved.to_vec(),
            runtime_folders,
            connection_file: None,
            launch_report_budget: LAUNCH_REPORT_BUDGET,
            runs_servers_as_the_person: cfg!(windows),
        }
    }
}

impl fmt::Debug for SandboxHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SandboxHost")
            .field("launcher", &self.launcher)
            .finish_non_exhaustive()
    }
}

/// Only the folder of the running executable is trusted to hold the launcher.
/// A search along `PATH` or an override could name any program, and that
/// program would then decide whether a server is confined.
fn launcher_beside_this_program() -> Option<PathBuf> {
    let program = std::env::current_exe().ok()?;
    // The adapter may be started through a link in another folder.
    let program = program.canonicalize().unwrap_or(program);
    Some(program.parent()?.join(LAUNCHER_FILE_NAME))
}

/// Whether this computer can start a server with one Access choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccessChoice {
    pub access: Access,
    pub available: bool,
    /// Absent when available, or when the check failed for no known reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<AccessReason>,
}

/// Why an Access choice can't be used on this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessReason {
    WindowsRunsAsYou,
    BubblewrapMissing,
    /// Before 0.8.0, which can't keep the server from making namespaces of its own.
    BubblewrapTooOld,
    UserNamespacesBlocked,
    LandlockUnavailable,
    LauncherMissing,
    NetworkOffUnenforceable,
}

/// The two limited choices, in the order they are offered.
type Limited = (
    Result<(), Option<AccessReason>>,
    Result<(), Option<AccessReason>>,
);

fn choices((internet, offline): Limited) -> Vec<AccessChoice> {
    let limited = [
        (Access::FoldersInternet, internet),
        (Access::FoldersOffline, offline),
    ]
    .map(|(access, result)| AccessChoice {
        access,
        available: result.is_ok(),
        reason: result.err().flatten(),
    });
    limited
        .into_iter()
        .chain([AccessChoice {
            access: Access::Full,
            available: true,
            reason: None,
        }])
        .collect()
}

/// Shared by every server's start and by the availability report.
pub(crate) struct Confinement {
    host: SandboxHost,
    probed: Mutex<Option<Vec<AccessChoice>>>,
    /// What readers were last told, to notice when the answer changes.
    last_known: Mutex<Option<Vec<AccessChoice>>>,
    changes: Changes,
    /// Held while the crate's probe runs its own launchers. That probe does not
    /// take this process's child-creation lock, so without this a start could
    /// briefly share its descriptors with a probe's child.
    #[cfg(unix)]
    launching: tokio::sync::Mutex<()>,
}

impl Confinement {
    pub(crate) fn new(host: SandboxHost, changes: Changes) -> Self {
        Self {
            host,
            probed: Mutex::new(None),
            last_known: Mutex::new(None),
            changes,
            #[cfg(unix)]
            launching: tokio::sync::Mutex::new(()),
        }
    }

    /// The choices when they are known without starting a program.
    pub(crate) fn known_access_choices(&self) -> Option<Vec<AccessChoice>> {
        let known = self.look_up_access_choices();
        let mut last_known = self.last_known.lock().expect("access choices lock");
        if *last_known != known {
            last_known.clone_from(&known);
            drop(last_known);
            self.changes.note();
        }
        known
    }

    fn look_up_access_choices(&self) -> Option<Vec<AccessChoice>> {
        if self.host.runs_servers_as_the_person {
            let refused = Err(Some(AccessReason::WindowsRunsAsYou));
            return Some(choices((refused, refused)));
        }
        // Looked up each time: an update can add the launcher while the
        // adapter runs, and the check costs one file lookup.
        if self.launcher().is_none() {
            let missing = Err(Some(AccessReason::LauncherMissing));
            return Some(choices((missing, missing)));
        }
        self.probed.lock().expect("access choices lock").clone()
    }

    /// The launcher's path, if the file is there.
    pub(crate) fn launcher(&self) -> Option<PathBuf> {
        self.host
            .launcher
            .as_ref()
            .filter(|launcher| launcher.is_file())
            .cloned()
    }

    pub(crate) fn remember(&self, choices: Vec<AccessChoice>) {
        *self.probed.lock().expect("access choices lock") = Some(choices);
        // Looking them up tells watchers if the answer is a new one.
        self.known_access_choices();
    }

    pub(crate) fn protect_connection_file(&mut self, path: PathBuf) {
        self.host.connection_file = Some(path);
    }
}

#[cfg(windows)]
impl Confinement {
    pub(crate) async fn access_choices(self: &Arc<Self>) -> Vec<AccessChoice> {
        self.known_access_choices()
            .expect("Windows needs no probe for its Access choices")
    }

    pub(crate) fn probe_in_background(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async {})
    }
}

#[cfg(unix)]
impl Confinement {
    /// Ordered choices with the reason for each one that can't be used. The
    /// first call may run short probes; later calls use the remembered result.
    pub(crate) async fn access_choices(self: &Arc<Self>) -> Vec<AccessChoice> {
        match self.known_access_choices() {
            Some(known) => known,
            None => self.probe(false).await,
        }
    }

    /// Start a probe without waiting for it, so a health report stays quick. It
    /// finishes even if nobody waits for the returned task.
    pub(crate) fn probe_in_background(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let confinement = Arc::clone(self);
        tokio::spawn(async move { drop(confinement.probe(false).await) })
    }

    /// Check again when a real start disagrees with the remembered result:
    /// bubblewrap can be installed or removed while the adapter runs.
    pub(crate) fn note_start(self: &Arc<Self>, access: Access, outcome: Result<(), Refusal>) {
        let started = match outcome {
            Ok(()) => true,
            Err(Refusal::AccessUnavailable(_)) => false,
            // The other failures say nothing about what the computer supports.
            Err(_) => return,
        };
        let remembered = self
            .probed
            .lock()
            .expect("access choices lock")
            .as_ref()
            .and_then(|choices| choices.iter().find(|choice| choice.access == access))
            .map(|choice| choice.available);
        if remembered.is_some_and(|available| available != started) {
            let confinement = Arc::clone(self);
            tokio::spawn(async move { confinement.probe(true).await });
        }
    }

    async fn probe(self: &Arc<Self>, again: bool) -> Vec<AccessChoice> {
        let _launching = self.launching.lock().await;
        if !again {
            if let Some(known) = self.known_access_choices() {
                return known;
            }
        }
        let Some(launcher) = self.launcher() else {
            return self
                .known_access_choices()
                .expect("a missing launcher needs no probe");
        };
        let probed = tokio::task::spawn_blocking(move || choices(probe_limited(&launcher)))
            .await
            .unwrap_or_else(|_| choices((Err(None), Err(None))));
        self.remember(probed.clone());
        probed
    }
}

#[cfg(unix)]
fn probe_limited(launcher: &Path) -> Limited {
    let probed = cortexkit_sandbox::probe(launcher);
    let reason = |result: Result<(), cortexkit_sandbox::FailureReason>| {
        result.map_err(|reason| known_reason(reason.code()))
    };
    let (internet, offline) = (reason(probed.network_on), reason(probed.network_off));
    #[cfg(target_os = "linux")]
    let internet = with_bubblewrap(bubblewrap_works(), internet, offline);
    (internet, offline)
}

#[cfg(unix)]
fn known_reason(code: &str) -> Option<AccessReason> {
    Some(match code {
        "bubblewrap_missing" => AccessReason::BubblewrapMissing,
        "bubblewrap_too_old" => AccessReason::BubblewrapTooOld,
        "user_namespaces_blocked" => AccessReason::UserNamespacesBlocked,
        "landlock_unavailable" => AccessReason::LandlockUnavailable,
        "network_off_unenforceable" => AccessReason::NetworkOffUnenforceable,
        _ => return None,
    })
}

/// The choice with internet needs bubblewrap, too. Why it doesn't work is known
/// best from the offline probe: nothing but bubblewrap can turn the network off,
/// so that probe never falls back and names a bubblewrap that is too old.
#[cfg(any(target_os = "linux", test))]
fn with_bubblewrap(
    bubblewrap: Result<(), Option<AccessReason>>,
    internet: Result<(), Option<AccessReason>>,
    offline: Result<(), Option<AccessReason>>,
) -> Result<(), Option<AccessReason>> {
    match (bubblewrap, offline) {
        (Err(_), Err(Some(AccessReason::BubblewrapTooOld))) => {
            Err(Some(AccessReason::BubblewrapTooOld))
        }
        (bubblewrap, _) => bubblewrap.and(internet),
    }
}

/// The crate's launch probe also accepts Landlock without bubblewrap. That is
/// not enough here: Landlock can't stop a connection to a Unix socket, so the
/// server could still use the person's ssh agent.
#[cfg(target_os = "linux")]
fn bubblewrap_works() -> Result<(), Option<AccessReason>> {
    use cortexkit_sandbox::NativeBackend::{Bubblewrap, BubblewrapLandlock};

    match cortexkit_sandbox::probe_native().backend {
        Ok(Bubblewrap | BubblewrapLandlock) => Ok(()),
        Err(reason) if reason.code() == "landlock_unavailable" => {
            Err(Some(AccessReason::LandlockUnavailable))
        }
        // The probe does not recognise the message every distribution's
        // bubblewrap prints when namespaces are blocked, so it can answer with
        // a general failure. An installed bubblewrap that can't start its empty
        // sandbox is being refused by the kernel or the system's policy.
        _ if Path::new("/usr/bin/bwrap").exists() => Err(Some(AccessReason::UserNamespacesBlocked)),
        _ => Err(Some(AccessReason::BubblewrapMissing)),
    }
}

/// Why a server with limited Access did not start. The text is a fixed code,
/// never anything the launcher or the server wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))]
pub(crate) enum Refusal {
    /// This computer can't enforce the chosen Access.
    AccessUnavailable(&'static str),
    /// The sandbox could not be set up or was not confirmed.
    SandboxFailed(&'static str),
    /// The sandbox was applied and the server's program could not be started.
    ProgramFailed,
}

/// Agent variables are removed even when the server's own settings name them:
/// they lead to a key the server could use without reading it.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn prepare_environment(
    environment: &mut std::collections::BTreeMap<OsString, OsString>,
) -> Result<(), Refusal> {
    for name in sandbox_lists::AGENT_VARIABLES {
        environment.remove(std::ffi::OsStr::new(name));
    }
    // The launcher starts with this environment before it is confined.
    if environment
        .keys()
        .any(|name| sandbox_lists::changes_program_loading(&name.to_string_lossy()))
    {
        return Err(Refusal::SandboxFailed("loader_environment"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{with_bubblewrap, AccessReason::*};

    #[cfg(unix)]
    #[test]
    fn every_reason_that_a_person_can_do_something_about_is_known() {
        use cortexkit_sandbox::FailureReason;

        for (code, reason) in [
            (FailureReason::BubblewrapMissing, BubblewrapMissing),
            (FailureReason::BubblewrapTooOld, BubblewrapTooOld),
            (FailureReason::UserNamespacesBlocked, UserNamespacesBlocked),
            (FailureReason::LandlockUnavailable, LandlockUnavailable),
            (
                FailureReason::NetworkOffUnenforceable,
                NetworkOffUnenforceable,
            ),
        ] {
            assert_eq!(super::known_reason(code.code()), Some(reason));
        }
        assert_eq!(super::known_reason("rule_rejected"), None);
    }

    #[test]
    fn an_old_bubblewrap_is_named_for_both_choices() {
        // The probe only knows that bubblewrap is there and doesn't work.
        assert_eq!(
            with_bubblewrap(
                Err(Some(UserNamespacesBlocked)),
                Ok(()),
                Err(Some(BubblewrapTooOld))
            ),
            Err(Some(BubblewrapTooOld))
        );
        // Without bubblewrap, Landlock alone isn't enough.
        assert_eq!(
            with_bubblewrap(
                Err(Some(BubblewrapMissing)),
                Ok(()),
                Err(Some(BubblewrapMissing))
            ),
            Err(Some(BubblewrapMissing))
        );
        assert_eq!(with_bubblewrap(Ok(()), Ok(()), Ok(())), Ok(()));
    }
}
