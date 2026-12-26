//! What the phone gets beside the plan: the changes in words and whether each
//! loosens a protection.

use super::*;

#[tokio::test]
async fn plan_texts_of_a_waiting_change_go_on_the_card_in_the_plans_order() {
    let limit = |title: &str| json!({"limit":{"type":"integer","title":title,"description":"Limit","default":1,"x-ck-bound":"lower_only"}});
    let mut fixture =
        Fixture::build_with_extra_settings(false, false, Some(limit("Open files"))).await;
    std::fs::write(
        fixture.scratch.0.join("cortexkit/b.jsonc"),
        b"{\"limit\":2}",
    )
    .unwrap();
    Arc::get_mut(&mut fixture.handler)
        .unwrap()
        .config_review_test_reply = Some(subc_protocol::config::ConfigReviewReply::new(
        vec![],
        vec![],
    ));
    let prepared = fixture
        .owner
        .prepare_pending_settings()
        .await
        .unwrap()
        .unwrap();
    fixture.plan = fixture
        .handler
        .review_config_plan(fixture.owner.clone(), prepared)
        .await
        .unwrap();
    assert!(fixture.plan.settings_file_change.is_some());
    let apply = {
        let handler = fixture.handler.clone();
        let owner = fixture.owner.clone();
        let digest = fixture.plan.digest.clone();
        let token = owner.next_settings_request_order();
        tokio::spawn(async move {
            handler
                .request_pending_settings_approval(
                    owner,
                    digest,
                    super::super::one_card::AutomaticSettingsAttempt {
                        token,
                        feedback: None,
                        replaces: None,
                        of_a_project: false,
                    },
                )
                .await
        })
    };
    let (_, card, raw) = fixture.request_with_wire().await;
    assert_eq!(card.field_texts, fixture.plan.field_texts);
    let raw: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    let fields = raw["plan"]["changeset"]["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2);
    for member in ["field_texts", "field_directions"] {
        let rows = raw[member].as_array().unwrap();
        assert_eq!(rows.len(), fields.len(), "{member}");
        for (row, field) in rows.iter().zip(fields) {
            assert_eq!(row["module_id"], field["module_id"], "{member}");
            assert_eq!(row["path"], field["path"], "{member}");
        }
        assert!(raw["plan"].get(member).is_none());
    }
    assert_eq!(raw["field_directions"][1]["direction"], "loosens");
    assert_eq!(
        raw["field_texts"][1],
        json!({"module_id":"b","path":"/limit","module_name":"b",
            "title":"Open files","from":"1","to":"2"})
    );
    apply.abort();
    let _ = apply.await;
    fixture.stop().await;
}
