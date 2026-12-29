use super::*;
use crate::registry::ConnectionId;
use crate::scopes::{reserved, ParentState, ScopeDrain};
use subc_protocol::{
    scope::{ScopeAttributes, ScopeCarrier, ScopeParent},
    RouteCloseReason,
};

const OWNER: &str = "thalamus-harness";
const MANAGED: &str = "managed-owner";

fn table() -> ScopeTable {
    ScopeTable::new([MANAGED.to_string()])
}

fn scope(name: &str, personal: bool) -> ScopeRecord {
    ScopeRecord::new(name, 1, ScopeKind::Head)
        .with_attributes(ScopeAttributes::new().with_personal(personal))
}

#[test]
fn personal_owner_and_every_incompatible_record_field_are_checked() {
    let mut table = table();
    let personal = scope("chat", true);
    let forbidden = [
        personal
            .clone()
            .with_attributes(personal.attributes.clone().with_agent_id(Some("a".into()))),
        personal.clone().with_attributes(
            personal
                .attributes
                .clone()
                .with_on_behalf_of_agent(Some("a".into())),
        ),
        personal
            .clone()
            .with_attributes(personal.attributes.clone().with_delegates(true)),
        personal
            .clone()
            .with_attributes(personal.attributes.clone().with_run_id(Some("r".into()))),
        personal
            .clone()
            .with_attributes(personal.attributes.clone().with_flow_id(Some("f".into()))),
        personal
            .clone()
            .with_attributes(personal.attributes.clone().with_flow_version(Some(1))),
        personal.clone().with_attributes(
            personal
                .attributes
                .clone()
                .with_flow_code_hash(Some("a".repeat(64))),
        ),
        personal.clone().with_attributes(
            personal
                .attributes
                .clone()
                .with_flow_install_id(Some("i".into())),
        ),
        personal.clone().with_billed_to_parent(true),
        personal.clone().with_child_owners(vec![reserved(OWNER)]),
        ScopeRecord::new("chat", 1, ScopeKind::Federated)
            .with_attributes(personal.attributes.clone()),
    ];
    let connection = ConnectionId::new(1);
    for (generation, record) in forbidden.into_iter().enumerate() {
        let reply = table
            .sync(
                OWNER,
                connection,
                |_| true,
                generation as u64 + 1,
                vec![record],
            )
            .unwrap();
        assert_eq!(
            reply.results[0].code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
    }
    for (owner, connection) in [(MANAGED, 2), ("other-owner", 3)] {
        let reply = table
            .sync(
                owner,
                ConnectionId::new(connection),
                |_| true,
                1,
                vec![personal.clone()],
            )
            .unwrap();
        assert_eq!(
            reply.results[0].code.as_deref(),
            Some(error_codes::SCOPE_ATTRIBUTE_NOT_PERMITTED)
        );
    }
}

#[test]
fn personal_requires_explicit_carriers_and_cannot_change_mark_in_place() {
    let mut table = table();
    let connection = ConnectionId::new(1);
    let bad = scope("bad", true).with_carriers(vec![ScopeCarrier::new(reserved(MANAGED))]);
    let good = scope("chat", true).with_carriers(vec![
        ScopeCarrier::new(reserved(MANAGED)).with_targets(Some(vec!["provider".into()]))
    ]);
    let managed = scope("managed", false);
    let reply = table
        .sync(OWNER, connection, |_| true, 1, vec![bad, good, managed])
        .unwrap();
    assert_eq!(
        reply.results[0].code.as_deref(),
        Some(error_codes::SCOPE_CARRIER_TARGETS_INVALID)
    );
    assert!(reply.results[1..]
        .iter()
        .all(|result| result.code.is_none()));
    let reply = table
        .apply(
            OWNER,
            connection,
            |_| true,
            2,
            vec![scope("chat", false), scope("managed", true)],
            vec![],
        )
        .unwrap();
    for result in reply.results {
        assert_eq!(
            result.code.as_deref(),
            Some(error_codes::SCOPE_PERSONAL_CHANGED)
        );
    }
    assert_eq!(
        table
            .describe(&reserved(OWNER), "chat")
            .stamp
            .unwrap()
            .attributes
            .personal,
        Some(true)
    );
    assert_eq!(
        table
            .describe(&reserved(OWNER), "managed")
            .stamp
            .unwrap()
            .attributes
            .personal,
        None
    );
}

#[test]
fn personal_parent_rule_refuses_known_mismatches_and_settles_pending_links() {
    let mut table = table();
    let managed_conn = ConnectionId::new(1);
    let personal_conn = ConnectionId::new(2);
    let parent = |owner, name| Some(ScopeParent::new(reserved(owner), name, 1));
    let pending = table
        .sync(
            MANAGED,
            managed_conn,
            |_| true,
            1,
            vec![
                scope("outside-chat", false).with_parent(parent(OWNER, "chat")),
                scope("outside-work", false).with_parent(parent(OWNER, "work")),
            ],
        )
        .unwrap();
    assert!(pending
        .results
        .iter()
        .all(|result| result.parent_state == Some(ParentState::Pending)));

    let settled = table
        .sync(
            OWNER,
            personal_conn,
            |_| true,
            1,
            vec![
                scope("chat", true),
                scope("work", false).with_child_owners(vec![reserved(MANAGED)]),
                scope("wrong-personal", true).with_parent(parent(OWNER, "work")),
                scope("wrong-managed", false).with_parent(parent(OWNER, "chat")),
                scope("wrong-owner", true).with_parent(parent("unsynced-owner", "chat")),
                scope("subagent", true).with_parent(parent(OWNER, "chat")),
                scope("subtask", false).with_parent(parent(OWNER, "work")),
            ],
        )
        .unwrap();
    for result in &settled.results[2..5] {
        assert_eq!(
            result.code.as_deref(),
            Some(error_codes::SCOPE_PARENT_NOT_PERMITTED)
        );
    }
    assert_eq!(settled.results[5].parent_state, Some(ParentState::Linked));
    assert_eq!(settled.results[6].parent_state, Some(ParentState::Linked));
    let managed_stamp = table.describe(&reserved(OWNER), "subtask").stamp.unwrap();
    assert!(serde_json::to_value(managed_stamp).unwrap()["attributes"]
        .get("personal")
        .is_none());
    assert_eq!(
        table
            .describe(&reserved(MANAGED), "outside-work")
            .stamp
            .unwrap()
            .parent_state,
        Some(ParentState::Linked)
    );
    let ended = table
        .describe(&reserved(MANAGED), "outside-chat")
        .stamp
        .unwrap();
    assert_eq!(ended.parent_state, Some(ParentState::Ended));
    assert_eq!(ended.attributes.personal, None);
    assert!(settled.tag_changes.iter().any(|change| {
        change.owner == MANAGED
            && change.scope_ref == "outside-chat"
            && matches!(
                change.drain,
                ScopeDrain::All(RouteCloseReason::ScopeParentEnded)
            )
    }));
}
