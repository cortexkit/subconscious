use super::super::super::{
    activate_pending, approve_vector_plan, call, normalize_capture, normalized_view,
    stamp_and_activate,
};
use super::{
    change, deliver_shared, edit_plan_handler, split_period_settings, test_support, Fixture,
    ScratchDir, DAY, SHARED_DAY,
};
use crate::control::ControlHandler;
use crate::machine_id::MachineId;
use crate::router::RouteCtx;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use cortexkit_fleet_records::Record;
use serde_json::{json, Value};
use subc_config::{ApprovalChannel, FieldChange, Layer};
use subc_control::config::{ConfigControlResponse, ConfigFleetPlan, ConfigPlanView};
use subc_protocol::{config::ConfigReviewReply, fleet_settings::FleetRecordState};

fn bound_spend_properties() -> Value {
    json!({"spend_limits": {
        "type": "object", "description": "Spend limits", "unevaluatedProperties": false,
        "properties": {
            "overall": split_period_settings("Overall limits", Some("lower_only")),
            "alfonso_default": split_period_settings("Default limits", Some("lower_only"))
        }
    }})
}

fn normalize_fleet_plan(reply: &Value, id: &str) -> ConfigFleetPlan {
    let mut plan = ConfigFleetPlan::from_reply(&serde_json::to_vec(reply).unwrap()).unwrap();
    let bytes = URL_SAFE_NO_PAD.decode(&plan.record_b64url).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        plan.record
    );
    let Record::Setting(mut record) = Record::decode(&bytes).unwrap() else {
        panic!("expected a setting record: {reply}");
    };
    // Replace the random id and wall-clock time before signing so the held
    // record and its digests are stable in the subsequent replies as well.
    record.id = id.to_owned();
    record.issued_at_ms = test_support::NOW_MS;
    let bytes = Record::Setting(record).canonical_bytes().unwrap();
    plan.record = serde_json::from_slice(&bytes).unwrap();
    plan.record_b64url = URL_SAFE_NO_PAD.encode(bytes);
    plan
}

async fn read_replies(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    fleet: u32,
    local: Option<u32>,
    record_id: &str,
) -> [(&'static str, Value); 3] {
    let show_request = json!({"op":"config.show", "module_id":"demo"});
    let show = call(handler, ctx, show_request.clone()).await;
    assert_eq!(
        show["effective"].pointer(DAY),
        Some(&json!(local.unwrap_or(fleet)))
    );
    assert_eq!(
        show["sources"][DAY],
        if local.is_some() { "user" } else { "fleet" }
    );
    let through_request = json!({"op":"config.show", "module_id":"demo", "through":"fleet"});
    let through = call(handler, ctx, through_request.clone()).await;
    assert_eq!(through["effective"].pointer(DAY), Some(&json!(fleet)));
    assert_eq!(through["sources"][DAY], "fleet");
    let status_request = json!({"op":"config.fleet_status", "module_id":"demo"});
    let status = call(handler, ctx, status_request.clone()).await;
    let subjects = status["subjects"].as_array().unwrap();
    assert_eq!(subjects.len(), 4);
    let day = subjects.iter().find(|row| row["pointer"] == DAY).unwrap();
    assert_eq!(day["record_id"], record_id);
    if local.is_some() {
        assert_eq!(day["state"], "applied_overridden");
        assert_eq!(day["overridden"], json!([DAY]));
    } else {
        assert_eq!(day["state"], "applied");
        assert_eq!(day["overridden"], json!([]));
    }
    [
        ("show", json!({"request": show_request, "reply": show})),
        (
            "show-through-fleet",
            json!({"request": through_request, "reply": through}),
        ),
        (
            "status",
            json!({"request": status_request, "reply": status}),
        ),
    ]
}

fn write_sample(case: &str, suffix: &str, sample: Value, root: &str) {
    test_support::vector(
        &format!("fleet-bound-{case}-{suffix}.json"),
        &normalize_capture(sample, root, false),
    );
}

async fn local_plan(
    handler: &mut ControlHandler,
    ctx: &RouteCtx,
    generation: u64,
    action: Value,
    change: FieldChange,
) -> (Value, ConfigPlanView) {
    handler.config_review_test_reply = Some(ConfigReviewReply::new(vec![change.clone()], vec![]));
    let mut edit = json!({"module_id":"demo", "layer":"user", "path":DAY});
    edit.as_object_mut()
        .unwrap()
        .extend(action.as_object().unwrap().clone());
    let request =
        json!({"op":"config.plan", "base_generations":{"demo":generation}, "edits":[edit]});
    let reply = call(handler, ctx, request.clone()).await;
    let view: ConfigPlanView = serde_json::from_value(reply["view"].clone()).unwrap();
    assert!(view.refusals.is_empty(), "{reply}");
    assert!(!view.unstamped, "{reply}");
    assert_eq!(view.plan.changeset.fields, [change]);
    (request, view)
}

#[tokio::test]
async fn config_fleet_bound_vectors_match_real_handler_bytes() {
    let fixture = Fixture {
        prefix: "fleet-bound",
        units: &[
            ("overall/day_usd", json!(SHARED_DAY)),
            ("overall/month_usd", json!(1000)),
            ("alfonso_default/day_usd", json!(20)),
            ("alfonso_default/month_usd", json!(200)),
        ],
        record_ids: "1234",
    };
    let root = ScratchDir::new("fleet-bound-vectors");
    let (handler, ctx, _rx) = edit_plan_handler(&root, b"{}", bound_spend_properties());
    let mut handler =
        handler.with_machine_id(Some(MachineId::parse(test_support::MACHINE).unwrap()));
    let owner = handler.config_runtime.clone().unwrap();
    stamp_and_activate(&handler, &ctx);
    deliver_shared(&handler, &fixture);
    let mut generation = owner.history().unwrap().0.last().unwrap().id;
    activate_pending(&owner, generation);
    let device = test_support::TestDevice::new(1);
    let mut held_id = test_support::id('1');

    const FLEET_HIGH: u32 = 125;
    for (case, set, record_generation, digit) in [
        ("h-fleet-lower", 75, 2, 'b'),
        ("i-fleet-raise", FLEET_HIGH, 3, 'c'),
    ] {
        let edit = json!({"op":"config.plan", "base_generations":{"demo":generation},
            "edits":[{"module_id":"demo", "layer":"fleet", "path":DAY, "set":set}]});
        let reply = call(&handler, &ctx, edit.clone()).await;
        let record_id = test_support::id(digit);
        let plan = normalize_fleet_plan(&reply, &record_id);
        assert_eq!(plan.record["supersedes"], held_id);
        assert_eq!(plan.record["generation"], record_generation);
        let delivered = owner
            .fleet_deliver(
                Some(test_support::MACHINE),
                test_support::request(vec![device.row(1, None)], vec![device.sign_plan(&plan)]),
            )
            .unwrap();
        assert_eq!(delivered.results[0].state, FleetRecordState::Applied);
        let history = owner.history().unwrap().0;
        let latest = history.last().unwrap();
        assert_eq!(latest.id, generation + 1);
        assert_eq!(latest.approval_channel, ApprovalChannel::FleetRecord);
        generation = latest.id;
        activate_pending(&owner, generation);
        let root = root.to_str().unwrap();
        write_sample(
            case,
            "plan",
            json!({"request": edit, "reply": ConfigControlResponse::FleetPlan(plan)}),
            root,
        );
        for (suffix, sample) in Box::pin(read_replies(&handler, &ctx, set, None, &record_id)).await
        {
            write_sample(case, suffix, sample, root);
        }
        held_id = record_id;
    }

    let mut previous = (FLEET_HIGH, Layer::Fleet);
    for (case, set, tightening_only) in [
        ("j-local-lower", 100, false),
        ("j2-local-lower-existing", 80, true),
        ("k-local-raise", 150, false),
    ] {
        let (request, view) = Box::pin(local_plan(
            &mut handler,
            &ctx,
            generation,
            json!({"set": set}),
            change(DAY, json!(previous.0), json!(set), previous.1, Layer::User),
        ))
        .await;
        assert_eq!(view.tightening_only, tightening_only, "{case}");
        generation = approve_vector_plan(&owner, &ctx, &view);
        activate_pending(&owner, generation);
        let user_file = std::fs::read_to_string(root.join("cortexkit/demo.jsonc")).unwrap();
        let root_path = root.to_str().unwrap();
        write_sample(
            case,
            "plan",
            json!({
                "request": request,
                "reply": {"op":"config.plan", "view": normalized_view(view, root_path)},
                "user_file_after_apply": user_file
            }),
            root_path,
        );
        for (suffix, sample) in Box::pin(read_replies(
            &handler,
            &ctx,
            FLEET_HIGH,
            Some(set),
            &held_id,
        ))
        .await
        {
            write_sample(case, suffix, sample, root_path);
        }
        previous = (set, Layer::User);
    }
}
