use serde_json::{json, Value};
use subc_config::{
    settings_coverage, Layer, LayerValue, RefusalCode, RefusalRule, Schema, ValidationContext,
};

const NODE: &str = "/properties/flow_install/properties/self";
const PATH: &str = "/flow_install/self";

fn declaration() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "unevaluatedProperties": false,
        "x-ck-layers": ["user", "workspace"],
        "x-ck-apply": "live",
        "properties": {
            "flow_install": {
                "type": "object",
                "unevaluatedProperties": false,
                "properties": {
                    "self": {
                        "type": "string",
                        "description": "When to ask before installing a flow.",
                        "oneOf": [
                            {"const": "allow", "title": "Don't ask"},
                            {"const": "ask", "title": "Ask me first", "description": "Require confirmation."}
                        ],
                        "default": "ask"
                    }
                }
            }
        }
    })
}

#[test]
fn titled_values_are_admitted_and_preserved() {
    let input = declaration();
    let schema = Schema::new(input.clone()).unwrap();
    assert_eq!(schema.defaults(), json!({"flow_install": {"self": "ask"}}));
    assert_eq!(
        schema.normalized().pointer(NODE).unwrap()["oneOf"],
        input.pointer(NODE).unwrap()["oneOf"]
    );
    schema
        .validate_layer(
            Layer::User,
            &json!({"flow_install": {"self": "allow"}}),
            &ValidationContext::default(),
        )
        .unwrap();
}

fn assert_schema_refused(edit: impl FnOnce(&mut Value), message: &str) {
    let mut input = declaration();
    edit(input.pointer_mut(NODE).unwrap());
    let error = Schema::new(input).unwrap_err();
    assert_eq!(error.code, RefusalCode::SchemaInvalid);
    assert_eq!(error.path, PATH);
    assert!(error.to_string().contains(message), "{error}");
}

#[test]
fn titled_values_refuse_invalid_branches() {
    assert_schema_refused(
        |node| {
            node["oneOf"][0].as_object_mut().unwrap().remove("title");
        },
        "needs a trimmed title",
    );
    assert_schema_refused(
        |node| node["oneOf"][0]["type"] = json!("string"),
        "only const, title, and optional description",
    );
    assert_schema_refused(
        |node| node["oneOf"][0]["const"] = json!(42),
        "needs a string const",
    );
    assert_schema_refused(
        |node| node["oneOf"][0]["description"] = json!(true),
        "description must be a string",
    );
    assert_schema_refused(
        |node| node["oneOf"][1]["const"] = json!("allow"),
        "consts must be unique",
    );
    assert_schema_refused(
        |node| node["oneOf"].as_array_mut().unwrap().truncate(1),
        "at least two titled values",
    );
    assert_schema_refused(|node| node["oneOf"] = json!({}), "must be an array");
    assert_schema_refused(
        |node| node["oneOf"][0] = json!(true),
        "branches must be objects",
    );
}

#[test]
fn titled_values_require_a_string_type_and_in_set_default() {
    assert_schema_refused(
        |node| {
            node.as_object_mut().unwrap().remove("type");
        },
        "require type: \"string\"",
    );
    assert_schema_refused(
        |node| node["type"] = json!("integer"),
        "require type: \"string\"",
    );
    assert_schema_refused(
        |node| node["default"] = json!("outside"),
        "default must equal one of the string oneOf consts",
    );
    assert_schema_refused(
        |node| node["default"] = json!(0),
        "default must equal one of the string oneOf consts",
    );
}

#[test]
fn titled_values_require_plain_text_titles() {
    for title in [
        json!(""),
        json!(" outside "),
        json!("a\nb"),
        json!(false),
        json!("é".repeat(81)),
    ] {
        assert_schema_refused(
            |node| node["oneOf"][0]["title"] = title,
            "needs a trimmed title",
        );
    }
    let mut input = declaration();
    input.pointer_mut(NODE).unwrap()["oneOf"][0]["title"] = json!("é".repeat(80));
    Schema::new(input).unwrap();
}

#[test]
fn titled_values_are_scalar_settings_for_layers_records_and_coverage() {
    let schema = Schema::new(declaration()).unwrap();
    let context = ValidationContext::default();
    let allow = json!({"flow_install": {"self": "allow"}});
    let ask = json!({"flow_install": {"self": "ask"}});
    let reviewed = schema
        .review_tuple(
            &[
                LayerValue::new(Layer::User, allow.clone()),
                LayerValue::new(Layer::Workspace, ask.clone()),
            ],
            &context,
        )
        .unwrap();
    assert_eq!(reviewed.effective, ask);
    assert_eq!(reviewed.sources[PATH], Layer::Workspace);
    assert_eq!(schema.record(&allow).unwrap(), allow);

    let invalid = json!({"flow_install": {"self": "outside"}});
    let error = schema
        .validate_layer(Layer::User, &invalid, &context)
        .unwrap_err();
    assert_eq!(error.code, RefusalCode::ValueInvalid);
    assert_eq!(error.path, PATH);
    assert_eq!(
        error.rule.as_deref(),
        Some(&RefusalRule::Enum {
            values: vec![json!("allow"), json!("ask")]
        })
    );

    let coverage = settings_coverage(
        schema.normalized(),
        "## Settings\n### `/flow_install/self/allow`",
    )
    .unwrap();
    assert_eq!(coverage.missing, [PATH]);
    assert_eq!(coverage.unknown, ["/flow_install/self/allow"]);
    let coverage =
        settings_coverage(schema.normalized(), "## Settings\n### `/flow_install/self`").unwrap();
    assert!(
        coverage.missing.is_empty() && coverage.unknown.is_empty() && coverage.duplicate.is_empty()
    );
}

#[test]
fn changing_only_a_title_changes_the_schema_digest() {
    let mut input = declaration();
    let first = Schema::new(input.clone()).unwrap();
    input.pointer_mut(NODE).unwrap()["oneOf"][0]["title"] = json!("Install without asking");
    let second = Schema::new(input).unwrap();
    assert_ne!(first.digest().unwrap(), second.digest().unwrap());
}

#[test]
fn titled_values_work_with_setup_recommendations_and_enum_ordering() {
    let mut input = declaration();
    input["properties"]["flow_install"]["x-ck-setup"] = json!({
        "feature": "flow_install",
        "order": 0,
        "recommended": {"/flow_install/self": "allow"}
    });
    let node = input.pointer_mut(NODE).unwrap();
    node["x-ck-bound"] = json!("lower_only");
    node["x-ck-ordering"] = json!(["allow", "ask"]);
    let schema = Schema::new(input).unwrap();
    let allow = LayerValue::new(Layer::Workspace, json!({"flow_install": {"self": "allow"}}));
    let context = ValidationContext::default();
    schema.review_tuple(&[allow], &context).unwrap();
    let error = schema
        .review_tuple(
            &[
                LayerValue::new(Layer::User, json!({"flow_install": {"self": "allow"}})),
                LayerValue::new(Layer::Workspace, json!({"flow_install": {"self": "ask"}})),
            ],
            &context,
        )
        .unwrap_err();
    assert_eq!(error.code, RefusalCode::BoundViolated);
    assert_eq!(error.path, PATH);
}
