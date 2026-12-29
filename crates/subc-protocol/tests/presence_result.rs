use std::{fs, path::Path};

use cortexkit_causes::{Cause, Causes, Group};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::session::{PresenceResult, PRESENCE_RESULT_OP};

const DEVICE: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn presence_result_vectors_match_the_codec() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/presence-result-v1");
    let update = std::env::var_os("UPDATE_GOLDEN").is_some();
    let mut sums = vec![format!(
        "{:x}  README.md",
        Sha256::digest(fs::read(dir.join("README.md")).unwrap())
    )];
    for (number, name, cause) in [
        (
            5,
            "answered-elsewhere.json",
            Some(("answered_elsewhere", Group::OTHER)),
        ),
        (2, "counted-no.json", None),
        (1, "counted-yes.json", None),
        (
            4,
            "invalid-proof.json",
            Some(("approval_proof_invalid", Group::PERMISSION)),
        ),
        (
            3,
            "waiting-key.json",
            Some(("approval_key_waits", Group::PERMISSION)),
        ),
    ] {
        let causes = cause.map(|(code, group)| {
            Causes::new(vec![Cause::new(code, group).with_module("subc")]).unwrap()
        });
        let result = PresenceResult::new(format!("{number:032x}"), DEVICE.into(), causes);
        let mut bytes = serde_json::to_vec(&result).unwrap();
        bytes.push(b'\n');
        let file = dir.join(name);
        if update {
            fs::write(&file, &bytes).unwrap();
        }
        assert_eq!(fs::read(&file).unwrap(), bytes, "{name}");
        assert_eq!(
            serde_json::from_slice::<PresenceResult>(&bytes).unwrap(),
            result
        );
        sums.push(format!("{:x}  {name}", Sha256::digest(bytes)));
    }
    let sums = sums.join("\n") + "\n";
    let file = dir.join("SHA256SUMS");
    if update {
        fs::write(&file, &sums).unwrap();
    }
    assert_eq!(fs::read_to_string(file).unwrap(), sums);
}

#[test]
fn presence_result_requires_the_verdict_shape_and_ignores_unknown_members() {
    let good = json!({"op": PRESENCE_RESULT_OP, "request_id": "id", "device": DEVICE, "counted": true, "future": {"member":1}});
    let counted: PresenceResult = serde_json::from_value(good.clone()).unwrap();
    assert!(counted.counted);
    assert!(counted.causes.is_none());
    for (field, invalid) in [
        ("op", json!("presence.request")),
        ("device", json!(DEVICE.to_uppercase())),
        ("device", json!("short")),
        ("request_id", Value::Null),
        ("counted", json!("yes")),
        ("counted", json!(false)),
        ("causes", json!(null)),
        (
            "causes",
            json!([{"group":"other","code":"answered_elsewhere","module":"subc"}]),
        ),
    ] {
        let mut bad = good.clone();
        bad[field] = invalid;
        assert!(
            serde_json::from_value::<PresenceResult>(bad).is_err(),
            "{field}"
        );
    }
    let mut bad = good;
    bad["counted"] = json!(false);
    bad["causes"] = json!([]);
    assert!(serde_json::from_value::<PresenceResult>(bad).is_err());
}
