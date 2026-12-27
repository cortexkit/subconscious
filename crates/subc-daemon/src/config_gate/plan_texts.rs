//! A plan's changed settings in words, and what of them goes on a phone card.
//! All of it is for display. The digest covers the plan and nothing here.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use subc_config::{field_texts, ChangedSetting, FieldChange, Layer, Schema, SettingView};
use subc_control::config::{ConfigFieldText, ConfigPlanView};
use subc_protocol::consent::ConsentRequest;

use super::{daemon_settings, settings_fingerprint::normalized_schema, GateError, PendingPlan};
use crate::config_store::DeliverySnapshot;

/// A checked module may lend its own words to the system question. Only the
/// labels come from the card; the prompt still checks the exact recorded values.
pub(super) fn question_labels<'a>(
    view: &'a ConfigPlanView,
    field: &FieldChange,
    titled_module: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    if titled_module != Some(field.module_id.as_str()) {
        return None;
    }
    let row = view.field_texts.iter().find(|row| {
        row.module_id == field.module_id
            && row.path == field.path
            && row.project_id == field.project_id
    })?;
    if ![&row.module_name, &row.title]
        .iter()
        .all(|label| !label.is_empty() && crate::privileged_prompt::setting_text_fits(label))
    {
        return None;
    }
    Some((&row.module_name, &row.title))
}

/// A reply of more than 4 MiB can't be delivered. The texts are an extra, so
/// they must never be what makes a plan too large to read. The rest of the
/// 4 MiB is for the frame and for other plans in the same reply.
pub(super) const REPLY_WITH_TEXTS_LIMIT: usize = 3 << 20;

/// The most that either list of display rows may add to a phone card. A
/// connected device has small limits of its own for each part of a card.
pub(super) const CARD_ROWS_LIMIT: usize = 16 << 10;

impl PendingPlan {
    /// One row for each changed setting in the plan's order, or none at all.
    /// `previous` has the settings that the plan's old values come from, and
    /// `names` the modules' names for a person.
    pub(super) fn field_texts(
        &self,
        previous: Option<&DeliverySnapshot>,
        names: &BTreeMap<String, String>,
    ) -> Vec<ConfigFieldText> {
        let Some(delivery) = self.delivery.as_ref() else {
            return Vec::new();
        };
        let fields = &self.view.plan.changeset.fields;
        let after = Declared::new(Some(delivery), fields);
        let before = Declared::new(previous, fields);
        let changes: Vec<_> = fields
            .iter()
            .map(|field| ChangedSetting {
                field,
                module_name: module_name(field, names),
                before: before.view(field),
                after: after.view(field),
            })
            .collect();
        let mut texts = field_texts(&changes);
        for (text, field) in texts.iter_mut().zip(fields) {
            if writes_unchanged_value(&self.view, field) {
                text.to = "stays as it is, also after updates".into();
            }
        }
        texts_that_fit(&self.view, texts)
    }
}

pub(super) fn writes_unchanged_value(view: &ConfigPlanView, field: &FieldChange) -> bool {
    view.level_written.is_some()
        && field.old_source == Layer::Default
        && field.new_source == Layer::User
        && field.old == field.new
}

fn texts_that_fit(view: &ConfigPlanView, texts: Vec<ConfigFieldText>) -> Vec<ConfigFieldText> {
    let size = encoded_len(&texts).saturating_add(encoded_len(view));
    if size > REPLY_WITH_TEXTS_LIMIT {
        tracing::debug!(size, "plan is too large to say its settings in words");
        return Vec::new();
    }
    texts
}

/// The service isn't a module and is in no catalog, so its settings name it. The
/// module's id stands in for a missing name.
fn module_name<'a>(field: &FieldChange, names: &'a BTreeMap<String, String>) -> &'a str {
    if field.module_id == daemon_settings::DAEMON_SETTINGS_MODULE {
        return daemon_settings::schema().normalized()["title"]
            .as_str()
            .unwrap_or_default();
    }
    names.get(&field.module_id).map_or("", String::as_str)
}

/// The settings schemas of one side of a plan, read once for each module.
struct Declared<'a> {
    delivery: Option<&'a DeliverySnapshot>,
    schemas: BTreeMap<&'a str, Schema>,
}

impl<'a> Declared<'a> {
    fn new(delivery: Option<&'a DeliverySnapshot>, fields: &'a [FieldChange]) -> Self {
        let mut schemas = BTreeMap::new();
        for module in fields.iter().map(|field| field.module_id.as_str()) {
            if schemas.contains_key(module) {
                continue;
            }
            let schema = if module == daemon_settings::DAEMON_SETTINGS_MODULE {
                Some(daemon_settings::schema().clone())
            } else {
                delivery
                    .and_then(|delivery| delivery.declarations.get(module))
                    .and_then(|declaration| normalized_schema(&declaration.schema).ok())
            };
            schemas.extend(schema.map(|schema| (module, schema)));
        }
        Self { delivery, schemas }
    }

    fn view(&self, field: &FieldChange) -> Option<SettingView<'_>> {
        let module = field.module_id.as_str();
        let view = self.delivery.and_then(|delivery| match &field.project_id {
            Some(project) => delivery.project_views.get(module)?.get(project),
            None => delivery.modules.get(module),
        });
        Some(SettingView {
            schema: self.schemas.get(module)?,
            // Without values, only settings inside a variant can't be found.
            effective: view.map_or(&Value::Null, |view| &view.effective),
        })
    }
}

/// What the phone is asked to approve, with the display rows of the plan's view.
pub(super) fn consent_request(view: &ConfigPlanView) -> Result<ConsentRequest, GateError> {
    let request = ConsentRequest::new(view.plan.clone()).map_err(GateError::invalid)?;
    let count = view.plan.changeset.fields.len();
    let (authors, author_rows) = super::plan_authors::card_authors(view);
    let directions: Vec<_> = view.field_directions.iter().map(Into::into).collect();
    Ok(request
        .with_field_directions(card_rows("field_directions", &directions, count))
        .with_field_texts(card_rows("field_texts", &view.field_texts, count))
        .with_authors(authors, author_rows))
}

const USE_NEW: &str = "Use the new settings";
const KEEP_APPROVED: &str = "Keep the approved ones";
const KEEPING_WRITES_NOTHING: &str =
    "If you keep the approved ones, the file stays as it is and its new values have no effect.";

/// Put the words for the two answers on the card of a project's own files. The
/// usual words of a surface say that a "no" puts the files back.
pub(super) fn say_what_the_answers_do(request: &mut ConsentRequest) {
    use subc_protocol::consent::{
        ConsentAnswer, ANSWER_APPROVE, ANSWER_DECLINE, NOTE_LEAVES_THE_FILE,
    };
    request.answers = vec![
        ConsentAnswer::new(ANSWER_APPROVE, USE_NEW),
        ConsentAnswer::new(ANSWER_DECLINE, KEEP_APPROVED),
    ];
    request.note = Some(KEEPING_WRITES_NOTHING.into());
    request.note_code = Some(NOTE_LEAVES_THE_FILE.into());
}

/// All rows or none: a reader matches them with the plan's changes by position,
/// and half a list would look like a complete one.
fn card_rows<T: Serialize + Clone>(member: &str, rows: &[T], count: usize) -> Vec<T> {
    let size = encoded_len(rows);
    if rows.len() != count || size > CARD_ROWS_LIMIT {
        if !rows.is_empty() {
            tracing::debug!(member, size, "left out of the phone card");
        }
        return Vec::new();
    }
    rows.to_vec()
}

pub(super) fn encoded_len<T: Serialize + ?Sized>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

#[cfg(test)]
#[path = "plan_texts_tests.rs"]
mod tests;
