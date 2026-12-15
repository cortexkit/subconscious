use super::{
    case_replies, change, deliver_shared, edit_plan_handler, shared_units, spend_properties,
    test_support, Fixture, Layer, MapCase, ScratchDir,
};
use serde_json::{json, Value};

#[path = "fleet_bound_vectors_tests.rs"]
mod bound;

const DAY: &str = "/spend_limits/overall/day_usd";
const SHARED_DAY: u32 = 100;
const LOCAL_DAY: u32 = 75;

fn split_period_settings(description: &str, bound: Option<&str>) -> Value {
    let leaf = |description| {
        let mut leaf = json!({
            "type": "number", "description": description, "x-ck-fleet": true,
            "x-ck-required": false
        });
        if let Some(bound) = bound {
            leaf["x-ck-bound"] = json!(bound);
        }
        leaf
    };
    json!({
        "type": "object", "description": description, "unevaluatedProperties": false,
        "properties": {
            "day_usd": leaf("Daily limit in USD"),
            "month_usd": leaf("Monthly limit in USD")
        }
    })
}

fn split_spend_properties() -> Value {
    let mut properties = spend_properties();
    properties["spend_limits"]["properties"]["overall"] =
        split_period_settings("Overall limits", None);
    properties["spend_limits"]["properties"]["alfonso_default"] =
        split_period_settings("Default limits", None);
    properties
}

fn split_shared_units() -> [(&'static str, Value); 10] {
    let [_, _, alfonso, project, sign_in, at_limit, when_unreachable, media] = shared_units();
    [
        ("overall/day_usd", json!(SHARED_DAY)),
        ("overall/month_usd", json!(1000)),
        ("alfonso_default/day_usd", json!(20)),
        ("alfonso_default/month_usd", json!(200)),
        alfonso,
        project,
        sign_in,
        at_limit,
        when_unreachable,
        media,
    ]
}

#[tokio::test]
async fn config_fleet_split_override_vectors_match_real_handler_bytes() {
    let fixture = Fixture {
        prefix: "fleet-split",
        units: &split_shared_units(),
        record_ids: "123456789a",
    };
    let root = ScratchDir::new("fleet-split-vectors");
    let (mut handler, ctx, _rx) = edit_plan_handler(&root, b"{}", split_spend_properties());
    deliver_shared(&handler, &fixture);

    let cases = [
        MapCase {
            name: "h-day-here",
            path: DAY,
            action: json!({"set": LOCAL_DAY}),
            changes: vec![change(
                DAY,
                json!(SHARED_DAY),
                json!(LOCAL_DAY),
                Layer::Fleet,
                Layer::User,
            )],
            user: json!({"spend_limits": {"overall": {"day_usd": LOCAL_DAY}}}),
        },
        MapCase {
            name: "i-day-back-to-shared",
            path: DAY,
            action: json!({"remove": true}),
            changes: vec![change(
                DAY,
                json!(LOCAL_DAY),
                json!(SHARED_DAY),
                Layer::User,
                Layer::Fleet,
            )],
            user: json!({"spend_limits": {"overall": {}}}),
        },
    ];
    let mut samples = Vec::new();
    for case in cases {
        samples.extend(Box::pin(case_replies(&mut handler, &ctx, &root, &fixture, case)).await);
    }
    for (name, sample) in samples {
        test_support::vector(&name, &sample);
    }
}
