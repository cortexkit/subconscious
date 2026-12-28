//! Compatibility with `subc.jsonc` files and configuration stores written before
//! agent policy roots were removed.

use super::*;

use crate::config_store::{
    CommitKind, ConfigStore, HistoryEntry, StoreRoot, StoreState, TestStoreKey,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn pin_a() -> Value {
    // Key id and key spelling from the retired pin format, stored verbatim in old data.
    json!({
        "key_id": "21fe31dfa154a261",
        "public_key_hex": "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
    })
}

fn pin_b() -> Value {
    json!({
        "key_id": "0123456789abcdef",
        "public_key_hex": "00",
    })
}

fn write_module_a(rig: &Rig) {
    std::fs::write(
        rig.path.join("cortexkit/a.jsonc"),
        br#"{"credential":{"vault_ref":"sample-ref"},"limit":1}"#,
    )
    .unwrap();
}

fn set_subc_jsonc(rig: &Rig, update: impl FnOnce(&mut Value)) {
    let path = rig.path.join("subc.jsonc");
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    update(&mut doc);
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
}

fn owner_with_store(rig: &Rig, incarnation: &str, store: ConfigStore) -> RuntimeOwner {
    use crate::config_gate::capture::{ConfigCapturer, OfflineProjectRegistry};

    RuntimeOwner::new(
        incarnation.into(),
        store,
        ConfigCapturer {
            fleet: Default::default(),
            daemon_path: rig.path.join("subc.jsonc"),
            config_home: rig.path.clone(),
            projects: std::sync::Arc::new(OfflineProjectRegistry),
        },
    )
}

fn apply_plan(owner: &RuntimeOwner, digest: &subc_config::Digest) -> u64 {
    let view = owner.plan_get(digest).unwrap();
    owner
        .desktop_view_delivered(ConnectionId::new(7), &view)
        .unwrap();
    let facts = Rig::facts();
    let challenge = owner.begin_approval(digest, &facts).unwrap();
    owner
        .finish_approval(
            challenge.attempt(),
            &facts,
            ApprovalReply::Presence(crate::config_gate::PresenceDecision::InteractiveApproval),
            12,
        )
        .unwrap()
}

/// Build and commit the plan's HistoryEntry the way ConfigGate::commit does, with
/// the retired top-level `policy_root_ledger` receipt in the stored `apply_plan`.
fn commit_with_checkpoint(
    owner: &RuntimeOwner,
    digest: &subc_config::Digest,
    receipt: &Value,
    now_ms: u64,
) -> u64 {
    let mut state = owner.lock().unwrap();
    let (entry, snapshot) = {
        let plan = state.gate.plans.get(digest).unwrap();
        let mut changeset = plan.view.plan.changeset.clone();
        changeset.apply_plan["policy_root_ledger"] = receipt.clone();
        let generation = subc_config::Generation::new(
            0,
            subc_config::ApprovalChannel::AttestedDesktop,
            digest.clone(),
            plan.view.plan.input_vector.clone(),
            changeset,
        );
        let kind: CommitKind = plan.kind.commit_kind();
        let tuples = plan.targets().unwrap();
        let configuration: crate::config_store::StoredSnapshot =
            plan.snapshot.to_store().unwrap().into();
        (
            HistoryEntry {
                generation,
                kind,
                approval_id: digest.to_string(),
                outcome: "approved".into(),
                tuples,
                project_outcomes: BTreeMap::new(),
                configuration: configuration.clone(),
                delivery: plan.delivery.clone(),
            },
            configuration,
        )
    };
    state
        .store
        .commit_generation(entry, snapshot.clone(), snapshot, now_ms)
        .unwrap()
}

fn checkpoint(row_count: u64) -> Value {
    json!({
        "digest": subc_config::raw_digest(format!("ledger-rows-{row_count}").as_bytes()),
        "row_count": row_count,
    })
}

fn assert_no_policy_root_warnings(status: &subc_control::config::ConfigStatus) {
    for warning in &status.warnings {
        let lower = warning.to_ascii_lowercase();
        assert!(
            !lower.contains("policy root") && !lower.contains("policy_root"),
            "unexpected policy-root warning: {warning}"
        );
    }
}

#[test]
fn subc_jsonc_ignores_agent_policy_root_like_any_other_unknown_member() {
    let rig = Rig::new();
    let path = rig.path.join("subc.jsonc");
    for section in [
        Value::Null,
        pin_a(),
        json!({"key_id": "not-even-canonical", "extra": [1, 2]}),
        json!("a string instead of an object"),
    ] {
        let mut with_section = json!({
            "version": 1,
            "port": 47612,
            "modules": {},
            "some_future_member": {"nested": true},
        });
        let without_section = with_section.clone();
        with_section["agent_policy_root"] = section;
        std::fs::write(&path, serde_json::to_vec(&with_section).unwrap()).unwrap();
        let loaded_with = crate::daemon_config::load(&path).unwrap().unwrap();
        std::fs::write(&path, serde_json::to_vec(&without_section).unwrap()).unwrap();
        let loaded_without = crate::daemon_config::load(&path).unwrap().unwrap();
        assert_eq!(loaded_with, loaded_without);
    }
}

#[test]
fn unstamped_subc_jsonc_with_agent_policy_root_needs_no_special_approval_or_removal_rule() {
    let rig = Rig::new();
    write_module_a(&rig);
    set_subc_jsonc(&rig, |doc| {
        doc["agent_policy_root"] = pin_a();
    });
    let owner = rig.owner("unstamped-legacy-section");
    rig.declare(&owner, 10);

    let status = owner.status().unwrap();
    assert_eq!(status.state, "unstamped");
    assert_no_policy_root_warnings(&status);

    // Direct config.plan edits to subc.jsonc get the same ordinary refusal as any
    // other subc.jsonc path, with no policy-root-specific rule.
    let edit: subc_control::config::ConfigEdit = serde_json::from_value(json!({
        "module_id": "subc", "layer": "user", "path": "/agent_policy_root", "set": pin_a(),
    }))
    .unwrap();
    let prepared = owner
        .prepare_edits(
            std::collections::BTreeMap::from([("subc".to_owned(), 0)]),
            vec![edit],
        )
        .unwrap();
    let view = owner.finish_plan(prepared, daemon_review).unwrap();
    assert_eq!(view.refusals.len(), 1, "{view:?}");
    assert_eq!(view.refusals[0].code, "value_invalid");
    assert_eq!(
        view.refusals[0].message,
        "subc.jsonc settings cannot be edited through config.plan"
    );

    // Removing the section from an unstamped subc.jsonc and planning through the
    // gate goes through the normal stamp plan without a special refusal.
    set_subc_jsonc(&rig, |doc| {
        doc.as_object_mut().unwrap().remove("agent_policy_root");
    });
    let prepared = owner.prepare(PlanKind::Stamp).unwrap();
    let view = owner.finish_plan(prepared, daemon_review).unwrap();
    assert!(view.refusals.is_empty(), "{view:?}");
    apply_plan(&owner, &view.digest);
    let status = owner.status().unwrap();
    assert_eq!(status.state, "stamped");
    assert_no_policy_root_warnings(&status);
    let approved: Value = serde_json::from_slice(
        owner
            .approved_snapshot()
            .unwrap()
            .daemon
            .as_ref()
            .unwrap()
            .bytes
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert!(approved.get("agent_policy_root").is_none(), "{approved}");
}

#[test]
fn stamped_subc_jsonc_with_agent_policy_root_starts_cleanly_and_removal_goes_through_gate() {
    let rig = Rig::new();
    write_module_a(&rig);
    set_subc_jsonc(&rig, |doc| {
        doc["agent_policy_root"] = pin_a();
        doc["port"] = json!(47613);
    });
    let owner = rig.owner("stamped-legacy-section");
    rig.declare(&owner, 10);
    rig.stamp(&owner);
    let approved_with_section: Value = serde_json::from_slice(
        owner
            .approved_snapshot()
            .unwrap()
            .daemon
            .as_ref()
            .unwrap()
            .bytes
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert!(approved_with_section.get("agent_policy_root").is_some());
    drop(owner);

    // A daemon start over a stamped store whose approved subc.jsonc still has the
    // section: store reopens cleanly and the section parses as an ignored member.
    let mut store = ConfigStore::open_digest_only_for_tests(
        StoreRoot::from_service_definition(rig.path.join("store")).unwrap(),
    );
    assert_eq!(store.status().state, StoreState::Stamped);
    let owner = owner_with_store(&rig, "stamped-restart", store);
    let status = owner.status().unwrap();
    assert_eq!(status.state, "stamped", "{status:?}");
    assert_no_policy_root_warnings(&status);
    let after_restart: Value = serde_json::from_slice(
        owner
            .approved_snapshot()
            .unwrap()
            .daemon
            .as_ref()
            .unwrap()
            .bytes
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after_restart, approved_with_section);

    // Removing the section on disk and applying the plan uses the normal gate.
    set_subc_jsonc(&rig, |doc| {
        doc.as_object_mut().unwrap().remove("agent_policy_root");
    });
    let prepared = owner.prepare(PlanKind::Change).unwrap();
    let view = owner.finish_plan(prepared, daemon_review).unwrap();
    assert!(view.refusals.is_empty(), "{view:?}");
    apply_plan(&owner, &view.digest);

    let snapshot = owner.approved_snapshot().unwrap();
    let approved_bytes = snapshot.daemon.as_ref().unwrap().bytes.as_deref().unwrap();
    let approved_doc: Value = serde_json::from_slice(approved_bytes).unwrap();
    assert!(
        approved_doc.get("agent_policy_root").is_none(),
        "{approved_doc}"
    );
    assert_eq!(approved_doc["port"], json!(47613), "{approved_doc}");
    assert_no_policy_root_warnings(&owner.status().unwrap());
}

#[test]
fn store_with_old_checkpoint_fields_is_readable_across_restart_and_rollback_digest_only() {
    store_with_old_checkpoint_fields_roundtrip(false);
}

#[test]
fn store_with_old_checkpoint_fields_is_readable_across_restart_and_rollback_sealed() {
    store_with_old_checkpoint_fields_roundtrip(true);
}

fn store_with_old_checkpoint_fields_roundtrip(sealed: bool) {
    let rig = Rig::new();
    write_module_a(&rig);
    // The ledger file of the old feature is left on disk and never read or deleted,
    // even when its bytes are not valid ledger JSON.
    let ledger_dir = rig.path.join("policy-root");
    std::fs::create_dir(&ledger_dir).unwrap();
    let ledger_path = ledger_dir.join("ledger.json");
    let sentinel = b"old ledger bytes that nothing reads any more\n";
    std::fs::write(&ledger_path, sentinel).unwrap();

    set_subc_jsonc(&rig, |doc| {
        doc["agent_policy_root"] = pin_a();
        doc["port"] = json!(47610);
    });

    let key = TestStoreKey::default();
    let open_store = || {
        let root = StoreRoot::from_service_definition(rig.path.join("store")).unwrap();
        if sealed {
            ConfigStore::open_sealed_for_tests(root, key.clone())
        } else {
            ConfigStore::open_digest_only_for_tests(root)
        }
    };
    let expected_integrity = if sealed { "sealed" } else { "digest_only" };

    let first_checkpoint = checkpoint(1);
    let second_checkpoint = checkpoint(2);

    let gen1 = {
        let owner = owner_with_store(&rig, "writer-1", open_store());
        rig.declare(&owner, 10);
        let prepared = owner.prepare(PlanKind::Stamp).unwrap();
        let plan = owner.finish_plan(prepared, daemon_review).unwrap();
        let id = commit_with_checkpoint(&owner, &plan.digest, &first_checkpoint, 1);
        let status = owner.status().unwrap();
        assert_eq!(status.integrity, expected_integrity, "{status:?}");
        id
    };

    let gen2 = {
        let mut store = open_store();
        assert_eq!(store.status().state, StoreState::Stamped);
        let owner = owner_with_store(&rig, "writer-2", store);
        rig.declare(&owner, 10);
        set_subc_jsonc(&rig, |doc| {
            doc["agent_policy_root"] = pin_b();
            doc["port"] = json!(47611);
        });
        let prepared = owner.prepare(PlanKind::Change).unwrap();
        let plan = owner.finish_plan(prepared, daemon_review).unwrap();
        assert!(plan.refusals.is_empty(), "{plan:?}");
        let id = commit_with_checkpoint(&owner, &plan.digest, &second_checkpoint, 2);
        assert!(id > gen1);
        id
    };

    // Reopen the store from disk with a fresh ConfigStore and RuntimeOwner, as a
    // daemon start does.
    let mut store = open_store();
    assert_eq!(store.status().state, StoreState::Stamped);
    let owner = owner_with_store(&rig, "reader", store);
    let status = owner.status().unwrap();
    assert_eq!(status.state, "stamped", "{status:?}");
    assert_eq!(status.integrity, expected_integrity, "{status:?}");
    assert_no_policy_root_warnings(&status);

    let (generations, _) = owner.history().unwrap();
    let gen1_entry = generations.iter().find(|g| g.id == gen1).unwrap();
    let gen2_entry = generations.iter().find(|g| g.id == gen2).unwrap();
    assert_eq!(
        gen1_entry.changeset.apply_plan["policy_root_ledger"],
        first_checkpoint
    );
    assert_eq!(
        gen2_entry.changeset.apply_plan["policy_root_ledger"],
        second_checkpoint
    );

    // Roll back to the older generation; its stored subc.jsonc is restored like any
    // other configuration, and old history stays readable.
    let rollback = owner.prepare(PlanKind::Rollback(gen1)).unwrap();
    let plan = owner.finish_plan(rollback, daemon_review).unwrap();
    assert!(plan.refusals.is_empty(), "{plan:?}");
    let rollback_id = apply_plan(&owner, &plan.digest);
    assert!(rollback_id > gen2);

    let rolled_doc: Value = serde_json::from_slice(
        owner
            .approved_snapshot()
            .unwrap()
            .daemon
            .as_ref()
            .unwrap()
            .bytes
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rolled_doc["agent_policy_root"], pin_a(), "{rolled_doc}");
    assert_eq!(rolled_doc["port"], json!(47610), "{rolled_doc}");
    assert_no_policy_root_warnings(&owner.status().unwrap());
    let (after_generations, _) = owner.history().unwrap();
    assert_eq!(
        after_generations
            .iter()
            .find(|g| g.id == gen1)
            .unwrap()
            .changeset
            .apply_plan["policy_root_ledger"],
        first_checkpoint
    );
    let newest = owner.lock().unwrap().store.body().unwrap().last_generation;
    assert_eq!(newest, rollback_id);
    assert!(after_generations
        .iter()
        .find(|g| g.id == newest)
        .unwrap()
        .changeset
        .apply_plan
        .get("policy_root_ledger")
        .is_none());

    assert_eq!(std::fs::read(&ledger_path).unwrap(), sentinel);
}
