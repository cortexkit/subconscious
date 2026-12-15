use serde_json::json;

use super::*;

fn context() -> ValidationContext {
    ValidationContext::new("module", Some("project".into()))
}

fn declaration(properties: Value) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "unevaluatedProperties": false,
        "x-ck-layers": ["user", "workspace", "project"],
        "x-ck-apply": "live",
        "properties": properties
    })
}

fn number(default: i64) -> Value {
    json!({"type": "integer", "description": "A number", "default": default})
}

/// A marked object `limits` with `day` and `month`, and an unmarked `other`.
fn limits_schema() -> Schema {
    Schema::new(declaration(json!({
        "limits": {
            "type": "object", "unevaluatedProperties": false, "x-ck-fleet": true,
            "description": "Limits",
            "properties": {"day": number(1), "month": number(2)}
        },
        "other": number(3)
    })))
    .unwrap()
}

fn review(schema: &Schema, layers: &[(Layer, Value)]) -> Result<ReviewedTuple, Refusal> {
    let layers: Vec<_> = layers
        .iter()
        .map(|(layer, value)| LayerValue::new(*layer, value.clone()))
        .collect();
    schema.review_tuple(&layers, &context())
}

#[test]
fn fleet_one_unit_a_local_edit_inside_a_marked_setting_ignores_the_fleet_value() {
    let s = limits_schema();
    let fleet = (Layer::Fleet, json!({"limits": {"day": 10, "month": 20}}));
    let alone = review(&s, std::slice::from_ref(&fleet)).unwrap();
    assert_eq!(alone.effective["limits"], json!({"day": 10, "month": 20}));
    assert_eq!(alone.sources["/limits/month"], Layer::Fleet);

    // The person sets one field: the whole setting is theirs, over defaults.
    let edited = review(
        &s,
        &[fleet.clone(), (Layer::User, json!({"limits": {"day": 5}}))],
    )
    .unwrap();
    assert_eq!(edited.effective["limits"], json!({"day": 5, "month": 2}));
    assert_eq!(edited.sources["/limits/day"], Layer::User);
    assert_eq!(edited.sources["/limits/month"], Layer::Default);

    // An edit elsewhere leaves the fleet value in place.
    let unrelated = review(&s, &[fleet.clone(), (Layer::User, json!({"other": 4}))]).unwrap();
    assert_eq!(
        unrelated.effective["limits"],
        json!({"day": 10, "month": 20})
    );

    let empty = review(&s, &[fleet, (Layer::User, json!({"limits": {}}))]).unwrap();
    assert_eq!(empty.effective["limits"], json!({"day": 1, "month": 2}));
}

#[test]
fn fleet_one_unit_a_project_edit_takes_the_setting_in_that_project_only() {
    let s = limits_schema();
    let fleet = (Layer::Fleet, json!({"limits": {"day": 10, "month": 20}}));
    let project = review(
        &s,
        &[
            fleet.clone(),
            (Layer::Project, json!({"limits": {"month": 7}})),
        ],
    )
    .unwrap();
    assert_eq!(project.effective["limits"], json!({"day": 1, "month": 7}));
    let workspace = review(&s, &[fleet, (Layer::Workspace, json!({"other": 9}))]).unwrap();
    assert_eq!(
        workspace.effective["limits"],
        json!({"day": 10, "month": 20})
    );
}

/// A marked union `choice` with variants `a` (member `left`) and `b`
/// (member `right`), default `a`.
fn union_schema() -> Schema {
    let branch = |tag: &str, member: &str| {
        json!({
            "type": "object", "unevaluatedProperties": false, "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "const": tag, "description": "Kind", "default": tag},
                member: number(1)
            }
        })
    };
    Schema::new(declaration(json!({
        "choice": {
            "description": "Choice", "x-ck-fleet": true,
            "oneOf": [branch("a", "left"), branch("b", "right")],
            "default": {"kind": "a", "left": 1}
        }
    })))
    .unwrap()
}

#[test]
fn fleet_one_unit_a_local_partial_edit_never_meets_a_fleet_variant() {
    let s = union_schema();
    let fleet = (Layer::Fleet, json!({"choice": {"kind": "b", "right": 2}}));
    // A partial edit of the default variant's member, in every local layer:
    // the fleet's variant is left out, so the edit binds to the default.
    for layer in [Layer::User, Layer::Workspace, Layer::Project] {
        let reviewed = review(
            &s,
            &[fleet.clone(), (layer, json!({"choice": {"left": 5}}))],
        )
        .unwrap_or_else(|error| panic!("{layer:?}: {error:?}"));
        assert_eq!(
            reviewed.effective["choice"],
            json!({"kind": "a", "left": 5})
        );
    }
}

#[test]
fn fleet_value_is_reviewed_on_its_own_against_its_setting() {
    let s = limits_schema();
    let c = context();
    s.review_fleet_value("/limits", &json!({"day": 10}), &c)
        .unwrap();
    s.review_fleet_value("/limits", &json!({}), &c).unwrap();
    let invalid = s
        .review_fleet_value("/limits", &json!({"day": "ten"}), &c)
        .unwrap_err();
    assert_eq!(invalid.code, RefusalCode::ValueInvalid);
    assert_eq!(invalid.path, "/limits/day");
    let unmarked = s.review_fleet_value("/other", &json!(4), &c).unwrap_err();
    assert_eq!(unmarked.code, RefusalCode::LayerForbidden);
    let inside = s
        .review_fleet_value("/limits/day", &json!(4), &c)
        .unwrap_err();
    assert_eq!(inside.code, RefusalCode::LayerForbidden);

    // A union value is complete with its variant's defaults.
    let u = union_schema();
    u.review_fleet_value("/choice", &json!({"kind": "b"}), &c)
        .unwrap();
    assert_eq!(
        u.review_fleet_value("/choice", &json!({"kind": "b", "left": 2}), &c)
            .unwrap_err()
            .code,
        RefusalCode::ValueInvalid
    );
}

#[test]
fn fleet_value_review_ignores_settings_outside_the_marked_setting() {
    // A required setting without a default elsewhere: this computer's own
    // layers supply it, and the fleet value doesn't depend on it.
    let mut properties = json!({
        "limits": {
            "type": "object", "unevaluatedProperties": false, "x-ck-fleet": true,
            "description": "Limits", "properties": {"day": number(1)}
        },
        "needed": {"type": "integer", "description": "Needed", "x-ck-required": true}
    });
    let s = Schema::new(declaration(properties.take())).unwrap();
    s.review_fleet_value("/limits", &json!({"day": 9}), &context())
        .unwrap();
}

fn refused_at(declaration: Value, path: &str) {
    let refusal = Schema::new(declaration).unwrap_err();
    assert_eq!(refusal.code, RefusalCode::SchemaInvalid);
    assert_eq!(refusal.path, path);
}

#[test]
fn fleet_mark_is_refused_inside_a_union_variant() {
    let mut marked = number(1);
    marked["x-ck-fleet"] = json!(true);
    let branch = |tag: &str, member: Value| {
        json!({
            "type": "object", "unevaluatedProperties": false, "required": ["kind"],
            "properties": {
                "kind": {"type": "string", "const": tag, "description": "Kind", "default": tag},
                "member": member
            }
        })
    };
    refused_at(
        declaration(json!({"choice": {
            "description": "Choice",
            "oneOf": [branch("a", marked), branch("b", number(1))],
            "default": {"kind": "a"}
        }})),
        "/choice/oneOf/0/properties/member",
    );
}

#[test]
fn fleet_mark_is_refused_under_a_dependency_keyword() {
    let mut marked = number(1);
    marked["x-ck-fleet"] = json!(true);
    for (keyword, rule) in [
        ("dependentRequired", json!({"other": ["limit"]})),
        (
            "dependentSchemas",
            json!({"other": {"required": ["limit"]}}),
        ),
    ] {
        let mut group = json!({
            "type": "object", "unevaluatedProperties": false, "description": "Group",
            "properties": {"limit": marked.clone(), "other": number(2)}
        });
        group[keyword] = rule;
        let refusal = Schema::new(declaration(json!({"group": group}))).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::SchemaInvalid, "{keyword}");
        assert!(
            ["/group", "/group/limit"].contains(&refusal.path.as_str()),
            "{keyword}: {}",
            refusal.path
        );
    }
}

/// A limits schema shaped like a real adopter's: per-period dollar limits,
/// scope maps under `patternProperties`, enum settings and a list of rules
/// whose items carry unions.
fn adopter_schema() -> Value {
    let dollars = || {
        json!({"type": "number", "description": "Dollars", "minimum": 0, "maximum": 1000000,
            "x-ck-required": false, "x-ck-apply": "live", "x-ck-layers": ["user"],
            "x-ck-bound": "lower_only"})
    };
    let period = || {
        json!({"type": "object", "unevaluatedProperties": false, "description": "Periods",
            "x-ck-absent": "loosest",
            "properties": {"day_usd": dollars(), "month_usd": dollars()}})
    };
    let scope = || {
        json!({"type": "object", "unevaluatedProperties": false, "default": {},
            "description": "Scopes", "patternProperties": {".*": period()}})
    };
    let rule_scope = |name: &str| {
        json!({"type": "object", "additionalProperties": false, "required": [name],
            "properties": {(name): {"type": "string"}}})
    };
    let allowance = |period: &str| {
        json!({"type": "object", "additionalProperties": false, "required": ["limit", "period"],
            "properties": {"limit": {"type": "number", "minimum": 0}, "period": {"const": period}}})
    };
    let choice = |values: [&str; 2]| {
        json!({"type": "string", "description": "Choice", "enum": values, "default": values[0],
            "x-ck-apply": "live", "x-ck-layers": ["user"]})
    };
    let mut schema = declaration(json!({"spend_limits": {
        "type": "object", "unevaluatedProperties": false, "description": "Limits",
        "properties": {
            "overall": period(),
            "alfonso_default": period(),
            "alfonso": scope(),
            "project": scope(),
            "time_zone": {"type": "string", "description": "Time zone", "default": "UTC",
                "x-ck-apply": "live", "x-ck-layers": ["user"]},
            "media": {
                "type": "array", "description": "Rules", "x-ck-kind": "json",
                "x-ck-required": false, "x-ck-apply": "live", "x-ck-layers": ["user"],
                "items": {"type": "object", "additionalProperties": false,
                    "required": ["id", "scope", "mode"],
                    "properties": {
                        "id": {"type": "string"},
                        "scope": {"oneOf": [rule_scope("alfonso"), rule_scope("project")]},
                        "mode": {"oneOf": [{"const": "ask"}, allowance("day"), allowance("month")]}
                    }}
            },
            "when_unreachable": choice(["keep_going", "stop"]),
            "at_limit": choice(["refuse", "card"])
        }
    }}));
    schema.as_object_mut().unwrap().remove("x-ck-layers");
    schema
}

#[test]
fn fleet_marks_per_value_are_accepted_on_a_limits_schema() {
    let base = adopter_schema();
    Schema::new(base.clone()).unwrap();
    let limits = "/properties/spend_limits/properties";
    let mut marked = base;
    for pointer in [
        "/overall/properties/day_usd",
        "/overall/properties/month_usd",
        "/alfonso_default/properties/day_usd",
        "/alfonso_default/properties/month_usd",
        "/at_limit",
        "/when_unreachable",
        "/time_zone",
        "/media",
    ] {
        marked.pointer_mut(&format!("{limits}{pointer}")).unwrap()["x-ck-fleet"] = json!(true);
    }
    let s = Schema::new(marked).unwrap();
    assert_eq!(s.fleet_settings().len(), 8);
    s.review_fleet_value(
        "/spend_limits/media",
        &json!([{"id": "r", "scope": {"project": "p"}, "mode": {"limit": 5, "period": "day"}}]),
        &context(),
    )
    .unwrap();
    // A map entry stays unmarkable.
    let mut entry = adopter_schema();
    entry
        .pointer_mut(&format!("{limits}/alfonso/patternProperties/.*"))
        .unwrap()["x-ck-fleet"] = json!(true);
    assert_eq!(
        Schema::new(entry).unwrap_err().code,
        RefusalCode::SchemaInvalid
    );
}

#[test]
fn fleet_mark_is_refused_on_a_required_setting_without_a_default() {
    let marked = |extra: Value| {
        let mut setting = json!({"type": "integer", "description": "Limit", "x-ck-fleet": true});
        setting
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        setting
    };
    let unmarked = |mut declaration: Value| {
        declaration["properties"]["limit"]
            .as_object_mut()
            .unwrap()
            .remove("x-ck-fleet");
        declaration
    };
    // Required by its own flag, or named by its parent's `required`.
    let flagged = declaration(json!({"limit": marked(json!({"x-ck-required": true}))}));
    // A setting without a default declares `x-ck-required`; `false` here
    // leaves the parent's `required` as the only rule naming it.
    let mut named = declaration(json!({"limit": marked(json!({"x-ck-required": false}))}));
    named["required"] = json!(["limit"]);
    for declaration in [flagged, named] {
        // The same setting without the mark is a valid declaration.
        Schema::new(unmarked(declaration.clone())).unwrap();
        refused_at(declaration, "/limit");
    }
    // A default of its own, or an optional setting, keeps the mark.
    let defaulted =
        declaration(json!({"limit": marked(json!({"x-ck-required": true, "default": 1}))}));
    Schema::new(defaulted).unwrap();
    let optional = declaration(json!({"limit": marked(json!({"x-ck-required": false}))}));
    Schema::new(optional).unwrap();
}

#[test]
fn fleet_one_unit_an_empty_map_entry_or_optional_object_takes_the_setting() {
    // A marked map: an empty local entry is created by the merge, so it sets
    // something and the whole map is the person's.
    let models = Schema::new(declaration(json!({"models": {
        "type": "object", "description": "Models", "unevaluatedProperties": false,
        "default": {}, "x-ck-fleet": true,
        "patternProperties": {".*": {
            "type": "object", "description": "Model", "unevaluatedProperties": false,
            "properties": {"cap": number(1)}
        }}
    }})))
    .unwrap();
    let user = json!({"models": {"local": {}}});
    assert_eq!(
        models.set_pointers_within(&user, "/models"),
        vec!["/models/local".to_owned()]
    );
    let reviewed = review(
        &models,
        &[
            (Layer::Fleet, json!({"models": {"gpt": {"cap": 9}}})),
            (Layer::User, user),
        ],
    )
    .unwrap();
    assert_eq!(reviewed.effective["models"], json!({"local": {"cap": 1}}));

    // An optional object without a default inside a marked object.
    let limits = Schema::new(declaration(json!({"limits": {
        "type": "object", "description": "Limits", "unevaluatedProperties": false,
        "x-ck-fleet": true,
        "properties": {
            "day": number(1),
            "extra": {
                "type": "object", "description": "Extra", "unevaluatedProperties": false,
                "x-ck-required": false, "properties": {"a": number(4)}
            }
        }
    }})))
    .unwrap();
    let user = json!({"limits": {"extra": {}}});
    assert!(limits.sets_within(&user, "/limits"));
    let reviewed = review(
        &limits,
        &[
            (Layer::Fleet, json!({"limits": {"day": 10}})),
            (Layer::User, user),
        ],
    )
    .unwrap();
    assert_eq!(
        reviewed.effective["limits"],
        json!({"day": 1, "extra": {"a": 4}})
    );
}

#[test]
fn fleet_one_unit_an_empty_local_map_overrides_even_with_an_object_default() {
    let mut properties = json!({"limits": {
        "type": "object", "description": "Limits", "unevaluatedProperties": false,
        "properties": {"project": {
            "type": "object", "description": "Project limits", "unevaluatedProperties": false,
            "default": {}, "x-ck-required": false, "x-ck-fleet": true,
            "patternProperties": {".*": number(1)}
        }}
    }});
    let pointer = "/limits/project";
    let fleet = (Layer::Fleet, json!({"limits": {"project": {"team": 9}}}));
    let present = json!({"limits": {"project": {}}});
    let absent = json!({"limits": {}});
    for with_default in [true, false] {
        if !with_default {
            properties["limits"]["properties"]["project"]
                .as_object_mut()
                .unwrap()
                .remove("default");
        }
        let schema = Schema::new(declaration(properties.clone())).unwrap();
        assert_eq!(schema.set_pointers_within(&present, pointer), [pointer]);
        assert!(schema.set_pointers_within(&absent, pointer).is_empty());
        for layer in [Layer::User, Layer::Workspace, Layer::Project] {
            let empty = review(&schema, &[fleet.clone(), (layer, present.clone())]).unwrap();
            assert_eq!(
                empty.effective.pointer(pointer),
                Some(&json!({})),
                "{layer:?}, default: {with_default}"
            );
            let shared = review(&schema, &[fleet.clone(), (layer, absent.clone())]).unwrap();
            assert_eq!(
                shared.effective.pointer(pointer),
                Some(&json!({"team": 9})),
                "{layer:?}, default: {with_default}"
            );
        }
    }
}

#[test]
fn fleet_mark_is_refused_under_object_count_and_value_keywords() {
    let mut marked = number(1);
    marked["x-ck-fleet"] = json!(true);
    for (keyword, rule) in [
        ("minProperties", json!(2)),
        ("maxProperties", json!(2)),
        ("enum", json!([{"limit": 1, "other": 2}])),
        ("const", json!({"limit": 1, "other": 2})),
        ("dependencies", json!({"other": ["limit"]})),
    ] {
        let mut group = json!({
            "type": "object", "unevaluatedProperties": false, "description": "Group",
            "properties": {"limit": marked.clone(), "other": number(2)}
        });
        let unmarked = {
            let mut group = group.clone();
            group[keyword] = rule.clone();
            group["properties"]["limit"]
                .as_object_mut()
                .unwrap()
                .remove("x-ck-fleet");
            group
        };
        Schema::new(declaration(json!({"group": unmarked})))
            .unwrap_or_else(|error| panic!("{keyword} unmarked: {error:?}"));
        group[keyword] = rule;
        refused_at(declaration(json!({"group": group})), "/group/limit");
    }
}

#[test]
fn fleet_mark_is_refused_on_path_and_project_only_settings() {
    let path = json!({"type": "string", "description": "Folder", "default": "",
        "x-ck-kind": "path", "x-ck-path": "folder"});
    let project_only = json!({"type": "integer", "description": "Limit", "default": 1,
        "x-ck-layers": ["project"]});
    let workspace_and_project = json!({"type": "integer", "description": "Limit", "default": 1,
        "x-ck-layers": ["workspace", "project"]});
    for setting in [path.clone(), project_only, workspace_and_project] {
        Schema::new(declaration(json!({"setting": setting.clone()}))).unwrap();
        let mut marked = setting;
        marked["x-ck-fleet"] = json!(true);
        refused_at(declaration(json!({"setting": marked})), "/setting");
    }
    // A path inside a marked object is refused at the mark.
    let group = json!({
        "type": "object", "unevaluatedProperties": false, "description": "Group",
        "x-ck-fleet": true, "properties": {"folder": path}
    });
    refused_at(declaration(json!({"group": group})), "/group");
}

#[test]
fn fleet_mark_accepts_directional_bounds_on_and_below_the_mark() {
    for (bound, mut leaf, value) in [
        ("raise_only", number(1), json!(2)),
        ("lower_only", number(1), json!(2)),
        (
            "subset_only",
            json!({"type": "array", "description": "Items", "default": [],
                "items": {"type": "string", "description": "Item", "default": "one"}}),
            json!(["one"]),
        ),
    ] {
        leaf["x-ck-bound"] = json!(bound);
        let mut marked = leaf.clone();
        marked["x-ck-fleet"] = json!(true);
        let schema = Schema::new(declaration(json!({
            "marked": marked,
            "group": {
                "type": "object", "description": "Group", "unevaluatedProperties": false,
                "x-ck-fleet": true, "properties": {"leaf": leaf}
            }
        })))
        .unwrap_or_else(|error| panic!("{bound}: {error:?}"));
        schema
            .review_fleet_value("/marked", &value, &context())
            .unwrap();
        schema
            .review_fleet_value("/group", &json!({"leaf": value}), &context())
            .unwrap();
    }
}

#[test]
fn fleet_value_is_refused_when_its_merged_setting_is_incomplete() {
    // Variant `b` requires `right`, which has no default: `{"kind": "b"}` is
    // a valid overlay on its own, but merged over the defaults it switches
    // the variant and leaves `right` missing.
    let branch_a = json!({
        "type": "object", "unevaluatedProperties": false, "required": ["kind"],
        "properties": {
            "kind": {"type": "string", "const": "a", "description": "Kind", "default": "a"},
            "left": number(1)
        }
    });
    let branch_b = json!({
        "type": "object", "unevaluatedProperties": false, "required": ["kind", "right"],
        "properties": {
            "kind": {"type": "string", "const": "b", "description": "Kind", "default": "b"},
            "right": {"type": "integer", "description": "Right", "x-ck-required": true}
        }
    });
    let s = Schema::new(declaration(json!({"choice": {
        "description": "Choice", "x-ck-fleet": true,
        "oneOf": [branch_a, branch_b],
        "default": {"kind": "a", "left": 1}
    }})))
    .unwrap();
    let c = context();
    let refusal = s
        .review_fleet_value("/choice", &json!({"kind": "b"}), &c)
        .unwrap_err();
    assert_eq!(refusal.code, RefusalCode::ValueInvalid);
    s.review_fleet_value("/choice", &json!({"kind": "b", "right": 2}), &c)
        .unwrap();
}
