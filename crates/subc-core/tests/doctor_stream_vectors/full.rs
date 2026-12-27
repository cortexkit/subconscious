use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Stdio},
    sync::mpsc::{self, Receiver},
};

const MODULE: &str = "paper-archive";
const TITLE: &str = "Paper Archive";
const ARGS: &[&str] = &["doctor", "--full", "--json", "--stream", "--module", MODULE];

struct Stream {
    child: Child,
    lines: Receiver<Vec<u8>>,
    bytes: Vec<u8>,
}

impl Stream {
    fn open(rig: &Rig, answer: &str) -> Self {
        let mut child = rig
            .command(ARGS)
            .arg("--evidence")
            .args(["--parent-window", "42"])
            .env("CK_TEST_DOCTOR_FULL_PRESENCE", answer)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (send, lines) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                if reader.read_until(b'\n', &mut line).unwrap() == 0 || send.send(line).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            lines,
            bytes: Vec::new(),
        }
    }

    fn next(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(LIMIT)
            .unwrap_or_else(|error| panic!("{error}: {}", text(&self.bytes)));
        self.bytes.extend_from_slice(&line);
        serde_json::from_slice(&line).unwrap()
    }

    fn until_type(&mut self, kind: &str) {
        while self.next()["type"] != kind {}
    }

    fn finish(mut self, code: i32) -> (Vec<u8>, Vec<Value>) {
        self.until_type("end");
        assert!(
            matches!(
                self.lines.recv_timeout(LIMIT),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            "stdout did not close immediately after end"
        );
        assert_eq!(self.child.wait().unwrap().code(), Some(code));
        let frames = doctor_stream_frames(&self.bytes);
        assert_eq!(frames.last().unwrap()["exit_code"], code);
        (std::mem::take(&mut self.bytes), frames)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.child.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn assert_order(frames: &[Value], expected: &[&str]) {
    let order: Vec<_> = frames
        .iter()
        .map(|row| match row["type"].as_str().unwrap() {
            "phase" => row["phase"].as_str().unwrap(),
            kind => kind,
        })
        .collect();
    assert_eq!(order, expected, "{frames:#?}");
    assert_eq!(
        frames[0],
        json!({"schema":"ck.doctor.event/v1","seq":1,"type":"start", "mode":"full", "module":MODULE,"title":TITLE,"limit_ms":1_800_000})
    );
    for row in frames.iter().filter(|row| row.get("group").is_some()) {
        assert_eq!(row["group"], format!("module:{MODULE}"));
    }
}

fn sample(name: &str, bytes: &[u8], code: i32) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-doctor-stream-v1/full");
    let status = format!("{code}\n");
    for (ext, expected) in [("stdout.jsonl", bytes), ("exit", status.as_bytes())] {
        let path = dir.join(format!("{name}.{ext}"));
        if std::env::var_os("UPDATE_GOLDEN").is_some_and(|update| update == "1") {
            fs::write(&path, expected).unwrap();
        } else {
            assert_eq!(fs::read(&path).unwrap(), expected, "{}", path.display());
        }
    }
}

fn stopped_rig(retry: &str, reply: StartReply) -> (Rig, PathBuf, WireDaemon) {
    let mut rig = Rig::new();
    let path = rig.program(
        MODULE,
        json!({
            "full":"findings", "finding":"store.in_use", "severity":"error",
            "full_retry":retry, "full_retry_finding":"store.damaged",
        }),
    );
    let daemon = WireDaemon::start_named(
        &rig,
        Some(supervisor_row(MODULE, "running", true)),
        reply,
        Some(TITLE),
    );
    (rig, path, daemon)
}

#[test]
fn doctor_full_stream_checks_only_the_named_module() {
    let mut rig = Rig::new();
    let other = rig.program("other", json!({"full":"findings", "severity":"error"}));
    let target = rig.program(
        MODULE,
        json!({"full":"findings", "severity":"info", "finding":"store.ready", "wait_stage":"full"}),
    );
    let daemon = WireDaemon::start_named(
        &rig,
        Some(supervisor_row(MODULE, "running", true)),
        StartReply::Ack,
        Some(TITLE),
    );
    let mut stream = Stream::open(&rig, "decline");
    stream.until_type("phase");
    rig.process(&target, "full.started");
    assert!(!rig.stage(&target, "full.finished").exists());
    fs::write(rig.stage(&target, "full.release"), []).unwrap();
    let (bytes, frames) = stream.finish(0);
    assert_order(
        &frames,
        &[
            "start",
            "group_start",
            "checking",
            "finding",
            "summary",
            "group_end",
            "end",
        ],
    );
    assert_eq!(frames[3]["finding"]["id"], "store.ready");
    assert!(frames[3]["finding"]["evidence"].is_array());
    assert_eq!(frames[4]["sentence"], "Paper Archive checked: 1 note");
    assert_eq!(frames[5]["outcome"], "checked");
    assert!(daemon.enabled_calls().is_empty());
    assert!(!rig.stage(&other, "full.started").exists());
    assert!(!rig.stage(&other, "check.started").exists());
    sample("no-stop", &bytes, 0);
}

#[test]
fn doctor_full_stream_reports_the_stopped_retry_and_restores() {
    let (rig, _, daemon) = stopped_rig("findings", StartReply::Ack);
    let (bytes, frames) = Stream::open(&rig, "approve").finish(1);
    assert_order(
        &frames,
        &[
            "start",
            "group_start",
            "checking",
            "confirm_wait",
            "confirm_result",
            "stopping",
            "checking",
            "starting",
            "finding",
            "group_end",
            "started_again",
            "end",
        ],
    );
    assert_eq!(frames[4]["outcome"], "approved");
    assert_eq!(frames[8]["finding"]["id"], "store.damaged");
    assert_eq!(frames[8]["finding"]["severity"], "error");
    assert_eq!(frames[10]["ok"], true);
    assert_eq!(daemon.enabled_calls(), [false, true]);
    sample("stop-error", &bytes, 1);
}

#[test]
fn doctor_full_stream_declined_question_leaves_module_running() {
    let (rig, path, daemon) = stopped_rig("clean", StartReply::Ack);
    let (bytes, frames) = Stream::open(&rig, "decline").finish(2);
    assert_order(
        &frames,
        &[
            "start",
            "group_start",
            "checking",
            "confirm_wait",
            "confirm_result",
            "group_end",
            "end",
        ],
    );
    assert_eq!(frames[4]["outcome"], "declined");
    assert!(frames[4]["causes"].is_array());
    assert!(!rig.stage(&path, "full-retry.started").exists());
    assert!(daemon.enabled_calls().is_empty());
    sample("declined", &bytes, 2);
}

#[test]
fn doctor_full_stream_reaps_the_cancelled_check_and_restarts() {
    let retry = if cfg!(target_os = "linux") {
        "sleep_with_child"
    } else {
        "sleep"
    };
    let (rig, path, daemon) = stopped_rig(retry, StartReply::Ack);
    let mut stream = Stream::open(&rig, "approve");
    stream.until_type("confirm_result");
    let fixture = rig.process(&path, "full-retry.started");
    #[cfg(target_os = "linux")]
    let descendant = rig.process(&path, "check-child.started");
    assert_eq!(daemon.enabled_calls(), [false]);
    drop(stream.child.stdin.take());
    let (bytes, frames) = stream.finish(2);
    assert_order(
        &frames,
        &[
            "start",
            "group_start",
            "checking",
            "confirm_wait",
            "confirm_result",
            "stopping",
            "checking",
            "starting",
            "group_end",
            "started_again",
            "end",
        ],
    );
    assert_eq!(frames[8]["outcome"], "cancelled");
    assert_eq!(frames[9]["ok"], true);
    assert_eq!(daemon.enabled_calls(), [false, true]);
    assert_gone(&fixture);
    #[cfg(target_os = "linux")]
    until(|| {
        // The build server's init may not immediately reap an orphan. A zombie
        // is already dead and holds no resources the module needs to start.
        let zombie =
            fs::read_to_string(format!("/proc/{}/stat", descendant.pid)).is_ok_and(|stat| {
                stat.rsplit_once(") ")
                    .is_some_and(|(_, fields)| fields.starts_with("Z "))
            });
        (gone(&descendant) || zombie).then_some(())
    });
    sample("cancelled", &bytes, 2);
}

#[test]
fn doctor_full_stream_reports_failed_restart() {
    let (rig, _, daemon) = stopped_rig("clean", StartReply::Refused);
    let (bytes, frames) = Stream::open(&rig, "approve").finish(1);
    assert_order(
        &frames,
        &[
            "start",
            "group_start",
            "checking",
            "confirm_wait",
            "confirm_result",
            "stopping",
            "checking",
            "starting",
            "group_end",
            "started_again",
            "end",
        ],
    );
    assert_eq!(frames[9]["ok"], false);
    assert_eq!(frames[9]["causes"][0]["code"], "module_failed");
    assert!(frames[9]["sentence"].is_string());
    assert_eq!(daemon.enabled_calls(), [false, true]);
    sample("restart-failed", &bytes, 1);
}

#[test]
fn doctor_full_stream_withdraws_when_stdin_closes_during_the_question() {
    let (rig, path, daemon) = stopped_rig("clean", StartReply::Ack);
    let mut stream = Stream::open(&rig, "hold");
    stream.until_type("confirm_wait");
    until(|| {
        rig.root
            .join("full-prompt.published")
            .is_file()
            .then_some(())
    });
    drop(stream.child.stdin.take());
    let (_, frames) = stream.finish(2);
    assert_order(
        &frames,
        &[
            "start",
            "group_start",
            "checking",
            "confirm_wait",
            "confirm_result",
            "group_end",
            "end",
        ],
    );
    assert_eq!(frames[4]["outcome"], "cancelled");
    assert_eq!(frames[5]["outcome"], "cancelled");
    assert!(rig.root.join("full-prompt.withdrawn").is_file());
    assert!(daemon.enabled_calls().is_empty());
    assert!(!rig.stage(&path, "full-retry.started").exists());
}

#[test]
fn doctor_full_stream_restarts_after_a_failed_write() {
    let (rig, path, daemon) = stopped_rig("sleep", StartReply::Ack);
    daemon
        .events
        .hold_stop
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut child = rig
        .command(ARGS)
        .env("CK_TEST_DOCTOR_FULL_PRESENCE", "approve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    until(|| (daemon.enabled_calls() == [false]).then_some(()));
    // Leave stdin open so the failed write is what cancels the stopped check.
    drop(child.stdout.take());
    daemon.events.stop_ack.notify_one();
    let status = until(|| child.try_wait().unwrap());
    assert_eq!(status.code(), Some(2));
    assert_eq!(daemon.enabled_calls(), [false, true]);
    assert!(!rig.stage(&path, "full-retry.started").exists());
}

#[test]
fn doctor_full_stream_restores_after_a_clean_retry_and_a_panicking_check() {
    for (retry, outcome) in [("clean", "checked"), ("panic", "failed")] {
        let (rig, path, daemon) = stopped_rig(retry, StartReply::Ack);
        let (_, frames) = Stream::open(&rig, "approve").finish(0);
        let group = frames
            .iter()
            .find(|row| row["type"] == "group_end")
            .unwrap();
        assert_eq!(group["outcome"], outcome);
        assert_eq!(frames[frames.len() - 2]["ok"], true);
        assert_eq!(daemon.enabled_calls(), [false, true]);
        assert_gone(&rig.process(&path, "full-retry.started"));
    }
}

#[test]
fn doctor_full_stream_cancels_the_initial_check_without_stopping() {
    let mut rig = Rig::new();
    let path = rig.program(MODULE, json!({"full":"sleep"}));
    let daemon = WireDaemon::start_named(
        &rig,
        Some(supervisor_row(MODULE, "running", true)),
        StartReply::Ack,
        Some(TITLE),
    );
    let mut stream = Stream::open(&rig, "decline");
    stream.until_type("phase");
    let fixture = rig.process(&path, "full.started");
    drop(stream.child.stdin.take());
    let (_, frames) = stream.finish(2);
    assert_order(
        &frames,
        &["start", "group_start", "checking", "group_end", "end"],
    );
    assert_eq!(frames[3]["outcome"], "cancelled");
    assert_gone(&fixture);
    assert!(daemon.enabled_calls().is_empty());
}

#[test]
fn doctor_full_stream_refuses_incompatible_invocations() {
    let rig = Rig::new();
    for args in [
        &ARGS[..4],
        &["doctor", "--full", "--stream", "--module", MODULE],
        &["doctor", "--full", "--json", "--stream", "--module"],
        &[
            "doctor", "--full", "--json", "--stream", "--module", MODULE, "--fix",
        ],
        &[
            "doctor", "--full", "--json", "--stream", "--module", MODULE, "--from", "missing",
        ],
        &[
            "doctor",
            "--full",
            "--json",
            "--stream",
            "--module",
            MODULE,
            "--report",
            "report.json",
        ],
        &[
            "--subc", "missing", "doctor", "--full", "--json", "--stream", "--module", MODULE,
        ],
    ] {
        let output = rig.output(args);
        let rows = doctor_stream_frames(&output.stdout);
        for field in ["module", "title", "limit_ms"] {
            assert!(rows[0].get(field).unwrap().is_null());
        }
        doctor_stream_refusal(output, "usage", Some("full"));
    }
    doctor_stream_refusal(
        rig.command(ARGS)
            .env("SUBC_CONNECTION_FILE", "override")
            .output()
            .unwrap(),
        "usage",
        Some("full"),
    );
    let ckni = rig
        .root
        .join(format!("bin/ckni{}", std::env::consts::EXE_SUFFIX));
    fs::hard_link(CK, &ckni)
        .or_else(|_| fs::copy(CK, &ckni).map(|_| ()))
        .unwrap();
    doctor_stream_refusal(
        rig.command_as(&ckni, ARGS).output().unwrap(),
        "usage",
        Some("full"),
    );
    let check = ["doctor", "--json", "--stream", "--module", MODULE];
    doctor_stream_refusal(rig.output(&check), "usage", Some("check"));
    assert_eq!(
        rig.output(&["doctor", "--full", "--module", MODULE])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn doctor_full_stream_refuses_unknown_uncheckable_and_operator_stopped_modules() {
    let mut rig = Rig::new();
    let output = rig.output(ARGS);
    let rows = doctor_stream_frames(&output.stdout);
    assert_eq!(rows[1]["causes"][0]["values"]["module"]["text"], MODULE);
    doctor_stream_refusal(output, "unknown_module", Some("full"));

    let path = rig.program(MODULE, json!({"full":"clean"}));
    rig.entries.get_mut(MODULE).unwrap()["protocol"] = json!("none");
    doctor_stream_refusal(rig.output(ARGS), "no_checks", Some("full"));
    rig.entries
        .get_mut(MODULE)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("protocol");
    let row = subc_control::SupervisorEntry::new(
        MODULE,
        "disabled",
        false,
        false,
        subc_control::SupervisorHealthStatus::Unknown,
    )
    .with_configured_enabled(Some(true));
    let daemon = WireDaemon::start(&rig, Some(row), StartReply::Ack);
    doctor_stream_refusal(rig.output(ARGS), "module_stopped", Some("full"));
    assert!(!rig.stage(&path, "full.started").exists());
    assert!(daemon.enabled_calls().is_empty());
}
