//! Replacing the running service by another version of it without stopping it,
//! so that running chats go on. `ck upgrade` and its undo do this where they
//! can, and restart the service otherwise.
//!
//! One function, [`why_not`], says beforehand whether it can be done. Both the
//! text for the person and the work itself ask it, so they can't differ.

use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use subc_control::upgrade_in_place::{UPGRADE_BUSY, UPGRADE_NOT_PREPARED};
use subc_protocol::error_codes::{OPERATOR_DECLINED, OPERATOR_PRESENCE_UNAVAILABLE};

use super::{
    install_journal::files,
    inventory::Inventory,
    presentation,
    protected::Lifecycle,
    runtime::{self, CommandRunner, RuntimePaths, RuntimePlatform},
    systemd_unit,
};

/// The running service, as it describes itself.
#[derive(Clone, Debug)]
pub struct RunningService {
    /// The file that it was started from, and that an upgrade replaces.
    pub executable: PathBuf,
    pub core_version: String,
    pub executable_sha256: String,
    /// It takes a published release without a question, unless this computer
    /// confirms every restart.
    pub takes_releases: bool,
    /// The digest of the program that handed over to it, which may come back.
    pub replaced_sha256: Option<String>,
}

/// Why the service won't be replaced in place. Nothing has changed then.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Refused {
    pub code: String,
    /// The service's `detail.reason`, for example which work made it busy.
    pub reason: Option<String>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.code)?;
        match &self.reason {
            Some(reason) => write!(out, " ({reason})"),
            None => Ok(()),
        }
    }
}

/// What became of a hand-over that was asked for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HandOver {
    /// The new program serves.
    Replaced,
    /// The new program serves, but it started anew and carried no module over.
    StartedAnew,
    /// The new program serves, and it holds a module back whose old process it
    /// can't settle.
    ModuleHeld,
    /// The old program serves on.
    StillOld(Refused),
    /// Nothing proves which of them serves. The hand-over may still go on.
    Unknown,
}

/// The connection to the running service. `ck` implements it with the parts of
/// `ck daemon upgrade --in-place --staged-sha256`.
pub trait InPlaceService: Send {
    /// `None` when no service answers, or one that can't be replaced in place.
    fn running(&mut self) -> Option<RunningService>;
    /// Get the approval to replace the service by the release with this digest.
    /// It lasts five minutes, and a new one ends the one before.
    fn prepare(&mut self, executable_sha256: &str) -> Result<(), Refused>;
    /// Hand over to the file that lies at the service's startup path now.
    fn commit(&mut self) -> HandOver;
    /// Look for more evidence after [`HandOver::Unknown`]. Takes about a minute.
    fn look_again(&mut self) -> HandOver;
}

/// The program that is to take over.
pub(crate) struct Candidate<'a> {
    pub sha256: &'a str,
    /// `None` when it is an older version that comes back.
    pub newer: Option<&'a str>,
    /// Where it will lie.
    pub destination: &'a Path,
}

/// Why the service can't be replaced in place by `candidate`, for the log, or
/// `None` when nothing speaks against it.
pub(crate) fn why_not(
    running: Option<&RunningService>,
    candidate: &Candidate<'_>,
) -> Option<String> {
    let Some(running) = running else {
        return Some("no service that can be replaced while it runs answers".into());
    };
    if !running.takes_releases {
        return Some("the running service doesn't take a release while it runs".into());
    }
    let same_file = |left: &Path, right: &Path| {
        let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
        left == right || real(left) == real(right)
    };
    if !same_file(&running.executable, candidate.destination) {
        return Some(format!(
            "the service runs from {}, and its new program goes to {}",
            running.executable.display(),
            candidate.destination.display()
        ));
    }
    let version = |text: &str| semver::Version::parse(text).ok();
    let admitted = match candidate.newer {
        Some(newer) => version(newer)
            .zip(version(&running.core_version))
            .is_some_and(|(newer, running)| newer.cmp_precedence(&running).is_gt()),
        None => running.replaced_sha256.as_deref() == Some(candidate.sha256),
    };
    (!admitted).then(|| {
        format!(
            "the program is neither newer than the running service {} nor the one it took over from",
            running.core_version
        )
    })
}

/// Whether the service can keep its loaded definition. The macOS launch policy
/// can be written to disk now and take effect the next time launchd loads it.
pub(super) fn definition_stays<R: CommandRunner>(
    platform: RuntimePlatform,
    lifecycle: Lifecycle,
    paths: &RuntimePaths,
    inventory: &Inventory,
    runner: &mut R,
) -> Result<bool, String> {
    if platform == RuntimePlatform::Windows || lifecycle.person_stopped() {
        return Ok(false);
    }
    let status = if matches!(lifecycle, Lifecycle::RestartPreserving(_)) {
        runtime::observe_preserving_login(platform, runner)?
    } else {
        runtime::observe(platform, runner)?
    };
    if !status.registered || !status.live {
        return Ok(false);
    }
    if platform == RuntimePlatform::Linux
        && systemd_unit::recorded_elsewhere(&paths.definition, inventory).is_some()
    {
        return Ok(false);
    }
    use sha2::{Digest, Sha256};
    let desired = runtime::updated_definition(platform, paths)?;
    let Some(current) = files::digest(&paths.definition)? else {
        return Ok(false);
    };
    let digest = |text: &str| format!("{:x}", Sha256::digest(text.as_bytes()));
    Ok(current == digest(&desired)
        || platform == RuntimePlatform::Macos
            && current == digest(&runtime::without_macos_process_type(&desired)))
}

/// Restart the modules that run one of these programs of the core release. The
/// new service carries a module over with the program it was started from, so a
/// new program doesn't run until then. A module that can't be restarted keeps
/// working with the old one.
pub(crate) fn restart_carried<'a>(
    control: &super::ModuleControl,
    programs: impl IntoIterator<Item = &'a str>,
) {
    let mut modules = std::collections::BTreeSet::new();
    for program in programs {
        match program {
            // Both message servers run the wrapper, and that runs the engine.
            "ck-nats-server" | "ck-nats-engine" => modules.extend(["nats-server", "nats-hub"]),
            _ => modules.extend(super::components::supervised_module_id(program)),
        }
    }
    for module in modules {
        if let Err(error) = control.restart(module, None) {
            presentation::log(error.failed(&format!("module restart {module}")));
        }
    }
}

/// The programs that belong to the service's own release, besides `ck`.
pub(crate) fn own_programs() -> &'static [&'static str] {
    super::components::component_binaries(super::Component::Core)
}

/// Why an undo can't bring the earlier program with this digest back without
/// stopping the service, or `None` when nothing speaks against it.
pub(crate) fn why_not_back(
    service: &mut dyn InPlaceService,
    sha256: &str,
) -> Result<Option<String>, String> {
    let root = super::data_directory()?;
    let platform = RuntimePlatform::current();
    let paths = runtime::session_runtime_paths(platform, &root.join("bin"), &super::user_home()?)?;
    let candidate = Candidate {
        sha256,
        newer: None,
        destination: &paths.daemon,
    };
    if let Some(why) = why_not(service.running().as_ref(), &candidate) {
        return Ok(Some(why));
    }
    let inventory = Inventory::load_snapshot(
        root.join("installer-manifest.json"),
        &super::PlatformObservation::current().to_string(),
    )?;
    let runner = &mut runtime::SystemCommandRunner;
    let lifecycle = super::protected::Decision::read(&root, platform, &paths, runner)?.lifecycle();
    let stays = definition_stays(platform, lifecycle, &paths, &inventory, runner)?;
    Ok((!stays).then(|| "the service manager needs another definition of the service".into()))
}

/// Hand over to the earlier program that an undo has put back, and restart the
/// modules that run one of `programs`.
pub(crate) fn hand_back(
    service: &mut dyn InPlaceService,
    approved: Approved,
    connection: Option<&Path>,
    programs: &std::collections::BTreeSet<String>,
) -> Ended {
    let ended = hand_over(service, approved, || {
        service_is_down(&mut runtime::SystemCommandRunner)
    });
    if ended == Ended::Done {
        match super::ModuleControl::new(connection, "ck upgrade --undo") {
            Ok(control) => restart_carried(&control, programs.iter().map(String::as_str)),
            Err(error) => presentation::log(error),
        }
    }
    ended
}

/// Whether the service manager says clearly that the service doesn't run.
pub(crate) fn service_is_down<R: CommandRunner>(runner: &mut R) -> bool {
    runtime::observe_preserving_login(RuntimePlatform::current(), runner)
        .is_ok_and(|status| !status.live)
}

/// How long a busy service is asked again. Most of what makes it busy, such as
/// a module that starts, is over within seconds.
const PATIENCE: Duration = Duration::from_secs(120);
/// How long to look for evidence after a hand-over that nobody confirmed. The
/// old service first lets modules finish their work, which can take ten
/// minutes.
const EVIDENCE: Duration = Duration::from_secs(15 * 60);

fn patience() -> Duration {
    test_wait("CK_TEST_IN_PLACE_PATIENCE_MS").unwrap_or(PATIENCE)
}

fn evidence() -> Duration {
    test_wait("CK_TEST_IN_PLACE_EVIDENCE_MS").unwrap_or(EVIDENCE)
}

#[cfg(feature = "test-support")]
fn test_wait(name: &str) -> Option<Duration> {
    std::env::var(name)
        .ok()?
        .parse()
        .ok()
        .map(Duration::from_millis)
}

#[cfg(not(feature = "test-support"))]
fn test_wait(_: &str) -> Option<Duration> {
    None
}

/// An approved replacement of the running service.
pub(crate) struct Approved {
    sha256: String,
    until: Instant,
}

/// What a request for the approval ended with.
pub(crate) enum Asked {
    Approved(Approved),
    /// The service is restarted instead.
    NotPossible,
    /// The person was asked and there is no yes. Restarting the service anyway
    /// would go against that.
    NotConfirmed,
}

/// Get the approval for the program with this digest. A busy service is asked
/// again for two minutes.
pub(crate) fn prepare(service: &mut dyn InPlaceService, sha256: &str) -> Asked {
    prepare_until(service, sha256, Instant::now() + patience())
}

fn prepare_until(service: &mut dyn InPlaceService, sha256: &str, until: Instant) -> Asked {
    loop {
        let refused = match service.prepare(sha256) {
            Ok(()) => {
                return Asked::Approved(Approved {
                    sha256: sha256.into(),
                    until,
                })
            }
            Err(refused) => refused,
        };
        if refused.code == UPGRADE_BUSY && Instant::now() < until {
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        presentation::log(format!(
            "the running service isn't replaced in place: {refused}"
        ));
        return match refused.code.as_str() {
            // `ck` waits longer than a question stays open, so no answer at all
            // may mean that the person was asked.
            OPERATOR_DECLINED | OPERATOR_PRESENCE_UNAVAILABLE | "control_request_timed_out" => {
                Asked::NotConfirmed
            }
            _ => Asked::NotPossible,
        };
    }
}

/// How a hand-over ended for whoever goes on from there.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Ended {
    /// The new program serves.
    Done,
    /// The service has to be restarted now, once.
    Restart,
    /// See [`Asked::NotConfirmed`].
    NotConfirmed,
    /// Nothing proves which program serves, so nothing may be started.
    Unknown,
}

/// Hand over to the placed program. `service_is_down` asks the service manager,
/// and only a clear yes counts.
pub(crate) fn hand_over(
    service: &mut dyn InPlaceService,
    approved: Approved,
    service_is_down: impl FnMut() -> bool,
) -> Ended {
    hand_over_within(service, approved, evidence(), service_is_down)
}

/// [`hand_over`], which looks for evidence of an unknown outcome this long.
fn hand_over_within(
    service: &mut dyn InPlaceService,
    approved: Approved,
    evidence: Duration,
    mut service_is_down: impl FnMut() -> bool,
) -> Ended {
    let Approved { sha256, until } = approved;
    let mut outcome = service.commit();
    let mut give_up = None;
    loop {
        outcome = match outcome {
            HandOver::Replaced => return Ended::Done,
            HandOver::StartedAnew => {
                presentation::log("the new service started anew and carried no module over");
                return Ended::Done;
            }
            HandOver::ModuleHeld => {
                presentation::log("the new service can't settle the old process of a module");
                return Ended::Restart;
            }
            HandOver::StillOld(refused) => {
                presentation::log(format!("the service wasn't replaced in place: {refused}"));
                // The approval is spent. A busy service gives another one,
                // although the new program lies at its startup path already.
                let again = matches!(refused.code.as_str(), UPGRADE_BUSY | UPGRADE_NOT_PREPARED);
                if !again || Instant::now() >= until {
                    return Ended::Restart;
                }
                thread::sleep(Duration::from_millis(500));
                match prepare_until(service, &sha256, until) {
                    Asked::Approved(_) => service.commit(),
                    Asked::NotPossible => return Ended::Restart,
                    Asked::NotConfirmed => return Ended::NotConfirmed,
                }
            }
            HandOver::Unknown => {
                let give_up = *give_up.get_or_insert_with(|| Instant::now() + evidence);
                if service_is_down() {
                    presentation::log("the service ended during the hand-over");
                    return Ended::Restart;
                }
                if Instant::now() >= give_up {
                    return Ended::Unknown;
                }
                service.look_again()
            }
        };
    }
}

#[cfg(test)]
#[path = "in_place_tests.rs"]
mod tests;
