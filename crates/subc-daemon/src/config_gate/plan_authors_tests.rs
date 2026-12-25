use super::*;
use serde_json::json;
use subc_config::{raw_digest, ApplyKind, Changeset, InputVector, Plan, RecordedValue};
use subc_protocol::session::{ConfigEditBy, ConfigEditNote};

const APPROVED: &[u8] = b"approved";
const NOW: &[u8] = b"now";

fn view(changes: usize) -> ConfigPlanView {
    let mut changeset = Changeset::new();
    changeset.fields = (0..changes)
        .map(|index| {
            FieldChange::new(
                "a",
                format!("/setting_{index}"),
                RecordedValue::new(json!(1)),
                RecordedValue::new(json!(2)),
                ApplyKind::Live,
            )
        })
        .collect();
    ConfigPlanView::new(Plan::new(
        1,
        1,
        "example",
        InputVector::default(),
        changeset,
    ))
    .unwrap()
}

/// Files `/0`, `/1` and so on, and the files of each change.
fn changed(files: usize, rows: &[&[usize]]) -> ChangedFiles {
    ChangedFiles {
        files: (0..files)
            .map(|index| ChangedFile {
                path: format!("/{index}").into(),
                approved: Some(raw_digest(APPROVED)),
                now: Some(raw_digest(NOW)),
            })
            .collect(),
        rows: rows.iter().map(|row| row.to_vec()).collect(),
        service_file: None,
    }
}

fn note(notes: &mut EditNotes, file: usize, agent: &str, description: &str) {
    let mut note = ConfigEditNote::new(
        format!("/{file}"),
        Some(raw_digest(APPROVED)),
        Some(raw_digest(NOW)),
        ConfigEditBy::Command,
    );
    note.agent_id = Some(agent.into());
    note.description = Some(description.into());
    notes.record(note);
}

fn members(view: &ConfigPlanView) -> serde_json::Value {
    let names: Vec<_> = view.authors.iter().map(|author| &author.agent_id).collect();
    json!([names, view.field_authors, view.service_file_authors])
}

#[test]
fn plan_authors_are_exactly_those_that_a_row_names() {
    let mut notes = EditNotes::default();
    let mut view = view(4);
    let mut files = changed(4, &[&[1], &[], &[1, 2], &[3]]);
    files.service_file = Some(3);
    files.name_authors(&notes, &mut view);
    assert_eq!(members(&view), json!([[], [], null]), "nothing is known");

    // A change of layout, for example: no change of the plan is in this file.
    note(&mut notes, 0, "of no change", "");
    files.name_authors(&notes, &mut view);
    assert_eq!(members(&view), json!([[], [], null]));

    note(&mut notes, 1, "one", "");
    note(&mut notes, 2, "two", "");
    files.name_authors(&notes, &mut view);
    assert_eq!(
        members(&view),
        json!([
            ["one", "two"],
            [{"authors":[0]}, {"others":true}, {"authors":[0,1]}, {"others":true}],
            null
        ])
    );
}

#[test]
fn plan_authors_of_a_card_leave_out_those_of_the_services_file() {
    let mut notes = EditNotes::default();
    let mut view = view(1);
    let mut files = changed(2, &[&[0]]);
    files.service_file = Some(1);
    note(&mut notes, 1, "service", "");
    note(&mut notes, 0, "one", "");
    files.name_authors(&notes, &mut view);
    assert_eq!(
        members(&view),
        json!([["one", "service"], [{"authors":[0]}], {"authors":[1]}])
    );
    let (authors, rows) = card_authors(&view);
    assert_eq!(authors, view.authors[..1]);
    assert_eq!(rows, view.field_authors);
}

#[test]
fn plan_authors_too_large_for_a_card_are_left_out_together() {
    let mut notes = EditNotes::default();
    let mut view = view(1);
    let files = changed(1, &[&[0]]);
    for index in 0..60 {
        note(&mut notes, 0, &format!("agent {index}"), &"é".repeat(300));
    }
    files.name_authors(&notes, &mut view);
    assert_eq!(view.authors.len(), 60);
    assert!(encoded_len(&view.authors) > CARD_ROWS_LIMIT);
    assert!(encoded_len(&view.field_authors) < CARD_ROWS_LIMIT);
    assert_eq!(card_authors(&view), (vec![], vec![]));
}

#[test]
fn plan_authors_come_from_the_file_that_a_change_is_in() {
    let field = |old: Layer, new: Layer| {
        let mut field = view(1).plan.changeset.fields.remove(0);
        (field.old_source, field.new_source) = (old, new);
        field.project_id = Some("A".into());
        changed_layers(&field).collect::<Vec<_>>()
    };
    assert_eq!(field(Layer::Default, Layer::User), [Layer::User]);
    // The workspace says it now. That the user file says it, too, is as before.
    assert_eq!(field(Layer::User, Layer::Workspace), [Layer::Workspace]);
    // It doesn't say it any more, and the user's value may be new as well.
    assert_eq!(
        field(Layer::Workspace, Layer::User),
        [Layer::User, Layer::Workspace]
    );
    let place = Place {
        module: "a".into(),
        layer: Layer::Workspace,
        readers: Some(["A".to_owned()].into()),
    };
    let mut change = view(1).plan.changeset.fields.remove(0);
    assert!(!place.holds(&change, Layer::Workspace));
    change.project_id = Some("B".into());
    assert!(!place.holds(&change, Layer::Workspace));
    change.project_id = Some("A".into());
    assert!(place.holds(&change, Layer::Workspace));
    assert!(!place.holds(&change, Layer::User));
}
