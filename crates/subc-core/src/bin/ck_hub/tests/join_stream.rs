//! `ck hub join --stream` against scripted module replies. Each run is recorded
//! in `vectors/ck-hub-join-stream-v1`, byte for byte.

use std::{
    io::{BufReader, Read},
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
};

use subc_core::setup::presentation::SetupStream;

use super::super::stream::{self, Request};
use super::join::{
    changes, join_apply_success, join_review_report, join_sample, report, FIRST_DIGEST, JOIN_HUB,
    SECOND_DIGEST,
};
use super::*;

const VERSION: &str = "0.25.33";

mod split;
const JOIN: usize = 0;
const NOT_NOW: usize = 1;

/// What the person or the app sends when a question comes.
#[derive(Clone)]
enum Answer {
    Choice(usize),
    Null,
    /// These lines, where `ID` stands for the question's ID.
    Lines(&'static [&'static str]),
    CloseStdin,
}

struct Out {
    captured: Arc<Mutex<Vec<u8>>>,
    answers: VecDeque<Answer>,
    input: Option<mpsc::Sender<Vec<u8>>>,
    line: Vec<u8>,
    stop_on_phase: Option<&'static str>,
}

impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.line.extend_from_slice(bytes);
        self.captured.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let event: Value = serde_json::from_slice(&std::mem::take(&mut self.line)).unwrap();
        if event["type"] == "end" {
            self.input = None;
        }
        if event["type"] == "phase"
            && self
                .stop_on_phase
                .is_some_and(|phase| event["phase"] == phase)
        {
            self.input
                .as_ref()
                .unwrap()
                .send(b"{\"type\":\"stop\"}\n".to_vec())
                .unwrap();
        }
        if event["type"] != "question" {
            return Ok(());
        }
        let id = &event["id"];
        let lines = match self.answers.pop_front().expect("a question nobody expects") {
            Answer::Choice(choice) => {
                vec![json!({"type":"answer", "id":id, "choice":choice}).to_string()]
            }
            Answer::Null => vec![json!({"type":"answer", "id":id, "choice":null}).to_string()],
            Answer::Lines(lines) => lines
                .iter()
                .map(|line| line.replace("ID", &id.to_string()))
                .collect(),
            Answer::CloseStdin => {
                self.input = None;
                return Ok(());
            }
        };
        for line in lines {
            self.input
                .as_ref()
                .unwrap()
                .send(format!("{line}\n").into_bytes())
                .unwrap();
        }
        Ok(())
    }
}

/// Stdin of the program: what [`Out`] sends, until it is closed.
struct Input {
    lines: mpsc::Receiver<Vec<u8>>,
    rest: VecDeque<u8>,
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.rest.is_empty() {
            match self.lines.recv() {
                Ok(line) => self.rest.extend(line),
                Err(_) => return Ok(0),
            }
        }
        self.rest.read(buffer)
    }
}

struct Recording {
    exit_code: i32,
    lines: Vec<Value>,
}

impl Recording {
    fn types(&self) -> Vec<&str> {
        self.lines
            .iter()
            .map(|line| line["type"].as_str().unwrap())
            .collect()
    }

    fn all(&self, kind: &str) -> Vec<&Value> {
        self.lines
            .iter()
            .filter(|line| line["type"] == kind)
            .collect()
    }

    fn one(&self, kind: &str) -> &Value {
        let found = self.all(kind);
        assert_eq!(found.len(), 1, "{kind} in {:?}", self.types());
        found[0]
    }

    /// The line before `end`: how it ended.
    fn outcome(&self) -> &Value {
        &self.lines[self.lines.len() - 2]
    }

    fn phases(&self) -> Vec<&str> {
        self.all("phase")
            .iter()
            .map(|line| line["phase"].as_str().unwrap())
            .collect()
    }
}

/// What keeps a text from being shown to somebody who only has the app.
fn problem(text: &str) -> Option<String> {
    for bad in ["`", "Run ", " --", "terminal", "command"] {
        if text.contains(bad) {
            return Some(format!("contains {bad:?}"));
        }
    }
    let words = text
        .split(|character: char| !character.is_alphanumeric())
        .map(str::to_lowercase);
    for word in words {
        let technical = [
            "ck",
            "ckni",
            "hub",
            "fleet",
            "daemon",
            "digest",
            "registry",
            "entorhinal",
            "callosum",
            "ckbus",
            "cingulate",
            "agent",
            "agents",
            "fingerprint",
        ];
        if technical.contains(&word.as_str()) {
            return Some(format!("says {word:?}"));
        }
    }
    None
}

/// Every text that this version of `ck` writes itself. What the modules wrote is
/// in `report.report`.
fn check_texts(line: &Value) {
    fn check(at: &str, value: &Value) {
        match value {
            Value::String(text)
                if ["text", "sentence", "next", "title", "leave", "label"].contains(&at) =>
            {
                assert_eq!(problem(text), None, "{text}");
            }
            Value::Array(values) if at == "body" => {
                values.iter().for_each(|text| check("text", text));
            }
            Value::Array(values) => values.iter().for_each(|value| check(at, value)),
            Value::Object(members) => members
                .iter()
                .filter(|(name, _)| *name != "report")
                .for_each(|(name, value)| check(name, value)),
            _ => {}
        }
    }
    check("", line);
}

fn join(yes_if_empty: bool) -> Request {
    Request {
        computer: Some("Studio".into()),
        yes_if_empty,
    }
}

fn resume() -> Request {
    Request {
        computer: None,
        yes_if_empty: false,
    }
}

async fn play(mut calls: Calls, request: Request, answers: &[Answer]) -> Recording {
    let (send, lines) = mpsc::channel();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let out = Out {
        captured: Arc::clone(&captured),
        answers: answers.iter().cloned().collect(),
        input: Some(send),
        line: Vec::new(),
        stop_on_phase: None,
    };
    let stream = SetupStream::for_command(out, "ck.hub.join.event/v1", json!({}));
    let reader = stream.clone();
    let reading = std::thread::spawn(move || {
        let input = Input {
            lines,
            rest: VecDeque::new(),
        };
        reader.read_commands(BufReader::new(input), true, |_| {});
    });
    let code = stream::run(&mut calls, &request, &stream).await;
    assert_eq!(stream.finish(code), code);
    reading.join().unwrap();
    assert!(
        calls.0.is_empty(),
        "did not call {} {}",
        calls.0[0].module,
        calls.0[0].method
    );
    let bytes = std::mem::take(&mut *captured.lock().unwrap());
    let text = String::from_utf8(bytes).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (index, line) in lines.iter().enumerate() {
        assert_eq!(line["schema"], "ck.hub.join.event/v1");
        assert_eq!(line["seq"], index + 1);
        // An `error` answers a wrong line of the app, not the person.
        if line["type"] != "error" {
            check_texts(line);
        }
    }
    assert_eq!(lines[0]["type"], "start");
    let end = lines.last().unwrap();
    assert_eq!(
        (&end["type"], &end["exit_code"]),
        (&json!("end"), &json!(code))
    );
    Recording {
        exit_code: code,
        lines,
    }
}

/// Plays a run and compares it with the recording of that name.
async fn sample(name: &str, calls: Calls, request: Request, answers: &[Answer]) -> Recording {
    let recording = play(calls, request, answers).await;
    assert_v1_6_bytes(name, &recording);
    let mut text = String::new();
    for line in &recording.lines {
        let mut line = line.clone();
        if line["type"] == "start" {
            // The only thing that changes with every release.
            assert_eq!(line["version"], env!("CARGO_PKG_VERSION"));
            line["version"] = json!(VERSION);
        }
        text.push_str(&sorted(&line));
        text.push('\n');
    }
    let file = format!("{name}.jsonl");
    if let Some(folder) = std::env::var_os("CK_RECORD_HUB_JOIN_STREAM") {
        std::fs::write(PathBuf::from(folder).join(file), text).unwrap();
        return recording;
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/ck-hub-join-stream-v1")
        .join(file);
    let recorded = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(text, recorded, "{name}");
    recording
}

fn assert_v1_6_bytes(name: &str, recording: &Recording) {
    let before = match name {
        "split-paused" => include_str!("join_stream/v1.6/split-paused.jsonl"),
        "split-blocked" => include_str!("join_stream/v1.6/split-blocked.jsonl"),
        "split-computers-too-old" => include_str!("join_stream/v1.6/split-computers-too-old.jsonl"),
        "split-guards-pending" => include_str!("join_stream/v1.6/split-guards-pending.jsonl"),
        "split-parts-not-paused" => include_str!("join_stream/v1.6/split-parts-not-paused.jsonl"),
        _ => return,
    };
    let mut text = String::new();
    for mut line in recording.lines.clone() {
        match line["type"].as_str().unwrap() {
            "start" => line["version"] = json!(VERSION),
            "split" => {
                line.as_object_mut().unwrap().remove("blocker_details");
                for group in ["keep", "removals", "not_kept", "review", "added"] {
                    for row in line[group].as_array_mut().unwrap() {
                        row.as_object_mut().unwrap().remove("from_computer");
                    }
                }
            }
            "failed" => {
                line.as_object_mut().unwrap().remove("blocker_details");
            }
            _ => (),
        }
        text.push_str(&sorted(&line));
        text.push('\n');
    }
    assert_eq!(text, before, "legacy fields of {name}");
}

/// Keys in order, also when another crate turns on serde_json's `preserve_order`.
fn sorted(value: &Value) -> String {
    match value {
        Value::Object(members) => {
            let members: std::collections::BTreeMap<_, _> = members.iter().collect();
            let members: Vec<_> = members
                .into_iter()
                .map(|(name, value)| format!("{}:{}", json!(name), sorted(value)))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        Value::Array(values) => {
            let values: Vec<_> = values.iter().map(sorted).collect();
            format!("[{}]", values.join(","))
        }
        value => value.to_string(),
    }
}

/// This computer is its own hub, and so is the other one.
fn two_hubs() -> Value {
    let mut devices = roster(self_hub(), "established");
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":PEER});
    devices
}

/// This computer has chosen the other one, which has chosen this one.
fn crossed() -> Value {
    let mut devices = roster(peer_hub(), "established");
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":LOCAL});
    devices
}

/// The times at which this computer and the other one joined the account.
fn joined_at(mut devices: Value, own: u64, other: u64) -> Value {
    devices["self"]["account_joined_ms"] = json!(own);
    devices["devices"][0]["account_joined_ms"] = json!(other);
    devices
}

impl Calls {
    fn registry(&mut self, method: &'static str, reply: Value) {
        self.expect("entorhinal", method, json!({}), Ok(json!({"result":reply})));
    }

    fn holds(&mut self, fonsos: Value, projects: Value, workspaces: Value) {
        self.registry(
            "agent.snapshot",
            json!({"agents":fonsos, "claims":[], "generation":7, "incarnation":"0123456789abcdef"}),
        );
        self.registry(
            "enumerate",
            json!({"projects":projects, "workspaces":workspaces, "generation":7, "incarnation":"0123456789abcdef"}),
        );
    }

    fn memories(&mut self, workspace: &str, reply: Result<Value, CallFailure>) {
        self.expect(
            "magic-context",
            "memories.stats",
            json!({"level":"workspace", "owner":workspace}),
            reply.map(|stats| json!({"result":stats})),
        );
    }

    fn permissions(&mut self, reply: Result<Value, CallFailure>) {
        self.expect(
            "cingulate",
            "permissions.list_all",
            json!({}),
            reply.map(|list| json!({"result":list})),
        );
    }

    /// Two Fonsos, two projects and a workspace, as in the module's own sample.
    fn holds_something(&mut self) {
        self.holds(
            json!([
                {"agent_id":"agent_000000000000000a", "name":"Local head", "status":"live"},
                {"agent_id":"agent_000000000000000b", "name":"Robin", "status":"live"},
                {"agent_id":"agent_000000000000000d", "name":"Wren", "status":"live"},
                {"agent_id":"agent_000000000000000c", "name":"Retired", "status":"retired"}
            ]),
            json!([
                {"projectId":"pj-0000000000000001", "name":"Local project"},
                {"projectId":"pj-0000000000000003", "name":"Side project", "refKind":"local"},
                {"projectId":"pj-0000000000000009", "name":"pj-0000000000000009", "refKind":"remote"}
            ]),
            json!([{"workspaceId":"Work", "name":"Work"}]),
        );
        self.memories(
            "Work",
            Ok(json!({"level":"workspace", "owner":"Work", "total":4})),
        );
        self.permissions(Ok(
            json!({"modules":[{"module":"claustrum", "status":"ok", "grants":[
                {"id":"1", "fleet":{"grant_id":"1"}},
                {"id":"2", "fleet":{"grant_id":"2"}, "effect":"deny"},
                {"id":"3"}
            ]}]}),
        ));
    }

    fn holds_nothing(&mut self) {
        self.holds(json!([]), json!([]), json!([]));
        self.permissions(Err(CallFailure::RouteRefused(None)));
    }

    fn may_choose_unasked(&mut self, provides: bool) {
        self.expect(
            "callosum",
            "provides",
            json!({"capability":"hub-set-after-pairing/v1"}),
            Ok(json!(provides)),
        );
    }

    fn choose(&mut self, choice: Value, reply: Result<Value, CallFailure>) {
        self.expect("callosum", "callosum.hub_set", choice, reply);
    }

    /// Chosen by a person: the question, then the roster once more.
    fn chosen_and_linked(&mut self, hub_id: &str) {
        self.inventory(two_hubs());
        self.join_bus(bus(Some(OLD), "ok"));
        self.choose(json!({"fingerprint":PEER}), Ok(json!({})));
        self.join_bus(bus(Some(hub_id), "ok"));
    }

    /// Everything up to the report, for a join that the person was asked about.
    fn joins_with_something(hub_id: &str) -> Self {
        let mut calls = Self::default();
        calls.inventory(two_hubs());
        calls.holds_something();
        calls.chosen_and_linked(hub_id);
        calls
    }
}

/// The module's own report without the Fonso that stays and the one that merges.
fn plain_review(digest: &str) -> Value {
    let mut review = join_review_report()["reply"]["result"].clone();
    review["staying"] = json!([]);
    review["report_digest"] = json!(digest);
    review["agents"][0]
        .as_object_mut()
        .unwrap()
        .remove("merged_into");
    review["later_member"] = json!({"kept":"as it is"});
    review
}

/// The report of a join that was confirmed earlier.
fn being_applied() -> Value {
    let mut report = plain_review(FIRST_DIGEST);
    report["state"] = json!("applying");
    report["hub_id"] = json!(NEW);
    report
}

#[tokio::test(start_paused = true)]
async fn join_stream_asks_first_and_once_more_when_a_fonso_stays_or_merges() {
    let review = join_review_report();
    let digest = review["reply"]["result"]["report_digest"].as_str().unwrap();
    let mut calls = Calls::joins_with_something(JOIN_HUB);
    calls.join_report_sample(&review);
    calls.join_apply_sample(digest, &join_apply_success());
    calls.join_status_sample(&join_sample("join-status.json", "applying"));
    calls.join_status_sample(&join_sample("join-status.json", "done"));
    let run = sample(
        "one-stays-one-merges",
        calls,
        join(false),
        &[Answer::Choice(JOIN), Answer::Choice(JOIN)],
    )
    .await;
    assert_eq!(run.exit_code, 0);
    assert_eq!(
        run.types(),
        [
            "start",
            "before",
            "question",
            "phase",
            "prompt",
            "prompt_end",
            "phase",
            "phase",
            "report",
            "question",
            "phase",
            "prompt",
            "prompt_end",
            "phase",
            "done",
            "end"
        ]
    );
    assert_eq!(run.lines[0]["computer"], "Studio");
    assert_eq!(
        *run.one("before"),
        json!({
            "schema":"ck.hub.join.event/v1", "seq":2, "type":"before", "empty":false,
            "items":[
                {"kind":"fonsos", "count":3, "names":["Local head", "Robin", "Wren"]},
                {"kind":"projects", "count":2, "names":["Local project", "Side project"]},
                {"kind":"workspaces", "count":1, "names":["Work"]},
                {"kind":"workspace_memories", "count":4, "names":["Work"]},
                {"kind":"permissions", "count":1},
            ]
        })
    );
    let questions = run.all("question");
    assert_eq!(questions[0]["kind"], "confirm_join");
    assert_eq!(questions[0]["title"], "Join Studio?");
    assert_eq!(questions[1]["kind"], "confirm_report");
    assert_eq!(
        questions[1]["body"],
        json!([
            "Wren stays behind, because it runs on another computer.",
            "Local head becomes one with a Fonso that your other computers have already."
        ])
    );
    let report = run.one("report");
    // The report itself is there as the module wrote it.
    assert_eq!(report["report"], review["reply"]["result"]);
    assert_eq!(report["fonsos"][1]["renamed_to"], "Robin-Workshop-2");
    assert_eq!(report["fonsos"][0]["merged"], true);
    assert_eq!(
        report["staying"],
        json!([{"name":"Wren", "runs_on":null, "causes":[{
            "code":"fonso_stays_behind", "group":"other", "module":"ck", "values": {
                "fonso":{"id":"agent_000000000000000d","name":"Wren"},
                "computer":{"id":"fedcba9876543210fedcba9876543210"}
            }
        }]}])
    );
    assert_eq!(
        report["projects"],
        json!({"count":2, "changing_place":["Local project"]})
    );
    assert_eq!(report["empty"], false);
    let done = run.outcome();
    assert_eq!(done["result"], "joined");
    assert_eq!(
        done["id_changes"],
        join_apply_success()["reply"]["result"]["id_changes"]
    );
}

#[tokio::test(start_paused = true)]
async fn join_stream_does_not_ask_again_for_a_new_name_alone() {
    let mut calls = Calls::joins_with_something(JOIN_HUB);
    let review = plain_review(FIRST_DIGEST);
    calls.join_report(Ok(review.clone()));
    calls.join_apply(FIRST_DIGEST, Ok(json!({"id_changes":[]})));
    calls.join_status(
        "done",
        Some(JOIN_HUB),
        json!([{"kind":"agent_name", "agent_id":"agent_000000000000000b",
                "old_name":"Robin", "new_name":"Robin-Workshop-2"}]),
    );
    let run = sample("renamed", calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.all("question").len(), 1);
    // Members that this version doesn't know go along.
    assert_eq!(run.one("report")["report"], review);
    assert_eq!(
        run.outcome()["id_changes"][0]["new_name"],
        "Robin-Workshop-2"
    );
}

/// A computer with a Fonso of its own answers like this for as long as it takes
/// over the records of the other hub.
#[tokio::test(start_paused = true)]
async fn join_stream_waits_while_the_report_cannot_be_made_yet() {
    for code in [
        "hub_not_ready",
        "identity_log_contended",
        "agents_not_imported",
        "join_keys_pending",
    ] {
        let mut calls = Calls::joins_with_something(JOIN_HUB);
        for _ in 0..20 {
            calls.join_report(Err(refusal(code, None)));
        }
        calls.join_report(Ok(plain_review(FIRST_DIGEST)));
        calls.join_apply(FIRST_DIGEST, Ok(json!({"id_changes":[]})));
        calls.join_status("done", Some(JOIN_HUB), json!([]));
        let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
        assert_eq!(run.exit_code, 0, "{code}: {:?}", run.outcome());
        assert_eq!(run.all("report").len(), 1, "{code}");
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_not_now_before_the_hub_is_chosen_changes_nothing() {
    for (name, answer) in [
        ("not-now", Answer::Choice(NOT_NOW)),
        ("not-now-null", Answer::Null),
        ("stdin-closed", Answer::CloseStdin),
    ] {
        let mut calls = Calls::default();
        calls.inventory(two_hubs());
        calls.holds_something();
        // No hub_set is scripted, so choosing a hub would fail here.
        let run = sample(name, calls, join(false), &[answer]).await;
        assert_eq!(run.exit_code, 0);
        assert_eq!(run.outcome()["type"], "not_now");
        assert_eq!(run.outcome()["changed"], false);
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_not_now_after_the_report_says_that_the_hub_has_changed() {
    let mut calls = Calls::joins_with_something(JOIN_HUB);
    calls.join_report_sample(&join_review_report());
    let run = sample(
        "not-now-after-report",
        calls,
        join(false),
        &[Answer::Choice(JOIN), Answer::Choice(NOT_NOW)],
    )
    .await;
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.outcome()["type"], "not_now");
    assert_eq!(run.outcome()["changed"], true);

    // --resume goes on from there, with the question that is still open.
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(JOIN_HUB), "ok"));
    calls.join_status_sample(&join_sample("join-status.json", "join_pending"));
    let review = join_review_report();
    calls.join_report_sample(&review);
    let digest = review["reply"]["result"]["report_digest"].as_str().unwrap();
    calls.join_apply_sample(digest, &join_apply_success());
    calls.join_status_sample(&join_sample("join-status.json", "done"));
    let run = sample("resume-waiting", calls, resume(), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.all("before").len(), 0);
    assert_eq!(run.outcome()["type"], "done");
}

#[tokio::test(start_paused = true)]
async fn join_stream_shows_a_changed_report_again_and_asks_by_the_same_rule() {
    let mut calls = Calls::joins_with_something(JOIN_HUB);
    calls.join_report(Ok(plain_review(FIRST_DIGEST)));
    calls.join_apply(FIRST_DIGEST, Err(refusal("join_report_changed", None)));
    let mut changed = join_review_report()["reply"]["result"].clone();
    changed["report_digest"] = json!(SECOND_DIGEST);
    changed["staying"][0]["holder_name"] = json!("Laptop");
    calls.join_report(Ok(changed));
    calls.join_apply(SECOND_DIGEST, Ok(json!({"id_changes":[]})));
    calls.join_status("done", Some(JOIN_HUB), json!([]));
    let run = sample(
        "report-changed",
        calls,
        join(false),
        &[Answer::Choice(JOIN), Answer::Choice(JOIN)],
    )
    .await;
    assert_eq!(run.all("report").len(), 2);
    let questions = run.all("question");
    assert_eq!(questions.len(), 2);
    assert_eq!(
        questions[1]["body"][0],
        "Wren stays behind, because it runs on Laptop."
    );

    let mut calls = Calls::joins_with_something(JOIN_HUB);
    for digest in [FIRST_DIGEST, SECOND_DIGEST] {
        calls.join_report(Ok(plain_review(digest)));
        calls.join_apply(digest, Err(refusal("join_report_changed", None)));
    }
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.outcome()["code"], "report_changed");
}

/// Up to the point where the registry joins an empty computer by itself.
fn empty_computer(yes: bool) -> Calls {
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_nothing();
    if yes {
        // This computer has the smaller fingerprint, so it waits first. The other
        // one has something and never joins.
        for _ in 0..10 {
            calls.inventory(two_hubs());
        }
        calls.join_bus(bus(Some(OLD), "ok"));
        calls.may_choose_unasked(true);
        calls.choose(
            json!({"fingerprint":PEER, "after_pairing":true}),
            Ok(json!({})),
        );
        calls.roster(peer_hub(), "established");
        calls.join_bus(bus(Some(NEW), "ok"));
    } else {
        calls.chosen_and_linked(NEW);
    }
    calls.join_report(Err(refusal("no_join_pending", None)));
    calls.join_records(None);
    calls.join_report(Ok(json!({"state":"none"})));
    calls.join_records(Some(NEW));
    calls
}

#[tokio::test(start_paused = true)]
async fn join_stream_of_an_empty_computer_asks_only_without_yes_if_empty() {
    let run = sample(
        "empty",
        empty_computer(false),
        join(false),
        &[Answer::Choice(JOIN)],
    )
    .await;
    assert_eq!(run.one("before")["empty"], true);
    assert_eq!(run.outcome()["result"], "arrived");

    let run = sample("empty-yes", empty_computer(true), join(true), &[]).await;
    assert_eq!(run.all("question").len(), 0);
    // The pairing was confirmed a moment ago, so nothing else is asked.
    assert_eq!(run.all("prompt").len(), 0);
    assert_eq!(
        run.phases(),
        [
            "waiting_to_be_joined",
            "choosing_hub",
            "connecting",
            "reading_report"
        ]
    );
    assert_eq!(run.outcome()["result"], "arrived");
}

#[tokio::test(start_paused = true)]
async fn join_stream_yes_if_empty_still_asks_a_computer_that_has_something() {
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    let run = play(calls, join(true), &[Answer::Choice(NOT_NOW)]).await;
    assert_eq!(run.outcome()["changed"], false);

    // Something came up after the start that nobody was asked about.
    let mut calls = Calls::default();
    calls.inventory(joined_at(two_hubs(), 2, 1));
    calls.holds_nothing();
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.may_choose_unasked(true);
    calls.choose(
        json!({"fingerprint":PEER, "after_pairing":true}),
        Ok(json!({})),
    );
    calls.join_bus(bus(Some(JOIN_HUB), "ok"));
    calls.join_report(Ok(plain_review(FIRST_DIGEST)));
    let run = play(calls, join(true), &[Answer::Choice(NOT_NOW)]).await;
    assert_eq!(run.one("question")["kind"], "confirm_report");
    assert_eq!(run.outcome()["changed"], true);
}

/// `"empty"` in the report tells the app that nothing of this computer comes
/// into it, so any one of the four lists is enough to say otherwise.
#[test]
fn join_stream_report_is_empty_only_without_any_list() {
    let mut nothing = plain_review(FIRST_DIGEST);
    let members = ["agents", "projects", "workspaces", "staying"];
    for member in members {
        nothing[member] = json!([]);
    }
    assert!(stream::is_empty(&nothing));
    for member in members {
        let mut report = nothing.clone();
        report[member] = json!([{"name":"One"}]);
        assert!(!stream::is_empty(&report), "{member}");
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_yes_if_empty_joins_when_a_retired_fonso_is_all_there_is() {
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds(
        json!([{"agent_id":"a", "name":"Retired", "status":"retired"}]),
        json!([]),
        json!([]),
    );
    calls.permissions(Err(CallFailure::NoReply));
    let run = play(calls, join(true), &[Answer::Choice(NOT_NOW)]).await;
    let before = run.one("before");
    // The registry would show a review for it.
    assert_eq!(before["empty"], false);
    assert_eq!(
        before["items"][0],
        json!({"kind":"fonsos", "count":0, "names":[]})
    );
}

#[tokio::test(start_paused = true)]
async fn join_stream_leaves_out_what_other_modules_do_not_say() {
    let workspaces = || json!([{"workspaceId":"a", "name":"A"}, {"workspaceId":"b", "name":"B"}]);
    let kinds = |run: &Recording| -> Vec<Value> {
        run.one("before")["items"].as_array().unwrap()[3..].to_vec()
    };
    let grants = |status: &str, grants: Value| {
        json!({"modules":[
            {"module":"x", "status":"ok", "grants":grants}, {"module":"y", "status":status, "grants":[]}
        ]})
    };
    let shared = || json!([{"id":"1", "fleet":{}}]);
    for (memories, permissions, expected) in [
        // Zero is left out.
        (
            vec![Ok(json!({"total":0})), Ok(json!({"total":0}))],
            Ok(grants(
                "ok",
                json!([{"id":"1"}, {"id":"2", "fleet":{}, "effect":"deny"}]),
            )),
            vec![],
        ),
        // One workspace without an answer makes the sum unknown.
        (
            vec![Ok(json!({"total":3})), Err(CallFailure::NoReply)],
            Err(CallFailure::NoReply),
            vec![],
        ),
        // A module that keeps no list has nothing to count.
        (
            vec![Ok(json!({"total":0})), Ok(json!({"total":0}))],
            Ok(grants("unsupported", shared())),
            vec![json!({"kind":"permissions", "count":1})],
        ),
        (
            vec![Ok(json!({"total":0})), Ok(json!({"total":2}))],
            Ok(grants("unreachable", shared())),
            vec![
                json!({"kind":"workspace_memories", "count":2, "names":["B"]}),
                json!({"kind":"permissions", "count":null}),
            ],
        ),
    ] {
        let mut calls = Calls::default();
        calls.inventory(two_hubs());
        calls.holds(json!([]), json!([]), workspaces());
        for (workspace, reply) in ["a", "b"].into_iter().zip(memories) {
            calls.memories(workspace, reply);
        }
        calls.permissions(permissions);
        let run = play(calls, join(false), &[Answer::Choice(NOT_NOW)]).await;
        assert_eq!(kinds(&run), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_ends_when_it_cannot_read_what_this_computer_has() {
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.registry("agent.snapshot", json!({"agents":[]}));
    calls.expect(
        "entorhinal",
        "enumerate",
        json!({}),
        Err(CallFailure::NoReply),
    );
    let run = sample("contents-unread", calls, join(true), &[]).await;
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.outcome()["code"], "contents_unread");
    assert_eq!(run.outcome()["changed"], false);
}

#[tokio::test(start_paused = true)]
async fn join_stream_of_two_empty_computers_lets_the_later_one_join() {
    // (own time, other time): whether this computer waits first. Its fingerprint
    // is the smaller one, so without both times it waits.
    for (own, other, waits) in [
        (Some(2), Some(1), false),
        (Some(1), Some(2), true),
        (Some(1), Some(1), true),
        (Some(2), None, true),
        (None, Some(1), true),
        (None, None, true),
    ] {
        let mut devices = two_hubs();
        devices["self"]["account_joined_ms"] = json!(own);
        devices["devices"][0]["account_joined_ms"] = json!(other);
        let mut calls = Calls::default();
        calls.inventory(devices.clone());
        calls.holds_nothing();
        if waits {
            calls.inventory(devices);
            // The other one has chosen this computer: the conflict is gone.
            calls.roster(self_hub(), "established");
        } else {
            calls.join_bus(bus(Some(OLD), "ok"));
            calls.may_choose_unasked(true);
            calls.choose(
                json!({"fingerprint":PEER, "after_pairing":true}),
                Ok(json!({})),
            );
            calls.join_bus(bus(Some(NEW), "ok"));
            calls.join_report(Ok(json!({"state":"none"})));
            calls.join_records(Some(NEW));
        }
        let name = match (own, other) {
            (Some(1), Some(2)) => Some("both-empty-stays"),
            (Some(2), Some(1)) => Some("both-empty-joins"),
            _ => None,
        };
        let run = match name {
            Some(name) => sample(name, calls, join(true), &[]).await,
            None => play(calls, join(true), &[]).await,
        };
        assert_eq!(run.exit_code, 0);
        let expected = if waits { "stays" } else { "done" };
        assert_eq!(run.outcome()["type"], expected, "{own:?} {other:?}");
    }

    // The greater fingerprint joins at once: here the other one is the smaller.
    let smaller = "0".repeat(32);
    let mut devices = two_hubs();
    devices["devices"][0]["fingerprint"] = json!(smaller);
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":smaller});
    let mut calls = Calls::default();
    calls.inventory(devices);
    calls.holds_nothing();
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.may_choose_unasked(true);
    calls.choose(
        json!({"fingerprint":smaller, "after_pairing":true}),
        Err(refusal("fed_target_unavailable", None)),
    );
    let run = play(calls, join(true), &[]).await;
    assert_eq!(run.phases(), ["choosing_hub"]);
    assert_eq!(run.outcome()["changed"], false);
}

/// `ck setup join` starts the join by itself after a pairing, as the app does.
#[tokio::test(start_paused = true)]
async fn join_in_a_terminal_asks_the_system_nothing_on_an_empty_computer() {
    use super::join::{join_target, join_target_after_pairing};
    let arrived =
        "This computer is in sync with Studio. The projects and Fonsos of your other computers are here now.\n";
    let (result, out, err) = empty_computer(true)
        .run(join_target_after_pairing("Studio"), false)
        .await;
    result.unwrap();
    assert_eq!(out, arrived);
    assert_eq!(err, "Waiting for Studio to join this computer…\n");

    // The other new computer was quicker.
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_nothing();
    calls.inventory(two_hubs());
    calls.roster(self_hub(), "established");
    let (result, out, _) = calls.run(join_target_after_pairing("Studio"), false).await;
    result.unwrap();
    assert_eq!(
        out,
        "The other computer joins this one, so this one is the main computer.\n"
    );

    // Without the option, or with something of its own, the system asks.
    for something in [false, true] {
        let mut calls = Calls::default();
        calls.inventory(two_hubs());
        let action = if something {
            calls.holds_something();
            join_target_after_pairing("Studio")
        } else {
            join_target("Studio")
        };
        calls.join_bus(bus(Some(OLD), "ok"));
        calls.choose(json!({"fingerprint":PEER}), Ok(json!({})));
        calls.join_bus(bus(Some(NEW), "ok"));
        calls.join_report(Ok(json!({"state":"none"})));
        calls.join_records(Some(NEW));
        let (result, out, _) = calls.run(action, false).await;
        result.unwrap();
        assert_eq!(out, arrived);
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_steps_back_when_both_computers_chose_each_other() {
    for asks in [false, true] {
        let mut calls = Calls::default();
        calls.inventory(joined_at(two_hubs(), 1, 2));
        calls.holds_nothing();
        for _ in 0..10 {
            calls.inventory(joined_at(two_hubs(), 1, 2));
        }
        calls.join_bus(bus(Some(OLD), "ok"));
        let choices = [json!({"fingerprint":PEER}), json!({"self":true})];
        for (index, choice) in choices.into_iter().enumerate() {
            calls.may_choose_unasked(true);
            let mut unasked = choice.clone();
            unasked["after_pairing"] = json!(true);
            if asks {
                let refused = refusal("fed_hub_confirmation_required", None);
                calls.choose(unasked, Err(refused));
                calls.choose(choice, Ok(json!({})));
            } else {
                calls.choose(unasked, Ok(json!({})));
            }
            if index == 0 {
                calls.inventory(joined_at(roster(peer_hub(), "established"), 1, 2));
                calls.join_bus(bus(Some(OLD), "moving"));
                calls.inventory(joined_at(crossed(), 1, 2));
            }
        }
        let name = if asks {
            "both-empty-crossed-asked"
        } else {
            "both-empty-crossed"
        };
        let run = sample(name, calls, join(true), &[]).await;
        assert_eq!(run.exit_code, 0);
        assert_eq!(run.outcome()["type"], "stays");
        let quiet = [
            "waiting_to_be_joined",
            "choosing_hub",
            "connecting",
            "stepping_back",
        ];
        let asked = [
            "waiting_to_be_joined",
            "choosing_hub",
            "choosing_hub",
            "connecting",
            "stepping_back",
            "stepping_back",
        ];
        assert_eq!(run.phases(), if asks { &asked[..] } else { &quiet[..] });
        assert_eq!(run.all("prompt").len(), if asks { 2 } else { 0 });
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_never_skips_the_question_of_the_system_after_an_ordinary_yes() {
    // Nobody looks for the capability, and `after_pairing` isn't sent.
    let mut calls = Calls::joins_with_something(NEW);
    calls.join_report(Ok(report("done", FIRST_DIGEST, &[])));
    calls.join_status("done", Some(NEW), changes());
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.all("prompt").len(), 1);
    assert_eq!(run.one("report")["empty"], true);

    // A Connected Devices without the capability asks as well.
    let mut calls = Calls::default();
    calls.inventory(joined_at(two_hubs(), 2, 1));
    calls.holds_nothing();
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.may_choose_unasked(false);
    calls.choose(
        json!({"fingerprint":PEER}),
        Err(refusal("fed_operator_confirmation_refused", None)),
    );
    let run = play(calls, join(true), &[]).await;
    assert_eq!(run.all("prompt").len(), 1);
    assert_eq!(run.outcome()["code"], "declined");
}

#[tokio::test(start_paused = true)]
async fn join_stream_waits_for_the_first_word_of_a_computer_that_was_just_paired() {
    // It hasn't said anything yet, which looks like agreement.
    let mut calls = Calls::default();
    calls.roster(self_hub(), "established");
    calls.holds_something();
    calls.roster(self_hub(), "established");
    calls.inventory(two_hubs());
    let run = sample(
        "other-computer-names-its-hub",
        calls,
        join(false),
        &[Answer::Choice(NOT_NOW)],
    )
    .await;
    assert_eq!(run.phases(), ["waiting_for_computer"]);
    assert_eq!(run.outcome()["type"], "not_now");

    // One that can't be reached hasn't agreed to anything.
    let mut calls = Calls::default();
    calls.roster(self_hub(), "away");
    calls.holds_something();
    for _ in 0..9 {
        calls.roster(self_hub(), "away");
    }
    let run = sample("other-computer-silent", calls, join(false), &[]).await;
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.outcome()["code"], "hub_not_named");
    assert_eq!(run.outcome()["changed"], false);
}

#[tokio::test(start_paused = true)]
async fn join_stream_says_when_both_computers_share_a_hub_already() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.holds_something();
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("done", Some(NEW), changes());
    calls.join_records(Some(NEW));
    let run = sample("already-joined", calls, join(false), &[]).await;
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.outcome()["type"], "already_joined");

    // The other computer uses this one.
    let mut calls = Calls::default();
    calls.roster(self_hub(), "established");
    calls.holds_something();
    for _ in 0..9 {
        calls.roster(self_hub(), "established");
    }
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.join_status("none", None, json!([]));
    calls.join_records(Some(OLD));
    let run = play(calls, join(false), &[]).await;
    assert_eq!(run.outcome()["type"], "already_joined");
}

#[tokio::test(start_paused = true)]
async fn join_stream_looks_again_after_the_question() {
    // While the question was open, the other computer chose this one.
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    calls.roster(self_hub(), "established");
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.outcome()["type"], "stays");

    // It chose a third one.
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    let mut devices = two_hubs();
    let third = "d".repeat(32);
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":third});
    calls.inventory(devices);
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.outcome()["code"], "hub_changed");
    assert_eq!(run.outcome()["changed"], false);

    // Another start of the same join was faster.
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_report(Ok(being_applied()));
    calls.join_status("done", Some(NEW), changes());
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.outcome()["type"], "done");
}

#[tokio::test(start_paused = true)]
async fn join_stream_second_start_goes_on_with_the_join_that_is_there() {
    // It is being applied already.
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.holds_something();
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_report(Ok(being_applied()));
    calls.join_status("done", Some(NEW), changes());
    let run = sample("second-start", calls, join(false), &[]).await;
    assert_eq!(run.outcome()["type"], "done");

    // The first start has a question of the system open, once for the hub and
    // once for the join.
    let busy = Some(json!({"reason":"busy"}));
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    calls.inventory(two_hubs());
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.choose(
        json!({"fingerprint":PEER}),
        Err(refusal("fed_operator_confirmation_refused", busy)),
    );
    calls.inventory(two_hubs());
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(JOIN_HUB), "ok"));
    calls.join_status("join_pending", Some(JOIN_HUB), json!([]));
    calls.join_report(Ok(plain_review(FIRST_DIGEST)));
    calls.join_apply(
        FIRST_DIGEST,
        Err(refusal("operator_confirmation_busy", None)),
    );
    calls.join_status("join_pending", Some(JOIN_HUB), json!([]));
    calls.join_status("applying", Some(JOIN_HUB), json!([]));
    calls.join_status("done", Some(JOIN_HUB), changes());
    let run = play(calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.outcome()["type"], "done");
}

#[tokio::test(start_paused = true)]
async fn join_stream_resumes_or_says_that_there_is_nothing_to_resume() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_report(Ok(being_applied()));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_status("done", Some(NEW), changes());
    let run = sample("resume-applying", calls, resume(), &[]).await;
    assert_eq!(run.lines[0]["computer"], "Studio");
    assert_eq!(run.all("question").len(), 0);
    assert_eq!(run.outcome()["type"], "done");

    let mut calls = Calls::default();
    calls.roster(self_hub(), "established");
    calls.join_status("none", None, json!([]));
    let run = sample("nothing-to-join", calls, resume(), &[]).await;
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.lines[0]["computer"], Value::Null);
    assert_eq!(run.outcome()["type"], "nothing_to_join");

    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("done", Some(NEW), changes());
    calls.join_records(Some(NEW));
    let run = play(calls, resume(), &[]).await;
    assert_eq!(run.outcome()["type"], "nothing_to_join");
}

#[tokio::test(start_paused = true)]
async fn join_stream_continues_by_itself_after_the_time_limit() {
    let mut calls = Calls::default();
    calls.roster(peer_hub(), "established");
    calls.join_bus(bus(Some(NEW), "ok"));
    calls.join_status("applying", Some(NEW), json!([]));
    calls.join_report(Ok(being_applied()));
    for _ in 0..450 {
        calls.join_status("applying", Some(NEW), json!([]));
    }
    let run = sample("continues", calls, resume(), &[]).await;
    assert_eq!(run.exit_code, 0);
    assert_eq!(run.outcome()["type"], "continues");
}

#[tokio::test(start_paused = true)]
async fn join_stream_malformed_answers_leave_the_question_open() {
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    let run = sample(
        "bad-answer",
        calls,
        join(false),
        &[Answer::Lines(&[
            "Join",
            r#"{"type":"answer","id":ID,"choice":2}"#,
            r#"{"type":"answer","id":99,"choice":0}"#,
            r#"{"type":"answer","id":ID,"choice":1}"#,
        ])],
    )
    .await;
    let errors = run.all("error");
    assert_eq!(errors.len(), 3);
    assert!(errors.iter().all(|error| error["code"] == "bad_command"));
    assert_eq!(run.outcome()["type"], "not_now");
}

/// A run whose `hub_set` is refused.
fn refused_choice(reply: CallFailure) -> Calls {
    let mut calls = Calls::default();
    calls.inventory(two_hubs());
    calls.holds_something();
    calls.inventory(two_hubs());
    calls.join_bus(bus(Some(OLD), "ok"));
    calls.choose(json!({"fingerprint":PEER}), Err(reply));
    calls
}

#[tokio::test(start_paused = true)]
async fn join_stream_failures_say_whether_anything_changed() {
    let refuse = |code: &str, detail| refused_choice(refusal(code, detail));
    let yes = &[Answer::Choice(JOIN)];
    let run = sample(
        "declined",
        refuse(
            "fed_operator_confirmation_refused",
            Some(json!({"reason":"declined"})),
        ),
        join(false),
        yes,
    )
    .await;
    assert_eq!(run.outcome()["code"], "declined");
    assert_eq!(run.outcome()["changed"], false);
    assert_eq!(run.outcome()["causes"][0]["started"], "no");

    let run = sample(
        "part-not-answering",
        refused_choice(CallFailure::Refused(ErrorBody {
            code: "fed_target_unavailable".into(),
            message: "Fonsos and Projects didn't confirm that it holds Fonso moves back. The main computer is unchanged. Try again.".into(),
            detail: None,
        })),
        join(false),
        yes,
    )
    .await;
    assert_eq!(run.outcome()["code"], "hub_change_refused");
    assert_eq!(run.outcome()["refused_with"], "fed_target_unavailable");
    assert_eq!(run.outcome()["changed"], false);
    assert_eq!(
        run.outcome()["sentence"],
        "Fonsos and Projects didn't confirm that it holds Fonso moves back."
    );
    assert_eq!(
        run.outcome()["next"],
        "The main computer is unchanged. Try again."
    );
    // Connected Devices had inside words for some of these before.
    let run = play(refuse("fed_target_unavailable", None), join(false), yes).await;
    assert_eq!(
        run.outcome()["sentence"],
        "A part of CortexKit on this computer didn't answer."
    );

    // Nobody knows what became of it.
    let run = play(refused_choice(CallFailure::NoReply), join(false), yes).await;
    assert_eq!(run.outcome()["code"], "hub_change_unconfirmed");
    assert_eq!(run.outcome()["changed"], true);
    assert_eq!(run.outcome()["causes"][0]["started"], "unknown");

    let mut calls = Calls::joins_with_something(JOIN_HUB);
    calls.join_report(Err(refusal("pending_writes", Some(json!({"count":2})))));
    let run = sample("pending-changes", calls, join(false), yes).await;
    let failed = run.outcome();
    assert_eq!(failed["code"], "pending_writes");
    assert_eq!(failed["changed"], true);
    assert_eq!(failed["causes"][0]["values"]["count"], 2);
    assert_eq!(failed["causes"][0]["started"], "yes");
    assert_eq!(
        failed["next"],
        "Make this computer its own main computer again, wait a moment, then join once more."
    );

    let mut calls = Calls::joins_with_something(JOIN_HUB);
    calls.join_report(Ok(plain_review(FIRST_DIGEST)));
    calls.join_apply(FIRST_DIGEST, Err(refusal("operator_declined", None)));
    let run = sample("declined-join", calls, join(false), yes).await;
    assert_eq!(run.outcome()["code"], "declined");
    assert_eq!(run.outcome()["changed"], true);

    let mut calls = Calls::joins_with_something(JOIN_HUB);
    for _ in 0..90 {
        calls.join_report(Err(refusal("join_keys_pending", None)));
    }
    let run = sample("no-report-in-time", calls, join(false), yes).await;
    assert_eq!(run.exit_code, 1);
    assert_eq!(run.outcome()["code"], "report_timeout");
}

#[tokio::test(start_paused = true)]
async fn join_stream_keeps_foreign_causes_and_their_owners() {
    let yes = &[Answer::Choice(JOIN)];
    let verify =
        json!({"code":"verify_wrong_password","group":"sign_in","module":"subc","future":true});
    let detail = json!({"reason":"declined","causes":[{"code":"!","group":"wait"}, verify]});
    let run = play(
        refused_choice(refusal("fed_operator_confirmation_refused", Some(detail))),
        join(false),
        yes,
    )
    .await;
    assert_eq!(
        run.outcome()["causes"],
        json!([
            {"code":"declined","group":"permission","module":"ck","started":"no"}, verify
        ])
    );

    let part = json!({"code":"part_not_installed","group":"not_found","values":{"module":{"id":"callosum"}}});
    let error = ErrorBody {
        code: "module_unavailable".into(),
        message: "unavailable".into(),
        detail: Some(json!({"causes":[part]})),
    };
    let run = play(
        refused_choice(CallFailure::RouteRefused(Some(error))),
        join(false),
        yes,
    )
    .await;
    assert_eq!(run.outcome()["causes"][0]["code"], "devices_unavailable");
    assert_eq!(run.outcome()["causes"][1]["module"], "subc");

    for apply in [false, true] {
        let detail = json!({"causes":[{"code":"another_code","group":"input","future":true}]});
        let refused = refusal("join_agent_conflict", Some(detail));
        let mut calls = Calls::joins_with_something(JOIN_HUB);
        if apply {
            calls.join_report(Ok(plain_review(FIRST_DIGEST)));
            calls.join_apply(FIRST_DIGEST, Err(refused));
        } else {
            calls.join_report(Err(refused));
        }
        let run = play(calls, join(false), yes).await;
        assert_eq!(run.outcome()["code"], "join_agent_conflict");
        assert_eq!(
            run.outcome()["causes"],
            json!([{
                "code":"another_code", "group":"input", "module":"entorhinal", "future":true
            }])
        );
    }
}

#[tokio::test(start_paused = true)]
async fn join_stream_ends_at_once_when_the_shared_lists_were_changed_separately() {
    let mut calls = Calls::joins_with_something(NEW);
    for _ in 0..3 {
        calls.join_report(Err(refusal("no_join_pending", None)));
        calls.join_registry(Some(OLD), "fenced");
    }
    let run = sample("lists-parted", calls, join(false), &[Answer::Choice(JOIN)]).await;
    assert_eq!(run.exit_code, 1);
    let failed = run.outcome();
    assert_eq!(failed["code"], "lists_parted");
    // The old service can't do this now, but a newer one lets the person try again.
    assert_eq!(failed["retry"], true);
    assert_eq!(
        failed["next"],
        "Update CortexKit as soon as there's a new version, then try again."
    );
    assert_eq!(failed["changed"], true);
}

/// Connected Devices explains refusals that this version of `ck` has no words for.
#[tokio::test(start_paused = true)]
async fn join_stream_passes_on_what_connected_devices_says() {
    let yes = &[Answer::Choice(JOIN)];
    for (code, message, sentence, next) in [
        (
            "join_archived_agents_present",
            "Restore the archived Fonsos on this computer before joining another group.",
            "Restore the archived Fonsos on this computer before joining another group.",
            "Then try again.",
        ),
        (
            "hub_leave_pending",
            "The cancellation has not finished. Try again later.",
            "The cancellation has not finished.",
            "Try again later.",
        ),
        (
            "silent_refusal",
            " ",
            "Connected Devices didn't let this computer use the other main computer.",
            "Check that CortexKit is up to date on all your computers, then try again.",
        ),
    ] {
        let run = play(refused_choice(said(code, message)), join(false), yes).await;
        let failed = run.outcome();
        assert_eq!(failed["code"], "hub_change_refused");
        assert_eq!(failed["refused_with"], code);
        assert_eq!(failed["sentence"], sentence);
        assert_eq!(failed["next"], next);
        assert_eq!(failed["changed"], false);
    }
}

/// [`play`] checks every text for commands and module names, so each refusal has
/// to come up once.
#[tokio::test(start_paused = true)]
async fn join_stream_texts_never_send_the_person_to_a_terminal() {
    let yes = &[Answer::Choice(JOIN)];
    let reasons = [
        "setup_required",
        "operator_prompt_setup_required",
        "account_without_password",
        "timed_out",
        "timeout",
        "connection_lost",
        "unavailable",
        "no_presence",
        "no_polkit",
        "root_user",
        "app_only",
    ];
    for reason in reasons {
        let code = "fed_operator_confirmation_refused";
        let calls = refused_choice(refusal(code, Some(json!({"reason":reason}))));
        let run = play(calls, join(false), yes).await;
        assert_ne!(run.outcome()["code"], "declined", "{reason}");
    }
    for code in [
        "fed_operator_confirmation_backoff",
        "fed_operator_app_only",
        "fed_bad_request",
        "fed_not_ready",
        "fed_not_authorized",
        "fed_not_paired",
        "some_future_refusal",
    ] {
        let detail = Some(json!({"retry_after_ms":1500}));
        let run = play(refused_choice(refusal(code, detail)), join(false), yes).await;
        assert_eq!(run.outcome()["type"], "failed", "{code}");
    }
    let run = play(
        refused_choice(CallFailure::RouteRefused(None)),
        join(false),
        yes,
    )
    .await;
    assert_eq!(run.outcome()["changed"], false);

    for code in [
        "join_residence_unknown",
        "join_agent_retired_in_fleet",
        "join_archived_agents_present",
        "join_agent_archived_in_fleet",
        "join_agent_conflict",
        "join_agent_held_in_fleet",
        "join_agent_name_unavailable",
        "join_record_refused",
        "join_hub_replaced",
        "join_not_cancellable",
        "join_member_removed",
        "hub_unavailable",
        "some_future_refusal",
    ] {
        let mut calls = Calls::joins_with_something(JOIN_HUB);
        calls.join_report(Err(refusal(code, None)));
        let run = play(calls, join(false), yes).await;
        if code != "some_future_refusal" {
            assert_eq!(run.outcome()["code"], code);
        }
    }
    // The module leaves the reason out; this computer knows it.
    let here = subc_control::operator_prompt::OperatorPrompt::password_missing("pat");
    super::super::super::ck_terminal_confirm::MISSING_HERE.set(Some(here));
    for (code, detail) in [
        ("no_join_pending", None),
        ("operator_presence_unavailable", None),
        (
            "operator_presence_unavailable",
            Some(json!({"reason":"app_only"})),
        ),
        ("pending_writes", None),
        ("some_future_refusal", None),
    ] {
        let mut calls = Calls::joins_with_something(JOIN_HUB);
        calls.join_report(Ok(plain_review(FIRST_DIGEST)));
        calls.join_apply(FIRST_DIGEST, Err(refusal(code, detail)));
        let run = play(calls, join(false), yes).await;
        assert_eq!(run.outcome()["type"], "failed", "{code}");
    }

    let mut calls = Calls::joins_with_something(JOIN_HUB);
    calls.join_report(Ok(report("review", FIRST_DIGEST, &[])));
    let run = play(calls, join(false), yes).await;
    assert_eq!(run.outcome()["code"], "report_of_another_hub");

    for (roster, code) in [
        (Err(CallFailure::NoReply), "devices_unavailable"),
        (
            Ok(json!({"self":{"fingerprint":LOCAL}, "hub":null, "devices":[]})),
            "not_paired",
        ),
    ] {
        let mut calls = Calls::default();
        let answered = roster.is_ok();
        calls.expect("callosum", "callosum.devices_read", json!({}), roster);
        if answered {
            calls.holds_nothing();
        }
        let run = play(calls, join(false), &[]).await;
        assert_eq!(run.outcome()["code"], code);
    }
    let mut devices = two_hubs();
    devices["devices"][0]["hub_conflict"] = json!({"their_hub_fingerprint":"d".repeat(32)});
    let mut calls = Calls::default();
    calls.inventory(devices);
    calls.holds_nothing();
    let run = play(calls, join(false), &[]).await;
    assert_eq!(run.outcome()["code"], "pair_with_hub");

    for refusal in [
        super::super::refusal::bad_args(),
        super::super::refusal::ckni(),
        super::super::refusal::not_installed(),
        super::super::refusal::service_not_running(),
        super::super::refusal::several_computers(),
        super::super::refusal::hub_unknown("Studio"),
        super::super::refusal::old_hub_unknown(),
        super::super::refusal::still_connecting("Studio"),
        super::super::refusal::status_unread(),
        super::super::refusal::report_unreadable(),
        super::super::refusal::join_unconfirmed(),
    ] {
        for text in [&refusal.sentence, &refusal.next] {
            assert_eq!(problem(text), None, "{text}");
        }
    }
}

#[test]
fn join_stream_names_other_computers_as_they_are_called() {
    // A terminal gets everything escaped that isn't ASCII, JSON doesn't need it.
    let mut devices = two_hubs();
    devices["devices"][0]["name"] = json!("Büro");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let mut calls = Calls::default();
    calls.inventory(devices);
    calls.holds_nothing();
    let request = Request {
        computer: Some(PEER.into()),
        yes_if_empty: false,
    };
    let run = runtime.block_on(play(calls, request, &[Answer::Null]));
    assert_eq!(run.lines[0]["computer"], "Büro");
    assert_eq!(run.one("question")["title"], "Join Büro?");
}

#[test]
fn join_stream_takes_only_its_own_arguments() {
    let parse = |tail: &[&str]| stream::parse(&tail.iter().map(OsString::from).collect::<Vec<_>>());
    assert_eq!(parse(&["Studio", "--stream"]), Some(join(false)));
    assert_eq!(
        parse(&["--stream", "--yes-if-empty", "Studio"]),
        Some(join(true))
    );
    assert_eq!(parse(&["--stream", "--resume"]), Some(resume()));
    for wrong in [
        &["--stream"][..],
        &["Studio"],
        &["Studio", "--stream", "--resume"],
        &["Studio", "--stream", "--json"],
        &["Studio", "--stream", "--cancel"],
        &["Studio", "--stream", "--stream"],
        &["Studio", "Laptop", "--stream"],
        &["--stream", ""],
    ] {
        assert_eq!(parse(wrong), None, "{wrong:?}");
    }
}

#[test]
fn join_stream_stop_says_whether_the_hub_was_changed() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let out = Out {
        captured: Arc::clone(&captured),
        answers: VecDeque::new(),
        input: None,
        line: Vec::new(),
        stop_on_phase: None,
    };
    let stream =
        SetupStream::for_command(out, "ck.hub.join.event/v1", json!({"computer":"Studio"}));
    stream.start(None);
    stream.set_stop_fields(json!({"changed":false}));
    let mut exits = 0;
    stream.interrupt(|| exits += 1);
    stream.interrupt(|| exits += 1);
    assert_eq!(exits, 1);
    let bytes = captured.lock().unwrap().clone();
    let lines: Vec<Value> = String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["computer"], "Studio");
    assert_eq!(
        (&lines[1]["type"], &lines[1]["changed"]),
        (&json!("stopping"), &json!(false))
    );
    assert_eq!(
        (&lines[2]["type"], &lines[2]["exit_code"]),
        (&json!("end"), &json!(130))
    );
}
