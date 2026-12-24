//! With settings approval on, the service refuses some earlier versions. An
//! undo asks before it touches anything, so that it never ends with a module
//! that the service won't start.

use std::path::Path;

use subc_control::stopped_codes as codes;
use subc_daemon::{config_gate::refused_after_restore, cortexkit_modules::display_name};

use super::{floors, placement, Snapshot};
use crate::setup::{
    needs_approval::{approved_store_at, why},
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
    let Some(body) = approved_store_at(&store).map_err(|_| UNREADABLE)? else {
        return Ok(());
    };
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
    // The version before may be one of ours that no kept list names any more. If
    // the module went back once already, that is the reason a person can use.
    let went_back = body
        .releases
        .modules
        .get(module)
        .is_some_and(|releases| releases.admitted.is_some() && releases.previous.is_none());
    let why = match reason.code.as_str() {
        code if code == codes::OLDER_VERSION || (code == codes::NEEDS_APPROVAL && went_back) => {
            "Settings approval is on, so CortexKit can go back only to the version that the last update replaced.".into()
        }
        code => why(code, "that version").unwrap_or_else(|| reason.message.clone()),
    };
    Err(format!(
        "Nothing was changed. {name} wouldn't start with the earlier version. {why}"
    ))
}
