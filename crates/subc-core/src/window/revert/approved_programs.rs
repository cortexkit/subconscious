//! With settings protection on, the service refuses some earlier versions. An
//! undo asks before it touches anything, so that it never ends with a module
//! that the service won't start.

use std::path::Path;

use subc_control::stopped_codes as codes;
use subc_daemon::{config_gate::refused_after_restore, cortexkit_modules::display_name};

use super::{floors, placement, Action, Snapshot};
use crate::setup::{
    self,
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
        // The approval can name a module's program by its link in `bin/` or by
        // its place in an app. The update can have moved it from one to the other.
        let launch = setup::launch_path(program);
        // Undo runs newest to oldest, so the first step that still applies
        // names the file that lies there in the end.
        snapshot
            .steps
            .iter()
            .enumerate()
            .filter(|(i, entry)| !entry.undone && floors::applies(metadata, i + 1))
            .filter_map(|(i, entry)| {
                let (_, prior, _) = placement::placement(&entry.step)?;
                if !matches!(entry.step.action, Action::File { .. }) {
                    if let Some(inside) =
                        setup::module_app_program(&entry.step.target, &placement::saved(dir, i + 1))
                    {
                        let same = paths::same_path(
                            &launch,
                            &setup::launch_path(&entry.step.target.join(&inside)),
                        );
                        return (same && prior.digest.is_some())
                            .then(|| placement::saved(dir, i + 1).join(inside));
                    }
                }
                let target = if paths::same_path(&launch, &entry.step.target) {
                    program.to_owned()
                } else {
                    paths::canonical(&entry.step.target).ok()?
                };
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
    let releases = body.releases.modules.get(module);
    let went_back = releases
        .is_some_and(|releases| releases.admitted.is_some() && releases.previous.is_none());
    // Protection went on after this update, often as its last step. So the
    // service never saw which version the update replaced.
    let on_since_then = releases
        .is_none_or(|releases| releases.admitted.is_none() && releases.previous.is_none());
    let why = match reason.code.as_str() {
        code if on_since_then && matches!(code, codes::OLDER_VERSION | codes::NEEDS_APPROVAL) => {
            "Settings protection went on after this update, so CortexKit doesn't let the earlier version start. To go back, run ck config protect off and then ck upgrade --undo again.".into()
        }
        code if code == codes::OLDER_VERSION || (code == codes::NEEDS_APPROVAL && went_back) => {
            "Settings protection is on, so CortexKit can go back only to the version that the last update replaced.".into()
        }
        code => why(code, "that version").unwrap_or_else(|| reason.message.clone()),
    };
    Err(format!(
        "Nothing was changed. {name} wouldn't start with the earlier version. {why}"
    ))
}
