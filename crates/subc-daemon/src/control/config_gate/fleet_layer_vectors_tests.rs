use super::{
    activate_pending, call, edit_plan_handler, frame, normalize_capture, stamp_and_activate,
};
use crate::config_gate::fleet::{subject::FleetValue, test_support};
use crate::config_gate::{GateError, ReviewAdmission};
use crate::forwarding::ModuleControlRpcOutcome;
use crate::registry::{ConnectionId, ModuleRegistration};
use crate::router::RouteCtx;
use serde_json::{json, Value};
use std::sync::Arc;
use subc_config::{ApplyKind, FieldChange, Layer, RecordedValue};
use subc_protocol::config::{ConfigGetReply, ConfigLayer, ConfigReviewReply, ConfigReviewRequest};
use subc_protocol::fleet_settings::FleetRecordState;
use subc_protocol::manifest::{Concurrency, ModuleManifest};
use subc_protocol::{FrameType, PROTOCOL_VERSION};

struct Admitted;

impl ReviewAdmission for Admitted {
    fn check(&self, _: &ModuleRegistration) -> Result<(), GateError> {
        Ok(())
    }
}

#[tokio::test]
async fn config_fleet_layer_vectors_match_real_handler_bytes() {
    let root = cortexkit_test_support::ScratchDir::new("fleet-layer-vectors");
    let (handler, owner_ctx, _owner_outbound) = edit_plan_handler(
        &root,
        b"{}",
        json!({"limit":{"type":"integer","description":"Limit","default":1,"x-ck-fleet":true}}),
    );
    let handler = handler.with_config_review_admission(Arc::new(Admitted));
    let runtime = handler.config_runtime.as_ref().unwrap();
    stamp_and_activate(&handler, &owner_ctx);

    let device = test_support::TestDevice::new(1);
    let (record, payload) = test_support::setting(
        "demo",
        "/limit",
        &FleetValue::Set(json!(12)),
        1,
        None,
        &test_support::id('1'),
    );
    let delivery = runtime
        .fleet_deliver(
            Some(test_support::MACHINE),
            test_support::request(
                vec![device.row(1, None)],
                vec![device.sign(&record, &payload)],
            ),
        )
        .unwrap();
    assert_eq!(delivery.results[0].state, FleetRecordState::Applied);
    let generation = runtime.history().unwrap().0.last().unwrap().id;
    activate_pending(runtime, generation);

    let module = ConnectionId::new(10);
    handler
        .registry
        .register_with_control_ops(
            ModuleManifest::builder("demo", "0.1.0").build(),
            PROTOCOL_VERSION,
            module,
            vec!["config.review".into()],
        )
        .unwrap();
    let (tx, mut outbound) = tokio::sync::mpsc::channel(8);
    let module_ctx = RouteCtx {
        connection_id: module,
        egress: crate::FrameSink::new(tx),
    };
    handler
        .forwarding
        .register_module_connection(
            module,
            "demo".into(),
            PROTOCOL_VERSION,
            Concurrency::ModuleManaged,
            module_ctx.egress.clone(),
        )
        .unwrap();

    let mut get =
        Box::pin(handler.handle_control_frame(&module_ctx, frame(json!({"op":"config.get"}))));
    let response = tokio::select! {
        reply = &mut get => panic!("get returned before sending the active view: {reply:?}"),
        response = outbound.recv() => response.unwrap(),
    };
    assert_eq!(response.frame.header.ty, FrameType::Response);
    response.flushed.unwrap().send(()).unwrap();
    assert!(get.await.unwrap().is_empty());
    let get_body: Value = serde_json::from_slice(&response.frame.body).unwrap();
    let reply: ConfigGetReply = serde_json::from_value(get_body.clone()).unwrap();
    let active = reply.active.unwrap();
    assert_eq!(active.generation, generation);
    assert_eq!(active.effective["limit"], 12);
    assert_eq!(active.sources["/limit"], Layer::Fleet);
    assert_eq!(active.layers[0].layer, ConfigLayer::Fleet);

    let plan_request = json!({"op":"config.plan", "base_generations":{"demo":generation},
        "edits":[{"module_id":"demo", "layer":"user", "path":"/limit", "set":4}]});
    let mut plan = Box::pin(call(&handler, &owner_ctx, plan_request));
    let review_frame = tokio::select! {
        reply = &mut plan => panic!("plan returned before dispatching the review: {reply}"),
        review = outbound.recv() => review.unwrap().frame,
    };
    assert_eq!(review_frame.header.ty, FrameType::Request);
    let review_body: Value = serde_json::from_slice(&review_frame.body).unwrap();
    let review: ConfigReviewRequest = serde_json::from_value(review_body.clone()).unwrap();
    assert_eq!(review.base_generation, generation);
    let [fleet, user] = review.layers.as_slice() else {
        panic!("expected a fleet snapshot followed by a user snapshot: {review_body}");
    };
    assert_eq!(fleet, &active.layers[0]);
    assert_eq!(user.layer, ConfigLayer::User);
    let user_document: Value = serde_json::from_slice(user.bytes.as_deref().unwrap()).unwrap();
    assert_eq!(user_document, json!({"limit":4}));

    let mut field = FieldChange::new(
        "demo",
        "/limit",
        RecordedValue::new(json!(12)),
        RecordedValue::new(json!(4)),
        ApplyKind::Live,
    );
    field.old_source = Layer::Fleet;
    field.new_source = Layer::User;
    let reviewed = ConfigReviewReply::new(vec![field], vec![]);
    handler
        .forwarding
        .complete_module_control_rpc(
            module,
            review_frame.header.corr,
            Some("config.review"),
            ModuleControlRpcOutcome::RawResponse(serde_json::to_vec(&reviewed).unwrap()),
        )
        .unwrap();
    let plan_reply = plan.await;
    assert!(plan_reply["view"].get("refusals").is_none(), "{plan_reply}");

    for (name, body) in [
        ("fleet-layer.get.reply.json", get_body),
        ("fleet-layer.review.request.json", review_body),
    ] {
        test_support::vector(
            name,
            &normalize_capture(body, root.to_str().unwrap(), false),
        );
    }
}
