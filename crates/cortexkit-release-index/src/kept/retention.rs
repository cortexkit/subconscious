use std::cmp::Reverse;
use std::collections::HashSet;
use std::io;
use std::path::Path;

use super::{
    current_at, is_generation_name, open_root, pair_digest, platform, read_generation_at,
    read_pair_at, KeptPairWithNext, ReadError, SettledError,
};
use crate::{verify_and_parse, ReleaseIndex, VerifyError};

const KEEP_NEWEST: usize = 5;

/// Prune unneeded generations after the install journal has retired, while
/// still holding the install lock. Pass `None` if the installed inventory
/// could not be read; in that case no generations are pruned. The same holds
/// when any generation cannot be read for a transient reason. An empty set
/// means the inventory was read but found no managed binary digests.
pub fn prune_generations(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
) -> Result<(), ReadError> {
    prune_generations_keeping(root, installed_sha256, &HashSet::new())
}

/// [`prune_generations`], but also keep every generation whose
/// [`pair_digest`](super::pair_digest) is in `keep_pairs`. A download that is
/// not installed yet has no installed digest that would keep its list.
pub fn prune_generations_keeping(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
    keep_pairs: &HashSet<[u8; 32]>,
) -> Result<(), ReadError> {
    prune_with(root, installed_sha256, keep_pairs, verify_and_parse)
}

/// Prune with the caller's trust policy for generations with either signature.
/// Existing pins retain their identity over the index and primary signature.
pub fn prune_generations_with(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
    keep_pairs: &HashSet<[u8; 32]>,
    mut verify: impl FnMut(&KeptPairWithNext) -> Result<ReleaseIndex, VerifyError>,
) -> Result<(), ReadError> {
    prune_with_reader(root, installed_sha256, |dir, name| {
        let pair = read_pair_at(dir, name, true)?;
        let index = verify(&pair).map_err(SettledError::Verification)?;
        let kept = !keep_pairs.is_empty()
            && keep_pairs.contains(&pair_digest(
                &pair.primary.bytes,
                pair.primary.signature.as_bytes(),
            ));
        Ok((index, kept))
    })
}

fn prune_with(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
    keep_pairs: &HashSet<[u8; 32]>,
    mut verify: impl FnMut(&[u8], &str) -> Result<ReleaseIndex, VerifyError>,
) -> Result<(), ReadError> {
    prune_with_reader(root, installed_sha256, |dir, name| {
        let pair = read_generation_at(dir, name, &mut verify)?;
        let kept = !keep_pairs.is_empty()
            && keep_pairs.contains(&pair_digest(&pair.bytes, pair.signature.as_bytes()));
        Ok((pair.index, kept))
    })
}

fn prune_with_reader(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
    mut read: impl FnMut(&platform::Directory, &Path) -> Result<(ReleaseIndex, bool), ReadError>,
) -> Result<(), ReadError> {
    let Some(installed_sha256) = installed_sha256 else {
        return Ok(());
    };
    let dir = open_root(root)?;
    let current = current_at(&dir)?;
    // The pointer and listing can spell the same entry differently on a
    // case-insensitive filesystem. Compare identities as well as exact names.
    let current_id = match platform::entry_identity(&dir, &current) {
        Ok(id) => Some(id),
        Err(ReadError::Transient(error)) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut verified = Vec::new();
    let mut remove = Vec::new();
    for name in platform::directory_names(&dir, is_generation_name)? {
        match read(&dir, &name) {
            Ok((index, kept)) => {
                let installed = index
                    .components
                    .values()
                    .flat_map(|component| component.assets.values())
                    .flat_map(|assets| assets.values())
                    .filter_map(|asset| asset.executable_sha256.as_ref())
                    .any(|digest| installed_sha256.contains(digest));
                verified.push((Reverse(index.generated_at_ms), name, kept || installed));
            }
            Err(ReadError::Settled(_)) => remove.push(name),
            // Without every generation's time and digests the ranking and pins
            // are incomplete, so remove nothing this run; the next run retries.
            Err(ReadError::Transient(_)) => return Ok(()),
        }
    }
    verified.sort_unstable();
    remove.extend(
        verified
            .into_iter()
            .skip(KEEP_NEWEST)
            .filter_map(|(_, name, pinned)| (!pinned).then_some(name)),
    );
    for name in remove {
        if name == current {
            continue;
        }
        if let Some(id) = current_id {
            // If identity cannot be checked, do not risk removing current.
            if !matches!(platform::entry_identity(&dir, &name), Ok(other) if other != id) {
                continue;
            }
        }
        platform::remove_generation(&root.join(name))?;
    }
    #[cfg(unix)]
    dir.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests;
