//! `vectors/account-change-v1` against the types. `UPDATE_GOLDEN=1` writes the samples again.

use std::{collections::BTreeMap, fs, path::Path};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use subc_protocol::{account_change::*, ErrorBody};

const MOVE: &str = "6f1d2c0ab4e84937a5c8e2f07b91d354";

fn both_ways<T: Serialize + DeserializeOwned>(body: T) -> Value {
    let value = serde_json::to_value(&body).unwrap();
    let again: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(again).unwrap(), value);
    value
}

fn samples() -> BTreeMap<&'static str, Value> {
    use AccountChangeState::{Accepted, Unknown, Waiting};
    let change = |state| AccountChange::new(MOVE, state);
    let parts = PartsNeedUpdate::new(vec![
        PartToUpdate::new("cerebellum", "Browser and Computer Use"),
        PartToUpdate::new("plexus", "Service Connections"),
    ]);
    let refusal = ErrorBody::new(
        PARTS_NEED_UPDATE,
        "Update Browser and Computer Use and Service Connections first.",
    )
    .with_detail(serde_json::to_value(parts).unwrap());
    BTreeMap::from([
        (
            "set-waiting.json",
            both_ways(SetRequest::new(Some(change(Waiting)))),
        ),
        (
            "set-accepted.json",
            both_ways(SetRequest::new(Some(change(Accepted)))),
        ),
        ("set-none.json", both_ways(SetRequest::new(None))),
        (
            "set-check.json",
            both_ways(SetRequest::check(change(Accepted))),
        ),
        (
            "set-reply.json",
            both_ways(SetReply::new(vec!["aft".into(), "plexus".into()], vec![])),
        ),
        (
            "set-reply-silent.json",
            both_ways(SetReply::new(vec!["aft".into()], vec!["plexus".into()])),
        ),
        ("refused-parts-need-update.json", both_ways(refusal)),
        (
            "tell-waiting.json",
            both_ways(TellRequest::new(Some(change(Waiting)))),
        ),
        (
            "tell-accepted.json",
            both_ways(TellRequest::new(Some(change(Accepted)))),
        ),
        ("tell-none.json", both_ways(TellRequest::new(None))),
        (
            "tell-unknown-state.json",
            both_ways(TellRequest::new(Some(change(Unknown(
                "a_later_state".into(),
            ))))),
        ),
        ("tell-reply.json", both_ways(TellReply::new())),
    ])
}

#[test]
fn account_change_samples_are_the_real_bodies() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/account-change-v1");
    let samples = samples();
    for (name, body) in &samples {
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            let mut sorted = body.clone();
            sorted.sort_all_objects();
            fs::write(
                dir.join(name),
                serde_json::to_string_pretty(&sorted).unwrap() + "\n",
            )
            .unwrap();
        }
        let recorded: Value = serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap();
        assert_eq!(&recorded, body, "{name}");
    }
    let extra = fs::read_dir(&dir)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json") && !samples.contains_key(name.as_str()))
        .collect::<Vec<_>>();
    assert!(extra.is_empty(), "samples without a test: {extra:?}");
}

/// An older part must not use a permission that a state from a later version has ended.
#[test]
fn every_state_but_accepted_stands_still() {
    let state = |name: &str| {
        let request: TellRequest = serde_json::from_value(json!({
            "op": TELL_OP, "account_change": {"id": MOVE, "state": name, "later": 1}
        }))
        .unwrap();
        request.account_change.unwrap().waits()
    };
    assert!(!state("accepted"));
    for name in ["waiting", "Accepted", "", "a_later_state"] {
        assert!(state(name), "{name:?}");
    }
}

#[test]
fn an_id_has_one_form() {
    let valid = |id: &str| AccountChange::new(id, AccountChangeState::Waiting).is_valid();
    assert!(valid(MOVE));
    for id in [
        "",
        &MOVE[1..],
        &MOVE.to_uppercase(),
        &MOVE.replace('6', "g"),
    ] {
        assert!(!valid(id), "{id:?}");
    }
}
