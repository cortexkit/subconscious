use super::*;
use crate::config_gate::runtime::EditNoteAnswer;
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_protocol::{
    config::ConfigReviewReply,
    session::{ConfigEditBy, ConfigEditNote},
};

pub(super) async fn sample(ctx: &RouteCtx) -> Value {
    const AGENT: &str = "agent_1234567890abcdef1234567890abcdef";
    const REASON: &str = "Show one more result in each report";

    async fn call(handler: &ControlHandler, ctx: &RouteCtx, body: &Value) -> Value {
        let replies = Box::pin(handler.handle_control_frame(ctx, request(body.clone())))
            .await
            .unwrap();
        let [reply] = replies.as_slice() else {
            panic!("expected one reply")
        };
        assert_eq!(reply.header.ty, FrameType::Response);
        serde_json::from_slice(&reply.body).unwrap()
    }

    let rig = SettingsRig::new();
    rig.stamp();
    rig.activate();
    let path = rig.root.join("cortexkit/sample-reader.jsonc");
    let before = std::fs::read(&path).unwrap();
    let after =
        br#"{"limit":5,"group":{"enabled":true},"credential":{"vault_ref":"sample-reference"}}"#;
    rig.write(after);
    let mut note = ConfigEditNote::new(
        path.to_string_lossy(),
        Some(subc_config::raw_digest(&before)),
        Some(subc_config::raw_digest(after)),
        ConfigEditBy::Command,
    );
    note.agent_id = Some(AGENT.into());
    note.description = Some(REASON.into());
    assert!(matches!(
        rig.owner.record_edit_note(note).await.unwrap(),
        EditNoteAnswer::Recorded(true)
    ));

    let mut handler = handler(&rig);
    let mut field = FieldChange::new(
        "sample-reader",
        "/limit",
        RecordedValue::new(json!(4)),
        RecordedValue::new(json!(5)),
        ApplyKind::Live,
    );
    field.old_source = Layer::User;
    field.new_source = Layer::User;
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![field], vec![]));

    let status_request = json!({"op":"config.status"});
    let mut status_reply = call(&handler, ctx, &status_request).await;
    assert_eq!(status_reply["status"]["pending_proposals"], 1);
    // The sample shows a release service, whatever the switches of the test binary
    // are, and nothing of the computer that runs the test.
    for member in [
        "development_switches",
        "missing_approval_surfaces",
        "ungated_inputs",
        "warnings",
    ] {
        assert!(status_reply["status"][member].is_array(), "{member}");
        status_reply["status"][member] = json!([]);
    }

    let plan_request = json!({"op":"config.plan"});
    let plan_reply = call(&handler, ctx, &plan_request).await;
    assert_eq!(
        plan_reply["view"]["authors"],
        json!([{"agent_id":AGENT,"by":"command","description":REASON}])
    );
    assert_eq!(
        plan_reply["view"]["field_authors"],
        json!([{"authors":[0]}])
    );
    let get_request = json!({"op":"config.plan_get","digest":plan_reply["view"]["digest"]});
    let get_reply = call(&handler, ctx, &get_request).await;
    assert_eq!(get_reply["view"], plan_reply["view"]);

    let root = rig.root.to_string_lossy();
    let mut view = normalize_pending_capture(plan_reply["view"].clone(), &root, false);
    view["plan"]["daemon_incarnation"] = json!("example-daemon");
    let plan: subc_config::Plan = serde_json::from_value(view["plan"].clone()).unwrap();
    view["digest"] = json!(plan.digest().unwrap());
    json!([
        {"request":status_request,"reply":normalize_pending_capture(status_reply, &root, false)},
        {"request":plan_request,"reply":{"op":"config.plan","view":view}},
        {"request":{"op":"config.plan_get","digest":view["digest"]},
            "reply":{"op":"config.plan_get","view":view}},
    ])
}
