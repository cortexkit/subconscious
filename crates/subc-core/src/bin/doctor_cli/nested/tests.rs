use std::time::Instant;

use cortexkit_test_support::ScratchDir;
use serde_json::json;
use subc_presence::{Outcome, Withdraw};

use super::super::presence::{self, Confirmation};
use super::*;

pub(super) fn fixture_name(name: &str) -> String {
    let (_, module) = module_path!().split_once("::").unwrap();
    format!("{module}::{name}")
}

const LIMIT: Duration = Duration::from_secs(5);

fn temp() -> (ScratchDir, PathBuf, Broker) {
    let scratch = ScratchDir::new("doctor-nested");
    // Use the production owner-only session creation path, without opening
    // the installed rescue profile in a test.
    let path = fs::canonicalize(scratch.path()).unwrap().join("talk");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    }
    #[cfg(windows)]
    subc_os::create_private_directory_exclusive(&path).unwrap();
    let mut broker = Broker::new(TalkFiles::open(&path).unwrap(), Some(42)).unwrap();
    broker.worker_fixture = true;
    broker.resume();
    (scratch, path, broker)
}

fn request(broker: &Broker) -> Request {
    Request {
        token: broker.token().into(),
        argv: vec![
            "ck".into(),
            "doctor".into(),
            "--fix".into(),
            "--json".into(),
            "--stream".into(),
            "--only".into(),
            format!("vault/fixture@sha256:{}", "1".repeat(64)),
        ],
    }
}

fn records(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
}

fn until(mut ready: impl FnMut() -> bool) {
    let timeout = Instant::now() + LIMIT;
    while !ready() {
        assert!(Instant::now() < timeout, "nested fix fixture timed out");
        thread::sleep(POLL);
    }
}

struct RecordWithdrawal(PathBuf);

impl Withdraw for RecordWithdrawal {
    fn withdraw(&self) {
        fs::write(&self.0, b"").unwrap();
    }
}

#[test]
fn worker_subprocess() {
    let Some(worker) = Worker::open().unwrap() else {
        return;
    };
    let files = TalkFiles::open(worker.files.path()).unwrap();
    assert_eq!(env::var(TALK_WINDOW_ENV).unwrap(), "42");
    let withdraw = worker.withdraw_path();
    let mut out = Events::new(files.file(RELAY, true).unwrap());
    out.mirror_to(Some(worker));
    out.emit("start", json!({"mode":"fix"})).unwrap();
    out.emit("plan", json!({"fixes":[{"key":"vault/fixture","owner":"vault","class":"safe","steps":["Reset the fixture state."],"needs_stop":false}]})).unwrap();
    out.emit(
        "confirm_wait",
        json!({"prompt":"Apply CortexKit doctor fixes: vault/fixture?"}),
    )
    .unwrap();
    let (release, block) = std::sync::mpsc::channel::<()>();
    let confirmation = presence::wait(None::<io::Empty>, Some(&withdraw), move |publish| {
        publish(std::sync::Arc::new(RecordWithdrawal(
            files.path().join("prompt-withdrawn"),
        )));
        files.create("prompt-raised").unwrap();
        let timeout = Instant::now() + LIMIT;
        loop {
            if files.path().join("approve").is_file() {
                return Outcome::Approved;
            }
            if Instant::now() >= timeout || block.try_recv().is_ok() {
                return Outcome::ProviderError;
            }
            thread::sleep(POLL);
        }
    });
    let _ = release.send(());
    out.emit("confirm_result", json!({"outcome":confirmation}))
        .unwrap();
    if confirmation == Confirmation::Approved {
        until(|| withdraw.with_file_name("release-fix").is_file());
        out.emit("fix_started", json!({"key":"vault/fixture"}))
            .unwrap();
        out.emit(
            "fix_result",
            json!({"key":"vault/fixture","outcome":"fixed","sentence":"Fixed."}),
        )
        .unwrap();
        #[cfg(feature = "test-support")]
        {
            use super::super::stream::vectors::{after, observation};
            use subc_core::doctor::Severity;

            let remaining = observation("index.stale", Severity::Warning, "The index is stale.");
            assert!(after(&mut out, vec![remaining]).unwrap());
        }
    }
    out.emit(
        "end",
        json!({"exit_code": if confirmation == Confirmation::Approved { 0 } else { 2 }}),
    )
    .unwrap();
    // The fixture uses the same process exit contract as ck, including exit 2
    // on withdrawal. Drop the mirrored worker so its lock has been released.
    drop(out);
    std::process::exit(if confirmation == Confirmation::Approved {
        0
    } else {
        2
    });
}

#[test]
fn doctor_nested_fix_refuses_wrong_token_and_argv_before_starting_a_worker() {
    for wrong_token in [true, false] {
        // A fresh talk per case: the request lock is a whole-file lock, and a
        // process another test forks in this binary holds a copy of the first
        // case's lock until it execs, so reusing the talk can see it as busy.
        let (_scratch, path, mut broker) = temp();
        let mut request = request(&broker);
        if wrong_token {
            request.token = "wrong token".into();
        } else {
            request.argv.push("--force".into());
        }
        let relay = Relay::submit(TalkFiles::open(&path).unwrap(), &request).unwrap();
        let mut talk = Vec::new();
        broker
            .poll(&mut Events::new(&mut talk), |_| None, str::to_owned)
            .unwrap();
        assert!(!broker.running());
        assert!(!path.join("prompt-raised").exists());
        assert!(talk.is_empty());
        let mut child = Vec::new();
        assert_eq!(relay.stream(&mut child).unwrap(), 2);
        assert_eq!(
            records(&child)
                .map(|r| r["type"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            ["start", "error", "end"]
        );
    }
}

#[test]
fn doctor_nested_fix_withdraws_waiting_prompt_on_stop_or_close() {
    for close in [false, true] {
        let (_scratch, path, mut broker) = temp();
        let request = request(&broker);
        let relay = Relay::submit(TalkFiles::open(&path).unwrap(), &request).unwrap();
        let mut out = Events::new(Vec::new());
        broker.poll(&mut out, |_| None, str::to_owned).unwrap();
        until(|| path.join("prompt-raised").is_file());
        drop(relay); // Pi may kill its shell as soon as abort is sent.
        assert!(
            matches!(Relay::submit(TalkFiles::open(&path).unwrap(), &request), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        if close {
            broker.close()
        } else {
            broker.pause()
        }
        .unwrap();
        assert!(path.join(WITHDRAW).is_file());
        until(|| {
            broker.poll(&mut out, |_| None, str::to_owned).unwrap();
            !broker.running()
        });
        assert!(
            path.join("prompt-withdrawn").is_file(),
            "the presence handle must be withdrawn"
        );
        let results: Vec<_> = records(&fs::read(path.join(RELAY)).unwrap()).collect();
        assert_eq!(results[3]["outcome"], "cancelled");
        assert_eq!(results[4]["type"], "end");
        assert_eq!(results[4]["exit_code"], 2);
        assert!(!path.join("release-fix").exists());
        if close {
            assert!(Relay::submit(TalkFiles::open(&path).unwrap(), &request).is_err());
        }
    }
}

const PI_FIXTURE: &str = "CK_NESTED_TEST_PI";

#[test]
fn pi_subprocess() {
    let Some(path) = env::var_os(PI_FIXTURE) else {
        return;
    };
    let files = TalkFiles::open(Path::new(&path)).unwrap();
    let request = Request {
        token: env::var(TALK_TOKEN_ENV).unwrap(),
        argv: vec![
            "ck",
            "doctor",
            "--fix",
            "--json",
            "--stream",
            "--only",
            &format!("vault/fixture@sha256:{}", "1".repeat(64)),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    };
    let relay = Relay::submit(files, &request).unwrap();
    relay.stream(io::sink()).unwrap();
}

fn kill_pi(pi: &mut Child) {
    #[cfg(unix)]
    rustix::process::kill_process_group(
        rustix::process::Pid::from_raw(i32::try_from(pi.id()).unwrap()).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    #[cfg(windows)]
    assert!(Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pi.id().to_string()])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!pi.wait().unwrap().success());
}

#[test]
fn doctor_nested_fix_finishes_and_forwards_after_pi_tree_is_killed() {
    let (_scratch, path, mut broker) = temp();
    let request = request(&broker);
    let argv = request.command();
    let mut pi = Command::new(&broker.exe);
    pi.args(["--exact", &fixture_name("pi_subprocess")])
        .env(PI_FIXTURE, &path)
        .env(TALK_TOKEN_ENV, broker.token())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    isolate(&mut pi);
    let mut pi = pi.spawn().unwrap();
    let mut bytes = Vec::new();
    {
        let mut out = Events::new(&mut bytes);
        out.emit("start", json!({"mode":"agent"})).unwrap();
        until(|| path.join(REQUEST).is_file());
        let command_id = |command: &str| (command == argv).then(|| "call-1".into());
        broker.poll(&mut out, command_id, str::to_owned).unwrap();
        until(|| path.join("prompt-raised").is_file());
        broker.files.create("approve").unwrap();
        until(|| {
            fs::read_to_string(path.join(RELAY))
                .unwrap()
                .lines()
                .any(|line| {
                    serde_json::from_str::<Value>(line)
                        .is_ok_and(|event| event["outcome"] == "approved")
                })
        });
        broker.poll(&mut out, command_id, str::to_owned).unwrap();
        kill_pi(&mut pi);
        broker.close().unwrap();
        assert!(broker
            .active
            .as_mut()
            .unwrap()
            .child
            .try_wait()
            .unwrap()
            .is_none());
        broker.files.create("release-fix").unwrap();
        until(|| {
            broker.poll(&mut out, |_| None, str::to_owned).unwrap();
            !broker.running()
        });
        out.emit("end", json!({"exit_code":0})).unwrap();
    }
    assert!(!path.join("prompt-withdrawn").exists());
    let frames: Vec<_> = records(&bytes).collect();
    assert_eq!(
        frames
            .iter()
            .enumerate()
            .map(|(i, event)| (event["seq"].as_u64().unwrap(), i as u64 + 1))
            .filter(|(actual, expected)| actual != expected)
            .count(),
        0
    );
    assert_eq!(frames[1]["type"], "plan");
    assert_eq!(frames[1]["command_id"], "call-1");
    assert_eq!(frames[3]["outcome"], "approved");
    assert_eq!(frames[3]["command_id"], "call-1");
    assert_eq!(frames[5]["type"], "fix_result");
    assert_eq!(frames[5]["outcome"], "fixed");
    assert_eq!(frames[5].get("command_id"), Some(&Value::Null));
    #[cfg(feature = "test-support")]
    {
        assert_eq!(frames[6]["type"], "group_start");
        for frame in &frames[6..frames.len() - 1] {
            assert_eq!(frame["phase"], "after");
            assert_eq!(frame.get("command_id"), Some(&Value::Null));
        }
    }
    assert_eq!(frames.last().unwrap()["type"], "end");
    let child: Vec<_> = records(&fs::read(path.join(RELAY)).unwrap()).collect();
    assert_eq!(child.last().unwrap()["exit_code"], 0);
}

#[test]
fn doctor_nested_fix_ignores_invalid_and_incomplete_forwarding_records() {
    let (_scratch, path, broker) = temp();
    let mut input = broker.files.file(TALK_EVENTS_FILE, true).unwrap();
    let mut tail = Tail::new(broker.files.file(TALK_EVENTS_FILE, false).unwrap());
    let mut bytes = Vec::new();
    let mut out = Events::new(&mut bytes);
    let event = |argv: &str, kind: &str| json!({"argv":argv,"event":{"schema":"ck.doctor.event/v1","seq":42,"type":kind,"key":"vault/fixture","outcome":"fixed","sentence":"hidden token"}});
    writeln!(input, "not JSON").unwrap();
    writeln!(input, "{}", event("command", "confirm_wait")).unwrap();
    writeln!(input, "{}", event("other command", "plan")).unwrap();
    writeln!(input, "{}", event("command", "end")).unwrap();
    let line = event("command", "fix_result").to_string();
    write!(input, "{}", &line[..line.len() - 1]).unwrap();
    tail.forward(
        &mut out,
        "command",
        |_| panic!("invalid record matched"),
        str::to_owned,
    )
    .unwrap();
    assert_eq!(tail.pending.len(), line.len() - 1);
    writeln!(input, "}}\n{{").unwrap();
    tail.forward(
        &mut out,
        "command",
        |_| None,
        |text| text.replace("hidden token", "[redacted]"),
    )
    .unwrap();
    let frames: Vec<_> = records(&bytes).collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "fix_result");
    assert_eq!(frames[0]["seq"], 1);
    assert_eq!(frames[0]["sentence"], "[redacted]");
    assert_eq!(frames[0].get("command_id"), Some(&Value::Null));
    assert!(path.join(TALK_EVENTS_FILE).is_file());
}

fn check_after_events() -> [(&'static str, Value); 4] {
    [
        (
            "group_start",
            json!({"group":"module:vault","phase":"after"}),
        ),
        (
            "finding",
            json!({
                "group":"module:vault", "phase":"after",
                "finding":{
                    "key":"vault/fixture", "id":"fixture", "owner":"vault", "section":"attention",
                    "severity":"warning", "sentence":"Try again with hidden token.",
                    "next":[{"label":"Inspect fixture","command":"ck module status vault"}],
                    "fix":{"class":"safe", "needs_stop":false, "steps":["Reset the fixture."],
                           "digest":format!("sha256:{}", "1".repeat(64))},
                    "explains_from":false
                }
            }),
        ),
        (
            "summary",
            json!({"group":"module:vault","phase":"after","sentence":"One check needs attention."}),
        ),
        (
            "group_end",
            json!({"group":"module:vault","phase":"after","outcome":"checked"}),
        ),
    ]
}

#[test]
fn doctor_nested_fix_forwards_check_after_with_redaction_and_size_limit() {
    let (_scratch, path, broker) = temp();
    let worker = Worker {
        _lock: broker.files.file(RUN_LOCK, true).unwrap(),
        files: TalkFiles::open(&path).unwrap(),
        event_file: broker.files.file(TALK_EVENTS_FILE, true).unwrap(),
        argv: "command".into(),
    };
    let mut tail = Tail::new(broker.files.file(TALK_EVENTS_FILE, false).unwrap());
    let mut child = Events::new(io::sink());
    child.mirror_to(Some(worker));
    child.emit("start", json!({"mode":"fix"})).unwrap();
    let expected = check_after_events();
    for (kind, fields) in &expected {
        if *kind == "finding" {
            let mut oversized = fields.clone();
            oversized["finding"]["sentence"] = json!("x".repeat(EVENT_LIMIT));
            child.emit(kind, oversized).unwrap();
        }
        child.emit(kind, fields).unwrap();
    }
    let mut bytes = Vec::new();
    tail.forward(
        &mut Events::new(&mut bytes),
        "command",
        |_| Some("repair-1".into()),
        |text| text.replace("hidden token", "[redacted]"),
    )
    .unwrap();

    let frames: Vec<_> = records(&bytes).collect();
    assert_eq!(
        frames.len(),
        expected.len(),
        "wrong number of forwarded frames"
    );
    for (index, (frame, (kind, mut fields))) in frames.iter().zip(expected).enumerate() {
        if kind == "finding" {
            fields["finding"]["sentence"] = json!("Try again with [redacted].");
        }
        fields["type"] = json!(kind);
        fields["schema"] = json!("ck.doctor.event/v1");
        fields["seq"] = json!(index + 1);
        fields["command_id"] = json!("repair-1");
        assert_eq!(frame, &fields);
    }
}

#[test]
fn doctor_nested_fix_forwards_progress_with_the_command_id() {
    let (_scratch, path, broker) = temp();
    let mut child = Events::new(io::sink());
    child.mirror_to(Some(Worker {
        _lock: broker.files.file(RUN_LOCK, true).unwrap(),
        files: TalkFiles::open(&path).unwrap(),
        event_file: broker.files.file(TALK_EVENTS_FILE, true).unwrap(),
        argv: "command".into(),
    }));
    let mut tail = Tail::new(broker.files.file(TALK_EVENTS_FILE, false).unwrap());
    let key = "vault/fixture";
    child.emit("fix_started", json!({"key":key})).unwrap();
    let step = json!({"key":key,"sentence":"Checking the chats.","done":3,"of":5});
    child.emit("fix_progress", &step).unwrap();
    child
        .emit(
            "fix_result",
            json!({"key":key,"outcome":"fixed","sentence":"Fix applied."}),
        )
        .unwrap();

    let mut bytes = Vec::new();
    tail.forward(
        &mut Events::new(&mut bytes),
        "command",
        |_| Some("repair-1".into()),
        str::to_owned,
    )
    .unwrap();
    let frames: Vec<_> = records(&bytes).collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["type"], "fix_started");
    assert_eq!(
        frames[1],
        json!({"schema":"ck.doctor.event/v1","seq":2,"type":"fix_progress",
        "key":key,"sentence":"Checking the chats.","done":3,"of":5,"command_id":"repair-1"})
    );
    assert_eq!(frames[2]["type"], "fix_result");
}

#[test]
fn doctor_nested_fix_rejects_invalid_check_after_records() {
    let dropped = |kind: &str, mut event: Value| {
        event["schema"] = json!("ck.doctor.event/v1");
        event["seq"] = json!(1);
        event["type"] = json!(kind);
        let bytes = serde_json::to_vec(&json!({"argv":"command","event":event})).unwrap();
        assert!(
            display_line(&bytes, "command", |_| None, str::to_owned).is_none(),
            "accepted invalid {kind}: {event}"
        );
    };

    for (kind, fields) in check_after_events() {
        let mut invalid = fields.clone();
        invalid.as_object_mut().unwrap().remove("phase");
        dropped(kind, invalid.clone());
        invalid["phase"] = json!("before");
        dropped(kind, invalid);

        let mut invalid = fields.clone();
        let key = match kind {
            "finding" => "finding",
            "summary" => "sentence",
            "group_end" => "outcome",
            _ => "group",
        };
        invalid[key] = json!(2);
        dropped(kind, invalid);

        if kind == "finding" {
            for key in fields["finding"].as_object().unwrap().keys() {
                let mut incomplete = fields.clone();
                incomplete["finding"].as_object_mut().unwrap().remove(key);
                dropped(kind, incomplete);
            }
            let mut invalid = fields.clone();
            invalid["finding"]["next"] = json!([{"label":"Inspect", "command":false}]);
            dropped(kind, invalid);
            let mut invalid = fields;
            invalid["finding"]["fix"] =
                json!({"class":"safe", "needs_stop":false, "steps":[0], "digest":"sha256:fixture"});
            dropped(kind, invalid);
        }
    }
}

#[test]
fn legacy_subprocess() {
    if env::var_os(TALK_EVENTS_ENV).is_none() {
        return;
    }
    let argv = ["ck", "doctor", "--fix"].map(OsString::from);
    std::process::exit(invocation::route(&argv, None).unwrap_or(99));
}

#[test]
fn doctor_nested_fix_refuses_legacy_fix_with_exit_two() {
    let (_scratch, path, broker) = temp();
    let output = Command::new(&broker.exe)
        .args(["--exact", &fixture_name("legacy_subprocess"), "--nocapture"])
        .env(TALK_EVENTS_ENV, path.join(TALK_EVENTS_FILE))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains(FORM));
}
