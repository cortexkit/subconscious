use std::collections::VecDeque;

use super::*;

const LOCAL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OLD: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222222222222222222222222222";

struct Call {
    module: String,
    method: &'static str,
    params: Option<Value>,
    reply: Result<Value, CallFailure>,
}

#[derive(Default)]
struct Calls(VecDeque<Call>);

impl ModuleCalls for Calls {
    async fn call(
        &mut self,
        module: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, CallFailure> {
        let call = self
            .0
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected {module} {method}"));
        assert_eq!((module, method), (call.module.as_str(), call.method));
        if let Some(expected) = call.params {
            assert_eq!(params, expected, "{method}");
        } else {
            let key = params["request_key"].as_str().expect("request key");
            assert_eq!(key.len(), 32);
            assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(params, json!({"request_key": key}));
        }
        call.reply
    }
}

impl Calls {
    fn expect(
        &mut self,
        module: impl Into<String>,
        method: &'static str,
        params: Value,
        reply: Result<Value, CallFailure>,
    ) {
        self.0.push_back(Call {
            module: module.into(),
            method,
            params: Some(params),
            reply,
        });
    }

    fn roster(&mut self, hub: Value, tunnel: &str) {
        self.expect(
            "callosum",
            "callosum.devices_read",
            json!({}),
            Ok(roster(hub, tunnel)),
        );
    }

    fn admit(&mut self, reply: Result<Value, CallFailure>) {
        // Entorhinal admission takes a request key and returns a hold deadline
        // or a refusal. The recorded samples belong in test-vectors/hub-move-v1/.
        self.0.push_back(Call {
            module: "entorhinal".into(),
            method: "hub.admit_move",
            params: None,
            reply,
        });
    }

    fn prepare(&mut self, hub: Value, old_bus: Value) {
        self.roster(hub, "established");
        self.expect("ckbus", "ckbus.hub_status", json!({}), Ok(old_bus));
    }

    fn switch(&mut self, params: Value, reply: Result<Value, CallFailure>) {
        self.admit(Ok(
            json!({"result":{"admitted":true,"hold_until_ms":1_800_001}}),
        ));
        self.expect("callosum", "callosum.hub_set", params, reply);
    }

    fn sample(&mut self, peer: bool, ckbus: Value, entorhinal: Value) {
        let module = |name: &str| {
            if peer {
                format!("fed:{PEER}:{name}")
            } else {
                name.to_owned()
            }
        };
        self.expect(module("ckbus"), "ckbus.hub_status", json!({}), Ok(ckbus));
        self.expect(
            module("entorhinal"),
            "hub.move_status",
            json!({}),
            Ok(entorhinal),
        );
    }

    fn both_sample(&mut self, ckbus: Value, entorhinal: Value) {
        self.sample(false, ckbus.clone(), entorhinal.clone());
        self.sample(true, ckbus, entorhinal);
    }

    async fn run(&mut self, action: Action, json: bool) -> (Result<(), CkError>, String, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = run_with(self, action, json.into(), &mut stdout, &mut stderr).await;
        assert!(
            self.0.is_empty(),
            "did not call {} {}",
            self.0[0].module,
            self.0[0].method
        );
        (
            result,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }
}

fn self_hub() -> Value {
    json!({"source":"self","fingerprint":LOCAL,"generation":"3","candidates":[]})
}

fn peer_hub() -> Value {
    json!({"source":"peer","fingerprint":PEER,"spki_sha256":NEW,"generation":"4","candidates":[]})
}

fn roster(hub: Value, tunnel: &str) -> Value {
    json!({
        "hub":hub,
        "self":{"fingerprint":LOCAL,"account_name":"Desk"},
        "devices":[
            {
                "fingerprint":PEER,"name":"Studio","device_class":"computer",
                "trust":"verified","tunnel":tunnel,"last_seen_unix_ms":534,
                "away_since_ms":534
            },
            {
                "fingerprint":"cccccccccccccccccccccccccccccccc","name":"Phone",
                "device_class":"phone","trust":"verified","tunnel":"established"
            }
        ]
    })
}

fn bus(id: Option<&str>, state: &str) -> Value {
    json!({"hub":id.map(|id| json!({"id":id,"generation":"19"})), "linked":state == "ok", "state":state})
}

fn registry(id: Option<&str>, state: &str) -> Value {
    json!({"result":{"installed_hub_id":id,"state":state,"moves_held":state != "installed"}})
}

fn refusal(code: &str, detail: Option<Value>) -> CallFailure {
    CallFailure::Refused(ErrorBody {
        code: code.into(),
        message: "owner error text".into(),
        detail,
    })
}

fn move_to(target: &str) -> Action {
    Action::Move {
        computer: target.into(),
        wait: Duration::from_secs(60),
    }
}

#[tokio::test(start_paused = true)]
async fn already_hub_and_unknown_target_do_not_admit() {
    for (hub, target, name) in [
        (self_hub(), LOCAL, "Desk"),
        (peer_hub(), "Studio", "Studio"),
    ] {
        let mut calls = Calls::default();
        calls.roster(hub, "away");
        let (result, out, err) = calls.run(move_to(target), false).await;
        assert!(result.is_ok());
        assert_eq!(out, format!("{name} is already the hub.\n"));
        assert!(err.is_empty());
    }
    for target in ["Phone", "missing"] {
        let mut calls = Calls::default();
        calls.roster(self_hub(), "established");
        let (result, out, _) = calls.run(move_to(target), false).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Not moved: {target} is not this computer or a paired computer.")
        );
        assert!(out.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn unreadable_hub_and_old_hub_id_do_not_admit() {
    let mut calls = Calls::default();
    calls.roster(json!({"source":"peer","fingerprint":PEER}), "established");
    let (result, _, _) = calls.run(move_to("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Callosum did not report a readable current hub."
    );

    let mut calls = Calls::default();
    calls.prepare(self_hub(), json!({"state":"ok","linked":true}));
    let (result, _, _) = calls.run(move_to("Studio"), false).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("did not report the old hub ID"));
}

#[tokio::test(start_paused = true)]
async fn admission_refusals_never_switch_or_cancel() {
    for (code, detail, line) in [
        (
            "agent_move_open",
            Some(json!({"moves":["cut-a","cut-b"]})),
            "These agent moves are still open: cut-a, cut-b; finish or abort them first",
        ),
        (
            "backfill_incomplete",
            None,
            "This computer hasn't caught up with the shared registry yet; retry shortly.",
        ),
        (
            "invalid_request",
            None,
            "Entorhinal rejected the move request. Check that ck and Entorhinal are up to date.",
        ),
        (
            "invalid_params",
            None,
            "Entorhinal rejected the move request. Check that ck and Entorhinal are up to date.",
        ),
    ] {
        let mut calls = Calls::default();
        calls.prepare(self_hub(), bus(Some(OLD), "ok"));
        calls.admit(Err(refusal(code, detail)));
        let (result, out, err) = calls.run(move_to("Studio"), false).await;
        let result = result.unwrap_err();
        assert_eq!(result.exit_code(), 1);
        assert_eq!(result.to_string(), line);
        assert!(out.is_empty() && err.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn switch_refusals_release_the_admission_hold() {
    for (code, detail, line) in [
        (
            "fed_operator_confirmation_refused",
            None,
            "Not moved: the change was declined.",
        ),
        (
            "fed_operator_confirmation_backoff",
            Some(json!({"retry_after_ms":3400})),
            "Not moved: Callosum is waiting before it can ask again. Try again in 4 seconds.",
        ),
        (
            "fed_bad_request",
            None,
            "Not moved: Callosum did not accept the request.",
        ),
        (
            "fed_not_ready",
            None,
            "Not moved: Callosum isn't ready. Try again shortly.",
        ),
        (
            "fed_not_authorized",
            None,
            "Not moved: Callosum did not authorize this computer.",
        ),
        (
            "fed_not_paired",
            None,
            "Not moved: the target is not a verified paired computer.",
        ),
        (
            "fed_target_unavailable",
            None,
            "Not moved: the target is unavailable. Try again when it reconnects.",
        ),
    ] {
        let mut calls = Calls::default();
        calls.prepare(self_hub(), bus(Some(OLD), "ok"));
        calls.switch(json!({"fingerprint":PEER}), Err(refusal(code, detail)));
        calls.expect(
            "entorhinal",
            "hub.cancel_move",
            json!({}),
            Ok(json!({"result":{"cleared":true}})),
        );
        let (result, out, err) = calls.run(move_to("Studio"), false).await;
        let result = result.unwrap_err();
        assert_eq!(result.exit_code(), 1);
        assert_eq!(result.to_string(), line);
        assert!(out.is_empty() && err.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_switch_reply_does_not_cancel_a_possible_move() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.switch(json!({"fingerprint":PEER}), Err(CallFailure::NoReply));
    let (result, out, err) = calls.run(move_to("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Callosum did not confirm the hub change. Check `ck hub status` before retrying."
    );
    assert!(out.is_empty() && err.is_empty());
}

#[tokio::test(start_paused = true)]
async fn move_waits_for_a_different_hub_and_for_each_computers_registry() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.switch(json!({"fingerprint":PEER}), Ok(json!({})));
    for (local_bus, peer_bus, local_registry, peer_registry) in [
        (
            bus(Some(OLD), "ok"),
            bus(Some(OLD), "ok"),
            registry(Some(OLD), "installed"),
            registry(Some(OLD), "installed"),
        ),
        (
            bus(None, "moving"),
            bus(Some(NEW), "moving"),
            registry(Some(OLD), "installed"),
            registry(None, "seeding"),
        ),
        (
            bus(Some(NEW), "ok"),
            bus(Some(NEW), "ok"),
            registry(Some(OLD), "installed"),
            registry(None, "seeding"),
        ),
        (
            bus(Some(NEW), "ok"),
            bus(Some(NEW), "ok"),
            registry(Some(NEW), "installed"),
            registry(None, "seeding"),
        ),
        (
            bus(Some(NEW), "ok"),
            bus(Some(NEW), "ok"),
            registry(Some(NEW), "installed"),
            registry(Some(NEW), "installed"),
        ),
    ] {
        calls.roster(peer_hub(), "established");
        calls.sample(false, local_bus, local_registry);
        calls.sample(true, peer_bus, peer_registry);
    }
    let started = Instant::now();
    let (result, out, err) = calls.run(move_to("Studio"), false).await;
    result.unwrap();
    assert_eq!(started.elapsed().as_secs(), 8);
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "Desk (this computer): waiting for the new hub",
            "Studio: waiting for the new hub",
            "Desk (this computer): linked, sending its data",
            "Studio: linked, sending its data",
            "Desk (this computer): done",
            "Studio: done",
        ]
    );
    assert!(err.is_empty());
}

#[tokio::test(start_paused = true)]
async fn self_target_uses_self_and_waits_for_connecting_tunnels() {
    let mut calls = Calls::default();
    calls.prepare(peer_hub(), bus(Some(OLD), "ok"));
    calls.switch(json!({"self":true}), Ok(json!({})));
    for tunnel in ["dormant", "dialing", "awaiting_dial", "established"] {
        calls.roster(self_hub(), tunnel);
        calls.sample(
            false,
            bus(Some(NEW), "ok"),
            registry(Some(NEW), "installed"),
        );
        if tunnel == "established" {
            calls.sample(true, bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));
        }
    }
    let (result, out, _) = calls.run(move_to(LOCAL), false).await;
    result.unwrap();
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            "Desk (this computer): done",
            "Studio: connecting",
            "Studio: done",
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn offline_peers_do_not_hold_a_completed_move() {
    for tunnel in ["away", "closed:peer_disconnected", "established"] {
        let mut calls = Calls::default();
        calls.prepare(Value::Null, bus(None, "not_set_up"));
        calls.switch(json!({"self":true}), Ok(json!({})));
        calls.roster(self_hub(), tunnel);
        calls.sample(
            false,
            bus(Some(NEW), "ok"),
            registry(Some(NEW), "installed"),
        );
        if tunnel == "established" {
            calls.expect(
                format!("fed:{PEER}:ckbus"),
                "ckbus.hub_status",
                json!({}),
                Err(CallFailure::RouteUnavailable),
            );
            calls.expect(
                format!("fed:{PEER}:entorhinal"),
                "hub.move_status",
                json!({}),
                Err(refusal("fed_target_unavailable", None)),
            );
        }
        let (result, out, err) = calls.run(move_to("Desk"), false).await;
        result.unwrap();
        assert!(err.is_empty());
        assert!(out.contains("Studio: offline: finishes when it reconnects\n"));
        assert!(out.ends_with("Offline: Studio\n"));
    }
}

#[tokio::test(start_paused = true)]
async fn move_timeout_reports_fenced_computers_with_a_distinct_exit() {
    for json in [false, true] {
        let mut calls = Calls::default();
        calls.prepare(peer_hub(), bus(Some(OLD), "ok"));
        calls.switch(json!({"self":true}), Ok(json!({})));
        calls.roster(self_hub(), "established");
        calls.sample(
            false,
            bus(Some(NEW), "ok"),
            registry(Some(NEW), "installed"),
        );
        calls.sample(true, bus(Some(NEW), "ok"), registry(Some(OLD), "fenced"));
        let started = Instant::now();
        let (result, out, err) = calls
            .run(
                Action::Move {
                    computer: "Desk".into(),
                    wait: Duration::from_secs(1),
                },
                json,
            )
            .await;
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert_eq!(started.elapsed().as_secs(), 1);
        assert_eq!(err, "Stopped waiting. The move carries on by itself; run `ck hub status` to see its progress.\n");
        if json {
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({
                    "computers":[
                        {"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"done","hub_id":NEW,"entorhinal_state":"installed"},
                        {"name":"Studio","fingerprint":PEER,"this_computer":false,"state":"needs_attention","hub_id":NEW,"entorhinal_state":"fenced"}
                    ],
                    "new_hub_id":NEW
                })
            );
        } else {
            assert_eq!(out, "Desk (this computer): done\nStudio: needs attention: fenced\nComputer | State\nDesk (this computer) | done\nStudio | needs attention: fenced\n");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn status_reads_one_snapshot_of_the_selected_peer_and_keeps_unknowns_distinct() {
    let mut calls = Calls::default();
    let mut body = roster(peer_hub(), "established");
    body["self"]["account_name"] = Value::Null;
    calls.expect(
        "callosum",
        "callosum.devices_read",
        json!({}),
        Ok(json!({"result":body})),
    );
    calls.expect(
        "ckbus",
        "ckbus.hub_status",
        json!({}),
        Err(CallFailure::RouteUnavailable),
    );
    calls.expect(
        "entorhinal",
        "hub.move_status",
        json!({}),
        Ok(registry(None, "backfill_incomplete")),
    );
    calls.sample(true, bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));
    let (result, out, err) = calls.run(Action::Status, true).await;
    result.unwrap();
    assert!(err.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "computers":[
                {"name":"aaaaaaaa","fingerprint":LOCAL,"this_computer":true,"state":"waiting_for_new_hub","hub_id":null,"entorhinal_state":"backfill_incomplete"},
                {"name":"Studio","fingerprint":PEER,"this_computer":false,"state":"done","hub_id":NEW,"entorhinal_state":"installed"}
            ],
            "new_hub_id":NEW
        })
    );
}

#[tokio::test(start_paused = true)]
async fn status_with_no_hub_does_not_call_a_stale_link_done() {
    let mut calls = Calls::default();
    calls.roster(Value::Null, "away");
    calls.sample(
        false,
        bus(Some(OLD), "ok"),
        registry(Some(OLD), "installed"),
    );
    let (result, out, _) = calls.run(Action::Status, true).await;
    result.unwrap();
    let snapshot: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(snapshot["new_hub_id"], Value::Null);
    assert_eq!(snapshot["computers"][0]["state"], "waiting_for_new_hub");
    assert_eq!(snapshot["computers"][1]["state"], "offline");
}

#[tokio::test(start_paused = true)]
async fn hosted_fails_before_opening_a_connection() {
    let error = run(
        move_to("hosted"),
        Some(Path::new("no-such-connection-file")),
        false.into(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "The hosted hub isn't available yet.");
    assert_eq!(error.exit_code(), 1);
}

#[test]
fn command_parsing_keeps_wait_with_hub_move_and_supports_json() {
    let parse_args = |args: &[&str]| super::super::parse_args(args.iter().map(OsString::from));
    let args = parse_args(&["ck", "hub", "move", "Studio", "--wait", "7", "--json"]).unwrap();
    assert!(args.json);
    assert!(
        matches!(args.command, Command::Hub(Action::Move { computer, wait }) if computer == "Studio" && wait.as_secs() == 420)
    );
    let args = parse_args(&["ck", "hub", "move", "Studio"]).unwrap();
    assert!(
        matches!(args.command, Command::Hub(Action::Move { wait, .. }) if wait.as_secs() == 900)
    );
    let args = parse_args(&["ck", "--json", "hub", "status"]).unwrap();
    assert!(args.json && matches!(args.command, Command::Hub(Action::Status)));
    for trailing in [
        vec!["status", "--wait", "4"],
        vec!["move", "Studio", "--wait", "0"],
        vec!["move", "Studio", "--wait", "x"],
        vec!["move"],
    ] {
        assert!(parse_args(&[&["ck", "hub"], trailing.as_slice()].concat()).is_err());
    }
    for help in [
        ["ck", "help", "hub"].as_slice(),
        ["ck", "hub", "move", "--help"].as_slice(),
    ] {
        assert!(
            matches!(parse_args(help).unwrap().command, Command::Help(text) if text.contains("ck hub status"))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn successful_json_move_prints_only_the_final_snapshot() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.switch(json!({"fingerprint":PEER}), Ok(json!({})));
    // The new row can arrive before ck-bus publishes its pin. The roster and
    // tunnel states are still useful for polling the already accepted move.
    calls.roster(json!({"source":"peer","fingerprint":PEER}), "established");
    calls.both_sample(bus(Some(OLD), "ok"), registry(Some(OLD), "installed"));
    calls.roster(peer_hub(), "established");
    calls.both_sample(bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));
    let (result, out, err) = calls.run(move_to(PEER), true).await;
    result.unwrap();
    assert!(err.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({
            "computers":[
                {"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"done","hub_id":NEW,"entorhinal_state":"installed"},
                {"name":"Studio","fingerprint":PEER,"this_computer":false,"state":"done","hub_id":NEW,"entorhinal_state":"installed"}
            ],
            "new_hub_id":NEW
        })
    );
}

#[tokio::test(start_paused = true)]
async fn an_already_selected_hub_prints_the_snapshot_without_a_switch() {
    let mut calls = Calls::default();
    calls.roster(self_hub(), "away");
    calls.sample(
        false,
        bus(Some(OLD), "ok"),
        registry(Some(OLD), "installed"),
    );
    let (result, out, err) = calls.run(move_to("Desk"), true).await;
    result.unwrap();
    assert_eq!(err, "Desk is already the hub.\n");
    let snapshot: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(snapshot["new_hub_id"], OLD);
    assert_eq!(snapshot["computers"][1]["state"], "offline");
}
