//! The two programs that run MCP servers a person adds on the Connectors page:
//! the adapter, and on macOS and Linux the launcher that starts a server with
//! limited access.
//!
//! They belong to Service Connections, which is why its rows, notices and
//! removal cover them, but they are published with the CortexKit release. They
//! are installed as their own step after Service Connections is healthy, in
//! their own transaction, so a failure here never costs the person Service
//! Connections. Setup and upgrade both go through [`apply`].

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::Value;
use subc_daemon::config_gate::standard;

use super::{
    comeback::{Comeback, Verdict},
    components::{self, ArtifactSource, ReleaseArtifactSource, OWNED_BINARY_KINDS},
    config,
    install_journal::{
        activation::{self, Control, Intent, Prior},
        files,
        system::SystemRecovery,
        Build,
    },
    inventory::Inventory,
    model::{AlphaTarget, Component},
    release_index::{ReleaseIndex, SignedIndex},
    release_stores::ReleaseFormats,
    runtime::CommandRunner,
    synapse::cuda_bundle,
    upgrade::stop_module_and_wait,
    upgrade_executor::RESTART_COMPLETION_TIMEOUT,
};

pub(super) const ADAPTER: &str = "ck-mcp-stdio-adapter";
pub(super) const LAUNCHER: &str = "ck-sandbox-launch";
/// The adapter's id in the daemon and in `subc.jsonc`.
pub(super) const MODULE: &str = "mcp-stdio-adapter";
pub(super) const DISPLAY_NAME: &str = "Local MCP Servers";
/// How long a started adapter may take to report healthy.
pub(super) const HEALTH_DEADLINE: Duration = super::validation::MODULE_SETTLE_DEADLINE;

const OWNER: Component = Component::Plexus;
const ENTRY: &str = "modules.mcp-stdio-adapter";
const HEALTH_PAUSE: Duration = Duration::from_millis(500);

/// The launcher comes first so that the adapter never starts without it.
/// Windows can't limit a server's access, so it has no launcher.
pub(super) fn programs(target: AlphaTarget) -> &'static [&'static str] {
    match target {
        AlphaTarget::DarwinArm64
        | AlphaTarget::DarwinX64
        | AlphaTarget::LinuxX64
        | AlphaTarget::LinuxArm64 => &[LAUNCHER, ADAPTER],
        AlphaTarget::WindowsX64 | AlphaTarget::WindowsArm64 => &[ADAPTER],
    }
}

pub(super) fn is_program(component: Component, binary: &str) -> bool {
    component == OWNER && matches!(binary, ADAPTER | LAUNCHER)
}

/// The component whose release publishes `binary`. Every lookup in the release
/// index goes through here, because these two programs are listed under
/// CortexKit and not under the component they belong to.
pub(super) fn release_component(component: Component, binary: &str) -> Component {
    if is_program(component, binary) {
        Component::Core
    } else {
        component
    }
}

/// What setup would find before it changes anything.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Status {
    /// The release list has no complete set for this computer. Installed
    /// programs stay as they are.
    #[default]
    NotPublished,
    /// The person's own `modules.mcp-stdio-adapter` entry runs another program.
    OwnEntry,
    Current,
    /// Something is missing, changed or from another release.
    Due,
}

/// The step as setup and upgrade plans show it.
pub(super) const STEP: &str = "install the programs for local MCP servers";

pub(super) const OWN_ENTRY_NOTE: &str =
    "Local MCP servers: subc.jsonc already runs your own mcp-stdio-adapter, so setup left it alone and didn't install its own.";
pub(super) const OTHER_VERSION_NOTE: &str = "Run ck upgrade to add local MCP servers.";

/// The line setup ends with when the step failed and was rolled back.
pub(super) fn failure_note(reason: &str) -> String {
    format!(
        "Local MCP servers couldn't be added: {}. `ck setup plexus` tries again.",
        reason.trim().trim_end_matches('.')
    )
}

enum Entry {
    Missing,
    Ours,
    Other,
}

fn entry(config_path: &Path, adapter: &Path) -> Result<Entry, String> {
    let Some((_, document)) = config::read_registration_config(config_path)? else {
        return Ok(Entry::Missing);
    };
    Ok(match config::existing_value(&document, ENTRY) {
        None => Entry::Missing,
        Some(entry) if entry["program"].as_str().map(Path::new) == Some(adapter) => Entry::Ours,
        Some(_) => Entry::Other,
    })
}

/// Whether the daemon settings run the adapter that setup installs.
pub(super) fn runs_our_adapter(config_path: &Path, binary_home: &Path) -> Result<bool, String> {
    entry(config_path, &adapter_path(binary_home)).map(|entry| matches!(entry, Entry::Ours))
}

pub(super) fn has_own_entry(config_path: &Path, binary_home: &Path) -> Result<bool, String> {
    entry(config_path, &adapter_path(binary_home)).map(|entry| matches!(entry, Entry::Other))
}

fn adapter_path(binary_home: &Path) -> PathBuf {
    components::desired_binary_path(binary_home, ADAPTER)
}

/// Adds the adapter's entry. An entry that already exists is never changed.
pub(super) fn plan_entry(
    config_path: &Path,
    binary_home: &Path,
) -> Result<Option<config::ConfigChange>, String> {
    // Reserved: the daemon accepts this id only from the process it started, so
    // no other local program can pose as the one that runs a person's servers.
    let adapter = standard::module(MODULE).expect("the adapter is a standard module");
    config::plan_missing_value(
        config_path,
        ENTRY,
        Value::Object(adapter.entry(standard::System::current(), binary_home)),
    )
}

/// Removes the adapter's entry unless it runs a program of the person's own.
pub(super) fn remove_entry(
    document: &mut String,
    config_path: &Path,
    binary_home: &Path,
) -> Result<(), String> {
    if runs_our_adapter(config_path, binary_home)? {
        subc_jsonc::remove_member(document, &ENTRY.split('.').collect::<Vec<_>>()).map_err(
            |error| {
                format!(
                    "could not remove '{ENTRY}' from {}: {error}",
                    config_path.display()
                )
            },
        )?;
    }
    Ok(())
}

pub(super) fn paths(binary_home: &Path, target: AlphaTarget) -> Vec<PathBuf> {
    programs(target)
        .iter()
        .map(|binary| components::desired_binary_path(binary_home, binary))
        .collect()
}

/// Files at these programs' places that setup didn't install.
pub(super) fn unowned(
    binary_home: &Path,
    target: AlphaTarget,
    inventory: &Inventory,
) -> Vec<PathBuf> {
    components::unowned_binary_paths(programs(target), binary_home, inventory)
        .into_iter()
        .map(|(_, path)| path)
        .collect()
}

fn row<'a>(inventory: &'a Inventory, path: &Path) -> Option<&'a Value> {
    OWNED_BINARY_KINDS
        .iter()
        .find_map(|kind| inventory.entry_for_path(kind, path))
}

fn matches_record(inventory: &Inventory, path: &Path) -> Result<bool, String> {
    let recorded = row(inventory, path).and_then(|row| row["sha256"].as_str());
    Ok(recorded.is_some() && files::digest(path)?.as_deref() == recorded)
}

/// A program setup installed whose file is gone or was changed since.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DamagedProgram {
    pub binary: &'static str,
    /// The part whose setup puts it back.
    pub component: Component,
    pub path: PathBuf,
    pub missing: bool,
}

/// What `ck doctor` finds damaged in this computer's installation: the programs
/// for local MCP servers, and the engine's program for NVIDIA cards.
pub fn damaged_programs() -> Result<Vec<DamagedProgram>, String> {
    let binary_home = super::upgrade::load_current_inventory_root()?.join("bin");
    let target = components::host_alpha_target();
    let inventory = super::upgrade::load_current_inventory()?;
    let mut programs = damaged(&binary_home, target, &inventory)?;
    programs.extend(missing_nvidia_part(&binary_home, target, &inventory)?);
    Ok(programs)
}

pub(super) fn missing_nvidia_part(
    binary_home: &Path,
    target: AlphaTarget,
    inventory: &Inventory,
) -> Result<Option<DamagedProgram>, String> {
    Ok(
        cuda_bundle::missing_file(binary_home, target, inventory)?.map(|path| DamagedProgram {
            binary: cuda_bundle::WORKER,
            component: Component::Synapse,
            path,
            missing: true,
        }),
    )
}

pub(super) fn damaged(
    binary_home: &Path,
    target: AlphaTarget,
    inventory: &Inventory,
) -> Result<Vec<DamagedProgram>, String> {
    let mut damaged = Vec::new();
    for binary in programs(target) {
        let path = components::desired_binary_path(binary_home, binary);
        if row(inventory, &path).is_some() && !matches_record(inventory, &path)? {
            damaged.push(DamagedProgram {
                binary,
                component: Component::Plexus,
                missing: !path.is_file(),
                path,
            });
        }
    }
    Ok(damaged)
}

pub(super) fn status(
    index: &ReleaseIndex,
    target: AlphaTarget,
    binary_home: &Path,
    config_path: &Path,
    inventory: &Inventory,
) -> Result<Status, String> {
    let entry = entry(config_path, &adapter_path(binary_home))?;
    if matches!(entry, Entry::Other) {
        return Ok(Status::OwnEntry);
    }
    let Some(assets) = index
        .components
        .get(Component::Core.label())
        .and_then(|core| core.assets.get(target.label()))
        .filter(|assets| {
            programs(target)
                .iter()
                .all(|binary| assets.contains_key(*binary))
        })
    else {
        return Ok(Status::NotPublished);
    };
    let mut current = matches!(entry, Entry::Ours);
    for binary in programs(target) {
        let path = components::desired_binary_path(binary_home, binary);
        current &= matches_record(inventory, &path)?
            && row(inventory, &path).and_then(|row| row["archive_sha256"].as_str())
                == Some(assets[*binary].sha256.as_str());
    }
    Ok(if current {
        Status::Current
    } else {
        Status::Due
    })
}

/// Download size of both programs, for the setup preview.
pub(super) fn download_bytes(index: &ReleaseIndex, target: AlphaTarget) -> u64 {
    index
        .components
        .get(Component::Core.label())
        .and_then(|core| core.assets.get(target.label()))
        .map_or(0, |assets| {
            programs(target)
                .iter()
                .filter_map(|binary| assets.get(*binary))
                .map(|asset| asset.bytes)
                .sum()
        })
}

/// Where the programs go and which release they come from.
pub(super) struct Install<'a> {
    pub index: &'a SignedIndex,
    pub target: AlphaTarget,
    pub binary_home: &'a Path,
    pub config_path: &'a Path,
    pub health_deadline: Duration,
}

/// What the daemon did with the adapter before this step.
enum Running {
    /// The daemon has no such module yet; a rescan adds and starts it.
    Added,
    /// It was running and is stopped while both files are replaced.
    Stopped(usize),
    /// The person disabled it, or the whole stack is stopped.
    LeftStopped,
}

/// Installs or replaces both programs, adds the settings entry if there is
/// none, starts the adapter and waits until it is healthy. Any failure puts
/// both files, the entry and the running adapter back.
///
/// Returns false without a change when the person's entry runs another program.
pub(super) fn apply<R: CommandRunner>(
    install: &Install<'_>,
    inventory: &mut Inventory,
    recovery: &mut SystemRecovery<'_, R>,
) -> Result<bool, String> {
    apply_or_stays_down(install, inventory, recovery, None).map(|(installed, _)| installed)
}

/// The same for an adapter that may not have run before: `comeback` follows it
/// then. Also returns how its start ended if it doesn't run properly. The new
/// files stay installed in that case, too.
pub(super) fn apply_or_stays_down<R: CommandRunner>(
    install: &Install<'_>,
    inventory: &mut Inventory,
    recovery: &mut SystemRecovery<'_, R>,
    comeback: Option<Comeback>,
) -> Result<(bool, Option<Verdict>), String> {
    if inventory.transaction_is_open() {
        return Err("local MCP servers need their own install transaction".into());
    }
    let adapter = adapter_path(install.binary_home);
    let entry = entry(install.config_path, &adapter)?;
    if matches!(entry, Entry::Other) {
        return Ok((false, None));
    }
    // Both archives are verified before anything stops.
    let Fetched { mut source, build } = fetch(install, inventory)?;

    inventory.start_transaction()?;
    let mut rescanned = false;
    let applied = replace(
        install,
        &mut source,
        build,
        inventory,
        recovery,
        &mut rescanned,
        comeback,
    );
    match applied {
        Ok(trouble) => {
            inventory.commit_transaction(recovery)?;
            Ok((true, trouble))
        }
        Err(error) => {
            inventory
                .undo_transaction(recovery)
                .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
            // The undo stopped the adapter and removed its entry. The daemon
            // still lists the module until it reads the settings again.
            if rescanned && matches!(entry, Entry::Missing) {
                if let Err(rescan) = rescan(recovery) {
                    super::presentation::log(format!(
                        "could not remove the {MODULE} module after the rollback: {rescan}"
                    ));
                }
            }
            Err(error)
        }
    }
}

/// Both programs, downloaded and verified.
pub(super) struct Fetched {
    source: ReleaseArtifactSource,
    build: Build,
}

pub(super) fn fetch(install: &Install<'_>, inventory: &Inventory) -> Result<Fetched, String> {
    if let Some(path) = unowned(install.binary_home, install.target, inventory).first() {
        return Err(super::text::unowned_binary_refusal(path));
    }
    let mut source =
        ReleaseArtifactSource::from_signed_index(install.index.clone(), install.target);
    source.set_download_context(OWNER, false);
    let mut build = None;
    for binary in programs(install.target) {
        let candidate = source.prefetch_program(OWNER, binary, false)?;
        if *binary == ADAPTER {
            build = Some(Build::Image {
                sha256: components::digest_file(&candidate.candidate)?,
            });
        }
    }
    let build = build.ok_or("the release has no local MCP adapter")?;
    Ok(Fetched { source, build })
}

/// What of the adapter has to be in place before the settings are approved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BeforeApproval {
    Nothing,
    /// The entry is missing, and the approval is about it, too.
    ProgramsAndEntry,
    /// The entry is there and a program isn't, for example when CortexKit was
    /// uninstalled, which keeps the settings. The service approves nothing
    /// while a program that its settings name is missing.
    Programs,
}

pub(super) fn before_approval(
    config_path: &Path,
    binary_home: &Path,
    target: AlphaTarget,
) -> Result<BeforeApproval, String> {
    Ok(match entry(config_path, &adapter_path(binary_home))? {
        Entry::Missing => BeforeApproval::ProgramsAndEntry,
        Entry::Ours
            if paths(binary_home, target)
                .iter()
                .any(|path| !path.is_file()) =>
        {
            BeforeApproval::Programs
        }
        Entry::Ours | Entry::Other => BeforeApproval::Nothing,
    })
}

/// Place both programs and write the entry if it's missing, in the transaction
/// that the caller has open. Nothing starts before the approval: a new entry is
/// for [`start_staged`], and one that was there for [`apply`].
pub(super) fn stage(
    install: &Install<'_>,
    fetched: &mut Fetched,
    inventory: &mut Inventory,
) -> Result<(), String> {
    for binary in programs(install.target) {
        place(&mut fetched.source, install.binary_home, binary, inventory)?;
    }
    if let Some(change) = plan_entry(install.config_path, install.binary_home)? {
        config::apply_recorded(&change, inventory)?;
    }
    Ok(())
}

/// Start the adapter whose entry the service uses now, and wait until it is
/// healthy. If it isn't in time, it's switched off and its files stay.
pub(super) fn start_staged<R: CommandRunner>(
    install: &Install<'_>,
    fetched: Fetched,
    inventory: &mut Inventory,
    recovery: &mut SystemRecovery<'_, R>,
) -> Result<(), String> {
    let adapter = adapter_path(install.binary_home);
    inventory.start_transaction()?;
    let started = (|| {
        let step = activation::prepare_with_before(
            journal(inventory)?,
            &adapter,
            Some(MODULE),
            Prior::unconfigured_module(),
            Some(fetched.build),
        )?;
        let journal = journal(inventory)?;
        let mut control = recovery.control(&adapter, None);
        activation::wait_verified(journal.step(step), &mut control)?;
        let reported = control.reported_module_build(MODULE);
        wait_healthy(recovery, install.health_deadline)?;
        journal.done_with_build(step, reported)
    })();
    match started {
        Ok(()) => inventory.commit_transaction(recovery),
        Err(error) => {
            inventory
                .undo_transaction(recovery)
                .map_err(|undo| format!("{error}; install recovery stopped: {undo}"))?;
            Err(error)
        }
    }
}

fn replace<R: CommandRunner>(
    install: &Install<'_>,
    source: &mut ReleaseArtifactSource,
    build: Build,
    inventory: &mut Inventory,
    recovery: &mut SystemRecovery<'_, R>,
    rescanned: &mut bool,
    comeback: Option<Comeback>,
) -> Result<Option<Verdict>, String> {
    let adapter = adapter_path(install.binary_home);
    let running = if controls_daemon(recovery) {
        stop(&adapter, &build, inventory, recovery)?
    } else {
        Running::LeftStopped
    };
    for binary in programs(install.target) {
        place(source, install.binary_home, binary, inventory)?;
    }
    if let Some(change) = plan_entry(install.config_path, install.binary_home)? {
        config::apply_recorded(&change, inventory)?;
    }
    let step = match running {
        Running::LeftStopped => return Ok(None),
        Running::Stopped(step) => {
            recovery.control(&adapter, None).start(Some(MODULE))?;
            step
        }
        Running::Added => {
            // The rescan can start the adapter before it returns. Recording the
            // state before it lets an undo stop the adapter again.
            let step = activation::prepare_with_before(
                journal(inventory)?,
                &adapter,
                Some(MODULE),
                Prior::unconfigured_module(),
                Some(build),
            )?;
            *rescanned = true;
            rescan(recovery)?;
            step
        }
    };
    let journal = journal(inventory)?;
    let mut control = recovery.control(&adapter, None);
    if control.intent(Some(MODULE))? == Some(Intent::Module { enabled: false }) {
        // The person's own entry says `enabled: false`.
        return journal.done(step).map(|()| None);
    }
    let trouble = comeback.and_then(|comeback| wait_for_trouble(recovery, comeback));
    if trouble.is_some() {
        // No process is there that could prove which program it runs.
        return journal.done(step).map(|()| trouble);
    }
    let mut control = recovery.control(&adapter, None);
    activation::wait_verified(journal.step(step), &mut control)?;
    let reported = control.reported_module_build(MODULE);
    wait_healthy(recovery, install.health_deadline)?;
    journal.done_with_build(step, reported)?;
    Ok(None)
}

/// Follows an adapter that didn't run before, until it is healthy or its old
/// trouble is back. `None` also when the service can't tell.
fn wait_for_trouble<R: CommandRunner>(
    recovery: &mut SystemRecovery<'_, R>,
    mut comeback: Comeback,
) -> Option<Verdict> {
    let deadline = Instant::now() + RESTART_COMPLETION_TIMEOUT;
    let verdict = loop {
        let status = ck(recovery, &["--json", "module", "status", MODULE])
            .ok()
            .and_then(|reply| serde_json::from_str::<Value>(&reply).ok());
        let now = Instant::now();
        if let Some(verdict) = comeback.look(status.as_ref(), now) {
            break verdict;
        }
        if now >= deadline {
            break comeback.at_deadline()?;
        }
        std::thread::sleep(HEALTH_PAUSE);
    };
    (verdict != Verdict::Healthy).then_some(verdict)
}

fn journal(inventory: &mut Inventory) -> Result<&mut super::install_journal::Journal, String> {
    Ok(inventory
        .transaction()
        .ok_or("local MCP servers have no install transaction")?
        .journal())
}

fn controls_daemon<R: CommandRunner>(recovery: &SystemRecovery<'_, R>) -> bool {
    #[cfg(feature = "test-support")]
    if std::env::var_os("CK_TEST_SETUP_CONTROL_OK").is_some() {
        return false;
    }
    !recovery.lifecycle.person_stopped()
}

fn stop<R: CommandRunner>(
    adapter: &Path,
    build: &Build,
    inventory: &mut Inventory,
    recovery: &mut SystemRecovery<'_, R>,
) -> Result<Running, String> {
    let intact = matches_record(inventory, adapter)?;
    let mut control = recovery.control(adapter, None);
    match control.intent(Some(MODULE))? {
        Some(Intent::Module { enabled: true }) => {}
        Some(Intent::Module { enabled: false }) => {
            return if control.same_process(Some(MODULE), None)? {
                Ok(Running::LeftStopped)
            } else {
                Err(format!(
                    "{MODULE} is disabled but still running; retry after it exits"
                ))
            };
        }
        _ => return Ok(Running::Added),
    }
    // A changed or missing file can't prove which program the old process runs.
    // An undo then restores the files and starts the adapter again without
    // requiring that exact process back.
    let live = if intact {
        control.live(Some(MODULE))?
    } else {
        None
    };
    let step = activation::prepare_with_before(
        journal(inventory)?,
        adapter,
        Some(MODULE),
        Prior::module(live, true),
        Some(build.clone()),
    )?;
    stop_module_and_wait(&mut control, MODULE, RESTART_COMPLETION_TIMEOUT)?;
    Ok(Running::Stopped(step))
}

fn place(
    source: &mut ReleaseArtifactSource,
    binary_home: &Path,
    binary: &'static str,
    inventory: &mut Inventory,
) -> Result<(), String> {
    let destination = components::desired_binary_path(binary_home, binary);
    let digests = source.install_recorded(OWNER, binary, &destination, inventory)?;
    let acceptance = source.acceptance(OWNER, binary)?;
    source.verify(&destination, &acceptance)?;
    for kind in OWNED_BINARY_KINDS {
        inventory.remove_owned_path(kind, &destination);
    }
    components::record_placement(
        OWNER,
        binary,
        &destination,
        digests,
        &ReleaseFormats::default(),
        None,
        inventory,
    )
}

fn rescan<R: CommandRunner>(recovery: &mut SystemRecovery<'_, R>) -> Result<(), String> {
    if let Some(control) = &recovery.module_control {
        return control
            .rescan_for(&[MODULE])
            .map(|_| ())
            .map_err(|error| error.failed("module rescan"));
    }
    ck(recovery, &["module", "rescan"]).map(|_| ())
}

fn ck<R: CommandRunner>(
    recovery: &mut SystemRecovery<'_, R>,
    args: &[&str],
) -> Result<String, String> {
    let connection = recovery
        .module_control
        .as_ref()
        .and_then(super::ModuleControl::connection)
        .or_else(|| recovery.connection.map(Path::to_owned));
    let mut command = Vec::new();
    if let Some(connection) = connection {
        command.extend(["--subc".into(), connection.to_string_lossy().into_owned()]);
    }
    command.extend(args.iter().map(|arg| (*arg).to_owned()));
    let result = recovery
        .runner
        .run(&recovery.executable.to_string_lossy(), &command)?;
    if result.success {
        Ok(result.stdout)
    } else {
        Err(format!(
            "ck {} failed: {}",
            args.join(" "),
            result.explanation()
        ))
    }
}

fn wait_healthy<R: CommandRunner>(
    recovery: &mut SystemRecovery<'_, R>,
    deadline: Duration,
) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let healthy = ck(recovery, &["--json", "module", "status", MODULE]).and_then(|reply| {
            let status: Value = serde_json::from_str(&reply)
                .map_err(|error| format!("invalid module status for {MODULE}: {error}"))?;
            Ok(status["module"]["live"] == true
                && matches!(status["health"]["status"].as_str(), Some("ok" | "healthy")))
        });
        if healthy == Ok(true) {
            return Ok(());
        }
        if started.elapsed() >= deadline {
            return Err(match healthy {
                Err(error) => error,
                Ok(_) => format!(
                    "{MODULE} did not become healthy within {} seconds",
                    deadline.as_secs()
                ),
            });
        }
        std::thread::sleep(HEALTH_PAUSE);
    }
}

#[cfg(all(test, unix))]
#[path = "local_mcp/tests.rs"]
mod tests;
