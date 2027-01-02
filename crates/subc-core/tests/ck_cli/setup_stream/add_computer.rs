use super::{unfinished::Service, *};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

const LOCAL: &str = "0123456789abcdef0123456789abcdef";
const PEER: &str = "1234567890abcdef1234567890abcdef";
const EARLIER_YES: &str =
    include_str!("../../fixtures/add-computer-lines-v1/earlier-work-yes.jsonl");
const EARLIER_NO: &str = include_str!("../../fixtures/add-computer-lines-v1/earlier-work-no.jsonl");

fn script(fixture: &SetupFixture, extra: &str) {
    let account = fixture.data_home.join("cortexkit/bin/ck-account");
    write_executable(
        &account,
        &format!(
            r#"#!/bin/sh
case "$*" in
  --ck-domain) echo 'CortexKit account'; exit 0 ;;
  --version) echo 'ck-account 0.1.0'; exit 0 ;;
esac
printf '%s\n' "$*" >> "$HOME/account-calls"
{extra}
exit 2
"#
        ),
    );
}

fn stream_index(base: &str, fixture: &SetupFixture) -> (Value, BTreeMap<String, Vec<u8>>) {
    let (mut index, mut assets) = setup_index(base, None);
    let file = "/ck-callosum.zip";
    let archive = fixture_archive(fixture._root.path(), "ck-callosum", "ck-callosum 0.1.0", 0);
    index["components"]["callosum"] = index_component(
        "callosum-v0.1.0",
        Some("0.1.0"),
        &host_target(),
        [(
            "ck-callosum",
            fixture_asset(
                format!("{base}{file}"),
                sha256_hex(&archive),
                archive.len() as u64,
                Some("0.1.0"),
            ),
        )],
    );
    assets.insert(file.into(), archive);
    (index, assets)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_announces_once_after_healthy_parts_and_never_starts_the_code() {
    for (sample, methods, expected) in [
        (
            "add-computer-code",
            r#"echo '{"new_computer":1}'; exit 0"#,
            Some("code"),
        ),
        ("add-computer-sign-in", "exit 2", Some("sign_in")),
        (
            "add-computer-part-failed",
            r#"echo '{"new_computer":1}'; exit 0"#,
            None,
        ),
    ] {
        let fixture = super::installed(sample);
        script(
            &fixture,
            &format!(r#"[ "$*" != 'login --methods --new' ] || {{ {methods}; }}"#),
        );
        let index = serve_signed_index(|base| stream_index(base, &fixture));
        let mut command = stream_command(
            &fixture,
            &index,
            &[
                "setup",
                "--with",
                "claustrum,callosum,account",
                "--stream",
                "--add-computer",
            ],
        );
        let bad = expected.is_none();
        let service = Service::start(sample, Arc::new(move |op, request| match op {
            "supervisor.health_probe" => Some(json!({"op":op, "module_id": request["module_id"],
                "status": if bad && request["module_id"] == "callosum" { "failing" } else { "ok" }})),
            "supervisor.authorize_module_control" => Some(json!({"op":op,"required":false})),
            _ => None,
        })).await;
        command.env("SUBC_CONNECTION_FILE", &service.connection);
        if bad {
            command.env("CK_TEST_SETUP_DOWN_PART", "callosum");
        }
        let mut run = SetupRun::new(&mut command);
        let plan = run.question("confirm_plan");
        run.answer(&plan, Some(0));
        let events = run.finish(0, Some(sample));
        let found: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, row)| row["type"] == "add_computer")
            .collect();
        match expected {
            Some(way) => {
                let [(at, event)] = found.as_slice() else {
                    panic!("expected one announcement: {events:?}")
                };
                assert_eq!(event["way"], way);
                for part in ["claustrum", "callosum", "account"] {
                    assert!(
                        events[..*at].iter().any(|row| row["type"] == "part"
                            && row["component"] == part
                            && row["state"] == "done"),
                        "{part} was not ready before {event}: {events:?}"
                    );
                }
            }
            None => assert!(found.is_empty(), "{found:?}"),
        }
        assert!(
            events.iter().any(|row| row["kind"] == "join_computers"),
            "{events:?}"
        );
        let calls = fs::read_to_string(fixture.home.join("account-calls")).unwrap_or_default();
        // Setup also reads whether an earlier addition waits. That starts nothing.
        let calls: Vec<_> = calls
            .lines()
            .filter(|call| *call != "status --json")
            .collect();
        assert_eq!(
            calls,
            if bad {
                vec![]
            } else {
                vec!["login --methods --new"]
            }
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_only_offers_a_code_in_an_account_if_continue_is_pending_or_unknown() {
    for (status, offered) in [
        (json!({"added_not_used": null}), false),
        (
            json!({"added_not_used": {"at_ms": 1, "by": "Studio"}}),
            true,
        ),
        (json!({}), true),
    ] {
        let name = "add-computer-in-account";
        let fixture = super::installed(name);
        script(
            &fixture,
            &format!(
                r#"
[ "$*" != 'status --json' ] || {{ printf '%s\n' '{status}'; exit 0; }}
[ "$*" != 'login --methods --new' ] || {{ echo '{{"new_computer":1}}'; exit 0; }}
"#
            ),
        );
        let index = serve_signed_index(|base| stream_index(base, &fixture));
        let mut command = stream_command(
            &fixture,
            &index,
            &[
                "setup",
                "--with",
                "claustrum,callosum,account",
                "--stream",
                "--add-computer",
            ],
        );
        let service = Service::start(
            name,
            Arc::new(move |op, request| match op {
                "supervisor.health_probe" => {
                    Some(json!({"op":op, "module_id": request["module_id"], "status":"ok"}))
                }
                "supervisor.authorize_module_control" => Some(json!({"op":op,"required":false})),
                "callosum.devices_read" => Some(json!({"result":{"hub":null,"devices":[],"self":{
                    "fingerprint":LOCAL,"rendezvous":"connected","account_name":"Desk",
                }}})),
                _ => None,
            }),
        )
        .await;
        command.env("SUBC_CONNECTION_FILE", &service.connection);
        let mut run = SetupRun::new(&mut command);
        let plan = run.question("confirm_plan");
        run.answer(&plan, Some(0));
        let events = run.finish(0, None);
        assert_eq!(
            events
                .iter()
                .any(|row| row["type"] == "add_computer" && row["way"] == "code"),
            offered,
            "{status}"
        );
        let calls = fs::read_to_string(fixture.home.join("account-calls")).unwrap();
        assert_eq!(
            calls.lines().any(|line| line == "login --methods --new"),
            offered,
            "{calls}"
        );
    }
}

/// Showing the code asks "Verify it's you". On a new Linux computer that can't be asked
/// before an administrator allowed it, so the code would end as "not confirmed" at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_announces_the_code_only_when_somebody_can_confirm_it() {
    for (sample, choice, expected) in [
        ("add-computer-administrator-yes", Some(0), 1),
        ("add-computer-administrator-not-now", None, 0),
    ] {
        let fixture = super::installed(sample);
        script(
            &fixture,
            r#"[ "$*" != 'login --methods --new' ] || { echo '{"new_computer":1}'; exit 0; }"#,
        );
        let index = serve_signed_index(|base| stream_index(base, &fixture));
        let mut command = stream_command(
            &fixture,
            &index,
            &[
                "setup",
                "--with",
                "claustrum,callosum,account",
                "--stream",
                "--add-computer",
            ],
        );
        let service = Service::start(
            sample,
            Arc::new(move |op, request| match op {
                "supervisor.health_probe" => {
                    Some(json!({"op":op, "module_id": request["module_id"], "status": "ok"}))
                }
                "supervisor.authorize_module_control" => Some(json!({"op":op,"required":false})),
                _ => None,
            }),
        )
        .await;
        command
            .env("SUBC_CONNECTION_FILE", &service.connection)
            .env("CK_TEST_OPERATOR_PROMPT", "rule")
            .env("CK_TEST_OPERATOR_PROMPT_INSTALL", "ok");
        let mut run = SetupRun::new(&mut command);
        let plan = run.question("confirm_plan");
        run.answer(&plan, Some(0));
        let administrator = run.question("operator_prompt");
        run.answer(&administrator, choice);
        let events = run.finish(0, None);
        let at = |found: &dyn Fn(&Value) -> bool| events.iter().position(found);
        let asked: Vec<_> = events
            .iter()
            .filter(|row| row["kind"] == "operator_prompt")
            .collect();
        assert_eq!(
            asked.len(),
            1,
            "the administrator is asked once: {events:?}"
        );
        let codes = events.iter().filter(|row| row["type"] == "add_computer");
        assert_eq!(codes.count(), expected, "{events:?}");
        if expected == 1 {
            let allowed = at(&|row| {
                row["type"] == "part"
                    && row["component"] == "operator_prompt"
                    && row["state"] == "done"
            });
            assert!(allowed.is_some(), "{events:?}");
            assert!(
                allowed < at(&|row| row["type"] == "add_computer"),
                "{events:?}"
            );
        }
        assert!(
            events.iter().any(|row| row["kind"] == "join_computers"),
            "{events:?}"
        );
    }
}

const HUB_ID: &str = "1122334411223344112233441122334411223344112233441122334411223344";
const PIN: &str = "abcdef01abcdef01abcdef01abcdef01abcdef01abcdef01abcdef01abcdef01";

#[derive(Default)]
struct HubFixture {
    has_fonsos: AtomicBool,
    connected: AtomicBool,
    fail_report: AtomicBool,
    review: AtomicBool,
    complete: AtomicBool,
    /// Connected Devices doesn't know how to follow a pairing without a question.
    always_asks: AtomicBool,
    declines_unasked: AtomicBool,
    selected: Mutex<Option<Value>>,
    calls: Mutex<Vec<Value>>,
    enrollment: Mutex<Option<(u64, &'static str)>>,
}

impl HubFixture {
    fn answer(&self, op: &str, body: &Value) -> Option<Value> {
        let selected = self.selected.lock().unwrap().clone();
        let connected = self.connected.load(Ordering::SeqCst);
        let result = |value| Some(json!({"result":value}));
        match op {
            "callosum.devices_read" => {
                let devices = connected.then(|| json!({
                    "name":"Studio", "fingerprint": PEER, "device_class":"computer",
                    "trust":"verified", "tunnel":"established", "hub_conflict":{"their_hub_fingerprint":PEER},
                })).into_iter().collect::<Vec<_>>();
                let mut own = json!({"fingerprint": LOCAL});
                if let Some((joined_ms, name)) = *self.enrollment.lock().unwrap() {
                    own["account_joined_ms"] = json!(joined_ms);
                    own["account_name"] = json!(name);
                }
                result(json!({"hub":selected,"self":own,"devices":devices}))
            }
            "catalog.list" => Some(json!({"op":op,"generation":1,"subc_ops":[],"modules":[{
                "module_id":"callosum", "roles":[], "control_ops":[],
                "capabilities":{"provides": if self.always_asks.load(Ordering::SeqCst) { vec![] } else { vec!["hub-set-after-pairing/v1"] }}
            }]})),
            "supervisor.health_probe" => Some(
                json!({"op":op,"module_id":body["module_id"],"status":"ok","metrics": {
                    "fed.hub_setup":"ready", "fed.hub_state": if selected.is_some() { "ok" } else { "not_set_up" },
                    "fed.hub_never_linked":selected.is_none(),
                }}),
            ),
            "agent.snapshot" => result(
                json!({"agents": if self.has_fonsos.load(Ordering::SeqCst) { vec![json!({"name":"Local Fonso","status":"live"})] } else { Vec::new() }}),
            ),
            "enumerate" => result(json!({"projects":[],"workspaces":[]})),
            "permissions.list_all" => result(json!({"modules":[]})),
            "callosum.hub_set" => {
                self.calls.lock().unwrap().push(body["params"].clone());
                if self.declines_unasked.load(Ordering::SeqCst) {
                    return Some(json!({"refuses":{"code":"fed_hub_confirmation_required",
                        "message":"Somebody has to confirm this."}}));
                }
                let hub = if body["params"]["self"] == true {
                    json!({"source":"self","fingerprint":LOCAL})
                } else {
                    json!({"source":"peer","fingerprint":PEER,"spki_sha256":PIN})
                };
                *self.selected.lock().unwrap() = Some(hub);
                Some(json!({}))
            }
            "ckbus.hub_status" => result(
                json!({"hub":selected.as_ref().map(|_| json!({"id":HUB_ID})), "linked":selected.is_some(), "state":if selected.is_some() { "ok" } else { "not_set_up" }}),
            ),
            "identity_log.enable" => {
                self.calls.lock().unwrap().push(body["params"].clone());
                result(json!({"state":"enabled"}))
            }
            "identity_log.status" => result(json!({"state":"enabled"})),
            "hub.join_report" if self.fail_report.load(Ordering::SeqCst) => None,
            "hub.join_report" => result(json!({
                "state":if self.review.load(Ordering::SeqCst) { "review" } else { "done" },
                "hub_id":HUB_ID, "report_digest":"report-digest", "summary":[],
                "agents":[], "projects":[], "workspaces":[], "profile_differs":false,
            })),
            "hub.join_status" => {
                self.complete.store(true, Ordering::SeqCst);
                result(json!({"state":"done", "hub_id":HUB_ID, "id_changes":[]}))
            }
            "hub.move_status" => result(
                json!({"state":if self.complete.load(Ordering::SeqCst) { "installed" } else { "join_pending" },"installed_hub_id":HUB_ID}),
            ),
            _ => None,
        }
    }
}

struct JoinFixture {
    setup: SetupFixture,
    index: SignedIndex,
    service: Service,
    state: Arc<HubFixture>,
}

impl JoinFixture {
    async fn new(name: &str) -> Self {
        let fixture = super::installed(name);
        script(
            &fixture,
            r#"
if [ "$*" = 'devices accept --json' ]; then
  if [ -f "$HOME/old-account" ]; then echo 'usage: devices'; exit 2; fi
  printf '%s\n' '{"event":"add","digits":"123412341234","qr":"must-not-pass"}' >&1
  printf '%s\n' 'must-not-log' >&2
  /bin/cat "$HOME/account-reply"
  exit "$(/bin/cat "$HOME/account-exit")"
fi
"#,
        );
        let index = serve_signed_index(|base| setup_index(base, None));
        let state = Arc::new(HubFixture::default());
        *state.enrollment.lock().unwrap() = Some((1_700_000_000_123, "Fixture enrollment"));
        let fake = Arc::clone(&state);
        let service = Service::start(name, Arc::new(move |op, body| fake.answer(op, body))).await;
        Self {
            setup: fixture,
            index,
            state,
            service,
        }
    }

    fn reply(&self, line: Value, status: i32) {
        let accepted = if status == 0 {
            "{\"event\":\"accepted\"}\n"
        } else {
            ""
        };
        self.reply_lines(&format!("{accepted}{line}\n"), status);
    }

    fn reply_lines(&self, lines: &str, status: i32) {
        fs::write(self.setup.home.join("account-reply"), lines).unwrap();
        fs::write(self.setup.home.join("account-exit"), status.to_string()).unwrap();
    }

    fn membership(&self, works_with: Value, waits_until: Option<u64>) {
        self.reply(json!({"event":"done", "account":"example-account", "account_name":"person@example.test",
            "works_with":works_with,"waits_until_ms":waits_until,"accepted":true,"unknown":"not-forwarded"}), 0);
    }

    fn run(&self, sample: Option<&str>, code: i32) -> Vec<Value> {
        self.run_join(&["setup", "join", "--continue", "--json"], sample, code)
    }

    fn retry(&self, code: i32) -> Vec<Value> {
        self.run_join(
            &["setup", "join", "--continue", "--retry", "--json"],
            None,
            code,
        )
    }

    fn run_join(&self, args: &[&str], sample: Option<&str>, code: i32) -> Vec<Value> {
        let stdout = self.join_output(args, code);
        let lines: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines
            .iter()
            .all(|line| line["schema"] == "ck.setup.join/v1"));
        if let Some(sample) = sample {
            check_join_sample(sample, &stdout);
        }
        lines
    }

    fn join_output(&self, args: &[&str], code: i32) -> String {
        let output = self.command(args).output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{stdout}\n{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        for secret in [
            "123412341234",
            "must-not-pass",
            "must-not-log",
            "not-forwarded",
            "Fixture enrollment",
        ] {
            assert!(!stdout.contains(secret), "{stdout}");
        }
        stdout
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = stream_command(&self.setup, &self.index, args);
        command.env("SUBC_CONNECTION_FILE", &self.service.connection);
        command
    }

    fn marker(&self) -> PathBuf {
        self.setup.data_home.join("cortexkit/hub-join-later.json")
    }

    fn account_calls(&self) -> String {
        fs::read_to_string(self.setup.home.join("account-calls")).unwrap_or_default()
    }
}

fn check_join_sample(name: &str, actual: &str) {
    if cfg!(target_arch = "x86_64") {
        let name = format!("{name}.jsonl");
        if let Some(directory) = std::env::var_os("CK_RECORD_SETUP_JOIN") {
            fs::write(Path::new(&directory).join(name), actual).unwrap();
        } else {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../vectors/ck-setup-join-v1")
                .join(name);
            // By content: other members of the workspace decide whether objects keep
            // their order.
            let rows = |text: &str| -> Vec<Value> {
                text.lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            };
            let sample = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            assert_eq!(rows(&sample), rows(actual), "{}", path.display());
        }
    }
}

fn peers(connected: bool) -> Value {
    json!([{"name":"Studio","connected":connected}])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_earlier_work_yes_passes_asks_and_confirm() {
    let fixture = JoinFixture::new("join-earlier-work-yes").await;
    fixture.reply_lines(EARLIER_YES, 0);
    let rows = fixture.run(None, 0);
    assert_eq!(
        rows[0],
        json!({"schema":"ck.setup.join/v1","event":"accepted","asks":true})
    );
    assert_eq!(
        rows[1],
        json!({"schema":"ck.setup.join/v1","event":"confirm","for":"earlier_work"})
    );
    let done = rows.last().unwrap();
    assert_eq!(done["event"], "done");
    assert_eq!(done["account"], "01K00000000000000000000080");
    assert_eq!(
        done["works_with"],
        json!([
            {"name":"mac-studio","connected":true},
            {"name":"server","connected":true},
        ])
    );
    assert!(!done.as_object().unwrap().contains_key("work_stays_apart"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_earlier_work_no_passes_work_stays_apart() {
    let fixture = JoinFixture::new("join-earlier-work-no").await;
    fixture.reply_lines(EARLIER_NO, 0);
    let rows = fixture.run(None, 0);
    let done = rows.last().unwrap();
    assert_eq!(done["event"], "done");
    assert_eq!(done["work_stays_apart"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_drops_unknown_and_repeated_confirm_events() {
    let fixture = JoinFixture::new("join-other-confirm").await;
    let lines: Vec<_> = EARLIER_YES.lines().collect();
    fixture.reply_lines(
        &format!(
            "{}\n{{\"event\":\"confirm\",\"for\":\"other\"}}\n{}\n{}\n{}\n",
            lines[0], lines[1], lines[1], lines[2]
        ),
        0,
    );
    let rows = fixture.run(None, 0);
    let questions: Vec<_> = rows
        .iter()
        .filter(|row| row["event"] == "confirm")
        .collect();
    assert_eq!(
        questions,
        [&json!({"schema":"ck.setup.join/v1","event":"confirm","for":"earlier_work"})]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_says_acceptance_counts_without_the_accounts_last_line() {
    let fixture = JoinFixture::new("join-connection-unconfirmed").await;
    let (progress, _) = EARLIER_YES.rsplit_once("{\"event\":\"done\"").unwrap();
    fixture.reply_lines(progress, 0);
    let rows = fixture.run(None, 4);
    assert_eq!(rows[0]["event"], "accepted");
    assert_eq!(rows[1]["event"], "confirm");
    assert_eq!(
        rows[2],
        json!({
            "event":"refused", "schema":"ck.setup.join/v1", "code":"connection_unconfirmed",
            "message":"This computer is added. CortexKit couldn't see yet whether it connects with your other computers. Try again."
        })
    );
    assert_eq!(rows.len(), 3);
    assert!(fixture.state.calls.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_without_the_question_keeps_the_same_bytes() {
    let fixture = JoinFixture::new("join-unchanged-output").await;
    fixture.membership(json!([]), None);
    // Keep the original field order even when another crate enables preserve_order.
    let expected: String = [
        json!({"schema":"ck.setup.join/v1","event":"accepted"}),
        json!({"sentence":"Setting up your main computer. This can take some minutes…",
            "schema":"ck.setup.join/v1","event":"working"}),
        json!({"account":"example-account","account_name":"person@example.test","works_with":[],
            "waits_until_ms":null,"hub":{"state":"this_computer",
                "sentence":"This is your main computer. The computers that you add later stay in sync through it."},
            "schema":"ck.setup.join/v1","event":"done"}),
    ]
    .into_iter()
    .map(|line| format!("{line}\n"))
    .collect();
    assert_eq!(
        fixture.join_output(&["setup", "join", "--continue", "--json"], 0),
        expected,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_records_first_hub_and_failure_after_switching() {
    let first = JoinFixture::new("join-first").await;
    first.membership(json!([]), None);
    let rows = first.run(Some("this-computer"), 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "this_computer");
    assert_eq!(
        *first.state.calls.lock().unwrap(),
        [
            json!({"self":true,"only_if_lone":true}),
            json!({"only_if_empty":true})
        ]
    );
    assert_eq!(
        first.run(None, 0).last().unwrap()["hub"]["state"],
        "this_computer"
    );

    let failed = JoinFixture::new("join-failed").await;
    failed.membership(peers(true), None);
    failed.state.connected.store(true, Ordering::SeqCst);
    failed.state.fail_report.store(true, Ordering::SeqCst);
    let rows = failed.run(Some("failed"), 0);
    let hub = &rows.last().unwrap()["hub"];
    assert_eq!(hub["state"], "failed", "{rows:?}");
    assert!(failed
        .service
        .asked()
        .iter()
        .any(|op| op == "hub.join_report"));
    assert!(hub["sentence"]
        .as_str()
        .unwrap()
        .contains("ck hub join --cancel"));
    assert_eq!(
        *failed.state.calls.lock().unwrap(),
        [json!({"fingerprint":PEER,"after_pairing":true})]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_never_switches_a_computer_with_fonsos() {
    let fixture = JoinFixture::new("join-question").await;
    fixture.membership(peers(true), None);
    fixture.state.connected.store(true, Ordering::SeqCst);
    fixture.state.has_fonsos.store(true, Ordering::SeqCst);
    let rows = fixture.run(Some("question"), 0);
    let hub = &rows.last().unwrap()["hub"];
    assert_eq!(hub["state"], "question");
    assert_eq!(hub["choices"], json!([{"to":PEER,"name":"Studio"}]));
    assert!(fixture.state.calls.lock().unwrap().is_empty());
    assert!(!fixture
        .service
        .asked()
        .iter()
        .any(|op| op == "callosum.hub_set"));

    let review = JoinFixture::new("join-review").await;
    review.membership(peers(true), None);
    review.state.connected.store(true, Ordering::SeqCst);
    review.state.review.store(true, Ordering::SeqCst);
    let rows = review.run(None, 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "question", "{rows:?}");
    assert!(!review
        .service
        .asked()
        .iter()
        .any(|op| op == "hub.join_apply"));
}

/// A request without `after_pairing` opens "Verify it's you", and nobody may be there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_leaves_what_needs_a_confirmation_to_the_person() {
    let old = JoinFixture::new("join-old-devices").await;
    old.membership(peers(true), None);
    old.state.connected.store(true, Ordering::SeqCst);
    old.state.always_asks.store(true, Ordering::SeqCst);
    let rows = old.run(None, 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "question", "{rows:?}");
    assert!(old.state.calls.lock().unwrap().is_empty());

    let declined = JoinFixture::new("join-declined").await;
    declined.membership(peers(true), None);
    declined.state.connected.store(true, Ordering::SeqCst);
    declined
        .state
        .declines_unasked
        .store(true, Ordering::SeqCst);
    let rows = declined.run(None, 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "question", "{rows:?}");
    assert_eq!(
        *declined.state.calls.lock().unwrap(),
        [json!({"fingerprint":PEER,"after_pairing":true})]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_refuses_without_changes_while_setup_holds_the_lock() {
    let fixture = JoinFixture::new("join-locked").await;
    fixture.membership(peers(true), None);
    let marker = fixture.marker();
    fs::write(&marker, "a pending retry").unwrap();
    let lock = fs::File::create(marker.with_file_name("installer.lock")).unwrap();
    lock.lock().unwrap();
    let started = std::time::Instant::now();
    let rows = fixture.run(Some("setup-running"), 4);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the lock must not be waited on"
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["code"], "setup_running");
    assert!(!fixture.setup.home.join("account-calls").exists());
    assert!(fixture.service.asked().is_empty());
    assert_eq!(fs::read_to_string(marker).unwrap(), "a pending retry");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_records_the_account_refusal_and_an_older_account_program() {
    let fixture = JoinFixture::new("join-no-account").await;
    let message = "This computer is no longer in your account.";
    fixture.reply(
        json!({"event":"refused","code":"not_in_account","message":message}),
        4,
    );
    let rows = fixture.run(Some("not-in-account"), 4);
    assert_eq!(rows[0]["message"], message);
    fs::write(fixture.setup.home.join("old-account"), "").unwrap();
    let rows = fixture.run(Some("old-account"), 4);
    assert_eq!(rows[0]["code"], "account_update_required");
    let output = fixture
        .command(&["setup", "join", "--continue"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Run `ck setup join` in a terminal"));
    let help = fixture
        .command(&["setup", "join", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    assert!(!String::from_utf8_lossy(&help.stdout).contains("--continue"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_keeps_the_retry_until_it_can_join_after_the_wait() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = JoinFixture::new("join-later").await;
    let until = now_ms() + 600_000;
    fixture.membership(peers(false), Some(until));
    let rows = fixture.run(None, 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "later");
    let marker = fixture.marker();
    let pending = fs::read_to_string(&marker).unwrap();
    let record: Value = serde_json::from_str(&pending).unwrap();
    assert_eq!(record["version"], 1);
    assert_eq!(record["not_before_ms"], until);
    assert_eq!(record["account_name"], "Fixture enrollment");
    assert_eq!(record["account_joined_ms"], 1_700_000_000_123_u64);
    assert_eq!(record.as_object().unwrap().len(), 5);
    assert_eq!(
        marker.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(fixture.state.calls.lock().unwrap().is_empty());
    let before = fixture.account_calls();
    assert!(fixture.retry(0).is_empty());
    assert_eq!(fixture.account_calls(), before);

    // The safety wait has passed, but the other computer is still offline.
    fixture.membership(peers(false), None);
    let rows = fixture.run(Some("later"), 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "later");
    assert_eq!(fs::read_to_string(&marker).unwrap(), pending);

    // Let the test clock pass the deadline without resetting the record's age.
    let mut due = record;
    due["not_before_ms"] = json!(now_ms() - 1);
    fs::write(&marker, due.to_string()).unwrap();
    let before = fixture.account_calls();
    assert_eq!(fixture.retry(0)[0]["hub"]["state"], "later");
    assert_eq!(fixture.account_calls(), before);
    assert_eq!(fs::read_to_string(&marker).unwrap(), due.to_string());

    fixture.membership(peers(true), None);
    fixture.state.connected.store(true, Ordering::SeqCst);
    let rows = fixture.retry(0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "shared", "{rows:?}");
    assert_eq!(fixture.account_calls(), before);
    assert_eq!(
        *fixture.state.calls.lock().unwrap(),
        [json!({"fingerprint":PEER,"after_pairing":true})]
    );
    assert!(!marker.exists());
    fixture.run(Some("shared"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_tells_two_computers_with_one_name_apart() {
    let fixture = JoinFixture::new("join-same-name").await;
    *fixture.state.enrollment.lock().unwrap() = Some((1_700_000_000_123, "Studio"));
    fixture.state.connected.store(true, Ordering::SeqCst);
    fixture.membership(
        json!([{"name":"Studio","fingerprint":PEER,"connected":true}]),
        None,
    );
    assert_eq!(
        fixture.run(None, 0).last().unwrap()["hub"]["state"],
        "shared"
    );
    // Somebody presses "Continue" once more while the other computer is away.
    fixture.membership(
        json!([{"name":"Studio","fingerprint":PEER,"connected":false}]),
        None,
    );
    let rows = fixture.run(Some("same-name"), 0);
    let done = rows.last().unwrap();
    assert_eq!(done["works_with"][0]["fingerprint"], PEER);
    assert_eq!(
        done["hub"]["sentence"],
        format!(
            "This computer already uses Studio · {} as its main computer.",
            &PEER[..8]
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_discards_retries_that_must_not_run_again() {
    let fixture = JoinFixture::new("join-discard").await;
    let marker = fixture.marker();
    let write = |record: Value| fs::write(&marker, record.to_string()).unwrap();
    for bad in [
        Value::String("unreadable".into()),
        json!({"version":2,"written_at_ms":now_ms()}),
        json!({"version":1,"written_at_ms":now_ms() - 31 * 24 * 60 * 60 * 1000,
            "account_name":"Fixture enrollment", "account_joined_ms":1_700_000_000_123_u64}),
    ] {
        write(bad);
        assert!(fixture.retry(0).is_empty());
        assert!(!marker.exists());
    }
    assert!(!fixture.setup.home.join("account-calls").exists());

    // It doesn't stand in the person's way either.
    write(Value::String("unreadable".into()));
    fixture.membership(peers(false), None);
    let rows = fixture.run(None, 0);
    assert_eq!(rows.last().unwrap()["hub"]["state"], "later", "{rows:?}");
    assert!(marker.exists());

    let pending = || {
        write(json!({"version":1,"written_at_ms":now_ms(),
        "account_name":"Fixture enrollment", "account_joined_ms":1_700_000_000_123_u64}))
    };
    pending();
    fixture.membership(peers(false), None);
    fixture.state.has_fonsos.store(true, Ordering::SeqCst);
    fixture.run(None, 0);
    assert!(!marker.exists());

    pending();
    fixture.state.has_fonsos.store(false, Ordering::SeqCst);
    *fixture.state.selected.lock().unwrap() = Some(json!({"source":"self","fingerprint":LOCAL}));
    fixture.run(None, 0);
    assert!(!marker.exists());

    pending();
    fixture.reply(json!({"event":"refused","code":"not_in_account","message":"This computer is no longer in your account."}), 4);
    fixture.run(None, 4);
    assert!(!marker.exists());

    pending();
    let output = fixture
        .command(&["setup", "--uninstall", "--yes"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!marker.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_join_retry_never_accepts_a_new_enrollment() {
    let fixture = JoinFixture::new("join-no-press").await;
    let marker = fixture.marker();
    fixture.membership(peers(false), None);
    fixture.run(None, 0);
    let pending = fs::read_to_string(&marker).unwrap();
    let before = fixture.account_calls();

    *fixture.state.enrollment.lock().unwrap() = None;
    assert!(fixture.retry(0).is_empty());
    assert_eq!(fs::read_to_string(&marker).unwrap(), pending);
    for enrollment in [
        (1_700_000_000_124, "Fixture enrollment"),
        (1_700_000_000_123, "Another account"),
    ] {
        fs::write(&marker, &pending).unwrap();
        *fixture.state.enrollment.lock().unwrap() = Some(enrollment);
        let rows = fixture.retry(4);
        assert_eq!(rows[0]["code"], "enrollment_changed");
        assert!(!marker.exists());
        assert_eq!(fixture.account_calls(), before);
        assert!(fixture.state.calls.lock().unwrap().is_empty());
    }
    assert!(!fixture
        .service
        .asked()
        .iter()
        .any(|op| op == "callosum.hub_set"));
}
