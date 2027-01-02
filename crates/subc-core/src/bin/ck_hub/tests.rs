use std::collections::VecDeque;

use super::*;

mod join;
mod join_stream;
mod split;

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
        // The recordings for ordinary joins predate split-list reconciliation.
        if method == super::split::STATUS && self.0.front().is_none_or(|call| call.method != method)
        {
            return Err(CallFailure::Refused(super::ErrorBody {
                code: "unknown_method".into(),
                message: "Operation is not supported".into(),
                detail: None,
            }));
        }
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

    /// Scripted as a call named `provides`, so that a test says when it is asked.
    async fn provides(&mut self, module: &str, capability: &str) -> bool {
        let params = json!({"capability": capability});
        self.call(module, "provides", params).await.unwrap() == true
    }

    async fn remove_computer(&mut self, fingerprint: &str, stream: bool) -> Result<i32, CkError> {
        let reply = self
            .call(
                "callosum",
                "devices remove",
                json!({"fingerprint": fingerprint, "stream": stream}),
            )
            .await
            .unwrap();
        Ok(i32::try_from(reply["exit_code"].as_i64().unwrap()).unwrap())
    }

    /// Scripted as `server.describe`. Without that, the service doesn't say it.
    async fn own_id(&mut self) -> Option<String> {
        if self.0.front()?.method != "server.describe" {
            return None;
        }
        let reply = self.call("subc", "server.describe", json!({})).await.ok()?;
        reply["machine_id"].as_str().map(str::to_owned)
    }

    async fn read_within(
        &mut self,
        limit: Duration,
        module: &str,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        assert!(limit <= Duration::from_secs(5));
        self.call(module, method, params).await.ok()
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
        self.expect(
            "callosum",
            "provides",
            json!({"capability": "hub-move/v1"}),
            Ok(json!(false)),
        );
        // Entorhinal admission takes a request key and returns a hold deadline
        // or a refusal. The recorded samples live in vectors/entorhinal-hub-move-v1/.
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

    /// Connected Devices does all of the move itself.
    fn one_step(&mut self, main: Option<&str>, reply: Result<Value, CallFailure>) {
        let shown_main = "c".repeat(64);
        self.expect(
            "callosum",
            "provides",
            json!({"capability": "hub-move/v1"}),
            Ok(json!(true)),
        );
        self.expect(
            "callosum",
            "callosum.hub_move_read",
            json!({}),
            Ok(json!({"shown_main": shown_main, "fingerprint": main})),
        );
        self.expect(
            "callosum",
            "callosum.hub_move",
            json!({"fingerprint": PEER, "shown_main": shown_main}),
            reply,
        );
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

    fn can_leave_hub(&mut self, supported: bool) {
        self.expect(
            "callosum",
            "provides",
            json!({"capability": "hub-leave/v1"}),
            Ok(json!(supported)),
        );
    }

    async fn run(&mut self, action: Action, json: bool) -> (Result<(), CkError>, String, String) {
        self.run_verbose(action, json, false).await
    }

    async fn run_verbose(
        &mut self,
        action: Action,
        json: bool,
        verbose: bool,
    ) -> (Result<(), CkError>, String, String) {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let result = run_with(self, action, json.into(), verbose, &mut stdout, &mut stderr).await;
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
    let hub = id.map(|id| json!({"id":id,"generation":"19"}));
    json!({"result":{"hub":hub, "linked":state == "ok", "state":state}})
}

fn registry(id: Option<&str>, state: &str) -> Value {
    json!({"result":{"installed_hub_id":id,"state":state,"moves_held":state != "installed"}})
}

#[tokio::test]
async fn setup_only_treats_the_chosen_hub_as_joined_when_its_registry_is_installed() {
    let devices = roster(peer_hub(), "established");
    for (id, state, joined) in [
        (NEW, "installed", true),
        (NEW, "join_pending", false),
        (OLD, "installed", false),
    ] {
        let mut calls = Calls::default();
        calls.sample(false, bus(Some(NEW), "ok"), registry(Some(id), state));
        let hub = status::discover_setup_hub(&mut calls, &devices).await;
        assert_eq!(hub.joined, joined);
        assert_eq!(hub.paired, [(PEER.to_owned(), "Studio".to_owned())]);
        let target = hub.target.unwrap();
        assert_eq!(
            (target.fingerprint.as_str(), target.via.as_str()),
            (PEER, PEER)
        );
        assert!(calls.0.is_empty());
    }
}

#[tokio::test]
async fn setup_finds_the_hub_reported_by_another_paired_computer() {
    const HUB: &str = "dddddddddddddddddddddddddddddddd";
    let mut devices = roster(Value::Null, "established");
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint": HUB});
    devices["devices"].as_array_mut().unwrap().push(json!({
        "fingerprint": HUB, "name": "Actual hub", "device_class": "computer", "trust": "verified",
    }));
    let hub = status::discover_setup_hub(&mut Calls::default(), &devices).await;
    let target = hub.target.unwrap();
    assert_eq!(
        (target.fingerprint.as_str(), target.via.as_str()),
        (HUB, PEER)
    );
    assert!(!hub.joined);
}

fn refusal(code: &str, detail: Option<Value>) -> CallFailure {
    CallFailure::Refused(ErrorBody {
        code: code.into(),
        message: "owner error text".into(),
        detail,
    })
}

fn said(code: &str, message: &str) -> CallFailure {
    CallFailure::Refused(ErrorBody {
        code: code.into(),
        message: message.into(),
        detail: None,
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
        assert_eq!(out, format!("{name} is already the main computer.\n"));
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
        "Connected Devices did not say clearly which computer is the main computer."
    );

    let mut calls = Calls::default();
    calls.prepare(self_hub(), json!({"result":{"state":"ok","linked":true}}));
    let (result, _, _) = calls.run(move_to("Studio"), false).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("did not say which main computer this one uses now"));
}

#[tokio::test(start_paused = true)]
async fn admission_refusals_never_switch_or_cancel() {
    for (code, detail, line) in [
        (
            "agent_move_open",
            Some(json!({"moves":["cut-a","cut-b"]})),
            "These Fonso moves are still open: cut-a, cut-b; finish or abort them first",
        ),
        (
            "backfill_incomplete",
            None,
            "This computer isn't in sync with your main computer yet; try again shortly.",
        ),
        (
            "invalid_request",
            None,
            "Fonsos and Projects rejected the move request. Check that ck and Fonsos and Projects are up to date.",
        ),
        (
            "invalid_params",
            None,
            "Fonsos and Projects rejected the move request. Check that ck and Fonsos and Projects are up to date.",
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
async fn malformed_admission_names_agents_and_projects() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.admit(Ok(json!({"result":{"admitted":true}})));

    let (result, out, err) = calls.run(move_to("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Fonsos and Projects did not confirm that the main computer may be changed."
    );
    assert!(out.is_empty() && err.is_empty());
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
            "Not moved: Connected Devices is waiting before it can ask again. Try again in 4 seconds.",
        ),
        (
            "fed_bad_request",
            None,
            "Not moved: Connected Devices did not accept the request.",
        ),
        (
            "fed_not_ready",
            None,
            "Not moved: Connected Devices isn't ready. Try again shortly.",
        ),
        (
            "fed_not_authorized",
            None,
            "Not moved: Connected Devices did not authorize this computer.",
        ),
        (
            "fed_not_paired",
            None,
            "Not moved: the target is not a verified paired computer.",
        ),
        (
            "fed_target_unavailable",
            None,
            "Not moved: Connected Devices refused the change of main computer.",
        ),
        // Without words of its own, `ck` passes on what the module says.
        ("some_future_refusal", None, "Not moved: owner error text"),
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
async fn one_operation_of_connected_devices_moves_the_hub() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    // No hold is taken or cancelled by ck: the double refuses any other call.
    calls.one_step(Some(LOCAL), Ok(json!({})));
    calls.roster(peer_hub(), "established");
    calls.both_sample(bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));
    let (result, out, err) = calls.run(move_to("Studio"), false).await;
    result.unwrap();
    assert!(!out.is_empty() && err.is_empty(), "{out}{err}");
    assert!(calls.0.is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_operation_that_is_not_ready_starts_the_older_way() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.one_step(Some(LOCAL), Err(refusal("hub_move_unavailable", None)));
    calls.0.push_back(Call {
        module: "entorhinal".into(),
        method: "hub.admit_move",
        params: None,
        reply: Err(refusal("backfill_incomplete", None)),
    });
    let (result, _, _) = calls.run(move_to("Studio"), false).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("isn't in sync with your main computer yet"));
    assert!(calls.0.is_empty());
}

#[tokio::test(start_paused = true)]
async fn one_operation_refused_or_lost_starts_nothing_else() {
    for (reply, line) in [
        (
            Err(refusal(
                "hub_choice_changed",
                Some(json!({"fingerprint": PEER})),
            )),
            "Not moved: the main computer was changed in the meantime. It is Studio now. Run the command again if you still want to change it.",
        ),
        (
            Err(refusal("hub_move_held", Some(json!({"hold_until_ms": 1_800_001})))),
            "The main computer is being changed already. Check `ck hub status`, and try again in a few minutes.",
        ),
        (
            Err(refusal("agent_move_open", None)),
            "Fonso moves are still open; finish or abort them first.",
        ),
        (
            Err(said(
                "fed_operator_confirmation_refused",
                "Nobody answered the question on this computer in time. The main computer is unchanged.",
            )),
            "Nobody answered the question on this computer in time. The main computer is unchanged.",
        ),
        (
            Err(said(
                "fed_target_unavailable",
                "The main computer may have changed. Check it before you try again.",
            )),
            "The main computer may have changed. Check it before you try again.",
        ),
        (
            Err(refusal("fed_not_ready", None)),
            "Not moved: Connected Devices isn't ready. Try again shortly.",
        ),
        (
            Err(CallFailure::NoReply),
            "Connected Devices did not confirm the change of main computer. Check `ck hub status` before retrying.",
        ),
    ] {
        let mut calls = Calls::default();
        calls.prepare(self_hub(), bus(Some(OLD), "ok"));
        calls.one_step(Some(LOCAL), reply);
        let (result, out, err) = calls.run(move_to("Studio"), false).await;
        assert_eq!(result.unwrap_err().to_string(), line);
        assert!(out.is_empty() && err.is_empty());
        assert!(calls.0.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_hub_that_changed_before_the_move_asks_nobody() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.one_step(Some(PEER), Ok(json!({})));
    calls.0.pop_back();
    let (result, _, _) = calls.run(move_to("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Not moved: the main computer was changed in the meantime. It is Studio now. Run the command again if you still want to change it."
    );
    assert!(calls.0.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_lost_switch_reply_does_not_cancel_a_possible_move() {
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.switch(json!({"fingerprint":PEER}), Err(CallFailure::NoReply));
    let (result, out, err) = calls.run(move_to("Studio"), false).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Connected Devices did not confirm the change of main computer. Check `ck hub status` before retrying."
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
            "Desk (this computer): waiting for the new main computer",
            "Studio: waiting for the new main computer",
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
                Err(CallFailure::RouteRefused(None)),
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

/// Nobody can confirm a join during a move, so waiting on doesn't help.
#[tokio::test(start_paused = true)]
async fn a_move_that_waits_for_a_join_says_how_to_go_back() {
    let mut calls = Calls::default();
    calls.prepare(peer_hub(), bus(Some(OLD), "ok"));
    calls.switch(json!({"self":true}), Ok(json!({})));
    calls.roster(self_hub(), "established");
    for peer in [false, true] {
        let waiting = registry(Some(OLD), "join_pending");
        calls.sample(peer, bus(Some(NEW), "ok"), waiting);
    }
    let action = Action::Move {
        computer: "Desk".into(),
        wait: Duration::from_secs(1),
    };
    let (result, _, err) = calls.run(action, false).await;
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(
        err,
        "The move can't finish: the new main computer doesn't know yet that your computers belong together. Nothing is lost. To go back, run: ck hub move Studio\n"
    );
}

const PARTED_STUDIO: &str =
    "This computer is out of sync with Desk. See the differences with: ck hub join Desk";

/// Agents and Projects stops for several causes and names none. Only while it still has the
/// records of another hub than the one it is connected to did both sides go on separately.
#[tokio::test]
async fn status_says_in_words_that_the_shared_lists_were_changed_separately() {
    let parted =
        "This computer is out of sync with Studio. See the differences with: ck hub join Studio";
    let stopped = "needs attention: fenced";
    let not_held = {
        let mut registry = registry(Some(OLD), "fenced");
        registry["result"]["moves_held"] = json!(false);
        registry
    };
    for (link, registry, state) in [
        ("ok", registry(Some(OLD), "fenced"), parted),
        ("ok", registry(Some(NEW), "fenced"), stopped),
        ("ok", registry(None, "fenced"), stopped),
        ("ok", not_held, stopped),
        // Without a link nobody can have compared the lists with this hub's.
        ("unreachable", registry(Some(OLD), "fenced"), stopped),
    ] {
        for json in [false, true] {
            let mut calls = Calls::default();
            calls.roster(peer_hub(), "away");
            calls.sample(false, bus(Some(NEW), link), registry.clone());
            let (result, out, _) = calls.run(Action::Status, json).await;
            result.unwrap();
            if json {
                let row = &serde_json::from_str::<Value>(&out).unwrap()["computers"][0];
                assert_eq!(row["state"], "needs_attention");
                assert_eq!(row["message"].as_str(), (state == parted).then_some(parted));
                assert_eq!(
                    row["causes"][0]["code"].as_str(),
                    (state == parted).then_some("lists_parted")
                );
            } else {
                assert!(
                    out.contains(&format!("Desk (this computer) | {state}\n")),
                    "{out}"
                );
            }
        }
    }
}

#[tokio::test]
async fn status_reports_split_even_when_the_main_computer_did_not_change() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "away");
    calls.sample(false, bus(Some(NEW), "ok"), registry(Some(NEW), "fenced"));
    calls.expect(
        REGISTRY,
        super::split::STATUS,
        json!({}),
        Ok(json!({"result":{"state":"pending_review"}})),
    );
    let (result, out, _) = calls.run(Action::Status, false).await;
    result.unwrap();
    assert!(out.contains(
        "This computer is out of sync with Studio. See the differences with: ck hub join Studio"
    ));
}

#[tokio::test]
async fn status_names_a_working_join_command_when_this_computer_is_main() {
    for state in ["pending_review", "none"] {
        let mut calls = Calls::default();
        calls.roster(self_hub(), "away");
        calls.sample(false, bus(Some(NEW), "ok"), registry(Some(NEW), "fenced"));
        calls.expect(
            REGISTRY,
            super::split::STATUS,
            json!({}),
            Ok(json!({"result":{"state":state}})),
        );
        let (result, out, _) = calls.run(Action::Status, false).await;
        result.unwrap();
        if state == "pending_review" {
            assert!(out.contains(&format!("This computer is out of sync with an earlier state of this computer. See the differences with: ck hub join {LOCAL}")), "{out}");
        } else {
            assert!(!out.contains("ck hub join"), "{out}");
        }
    }
}

#[tokio::test]
async fn status_suggests_cancelling_a_waiting_join_but_reviewing_split_lists() {
    for (state, expected_state) in [
        ("join_pending", "join_pending"),
        ("fenced", "needs_attention"),
    ] {
        for supported in [false, true] {
            let mut calls = Calls::default();
            calls.roster(peer_hub(), "established");
            calls.both_sample(bus(Some(NEW), "ok"), registry(Some(OLD), state));
            if state == "join_pending" {
                calls.can_leave_hub(supported);
            }
            let (result, out, err) = calls.run(Action::Status, true).await;
            result.unwrap();
            let document: Value = serde_json::from_str(&out).unwrap();
            let rows = document["computers"].as_array().unwrap();
            assert_eq!(rows[0]["state"], expected_state);
            let has_hint = |row: &Value| {
                row["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("`ck hub join --cancel`"))
            };
            assert_eq!(
                has_hint(&rows[0]),
                supported && state == "join_pending",
                "{state}"
            );
            if state == "fenced" {
                assert!(rows[0]["message"]
                    .as_str()
                    .unwrap()
                    .ends_with("ck hub join Studio"));
            }
            assert!(!has_hint(&rows[1]), "{state}");
            assert!(err.is_empty());
        }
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
        assert_eq!(
            err,
            "Stopped waiting. The move carries on by itself; run `ck hub status` to see its progress.\n"
        );
        if json {
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({
                    "computers":[
                        {"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"done","hub_id":NEW,"entorhinal_state":"installed"},
                        {"name":"Studio","fingerprint":PEER,"this_computer":false,"state":"needs_attention","message":PARTED_STUDIO,"hub_id":NEW,"entorhinal_state":"fenced","causes":[{"code":"lists_parted","group":"update","module":"ck","values":{"computer":{"id":PEER,"name":"Studio"}}}]}
                    ],
                    "new_hub_id":NEW,
                    "causes":[{"code":"move_wait_expired","group":"wait","module":"ck","started":"yes"}]
                })
            );
        } else {
            assert_eq!(
                out,
                format!("Desk (this computer): done\nStudio: {PARTED_STUDIO}\nComputer | State\nDesk (this computer) | done\nStudio | {PARTED_STUDIO}\n")
            );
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
        Err(CallFailure::RouteRefused(None)),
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
async fn status_without_a_selected_hub_keeps_the_link_without_marking_a_move_done() {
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
    assert_eq!(snapshot["computers"][0]["hub_id"], OLD);
    assert_eq!(snapshot["computers"][0]["state"], "on_hub");
    assert_eq!(snapshot["computers"][1]["state"], "offline");
}

#[tokio::test]
async fn status_without_a_hub_is_not_a_move_and_tells_the_local_computer_what_to_do() {
    for json in [false, true] {
        let mut calls = Calls::default();
        calls.roster(Value::Null, "established");
        calls.sample(
            false,
            bus(None, "not_set_up"),
            registry(None, "backfill_incomplete"),
        );
        calls.sample(
            true,
            bus(None, "not_set_up"),
            registry(None, "backfill_incomplete"),
        );
        let (result, out, err) = calls.run(Action::Status, json).await;
        result.unwrap();
        assert!(err.is_empty());
        if json {
            let snapshot: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(snapshot["computers"][0]["state"], "no_hub");
            assert_eq!(snapshot["computers"][1]["state"], "no_hub");
        } else {
            assert_eq!(out, "Computer | State\nDesk (this computer) | has no main computer yet\nStudio | has no main computer yet\nRun `ck setup join` to finish.\n");
        }
    }
}

#[tokio::test]
async fn setup_only_names_the_first_computer_when_the_others_answer_no_hub() {
    for (tunnel, reply, expected) in [
        ("established", Some(Ok(bus(None, "not_set_up"))), Some(PEER)),
        ("established", Some(Err(CallFailure::NoReply)), None),
        ("established", Some(Ok(bus(Some(NEW), "ok"))), None),
        ("away", None, None),
    ] {
        let mut calls = Calls::default();
        let inventory = roster(Value::Null, tunnel);
        if let Some(reply) = reply {
            calls.expect(
                format!("fed:{PEER}:ckbus"),
                "ckbus.hub_status",
                json!({}),
                reply,
            );
        }
        let hub = status::discover_setup_hub(&mut calls, &inventory).await;
        assert_eq!(hub.first_needed.as_deref(), expected, "{tunnel}");
        assert!(calls.0.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn status_shows_a_fresh_single_computer_as_the_hub_without_a_bus_id() {
    for json in [true, false] {
        let mut calls = Calls::default();
        calls.expect(
            "callosum",
            "callosum.devices_read",
            json!({}),
            Ok(json!({
                "hub":{"source":"self","fingerprint":LOCAL,"generation":"1","candidates":[]},
                "self":{"fingerprint":LOCAL,"account_name":"Desk"},
                "devices":[]
            })),
        );
        calls.expect("ckbus", "ckbus.hub_status", json!({}), Ok(bus(None, "ok")));
        calls.expect(
            "entorhinal",
            "hub.move_status",
            json!({}),
            Err(CallFailure::NoReply),
        );

        let (result, out, err) = calls.run(Action::Status, json).await;
        result.unwrap();
        assert!(err.is_empty());
        if json {
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({
                    "computers":[
                        {"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"is_the_hub","hub_id":null,"entorhinal_state":null}
                    ],
                    "hub_fingerprint":LOCAL,
                    "new_hub_id":null
                })
            );
        } else {
            assert_eq!(
                out,
                "Computer | State\nDesk (this computer) | is the main computer\n"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn status_shows_a_settled_peer_hub_without_a_move_target_id() {
    for (json, registry_state) in [
        (true, "installed"),
        (false, "installed"),
        (true, "backfill_incomplete"),
    ] {
        let mut calls = Calls::default();
        calls.roster(peer_hub(), "established");
        let mut local = registry(Some(NEW), registry_state);
        local["result"]["moves_held"] = json!(false);
        calls.sample(false, bus(Some(NEW), "ok"), local);
        calls.sample(true, bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));

        let (result, out, err) = calls.run(Action::Status, json).await;
        result.unwrap();
        assert!(err.is_empty());
        if json {
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({
                    "computers":[
                        {"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"on_hub","hub_id":NEW,"entorhinal_state":registry_state},
                        {"name":"Studio","fingerprint":PEER,"this_computer":false,"state":"is_the_hub","hub_id":NEW,"entorhinal_state":"installed"}
                    ],
                    "hub_fingerprint":PEER,
                    "new_hub_id":null
                })
            );
        } else {
            assert_eq!(
                out,
                "Computer | State\nDesk (this computer) | connected to the main computer\nStudio | is the main computer\n"
            );
        }
    }
}

#[test]
fn computers_with_the_same_name_have_a_mark_of_their_own() {
    let row = |name: &str, fingerprint: &str, this_computer| {
        super::status::ComputerProgress::for_test(name, fingerprint, this_computer)
    };
    let rows = [
        row("Studio", "1a2b3c4d00", true),
        row("Studio", "99887766aa", false),
        row("Desk", "5566778899", false),
    ];
    let labels = rows.iter().map(|row| row.label(&rows)).collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            "Studio · 1a2b3c4d (this computer)",
            "Studio · 99887766",
            "Desk"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn status_shows_linked_installed_computers_on_a_hub_without_a_generation() {
    for json in [true, false] {
        let mut calls = Calls::default();
        calls.roster(
            json!({"source":"self","fingerprint":LOCAL,"candidates":[]}),
            "established",
        );
        calls.sample(false, bus(None, "ok"), registry(Some(OLD), "installed"));
        calls.sample(true, bus(None, "ok"), registry(Some(OLD), "installed"));
        let (result, out, err) = calls.run(Action::Status, json).await;
        result.unwrap();
        assert!(err.is_empty());
        if json {
            assert_eq!(
                serde_json::from_str::<Value>(&out).unwrap(),
                json!({
                    "computers":[
                        {"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"is_the_hub","hub_id":null,"entorhinal_state":"installed"},
                        {"name":"Studio","fingerprint":PEER,"this_computer":false,"state":"on_hub","hub_id":null,"entorhinal_state":"installed"}
                    ],
                    "hub_fingerprint":LOCAL,
                    "new_hub_id":null
                })
            );
        } else {
            assert_eq!(
                out,
                "Computer | State\nDesk (this computer) | is the main computer\nStudio | connected to the main computer\n"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn status_says_why_the_hub_on_this_computer_does_not_start() {
    let why = "This computer can't be the main computer again, because its folder is full.";
    for json in [false, true] {
        let mut calls = Calls::default();
        calls.expect(
            "callosum",
            "callosum.devices_read",
            json!({}),
            Ok(roster(self_hub(), "established")),
        );
        let mut failed = bus(None, "not_set_up");
        failed["result"]["hub_setup_error"] = json!(why);
        calls.sample(false, failed, registry(Some(OLD), "installed"));
        calls.sample(
            true,
            bus(None, "not_set_up"),
            registry(Some(OLD), "installed"),
        );
        let (result, out, err) = calls.run(Action::Status, json).await;
        result.unwrap();
        assert!(err.is_empty());
        if json {
            let out: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(out["computers"][0]["message"], why);
        } else {
            assert!(
                out.contains(&format!("Desk (this computer) | {why}\n")),
                "{out}"
            );
        }
    }
}

fn unreachable_bus(not_connected: Value) -> Value {
    let mut bus = bus(Some(NEW), "unreachable");
    bus["result"]["not_connected"] = not_connected;
    bus
}

#[tokio::test(start_paused = true)]
async fn status_says_why_this_computer_is_not_connected_to_its_hub() {
    let signed_out = "This computer is signed out of CortexKit, so it only reaches computers on the same network. To sign in, run ck account login.";
    let away = "Projects shared with it don't change here until it can be reached again.";
    for (name, not_connected, shown) in [
        (
            json!("Studio"),
            json!({"reason":"signed_out"}),
            format!("Not connected to Studio. {signed_out}"),
        ),
        (
            json!("Studio"),
            json!({"reason":"peer_away"}),
            format!("Not connected to Studio. {away}"),
        ),
        (
            json!("Studio"),
            json!({"reason":"a_later_word","more":[1]}),
            format!("Not connected to Studio. {away}"),
        ),
        (
            json!("Studio"),
            json!(true),
            format!("Not connected to Studio. {away}"),
        ),
        (
            Value::Null,
            json!({"reason":"signed_out"}),
            format!("Not connected to your main computer. {signed_out}"),
        ),
    ] {
        for json in [false, true] {
            let mut calls = Calls::default();
            let mut devices = roster(peer_hub(), "away");
            devices["devices"][0]["name"] = name.clone();
            calls.expect("callosum", "callosum.devices_read", json!({}), Ok(devices));
            calls.sample(
                false,
                unreachable_bus(not_connected.clone()),
                registry(Some(NEW), "installed"),
            );
            let (result, out, err) = calls.run(Action::Status, json).await;
            result.unwrap();
            assert!(err.is_empty());
            if json {
                let row = &serde_json::from_str::<Value>(&out).unwrap()["computers"][0];
                assert_eq!(row["state"], "unknown");
                assert_eq!(row["message"], shown);
                let cause = &row["causes"][0];
                assert_eq!(
                    cause["code"],
                    if not_connected["reason"] == "signed_out" {
                        "hub_signed_out"
                    } else {
                        "hub_peer_away"
                    }
                );
                assert_eq!(cause["values"]["main_computer"]["id"], PEER);
                assert_eq!(cause["values"]["main_computer"]["name"], name);
                assert!(cause.get("started").is_none());
            } else {
                let hub = name.as_str().unwrap_or("unnamed");
                assert_eq!(
                    out,
                    format!(
                        "Computer | State\nDesk (this computer) | {shown}\n{hub} | is the main computer, offline\n"
                    )
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn status_says_that_a_computer_needs_pairing_after_it_came_back() {
    for (name, typed) in [
        (json!("Studio"), "Studio"),
        (json!("Ana's Mac"), "\"Ana's Mac\""),
        // A shell would read more than a name here.
        (json!("Mac $(id)"), PEER),
        (json!("Mac\"; id"), PEER),
        (Value::Null, PEER),
    ] {
        for (hub, role) in [(self_hub(), ""), (peer_hub(), "is the main computer, ")] {
            for json in [false, true] {
                let mut devices = roster(hub.clone(), "away");
                devices["devices"][0]["name"] = name.clone();
                devices["devices"][0]["trust"] = json!("suspended");
                let mut calls = Calls::default();
                calls.expect("callosum", "callosum.devices_read", json!({}), Ok(devices));
                calls.sample(
                    false,
                    bus(Some(NEW), "ok"),
                    registry(Some(NEW), "installed"),
                );
                let (result, out, _) = calls.run(Action::Status, json).await;
                result.unwrap();
                let message =
                    format!("needs to be paired again: ck callosum pair --computer {typed}");
                if json {
                    let status: Value = serde_json::from_str(&out).unwrap();
                    assert_eq!(status["computers"][1]["state"], "offline");
                    assert_eq!(status["computers"][1]["message"], message);
                    let cause = &status["computers"][1]["causes"][0];
                    assert_eq!(cause["code"], "needs_pairing_again");
                    assert_eq!(cause["values"]["computer"]["id"], PEER);
                } else {
                    assert!(out.ends_with(&format!(" | {role}{message}\n")), "{out}");
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_command_for_one_of_two_computers_with_the_same_name_takes_the_fingerprint() {
    let mut devices = roster(self_hub(), "away");
    devices["devices"][0]["name"] = json!("desk");
    devices["devices"][0]["trust"] = json!("suspended");
    let mut calls = Calls::default();
    calls.expect("callosum", "callosum.devices_read", json!({}), Ok(devices));
    calls.sample(
        false,
        bus(Some(NEW), "ok"),
        registry(Some(NEW), "installed"),
    );
    let (result, out, _) = calls.run(Action::Status, false).await;
    result.unwrap();
    // This computer is called "Desk", and the command finds names in any case.
    assert!(
        out.contains(&format!(
            "needs to be paired again: ck callosum pair --computer {PEER}\n"
        )),
        "{out}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_hub_names_a_computer_that_left_the_account() {
    const REMOVED: &str = "dddddddddddddddddddddddddddddddd";
    let left = json!({"fingerprint":REMOVED,"name":"Birch","device_class":"computer","trust":"tombstoned","tunnel":"away"});
    let old_phone = json!({"fingerprint":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","name":"Old phone","device_class":"phone","trust":"tombstoned"});
    for (hub, is_hub) in [(self_hub(), true), (peer_hub(), false)] {
        for json in [false, true] {
            let mut devices = roster(hub.clone(), "established");
            let list = devices["devices"].as_array_mut().unwrap();
            list.push(left.clone());
            list.push(old_phone.clone());
            let mut calls = Calls::default();
            calls.expect("callosum", "callosum.devices_read", json!({}), Ok(devices));
            for peer in [false, true] {
                calls.sample(peer, bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));
            }
            let (result, out, _) = calls.run(Action::Status, json).await;
            result.unwrap();
            assert!(!out.contains("Old phone"), "{out}");
            if json {
                let status: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(status["computers"].as_array().unwrap().len(), 2);
                let removed = is_hub.then(|| json!([{"name":"Birch","fingerprint":REMOVED}]));
                assert_eq!(status.get("removed_computers"), removed.as_ref());
            } else {
                let row = "Birch | removed from your account, no access here\n";
                assert_eq!(out.ends_with(row), is_hub, "{out}");
                assert_eq!(out.contains("Birch"), is_hub, "{out}");
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn status_reads_as_before_without_a_reason_for_this_computer() {
    // An older bus, which sends no reason.
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "away");
    calls.sample(
        false,
        bus(Some(NEW), "unreachable"),
        registry(Some(NEW), "installed"),
    );
    let (result, out, _) = calls.run(Action::Status, false).await;
    result.unwrap();
    assert_eq!(
        out,
        "Computer | State\nDesk (this computer) | can't tell which main computer it uses\nStudio | is the main computer, offline\n"
    );

    let mut calls = Calls::default();
    calls.roster(peer_hub(), "away");
    calls.sample(
        false,
        bus(Some(NEW), "unreachable"),
        registry(Some(NEW), "installed"),
    );
    let (result, out, _) = calls.run(Action::Status, true).await;
    result.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["computers"][0],
        json!({"name":"Desk","fingerprint":LOCAL,"this_computer":true,"state":"unknown","hub_id":NEW,"entorhinal_state":"installed"})
    );

    // The reason of another computer, whose sentence would speak of this one.
    let mut calls = Calls::default();
    calls.roster(self_hub(), "established");
    calls.sample(
        false,
        bus(Some(NEW), "ok"),
        registry(Some(NEW), "installed"),
    );
    calls.sample(
        true,
        unreachable_bus(json!({"reason":"signed_out"})),
        registry(Some(NEW), "installed"),
    );
    let (result, out, _) = calls.run(Action::Status, false).await;
    result.unwrap();
    assert_eq!(
        out,
        "Computer | State\nDesk (this computer) | is the main computer\nStudio | can't tell which main computer it uses\n"
    );
}

#[tokio::test(start_paused = true)]
async fn hosted_fails_before_opening_a_connection() {
    let error = run(
        move_to("hosted"),
        Some(Path::new("no-such-connection-file")),
        false.into(),
        false,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "A main computer hosted by CortexKit isn't available yet."
    );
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

fn hub_move_vectors_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/entorhinal-hub-move-v1")
}

fn hub_move_samples(file: &str) -> Vec<Value> {
    let path = hub_move_vectors_dir().join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("vendored Entorhinal hub-move vectors unreadable at {path:?}: {error}")
    });
    serde_json::from_str(&text).expect("hub-move vectors must be a JSON array")
}

fn hub_join_vectors_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/entorhinal-hub-join-v1")
}

fn hub_join_samples(file: &str) -> Vec<Value> {
    let path = hub_join_vectors_dir().join(file);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("vendored Entorhinal hub-join vectors unreadable at {path:?}: {error}")
    });
    serde_json::from_str(&text).expect("hub-join vectors must be a JSON array")
}

/// Split a recorded Entorhinal reply into the shapes the double returns: a
/// `result` body succeeds, while a `code` body arrives as a refusal.
fn hub_join_reply(entry: &Value) -> Result<Value, CallFailure> {
    let reply = entry["reply"].clone();
    if reply.get("result").is_some() {
        Ok(reply)
    } else {
        Err(CallFailure::Refused(
            serde_json::from_value(reply).expect("recorded refusal must match ErrorBody"),
        ))
    }
}

/// Split a recorded Entorhinal reply into the shapes the double returns: a
/// `result` body succeeds, while a `code` body arrives as a refusal.
fn hub_move_reply(entry: &Value) -> Result<Value, CallFailure> {
    let reply = entry["reply"].clone();
    if reply.get("result").is_some() {
        Ok(reply)
    } else {
        Err(CallFailure::Refused(
            serde_json::from_value(reply).expect("recorded refusal must match ErrorBody"),
        ))
    }
}

#[tokio::test(start_paused = true)]
async fn entorhinal_vectors_admit_success_moves_to_completion() {
    let samples = hub_move_samples("admit-move.json");
    let admitted = samples
        .iter()
        .find(|entry| {
            entry["op"] == "hub.admit_move"
                && entry["principal"]["kind"] == "direct"
                && entry["reply"]["result"]["admitted"] == true
        })
        .expect("admit-move.json records an admitted hold");
    let mut calls = Calls::default();
    calls.prepare(self_hub(), bus(Some(OLD), "ok"));
    calls.admit(hub_move_reply(admitted));
    calls.expect(
        "callosum",
        "callosum.hub_set",
        json!({"fingerprint": PEER}),
        Ok(json!({})),
    );
    calls.roster(peer_hub(), "established");
    calls.both_sample(bus(Some(NEW), "ok"), registry(Some(NEW), "installed"));
    let (result, out, err) = calls.run(move_to("Studio"), false).await;
    result.unwrap();
    assert!(err.is_empty());
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        ["Desk (this computer): done", "Studio: done"]
    );
}

#[tokio::test(start_paused = true)]
async fn entorhinal_vectors_admit_refusals_list_moves_and_retry() {
    let samples = hub_move_samples("admit-move.json");
    // Reserved-principal samples test Entorhinal's own operator-only admission
    // and request validation; the CLI never sees those paths, so only the
    // direct-principal refusals drive the double here.
    let refusal = |code: &str| {
        samples
            .iter()
            .find(|entry| {
                entry["op"] == "hub.admit_move"
                    && entry["principal"]["kind"] == "direct"
                    && entry["reply"]["code"] == code
            })
            .unwrap_or_else(|| panic!("admit-move.json records a {code} refusal"))
    };
    let open = refusal("agent_move_open");
    let moves = open["reply"]["detail"]["moves"]
        .as_array()
        .expect("agent_move_open refusal lists its moves")
        .iter()
        .map(|move_id| move_id.as_str().expect("recorded move ids are strings"))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(!moves.is_empty());
    for (entry, line) in [
        (
            open,
            format!("These Fonso moves are still open: {moves}; finish or abort them first"),
        ),
        (
            refusal("backfill_incomplete"),
            "This computer isn't in sync with your main computer yet; try again shortly."
                .to_owned(),
        ),
    ] {
        let mut calls = Calls::default();
        calls.prepare(self_hub(), bus(Some(OLD), "ok"));
        calls.admit(hub_move_reply(entry));
        let (result, out, err) = calls.run(move_to("Studio"), false).await;
        let result = result.unwrap_err();
        assert_eq!(result.exit_code(), 1);
        assert_eq!(result.to_string(), line);
        assert!(out.is_empty() && err.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn entorhinal_vectors_cancel_cleared_true_and_false() {
    let samples = hub_move_samples("cancel-move.json");
    for cleared in [false, true] {
        let entry = samples
            .iter()
            .find(|entry| {
                entry["op"] == "hub.cancel_move"
                    && entry["principal"]["kind"] == "direct"
                    && entry["reply"]["result"]["cleared"] == cleared
            })
            .unwrap_or_else(|| panic!("cancel-move.json records cleared {cleared}"));
        let mut calls = Calls::default();
        calls.prepare(self_hub(), bus(Some(OLD), "ok"));
        calls.admit(Ok(
            json!({"result":{"admitted":true,"hold_until_ms":1_800_001}}),
        ));
        calls.expect(
            "callosum",
            "callosum.hub_set",
            json!({"fingerprint": PEER}),
            Err(refusal("fed_not_ready", None)),
        );
        calls.expect(
            "entorhinal",
            "hub.cancel_move",
            json!({}),
            hub_move_reply(entry),
        );
        let (result, out, err) = calls.run(move_to("Studio"), false).await;
        let result = result.unwrap_err();
        assert_eq!(result.exit_code(), 1, "cleared {cleared}");
        assert_eq!(
            result.to_string(),
            "Not moved: Connected Devices isn't ready. Try again shortly."
        );
        assert!(out.is_empty() && err.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn entorhinal_vectors_move_status_states_map_to_row_states() {
    let samples = hub_move_samples("move-status.json");
    for (state, row) in [
        ("installed", "done"),
        ("seeding", "sending_data"),
        ("fenced", "needs_attention"),
        ("backfill_incomplete", "sending_data"),
    ] {
        let entry = samples
            .iter()
            .find(|entry| {
                entry["op"] == "hub.move_status" && entry["reply"]["result"]["state"] == state
            })
            .unwrap_or_else(|| panic!("move-status.json records {state}"));
        // Status bodies read the same whichever caller recorded them; only the
        // admission and validation refusals stay out of this test.
        let hub_id = entry["reply"]["result"]["installed_hub_id"]
            .as_str()
            .expect("recorded status carries its installed hub id");
        let mut calls = Calls::default();
        calls.roster(peer_hub(), "established");
        // The local computer has installed the registry but still reports a
        // move hold while the target reports each recorded state.
        let mut local = registry(Some(hub_id), "installed");
        local["result"]["moves_held"] = json!(true);
        calls.sample(false, bus(Some(hub_id), "ok"), local);
        calls.sample(
            true,
            bus(Some(hub_id), "ok"),
            hub_move_reply(entry).unwrap(),
        );
        let (result, out, err) = calls.run(Action::Status, true).await;
        result.unwrap();
        assert!(err.is_empty());
        let snapshot: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(snapshot["new_hub_id"], hub_id);
        assert_eq!(snapshot["computers"][0]["state"], "done");
        assert_eq!(snapshot["computers"][1]["state"], row, "entorhinal {state}");
        assert_eq!(snapshot["computers"][1]["entorhinal_state"], state);
    }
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
    assert_eq!(err, "Desk is already the main computer.\n");
    let snapshot: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(snapshot["new_hub_id"], OLD);
    assert_eq!(snapshot["computers"][1]["state"], "offline");
}

#[test]
fn a_report_from_a_far_main_computer_gets_longer_than_entorhinal_takes_for_it() {
    for report in [super::join::REPORT, super::split::REPORT] {
        assert!(patience(report) > Duration::from_secs(25), "{report}");
    }
    assert_eq!(patience("hub.join_status"), CONTROL_RESPONSE_TIMEOUT);
}

/// Released desktop apps find out from these words on stderr of `ck hub move` whether the
/// person declined and whether the outcome is unknown. A rewording would make them show a
/// failure instead, and they can't be updated before the `ck` that they start.
#[test]
fn released_apps_recognize_a_declined_move_and_an_unknown_outcome() {
    let declined = CallFailure::Refused(ErrorBody::new(
        "fed_operator_confirmation_refused",
        "fixture refusal",
    ));
    assert_eq!(
        switch_failure("Not moved", &declined).to_string(),
        "Not moved: the change was declined."
    );
    let unknown = switch_failure("Not moved", &CallFailure::NoReply).to_string();
    assert!(unknown.contains("`ck hub status`"), "{unknown}");
}
