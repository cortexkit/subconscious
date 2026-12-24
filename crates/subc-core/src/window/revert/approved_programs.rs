//! With settings approval on, the service refuses some earlier versions. An
//! undo asks before it touches anything, so that it never ends with a module
//! that the service won't start.

use std::path::Path;

use subc_control::stopped_codes as codes;
use subc_daemon::{
    config_gate::refused_after_restore, config_store::StoreBody, cortexkit_modules::display_name,
};

use super::{floors, placement, Snapshot};
use crate::setup::{
    owner_control,
    runtime::{self, RuntimePlatform},
};
use crate::window::{journal::paths, update::UpdateMetadata};

pub(super) fn check(
    root: &Path,
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
    platform: RuntimePlatform,
) -> Result<(), String> {
    const UNREADABLE: &str =
        "Nothing was changed. Can't read the approved settings to check which versions they allow";
    let store = runtime::runtime_paths(platform, &root.join("bin"), root).config_store_root;
    let Some(body) = owner_control::read_store_body(&store).map_err(|_| UNREADABLE)? else {
        return Ok(());
    };
    if body.get("stamped").and_then(serde_json::Value::as_bool) != Some(true) {
        return Ok(());
    }
    let body: StoreBody = serde_json::from_value(body).map_err(|_| UNREADABLE)?;
    let refused = refused_after_restore(&body, &root.join("release-index"), |program| {
        // Undo runs newest to oldest, so the first step that still applies
        // names the file that lies there in the end.
        snapshot
            .steps
            .iter()
            .enumerate()
            .filter(|(i, entry)| !entry.undone && floors::applies(metadata, i + 1))
            .filter_map(|(i, entry)| {
                let (_, prior, _) = placement::placement(&entry.step)?;
                let target = paths::canonical(&entry.step.target).ok()?;
                let saved = placement::saved(dir, i + 1);
                let copy = if paths::same_path(program, &target) {
                    saved
                } else {
                    // The program lies inside an app bundle that is saved whole.
                    saved.join(program.strip_prefix(&target).ok()?)
                };
                prior.digest.is_some().then_some(copy)
            })
            .next()
    });
    let Some((module, reason)) = refused.first() else {
        return Ok(());
    };
    let name = display_name(module).unwrap_or(module);
    let why = match reason.code.as_str() {
        codes::OLDER_VERSION => {
            "Settings approval is on, so CortexKit can go back only to the version that the last update replaced."
        }
        codes::WITHDRAWN_VERSION => "CortexKit withdrew that version.",
        codes::RELEASE_LIST_MISSING => {
            "Settings approval is on, and this computer has no current list of CortexKit releases to check that version with."
        }
        _ => {
            "Settings approval is on, and that version isn't a CortexKit release this computer can check."
        }
    };
    Err(format!(
        "Nothing was changed. {name} wouldn't start with the earlier version. {why}"
    ))
}
