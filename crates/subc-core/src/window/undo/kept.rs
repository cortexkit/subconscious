//! What a complete undo leaves on the disk.

use std::{collections::BTreeSet, path::Path};

use crate::{
    setup::{path_for_people, Component},
    window::{
        journal::{self, durable, Action, Snapshot},
        update::{ChangeAction, UpdateMetadata},
    },
};

/// Tidy the folder of an update after its complete undo. The copies in `saved/`
/// are back in their places, so nobody needs them any more, and they can be
/// hundreds of megabytes. What the undo moved to `aside/` stays: it can be the
/// only copy of what the newer version has saved. Returns the sentence about it.
///
/// Where a file can't be deleted, for example because it's open on Windows, the
/// next clean-up takes it.
pub(in crate::window) fn tidy(
    dir: &Path,
    snapshot: &Snapshot,
    metadata: Option<&UpdateMetadata>,
) -> Option<String> {
    if let Err(error) = durable::remove_artifact(&dir.join("saved")) {
        tracing::debug!(%error, "the copies of an undone update stay for the next clean-up");
    }
    let aside = dir.join("aside");
    let entries = journal::entries(&aside).ok()?;
    let mut names = BTreeSet::new();
    for entry in &entries {
        let name = entry.file_name().and_then(|name| name.to_str());
        if let Some(module) = name.and_then(|name| owner_of_data(name, snapshot, metadata)) {
            names.insert(Component::module_display_name(module).unwrap_or(module));
        }
    }
    let what = match names.into_iter().collect::<Vec<_>>().as_slice() {
        [] if entries.is_empty() => return None,
        [] => "Files of the newer version are".to_owned(),
        [one] => format!("What the newer version of {one} saved is"),
        [first @ .., last] => format!(
            "What the newer versions of {} and {last} saved is",
            first.join(", ")
        ),
    };
    Some(format!(
        "{what} still in this folder. Delete it when you don't need it any more: {}",
        path_for_people(&aside)
    ))
}

/// The module whose database lies in the folder `name` of `aside`. The name is
/// the number of a step of the undo, or of a change of the update after a prefix.
fn owner_of_data<'a>(
    name: &str,
    snapshot: &'a Snapshot,
    metadata: Option<&'a UpdateMetadata>,
) -> Option<&'a str> {
    let at = |number: &str| number.parse::<usize>().ok()?.checked_sub(1);
    let Some((_, number)) = name.split_once('-') else {
        let step = &snapshot.steps.get(at(name)?)?.step;
        return matches!(step.action, Action::Store { .. })
            .then_some(step.module.as_deref())
            .flatten();
    };
    match &metadata?.changes.get(at(number)?)?.action {
        ChangeAction::Snapshot { module, .. } | ChangeAction::AbsentStore { module, .. } => {
            Some(module)
        }
        _ => None,
    }
}
