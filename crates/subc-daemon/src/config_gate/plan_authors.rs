//! Who changed the settings files of a plan, as members beside the plan. All of
//! it is for display. The digest covers the plan and nothing here.

use std::path::{Path, PathBuf};

use subc_config::{FieldChange, InputState, Layer};
use subc_control::config::{ConfigAuthorRow, ConfigPlanAuthor, ConfigPlanView};

use super::{
    capture_plan::{approved_user, file_key},
    edit_notes::{EditNotes, FileBytes, Who},
    fleet::layers::user_layer,
    plan_texts::{encoded_len, CARD_ROWS_LIMIT, REPLY_WITH_TEXTS_LIMIT},
    runtime::placement::last_approved_generation,
    GateSnapshot, InputKey, PendingPlan, PlanKind,
};
use crate::config_store::{ProjectFileLayer, StoreBody};

/// The files that a plan changes, and which of them each of its changes is in.
/// It stays with the plan, because a note can arrive after the plan was made.
#[derive(Clone, Debug, Default)]
pub(super) struct ChangedFiles {
    files: Vec<ChangedFile>,
    /// Positions in `files`, one row for each change in the plan's order.
    rows: Vec<Vec<usize>>,
    /// The position of `subc.jsonc`. Its changes aren't in the plan's fields.
    service_file: Option<usize>,
}

#[derive(Clone, Debug)]
struct ChangedFile {
    path: PathBuf,
    approved: FileBytes,
    now: FileBytes,
}

/// Where a changed file applies, to find it for a change.
struct Place {
    module: String,
    layer: Layer,
    /// The projects that read it. `None` for a user file, which all read.
    readers: Option<std::collections::BTreeSet<String>>,
}

impl Place {
    fn holds(&self, field: &FieldChange, layer: Layer) -> bool {
        self.layer == layer
            && self.module == field.module_id
            && self.readers.as_ref().is_none_or(|readers| {
                field
                    .project_id
                    .as_ref()
                    .is_some_and(|project| readers.contains(project))
            })
    }
}

/// The layers that made this change: the one that the new value is from, and
/// the one above it that had a value before and has none now.
fn changed_layers(field: &FieldChange) -> impl Iterator<Item = Layer> {
    let (old, new) = (field.old_source, field.new_source);
    [Some(new), (old.rank() > new.rank()).then_some(old)]
        .into_iter()
        .flatten()
}

fn bytes_of(state: Option<&InputState>) -> FileBytes {
    match state {
        Some(InputState::Present { digest }) => Some(digest.clone()),
        _ => None,
    }
}

impl PendingPlan {
    /// What this plan changes in files. Nothing for a plan that is made of
    /// edits, or that turns protection on or off or goes back: its changes are
    /// what somebody asked for in the plan, and not what lies in a file.
    ///
    /// An input's `state` can't be compared with a note, because it covers the
    /// file's identity and time, too. So this uses the digests of the kept bytes.
    pub(super) fn find_changed_files(
        &self,
        body: &StoreBody,
        approved: &GateSnapshot,
    ) -> ChangedFiles {
        let mut changed = ChangedFiles::default();
        let Some(delivery) = self.delivery.as_ref() else {
            return changed;
        };
        if self.kind != PlanKind::Change || self.edits.is_some() {
            return changed;
        }
        let mut places = Vec::new();
        let mut add = |place: Option<Place>, path: &Path, approved: FileBytes, now: FileBytes| {
            // Saved again with the same content.
            if approved == now {
                return None;
            }
            changed.files.push(ChangedFile {
                path: path.to_owned(),
                approved,
                now,
            });
            places.push(place);
            Some(changed.files.len() - 1)
        };
        for key in &self.changed {
            let InputKey::Layer { module, path } = key else {
                continue;
            };
            let known = approved
                .inputs
                .get(key)
                .is_some_and(|input| input.state != InputState::Absent);
            let before = approved_user(body, module).filter(|_| known);
            let digest = |view: Option<&subc_protocol::config::ConfigView>| {
                user_layer(view?)
                    .filter(|layer| layer.path.as_ref() == Some(path))?
                    .digest
                    .clone()
            };
            let place = Place {
                module: module.clone(),
                layer: Layer::User,
                readers: None,
            };
            add(
                Some(place),
                Path::new(path),
                digest(before),
                digest(delivery.modules.get(module)),
            );
        }
        for file in &self.project_files {
            let crate::config_store::ProjectFileApproval::Adopt {
                target,
                observed_digest,
            } = file
            else {
                continue;
            };
            let Some(path) = target.path() else {
                continue;
            };
            let readers = self
                .project_capture
                .as_ref()
                .and_then(|capture| capture.authority.get(&target.module))
                .map(|authority| authority.readers_of(&path))
                .unwrap_or_default();
            let before = approved.inputs.get(&file_key(&target.module, &path));
            let place = Place {
                module: target.module.clone(),
                layer: match target.layer {
                    ProjectFileLayer::Workspace { .. } => Layer::Workspace,
                    ProjectFileLayer::Project { .. } => Layer::Project,
                },
                readers: Some(readers),
            };
            add(
                Some(place),
                &path,
                bytes_of(before.map(|input| &input.state)),
                observed_digest.clone(),
            );
        }
        let mut service_file = None;
        if self.changed.contains(&InputKey::Daemon) {
            let before = body
                .generations
                .get(&last_approved_generation(body))
                .and_then(|entry| entry.delivery.as_ref()?.daemon.as_ref());
            if let Some((now, path)) = delivery
                .daemon
                .as_ref()
                .and_then(|now| Some((now, now.path.as_ref()?)))
            {
                service_file = add(
                    None,
                    Path::new(path),
                    before.and_then(|before| before.digest.clone()),
                    now.digest.clone(),
                );
            }
        }
        changed.service_file = service_file;
        changed.rows = self
            .view
            .plan
            .changeset
            .fields
            .iter()
            .map(|field| {
                changed_layers(field)
                    .flat_map(|layer| {
                        places.iter().enumerate().filter(move |(_, place)| {
                            place
                                .as_ref()
                                .is_some_and(|place| place.holds(field, layer))
                        })
                    })
                    .map(|(index, _)| index)
                    .collect()
            })
            .collect();
        changed
    }
}

/// Names for the rows of a plan. An author stands in the list once, and only if
/// a row names it.
#[derive(Default)]
struct Named {
    authors: Vec<ConfigPlanAuthor>,
}

impl Named {
    /// The authors of these files together. A change that no changed file
    /// explains, such as another default of a new version, is somebody else's.
    fn row(&mut self, files: impl IntoIterator<Item = Who>) -> ConfigAuthorRow {
        let mut row = ConfigAuthorRow::default();
        let mut explained = false;
        for who in files {
            explained = true;
            row.others |= who.others;
            for author in who.authors {
                let index = self
                    .authors
                    .iter()
                    .position(|known| *known == author)
                    .unwrap_or_else(|| {
                        self.authors.push(author);
                        self.authors.len() - 1
                    });
                if !row.authors.contains(&index) {
                    row.authors.push(index);
                }
            }
        }
        row.others |= !explained;
        row
    }
}

impl ChangedFiles {
    pub(super) fn contents(&self) -> impl Iterator<Item = (PathBuf, InputState)> + '_ {
        self.files.iter().map(|file| {
            let contents = match &file.now {
                Some(digest) => InputState::Present {
                    digest: digest.clone(),
                },
                None => InputState::Absent,
            };
            (file.path.clone(), contents)
        })
    }

    pub(super) fn paths(&self) -> Vec<PathBuf> {
        self.files.iter().map(|file| file.path.clone()).collect()
    }

    /// Put the names that are known now beside the plan. The rows of the plan's
    /// fields come first in the list of authors, so that a card that can't show
    /// `subc.jsonc` has all of its authors at the start.
    pub(super) fn name_authors(&self, notes: &EditNotes, view: &mut ConfigPlanView) {
        view.authors.clear();
        view.field_authors.clear();
        view.service_file_authors = None;
        let known: Vec<_> = self
            .files
            .iter()
            .map(|file| notes.who_changed(&file.path, &file.approved, &file.now))
            .collect();
        let mut named = Named::default();
        let rows: Vec<_> = self
            .rows
            .iter()
            .map(|files| named.row(files.iter().map(|index| known[*index].clone())))
            .collect();
        let service_file = self
            .service_file
            .map(|index| named.row([known[index].clone()]))
            .filter(|row| !row.authors.is_empty());
        if named.authors.is_empty() {
            return;
        }
        let size = encoded_len(&named.authors)
            .saturating_add(encoded_len(&rows))
            .saturating_add(encoded_len(view));
        if size > REPLY_WITH_TEXTS_LIMIT {
            tracing::debug!(size, "plan is too large to say who changed its files");
            return;
        }
        view.authors = named.authors;
        view.field_authors = rows;
        view.service_file_authors = service_file;
    }
}

/// The names for a phone card: those of the plan's fields, because such a card
/// never shows a changed `subc.jsonc`. Both lists or none, since neither says
/// anything without the other.
pub(super) fn card_authors(view: &ConfigPlanView) -> (Vec<ConfigPlanAuthor>, Vec<ConfigAuthorRow>) {
    let none = (Vec::new(), Vec::new());
    let rows = &view.field_authors;
    if rows.len() != view.plan.changeset.fields.len() {
        return none;
    }
    let named = rows
        .iter()
        .flat_map(|row| &row.authors)
        .max()
        .map_or(0, |last| last + 1);
    let Some(authors) = view.authors.get(..named).filter(|named| !named.is_empty()) else {
        return none;
    };
    let size = encoded_len(authors).max(encoded_len(rows));
    if size > CARD_ROWS_LIMIT {
        tracing::debug!(size, "authors left out of the phone card");
        return none;
    }
    (authors.to_vec(), rows.clone())
}

#[cfg(test)]
#[path = "plan_authors_tests.rs"]
mod tests;
