//! A signed or placed file is only a candidate, not yet the child's image.

#[cfg(unix)]
use super::program_binding::child_start_time;
use super::{config_delivery::ConfigDelivery, ProcessIdentity};
use crate::{
    config_gate::runtime::DeliverySpawn,
    program_origin::kept_lists::{self, ReleaseRule},
    spawn_authority::CapturedProgram,
};
use subc_protocol::peer::CallerOrigin;

pub(super) struct OriginDerivation {
    pub(super) program: Option<CapturedProgram>,
    pub(super) eligible: bool,
    pub(super) release: Option<crate::program_origin::unstamped::ReleaseEvidence>,
    #[cfg(feature = "dev-placement")]
    pub(super) development: Option<crate::program_origin::dev_placement::DevelopmentEvidence>,
    pub(super) candidate: Option<CallerOrigin>,
    /// The program could be a release, but there is no kept release list to
    /// compare it with. An update by an old `ck` (0.24.99) leaves none.
    pub(super) awaits_first_list: bool,
    /// The program runs the code of others, so it can't have an origin. Only
    /// that the child runs this file is proven.
    pub(super) runs_others_code: bool,
}

impl OriginDerivation {
    /// Whether the launch has to prove which file the child runs. The proof is
    /// possible only at the launch, so a program that can be compared with a
    /// release list only later needs it as well.
    pub(super) fn needs_image_proof(&self) -> bool {
        self.candidate.is_some() || self.awaits_first_list || self.runs_others_code
    }
}

pub(super) fn derive(
    spec: &super::ModuleSpec,
    program: Option<CapturedProgram>,
    script: bool,
    loaders: std::collections::BTreeSet<std::ffi::OsString>,
    rule: ReleaseRule,
) -> OriginDerivation {
    use crate::program_origin::unstamped::{self, ReleaseLookup};
    let runs_others_code =
        !script && loaders.is_empty() && program.as_ref().is_some_and(unstamped::runs_others_code);
    let eligible =
        unstamped::eligible_for_origin(&spec.module_id, script, program.as_ref(), loaders);
    let (release, no_list) = match eligible
        .then(|| unstamped::release_index_root().zip(program.as_ref()))
        .flatten()
        .map(|(root, program)| kept_lists::look_up(rule, &root, program))
    {
        Some(ReleaseLookup::Match(release)) => (Some(release), false),
        Some(ReleaseLookup::NoList) => (None, true),
        Some(ReleaseLookup::NoMatch) | None => (None, false),
    };
    let candidate = release.as_ref().map(|_| CallerOrigin::Release);
    #[cfg(feature = "dev-placement")]
    let development = program
        .as_ref()
        // With settings approval on, the approved store has the evidence.
        .filter(|_| eligible && release.is_none() && rule == ReleaseRule::Pointer)
        .and_then(|program| {
            crate::program_origin::dev_placement::derive_development(
                &spec.module_id,
                program.sha256,
            )
        });
    #[cfg(feature = "dev-placement")]
    let candidate = candidate.or(development.as_ref().map(|_| CallerOrigin::Development));
    OriginDerivation {
        program,
        eligible,
        release,
        #[cfg(feature = "dev-placement")]
        development,
        candidate,
        awaits_first_list: no_list && candidate.is_none(),
        runs_others_code,
    }
}

/// A result belongs to this delivery spawn, never to whichever spawn now owns
/// the same module id.
pub(super) struct ProofPublication {
    owner: ConfigDelivery,
    spawn: DeliverySpawn,
}

impl ProofPublication {
    pub(super) fn candidate(
        owner: Option<&ConfigDelivery>,
        spawn: Option<&DeliverySpawn>,
    ) -> Option<Self> {
        let (owner, spawn) = owner.zip(spawn)?;
        spawn.authority()?.has_image_candidate().then(|| Self {
            owner: owner.clone(),
            spawn: spawn.clone(),
        })
    }

    pub(super) fn finish(self, verified: bool) {
        self.owner.0.publish_image_proof(&self.spawn, verified);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn publish_resumed_origin(
    resumed: super::resume_hello::ResumedOrigin,
    owner: &std::sync::Arc<crate::config_gate::runtime::RuntimeOwner>,
) {
    let Some(record) = resumed.spawn.authority() else {
        return;
    };
    let module_id = resumed.spawn.module();
    let Some(derived) = resumed.evidence.and_then(|evidence| {
        derive_resumed(module_id, resumed.birth, evidence, owner.release_rule())
    }) else {
        tracing::info!(
            module_id,
            "carried module has no qualifying launch evidence"
        );
        return;
    };
    record.record_admission(resumed.spawn.admitted_unstamped());
    record.record_spawn_birth(Some(resumed.birth));
    record.record_launch_origin(
        &owner.origin_rechecks,
        derived.program,
        derived.eligible,
        derived.release,
        #[cfg(feature = "dev-placement")]
        derived.development,
        derived.candidate,
    );
    if let Some(publication) =
        ProofPublication::candidate(Some(&ConfigDelivery(owner.clone())), Some(&resumed.spawn))
    {
        publication.finish(true);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn derive_resumed(
    module: &str,
    birth: ProcessIdentity,
    evidence: super::handover::UnstampedOriginWitness,
    rule: ReleaseRule,
) -> Option<OriginDerivation> {
    use crate::program_origin::unstamped::{self, ReleaseLookup};
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};

    if evidence.pid != birth.pid
        || evidence.start_time != birth.start_time
        || !evidence.loader_variables_clear
    {
        return None;
    }
    let identity = subc_os::FileIdentity {
        device: evidence.image.device,
        inode: evidence.image.inode,
    };
    // macOS proves the image in the launch trampoline. A lookup by name
    // during resume would only identify whatever file is now at that path.
    if !observe_birth(
        birth,
        |pid| child_start_time(pid, birth.start_time),
        || {
            // The previous daemon verified this image for this same process.
            #[cfg(target_os = "linux")]
            return runs_image(birth, identity, Some(identity));
            #[cfg(target_os = "macos")]
            true
        },
    ) {
        return None;
    }
    let resolved = PathBuf::from(OsString::from_vec(evidence.resolved_program));
    let program = CapturedProgram {
        path: resolved.clone(),
        resolved,
        sha256: evidence.sha256.0,
        identity,
    };
    if !unstamped::eligible_for_origin(module, false, Some(&program), Default::default()) {
        return None;
    }
    let release = unstamped::release_index_root().and_then(|root| {
        match kept_lists::look_up(rule, &root, &program) {
            ReleaseLookup::Match(release) => Some(release),
            ReleaseLookup::NoList | ReleaseLookup::NoMatch => None,
        }
    });
    let candidate = release.as_ref().map(|_| CallerOrigin::Release);
    #[cfg(feature = "dev-placement")]
    let development = evidence
        .placement
        .filter(|_| release.is_none() && rule == ReleaseRule::Pointer)
        .and_then(|prior| {
            let current =
                crate::program_origin::dev_placement::derive_development(module, program.sha256)?;
            (current.record.schema == prior.schema
                && current.record.module_id == prior.module_id
                && current.record.program_sha256 == prior.program_sha256
                && current.record.published_commit == prior.published_commit)
                .then_some(current)
        });
    #[cfg(feature = "dev-placement")]
    let candidate = candidate.or(development.as_ref().map(|_| CallerOrigin::Development));
    candidate.map(|candidate| OriginDerivation {
        program: Some(program),
        eligible: true,
        release,
        #[cfg(feature = "dev-placement")]
        development,
        candidate: Some(candidate),
        awaits_first_list: false,
        runs_others_code: false,
    })
}

/// The spawn birth is an independent witness; two agreeing samples alone
/// could both describe a new process that reused the PID.
pub(super) fn observe_birth(
    birth: ProcessIdentity,
    mut start_time: impl FnMut(u32) -> Option<u64>,
    observe: impl FnOnce() -> bool,
) -> bool {
    let before = start_time(birth.pid);
    let verified = observe();
    let after = start_time(birth.pid);
    verified && before == Some(birth.start_time) && after == Some(birth.start_time)
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(super) identity: subc_os::FileIdentity,
    changed: (i64, i64),
    modified: (i64, i64),
    size: u64,
    links: u64,
}

#[cfg(unix)]
impl FileStamp {
    pub(crate) fn read(file: &std::fs::File) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let meta = file.metadata().ok()?;
        Some(Self {
            identity: subc_os::FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
            changed: (meta.ctime(), meta.ctime_nsec()),
            modified: (meta.mtime(), meta.mtime_nsec()),
            size: meta.size(),
            links: meta.nlink(),
        })
    }

    pub(super) fn path_agrees(self, path: &std::path::Path) -> bool {
        // A path lookup can veto a mark but can never prove what ran.
        subc_os::file_identity(path) == Some(self.identity)
    }

    pub(super) fn unchanged(self, file: &std::fs::File) -> bool {
        // The inode alone cannot detect an in-place write or a rename restored
        // before observation. Compare metadata on the held file, not its name.
        // Linux still executes the held descriptor if the path changes between samples.
        Self::read(file) == Some(self)
    }

    /// Whether both stamps are of the same file, for a caller that compares its
    /// content, too. macOS moves the change time when somebody only touches an
    /// app in Finder or in a permission window, so it proves no other content.
    #[cfg(target_os = "macos")]
    pub(crate) fn same_file(self, other: Self) -> bool {
        Self {
            changed: other.changed,
            ..self
        } == other
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn setup_identity(self) -> Option<subc_control::PermissionSetupFileIdentity> {
        Some(subc_control::PermissionSetupFileIdentity {
            device: self.identity.device,
            inode: self.identity.inode,
            mtime_sec: self.modified.0,
            mtime_nsec: u32::try_from(self.modified.1).ok()?,
            ctime_sec: self.changed.0,
            ctime_nsec: u32::try_from(self.changed.1).ok()?,
        })
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub(crate) struct SetupMainImage {
    pub(crate) stamp: FileStamp,
    pub(crate) sha256: [u8; 32],
}

#[cfg(target_os = "macos")]
impl std::fmt::Debug for SetupMainImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupMainImage").finish_non_exhaustive()
    }
}

#[cfg(unix)]
pub(super) fn native_image(file: &std::fs::File) -> bool {
    use std::os::unix::fs::FileExt;

    let mut magic = [0; 4];
    file.read_exact_at(&mut magic, 0).is_ok()
        && if cfg!(target_os = "linux") {
            magic == *b"\x7fELF"
        } else {
            // Mach-O, including universal files, in either byte order.
            matches!(
                u32::from_be_bytes(magic),
                0xfeedface
                    | 0xcefaedfe
                    | 0xfeedfacf
                    | 0xcffaedfe
                    | 0xcafebabe
                    | 0xbebafeca
                    | 0xcafebabf
                    | 0xbfbafeca
            )
        }
}

#[cfg(target_os = "linux")]
pub(super) fn linux_image_matches(
    birth: ProcessIdentity,
    exec: &subc_os::child_spawn::DescriptorExecutable,
    stamp: FileStamp,
    seen_at_start: Option<subc_os::FileIdentity>,
) -> bool {
    observe_birth(
        birth,
        |pid| child_start_time(pid, birth.start_time),
        || runs_image(birth, stamp.identity, seen_at_start) && stamp.unchanged(exec.file()),
    )
}

/// Whether the process runs the file `expected`. When the process hides its
/// file, as the credential vault does, an earlier look at the same process
/// decides; see [`super::program_binding::hidden_image`] for what that proves.
#[cfg(target_os = "linux")]
pub(super) fn runs_image(
    birth: ProcessIdentity,
    expected: subc_os::FileIdentity,
    seen_earlier: Option<subc_os::FileIdentity>,
) -> bool {
    match subc_os::opened_process_executable_identity(birth.pid) {
        Ok(image) => image == expected,
        Err(_) => {
            seen_earlier == Some(expected)
                && super::program_binding::hides_image(birth.pid, birth.start_time)
        }
    }
}

/// Whether the live child runs the file with identity `captured`, whose hash
/// decided if the program is a release or development build. `image` exists
/// only if the kernel confirmed that the child runs the file it was bound to,
/// so this compares the running file, not a path.
#[cfg(windows)]
pub(super) fn windows_image_matches(
    birth: ProcessIdentity,
    image: &subc_os::SpawnedImage,
    captured: subc_os::RetainedFileIdentity,
) -> bool {
    if image.process().pid() != birth.pid {
        return false;
    }
    observe_birth(
        birth,
        |_| image.process().observe().map(|sample| sample.start_time),
        || image.identity() == captured,
    )
}

#[cfg(test)]
#[test]
fn unstamped_image_rejects_stable_start_time_of_reused_pid() {
    let birth = ProcessIdentity {
        pid: 7,
        start_time: 123,
    };
    for (before, after, accepted) in [
        (Some(123), Some(123), true),
        (Some(456), Some(456), false),
        (Some(123), Some(456), false),
        (Some(123), None, false),
    ] {
        let mut reads = [before, after].into_iter();
        assert_eq!(
            observe_birth(
                birth,
                |pid| {
                    assert_eq!(pid, birth.pid);
                    reads.next().unwrap()
                },
                || true
            ),
            accepted
        );
        assert_eq!(reads.next(), None);
    }
}
