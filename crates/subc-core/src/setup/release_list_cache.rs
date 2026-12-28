//! The signed release list that the last update check read, so that the review
//! of an update can answer at once.
//!
//! The file is in `ck`'s cache folder, which other programs of this account can
//! change. So a list from it counts only with a valid signature, and only if it
//! isn't older than the list that this installation has accepted already.

use std::{fs, path::Path, time::Duration};

use serde::{Deserialize, Serialize};

use super::{
    file_modes, kept_app,
    release_index::{self, SignedIndex},
    update_cache::UpdateCache,
};

/// For how long the review answers from the last check.
pub(super) const FRESH: Duration = Duration::from_secs(10 * 60);
const NAME: &str = "release-list.json";

#[derive(Deserialize, Serialize)]
struct Stored {
    checked_at_ms: u64,
    signature: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_signature: Option<String>,
    /// The list as it was downloaded. The signature covers these bytes.
    list: String,
}

/// Keep `index` for later. Only the speed of a review depends on it, so a
/// failure goes to the log.
pub(super) fn write(cache: &UpdateCache, index: &SignedIndex, checked_at_ms: u64) {
    let Some(path) = cache.beside(NAME) else {
        return;
    };
    let Ok(list) = String::from_utf8(index.bytes.clone()) else {
        return;
    };
    let stored = Stored {
        checked_at_ms,
        signature: index.signature.clone(),
        next_signature: index.next_signature.clone(),
        list,
    };
    let written = path
        .parent()
        .ok_or_else(|| "the cache file has no folder".to_owned())
        .and_then(|folder| file_modes::ensure_owned_directory(folder, 0o700))
        .and_then(|()| serde_json::to_vec(&stored).map_err(|error| error.to_string()))
        .and_then(|bytes| file_modes::write_atomic(&path, &bytes, 0o600, 0o600));
    if let Err(error) = written {
        tracing::debug!(%error, "could not keep the release list for a later review");
    }
}

/// The last list and when it was read, if it is under ten minutes old at
/// `now_ms`. Everything that isn't right about it counts as no list.
pub(super) fn read(cache: &UpdateCache, install: &Path, now_ms: u64) -> Option<(SignedIndex, u64)> {
    let bytes = fs::read(cache.beside(NAME)?).ok()?;
    let stored: Stored = serde_json::from_slice(&bytes).ok()?;
    let age = now_ms.checked_sub(stored.checked_at_ms)?;
    if u128::from(age) >= FRESH.as_millis() {
        return None;
    }
    let index = release_index::verify_stored(
        stored.list.into_bytes(),
        stored.signature,
        stored.next_signature,
        now_ms,
    )?;
    let accepted = kept_app::current_list(install).ok();
    if accepted.is_some_and(|accepted| accepted.generated_at_ms > index.generated_at_ms) {
        return None;
    }
    Some((index, stored.checked_at_ms))
}
