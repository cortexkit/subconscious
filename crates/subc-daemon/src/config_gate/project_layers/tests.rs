use super::*;
use serde_json::json;
use subc_protocol::config::ConfigStatus;

fn schema() -> ProjectLayerSchema {
    ProjectLayerSchema::new(Schema::new(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object", "unevaluatedProperties":false,
        "x-ck-layers":["user","workspace","project"], "x-ck-apply":"live",
        "$defs": {"credential":{"type":"object", "description":"Vault reference", "x-ck-required":true, "x-ck-kind":"credential_ref", "x-ck-layers":["user"]}},
        "properties": {
            "s":{"type":"object", "unevaluatedProperties":false, "properties":{
                "nested":{"type":"object", "unevaluatedProperties":false, "properties":{"credential":{"$ref":"#/$defs/credential"}}},
                "label":{"type":"string", "description":"Label", "default":"default"}
            }},
            "env-public":{"type":"string", "description":"Ordinary exact property", "default":"ordinary"},
            "next":{"type":"integer", "description":"Next supervision", "default":0, "x-ck-apply":"next_supervision"},
            "route":{"type":"integer", "description":"Route rebind", "default":0, "x-ck-apply":"route_rebind"},
            "limit":{"type":"integer", "description":"Limit", "default":0}
        },
        "patternProperties":{"^env-":{"type":"object", "unevaluatedProperties":false, "properties":{
            "label":{"type":"string", "description":"Label", "default":"default"},
            "credential":{"$ref":"#/$defs/credential"}
        }}}
    })).unwrap())
}

#[test]
fn project_layers_refuse_expansions_without_echoing_literals_or_keys() {
    let schema = schema();
    for literal in ["{env:EXPANSION_SECRET}", "{file:EXPANSION_SECRET}"] {
        let input = json!({literal: [literal]});
        let error = schema
            .record_layer(
                Layer::Workspace,
                &serde_json::to_vec(&input).unwrap(),
                "module",
            )
            .err()
            .unwrap();
        assert_eq!(error.code, "value_invalid");
        assert_eq!(error.detail, "configuration expansions are not supported");
        assert!(!error.to_string().contains("EXPANSION_SECRET"));

        // Of a project's file only the line with the expansion is left out.
        let (reviewed, rows) = project_review(&schema, json!({"limit": 5, literal: 1}));
        assert_eq!(reviewed.effective["limit"], 5);
        assert!(!reviewed.effective.to_string().contains("EXPANSION_SECRET"));
        assert_eq!(rows[0].1, "invalid");
        assert!(!rows[0].2.contains("EXPANSION_SECRET"));
    }
}

/// The merged settings, and path, code and sentence of what isn't used.
fn project_review(
    schema: &ProjectLayerSchema,
    file: Value,
) -> (ReviewedTuple, Vec<(String, String, String)>) {
    let user = json!({"s":{"nested":{"credential":{"vault_ref":"user-reference"}}}});
    let layer = schema
        .record_layer(
            Layer::Project,
            &serde_json::to_vec(&file).unwrap(),
            "module",
        )
        .unwrap();
    let reviewed = schema
        .review_tuple("module", "p", None, Some(user), &[layer], None)
        .unwrap();
    let mut view = ConfigView::new(0, json!({}), BTreeMap::new(), vec![], ConfigStatus::Active);
    super::super::left_out::record(&mut view, ConfigLayer::Project, &reviewed.fit.unwrap());
    let rows = view
        .left_out
        .into_iter()
        .map(|row| (row.path, row.code, row.message))
        .collect();
    (reviewed.tuple, rows)
}

#[test]
fn project_layers_restrict_named_and_pattern_credential_sections_before_review() {
    let schema = schema();
    for layer in [Layer::Workspace, Layer::Project] {
        for (input, section, message) in [
            (
                br#"{"s":{"label":"sibling"}}"#.as_slice(),
                "/s",
                "s can be set only in the user settings file",
            ),
            (
                br#"{"s":{"nested":{"credential":{"vault_ref":"private-reference"}}}}"#.as_slice(),
                "/s",
                "s can be set only in the user settings file",
            ),
            (
                br#"{"env-prod":{"label":"dynamic sibling"}}"#.as_slice(),
                "/env-prod",
                "credentials can be set only in the user settings file",
            ),
        ] {
            if layer == Layer::Project {
                // Only the section goes, and the user's credential stays.
                let mut file: Value = serde_json::from_slice(input).unwrap();
                file["limit"] = json!(5);
                let (reviewed, rows) = project_review(&schema, file);
                assert_eq!(reviewed.effective["limit"], 5);
                assert_eq!(
                    reviewed.effective["s"],
                    json!({"nested":{"credential":{"vault_ref":"user-reference"}},"label":"default"})
                );
                assert_eq!(
                    (rows[0].0.as_str(), rows[0].1.as_str()),
                    (section, "not_allowed")
                );
                assert!(!rows[0].2.contains("private-reference"));
                continue;
            }
            let error = schema.record_layer(layer, input, "module").err().unwrap();
            assert_eq!(error.code, "credential_layer_unsupported");
            assert_eq!(error.detail, message);
            assert!(!error.detail.contains("private-reference"));
        }
        let allowed = schema
            .record_layer(
                layer,
                br#"{ /* comment */ "limit":5, "env-public":"allowed", }"#,
                "module",
            )
            .unwrap();
        assert_eq!(allowed.recorded, json!({"limit":5,"env-public":"allowed"}));
        let user = json!({"s":{"nested":{"credential":{"vault_ref":"user-reference"}}}});
        let reviewed = schema
            .review_tuple("module", "p", None, Some(user), &[allowed], None)
            .unwrap();
        assert_eq!(reviewed.tuple.effective["limit"], 5);
        assert_eq!(reviewed.tuple.sources["/limit"], layer);
    }
}

#[test]
fn project_layers_refuse_non_live_base_or_candidate_sources_but_allow_user_sources() {
    let schema = schema();
    let user =
        json!({"next":1,"route":1,"s":{"nested":{"credential":{"vault_ref":"user-reference"}}}});
    let inherited = schema
        .review_tuple("module", "p", None, Some(user.clone()), &[], None)
        .unwrap()
        .tuple;
    let (reviewed, rows) = project_review(&schema, json!({"route": 2, "limit": 5}));
    assert_eq!(reviewed.effective["route"], 0);
    assert_eq!(reviewed.effective["limit"], 5);
    assert_eq!(
        (rows[0].0.as_str(), rows[0].1.as_str()),
        ("/route", "not_allowed")
    );
    for (field, layer) in [("next", Layer::Workspace), ("route", Layer::Workspace)] {
        let bytes = serde_json::to_vec(&json!({field: 2})).unwrap();
        let layer_value = schema.record_layer(layer, &bytes, "module").unwrap();
        let error = schema
            .review_tuple(
                "module",
                "p",
                None,
                Some(user.clone()),
                &[layer_value],
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, "project_apply_kind_unsupported");
        assert_eq!(error.detail, format!("/{field} can't be set in a project or workspace file, because changing it restarts the module or reconnects its routes"));
        let base = ConfigView::new(
            1,
            json!({field: 2}),
            BTreeMap::from([(format!("/{field}"), layer)]),
            vec![],
            ConfigStatus::Active,
        );
        let error =
            refuse_project_apply_kinds(Some((schema.schema(), &base)), schema.schema(), &inherited)
                .unwrap_err();
        assert_eq!(error.code, "project_apply_kind_unsupported");
        assert_eq!(error.detail, format!("/{field} can't be set in a project or workspace file, because changing it restarts the module or reconnects its routes"));
    }
}

#[test]
fn project_layers_refusal_names_setting_and_code_without_identity_prefix() {
    let schema = schema();
    let layer = schema
        .record_layer(Layer::Workspace, br#"{"limit":"wrong"}"#, "module")
        .unwrap();
    let error = schema
        .review_tuple("module", "project", None, None, &[layer], None)
        .unwrap_err();
    assert_eq!(error.code, "value_invalid");
    assert_eq!(error.detail, "/limit is not valid here (value_invalid)");
}

fn fit(schema: &ProjectLayerSchema, file: Value) -> ProjectFit {
    let bytes = serde_json::to_vec(&file).unwrap();
    let layer = schema
        .record_layer(Layer::Project, &bytes, "module")
        .unwrap();
    schema
        .review_tuple("module", "project", None, None, &[layer], None)
        .unwrap()
        .fit
        .unwrap()
}

#[test]
fn project_layers_forbidden_field_names_its_file_kind() {
    let schema = ProjectLayerSchema::new(Schema::new(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object", "unevaluatedProperties":false,
        "x-ck-layers":["user","workspace","project"], "x-ck-apply":"live",
        "properties":{"limit":{"type":"integer", "description":"Limit", "default":0, "x-ck-layers":["user"]}}
    })).unwrap());
    for (layer, file_kind) in [(Layer::Workspace, "workspace"), (Layer::Project, "project")] {
        let error = if layer == Layer::Project {
            // The words for somebody who tries to write such a line.
            let fit = fit(&schema, json!({"limit": 1}));
            schema.refused_part("module", &fit.document, &fit.left_out[0])
        } else {
            let layer = schema
                .record_layer(layer, br#"{"limit":1}"#, "module")
                .unwrap();
            schema
                .review_tuple("module", "project", None, None, &[layer], None)
                .unwrap_err()
        };
        assert_eq!(error.code, "layer_forbidden");
        assert_eq!(
            error.detail,
            format!("/limit can't be set in {file_kind} files")
        );
    }
}

/// About one MiB, the most the service reads from a repository, through all
/// checks and sentences. Work that grows with the square of the file would need
/// minutes.
#[test]
fn project_layers_check_a_hostile_file_quickly() {
    let schema = ProjectLayerSchema::new(Schema::new(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object", "unevaluatedProperties":false,
        "x-ck-layers":["user","project"], "x-ck-apply":"live",
        "properties":{"map":{"type":"object", "unevaluatedProperties":false, "description":"Map",
            "patternProperties":{"^[a-z0-9]+$":{"type":"integer", "description":"Entry", "default":0}}}}
    })).unwrap());
    let entries: serde_json::Map<_, _> = (0..90_000)
        .map(|index| (format!("k{index}"), json!(1)))
        .collect();
    for (file, used, unused) in [
        (json!({"map": entries.clone()}), 90_000, 0),
        (Value::Object(entries), 0, 90_000),
    ] {
        let bytes = serde_json::to_vec(&file).unwrap();
        let started = std::time::Instant::now();
        let layer = schema
            .record_layer(Layer::Project, &bytes, "module")
            .unwrap();
        let reviewed = schema
            .review_tuple("module", "project", None, None, &[layer], None)
            .unwrap();
        let mut view = ConfigView::new(
            0,
            reviewed.tuple.effective,
            reviewed.tuple.sources,
            vec![],
            ConfigStatus::Active,
        );
        super::super::left_out::record(&mut view, ConfigLayer::Project, &reviewed.fit.unwrap());
        let took = started.elapsed();
        println!("{used} used, {unused} unused: {took:?}");
        let map = view.effective.get("map").and_then(Value::as_object);
        assert_eq!(map.map_or(0, serde_json::Map::len), used);
        assert_eq!(
            view.left_out.len() as u64 + view.more_left_out.unwrap_or(0),
            unused
        );
        // A busy CI machine needed 30 seconds once.
        assert!(took < std::time::Duration::from_secs(90), "{took:?}");
    }
}
