use std::cmp::Reverse;
use std::collections::HashSet;
use std::io;
use std::path::Path;

use super::{current_at, is_generation_name, open_root, platform, read_generation_at, ReadError};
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
    prune_with(root, installed_sha256, verify_and_parse)
}

fn prune_with(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
    mut verify: impl FnMut(&[u8], &str) -> Result<ReleaseIndex, VerifyError>,
) -> Result<(), ReadError> {
    prune_with_reader(root, installed_sha256, |dir, name| {
        read_generation_at(dir, name, &mut verify).map(|pair| pair.index)
    })
}

fn prune_with_reader(
    root: &Path,
    installed_sha256: Option<&HashSet<String>>,
    mut read: impl FnMut(&platform::Directory, &Path) -> Result<ReleaseIndex, ReadError>,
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
            Ok(index) => {
                let pinned = index
                    .components
                    .values()
                    .flat_map(|component| component.assets.values())
                    .flat_map(|assets| assets.values())
                    .filter_map(|asset| asset.executable_sha256.as_ref())
                    .any(|digest| installed_sha256.contains(digest));
                verified.push((Reverse(index.generated_at_ms), name, pinned));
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
