use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process,
    time::{Duration, SystemTime},
};

use std::fs::OpenOptions;

use serde::{Deserialize, Serialize};
use subc_protocol::PROTOCOL_VERSION;

use crate::service_homes::{ServiceHomes, CONFIG_HOME, DATA_HOME};

pub const SCHEMA_VERSION: u32 = 1;
pub const MIN_KEY_LEN: usize = 32;
pub const KEY_LEN: usize = 32;
pub const DAEMON_ID_LEN: usize = 16;

/// The daemon's connection-file name. Public so the writer (bootstrap) and
/// every reader spell it once; three private copies of this literal used to
/// exist and nothing asserted they agreed.
pub const CONNECTION_FILE_NAME: &str = "subc-connection.json";

/// The run directory of the service that keeps its data in `data_home`. The
/// service and every reader ask here, so that both mean the same place.
pub fn run_dir(data_home: &Path) -> PathBuf {
    data_home.join("cortexkit").join("run")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_version: Option<u8>,
    pub endpoints: Vec<Endpoint>,
    pub key: Vec<u8>,
    pub daemon_id: [u8; DAEMON_ID_LEN],
    pub pid: u32,
    pub daemon_ver: String,
}

// Hand-written so the transport key is never printed. A derived Debug would dump
// the raw key bytes into any log or panic message that formats a ConnectionInfo.
impl fmt::Debug for ConnectionInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionInfo")
            .field("schema", &self.schema)
            .field("wire_version", &self.wire_version)
            .field("endpoints", &self.endpoints)
            .field("key", &format_args!("<{} bytes redacted>", self.key.len()))
            .field("daemon_id", &self.daemon_id)
            .field("pid", &self.pid)
            .field("daemon_ver", &self.daemon_ver)
            .finish()
    }
}

/// The daemon's same-user local listener, published in the connection file under
/// the optional `local_endpoint` key: `{"kind":"unix","path":"…"}` for a
/// Unix-domain socket (macOS, Linux) or `{"kind":"pipe","name":"…"}` for a
/// Windows named pipe.
///
/// It lives beside `ConnectionInfo` rather than inside it because
/// `ConnectionInfo` has only public fields and other crates build it by struct
/// literal, so adding a field there would break them. `ConnectionInfo` ignores
/// unknown keys, so `read` still accepts a file that carries this one; only
/// `read_with_local_endpoint` and `write_atomic_with_local_endpoint` see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
#[non_exhaustive]
pub enum LocalEndpoint {
    /// A Unix-domain socket at this filesystem path.
    Unix { path: PathBuf },
    /// A Windows named pipe with this full pipe name (`\\.\pipe\…`).
    Pipe { name: String },
}

impl LocalEndpoint {
    /// Refuses an empty path or pipe name: neither names a listener a client
    /// could connect to.
    pub fn validate(&self) -> Result<(), ConnectionFileError> {
        let empty = match self {
            Self::Unix { path } => path.as_os_str().is_empty(),
            Self::Pipe { name } => name.is_empty(),
        };
        if empty {
            return Err(ConnectionFileError::Invalid {
                reason: "connection file local_endpoint must name a path or pipe".to_owned(),
            });
        }
        Ok(())
    }
}

/// A connection file's `ConnectionInfo` together with its optional
/// `local_endpoint`, both read from the same owner-checked file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionInfoWithLocalEndpoint {
    pub info: ConnectionInfo,
    /// `None` when the file has no `local_endpoint` key, as in every file
    /// written before the key existed or by a daemon with no local listener.
    pub local_endpoint: Option<LocalEndpoint>,
}

/// The `local_endpoint` key on its own, parsed from the same bytes as
/// `ConnectionInfo` so the `ConnectionInfo` parse is exactly the one `read`
/// performs.
#[derive(Deserialize)]
struct LocalEndpointField {
    #[serde(default)]
    local_endpoint: Option<LocalEndpoint>,
}

/// The on-disk shape written by `write_atomic_with_local_endpoint`: every
/// `ConnectionInfo` key in its usual order, then `local_endpoint` when present.
/// With no endpoint the bytes are identical to `write_atomic`'s.
#[derive(Serialize)]
struct ConnectionFileOut<'a> {
    #[serde(flatten)]
    info: &'a ConnectionInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_endpoint: Option<&'a LocalEndpoint>,
}

/// A connection file selected by reader-side discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovered {
    pub path: PathBuf,
    pub info: ConnectionInfo,
}

/// One connection-file candidate that could not be read or parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriedCandidate {
    pub path: PathBuf,
    pub reason: String,
}

/// Every connection-file candidate reader-side discovery tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryError {
    pub tried: Vec<TriedCandidate>,
}

impl fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rendered = self
            .tried
            .iter()
            .map(|attempt| format!("{} ({})", attempt.path.display(), attempt.reason))
            .collect::<Vec<_>>()
            .join(", ");
        write!(f, "no usable subc connection file found; tried: {rendered}")
    }
}

impl Error for DiscoveryError {}

impl ConnectionInfo {
    pub fn validate(&self) -> Result<(), ConnectionFileError> {
        if self.schema != SCHEMA_VERSION {
            return Err(ConnectionFileError::UnsupportedSchema {
                schema: self.schema,
                supported: SCHEMA_VERSION,
            });
        }
        if self.endpoints.is_empty() {
            return Err(ConnectionFileError::Invalid {
                reason: "connection file must include at least one endpoint".to_owned(),
            });
        }
        if self.key.len() < MIN_KEY_LEN {
            return Err(ConnectionFileError::KeyTooShort {
                len: self.key.len(),
                min: MIN_KEY_LEN,
            });
        }
        Ok(())
    }

    /// Validates a declared envelope version without rejecting older files that
    /// omit the additive field.
    pub fn validate_wire_version(&self, supported: u8) -> Result<(), ConnectionFileError> {
        if let Some(file) = self.wire_version {
            if file != supported {
                return Err(ConnectionFileError::WireVersionMismatch { file, supported });
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum ConnectionFileError {
    MissingParent {
        path: PathBuf,
    },
    MissingFileName {
        path: PathBuf,
    },
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    JsonRead {
        path: PathBuf,
        source: serde_json::Error,
    },
    JsonWrite {
        path: PathBuf,
        source: serde_json::Error,
    },
    Random(getrandom::Error),
    UnsupportedSchema {
        schema: u32,
        supported: u32,
    },
    WireVersionMismatch {
        file: u8,
        supported: u8,
    },
    Invalid {
        reason: String,
    },
    KeyTooShort {
        len: usize,
        min: usize,
    },
    InsecurePermissions {
        path: PathBuf,
        mode: u32,
    },
    InsecureParentDirectory {
        component: PathBuf,
        mode: u32,
    },
}

pub fn write_atomic(
    path: impl AsRef<Path>,
    info: &ConnectionInfo,
) -> Result<(), ConnectionFileError> {
    write_atomic_with_local_endpoint(path, info, None)
}

/// Like `write_atomic`, and also publishes `local_endpoint` when one is given.
/// With `None` the key is omitted and the file is byte-identical to the one
/// `write_atomic` writes.
pub fn write_atomic_with_local_endpoint(
    path: impl AsRef<Path>,
    info: &ConnectionInfo,
    local_endpoint: Option<&LocalEndpoint>,
) -> Result<(), ConnectionFileError> {
    let path = path.as_ref();
    info.validate()?;
    if let Some(endpoint) = local_endpoint {
        endpoint.validate()?;
    }
    // Serialise before touching the filesystem so a value that cannot be
    // written (a non-UTF-8 socket path) leaves no temp behind.
    let json = serde_json::to_vec_pretty(&ConnectionFileOut {
        info,
        local_endpoint,
    })
    .map_err(|source| ConnectionFileError::JsonWrite {
        path: path.to_path_buf(),
        source,
    })?;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| ConnectionFileError::MissingParent {
            path: path.to_path_buf(),
        })?;
    let file_name = path
        .file_name()
        .ok_or_else(|| ConnectionFileError::MissingFileName {
            path: path.to_path_buf(),
        })?;
    ensure_parent_directory(parent)?;
    refuse_writable_ancestor(parent)?;
    // Sweep temps stranded by an earlier writer before creating our own. The
    // error path below removes this call's temp, but nothing removes one left by
    // a process that died BETWEEN create and rename -- and a connection file
    // carries the daemon's auth key, so a stranded temp is a stale credential
    // sitting in the runtime directory indefinitely. Owner-only mode means no
    // other user can read it and the key dies with the daemon that minted it;
    // the objection is to key material with no owner and no expiry, not to an
    // active leak.
    //
    // Best-effort and non-fatal: publishing must not fail because cleanup could
    // not remove somebody else's file.
    sweep_stale_temps(parent, file_name);

    let temp_path = temp_path(parent, file_name)?;
    let result = write_atomic_inner(path, &temp_path, &json);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

/// Create the connection file's parent with owner-only permissions when it is
/// absent.
///
/// The daemon OWNS this directory, so it can make the misconfiguration
/// unproducible rather than only reporting it — which is strictly stronger than
/// the check below and is available to us precisely because we choose the path.
/// A caller that names its own destination has only the check.
///
/// An existing directory is left alone: changing modes under an operator is a
/// bigger act than refusing, and `refuse_writable_ancestor` reports it.
fn ensure_parent_directory(parent: &Path) -> Result<(), ConnectionFileError> {
    if parent.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
    };
    #[cfg(windows)]
    let created = subc_os::windows_acl::create_private_dir(parent);
    #[cfg(not(any(unix, windows)))]
    let created = fs::create_dir_all(parent);

    created.map_err(|source| ConnectionFileError::Io {
        op: "create connection-file parent",
        path: parent.to_path_buf(),
        source,
    })
}

/// Refuse to publish key material beneath a directory another user can write.
///
/// This catches misconfiguration; it is not a security boundary. A process
/// running as the same user can read the finished 0600 file anyway, so the
/// check does nothing against one. What it catches is another user: whoever can
/// write a directory can unlink and create entries in it, whatever the mode or
/// owner of the file inside, so another user with write access to any ancestor
/// could delete the 0600 file and put their own in its place.
///
/// The check covers every ancestor up to `/`. Stopping at `$HOME` or an XDG
/// base would take the bound from the environment, which an attacker can
/// influence and which may be unset. It would also be wrong: an attacker who can
/// unlink in any ancestor can rename an intermediate directory aside and put
/// their own tree in its place, so a 0700 leaf under a 0777 grandparent protects
/// nothing.
///
/// The path is canonicalised first, resolving symlinks. Walking the unresolved
/// path would check the modes of a path other than the one written through: a
/// symlink component pointing somewhere permissive would pass every `stat`.
///
/// Each ancestor must be owned by the effective user or by root, and is refused
/// otherwise: even a 0755 directory can be renamed or have its permissions
/// changed by its owner. Root is trusted because the transport does not defend
/// against root processes.
///
/// A group- or world-writable ancestor is refused unless it is sticky. The
/// sticky bit lets only an entry's owner remove or rename it, and `/tmp` and
/// `/Users/Shared` are 1777 by design; without this exemption the check would
/// fire on correctly configured systems, and a check that refuses healthy
/// configuration gets disabled, after which it protects nothing. A sticky
/// directory must still pass the ownership check above.
#[cfg(unix)]
fn refuse_writable_ancestor(parent: &Path) -> Result<(), ConnectionFileError> {
    refuse_writable_ancestor_for_uid(parent, rustix::process::geteuid().as_raw())
}

#[cfg(unix)]
fn refuse_writable_ancestor_for_uid(parent: &Path, uid: u32) -> Result<(), ConnectionFileError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const GROUP_OR_WORLD_WRITABLE: u32 = 0o022;
    const STICKY: u32 = 0o1000;

    // A parent that cannot be canonicalised is reported by the write itself with
    // its own io::Error; refusing here would replace a precise errno with a
    // permissions verdict about a path we could not resolve.
    let Ok(resolved) = fs::canonicalize(parent) else {
        return Ok(());
    };

    let mut component = resolved.as_path();
    loop {
        // A component whose metadata cannot be read is SKIPPED, not refused, and
        // the silence is deliberate. Canonicalising above already required
        // traverse permission on every component, so a failure here is close to
        // unreachable and is a transient io error rather than evidence about
        // permissions; refusing on it would convert that error into a confident
        // verdict about a mode we never observed, which is the same trade the
        // canonicalise arm declines. Argued at the site because an UNARGUED
        // fail-open is the one a later reader tightens into a refusal.
        if let Ok(metadata) = fs::metadata(component) {
            if metadata.uid() != uid && metadata.uid() != 0 {
                return Err(ConnectionFileError::Invalid {
                    reason: format!(
                        "connection-file ancestor {} is owned by uid {}, expected effective uid {uid} or root",
                        component.display(), metadata.uid()
                    ),
                });
            }
            let mode = metadata.permissions().mode();
            if mode & GROUP_OR_WORLD_WRITABLE != 0 && mode & STICKY == 0 {
                return Err(ConnectionFileError::InsecureParentDirectory {
                    component: component.to_path_buf(),
                    mode: mode & 0o7777,
                });
            }
        }
        match component.parent() {
            Some(next) => component = next,
            None => return Ok(()),
        }
    }
}

#[cfg(windows)]
fn refuse_writable_ancestor(parent: &Path) -> Result<(), ConnectionFileError> {
    // Refuse a redirected publication directory with a foreign owner or broad
    // DACL; the writer must not repair an operator-supplied existing directory.
    subc_os::windows_acl::verify_private_dir(parent).map_err(|error| ConnectionFileError::Invalid {
        reason: format!(
            "connection-file directory {} is not owner-only: {error}",
            parent.display()
        ),
    })
}

#[cfg(not(any(unix, windows)))]
fn refuse_writable_ancestor(_parent: &Path) -> Result<(), ConnectionFileError> {
    Ok(())
}

/// Remove `.<file_name>.<pid>.<hex>.tmp` siblings older than ten minutes.
///
/// AGE IS THE SOLE PREDICATE. Testing whether the embedded pid is alive reads
/// false-positive on exactly the oldest files, because pid numbers are recycled:
/// an unrelated long-lived process inherits the number and the stalest temp
/// looks owned. That failure direction resembles caution, which is why nobody
/// investigates the survivors. Ten minutes is far longer than the window this
/// guards, which spans two syscalls.
fn sweep_stale_temps(parent: &Path, file_name: &std::ffi::OsStr) {
    const STALE_AFTER: Duration = Duration::from_secs(600);

    let prefix = format!(".{}.", file_name.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) || !name.ends_with(".tmp") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .map(|modified| {
                SystemTime::now()
                    .duration_since(modified)
                    .is_ok_and(|age| age >= STALE_AFTER)
            })
            .unwrap_or(false);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn read(path: impl AsRef<Path>) -> Result<ConnectionInfo, ConnectionFileError> {
    let path = path.as_ref();
    let bytes = read_owner_checked(path)?;
    parse_info(path, &bytes)
}

/// Reads `ConnectionInfo` and the optional `local_endpoint` from one read of
/// one owner-checked file, so the endpoint and the key always come from the
/// same file the same check accepted.
///
/// A missing `local_endpoint` is `None`. A key that is present but malformed
/// (unknown `kind`, missing or empty `path`/`name`) is an error rather than
/// `None`: a caller that asked for the local endpoint must not mistake a
/// damaged one for an absent one.
pub fn read_with_local_endpoint(
    path: impl AsRef<Path>,
) -> Result<ConnectionInfoWithLocalEndpoint, ConnectionFileError> {
    let path = path.as_ref();
    let bytes = read_owner_checked(path)?;
    let info = parse_info(path, &bytes)?;
    let LocalEndpointField { local_endpoint } =
        serde_json::from_slice(&bytes).map_err(|source| ConnectionFileError::JsonRead {
            path: path.to_path_buf(),
            source,
        })?;
    if let Some(endpoint) = &local_endpoint {
        endpoint.validate()?;
    }
    Ok(ConnectionInfoWithLocalEndpoint {
        info,
        local_endpoint,
    })
}

/// `read_with_local_endpoint` with the same wire-version check as
/// `read_for_client`.
pub fn read_for_client_with_local_endpoint(
    path: impl AsRef<Path>,
) -> Result<ConnectionInfoWithLocalEndpoint, ConnectionFileError> {
    let read = read_with_local_endpoint(path)?;
    read.info.validate_wire_version(PROTOCOL_VERSION)?;
    Ok(read)
}

fn read_owner_checked(path: &Path) -> Result<Vec<u8>, ConnectionFileError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO or device at a predictable path must not block the open;
        // the regular-file check below then refuses it.
        options.custom_flags(
            (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY).bits() as i32,
        );
    }
    let mut file = options
        .open(path)
        .map_err(|source| ConnectionFileError::Io {
            op: "open",
            path: path.to_path_buf(),
            source,
        })?;
    let is_file = file
        .metadata()
        .map_err(|source| ConnectionFileError::Io {
            op: "fstat",
            path: path.to_path_buf(),
            source,
        })?
        .is_file();
    if !is_file {
        return Err(ConnectionFileError::Invalid {
            reason: format!("connection file {} is not a regular file", path.display()),
        });
    }
    // Verify the opened inode, not a separate path lookup: replacing the path
    // between stat and read must not let an unverified key through.
    verify_owner_only(path, &file)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| ConnectionFileError::Io {
            op: "read",
            path: path.to_path_buf(),
            source,
        })?;
    Ok(bytes)
}

fn parse_info(path: &Path, bytes: &[u8]) -> Result<ConnectionInfo, ConnectionFileError> {
    let info: ConnectionInfo =
        serde_json::from_slice(bytes).map_err(|source| ConnectionFileError::JsonRead {
            path: path.to_path_buf(),
            source,
        })?;
    info.validate()?;
    Ok(info)
}

/// Reads connection information for a client and rejects a declared envelope
/// version this binary cannot decode before a TCP connection is attempted.
pub fn read_for_client(path: impl AsRef<Path>) -> Result<ConnectionInfo, ConnectionFileError> {
    let info = read(path)?;
    info.validate_wire_version(PROTOCOL_VERSION)?;
    Ok(info)
}

/// The paths a reader consults, most specific first. `explicit` is the
/// caller's own override (a `--subc` flag); `env_named` is the value of
/// `SUBC_CONNECTION_FILE` read by the caller. Either, when present, is the
/// ONLY candidate.
pub fn discovery_candidates(explicit: Option<&Path>, env_named: Option<&OsStr>) -> Vec<PathBuf> {
    candidates_and_data_homes(explicit, env_named).0
}

fn candidates_and_data_homes(
    explicit: Option<&Path>,
    env_named: Option<&OsStr>,
) -> (Vec<PathBuf>, DataHomePaths) {
    let data_homes = if explicit.is_none() && env_named.is_none_or(OsStr::is_empty) {
        DataHomePaths::from_environment()
    } else {
        DataHomePaths::default()
    };
    let data_paths = data_homes.ordered();
    let runtime_dir = non_empty_os_var("XDG_RUNTIME_DIR");
    // `su` and `sudo -u` don't set XDG_RUNTIME_DIR, although this user's service
    // runs and has its file in the folder systemd made for it. A run with a HOME
    // of its own is isolated on purpose and must not reach the real service.
    #[cfg(target_os = "linux")]
    let usual_runtime =
        if explicit.is_none() && env_named.is_none_or(OsStr::is_empty) && runtime_dir.is_none() {
            non_empty_os_var("HOME").and_then(|home| {
                usual_runtime_dir(
                    &home,
                    &subc_os::real_user_home_dir().ok()?,
                    rustix::process::geteuid().as_raw(),
                )
            })
        } else {
            None
        };
    #[cfg(not(target_os = "linux"))]
    let usual_runtime: Option<PathBuf> = None;
    let temp_dir = env::temp_dir();
    let mut temp_dirs = vec![temp_dir.as_path()];
    if cfg!(windows) {
        temp_dirs.extend(above_session_temp(&temp_dir));
    }
    let candidates = ordered_candidates(
        explicit,
        env_named,
        runtime_dir.as_deref(),
        &data_paths,
        &temp_dirs,
        user_connection_token,
        usual_runtime.as_deref(),
    );
    (candidates, data_homes)
}

/// Windows Server gives every remote session a numbered folder of its own inside
/// the account's temporary folder, such as `Temp\2`. The service starts outside
/// of any such session and has its file in `Temp` itself.
fn above_session_temp(temp_dir: &Path) -> Option<&Path> {
    let name = temp_dir.file_name()?.to_str()?;
    name.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| temp_dir.parent())
        .flatten()
}

#[cfg(any(target_os = "linux", test))]
fn usual_runtime_dir(home: &OsStr, real_home: &Path, effective_uid: u32) -> Option<PathBuf> {
    (real_home == home).then(|| PathBuf::from(format!("/run/user/{effective_uid}")))
}

/// Return the first usable connection file; only probe a path inferred from the
/// caller's `XDG_DATA_HOME` when a later installed file exists, and only pass it
/// over for a refusal if that installed file can be read.
pub fn discover(explicit: Option<&Path>) -> Result<Discovered, DiscoveryError> {
    discover_with_probe(explicit, false).map(|found| found.discovered)
}

fn ordered_candidates(
    explicit: Option<&Path>,
    env_named: Option<&OsStr>,
    runtime_dir: Option<&OsStr>,
    data_paths: &[PathBuf],
    temp_dirs: &[&Path],
    temp_token: impl FnOnce() -> String,
    usual_runtime: Option<&Path>,
) -> Vec<PathBuf> {
    if let Some(path) = explicit {
        return vec![path.to_path_buf()];
    }

    let env_named = env_named.filter(|value| !value.is_empty());
    let runtime_dir = runtime_dir.filter(|value| !value.is_empty());

    // SUBC_CONNECTION_FILE names the daemon the caller means, so it is EXCLUSIVE
    // rather than first-in-a-list. It used to be pushed ahead of the discovery
    // candidates, which reads as honouring it and is not: a path that is set and
    // wrong falls through to discovery and answers from whichever daemon is found
    // -- in practice production. The reply is then true and about the wrong
    // machine, and every later verdict inherits that while the operator believes
    // they are reading a rig.
    //
    // A fallback is only a hazard where the primary is optional, so removing the
    // fallback for a deliberately supplied value removes the class. Returning a
    // single candidate keeps the existing error path: the file is stat-ed, and an
    // unreadable one is reported as a failure naming that path.
    if let Some(only) = env_named {
        return vec![PathBuf::from(only)];
    }

    let mut candidates = Vec::new();
    if let Some(runtime_dir) = runtime_dir {
        push_unique(
            &mut candidates,
            PathBuf::from(runtime_dir).join(CONNECTION_FILE_NAME),
        );
    }
    for path in data_paths {
        push_unique(&mut candidates, path.clone());
    }
    let temp_name = format!("subc-{}.connection.json", temp_token());
    for dir in temp_dirs {
        push_unique(&mut candidates, dir.join(&temp_name));
    }
    if let Some(dir) = usual_runtime.filter(|_| runtime_dir.is_none()) {
        push_unique(&mut candidates, dir.join(CONNECTION_FILE_NAME));
    }
    candidates
}

#[cfg(test)]
fn discovery_candidates_with_environment(
    explicit: Option<&Path>,
    env_named: Option<&OsStr>,
    runtime_dir: Option<&OsStr>,
    data_paths: &[PathBuf],
    temp_dir: &Path,
) -> Vec<PathBuf> {
    ordered_candidates(
        explicit,
        env_named,
        runtime_dir,
        data_paths,
        &[temp_dir],
        user_connection_token,
        None,
    )
}

#[derive(Default)]
struct DataHomePaths {
    caller: Option<PathBuf>,
    installed: Vec<PathBuf>,
}

impl DataHomePaths {
    fn ordered(&self) -> Vec<PathBuf> {
        self.caller.iter().chain(&self.installed).cloned().collect()
    }

    fn from_environment() -> Self {
        let home = non_empty_os_var("HOME");
        // On Windows, the service never publishes in the data home it is given.
        let (caller, service) = if cfg!(unix) {
            let config = non_empty_os_var(CONFIG_HOME);
            let service = home.as_deref().and_then(|home| {
                ServiceHomes::installed(Path::new(home), config.as_deref().map(Path::new)).data
            });
            (non_empty_os_var(DATA_HOME), service)
        } else {
            (None, None)
        };
        Self::new(
            caller.as_deref().map(Path::new),
            service.as_deref(),
            home.as_deref().map(Path::new),
        )
    }

    fn new(caller: Option<&Path>, service: Option<&Path>, home: Option<&Path>) -> Self {
        let mut installed = Vec::new();
        let file = |home: &Path| run_dir(home).join(CONNECTION_FILE_NAME);
        let usual = home.map(|home| home.join(".local").join("share"));
        for data_home in service.into_iter().chain(usual.as_deref()) {
            push_unique(&mut installed, file(data_home));
        }
        // The service refuses a relative data home, too.
        let caller = caller.filter(|path| path.is_absolute()).map(file);
        Self { caller, installed }
    }

    fn is_inferred(&self, path: &Path) -> bool {
        // The caller's environment alone does not say where the installed service runs.
        self.caller.as_deref() == Some(path) && !self.installed.iter().any(|file| file == path)
    }
}

/// A connection file chosen by [`discover_reachable`], with what implicit
/// discovery passed over to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReachableDiscovery {
    pub discovered: Discovered,
    /// Readable default files skipped because nothing was listening at their
    /// endpoint: left behind by a daemon that is gone.
    pub stale: Vec<PathBuf>,
    /// Readable default files after the chosen one, never tried. A client
    /// that fails to authenticate to the chosen daemon names them rather
    /// than trying them: a different daemon is not a fallback for a failed
    /// identity check.
    pub others: Vec<PathBuf>,
}

/// Like [`discover`], but also probes runtime and temporary candidates when a later
/// file exists. Only a refusal allows fallback past a readable file. An installed
/// run-dir file is authoritative even before the service starts listening. An
/// explicit path or `SUBC_CONNECTION_FILE` stays the only candidate and is never probed.
pub fn discover_reachable(explicit: Option<&Path>) -> Result<ReachableDiscovery, DiscoveryError> {
    discover_with_probe(explicit, true)
}

fn discover_with_probe(
    explicit: Option<&Path>,
    probe_other_defaults: bool,
) -> Result<ReachableDiscovery, DiscoveryError> {
    let env_named = non_empty_os_var("SUBC_CONNECTION_FILE");
    let (candidates, data_homes) = candidates_and_data_homes(explicit, env_named.as_deref());
    select_candidate(
        candidates,
        &data_homes,
        nothing_listening,
        probe_other_defaults,
    )
}

/// How long the listener check waits for a connection before treating the
/// endpoint as live: only a refusal proves a file stale.
const LISTENER_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

// Checking a shell's inferred data home should add only the cost of a local
// connect. A slow or unresponsive endpoint isn't grounds to switch daemons.
const INFERRED_HOME_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(20);

/// Whether the first endpoint a client dials refuses connections. Anything
/// short of a refusal (a timeout, an unparsable host) is not proof that the
/// daemon is gone, so it counts as listening.
fn nothing_listening(info: &ConnectionInfo, timeout: std::time::Duration) -> bool {
    let Some(endpoint) = info.endpoints.first() else {
        return false;
    };
    let Ok(ip) = endpoint.host.parse::<std::net::IpAddr>() else {
        return false;
    };
    let address = std::net::SocketAddr::new(ip, endpoint.port);
    listener_probe(address, timeout)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
}

fn listener_probe(
    address: std::net::SocketAddr,
    timeout: std::time::Duration,
) -> io::Result<std::net::TcpStream> {
    #[cfg(windows)]
    if address.ip().is_loopback() {
        return subc_os::connect_loopback(address, timeout);
    }
    std::net::TcpStream::connect_timeout(&address, timeout)
}

/// Don't open a lower-priority file until a higher one is unusable or refused.
fn select_candidate(
    candidates: Vec<PathBuf>,
    data_homes: &DataHomePaths,
    mut nothing_listening: impl FnMut(&ConnectionInfo, std::time::Duration) -> bool,
    probe_other_defaults: bool,
) -> Result<ReachableDiscovery, DiscoveryError> {
    let exists = |path: &Path| fs::symlink_metadata(path).is_ok();
    let present = |paths: &[PathBuf]| {
        paths
            .iter()
            .filter(|path| exists(path))
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut tried = Vec::new();
    let mut stale: Vec<Discovered> = Vec::new();
    for (mut index, path) in candidates.iter().enumerate() {
        match read_for_client(path) {
            Ok(info) => {
                let mut discovered = Discovered {
                    path: path.clone(),
                    info,
                };
                let later = &candidates[index + 1..];
                if data_homes.is_inferred(path) {
                    let mut installed = later
                        .iter()
                        .enumerate()
                        .filter(|(_, file)| data_homes.installed.contains(file) && exists(file));
                    // A refusal only justifies switching to an installed service,
                    // not to temporary credentials or an unreadable file.
                    if installed.clone().next().is_some()
                        && nothing_listening(&discovered.info, INFERRED_HOME_CHECK_TIMEOUT)
                    {
                        if let Some((offset, next)) = installed.find_map(|(offset, file)| {
                            read_for_client(file).ok().map(|info| {
                                (
                                    offset,
                                    Discovered {
                                        path: file.clone(),
                                        info,
                                    },
                                )
                            })
                        }) {
                            stale.push(discovered);
                            discovered = next;
                            index += offset + 1;
                        }
                    }
                } else if probe_other_defaults
                    && !data_homes.installed.contains(path)
                    && later.iter().any(|path| exists(path))
                    && nothing_listening(&discovered.info, LISTENER_CHECK_TIMEOUT)
                {
                    stale.push(discovered);
                    continue;
                }
                return Ok(ReachableDiscovery {
                    discovered,
                    stale: stale.into_iter().map(|file| file.path).collect(),
                    others: if probe_other_defaults {
                        present(&candidates[index + 1..])
                    } else {
                        Vec::new()
                    },
                });
            }
            Err(source) => tried.push(TriedCandidate {
                path: path.clone(),
                reason: discovery_reason(&source),
            }),
        }
    }
    if stale.is_empty() {
        return Err(DiscoveryError { tried });
    }
    let first = stale.remove(0);
    let others = present(&candidates)
        .into_iter()
        .filter(|path| *path != first.path)
        .collect();
    Ok(ReachableDiscovery {
        discovered: first,
        stale: Vec::new(),
        others,
    })
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| existing == &path) {
        paths.push(path);
    }
}

fn non_empty_os_var(key: &str) -> Option<OsString> {
    let value = env::var_os(key)?;
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn discovery_reason(source: &ConnectionFileError) -> String {
    match source {
        ConnectionFileError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
            "not found".to_string()
        }
        other => other.to_string(),
    }
}

/// The per-user component of the temp-fallback connection-file name.
///
/// The daemon writer and every reader use this one implementation so a naming
/// drift cannot make a running daemon appear absent.
pub fn user_connection_token() -> String {
    // On Unix the token is the real uid, read from the kernel. Identity must not
    // depend on a fallible filesystem probe because a transient failure would
    // make the same user derive a different connection-file name.
    #[cfg(unix)]
    {
        rustix::process::getuid().as_raw().to_string()
    }

    #[cfg(not(unix))]
    {
        environment_connection_token(non_empty_os_var)
    }
}

#[cfg(any(not(unix), test))]
fn environment_connection_token(mut get_var: impl FnMut(&str) -> Option<OsString>) -> String {
    for key in ["USER", "USERNAME", "HOME", "USERPROFILE"] {
        if let Some(value) = get_var(key).filter(|value| !value.is_empty()) {
            return sanitize_token(&value.to_string_lossy());
        }
    }
    "unknown".to_string()
}

#[cfg(any(not(unix), test))]
fn sanitize_token(raw: &str) -> String {
    let mut token = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            token.push(ch);
        } else {
            token.push('_');
        }
    }
    if token.is_empty() {
        "unknown".to_string()
    } else {
        token
    }
}

#[cfg(test)]
mod discovery_vectors {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Case {
        name: String,
        platform: String,
        env: BTreeMap<String, String>,
        explicit_path: Option<PathBuf>,
        installed_data_home: Option<PathBuf>,
        account: Account,
        temp_dir: PathBuf,
        paths: Vec<PathBuf>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Account {
        uid: Option<u32>,
        effective_uid: Option<u32>,
        real_home: Option<PathBuf>,
    }

    #[test]
    fn connection_file_discovery_vectors_match_ordered_candidates() {
        let vectors = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/connection-file-discovery-v1/cases.json");
        let cases: Vec<Case> = serde_json::from_slice(&fs::read(vectors).unwrap()).unwrap();
        for case in cases {
            let windows = case.platform == "win32";
            // Unix PathBuf can join the Windows vectors' forward-slash paths.
            // Windows PathBuf cannot interpret a Unix path as absolute.
            if cfg!(windows) && !windows {
                continue;
            }
            let value = |name| {
                case.env
                    .get(name)
                    .filter(|value| !value.is_empty())
                    .map(OsStr::new)
            };
            let home = value("HOME");
            let data_homes = DataHomePaths::new(
                (!windows)
                    .then(|| value(DATA_HOME))
                    .flatten()
                    .map(Path::new),
                case.installed_data_home.as_deref(),
                home.map(Path::new),
            );
            let usual_runtime = (case.platform == "linux")
                .then(|| {
                    usual_runtime_dir(
                        home?,
                        case.account.real_home.as_deref()?,
                        case.account.effective_uid?,
                    )
                })
                .flatten();
            let token = || {
                if windows {
                    environment_connection_token(|name| case.env.get(name).map(OsString::from))
                } else {
                    case.account.uid.unwrap().to_string()
                }
            };
            let mut temp_dirs = vec![case.temp_dir.as_path()];
            if windows {
                temp_dirs.extend(above_session_temp(&case.temp_dir));
            }
            let actual = ordered_candidates(
                case.explicit_path.as_deref(),
                value("SUBC_CONNECTION_FILE"),
                value("XDG_RUNTIME_DIR"),
                &data_homes.ordered(),
                &temp_dirs,
                token,
                usual_runtime.as_deref(),
            );
            assert_eq!(actual, case.paths, "{}", case.name);
        }
    }
}

#[cfg(unix)]
fn verify_owner_only(path: &Path, file: &File) -> Result<(), ConnectionFileError> {
    let meta = file.metadata().map_err(|source| ConnectionFileError::Io {
        op: "fstat",
        path: path.to_path_buf(),
        source,
    })?;
    verify_owner_only_for_uid(path, &meta, rustix::process::geteuid().as_raw())
}

#[cfg(unix)]
fn verify_owner_only_for_uid(
    path: &Path,
    meta: &fs::Metadata,
    uid: u32,
) -> Result<(), ConnectionFileError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // A foreign owner can substitute their own endpoint and key even at 0600.
    // This also refuses a foreign-owned file readable through an ACL or by root.
    if meta.uid() != uid {
        return Err(ConnectionFileError::Invalid {
            reason: format!(
                "connection file {} is owned by uid {}, expected effective uid {uid}",
                path.display(),
                meta.uid()
            ),
        });
    }
    let mode = meta.permissions().mode();
    // Any group or other permission bit means the key is exposed beyond the owner.
    if mode & 0o077 != 0 {
        return Err(ConnectionFileError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: mode & 0o777,
        });
    }
    Ok(())
}

#[cfg(windows)]
fn verify_owner_only(path: &Path, file: &File) -> Result<(), ConnectionFileError> {
    subc_os::windows_acl::verify_owner_only(file).map_err(|error| ConnectionFileError::Invalid {
        reason: format!(
            "connection file {} is not owner-only: {error}",
            path.display()
        ),
    })
}

#[cfg(not(any(unix, windows)))]
fn verify_owner_only(_path: &Path, _file: &File) -> Result<(), ConnectionFileError> {
    Ok(())
}

pub fn generate_key() -> Result<Vec<u8>, ConnectionFileError> {
    let mut key = vec![0u8; KEY_LEN];
    getrandom::getrandom(&mut key).map_err(ConnectionFileError::Random)?;
    Ok(key)
}

pub fn generate_daemon_id() -> Result<[u8; DAEMON_ID_LEN], ConnectionFileError> {
    let mut daemon_id = [0u8; DAEMON_ID_LEN];
    getrandom::getrandom(&mut daemon_id).map_err(ConnectionFileError::Random)?;
    Ok(daemon_id)
}

fn write_atomic_inner(
    path: &Path,
    temp_path: &Path,
    json: &[u8],
) -> Result<(), ConnectionFileError> {
    {
        let mut file =
            open_owner_only_new(temp_path).map_err(|source| ConnectionFileError::Io {
                op: "create_temp",
                path: temp_path.to_path_buf(),
                source,
            })?;
        file.write_all(json)
            .and_then(|()| file.sync_all())
            .map_err(|source| ConnectionFileError::Io {
                op: "write_temp",
                path: temp_path.to_path_buf(),
                source,
            })?;
    }

    fs::rename(temp_path, path).map_err(|source| ConnectionFileError::Io {
        op: "rename",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

#[cfg(not(windows))]
fn open_owner_only_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(windows)]
fn open_owner_only_new(path: &Path) -> io::Result<File> {
    subc_os::windows_acl::create_private_file(path)
}

fn temp_path(parent: &Path, file_name: &std::ffi::OsStr) -> Result<PathBuf, ConnectionFileError> {
    let mut suffix = [0u8; 16];
    getrandom::getrandom(&mut suffix).map_err(ConnectionFileError::Random)?;
    let file_name = file_name.to_string_lossy();
    Ok(parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        process::id(),
        hex(&suffix)
    )))
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

impl fmt::Display for ConnectionFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingParent { path } => {
                write!(f, "connection file path has no parent: {}", path.display())
            }
            Self::MissingFileName { path } => {
                write!(
                    f,
                    "connection file path has no file name: {}",
                    path.display()
                )
            }
            Self::Io { op, path, source } => write!(
                f,
                "connection file {op} failed for {}: {source}",
                path.display()
            ),
            Self::JsonRead { path, source } => write!(
                f,
                "connection file JSON read failed for {}: {source}",
                path.display()
            ),
            Self::JsonWrite { path, source } => write!(
                f,
                "connection file JSON write failed for {}: {source}",
                path.display()
            ),
            Self::Random(source) => write!(f, "connection file random generation failed: {source}"),
            Self::UnsupportedSchema { schema, supported } => write!(
                f,
                "unsupported connection file schema {schema}; expected {supported}"
            ),
            Self::WireVersionMismatch { file, supported } => write!(
                f,
                "connection file wire version {file} does not match supported wire version {supported}; the binary must be upgraded"
            ),
            Self::Invalid { reason } => write!(f, "invalid connection file: {reason}"),
            Self::KeyTooShort { len, min } => write!(
                f,
                "connection file key is too short: {len} bytes, need at least {min}"
            ),
            Self::InsecurePermissions { path, mode } => write!(
                f,
                "connection file {} has insecure permissions {mode:#o}; expected owner-only 0600",
                path.display()
            ),
            Self::InsecureParentDirectory { component, mode } => write!(
                f,
                "refusing to publish the connection file: ancestor {} is mode {mode:#o}, \
                 which lets another user replace the file regardless of its own 0600 mode; \
                 this is a misconfiguration check, not a defence against a same-uid caller",
                component.display()
            ),
        }
    }
}

impl Error for ConnectionFileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::JsonRead { source, .. } | Self::JsonWrite { source, .. } => Some(source),
            Self::Random(_) => None,
            Self::MissingParent { .. }
            | Self::MissingFileName { .. }
            | Self::InsecureParentDirectory { .. }
            | Self::UnsupportedSchema { .. }
            | Self::WireVersionMismatch { .. }
            | Self::Invalid { .. }
            | Self::KeyTooShort { .. }
            | Self::InsecurePermissions { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_test_support::ScratchDir;

    fn sample_info() -> ConnectionInfo {
        ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".to_owned(),
                port: 8799,
            }],
            key: vec![0xABu8; KEY_LEN],
            daemon_id: [0x11u8; DAEMON_ID_LEN],
            pid: 4242,
            daemon_ver: "subc-test".to_owned(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_connection_temp_has_exact_protected_dacl_before_write() {
        use subc_os::windows_acl::test_support::{assert_owner_only, grant_everyone};
        let root = unique_temp_dir("windows-connection-temp");
        grant_everyone(root.path());
        let path = root.join("temp.json");
        let _file = open_owner_only_new(&path).unwrap();
        assert_owner_only(&path, false, true);
    }

    #[cfg(windows)]
    #[test]
    fn windows_connection_publication_has_exact_protected_dacl() {
        use subc_os::windows_acl::test_support::{assert_owner_only, grant_everyone};
        let root = unique_temp_dir("windows-connection-publication");
        grant_everyone(root.path());
        let parent = root.join("run");
        let path = parent.join(CONNECTION_FILE_NAME);
        write_atomic(&path, &sample_info()).unwrap();
        assert_owner_only(&parent, true, true);
        assert_owner_only(&path, false, true);
        assert_eq!(read(&path).unwrap(), sample_info());
    }

    #[cfg(windows)]
    #[test]
    fn windows_reader_refuses_everyone_read_without_repairing_file() {
        use subc_os::windows_acl::test_support::grant_everyone_read;
        let root = unique_temp_dir("windows-reader-everyone");
        subc_os::windows_acl::create_private_dir(root.path()).unwrap();
        let path = root.join(CONNECTION_FILE_NAME);
        write_atomic(&path, &sample_info()).unwrap();
        grant_everyone_read(&path);
        let json = fs::read(&path).unwrap();
        assert!(matches!(
            read(&path),
            Err(ConnectionFileError::Invalid { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), json);
        assert!(subc_os::windows_acl::verify_owner_only(&File::open(&path).unwrap()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_reader_refuses_foreign_owner_when_token_can_assign_one() {
        use subc_os::windows_acl::test_support::apply_sddl;
        let root = unique_temp_dir("windows-reader-owner");
        subc_os::windows_acl::create_private_dir(root.path()).unwrap();
        let path = root.join(CONNECTION_FILE_NAME);
        write_atomic(&path, &sample_info()).unwrap();
        // BUILTIN\Users: an ordinary group, unlike the Administrators owner an
        // elevated writer produces, which the reader accepts.
        match apply_sddl(&path, "O:BU", true) {
            Ok(()) => {}
            Err(error) if matches!(error.raw_os_error(), Some(5 | 1300 | 1307 | 1314)) => {
                eprintln!("foreign owner fixture requires an elevated token: {error}");
                return;
            }
            Err(error) => panic!("assign foreign owner: {error}"),
        }
        assert!(matches!(
            read(&path),
            Err(ConnectionFileError::Invalid { .. })
        ));
    }

    #[cfg(windows)]
    #[test]
    fn windows_writer_refuses_existing_shared_directory_without_repair() {
        use subc_os::windows_acl::test_support::grant_everyone;
        let root = unique_temp_dir("windows-writer-shared");
        grant_everyone(root.path());
        let path = root.join(CONNECTION_FILE_NAME);
        assert!(matches!(
            write_atomic(&path, &sample_info()),
            Err(ConnectionFileError::Invalid { .. })
        ));
        assert!(!path.exists());
        assert!(subc_os::windows_acl::verify_private_dir(root.path()).is_err());
    }

    fn unique_temp_path() -> PathBuf {
        let mut suffix = [0u8; 8];
        getrandom::getrandom(&mut suffix).expect("random suffix");
        let mut name = String::from("subc-connfile-test-");
        for byte in suffix {
            name.push_str(&format!("{byte:02x}"));
        }
        name.push_str(".json");
        std::env::temp_dir().join(name)
    }

    fn unique_temp_dir(label: &str) -> ScratchDir {
        ScratchDir::new(label)
    }

    #[cfg(unix)]
    #[test]
    fn a_foreign_owned_ancestor_refuses_even_with_mode_0755() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = unique_temp_dir("foreign-ancestor");
        let parent = root.join("run");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        // Model a root writer inspecting an ordinary user's directory. The walk
        // uses actual filesystem metadata, without changing the test process uid.
        if fs::metadata(&parent).unwrap().uid() == 0 {
            assert!(process::Command::new("chown")
                .args(["65534"])
                .arg(&parent)
                .status()
                .unwrap()
                .success());
        }
        assert_ne!(fs::metadata(&parent).unwrap().uid(), 0);
        assert!(
            refuse_writable_ancestor_for_uid(&parent, 0).is_err(),
            "0755 does not prevent its owner replacing the key"
        );
        if rustix::process::geteuid().as_raw() != 0 {
            assert!(
                refuse_writable_ancestor(&parent).is_ok(),
                "the same directory is safe for its actual owner"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_file_validation_refuses_a_different_effective_uid() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = unique_temp_dir("foreign-file");
        let path = root.join(CONNECTION_FILE_NAME);
        write_atomic(&path, &sample_info()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let owner = fs::metadata(&path).unwrap().uid();
        let meta = fs::metadata(&path).unwrap();
        assert!(verify_owner_only_for_uid(&path, &meta, owner).is_ok());
        let different_uid = if owner == 0 { 1 } else { 0 };
        assert!(
            matches!(
                verify_owner_only_for_uid(&path, &meta, different_uid),
                Err(ConnectionFileError::Invalid { .. })
            ),
            "0600 is not proof that the file belongs to the reader"
        );
        assert_eq!(read(&path).unwrap(), sample_info());
    }

    /// A GROUP-writable ancestor must refuse, and the passing control on the same
    /// fixture minus the group bit is what makes this test discriminate.
    ///
    /// Both arms are here because the refusal MESSAGE is not the property: a test
    /// matching on message text passes through a removed check whenever the
    /// wording survives, which is how the adjacent guard in claustrum kept three
    /// green tests while examining only `0o002`. The arms differ by one bit on
    /// one directory and nothing else.
    #[cfg(unix)]
    #[test]
    fn a_group_writable_ancestor_refuses_and_the_same_tree_without_the_bit_publishes() {
        use std::os::unix::fs::PermissionsExt;

        for (ancestor_mode, expect_refusal) in [(0o770, true), (0o750, false)] {
            let root = unique_temp_dir(&format!("ancestor-{ancestor_mode:o}"));
            let ancestor = root.join("ancestor");
            let leaf = ancestor.join("run");
            fs::create_dir_all(&leaf).expect("create leaf");
            fs::set_permissions(&leaf, fs::Permissions::from_mode(0o700))
                .expect("tighten the leaf so only the ancestor differs");
            fs::set_permissions(&ancestor, fs::Permissions::from_mode(ancestor_mode))
                .expect("set ancestor mode");

            let result = write_atomic(leaf.join(CONNECTION_FILE_NAME), &sample_info());

            match (expect_refusal, result) {
                (true, Err(ConnectionFileError::InsecureParentDirectory { component, mode })) => {
                    let expected = ancestor.canonicalize().unwrap_or_else(|_| ancestor.clone());
                    assert_eq!(component, expected);
                    assert_eq!(mode & 0o020, 0o020, "the group bit is what refused");
                }
                (true, other) => panic!("a group-writable ancestor must refuse, got {other:?}"),
                (false, Ok(())) => {}
                (false, other) => panic!("0o750 is not writable by another user: {other:?}"),
            }

            let _ = fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(root);
        }
    }

    /// `/tmp` is 1777 by design. Without the sticky exemption this check fires on
    /// every correctly-configured system, and a check that refuses healthy
    /// configuration gets disabled -- after which it protects nothing.
    #[cfg(unix)]
    #[test]
    fn a_sticky_world_writable_ancestor_publishes() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_temp_dir("ancestor-sticky");
        let ancestor = root.join("sticky");
        let leaf = ancestor.join("run");
        fs::create_dir_all(&leaf).expect("create leaf");
        fs::set_permissions(&leaf, fs::Permissions::from_mode(0o700)).expect("tighten leaf");
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o1777)).expect("sticky 1777");

        let published = write_atomic(leaf.join(CONNECTION_FILE_NAME), &sample_info());
        assert!(
            published.is_ok(),
            "a sticky 1777 ancestor is /tmp's own shape and must publish: {published:?}"
        );

        let _ = fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(root);
    }

    /// The daemon owns this directory, so the misconfiguration is unproducible
    /// rather than merely reported when the directory does not yet exist.
    #[cfg(unix)]
    #[test]
    fn an_absent_parent_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_temp_dir("absent-parent");
        let parent = root.join("run");
        assert!(!parent.exists(), "fixture must start with no parent");

        write_atomic(parent.join(CONNECTION_FILE_NAME), &sample_info()).expect("publishes");

        let mode = fs::metadata(&parent)
            .expect("parent exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "an absent parent is created owner-only");

        let _ = fs::remove_dir_all(root);
    }

    fn prod_connection_file(home: &Path) -> PathBuf {
        home.join(".local/share/cortexkit/run")
            .join(CONNECTION_FILE_NAME)
    }

    fn inferred_home_fixture(root: &Path) -> (DataHomePaths, Vec<PathBuf>) {
        let homes = DataHomePaths::new(Some(&root.join("caller")), None, Some(root));
        let paths = vec![homes.caller.clone().unwrap(), prod_connection_file(root)];
        (homes, paths)
    }

    #[test]
    fn inferred_refusal_selects_a_readable_installed_file_in_both_entry_points() {
        let root = unique_temp_dir("inferred-refused");
        let (homes, mut paths) = inferred_home_fixture(root.path());
        let temp = root.join("temp.json");
        paths.push(temp.clone());
        let refused = tokio::net::TcpSocket::new_v4().unwrap();
        refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut info = sample_info();
        info.endpoints[0].port = refused.local_addr().unwrap().port();
        write_atomic(&paths[0], &info).unwrap();
        info.endpoints[0].port = live.local_addr().unwrap().port();
        write_atomic(&paths[1], &info).unwrap();
        write_atomic(&temp, &info).unwrap();

        for reachable in [false, true] {
            let found =
                select_candidate(paths.clone(), &homes, nothing_listening, reachable).unwrap();
            assert_eq!(found.discovered.path, paths[1]);
            assert_eq!(found.stale, vec![paths[0].clone()]);
        }
        fs::write(&paths[1], "not a connection file").unwrap();
        let found = select_candidate(paths.clone(), &homes, nothing_listening, true).unwrap();
        assert_eq!(
            found.discovered.path, paths[0],
            "temporary credentials aren't an installed alternative"
        );
        assert!(found.stale.is_empty());
    }

    #[test]
    fn inferred_answering_endpoint_wins_over_the_installed_file() {
        let root = unique_temp_dir("inferred-answering");
        let (homes, paths) = inferred_home_fixture(root.path());
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut info = sample_info();
        info.endpoints[0].port = live.local_addr().unwrap().port();
        write_atomic(&paths[0], &info).unwrap();
        write_atomic(&paths[1], &sample_info()).unwrap();
        for reachable in [false, true] {
            let found =
                select_candidate(paths.clone(), &homes, nothing_listening, reachable).unwrap();
            assert_eq!(found.discovered.path, paths[0]);
            assert!(found.stale.is_empty());
        }
    }

    #[tokio::test]
    async fn inferred_authentication_failure_leaves_the_installed_file_untried() {
        let root = unique_temp_dir("inferred-authentication");
        let (homes, paths) = inferred_home_fixture(root.path());
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut info = sample_info();
        info.endpoints[0].port = live.local_addr().unwrap().port();
        write_atomic(&paths[1], &info).unwrap();
        info.key[0] ^= 1;
        write_atomic(&paths[0], &info).unwrap();

        let found = select_candidate(paths.clone(), &homes, nothing_listening, true).unwrap();
        let (mut client, mut server) = tokio::io::duplex(1024);
        let expected = sample_info();
        let deadline = Duration::from_secs(2);
        let (auth, _) = tokio::join!(
            crate::authenticate_client(&mut client, &found.discovered.info, deadline),
            crate::authenticate_server(
                &mut server,
                &expected.key,
                &expected.daemon_id,
                &expected.daemon_ver,
                deadline
            ),
        );
        assert!(
            matches!(auth, Err(crate::AuthError::InvalidServerProof)),
            "{auth:?}"
        );
        assert_eq!(found.discovered.path, paths[0]);
        assert_eq!(found.others, paths[1..]);
        assert!(found.stale.is_empty());
    }

    #[test]
    fn explicit_refusal_does_not_consider_the_installed_file() {
        let root = unique_temp_dir("explicit-refused");
        let (homes, paths) = inferred_home_fixture(root.path());
        let refused = tokio::net::TcpSocket::new_v4().unwrap();
        refused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut info = sample_info();
        info.endpoints[0].port = refused.local_addr().unwrap().port();
        assert!(nothing_listening(&info, INFERRED_HOME_CHECK_TIMEOUT));
        write_atomic(&paths[0], &info).unwrap();
        write_atomic(&paths[1], &sample_info()).unwrap();

        for (explicit, named) in [
            (Some(paths[0].as_path()), None),
            (None, Some(paths[0].as_os_str())),
        ] {
            let candidates = discovery_candidates_with_environment(
                explicit,
                named,
                None,
                &homes.installed,
                root.path(),
            );
            let found = select_candidate(
                candidates,
                &DataHomePaths::default(),
                nothing_listening,
                true,
            )
            .unwrap();
            assert_eq!(found.discovered.path, paths[0]);
            assert!(found.stale.is_empty());
            assert!(found.others.is_empty());
        }
    }

    #[test]
    fn an_explicit_path_is_the_only_discovery_candidate() {
        let explicit = PathBuf::from("/rig/explicit.json");
        let env_named = OsStr::new("/rig/from-env.json");

        assert_eq!(
            discovery_candidates(Some(&explicit), Some(env_named)),
            vec![explicit],
            "the caller's explicit override must exclude every fallback"
        );
    }

    #[test]
    fn implicit_discovery_skips_a_default_file_nothing_listens_at() {
        let root = unique_temp_dir("reachable-stale");
        let stale_path = root.join("runtime").join(CONNECTION_FILE_NAME);
        let live_path = root.join("temp").join("subc-user.connection.json");
        // A daemon that crashed left its file; the live one listens elsewhere.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gone_port = gone.local_addr().unwrap().port();
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_port = live.local_addr().unwrap().port();
        for (path, port) in [(&stale_path, gone_port), (&live_path, live_port)] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut info = sample_info();
            info.endpoints[0].port = port;
            write_atomic(path, &info).unwrap();
        }
        drop(gone);

        // Decide reachability by port rather than probing the network: on a
        // busy machine another process can take the freed port before the
        // probe runs, which made the stale file look live.
        let found = select_candidate(
            vec![stale_path.clone(), live_path.clone()],
            &DataHomePaths::default(),
            |info, _| info.endpoints[0].port == gone_port,
            true,
        )
        .unwrap();

        assert_eq!(found.discovered.path, live_path);
        assert_eq!(found.discovered.info.endpoints[0].port, live_port);
        assert_eq!(found.stale, vec![stale_path]);
        assert!(found.others.is_empty());
        drop(live);
    }

    #[test]
    fn implicit_discovery_keeps_the_installed_file_even_before_it_listens() {
        let root = unique_temp_dir("reachable-installed");
        let installed = prod_connection_file(root.path());
        let temp = root.join("subc-user.connection.json");
        let candidates = || vec![installed.clone(), temp.clone()];
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        write_atomic(&installed, &sample_info()).unwrap();
        write_atomic(&temp, &sample_info()).unwrap();

        let homes = DataHomePaths {
            caller: None,
            installed: vec![installed.clone()],
        };
        let discover = || select_candidate(candidates(), &homes, |_, _| true, true);
        let found = discover().unwrap();
        assert_eq!(found.discovered.path, installed);
        assert!(found.stale.is_empty());
        assert_eq!(found.others, vec![temp.clone()]);

        fs::write(&installed, "invalid connection file").unwrap();
        assert_eq!(discover().unwrap().discovered.path, temp);
        fs::remove_file(&installed).unwrap();
        assert_eq!(discover().unwrap().discovered.path, temp);
    }

    #[test]
    fn implicit_discovery_keeps_a_listening_file_and_names_the_rest() {
        let root = unique_temp_dir("reachable-first");
        let first = root.join("runtime").join(CONNECTION_FILE_NAME);
        let second = root.join("temp").join("subc-user.connection.json");
        for path in [&first, &second] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            write_atomic(path, &sample_info()).unwrap();
        }
        let mut checked = 0;
        let found = select_candidate(
            vec![first.clone(), second.clone()],
            &DataHomePaths::default(),
            |_, _| {
                checked += 1;
                false
            },
            true,
        )
        .unwrap();
        assert_eq!(found.discovered.path, first);
        assert!(found.stale.is_empty());
        assert_eq!(found.others, vec![second]);
        assert_eq!(
            checked, 1,
            "only files with a later alternative are checked"
        );

        // With every earlier file stale, the last is chosen unchecked and the
        // caller's own connection reports what it finds there.
        let mut checked = 0;
        let found = select_candidate(
            vec![first.clone(), root.join("absent.json")],
            &DataHomePaths::default(),
            |_, _| {
                checked += 1;
                true
            },
            true,
        )
        .unwrap();
        assert_eq!(found.discovered.path, first);
        assert_eq!(checked, 0, "a lone readable file is never checked");
    }

    /// A FIFO at a lower-priority candidate path (the temporary directory
    /// is shared) must neither be opened while a better candidate serves nor
    /// block discovery when it is the one being read.
    #[cfg(unix)]
    #[test]
    fn a_fifo_candidate_never_blocks_discovery() {
        let root = unique_temp_dir("reachable-fifo");
        let first = root.join("runtime").join(CONNECTION_FILE_NAME);
        fs::create_dir_all(first.parent().unwrap()).unwrap();
        write_atomic(&first, &sample_info()).unwrap();
        let fifo = root.join("subc-user.connection.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let within = |candidates: Vec<PathBuf>| {
            let (done, finished) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(select_candidate(
                    candidates,
                    &DataHomePaths::default(),
                    |_, _| false,
                    true,
                ));
            });
            finished
                .recv_timeout(Duration::from_secs(5))
                .expect("discovery blocked on a FIFO")
        };

        let found = within(vec![first.clone(), fifo.clone()]).unwrap();
        assert_eq!(found.discovered.path, first);

        let error = within(vec![fifo.clone()]).expect_err("a FIFO is no connection file");
        assert!(
            error.tried[0].reason.contains("regular file"),
            "{:?}",
            error.tried
        );
    }

    #[test]
    fn named_files_stay_exclusive_under_reachable_discovery() {
        let root = unique_temp_dir("reachable-named");
        let named = root.join("missing-rig.json");
        let error = discover_reachable(Some(&named)).expect_err("a missing named file fails");
        assert_eq!(
            error
                .tried
                .iter()
                .map(|tried| &tried.path)
                .collect::<Vec<_>>(),
            vec![&named]
        );
    }

    #[test]
    fn set_and_wrong_environment_path_fails_without_fallback() {
        let root = unique_temp_dir("env-exclusive");
        let runtime = root.join("runtime");
        let home = root.join("home");
        let temp = root.join("temp");
        let named = root.join("missing-rig.json");
        let production = prod_connection_file(&home);
        fs::create_dir_all(production.parent().expect("production parent"))
            .expect("create production parent");
        write_atomic(&production, &sample_info()).expect("write discoverable production file");

        assert_eq!(
            discovery_candidates(None, Some(named.as_os_str())),
            vec![named.clone()],
            "a named connection file must not be followed by discovery paths"
        );
        let candidates = discovery_candidates_with_environment(
            None,
            Some(named.as_os_str()),
            Some(runtime.as_os_str()),
            &[prod_connection_file(&home)],
            &temp,
        );
        let error = select_candidate(candidates, &DataHomePaths::default(), |_, _| false, false)
            .expect_err("set-and-wrong SUBC_CONNECTION_FILE must fail rather than use production");

        assert_eq!(
            error.tried,
            vec![TriedCandidate {
                path: named.clone(),
                reason: "not found".to_owned(),
            }],
            "the named rig path must be the only attempted file"
        );
        assert!(
            error.to_string().contains(&named.display().to_string()),
            "the failure must name the operator-selected rig path"
        );
        drop(root);
    }

    #[test]
    fn empty_environment_paths_are_unset_and_fallback_candidates_are_absolute() {
        let root = unique_temp_dir("empty-candidates");
        let runtime = root.join("runtime");
        let home = root.join("home");
        let temp = root.join("temp");
        let empty = OsStr::new("");

        let without_named_override = discovery_candidates_with_environment(
            None,
            None,
            Some(runtime.as_os_str()),
            &[prod_connection_file(&home)],
            &temp,
        );
        let with_empty_named_override = discovery_candidates_with_environment(
            None,
            Some(empty),
            Some(runtime.as_os_str()),
            &[prod_connection_file(&home)],
            &temp,
        );
        assert_eq!(with_empty_named_override, without_named_override);

        let without_runtime = discovery_candidates_with_environment(
            None,
            None,
            None,
            &[prod_connection_file(&home)],
            &temp,
        );
        let with_empty_runtime = discovery_candidates_with_environment(
            None,
            None,
            Some(empty),
            &[prod_connection_file(&home)],
            &temp,
        );
        assert_eq!(with_empty_runtime, without_runtime);
        assert!(
            with_empty_named_override.iter().all(|path| path.is_absolute())
                && with_empty_runtime.iter().all(|path| path.is_absolute()),
            "every fallback candidate must be absolute: {with_empty_named_override:?} {with_empty_runtime:?}"
        );

        drop(root);
    }

    #[test]
    fn discovery_without_overrides_keeps_three_rung_order_and_deduplicates() {
        let root = unique_temp_dir("candidate-order");
        let runtime = root.join("runtime");
        let home = root.join("home");
        let temp = root.join("temp");

        let candidates = discovery_candidates_with_environment(
            None,
            None,
            Some(runtime.as_os_str()),
            &[prod_connection_file(&home)],
            &temp,
        );
        assert_eq!(
            candidates,
            vec![
                runtime.join(CONNECTION_FILE_NAME),
                prod_connection_file(&home),
                temp.join(format!("subc-{}.connection.json", user_connection_token())),
            ],
            "readers must try runtime, production, then the per-user temp fallback"
        );

        let production = prod_connection_file(&home);
        let production_dir = production.parent().expect("production directory");
        let deduplicated = discovery_candidates_with_environment(
            None,
            None,
            Some(production_dir.as_os_str()),
            &[prod_connection_file(&home)],
            &temp,
        );
        assert_eq!(
            deduplicated,
            vec![
                production,
                temp.join(format!("subc-{}.connection.json", user_connection_token())),
            ],
            "one path reached through two rungs must only be tried once"
        );
        drop(root);
    }

    #[test]
    fn discover_on_a_temp_home_returns_the_parsed_production_file() {
        const CHILD_MARKER: &str = "SUBC_TRANSPORT_DISCOVERY_CHILD_EXPECTED";
        if let Some(expected) = env::var_os(CHILD_MARKER) {
            let expected = PathBuf::from(expected);
            let discovered = discover(None).expect("discover production connection file");
            assert_eq!(discovered.path, expected);
            assert_eq!(discovered.info, sample_info());
            return;
        }

        let root = unique_temp_dir("discover-home");
        let home = root.join("home");
        let temp = root.join("temp");
        fs::create_dir_all(&temp).expect("create child temp directory");
        let production = prod_connection_file(&home);
        fs::create_dir_all(production.parent().expect("production parent"))
            .expect("create production parent");
        write_atomic(&production, &sample_info()).expect("write production connection file");

        // Run the public environment-reading API in a child so this test does not
        // mutate process-global environment while sibling tests execute.
        let output = process::Command::new(env::current_exe().expect("current test executable"))
            .args([
                "--exact",
                "connection_file::tests::discover_on_a_temp_home_returns_the_parsed_production_file",
                "--nocapture",
            ])
            .env(CHILD_MARKER, &production)
            .env_remove("SUBC_CONNECTION_FILE")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", &home)
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .output()
            .expect("run isolated discovery child");
        assert!(
            output.status.success(),
            "discovery child failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        drop(root);
    }

    /// The service publishes in the run directory of its data home. A reader
    /// finds it there with the same variable, and also without it, through the
    /// definition of the service that names the folder.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn discovery_follows_the_service_to_another_data_home() {
        const TEST: &str =
            "connection_file::tests::discovery_follows_the_service_to_another_data_home";
        const CHILD: &str = "SUBC_TRANSPORT_OTHER_DATA_HOME_CHILD";
        if let Some(expected) = env::var_os(CHILD) {
            let expected = PathBuf::from(expected);
            assert_eq!(discover(None).unwrap().path, expected);
            // Nothing listens there yet, and a file in the temporary directory follows.
            let found = discover_reachable(None).unwrap();
            assert_eq!(found.discovered.path, expected);
            assert!(found.stale.is_empty());
            return;
        }

        let root = unique_temp_dir("discover-data-home");
        let (home, data, temp) = (root.join("home"), root.join("data"), root.join("temp"));
        fs::create_dir_all(&temp).unwrap();
        let published = run_dir(&data).join(CONNECTION_FILE_NAME);
        let leftover = temp.join(format!("subc-{}.connection.json", user_connection_token()));
        write_atomic(&published, &sample_info()).unwrap();
        write_atomic(&leftover, &sample_info()).unwrap();
        let run = |caller: Option<&Path>| {
            let mut child = process::Command::new(env::current_exe().unwrap());
            child
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, &published)
                .env_remove("SUBC_CONNECTION_FILE")
                .env_remove("XDG_RUNTIME_DIR")
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_DATA_HOME")
                .env("HOME", &home)
                .env("TMPDIR", &temp);
            if let Some(caller) = caller {
                child.env("XDG_DATA_HOME", caller);
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(Some(&data));

        let (definition, text) = if cfg!(target_os = "macos") {
            (
                home.join("Library/LaunchAgents/cortexkit.subc.plist"),
                format!("<plist><dict><key>EnvironmentVariables</key><dict><key>XDG_DATA_HOME</key><string>{}</string></dict></dict></plist>", data.display()),
            )
        } else {
            (
                home.join(".config/systemd/user/cortexkit-subc.service"),
                format!(
                    "[Service]\nEnvironment=\"XDG_DATA_HOME={}\"\n",
                    data.display()
                ),
            )
        };
        fs::create_dir_all(definition.parent().unwrap()).unwrap();
        fs::write(definition, text).unwrap();
        write_atomic(prod_connection_file(&home), &sample_info()).unwrap();
        run(None);
        run(Some(&data));
        run(Some(&root.join("another-data-home")));
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_data_home_names_no_connection_file() {
        let home = Path::new("/home/ada");
        let homes = DataHomePaths::new(Some(Path::new("relative")), None, Some(home));
        assert!(homes.caller.is_none());
        assert_eq!(homes.installed, vec![prod_connection_file(home)]);
        let homes = DataHomePaths::new(Some(&home.join(".local/share")), None, Some(home));
        assert!(!homes.is_inferred(&prod_connection_file(home)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn discovery_looks_in_the_usual_runtime_folder_last_when_the_variable_is_missing() {
        const TEST: &str = "connection_file::tests::discovery_looks_in_the_usual_runtime_folder_last_when_the_variable_is_missing";
        const CHILD: &str = "SUBC_TEST_USUAL_RUNTIME_CHILD";
        let usual = PathBuf::from(format!(
            "/run/user/{}/{CONNECTION_FILE_NAME}",
            rustix::process::geteuid().as_raw()
        ));
        if let Some(expected) = env::var_os(CHILD) {
            let asked = expected == "asked";
            let found = discovery_candidates(None, None);
            assert_eq!(found.last() == Some(&usual), asked, "{found:?}");
            assert_eq!(
                found.iter().filter(|path| **path == usual).count(),
                usize::from(asked)
            );
            for (explicit, named) in [
                (Some(Path::new("/chosen.json")), None),
                (None, Some(OsStr::new("/chosen.json"))),
            ] {
                assert_eq!(
                    discovery_candidates(explicit, named),
                    [PathBuf::from("/chosen.json")]
                );
            }
            return;
        }
        let home = subc_os::real_user_home_dir().unwrap();
        for (runtime, home, expected) in [
            (None, home.as_path(), "asked"),
            (Some("/somewhere/else"), home.as_path(), "not asked"),
            (None, Path::new("/isolated/home"), "not asked"),
        ] {
            let mut child = process::Command::new(env::current_exe().unwrap());
            child
                .args(["--exact", TEST])
                .env(CHILD, expected)
                .env("HOME", home)
                .env_remove("XDG_RUNTIME_DIR");
            if let Some(runtime) = runtime {
                child.env("XDG_RUNTIME_DIR", runtime);
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
    }

    #[test]
    fn write_atomic_sweeps_stale_temps_and_spares_recent_and_unrelated_files() {
        let dir = ScratchDir::new("subc-sweep");
        let target = dir.join("subc-connection.json");

        // A temp stranded by a dead writer: correct shape, old enough to sweep.
        let stale = dir.join(".subc-connection.json.99999.deadbeef.tmp");
        fs::write(&stale, b"stranded").expect("write stale");
        let old = SystemTime::now() - Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(&stale)
            .expect("open stale")
            .set_modified(old)
            .expect("backdate stale");

        // A temp from a writer that may still be mid-rename: same shape, fresh.
        // Sweeping this would race a concurrent publish.
        let recent = dir.join(".subc-connection.json.99998.feedface.tmp");
        fs::write(&recent, b"in flight").expect("write recent");

        // An old file that is not one of our temps. Age alone must not condemn it.
        let unrelated = dir.join("unrelated.txt");
        fs::write(&unrelated, b"not ours").expect("write unrelated");
        File::options()
            .write(true)
            .open(&unrelated)
            .expect("open unrelated")
            .set_modified(old)
            .expect("backdate unrelated");

        write_atomic(&target, &sample_info()).expect("publish");

        assert!(!stale.exists(), "a stale temp must be swept");
        assert!(
            recent.exists(),
            "a recent temp may belong to an in-flight publish and must be spared"
        );
        assert!(
            unrelated.exists(),
            "age alone must not condemn a file that is not one of our temps"
        );
        assert!(target.exists(), "the publish itself must still land");
    }

    #[test]
    fn debug_redacts_key_bytes() {
        let info = sample_info();
        let rendered = format!("{info:?}");
        assert!(
            rendered.contains("redacted"),
            "Debug must mark the key as redacted: {rendered}"
        );
        // The raw key byte pattern (0xab) must not appear anywhere in the output.
        assert!(
            !rendered.contains("171") && !rendered.to_lowercase().contains("ab, ab"),
            "Debug must not leak raw key bytes: {rendered}"
        );
    }

    #[test]
    fn validate_rejects_unsupported_schema_empty_endpoints_and_short_key() {
        let mut unsupported_schema = sample_info();
        unsupported_schema.schema = SCHEMA_VERSION + 1;
        let before = unsupported_schema.clone();
        let err = unsupported_schema
            .validate()
            .expect_err("unsupported schema must be rejected");
        assert!(matches!(
            err,
            ConnectionFileError::UnsupportedSchema {
                schema,
                supported: SCHEMA_VERSION,
            } if schema == SCHEMA_VERSION + 1
        ));
        assert_eq!(unsupported_schema, before, "validate must not mutate input");

        let mut empty_endpoints = sample_info();
        empty_endpoints.endpoints.clear();
        let before = empty_endpoints.clone();
        let err = empty_endpoints
            .validate()
            .expect_err("empty endpoint list must be rejected");
        assert!(matches!(
            err,
            ConnectionFileError::Invalid { ref reason }
                if reason == "connection file must include at least one endpoint"
        ));
        assert_eq!(empty_endpoints, before, "validate must not mutate input");

        let mut short_key = sample_info();
        short_key.key = vec![0xAB; MIN_KEY_LEN - 1];
        let before = short_key.clone();
        let err = short_key
            .validate()
            .expect_err("short key must be rejected");
        assert!(matches!(
            err,
            ConnectionFileError::KeyTooShort {
                len,
                min: MIN_KEY_LEN,
            } if len == MIN_KEY_LEN - 1
        ));
        assert_eq!(short_key, before, "validate must not mutate input");
    }

    #[test]
    fn optional_wire_version_round_trips() {
        let path = unique_temp_path();
        let legacy = sample_info();
        write_atomic(&path, &legacy).expect("write legacy connection file");
        let legacy_json = fs::read_to_string(&path).expect("read legacy connection file");
        assert!(!legacy_json.contains("wire_version"));
        assert_eq!(
            read_for_client(&path).expect("legacy file remains readable"),
            legacy
        );

        let mut current = sample_info();
        current.wire_version = Some(PROTOCOL_VERSION);
        write_atomic(&path, &current).expect("write current connection file");
        let current_json = fs::read_to_string(&path).expect("read current connection file");
        let current_json: serde_json::Value =
            serde_json::from_str(&current_json).expect("parse current connection file");
        assert_eq!(
            current_json["wire_version"].as_u64(),
            Some(u64::from(PROTOCOL_VERSION))
        );
        assert_eq!(
            read_for_client(&path).expect("current file is readable"),
            current
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn read_for_client_rejects_mismatched_wire_version() {
        let path = unique_temp_path();
        let mut info = sample_info();
        let file_version = PROTOCOL_VERSION + 1;
        info.wire_version = Some(file_version);
        write_atomic(&path, &info).expect("write mismatched connection file");

        let err = read_for_client(&path).expect_err("mismatched wire version must fail discovery");
        assert!(matches!(
            err,
            ConnectionFileError::WireVersionMismatch { file, supported }
                if file == file_version && supported == PROTOCOL_VERSION
        ));
        let rendered = err.to_string();
        assert!(rendered.contains(&file_version.to_string()));
        assert!(rendered.contains(&PROTOCOL_VERSION.to_string()));
        assert!(rendered.contains("binary must be upgraded"));
        let _ = fs::remove_file(&path);
    }

    fn unix_endpoint() -> LocalEndpoint {
        LocalEndpoint::Unix {
            path: PathBuf::from("/run/user/1000/cortexkit/subc.sock"),
        }
    }

    fn pipe_endpoint() -> LocalEndpoint {
        LocalEndpoint::Pipe {
            name: r"\\.\pipe\subc-0123456789abcdef".to_owned(),
        }
    }

    /// Writes raw JSON as an owner-only file so a test can hand the readers a
    /// shape the writer would never produce.
    fn write_raw_owner_only(path: &Path, json: &serde_json::Value) {
        let mut file = open_owner_only_new(path).expect("create owner-only fixture");
        file.write_all(&serde_json::to_vec_pretty(json).unwrap())
            .expect("write fixture");
    }

    #[test]
    fn local_endpoint_serialises_as_kind_tagged_objects() {
        assert_eq!(
            serde_json::to_value(unix_endpoint()).unwrap(),
            serde_json::json!({"kind": "unix", "path": "/run/user/1000/cortexkit/subc.sock"})
        );
        assert_eq!(
            serde_json::to_value(pipe_endpoint()).unwrap(),
            serde_json::json!({"kind": "pipe", "name": r"\\.\pipe\subc-0123456789abcdef"})
        );
    }

    #[test]
    fn writer_without_local_endpoint_matches_write_atomic_byte_for_byte() {
        let dir = unique_temp_dir("local-endpoint-absent");
        let plain = dir.join("plain.json");
        let variant = dir.join("variant.json");
        write_atomic(&plain, &sample_info()).expect("write plain");
        write_atomic_with_local_endpoint(&variant, &sample_info(), None).expect("write variant");

        let variant_bytes = fs::read(&variant).unwrap();
        assert_eq!(fs::read(&plain).unwrap(), variant_bytes);
        assert!(
            !String::from_utf8(variant_bytes)
                .unwrap()
                .contains("local_endpoint"),
            "an absent endpoint must be omitted, never written as null"
        );

        let read_back = read_with_local_endpoint(&variant).expect("read variant");
        assert_eq!(read_back.info, sample_info());
        assert_eq!(read_back.local_endpoint, None);
    }

    #[test]
    fn local_endpoint_round_trips_and_the_plain_reader_still_parses_the_file() {
        for endpoint in [unix_endpoint(), pipe_endpoint()] {
            let dir = unique_temp_dir("local-endpoint-round-trip");
            let path = dir.join(CONNECTION_FILE_NAME);
            let mut info = sample_info();
            info.wire_version = Some(PROTOCOL_VERSION);
            write_atomic_with_local_endpoint(&path, &info, Some(&endpoint)).expect("write");

            let json: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                json["local_endpoint"],
                serde_json::to_value(&endpoint).unwrap()
            );
            assert_eq!(json["schema"], serde_json::json!(SCHEMA_VERSION));

            assert_eq!(
                read_with_local_endpoint(&path).expect("read with endpoint"),
                ConnectionInfoWithLocalEndpoint {
                    info: info.clone(),
                    local_endpoint: Some(endpoint.clone()),
                }
            );
            assert_eq!(
                read_for_client_with_local_endpoint(&path)
                    .expect("client read with endpoint")
                    .local_endpoint,
                Some(endpoint)
            );
            // Existing readers ignore the key and see the same ConnectionInfo.
            assert_eq!(read(&path).expect("plain read"), info);
            assert_eq!(read_for_client(&path).expect("plain client read"), info);
        }
    }

    #[test]
    fn a_file_written_before_local_endpoint_existed_reads_as_absent() {
        let dir = unique_temp_dir("local-endpoint-legacy");
        let path = dir.join(CONNECTION_FILE_NAME);
        // The exact key set an older daemon writes, with no wire_version either.
        let key = vec![0xABu8; KEY_LEN];
        let daemon_id = [0x11u8; DAEMON_ID_LEN];
        write_raw_owner_only(
            &path,
            &serde_json::json!({
                "schema": SCHEMA_VERSION,
                "endpoints": [{"host": "127.0.0.1", "port": 8799}],
                "key": key,
                "daemon_id": daemon_id,
                "pid": 4242,
                "daemon_ver": "subc-test",
            }),
        );

        assert_eq!(read(&path).expect("legacy plain read"), sample_info());
        let read_back = read_with_local_endpoint(&path).expect("legacy read with endpoint");
        assert_eq!(read_back.info, sample_info());
        assert_eq!(read_back.local_endpoint, None);
    }

    #[test]
    fn a_malformed_local_endpoint_is_an_error_not_absent_and_the_plain_reader_ignores_it() {
        let malformed = [
            serde_json::json!({"kind": "tcp", "host": "127.0.0.1"}),
            serde_json::json!({"kind": "unix"}),
            serde_json::json!({"path": "/tmp/subc.sock"}),
            serde_json::json!("/tmp/subc.sock"),
            serde_json::json!({"kind": "unix", "path": ""}),
            serde_json::json!({"kind": "pipe", "name": ""}),
        ];
        for (index, endpoint) in malformed.into_iter().enumerate() {
            let dir = unique_temp_dir("local-endpoint-malformed");
            let path = dir.join(CONNECTION_FILE_NAME);
            let mut json = serde_json::to_value(sample_info()).unwrap();
            json["local_endpoint"] = endpoint.clone();
            write_raw_owner_only(&path, &json);

            assert!(
                matches!(
                    read_with_local_endpoint(&path),
                    Err(ConnectionFileError::JsonRead { .. } | ConnectionFileError::Invalid { .. })
                ),
                "case {index}: {endpoint} must not read as an absent endpoint"
            );
            assert_eq!(
                read(&path).expect("plain reader ignores local_endpoint"),
                sample_info(),
                "case {index}"
            );
        }
    }

    #[test]
    fn writer_refuses_an_empty_local_endpoint_without_publishing() {
        let dir = unique_temp_dir("local-endpoint-empty");
        let path = dir.join(CONNECTION_FILE_NAME);
        for endpoint in [
            LocalEndpoint::Unix {
                path: PathBuf::new(),
            },
            LocalEndpoint::Pipe {
                name: String::new(),
            },
        ] {
            assert!(matches!(
                write_atomic_with_local_endpoint(&path, &sample_info(), Some(&endpoint)),
                Err(ConnectionFileError::Invalid { .. })
            ));
            assert!(!path.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_with_local_endpoint_keeps_the_owner_only_check() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir("local-endpoint-perms");
        let path = dir.join(CONNECTION_FILE_NAME);
        write_atomic_with_local_endpoint(&path, &sample_info(), Some(&unix_endpoint()))
            .expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("relax");
        assert!(matches!(
            read_with_local_endpoint(&path),
            Err(ConnectionFileError::InsecurePermissions { mode, .. }) if mode == 0o644
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_rejects_group_or_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;

        let path = unique_temp_path();
        write_atomic(&path, &sample_info()).expect("write owner-only file");
        // Loosen permissions as if the key leaked to other local users.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("relax permissions");

        let err = read(&path).expect_err("group/world-readable key file must be rejected");
        assert!(
            matches!(err, ConnectionFileError::InsecurePermissions { mode, .. } if mode == 0o644),
            "expected InsecurePermissions, got {err:?}"
        );
        let _ = fs::remove_file(&path);
    }
}
