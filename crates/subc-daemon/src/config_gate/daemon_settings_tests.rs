use super::*;
use crate::config_gate::{ApprovalFacts, PresenceDecision};
use serde_json::{json, Value};
use std::sync::Arc;
use subc_control::config::{ConfigControlResponse, ConfigEdit, SafetyLevel};

struct Rig {
    root: cortexkit_test_support::ScratchDir,
    owner: Arc<RuntimeOwner>,
}

impl Rig {
    fn new(initial: Option<&str>) -> Self {
        let root = cortexkit_test_support::ScratchDir::new("built-in-daemon-settings");
        std::fs::create_dir_all(root.join("store")).unwrap();
        std::fs::create_dir_all(root.join("cortexkit")).unwrap();
        std::fs::write(root.join("subc.jsonc"), r#"{"version":1,"modules":{}}"#).unwrap();
        if let Some(initial) = initial {
            std::fs::write(root.join("cortexkit/daemon.jsonc"), initial).unwrap();
        }
        let owner = Self::open(&root);
        Self { root, owner }
    }

    fn open(root: &std::path::Path) -> Arc<RuntimeOwner> {
        Self::open_as(root, "daemon-settings-test")
    }

    fn open_as(root: &std::path::Path, incarnation: &str) -> Arc<RuntimeOwner> {
        Arc::new(RuntimeOwner::new(
            incarnation.into(),
            ConfigStore::open_digest_only_for_tests(
                crate::config_store::StoreRoot::from_service_definition(root.join("store"))
                    .unwrap(),
            ),
            ConfigCapturer {
                fleet: Default::default(),
                daemon_path: root.join("subc.jsonc"),
                config_home: root.to_path_buf(),
                projects: Arc::new(crate::config_gate::capture::OfflineProjectRegistry),
            },
        ))
    }

    fn write(&self, content: &str) {
        std::fs::write(self.root.join("cortexkit/daemon.jsonc"), content).unwrap();
    }

    fn view(&self, kind: PlanKind) -> ConfigPlanView {
        self.owner
            .finish_plan(self.owner.prepare(kind).unwrap(), daemon_review)
            .unwrap()
    }

    fn stamp(&self) {
        let view = self.view(PlanKind::Stamp);
        let facts = facts(true);
        self.owner
            .desktop_view_delivered(ConnectionId::new(facts.connection), &view)
            .unwrap();
        let challenge = self.owner.begin_approval(&view.digest, &facts).unwrap();
        self.owner
            .finish_approval(
                challenge.attempt(),
                &facts,
                ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
                1,
            )
            .unwrap();
    }

    fn show(&self) -> Value {
        serde_json::to_value(
            self.owner
                .settings_show(
                    BTreeSet::new(),
                    DAEMON_SETTINGS_MODULE.into(),
                    None,
                    &BTreeSet::new(),
                    "linux",
                )
                .unwrap(),
        )
        .unwrap()
    }

    fn levels(&self) -> Value {
        serde_json::to_value(self.owner.safety_levels("linux").unwrap()).unwrap()
    }

    async fn level(&self, level: SafetyLevel) -> Vec<ConfigPlanView> {
        let plans = self
            .owner
            .prepare_level(level, "linux".into())
            .await
            .unwrap();
        self.owner
            .finish_level_plans(
                plans
                    .into_iter()
                    .map(|plan| (plan, Changeset::new()))
                    .collect(),
            )
            .unwrap()
    }

    fn edit(&self, path: &str, value: Value) -> ConfigPlanView {
        let store = self.owner.lock().unwrap();
        let generation = crate::config_gate::module_base_generation(
            store.store.loaded_admission_state().1,
            DAEMON_SETTINGS_MODULE,
        );
        drop(store);
        let edit: ConfigEdit = serde_json::from_value(
            json!({"module_id": DAEMON_SETTINGS_MODULE, "layer":"user", "path":path, "set":value}),
        )
        .unwrap();
        let plan = self
            .owner
            .prepare_edits(
                BTreeMap::from([(DAEMON_SETTINGS_MODULE.into(), generation)]),
                vec![edit],
            )
            .unwrap();
        self.owner.finish_plan(plan, daemon_review).unwrap()
    }
}

fn declare_marked(rig: &Rig, module: &str, connection: u64) {
    let schema = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema", "type":"object",
        "unevaluatedProperties":false, "x-ck-layers":["user"], "x-ck-apply":"live",
        "properties":{"amount":{"type":"integer", "description":"Amount", "default":0, "x-ck-bound":"raise_only",
            "x-ck-safety":{"locked":{"value":100,"line":"Raise the amount"}}}}
    });
    rig.owner
        .declare(
            ConnectionId::new(connection),
            module,
            ConfigDeclareRequest::new(
                schema,
                rig.root
                    .join(format!("cortexkit/{module}.jsonc"))
                    .to_string_lossy(),
                vec![],
            ),
            true,
        )
        .unwrap();
}

fn legacy(rig: &Rig, bytes: &[u8]) -> u64 {
    use crate::config_gate::{CapturedInput, GateSnapshot, InputKey};
    use crate::config_store::{CommitKind, HistoryEntry, Tuple};
    let mut state = rig.owner.lock().unwrap();
    let body = state.store.body().unwrap();
    let mut snapshot = GateSnapshot::from_store(&body.approved).unwrap();
    let mut delivery = body.generations[&body.last_generation]
        .delivery
        .clone()
        .unwrap();
    let declared = state.daemon_declaration.clone();
    let layer = ConfigLayerSnapshot::file(
        "daemon",
        ConfigLayer::User,
        &declared.user_file,
        Some(bytes.to_vec()),
    );
    let effective: Value = serde_json::from_slice(bytes).unwrap();
    let input = |value| CapturedInput {
        state: subc_config::InputState::Present {
            digest: subc_config::raw_digest(bytes),
        },
        value: subc_config::RecordedValue::new(value),
    };
    snapshot.inputs.insert(
        daemon_settings::user_key(&rig.owner.capturer),
        input(effective.clone()),
    );
    snapshot.inputs.insert(
        InputKey::Declaration("daemon".into()),
        input(json!(declared)),
    );
    snapshot.inputs.insert(
        InputKey::Entry("daemon".into()),
        input(json!({"program":"old"})),
    );
    snapshot.inputs.insert(
        InputKey::Program {
            module: "daemon".into(),
            path: "/old".into(),
        },
        input(json!("old")),
    );
    delivery.modules.insert(
        "daemon".into(),
        ConfigView::new(
            0,
            effective,
            BTreeMap::new(),
            vec![layer],
            ConfigStatus::Active,
        ),
    );
    delivery.declarations.insert("daemon".into(), declared);
    let snapshot = snapshot.to_store().unwrap();
    let mut changeset = Changeset::new();
    changeset.apply_plan = json!({"reviewed_programs":{"daemon":"old"}});
    let entry = HistoryEntry {
        generation: subc_config::Generation::new(
            0,
            subc_config::ApprovalChannel::AttestedDesktop,
            subc_config::raw_digest(bytes),
            subc_config::InputVector::new(BTreeMap::new()),
            changeset,
        ),
        kind: CommitKind::Approved,
        approval_id: "old-settings".into(),
        outcome: "approved".into(),
        tuples: BTreeSet::from([Tuple {
            module: "daemon".into(),
            project: None,
        }]),
        project_outcomes: BTreeMap::new(),
        configuration: snapshot.clone(),
        delivery: Some(delivery),
    };
    let generation = state
        .store
        .commit_generation(entry, snapshot.clone(), snapshot, 2)
        .unwrap();
    rig.owner.refresh_daemon_settings(&mut state);
    generation
}

fn facts(desktop: bool) -> ApprovalFacts {
    ApprovalFacts {
        connection: 7,
        owner_uid: true,
        desktop_app: desktop,
        attested_operator_app: desktop,
        os_prompt_available: true,
        phone: None,
        caller: crate::caller_identity::CallerIdentity::default(),
    }
}

fn wire_begin(
    owner: &RuntimeOwner,
    view: &ConfigPlanView,
    facts: &ApprovalFacts,
) -> ApplyChallenge {
    if facts.attested_operator_app {
        owner
            .desktop_view_delivered(ConnectionId::new(facts.connection), view)
            .unwrap();
    }
    owner
        .begin_approval_inner(
            &view.digest,
            facts,
            None,
            Some(owner.next_settings_request_order()),
        )
        .unwrap()
}

#[test]
fn daemon_settings_defaults_schema_and_reserved_declaration() {
    let rig = Rig::new(None);
    assert_eq!(
        rig.show()["effective"],
        json!({
            "settings_changes":"prompt_loosening", "confirm_update_undo":false, "confirm_module_control":false,
            "routine_actions":"app_only", "dangerous_from_terminal":"prompt",
            "screen_reader_actions":"one_check_per_window", "question_details":false,
        })
    );
    let ConfigControlResponse::Modules { modules, stamped } =
        rig.owner.settings_modules(BTreeSet::new()).unwrap()
    else {
        panic!("modules response")
    };
    assert!(!stamped);
    assert_eq!(modules.len(), 1);
    assert_eq!(
        modules[0].display_name.as_deref(),
        Some("CortexKit service")
    );
    let reply = rig
        .owner
        .settings_schema(BTreeSet::new(), "daemon".into(), &BTreeSet::new(), "linux")
        .unwrap();
    let ConfigControlResponse::Schema { schema, .. } = reply else {
        panic!("schema response")
    };
    assert_eq!(schema["title"], "CortexKit service");
    assert!(schema["properties"]
        .as_object()
        .unwrap()
        .values()
        .all(|setting| setting["x-ck-apply"] == "live"));
    assert_eq!(modules[0].status, "adopted");
    assert_eq!(modules[0].active_generation, Some(0));
    assert!(modules[0].declaration_pending.is_none());
    assert_eq!(
        rig.owner
            .declare(
                ConnectionId::new(1),
                DAEMON_SETTINGS_MODULE,
                daemon_settings::declaration(&rig.owner.capturer),
                true
            )
            .unwrap_err()
            .code,
        "reserved_module"
    );
    let entries = rig.levels()["entries"].as_array().cloned().unwrap();
    assert!(entries
        .iter()
        .all(|entry| entry["display_name"] == "CortexKit service"));
    let locked_lines: Vec<_> = entries
        .iter()
        .map(|entry| entry["levels"]["locked"]["line"].as_str().unwrap())
        .collect();
    assert_eq!(
        locked_lines,
        [
            "Restarting, stopping or reloading a module asks you",
            "Undoing an update asks you",
            "Dangerous actions work only from the Alfonso app",
            "Routine actions like renaming a Fonso ask you, even in the app",
            "Every screen-reader action in the Alfonso app on this computer asks you",
            "With settings protection on, every settings change asks you",
        ]
    );
}

#[test]
fn daemon_settings_startup_poll_and_stamp_refusal() {
    let invalid = Rig::new(Some(r#"{"confirm_module_control":"not a boolean"}"#));
    assert!(
        !invalid
            .owner
            .active_daemon_settings()
            .confirm_module_control
    );
    assert!(invalid.show()["file_error"].is_object());

    let rig = Rig::new(Some(r#"{"confirm_module_control":true}"#));
    assert!(rig.owner.active_daemon_settings().confirm_module_control);
    rig.write(r#"{"confirm_module_control":false}"#);
    assert!(rig.owner.active_daemon_settings().confirm_module_control);
    rig.owner.poll_daemon_settings().unwrap();
    assert!(!rig.owner.active_daemon_settings().confirm_module_control);
    rig.write(r#"{"confirm_module_control":"not a boolean"}"#);
    rig.owner.poll_daemon_settings().unwrap();
    assert_eq!(rig.show()["effective"]["confirm_module_control"], false);
    assert!(rig.show()["file_error"].is_object());
    let view = rig.view(PlanKind::Stamp);
    assert_eq!(view.refusals[0].module_id, DAEMON_SETTINGS_MODULE);
    assert_eq!(
        view.plan.changeset.apply_plan["stamp_refusals"][0]["module_id"],
        "daemon"
    );
    assert_eq!(
        rig.owner
            .begin_approval(&view.digest, &facts(true))
            .err()
            .unwrap()
            .code,
        "plan_refused"
    );
}

#[tokio::test]
async fn daemon_settings_defaults_match_balanced_without_a_plan() {
    let schema = daemon_settings::schema();
    let defaults = schema.defaults();
    for (name, setting) in schema.normalized()["properties"].as_object().unwrap() {
        if let Some(levels) = setting.get("x-ck-safety") {
            let balanced = levels["balanced"]
                .get("value")
                .unwrap_or_else(|| panic!("missing Balanced mark for {name}"));
            assert_eq!(defaults.get(name), Some(balanced), "default for {name}");
        }
    }
    let rig = Rig::new(None);
    assert_eq!(rig.levels()["matches"], "balanced");
    assert!(rig.level(SafetyLevel::Balanced).await.is_empty());
}

#[tokio::test]
async fn daemon_settings_level_plan_uses_one_layer_and_live_fields() {
    let rig = Rig::new(None);
    rig.stamp();
    let mut plans = rig.level(SafetyLevel::Open).await;
    assert_eq!(plans.len(), 1);
    let level = plans.pop().unwrap();
    assert_eq!(level.plan.changeset.apply_plan["level_plan"], "open");
    assert_eq!(level.plan.changeset.fields.len(), 2);
    assert!(level
        .plan
        .changeset
        .fields
        .iter()
        .all(|field| field.old_source == subc_config::Layer::Default));
    let consent = subc_protocol::consent::ConsentRequest::new(level.plan.clone()).unwrap();
    let decoded: subc_protocol::consent::ConsentRequest =
        serde_json::from_value(serde_json::to_value(consent).unwrap()).unwrap();
    assert!(decoded.is_consistent());
    let single = rig.edit("/confirm_module_control", json!(true));
    assert!(single.tightening_only);
    assert!(!single
        .plan
        .changeset
        .apply_plan
        .as_object()
        .unwrap()
        .contains_key("level_plan"));
    let challenge = rig
        .owner
        .begin_approval(&single.digest, &facts(false))
        .unwrap();
    assert!(matches!(challenge, ApprovalChallenge::OsPrompt { .. }));
    rig.owner
        .finish_approval(
            challenge.attempt(),
            &facts(false),
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            2,
        )
        .unwrap();
    assert!(rig.owner.active_daemon_settings().confirm_module_control);
    rig.write("corrupt!");
    let restarted = Rig::open(&rig.root);
    assert!(restarted.active_daemon_settings().confirm_module_control);
}

#[tokio::test]
async fn daemon_settings_no_prompt_governs_the_change_to_settings_changes() {
    let rig = Rig::new(None);
    let open = rig.level(SafetyLevel::Open).await.pop().unwrap();
    assert_eq!(
        rig.owner.apply_unstamped_edits(&open.digest).unwrap(),
        Some(0)
    );
    rig.stamp();
    assert_eq!(rig.levels()["matches"], "open");
    let locked = rig.level(SafetyLevel::Locked).await.pop().unwrap();
    assert_eq!(locked.plan.changeset.fields.len(), 6);
    let terminal = facts(false);
    let approval = wire_begin(&rig.owner, &locked, &terminal);
    assert!(matches!(approval, ApplyChallenge::WithoutPresence { .. }));
    let attempt = approval.attempt();
    rig.owner
        .finish_approval_with_commit_window(
            attempt,
            &terminal,
            ApplyReply::WithoutPresence,
            2,
            None,
            ApprovalRequest::for_attempt(attempt),
            None,
        )
        .unwrap();
    assert_eq!(rig.levels()["matches"], "locked");
    let (history, _) = rig.owner.history().unwrap();
    let generation = history.last().unwrap();
    assert_eq!(
        generation.approval_channel,
        subc_config::ApprovalChannel::NoCheckBySetting
    );
    assert_eq!(
        generation.presence_skipped.as_deref(),
        Some("settings_no_prompt")
    );
    assert_eq!(generation.changeset.apply_plan["level_plan"], "locked");
    assert!(rig.owner.active_daemon_settings().confirm_module_control);
    assert!(rig.level(SafetyLevel::Locked).await.is_empty());
}

#[test]
fn daemon_settings_no_prompt_rechecks_active_policy_before_commit() {
    let rig = Rig::new(Some(r#"{"settings_changes":"no_prompt"}"#));
    rig.stamp();
    let view = rig.edit("/confirm_module_control", json!(true));
    let facts = facts(false);
    let attempt = wire_begin(&rig.owner, &view, &facts).attempt();
    rig.owner
        .lock()
        .unwrap()
        .gate
        .daemon_view
        .as_mut()
        .unwrap()
        .effective["settings_changes"] = json!("prompt_loosening");
    let error = rig
        .owner
        .finish_approval_with_commit_window(
            attempt,
            &facts,
            ApplyReply::WithoutPresence,
            2,
            None,
            ApprovalRequest::for_attempt(attempt),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "plan_stale");
    assert_eq!(rig.owner.history().unwrap().0.len(), 1);
}

#[tokio::test]
async fn daemon_settings_level_plan_refuses_unapproved_or_changed_file() {
    let rig = Rig::new(None);
    rig.stamp();
    rig.write(r#"{"confirm_module_control":true}"#);
    let dirty = rig.level(SafetyLevel::Locked).await.pop().unwrap();
    assert_eq!(dirty.refusals[0].code, "file_has_unapplied_edits");
    assert_eq!(rig.show()["effective"]["confirm_module_control"], false);
    std::fs::remove_file(rig.root.join("cortexkit/daemon.jsonc")).unwrap();
    let clean = rig.level(SafetyLevel::Locked).await.pop().unwrap();
    assert!(clean.refusals.is_empty());
    rig.write(r#"{"confirm_module_control":true}"#);
    assert_eq!(
        rig.owner
            .begin_approval(&clean.digest, &facts(false))
            .err()
            .unwrap()
            .code,
        "config_changed_since_review"
    );
}

#[tokio::test]
async fn daemon_settings_invalid_legacy_layer_is_replaced_not_promoted() {
    let rig = Rig::new(Some(r#"{"routine_actions":"no_prompt"}"#));
    rig.stamp();
    let invalid = r#"{"removed_key":"old"}"#;
    rig.write(invalid);
    let target = legacy(&rig, invalid.as_bytes());
    assert_eq!(rig.show()["effective"]["routine_actions"], "no_prompt");
    assert!(rig.show()["file_error"].is_object());
    let repair = rig.level(SafetyLevel::Balanced).await.pop().unwrap();
    assert!(repair.refusals.is_empty());
    assert_eq!(repair.plan.changeset.fields.len(), 6);
    assert_eq!(
        repair.plan.changeset.apply_plan["replaces_invalid_layer"]["module_id"],
        "daemon"
    );
    assert!(!repair.tightening_only);
    let facts = facts(true);
    let approval = wire_begin(&rig.owner, &repair, &facts);
    assert!(matches!(
        approval,
        ApplyChallenge::Interactive(ApprovalChallenge::Desktop { .. })
    ));
    rig.owner
        .finish_approval(
            approval.attempt(),
            &facts,
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            3,
        )
        .unwrap();
    assert_eq!(rig.levels()["matches"], "balanced");
    let state = rig.owner.lock().unwrap();
    let body = state.store.loaded_admission_state().1;
    let after = &body.generations[&body.last_generation];
    assert!(!after
        .delivery
        .as_ref()
        .unwrap()
        .declarations
        .contains_key("daemon"));
    let snapshot = crate::config_gate::GateSnapshot::from_store(&after.configuration).unwrap();
    assert!(!snapshot
        .inputs
        .keys()
        .any(crate::config_gate::InputKey::is_legacy_daemon_authority));
    assert!(body.generations[&target]
        .delivery
        .as_ref()
        .unwrap()
        .declarations
        .contains_key("daemon"));
    drop(state);
    let rollback = rig.view(PlanKind::Rollback(target));
    assert!(rollback
        .refusals
        .iter()
        .any(|refusal| refusal.module_id == "daemon"));
}

#[test]
fn daemon_settings_rollback_restores_valid_legacy_layer_without_external_authority() {
    let rig = Rig::new(None);
    rig.stamp();
    let old = r#"{"confirm_module_control":true}"#;
    rig.write(old);
    let target = legacy(&rig, old.as_bytes());
    let view = rig.edit("/confirm_module_control", json!(false));
    let facts = facts(true);
    let challenge = wire_begin(&rig.owner, &view, &facts);
    rig.owner
        .finish_approval(
            challenge.attempt(),
            &facts,
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            3,
        )
        .unwrap();
    assert!(!rig.owner.active_daemon_settings().confirm_module_control);
    let rollback = rig.view(PlanKind::Rollback(target));
    assert!(rollback.refusals.is_empty());
    let challenge = wire_begin(&rig.owner, &rollback, &facts);
    rig.owner
        .finish_approval(
            challenge.attempt(),
            &facts,
            ApprovalReply::Presence(PresenceDecision::InteractiveApproval),
            4,
        )
        .unwrap();
    assert!(rig.owner.active_daemon_settings().confirm_module_control);
    let history = rig.owner.history().unwrap().0;
    assert!(!history
        .last()
        .unwrap()
        .declaration_digests
        .contains_key("daemon"));
}

#[tokio::test]
async fn daemon_settings_level_batch_registers_nothing_if_capacity_is_insufficient() {
    let rig = Rig::new(None);
    declare_marked(&rig, "marked", 2);
    let mut existing = BTreeSet::new();
    for amount in 1..=63 {
        let edit: ConfigEdit = serde_json::from_value(
            json!({"module_id":"marked", "layer":"user", "path":"/amount", "set":amount}),
        )
        .unwrap();
        let plan = rig
            .owner
            .prepare_edits(BTreeMap::from([("marked".into(), 0)]), vec![edit])
            .unwrap();
        existing.insert(rig.owner.finish_plan(plan, daemon_review).unwrap().digest);
    }
    let plans = rig
        .owner
        .prepare_level(SafetyLevel::Locked, "linux".into())
        .await
        .unwrap();
    assert_eq!(plans.len(), 2);
    let error = rig
        .owner
        .finish_level_plans(
            plans
                .into_iter()
                .map(|plan| (plan, Changeset::new()))
                .collect(),
        )
        .unwrap_err();
    assert_eq!(error.code, "config_busy");
    let state = rig.owner.lock().unwrap();
    assert_eq!(
        state.gate.plans.keys().cloned().collect::<BTreeSet<_>>(),
        existing
    );
    assert_eq!(existing.len(), 63);
}

#[tokio::test]
async fn daemon_settings_level_commit_leaves_unrelated_settings_ready_to_refile() {
    let rig = Rig::new(Some(r#"{"settings_changes":"no_prompt"}"#));
    declare_marked(&rig, "marked", 2);
    rig.stamp();
    let path = rig.root.join("cortexkit/marked.jsonc");
    std::fs::write(&path, r#"{"amount":11}"#).unwrap();
    rig.owner.observe_file_proposal().unwrap();
    let automatic = || async {
        let prepared = rig.owner.prepare_pending_settings().await.unwrap().unwrap();
        let fields = prepared.refused_fields("marked").unwrap();
        rig.owner
            .finish_plan(prepared, |old, new| {
                let mut changeset = daemon_review(old, new)?;
                changeset.fields = fields;
                Ok(changeset)
            })
            .unwrap()
    };
    let before = automatic().await;
    let level = rig.level(SafetyLevel::Balanced).await.pop().unwrap();
    let facts = facts(false);
    let attempt = wire_begin(&rig.owner, &level, &facts).attempt();
    rig.owner
        .finish_approval_with_commit_window(
            attempt,
            &facts,
            ApplyReply::WithoutPresence,
            3,
            None,
            ApprovalRequest::for_attempt(attempt),
            None,
        )
        .unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), r#"{"amount":11}"#);
    let after = automatic().await;
    assert_ne!(before.digest, after.digest);
    assert_eq!(
        after.settings_file_change.unwrap().files[0].module_id,
        "marked"
    );
}

#[test]
fn daemon_settings_safety_line_filter_matches_operator_text_filter() {
    let caller = crate::caller_identity::CallerIdentity::default();
    for scalar in (0..=0x10ffff).filter_map(char::from_u32) {
        let mut buf = [0; 4];
        assert_eq!(
            subc_config::safety_line_forbidden(scalar),
            crate::privileged_prompt::gate_prompt_text(scalar.encode_utf8(&mut buf), &[], &caller)
                .is_none(),
            "U+{:04X}",
            u32::from(scalar),
        );
    }
}

#[tokio::test]
async fn daemon_settings_prompt_always_distinguishes_identical_level_edits() {
    for level_first in [false, true] {
        let rig = Rig::new(Some(
            r#"{"settings_changes":"prompt_always","routine_actions":"app_only","confirm_update_undo":false}"#,
        ));
        rig.stamp();
        let (level, ordinary) = if level_first {
            (
                rig.level(SafetyLevel::Careful).await.pop().unwrap(),
                rig.edit("/confirm_update_undo", json!(true)),
            )
        } else {
            let ordinary = rig.edit("/confirm_update_undo", json!(true));
            (
                rig.level(SafetyLevel::Careful).await.pop().unwrap(),
                ordinary,
            )
        };
        assert_eq!(level.plan.changeset.fields, ordinary.plan.changeset.fields);
        assert_ne!(level.digest, ordinary.digest);
        let desktop = facts(true);
        assert!(matches!(
            wire_begin(&rig.owner, &ordinary, &desktop),
            ApplyChallenge::Interactive(ApprovalChallenge::Desktop { .. })
        ));
        let approval = wire_begin(&rig.owner, &level, &desktop);
        assert!(matches!(approval, ApplyChallenge::WithoutPresence { .. }));
        let attempt = approval.attempt();
        rig.owner
            .finish_approval_with_commit_window(
                attempt,
                &desktop,
                ApplyReply::WithoutPresence,
                3,
                None,
                ApprovalRequest::for_attempt(attempt),
                None,
            )
            .unwrap();
        assert_eq!(
            rig.owner
                .history()
                .unwrap()
                .0
                .last()
                .unwrap()
                .presence_skipped
                .as_deref(),
            Some("tightening_only")
        );
    }
}

#[tokio::test]
async fn daemon_settings_newer_history_refuses_planning_but_keeps_reads() {
    let rig = Rig::new(None);
    rig.stamp();
    let path = rig.root.join("store").join(crate::config_store::STORE_FILE);
    let mut envelope: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    envelope["body"]["generations"]["1"]["generation"]["approval_channel"] =
        json!("future_settings_check");
    let bytes = serde_json::to_vec(&envelope).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let restarted = Rig::open(&rig.root);
    let error = restarted.prepare(PlanKind::Change).err().unwrap();
    assert_eq!(error.code, "config_gated");
    assert_eq!(
        error.detail,
        "the settings history was written by a newer CortexKit service"
    );
    let error = restarted
        .prepare_level(SafetyLevel::Balanced, "linux".into())
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.detail,
        "the settings history was written by a newer CortexKit service"
    );
    assert_eq!(
        restarted.history().unwrap().0[0].approval_channel,
        subc_config::ApprovalChannel::Unrecognized
    );
    assert!(restarted.safety_levels("linux").is_ok());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[tokio::test]
async fn daemon_settings_watch_is_ready_after_the_quiet_time_without_modules() {
    use super::super::settings_observation::SettingsHistory;
    let rig = Rig::new(None);
    rig.stamp();
    rig.write(r#"{"confirm_module_control":true}"#);
    let (_, files) = rig
        .owner
        .pending_settings_fingerprints()
        .await
        .unwrap()
        .unwrap();
    let now = tokio::time::Instant::now();
    let quiet = Duration::from_secs(30);
    let mut watch = SettingsHistory::default();
    watch.observe(&files, now, 0);
    watch.elapse(now, quiet);
    assert!(
        watch.due(&files, now, true, false).is_empty(),
        "the service's own settings share the quiet time of all files"
    );
    watch.elapse(now + quiet, quiet);
    let ready = watch.due(&files, now + quiet, true, false);
    assert_eq!(
        ready,
        BTreeSet::from([rig.root.join("cortexkit/daemon.jsonc")])
    );
    let prepared = rig
        .owner
        .prepare_confirmed_pending_settings(Some(files.witnesses(&ready)))
        .await
        .unwrap()
        .unwrap();
    let view = rig.owner.finish_plan(prepared, daemon_review).unwrap();
    assert_eq!(
        view.settings_file_change.unwrap().files[0].module_id,
        "daemon"
    );
    assert_eq!(
        view.plan.changeset.fields[0].path,
        "/confirm_module_control"
    );
    assert!(!rig.owner.active_daemon_settings().confirm_module_control);
}

#[tokio::test]
async fn daemon_settings_card_has_the_same_digest_after_a_restart() {
    let rig = Rig::new(None);
    rig.stamp();
    rig.write(r#"{"confirm_module_control":true}"#);
    let mut digests = BTreeSet::new();
    let mut explicit = BTreeSet::new();
    for run in ["first-run", "second-run"] {
        let owner = Rig::open_as(&rig.root, run);
        let prepared = owner.prepare_pending_settings().await.unwrap().unwrap();
        digests.insert(owner.finish_plan(prepared, daemon_review).unwrap().digest);
        let prepared = owner.prepare(PlanKind::Change).unwrap();
        explicit.insert(owner.finish_plan(prepared, daemon_review).unwrap().digest);
    }
    assert_eq!(
        digests.len(),
        1,
        "a surface recognizes its card by the digest when the next run asks again"
    );
    assert_eq!(explicit.len(), 2, "other plans belong to one run");
}

#[tokio::test]
async fn daemon_settings_level_reads_approved_values_before_module_delivery() {
    let rig = Rig::new(None);
    declare_marked(&rig, "marked", 2);
    let path = rig.root.join("cortexkit/marked.jsonc");
    std::fs::write(&path, r#"{"amount":100}"#).unwrap();
    rig.stamp();
    std::fs::write(&path, r#"{"amount":99}"#).unwrap();
    let levels = rig.levels();
    let modules = levels["entries"].as_array().unwrap();
    let marked = modules
        .iter()
        .find(|row| row["module_id"] == "marked")
        .unwrap();
    assert_eq!(marked["display_name"], "marked");
    assert_eq!(marked["current"], 100);
    assert_eq!(marked["matched_levels"], json!(["locked"]));
    assert_eq!(marked["delivery_pending"], true);
    let plan = rig.level(SafetyLevel::Locked).await.pop().unwrap();
    assert!(plan.refusals.is_empty());
    assert!(plan
        .plan
        .changeset
        .fields
        .iter()
        .all(|field| field.module_id == "daemon"));
}
