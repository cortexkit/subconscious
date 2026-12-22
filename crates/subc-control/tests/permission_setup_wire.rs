use std::fmt::Debug;

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use subc_control::{
    PermissionSetupFeature as Feature, PermissionSetupFileIdentity, PermissionSetupInstallId,
    PermissionSetupInventoryModule, PermissionSetupInventoryReply, PermissionSetupInventoryRequest,
    PermissionSetupInventoryRow, PermissionSetupModule as Module, PermissionSetupPendingRequest,
    PermissionSetupPermission as Permission, PermissionSetupProgram as Program,
    PermissionSetupRequestId, PermissionSetupResolveReply, PermissionSetupResolveRequest,
    PermissionSetupShowReply, PermissionSetupShowRequest, PermissionSetupTarget,
    PermissionSetupWatchRequest, PermissionSetupWatchSnapshot, PermissionSetupWithdrawReply,
    PermissionSetupWithdrawRequest, PermissionStatusPair, PermissionStatusReply,
    PermissionStatusRequest, PermissionStatusRow, PermissionStatusState, RouteTargetPin,
    PERMISSION_SETUP_MACOS_ROWS,
};

const EXAMPLES: &str = include_str!("golden/permission_setup.jsonl");

fn example(index: usize) -> &'static str {
    EXAMPLES.lines().nth(index).unwrap()
}

fn rejected<T: DeserializeOwned>(wire: &str) -> serde_json::Error {
    match serde_json::from_str::<T>(wire) {
        Ok(_) => panic!("accepted malformed {}: {wire}", std::any::type_name::<T>()),
        Err(err) => err,
    }
}

fn golden<T: Serialize + DeserializeOwned + Debug + Eq>(value: T, index: usize) {
    let wire = example(index);
    assert_eq!(serde_json::to_string(&value).unwrap(), wire);
    assert_eq!(serde_json::from_str::<T>(wire).unwrap(), value);

    let inner = wire.strip_prefix('{').unwrap().strip_suffix('}').unwrap();
    rejected::<T>(&format!(r#"{{"unexpected":true,{inner}}}"#));
    rejected::<T>(&format!(r#"{{{inner},{inner}}}"#));
    rejected::<T>("[]");
}

fn target() -> PermissionSetupTarget {
    RouteTargetPin {
        incarnation: "d1".into(),
        spawn: 7,
    }
    .into()
}

fn identity() -> PermissionSetupFileIdentity {
    PermissionSetupFileIdentity {
        device: 12,
        inode: 345,
        mtime_sec: 1797760000,
        mtime_nsec: 123456789,
        ctime_sec: 1797760000,
        ctime_nsec: 345678901,
    }
}

fn resolve_reply(identity: PermissionSetupFileIdentity) -> PermissionSetupResolveReply {
    PermissionSetupResolveReply::new(
        "i1".parse().unwrap(),
        Program::CerebellumFda,
        "/example/bin/ck-cerebellum-fda".into(),
        "a".repeat(64),
        identity,
    )
    .unwrap()
}

#[test]
fn permission_setup_twelve_examples_round_trip_as_closed_bodies() {
    let request_id: PermissionSetupRequestId = "r1".parse().unwrap();
    let install_id: PermissionSetupInstallId = "i1".parse().unwrap();
    let permissions = vec![Permission::Accessibility, Permission::ScreenRecording];

    golden(
        PermissionSetupShowRequest::new(Feature::ComputerUse, permissions.clone()).unwrap(),
        0,
    );
    golden(PermissionSetupShowReply::new(request_id.clone(), 300000), 1);
    golden(PermissionSetupWithdrawRequest::new(request_id.clone()), 2);
    golden(PermissionSetupWithdrawReply::new(), 3);
    golden(PermissionSetupWatchRequest::new(), 4);
    golden(
        PermissionSetupWatchSnapshot::new(vec![PermissionSetupPendingRequest::new(
            request_id,
            Module::Cerebellum,
            target(),
            Feature::ComputerUse,
            permissions,
            298000,
        )]),
        5,
    );
    golden(PermissionSetupInventoryRequest::new(), 6);
    golden(
        PermissionSetupInventoryReply::new(vec![PermissionSetupInventoryModule::new(
            Module::Cerebellum,
            target(),
            vec![PermissionSetupInventoryRow::new(
                PERMISSION_SETUP_MACOS_ROWS[6],
                None,
            )],
        )]),
        7,
    );
    golden(
        PermissionSetupResolveRequest::new(
            Module::Cerebellum,
            target(),
            Feature::Mail,
            Permission::FullDiskAccess,
            install_id,
        )
        .unwrap(),
        8,
    );
    golden(resolve_reply(identity()), 9);

    let pair =
        || PermissionStatusPair::new(Feature::ComputerUse, Permission::Accessibility).unwrap();
    golden(PermissionStatusRequest::new(vec![pair()]).unwrap(), 10);
    golden(
        PermissionStatusReply::new(vec![PermissionStatusRow::new(
            pair(),
            PermissionStatusState::Granted,
            Some(false),
        )
        .unwrap()])
        .unwrap(),
        11,
    );
}

#[test]
fn permission_setup_operation_and_method_are_exact_strings() {
    rejected::<PermissionSetupShowRequest>(
        r#"{"op":{"permission.setup_show":null},"feature":"mail","permissions":["full-disk-access"]}"#,
    );
    rejected::<PermissionSetupInventoryRequest>(r#"{"op":"permission.setup_watch"}"#);
    rejected::<PermissionSetupWatchRequest>("{}");
    rejected::<PermissionSetupWithdrawReply>(r#"{"op":["permission.setup_withdraw"]}"#);
    rejected::<PermissionStatusRequest>(
        &example(10).replace("\"permission.status\"", r#"{"permission.status":null}"#),
    );
}

#[test]
fn permission_setup_empty_full_snapshots_and_strict_nested_targets() {
    let inventory = r#"{"op":"permission.setup_inventory","modules":[]}"#;
    assert_eq!(
        serde_json::from_str::<PermissionSetupInventoryReply>(inventory).unwrap(),
        PermissionSetupInventoryReply::new(vec![])
    );
    let watch = r#"{"op":"permission.setup_watch","requests":[]}"#;
    assert_eq!(
        serde_json::from_str::<PermissionSetupWatchSnapshot>(watch).unwrap(),
        PermissionSetupWatchSnapshot::new(vec![])
    );
    for rejected_marker in [
        "\"event\":\"snapshot_begin\"",
        "\"event\":\"open\"",
        "\"event\":\"ended\"",
        "\"watch\":1",
        "\"generation\":1",
        "\"removed\":[]",
    ] {
        rejected::<PermissionSetupWatchSnapshot>(
            &watch.replace("{", &format!("{{{rejected_marker},")),
        );
    }

    let good = r#"{"incarnation":"d1","spawn":7}"#;
    for wrong in [
        r#"{"incarnation":"d1","spawn":7,"extra":false}"#,
        r#"{"incarnation":"d1","incarnation":"d1","spawn":7}"#,
        r#"{"incarnation":"d1","spawn":7,"spawn":7}"#,
        r#"{"incarnation":"d1"}"#,
        r#"{"incarnation":"d1","spawn":"7"}"#,
        r#"["d1",7]"#,
    ] {
        rejected::<PermissionSetupWatchSnapshot>(&example(5).replace(good, wrong));
        rejected::<PermissionSetupInventoryReply>(&example(7).replace(good, wrong));
        rejected::<PermissionSetupResolveRequest>(&example(8).replace(good, wrong));
    }
    let route =
        serde_json::from_str::<RouteTargetPin>(r#"{"incarnation":"d1","spawn":7,"extra":false}"#)
            .unwrap();
    assert_eq!(
        RouteTargetPin::from(target()),
        route,
        "setup must not tighten route.open"
    );
}

#[test]
fn permission_setup_opaque_ids_enforce_ascii_grammar() {
    for accepted in ["r1", "i1", "a", "A0_-", &"z".repeat(64)] {
        let token = serde_json::to_string(accepted).unwrap();
        for (index, original) in [(2, "r1"), (8, "i1")] {
            let wire = example(index).replace(&format!("\"{original}\""), &token);
            let actual = if index == 2 {
                serde_json::from_str::<PermissionSetupWithdrawRequest>(&wire)
                    .unwrap()
                    .request_id
                    .as_str()
                    .to_owned()
            } else {
                serde_json::from_str::<PermissionSetupResolveRequest>(&wire)
                    .unwrap()
                    .install_id
                    .as_str()
                    .to_owned()
            };
            assert_eq!(actual, accepted);
        }
    }

    for invalid in ["", "a/b", "a.b", "a b", "a\n", "é", &"z".repeat(65)] {
        let token = serde_json::to_string(invalid).unwrap();
        rejected::<PermissionSetupWithdrawRequest>(&example(2).replace("\"r1\"", &token));
        rejected::<PermissionSetupResolveRequest>(&example(8).replace("\"i1\"", &token));
        assert!(PermissionSetupRequestId::new(invalid).is_err());
        assert!(PermissionSetupInstallId::new(invalid).is_err());
    }
    for invalid in ["null", "1", "true", "[\"r1\"]"] {
        rejected::<PermissionSetupWithdrawRequest>(&example(2).replace("\"r1\"", invalid));
        rejected::<PermissionSetupResolveRequest>(&example(8).replace("\"i1\"", invalid));
    }
}

#[test]
fn permission_setup_rejects_non_table_and_duplicate_selections() {
    let rows = PERMISSION_SETUP_MACOS_ROWS.map(|row| {
        assert_eq!(row.module_id.as_str(), "cerebellum");
        (
            row.feature.as_str(),
            row.permission.as_str(),
            row.program.as_str(),
        )
    });
    assert_eq!(
        rows,
        [
            ("computer-use", "accessibility", "ck-cerebellum"),
            ("computer-use", "screen-recording", "ck-cerebellum"),
            ("computer-use", "input-monitoring", "ck-cerebellum"),
            ("calendar", "calendars", "ck-cerebellum-pim"),
            ("reminders", "reminders", "ck-cerebellum-pim"),
            ("contacts", "contacts", "ck-cerebellum-pim"),
            ("mail", "full-disk-access", "ck-cerebellum-fda"),
            ("messages", "full-disk-access", "ck-cerebellum-fda"),
        ]
    );

    for (old, bad) in [
        ("\"computer-use\"", "\"automation-mail\""),
        ("\"screen-recording\"", "\"automation\""),
        ("\"screen-recording\"", "\"accessibility\""),
        ("\"screen-recording\"", "\"contacts\""),
        ("[\"accessibility\",\"screen-recording\"]", "[]"),
    ] {
        rejected::<PermissionSetupShowRequest>(&example(0).replace(old, bad));
        rejected::<PermissionSetupWatchSnapshot>(&example(5).replace(old, bad));
    }
    assert!(PermissionSetupShowRequest::new(Feature::ComputerUse, vec![]).is_err());

    rejected::<PermissionSetupResolveRequest>(&example(8).replace("\"cerebellum\"", "\"other\""));
    rejected::<PermissionSetupResolveRequest>(
        &example(8).replace("\"full-disk-access\"", "\"calendars\""),
    );
    rejected::<PermissionSetupInventoryReply>(
        &example(7).replace("\"ck-cerebellum-fda\"", "\"unlisted\""),
    );
    rejected::<PermissionSetupInventoryReply>(
        &example(7).replace("\"ck-cerebellum-fda\"", "\"ck-cerebellum-pim\""),
    );
    rejected::<PermissionSetupInventoryReply>(&example(7).replace(",\"install_id\":null", ""));
    rejected::<PermissionSetupInventoryReply>(&example(7).replace(
        "\"install_id\":null",
        "\"install_id\":null,\"install_id\":null",
    ));

    let watch: Value = serde_json::from_str(example(5)).unwrap();
    let request = &watch["requests"][0];
    let mut repeated = request.clone();
    repeated["remaining_ms"] = json!(297000);
    rejected::<PermissionSetupWatchSnapshot>(
        &json!({"op":"permission.setup_watch","requests":[request, repeated]}).to_string(),
    );

    let inventory: Value = serde_json::from_str(example(7)).unwrap();
    let module = &inventory["modules"][0];
    let row = &module["rows"][0];
    let mut repeated = row.clone();
    repeated["install_id"] = json!("i1");
    let mut duplicate_rows = module.clone();
    duplicate_rows["rows"] = json!([row, repeated]);
    rejected::<PermissionSetupInventoryReply>(
        &json!({"op":"permission.setup_inventory","modules":[duplicate_rows]}).to_string(),
    );
    rejected::<PermissionSetupInventoryReply>(
        &json!({"op":"permission.setup_inventory","modules":[module, module]}).to_string(),
    );
}

#[test]
fn permission_setup_resolve_signed_seconds_and_fraction_boundaries() {
    let body = resolve_reply(PermissionSetupFileIdentity {
        mtime_sec: -109,
        mtime_nsec: 0,
        ctime_sec: -201,
        ctime_nsec: 999_999_999,
        ..identity()
    });
    let mut wire: Value = serde_json::from_str(example(9)).unwrap();
    wire["mtime_sec"] = json!(-109);
    wire["mtime_nsec"] = json!(0);
    wire["ctime_sec"] = json!(-201);
    wire["ctime_nsec"] = json!(999_999_999);
    assert_eq!(serde_json::to_value(&body).unwrap(), wire);
    assert_eq!(
        serde_json::from_str::<PermissionSetupResolveReply>(&wire.to_string()).unwrap(),
        body
    );

    for field in ["mtime_nsec", "ctime_nsec"] {
        for value in [json!(-1), json!(1_000_000_000), json!(0.5), json!("0")] {
            let mut bad = wire.clone();
            bad[field] = value;
            rejected::<PermissionSetupResolveReply>(&bad.to_string());
        }
    }
    let mut invalid = body;
    invalid.ctime_nsec = 1_000_000_000;
    assert!(serde_json::to_value(&invalid).is_err());
}

fn reject_resolve_file_facts(path: &str, sha256: &str) {
    let constructor = PermissionSetupResolveReply::new(
        "i1".parse().unwrap(),
        Program::CerebellumFda,
        path.into(),
        sha256.into(),
        identity(),
    )
    .unwrap_err();
    assert_eq!(
        constructor.to_string(),
        "invalid permission setup parameters"
    );

    let mut wire: Value = serde_json::from_str(example(9)).unwrap();
    wire["path"] = json!(path);
    wire["sha256"] = json!(sha256);
    let decode = rejected::<PermissionSetupResolveReply>(&wire.to_string());
    assert!(decode.to_string().starts_with(&constructor.to_string()));
    assert!(!decode.to_string().contains("example"));
    assert!(!decode.to_string().contains(sha256));
}

#[test]
fn permission_setup_resolve_rejects_bad_paths() {
    for path in [
        "example/bin/ck-cerebellum-fda",
        "C:/example/bin/ck-cerebellum-fda",
        r"C:\example\bin\ck-cerebellum-fda",
        "//example/bin/ck-cerebellum-fda",
        "/example//bin/ck-cerebellum-fda",
        "/example/./bin/ck-cerebellum-fda",
        "/example/../bin/ck-cerebellum-fda",
        "/example\0/bin/ck-cerebellum-fda",
        "/example/bin/ck-cerebellum-fda/",
        "/example/bin/ck-cerebellum-pim",
        "/example/bin/ck-cerebellum-fda.exe",
    ] {
        reject_resolve_file_facts(path, &"0".repeat(64));
    }
}

#[test]
fn permission_setup_resolve_rejects_bad_hashes() {
    for sha256 in [
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        "g".repeat(64),
        format!("{}é", "a".repeat(62)),
    ] {
        reject_resolve_file_facts("/example/bin/ck-cerebellum-fda", &sha256);
    }
}

#[test]
fn permission_setup_management_has_no_echo_and_uses_closed_rows() {
    let request = example(10);
    let reply = example(11);
    rejected::<PermissionStatusRequest>(&request.replace("\"method\"", "\"op\""));
    rejected::<PermissionStatusRequest>(r#"{"method":"permission.status","params":{"rows":[]}}"#);
    rejected::<PermissionStatusReply>(r#"{"result":{"rows":[]},"op":"permission.status"}"#);
    rejected::<PermissionStatusReply>(r#"{"result":{"rows":[]}}"#);
    rejected::<PermissionStatusReply>(&reply.replace("\"granted\"", "\"maybe\""));
    rejected::<PermissionStatusReply>(&reply.replace("false", "null"));

    let pair = r#"{"feature":"computer-use","permission":"accessibility"}"#;
    rejected::<PermissionStatusRequest>(&request.replace(pair, &format!("{pair},{pair}")));
    rejected::<PermissionStatusRequest>(&request.replace("\"accessibility\"", "\"contacts\""));
    rejected::<PermissionStatusRequest>(&request.replace(
        "\"accessibility\"",
        "\"accessibility\",\"permission\":\"accessibility\"",
    ));
    let all: Vec<_> = PERMISSION_SETUP_MACOS_ROWS
        .iter()
        .map(|row| PermissionStatusPair::new(row.feature, row.permission).unwrap())
        .collect();
    let all = PermissionStatusRequest::new(all).unwrap();
    assert_eq!(
        serde_json::from_str::<PermissionStatusRequest>(&serde_json::to_string(&all).unwrap())
            .unwrap(),
        all
    );

    let without_relaunch = reply.replace(",\"relaunch_required\":false", "");
    for state in [
        "granted",
        "denied",
        "not_requested",
        "unavailable",
        "unknown",
    ] {
        let wire = without_relaunch.replace("granted", state);
        let body = serde_json::from_str::<PermissionStatusReply>(&wire).unwrap();
        assert_eq!(body.result.rows[0].relaunch_required, None);
        assert_eq!(serde_json::to_string(&body).unwrap(), wire);
    }
    let full_disk = without_relaunch
        .replace("computer-use", "messages")
        .replace("accessibility", "full-disk-access");
    rejected::<PermissionStatusReply>(&full_disk);
    assert!(serde_json::from_str::<PermissionStatusReply>(
        &full_disk.replace("granted", "unknown")
    )
    .is_ok());
}

#[test]
fn permission_setup_debug_and_decode_errors_do_not_quote_wire_data() {
    let resolved = resolve_reply(identity());
    let watch = serde_json::from_str::<PermissionSetupWatchSnapshot>(example(5)).unwrap();
    let messages = format!(
        "{resolved:?} {watch:?} {:?} {:?} {:?}",
        resolved.install_id,
        watch.requests[0].request_id,
        target()
    );
    for sensitive in ["/example/bin", &"a".repeat(64), "i1", "r1", "d1", "345"] {
        assert!(!messages.contains(sensitive), "Debug exposed {sensitive}");
    }
    let unexpected = "/example/private";
    for error in [
        rejected::<PermissionSetupShowRequest>(&example(0).replace("computer-use", unexpected)),
        rejected::<PermissionSetupWithdrawRequest>(&example(2).replace("r1", unexpected)),
        rejected::<PermissionSetupResolveRequest>(&example(8).replace("spawn", unexpected)),
        rejected::<PermissionSetupResolveRequest>(&format!("\"{unexpected}\"")),
        rejected::<PermissionSetupResolveReply>(
            &example(9).replace("1797760000", &format!("\"{unexpected}\"")),
        ),
    ] {
        let message = error.to_string();
        assert!(
            message.starts_with("invalid permission setup parameters"),
            "{message}"
        );
        assert!(!message.contains(unexpected), "{message}");
    }
}
