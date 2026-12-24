use super::*;
use serde_json::json;
use subc_config::{ApplyKind, Changeset, InputVector, Layer, Plan, RecordedValue};
use subc_control::config::{ConfigFieldDirection, FieldDirection};

fn view(count: usize, value: &str) -> ConfigPlanView {
    let mut changeset = Changeset::new();
    changeset.fields = (0..count)
        .map(|index| {
            let mut field = FieldChange::new(
                "prefrontal",
                format!("/search/rerank/candidates_{index:03}"),
                RecordedValue::new(json!(value)),
                RecordedValue::new(json!(80)),
                ApplyKind::Live,
            );
            field.new_source = Layer::User;
            field
        })
        .collect();
    let plan = Plan::new(7, 3, "example", InputVector::default(), changeset);
    let mut view = ConfigPlanView::new(plan).unwrap();
    let fields = &view.plan.changeset.fields;
    let changes: Vec<_> = fields
        .iter()
        .map(|field| ChangedSetting {
            field,
            module_name: "Agent Coordination",
            before: None,
            after: None,
        })
        .collect();
    view.field_texts = field_texts(&changes);
    view.field_directions = fields
        .iter()
        .map(|field| ConfigFieldDirection::new(field, FieldDirection::Loosens))
        .collect();
    view
}

#[test]
fn plan_texts_of_a_card_match_the_changes_by_position() {
    let view = view(3, "50");
    let request = consent_request(&view).unwrap();
    assert_eq!(request.field_texts, view.field_texts);
    assert_eq!(
        serde_json::to_value(&request.field_directions).unwrap(),
        serde_json::to_value(&view.field_directions).unwrap()
    );
    // Neither list changes what the person approves.
    assert_eq!(request.plan_digest, view.digest);
    assert!(request.is_consistent());

    let mut short = view.clone();
    short.field_texts.pop();
    short.field_directions.pop();
    let request = consent_request(&short).unwrap();
    assert!(
        request.field_texts.is_empty(),
        "a part of the list misleads"
    );
    assert!(request.field_directions.is_empty());
}

#[test]
fn plan_texts_of_a_full_card_fit_and_long_ones_are_left_out() {
    let full = view(64, "50");
    let request = consent_request(&full).unwrap();
    assert_eq!(request.field_texts.len(), 64);
    println!(
        "64 fields: plan {} bytes, field_texts {} bytes, field_directions {} bytes",
        encoded_len(&full.plan),
        encoded_len(&full.field_texts),
        encoded_len(&full.field_directions),
    );
    let long = view(64, &"é".repeat(80));
    assert!(encoded_len(&long.field_texts) > CARD_ROWS_LIMIT);
    let request = consent_request(&long).unwrap();
    assert!(request.field_texts.is_empty());
    assert_eq!(request.field_directions.len(), 64);
}

#[test]
fn plan_texts_never_make_a_plan_too_large_to_deliver() {
    let hundreds = view(500, "50");
    let mut plain = hundreds.clone();
    let texts = std::mem::take(&mut plain.field_texts);
    assert_eq!(texts_that_fit(&plain, texts.clone()), texts);

    plain.plan.changeset.fields[0].old = RecordedValue::new(json!("x".repeat(3 << 20)));
    assert!(encoded_len(&plain) < 4 << 20, "the plan alone still fits");
    assert!(texts_that_fit(&plain, texts).is_empty());
}
