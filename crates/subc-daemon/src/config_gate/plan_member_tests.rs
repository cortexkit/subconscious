use super::Rig;
use crate::config_gate::{
    daemon_settings, debug_assert_classified_apply_plan, runtime::daemon_review, ConfigGate,
    PlanKind,
};
use crate::config_gate::{runtime::RuntimeOwner, CapturedInput, GateSnapshot, InputKey};
use crate::config_store::{CommitKind, ConfigStore, HistoryEntry, StoreRoot, StoreState};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use subc_config::{ApprovalChannel, Changeset, PlanMember};
use subc_control::config::{ConfigEdit, ConfigPlanRefusal, SafetyLevel};

const EXPECTED: [(&str, PlanMember); 22] = [
    ("previous", PlanMember::Bookkeeping),
    ("snapshot", PlanMember::Bookkeeping),
    ("reviewed_programs", PlanMember::Bookkeeping),
    ("edit_plan", PlanMember::Bookkeeping),
    ("tuple_targets", PlanMember::Bookkeeping),
    ("project_approval_digests", PlanMember::Bookkeeping),
    ("fleet_records", PlanMember::Bookkeeping),
    ("level_before", PlanMember::Bookkeeping),
    ("operation", PlanMember::Shown),
    ("rollback_to", PlanMember::Shown),
    ("policy_root_ledger", PlanMember::Bookkeeping),
    ("setting_notes", PlanMember::Bookkeeping),
    ("module_transitions", PlanMember::Shown),
    ("review", PlanMember::Shown),
    ("rollback_programs", PlanMember::Shown),
    ("project_file_approvals", PlanMember::Shown),
    ("level_plan", PlanMember::Shown),
    ("replaces_invalid_layer", PlanMember::Shown),
    ("edit_refusals", PlanMember::Refusal),
    ("project_refusals", PlanMember::Refusal),
    ("stamp_refusals", PlanMember::Refusal),
    ("rollback_refusals", PlanMember::Refusal),
];

fn vector_files(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            vector_files(&path, files);
        } else if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("json" | "jsonl")
        ) {
            files.push(path);
        }
    }
}

fn find_apply_plans<'a>(value: &'a Value, found: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "apply_plan" {
                    found.push(child);
                }
                find_apply_plans(child, found);
            }
        }
        Value::Array(items) => {
            for item in items {
                find_apply_plans(item, found);
            }
        }
        _ => {}
    }
}

#[test]
fn published_apply_plan_members_are_classified() {
    for (name, group) in EXPECTED {
        assert_eq!(subc_config::plan_member(name), Some(group), "{name}");
    }

    let vectors = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors");
    let mut folders: Vec<_> = std::fs::read_dir(&vectors)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    folders.sort();
    assert!(
        !folders.is_empty(),
        "no vector folders found in {vectors:?}"
    );

    let mut per_folder: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_names = BTreeSet::new();
    for folder in folders {
        let folder_name = folder.file_name().unwrap().to_str().unwrap().to_owned();
        // These samples show the request around a plan. The plan inside is a stand-in.
        if folder_name == "consent-waits-v1" {
            continue;
        }
        let mut files = Vec::new();
        vector_files(&folder, &mut files);
        files.sort();
        for file in files {
            let bytes = std::fs::read(&file).unwrap();
            let documents: Vec<Value> =
                if file.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                    std::str::from_utf8(&bytes)
                        .unwrap()
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .map(|line| serde_json::from_str(line).unwrap())
                        .collect()
                } else {
                    vec![serde_json::from_slice(&bytes).unwrap()]
                };
            for document in &documents {
                let mut plans = Vec::new();
                find_apply_plans(document, &mut plans);
                for apply_plan in plans {
                    assert!(
                        apply_plan.is_null() || apply_plan.is_object(),
                        "{}: apply_plan is neither null nor an object: {apply_plan}",
                        file.display()
                    );
                    let Some(members) = apply_plan.as_object() else {
                        continue;
                    };
                    *per_folder.entry(folder_name.clone()).or_insert(0) += 1;
                    for name in members.keys() {
                        seen_names.insert(name.clone());
                        let group = subc_config::plan_member(name);
                        assert!(
                            group.is_some(),
                            "{}: unclassified top-level apply_plan member {name}",
                            file.display()
                        );
                    }
                }
            }
        }
    }

    assert!(
        per_folder.get("config-settings-v1").copied().unwrap_or(0) > 0,
        "no apply_plan found in vectors/config-settings-v1: {per_folder:?}"
    );
    assert!(
        per_folder.get("config-stamp-v1").copied().unwrap_or(0) > 0,
        "no apply_plan found in vectors/config-stamp-v1: {per_folder:?}"
    );
    for name in seen_names {
        assert!(
            EXPECTED.iter().any(|(expected, _)| *expected == name),
            "published apply_plan member {name} is missing from the expected member table"
        );
    }
}

fn edit_refusal_plan(owner: &RuntimeOwner) -> subc_control::config::ConfigPlanView {
    let edit: ConfigEdit = serde_json::from_value(json!({
        "module_id": "a", "layer": "user", "path": "/limit", "set": null
    }))
    .unwrap();
    let generation = {
        let mut state = owner.lock().unwrap();
        crate::config_gate::module_base_generation(state.store.body().unwrap(), "a")
    };
    let prepared = owner
        .prepare_edits(BTreeMap::from([("a".to_owned(), generation)]), vec![edit])
        .unwrap();
    owner.finish_plan(prepared, daemon_review).unwrap()
}

#[tokio::test]
async fn refusal_members_block_config_apply() {
    // `config.apply` first tries the unstamped edit path (`apply_control_edits` /
    // `apply_unstamped_edits`) and otherwise asks for approval through
    // `begin_apply_approval` (which `begin_approval` also calls). Both reject a
    // plan whose `view.refusals` is non-empty with `plan_refused`. A capture-refused
    // project view is never registered in `gate.plans`, so nothing can apply it.
    let mut covered = BTreeSet::new();

    // 1. edit_refusals on a stored plan.
    {
        let rig = Rig::new();
        std::fs::write(
            rig.path.join("cortexkit/a.jsonc"),
            br#"{"credential":{"vault_ref":"sample-ref"},"limit":1}"#,
        )
        .unwrap();
        let owner = std::sync::Arc::new(rig.owner("plan-member-edit-refusals"));
        rig.declare(&owner, 10);
        rig.stamp(&owner);
        let view = edit_refusal_plan(&owner);
        let apply_plan = &view.plan.changeset.apply_plan;
        assert!(apply_plan.get("edit_refusals").is_some(), "{apply_plan}");
        assert_eq!(
            subc_config::plan_member("edit_refusals"),
            Some(PlanMember::Refusal)
        );
        assert!(!view.refusals.is_empty());
        let error = owner
            .apply_control_edits(view.digest.clone(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, "plan_refused", "{error}");
        let error = owner
            .begin_approval(&view.digest, &Rig::facts())
            .unwrap_err();
        assert_eq!(error.code, "plan_refused", "{error}");
        covered.insert("edit_refusals");
    }

    // 2. stamp_refusals on a stamp plan refused by unreadable daemon settings.
    {
        let rig = Rig::new();
        std::fs::write(
            rig.path.join("cortexkit/a.jsonc"),
            br#"{"credential":{"vault_ref":"sample-ref"},"limit":1}"#,
        )
        .unwrap();
        let owner = std::sync::Arc::new(rig.owner("plan-member-stamp-refusals"));
        rig.declare(&owner, 10);
        std::fs::write(
            rig.path.join("cortexkit/daemon.jsonc"),
            br#"{"confirm_module_control":"not a boolean"}"#,
        )
        .unwrap();
        let prepared = owner.prepare(PlanKind::Stamp).unwrap();
        let view = owner.finish_plan(prepared, daemon_review).unwrap();
        let apply_plan = &view.plan.changeset.apply_plan;
        assert!(
            apply_plan["stamp_refusals"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{apply_plan}"
        );
        assert_eq!(
            subc_config::plan_member("stamp_refusals"),
            Some(PlanMember::Refusal)
        );
        assert!(!view.refusals.is_empty());
        let error = owner
            .begin_approval(&view.digest, &Rig::facts())
            .unwrap_err();
        assert_eq!(error.code, "plan_refused", "{error}");
        assert_eq!(
            owner.lock().unwrap().store.status().state,
            StoreState::Unstamped
        );
        covered.insert("stamp_refusals");
    }

    // 3. rollback_refusals when the rollback target holds daemon settings this
    // binary cannot validate against its built-in daemon settings schema.
    {
        let rig = Rig::new();
        std::fs::write(
            rig.path.join("cortexkit/a.jsonc"),
            br#"{"credential":{"vault_ref":"sample-ref"},"limit":1}"#,
        )
        .unwrap();
        std::fs::write(
            rig.path.join("cortexkit/daemon.jsonc"),
            br#"{"confirm_module_control":true}"#,
        )
        .unwrap();
        let owner = std::sync::Arc::new(rig.owner("plan-member-rollback-refusals"));
        rig.declare(&owner, 10);
        rig.stamp(&owner);

        let bad_bytes = br#"{"confirm_module_control":"not a boolean"}"#;
        let target = {
            let mut state = owner.lock().unwrap();
            let body = state.store.body().unwrap();
            let base = body.generations[&body.last_generation].clone();
            let mut snapshot = GateSnapshot::from_store(&base.configuration).unwrap();
            let mut delivery = base.delivery.clone().unwrap();
            let declared = state.daemon_declaration.clone();
            let layer = subc_protocol::config::ConfigLayerSnapshot::file(
                "daemon",
                subc_protocol::config::ConfigLayer::User,
                &declared.user_file,
                Some(bad_bytes.to_vec()),
            );
            let effective: Value = serde_json::from_slice(bad_bytes).unwrap();
            delivery.modules.insert(
                "daemon".into(),
                subc_protocol::config::ConfigView::new(
                    0,
                    effective.clone(),
                    BTreeMap::new(),
                    vec![layer],
                    subc_protocol::config::ConfigStatus::Active,
                ),
            );
            let user_key = daemon_settings::user_key(&owner.capturer);
            snapshot.inputs.insert(
                user_key,
                CapturedInput {
                    state: subc_config::InputState::Present {
                        digest: subc_config::raw_digest(bad_bytes),
                    },
                    value: subc_config::RecordedValue::new(effective),
                },
            );
            let configuration = snapshot.to_store().unwrap();
            let mut generation = subc_config::Generation::new(
                0,
                ApprovalChannel::AttestedDesktop,
                subc_config::raw_digest(b"rollback-refusals-generation"),
                subc_config::InputVector::new(BTreeMap::new()),
                Changeset::new(),
            );
            generation.declaration_digests = base.generation.declaration_digests.clone();
            let entry = HistoryEntry {
                generation,
                kind: CommitKind::Approved,
                approval_id: "rollback-refusals-target".into(),
                outcome: "approved".into(),
                tuples: base.tuples.clone(),
                project_outcomes: BTreeMap::new(),
                configuration: configuration.clone().into(),
                delivery: Some(delivery),
            };
            state
                .store
                .commit_generation(entry, configuration.clone(), configuration, 2)
                .unwrap()
        };

        let prepared = owner.prepare(PlanKind::Rollback(target)).unwrap();
        let view = owner.finish_plan(prepared, daemon_review).unwrap();
        let apply_plan = &view.plan.changeset.apply_plan;
        assert!(
            apply_plan["rollback_refusals"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "{apply_plan}"
        );
        assert_eq!(
            subc_config::plan_member("rollback_refusals"),
            Some(PlanMember::Refusal)
        );
        assert!(!view.refusals.is_empty());
        let error = owner
            .begin_approval(&view.digest, &Rig::facts())
            .unwrap_err();
        assert_eq!(error.code, "plan_refused", "{error}");
        assert_eq!(
            owner.lock().unwrap().store.body().unwrap().last_generation,
            target
        );
        covered.insert("rollback_refusals");
    }

    // 4. project_refusals: a capture-refused view that is never registered for apply.
    {
        let rig = Rig::new();
        let owner = std::sync::Arc::new(rig.owner("plan-member-project-refusals"));
        let refusal: ConfigPlanRefusal = serde_json::from_value(json!({
            "module_id": "a", "project_id": "P", "path": "/limit",
            "code": "value_invalid", "message": "refused for test"
        }))
        .unwrap();
        let mut capture = crate::config_gate::capture_plan::CapturePlan::default();
        capture.refusals.push(refusal);
        let view = capture
            .refused_view(
                "plan-member-test",
                1,
                1,
                subc_config::InputVector::new(BTreeMap::new()),
            )
            .unwrap();
        let apply_plan = &view.plan.changeset.apply_plan;
        assert_eq!(
            apply_plan
                .as_object()
                .map(|map| map.keys().cloned().collect::<Vec<_>>()),
            Some(vec!["project_refusals".to_owned()])
        );
        assert_eq!(
            subc_config::plan_member("project_refusals"),
            Some(PlanMember::Refusal)
        );
        assert!(!view.refusals.is_empty());
        assert!(owner
            .apply_control_edits(view.digest.clone(), None)
            .await
            .unwrap()
            .is_none());
        let error = owner
            .begin_approval(&view.digest, &Rig::facts())
            .unwrap_err();
        assert_eq!(error.code, "plan_unknown", "{error}");
        assert!(!owner.lock().unwrap().gate.plans.contains_key(&view.digest));
        covered.insert("project_refusals");
    }

    let expected_refusals: BTreeSet<&str> = EXPECTED
        .iter()
        .filter(|(_, group)| *group == PlanMember::Refusal)
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(covered, expected_refusals);
}

#[test]
fn stored_policy_root_ledger_member_is_classified() {
    fn captured(value: Value) -> CapturedInput {
        CapturedInput {
            state: subc_config::InputState::Present {
                digest: subc_config::raw_digest(&serde_json::to_vec(&value).unwrap()),
            },
            value: subc_config::RecordedValue::new(value),
        }
    }
    let mut inputs = BTreeMap::from([(InputKey::Daemon, captured(json!({"modules":{}})))]);
    inputs.insert(
        InputKey::Entry("a".into()),
        captured(json!({"reserved":true})),
    );
    inputs.insert(
        InputKey::Layer {
            module: "a".into(),
            path: "user".into(),
        },
        captured(json!(10)),
    );
    inputs.insert(
        InputKey::Declaration("a".into()),
        captured(json!({"schema":"approved"})),
    );
    inputs.insert(
        InputKey::Program {
            module: "a".into(),
            path: "/covered/program".into(),
        },
        captured(json!("program-v1")),
    );
    let root = cortexkit_test_support::ScratchDir::new("plan-member-ledger-checkpoint");
    std::fs::create_dir_all(root.join("store")).unwrap();
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(root.join("store")).unwrap(),
    );
    let mut gate = ConfigGate::new("plan-member-ledger-daemon".into());
    let current = GateSnapshot { inputs };
    let view = gate
        .plan(
            &mut store,
            PlanKind::Stamp,
            current.clone(),
            &current,
            |_, _| Ok(Changeset::new()),
        )
        .unwrap();
    let digest = view.digest.clone();
    let id = gate
        .commit(
            &digest,
            ApprovalChannel::AttestedDesktop,
            None,
            None,
            &mut store,
            &current,
            10,
            || Ok(()),
        )
        .unwrap();

    let body = store.body().unwrap();
    let committed = &body.generations[&id].generation.changeset.apply_plan;
    assert!(committed.get("policy_root_ledger").is_none(), "{committed}");
    // Older daemons added `policy_root_ledger` to the top-level `apply_plan` of a
    // committed generation after commit. A stored change set holding that member
    // must still pass classification and the debug assertion.
    let mut stored = committed.clone();
    stored["policy_root_ledger"] = json!({
        "digest": subc_config::raw_digest(b"ledger-checkpoint-row"),
        "row_count": 1,
    });
    assert_eq!(stored["policy_root_ledger"]["row_count"], 1, "{stored}");
    assert_eq!(
        subc_config::plan_member("policy_root_ledger"),
        Some(PlanMember::Bookkeeping)
    );
    for name in stored.as_object().unwrap().keys() {
        assert!(
            subc_config::plan_member(name).is_some(),
            "stored generation has unclassified apply_plan member {name}"
        );
    }
    debug_assert_classified_apply_plan(&stored);
}

fn assert_no_marker_in_value(value: &Value, marker: &str, context: &str) {
    if let Value::Object(map) = value {
        for (key, child) in map {
            if key == "file_error" && !child.is_null() {
                let serialized = serde_json::to_string(child).unwrap();
                assert!(
                    !serialized.contains(marker),
                    "{context}: file_error repeats the broken file's marker: {serialized}"
                );
            }
            if key == "file_errors" {
                if let Value::Array(rows) = child {
                    for row in rows {
                        let serialized = serde_json::to_string(row).unwrap();
                        assert!(
                            !serialized.contains(marker),
                            "{context}: file_errors repeats the broken file's marker: {serialized}"
                        );
                    }
                }
            }
            assert_no_marker_in_value(child, marker, context);
        }
    } else if let Value::Array(items) = value {
        for item in items {
            assert_no_marker_in_value(item, marker, context);
        }
    }
}

#[tokio::test]
async fn replaces_invalid_layer_sentences_never_repeat_broken_file() {
    const MARKER: &str = "marker_7f3a9c2e_zebra_4412";
    const NUM_MARKER: &str = "73829174650192837";

    let cases: [(&str, String, &str); 7] = [
        (
            "not json on marker line",
            format!("{{\n  \"confirm_module_control\": true,\n  broken line {MARKER}\n}}\n"),
            MARKER,
        ),
        (
            "duplicate key",
            format!("{{\"routine_actions\": \"{MARKER}\", \"routine_actions\": \"no_prompt\"}}"),
            MARKER,
        ),
        (
            "wrong type",
            format!("{{\"confirm_module_control\": \"{MARKER}\"}}"),
            MARKER,
        ),
        (
            "value outside allowed list",
            format!("{{\"settings_changes\": \"{MARKER}\"}}"),
            MARKER,
        ),
        (
            "number out of lossless range",
            format!("{{\"confirm_update_undo\": {NUM_MARKER}}}"),
            NUM_MARKER,
        ),
        (
            "number exponent out of range",
            format!("{{\"confirm_update_undo\": 1e999, \"note\": \"{MARKER}\"}}"),
            MARKER,
        ),
        (
            "unknown key beside marker",
            format!("{{\"unknown_setting\": \"{MARKER}\"}}"),
            MARKER,
        ),
    ];

    for (case, broken, marker) in cases {
        assert!(
            broken.contains(marker),
            "{case}: fixture must contain marker"
        );
        let rig = Rig::new();
        std::fs::write(
            rig.path.join("cortexkit/a.jsonc"),
            br#"{"credential":{"vault_ref":"sample-ref"},"limit":1}"#,
        )
        .unwrap();
        std::fs::write(
            rig.path.join("cortexkit/daemon.jsonc"),
            br#"{"routine_actions":"no_prompt"}"#,
        )
        .unwrap();
        let owner = std::sync::Arc::new(rig.owner("replaces-invalid-layer-marker"));
        rig.declare(&owner, 10);
        rig.stamp(&owner);

        let daemon_file = daemon_settings::path(&owner.capturer);
        std::fs::write(&daemon_file, broken.as_bytes()).unwrap();

        // Retain the broken bytes as the approved generation's daemon layer, as an
        // older binary's approved layer would be, so edit planning replaces it.
        {
            let mut state = owner.lock().unwrap();
            let body = state.store.body().unwrap();
            let mut snapshot = GateSnapshot::from_store(&body.approved).unwrap();
            let mut delivery = body.generations[&body.last_generation]
                .delivery
                .clone()
                .unwrap();
            let declared = state.daemon_declaration.clone();
            let layer = subc_protocol::config::ConfigLayerSnapshot::file(
                "daemon",
                subc_protocol::config::ConfigLayer::User,
                &declared.user_file,
                Some(broken.as_bytes().to_vec()),
            );
            let effective = serde_json::from_slice(broken.as_bytes()).unwrap_or(Value::Null);
            snapshot.inputs.insert(
                daemon_settings::user_key(&owner.capturer),
                CapturedInput {
                    state: subc_config::InputState::Present {
                        digest: subc_config::raw_digest(broken.as_bytes()),
                    },
                    value: subc_config::RecordedValue::new(effective.clone()),
                },
            );
            delivery.modules.insert(
                "daemon".into(),
                subc_protocol::config::ConfigView::new(
                    0,
                    effective,
                    BTreeMap::new(),
                    vec![layer],
                    subc_protocol::config::ConfigStatus::Active,
                ),
            );
            delivery.declarations.insert("daemon".into(), declared);
            let configuration = snapshot.to_store().unwrap();
            let entry = HistoryEntry {
                generation: subc_config::Generation::new(
                    0,
                    ApprovalChannel::AttestedDesktop,
                    subc_config::raw_digest(broken.as_bytes()),
                    subc_config::InputVector::new(BTreeMap::new()),
                    Changeset::new(),
                ),
                kind: CommitKind::Approved,
                approval_id: format!("broken-daemon-{case}"),
                outcome: "approved".into(),
                tuples: BTreeSet::from([crate::config_store::Tuple {
                    module: daemon_settings::DAEMON_SETTINGS_MODULE.into(),
                    project: None,
                }]),
                project_outcomes: BTreeMap::new(),
                configuration: configuration.clone().into(),
                delivery: Some(delivery),
            };
            state
                .store
                .commit_generation(entry, configuration.clone(), configuration, 2)
                .unwrap();
            owner.refresh_daemon_settings(&mut state);
        }

        let plans = owner
            .prepare_level(SafetyLevel::Balanced, "linux".into(), false)
            .await
            .unwrap();
        let views = owner
            .finish_level_plans(
                plans
                    .into_iter()
                    .map(|plan| (plan, Changeset::new()))
                    .collect(),
            )
            .unwrap();
        let repair = views
            .iter()
            .find(|view| view.plan.changeset.apply_plan["replaces_invalid_layer"].is_object())
            .unwrap_or_else(|| {
                panic!("{case}: no plan replacing the invalid daemon layer: {views:?}")
            });
        let replaces = &repair.plan.changeset.apply_plan["replaces_invalid_layer"];
        assert_eq!(replaces["module_id"], "daemon", "{case}: {replaces}");
        let sentence = replaces["file_error"]
            .as_str()
            .unwrap_or_else(|| panic!("{case}: file_error is not a string: {replaces}"));
        assert!(
            !sentence.contains(marker),
            "{case}: replaces_invalid_layer.file_error repeats the marker: {sentence}"
        );
        assert!(
            !serde_json::to_string(replaces).unwrap().contains(marker),
            "{case}: replaces_invalid_layer repeats the marker: {replaces}"
        );

        // Settings show, module list, safety levels and status replies all carry
        // file_error / file_errors text computed from the same broken file.
        let show = serde_json::to_value(
            owner
                .settings_show(
                    BTreeSet::new(),
                    daemon_settings::DAEMON_SETTINGS_MODULE.to_owned(),
                    None,
                    &BTreeSet::new(),
                    "linux",
                )
                .unwrap(),
        )
        .unwrap();
        assert!(
            show.get("file_error").is_some_and(|error| !error.is_null()),
            "{case}: settings_show returned no file_error: {show}"
        );
        assert_no_marker_in_value(&show, marker, &format!("{case} settings_show"));

        let modules =
            serde_json::to_value(owner.settings_modules(BTreeSet::new()).unwrap()).unwrap();
        assert_no_marker_in_value(&modules, marker, &format!("{case} settings_modules"));

        let levels = serde_json::to_value(owner.safety_levels("linux").unwrap()).unwrap();
        assert_no_marker_in_value(&levels, marker, &format!("{case} safety_levels"));

        if let Ok(status) = owner.polled_status() {
            let status = serde_json::to_value(status).unwrap();
            assert_no_marker_in_value(&status, marker, &format!("{case} status"));
        }
    }
}
