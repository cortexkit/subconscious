//! External `ck-<domain>` binaries: discovery, probing, and dispatch.
//!
//! Anything named `ck-<name>` on PATH can be an operator command, but only if
//! it completes the `--ck-domain` handshake. This module finds those binaries,
//! preferring the managed bin folder, and explains a missing command plainly,
//! including when the managed folder itself could not be read.

#[cfg(unix)]
use std::io;
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process,
    sync::mpsc,
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use subc_core::setup;

use super::{display_home_path, module_command_ids, response_budget, CkError};

pub(super) const DOMAIN_PROBE_CACHE_FILE: &str = "domain-probes.json";

#[derive(Clone, Debug)]
pub(super) struct ExternalDomainCandidate {
    pub(super) name: String,
    pub(super) path: PathBuf,
}

#[derive(Clone, Debug)]
pub(super) struct ExternalDomain {
    pub(super) name: String,
    pub(super) headline: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct DomainProbeCache {
    entries: BTreeMap<String, DomainProbeCacheEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct DomainProbeCacheEntry {
    size: u64,
    modified_secs: u64,
    modified_nanos: u32,
    headline: Option<String>,
    /// The program ended by itself. Older versions of `ck` don't write this. They
    /// also stored "no" for a program that was only too slow.
    #[serde(default)]
    ended: bool,
}

/// The program didn't start, was too slow or was killed. It may answer next time.
struct NoAnswer;

/// Why the managed bin folder could not explain a missing `ck-<domain>`.
/// Only the data-home bin folder is reported here: a PATH directory that does not exist is normal, but the managed folder should always be listable.
#[derive(Clone, Debug, Default)]
struct ExternalDomainDiagnostics {
    /// `fs::read_dir` on the data-home bin folder failed.
    data_home_read_error: Option<String>,
    /// A `ck-<name>` entry in the data-home bin folder could not be read
    /// with `fs::metadata`, keyed by domain name.
    unreadable: BTreeMap<String, String>,
}

#[derive(Default)]
struct ExternalDomainLookup {
    candidates: BTreeMap<String, ExternalDomainCandidate>,
    diagnostics: ExternalDomainDiagnostics,
}

/// Finds the first executable for each `ck-<name>`, preferring the managed bin
/// directory over PATH when both contain a domain with the same name.
pub(super) fn external_domain_candidates() -> BTreeMap<String, ExternalDomainCandidate> {
    external_domain_lookup().candidates
}

/// The candidates plus the reason a data-home binary may look missing: a
/// transient denial while listing the managed bin folder, or while reading
/// a `ck-<domain>` entry found there, looks exactly like a missing binary
/// unless it is reported.
fn external_domain_lookup() -> ExternalDomainLookup {
    let (directories, data_home_bin) = domain_directories();
    external_domain_lookup_in(&directories, data_home_bin.as_deref())
}

/// The managed bin folder first, then every folder on PATH, and the managed
/// one once more by itself.
fn domain_directories() -> (Vec<PathBuf>, Option<PathBuf>) {
    // Setup and command lookup must agree on the data home where managed binaries live.
    let data_home_bin = setup::data_directory()
        .ok()
        .map(|data_home| data_home.join("bin"));
    let mut directories = data_home_bin
        .clone()
        .map(|bin| vec![bin])
        .unwrap_or_default();
    if let Some(path_var) = env::var_os("PATH") {
        directories.extend(env::split_paths(&path_var));
    }
    (directories, data_home_bin)
}

fn external_domain_lookup_in(
    directories: &[PathBuf],
    data_home_bin: Option<&Path>,
) -> ExternalDomainLookup {
    let own = own_program();
    let mut lookup = ExternalDomainLookup::default();
    for directory in directories {
        let is_data_home_bin = data_home_bin.is_some_and(|bin| directory.as_path() == bin);
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                // A missing folder is the normal state before anything runs;
                // only a folder that exists but cannot be listed explains a
                // binary away.
                if is_data_home_bin && error.kind() != std::io::ErrorKind::NotFound {
                    lookup.diagnostics.data_home_read_error = Some(error.to_string());
                }
                continue;
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(name) = name.strip_prefix("ck-") else {
                continue;
            };
            let name = name.strip_suffix(".exe").unwrap_or(name);
            if is_domain_name(name) && !lookup.candidates.contains_key(name) {
                lookup.consider(name, entry.path(), is_data_home_bin, own.as_deref());
            }
        }
    }
    lookup
}

/// Finds the one command `domain` without listing any folder, and stops at the
/// first folder that has it. A folder on PATH can lie on a network drive or on
/// a disk that doesn't answer, and a command of CortexKit's own must not wait
/// for it.
fn external_domain_named<'a>(
    domain: &str,
    directories: impl IntoIterator<Item = &'a PathBuf>,
    data_home_bin: Option<&Path>,
) -> ExternalDomainLookup {
    let mut lookup = ExternalDomainLookup::default();
    if !is_domain_name(domain) {
        return lookup;
    }
    let own = own_program();
    let file = format!("ck-{domain}{}", env::consts::EXE_SUFFIX);
    for directory in directories {
        let is_data_home_bin = data_home_bin.is_some_and(|bin| directory.as_path() == bin);
        lookup.consider(
            domain,
            directory.join(&file),
            is_data_home_bin,
            own.as_deref(),
        );
        if lookup.candidates.contains_key(domain) {
            break;
        }
    }
    lookup
}

/// A domain name has no dots. Placement tooling leaves rollback snapshots
/// beside the live binary under names like `ck-broca.bak-20260914T004527` and
/// `ck-aft.rollback-<stamp>` (275 of them, 3.6 GB, across the fleet on
/// 2026-09-20); without this rule every one is an executable `ck-*` on PATH
/// and gets spawned once with `--ck-domain`, which runs an old module binary
/// unsupervised. The probe cache hides the cost after the first run, which is
/// why it went unnoticed.
fn is_domain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['.', '/', '\\'])
}

/// This program's own file. A copy or link of `ck` named `ck-<name>` is no
/// domain: probing it would run ck again, and the new process would discover
/// and probe the same copy.
fn own_program() -> Option<PathBuf> {
    env::current_exe()
        .ok()
        .and_then(|exe| fs::canonicalize(exe).ok())
}

impl ExternalDomainLookup {
    /// Adds `path` as the command `name` if it can be run.
    fn consider(&mut self, name: &str, path: PathBuf, is_data_home_bin: bool, own: Option<&Path>) {
        let executable = match fs::metadata(&path) {
            Ok(metadata) => is_candidate_executable(&metadata),
            Err(error) => {
                // A missing file is no news, but a link that leads nowhere is.
                if is_data_home_bin
                    && (error.kind() != std::io::ErrorKind::NotFound
                        || fs::symlink_metadata(&path).is_ok())
                {
                    self.diagnostics
                        .unreadable
                        .entry(name.to_string())
                        .or_insert_with(|| error.to_string());
                }
                false
            }
        };
        // Resolved only to recognise ck itself. The candidate is probed and
        // run by its discovered path, never by the file a symlink points
        // to: one binary can carry several faces chosen by argv[0]
        // (`ck-projects` and `ck-workspaces` both link to `ck-entorhinal`),
        // and running the link target would hand every face the module's
        // own name.
        if !executable || (own.is_some() && fs::canonicalize(&path).ok().as_deref() == own) {
            return;
        }
        let invoked = if path.is_absolute() {
            path
        } else {
            env::current_dir()
                .map(|current| current.join(&path))
                .unwrap_or(path)
        };
        self.candidates.insert(
            name.to_string(),
            ExternalDomainCandidate {
                name: name.to_string(),
                path: invoked,
            },
        );
    }
}

#[cfg(unix)]
fn is_candidate_executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_candidate_executable(metadata: &fs::Metadata) -> bool {
    metadata.is_file()
}

/// The headline of one command, or `None` if the program isn't one or didn't
/// answer.
pub(super) fn probe_external_domain(candidate: &ExternalDomainCandidate) -> Option<String> {
    let stamp = domain_probe_stamp(&candidate.path);
    let stored = DomainProbeCache::read();
    if let Some(headline) = stored.answer(&candidate.path, stamp.as_ref()) {
        return headline;
    }
    let headline = run_domain_probe(&candidate.path, None).ok()?;
    store_answers([(candidate.path.clone(), stamp, headline.clone())]);
    headline
}

/// The commands among `candidates`. Programs without a stored answer are asked
/// all at once, within one time limit. One that doesn't answer in time is only
/// missing from this result.
pub(super) fn probe_external_domains(
    candidates: impl IntoIterator<Item = ExternalDomainCandidate>,
) -> Vec<ExternalDomain> {
    let deadline = Instant::now() + response_budget::domain_probe();
    let stored = DomainProbeCache::read();
    let mut found = BTreeMap::new();
    let (sender, answers) = mpsc::channel();
    for candidate in candidates {
        let stamp = domain_probe_stamp(&candidate.path);
        if let Some(headline) = stored.answer(&candidate.path, stamp.as_ref()) {
            found.insert(candidate.name, headline);
            continue;
        }
        let sender = sender.clone();
        // Without a thread the program counts as one that didn't answer.
        let _ = thread::Builder::new().spawn(move || {
            if let Ok(headline) = run_domain_probe(&candidate.path, Some(deadline)) {
                let _ = sender.send((candidate, stamp, headline));
            }
        });
    }
    drop(sender);
    let mut learned = Vec::new();
    // The extra time lets the threads stop the slow programs. It ends the wait
    // for a program whose start itself hangs.
    let give_up = deadline + Duration::from_millis(250);
    while let Ok((candidate, stamp, headline)) =
        answers.recv_timeout(give_up.saturating_duration_since(Instant::now()))
    {
        found.insert(candidate.name, headline.clone());
        learned.push((candidate.path, stamp, headline));
    }
    store_answers(learned);
    found
        .into_iter()
        .filter_map(|(name, headline)| headline.map(|headline| ExternalDomain { name, headline }))
        .collect()
}

fn domain_probe_stamp(path: &Path) -> Option<DomainProbeCacheEntry> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(DomainProbeCacheEntry {
        size: metadata.len(),
        modified_secs: modified.as_secs(),
        modified_nanos: modified.subsec_nanos(),
        headline: None,
        ended: true,
    })
}

/// Asks a program for its headline. `None` means that it isn't a command. Without
/// a `deadline` the program has its two seconds from its start.
fn run_domain_probe(path: &Path, deadline: Option<Instant>) -> Result<Option<String>, NoAnswer> {
    #[cfg(feature = "test-support")]
    record_test_probe(path);
    let mut child = process::Command::new(path)
        .arg("--ck-domain")
        .stdout(process::Stdio::piped())
        .stderr(process::Stdio::null())
        .spawn()
        .map_err(|_| NoAnswer)?;
    let mut stdout = child.stdout.take().ok_or(NoAnswer)?;
    let (sender, output) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut bytes);
        let _ = sender.send(bytes);
    });
    let deadline = deadline.unwrap_or_else(|| Instant::now() + response_budget::domain_probe());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(NoAnswer);
            }
        }
    };
    // Only a program that a signal killed has no code.
    if status.code().is_none() {
        return Err(NoAnswer);
    }
    if !status.success() {
        return Ok(None);
    }
    // A process that the program left behind can keep the pipe open.
    let output = output
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| NoAnswer)?;
    Ok(headline_of(output))
}

/// The headline is the only line of the output.
fn headline_of(output: Vec<u8>) -> Option<String> {
    let output = String::from_utf8(output).ok()?;
    let mut lines = output.lines();
    let headline = lines.next()?.trim();
    (!headline.is_empty() && lines.next().is_none()).then(|| headline.to_string())
}

/// Beside the update cache, so a test or operator that relocates one
/// relocates both. `None` means no cache: probes run every time.
fn domain_probe_cache_path() -> Option<PathBuf> {
    if let Some(update_cache_path) =
        env::var_os("CK_UPDATE_CACHE_PATH").filter(|path| !path.is_empty())
    {
        let update_cache_path = PathBuf::from(update_cache_path);
        if let Some(parent) = update_cache_path.parent() {
            return Some(parent.join(DOMAIN_PROBE_CACHE_FILE));
        }
    }
    setup::cache_directory().map(|directory| directory.join(DOMAIN_PROBE_CACHE_FILE))
}

impl DomainProbeCache {
    fn read() -> Self {
        domain_probe_cache_path()
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// What the program at `path` answered, if the file is still the same.
    fn answer(&self, path: &Path, stamp: Option<&DomainProbeCacheEntry>) -> Option<Option<String>> {
        let (entry, stamp) = (self.entries.get(&*path.to_string_lossy())?, stamp?);
        let same_file = entry.size == stamp.size
            && entry.modified_secs == stamp.modified_secs
            && entry.modified_nanos == stamp.modified_nanos;
        (same_file && (entry.ended || entry.headline.is_some())).then(|| entry.headline.clone())
    }
}

type Answer = (PathBuf, Option<DomainProbeCacheEntry>, Option<String>);

fn store_answers(answers: impl IntoIterator<Item = Answer>) {
    let mut answers = answers.into_iter().peekable();
    if answers.peek().is_none() {
        return;
    }
    let Some(path) = domain_probe_cache_path() else {
        return;
    };
    // Another `ck` can have stored answers while this one was waiting.
    let mut cache = DomainProbeCache::read();
    for (program, stamp, headline) in answers {
        if let Some(stamp) = stamp {
            cache.entries.insert(
                program.to_string_lossy().into_owned(),
                DomainProbeCacheEntry { headline, ..stamp },
            );
        }
    }
    let _ = write_domain_probe_cache(&path, &cache);
}

fn write_domain_probe_cache(path: &Path, cache: &DomainProbeCache) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("cache path {} has no parent", path.display()))?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!("tmp-{}", process::id()));
    let bytes = serde_json::to_vec(cache).map_err(|error| error.to_string())?;
    fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    Ok(())
}

/// Test builds append one line to the file named by `CK_TEST_INVOCATION_LOG`
/// for every domain probe this process launches, written by the parent at
/// the moment it spawns. A test counts those lines to measure "did ck probe
/// a copy of itself": timing bounds cannot separate a probe deadline from a
/// loaded host, and a line written by the child on startup can be lost when
/// the probe deadline kills a slow-starting debug binary before it gets
/// there. The parent's own record cannot be lost that way. Production builds
/// carry no such hook.
#[cfg(feature = "test-support")]
fn record_test_probe(path: &Path) {
    if let Some(log) = env::var_os("CK_TEST_INVOCATION_LOG").filter(|value| !value.is_empty()) {
        if let Ok(mut file) = fs::OpenOptions::new().append(true).create(true).open(log) {
            use std::io::Write as _;
            // One write, because several probes start at once.
            let _ = file.write_all(format!("probe {}\n", path.display()).as_bytes());
        }
    }
}

fn bin_folder_source() -> &'static str {
    if cfg!(windows) {
        "LOCALAPPDATA"
    } else if env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .is_some()
    {
        "XDG_DATA_HOME"
    } else {
        "HOME"
    }
}

fn unknown_external_command_error(domain: &str, diagnostics: &ExternalDomainDiagnostics) -> String {
    unknown_external_command_error_with_home(domain, diagnostics, setup::data_directory())
}

/// The reason a missing `ck-<domain>` looked missing, told plainly: the
/// managed bin folder could not be listed, or the entry found there could
/// not be read. Anything else keeps the long-standing missing-binary hint.
fn unknown_external_command_error_with_home(
    domain: &str,
    diagnostics: &ExternalDomainDiagnostics,
    data_home: Result<PathBuf, String>,
) -> String {
    if let Some(detail) = diagnostics.unreadable.get(domain) {
        if let Ok(data_home) = &data_home {
            let path = data_home.join("bin").join(format!("ck-{domain}"));
            return format!(
                "unknown command '{domain}'. {} exists but could not be read ({detail}). Run ck --help.",
                display_home_path(&path)
            );
        }
    }
    if let Some(detail) = &diagnostics.data_home_read_error {
        if let Ok(data_home) = &data_home {
            let source = bin_folder_source();
            return format!(
                "unknown command '{domain}'. No ck-{domain} was found: the CortexKit bin folder ({}, from {source}) could not be listed ({detail}). Run ck --help.",
                display_home_path(&data_home.join("bin"))
            );
        }
    }
    let search_hint = match data_home {
        Ok(data_home) => {
            let source = bin_folder_source();
            format!(
                "No ck-{domain} in the CortexKit bin folder ({}, from {source}) or on PATH.",
                display_home_path(&data_home.join("bin"))
            )
        }
        Err(_) => format!(
            "No ck-{domain} in the CortexKit bin folder (data home could not be resolved) or on PATH."
        ),
    };
    format!("unknown command '{domain}'. {search_hint} Run ck --help.")
}

/// On Unix, `ck` replaces itself with the domain binary, which keeps `ck`'s
/// PID and receives signals sent to it by `kill`, `timeout` or a supervisor.
/// On Windows, `ck` waits for the child and returns its exit code. The child
/// still receives Ctrl-C and Ctrl-Break, but `ck` doesn't exit before it does.
/// A tree kill (`taskkill /T`) still ends both processes.
fn run_external_domain(path: &Path, tail: &[OsString]) -> Result<(), CkError> {
    let mut command = process::Command::new(path);
    command.args(tail);
    #[cfg(unix)]
    super::ck_terminal_confirm::hand_over(&mut command);
    become_program(command)
}

/// The same for any program.
pub(super) fn become_program(mut command: process::Command) -> Result<(), CkError> {
    let path = PathBuf::from(command.get_program());
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::process::CommandExt;

        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        Err(CkError::Message(format!(
            "failed to run {}: {}",
            path.display(),
            command.exec()
        )))
    }
    #[cfg(not(unix))]
    {
        // Handle console interrupts in the waiting process only, so the child
        // can finish its own cleanup and choose an exit code. A command can
        // still run without the handler, for example when there is no console.
        #[cfg(windows)]
        let _ = subc_os::windows_console::ignore_ctrl_c_and_break();
        let status = command.status().map_err(|error| {
            CkError::Message(format!("failed to run {}: {error}", path.display()))
        })?;
        process::exit(status.code().unwrap_or(1));
    }
}

/// Dispatch only a binary that completed the domain handshake. The handshake
/// result is cached, but a changed executable gets a new stamp and is probed
/// again before it can receive operator input.
pub(super) fn dispatch_external(
    domain: &str,
    tail: &[OsString],
    cache: bool,
) -> Result<(), CkError> {
    let module_ids = module_command_ids();
    let (directories, data_home_bin) = domain_directories();
    let mut lookup = external_domain_named(domain, &directories, data_home_bin.as_deref());
    let candidate = lookup.candidates.remove(domain);
    let Some(candidate) = candidate else {
        return if let Some(module_id) = module_ids.get(domain) {
            Err(CkError::ModuleNotCommand {
                command: domain.to_string(),
                module_id: module_id.clone(),
            })
        } else {
            Err(CkError::Message(unknown_external_command_error(
                domain,
                &lookup.diagnostics,
            )))
        };
    };
    let accepted = if cache {
        probe_external_domain(&candidate).is_some()
    } else {
        matches!(run_domain_probe(&candidate.path, None), Ok(Some(_)))
    };
    if accepted {
        return run_external_domain(&candidate.path, tail);
    }
    if let Some(module_id) = module_ids.get(domain) {
        return Err(CkError::ModuleNotCommand {
            command: domain.to_string(),
            module_id: module_id.clone(),
        });
    }
    // REACHING HERE MEANS THE BINARY EXISTS AND DECLINED THE HANDSHAKE, which is
    // the opposite of "unknown command" -- and that was the message until an
    // operator hit it: `ck-account` ran fine by name while `ck account` said the
    // command did not exist, sending them to look for a typo in a name that was
    // correct. We are holding `candidate.path` at this point, so the refusal knows
    // more than it was saying.
    //
    // Both facts belong in it: the binary is there, and it has not opted in. The
    // opt-in is deliberate -- an arbitrary `ck-*` on PATH must not receive
    // operator input on the strength of its filename -- so this is a message to
    // the BINARY'S AUTHOR delivered through the operator, and it names the exact
    // contract rather than asking them to find it.
    Err(CkError::Message(format!(
        "'{domain}' is not a ck command, but {} exists.\n\
         It did not complete the domain handshake, so ck will not hand it your arguments.\n\
         To opt in, its author makes `{} --ck-domain` exit 0 with a single headline line\n\
         within 2 seconds. Until then, run it directly by name.",
        candidate.path.display(),
        candidate
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
    )))
}

#[cfg(test)]
mod tests {
    #[test]
    fn unknown_external_missing_binary_hint_is_unchanged() {
        let diagnostics = super::ExternalDomainDiagnostics::default();
        let message = super::unknown_external_command_error_with_home(
            "models",
            &diagnostics,
            Ok(std::path::PathBuf::from("/tmp/ck-test-data-home")),
        );
        assert!(
            message
                .starts_with("unknown command 'models'. No ck-models in the CortexKit bin folder"),
            "{message}"
        );
        assert!(message.contains("or on PATH. Run ck --help."), "{message}");
        assert!(!message.contains("could not be listed"), "{message}");
        assert!(!message.contains("could not be read"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn unknown_external_reports_unlistable_bin_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = cortexkit_test_support::ScratchDir::new("ck-unlistable-bin");
        let data_home = root.join("data-home");
        let bin = data_home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o000)).unwrap();
        let lookup =
            super::external_domain_lookup_in(std::slice::from_ref(&bin), Some(bin.as_path()));
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!lookup.candidates.contains_key("models"));
        // Root can still list a mode 000 directory, so a passing list only
        // proves the scan ran; the message wording is checked with the real
        // denial below or with the denial the scan just recorded.
        let detail = lookup.diagnostics.data_home_read_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Operation not permitted",
            )
            .to_string()
        });
        let diagnostics = super::ExternalDomainDiagnostics {
            data_home_read_error: Some(detail.clone()),
            unreadable: Default::default(),
        };
        let message =
            super::unknown_external_command_error_with_home("models", &diagnostics, Ok(data_home));
        assert!(message.contains("could not be listed"), "{message}");
        assert!(message.contains(&detail), "{message}");
        assert!(message.contains("Run ck --help."), "{message}");
    }

    #[cfg(unix)]
    fn executable(folder: &std::path::Path, name: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(folder).unwrap();
        let path = folder.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A folder on PATH can lie on a disk that takes 20 seconds to answer.
    #[cfg(unix)]
    #[test]
    fn a_command_of_our_own_folder_never_waits_for_path() {
        let root = cortexkit_test_support::ScratchDir::new("ck-named-managed");
        let bin = root.join("bin");
        let managed = executable(&bin, "ck-models");
        let mut folders = [&bin].into_iter();
        let directories =
            std::iter::from_fn(|| Some(folders.next().unwrap_or_else(|| panic!("asked for PATH"))));
        let lookup = super::external_domain_named("models", directories, Some(&bin));
        assert_eq!(lookup.candidates["models"].path, managed);
    }

    #[cfg(unix)]
    #[test]
    fn one_command_is_found_on_path_without_listing_a_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = cortexkit_test_support::ScratchDir::new("ck-named-path");
        let (bin, first, second) = (root.join("bin"), root.join("first"), root.join("second"));
        std::fs::create_dir_all(&bin).unwrap();
        let expected = executable(&first, "ck-models");
        executable(&second, "ck-models");
        executable(&first, "ck-models.rollback-1");
        // Such a folder can be searched for a name but not listed.
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o111)).unwrap();
        let directories = [bin.clone(), first.clone(), second];
        let find = |name: &str| super::external_domain_named(name, &directories, Some(&bin));
        let found = find("models").candidates;
        let refused = ["", "models.rollback-1", "../first/ck-models", "other"]
            .map(|name| find(name).candidates.len());
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found["models"].path, expected);
        assert_eq!(refused, [0; 4]);
    }

    #[cfg(unix)]
    #[test]
    fn a_module_program_in_an_app_is_found_under_its_name_in_bin() {
        let root = cortexkit_test_support::ScratchDir::new("ck-named-app");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let app = root.join("apps/callosum/Connected Devices.app/Contents/MacOS");
        executable(&app, "ck-callosum");
        let link = bin.join("ck-callosum");
        std::os::unix::fs::symlink(
            "../apps/callosum/Connected Devices.app/Contents/MacOS/ck-callosum",
            &link,
        )
        .unwrap();
        let lookup = super::external_domain_named("callosum", [&bin], Some(&bin));
        assert_eq!(lookup.candidates["callosum"].path, link);
        assert!(lookup.diagnostics.unreadable.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_link_that_leads_nowhere_is_named() {
        let root = cortexkit_test_support::ScratchDir::new("ck-named-dangling");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), bin.join("ck-models")).unwrap();
        let find = |name: &str| super::external_domain_named(name, [&bin], Some(&bin));
        assert!(find("models").diagnostics.unreadable.contains_key("models"));
        assert!(find("other").diagnostics.unreadable.is_empty());
    }

    #[test]
    fn unknown_external_missing_bin_folder_keeps_plain_hint() {
        // A missing folder is the normal first-run state, not a denial: it
        // must read as a plain missing binary.
        let root = cortexkit_test_support::ScratchDir::new("ck-missing-bin");
        let data_home = root.join("data-home");
        let bin = data_home.join("bin");
        assert!(!bin.exists());
        let lookup =
            super::external_domain_lookup_in(std::slice::from_ref(&bin), Some(bin.as_path()));
        assert!(lookup.diagnostics.data_home_read_error.is_none());
        assert!(lookup.diagnostics.unreadable.is_empty());
        let message = super::unknown_external_command_error_with_home(
            "models",
            &lookup.diagnostics,
            Ok(data_home),
        );
        assert!(message.contains("or on PATH. Run ck --help."), "{message}");
        assert!(!message.contains("could not be listed"), "{message}");
        assert!(!message.contains("could not be read"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn unknown_external_reports_unreadable_bin_entry() {
        let root = cortexkit_test_support::ScratchDir::new("ck-unreadable-entry");
        let data_home = root.join("data-home");
        let bin = data_home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // A dangling symlink stays listed but fails `fs::metadata`, the same
        // shape as a transient read denial on the entry itself.
        std::os::unix::fs::symlink("/nonexistent-ck-models-target", bin.join("ck-models")).unwrap();
        let lookup =
            super::external_domain_lookup_in(std::slice::from_ref(&bin), Some(bin.as_path()));
        assert!(!lookup.candidates.contains_key("models"));
        let detail = lookup
            .diagnostics
            .unreadable
            .get("models")
            .cloned()
            .expect("dangling ck-models entry should be recorded as unreadable");
        let message = super::unknown_external_command_error_with_home(
            "models",
            &lookup.diagnostics,
            Ok(data_home),
        );
        assert!(
            message.contains("exists but could not be read"),
            "{message}"
        );
        assert!(message.contains(&detail), "{message}");
        assert!(message.contains("Run ck --help."), "{message}");
    }
}
