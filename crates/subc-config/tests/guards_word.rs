use serde_json::{json, Value};
use subc_config::{RefusalCode, Schema};

fn declaration(properties: Value) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "x-ck-layers": ["user", "project"],
        "x-ck-apply": "live",
        "unevaluatedProperties": false,
        "properties": properties
    })
}

fn leaf(kind: &str, default: Value) -> Value {
    json!({"type": kind, "description": "Demo", "default": default})
}

fn with(mut node: Value, words: Value) -> Value {
    for (word, value) in words.as_object().unwrap() {
        node[word] = value.clone();
    }
    node
}

fn ordinary(node: Value) -> Value {
    with(node, json!({"x-ck-guards": false}))
}

fn group(properties: Value) -> Value {
    json!({"type": "object", "unevaluatedProperties": false, "properties": properties})
}

fn refused_at(properties: Value, path: &str) {
    let input = declaration(properties);
    let error = Schema::new(input.clone()).expect_err("must be refused");
    assert_eq!(error.code, RefusalCode::SchemaInvalid, "{input}");
    assert_eq!(error.path, path, "{input}");
}

/// Every setting for which `false` can't be true, and `true` in the same place.
#[test]
fn a_setting_that_guards_something_by_its_own_words_cant_be_called_ordinary() {
    let level = json!({"locked": {"value": 9, "line": "More"}});
    for node in [
        with(
            leaf("integer", json!(0)),
            json!({"x-ck-bound": "raise_only"}),
        ),
        with(
            leaf("integer", json!(0)),
            json!({"x-ck-bound": "raise_only", "x-ck-safety": level}),
        ),
        json!({"type": "object", "description": "Key", "x-ck-kind": "credential_ref",
            "x-ck-required": false}),
        with(leaf("string", json!("")), json!({"x-ck-kind": "path"})),
        with(
            leaf("string", json!("")),
            json!({"x-ck-kind": "path", "x-ck-path": "folder"}),
        ),
        with(
            leaf("string", json!("https://example.com")),
            json!({"format": "uri"}),
        ),
        with(
            leaf("string", json!("localhost")),
            json!({"format": "hostname"}),
        ),
        // Anything can be inside, and the service doesn't look.
        json!({"description": "Any", "default": {}, "x-ck-kind": "json",
            "x-ck-layers": ["user"]}),
        json!({"type": "array", "description": "Folders", "default": [],
            "items": with(leaf("string", json!("")), json!({"x-ck-kind": "path"}))}),
        json!({"type": "array", "description": "Accounts", "default": [], "items": group(json!({
            "key": {"type": "object", "description": "Key", "x-ck-kind": "credential_ref",
                "x-ck-required": false}
        }))}),
    ] {
        refused_at(json!({"setting": ordinary(node.clone())}), "/setting");
        for allowed in [node.clone(), with(node, json!({"x-ck-guards": true}))] {
            Schema::new(declaration(json!({"setting": allowed.clone()})))
                .unwrap_or_else(|error| panic!("{allowed}: {error:?}"));
        }
    }
}

#[test]
fn the_word_belongs_to_one_setting_and_is_true_or_false() {
    for value in [json!("false"), json!(0), json!(null)] {
        refused_at(
            json!({"setting": with(leaf("integer", json!(0)), json!({"x-ck-guards": value}))}),
            "/setting",
        );
    }
    let entries = json!({"type": "object", "unevaluatedProperties": false,
        "patternProperties": {"^[a-z]+$": leaf("integer", json!(0))}});
    let variant = |mode: &str| {
        with(
            group(json!({"mode": with(leaf("string", json!(mode)), json!({"const": mode}))})),
            json!({"required": ["mode"]}),
        )
    };
    let variants = json!({"oneOf": [variant("a"), variant("b")]});
    let mut in_a_variant = variants.clone();
    in_a_variant["oneOf"][0]["x-ck-guards"] = json!(false);
    for value in [false, true] {
        let word = json!({"x-ck-guards": value});
        refused_at(
            json!({"setting": with(group(json!({})), word.clone())}),
            "/setting",
        );
        refused_at(
            json!({"setting": with(entries.clone(), word.clone())}),
            "/setting",
        );
        refused_at(
            json!({"setting": with(variants.clone(), word.clone())}),
            "/setting",
        );
        refused_at(
            json!({"setting": {"type": "array", "description": "List", "default": [],
                "items": with(leaf("string", json!("")), word)}}),
            "/setting/*",
        );
    }
    refused_at(json!({"setting": in_a_variant}), "/setting");
}

#[test]
fn a_setting_that_another_one_falls_back_to_is_only_as_ordinary_as_that_one() {
    let source = ordinary(leaf("integer", json!(5)));
    let mut heir = json!({"type": "integer", "description": "Own", "x-ck-required": false,
        "x-ck-inherits": "/shared"});
    refused_at(
        json!({"shared": source.clone(), "own": heir.clone()}),
        "/shared",
    );
    heir["x-ck-guards"] = json!(false);
    Schema::new(declaration(json!({"shared": source, "own": heir}))).unwrap();
}

fn demo() -> Schema {
    Schema::new(declaration(json!({
        "color": ordinary(leaf("string", json!("blue"))),
        "asks": with(leaf("boolean", json!(true)), json!({"x-ck-guards": true})),
        "limit": with(leaf("integer", json!(5)), json!({"x-ck-bound": "lower_only"})),
        "plain": leaf("integer", json!(1)),
        "page": group(json!({
            "size": ordinary(leaf("integer", json!(10))),
            "wide": ordinary(leaf("boolean", json!(false)))
        })),
        "mixed": group(json!({
            "note": ordinary(leaf("string", json!(""))),
            "reach": leaf("integer", json!(1))
        })),
        "labels": {"type": "object", "unevaluatedProperties": false,
            "patternProperties": {"^[a-z]+$": with(
                json!({"type": "string", "description": "Label", "x-ck-required": false}),
                json!({"x-ck-guards": false}))}}
    })))
    .unwrap()
}

#[test]
fn settings_without_classification_are_named_by_their_place() {
    assert_eq!(
        demo().settings_without_classification(),
        ["/mixed/reach", "/plain"]
    );
    let variant = |mode: &str, reach: Value| {
        with(
            group(json!({
                "mode": ordinary(with(leaf("string", json!(mode)), json!({"const": mode}))),
                "reach": reach
            })),
            json!({"required": ["mode"]}),
        )
    };
    let reach = leaf("integer", json!(1));
    let one_branch = Schema::new(declaration(json!({"policy": {"oneOf": [
        variant("a", ordinary(reach.clone())), variant("b", reach)
    ]}})))
    .unwrap();
    assert_eq!(
        one_branch.settings_without_classification(),
        ["/policy/reach"]
    );
    assert!(!one_branch.is_ordinary("/policy/reach"));
    assert!(one_branch.is_ordinary("/policy/mode"));
}

#[test]
fn a_place_is_ordinary_when_everything_below_it_is() {
    let schema = demo();
    for path in [
        "/color",
        "/page",
        "/page/size",
        "/labels/team",
        "/mixed/note",
    ] {
        assert!(schema.is_ordinary(path), "{path}");
    }
    for path in [
        "",
        "/",
        "/asks",
        "/limit",
        "/plain",
        "/mixed",
        "/labels/9",
        "/unknown",
        "color",
    ] {
        assert!(!schema.is_ordinary(path), "{path}");
    }
}

#[test]
fn ordinary_changes_leave_only_what_a_person_has_to_look_at() {
    let schema = demo();
    let before = json!({"color": "blue", "limit": 5, "mixed": {"reach": 1}, "labels": {"a": "x"}});
    for (after, left) in [
        (
            json!({"color": "red", "limit": 5, "mixed": {"reach": 1}, "labels": {"a": "x"}}),
            before.clone(),
        ),
        // Added, removed and emptied.
        (
            json!({"limit": 5, "mixed": {"reach": 1, "note": "n"}, "labels": {"b": "y"},
                "page": {"size": 3}}),
            before.clone(),
        ),
        (
            json!({"color": "red", "limit": 4, "mixed": {"reach": 1}, "labels": {"a": "x"}}),
            json!({"color": "blue", "limit": 4, "mixed": {"reach": 1}, "labels": {"a": "x"}}),
        ),
        (
            json!({"color": "red", "limit": 5, "mixed": {"reach": 2, "note": "n"}, "labels": {"a": "x"}}),
            json!({"color": "blue", "limit": 5, "mixed": {"reach": 2}, "labels": {"a": "x"}}),
        ),
        // Nothing declares this, so it stays visible.
        (
            json!({"color": "blue", "limit": 5, "mixed": {"reach": 1}, "labels": {"a": "x"}, "new": 1}),
            json!({"color": "blue", "limit": 5, "mixed": {"reach": 1}, "labels": {"a": "x"}, "new": 1}),
        ),
    ] {
        assert_eq!(
            schema.without_ordinary_changes(&before, &after),
            left,
            "{after}"
        );
    }
    // A group that is only there because of an ordinary setting.
    assert_eq!(
        schema.without_ordinary_changes(&json!({}), &json!({"mixed": {"note": "n"}})),
        json!({})
    );
}
