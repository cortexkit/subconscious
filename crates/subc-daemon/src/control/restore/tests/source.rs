use super::{
    undo::{asked, prompts},
    *,
};
use crate::{
    operator_confirm::ProviderResult,
    supervise::{ModuleSpec, RestartPolicy, Supervisor},
};

const WHEN: u64 = 1_798_286_400_000;
const ACCOUNT: &str = "01JTESTACCT00000000000000Q";

fn backup() -> Value {
    json!({"op":"restore.backup_seen", "account_id":ACCOUNT, "device":"backup-device",
        "manifest_id":"backup-one", "commit_hash":"a".repeat(64), "made_at_ms":WHEN,
        "machine_id":"old-machine", "fingerprint":"1".repeat(32)})
}

fn list(name: &str) -> Value {
    json!({"op":"restore.computers_seen", "account_id":ACCOUNT, "computers":[
        {"account_device":"2".repeat(64), "fingerprint":"2".repeat(32), "this_computer":true},
        {"account_device":"1".repeat(64), "fingerprint":"1".repeat(32), "name":name},
        {"account_device":"3".repeat(64), "fingerprint":"3".repeat(32), "name":"Office"},
    ]})
}

fn plan() -> Value {
    json!({"schema":"cortexkit.restore-plan/v1", "here":{"machine_id":"this-machine"},
        "lost":{"machine_id":"old-machine", "name":"Study", "account_device":"1".repeat(64)},
        "joined":true, "modules":[],
        "backup":{"account_id":ACCOUNT, "device":"backup-device", "manifest_id":"backup-one",
            "commit_hash":"a".repeat(64), "made_at_ms":WHEN}})
}

fn configure_connected_devices(f: &Fixture, enabled: bool) {
    let policy = RestartPolicy::new(0, Duration::ZERO);
    Supervisor::new_for_test(f.handler.registry.clone(), policy)
        .with_handle(f.handler.supervisor.clone())
        .register_configured_with_health(
            ModuleSpec {
                script: None,
                carry_containment: false,
                module_id: CONNECTED_DEVICES.into(),
                program: std::env::current_exe().unwrap(),
                args: vec![],
                env: vec![],
                reserved: true,
                reserved_prefixes: vec![],
                protocol: subc_control::ModuleProtocol::None,
                overlap: Default::default(),
            },
            enabled,
            Default::default(),
            None,
            policy,
            Duration::from_secs(5),
        )
        .unwrap();
}

async fn report(f: &Fixture, channel: &RouteCtx, body: Value) {
    let op = body["op"].clone();
    let reply = f.restore(channel, body).await;
    assert_eq!(reply[0].header.ty, FrameType::Response);
    assert_eq!(
        serde_json::from_slice::<Value>(&reply[0].body).unwrap(),
        json!({"op":op})
    );
}

fn assert_no_run(f: &Fixture) {
    assert!(f
        .owner
        .read_restore(|records| Ok(records.is_empty()))
        .unwrap());
    assert!(!f.root.join("restores").exists());
}

#[tokio::test]
async fn restore_source_requires_genuine_reports_and_preserves_a_good_list_on_refusal() {
    let f = Fixture::new();
    configure_connected_devices(&f, true);
    let (direct, _) = f.connection(1, None, false);
    let (engram_spoof, _) = f.connection(2, Some(BACKUP_MODULE), false);
    let (callosum_spoof, _) = f.connection(3, Some(CONNECTED_DEVICES), false);
    let (engram, _) = f.connection(4, Some(BACKUP_MODULE), true);
    let (callosum, _) = f.connection(5, Some(CONNECTED_DEVICES), true);
    for (channel, body) in [
        (&direct, backup()),
        (&direct, list("False")),
        (&engram_spoof, backup()),
        (&callosum_spoof, list("False")),
        (&engram, list("False")),
        (&callosum, backup()),
    ] {
        code(
            f.restore(channel, body).await,
            NOT_ALLOWED.body().code.as_str(),
        );
    }
    let lookup = json!({"op":"restore.source", "backup":plan()["backup"]});
    code(
        f.restore(&engram, lookup.clone()).await,
        "restore_sender_not_allowed",
    );
    code(
        f.restore(&direct, lookup.clone()).await,
        "plan_not_confirmed",
    );
    report(&f, &engram, backup()).await;
    let missing = f.restore(&direct, lookup.clone()).await;
    let failure: ErrorBody = serde_json::from_slice(&missing[0].body).unwrap();
    assert_eq!(failure.code, "plan_not_confirmed");
    let detail = failure.detail.unwrap();
    assert_eq!(detail["causes"][0]["module"], CONNECTED_DEVICES);
    report(&f, &callosum, list("Study")).await;

    let bad_lists = [
        json!({"op":"restore.computers_seen", "computers":list("False")["computers"]}),
        json!({"op":"restore.computers_seen", "account_id":ACCOUNT, "computers":"not a list"}),
        json!({"op":"restore.computers_seen", "account_id":ACCOUNT, "computers":vec![list("False")["computers"][0].clone(); 1001]}),
        json!({"op":"restore.computers_seen", "account_id":ACCOUNT, "computers":vec![list("False")["computers"][1].clone(); 2]}),
    ];
    for report in bad_lists {
        code(f.restore(&callosum, report).await, "invalid_request");
    }
    for (field, invalid) in [
        ("account_device", json!("0".repeat(63))),
        ("account_device", json!("A".repeat(64))),
        ("fingerprint", json!("z".repeat(32))),
        ("fingerprint", json!("0".repeat(31))),
        ("this_computer", json!(true)),
    ] {
        let mut bad = list("False");
        bad["computers"][1][field] = invalid;
        code(f.restore(&callosum, bad).await, "invalid_request");
    }
    for (field, invalid) in [
        ("fingerprint", json!("B".repeat(32))),
        ("commit_hash", json!("short")),
        ("made_at_ms", json!("when")),
    ] {
        let mut bad = backup();
        bad[field] = invalid;
        code(f.restore(&engram, bad).await, "invalid_request");
    }
    let reply = f.restore(&direct, lookup).await;
    assert_eq!(reply[0].header.ty, FrameType::Response);
    assert_eq!(
        serde_json::from_slice::<Value>(&reply[0].body).unwrap(),
        json!({
            "op":"restore.source", "this_computer":false, "lost":plan()["lost"], "joined":true,
        })
    );
    assert_no_run(&f);
}

#[tokio::test]
async fn restore_begin_refuses_each_changed_fact_before_asking() {
    let f = Fixture::new();
    configure_connected_devices(&f, true);
    let (direct, _) = f.connection(1, None, false);
    let (engram, _) = f.connection(2, Some(BACKUP_MODULE), true);
    let (callosum, _) = f.connection(3, Some(CONNECTED_DEVICES), true);
    report(&f, &engram, backup()).await;
    report(&f, &callosum, list("Study")).await;
    let mut questions = prompts(&f.handler);
    for (path, changed) in [
        ("/backup/account_id", json!("another-account")),
        ("/backup/device", json!("another-device")),
        ("/backup/manifest_id", json!("another-backup")),
        ("/backup/commit_hash", json!("b".repeat(64))),
        ("/backup/made_at_ms", json!(WHEN + 1)),
        ("/this_computer", json!(true)),
        ("/lost/machine_id", json!("another-machine")),
        ("/lost/name", json!("Unconfirmed Study")),
        ("/lost/account_device", json!("4".repeat(64))),
        ("/joined", json!(false)),
    ] {
        let mut changed_plan = plan();
        changed_plan["this_computer"] = json!(false);
        *changed_plan.pointer_mut(path).unwrap() = changed;
        let reply = f
            .restore(&direct, json!({"op":"restore.begin", "plan":changed_plan}))
            .await;
        code(reply, "plan_not_confirmed");
        assert!(questions.try_recv().is_err(), "asked with changed {path}");
        assert_no_run(&f);
    }
}

#[tokio::test]
async fn restore_begin_checks_the_list_again_after_yes_and_keeps_no_run_if_it_changed() {
    let f = Fixture::new();
    configure_connected_devices(&f, true);
    let (direct, _) = f.connection(1, None, false);
    let (engram, _) = f.connection(2, Some(BACKUP_MODULE), true);
    let (callosum, _) = f.connection(3, Some(CONNECTED_DEVICES), true);
    report(&f, &engram, backup()).await;
    report(&f, &callosum, list("Study")).await;
    let mut questions = prompts(&f.handler);
    let (replies, ()) = tokio::join!(
        f.restore(&direct, json!({"op":"restore.begin", "plan":plan()})),
        async {
            let (question, answer) = asked(&mut questions).await;
            assert!(
                question.starts_with("Bring back “Study” onto this computer"),
                "{question}"
            );
            report(&f, &callosum, list("Renamed Study")).await;
            answer.send(ProviderResult::Approved).unwrap();
        },
    );
    code(replies, "plan_not_confirmed");
    assert_no_run(&f);
}
