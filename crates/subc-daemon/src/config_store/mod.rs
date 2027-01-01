//! Durable configuration authority. Callers serialize access under the daemon's
//! gate lock and run disk/keychain work on a blocking worker. A successful commit
//! is the only permission to report approval or start delivery; `anchor_pending`
//! means the bytes committed but their sealed anchor has not caught up yet.
//! While unstamped, retained bytes are history, not authority. In digest-only
//! mode the committed in-memory stamp rules during the run: editing the file's
//! stamped bit cannot re-enable the gate. A restart reads the file as found: a
//! present file that does not parse as a store opens in recovery on every
//! platform, never as "never stamped". Deleting the file, or rewriting it into
//! another well-formed store, while the daemon is stopped, and replaying an
//! older store file, remain the documented digest-only limitation.

pub(crate) mod approvers;
pub(crate) mod disk;
mod fleet;
#[cfg(test)]
pub(crate) use fleet::FLEET_STORE_BYTES_FOR_TEST;
mod writer_lock;
pub use writer_lock::{StoreWriterLock, WriterLockError};
mod parsed_daemons;
mod records;
mod release_settings;
mod releases;
mod shared;
mod stored_snapshot;
#[cfg(feature = "test-support")]
pub mod testing;
#[cfg(test)]
mod tests;

pub use approvers::Approvers;
pub use records::*;
pub use release_settings::*;
pub use releases::*;
pub use shared::Shared;
pub use stored_snapshot::StoredSnapshot;

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
};
use subc_config::ApprovalChannel;
use subc_os::config_keychain::{
    AnchorState, KeychainError, KeychainState, KeychainStore, StoreAnchor, StoreKey,
};

pub const STORE_FORMAT_VERSION: u32 = 1;
pub const STORE_FILE: &str = "approved.json";
/// Bound both reads and publications so a successful commit remains readable.
pub const STORE_BYTE_LIMIT: usize = 64 * 1024 * 1024;
const KEYCHAIN_SERVICE: &str = "com.cortexkit.subc.config-gate";
// A build-version floor would block undo even to releases that read `no_check_by_setting`.
const FIRST_RELEASE_READING_NO_CHECK_BY_SETTING: &str = "0.59.0";

pub(crate) fn wall_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreState {
    Unstamped,
    Stamped,
    StoreUnverified,
    StoreMissing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreErrorCode {
    StoreUnverified,
    StoreMissing,
    StoreTampered,
    StoreTooLarge,
    AnchorPending,
    GenerationPruned,
    GenerationMissing,
    RevisionExhausted,
    InvalidState,
    Io,
}

#[derive(Debug)]
pub struct StoreError {
    pub code: StoreErrorCode,
    pub detail: String,
    /// The system didn't hand over the store or its anchor, so this error says
    /// nothing about what they hold.
    unread: bool,
}
impl StoreError {
    fn new(code: StoreErrorCode, detail: impl ToString) -> Self {
        Self {
            code,
            detail: detail.to_string(),
            unread: false,
        }
    }
    fn unread(detail: impl std::fmt::Display) -> Self {
        Self {
            unread: true,
            ..Self::new(
                StoreErrorCode::Io,
                format!("the approved settings can't be read for a check: {detail}"),
            )
        }
    }
    fn serialization(error: impl ToString) -> Self {
        Self::new(StoreErrorCode::InvalidState, error)
    }
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.detail)
    }
}
impl std::error::Error for StoreError {}
impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::new(StoreErrorCode::Io, error)
    }
}
impl From<disk::ReadError> for StoreError {
    fn from(error: disk::ReadError) -> Self {
        match error {
            disk::ReadError::Io(error) => Self::unread(error),
            disk::ReadError::Refused(detail) => Self::new(StoreErrorCode::StoreUnverified, detail),
        }
    }
}

/// Emitted by the store, drained by the caller into the daemon activity log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreActivity {
    pub event: &'static str,
    pub detail: String,
}

/// Shared stand-in anchor for daemon-owner unit tests, never a host keychain.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestStoreKey(std::sync::Arc<std::sync::Mutex<tests::MemoryKey>>);

#[cfg(test)]
impl TestStoreKey {
    pub(crate) fn fail_load(&self, error: Option<KeychainError>) {
        self.0.lock().unwrap().load_error = error;
    }

    pub(crate) fn remove(&self) {
        self.0.lock().unwrap().key = None;
    }

    pub(crate) fn fail_anchor(&self, fail: bool) {
        self.0.lock().unwrap().set_anchor_failure(fail);
    }

    pub(crate) fn anchor_calls(&self) -> usize {
        self.0.lock().unwrap().anchor_calls()
    }
}

#[derive(Clone, Debug)]
pub struct StoreStatus {
    pub state: StoreState,
    pub integrity: IntegrityMode,
    pub revision: u64,
    pub base_revision: u64,
    pub anchor_pending: bool,
    pub warnings: Vec<String>,
}

/// An absolute path persisted by installation in the service definition. It is
/// never re-resolved from environment variables at store open time.
pub struct StoreRoot(PathBuf);
impl StoreRoot {
    pub fn from_service_definition(path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "store root must be absolute",
            ));
        }
        Ok(Self(path))
    }
    /// Installation default only. Windows uses the token/registry profile, not
    /// APPDATA, LOCALAPPDATA, USERPROFILE or XDG values from a process.
    pub fn installation_default() -> io::Result<Self> {
        #[cfg(windows)]
        let path = subc_os::profile_dir()?
            .join("AppData")
            .join("Local")
            .join("cortexkit")
            .join("config");
        #[cfg(not(windows))]
        let path = subc_os::real_user_home_dir()?
            .join(".local")
            .join("share")
            .join("cortexkit")
            .join("config");
        Self::from_service_definition(path)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Envelope {
    format_version: u32,
    revision: u64,
    previous_digest: Option<[u8; 32]>,
    integrity: IntegrityMode,
    body: StoreBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    mac: Option<[u8; 32]>,
}
impl Envelope {
    /// Serialize the envelope and seal it. The format writes the MAC as the last
    /// member, and it covers exactly the bytes without it. That binds the mode
    /// and format as well as the body in the crash window before anchoring.
    fn sealed_bytes(&mut self, key: Option<&StoreKey>) -> Result<Vec<u8>, StoreError> {
        #[cfg(test)]
        crate::registration_cost::count(|cost| cost.encodes += 1);
        #[cfg(test)]
        let _encode = crate::registration_cost::time(crate::registration_cost::Stage::StoreEncode);
        self.mac = None;
        let mut bytes = serde_json::to_vec(self).map_err(StoreError::serialization)?;
        if let Some(key) = key {
            let mac = self.mac_over_bytes(key, &bytes);
            bytes.pop();
            bytes.extend(mac_member(&mac));
            self.mac = Some(mac);
        }
        Ok(bytes)
    }
    fn mac_over_bytes(&self, key: &StoreKey, body: &[u8]) -> [u8; 32] {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts 32 bytes");
        mac.update(b"subc-config-store-v1\0");
        mac.update(&self.revision.to_be_bytes());
        mac.update(&[u8::from(self.previous_digest.is_some())]);
        mac.update(&self.previous_digest.unwrap_or([0; 32]));
        mac.update(&Sha256::digest(body));
        mac.finalize().into_bytes().into()
    }
    fn valid_mac(&self, key: &StoreKey, bytes: &[u8]) -> bool {
        use subtle::ConstantTimeEq;
        let Some(saved) = self.mac else {
            return false;
        };
        // Authenticate the exact bytes before the MAC, not a deserialized and
        // reserialized body: unknown fields and changed whitespace must not
        // disappear during crash recovery.
        let Some(prefix) = bytes.strip_suffix(mac_member(&saved).as_slice()) else {
            return false;
        };
        let mut unsigned = prefix.to_vec();
        unsigned.push(b'}');
        bool::from(saved.ct_eq(&self.mac_over_bytes(key, &unsigned)))
    }
}

/// The MAC as the last member of the envelope, with the bracket that closes it.
fn mac_member(mac: &[u8; 32]) -> Vec<u8> {
    let mut member = b",\"mac\":".to_vec();
    member.extend(serde_json::to_vec(mac).expect("fixed byte array serializes"));
    member.push(b'}');
    member
}

enum Backend {
    Unsupported,
    Os(KeychainStore),
    Unavailable(String),
    #[cfg(feature = "test-support")]
    File(subc_os::config_keychain::testing::FileKeyStore),
    #[cfg(test)]
    Memory(std::sync::Arc<std::sync::Mutex<tests::MemoryKey>>),
}
impl Backend {
    fn production() -> Self {
        match KeychainStore::open(KEYCHAIN_SERVICE) {
            Ok(store) => Self::Os(store),
            Err(KeychainError::Unsupported) => Self::Unsupported,
            Err(error) => Self::Unavailable(key_access_error(&error).detail),
        }
    }
    fn load(&self) -> Result<Option<KeychainState>, StoreError> {
        let result = match self {
            Self::Unsupported => return Ok(None),
            Self::Unavailable(error) => {
                return Err(StoreError::new(StoreErrorCode::StoreUnverified, error))
            }
            Self::Os(store) => store.load(),
            #[cfg(feature = "test-support")]
            Self::File(store) => store.load(),
            #[cfg(test)]
            Self::Memory(store) => return store.lock().unwrap().load(),
        };
        result.map_err(|error| key_access_error(&error))
    }
    fn create(&self) -> Result<(), StoreError> {
        let mut bytes = [0; 32];
        getrandom::getrandom(&mut bytes).map_err(StoreError::serialization)?;
        let result = match self {
            Self::Os(store) => store.create(StoreKey::new(bytes)),
            #[cfg(feature = "test-support")]
            Self::File(store) => store.create(StoreKey::new(bytes)),
            #[cfg(test)]
            Self::Memory(store) => {
                store.lock().unwrap().key = Some(bytes);
                return Ok(());
            }
            _ => {
                return Err(StoreError::new(
                    StoreErrorCode::StoreUnverified,
                    "sealing unavailable",
                ))
            }
        };
        result.map_err(|e| StoreError::new(StoreErrorCode::StoreUnverified, e))
    }
    fn seal_available(&self) -> bool {
        !matches!(self, Self::Unsupported)
    }
    fn anchor(&self, pair: StoreAnchor, stamped: bool) -> Result<(), StoreError> {
        let result = match self {
            Self::Os(store) => {
                if stamped {
                    store.update_anchor(pair)
                } else {
                    store.clear_anchor(pair.revision)
                }
            }
            #[cfg(feature = "test-support")]
            Self::File(store) => {
                if stamped {
                    store.update_anchor(pair)
                } else {
                    store.clear_anchor(pair.revision)
                }
            }
            #[cfg(test)]
            Self::Memory(store) => return store.lock().unwrap().anchor(pair, stamped),
            _ => {
                return Err(StoreError::new(
                    StoreErrorCode::StoreUnverified,
                    "key access unavailable; restore key access",
                ))
            }
        };
        result.map_err(|e| StoreError::new(StoreErrorCode::AnchorPending, e))
    }
}

fn key_access_error(error: &KeychainError) -> StoreError {
    let class = match error {
        KeychainError::Unsupported => "Unsupported",
        KeychainError::Unavailable => "Unavailable",
        KeychainError::Denied => "Denied",
        KeychainError::NotEntitled => "NotEntitled",
        KeychainError::Missing => "Missing",
        KeychainError::AlreadyExists => "AlreadyExists",
        KeychainError::InvalidData => "InvalidData",
        KeychainError::InvalidRequirement => "InvalidRequirement",
        KeychainError::RevisionConflict => "RevisionConflict",
        KeychainError::OsStatus(_) => "OsStatus",
        KeychainError::Io(_) => "Io",
        _ => "Unknown",
    };
    StoreError {
        // Of a missing or damaged item, the keychain did say what it holds.
        unread: matches!(
            error,
            KeychainError::Unsupported
                | KeychainError::Unavailable
                | KeychainError::Denied
                | KeychainError::NotEntitled
                | KeychainError::InvalidRequirement
                | KeychainError::OsStatus(_)
                | KeychainError::Io(_)
        ),
        ..StoreError::new(StoreErrorCode::StoreUnverified, format!("{class}: {error}"))
    }
}

struct UnanchoredAck {
    visible: StoreBody,
    tuple: Tuple,
    generation: u64,
}

#[cfg(test)]
pub(crate) type IoThreads =
    std::sync::Arc<std::sync::Mutex<Vec<(&'static str, std::thread::ThreadId)>>>;

#[derive(PartialEq, Eq)]
struct IntegrityFingerprint {
    store: Option<disk::Fingerprint>,
    #[cfg(feature = "test-support")]
    anchor: Option<disk::Fingerprint>,
}

/// How long an unchanged store file counts as verified without reading it again.
const FULL_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

struct VerifiedBytes {
    file: disk::Fingerprint,
    digest: [u8; 32],
    at: tokio::time::Instant,
}

/// One instance per daemon, serialized by its gate lock. No method reads live
/// configuration files. Diagnostic snapshots are validated and redacted; approved
/// delivery bytes may contain vault reference names, never literal secret values.
pub struct ConfigStore {
    root: StoreRoot,
    backend: Backend,
    envelope: Envelope,
    state: StoreState,
    publication_sequence: u64,
    expected_digest: Option<[u8; 32]>,
    last_integrity_poll: Option<(IntegrityFingerprint, tokio::time::Instant)>,
    /// The file as it was before its bytes last had the expected digest.
    verified_bytes: std::sync::Mutex<Option<VerifiedBytes>>,
    pending_anchor: Option<(StoreAnchor, bool)>,
    pending_prior_anchor: Option<AnchorState>,
    warnings: Vec<String>,
    degraded_key: Option<String>,
    key_status_revision: u64,
    key_warning_logged: bool,
    activities: Vec<StoreActivity>,
    deferred_failure: Option<StoreBody>,
    // The approved-store file containing the ACK has been atomically renamed,
    // but that ACK is not activation authority until the keychain anchor commits.
    // Readers and a competing NACK use the previous pending/active vector.
    unanchored_ack: Option<UnanchoredAck>,
    /// The generation this daemon booted its approved configuration from.
    booted_generation: Option<u64>,
    /// This daemon serves its booted generation, but the store doesn't say so
    /// yet, because the write failed.
    ready_unrecorded: bool,
    parsed_daemons: parsed_daemons::ParsedDaemons,
    #[cfg(test)]
    byte_limit: usize,
    #[cfg(test)]
    io_threads: Option<IoThreads>,
    #[cfg(feature = "test-support")]
    hooks: Option<testing::TestSupport>,
}
impl ConfigStore {
    pub(crate) fn update_consent_file(&self) -> PathBuf {
        self.root.path().join("update-consent.json")
    }

    /// A process-local witness of atomic publication. Recovery can repeat the
    /// persisted revision and generation, but never resets this sequence.
    pub(crate) fn publication_sequence(&self) -> u64 {
        self.publication_sequence
    }

    /// Whether settings were approved on this computer before and aren't now:
    /// a person turned that off. Several traces say so, because an older daemon
    /// drops the record of the switch when it writes the store, and old
    /// generations are pruned.
    pub(crate) fn was_turned_off(&self) -> bool {
        let (state, body) = self.loaded_admission_state();
        state == StoreState::Unstamped
            && (body.approval_switch.is_some()
                || body.last_generation > 0
                || !body.pruned.is_empty()
                // Being sealed is no trace: the approval keys and the fleet's
                // settings are kept here before protection was ever on.
                || body.history_lost)
    }

    pub(crate) fn key_status_revision(&self) -> u64 {
        self.key_status_revision
    }

    /// Write the store as a daemon that doesn't know since when settings
    /// approval is on or off.
    #[cfg(all(
        test,
        target_os = "linux",
        feature = "test-support",
        not(feature = "dev-desktop-approval")
    ))]
    pub(crate) fn rewrite_as_an_older_daemon_for_test(&mut self) {
        let mut body = self.envelope.body.clone();
        body.approval_switch = None;
        self.publish(body, false, wall_time_ms()).unwrap();
    }

    /// Take away the one way back to the programs before the last update.
    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn forget_replaced_programs_for_test(&mut self, module: &str) {
        let mut releases = self.envelope.body.releases.clone();
        releases.modules.get_mut(module).unwrap().previous = None;
        self.record_releases(releases).unwrap();
    }

    #[cfg(all(test, unix))]
    pub(crate) fn clear_delivery_snapshot_for_test(&mut self, generation: u64) {
        let mut body = self.envelope.body.clone();
        body.generations.get_mut(&generation).unwrap().delivery = None;
        self.publish(body, false, wall_time_ms()).unwrap();
    }

    /// As after a restart into `generation` that never became ready.
    #[cfg(all(test, unix))]
    pub(crate) fn fail_daemon_for_test(&mut self, generation: u64) {
        let mut body = self.envelope.body.clone();
        mark_daemon_failed(body.generations.get_mut(&generation).unwrap());
        self.publish(body, false, wall_time_ms()).unwrap();
    }
    /// A verified loaded view for gate-locked admission. The owner performs
    /// `check` outside the module gate before preparing the launch witness.
    pub(crate) fn loaded_admission_state(&self) -> (StoreState, &StoreBody) {
        (
            self.state,
            self.deferred_failure
                .as_ref()
                .or(self.unanchored_ack.as_ref().map(|ack| &ack.visible))
                .unwrap_or(&self.envelope.body),
        )
    }

    /// The cache publisher has already verified authority under its owner lock.
    /// Observe the anchor barrier without repeating disk or keychain checks.
    pub(crate) fn loaded_anchor_pending(&self) -> bool {
        self.pending_anchor.is_some()
    }

    /// [`Self::delivery_ready`] right after a successful [`Self::check`] under
    /// the same owner lock.
    pub(crate) fn checked_delivery_ready(&self) -> Result<(), StoreError> {
        self.usable()?;
        if self.pending_anchor.is_some() {
            return Err(StoreError::new(
                StoreErrorCode::AnchorPending,
                "anchor update pending",
            ));
        }
        Ok(())
    }

    /// The service's own settings that `delivery` holds, parsed. `None` if they
    /// are absent or invalid.
    pub(crate) fn daemon_config(
        &self,
        delivery: &DeliverySnapshot,
    ) -> Option<std::sync::Arc<crate::daemon_config::DaemonConfig>> {
        self.parsed_daemons.get(delivery.daemon.as_ref()?)
    }
    #[cfg(test)]
    pub(crate) fn observe_io_threads(&mut self, threads: IoThreads) {
        self.io_threads = Some(threads);
    }

    #[cfg(test)]
    fn observe_io_thread(&self, operation: &'static str) {
        if let Some(threads) = &self.io_threads {
            threads
                .lock()
                .unwrap()
                .push((operation, std::thread::current().id()));
        }
    }

    /// Unit tests never consult a host keychain, even on a signed test runner.
    #[cfg(test)]
    pub(crate) fn open_digest_only_for_tests(root: StoreRoot) -> Self {
        Self::load(root, Backend::Unsupported)
    }
    #[cfg(test)]
    pub(crate) fn open_sealed_for_tests(root: StoreRoot, key: TestStoreKey) -> Self {
        Self::load(root, Backend::Memory(key.0))
    }
    /// Reads only; the first stamp creates the directory and file. Caller must
    /// hold its daemon single-writer/start lock until this instance is dropped.
    pub fn open(root: StoreRoot) -> Self {
        Self::load(root, Backend::production())
    }

    fn load(root: StoreRoot, backend: Backend) -> Self {
        let mut store = Self {
            root,
            backend,
            envelope: Envelope {
                format_version: STORE_FORMAT_VERSION,
                revision: 0,
                previous_digest: None,
                integrity: IntegrityMode::DigestOnly,
                body: StoreBody::default(),
                mac: None,
            },
            state: StoreState::Unstamped,
            publication_sequence: 0,
            expected_digest: None,
            last_integrity_poll: None,
            verified_bytes: Default::default(),
            pending_anchor: None,
            pending_prior_anchor: None,
            warnings: Vec::new(),
            degraded_key: None,
            key_status_revision: 0,
            key_warning_logged: false,
            activities: Vec::new(),
            deferred_failure: None,
            unanchored_ack: None,
            booted_generation: None,
            ready_unrecorded: false,
            parsed_daemons: Default::default(),
            #[cfg(test)]
            byte_limit: STORE_BYTE_LIMIT,
            #[cfg(test)]
            io_threads: None,
            #[cfg(feature = "test-support")]
            hooks: None,
        };
        if let Err(error) = store.start_check() {
            store.state = if error.code == StoreErrorCode::StoreMissing {
                StoreState::StoreMissing
            } else {
                StoreState::StoreUnverified
            };
            if !error.unread {
                store.tamper_activity(&error.to_string());
            }
            store.warnings.push(error.to_string());
        }
        store
    }

    fn start_check(&mut self) -> Result<(), StoreError> {
        let key = match self.backend.load() {
            Ok(key) => key,
            Err(error) => return self.degrade_unstamped(error),
        };
        let bytes = disk::read(&self.path())?;
        self.expected_digest = bytes.as_deref().map(hash);
        #[cfg(test)]
        let _parse = crate::registration_cost::time(crate::registration_cost::Stage::StoreParse);
        if let Some((key, bytes)) = key.as_ref().zip(bytes.as_deref()) {
            if let Some(envelope) = stamped_before_anchor(key, bytes) {
                self.await_anchor(envelope, key.anchor);
                return Ok(());
            }
        }
        // A cleared sealed anchor makes all file states non-authoritative. In
        // particular an old stamped store cannot re-enable the gate after unstamp.
        if key
            .as_ref()
            .is_some_and(|k| k.anchor.current.is_none() && k.anchor.high_water > 0)
        {
            if let Some(bytes) = &bytes {
                if let Ok(mut envelope) = serde_json::from_slice::<Envelope>(bytes) {
                    if envelope.format_version == STORE_FORMAT_VERSION
                        && !envelope.body.requires_anchor()
                        && envelope.revision == key.as_ref().unwrap().anchor.high_water
                        && envelope.valid_mac(&key.as_ref().unwrap().key, bytes)
                    {
                        envelope.body.share_snapshots();
                        self.envelope = envelope;
                    }
                }
            }
            self.warnings
                .push("Sealed anchor is cleared; files are authoritative".into());
            if self.envelope.revision == 0 {
                self.warnings.push(
                    "Lost or replayed store: generation-id continuity is not guaranteed".into(),
                );
                self.envelope.body.history_lost = true;
            }
            self.envelope.integrity = IntegrityMode::Sealed;
            self.envelope.revision = key.as_ref().unwrap().anchor.high_water;
            return Ok(());
        }
        let Some(bytes) = bytes else {
            if key.as_ref().is_some_and(|k| k.anchor.current.is_some()) {
                return Err(StoreError::new(
                    StoreErrorCode::StoreMissing,
                    "anchored store is missing",
                ));
            }
            return Ok(());
        };
        let value = serde_json::from_slice::<serde_json::Value>(&bytes);
        if value
            .as_ref()
            .ok()
            .and_then(|v| v.get("format_version"))
            .and_then(|v| v.as_u64())
            .is_some_and(|v| v != u64::from(STORE_FORMAT_VERSION))
        {
            return Err(StoreError::new(
                StoreErrorCode::StoreUnverified,
                "unsupported store format",
            ));
        }
        // Every writer publishes revision 1 or later. A present file that is
        // not a well-formed store is corruption, never evidence of an install
        // that was never stamped, with or without a sealed anchor.
        let envelope = match serde_json::from_slice::<Envelope>(&bytes) {
            Ok(mut envelope) if envelope.revision > 0 => {
                envelope.body.share_snapshots();
                envelope
            }
            _ => {
                return Err(StoreError::new(
                    StoreErrorCode::StoreUnverified,
                    "approved store is present but unparseable",
                ))
            }
        };
        let key_missing = key.is_none();
        if let Some(key) = key {
            if let Some(anchor) = key.anchor.current {
                let exact = self.expected_digest == Some(anchor.sha256)
                    && envelope.revision == anchor.revision;
                let next = anchor.revision.checked_add(1) == Some(envelope.revision)
                    && envelope.previous_digest == Some(anchor.sha256)
                    && envelope.valid_mac(&key.key, &bytes);
                if envelope.integrity != IntegrityMode::Sealed || !(exact || next) {
                    return Err(StoreError::new(
                        StoreErrorCode::StoreUnverified,
                        "sealed store does not match anchor",
                    ));
                }
                if next {
                    self.await_anchor(envelope, key.anchor);
                } else {
                    self.state = if envelope.body.stamped {
                        StoreState::Stamped
                    } else {
                        StoreState::Unstamped
                    };
                    self.envelope = envelope;
                }
                return Ok(());
            }
        }
        if envelope.integrity == IntegrityMode::Sealed {
            let error = StoreError::new(
                StoreErrorCode::StoreUnverified,
                "sealed key missing or unavailable; restore key access",
            );
            return if self.backend.seal_available() && key_missing {
                self.degrade_unstamped(key_access_error(&KeychainError::Missing))
            } else {
                Err(error)
            };
        }
        self.state = if envelope.body.stamped {
            StoreState::Stamped
        } else {
            StoreState::Unstamped
        };
        self.envelope = envelope;
        if self.backend.seal_available() {
            self.warnings
                .push("Re-stamp would seal this digest-only store".into());
        }
        Ok(())
    }

    /// Take the store that follows `prior`, and let the anchor follow now. If
    /// the keychain refuses, the store counts all the same, and only new
    /// approvals wait.
    fn await_anchor(&mut self, envelope: Envelope, prior: AnchorState) {
        self.envelope = envelope;
        self.pending_prior_anchor = Some(prior);
        self.pending_anchor = Some((
            StoreAnchor {
                revision: self.envelope.revision,
                sha256: self.expected_digest.expect("the store was just read"),
            },
            self.envelope.body.requires_anchor(),
        ));
        if let Err(error) = self.retry_anchor() {
            tracing::warn!(%error, "the approved settings aren't anchored yet; the service tries again");
            self.warnings.push(error.to_string());
        }
        self.state = if self.envelope.body.stamped || self.pending_anchor.is_some() {
            StoreState::Stamped
        } else {
            StoreState::Unstamped
        };
    }

    fn degrade_unstamped(&mut self, error: StoreError) -> Result<(), StoreError> {
        let bytes = disk::read(&self.path())?;
        if let Some(bytes) = bytes {
            let record = serde_json::from_slice::<Envelope>(&bytes).ok();
            if !record.is_some_and(|record| {
                record.format_version == STORE_FORMAT_VERSION
                    && record.revision > 0
                    && !record.body.stamped
                    && !record.body.restores.protects_modules()
            }) {
                return Err(error);
            }
        }
        // Only absence or the unverified stamped bit selects this fallback; no
        // retained approvals, history, programs or settings become authority.
        // Same-user key deletion plus record rewriting can disguise a stamped
        // install as unstamped, an accepted limitation while the daemon is stopped.
        // A data-protection keychain closes the key-deletion half of that gap.
        self.envelope = Envelope {
            format_version: STORE_FORMAT_VERSION,
            revision: 0,
            previous_digest: None,
            integrity: IntegrityMode::DigestOnly,
            body: StoreBody::default(),
            mac: None,
        };
        self.expected_digest = None;
        self.state = StoreState::Unstamped;
        let reason = format!(
            "Configuration gate degraded: running as unstamped on an unverified record (or absent store); sealing key problem: {}",
            error.detail
        );
        if !self.key_warning_logged {
            tracing::warn!("{reason}");
            self.key_warning_logged = true;
        }
        self.degraded_key = Some(reason);
        Ok(())
    }

    fn path(&self) -> PathBuf {
        self.root.0.join(STORE_FILE)
    }
    fn tamper_activity(&mut self, detail: &str) {
        self.activities.push(StoreActivity {
            event: "config.tamper",
            detail: detail.into(),
        });
    }
    pub(crate) fn usable(&self) -> Result<(), StoreError> {
        match self.state {
            StoreState::StoreMissing => Err(StoreError::new(
                StoreErrorCode::StoreMissing,
                "recovery required",
            )),
            StoreState::StoreUnverified => Err(StoreError::new(
                StoreErrorCode::StoreUnverified,
                "recovery required",
            )),
            _ => Ok(()),
        }
    }
    pub(crate) fn poll_integrity(&mut self) {
        if self.ready_unrecorded {
            let _ = self.record_daemon_ready();
        }
        let _ = self.check_recent();
    }

    /// [`Self::check`] for a look that writes, starts and approves nothing. It
    /// trusts an unchanged file: size, place on the disk, and the times of
    /// writing and change.
    pub(crate) fn check_recent(&mut self) -> Result<(), StoreError> {
        // The native keychain item has no file fingerprint, so verify it at
        // least every 5 min even when all watched files stay unchanged.
        let now = tokio::time::Instant::now();
        let fingerprint = self.integrity_fingerprint().ok();
        if self.degraded_key.is_none()
            && self.usable().is_ok()
            && self.last_integrity_poll.as_ref().is_some_and(|(last, at)| {
                fingerprint.as_ref() == Some(last) && now.duration_since(*at) < FULL_CHECK_INTERVAL
            })
        {
            return Ok(());
        }
        // Cache the fingerprint taken before verification, so a change while
        // verification is in progress cannot hide from the next look.
        let checked = self.check();
        self.last_integrity_poll = if checked.is_ok() && self.degraded_key.is_none() {
            fingerprint.map(|files| (files, now))
        } else {
            None
        };
        checked
    }

    fn integrity_fingerprint(&self) -> io::Result<IntegrityFingerprint> {
        Ok(IntegrityFingerprint {
            store: disk::fingerprint(&self.path())?,
            #[cfg(feature = "test-support")]
            anchor: match self.hooks.as_ref().and_then(testing::TestSupport::key_file) {
                Some(path) => disk::fingerprint(path)?,
                None => None,
            },
        })
    }

    /// Check before every write, every start of a module and every approval. An unchanged file
    /// isn't read again each time (see `bytes_match`); a write reads all of it.
    pub fn check(&mut self) -> Result<(), StoreError> {
        self.usable()?;
        if let Some(previous) = self.degraded_key.take() {
            // Reuse ordinary authority checks, not a new keychain polling task.
            // A restored key must not leave formerly ungated processes running
            // against a now-verified stamped record.
            let result = self.start_check();
            if result
                .as_ref()
                .is_err_and(|error| error.code == StoreErrorCode::Io)
            {
                // Nothing was read, so the record is as unverified as before.
                self.degraded_key = Some(previous);
                return result;
            }
            if self.degraded_key.as_ref() != Some(&previous) {
                self.key_status_revision = self.key_status_revision.wrapping_add(1);
            }
            if result.is_err() || self.state == StoreState::Stamped {
                self.state = StoreState::StoreUnverified;
                let error = result.err().unwrap_or_else(|| {
                    StoreError::new(
                        StoreErrorCode::StoreUnverified,
                        "key access restored to a stamped store; recovery required",
                    )
                });
                self.warnings.push(error.to_string());
                return Err(error);
            }
            return Ok(());
        }
        // Something that couldn't be read refuses only this use. It can still be
        // the approved store, and the next use checks it again.
        if let Err(error) = self.check_loaded_anchor() {
            if !error.unread {
                self.state = StoreState::StoreUnverified;
                self.tamper_activity("Sealed anchor or its key changed while daemon was running");
            }
            return Err(error);
        }
        if let Err(error) = self.check_loaded_bytes() {
            if !error.unread {
                self.state = StoreState::StoreUnverified;
                self.tamper_activity("Approved store changed while daemon was running");
            }
            return Err(error);
        }
        Ok(())
    }

    /// Discovery may verify authority but must not reconcile, publish or write
    /// a refusal back to the configuration store.
    pub(crate) fn check_for_manifest_probe(&self) -> Result<(), StoreError> {
        self.usable()?;
        if self.degraded_key.is_some() || self.pending_anchor.is_some() {
            return Err(StoreError::new(
                StoreErrorCode::StoreUnverified,
                "authority is not fully verified",
            ));
        }
        self.check_loaded_anchor()?;
        self.check_loaded_bytes()
    }

    fn check_loaded_anchor(&self) -> Result<(), StoreError> {
        if self.envelope.integrity == IntegrityMode::Sealed {
            #[cfg(test)]
            self.observe_io_thread("keychain_load");
            let key = match self.backend.load() {
                Err(error) if error.unread => return Err(StoreError::unread(error.detail)),
                key => key.ok().flatten(),
            };
            let valid = key.is_some_and(|key| {
                let current = StoreAnchor {
                    revision: self.envelope.revision,
                    sha256: self.expected_digest.unwrap_or([0; 32]),
                };
                let covered = if self.envelope.body.requires_anchor() {
                    key.anchor.current == Some(current)
                } else {
                    key.anchor.current.is_none() && key.anchor.high_water == current.revision
                };
                // Until publication is anchored, only the exact prior anchor
                // or the new committed pair is acceptable. Recovery may replace
                // rejected bytes whose digest does not match that prior anchor.
                let waiting =
                    self.pending_anchor.is_some() && self.pending_prior_anchor == Some(key.anchor);
                covered || waiting
            });
            if !valid {
                return Err(StoreError::new(
                    StoreErrorCode::StoreUnverified,
                    "restore sealed key/anchor access",
                ));
            }
        }
        Ok(())
    }

    fn check_loaded_bytes(&self) -> Result<(), StoreError> {
        if self.state == StoreState::Unstamped
            && self.pending_anchor.is_none()
            && self.envelope.body.restores.is_empty()
        {
            return Ok(());
        }
        #[cfg(test)]
        self.observe_io_thread("store_hash");
        let unchanged = match self.bytes_match() {
            Ok(unchanged) => unchanged,
            Err(disk::ReadError::Io(error)) => return Err(StoreError::unread(error)),
            Err(disk::ReadError::Refused(_)) => false,
        };
        if !unchanged {
            return Err(StoreError::new(
                StoreErrorCode::StoreTampered,
                "approved store changed",
            ));
        }
        Ok(())
    }

    /// Whether the file still holds the approved bytes. A store with a long history has tens of
    /// megabytes, and a start of all modules asks here over a thousand times, so an unchanged
    /// file isn't read again for a while. The service works from what it holds in memory: a
    /// change that shows in none of the file's attributes takes effect nowhere, is found by the
    /// next full read and can't survive the next start or write.
    fn bytes_match(&self) -> Result<bool, disk::ReadError> {
        let path = self.path();
        let now = tokio::time::Instant::now();
        // Taken before the read, so that a change during the read is seen next time.
        let file = disk::fingerprint(&path).ok().flatten();
        let mut verified = self
            .verified_bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let (Some(last), Some(file), Some(digest)) = (&*verified, &file, self.expected_digest) {
            if last.file == *file
                && last.digest == digest
                && now.duration_since(last.at) < FULL_CHECK_INTERVAL
            {
                return Ok(true);
            }
        }
        *verified = None;
        let same = disk::matches_digest(&path, self.expected_digest)?;
        if same {
            *verified = file
                .zip(self.expected_digest)
                .map(|(file, digest)| VerifiedBytes {
                    file,
                    digest,
                    at: now,
                });
        }
        Ok(same)
    }

    pub fn body(&mut self) -> Result<&StoreBody, StoreError> {
        self.check()?;
        Ok(self
            .deferred_failure
            .as_ref()
            .or(self.unanchored_ack.as_ref().map(|ack| &ack.visible))
            .unwrap_or(&self.envelope.body))
    }

    pub(crate) fn publish_restores(
        &mut self,
        restores: crate::restore::Records,
    ) -> Result<(), StoreError> {
        self.delivery_ready()?;
        if self.envelope.body.restores == restores {
            return Ok(());
        }
        self.keep_mode_unless_published(|store| {
            // Use the keychain to authenticate the restore record when available,
            // without turning on approval requirements for ordinary settings edits.
            let previous_mode = store.envelope.integrity;
            store.select_stamp_mode()?;
            let mut body = store.envelope.body.clone();
            body.restores = restores;
            // An older service would drop the record on its next settings write.
            body.raise_version_floor("0.79.0");
            store.publish(
                body,
                previous_mode != store.envelope.integrity,
                wall_time_ms(),
            )
        })
    }

    /// Check loaded history before planning or publishing. Reads remain available.
    pub(crate) fn ensure_history_writable(&self) -> Result<(), StoreError> {
        let body = &self.envelope.body;
        let channels = body
            .generations
            .values()
            .map(|entry| entry.generation.approval_channel)
            .chain(body.pruned.values().map(|entry| entry.approval_channel));
        for channel in channels {
            if channel == ApprovalChannel::Unrecognized {
                return Err(StoreError::new(
                    StoreErrorCode::InvalidState,
                    "the settings history was written by a newer CortexKit service",
                ));
            }
        }
        Ok(())
    }

    pub fn status(&mut self) -> StoreStatus {
        let _ = self.check();
        self.loaded_status()
    }

    /// State as of the last integrity check. This is not a fresh integrity read:
    /// it performs no disk or keychain work.
    pub(crate) fn loaded_status(&self) -> StoreStatus {
        StoreStatus {
            state: self.state,
            integrity: self.envelope.integrity,
            revision: self.envelope.revision,
            base_revision: self.envelope.body.base_revision,
            anchor_pending: self.pending_anchor.is_some(),
            warnings: {
                let mut warnings = self.warnings.clone();
                warnings.extend(self.degraded_key.clone());
                if self.envelope.integrity == IntegrityMode::DigestOnly {
                    warnings.push("Digest-only: while the service is stopped, rewriting the store into another well-formed store, replay, deletion and data-home relocation are not detected".into());
                }
                warnings.push("Deleting the sealed key and rewriting the store as digest-only bypasses sealing; pre-gate binaries ignore the store".into());
                warnings
            },
        }
    }
    pub fn take_activities(&mut self) -> Vec<StoreActivity> {
        std::mem::take(&mut self.activities)
    }
    pub(crate) fn record_program_refusal(
        &mut self,
        module: &str,
        approved_base: subc_config::Digest,
        refused_identity: subc_config::Digest,
        held_modules: &std::collections::BTreeSet<String>,
    ) -> Result<(), StoreError> {
        self.delivery_ready()?;
        if self.state != StoreState::Stamped {
            return Ok(());
        }
        let refusal = ProgramRefusal {
            module: module.into(),
            approved_base,
            refused_identity,
        };
        if self.envelope.body.program_refusals.contains(&refusal) {
            return Ok(());
        }
        let mut body = self.envelope.body.clone();
        body.program_refusals.push(refusal);
        while body.program_refusals.len() > PROGRAM_REFUSAL_LIMIT {
            if let Some(index) = body
                .program_refusals
                .iter()
                .position(|record| !held_modules.contains(&record.module))
            {
                body.program_refusals.remove(index);
            } else {
                tracing::warn!(
                    retained = body.program_refusals.len(),
                    limit = PROGRAM_REFUSAL_LIMIT,
                    "program refusal limit exceeded: every remaining record protects a held module"
                );
                break;
            }
        }
        let result = self.publish(body, false, wall_time_ms());
        if result.is_ok()
            || result
                .as_ref()
                .is_err_and(|error| error.code == StoreErrorCode::AnchorPending)
        {
            self.activities.push(StoreActivity {
                event: "config.refused",
                detail: format!("{module}: program_refused; covered identity is not approved"),
            });
        }
        result
    }
    /// Forget the refusals of a module whose program may start again.
    pub(crate) fn clear_program_refusals(&mut self, module: &str) -> Result<(), StoreError> {
        self.delivery_ready()?;
        let refusals = &self.envelope.body.program_refusals;
        if refusals.iter().all(|refusal| refusal.module != module) {
            return Ok(());
        }
        let mut body = self.envelope.body.clone();
        body.program_refusals
            .retain(|refusal| refusal.module != module);
        self.publish(body, false, wall_time_ms())
    }
    /// No approval/delivery may rely on a pending revision before this succeeds.
    pub fn delivery_ready(&mut self) -> Result<(), StoreError> {
        self.check()?;
        if self.pending_anchor.is_some() {
            return Err(StoreError::new(
                StoreErrorCode::AnchorPending,
                "anchor update pending",
            ));
        }
        Ok(())
    }
    pub fn retry_anchor(&mut self) -> Result<(), StoreError> {
        self.check()?;
        self.retry_verified_anchor()
    }

    /// The caller must hold exclusive access from the preceding `check`.
    pub(crate) fn retry_verified_anchor(&mut self) -> Result<(), StoreError> {
        if let Some((pair, stamped)) = self.pending_anchor {
            self.backend.anchor(pair, stamped)?;
            self.pending_anchor = None;
            self.pending_prior_anchor = None;
            if let Some(ack) = self.unanchored_ack.take() {
                // A different module may fail while this ACK is unanchored.
                // Preserve that failure without discarding the now-anchored ACK.
                if let Some(failure) = self.deferred_failure.as_mut() {
                    let still_pending = failure.versions.iter().any(|(tuple, versions)| {
                        tuple == &ack.tuple && versions.pending == Some(ack.generation)
                    });
                    let suppressed = failure
                        .generations
                        .get(&ack.generation)
                        .is_some_and(|entry| entry.redelivery_suppressed(&ack.tuple));
                    if still_pending && !suppressed {
                        if let Some((_, approved)) = self
                            .envelope
                            .body
                            .versions
                            .iter()
                            .find(|(tuple, _)| tuple == &ack.tuple)
                        {
                            if let Some((_, visible)) = failure
                                .versions
                                .iter_mut()
                                .find(|(tuple, _)| tuple == &ack.tuple)
                            {
                                *visible = approved.clone();
                            }
                        }
                        if let Some(entry) = failure.generations.get_mut(&ack.generation) {
                            entry.record_tuple_delivery(&ack.tuple, true, true);
                        }
                    }
                }
            }
            self.state = if self.envelope.body.stamped {
                StoreState::Stamped
            } else {
                StoreState::Unstamped
            };
        }
        if let Some(body) = self.deferred_failure.take() {
            if let Err(error) = self.publish(body.clone(), false, wall_time_ms()) {
                self.deferred_failure = Some(body);
                return Err(error);
            }
        }
        Ok(())
    }
}

/// The store of an approval that turned protection on, when the keychain hasn't
/// heard of it: the power went out between the two, or the keychain refused.
///
/// The keychain holds no anchor then, only the last revision before. The next
/// one with a good MAC can only come from a service that had the approval. An
/// older store with protection on has a lower revision and stays refused.
fn stamped_before_anchor(key: &KeychainState, bytes: &[u8]) -> Option<Envelope> {
    if key.anchor.current.is_some() {
        return None;
    }
    let mut envelope = serde_json::from_slice::<Envelope>(bytes).ok()?;
    let follows = key.anchor.high_water.checked_add(1) == Some(envelope.revision);
    if envelope.format_version != STORE_FORMAT_VERSION
        || envelope.integrity != IntegrityMode::Sealed
        || !envelope.body.requires_anchor()
        || !follows
        || !envelope.valid_mac(&key.key, bytes)
    {
        return None;
    }
    envelope.body.share_snapshots();
    Some(envelope)
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    #[cfg(test)]
    let _hash = crate::registration_cost::time(crate::registration_cost::Stage::StoreHash);
    Sha256::digest(bytes).into()
}

fn approval_version_floor(channel: ApprovalChannel) -> Result<Option<&'static str>, StoreError> {
    match channel {
        ApprovalChannel::Unrecognized => Err(StoreError::new(
            StoreErrorCode::InvalidState,
            "unrecognized approval channel for this commit",
        )),
        ApprovalChannel::NoCheckBySetting => Ok(Some(FIRST_RELEASE_READING_NO_CHECK_BY_SETTING)),
        ApprovalChannel::FleetRecord => Ok(Some(fleet::FIRST_RELEASE_READING_FLEET_RECORD)),
        ApprovalChannel::Release => Ok(Some(releases::FIRST_RELEASE_READING_RELEASES)),
        _ => Ok(None),
    }
}

impl ConfigStore {
    fn next_revision(&self, sealed: bool, fresh: bool) -> Result<u64, StoreError> {
        let previous = if sealed {
            self.backend
                .load()?
                .ok_or_else(|| {
                    StoreError::new(StoreErrorCode::StoreUnverified, "sealing key missing")
                })?
                .anchor
                .high_water
        } else if fresh {
            // A rejected sealed counter is never trusted. Digest-only expressly
            // has no replay protection, including when recovering a parsed file.
            disk::read(&self.path())
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_slice::<Envelope>(&b).ok())
                .map_or(0, |e| {
                    if e.revision == u64::MAX {
                        0
                    } else {
                        e.revision
                    }
                })
        } else {
            self.envelope.revision
        };
        previous.checked_add(1).ok_or_else(|| {
            StoreError::new(
                StoreErrorCode::RevisionExhausted,
                "store revision exhausted",
            )
        })
    }

    fn publish(&mut self, mut body: StoreBody, fresh: bool, now_ms: u64) -> Result<(), StoreError> {
        // Check the original history before a pruned or rebuilt body can erase newer channels.
        self.ensure_history_writable()?;
        // The degraded envelope is only an ungated runtime view. Publishing it
        // would replace the sealed record and prevent verification on key restore.
        if let Some(reason) = &self.degraded_key {
            return Err(StoreError::new(StoreErrorCode::StoreUnverified, reason));
        }
        if self.pending_anchor.is_some() {
            return Err(StoreError::new(
                StoreErrorCode::AnchorPending,
                "anchor update pending",
            ));
        }
        let previous_digest = if fresh {
            disk::read(&self.path())?.as_deref().map(hash)
        } else {
            // This write replaces the file, so all of it is read once more.
            *self
                .verified_bytes
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            self.check()?;
            self.expected_digest
        };
        // Recovery can rebuild history, but must not clear or lower a floor already recorded.
        if let Some(floor) = &self.envelope.body.min_daemon_version {
            if body
                .min_daemon_version
                .as_deref()
                .is_none_or(|next| fleet::version_below(next, floor))
            {
                body.min_daemon_version = Some(floor.clone());
            }
        }
        // Settings recovery can rebuild the settings body. It does not undo a
        // confirmed restore or decide that stopped modules can start.
        if body.restores.is_empty() && !self.envelope.body.restores.is_empty() {
            body.restores = self.envelope.body.restores.clone();
        }
        let sealed = self.envelope.integrity == IntegrityMode::Sealed;
        let revision = self.next_revision(sealed, fresh)?;
        let mut envelope = Envelope {
            format_version: STORE_FORMAT_VERSION,
            revision,
            previous_digest,
            integrity: self.envelope.integrity,
            body,
            mac: None,
        };
        let mut prior_anchor = None;
        let key = if sealed {
            let key = self
                .backend
                .load()?
                .ok_or_else(|| StoreError::new(StoreErrorCode::StoreUnverified, "key missing"))?;
            prior_anchor = Some(key.anchor);
            Some(key)
        } else {
            None
        };
        #[cfg(test)]
        let limit = self.byte_limit;
        #[cfg(not(test))]
        let limit = STORE_BYTE_LIMIT;
        let bytes = loop {
            let bytes = envelope.sealed_bytes(key.as_ref().map(|key| &key.key))?;
            if bytes.len() <= limit {
                break bytes;
            }
            if !envelope.body.prune_oldest(now_ms) {
                return Err(StoreError::new(StoreErrorCode::StoreTooLarge,
                    format!("candidate exceeds STORE_BYTE_LIMIT ({limit} bytes); active, recovery and pending versions cannot be pruned")));
            }
        };
        let next_publication = self.publication_sequence.checked_add(1).ok_or_else(|| {
            StoreError::new(
                StoreErrorCode::RevisionExhausted,
                "publication sequence exhausted",
            )
        })?;
        let path = self.path();
        let publication_sequence = &mut self.publication_sequence;
        if let Err(error) = disk::publish(&path, &bytes, |point| {
            // Atomic replacement is the publication boundary, even when a
            // later hook or keychain-anchor update reports an error.
            if point == disk::PausePoint::AfterRename {
                *publication_sequence = next_publication;
            }
            #[cfg(feature = "test-support")]
            if let Some(hooks) = &self.hooks {
                hooks.pause(point)?;
            }
            let _ = point;
            Ok(())
        }) {
            // A failure after rename may already have exposed new bytes. Do not
            // report success or pretend the old in-memory authority is durable.
            // Before the rename, for example on a full disk, nothing changed.
            if self.publication_sequence == next_publication {
                self.state = StoreState::StoreUnverified;
            }
            return Err(error.into());
        }
        let digest = hash(&bytes);
        // Anchor retry re-reads the durable file. It does not need the write buffer.
        drop(bytes);
        self.expected_digest = Some(digest);
        self.state = if sealed || envelope.body.stamped {
            StoreState::Stamped
        } else {
            StoreState::Unstamped
        };
        self.envelope = envelope;
        if sealed {
            self.pending_prior_anchor = prior_anchor;
            self.pending_anchor = Some((
                StoreAnchor {
                    revision,
                    sha256: digest,
                },
                self.envelope.body.requires_anchor(),
            ));
            #[cfg(feature = "test-support")]
            if let Some(hooks) = &self.hooks {
                hooks.pause(disk::PausePoint::BeforeAnchor)?;
            }
            self.retry_anchor()?;
        }
        Ok(())
    }

    /// Receives a fully approved generation. `observed` must be a fresh snapshot
    /// of all files, not only the plan's read set, so unrelated edits survive
    /// proposal rebasing. The caller has checked plan freshness and approval.
    pub fn commit_generation(
        &mut self,
        entry: HistoryEntry,
        approved: impl Into<StoredSnapshot>,
        observed: impl Into<StoredSnapshot>,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        self.commit_generation_with_project_files(
            entry,
            approved,
            observed,
            ApprovedFiles::default(),
            now_ms,
        )
    }

    /// `files` contains only approved edits or captures, one update per physical
    /// file. Publish their intents and the generation at the same commit point.
    pub(crate) fn commit_generation_with_project_files(
        &mut self,
        entry: HistoryEntry,
        approved: impl Into<StoredSnapshot>,
        observed: impl Into<StoredSnapshot>,
        files: impl Into<ApprovedFiles>,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        self.commit(
            entry,
            approved.into(),
            observed.into(),
            files.into(),
            now_ms,
            None,
        )
    }

    fn commit(
        &mut self,
        entry: HistoryEntry,
        approved: StoredSnapshot,
        observed: StoredSnapshot,
        files: ApprovedFiles,
        now_ms: u64,
        admitted: Option<(&[&str], ReleaseRecords)>,
    ) -> Result<u64, StoreError> {
        self.keep_mode_unless_published(|store| {
            store.commit_in_mode(entry, approved, observed, files, now_ms, admitted)
        })
    }

    /// A stamp chooses between a sealed and a digest-only store. Go back to the
    /// mode of the store that is still there if the new one wasn't published.
    fn keep_mode_unless_published<T>(
        &mut self,
        publish: impl FnOnce(&mut Self) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let (mode, published) = (self.envelope.integrity, self.publication_sequence);
        let result = publish(self);
        if self.publication_sequence == published {
            self.envelope.integrity = mode;
        }
        result
    }

    fn commit_in_mode(
        &mut self,
        mut entry: HistoryEntry,
        approved: StoredSnapshot,
        observed: StoredSnapshot,
        files: ApprovedFiles,
        now_ms: u64,
        admitted: Option<(&[&str], ReleaseRecords)>,
    ) -> Result<u64, StoreError> {
        self.delivery_ready()?;
        let kind = entry.kind;
        let channel = entry.generation.approval_channel;
        let floor = approval_version_floor(channel)?;
        if channel == ApprovalChannel::DevelopmentPlacement && kind != CommitKind::Development {
            return Err(StoreError::new(
                StoreErrorCode::InvalidState,
                "development placement is not an approval channel for this commit",
            ));
        }
        if self.state == StoreState::Unstamped && kind != CommitKind::Stamp {
            return Err(StoreError::new(
                StoreErrorCode::InvalidState,
                "first commit must be a stamp",
            ));
        }
        if kind == CommitKind::Stamp {
            self.select_stamp_mode()?;
        }
        let id = self
            .envelope
            .body
            .last_generation
            .checked_add(1)
            .ok_or_else(|| {
                StoreError::new(
                    StoreErrorCode::RevisionExhausted,
                    "generation ids exhausted",
                )
            })?;
        entry.generation.id = id;
        entry.bind_project_bases(&self.envelope.body);
        entry.initialize_project_outcomes();
        let mut body = self.envelope.body.clone();
        let mut approved = approved;
        body.share_snapshot(&mut approved);
        body.share_entry(&mut entry, &approved);
        if let Some(floor) = floor {
            body.raise_version_floor(floor);
        }
        body.apply_project_file_approvals(files.projects, id)?;
        if matches!(kind, CommitKind::Stamp | CommitKind::Unstamp) {
            // A stamp takes the files as they are, and without approval they
            // rule by themselves.
            body.user_write_back.clear();
        }
        body.apply_user_file_approvals(files.users);
        body.last_generation = id;
        body.base_revision = self.next_revision(
            self.envelope.integrity == IntegrityMode::Sealed,
            kind == CommitKind::Stamp,
        )?;
        body.switch_approval(kind != CommitKind::Unstamp, channel, now_ms);
        // A stamp is the first approved generation, so it is also the daemon's
        // activation point. An unstamp makes files authoritative again.
        if matches!(kind, CommitKind::Stamp | CommitKind::Unstamp) {
            body.daemon = DaemonPointers {
                active: id,
                awaiting_restart: None,
                restart: None,
            };
        } else if matches!(kind, CommitKind::Approved | CommitKind::Rollback)
            && body.awaits_restart(&entry)
        {
            body.daemon.awaiting_restart = Some(id);
        }
        // Development generations describe program placement, not a new active
        // configuration vector. Their tuple pointers remain untouched.
        if kind == CommitKind::DeclarationApproval && !entry.is_release() {
            let approval: crate::program_origin::DevelopmentApproval = serde_json::from_value(
                entry.generation.changeset.apply_plan["review"]["development_widening"].clone(),
            )
            .map_err(StoreError::serialization)?;
            let digests = body
                .approved_declarations
                .entry(approval.module_id)
                .or_default();
            for (provider, value) in approval.requested_entries {
                let digest = crate::spawn_authority::entry_digest(&provider, &value)
                    .map_err(StoreError::serialization)?;
                digests.insert(provider, digest);
            }
        }
        if !matches!(
            kind,
            CommitKind::Development | CommitKind::DeclarationApproval
        ) {
            if admitted.is_none() {
                body.note_replaced_programs(kind, &approved);
                body.note_approved_settings(&entry, &approved);
            }
            body.approved = approved;
            if kind == CommitKind::Unstamp {
                body.program_refusals.clear();
            } else if !body.program_refusals.is_empty() {
                let snapshot = crate::config_gate::GateSnapshot::from_store(&body.approved)
                    .map_err(StoreError::serialization)?;
                body.program_refusals.retain(|refusal| {
                    crate::config_gate::program::approved_base(&snapshot, &refusal.module)
                        == refusal.approved_base
                });
            }
            for tuple in &entry.tuples {
                let index = body
                    .versions
                    .iter()
                    .position(|(t, _)| t == tuple)
                    .unwrap_or_else(|| {
                        body.versions.push((tuple.clone(), Versions::default()));
                        body.versions.len() - 1
                    });
                body.versions[index].1.pending = Some(id);
            }
        }
        if let Some((modules, mut records)) = admitted {
            // Any other generation keeps the record of an earlier release, with
            // the number it has.
            if kind == CommitKind::Approved {
                for module in modules {
                    if let Some(admitted) = records
                        .modules
                        .get_mut(*module)
                        .and_then(|releases| releases.admitted.as_mut())
                    {
                        admitted.generation = id;
                    }
                }
            }
            body.releases = records;
        }
        body.generations.insert(id, entry.into());
        body.fail_projects_on_rejected_bases();
        body.observed = if kind == CommitKind::Unstamp {
            None
        } else {
            let mut observed = observed;
            body.share_snapshot(&mut observed);
            Some(observed)
        };
        if kind == CommitKind::Stamp {
            body.proposal = None;
        }
        let proposal_changed = body.rebase_proposal()?;
        body.prune(now_ms);
        self.publish(body, kind == CommitKind::Stamp, now_ms)?;
        if proposal_changed {
            self.proposal_activity();
        }
        Ok(id)
    }

    fn select_stamp_mode(&mut self) -> Result<(), StoreError> {
        self.ensure_history_writable()?;
        if let Some(reason) = &self.degraded_key {
            return Err(StoreError::new(StoreErrorCode::StoreUnverified, reason));
        }
        if self.backend.seal_available() {
            if self.backend.load()?.is_none() {
                self.backend.create()?;
            }
            self.envelope.integrity = IntegrityMode::Sealed;
        } else {
            self.envelope.integrity = IntegrityMode::DigestOnly;
        }
        Ok(())
    }

    /// Approved recovery exits discard rejected history, but retain an already
    /// loaded version floor and a readable keychain item's high-water mark.
    /// The caller supplies a newly validated snapshot and approval, as for stamp.
    pub fn recovery_exit(
        &mut self,
        entry: HistoryEntry,
        snapshot: impl Into<StoredSnapshot>,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        self.keep_mode_unless_published(|store| {
            store.recovery_exit_in_mode(entry, snapshot, now_ms)
        })
    }

    fn recovery_exit_in_mode(
        &mut self,
        mut entry: HistoryEntry,
        snapshot: impl Into<StoredSnapshot>,
        now_ms: u64,
    ) -> Result<u64, StoreError> {
        if !matches!(
            self.state,
            StoreState::StoreUnverified | StoreState::StoreMissing
        ) || !matches!(entry.kind, CommitKind::Stamp | CommitKind::Unstamp)
        {
            return Err(StoreError::new(
                StoreErrorCode::InvalidState,
                "not a recovery exit",
            ));
        }
        let floor = approval_version_floor(entry.generation.approval_channel)?;
        self.select_stamp_mode()?;
        let revision =
            self.next_revision(self.envelope.integrity == IntegrityMode::Sealed, true)?;
        entry.generation.id = 1;
        entry.initialize_project_outcomes();
        let mut body = StoreBody {
            stamped: entry.kind == CommitKind::Stamp,
            // Nothing readable says whether approval was on before.
            approval_switch: Some(ApprovalSwitch {
                since_ms: now_ms,
                channel: entry.generation.approval_channel,
            }),
            base_revision: revision,
            last_generation: 1,
            min_daemon_version: floor.map(str::to_owned),
            approvers: self.envelope.body.approvers.clone(),
            approved: snapshot.into(),
            daemon: DaemonPointers {
                active: 1,
                awaiting_restart: None,
                restart: None,
            },
            ..StoreBody::default()
        };
        for tuple in &entry.tuples {
            body.versions.push((
                tuple.clone(),
                Versions {
                    pending: Some(1),
                    ..Versions::default()
                },
            ));
        }
        entry.configuration.share_with(&body.approved);
        body.generations.insert(1, entry.into());
        body.prune(now_ms);
        self.pending_anchor = None;
        self.pending_prior_anchor = None;
        self.deferred_failure = None;
        self.unanchored_ack = None;
        self.publish(body, true, now_ms)?;
        self.warnings
            .push("Recovery reset history and generation ids; continuity is not guaranteed".into());
        Ok(1)
    }

    fn proposal_activity(&mut self) {
        self.activities.push(StoreActivity {
            event: "config.proposal",
            detail: "Pending configuration diff changed".into(),
        });
    }
    /// Before stamp this is informational and never creates a store file.
    pub fn observe(&mut self, snapshot: Snapshot) -> Result<bool, StoreError> {
        self.delivery_ready()?;
        let mut body = self.envelope.body.clone();
        let mut snapshot = snapshot.into();
        body.share_snapshot(&mut snapshot);
        body.observed = Some(snapshot);
        let changed = body.rebase_proposal()?;
        let identity_changed = body.proposal != self.envelope.body.proposal;
        if self.state == StoreState::Stamped && identity_changed {
            self.publish(body, false, wall_time_ms())?;
        } else if self.state == StoreState::Unstamped {
            self.envelope.body = body;
        }
        if changed {
            self.proposal_activity();
        }
        Ok(changed)
    }

    /// Supply the last complete successful enumeration, not an empty record
    /// synthesized on failure or from a scoped capture. This is observed state,
    /// not an approval, and does not advance the approval base revision.
    pub fn replace_registry_membership(
        &mut self,
        reply: Result<&cortexkit_project_identity::EnumerateReply, crate::config_gate::GateError>,
    ) -> Result<bool, crate::config_gate::GateError> {
        let mut membership = RegistryMembership::from_enumeration(reply?)?;
        self.delivery_ready()?;
        membership.ever_had_projects |= self
            .envelope
            .body
            .registry_membership
            .as_ref()
            .is_some_and(|previous| previous.ever_had_projects || !previous.projects.is_empty());
        if self.envelope.body.registry_membership.as_ref() == Some(&membership) {
            return Ok(false);
        }
        let mut body = self.envelope.body.clone();
        body.registry_membership = Some(membership);
        if self.state == StoreState::Stamped {
            self.publish(body, false, wall_time_ms())?;
        } else {
            self.envelope.body = body;
        }
        Ok(true)
    }

    /// Reconciliation does not approve anything. Clear only the still-current
    /// intents whose candidate bytes the root worker has observed on disk.
    pub(crate) fn adopt_project_write_backs(
        &mut self,
        matches: &std::collections::BTreeMap<std::path::PathBuf, u64>,
    ) -> Result<bool, crate::config_gate::GateError> {
        use crate::config_gate::{GateSnapshot, InputKey};
        if self.state != StoreState::Stamped || matches.is_empty() {
            return Ok(false);
        }
        self.delivery_ready()?;
        let mut body = self.envelope.body.clone();
        let approved = GateSnapshot::from_store(&body.approved)?;
        let mut observed =
            GateSnapshot::from_store(body.observed.as_ref().unwrap_or(&body.approved))?;
        let mut adopted = false;
        for (path, generation) in matches {
            let Some(intent) = body
                .project_write_back
                .get(path)
                .filter(|intent| intent.generation == *generation)
            else {
                continue;
            };
            let key = InputKey::ProjectFile {
                module: intent.target.module.clone(),
                path: path.to_string_lossy().into_owned(),
            };
            if let Some(input) = approved.inputs.get(&key) {
                observed.inputs.insert(key, input.clone());
            }
            body.project_write_back.remove(path);
            adopted = true;
        }
        if adopted {
            let mut observed = observed.to_store()?.into();
            body.share_snapshot(&mut observed);
            body.observed = Some(observed);
            let changed = body.rebase_proposal()?;
            self.publish(body, false, wall_time_ms())?;
            if changed {
                self.proposal_activity();
            }
        }
        Ok(adopted)
    }

    /// The approved edits are in these files. If that can't be recorded now, this
    /// run still knows it, and the next publication records it.
    pub(crate) fn end_user_write_backs(
        &mut self,
        written: &std::collections::BTreeSet<PathBuf>,
    ) -> Result<(), StoreError> {
        for body in [
            Some(&mut self.envelope.body),
            self.deferred_failure.as_mut(),
        ]
        .into_iter()
        .flatten()
        .chain(self.unanchored_ack.as_mut().map(|ack| &mut ack.visible))
        {
            body.user_write_back
                .retain(|path, _| !written.contains(path));
        }
        self.publish(self.envelope.body.clone(), false, wall_time_ms())
    }

    /// The approved edits are in the file, next to changes that still wait. The
    /// file as a whole isn't the approved one, so what was observed stays.
    pub(crate) fn end_project_write_back(
        &mut self,
        path: &std::path::Path,
        generation: u64,
    ) -> Result<bool, StoreError> {
        self.delivery_ready()?;
        if self
            .envelope
            .body
            .project_write_back
            .get(path)
            .is_none_or(|intent| intent.generation != generation)
        {
            return Ok(false);
        }
        let mut body = self.envelope.body.clone();
        body.project_write_back.remove(path);
        self.publish(body, false, wall_time_ms())?;
        Ok(true)
    }

    /// ACK/NACK for a superseded generation changes nothing. A failure restores
    /// the active pointer immediately, even if its durable mark must wait for an
    /// anchor retry. ACKs never change memory while an anchor is pending.
    ///
    /// Nothing is delivered while an earlier anchor is pending. Once repaired,
    /// an unanchored NACKed generation may return at most once per daemon start,
    /// never within one run and never after its failure is anchored. The crash
    /// window and persistent-keychain-failure proof is
    /// `config_delivery_anchor_pending_restart_before_failure_anchor_may_redeliver_once`.
    ///
    /// A module without any other version is the exception: it can't fall back
    /// to one and would stay off for good, so [`Self::deliver_again`] gives each
    /// new start of it one more try.
    pub fn record_delivery(
        &mut self,
        tuple: &Tuple,
        generation: u64,
        ack: bool,
    ) -> Result<(), StoreError> {
        self.check()?;
        self.record_checked_delivery(tuple, generation, ack)
    }

    /// Record the outcome after checking the store without releasing the lock
    /// that protects the loaded generation and delivery state. A durable
    /// publication still verifies the original bytes on disk before writing.
    pub(crate) fn record_checked_delivery(
        &mut self,
        tuple: &Tuple,
        generation: u64,
        ack: bool,
    ) -> Result<(), StoreError> {
        let mut body = self
            .deferred_failure
            .as_ref()
            .or(self.unanchored_ack.as_ref().map(|ack| &ack.visible))
            .unwrap_or(&self.envelope.body)
            .clone();
        let before_ack = ack.then(|| body.clone());
        let Some((_, versions)) = body.versions.iter_mut().find(|(t, _)| t == tuple) else {
            return Ok(());
        };
        if versions.pending != Some(generation) {
            return Ok(());
        }
        if self.pending_anchor.is_some() && ack {
            return Err(StoreError::new(
                StoreErrorCode::AnchorPending,
                "ACK not recorded",
            ));
        }
        versions.pending = None;
        if ack {
            versions.recovery = versions.active;
            versions.active = Some(generation);
        }
        let entry = body
            .generations
            .get_mut(&generation)
            .ok_or_else(|| StoreError::new(StoreErrorCode::GenerationMissing, generation))?;
        entry.record_tuple_delivery(tuple, ack, false);
        if tuple.project.is_none() && !ack {
            body.fail_projects_on_rejected_bases();
        }
        if self.pending_anchor.is_some() {
            self.deferred_failure = Some(body);
            if !self.warnings.iter().any(|w| w.contains("redeliver")) {
                self.warnings.push(
                    "Failure held in memory while anchor is pending; restart may redeliver once"
                        .into(),
                );
            }
            return Err(StoreError::new(
                StoreErrorCode::AnchorPending,
                "failure restored in memory; durable mark pending",
            ));
        }
        let result = self.publish(body, false, wall_time_ms());
        if ack && result.is_err() && self.pending_anchor.is_some() {
            self.unanchored_ack = before_ack.map(|visible| UnanchoredAck {
                visible,
                tuple: tuple.clone(),
                generation,
            });
        }
        result
    }

    pub fn rollback_configuration(
        &mut self,
        generation: u64,
    ) -> Result<StoredSnapshot, StoreError> {
        let body = self.body()?;
        if body.pruned.contains_key(&generation) {
            return Err(StoreError::new(
                StoreErrorCode::GenerationPruned,
                generation,
            ));
        }
        body.generations
            .get(&generation)
            .map(|e| e.configuration.clone())
            .ok_or_else(|| StoreError::new(StoreErrorCode::GenerationMissing, generation))
    }
}

impl ConfigStore {
    /// Make [`StoreBody::delivered_again`] the pending generation of a module
    /// that is about to start. Returns whether there is one.
    pub(crate) fn deliver_again(&mut self, module: &str) -> Result<bool, StoreError> {
        let Some(generation) = self.loaded_admission_state().1.delivered_again(module) else {
            return Ok(false);
        };
        self.delivery_ready()?;
        let mut body = self.envelope.body.clone();
        for (tuple, versions) in &mut body.versions {
            if tuple.module == module && tuple.project.is_none() {
                versions.pending = Some(generation);
            }
        }
        // Until the module answers, no generation counts as failed for it.
        for entry in body.generations.values_mut() {
            if entry
                .generation
                .never_redeliver
                .iter()
                .any(|id| id == module)
            {
                entry.generation.never_redeliver.retain(|id| id != module);
                entry
                    .generation
                    .module_states
                    .insert(module.to_owned(), subc_config::GenerationState::Pending);
            }
        }
        if let Some(entry) = body.generations.get_mut(&generation) {
            entry.outcome = "resumed".into();
        }
        self.publish(body, false, wall_time_ms())?;
        Ok(true)
    }

    /// Persist a resumed attempt before notifying a module after daemon restart.
    /// Never-redeliver and superseded targets cannot be resumed.
    pub fn resume_delivery(&mut self, tuple: &Tuple, generation: u64) -> Result<bool, StoreError> {
        self.delivery_ready()?;
        let mut body = self.envelope.body.clone();
        if !body
            .versions
            .iter()
            .any(|(t, v)| t == tuple && v.pending == Some(generation))
        {
            return Ok(false);
        }
        let entry = body
            .generations
            .get_mut(&generation)
            .ok_or_else(|| StoreError::new(StoreErrorCode::GenerationMissing, generation))?;
        if entry.redelivery_suppressed(tuple) {
            return Ok(false);
        }
        entry.resume_tuple_delivery(tuple);
        self.publish(body, false, wall_time_ms())?;
        Ok(true)
    }
}

fn mark_daemon_failed(entry: &mut HistoryEntry) {
    entry
        .generation
        .module_states
        .insert(DAEMON_MODULE.into(), subc_config::GenerationState::Failed);
    if !entry
        .generation
        .never_redeliver
        .iter()
        .any(|module| module == DAEMON_MODULE)
    {
        entry.generation.never_redeliver.push(DAEMON_MODULE.into());
    }
    entry.outcome = "failed".into();
}

/// Daemon generation selection: an ordinary start boots the last active daemon
/// generation, and only a durable restart intent may warm up a newer one.
impl ConfigStore {
    /// Bootstrap found no usable approved daemon configuration. This run serves
    /// recovery; the next start verifies the store again from the start.
    pub(crate) fn enter_recovery(&mut self, detail: &str) {
        self.state = StoreState::StoreUnverified;
        self.warnings
            .push(format!("Recovery required at service start: {detail}"));
    }

    /// The generation this daemon booted from, once bootstrap selected one.
    pub(crate) fn booted_generation(&self) -> Option<u64> {
        self.booted_generation
    }

    /// Choose the generation a stamped daemon boots. A restart intent is marked
    /// attempted durably before its generation boots, so a start that finds an
    /// attempted intent knows the warm-up never became ready: that generation
    /// is marked failed and the last active one boots instead.
    ///
    /// A power cut can come between writing the store and moving its anchor in
    /// the keychain, and the keychain may refuse for a moment at the next start.
    /// The store is proven then all the same: its MAC holds and it directly
    /// follows the anchored one. So the service boots from it. Nothing new is
    /// delivered or written until the anchor has followed.
    pub(crate) fn select_boot_generation(&mut self) -> Result<u64, StoreError> {
        self.check()?;
        let mut body = self.envelope.body.clone();
        let mut warm_up = None;
        let restart = match body.daemon.restart {
            Some(intent) if self.pending_anchor.is_some() => {
                tracing::warn!(
                    generation = intent.generation,
                    "the restart into newly approved settings waits: the approved store isn't anchored yet"
                );
                None
            }
            Some(intent) if self.ensure_history_writable().is_err() => {
                tracing::warn!(
                    generation = intent.generation,
                    attempted = intent.attempted,
                    "settings history was written by a newer daemon; settings are read-only until it runs again; leaving daemon restart intent pending"
                );
                None
            }
            restart => restart,
        };
        let changed = match restart {
            None => false,
            Some(intent) if intent.attempted => {
                if let Some(entry) = body.generations.get_mut(&intent.generation) {
                    mark_daemon_failed(entry);
                }
                body.fail_projects_on_rejected_bases();
                self.warnings.push(format!(
                    "Service restart into generation {} never became ready; it is marked failed",
                    intent.generation
                ));
                body.daemon.restart = None;
                true
            }
            Some(intent) => {
                if body.bootable_generation(intent.generation)
                    && Some(intent.generation) > body.active_daemon_generation()
                {
                    warm_up = Some(intent.generation);
                    body.daemon.restart = Some(RestartIntent {
                        attempted: true,
                        ..intent
                    });
                } else {
                    body.daemon.restart = None;
                }
                true
            }
        };
        let active = body.active_daemon_generation();
        if changed {
            match self.publish(body, false, wall_time_ms()) {
                // A generation may warm up only once the store remembers the
                // attempt. Boot the active one; a later start tries again.
                Err(error) if error.code == StoreErrorCode::Io && self.usable().is_ok() => {
                    tracing::warn!(%error, "the restart into newly approved settings waits: the approved store can't be written");
                    warm_up = None;
                }
                result => result?,
            }
        }
        let selected = warm_up.or(active);
        let selected = selected.ok_or_else(|| {
            StoreError::new(
                StoreErrorCode::GenerationMissing,
                "no bootable approved daemon generation",
            )
        })?;
        self.booted_generation = Some(selected);
        Ok(selected)
    }

    /// The daemon booted from a restart intent is serving: its generation
    /// becomes the daemon's active generation and the intent is spent.
    pub(crate) fn record_daemon_ready(&mut self) -> Result<(), StoreError> {
        let Some(booted) = self.booted_generation else {
            return Ok(());
        };
        let attempted = RestartIntent {
            generation: booted,
            attempted: true,
        };
        if self.state != StoreState::Stamped || self.envelope.body.daemon.restart != Some(attempted)
        {
            self.ready_unrecorded = false;
            return Ok(());
        }
        let mut body = self.envelope.body.clone();
        body.daemon = DaemonPointers {
            active: booted,
            awaiting_restart: body.first_awaiting_restart_after(booted),
            restart: None,
        };
        // Without this record the next start takes the generation for one that
        // never became ready, so the integrity poll repeats a failed write.
        self.ready_unrecorded = true;
        self.publish(body, false, wall_time_ms())?;
        self.ready_unrecorded = false;
        Ok(())
    }

    /// The operator is restarting the daemon. Name the newest approved
    /// generation still waiting for that restart, durably, before it exits.
    pub(crate) fn assign_daemon_restart(&mut self) -> Result<Option<u64>, StoreError> {
        self.delivery_ready()?;
        if self.state != StoreState::Stamped {
            return Ok(None);
        }
        let Some(generation) = self.envelope.body.restart_candidate() else {
            return Ok(None);
        };
        let intent = RestartIntent {
            generation,
            attempted: false,
        };
        if self.envelope.body.daemon.restart != Some(intent) {
            let mut body = self.envelope.body.clone();
            body.daemon.restart = Some(intent);
            self.publish(body, false, wall_time_ms())?;
        }
        Ok(Some(generation))
    }

    /// Durably remove the announced restart `seen`, if it is still the recorded
    /// one and no start has attempted it. The generation it names keeps waiting,
    /// and the next announcement names it again.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn withdraw_daemon_restart(
        &mut self,
        seen: Option<RestartIntent>,
    ) -> Result<bool, StoreError> {
        self.delivery_ready()?;
        let recorded = self.envelope.body.daemon.restart;
        if recorded != seen || recorded.is_some_and(|restart| restart.attempted) {
            return Ok(false);
        }
        if recorded.is_some() {
            let mut body = self.envelope.body.clone();
            body.daemon.restart = None;
            self.publish(body, false, wall_time_ms())?;
        }
        Ok(true)
    }
}
