//! Spawn authority records: what the daemon attests about a supervised spawn
//! when that spawn opens a route (`caller` on `route.bind`) or serves one
//! (`target` on the `route.open` reply).
//!
//! The daemon keeps one [`SpawnAuthorityRecord`] per launch, created before the
//! child starts. It holds the spawn's identity (daemon incarnation, spawn
//! generation and module id), its program origin, its first-party mark, its
//! approved provider declarations, a monotonic authority epoch and whether the
//! child is still alive.
//!
//! The record dies at the first observation that the child exited, in the same
//! synchronous retirement step that voids the spawn's claims and shuts down its
//! registration channel (see `RegistrationSpawn::retire`). A dead record
//! attests nothing.
//!
//! # The epoch fence
//!
//! A route records the caller's and the target's `(spawn, epoch)` when the
//! open is attested. Any change to a spawn's authority bumps its epoch, and the
//! bind commit refuses a route whose captured epoch is older than the one the
//! forwarding table has published. Changes go through
//! [`SpawnAuthorityRecord::change_authority`], which publishes the new epoch and
//! selects the routes to close while it still holds the record's state.
//!
//! # Lock order
//!
//! 1. A spawn's retirement transition lock, then its record's authority state,
//!    then the launch's claim locks (retirement marks the record dead before it
//!    voids the claims).
//! 2. A record's authority state, then the forwarding table's write lock (an
//!    authority change, an activation or a lowering).
//! 3. The configuration gate's delivery state, then a record's authority
//!    state: the gate decides activation and lowering while it holds its own
//!    state, so the whole order is delivery, record, forwarding.
//!
//! Code that holds the forwarding lock never takes a record's authority state:
//! it reads only the record's immutable identity and the epochs and marks the
//! forwarding table itself has published. Nothing here is held across an
//! await. Debug builds check both rules where the owner's state and a
//! record's state are locked (`forwarding::assert_forwarding_unlocked`). The
//! one piece of code that runs under the forwarding lock and touches the
//! owner's state, route-policy authorization, only try-locks it, so it can
//! never wait against an owner that holds its state while lowering a mark.
//!
//! # The first-party mark
//!
//! A record starts unmarked. The configuration gate activates it at most once,
//! when the spawn has acknowledged its module's active generation and reported
//! ready ([`SpawnAuthorityRecord::activate`]). Activation publishes the mark
//! without bumping the epoch and closes no route. A bind captured before
//! activation keeps its `first_party: false`, so an open can wait for an
//! attestation that is still being decided. After
//! activation the mark can only be lowered ([`SpawnAuthorityRecord::lower`]),
//! which bumps the epoch and closes the spawn's routes. A lowered record is
//! never activated again, and neither is a record lowered before it was
//! activated. The readiness and acknowledgement facts the gate decides from
//! are kept here, on the spawn they describe.
//!
//! A development origin on a stamped store is initialized from admission
//! evidence before launch. Every release origin, and every origin on an
//! unstamped store, waits for the child's running-image proof.
//! Requested declarations are frozen at HELLO; later approvals publish their
//! new set and epoch together. Activation and lowering publish the mark under
//! the same authority-state-before-forwarding lock order.

use std::sync::{Arc, Mutex, MutexGuard};

use sha2::{Digest, Sha256};
use subc_protocol::peer::{CallerAttestation, CallerClaim, CallerOrigin};
use subc_protocol::provider_declarations::ProviderDeclarations;

/// The epoch every record starts at. Only a change of authority advances it.
pub(crate) const INITIAL_AUTHORITY_EPOCH: u64 = 0;

/// A spawn's identity within one daemon incarnation. Spawn generations are
/// counted per module, so the module id is part of the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct SpawnKey {
    pub(crate) module_id: String,
    pub(crate) spawn: u64,
}

/// A spawn and the authority epoch observed for it at one moment: what a
/// route records for its caller and its target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthorityPair {
    pub(crate) key: SpawnKey,
    pub(crate) epoch: u64,
}

/// The provider declarations a spawn may grant from, and their set digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovedDeclarations {
    /// Approved entries keyed by provider module id.
    pub(crate) entries: ProviderDeclarations,
    /// The digest of the whole approved set, lowercase hex.
    pub(crate) digest: String,
}

impl ApprovedDeclarations {
    /// Hash the empty set with the same algorithm used for requested declarations.
    pub(crate) fn none_approved() -> Self {
        let entries = ProviderDeclarations::new();
        let digest = declarations_digest(&entries).expect("the empty set is canonical JSON");
        Self { entries, digest }
    }
}

/// SHA-256 over the JSON Canonicalization Scheme (JCS) encoding of
/// {provider, entry}, then JCS({provider: entry_digest}).
/// Unlike config digests, these add no extra wrapping structure or prefix
/// beyond the JCS objects shown above.
pub(crate) fn entry_digest(
    provider: &str,
    entry: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    jcs_digest(&serde_json::json!({"provider": provider, "entry": entry}))
}

pub(crate) fn declarations_digest(entries: &ProviderDeclarations) -> Result<String, String> {
    let mut digests = serde_json::Map::new();
    for (provider, entry) in entries {
        digests.insert(
            provider.clone(),
            serde_json::Value::String(entry_digest(provider, entry)?),
        );
    }
    jcs_digest(&serde_json::Value::Object(digests))
}

pub(crate) fn requested_declarations_are_effective(
    nonce_verified: bool,
    hosts_third_party_code: Option<bool>,
) -> bool {
    nonce_verified && hosts_third_party_code == Some(false)
}

fn jcs_digest(value: &serde_json::Value) -> Result<String, String> {
    let bytes = subc_config::canonical_json(value).map_err(|err| err.to_string())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// The digest of one approved entry, sent beside it as `declaration_digest`:
/// the per-provider digest [`declarations_digest`] combines.
pub(crate) fn declaration_digest(
    provider: &str,
    entry: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    jcs_digest(&serde_json::json!({"provider": provider, "entry": entry}))
}

/// Whether this daemon is a development build: one that contains the
/// development placement switch. Only there does a `development` origin
/// qualify for the mark; a release daemon never contains the switch.
const DEVELOPMENT_DAEMON: bool = cfg!(feature = "dev-placement");

/// Where a spawn stands on the first-party mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkStage {
    /// Not yet activated; activation may still happen.
    Unmarked,
    /// Activated and not lowered: the spawn carries the mark.
    Marked,
    /// Lowered, or ruled out before activation. Final.
    Lowered,
}

/// Why a spawn does or does not carry the mark, for reports and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarkStatus {
    /// Activated and not lowered.
    Marked,
    /// The mark was lowered, or ruled out for good before activation (for
    /// example by an unstamp).
    Lowered,
    /// The spawn does not meet the eligibility conditions for its store state.
    NotEligible,
    /// Waiting for the spawn to acknowledge its module's active generation.
    AwaitingAcknowledgement,
    /// The spawn refused or let time out the acknowledgement it was asked
    /// for, so it stays unmarked.
    AcknowledgementRefused,
    /// Waiting for the spawn to report ready. A module that holds back
    /// readiness until a first-party grant arrives stays here for good.
    AwaitingReadiness,
}

/// File evidence taken before exec, from the very descriptor held for launch.
/// Keeping only the resulting facts lets Windows release its no-delete handle.
#[derive(Clone, Debug)]
#[allow(dead_code)] // Read when deriving and rechecking an origin.
pub(crate) struct CapturedProgram {
    pub(crate) path: std::path::PathBuf,
    pub(crate) resolved: std::path::PathBuf,
    pub(crate) sha256: [u8; 32],
    pub(crate) identity: subc_os::RetainedFileIdentity,
}

impl CapturedProgram {
    pub(crate) fn read(
        path: &std::path::Path,
        resolved: &std::path::Path,
        mut file: &std::fs::File,
        identity: subc_os::RetainedFileIdentity,
    ) -> std::io::Result<Self> {
        use sha2::{Digest, Sha256};
        use std::io::Seek;

        file.rewind()?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher)?;
        Ok(Self {
            path: path.into(),
            resolved: resolved.into(),
            sha256: hasher.finalize().into(),
            identity,
        })
    }

    /// [`Self::read`], unless the same start has read this version of the file.
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn read_unless(
        earlier: Option<[u8; 32]>,
        path: &std::path::Path,
        resolved: &std::path::Path,
        file: &std::fs::File,
        identity: subc_os::RetainedFileIdentity,
    ) -> std::io::Result<Self> {
        match earlier {
            Some(sha256) => Ok(Self {
                path: path.into(),
                resolved: resolved.into(),
                sha256,
                identity,
            }),
            None => Self::read(path, resolved, file, identity),
        }
    }

    /// The SHA-256 as release lists write it.
    pub(crate) fn hex_digest(&self) -> String {
        format!("{:x}", sha2::digest::Output::<Sha256>::from(self.sha256))
    }
}

/// What the daemon proved at a launch. A release counts whether or not the
/// store was stamped then, and stays proven when that changes. A development
/// build counts here only on an unstamped store.
#[derive(Clone, Debug, Default)]
pub(crate) struct LaunchEvidence {
    /// The store admitted the spawn: unstamped, or stamped and gating its
    /// module.
    admitted: bool,
    pub(crate) admitted_unstamped: bool,
    pub(crate) program: Option<CapturedProgram>,
    pub(crate) eligible_for_origin: bool,
    pub(crate) release: Option<crate::program_origin::unstamped::ReleaseEvidence>,
    #[cfg(feature = "dev-placement")]
    development: Option<crate::program_origin::dev_placement::DevelopmentEvidence>,
    image_proof: ImageProof,
    pub(crate) birth: Option<crate::supervise::ProcessIdentity>,
    #[cfg(windows)]
    pub(crate) windows_image: Option<Arc<subc_os::SpawnedImage>>,
}

#[derive(Clone, Copy, Debug, Default)]
enum ImageProof {
    #[default]
    Other,
    Pending(CallerOrigin),
    Verified(CallerOrigin),
    /// There was no kept release list at the launch. The proof is the same as
    /// for `Pending`; only the origin isn't known yet.
    PendingWithoutList,
    /// The child runs the hashed program. Its origin stays `Other` until the
    /// first kept list says that the program is a release. An in-place upgrade
    /// of the daemon doesn't carry this state over, so such a module is
    /// recognised at its next start.
    ProvenWithoutList,
    /// The program runs the code of others, so it never gets an origin. That
    /// the child runs the hashed program is proven all the same, because
    /// Settings protection goes on only when every module does.
    PendingWithoutOrigin,
    ProvenWithoutOrigin,
}

#[derive(Debug)]
enum FrozenHello {
    Channel {
        hosts_third_party_code: Option<bool>,
    },
    LegacyPendingPublication,
    LegacyPublished {
        warned: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttestationRegistration {
    Pending,
    Resuming,
    Accepted { probes_health: bool },
    Refused,
}

impl LaunchEvidence {
    #[cfg(all(test, feature = "test-support"))]
    pub(crate) fn image_proof_pending(&self) -> bool {
        matches!(
            self.image_proof,
            ImageProof::Pending(_)
                | ImageProof::PendingWithoutList
                | ImageProof::PendingWithoutOrigin
        )
    }

    /// The origin proven at the launch, before considering a withdrawal.
    pub(crate) fn verified_origin(&self) -> CallerOrigin {
        match self.image_proof {
            ImageProof::Verified(CallerOrigin::Release) if self.admitted => CallerOrigin::Release,
            ImageProof::Verified(origin) if self.admitted_unstamped => origin,
            _ => CallerOrigin::Other,
        }
    }

    /// The evidence of this launch says, or may still say, that the program is
    /// a release.
    fn may_be_release(&self) -> bool {
        self.admitted
            && match self.image_proof {
                ImageProof::Pending(CallerOrigin::Release)
                | ImageProof::Verified(CallerOrigin::Release) => self.release.is_some(),
                ImageProof::PendingWithoutList | ImageProof::ProvenWithoutList => true,
                _ => false,
            }
    }
}

#[derive(Debug)]
struct AuthorityState {
    /// The origin from the evidence in a stamped store.
    origin: CallerOrigin,
    launch: LaunchEvidence,
    origin_read: Option<crate::program_origin::recheck::ReadState>,
    hosts_third_party_code: bool,
    stage: MarkStage,
    status: MarkStatus,
    development_daemon: bool,
    /// The spawn reported ready (a probe answered `ok` or `degraded`) at least once.
    ready: bool,
    last_probe_not_ready: bool,
    not_ready_probe_count: u64,
    /// The last generation this spawn acknowledged while it was, or became,
    /// its module's active generation.
    acknowledged_active: Option<u64>,
    /// The active generation the gate already asked this spawn to
    /// acknowledge, so it asks once per generation.
    acknowledgement_requested: Option<u64>,
    /// The readiness warning has been logged for this spawn.
    readiness_reported: bool,
    /// The approved store has the declarations this spawn got as a release.
    declarations_recorded: bool,
    epoch: u64,
    alive: bool,
    approved: ApprovedDeclarations,
    approved_digests: std::collections::BTreeMap<String, String>,
    requested: Option<ProviderDeclarations>,
    hello: Option<FrozenHello>,
    attestation_registration: AttestationRegistration,
    attestation_evidence: u64,
    attestation_not_eligible: Option<u64>,
}

impl AuthorityState {
    fn attestation_pending(&self) -> bool {
        if !self.alive || self.stage == MarkStage::Lowered || self.last_probe_not_ready {
            return false;
        }
        match self.attestation_registration {
            AttestationRegistration::Pending => self.attestation_mark_possible(),
            // The daemon checks the carried launch's proof after publishing its resume HELLO.
            AttestationRegistration::Resuming => true,
            AttestationRegistration::Refused => false,
            AttestationRegistration::Accepted { probes_health } => {
                if self.stage == MarkStage::Marked
                    || self.status == MarkStatus::AcknowledgementRefused
                    || (!probes_health && !self.ready)
                {
                    return false;
                }
                self.attestation_mark_possible()
                    && (self.attestation_not_eligible != Some(self.attestation_evidence)
                        || matches!(self.launch.image_proof, ImageProof::Pending(_)))
            }
        }
    }

    fn stored_origin_qualifies_for_mark(&self) -> bool {
        self.alive
            && matches!(
                self.origin,
                CallerOrigin::Development | CallerOrigin::Release
            )
            && !self.hosts_third_party_code
    }

    /// Origin can still qualify while the running image proof is on its way.
    /// A proof with no matching origin is not a reason to hold an open.
    fn attestation_mark_possible(&self) -> bool {
        let approved_origin = !self.launch.admitted_unstamped
            && self.origin == CallerOrigin::Development
            && self.development_daemon
            && !self.hosts_third_party_code;
        let candidate = match self.launch.image_proof {
            ImageProof::Pending(origin) => origin,
            _ => self.launch_origin(),
        };
        let launch_origin = self.launch.admitted
            && match candidate {
                CallerOrigin::Release => true,
                CallerOrigin::Development => {
                    self.launch.admitted_unstamped && self.development_daemon
                }
                _ => false,
            };
        approved_origin || launch_origin && (self.hello.is_none() || self.hosts_no_foreign_code())
    }

    /// The origin proven at the launch, unless the spawn lost it since.
    fn launch_origin(&self) -> CallerOrigin {
        if self.stage == MarkStage::Lowered
            || matches!(
                self.hello,
                Some(FrozenHello::LegacyPendingPublication | FrozenHello::LegacyPublished { .. })
            )
        {
            CallerOrigin::Other
        } else {
            self.launch.verified_origin()
        }
    }

    fn origin(&self) -> CallerOrigin {
        match self.launch_origin() {
            CallerOrigin::Other if !self.launch.admitted_unstamped => self.origin,
            proven => proven,
        }
    }

    /// The spawn's own HELLO, over its channel, said that it runs no code of
    /// others.
    fn hosts_no_foreign_code(&self) -> bool {
        matches!(
            self.hello,
            Some(FrozenHello::Channel {
                hosts_third_party_code: Some(false)
            })
        )
    }

    /// The declarations in the HELLO count as approved with the mark, without
    /// a question.
    fn declarations_come_with_mark(&self) -> bool {
        self.launch.admitted_unstamped || self.launch_origin() == CallerOrigin::Release
    }
}

/// What [`SpawnAuthorityRecord::change_authority`] and
/// [`SpawnAuthorityRecord::lower`] hand to the publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuthorityChange {
    /// The spawn's new epoch.
    pub(crate) epoch: u64,
    /// Whether the spawn's child is still running.
    pub(crate) alive: bool,
    /// Whether the spawn still carries the mark after the change.
    pub(crate) first_party: bool,
}

/// One supervised spawn's authority record. See the module docs.
#[derive(Debug)]
pub(crate) struct SpawnAuthorityRecord {
    incarnation: String,
    spawn: u64,
    module_id: String,
    state: Mutex<AuthorityState>,
    attestation_changes: tokio::sync::watch::Sender<()>,
    warned_health_causes: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "macos")]
    setup_image: std::sync::OnceLock<crate::supervise::SetupMainImage>,
}

/// Everything an attestation needs, read from a live record in one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthorityCapture {
    pub(crate) incarnation: String,
    pub(crate) key: SpawnKey,
    pub(crate) epoch: u64,
    pub(crate) first_party: bool,
    pub(crate) origin: CallerOrigin,
    pub(crate) approved: ApprovedDeclarations,
}

impl AuthorityCapture {
    pub(crate) fn pair(&self) -> AuthorityPair {
        AuthorityPair {
            key: self.key.clone(),
            epoch: self.epoch,
        }
    }
}

/// What the daemon attests about a route's opener: its spawn's authority,
/// captured once when the open is admitted, and the kind of connection it
/// opened the route on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallerCapture {
    pub(crate) authority: AuthorityCapture,
    pub(crate) claim: CallerClaim,
}

impl CallerCapture {
    /// The same caller, attested as acting for someone else. Used for a route
    /// opened under a federated or flow scope, whatever claim the connection
    /// used: the admitted scope, not the connection, says who the route acts
    /// for.
    pub(crate) fn relayed(mut self) -> Self {
        self.claim = CallerClaim::Relay;
        self
    }

    /// The `caller` key for a `route.bind` to `target_module`. Only an `own`
    /// caller can carry the mark. A marked caller also carries its approved
    /// entry for the target's module, with that entry's digest; no declaration
    /// is sent while the mark is false. `None` only when an identity integer
    /// cannot be represented by every wire reader.
    pub(crate) fn attestation(&self, target_module: &str) -> Option<CallerAttestation> {
        let first_party = self.authority.first_party && self.claim == CallerClaim::Own;
        let attestation = CallerAttestation::new(
            self.authority.incarnation.clone(),
            self.authority.key.spawn,
            self.authority.epoch,
            self.claim.clone(),
            first_party,
            self.authority.origin,
            self.authority.approved.digest.clone(),
        )
        .ok()?;
        let declaration = first_party
            .then(|| self.authority.approved.entries.get(target_module))
            .flatten()
            .and_then(|entry| {
                declaration_digest(target_module, entry)
                    .ok()
                    .map(|digest| (entry.clone(), digest))
            });
        Some(match declaration {
            Some((entry, digest)) => attestation.with_declaration(entry, digest),
            None => attestation,
        })
    }
}

impl SpawnAuthorityRecord {
    /// Keep a bad-health-answer warning with the launch, not its connection.
    pub(crate) fn first_health_causes_warning(&self) -> bool {
        !self
            .warned_health_causes
            .swap(true, std::sync::atomic::Ordering::Relaxed)
    }

    /// The incarnation of the daemon that launched this spawn. A child carried
    /// across an in-place daemon upgrade keeps its launching daemon's
    /// incarnation, so `(incarnation, spawn)` stays the spawn's identity.
    pub(crate) fn incarnation(&self) -> &str {
        &self.incarnation
    }

    /// A live, unmarked record for a spawn that is about to be launched.
    pub(crate) fn new(incarnation: impl Into<String>, spawn: u64, module_id: &str) -> Arc<Self> {
        Arc::new(Self {
            incarnation: incarnation.into(),
            spawn,
            module_id: module_id.to_owned(),
            #[cfg(target_os = "macos")]
            setup_image: std::sync::OnceLock::new(),
            warned_health_causes: std::sync::atomic::AtomicBool::new(false),
            attestation_changes: tokio::sync::watch::Sender::new(()),
            state: Mutex::new(AuthorityState {
                origin: CallerOrigin::Other,
                launch: LaunchEvidence::default(),
                origin_read: None,
                hosts_third_party_code: true,
                stage: MarkStage::Unmarked,
                status: MarkStatus::AwaitingAcknowledgement,
                development_daemon: DEVELOPMENT_DAEMON,
                ready: false,
                last_probe_not_ready: false,
                not_ready_probe_count: 0,
                acknowledged_active: None,
                acknowledgement_requested: None,
                readiness_reported: false,
                declarations_recorded: false,
                epoch: INITIAL_AUTHORITY_EPOCH,
                alive: true,
                approved: ApprovedDeclarations::none_approved(),
                approved_digests: Default::default(),
                requested: None,
                hello: None,
                attestation_registration: AttestationRegistration::Pending,
                attestation_evidence: 0,
                attestation_not_eligible: None,
            }),
        })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn record_setup_image(&self, image: crate::supervise::SetupMainImage) {
        let _ = self.setup_image.set(image);
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn setup_image(&self) -> Option<crate::supervise::SetupMainImage> {
        self.setup_image.get().copied()
    }

    /// Give this record a non-hosting program origin, so tests of the mark
    /// need not depend on admission evidence derivation.
    #[cfg(test)]
    pub(crate) fn set_origin_for_test(&self, origin: CallerOrigin) {
        self.initialize_origin(origin, Default::default(), Some(false));
    }

    /// Make this record behave as on a development (`true`) or a release
    /// (`false`) daemon, whichever build the tests run in.
    #[cfg(test)]
    pub(crate) fn set_development_daemon_for_test(&self, development: bool) {
        self.lock().development_daemon = development;
    }

    /// Give this record an approved set before anything reads it.
    #[cfg(test)]
    pub(crate) fn set_approved_for_test(&self, entries: ProviderDeclarations) {
        let digest = declarations_digest(&entries).expect("canonical test declarations");
        self.lock().approved = ApprovedDeclarations { entries, digest };
    }

    pub(crate) fn spawn_number(&self) -> u64 {
        self.spawn
    }

    pub(crate) fn module_id(&self) -> &str {
        &self.module_id
    }

    #[cfg(test)]
    pub(crate) fn approved(&self) -> ApprovedDeclarations {
        self.lock().approved.clone()
    }

    /// Read approvals while binding a registration, in record-before-forwarding
    /// order so the bind cannot overwrite a concurrent mark publication.
    pub(crate) fn with_approved<R>(&self, read: impl FnOnce(&ApprovedDeclarations) -> R) -> R {
        read(&self.lock().approved)
    }

    /// Called before the child starts, while no registration or route can read it.
    pub(crate) fn initialize_origin(
        &self,
        origin: CallerOrigin,
        digests: std::collections::BTreeMap<String, String>,
        hosts_third_party_code: Option<bool>,
    ) {
        let mut state = self.lock();
        state.origin = origin;
        state.hosts_third_party_code = hosts_third_party_code != Some(false);
        state.approved_digests = digests;
        state.attestation_evidence += 1;
    }

    /// Enroll the spawn's origin evidence before admission, without waiting for
    /// image proof. Evidence about the program on disk does not attest to the
    /// running image or to the store state at admission.
    ///
    /// A spawn that a stamped store already gave a development origin keeps
    /// that one: its evidence is in the store and isn't read again here.
    pub(crate) fn record_launch_origin(
        self: &Arc<Self>,
        rechecks: &crate::program_origin::recheck::OriginRechecks,
        program: Option<CapturedProgram>,
        eligible_for_origin: bool,
        release: Option<crate::program_origin::unstamped::ReleaseEvidence>,
        #[cfg(feature = "dev-placement")] development: Option<
            crate::program_origin::dev_placement::DevelopmentEvidence,
        >,
        candidate: Option<CallerOrigin>,
    ) {
        use crate::program_origin::recheck::ReadState;

        let mut state = self.lock();
        let eligible_for_origin = eligible_for_origin && state.origin != CallerOrigin::Development;
        state.launch.program = program;
        state.launch.eligible_for_origin = eligible_for_origin;
        state.launch.release = release;
        #[cfg(feature = "dev-placement")]
        {
            state.launch.development = development;
        }
        if eligible_for_origin {
            if let Some(origin @ (CallerOrigin::Release | CallerOrigin::Development)) = candidate {
                state.launch.image_proof = ImageProof::Pending(origin);
                let sequence = match origin {
                    CallerOrigin::Release => state.launch.release.as_ref().map(|evidence| {
                        tracing::trace!(
                            generation = ?evidence.current_generation,
                            pair_digest = ?evidence.current_pair_sha256,
                            "enrolled release origin for recheck"
                        );
                        evidence.read_sequence
                    }),
                    #[cfg(feature = "dev-placement")]
                    CallerOrigin::Development => state
                        .launch
                        .development
                        .as_ref()
                        .map(|evidence| evidence.read_sequence),
                    _ => None,
                };
                if let Some(sequence) = sequence {
                    state.origin_read = Some(ReadState::new(sequence));
                    drop(state);
                    rechecks.enroll(self, sequence);
                }
            }
        }
    }

    /// The launch found no kept release list to compare the program with. Its
    /// running image is proven all the same, for the first list that appears.
    /// Called before the child starts, after [`Self::record_launch_origin`].
    pub(crate) fn await_first_release_list(&self) {
        let mut state = self.lock();
        let launch = &mut state.launch;
        if launch.eligible_for_origin && matches!(launch.image_proof, ImageProof::Other) {
            launch.image_proof = ImageProof::PendingWithoutList;
        }
    }

    /// The program can't have an origin, because it runs the code of others.
    /// Its running image is proven all the same. Called before the child
    /// starts, after [`Self::record_launch_origin`].
    pub(crate) fn prove_program_without_origin(&self) {
        let mut state = self.lock();
        let launch = &mut state.launch;
        if !launch.eligible_for_origin && matches!(launch.image_proof, ImageProof::Other) {
            launch.image_proof = ImageProof::PendingWithoutOrigin;
        }
    }

    /// The program that this spawn is proven to run, as it was hashed at the
    /// launch, while the spawn waits for the first kept release list.
    pub(crate) fn program_awaiting_first_list(&self) -> Option<CapturedProgram> {
        let state = self.lock();
        let launch = &state.launch;
        (state.alive
            && state.stage != MarkStage::Lowered
            && matches!(launch.image_proof, ImageProof::ProvenWithoutList))
        .then(|| launch.program.clone())
        .flatten()
    }

    /// The program that this process was proven to run, as it was hashed at
    /// the launch. `None` for a program that isn't proven yet, or that is
    /// neither a release, nor a placed build, nor one that runs the code of
    /// others. The answer says nothing about where the program comes from. So
    /// it holds for the last kind also after the mark was ruled out, as it is
    /// whenever Settings protection goes on or off.
    pub(crate) fn proven_program(&self) -> Option<CapturedProgram> {
        let state = self.lock();
        let without_origin = matches!(state.launch.image_proof, ImageProof::ProvenWithoutOrigin)
            && state.launch.admitted
            && !matches!(
                state.hello,
                Some(FrozenHello::LegacyPendingPublication | FrozenHello::LegacyPublished { .. })
            );
        (state.alive && (without_origin || state.launch_origin() != CallerOrigin::Other))
            .then(|| state.launch.program.clone())
            .flatten()
    }

    /// The release that this process was proven to run, as it was hashed at the
    /// launch. A withdrawn release is none.
    pub(crate) fn proven_release(&self) -> Option<CapturedProgram> {
        let state = self.lock();
        (state.alive && state.launch_origin() == CallerOrigin::Release)
            .then(|| state.launch.program.clone())
            .flatten()
    }

    /// Whether this process was launched from a release in our signed lists.
    /// The check that the running image is really that file may still be under
    /// way, because a module can be faster than it.
    pub(crate) fn launched_from_release(&self) -> bool {
        let state = self.lock();
        let launch = &state.launch;
        state.alive
            && state.stage != MarkStage::Lowered
            && !matches!(
                state.hello,
                Some(FrozenHello::LegacyPendingPublication | FrozenHello::LegacyPublished { .. })
            )
            && launch.admitted
            && launch.release.is_some()
            && matches!(
                launch.image_proof,
                ImageProof::Pending(CallerOrigin::Release)
                    | ImageProof::Verified(CallerOrigin::Release)
            )
    }

    /// The first kept release list was compared with this spawn's program.
    /// Whatever came out, the spawn waits no longer. Returns whether it now has
    /// the origin of a release, which is then rechecked like any other.
    pub(crate) fn complete_first_list(
        self: &Arc<Self>,
        rechecks: &crate::program_origin::recheck::OriginRechecks,
        release: Option<crate::program_origin::unstamped::ReleaseEvidence>,
    ) -> bool {
        let mut state = self.lock();
        if !matches!(state.launch.image_proof, ImageProof::ProvenWithoutList) {
            return false;
        }
        state.launch.image_proof = ImageProof::Other;
        let Some(release) = release
            .filter(|_| state.alive && state.launch.admitted && state.stage != MarkStage::Lowered)
        else {
            return false;
        };
        let sequence = release.read_sequence;
        state.launch.release = Some(release);
        state.launch.image_proof = ImageProof::Verified(CallerOrigin::Release);
        state.origin_read = Some(crate::program_origin::recheck::ReadState::new(sequence));
        state.attestation_evidence += 1;
        drop(state);
        rechecks.enroll(self, sequence);
        true
    }

    pub(crate) fn origin_recheck_input(
        &self,
        changed_at: u64,
        poll: bool,
        timer: bool,
    ) -> Option<crate::program_origin::recheck::OriginInput> {
        use crate::program_origin::recheck::OriginInput;

        let state = self.lock();
        if !state.alive || !state.origin_read.as_ref()?.due(changed_at, poll, timer) {
            return None;
        }
        let launch = &state.launch;
        if let Some(evidence) = &launch.release {
            return Some(OriginInput::Release(
                launch.program.clone()?,
                evidence.matched.clone(),
            ));
        }
        #[cfg(feature = "dev-placement")]
        if let Some(evidence) = &launch.development {
            return Some(OriginInput::Development(evidence.clone()));
        }
        None
    }

    /// The owner serializes application with admission and mark publication.
    /// Before admission the read is only recorded.
    pub(crate) fn note_origin_recheck(
        &self,
        result: crate::program_origin::recheck::RecheckResult<'_>,
        timer: bool,
    ) -> bool {
        let mut state = self.lock();
        if !state.alive {
            return false;
        }
        let withdrawn = state
            .origin_read
            .as_mut()
            .is_some_and(|read| read.apply(result, timer));
        withdrawn && state.launch.admitted && state.stage != MarkStage::Lowered
    }

    pub(crate) fn has_image_candidate(&self) -> bool {
        let state = self.lock();
        state.launch.admitted && !matches!(state.launch.image_proof, ImageProof::Other)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn carried_launch_origin(
        &self,
    ) -> Option<crate::supervise::handover::UnstampedOriginWitness> {
        use crate::supervise::handover::{FileIdentity, HexBytes, UnstampedOriginWitness};
        use std::os::unix::ffi::OsStrExt;

        let state = self.lock();
        let launch = &state.launch;
        if !state.alive || !matches!(launch.image_proof, ImageProof::Verified(_)) {
            return None;
        }
        let birth = launch.birth?;
        let program = launch.program.as_ref()?;
        Some(UnstampedOriginWitness {
            pid: birth.pid,
            start_time: birth.start_time,
            image: FileIdentity {
                device: program.identity.device,
                inode: program.identity.inode,
            },
            sha256: HexBytes(program.sha256),
            resolved_program: program.resolved.as_os_str().as_bytes().to_vec(),
            loader_variables_clear: launch.eligible_for_origin,
            #[cfg(feature = "dev-placement")]
            placement: launch.development.as_ref().map(|evidence| {
                let record = &evidence.record;
                crate::supervise::handover::PlacementWitness {
                    schema: record.schema,
                    module_id: record.module_id.clone(),
                    program_sha256: record.program_sha256.clone(),
                    published_commit: record.published_commit.clone(),
                }
            }),
            #[cfg(not(feature = "dev-placement"))]
            placement: None,
        })
    }

    pub(crate) fn launch_origin_is_visible(&self) -> bool {
        let state = self.lock();
        state.alive && state.launch_origin() != CallerOrigin::Other
    }

    /// Once the registry publishes a legacy HELLO, report any verified origin
    /// that cannot be used because the module did not use its channel.
    pub(crate) fn legacy_hello_published(&self) {
        let mut state = self.lock();
        if matches!(state.hello, Some(FrozenHello::LegacyPendingPublication)) {
            state.hello = Some(FrozenHello::LegacyPublished { warned: false });
        }
        drop(state);
        self.warn_if_legacy_hello_blocks_origin();
    }

    pub(crate) fn warn_if_legacy_hello_blocks_origin(&self) {
        let mut state = self.lock();
        if !state.alive
            || state.stage == MarkStage::Lowered
            || state.launch.verified_origin() == CallerOrigin::Other
            || !matches!(
                state.hello,
                Some(FrozenHello::LegacyPublished { warned: false })
            )
        {
            return;
        }
        state.hello = Some(FrozenHello::LegacyPublished { warned: true });
        drop(state);
        tracing::warn!(
            module_id = self.module_id(),
            "legacy nonce registration gets no first-party mark; the module must register through its supervised channel"
        );
    }

    /// Complete a pending proof once, without reviving an exited or lowered spawn.
    pub(crate) fn complete_image_proof(&self, verified: bool) -> bool {
        let mut state = self.lock();
        let proven = match state.launch.image_proof {
            ImageProof::Pending(origin) => ImageProof::Verified(origin),
            ImageProof::PendingWithoutList => ImageProof::ProvenWithoutList,
            ImageProof::PendingWithoutOrigin => ImageProof::ProvenWithoutOrigin,
            _ => return false,
        };
        if !state.alive || !state.launch.admitted {
            return false;
        }
        state.launch.image_proof = if verified && state.stage != MarkStage::Lowered {
            proven
        } else {
            ImageProof::Other
        };
        // The gate is about to evaluate again using the new proof. A prior
        // eligibility result cannot decide an open in the meantime.
        state.attestation_evidence += 1;
        self.attestation_changes.send_replace(());
        true
    }

    /// Delivery calls this only after checking the loaded store at admission.
    /// Returns whether the origin was withdrawn before that.
    pub(crate) fn record_admission(&self, unstamped: bool) -> bool {
        let mut state = self.lock();
        state.launch.admitted = true;
        state.launch.admitted_unstamped = unstamped;
        state
            .origin_read
            .as_ref()
            .is_some_and(|read| read.withdrawn)
    }

    pub(crate) fn record_spawn_birth(
        &self,
        birth: Option<crate::supervise::ProcessIdentity>,
        #[cfg(windows)] windows_image: &Arc<subc_os::SpawnedImage>,
    ) {
        let mut state = self.lock();
        let evidence = &mut state.launch;
        if evidence.admitted {
            evidence.birth = birth;
            #[cfg(windows)]
            {
                evidence.windows_image = Some(Arc::clone(windows_image));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn launch_evidence(&self) -> LaunchEvidence {
        self.lock().launch.clone()
    }

    /// Program eligibility is distinct from readiness and stamping. Hosting
    /// placements retain their origin, but cannot receive the first-party mark.
    /// Missing hosting evidence is deliberately ineligible.
    pub(crate) fn origin_qualifies_for_mark(&self) -> bool {
        self.lock().stored_origin_qualifies_for_mark()
    }

    /// [`Self::freeze_declarations`], with nothing differing when this call
    /// froze nothing.
    #[cfg(test)]
    pub(crate) fn initialize_declarations(
        &self,
        requested: ProviderDeclarations,
    ) -> ProviderDeclarations {
        self.freeze_declarations(requested, true, None)
            .unwrap_or_default()
    }

    /// Freeze the spawn's HELLO request and hosting flag once. Return entries that
    /// differ from the saved approvals. Matching saved digests approve only
    /// the exact requested entries, never an entry left over from another
    /// process. `None` when this call froze nothing: the record is dead or an
    /// earlier HELLO froze its request.
    pub(crate) fn freeze_declarations(
        &self,
        requested: ProviderDeclarations,
        via_channel: bool,
        hosts_third_party_code: Option<bool>,
    ) -> Option<ProviderDeclarations> {
        let mut state = self.lock();
        if !state.alive || state.requested.is_some() {
            return None;
        }
        let mut differing = ProviderDeclarations::new();
        let mut entries = ProviderDeclarations::new();
        if !state.launch.admitted_unstamped && state.origin == CallerOrigin::Development {
            for (provider, entry) in &requested {
                if entry_digest(provider, entry).ok().as_ref()
                    == state.approved_digests.get(provider)
                {
                    entries.insert(provider.clone(), entry.clone());
                } else {
                    differing.insert(provider.clone(), entry.clone());
                }
            }
        }
        state.approved = ApprovedDeclarations {
            digest: declarations_digest(&entries).expect("validated HELLO declarations"),
            entries,
        };
        state.requested = Some(requested);
        state.hello = Some(if via_channel {
            FrozenHello::Channel {
                hosts_third_party_code,
            }
        } else {
            FrozenHello::LegacyPendingPublication
        });
        // The gate may have checked an image before its own HELLO said whether
        // it hosts other code. That negative result predates this declaration.
        state.attestation_evidence += 1;
        Some(differing)
    }

    /// Undo a freeze made by [`Self::freeze_declarations`] for a HELLO that
    /// was refused after it, so the HELLO that does register the spawn
    /// freezes its own request.
    pub(crate) fn unfreeze_refused_declarations(&self) {
        let mut state = self.lock();
        state.requested = None;
        state.hello = None;
        state.approved = ApprovedDeclarations::none_approved();
        state.attestation_evidence += 1;
    }

    /// Authority state precedes forwarding. Only entries
    /// frozen at this spawn's HELLO can enter the new approved set.
    pub(crate) fn approve_declarations<R>(
        &self,
        entries: &ProviderDeclarations,
        publish: impl FnOnce(u64, bool, &ApprovedDeclarations) -> R,
    ) -> Option<R> {
        let mut state = self.lock();
        if !state.alive
            || state.launch.admitted_unstamped
            || state.origin != CallerOrigin::Development
        {
            return None;
        }
        for (provider, entry) in entries {
            state.approved_digests.insert(
                provider.clone(),
                entry_digest(provider, entry).expect("validated declarations"),
            );
        }
        let entries = state
            .requested
            .as_ref()
            .into_iter()
            .flat_map(|requested| requested.iter())
            .filter(|(provider, entry)| {
                entry_digest(provider, entry).ok().as_ref() == state.approved_digests.get(*provider)
            })
            .map(|(provider, entry)| (provider.clone(), entry.clone()))
            .collect::<ProviderDeclarations>();
        if entries == state.approved.entries {
            return None;
        }
        state.approved = ApprovedDeclarations {
            digest: declarations_digest(&entries).expect("validated declarations"),
            entries,
        };
        state.epoch = state.epoch.saturating_add(1);
        Some(publish(state.epoch, state.alive, &state.approved))
    }

    pub(crate) fn key(&self) -> SpawnKey {
        SpawnKey {
            module_id: self.module_id.clone(),
            spawn: self.spawn,
        }
    }

    fn lock(&self) -> MutexGuard<'_, AuthorityState> {
        crate::forwarding::assert_forwarding_unlocked("a spawn authority record's state");
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Read every attested fact in one step. `None` once the record is dead:
    /// a dead spawn attests nothing.
    pub(crate) fn capture(&self) -> Option<AuthorityCapture> {
        let state = self.lock();
        state.alive.then(|| AuthorityCapture {
            incarnation: self.incarnation.clone(),
            key: self.key(),
            epoch: state.epoch,
            first_party: state.stage == MarkStage::Marked,
            origin: state.origin(),
            approved: state.approved.clone(),
        })
    }

    pub(crate) fn alive(&self) -> bool {
        self.lock().alive
    }

    pub(crate) fn note_attestation_hello(&self, probes_health: bool) {
        self.lock().attestation_registration = AttestationRegistration::Accepted { probes_health };
        self.attestation_changes.send_replace(());
    }

    pub(crate) fn note_attestation_resume(&self) {
        self.lock().attestation_registration = AttestationRegistration::Resuming;
    }

    pub(crate) fn note_attestation_hello_refused(&self) {
        let mut state = self.lock();
        if matches!(
            state.attestation_registration,
            AttestationRegistration::Pending | AttestationRegistration::Resuming
        ) {
            state.attestation_registration = AttestationRegistration::Refused;
            self.attestation_changes.send_replace(());
        }
    }

    /// Only the open tasks waiting on this record subscribe. The supervisor uses
    /// this to bring forward the first readiness probe when HELLO registers
    /// the spawn.
    pub(crate) fn has_attestation_waiters(&self) -> bool {
        self.attestation_changes.receiver_count() != 0
    }

    #[cfg(all(test, unix, feature = "test-support"))]
    pub(crate) fn attestation_waiter_count(&self) -> usize {
        self.attestation_changes.receiver_count()
    }

    pub(crate) fn attestation_pending(&self) -> bool {
        self.lock().attestation_pending()
    }

    pub(crate) async fn wait_for_attestation(&self) {
        let (mut changes, not_ready_probe_count) = {
            let state = self.lock();
            (
                self.attestation_changes.subscribe(),
                state.not_ready_probe_count,
            )
        };
        loop {
            let pending = {
                let state = self.lock();
                // A ready reply can supersede a not-ready reply before the
                // waiter runs. The not-ready reply still ended this open's wait.
                state.not_ready_probe_count == not_ready_probe_count && state.attestation_pending()
            };
            if !pending {
                break;
            }
            if changes.changed().await.is_err() {
                break;
            }
        }
    }

    /// Whether the spawn carries the mark now.
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn first_party(&self) -> bool {
        let state = self.lock();
        state.alive && state.stage == MarkStage::Marked
    }

    /// Why the spawn does or does not carry the mark.
    pub(crate) fn mark_status(&self) -> MarkStatus {
        self.lock().status
    }

    /// The spawn reported ready.
    pub(crate) fn note_ready(&self) {
        let mut state = self.lock();
        state.ready = true;
        state.last_probe_not_ready = false;
    }

    /// Do not hold an open the spawn may need in order to become ready.
    /// This does not change whether the spawn has already earned readiness.
    pub(crate) fn note_not_ready(&self) {
        let mut state = self.lock();
        state.last_probe_not_ready = true;
        state.not_ready_probe_count += 1;
        self.attestation_changes.send_replace(());
    }

    /// The spawn acknowledged `generation`, which is now its module's active
    /// generation.
    pub(crate) fn note_active_acknowledgement(&self, generation: u64) {
        self.lock().acknowledged_active = Some(generation);
    }

    /// Record that the gate asks this spawn to acknowledge the active
    /// `generation`. `false` when it was already asked, or already
    /// acknowledged it, so the gate asks at most once per generation.
    pub(crate) fn request_acknowledgement(&self, generation: u64) -> bool {
        let mut state = self.lock();
        if !state.alive
            || state.stage != MarkStage::Unmarked
            || state.acknowledged_active == Some(generation)
            || state.acknowledgement_requested == Some(generation)
        {
            return false;
        }
        state.acknowledgement_requested = Some(generation);
        true
    }

    /// Forget which settings the spawn acknowledged, because the store that
    /// numbered them is no longer in force.
    pub(crate) fn forget_acknowledgements(&self) {
        let mut state = self.lock();
        state.acknowledged_active = None;
        state.acknowledgement_requested = None;
    }

    /// The declarations that count as approved because this spawn runs a
    /// release. `None` unless the spawn carries the mark as one, and once the
    /// approved store has them.
    pub(crate) fn unrecorded_release_declarations(&self) -> Option<ReleaseDeclarations> {
        let state = self.lock();
        if !state.alive
            || state.declarations_recorded
            || state.stage != MarkStage::Marked
            || state.launch_origin() != CallerOrigin::Release
        {
            return None;
        }
        Some(ReleaseDeclarations {
            release: state.launch.release.as_ref()?.matched.name(),
            entries: state.approved.entries.clone(),
            digests: state.approved_digests.clone(),
        })
    }

    pub(crate) fn note_declarations_recorded(&self) {
        self.lock().declarations_recorded = true;
    }

    /// The facts the gate decides activation from. A stored development origin
    /// uses admission evidence; every origin proven at the launch uses the
    /// image proof and the spawn's own HELLO.
    pub(crate) fn mark_facts(&self) -> MarkFacts {
        let state = self.lock();
        MarkFacts {
            attestation_evidence: state.attestation_evidence,
            unmarked: state.alive && state.stage == MarkStage::Unmarked,
            marked: state.alive && state.stage == MarkStage::Marked,
            origin_qualifies: state.stored_origin_qualifies_for_mark()
                && (state.origin != CallerOrigin::Development || state.development_daemon),
            launch_origin_qualifies: state.hosts_no_foreign_code()
                && match state.launch_origin() {
                    CallerOrigin::Release => true,
                    CallerOrigin::Development => state.development_daemon,
                    _ => false,
                },
            release_qualifies: state.hosts_no_foreign_code()
                && state.launch_origin() == CallerOrigin::Release,
            may_be_release: state.launch.may_be_release(),
            hosts_no_foreign_code: state.hosts_no_foreign_code(),
            ready: state.ready,
            acknowledged_active: state.acknowledged_active,
        }
    }

    /// Record why an unmarked spawn is not yet marked. Returns `true` the first
    /// time the spawn is found waiting for readiness, so that is logged once.
    pub(crate) fn set_unmarked_status(&self, status: MarkStatus, facts: MarkFacts) -> bool {
        let mut state = self.lock();
        if state.stage != MarkStage::Unmarked {
            return false;
        }
        let not_eligible =
            (status == MarkStatus::NotEligible).then_some(facts.attestation_evidence);
        if state.status != status || state.attestation_not_eligible != not_eligible {
            state.status = status;
            state.attestation_not_eligible = not_eligible;
            self.attestation_changes.send_replace(());
        }
        let first_report = status == MarkStatus::AwaitingReadiness && !state.readiness_reported;
        if first_report {
            state.readiness_reported = true;
        }
        first_report
    }

    /// Activate the mark after the gate found the spawn eligible and ready.
    /// Publish the mark and approved set under the record lock, without an epoch
    /// bump. Never activates a dead or lowered record.
    pub(crate) fn activate<E>(
        &self,
        publish: impl FnOnce(&ApprovedDeclarations) -> Result<(), E>,
    ) -> Result<bool, E> {
        let mut state = self.lock();
        if !state.alive || state.stage != MarkStage::Unmarked {
            return Ok(false);
        }
        if state.declarations_come_with_mark() {
            let entries = state.requested.clone().unwrap_or_default();
            let approved = ApprovedDeclarations {
                digest: declarations_digest(&entries).expect("validated HELLO declarations"),
                entries,
            };
            publish(&approved)?;
            state.approved_digests = approved
                .entries
                .iter()
                .map(|(provider, entry)| {
                    (
                        provider.clone(),
                        entry_digest(provider, entry).expect("validated HELLO declarations"),
                    )
                })
                .collect();
            state.approved = approved;
        } else {
            publish(&state.approved)?;
        }
        state.stage = MarkStage::Marked;
        state.status = MarkStatus::Marked;
        self.attestation_changes.send_replace(());
        Ok(true)
    }

    /// Lower the mark for good. A marked spawn's epoch is bumped and `publish`
    /// runs with the change while this record's state is held, to publish the
    /// epoch and select the routes to close. An unmarked spawn is only ruled
    /// out of a later activation, so no route is closed and `None` is returned.
    pub(crate) fn lower<R>(
        &self,
        publish: impl FnOnce(AuthorityChange, &ApprovedDeclarations) -> R,
    ) -> Option<R> {
        let mut state = self.lock();
        let was_marked = state.stage == MarkStage::Marked;
        let came_with_mark = state.declarations_come_with_mark();
        state.stage = MarkStage::Lowered;
        state.status = MarkStatus::Lowered;
        self.attestation_changes.send_replace(());
        if came_with_mark {
            state.approved = ApprovedDeclarations::none_approved();
            state.approved_digests.clear();
        }
        if !was_marked {
            return None;
        }
        state.epoch = state.epoch.saturating_add(1);
        Some(publish(
            AuthorityChange {
                epoch: state.epoch,
                alive: state.alive,
                first_party: false,
            },
            &state.approved,
        ))
    }

    #[cfg(test)]
    pub(crate) fn epoch_for_test(&self) -> u64 {
        self.lock().epoch
    }

    /// Start the retirement step: mark the record dead now and hold its state
    /// until the returned fence drops, which bumps the epoch. The caller voids
    /// the spawn's claims and shuts its channel while it holds the fence, so
    /// the four parts of retirement happen as one step. `None` when the record
    /// was already dead.
    pub(crate) fn begin_retirement(&self) -> Option<RetirementFence<'_>> {
        let mut state = self.lock();
        if !state.alive {
            return None;
        }
        state.alive = false;
        self.attestation_changes.send_replace(());
        Some(RetirementFence { state })
    }

    /// Change this spawn's authority: bump its epoch and run `publish` with the
    /// change, while this record's state is held. `publish` takes the
    /// forwarding write lock to publish the epoch and the mark and select the
    /// routes to close, so they happen in one critical section with the
    /// authority state taken first.
    pub(crate) fn change_authority<R>(&self, publish: impl FnOnce(AuthorityChange) -> R) -> R {
        let mut state = self.lock();
        state.epoch = state.epoch.saturating_add(1);
        publish(AuthorityChange {
            epoch: state.epoch,
            alive: state.alive,
            first_party: state.alive && state.stage == MarkStage::Marked,
        })
    }
}

/// The declarations of a running release, for the approved store.
#[derive(Debug, Clone)]
pub(crate) struct ReleaseDeclarations {
    /// Its component and version.
    pub(crate) release: String,
    pub(crate) entries: ProviderDeclarations,
    /// By provider, as [`entry_digest`] writes them.
    pub(crate) digests: std::collections::BTreeMap<String, String>,
}

/// A spawn's mark facts for the gate's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarkFacts {
    /// Proof and HELLO evidence used for this eligibility check.
    attestation_evidence: u64,
    /// Alive and not yet activated or lowered.
    pub(crate) unmarked: bool,
    /// Alive and carrying the mark.
    pub(crate) marked: bool,
    /// The program's origin in a stamped store qualifies on this daemon.
    pub(crate) origin_qualifies: bool,
    /// The spawn proved its origin at its launch and its own HELLO does not
    /// host code.
    pub(crate) launch_origin_qualifies: bool,
    /// Like `launch_origin_qualifies`, but only for a release.
    pub(crate) release_qualifies: bool,
    /// The spawn is a proven release, or its evidence isn't complete yet.
    pub(crate) may_be_release: bool,
    /// The spawn's own HELLO does not host code.
    pub(crate) hosts_no_foreign_code: bool,
    /// The spawn reported ready.
    pub(crate) ready: bool,
    /// The last active generation the spawn acknowledged.
    pub(crate) acknowledged_active: Option<u64>,
}

/// Holds a dying record's state through the retirement step; dropping it
/// bumps the record's epoch, the step's last part.
#[must_use = "dropping the fence ends the retirement step"]
pub(crate) struct RetirementFence<'a> {
    state: MutexGuard<'a, AuthorityState>,
}

impl Drop for RetirementFence<'_> {
    fn drop(&mut self) {
        self.state.epoch = self.state.epoch.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_authority_record_starts_live_unmarked_and_unapproved() {
        let record = SpawnAuthorityRecord::new("incarnation", 7, "module");
        let capture = record.capture().expect("a new record attests");
        assert_eq!(capture.key.spawn, 7);
        assert_eq!(capture.key.module_id, "module");
        assert_eq!(capture.epoch, INITIAL_AUTHORITY_EPOCH);
        assert!(!capture.first_party);
        assert_eq!(capture.origin, CallerOrigin::Other);
        assert!(capture.approved.entries.is_empty());
        assert_eq!(
            capture.approved.digest,
            "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
    }

    #[test]
    fn spawn_authority_retirement_marks_dead_then_bumps_once() {
        let record = SpawnAuthorityRecord::new("incarnation", 1, "module");
        {
            let fence = record.begin_retirement().expect("first retirement");
            // Dead before the claims are voided, epoch still unchanged.
            drop(fence);
        }
        assert!(!record.alive());
        assert!(record.capture().is_none(), "a dead record attests nothing");
        assert_eq!(record.epoch_for_test(), INITIAL_AUTHORITY_EPOCH + 1);
        assert!(record.begin_retirement().is_none());
        assert_eq!(record.epoch_for_test(), INITIAL_AUTHORITY_EPOCH + 1);
    }

    #[test]
    fn spawn_authority_caller_attestation_is_never_first_party() {
        let record = SpawnAuthorityRecord::new("incarnation", 3, "module");
        for claim in [
            CallerClaim::Own,
            CallerClaim::Brokered,
            CallerClaim::Relay,
            CallerClaim::Legacy,
        ] {
            let caller = CallerCapture {
                authority: record.capture().unwrap(),
                claim: claim.clone(),
            }
            .attestation("module")
            .unwrap();
            assert!(!caller.first_party, "{claim:?}");
            assert_eq!(caller.claim, claim);
            assert!(caller.declaration.is_none());
            assert!(caller.declaration_digest.is_none());
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "while this thread holds the forwarding lock")]
    fn spawn_authority_record_state_is_never_taken_under_the_forwarding_lock() {
        let forwarding = crate::forwarding::ForwardingTable::default();
        let record = SpawnAuthorityRecord::new("incarnation", 1, "module");
        forwarding.with_forwarding_write_lock_for_test(|| {
            let _ = record.capture();
        });
    }

    fn released(spawn: u64) -> Arc<SpawnAuthorityRecord> {
        let record = SpawnAuthorityRecord::new("incarnation", spawn, "module");
        record.set_origin_for_test(CallerOrigin::Release);
        record
    }

    #[test]
    fn spawn_authority_mark_activation_keeps_the_epoch_and_lowering_bumps_it() {
        let record = released(1);
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(true));
        assert!(record.first_party());
        assert_eq!(record.mark_status(), MarkStatus::Marked);
        assert_eq!(record.epoch_for_test(), INITIAL_AUTHORITY_EPOCH);
        assert!(record.capture().unwrap().first_party);
        // Activation happens once.
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(false));

        let change = record
            .lower(|change, _| change)
            .expect("a marked spawn publishes");
        assert_eq!(
            change,
            AuthorityChange {
                epoch: INITIAL_AUTHORITY_EPOCH + 1,
                alive: true,
                first_party: false,
            }
        );
        assert!(!record.first_party());
        assert_eq!(record.mark_status(), MarkStatus::Lowered);
        // After lowering the mark is never raised again.
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(false));
        assert!(record.lower(|change, _| change).is_none());
        assert_eq!(record.epoch_for_test(), INITIAL_AUTHORITY_EPOCH + 1);
    }

    #[test]
    fn spawn_authority_mark_failed_publication_leaves_the_record_unmarked() {
        let record = released(1);
        assert_eq!(record.activate(|_| Err("forwarding")), Err("forwarding"));
        assert!(!record.first_party());
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(true));
    }

    #[test]
    fn spawn_authority_mark_lowering_an_unmarked_record_rules_out_activation() {
        let record = released(1);
        assert!(record.lower(|change, _| change).is_none());
        assert_eq!(record.epoch_for_test(), INITIAL_AUTHORITY_EPOCH);
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(false));
        assert!(!record.first_party());
    }

    #[test]
    fn spawn_authority_mark_dead_record_is_never_activated() {
        let record = released(1);
        drop(record.begin_retirement());
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(false));
        assert!(!record.mark_facts().unmarked);
    }

    #[test]
    fn spawn_authority_mark_development_origin_qualifies_only_on_a_development_daemon() {
        let record = SpawnAuthorityRecord::new("incarnation", 1, "module");
        assert!(!record.mark_facts().origin_qualifies, "unproven origin");
        record.set_origin_for_test(CallerOrigin::Development);
        record.set_development_daemon_for_test(false);
        assert!(!record.mark_facts().origin_qualifies);
        record.set_development_daemon_for_test(true);
        assert!(record.mark_facts().origin_qualifies);
        assert!(
            !SpawnAuthorityRecord::new("i", 2, "m")
                .mark_facts()
                .origin_qualifies
        );
    }

    #[test]
    fn spawn_authority_mark_marked_own_caller_carries_its_approved_entry() {
        let record = released(3);
        let entry: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({"scopes": ["read"]})).unwrap();
        record.set_approved_for_test(ProviderDeclarations::from([(
            "vault".to_owned(),
            entry.clone(),
        )]));
        assert_eq!(record.activate(|_| Ok::<_, ()>(())), Ok(true));
        let capture = |claim| CallerCapture {
            authority: record.capture().unwrap(),
            claim,
        };
        let own = capture(CallerClaim::Own).attestation("vault").unwrap();
        assert!(own.first_party);
        assert_eq!(own.declaration, Some(entry.clone()));
        assert_eq!(
            own.declaration_digest,
            Some(declaration_digest("vault", &entry).unwrap())
        );
        assert_eq!(own.approved_declarations_digest, record.approved().digest);
        // No entry for another provider; no mark or entry for other claims.
        let other = capture(CallerClaim::Own).attestation("plexus").unwrap();
        assert!(other.first_party);
        assert!(other.declaration.is_none() && other.declaration_digest.is_none());
        for claim in [
            CallerClaim::Brokered,
            CallerClaim::Relay,
            CallerClaim::Legacy,
        ] {
            let caller = capture(claim.clone()).attestation("vault").unwrap();
            assert!(!caller.first_party, "{claim:?}");
            assert!(caller.declaration.is_none(), "{claim:?}");
        }
    }
}

#[cfg(test)]
mod development_approval_tests {
    use super::*;

    #[test]
    fn origins_widening_replaces_the_key_on_overlapping_and_unregistered_spawns() {
        let old: ProviderDeclarations =
            serde_json::from_value(serde_json::json!({"provider":{"item":"old"}})).unwrap();
        let new: ProviderDeclarations =
            serde_json::from_value(serde_json::json!({"provider":{"item":"new"}})).unwrap();
        let digests = std::collections::BTreeMap::from([(
            "provider".into(),
            entry_digest("provider", &old["provider"]).unwrap(),
        )]);
        let incumbent = SpawnAuthorityRecord::new("incarnation", 1, "module");
        incumbent.initialize_origin(CallerOrigin::Development, digests.clone(), Some(false));
        assert!(incumbent.initialize_declarations(old).is_empty());
        let candidate = SpawnAuthorityRecord::new("incarnation", 2, "module");
        candidate.initialize_origin(CallerOrigin::Development, digests.clone(), Some(false));
        assert_eq!(candidate.initialize_declarations(new.clone()), new);
        let unregistered = SpawnAuthorityRecord::new("incarnation", 3, "module");
        unregistered.initialize_origin(CallerOrigin::Development, digests, Some(false));
        for record in [&incumbent, &candidate] {
            assert_eq!(
                record.approve_declarations(&new, |epoch, alive, _| (epoch, alive)),
                Some((1, true))
            );
        }
        assert!(incumbent.capture().unwrap().approved.entries.is_empty());
        assert_eq!(candidate.capture().unwrap().approved.entries, new);
        assert!(unregistered
            .approve_declarations(&new, |_, _, _| ())
            .is_none());
        assert!(unregistered.initialize_declarations(new.clone()).is_empty());
        assert_eq!(unregistered.capture().unwrap().approved.entries, new);
    }
}
