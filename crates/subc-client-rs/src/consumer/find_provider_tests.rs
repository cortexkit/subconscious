use super::*;
use serde_json::{json, Value};

const CAPABILITY: &str = "sample-routing/v1";

fn reply(complete: Value, modules: Value) -> subc_control::CatalogListReply {
    let mut body = json!({"op":"catalog.list","generation":4,"modules":modules,"subc_ops":[]});
    if !complete.is_null() {
        body["catalog_complete"] = complete;
    }
    serde_json::from_value(body).unwrap()
}

fn module(id: &str, state: &str, enabled: Value, provides: Option<&str>) -> Value {
    let mut entry = json!({
        "module_id": id, "state": state, "configured_enabled": enabled,
        "ready": state == "running", "roles": [], "control_ops": [],
    });
    if let Some(capability) = provides {
        entry["capabilities"] = json!({"provides": [capability], "requires": []});
    }
    entry
}

#[test]
fn a_restarting_provider_is_away_and_not_missing() {
    for state in [
        "restarting",
        "starting",
        "stopped",
        "failed",
        "a-future-state",
    ] {
        let list = reply(
            json!(true),
            json!([module("router", state, json!(true), Some(CAPABILITY))]),
        );
        let CapabilityProvider::Away(away) =
            provider_when_none_is_listed(&list, CAPABILITY).unwrap()
        else {
            panic!("{state} counts as away");
        };
        assert_eq!(away[0].0, "router");
        assert!(capability_claimants(&list.modules, CAPABILITY).is_empty());
    }
}

#[test]
fn nobody_offers_it_only_when_the_service_can_say_so() {
    let other = module("other", "running", json!(true), Some("other/v1"));
    let switched_off = module("router", "disabled", json!(false), Some(CAPABILITY));
    let undeclared = module("new", "starting", json!(true), None);
    let undeclared_off = module("new", "disabled", json!(false), None);
    for (complete, modules, expected) in [
        (json!(true), json!([other]), CapabilityProvider::NotOffered),
        (
            json!(true),
            json!([other, switched_off, undeclared_off]),
            CapabilityProvider::NotOffered,
        ),
        // The service is still going through its modules.
        (json!(false), json!([other]), CapabilityProvider::Unknown),
        // An older one never lists what doesn't run.
        (
            Value::Null,
            json!([other]),
            CapabilityProvider::OlderService,
        ),
        // Nobody knows yet what this one offers.
        (
            json!(true),
            json!([other, undeclared]),
            CapabilityProvider::Unknown,
        ),
        (
            json!(true),
            json!([other, module("new", "restarting", Value::Null, None)]),
            CapabilityProvider::Unknown,
        ),
        // Waiting for these would last for good.
        (
            json!(true),
            json!([
                other,
                module("broken", "failed", json!(true), None),
                module("resting", "stopped", json!(true), None),
                module("odd", "a-future-state", json!(true), None),
            ]),
            CapabilityProvider::NotOffered,
        ),
        // It came between the two readings.
        (
            json!(true),
            json!([module("router", "running", json!(true), Some(CAPABILITY))]),
            CapabilityProvider::Running("router".into()),
        ),
    ] {
        let list = reply(complete, modules);
        assert_eq!(
            provider_when_none_is_listed(&list, CAPABILITY).unwrap(),
            expected,
            "{list:?}"
        );
    }
}
