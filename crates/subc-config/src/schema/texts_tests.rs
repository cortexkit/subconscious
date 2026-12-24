use super::*;
use crate::{ApplyKind, Layer};
use serde_json::json;

fn schema(properties: Value) -> Schema {
    Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user"], "x-ck-apply": "live",
        "properties": properties
    }))
    .unwrap()
}

fn leaf(mut node: Value) -> Value {
    let node = node.as_object_mut().unwrap();
    node.insert("description".into(), json!("An example"));
    node.insert("x-ck-required".into(), json!(false));
    Value::Object(node.clone())
}

fn change(path: &str, old: Value, new: Value) -> FieldChange {
    let mut field = FieldChange::new(
        "demo",
        path,
        RecordedValue::new(old),
        RecordedValue::new(new),
        ApplyKind::Live,
    );
    field.old_source = Layer::User;
    field
}

fn texts(schema: &Schema, effective: &Value, fields: &[FieldChange]) -> Vec<ConfigFieldText> {
    let view = Some(SettingView { schema, effective });
    let changes: Vec<_> = fields
        .iter()
        .map(|field| ChangedSetting {
            field,
            module_name: "Example",
            before: view,
            after: view,
        })
        .collect();
    field_texts(&changes)
}

fn titles(schema: &Schema, effective: &Value, paths: &[&str]) -> Vec<String> {
    let fields: Vec<_> = paths
        .iter()
        .map(|path| change(path, json!(1), json!(2)))
        .collect();
    texts(schema, effective, &fields)
        .into_iter()
        .map(|row| row.title)
        .collect()
}

fn assert_texts(node: Value, cases: &[(Value, &str)]) {
    for (value, expected) in cases {
        assert_eq!(value_text(&node, value), *expected, "{value} of {node}");
    }
}

#[test]
fn texts_say_on_off_and_not_set() {
    assert_texts(
        json!({"type": "boolean"}),
        &[
            (json!(true), "On"),
            (json!(false), "Off"),
            (Value::Null, "not set"),
        ],
    );
}

#[test]
fn texts_show_durations_of_every_unit_without_rounding() {
    let duration = |unit: &str| json!({"type":"number","x-ck-kind":"duration","x-ck-unit":unit});
    assert_texts(
        duration("ms"),
        &[
            (json!(500), "500 ms"),
            (json!(1.5), "1.5 ms"),
            (json!(1500), "1.5 s"),
            (json!(90_001), "1 min 30.001 s"),
            (json!(600_000), "10 min"),
            (json!(0), "0 ms"),
        ],
    );
    assert_texts(
        duration("s"),
        &[
            (json!(45), "45 s"),
            (json!(1800), "30 min"),
            (json!(8100), "2 h 15 min"),
            (json!(0.1), "100 ms"),
        ],
    );
    assert_texts(
        duration("min"),
        &[(json!(30), "30 min"), (json!(135), "2 h 15 min")],
    );
    assert_texts(
        duration("h"),
        &[
            (json!(0.5), "30 min"),
            (json!(24), "1 day"),
            (json!(24.0), "1 day"),
            (json!(-2), "-2 h"),
        ],
    );
    assert_texts(duration("d"), &[(json!(2), "2 days"), (json!(0), "0 days")]);
    // A string has its own units, and a number without one is only a number.
    assert_texts(
        json!({"type": "string", "x-ck-kind": "duration"}),
        &[
            (json!("5s"), "5 s"),
            (json!("1h30m"), "1 h 30 min"),
            (json!("250ms"), "250 ms"),
            (json!("1 fortnight"), "1 fortnight"),
            (json!("12"), "12"),
        ],
    );
    assert_texts(
        json!({"type": "integer", "x-ck-kind": "duration"}),
        &[(json!(30), "30")],
    );
}

#[test]
fn texts_show_bytes_of_every_unit_without_rounding() {
    let bytes = |unit: &str| json!({"type":"number","x-ck-kind":"bytes","x-ck-unit":unit});
    assert_texts(
        bytes("bytes"),
        &[
            (json!(4_294_967_296_u64), "4 GB"),
            (json!(4_294_967_297_u64), "4294967297 bytes"),
            (json!(1024), "1 KB"),
            (json!(1), "1 byte"),
            (json!(0), "0 bytes"),
        ],
    );
    assert_texts(bytes("KiB"), &[(json!(512), "512 KB")]);
    assert_texts(
        bytes("MiB"),
        &[
            (json!(1536), "1.5 GB"),
            (json!(1500), "1500 MB"),
            (json!(0.3), "0.3 MB"),
        ],
    );
    assert_texts(bytes("GiB"), &[(json!(4), "4 GB"), (json!(2048), "2 TB")]);
    assert_texts(
        json!({"type": "integer", "x-ck-kind": "bytes"}),
        &[(json!(2048), "2 KB")],
    );
}

#[test]
fn texts_show_percent_and_plain_numbers() {
    assert_texts(
        json!({"type": "number", "x-ck-kind": "percent"}),
        &[
            (json!(80), "80 %"),
            (json!(80.0), "80 %"),
            (json!(2.5), "2.5 %"),
        ],
    );
    assert_texts(
        json!({"type": "number"}),
        &[(json!(50), "50"), (json!(0.25), "0.25"), (json!(-3), "-3")],
    );
}

#[test]
fn texts_show_the_title_of_a_choice() {
    assert_texts(
        json!({"type": "string", "oneOf": [
            {"const": "no_prompt", "title": "Apply without asking"},
            {"const": "ask", "title": " \n "}
        ]}),
        &[
            (json!("no_prompt"), "Apply without asking"),
            (json!("ask"), "ask"),
            (json!("other"), "other"),
        ],
    );
    assert_texts(
        json!({"type": "string", "enum": ["fast", "slow"]}),
        &[(json!("fast"), "fast")],
    );
}

#[test]
fn texts_say_simple_schedules_and_show_the_line_of_others() {
    assert_texts(
        json!({"type": "string", "x-ck-kind": "schedule"}),
        &[
            (json!(""), "Off"),
            (json!("  "), "Off"),
            (json!("0 3 * * *"), "Every day at 03:00"),
            (json!("30 14 * * 0"), "Every Sunday at 14:30"),
            (json!("30 14 * * 7"), "Every Sunday at 14:30"),
            (json!("5 9 * * 1-5"), "Monday to Friday at 09:05"),
            (json!("* * * * *"), "Every minute"),
            (json!("*/15 * * * *"), "Every 15 minutes"),
            (json!("*/7 * * * *"), "*/7 * * * *"),
            (json!("0 * * * *"), "Every hour"),
            (json!("0 */6 * * *"), "Every 6 hours"),
            (json!("0 */5 * * *"), "0 */5 * * *"),
            (json!("15 */6 * * *"), "15 */6 * * *"),
            (json!("0 3 1 * *"), "0 3 1 * *"),
            (json!("0 3 * 2 *"), "0 3 * 2 *"),
            (json!("0 99 * * *"), "0 99 * * *"),
        ],
    );
}

#[test]
fn texts_show_strings_of_every_other_kind_and_cut_them_after_80_characters() {
    for kind in ["path", "model_ref", "project_ref"] {
        assert_texts(
            json!({"type": "string", "x-ck-kind": kind}),
            &[(json!("/home/example/a"), "/home/example/a")],
        );
    }
    let long = |count| json!("é".repeat(count));
    assert_texts(
        json!({"type": "string"}),
        &[
            (json!("as it is"), "as it is"),
            (json!(""), "empty"),
            (long(80), &"é".repeat(80)),
            (long(81), &format!("{}…", "é".repeat(80))),
            (long(500), &format!("{}…", "é".repeat(80))),
        ],
    );
}

#[test]
fn texts_count_the_entries_of_maps_free_json_and_lists_of_objects() {
    let cases = [
        (json!([{"a": 1}, {"a": 2}]), "2 entries"),
        (json!([["a"]]), "1 entry"),
        (json!([]), "no entries"),
        (json!({"a": 1, "b": 2}), "2 entries"),
    ];
    assert_texts(json!({"type": "array"}), &cases);
    assert_texts(json!({"x-ck-kind": "json"}), &cases);
    assert_texts(Value::Null, &cases);
    assert_texts(
        json!({"x-ck-kind": "json"}),
        &[(json!([1, 2]), "2 entries")],
    );
}

#[test]
fn texts_name_the_entries_of_a_list_as_far_as_they_fit() {
    let site = |n: usize| format!("site-{n:02}.example");
    let sites = |count: usize| json!((0..count).map(site).collect::<Vec<_>>());
    assert_texts(
        json!({"type": "array", "items": {"type": "string"}}),
        &[
            (json!(["b.example", "a.example"]), "b.example, a.example"),
            (json!(["one"]), "one"),
            (
                sites(6),
                "site-00.example, site-01.example, site-02.example, site-03.example and 2 more",
            ),
            // A single entry can be cut, like any other text.
            (
                json!(["x".repeat(90), "y"]),
                &format!("{}… and 1 more", "x".repeat(79)),
            ),
            (json!(["two\nlines\u{202e}"]), "two lines?"),
            // These would read like other entries than the list has.
            (json!(["a.example, b.example"]), "1 entry"),
            (json!(["a.example and 2 more"]), "1 entry"),
            (json!(["", "a"]), "2 entries"),
        ],
    );
    let choices = json!({"oneOf": [{"const": "low", "title": "Little"}, {"const": "high"}]});
    assert_texts(
        json!({"type": "array", "items": choices}),
        &[(json!(["low", "high"]), "Little, high")],
    );
    let minutes = json!({"type": "integer", "x-ck-kind": "duration", "x-ck-unit": "min"});
    assert_texts(
        json!({"type": "array", "items": minutes}),
        &[(json!([30, 90]), "30 min, 1 h 30 min")],
    );
    let hidden = json!({"type": "string", "writeOnly": true});
    assert_texts(
        json!({"type": "array", "items": hidden}),
        &[(json!(["hush"]), "1 entry")],
    );
}

#[test]
fn texts_never_show_a_secret_in_either_direction_or_inside_a_map() {
    let key = leaf(json!({"type": "object", "x-ck-kind": "credential_ref", "title": "Key"}));
    let schema = schema(json!({
        "key": key,
        "plain": leaf(json!({"type": "string"})),
        "accounts": {
            "type": "object", "unevaluatedProperties": false,
            "patternProperties": {"^.+$": {
                "type": "object", "unevaluatedProperties": false,
                "properties": {"key": key}
            }}
        }
    }));
    let reference = json!({"vault_ref": "example/hush"});
    let redacted = RecordedValue::redacted(&reference).unwrap();
    let hidden = |path: &str| {
        let mut set = change(path, Value::Null, Value::Null);
        set.new = redacted.clone();
        let mut removed = change(path, Value::Null, Value::Null);
        removed.old = redacted.clone();
        [set, removed]
    };
    let mut fields = Vec::new();
    fields.extend(hidden("/key"));
    fields.extend(hidden("/accounts/main/key"));
    // Not even a value that reached the row by mistake.
    fields.push(change("/key", json!("hush"), reference.clone()));
    fields.push(change("/accounts/main/key", json!("hush"), json!(["hush"])));
    // A reference is a key also where the schema doesn't say so.
    fields.push(change("/plain", reference.clone(), json!("open")));
    let rows = texts(&schema, &json!({"accounts": {"main": {}}}), &fields);
    let read: Vec<_> = rows
        .iter()
        .map(|row| (row.from.as_str(), row.to.as_str()))
        .collect();
    let key = "a saved key";
    assert_eq!(
        read,
        [
            ("not set", key),
            (key, "not set"),
            ("not set", key),
            (key, "not set"),
            (key, key),
            (key, key),
            (key, "open"),
        ]
    );
    assert!(!serde_json::to_string(&rows).unwrap().contains("hush"));
    for mark in [json!({"writeOnly": true}), json!({"format": "password"})] {
        assert_eq!(value_text(&mark, &json!("hush")), key);
    }
}

#[test]
fn texts_hide_both_values_when_only_one_version_marks_the_setting_as_a_key() {
    let plain = schema(json!({"key": leaf(json!({"type": "string"}))}));
    let marked = schema(json!({
        "key": leaf(json!({"type": "object", "x-ck-kind": "credential_ref"}))
    }));
    let effective = json!({});
    let view = |schema| {
        Some(SettingView {
            schema,
            effective: &effective,
        })
    };
    // The value that a version without the mark wrote down is a key all the same.
    for (before, after) in [(&plain, &marked), (&marked, &plain)] {
        let rows = field_texts(&[ChangedSetting {
            field: &change("/key", json!("hush"), json!("hush, too")),
            module_name: "Example",
            before: view(before),
            after: view(after),
        }]);
        assert_eq!(rows[0].from, "a saved key");
        assert_eq!(rows[0].to, "a saved key");
    }
}

fn names_schema() -> Schema {
    let limit = leaf(json!({"type": "integer", "title": "Limit"}));
    let enabled = leaf(json!({"type": "boolean", "title": "Enabled"}));
    let group = |title: Option<&str>, properties: Value| {
        let mut group =
            json!({"type":"object","unevaluatedProperties":false,"properties":properties});
        if let Some(title) = title {
            group["title"] = json!(title);
        }
        group
    };
    let map = |entry: &Value| json!({"type":"object","unevaluatedProperties":false,"patternProperties":{"^.+$":entry}});
    let untitled = leaf(json!({"type": "integer"}));
    let mut titled_map = map(&untitled);
    titled_map["title"] = json!("Budgets");
    schema(json!({
        "search": group(Some("Search"), json!({
            "enabled": enabled,
            "rerank_candidates": untitled,
            "rerank": group(None, json!({"candidates": untitled}))
        })),
        "voice": group(Some("Voice"), json!({"enabled": enabled})),
        "a": group(Some("Same"), json!({"b_c": limit, "b": group(Some("Same"), json!({"c": limit}))})),
        "limits": map(&limit),
        "budgets": titled_map,
        "accounts": map(&group(None, json!({
            "url": leaf(json!({"type": "string", "title": "API address"})),
            "daily_cap": untitled
        }))),
        "count": untitled
    }))
}

#[test]
fn texts_name_a_setting_by_its_title_or_the_last_part_of_its_path() {
    let values = json!({"limits": {"Fable": 1}, "budgets": {"a/b": 1}, "accounts": {"main": {}}});
    for (path, name) in [
        ("/voice/enabled", "Enabled"),
        ("/search/rerank_candidates", "rerank candidates"),
        ("/search/rerank/candidates", "rerank candidates"),
        ("/count", "count"),
        ("/limits/Fable", "Fable's limit"),
        ("/budgets/a~1b", "Budgets: a/b"),
        ("/accounts/main/url", "main's API address"),
        ("/accounts/main/daily_cap", "main's daily cap"),
        ("/unknown/new_part", "new part"),
        ("/unknown", "unknown"),
        ("", "all settings"),
    ] {
        assert_eq!(titles(&names_schema(), &values, &[path]), [name], "{path}");
    }
}

#[test]
fn texts_put_the_section_before_titles_that_read_the_same() {
    let schema = names_schema();
    assert_eq!(
        titles(
            &schema,
            &json!({}),
            &["/search/enabled", "/voice/enabled", "/count"]
        ),
        ["Search: Enabled", "Voice: Enabled", "count"]
    );
    // Rows of one setting for several projects keep the short name.
    assert_eq!(
        titles(&schema, &json!({}), &["/voice/enabled", "/voice/enabled"]),
        ["Enabled", "Enabled"]
    );
    // Neither the titles nor the words of the paths differ here.
    assert_eq!(
        titles(&schema, &json!({}), &["/a/b_c", "/a/b/c"]),
        ["/a/b_c", "/a/b/c"]
    );
}

#[test]
fn texts_find_a_setting_that_only_the_former_schema_has() {
    let before = schema(json!({
        "wait": leaf(json!({"type":"integer","title":"Waiting time","x-ck-kind":"duration","x-ck-unit":"s"}))
    }));
    let after = schema(json!({}));
    let rows = field_texts(&[ChangedSetting {
        field: &change("/wait", json!(60), Value::Null),
        module_name: "",
        before: Some(SettingView {
            schema: &before,
            effective: &json!({"wait": 60}),
        }),
        after: Some(SettingView {
            schema: &after,
            effective: &json!({}),
        }),
    }]);
    assert_eq!(rows[0].title, "Waiting time");
    assert_eq!(rows[0].from, "1 min");
    assert_eq!(rows[0].module_name, "demo", "the id stands in for a name");
}

#[test]
fn texts_are_one_short_line_whatever_titles_and_values_hold() {
    let hostile = "Up\u{202e}\u{200b}\u{7}\ndate\u{2028}now\u{2066}";
    let schema = schema(json!({
        "a": leaf(json!({"type": "string", "title": hostile})),
        "b": leaf(json!({"type": "string", "title": "T".repeat(5000)})),
        "blank": leaf(json!({"type": "string", "title": " \t "})),
        "choice": leaf(json!({"type":"string","title":"Choice","enum":["x\ty"]})),
        "maps": {"type":"object","unevaluatedProperties":false,"patternProperties":{
            "^(?s).+$": leaf(json!({"type":"string","title":"Limit"}))
        }}
    }));
    let entry = format!("/maps/\u{202e}{}", "k".repeat(5000));
    let mut fields: Vec<_> = ["/a", "/b", "/blank", "/choice", &entry]
        .iter()
        .map(|path| change(path, json!(hostile), json!("v\n".repeat(5000))))
        .collect();
    fields[3].old = RecordedValue::new(json!("x\ty"));
    let view = Some(SettingView {
        schema: &schema,
        effective: &json!({}),
    });
    let rows = field_texts(
        &fields
            .iter()
            .map(|field| ChangedSetting {
                field,
                module_name: hostile,
                before: view,
                after: view,
            })
            .collect::<Vec<_>>(),
    );
    for row in &rows {
        for text in [&row.module_name, &row.title, &row.from, &row.to] {
            assert!(text.chars().count() <= 120, "{text}");
            assert!(!text.chars().any(safety_line_forbidden), "{text:?}");
            assert!(!text.is_empty());
        }
    }
    assert_eq!(rows[0].title, "Up??? date now?");
    assert_eq!(rows[0].from, "Up??? date now?");
    assert_eq!(rows[2].title, "blank");
    assert_eq!(rows[3].from, "x y");
    // A long entry name leaves room for what the setting is.
    assert!(rows[4].title.ends_with("…'s limit"), "{}", rows[4].title);
}
