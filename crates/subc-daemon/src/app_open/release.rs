//! Authenticate the kept release index before accepting an executable digest.

use std::{
    io,
    path::{Path, PathBuf},
};

use cortexkit_release_index::{
    current_target,
    kept::{self, ReadError, SettledError, VerifiedPair},
    ReleaseIndex,
};

use super::{ImageRefusal, OperatorAppPolicy};
use crate::program_origin::unstamped::{
    current_admits, history_match, match_generation, GenerationMatch,
};
use ImageRefusal::*;

pub(super) struct CurrentRelease<'a> {
    root: &'a Path,
    generation: PathBuf,
    index: ReleaseIndex,
    target: &'static str,
    id: &'static str,
}

impl<'a> CurrentRelease<'a> {
    pub(super) fn read(policy: &'a OperatorAppPolicy) -> Result<Self, ImageRefusal> {
        #[cfg(target_os = "linux")]
        let root = &policy.linux_release_index_dir;
        #[cfg(windows)]
        let root = &policy.windows_release_index_dir;
        let root = root.as_deref().ok_or(IndexMissing)?;
        let VerifiedPair {
            generation, index, ..
        } = read_current(policy, root)?;
        let target = current_target().ok_or(AssetMissing)?;
        let id = policy.release_index_identity().ok_or(AssetMissing)?;
        Ok(Self {
            root,
            generation,
            index,
            target,
            id,
        })
    }

    fn current_asset(&self) -> Result<(Option<&str>, &str), ImageRefusal> {
        let component = self.index.components.get(self.id).ok_or(AssetMissing)?;
        let asset = component
            .assets
            .get(self.target)
            .and_then(|assets| assets.get(self.id))
            .ok_or(AssetMissing)?;
        let digest = asset.executable_sha256.as_deref().ok_or(DigestMissing)?;
        Ok((component.version.as_deref(), digest))
    }

    // Without an image hash there can be no history match. Keep the existing
    // index diagnostics ahead of the capture error in that case.
    pub(super) fn check_without_image(
        &self,
        policy: &OperatorAppPolicy,
    ) -> Result<(), ImageRefusal> {
        let (version, _) = self.current_asset()?;
        policy_admits(policy, version)
            .then_some(())
            .ok_or(BelowFloor)
    }
}

pub(super) fn expected_digest(
    policy: &OperatorAppPolicy,
    current: &CurrentRelease<'_>,
    image_sha256: &str,
) -> Result<(), ImageRefusal> {
    let matches_digest = |digest: &str| digest.eq_ignore_ascii_case(image_sha256);
    let match_index =
        |index: &ReleaseIndex| match_generation(index, current.target, current.id, matches_digest);
    let matched = match match_index(&current.index) {
        GenerationMatch::One(matched) => matched,
        GenerationMatch::None => {
            let Some(matched) = history_match(current.root, &current.generation, match_index)
            else {
                current.current_asset()?;
                return Err(DigestMismatch);
            };
            matched
        }
        GenerationMatch::Rejected => {
            if let Ok((version, digest)) = current.current_asset() {
                if matches_digest(digest) && !policy_admits(policy, version) {
                    return Err(BelowFloor);
                }
            }
            return Err(DigestMismatch);
        }
    };
    if matched.component != current.id {
        return Err(DigestMismatch);
    }
    let version = matched.version.as_ref().map(ToString::to_string);
    if !policy_admits(policy, version.as_deref()) || !current_admits(&current.index, &matched) {
        return Err(BelowFloor);
    }
    Ok(())
}

fn policy_admits(policy: &OperatorAppPolicy, version: Option<&str>) -> bool {
    #[cfg(target_os = "linux")]
    return cortexkit_release_index::linux::meets_linux_release_floor(version, &policy.linux_floor);
    #[cfg(windows)]
    return crate::operator_apps::meets_release_floor(version, policy.release_floor());
}

fn read_current(_policy: &OperatorAppPolicy, root: &Path) -> Result<VerifiedPair, ImageRefusal> {
    crate::forwarding::assert_forwarding_unlocked("a kept release index pair read");
    #[cfg(all(test, target_os = "linux"))]
    if let Some(key) = &_policy.release_index_test_key {
        // The default-feature unit fixtures inject a key without changing the
        // process environment. The raw Linux wrapper uses the portable reader.
        use cortexkit_release_index::{linux, verify_and_parse_with_key};
        let pair = linux::read_kept_pair(root).map_err(|error| map_read_error(error.into()))?;
        let generation = kept::current_generation(root).map_err(map_read_error)?;
        let index = verify_and_parse_with_key(&pair.bytes, &pair.signature, key)
            .map_err(|_| IndexSignatureInvalid)?;
        return Ok(VerifiedPair {
            generation,
            bytes: pair.bytes,
            signature: pair.signature,
            index,
        });
    }
    kept::read_kept_pair(root).map_err(map_read_error)
}

fn map_read_error(error: ReadError) -> ImageRefusal {
    match error {
        ReadError::Settled(SettledError::CurrentAbsent | SettledError::IncompleteGeneration) => {
            IndexMissing
        }
        ReadError::Transient(error) if error.kind() == io::ErrorKind::NotFound => IndexMissing,
        _ => IndexSignatureInvalid,
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests;
