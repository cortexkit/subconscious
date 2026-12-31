use super::*;
use crate::config_gate::{ApprovalFacts, ApprovalReply, PresenceDecision};
use serde_json::json;
use subc_protocol::config::ConfigGetRequest;

pub(crate) struct SettingsRig {
    pub(crate) root: cortexkit_test_support::ScratchDir,
    pub(crate) owner: std::sync::Arc<RuntimeOwner>,
}

#[test]
fn setting_dependencies_list_each_provider_once_in_table_order() {
    let schema = Schema::new(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object", "unevaluatedProperties":false,
        "x-ck-layers":["user"], "x-ck-apply":"live",
        "properties":{
            "publish":{
                "type":"boolean", "description":"Publish reports.", "default":false,
                "x-ck-requires":["backup/v1","message-bus/v1","connected-devices/v1","message-bus/v1"]
            }
        }
    }))
    .unwrap();
    let present = BTreeSet::from(["connected-devices/v1".to_owned()]);
    let rows = setting_dependencies(&schema, &present, "linux");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "/publish");
    assert_eq!(
        rows[0].provided_by,
        [
            ConfigSettingProvider::new("ckbus".into(), "Message Bus".into()),
            ConfigSettingProvider::new("engram".into(), "Backup and Restore".into()),
        ]
    );
}

#[test]
fn config_declaration_names_the_required_schema_draft() {
    let rig = SettingsRig::new();
    let mut missing = json!({"type":"object","unevaluatedProperties":false});
    let mut wrong = missing.clone();
    wrong["$schema"] = json!("unrecognized draft");
    missing["description"] = json!("submitted schema text");
    for schema in [missing, wrong] {
        let declaration = subc_protocol::config::ConfigDeclareRequest::new(
            schema,
            rig.root
                .join("cortexkit/sample-draft.jsonc")
                .to_string_lossy(),
            vec![],
        );
        let error = rig
            .owner
            .declare(ConnectionId::new(11), "sample-draft", declaration, true)
            .unwrap_err();
        assert_eq!(error.code, "schema_invalid");
        assert_eq!(
            error.detail,
            "sample-draft: the schema root must declare $schema draft 2020-12"
        );
    }
}

#[test]
fn config_bad_number_declaration_is_refused_with_pointer_before_storage() {
    let rig = SettingsRig::new();
    let (module, declaration) = rig.bad_number_declaration();
    let connection = ConnectionId::new(11);
    let error = rig
        .owner
        .declare(connection, &module, declaration, true)
        .expect_err("declare must refuse an unrepresentable schema number");
    assert_eq!(error.code, "value_invalid");
    assert!(error.detail.contains("/schema/properties/limit/maximum"));
    let state = rig.owner.lock().unwrap();
    assert!(!state.declarations.contains_key(&connection));
    assert!(!state.active_declarations.contains_key(&module));
}

#[test]
fn config_bad_number_status_keeps_healthy_modules() {
    let rig = SettingsRig::new();
    std::fs::write(
        rig.root.join("subc.jsonc"),
        br#"{"version":1,"modules":{"healthy":{"program":"unused","enabled":false}}}"#,
    )
    .unwrap();
    rig.inject_bad_number_declaration();
    let status = rig
        .owner
        .polled_status()
        .expect("status should remain readable");
    assert_eq!(status.ungated_modules, ["healthy"]);
    assert!(status.warnings.iter().any(|warning| {
        warning.contains("sample-extra") && warning.contains("/schema/properties/limit/maximum")
    }));
}

#[test]
fn config_bad_number_file_is_isolated_in_delivery_and_targeted_planning() {
    let rig = SettingsRig::new();
    rig.declare("sample-extra", 11, true);
    let path = rig.root.join("cortexkit/sample-extra.jsonc");
    std::fs::write(
        &path,
        br#"{"limit":18446744073709551615,"credential":{"vault_ref":"sample-reference"}}"#,
    )
    .unwrap();
    let check_error = |error: GateError| {
        assert_eq!(error.code, "value_invalid");
        assert!(error.detail.contains("sample-extra"));
        // Windows may report the temp folder under its long or short (8.3) name,
        // so match the file name rather than the whole path.
        assert!(error.detail.contains("sample-extra.jsonc"));
        assert!(error.detail.contains("JSON pointer \"/limit\""));
        assert!(error.detail.contains("finite number"));
    };
    check_error(
        rig.owner
            .module_get(
                ConnectionId::new(11),
                "sample-extra",
                ConfigGetRequest::new(),
            )
            .unwrap_err(),
    );
    let reply = rig
        .owner
        .module_get(
            ConnectionId::new(10),
            "sample-reader",
            ConfigGetRequest::new(),
        )
        .unwrap();
    assert_eq!(reply.active.unwrap().effective["limit"], 4);
    let prepared = rig.owner.prepare(PlanKind::Stamp).unwrap();
    let stamp = rig.owner.finish_plan(prepared, daemon_review).unwrap();
    let skipped = &stamp.skipped[0];
    assert_eq!(skipped.module_id, "sample-extra");
    check_error(GateError::new(&skipped.code, &skipped.message));
    assert!(stamp.refusals.is_empty());
    let prepare = |module: &str| {
        let edit = serde_json::from_value(json!({
            "module_id":module, "layer":"user", "path":"/limit", "set":8
        }))
        .unwrap();
        rig.owner
            .prepare_edits(BTreeMap::from([(module.into(), 0)]), vec![edit])
    };
    check_error(prepare("sample-extra").err().unwrap());
    let prepared = prepare("sample-reader").unwrap();
    assert_eq!(prepared.candidate.modules.len(), 1);
    assert_eq!(
        prepared.candidate.modules["sample-reader"].view.effective["limit"],
        8
    );
}

#[test]
fn config_settings_retries_status_change_during_capture() {
    for repair in [true, false] {
        let rig = SettingsRig::new();
        rig.stamp();
        rig.activate();
        let approved = rig.edit_limit(8);
        rig.activate_generation(2);
        if repair {
            rig.write(b"{");
        }
        let path = rig.root.join("cortexkit/sample-reader.jsonc");
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = attempts.clone();
        *rig.owner.settings_status_hook.lock().unwrap() = Some(Box::new(move || {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                // Change the write-back status after its first read but before
                // capture, exercising both a repair and a newly broken file.
                std::fs::write(&path, if repair { &approved[..] } else { b"{" }).unwrap();
            }
            Ok(())
        }));
        let ConfigControlResponse::Modules { modules, .. } =
            rig.owner.settings_modules(BTreeSet::new()).unwrap()
        else {
            panic!("expected module rows")
        };
        let reader = modules
            .iter()
            .find(|row| row.module_id == "sample-reader")
            .unwrap();
        assert_eq!(
            reader.status,
            if repair {
                "adopted"
            } else {
                "write_back_behind"
            }
        );
        assert_eq!(reader.file_error.is_none(), repair);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}

#[test]
fn config_settings_status_changes_have_bounded_retries_and_transient_refusal() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let approved = rig.edit_limit(8);
    rig.activate_generation(2);
    let path = rig.root.join("cortexkit/sample-reader.jsonc");
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = attempts.clone();
    *rig.owner.settings_status_hook.lock().unwrap() = Some(Box::new(move || {
        let attempt = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::fs::write(
            &path,
            if attempt.is_multiple_of(2) {
                b"{"
            } else {
                &approved[..]
            },
        )
        .unwrap();
        Ok(())
    }));
    assert!(rig
        .owner
        .observe_settings_modules(BTreeSet::new())
        .unwrap()
        .is_none());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    let error = rig.owner.settings_modules(BTreeSet::new()).err().unwrap();
    assert!(error.is_capture_race());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 6);
}

#[test]
fn config_settings_file_error_is_per_module_and_does_not_relax_planning() {
    let rig = SettingsRig::new();
    rig.declare("sample-extra", 11, true);
    std::fs::write(
        rig.root.join("cortexkit/sample-extra.jsonc"),
        br#"{"limit":6,"credential":{"vault_ref":"sample-reference"}}"#,
    )
    .unwrap();
    rig.stamp();
    rig.activate();
    rig.write(b"{");
    let ConfigControlResponse::Modules { modules, .. } =
        rig.owner.settings_modules(BTreeSet::new()).unwrap()
    else {
        panic!("expected module rows")
    };
    let broken = modules
        .iter()
        .find(|row| row.module_id == "sample-reader")
        .unwrap();
    assert_eq!(broken.file_error.as_ref().unwrap().code, "value_invalid");
    let healthy = modules
        .iter()
        .find(|row| row.module_id == "sample-extra")
        .unwrap();
    assert!(healthy.file_error.is_none());
    let shown = serde_json::to_value(
        rig.owner
            .settings_show(
                BTreeSet::new(),
                "sample-extra".into(),
                None,
                &BTreeSet::new(),
                "linux",
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(shown["effective"]["limit"], 6);
    let error = rig
        .owner
        .prepare(PlanKind::Change)
        .err()
        .expect("planning must still refuse invalid user files");
    assert_eq!(error.code, "value_invalid");
}

impl SettingsRig {
    fn bad_number_declaration(&self) -> (String, ConfigDeclareRequest) {
        let module = "sample-extra".to_owned();
        let mut declaration = ConfigDeclareRequest::clone(
            &self.owner.lock().unwrap().declarations[&ConnectionId::new(10)].1,
        );
        declaration.schema["properties"]["limit"]["maximum"] = json!(u64::MAX);
        declaration.user_file = self
            .root
            .join("cortexkit/sample-extra.jsonc")
            .to_string_lossy()
            .into_owned();
        (module, declaration)
    }

    pub(crate) fn inject_bad_number_declaration(&self) {
        // Reproduce an already-stored declaration without relying on admission.
        let (module, declaration) = self.bad_number_declaration();
        std::fs::write(
            &declaration.user_file,
            br#"{"limit":6,"credential":{"vault_ref":"sample-reference"}}"#,
        )
        .unwrap();
        let connection = ConnectionId::new(11);
        let mut state = self.owner.lock().unwrap();
        state.declarations.insert(
            connection,
            (module.clone(), std::sync::Arc::new(declaration)),
        );
        state.active_declarations.insert(module, connection);
    }

    pub(crate) fn new() -> Self {
        let root = cortexkit_test_support::ScratchDir::new("settings-reads");
        std::fs::create_dir_all(root.join("store")).unwrap();
        std::fs::create_dir_all(root.join("cortexkit")).unwrap();
        std::fs::write(root.join("subc.jsonc"), br#"{"version":1,"modules":{}}"#).unwrap();
        let owner = std::sync::Arc::new(RuntimeOwner::new(
            "settings".into(),
            ConfigStore::open_digest_only_for_tests(
                crate::config_store::StoreRoot::from_service_definition(root.join("store"))
                    .unwrap(),
            ),
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: root.join("subc.jsonc"),
                config_home: root.to_path_buf(),
                projects: std::sync::Arc::new(crate::config_gate::capture::OfflineProjectRegistry),
            },
        ));
        let rig = Self { root, owner };
        rig.declare("sample-reader", 10, true);
        rig.write(br#"{"limit":4,"group":{"enabled":true},"credential":{"vault_ref":"sample-reference"}}"#);
        rig
    }

    pub(crate) fn declare(&self, module: &str, connection: u64, title: bool) {
        let mut schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","unevaluatedProperties":false,"x-ck-layers":["user"],"x-ck-apply":"live","properties":{
            "limit":{"type":"integer","description":"Result limit","default":2},
            "group":{"type":"object","unevaluatedProperties":false,"properties":{"enabled":{"type":"boolean","description":"Enable group","default":false}}},
            "credential":{"type":"object","description":"Credential reference","x-ck-kind":"credential_ref","x-ck-required":true}
        }});
        if title {
            schema["title"] = json!("Sample reader");
        }
        self.owner
            .declare(
                ConnectionId::new(connection),
                module,
                ConfigDeclareRequest::new(
                    schema,
                    self.root
                        .join(format!("cortexkit/{module}.jsonc"))
                        .to_string_lossy(),
                    vec![],
                ),
                true,
            )
            .unwrap();
    }

    pub(crate) fn write(&self, bytes: &[u8]) {
        std::fs::write(self.root.join("cortexkit/sample-reader.jsonc"), bytes).unwrap();
    }

    pub(crate) fn stamp(&self) {
        self.stamp_reviewed(true);
    }

    fn stamp_reviewed(&self, reviewed: bool) {
        let mut prepared = self.owner.prepare(PlanKind::Stamp).unwrap();
        if !reviewed {
            prepared.review_modules.clear();
        }
        let plan = self.owner.finish_plan(prepared, daemon_review).unwrap();
        self.approve(&plan);
    }

    pub(crate) fn approve(&self, plan: &subc_control::config::ConfigPlanView) {
        let facts = ApprovalFacts {
            connection: 7,
            owner_uid: true,
            desktop_app: true,
            attested_operator_app: true,
            os_prompt_available: true,
            phone: None,
            caller: crate::caller_identity::CallerIdentity::default(),
        };
        self.owner
            .desktop_view_delivered(ConnectionId::new(7), plan)
            .unwrap();
        let challenge = self.owner.begin_approval(&plan.digest, &facts).unwrap();
        self.owner
            .finish_approval(
                challenge.attempt(),
                &facts,
                ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
                1,
            )
            .unwrap();
    }

    pub(crate) fn activate(&self) {
        self.activate_generation(1);
    }

    pub(crate) fn activate_generation(&self, generation: u64) {
        self.owner
            .lock()
            .unwrap()
            .store
            .record_delivery(
                &crate::config_store::Tuple {
                    module: "sample-reader".into(),
                    project: None,
                },
                generation,
                true,
            )
            .unwrap();
    }

    pub(crate) fn edit_limit(&self, limit: u64) -> Vec<u8> {
        let edit = serde_json::from_value(json!({
            "module_id":"sample-reader", "layer":"user", "path":"/limit", "set":limit
        }))
        .unwrap();
        let prepared = self
            .owner
            .prepare_edits(BTreeMap::from([("sample-reader".into(), 1)]), vec![edit])
            .unwrap();
        let captured = &prepared.candidate.modules["sample-reader"];
        let fields = crate::config_gate::review::expected_fields(
            "sample-reader",
            &captured.schema,
            prepared.bases.get("sample-reader"),
            prepared.base_schemas.get("sample-reader"),
            &captured.view,
        )
        .unwrap()
        .into_values()
        .collect();
        let bytes = captured.file.bytes.clone().unwrap();
        let view = self
            .owner
            .finish_plan(prepared, |old, new| {
                let mut changeset = daemon_review(old, new)?;
                changeset.fields = fields;
                Ok(changeset)
            })
            .unwrap();
        self.approve(&view);
        bytes
    }

    fn show(&self, through: Option<ConfigThrough>) -> Value {
        serde_json::to_value(
            self.owner
                .settings_show(
                    BTreeSet::new(),
                    "sample-reader".into(),
                    through,
                    &BTreeSet::new(),
                    "linux",
                )
                .unwrap(),
        )
        .unwrap()
    }
    fn modules(&self) -> Value {
        serde_json::to_value(
            self.owner
                .settings_modules(BTreeSet::from(["sample-legacy".into()]))
                .unwrap(),
        )
        .unwrap()
    }

    fn row(&self, module: &str) -> Value {
        self.modules()["modules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["module_id"] == module)
            .unwrap()
            .clone()
    }
}

#[tokio::test]
async fn declared_stamped_view_diagnoses_approved_bytes_not_live_file_or_old_defaults() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let mut declaration = ConfigDeclareRequest::clone(
        &rig.owner.lock().unwrap().declarations[&ConnectionId::new(10)].1,
    );
    declaration.schema["properties"]["limit"] =
        json!({"type":"string","description":"A limit","default":"small"});
    // The live file has the new type, but the approved file still has a number.
    rig.write(br#"{"limit":"small","group":{"enabled":true},"credential":{"vault_ref":"sample-reference"}}"#);
    let connection = ConnectionId::new(11);
    rig.owner
        .declare(connection, "sample-reader", declaration.clone(), true)
        .unwrap();
    let problems = rig
        .owner
        .declared_view_problems("sample-reader".into(), declaration)
        .await;
    let [problem] = problems.view_problems.as_slice() else {
        panic!("{problems:?}")
    };
    assert_eq!(problem.pointer.as_deref(), Some("/limit"));
    assert_eq!(problem.code, "value_invalid");
    let reply = rig
        .owner
        .module_get(connection, "sample-reader", ConfigGetRequest::new())
        .unwrap();
    assert!(reply.declaration_pending.is_some());
    assert_eq!(reply.active.unwrap().effective["limit"], 4);
}

#[test]
fn config_settings_missing_review_record_requires_rereview() {
    let rig = SettingsRig::new();
    rig.stamp_reviewed(false);
    let reader = rig.row("sample-reader");
    assert_eq!(reader["status"], "needs_rereview");
    assert_eq!(
        reader["status_reason"],
        "The admitted program awaits configuration review."
    );
}

#[test]
fn config_cpu_settings_revision_tracks_declarations_plans_and_ungated_ids() {
    let rig = SettingsRig::new();
    let mut changes = rig.owner.subscribe_settings();
    rig.declare("sample-reader", 11, false);
    assert!(changes.has_changed().unwrap(), "active declaration changed");
    changes.borrow_and_update();

    // A small stand-in program: a debug test binary can exceed the 512 MiB hash
    // limit that capture enforces on covered programs.
    let program = rig.root.join("sample-legacy-program");
    std::fs::write(&program, b"sample program").unwrap();
    std::fs::write(
        rig.root.join("subc.jsonc"),
        json!({"version":1,"modules":{"sample-legacy":{
            "program":program,"enabled":false,"protocol":"none"
        }}})
        .to_string(),
    )
    .unwrap();
    // Preparing the review updates the ungated list shown by `config.status`
    // before a pending plan exists, so this checks the ungated IDs separately.
    let prepared = rig.owner.prepare(PlanKind::Stamp).unwrap();
    assert!(changes.has_changed().unwrap(), "ungated IDs changed");
    changes.borrow_and_update();
    assert_eq!(rig.row("sample-legacy")["status"], "ungated");

    let plan = rig.owner.finish_plan(prepared, daemon_review).unwrap();
    assert!(changes.has_changed().unwrap(), "pending plan was published");
    changes.borrow_and_update();
    rig.owner.plan_discard(&plan.digest).unwrap();
    assert!(changes.has_changed().unwrap(), "pending plan was removed");
}

#[test]
fn config_settings_unstamped_files_and_stamped_approved_values_are_distinct() {
    let rig = SettingsRig::new();
    let direct = rig.show(None);
    assert_eq!(direct["stamped"], false);
    assert_eq!(direct["base_generation"], 0);
    assert_eq!(direct["effective"]["limit"], 4);
    assert_eq!(
        direct["effective"]["credential"]["vault_ref"],
        "sample-reference"
    );
    assert_eq!(rig.modules()["stamped"], false);
    rig.stamp();
    rig.write(br#"{"limit":99,"credential":{"vault_ref":"unreviewed-reference"}}"#);
    let approved = rig.show(None);
    assert_eq!(approved["stamped"], true);
    assert_eq!(approved["base_generation"], 1);
    assert_eq!(approved["effective"], direct["effective"]);
    assert_eq!(approved["layers"], direct["layers"]);
    let encoded = serde_json::to_string(&approved).unwrap();
    assert!(!encoded.contains("unreviewed-reference"));
    assert!(!encoded.contains("bytes"));
    assert!(!encoded.contains(".jsonc"));
}

#[test]
fn config_settings_layers_sources_and_through_default_user_workspace() {
    let rig = SettingsRig::new();
    rig.stamp();
    let full = rig.show(None);
    assert_eq!(full["layers"][0]["layer"], "default");
    assert_eq!(
        full["layers"][0]["document"],
        json!({"limit":2,"group":{"enabled":false}})
    );
    assert_eq!(full["layers"][1]["layer"], "user");
    assert_eq!(
        full["sources"],
        json!({"/limit":"user","/group/enabled":"user","/credential":"user"})
    );
    let default = rig.show(Some(ConfigThrough::Default));
    assert_eq!(default["layers"].as_array().unwrap().len(), 1);
    assert_eq!(default["effective"], full["layers"][0]["document"]);
    assert_eq!(
        default["sources"],
        json!({"/limit":"default","/group/enabled":"default"})
    );
    for through in [ConfigThrough::User, ConfigThrough::Workspace] {
        let truncated = rig.show(Some(through));
        assert_eq!(truncated["effective"], full["effective"]);
        assert_eq!(truncated["layers"], full["layers"]);
    }
}

#[test]
fn config_settings_schema_annotations_titles_ungated_and_refusals() {
    let rig = SettingsRig::new();
    let response = rig
        .owner
        .settings_schema(
            BTreeSet::new(),
            "sample-reader".into(),
            &BTreeSet::new(),
            "linux",
        )
        .unwrap();
    let ConfigControlResponse::Schema {
        schema: admitted,
        schema_digest,
        ..
    } = response
    else {
        panic!()
    };
    let normalized = Schema::new(admitted.clone()).unwrap();
    assert_eq!(normalized.digest().unwrap(), schema_digest);
    assert_eq!(admitted["x-ck-layers"], json!(["user"]));
    assert_eq!(
        admitted["properties"]["credential"]["x-ck-kind"],
        "credential_ref"
    );
    assert_eq!(
        rig.row("sample-legacy"),
        json!({"module_id":"sample-legacy","gated":false,"status":"ungated"})
    );
    assert_eq!(rig.row("sample-reader")["display_name"], "Sample reader");
    for (module, code) in [
        ("missing", "unknown_module"),
        ("sample-legacy", "module_ungated"),
    ] {
        let known = BTreeSet::from(["sample-legacy".into()]);
        assert_eq!(
            rig.owner
                .settings_schema(known.clone(), module.into(), &BTreeSet::new(), "linux")
                .unwrap_err()
                .code,
            code
        );
        assert_eq!(
            rig.owner
                .settings_show(known, module.into(), None, &BTreeSet::new(), "linux")
                .unwrap_err()
                .code,
            code
        );
    }
    rig.declare("sample-untitled", 11, false);
    assert!(
        !serde_json::to_string(&rig.owner.settings_modules(BTreeSet::new()).unwrap())
            .unwrap()
            .contains("sample-untitled\",\"display_name")
    );
}

#[test]
fn config_settings_status_priority_and_real_drift_sources() {
    assert_eq!(
        settings_status(true, true, true, true, true, true, true),
        "failed_delivery"
    );
    assert_eq!(
        settings_status(true, false, true, false, true, false, false),
        "needs_rereview"
    );
    assert_eq!(
        settings_status(true, false, false, true, true, false, false),
        "pending_activation"
    );
    assert_eq!(
        settings_status(true, false, false, false, true, true, false),
        "write_back_behind"
    );
    assert_eq!(
        settings_status(true, false, false, false, false, true, true),
        "pending_proposal"
    );
    assert_eq!(
        settings_status(false, true, true, true, true, true, true),
        "ungated"
    );
    let rig = SettingsRig::new();
    assert_eq!(rig.row("sample-reader")["status"], "adopted");
    rig.stamp();
    // A newly stamped generation waits for activation, which outranks file drift.
    assert_eq!(rig.row("sample-reader")["status"], "pending_activation");
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(
            &crate::config_store::Tuple {
                module: "sample-reader".into(),
                project: None,
            },
            1,
            true,
        )
        .unwrap();
    assert_eq!(rig.row("sample-reader")["status"], "adopted");
    rig.write(
        br#"{ "limit":4,"group":{"enabled":true},"credential":{"vault_ref":"sample-reference"}}"#,
    );
    assert_eq!(rig.row("sample-reader")["status"], "formatting_only");
    rig.write(br#"{"limit":5,"credential":{"vault_ref":"sample-reference"}}"#);
    assert_eq!(rig.row("sample-reader")["status"], "pending_proposal");
}

#[test]
fn config_settings_failed_delivery_reason_and_missing_approved_view() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.owner
        .lock()
        .unwrap()
        .store
        .record_delivery(
            &crate::config_store::Tuple {
                module: "sample-reader".into(),
                project: None,
            },
            1,
            false,
        )
        .unwrap();
    let reader = rig.row("sample-reader");
    assert_eq!(reader["status"], "failed_delivery");
    assert_eq!(reader["status_reason"], "Generation 1 failed delivery.");
    rig.declare("sample-unapproved", 11, false);
    assert_eq!(
        rig.owner
            .settings_show(
                BTreeSet::new(),
                "sample-unapproved".into(),
                None,
                &BTreeSet::new(),
                "linux"
            )
            .unwrap_err()
            .code,
        "config_gated"
    );
}

#[test]
fn config_settings_module_base_uses_latest_retained_tuple_not_global_generation() {
    let rig = SettingsRig::new();
    rig.stamp();
    let mut body = rig.owner.lock().unwrap().checked_body().unwrap().clone();
    assert_eq!(
        crate::config_gate::module_base_generation(&body, "sample-reader"),
        1
    );
    let mut unrelated = body.generations[&1].clone();
    unrelated.generation.id = 2;
    unrelated.tuples = BTreeSet::from([crate::config_store::Tuple {
        module: "another-sample".into(),
        project: None,
    }]);
    body.generations.insert(2, unrelated);
    assert_eq!(
        crate::config_gate::module_base_generation(&body, "sample-reader"),
        1
    );
    let mut latest = body.generations[&1].clone();
    latest.generation.id = 3;
    latest.kind = crate::config_store::CommitKind::Development;
    body.generations.insert(3, latest);
    assert_eq!(
        crate::config_gate::module_base_generation(&body, "sample-reader"),
        3
    );
    assert_eq!(
        crate::config_gate::module_base_generation(&body, "absent"),
        0
    );
    body.stamped = false;
    assert_eq!(
        crate::config_gate::module_base_generation(&body, "sample-reader"),
        0
    );
}

#[test]
fn config_settings_pending_file_plan_uses_creation_order_and_ignores_edits() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.write(br#"{"limit":5,"credential":{"vault_ref":"sample-reference"}}"#);
    let first = rig
        .owner
        .finish_plan(rig.owner.prepare(PlanKind::Change).unwrap(), daemon_review)
        .unwrap();
    rig.write(br#"{"limit":6,"credential":{"vault_ref":"sample-reference"}}"#);
    let second = rig
        .owner
        .finish_plan(rig.owner.prepare(PlanKind::Change).unwrap(), daemon_review)
        .unwrap();
    assert_ne!(first.digest, second.digest);
    assert_eq!(rig.show(None)["pending_plan"], json!(second.digest));
    let edit = serde_json::from_value(json!({
        "module_id":"sample-reader", "layer":"user", "path":"/limit", "set":8
    }))
    .unwrap();
    let prepared = rig
        .owner
        .prepare_edits(BTreeMap::from([("sample-reader".into(), 1)]), vec![edit])
        .unwrap();
    let edited = rig.owner.finish_plan(prepared, daemon_review).unwrap();
    assert_ne!(edited.digest, second.digest);
    assert_eq!(rig.show(None)["pending_plan"], json!(second.digest));
    rig.owner.plan_discard(&second.digest).unwrap();
    assert_eq!(rig.show(None)["pending_plan"], json!(first.digest));
    rig.owner.lock().unwrap().gate.expire_plan(&first.digest);
    assert!(rig.show(None).get("pending_plan").is_none());
}

/// An app looks for the one plan that waits. A second digest hides the change from it.
#[test]
fn config_settings_names_no_plan_that_is_over_or_turns_protection_on() {
    let rig = SettingsRig::new();
    // A first try to turn protection on that nobody answered, with other settings.
    rig.write(br#"{"limit":4,"credential":{"vault_ref":"sample-reference"}}"#);
    let tried = rig
        .owner
        .finish_plan(rig.owner.prepare(PlanKind::Stamp).unwrap(), daemon_review)
        .unwrap();
    assert!(rig.show(None).get("pending_plan").is_none());
    rig.write(br#"{"limit":3,"credential":{"vault_ref":"sample-reference"}}"#);
    rig.stamp();
    assert!(rig
        .owner
        .lock()
        .unwrap()
        .gate
        .plans
        .contains_key(&tried.digest));
    assert!(rig.show(None).get("pending_plan").is_none());
    assert!(rig.row("sample-reader").get("pending_plan").is_none());

    rig.write(br#"{"limit":5,"credential":{"vault_ref":"sample-reference"}}"#);
    let change = rig
        .owner
        .finish_plan(rig.owner.prepare(PlanKind::Change).unwrap(), daemon_review)
        .unwrap();
    rig.owner
        .finish_plan(rig.owner.prepare(PlanKind::Unstamp).unwrap(), daemon_review)
        .unwrap();
    assert_eq!(rig.show(None)["pending_plan"], json!(change.digest));
    assert_eq!(
        rig.row("sample-reader")["pending_plan"],
        json!(change.digest)
    );
}

#[test]
fn config_settings_written_back_edit_is_adopted_without_file_proposal() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let bytes = rig.edit_limit(8);
    rig.activate_generation(2);
    assert_eq!(
        std::fs::read(rig.root.join("cortexkit/sample-reader.jsonc")).unwrap(),
        bytes
    );
    assert_eq!(rig.show(None)["effective"]["limit"], 8);
    assert_eq!(rig.show(None)["base_generation"], 2);
    assert_eq!(rig.row("sample-reader")["status"], "adopted");
    assert_eq!(rig.owner.polled_status().unwrap().pending_proposals, 0);
    rig.owner.observe_file_proposal().unwrap();
    assert!(rig
        .owner
        .lock()
        .unwrap()
        .store
        .body()
        .unwrap()
        .proposal
        .is_none());
    assert_eq!(rig.owner.status().unwrap().pending_proposals, 0);
    rig.owner.prepare(PlanKind::Change).unwrap();
    assert!(rig
        .owner
        .lock()
        .unwrap()
        .store
        .body()
        .unwrap()
        .proposal
        .is_none());
    assert!(rig.show(None).get("pending_plan").is_none());

    let mut formatted = bytes.clone();
    formatted.push(b'\n');
    rig.write(&formatted);
    assert_eq!(rig.row("sample-reader")["status"], "write_back_behind");
    assert_eq!(rig.owner.status().unwrap().pending_proposals, 1);
    rig.write(&bytes);
    assert_eq!(rig.row("sample-reader")["status"], "adopted");
    assert_eq!(rig.owner.status().unwrap().pending_proposals, 0);
}

#[test]
fn settings_poll_verifies_the_store_once() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    rig.edit_limit(8);
    rig.activate_generation(2);
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    rig.owner
        .lock()
        .unwrap()
        .store
        .observe_io_threads(events.clone());

    rig.owner
        .observe_settings_modules(BTreeSet::new())
        .unwrap()
        .unwrap();
    let hashes = events
        .lock()
        .unwrap()
        .iter()
        .filter(|(operation, _)| *operation == "store_hash")
        .count();
    eprintln!("one settings poll: store_hash={hashes}");
    assert_eq!(hashes, 1, "full store verifications in one settings poll");
}

#[test]
fn settings_idle_file_probe_does_not_verify_store_and_detects_file_changes() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let observed = rig
        .owner
        .observe_settings(BTreeSet::new(), true)
        .unwrap()
        .unwrap();
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    rig.owner
        .lock()
        .unwrap()
        .store
        .observe_io_threads(events.clone());
    assert!(!observed.files.needs_observation());
    rig.write(b"{");
    assert!(observed.files.needs_observation());
    assert!(
        events.lock().unwrap().is_empty(),
        "a file probe must not read store authority"
    );
}

#[test]
fn settings_file_probe_retries_outstanding_write_back_without_a_file_change() {
    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    rig.edit_limit(8);
    rig.activate_generation(2);
    rig.write(br#"{"limit":99,"credential":{"vault_ref":"sample-reference"}}"#);
    let observed = rig
        .owner
        .observe_settings(BTreeSet::new(), true)
        .unwrap()
        .unwrap();
    assert!(observed.files.needs_observation());
}
