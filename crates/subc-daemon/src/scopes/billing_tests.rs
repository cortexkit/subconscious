use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

const HEAD: &str = "session-owner";
const CHILD: &str = "summary-owner";
const LEAF: &str = "leaf-owner";

fn table() -> ScopeTable {
    ScopeTable::new([HEAD.to_string(), "late-owner".to_string()])
}

fn sync(
    table: &mut ScopeTable,
    owner: &str,
    generation: u64,
    records: Vec<ScopeRecord>,
) -> SyncApplied {
    let connection = ConnectionId::new(match owner {
        HEAD => 1,
        CHILD => 2,
        LEAF => 3,
        _ => 4,
    });
    table
        .sync(owner, connection, |_| true, generation, records)
        .unwrap()
}

fn parent(scope_ref: &str, agent: &str, project: &str) -> ScopeRecord {
    ScopeRecord::new(scope_ref, 1, ScopeKind::Head)
        .with_project_id(Some(project.into()))
        .with_child_owners(vec![reserved(CHILD)])
        .with_attributes(
            ScopeAttributes::new()
                .with_agent_id(Some(agent.into()))
                .with_delegates(true),
        )
}

fn child(scope_ref: &str, epoch: u64, parent_owner: &str, parent_ref: &str) -> ScopeRecord {
    ScopeRecord::new(scope_ref, epoch, ScopeKind::Ephemeral)
        .with_parent(Some(ScopeParent::new(
            reserved(parent_owner),
            parent_ref,
            1,
        )))
        .with_billed_to_parent(true)
}

fn stamp(table: &ScopeTable, owner: &str, scope_ref: &str) -> ScopeStamp {
    table.describe(&reserved(owner), scope_ref).stamp.unwrap()
}

#[test]
fn billed_scope_refuses_each_incompatible_member_even_for_an_authority_owner() {
    let mut table = table();
    let record = child("child", 1, HEAD, "parent");
    let attributes = ScopeAttributes::new;
    let cases = [
        (
            "agent_id",
            record
                .clone()
                .with_attributes(attributes().with_agent_id(Some("a".into()))),
        ),
        (
            "on_behalf_of_agent",
            record
                .clone()
                .with_attributes(attributes().with_on_behalf_of_agent(Some("a".into()))),
        ),
        (
            "delegates",
            record
                .clone()
                .with_attributes(attributes().with_delegates(true)),
        ),
        (
            "flow_id",
            record
                .clone()
                .with_attributes(attributes().with_flow_id(Some("f".into()))),
        ),
        (
            "flow_version",
            record
                .clone()
                .with_attributes(attributes().with_flow_version(Some(1))),
        ),
        (
            "flow_code_hash",
            record
                .clone()
                .with_attributes(attributes().with_flow_code_hash(Some("0".repeat(64)))),
        ),
        (
            "flow_install_id",
            record
                .clone()
                .with_attributes(attributes().with_flow_install_id(Some("i".into()))),
        ),
        (
            "run_id",
            record
                .clone()
                .with_attributes(attributes().with_run_id(Some("r".into()))),
        ),
        (
            "project_id",
            record.clone().with_project_id(Some("p".into())),
        ),
        ("kind federated", {
            let mut r = record.clone();
            r.kind = ScopeKind::Federated;
            r
        }),
    ];
    for (index, (field, record)) in cases.into_iter().enumerate() {
        let applied = sync(&mut table, HEAD, index as u64 + 1, vec![record]);
        let result = &applied.results[0];
        assert_eq!(
            result.code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED),
            "{field}"
        );
        assert!(
            result.message.as_ref().unwrap().contains(field),
            "{result:?}"
        );
    }
    let applied = sync(&mut table, HEAD, 11, vec![record.with_parent(None)]);
    assert_eq!(
        applied.results[0].code.as_deref(),
        Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
    );
    assert!(applied.results[0]
        .message
        .as_ref()
        .unwrap()
        .contains("billed_to_parent"));
}

#[test]
fn billed_scope_identity_and_mode_stay_fixed_across_epochs_and_ends() {
    let mut table = table();
    sync(
        &mut table,
        HEAD,
        1,
        vec![
            parent("first", "a", "p"),
            parent("other-agent", "b", "p"),
            parent("other-project", "a", "q"),
            parent("same", "a", "p"),
        ],
    );
    let upsert = |table: &mut ScopeTable, generation, epoch, parent_ref| {
        sync(
            table,
            CHILD,
            generation,
            vec![child("child", epoch, HEAD, parent_ref)],
        )
    };
    assert_eq!(
        upsert(&mut table, 1, 1, "first").results[0].outcome,
        ScopeRecordOutcome::Created
    );
    for (generation, epoch, target) in [
        (2, 1, "other-agent"),
        (3, 2, "other-agent"),
        (4, 2, "other-project"),
    ] {
        let refused = upsert(&mut table, generation, epoch, target);
        assert_eq!(
            refused.results[0].code.as_deref(),
            Some(error_codes::SCOPE_BILLING_IDENTITY_CHANGED)
        );
        assert!(refused.tag_changes.is_empty());
    }
    let same = upsert(&mut table, 5, 1, "same");
    assert_eq!(same.results[0].parent_state, Some(ParentState::Linked));
    assert_eq!(same.tag_changes[0].drain, ScopeDrain::Nothing);
    assert_eq!(
        upsert(&mut table, 6, 2, "first").results[0].outcome,
        ScopeRecordOutcome::Replaced
    );
    sync(&mut table, CHILD, 7, vec![]);
    let refused = upsert(&mut table, 8, 3, "other-agent");
    assert_eq!(
        refused.results[0].code.as_deref(),
        Some(error_codes::SCOPE_BILLING_IDENTITY_CHANGED)
    );
    let unbilled = child("child", 3, HEAD, "first").with_billed_to_parent(false);
    assert_eq!(
        sync(&mut table, CHILD, 9, vec![unbilled]).results[0]
            .code
            .as_deref(),
        Some(error_codes::SCOPE_BILLING_IDENTITY_CHANGED)
    );
    assert_eq!(
        upsert(&mut table, 10, 3, "same").results[0].outcome,
        ScopeRecordOutcome::Created
    );

    let ordinary = ScopeRecord::new("ordinary", 1, ScopeKind::Ephemeral);
    sync(&mut table, CHILD, 11, vec![ordinary]);
    let billed = child("ordinary", 2, HEAD, "first");
    assert_eq!(
        sync(&mut table, CHILD, 12, vec![billed.clone()]).results[0]
            .code
            .as_deref(),
        Some(error_codes::SCOPE_BILLING_IDENTITY_CHANGED)
    );
    sync(&mut table, CHILD, 13, vec![]);
    assert_eq!(
        sync(&mut table, CHILD, 14, vec![billed]).results[0].outcome,
        ScopeRecordOutcome::Created
    );
}

#[test]
fn billed_scope_chain_waits_for_upstream_sync_and_drains_on_in_place_change() {
    let mut table = table();
    let middle = child("middle", 1, HEAD, "parent").with_child_owners(vec![reserved(LEAF)]);
    sync(&mut table, LEAF, 1, vec![child("leaf", 1, CHILD, "middle")]);
    sync(&mut table, CHILD, 1, vec![middle]);
    for (owner, scope_ref) in [(CHILD, "middle"), (LEAF, "leaf")] {
        let stamp = stamp(&table, owner, scope_ref);
        assert_eq!(stamp.parent_state, Some(ParentState::Pending));
        assert_eq!(stamp.attributes.on_behalf_of_agent, None);
        assert_eq!(stamp.project_id, None);
    }
    sync(&mut table, HEAD, 1, vec![parent("parent", "a", "p")]);
    let linked = stamp(&table, LEAF, "leaf");
    assert_eq!(linked.parent_state, Some(ParentState::Linked));
    assert_eq!(linked.attributes.on_behalf_of_agent.as_deref(), Some("a"));
    assert_eq!(linked.project_id.as_deref(), Some("p"));
    assert_eq!(linked.attributes.agent_id, None);
    assert!(!linked.owner_authorized);
    assert!(!linked.attributes.delegates);
    let applied = sync(&mut table, HEAD, 2, vec![parent("parent", "b", "p")]);
    for (owner, scope_ref) in [(CHILD, "middle"), (LEAF, "leaf")] {
        let ended = stamp(&table, owner, scope_ref);
        assert_eq!(ended.parent_state, Some(ParentState::Ended));
        assert!(ended.billed_to_parent);
        assert_eq!(ended.attributes, ScopeAttributes::new());
        assert_eq!(ended.project_id, None);
        assert!(applied
            .tag_changes
            .iter()
            .any(|change| change.owner == owner
                && change.scope_ref == scope_ref
                && change.drain == ScopeDrain::All(RouteCloseReason::ScopeParentEnded)));
    }
}

#[test]
fn billed_scope_pending_repoint_rechecks_identity_when_the_new_owner_syncs() {
    let mut table = table();
    sync(&mut table, HEAD, 1, vec![parent("parent", "a", "p")]);
    sync(
        &mut table,
        CHILD,
        1,
        vec![child("child", 1, HEAD, "parent")],
    );
    let pending = sync(
        &mut table,
        CHILD,
        2,
        vec![child("child", 1, "late-owner", "parent")],
    );
    assert_eq!(pending.results[0].parent_state, Some(ParentState::Pending));
    assert_eq!(
        pending.tag_changes[0].drain,
        ScopeDrain::All(RouteCloseReason::ScopeParentEnded)
    );
    sync(
        &mut table,
        "late-owner",
        1,
        vec![parent("parent", "b", "p")],
    );
    let ended = stamp(&table, CHILD, "child");
    assert_eq!(ended.parent_state, Some(ParentState::Ended));
    assert_eq!(ended.attributes.on_behalf_of_agent, None);
}

#[test]
fn billed_scope_ends_with_its_parents_deadline_before_any_sweep() {
    let mut table = table();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = Arc::clone(&now);
    table.set_wall_clock(Arc::new(move || clock.load(Ordering::Relaxed)));
    let timed = parent("parent", "agent", "project").with_expires_at_ms(Some(2_000));
    sync(&mut table, HEAD, 1, vec![timed]);
    sync(
        &mut table,
        CHILD,
        1,
        vec![child("child", 1, HEAD, "parent")],
    );
    let live = stamp(&table, CHILD, "child");
    assert_eq!(live.parent_state, Some(ParentState::Linked));
    assert_eq!(live.attributes.on_behalf_of_agent.as_deref(), Some("agent"));

    now.store(2_000, Ordering::Relaxed);
    let ended = stamp(&table, CHILD, "child");
    assert_eq!(ended.parent_state, Some(ParentState::Ended));
    assert_eq!(ended.attributes.on_behalf_of_agent, None);
    assert_eq!(ended.project_id, None);
    let scope = &table.owners[CHILD].live["child"];
    let refusal = scope.check_billing_link(2_000).unwrap_err();
    assert_eq!(refusal.code, error_codes::SCOPE_PARENT_ENDED);
}

#[test]
fn billed_scope_remembers_live_refs_and_evicts_the_oldest_ended_ref() {
    let mut table = table();
    sync(
        &mut table,
        HEAD,
        1,
        vec![parent("parent", "a", "p"), parent("other", "b", "p")],
    );
    let live = child("live", 1, HEAD, "parent");
    let mut group = vec![live.clone()];
    group.extend(
        (0..MAX_ENDED_BILLING_REFS - 1).map(|n| child(&format!("ended-{n:05}"), 1, HEAD, "parent")),
    );
    sync(&mut table, CHILD, 1, group);
    sync(
        &mut table,
        CHILD,
        2,
        vec![
            live.clone(),
            child("newer", 1, HEAD, "parent"),
            child("newest", 1, HEAD, "parent"),
        ],
    );
    sync(&mut table, CHILD, 3, vec![live]);
    let applied = sync(
        &mut table,
        CHILD,
        4,
        vec![
            child("live", 2, HEAD, "other"),
            child("ended-00000", 2, HEAD, "other"),
            child("ended-00001", 2, HEAD, "other"),
            child("newest", 2, HEAD, "other"),
        ],
    );
    for (index, result) in applied.results.iter().enumerate() {
        if index == 1 {
            assert_ne!(result.outcome, ScopeRecordOutcome::Refused, "{result:?}");
        } else {
            assert_eq!(
                result.code.as_deref(),
                Some(error_codes::SCOPE_BILLING_IDENTITY_CHANGED)
            );
        }
    }
    assert_eq!(
        table.owners[CHILD].ended_billing.by_ref.len(),
        MAX_ENDED_BILLING_REFS
    );
}
