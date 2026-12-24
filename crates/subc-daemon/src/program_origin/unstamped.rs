//! Pre-launch evidence for origins on an unstamped store. A match does not
//! establish which image actually ran and is never published on its own.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use cortexkit_release_index::{
    current_target,
    kept::{self, ReadError, SettledError, VerifiedPair},
    ReleaseIndex,
};
use semver::Version;

use crate::spawn_authority::CapturedProgram;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReleaseMatch {
    pub(crate) component: String,
    pub(crate) binary: String,
    pub(crate) version: Version,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReleaseEvidence {
    pub(crate) matched: ReleaseMatch,
    pub(crate) current_generation: PathBuf,
    pub(crate) current_pair_sha256: [u8; 32],
    pub(crate) read_sequence: u64,
}

pub(crate) fn release_index_root() -> Option<PathBuf> {
    // Setup uses LOCALAPPDATA on Windows even when the daemon's runtime data
    // uses XDG_DATA_HOME. Use the install root rather than the runtime root.
    let non_empty = |key| std::env::var_os(key).filter(|value| !value.is_empty());
    let home = if cfg!(windows) {
        PathBuf::from(non_empty("LOCALAPPDATA")?)
    } else if let Some(home) = non_empty("XDG_DATA_HOME") {
        PathBuf::from(home)
    } else {
        PathBuf::from(non_empty("HOME")?).join(".local/share")
    };
    Some(home.join("cortexkit/release-index"))
}

/// A read is ordered at entry, not by the time verification finishes or by
/// generation name. Placement reads must use the same counter as index reads.
pub(crate) fn next_origin_read_sequence() -> u64 {
    static READ_SEQUENCE: AtomicU64 = AtomicU64::new(1);
    READ_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn read_current(root: &Path) -> (u64, Result<VerifiedPair, ReadError>) {
    before_evidence_read(&kept::current_path(root), "a kept release index pair read");
    (next_origin_read_sequence(), kept::read_kept_pair(root))
}

pub(crate) fn read_current_target(root: &Path) -> (u64, Result<PathBuf, ReadError>) {
    crate::forwarding::assert_forwarding_unlocked("a kept release index pointer read");
    (next_origin_read_sequence(), kept::current_generation(root))
}

/// What the kept release list says about a program.
#[derive(Debug)]
pub(crate) enum ReleaseLookup {
    Match(ReleaseEvidence),
    /// There is no list at all: its pointer is absent. A damaged or unreadable
    /// list is `NoMatch`, because somebody may have damaged it on purpose.
    NoList,
    NoMatch,
}

pub(crate) fn look_up_release(root: &Path, program: &CapturedProgram) -> ReleaseLookup {
    if ReleaseMatcher::for_program(program).is_none() {
        return ReleaseLookup::NoMatch;
    }
    let (read_sequence, current) = read_current(root);
    match current {
        Ok(current) => match_release(root, program, read_sequence, &current)
            .map_or(ReleaseLookup::NoMatch, ReleaseLookup::Match),
        Err(ReadError::Settled(SettledError::CurrentAbsent)) => ReleaseLookup::NoList,
        Err(_) => ReleaseLookup::NoMatch,
    }
}

/// The match of [`look_up_release`], for a caller to whom it doesn't matter why
/// there is none. Outside tests, that is a daemon that takes over the running
/// modules of the previous one, which doesn't exist on Windows.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
pub(crate) fn derive_release(root: &Path, program: &CapturedProgram) -> Option<ReleaseEvidence> {
    match look_up_release(root, program) {
        ReleaseLookup::Match(evidence) => Some(evidence),
        ReleaseLookup::NoList | ReleaseLookup::NoMatch => None,
    }
}

/// Compare `program` with the verified list `current` that was read at
/// `read_sequence`.
pub(crate) fn match_release(
    root: &Path,
    program: &CapturedProgram,
    read_sequence: u64,
    current: &VerifiedPair,
) -> Option<ReleaseEvidence> {
    let matcher = ReleaseMatcher::for_program(program)?;
    let matched = match matcher.in_index(&current.index) {
        GenerationMatch::None => {
            history_match(root, &current.generation, |index| matcher.in_index(index))?
        }
        GenerationMatch::One(matched) => matched,
        GenerationMatch::Rejected => return None,
    };
    current_admits(&current.index, &matched).then(|| ReleaseEvidence {
        matched,
        current_pair_sha256: kept::pair_digest(&current.bytes, current.signature.as_bytes()),
        current_generation: current.generation.clone(),
        read_sequence,
    })
}

pub(crate) fn history_match(
    root: &Path,
    current: &Path,
    match_index: impl Fn(&ReleaseIndex) -> GenerationMatch,
) -> Option<ReleaseMatch> {
    let mut matched = None;
    let mut rejected = false;
    for generation in kept::generation_names(root).ok()? {
        if generation == current {
            continue;
        }
        before_evidence_read(&root.join(&generation), "a kept release index pair read");
        let Ok(pair) = kept::read_generation(root, &generation) else {
            continue;
        };
        match match_index(&pair.index) {
            GenerationMatch::None => (),
            GenerationMatch::One(candidate) => match &matched {
                None => matched = Some(candidate),
                Some(previous) => rejected |= previous != &candidate,
            },
            GenerationMatch::Rejected => rejected = true,
        }
    }
    if rejected {
        return None;
    }
    matched
}

pub(crate) enum GenerationMatch {
    None,
    One(ReleaseMatch),
    // A matching asset with no comparable version, or more than one matching
    // (component, binary) pair. Neither permits a fallback to history.
    Rejected,
}

pub(crate) struct ReleaseMatcher<'a> {
    target: &'static str,
    binary: &'a str,
    sha256: String,
}

impl<'a> ReleaseMatcher<'a> {
    pub(crate) fn for_program(program: &'a CapturedProgram) -> Option<Self> {
        let binary = binary_name(&program.resolved)?;
        Some(Self {
            target: current_target()?,
            binary,
            sha256: format!(
                "{:x}",
                sha2::digest::Output::<sha2::Sha256>::from(program.sha256)
            ),
        })
    }

    pub(crate) fn in_index(&self, index: &ReleaseIndex) -> GenerationMatch {
        match_generation(index, self.target, self.binary, |digest| {
            digest == self.sha256
        })
    }
}

/// The key of a program in a release list, which omits `.exe`. Keys are
/// compared exactly, also where the file system ignores case.
pub(crate) fn binary_name(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    if cfg!(windows) {
        name.strip_suffix(".exe")
    } else {
        Some(name)
    }
}

/// The component of `index` that lists a program with this name and content.
pub(crate) enum Listed<'a> {
    None,
    One(&'a str, &'a cortexkit_release_index::IndexComponent),
    Several,
}

/// The one lookup of a program in a signed list, for computers with and
/// without settings approval.
pub(crate) fn listed_component<'a>(
    index: &'a ReleaseIndex,
    target: &str,
    binary: &str,
    digest_matches: impl Fn(&str) -> bool,
) -> Listed<'a> {
    let mut matches = index.components.iter().filter(|(_, component)| {
        component
            .assets
            .get(target)
            .and_then(|assets| assets.get(binary))
            .and_then(|asset| asset.executable_sha256.as_deref())
            .is_some_and(&digest_matches)
    });
    match (matches.next(), matches.next()) {
        (None, _) => Listed::None,
        (Some((key, component)), None) => Listed::One(key, component),
        _ => Listed::Several,
    }
}

pub(crate) fn match_generation(
    index: &ReleaseIndex,
    target: &str,
    binary: &str,
    digest_matches: impl Fn(&str) -> bool,
) -> GenerationMatch {
    let (key, component) = match listed_component(index, target, binary, digest_matches) {
        Listed::None => return GenerationMatch::None,
        Listed::Several => return GenerationMatch::Rejected,
        Listed::One(key, component) => (key, component),
    };
    let Some(version) = component.version.as_deref().and_then(|v| v.parse().ok()) else {
        return GenerationMatch::Rejected;
    };
    GenerationMatch::One(ReleaseMatch {
        component: key.to_owned(),
        binary: binary.to_owned(),
        version,
    })
}

pub(crate) fn current_admits(index: &ReleaseIndex, matched: &ReleaseMatch) -> bool {
    index.admits(&matched.component, &matched.version.to_string())
}

/// Decide eligibility before either release or development placement proof.
pub(crate) fn eligible_for_origin(
    module: &str,
    script: bool,
    program: Option<&CapturedProgram>,
    loaders: BTreeSet<OsString>,
) -> bool {
    if !loaders.is_empty() {
        tracing::warn!(
            module,
            variables = ?loaders,
            "loader variables disqualify unstamped program origin"
        );
    }
    !script
        && program
            .and_then(|program| program.resolved.file_name())
            .is_some_and(|name| !code_host(name))
        && loaders.is_empty()
}

fn code_host(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    let binaries = if cfg!(windows) {
        [
            "ck-script-runner-bun.exe",
            "ck-script-runner-python.exe",
            "ck-subc-mcp.exe",
        ]
    } else {
        [
            "ck-script-runner-bun",
            "ck-script-runner-python",
            "ck-subc-mcp",
        ]
    };
    binaries.iter().any(|binary| {
        if cfg!(any(windows, target_os = "macos")) {
            name.eq_ignore_ascii_case(binary.as_bytes())
        } else {
            name == binary.as_bytes()
        }
    })
}

fn loader_name(key: &OsStr) -> bool {
    let key = key.as_encoded_bytes();
    matches!(key, b"LD_PRELOAD" | b"LD_LIBRARY_PATH" | b"LD_AUDIT") || key.starts_with(b"DYLD_")
}

#[cfg(windows)]
pub(crate) fn loader_variables(env: &subc_os::windows_spawn::Environment) -> BTreeSet<OsString> {
    env.names().filter(|name| loader_name(name)).collect()
}

#[cfg(not(windows))]
pub(crate) fn loader_variables(command: &tokio::process::Command) -> BTreeSet<OsString> {
    let mut loaders: BTreeSet<_> = std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| loader_name(key))
        .collect();
    // Like LaunchWitness, overlay explicit settings and removals on the
    // inherited environment. Only loader names can change eligibility.
    for (key, value) in command.as_std().get_envs() {
        if value.is_none() {
            loaders.remove(key);
        } else if loader_name(key) {
            loaders.insert(key.to_owned());
        }
    }
    loaders
}

pub(super) fn before_evidence_read(_path: &Path, operation: &str) {
    crate::forwarding::assert_forwarding_unlocked(operation);
    #[cfg(all(test, feature = "test-support"))]
    {
        let hook = EVIDENCE_READ_HOOK.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(_path);
        }
    }
}

#[cfg(all(test, feature = "test-support"))]
type EvidenceReadHook = std::sync::Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(all(test, feature = "test-support"))]
static EVIDENCE_READ_HOOK: std::sync::Mutex<Option<EvidenceReadHook>> = std::sync::Mutex::new(None);

#[cfg(all(test, feature = "test-support"))]
pub(crate) mod tests;
