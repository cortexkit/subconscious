//! Sentences send a person to Alfonso only where it is.

use crate::setup::{data_directory, desktop::Place};

/// Whether Alfonso is on this computer now. Where nobody can tell, it says no: the
/// terminal's way also works with Alfonso.
pub fn alfonso_is_installed() -> bool {
    data_directory()
        .and_then(|data| Place::installed_at(&data.join("installer-manifest.json")))
        .is_ok_and(|place| place.app.is_file())
}
