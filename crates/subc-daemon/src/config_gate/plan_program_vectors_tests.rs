//! Record ordinary plans after changes to the service's launch entries.

use super::*;

fn normalized(value: Value, root: &str) -> Value {
    match value {
        Value::Object(fields) => {
            let file = fields.get("platform").and_then(Value::as_str) == Some("unix");
            Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| {
                        let value = if key == "digest" {
                            json!(format!("sha256:{}", "a".repeat(64)))
                        } else if key == "daemon_incarnation" {
                            json!("example-daemon")
                        } else if file && matches!(key.as_str(), "device" | "inode") {
                            json!("1")
                        } else {
                            normalized(value, root)
                        };
                        (key.replace(root, "/home/me"), value)
                    })
                    .collect(),
            )
        }
        Value::Array(values) => {
            Value::Array(values.into_iter().map(|v| normalized(v, root)).collect())
        }
        Value::String(value) => json!(value.replace(root, "/home/me")),
        value => value,
    }
}

fn entry(path: &Path) -> Value {
    json!({"program":path,"registration_channel":true})
}

async fn record(case: &str) -> (Value, Option<Value>, String) {
    let has_own = matches!(
        case,
        "path-changed" | "file-changed" | "options-changed" | "removed" | "switched-off"
    );
    let has_release = matches!(case, "release-replaced-by-hand" | "two-at-once");
    let rig = VectorRig::with_modules(true, |root| {
        write_program(&root.join("tools/weather"), "weather one");
        write_program(&root.join("tools/weather-new"), "weather two");
        write_program(&root.join("bin/ck-basal"), "ck-basal 0.1.12");
        let mut modules = json!({});
        if has_own {
            modules["my-weather"] = entry(&root.join("tools/weather"));
        }
        if has_release {
            modules["basal"] = entry(&root.join("bin/ck-basal"));
        }
        modules
    });
    rig.capture.set_projects(vec![]);
    let stamp = rig.response(json!({"op":"config.stamp"})).await;
    if has_release {
        assert!(
            stamp["view"]["programs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["module_id"] == "basal" && row["origin"] == "release" }),
            "{stamp}"
        );
    }
    rig.apply(&stamp, true, None).await;
    rig.activate_all(1);
    let path = rig.root().join("subc.jsonc");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    match case {
        "added" | "two-at-once" => {
            doc["modules"]["my-weather"] = entry(&rig.root().join("tools/weather"))
        }
        "path-changed" => {
            doc["modules"]["my-weather"]["program"] = json!(rig.root().join("tools/weather-new"))
        }
        "file-changed" | "release-replaced-by-hand" => {}
        "options-changed" => {
            doc["modules"]["my-weather"]["args"] = json!(["--forecast"]);
            doc["modules"]["my-weather"]["env"] = json!({"UNITS":"metric"});
        }
        "removed" => {
            doc["modules"].as_object_mut().unwrap().remove("my-weather");
        }
        "switched-off" => doc["modules"]["my-weather"]["enabled"] = json!(false),
        "reserved-capabilities-changed" => {
            doc["reserved_capabilities"] = json!({"weather-forecast/v1":"my-weather"})
        }
        _ => panic!("unknown case {case}"),
    }
    if matches!(
        case,
        "file-changed" | "release-replaced-by-hand" | "two-at-once"
    ) {
        let program = if case == "file-changed" {
            "tools/weather"
        } else {
            "bin/ck-basal"
        };
        write_program(&rig.root().join(program), "changed by hand");
    }
    if !matches!(case, "file-changed" | "release-replaced-by-hand") {
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    }
    let reply = rig.response(json!({"op":"config.plan"})).await;
    let changes = &reply["view"]["plan"]["changeset"];
    let manifests = &changes["launch_manifests"];
    let own = &manifests["my-weather"];
    let own_key = format!("program:{}", rig.root().join("tools/weather").display());
    let new_key = format!("program:{}", rig.root().join("tools/weather-new").display());
    let release_key = format!("program:{}", rig.root().join("bin/ck-basal").display());
    match case {
        "added" | "two-at-once" => {
            assert!(own["entry"]["old"].is_null());
            assert!(own["entry"]["new"].is_object());
            assert!(own[&own_key]["old"].is_null());
            assert!(own[&own_key]["new"]["value"]["raw"].is_string());
            assert!(own[&own_key]["new"]["value"]["length"].is_number());
            assert!(own[&own_key]["new"]["value"]["file"].is_object());
        }
        "path-changed" => {
            assert!(own["entry"]["old"].is_object() && own["entry"]["new"].is_object());
            assert!(own[&own_key]["new"].is_null() && own[&own_key]["old"].is_object());
            assert!(own[&new_key]["old"].is_null() && own[&new_key]["new"].is_object());
        }
        "file-changed" => {
            assert_ne!(
                own[&own_key]["old"]["value"]["raw"],
                own[&own_key]["new"]["value"]["raw"]
            );
            assert!(own[&own_key]["old"]["value"]["raw"].is_string());
        }
        "options-changed" => {
            assert_eq!(own["entry"]["new"]["value"]["args"], json!(["--forecast"]));
            assert_eq!(own["entry"]["new"]["value"]["env"]["UNITS"], "metric");
        }
        "removed" => {
            assert!(own["entry"]["old"].is_object() && own["entry"]["new"].is_null());
            assert!(own[&own_key]["old"].is_object() && own[&own_key]["new"].is_null());
        }
        "switched-off" => assert_eq!(own["entry"]["new"]["value"]["enabled"], false),
        "release-replaced-by-hand" => {}
        "reserved-capabilities-changed" => {
            assert_eq!(manifests.as_object().unwrap().len(), 0);
        }
        _ => unreachable!(),
    }
    if matches!(case, "release-replaced-by-hand" | "two-at-once") {
        let changed = &manifests["basal"][&release_key];
        assert!(changed["old"]["value"]["raw"].is_string());
        assert_ne!(
            changed["old"]["value"]["raw"],
            changed["new"]["value"]["raw"]
        );
    }
    if case == "reserved-capabilities-changed" {
        assert!(changes["policy_changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["path"] == "subc.jsonc"));
    }
    if matches!(case, "options-changed" | "switched-off") {
        // No program row: the file is the approved one. The plan covers it all the same.
        assert!(own.get(&own_key).is_none());
        let program = rig.root().join("tools/weather");
        let approved = std::fs::read(&program).unwrap();
        write_program(&program, "replaced after plan");
        rig.apply(&reply, true, Some("config_changed_since_review"))
            .await;
        std::fs::write(&program, approved).unwrap();
    }
    let stale = if case == "added" {
        write_program(&rig.root().join("tools/weather"), "replaced after plan");
        Some(
            rig.apply(&reply, true, Some("config_changed_since_review"))
                .await,
        )
    } else {
        None
    };
    // What the system asks when the person approves this plan in Alfonso.
    let fresh = rig.response(json!({"op":"config.plan"})).await;
    rig.apply(&fresh, false, Some("approval_declined")).await;
    let asked = rig.presence.1.lock().unwrap().clone();
    let (question, _) = asked.split_once(" — ").unwrap();
    let question = question.to_owned();
    let root = rig.root().to_str().unwrap();
    let mut reply = normalized(reply, root);
    let plan = reply["view"]["plan"].as_object_mut().unwrap();
    plan.remove("input_vector").expect("plan has input_vector");
    let apply = plan["changeset"]["apply_plan"].as_object_mut().unwrap();
    for key in ["previous", "snapshot", "reviewed_programs"] {
        apply.remove(key);
    }
    (reply, stale.map(|v| normalized(v, root)), question)
}

#[tokio::test]
async fn config_plan_program_samples_match_real_handler_bytes() {
    sandbox!(config_plan_program_samples_match_real_handler_bytes);
    keep_list(&[("ck-basal", "0.1.12", "ck-basal 0.1.12")]);
    let mut samples = BTreeMap::new();
    let mut questions = serde_json::Map::new();
    for case in [
        "added",
        "path-changed",
        "file-changed",
        "options-changed",
        "removed",
        "switched-off",
        "release-replaced-by-hand",
        "reserved-capabilities-changed",
        "two-at-once",
    ] {
        let (reply, stale, question) = record(case).await;
        let again = record(case).await;
        assert_eq!(
            (reply.clone(), stale.clone(), question.clone()),
            again,
            "{case} differs across homes"
        );
        samples.insert(format!("{case}.json"), reply);
        questions.insert(case.into(), json!(question));
        if let Some(stale) = stale {
            samples.insert("apply-after-file-changed.json".into(), stale);
        }
    }
    samples.insert("questions.json".into(), Value::Object(questions));
    write_samples_in("config-plan-programs-v1", samples);
}
