use serde_json::{json, Value};
use subc_config::{RefusalCode, Schema};

fn declaration(setting: Value) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "x-ck-layers": ["user", "project"],
        "x-ck-apply": "live",
        "unevaluatedProperties": false,
        "properties": {"setting": setting}
    })
}

fn number() -> Value {
    json!({
        "type": "integer", "description": "Threshold", "default": 0,
        "minimum": 0, "x-ck-bound": "raise_only"
    })
}

fn cell(value: Value) -> Value {
    json!({"value": value, "line": "The level sets this threshold"})
}

fn mark(mut field: Value, levels: Value) -> Value {
    field["x-ck-safety"] = levels;
    field
}

fn array(items: Value) -> Value {
    json!({
        "type": "array", "description": "Allowed choices", "default": [],
        "x-ck-bound": "subset_only", "items": items
    })
}

fn assert_refusal(input: Value, path: &str) {
    let error = Schema::new(input.clone()).unwrap_err();
    assert_eq!(error.code, RefusalCode::SchemaInvalid, "{input}");
    assert_eq!(error.path, path, "{input}");
}

fn refuse(field: Value) {
    assert_refusal(declaration(field), "/setting");
}

#[test]
fn safety_hint_accepts_partial_equal_and_ordered_levels_and_keeps_the_mark() {
    let levels = json!({
        "open": {"value": 0, "line": "界".repeat(80)},
        "careful": cell(json!(2)),
        "locked": cell(json!(2))
    });
    let schema = Schema::new(declaration(mark(number(), levels.clone()))).unwrap();
    assert_eq!(
        schema.normalized()["properties"]["setting"]["x-ck-safety"],
        levels
    );
}

#[test]
fn safety_hint_accepts_scalar_type_lists_and_titled_one_of() {
    let typed = json!({
        "type": ["string", "boolean"], "description": "Choice", "default": "ask",
        "enum": [false, "ask"], "x-ck-bound": "raise_only", "x-ck-ordering": [false, "ask"]
    });
    let titled = json!({
        "type": "string", "description": "Choice", "default": "ask",
        "oneOf": [{"const": "allow", "title": "Allow"}, {"const": "ask", "title": "Ask"}],
        "x-ck-bound": "raise_only", "x-ck-ordering": ["allow", "ask"]
    });
    for (field, open) in [(typed, json!(false)), (titled, json!("allow"))] {
        let levels = json!({"open": cell(open), "locked": cell(json!("ask"))});
        Schema::new(declaration(mark(field, levels))).unwrap();
    }
}

#[test]
fn safety_hint_accepts_scalar_arrays_after_resolving_local_refs() {
    let levels = json!({
        "open": cell(json!(["a", "b", "c"])),
        "balanced": cell(json!(["c", "a"])),
        "careful": cell(json!(["a", "c"])),
        "locked": cell(json!([]))
    });
    let mut input = declaration(mark(json!({"$ref": "#/$defs/choices"}), levels.clone()));
    input["$defs"] = json!({
        "choices": array(json!({"$ref": "#/$defs/item"})),
        "item": {"type": "string", "description": "Choice", "default": "a"}
    });
    let schema = Schema::new(input).unwrap();
    assert_eq!(
        schema.normalized()["properties"]["setting"]["x-ck-safety"],
        levels
    );
}

#[test]
fn safety_hint_requires_bound_and_user_layer() {
    let levels = json!({"open": cell(json!(0))});
    let mut field = number();
    field.as_object_mut().unwrap().remove("x-ck-bound");
    refuse(mark(field, levels.clone()));

    let mut field = number();
    field["x-ck-layers"] = json!(["project"]);
    refuse(mark(field, levels.clone()));

    let mut input = declaration(mark(number(), levels));
    input["x-ck-layers"] = json!(["project"]);
    assert_refusal(input, "/setting");
}

#[test]
fn safety_hint_requires_exact_nonempty_shape() {
    for levels in [
        json!([]),
        json!({}),
        json!({"Open": cell(json!(0))}),
        json!({"open": cell(json!(0)), "other": cell(json!(0))}),
        json!({"open": 0}),
        json!({"open": {"value": 0}}),
        json!({"open": {"line": "Text", "other": 0}}),
        json!({"open": {"value": 0, "line": "Text", "other": 0}}),
    ] {
        refuse(mark(number(), levels));
    }
}

#[test]
fn safety_hint_refuses_values_outside_the_setting_schema() {
    for value in [json!(-1), json!("1"), json!(null)] {
        refuse(mark(number(), json!({"open": cell(value)})));
    }
    let items = json!({"type": "string", "description": "Choice", "default": "a", "enum": ["a"]});
    refuse(mark(array(items), json!({"open": cell(json!(["b"]))})));
}

#[test]
fn safety_hint_requires_a_short_plain_line() {
    for line in [
        json!(false),
        json!(""),
        json!("界".repeat(81)),
        json!("one\ntwo"),
        json!("one\u{200b}two"),
    ] {
        refuse(mark(number(), json!({"open": {"value": 0, "line": line}})));
    }
}

#[test]
fn safety_hint_refuses_loosening_even_across_omitted_levels() {
    let ordered = json!({
        "type": "string", "description": "Policy", "default": "allow",
        "enum": ["allow", "ask"], "x-ck-bound": "raise_only", "x-ck-ordering": ["allow", "ask"]
    });
    let boolean = json!({
        "type": "boolean", "description": "Policy", "default": true,
        "x-ck-bound": "lower_only", "x-ck-ordering": [false, true]
    });
    let items = json!({"type": "string", "description": "Choice", "default": "a"});
    for (field, earlier, later) in [
        (ordered, json!("ask"), json!("allow")),
        (boolean, json!(false), json!(true)),
        (number(), json!(2), json!(1)),
        (array(items), json!(["a"]), json!(["b"])),
    ] {
        refuse(mark(
            field.clone(),
            json!({"balanced": cell(earlier.clone()), "careful": cell(later.clone())}),
        ));
        refuse(mark(
            field,
            json!({"open": cell(earlier), "locked": cell(later)}),
        ));
    }
}

#[test]
fn safety_hint_refuses_non_scalar_settings_including_tagged_unions() {
    let group = json!({
        "type": "object", "unevaluatedProperties": false,
        "x-ck-bound": "raise_only", "enum": ["a", "b"], "x-ck-ordering": ["a", "b"]
    });
    refuse(mark(group, json!({"open": cell(json!({}))})));

    let branch = |tag| {
        json!({
            "type": "object", "unevaluatedProperties": false, "required": ["tag"],
            "properties": {"tag": {"type": "string", "description": "Variant", "const": tag, "default": tag}}
        })
    };
    let union = json!({"oneOf": [branch("a"), branch("b")], "x-ck-bound": "raise_only"});
    Schema::new(declaration(union.clone())).unwrap();
    refuse(mark(union, json!({"open": cell(json!({"tag": "a"}))})));
}

#[test]
fn safety_hint_refuses_nullable_types_and_non_scalar_literals() {
    for (keyword, constraint) in [
        ("type", json!(["integer", "null"])),
        ("enum", json!([0, null])),
        ("enum", json!([0, {}])),
        ("enum", json!([0, []])),
    ] {
        let mut field = number();
        field[keyword] = constraint;
        refuse(mark(field, json!({"open": cell(json!(0))})));
    }
    let mut field = number();
    field.as_object_mut().unwrap().remove("type");
    field["enum"] = json!([0, null]);
    refuse(mark(field, json!({"open": cell(json!(0))})));
}

#[test]
fn safety_hint_keeps_existing_type_requirement_for_scalar_leaves() {
    let mut field = number();
    field.as_object_mut().unwrap().remove("type");
    field["enum"] = json!([0, 1]);
    field["x-ck-ordering"] = json!([0, 1]);
    let unmarked = Schema::new(declaration(field.clone())).unwrap_err();
    let marked =
        Schema::new(declaration(mark(field, json!({"open": cell(json!(0))})))).unwrap_err();
    assert_eq!(unmarked.code, RefusalCode::SchemaInvalid);
    assert_eq!(unmarked.path, "/setting");
    assert_eq!(marked, unmarked);
}

#[test]
fn safety_hint_refuses_arrays_whose_items_can_be_non_scalar() {
    for items in [
        json!({"type": "object", "unevaluatedProperties": false}),
        array(json!({"type": "boolean", "description": "Choice", "default": false})),
        json!({"type": "string", "description": "Choice", "default": "a", "enum": ["a", null]}),
        json!({"type": "string", "description": "Choice", "x-ck-kind": "credential_ref"}),
    ] {
        let field = array(items);
        Schema::new(declaration(field.clone())).unwrap();
        refuse(mark(field, json!({"open": cell(json!([]))})));
    }

    for items in [
        json!({}),
        json!(true),
        json!({"type": ["string", "null"], "description": "Choice", "default": "a"}),
    ] {
        let field = mark(array(items), json!({"open": cell(json!([]))}));
        assert_refusal(declaration(field), "/setting/*");
    }
}

#[test]
fn safety_hint_requires_items_and_refuses_prefix_items() {
    let mut field = array(json!({"type": "string", "description": "Choice", "default": "a"}));
    field["prefixItems"] = json!([{ "type": "string" }]);
    refuse(mark(field.clone(), json!({"open": cell(json!([]))})));

    let object = field.as_object_mut().unwrap();
    object.remove("prefixItems");
    object.remove("items");
    refuse(mark(field, json!({"open": cell(json!([]))})));
}

#[test]
fn safety_hint_refuses_kind_annotations() {
    let credential = json!({
        "type": "boolean", "description": "Secret", "x-ck-kind": "credential_ref",
        "x-ck-bound": "lower_only", "x-ck-ordering": [false, true]
    });
    Schema::new(declaration(credential.clone())).unwrap();
    refuse(mark(
        credential,
        json!({"open": cell(json!({"vault_ref": "token"}))}),
    ));

    for kind in ["json", "duration"] {
        let mut field = number();
        field["x-ck-kind"] = json!(kind);
        Schema::new(declaration(field.clone())).unwrap();
        refuse(mark(field, json!({"open": cell(json!(0))})));
    }
}

#[test]
fn safety_hint_refuses_hidden_settings_and_descendants_of_hidden_groups() {
    let mut field = mark(number(), json!({"open": cell(json!(0))}));
    field["x-ck-hidden"] = json!(true);
    refuse(field.clone());

    field.as_object_mut().unwrap().remove("x-ck-hidden");
    let group = json!({
        "type": "object", "unevaluatedProperties": false, "x-ck-hidden": true,
        "properties": {"nested": {
            "type": "object", "unevaluatedProperties": false, "properties": {"leaf": field}
        }}
    });
    let mut input = declaration(json!({"$ref": "#/$defs/group"}));
    input["$defs"] = json!({"group": group});
    assert_refusal(input, "/setting/nested/leaf");
}

#[test]
fn safety_hint_refuses_non_setting_locations() {
    let levels = json!({"open": cell(json!(0))});
    assert_refusal(mark(declaration(number()), levels.clone()), "");
    assert_refusal(
        declaration(array(mark(number(), levels.clone()))),
        "/setting/items",
    );
    assert_refusal(
        declaration(json!({
            "type": "object", "unevaluatedProperties": false,
            "patternProperties": {"^key$": mark(number(), levels)}
        })),
        "/setting/patternProperties/^key$",
    );
}
