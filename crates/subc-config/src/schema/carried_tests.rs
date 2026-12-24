use super::*;
use crate::{LayerValue, ValidationContext};
use serde_json::json;

fn schema(properties: Value) -> Schema {
    Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user", "project"], "x-ck-apply": "live",
        "properties": properties
    }))
    .unwrap()
}

fn number(default: Option<i64>, maximum: i64) -> Value {
    let mut setting = json!({"type": "integer", "description": "A number", "maximum": maximum});
    match default {
        Some(default) => setting["default"] = json!(default),
        None => setting["x-ck-required"] = json!(false),
    }
    setting
}

fn effective(schema: &Schema, user: Value) -> Value {
    schema
        .review_tuple(
            &[LayerValue::new(Layer::User, user)],
            &ValidationContext::new("demo", None),
        )
        .unwrap()
        .effective
}

fn servers(timeout: i64) -> Value {
    json!({"type": "object", "unevaluatedProperties": false, "description": "Servers",
        "patternProperties": {"^[a-z]+$": {"type": "object", "unevaluatedProperties": false,
            "description": "A server", "properties": {
                "url": {"type": "string", "description": "Address", "x-ck-required": true},
                "timeout": number(Some(timeout), 1000)}}}})
}

/// A built-in value from before stays in force wherever the schema applies it,
/// also inside the entries of a map.
#[test]
fn built_in_values_from_before_stay_in_force() {
    let old = schema(json!({"limit": number(Some(60), 100), "servers": servers(5)}));
    let new = schema(json!({"limit": number(Some(30), 100), "servers": servers(9)}));
    let user = json!({"servers": {"one": {"url": "x"}}});
    let before = effective(&old, user.clone());
    assert_ne!(effective(&new, user.clone()), before);

    let changes = new.changes_since(&old);
    assert!(changes.added.is_empty());
    let mut carried = CarriedSettings::default();
    for change in changes.built_in {
        assert_ne!(change.before, change.after);
        carried.built_in.insert(change.place, change.before);
    }
    let kept = new.carrying(&carried).unwrap();
    assert_eq!(effective(&kept, user), before);
    // The kept value is what the next update compares with.
    assert!(
        schema(json!({"limit": number(Some(60), 100), "servers": servers(5)}))
            .changes_since(&kept)
            .built_in
            .is_empty()
    );
    let places = kept.setting_places(&before);
    assert_eq!(places["/limit"], "/properties/limit");
    assert_eq!(
        places["/servers/one/timeout"],
        "/properties/servers/patternProperties/^[a-z]+$/properties/timeout"
    );
    assert_eq!(setting_path("/properties/limit").as_deref(), Some("/limit"));
    assert_eq!(setting_path(&places["/servers/one/timeout"]), None);
}

#[test]
fn a_built_in_value_that_isnt_valid_any_more_is_refused_by_its_place() {
    let new = schema(json!({"limit": number(Some(5), 10)}));
    let mut carried = CarriedSettings::default();
    carried
        .built_in
        .insert("/properties/limit".into(), Some(json!(60)));
    assert_eq!(
        new.carrying(&carried).unwrap_err().path,
        "/properties/limit"
    );
}

/// New settings are named one by one, also in a new group. A setting that had
/// no built-in value before isn't new.
#[test]
fn new_settings_are_told_apart_from_changed_ones() {
    let old = schema(json!({"limit": number(None, 100)}));
    let new = schema(json!({
        "limit": number(Some(3), 100),
        "group": {"type": "object", "unevaluatedProperties": false, "description": "Group",
            "properties": {"a": number(Some(1), 9), "b/c": number(None, 9)}},
        "servers": servers(5),
    }));
    let changes = new.changes_since(&old);
    let mut added = changes.added.clone();
    added.sort();
    assert_eq!(
        added,
        [
            "/properties/group/properties/a",
            "/properties/group/properties/b~1c",
            "/properties/servers"
        ]
    );
    assert_eq!(changes.built_in.len(), 1);
    assert_eq!(changes.built_in[0].before, None);
    let mut carried = CarriedSettings::default();
    carried.built_in.insert("/properties/limit".into(), None);
    let kept = new.carrying(&carried).unwrap();
    assert!(effective(&kept, json!({})).get("limit").is_none());
    assert_eq!(
        kept.setting_places(&json!({}))["/group/b~1c"],
        "/properties/group/properties/b~1c"
    );
}

/// Only the exact line that was there at the update is left out, and only in
/// the file it was in.
#[test]
fn an_ignored_line_is_left_out_and_another_value_there_is_checked() {
    let new = schema(json!({"limit": number(Some(5), 10)}));
    let mut carried = CarriedSettings::default();
    carried
        .ignored
        .push(IgnoredSetting::exact(Layer::User, "/limit", &json!(500)).unwrap());
    carried
        .ignored
        .push(IgnoredSetting::removed(Layer::User, "/old"));
    let group = json!({"a": 1, "b": 2});
    for (path, value) in [("/group/a", &group["a"]), ("/group", &group)] {
        carried
            .ignored
            .push(IgnoredSetting::exact(Layer::User, path, value).unwrap());
    }
    let new = new.carrying(&carried).unwrap();
    assert_eq!(
        effective(&new, json!({"limit": 500, "old": 1, "group": group})),
        json!({"limit": 5})
    );
    assert_eq!(effective(&new, json!({"limit": 7})), json!({"limit": 7}));
    let context = ValidationContext::new("demo", Some("p".into()));
    for (layer, value) in [
        (Layer::User, json!({"limit": 501})),
        (Layer::Project, json!({"limit": 500})),
        (Layer::User, json!({"other": 1})),
    ] {
        new.review_tuple(&[LayerValue::new(layer, value)], &context)
            .unwrap_err();
    }
    let stored = serde_json::to_string(&carried).unwrap();
    assert_eq!(
        serde_json::from_str::<CarriedSettings>(&stored).unwrap(),
        carried
    );
}
