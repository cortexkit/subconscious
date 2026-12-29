//! Undoing an update of CortexKit's own programs without stopping the service.
//!
//! An undo that also puts back databases, settings or a module's program stops
//! the service first. The launchd policy alone can change on disk while the
//! loaded job keeps running.

use std::{collections::BTreeSet, path::Path};

use super::{floors, placement, Action, Snapshot, System};
use crate::{
    setup::{
        digest_file,
        in_place::{self, Asked, Ended},
        menu_lifecycle, presentation,
        runtime::{self, RuntimePaths},
        Component,
    },
    window::{
        journal::paths,
        update::{ChangeAction, ChangeState, UpdateMetadata},
    },
};

/// The earlier service program that an undo puts back.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Earlier {
    pub(super) sha256: String,
    /// The programs of the service's own release that come back with it.
    programs: BTreeSet<String>,
}

pub(super) const NOT_CONFIRMED: &str =
    "Nothing was changed, because nobody confirmed that it's you.";
pub(super) const NOT_CONFIRMED_LATER: &str = "The previous files are back, but the service still runs the newer version, because nobody confirmed that it's you. Run ck upgrade --undo again to finish.";
pub(super) const UNKNOWN: &str = "The previous files are back, but the service didn't say which version it runs now, and nothing was started beside it. Run ck upgrade --undo again; it finds out and finishes.";

/// The service program that comes back, if the undo in `dir` puts back nothing
/// but programs of the service's own release. `service` is its startup path.
pub(super) fn earlier(
    root: &Path,
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
    service: &Path,
    launch_agent: Option<&RuntimePaths>,
) -> Option<Earlier> {
    let metadata = metadata.filter(|metadata| metadata.finished_ms.is_some())?;
    let root = paths::canonical(root).ok()?;
    let service = paths::canonical(service).unwrap_or_else(|_| service.to_owned());
    let names = in_place::own_programs();
    let mut programs = BTreeSet::new();
    // Whether this file may change under a running service.
    let mut allowed = |path: &Path| {
        let path = paths::canonical(path).unwrap_or_else(|_| path.to_owned());
        let bundle = path.extension().is_some_and(|extension| extension == "app");
        if service.starts_with(&path) || menu_lifecycle::program_at_removal(&path, bundle).is_some()
        {
            return true;
        }
        let Ok(inside) = path.strip_prefix(&root) else {
            return false;
        };
        if inside.starts_with(Path::new("licenses").join(Component::Core.label())) {
            return true;
        }
        let name = inside.file_name().and_then(|name| name.to_str());
        let folder = inside.parent().and_then(Path::to_str);
        match (folder, name) {
            (Some("bin" | "cmd"), Some(name))
                if matches!(name, "ck" | "ckni") || names.contains(&name) =>
            {
                programs.insert(name.to_owned());
                true
            }
            _ => false,
        }
    };
    for change in &metadata.changes {
        if change.state != ChangeState::Done {
            continue;
        }
        let fits = match &change.action {
            // Steps of the journal follow below, and with them the program of
            // every module that the update restarted.
            ChangeAction::Journal { .. }
            | ChangeAction::Restart { .. }
            | ChangeAction::Inventory { .. }
            | ChangeAction::ReleaseIndex { .. } => true,
            ChangeAction::AbsentFile { path, .. } | ChangeAction::Symlink { path, .. } => {
                allowed(path)
            }
            ChangeAction::Snapshot { .. } | ChangeAction::AbsentStore { .. } => false,
        };
        if !fits {
            return None;
        }
    }
    let mut sha256 = None;
    for (i, entry) in snapshot.steps.iter().enumerate() {
        if !floors::applies(Some(metadata), i + 1) {
            continue;
        }
        if matches!(entry.step.action, Action::Activation { .. }) {
            continue;
        }
        let (_, prior, _) = placement::placement(&entry.step)?;
        if launch_agent.is_some_and(|paths| launch_policy_only(dir, i + 1, &entry.step, paths)) {
            continue;
        }
        if !allowed(&entry.step.target) {
            return None;
        }
        let target = paths::canonical(&entry.step.target).ok()?;
        // Undo runs newest to oldest, so the oldest copy is there in the end.
        if sha256.is_none() && prior.digest.is_some() {
            if let Ok(inside) = service.strip_prefix(&target) {
                let mut copy = placement::saved(dir, i + 1);
                if !inside.as_os_str().is_empty() {
                    copy.push(inside);
                }
                sha256 = Some(digest_file(&copy).ok()?);
            }
        }
    }
    Some(Earlier {
        sha256: sha256?,
        programs,
    })
}

fn launch_policy_only(
    dir: &Path,
    index: usize,
    step: &super::journal::Step,
    runtime_paths: &RuntimePaths,
) -> bool {
    use sha2::{Digest, Sha256};

    let Action::File {
        before: Some(before),
        after: Some(after),
        ..
    } = &step.action
    else {
        return false;
    };
    if !paths::same_path(&runtime_paths.definition, &step.target) {
        return false;
    }
    let Ok(saved) = std::fs::read_to_string(placement::saved(dir, index)) else {
        return false;
    };
    let Ok((old, new)) = runtime::macos_process_type_templates(runtime_paths, &saved) else {
        return false;
    };
    let other = if saved == old {
        &new
    } else if saved == new {
        &old
    } else {
        return false;
    };
    let digest = |text: &str| format!("{:x}", Sha256::digest(text));
    *before == digest(&saved) && *after == digest(other)
}

impl System<'_> {
    /// Whether the running service can hand over to `earlier`.
    pub(super) fn takes_back(&self, earlier: &Earlier) -> bool {
        let mut service = self.in_place.borrow_mut();
        let Some(service) = service.as_deref_mut() else {
            return false;
        };
        match in_place::why_not_back(service, &earlier.sha256) {
            Ok(None) => true,
            Ok(Some(why)) | Err(why) => {
                presentation::log(format!("the service will be restarted: {why}"));
                false
            }
        }
    }

    /// Whether the running service is `earlier` already. `None` when none that
    /// can say so answers.
    pub(super) fn runs_already(&self, earlier: &Earlier) -> Option<bool> {
        let mut service = self.in_place.borrow_mut();
        let running = service.as_deref_mut()?.running()?;
        Some(running.executable_sha256 == earlier.sha256)
    }

    pub(super) fn ask_in_place(&self, earlier: &Earlier) -> Asked {
        match self.in_place.borrow_mut().as_deref_mut() {
            Some(service) => in_place::prepare(service, &earlier.sha256),
            None => Asked::NotPossible,
        }
    }

    pub(super) fn hand_back(&self, earlier: &Earlier, approved: in_place::Approved) -> Ended {
        let connection = self.windows.connection.as_deref();
        match self.in_place.borrow_mut().as_deref_mut() {
            Some(service) => in_place::hand_back(service, approved, connection, &earlier.programs),
            None => Ended::Restart,
        }
    }
}
