use super::*;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    process::{Child, ChildStdin, Stdio},
    sync::mpsc,
    time::Duration,
};

#[cfg(target_os = "linux")]
#[path = "setup_stream/add_computer.rs"]
mod add_computer;
#[path = "setup_stream/bootstrap_expectation.rs"]
mod bootstrap_expectation;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "setup_stream/choose.rs"]
mod choose;
#[path = "setup_stream/inspected_network.rs"]
mod inspected_network;
#[path = "setup_stream/macos_too_old.rs"]
mod macos_too_old;
#[path = "setup_stream/operator_prompt.rs"]
mod operator_prompt;
#[path = "setup_stream/protection.rs"]
mod protection;
#[path = "setup_stream/proxy.rs"]
mod proxy;
#[path = "setup_stream/speech_models.rs"]
mod speech_models;
#[cfg(target_os = "linux")]
#[path = "setup_stream/unfinished.rs"]
mod unfinished;

const TIMEOUT: Duration = Duration::from_secs(60);

pub(super) struct SetupRun {
    child: Child,
    input: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    captured: Vec<String>,
    /// The lines about the first download, which come before `start`.
    pub(super) downloads: Vec<Value>,
}

impl SetupRun {
    pub(super) fn new(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if send.send(line).is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        Self {
            child,
            input,
            lines,
            captured: Vec::new(),
            downloads: Vec::new(),
        }
    }

    fn send(&mut self, command: Value) {
        self.raw(&command.to_string());
    }

    fn raw(&mut self, line: &str) {
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
    }

    pub(super) fn answer(&mut self, question: &Value, choice: Option<usize>) {
        self.send(json!({"type":"answer", "id":question["id"], "choice":choice}));
    }

    fn next(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|error| panic!("{error} after {:?}", self.captured));
        assert!(line.ends_with('\n'));
        let event: Value =
            serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"));
        assert_eq!(event["schema"], "ck.setup.event/v1");
        // The small first program tells about its download before `start`.
        if self.captured.is_empty() && event["type"] == "download" {
            assert_eq!(event["seq"], 0);
            self.downloads.push(event);
            return self.next();
        }
        self.captured.push(line);
        assert_eq!(event["seq"], self.captured.len());
        if self.captured.len() == 1 {
            assert_eq!(event["type"], "start");
        }
        event
    }

    fn until(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        loop {
            let value = self.next();
            if predicate(&value) {
                return value;
            }
            if value["type"] == "end" {
                panic!("early end: {:?}; log: {}", self.captured, self.log());
            }
        }
    }

    fn log(&self) -> String {
        let start: Value = serde_json::from_str(&self.captured[0]).unwrap();
        start["log_path"]
            .as_str()
            .and_then(|path| fs::read_to_string(path).ok())
            .unwrap_or_default()
    }

    fn event(&mut self, kind: &str) -> Value {
        self.until(|value| value["type"] == kind)
    }

    pub(super) fn question(&mut self, kind: &str) -> Value {
        let question = self.event("question");
        assert_eq!(question["kind"], kind, "{:?}", self.captured);
        question
    }

    pub(super) fn finish(mut self, code: i32, sample: Option<&str>) -> Vec<Value> {
        let end = self.event("end");
        if end["exit_code"] != code {
            panic!(
                "expected exit {code}, got {end}; stream: {:?}; log: {}",
                self.captured,
                self.log()
            );
        }
        self.input.take();
        assert!(matches!(
            self.lines.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert_eq!(self.child.wait().unwrap().code(), Some(code));
        let values = self
            .captured
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect::<Vec<Value>>();
        if let Some(name) = sample {
            setup_stream_recording::check(name, self.captured.concat(), &values);
        }
        values
    }
}

impl Drop for SetupRun {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn app_text_problem(text: &str) -> Option<&'static str> {
    if text.to_ascii_lowercase().contains("terminal") {
        return Some("names a terminal");
    }
    if text.contains('`') {
        return Some("contains a backtick");
    }
    if text.contains(" --") {
        return Some("contains a command-line flag");
    }
    let mut words = text.split_whitespace().peekable();
    let mut previous = "";
    while let Some(word) = words.next() {
        let word = word.trim_matches(|ch| "\"'`([".contains(ch));
        // "A program named ck" says what is in the way; it asks for no command.
        if word == "ck" && previous != "named" && words.peek().is_some() {
            return Some("contains a ck command");
        }
        previous = word;
    }
    if text.split_whitespace().any(|word| {
        let word = word.trim_start_matches(|ch| "\"'`([{".contains(ch));
        word.strip_prefix('/')
            .and_then(|path| path.chars().next())
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
    }) {
        return Some("contains a raw settings path");
    }
    None
}

fn check_strings(value: &Value, location: &str, problems: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if let Some(problem) = app_text_problem(text) {
                problems.push(format!("{location} {problem}: {text}"));
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                check_strings(value, &format!("{location}[{index}]"), problems);
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                check_strings(value, &format!("{location}.{key}"), problems);
            }
        }
        _ => {}
    }
}

fn check_app_text_fields(value: &Value, location: &str, problems: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                // An error's `detail` is the technical text that the app shows
                // only on request. The person reads `sentence`.
                let is_error = fields.get("type").is_some_and(|kind| kind == "error");
                if key == "every_setting" || (key == "detail" && is_error) {
                    continue;
                }
                let location = format!("{location}.{key}");
                if matches!(
                    key.as_str(),
                    "text"
                        | "sentence"
                        | "title"
                        | "body"
                        | "label"
                        | "detail"
                        | "leave"
                        | "lines"
                        | "name"
                        | "planned"
                        | "limit"
                ) {
                    check_strings(value, &location, problems);
                } else {
                    check_app_text_fields(value, &location, problems);
                }
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                check_app_text_fields(value, &format!("{location}[{index}]"), problems);
            }
        }
        _ => {}
    }
}

fn assert_one_recovery_follow_up(lines: &[Value], expected: &str) {
    let notes = lines
        .iter()
        .filter(|event| event["type"] == "summary_note" && event["kind"] == "recovery_key")
        .collect::<Vec<_>>();
    assert_eq!(notes.len(), 1, "{lines:?}");
    assert_eq!(notes[0]["text"], expected);
    assert!(lines.iter().all(|event| {
        let text = event["text"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        !(event["type"] == "notice" && text.contains("recovery key"))
            && !(event["type"] == "summary_note"
                && event["kind"] == "text"
                && text.contains("recovery key: not set up"))
    }));
}

#[test]
fn setup_stream_recorded_samples_never_send_a_person_to_a_terminal() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/ck-setup-stream-v1");
    let mut paths = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect::<Vec<_>>();
    paths.sort();
    assert!(paths.len() >= 25, "missing setup stream samples");
    let mut problems = Vec::new();
    for path in paths {
        for (index, line) in fs::read_to_string(&path).unwrap().lines().enumerate() {
            let event: Value = serde_json::from_str(line).unwrap();
            check_app_text_fields(
                &event,
                &format!("{}:{}", path.display(), index + 1),
                &mut problems,
            );
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn setup_stream_app_text_guard_notices_commands_flags_and_raw_settings() {
    for text in [
        "Open a terminal.",
        "Run `ck setup`.",
        "Use setup --yes.",
        "Run ck setup again.",
        "Change /sandbox/profile first.",
    ] {
        assert!(app_text_problem(text).is_some(), "guard missed {text}");
    }
    let mut problems = Vec::new();
    check_app_text_fields(
        &json!({"every_setting":["Daemon /settings_changes: run ck setup --yes in a terminal"]}),
        "synthetic",
        &mut problems,
    );
    assert!(problems.is_empty(), "{problems:?}");
}

fn stream_command(fixture: &SetupFixture, index: &SignedIndex, args: &[&str]) -> Command {
    let mut command = fixture.command(index, args);
    command.env("XDG_STATE_HOME", fixture._root.path().join("state"));
    command
}

fn installed(name: &str) -> SetupFixture {
    let fixture = SetupFixture::installed(name);
    set_setup_managed_modes(&fixture);
    fixture
}

fn mc_index(fixture: &SetupFixture) -> SignedIndex {
    let mc = fixture_archive(fixture._root.path(), "ck-mc", "ck-mc-alpha.22464bf2", 0);
    serve_signed_index(|base| setup_index(base, Some(&mc)))
}

#[test]
fn setup_stream_refuses_bad_args_and_ckni_before_opening_setup() {
    for (name, args) in [
        (Some("bad-args"), vec!["setup", "--stream", "--yes"]),
        (None, vec!["setup", "--stream", "-y"]),
        (None, vec!["setup", "--stream", "--verbose"]),
        (None, vec!["setup", "aft", "--stream", "--convert"]),
        (None, vec!["setup", "join", "--stream"]),
        (None, vec!["setup", "share-keys", "--stream"]),
        (None, vec!["setup", "operator-prompt", "--stream", "--yes"]),
        (
            None,
            vec!["setup", "operator-prompt", "--stream", "--dry-run"],
        ),
        (
            None,
            vec!["setup", "operator-prompt", "--stream", "--uninstall"],
        ),
        (None, vec!["setup", "operator-prompt", "aft", "--stream"]),
        (None, vec!["setup", "--stream", "--parent-window", "-1"]),
        (None, vec!["setup", "--stream", "--with"]),
        (None, vec!["setup", "--stream", "--uninstall", "aft"]),
    ] {
        let events = SetupRun::new(direct_ck_command().args(args)).finish(2, name);
        assert_eq!(events.len(), 3);
        assert_eq!(events[1]["code"], "bad_args");
        assert_eq!(events[1]["retry"], false);
    }
    let fixture = installed("setup-stream-ckni");
    let ckni = fixture.tools.join("ckni");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ck-under-test"), &ckni).unwrap();
    for args in [
        &["setup", "--stream"][..],
        &["setup", "--choose", "--stream"][..],
        &["setup", "operator-prompt", "--stream"][..],
    ] {
        let mut command = Command::new(&ckni);
        isolate_ck_command(&mut command);
        let events = SetupRun::new(command.args(args)).finish(2, None);
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[1]["code"], "ckni");
        assert_eq!(
            events[1]["sentence"],
            "Setup needs the interactive CortexKit executable."
        );
    }
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn a_fresh_setup_stream_keeps_its_original_confirmation() {
    let fixture = SetupFixture::fresh("setup-stream-fresh-declined");
    let index = serve_signed_index(|base| {
        let (mut index, assets) = fresh_setup_index(base, &fixture);
        // This run never downloads an archive. Use fixed sizes so the recording
        // doesn't depend on how the fixture programs were built.
        for component in index["components"].as_object_mut().unwrap().values_mut() {
            for asset in component["assets"][host_target()]
                .as_object_mut()
                .unwrap()
                .values_mut()
            {
                asset["bytes"] = json!(1_000_000);
            }
        }
        (index, assets)
    });
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "--stream"],
    ));
    let question = run.question("confirm_plan");
    run.answer(&question, Some(1));
    run.finish(0, Some("fresh-install-declined"));
}

#[test]
fn a_fresh_terminal_setup_keeps_its_original_confirmation() {
    use super::vault_password::in_terminal;

    let fixture = SetupFixture::fresh("setup-terminal-fresh-declined");
    let index = serve_signed_index(|base| fresh_setup_index(base, &fixture));
    let command = stream_command(&fixture, &index, &["setup"]);
    let (code, shown) = in_terminal(&command, &[("Continue? [y/N]", "n\n")]);
    assert_eq!(code, 0, "{shown}");
    let (page, _) = shown.split_once("Continue? [y/N]").unwrap();
    assert!(
        page.contains("This installs CortexKit:") && page.contains("will install"),
        "{page}"
    );
    assert!(
        !page.contains("Still open:") && !page.contains("up to date."),
        "{page}"
    );
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn setup_use_stream_saves_the_small_choice_and_uses_it_on_the_next_bare_plan() {
    let fixture = SetupFixture::fresh("setup-use-stream");
    let pi = fixture.home.join(".pi/agent");
    fs::create_dir_all(&pi).unwrap();
    let index = serve_signed_index(|base| synapse_index(base, &fixture, true));
    for first in [true, false] {
        let mut run = SetupRun::new(&mut stream_command(
            &fixture,
            &index,
            &["setup", "--stream"],
        ));
        if first {
            let question = run.question("use");
            assert_eq!(question["title"], "Where do you want to use CortexKit?");
            assert_eq!(question["choices"][1]["label"], "In my own Pi.");
            assert!(!question.to_string().contains("OpenCode"));
            run.answer(&question, Some(1));
            let search = run.question("search_by_meaning");
            assert_eq!(search["selected"], 0);
            assert!(search["choices"][0]["label"]
                .as_str()
                .unwrap()
                .starts_with("Install the Local AI Engine ("));
            assert_eq!(search["choices"][1]["label"], "Use a small model");
            run.answer(&search, Some(1));
        }
        let plan = run.event("plan");
        assert!(synapse_plan_row(&plan).is_none(), "{plan}");
        let question = run.question("confirm_plan");
        run.answer(&question, Some(1));
        run.finish(0, None);
        let stored = fixture.data_home.join("cortexkit/setup/use.json");
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(stored).unwrap()).unwrap(),
            json!({
                "schema": "ck.use/v1", "alfonso": false, "own_apps": true, "search_by_meaning": false,
            })
        );
    }
}

#[test]
fn setup_use_stream_does_not_ask_an_existing_installation_even_when_it_finds_an_app() {
    let fixture = installed("setup-use-existing");
    let open_code = fixture.home.join(".config/opencode");
    fs::create_dir_all(&open_code).unwrap();
    let data = fixture.data_home.join("cortexkit");
    let manifest = data.join("installer-manifest.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    inventory["mutations"].as_array_mut().unwrap().push(json!({
        "kind": "managed-binary", "path": data.join("bin/ck-broca"), "component": "broca",
    }));
    fs::write(manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();
    let index = mc_index(&fixture);
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "--stream"],
    ));
    let question = run.question("confirm_plan");
    run.answer(&question, Some(1));
    run.finish(0, None);
    assert!(!data.join("setup/use.json").exists());

    let run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "--stream", "--for", "own-apps"],
    ));
    let refused = run.finish(1, None);
    assert!(
        refused
            .iter()
            .any(|event| event.to_string().contains("Setup doesn't remove parts.")),
        "{refused:?}"
    );
    assert!(!data.join("setup/use.json").exists());

    let plain = fixture
        .command(&index, &["setup", "--for", "own-apps", "--dry-run"])
        .output()
        .unwrap();
    assert_exit(&plain, 1);
    assert!(text(&plain.stderr).contains("Setup doesn't remove parts."));
}

#[test]
fn setup_stream_dry_run_decline_and_leave_do_not_apply() {
    let fixture = installed("setup-stream-no-apply");
    let index = mc_index(&fixture);
    let args = ["setup", "--stream", "mc"];
    let mut dry = SetupRun::new(stream_command(&fixture, &index, &args).arg("--dry-run"));
    let start = dry.next();
    assert_eq!(start["dry_run"], true);
    assert_eq!(start["version"], "0.17.9");
    let plan = dry.event("plan");
    let part = plan["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["component"] == "mc")
        .unwrap();
    assert_eq!(part["action"], "install");
    assert!(part["download_bytes"].as_u64().unwrap() > 0);
    assert!(dry
        .finish(0, Some("dry-run"))
        .iter()
        .all(|event| event["type"] != "question"));

    for (choice, name) in [(Some(1), "declined"), (None, "leave-question")] {
        let mut run = SetupRun::new(&mut stream_command(&fixture, &index, &args));
        let question = run.question("confirm_plan");
        assert_eq!(question["leave"], "Cancel setup");
        run.answer(&question, choice);
        run.event("nothing_changed");
        run.finish(0, Some(name));
    }
    let mut eof = SetupRun::new(&mut stream_command(&fixture, &index, &args));
    eof.question("confirm_plan");
    eof.input.take();
    eof.event("nothing_changed");
    eof.finish(0, None);
    assert!(!fixture.data_home.join("cortexkit/bin/ck-mc").exists());
}

#[test]
fn setup_stream_rejects_bad_commands_without_consuming_the_question() {
    let fixture = installed("setup-stream-bad-command");
    let index = mc_index(&fixture);
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "mc", "--stream"],
    ));
    let question = run.question("confirm_plan");
    for line in [
        "not JSON or an action".to_owned(),
        json!({"type":"answer","id":question["id"]}).to_string(),
        json!({"type":"answer","id":question["id"],"choice":99}).to_string(),
        json!({"type":"answer","id":900,"choice":0}).to_string(),
        json!({"type":"secret","id":question["id"],"words":"do-not-echo"}).to_string(),
        "x".repeat(64 * 1024 + 1),
    ] {
        run.raw(&line);
        let error = run.event("error");
        assert_eq!(error["code"], "bad_command");
        assert!(!error.to_string().contains("do-not-echo"));
    }
    run.answer(&question, Some(1));
    run.finish(0, Some("bad-command"));
}

#[test]
fn setup_stream_rejects_a_stale_plan() {
    let fixture = installed("setup-stream-plan-changed");
    let index = mc_index(&fixture);
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "mc", "--stream", "--first-computer"],
    ));
    let question = run.question("confirm_plan");
    let path = fixture.config_home.join("cortexkit/subc.jsonc");
    let original = fs::read(&path).unwrap();
    let changed = [original, b"\n".to_vec()].concat();
    fs::write(&path, &changed).unwrap();
    run.answer(&question, Some(0));
    let error = run.event("error");
    assert_eq!(error["code"], "plan_changed");
    assert_eq!(error["retry"], true);
    run.finish(2, Some("plan-changed"));
    assert_eq!(fs::read(path).unwrap(), changed);
}

#[test]
fn setup_stream_could_not_continue_uses_app_wording_but_terminal_keeps_the_retry_command() {
    let fixture = installed("setup-stream-index-unreachable");
    let index = mc_index(&fixture);
    let index_url = "http://127.0.0.1:0/index.json";
    let terminal_retry = "could not reach CortexKit to download the release index (network error); nothing was installed. Retry: ck setup core";
    let mut command = stream_command(&fixture, &index, &["setup", "--stream"]);
    command.env("CK_RELEASE_INDEX_URL", index_url);
    let mut run = SetupRun::new(&mut command);
    let start = run.event("start");
    assert_eq!(
        run.event("notice")["text"],
        "Setup could not continue. See the log, then try again."
    );
    run.finish(1, Some("could-not-continue"));
    let log = fs::read_to_string(start["log_path"].as_str().unwrap()).unwrap();
    assert!(log.contains(terminal_retry), "{log}");

    let terminal = stream_command(&fixture, &index, &["setup"])
        .env("CK_RELEASE_INDEX_URL", index_url)
        .output()
        .unwrap();
    assert_eq!(terminal.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&terminal.stderr);
    assert!(stderr.contains(terminal_retry), "{stderr}");
}

#[test]
fn setup_stream_failed_part_keeps_the_exact_cause_in_the_log() {
    let fixture = installed("setup-stream-part-failed");
    let archive = fixture_archive(fixture._root.path(), "ck-mc", "ck-mc-alpha.22464bf2", 0);
    let index = serve_signed_index(|base| {
        let (mut document, assets) = setup_index(base, Some(&archive));
        document["components"]["mc"]["assets"][host_target()]["ck-mc"]["sha256"] =
            json!("0".repeat(64));
        (document, assets)
    });
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "mc", "--stream", "--first-computer"],
    ));
    let start = run.next();
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    let failed = run.until(|value| value["type"] == "part" && value["state"] == "failed");
    assert_eq!(failed["component"], "mc");
    let sentence = "Context and Memory Manager isn't installed. The download didn't match the release list. Run Setup again to try again.";
    assert_eq!(failed["text"], sentence);
    let events = run.finish(0, Some("failed-part"));
    assert!(events
        .iter()
        .any(|event| event["type"] == "summary_note" && event["text"] == sentence));
    assert_eq!(
        events.last().unwrap()["failed_parts"],
        json!([
            {"component": "mc", "kept": false, "sentence": sentence}
        ])
    );
    assert!(events
        .iter()
        .all(|value| !value.to_string().contains("digest mismatch")));
    assert!(fs::read_to_string(start["log_path"].as_str().unwrap())
        .unwrap()
        .contains("digest mismatch"));
    // One more try, and not more.
    assert_eq!(downloads(&index, "/ck-mc.zip"), 2);
}

fn downloads(index: &SignedIndex, path: &str) -> usize {
    let requests = index.requests.lock().unwrap();
    requests.iter().filter(|request| *request == path).count()
}

#[test]
fn setup_stream_downloads_a_damaged_archive_once_more() {
    let fixture = installed("setup-stream-damaged-download");
    let archive = fixture_archive(fixture._root.path(), "ck-mc", "ck-mc-alpha.22464bf2", 0);
    let index = serve_signed_index(|base| {
        let (document, mut assets) = setup_index(base, Some(&archive));
        let mut damaged = archive.clone();
        damaged[0] ^= 1;
        assets.insert(format!("{FIRST_ANSWER}/ck-mc.zip"), damaged);
        (document, assets)
    });
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "mc", "--stream", "--first-computer"],
    ));
    let start = run.next();
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    run.until(|value| value["type"] == "summary");
    assert_eq!(downloads(&index, "/ck-mc.zip"), 2);
    let log = fs::read_to_string(start["log_path"].as_str().unwrap()).unwrap();
    assert_eq!(log.matches("digest mismatch").count(), 1, "{log}");
    assert!(log.contains("Downloading it again."), "{log}");
    assert!(log.contains("downloaded and verified ck-mc"), "{log}");
}

#[test]
fn setup_stream_stops_the_download_batch_when_the_network_is_unreachable() {
    let fixture = installed("setup-stream-offline-assets");
    let index = serve_signed_index(setup_stack_index);
    let curl = ["/usr/bin/curl", "/bin/curl"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .unwrap();
    let attempts = fixture._root.path().join("attempts");
    write_executable(
        &fixture.tools.join("curl"),
        &format!(
            r#"#!/bin/sh
for arg do
    case "$arg" in
        */ck-mc.zip|*/ck-engram.zip|*/ck-occipital.zip|*/ck-cingulate.zip|*/ck-fusiform.zip|*/ck-models.zip|*/ck-prefrontal.zip)
            printf '%s\n' "${{arg##*/}}" >> "$CK_TEST_ATTEMPTS"
            echo 'curl: (7) Failed to connect: Network is unreachable' >&2
            exit 7 ;;
    esac
done
exec {curl} "$@"
"#
        ),
    );
    let mut command = stream_command(
        &fixture,
        &index,
        &[
            "setup",
            "--with",
            "mc,engram,occipital,cingulate,fusiform,prefrontal",
            "--stream",
            "--first-computer",
        ],
    );
    command.env("CK_TEST_ATTEMPTS", &attempts);
    let mut run = SetupRun::new(&mut command);
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    let events = run.finish(1, None);
    let attempts = fs::read_to_string(attempts).unwrap();
    assert!((1..=4).contains(&attempts.lines().count()), "{attempts}");
    assert!(events.last().unwrap()["failed_parts"].is_null());
}

#[test]
fn setup_stream_stops_during_work_without_signalling_the_launcher_group() {
    let fixture = installed("setup-stream-stop");
    let index = mc_index(&fixture);
    // Hold the component download so stop hits work, not an already completed run.
    let curl = ["/usr/bin/curl", "/bin/curl"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .unwrap();
    let reached = fixture._root.path().join("downloader-entered");
    write_executable(
        &fixture.tools.join("curl"),
        &format!(
            r#"#!/bin/sh
for arg do
    case "$arg" in
        */ck-mc.zip) : > "$CK_TEST_DOWNLOADER_ENTERED"; exec sleep 60 ;;
    esac
done
exec {curl} "$@"
"#
        ),
    );
    let command = stream_command(
        &fixture,
        &index,
        &["setup", "mc", "--stream", "--first-computer"],
    );
    let marker = fixture._root.path().join("launcher-sigint");
    let mut launcher = Command::new("/bin/sh");
    launcher
        .process_group(0)
        .args([
            "-c",
            "trap ': > \"$CK_TEST_LAUNCHER_SIGINT\"; exit 42' INT; \"$@\"; exit $?",
            "setup-launcher",
        ])
        .arg(command.get_program())
        .args(command.get_args())
        .env("CK_TEST_LAUNCHER_SIGINT", &marker)
        .env("CK_TEST_DOWNLOADER_ENTERED", &reached);
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            launcher.env(name, value);
        } else {
            launcher.env_remove(name);
        }
    }
    let mut run = SetupRun::new(&mut launcher);
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    run.until(|value| value["component"] == "mc" && value["done_bytes"] == 0);
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !reached.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "setup did not start the downloader"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    run.send(json!({"type":"stop"}));
    run.event("stopping");
    let events = run.finish(130, Some("stopped"));
    assert!(events.last().unwrap()["failed_parts"].is_null());
    assert!(!marker.exists(), "stop signalled the launcher's group");
}

fn synapse_index(
    base: &str,
    fixture: &SetupFixture,
    usable: bool,
) -> (Value, BTreeMap<String, Vec<u8>>) {
    let (mut document, mut assets) = fresh_setup_index(base, fixture);
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = --check-backend ]; then exit {}; fi\necho 'ck-synapse 0.1.0'\n",
        if usable { 0 } else { 2 }
    );
    let asset = |binary| {
        let archive = if binary == "ck-synapse" {
            stored_zip(&[(binary, script.as_bytes())])
        } else {
            fixture_archive(fixture._root.path(), binary, &format!("{binary} 0.1.0"), 0)
        };
        let path = format!("/{binary}.zip");
        let asset = fixture_asset(
            format!("{base}{path}"),
            sha256_hex(&archive),
            archive.len() as u64,
            Some("0.1.0"),
        );
        assets.insert(path, archive);
        (binary, asset)
    };
    let tag = "synapse-v0.1.0";
    let version = Some("0.1.0");
    let target = host_target();
    document["components"]["synapse"] = if cfg!(target_os = "macos") {
        index_component(
            tag,
            version,
            &target,
            [
                "ck-synapse",
                "ck-synapse-worker-llama",
                "ck-synapse-worker-ane-direct",
            ]
            .map(asset),
        )
    } else {
        index_component(
            tag,
            version,
            &target,
            [
                "ck-synapse",
                "ck-synapse-worker-llama",
                "ck-synapse-worker-cuda",
                "ck-synapse-worker-vulkan",
            ]
            .map(asset),
        )
    };
    (document, assets)
}

fn synapse_plan_row(plan: &Value) -> Option<&Value> {
    plan["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["component"] == "synapse")
}

fn run_full_with_synapse(
    fixture: &SetupFixture,
    index: &SignedIndex,
    driver: &str,
    should_try: bool,
) {
    index.requests.lock().unwrap().clear();
    let mut run = SetupRun::new(
        stream_command(fixture, index, &["setup", "--stream"]).env("CK_TEST_NVIDIA_DRIVER", driver),
    );
    let plan = run.event("plan");
    let synapse = synapse_plan_row(&plan);
    assert_eq!(synapse.is_some(), should_try, "{plan}");
    if let Some(row) = synapse {
        assert!(row["download_bytes"].as_u64().unwrap() > 0);
    }
    loop {
        let event =
            run.until(|value| matches!(value["type"].as_str(), Some("question" | "summary")));
        if event["type"] == "summary" {
            break;
        }
        let choice = match event["kind"].as_str() {
            Some("confirm_plan" | "search_unavailable") => 0,
            Some("computer") => 1,
            _ => panic!("unexpected question: {event}"),
        };
        run.answer(&event, Some(choice));
    }
    let lines = run.finish(0, None);
    assert_eq!(
        lines
            .iter()
            .any(|line| line["kind"] == "search_unavailable"),
        should_try,
        "{lines:?}"
    );
    let downloads = index.requests.lock().unwrap();
    assert_eq!(
        downloads.iter().any(|path| path.starts_with("/ck-synapse")),
        should_try,
        "{downloads:?}"
    );
}

#[test]
fn setup_synapse_full_stream_rerun_omits_the_unsupported_version_and_its_downloads() {
    let fixture = installed("setup-synapse-full-repeat");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, false));
    run_full_with_synapse(&fixture, &index, "absent", true);
    run_full_with_synapse(&fixture, &index, "absent", false);

    let newer = serve_signed_index(|base| {
        let (mut document, assets) = synapse_index(base, &fixture, false);
        document["components"]["synapse"]["version"] = json!("0.1.1");
        document["components"]["synapse"]["release"] = json!("synapse-v0.1.1");
        (document, assets)
    });
    for (index, named, version) in [
        (&index, &[][..], None),
        (&index, &["synapse"][..], Some("0.1.0")),
        (&index, &["--with", "synapse"][..], Some("0.1.0")),
        (&newer, &[][..], Some("0.1.1")),
    ] {
        let mut args = vec!["setup", "--stream", "--dry-run"];
        args.extend_from_slice(named);
        let mut run = SetupRun::new(&mut stream_command(&fixture, index, &args));
        let plan = run.event("plan");
        assert_eq!(
            synapse_plan_row(&plan).and_then(|row| row["version"].as_str()),
            version,
            "{plan}"
        );
        run.finish(0, None);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn setup_synapse_full_stream_tries_the_same_version_once_when_the_nvidia_driver_appears() {
    let fixture = installed("setup-synapse-new-driver");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, false));
    run_full_with_synapse(&fixture, &index, "absent", true);
    run_full_with_synapse(&fixture, &index, "present", true);
    run_full_with_synapse(&fixture, &index, "present", false);
}

#[test]
fn uninstall_removes_the_download_cache_even_when_no_programs_are_left() {
    let fixture = SetupFixture::fresh("setup-uninstall-download-cache");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, false));
    let cache = fixture.data_home.join("cortexkit/release-archives");
    subc_os::create_private_directory_exclusive(&cache).unwrap();
    fs::write(
        cache.join("aa".repeat(32)),
        b"a download left by a previous run",
    )
    .unwrap();

    let output = fixture
        .command(&index, &["setup", "--uninstall", "--yes"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    assert!(!cache.exists());
}

#[test]
fn setup_synapse_uninstall_forgets_the_note_even_when_no_programs_are_left() {
    let fixture = SetupFixture::fresh("setup-synapse-uninstall-note");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, false));
    let manifest = fixture.data_home.join("cortexkit/installer-manifest.json");
    let inventory = json!({
        "schema_version": 1,
        "platform": host_target(),
        "mutations": [{
            "kind": "synapse-backend-unsupported",
            "path": manifest,
            "version": "0.1.0",
            "nvidia_driver": false,
        }],
    });
    fs::write(&manifest, serde_json::to_vec(&inventory).unwrap()).unwrap();

    let output = fixture
        .command(&index, &["setup", "--uninstall", "--yes"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let inventory: Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    assert_eq!(inventory["mutations"], json!([]));
}

#[cfg(target_os = "linux")]
#[test]
fn setup_review_lists_the_part_for_nvidia_cards_only_with_the_driver() {
    let fixture = installed("setup-review-nvidia");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, true));
    for (driver, listed) in [("present", true), ("absent", false)] {
        let output = fixture
            .command(
                &index,
                &["setup", "--with", "synapse", "--dry-run", "--verbose"],
            )
            .env("CK_TEST_NVIDIA_DRIVER", driver)
            .output()
            .unwrap();
        let review = text(&output.stdout);
        assert!(
            review.contains("would download and verify ck-synapse-worker-llama"),
            "{review}{}",
            text(&output.stderr)
        );
        assert_eq!(
            review.contains("would download and verify ck-synapse-worker-cuda"),
            listed,
            "{driver}: {review}"
        );
    }
}

#[cfg(all(unix, any(target_os = "macos", target_arch = "x86_64")))]
#[test]
fn setup_choose_plain_ctrl_c_at_search_followup_exits_130_after_cleanup() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::{io::Read, time::Instant};

    let fixture = installed("setup-choose-search-stop");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, false));
    // Reuse the isolated environment without the fixture's default --first-computer.
    let command = stream_command(&fixture, &index, &[]);
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut builder = CommandBuilder::new(command.get_program());
    builder.args(["setup", "--choose"]);
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            builder.env(name, value);
        } else {
            builder.env_remove(name);
        }
    }
    builder.env("TERM", "dumb");
    let mut child = pair.slave.spawn_command(builder).unwrap();
    drop(pair.slave);
    let mut input = pair.master.take_writer().unwrap();
    let mut output = pair.master.try_clone_reader().unwrap();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(n @ 1..) = output.read(&mut bytes) {
            if send.send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + TIMEOUT;
    let binary = fixture.data_home.join("cortexkit/bin/ck-synapse");
    let config = fixture.config_home.join("cortexkit/subc.jsonc");
    let cleaned_up =
        || !binary.exists() && !fs::read_to_string(&config).unwrap().contains("\"synapse\"");
    let mut transcript = Vec::new();
    let mut step = 0;
    let mut cleaned_up_before_stop = false;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status.exit_code());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break None;
        }
        if let Ok(bytes) = receive.recv_timeout(Duration::from_millis(20)) {
            transcript.extend(bytes);
        }
        let text = String::from_utf8_lossy(&transcript);
        let answer = match step {
            0 if text.contains("Enter numbers to toggle") => text.lines().find_map(|line| {
                let (number, _) = line.trim().split_once(". [ ] Local AI Engine (synapse)")?;
                Some(format!("{number}\n\n"))
            }),
            1 if text.contains("Apply changes? [y/N]") => Some("y\n".into()),
            2 if text.contains("Choose an answer [1]:") => {
                cleaned_up_before_stop = cleaned_up();
                Some("\x03".into())
            }
            _ => None,
        };
        if let Some(answer) = answer {
            if input
                .write_all(answer.as_bytes())
                .and_then(|()| input.flush())
                .is_err()
            {
                let _ = child.kill();
                break None;
            }
            step += 1;
        }
    };
    assert_eq!(
        (status, step),
        (Some(130), 3),
        "{}",
        String::from_utf8_lossy(&transcript)
    );
    assert!(
        cleaned_up_before_stop,
        "the unsupported engine was still staged at the follow-up"
    );
    assert!(
        cleaned_up(),
        "the unsupported engine was left installed after Ctrl-C"
    );
}

fn health_ok(module: &str) -> ScriptedControlStep {
    let request = ClientControlRequest::SupervisorHealthProbe {
        module_id: module.into(),
    };
    let response = serde_json::from_value(
        json!({"op":"supervisor.health_probe","module_id":module,"status":"ok"}),
    )
    .unwrap();
    ScriptedControlStep {
        expected: request,
        action: ScriptedControlAction::Reply(Box::new(response)),
    }
}

fn safety_plan(module: &str, path: &str, old: Value, new: Value) -> Value {
    let mut changes = subc_config::Changeset::new();
    changes.apply_plan = json!({"level_plan":"balanced"});
    changes.fields.push(subc_config::FieldChange::new(
        module,
        path,
        subc_config::RecordedValue::new(old),
        subc_config::RecordedValue::new(new),
        subc_config::ApplyKind::Live,
    ));
    let plan = subc_config::Plan::new(
        0,
        0,
        "setup-stream-fixture",
        subc_config::InputVector::default(),
        changes,
    );
    json!({"digest":plan.digest().unwrap(), "unstamped":true, "base_revision":0, "plan":plan})
}

// Some setup operations must use the owner-local endpoint even though the
// same daemon serves module calls over its scripted TCP endpoint.
pub(super) async fn script_local(
    daemon: &ScriptedDaemon,
    sessions: Vec<Vec<(Value, Value)>>,
) -> tokio::task::JoinHandle<()> {
    script_local_with_opening_reads(daemon, sessions, false).await
}

pub(super) async fn script_local_with_opening_reads(
    daemon: &ScriptedDaemon,
    sessions: Vec<Vec<(Value, Value)>>,
    opening_reads: bool,
) -> tokio::task::JoinHandle<()> {
    script_local_with_errors(
        daemon,
        sessions
            .into_iter()
            .map(|steps| {
                steps
                    .into_iter()
                    .map(|(request, reply)| (request, Ok(reply)))
                    .collect()
            })
            .collect(),
        opening_reads,
    )
    .await
}

type LocalStep = (Value, Result<Value, subc_protocol::ErrorBody>);

async fn script_local_with_errors(
    daemon: &ScriptedDaemon,
    sessions: Vec<Vec<LocalStep>>,
    opening_reads: bool,
) -> tokio::task::JoinHandle<()> {
    use subc_transport::connection_file;
    let socket = daemon.connection_file_path.with_file_name("setup.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let info = connection_file::read_for_client(&daemon.connection_file_path).unwrap();
    connection_file::write_atomic_with_local_endpoint(
        &daemon.connection_file_path,
        &info,
        Some(&connection_file::LocalEndpoint::Unix { path: socket }),
    )
    .unwrap();
    tokio::spawn(async move {
        for steps in sessions {
            let mut steps = VecDeque::from(steps);
            while !steps.is_empty() {
                let (mut stream, _) = listener.accept().await.unwrap();
                let known = subc_transport::authenticate_server(
                    &mut stream,
                    &info.key,
                    &info.daemon_id,
                    &info.daemon_ver,
                    TIMEOUT,
                )
                .await;
                // A look for a restore that gave up while another session was served.
                use std::io::ErrorKind::{
                    BrokenPipe, ConnectionAborted, ConnectionReset, NotConnected,
                };
                use subc_transport::AuthError;
                let hung_up = match &known {
                    Err(AuthError::UnexpectedEof { .. }) => true,
                    Err(AuthError::Io { source, .. }) => {
                        matches!(
                            source.kind(),
                            BrokenPipe | ConnectionAborted | ConnectionReset | NotConnected
                        )
                    }
                    _ => false,
                };
                if hung_up {
                    continue;
                }
                known.unwrap();
                loop {
                    let Some(request) = subc_transport::read_frame(&mut stream).await.unwrap()
                    else {
                        break;
                    };
                    let value: Value = serde_json::from_slice(&request.body).unwrap();
                    // Setup checks for unfinished restores separately from the other steps.
                    let look = value == json!({"op":"restore.status"});
                    let opening_read = opening_reads
                        && steps.front().is_none_or(|(expected, _)| &value != expected)
                        && matches!(
                            value["op"].as_str(),
                            Some(
                                "config.status"
                                    | "config.safety_levels"
                                    | "config.safety_question"
                                    | "server.describe"
                            )
                        );
                    let reply = if look {
                        Ok(json!({"op":"restore.status","recent":[]}))
                    } else if opening_read {
                        Err(serde_json::from_value(
                            json!({"code":"unknown_control_op","message":"not supported"}),
                        )
                        .unwrap())
                    } else {
                        let (expected, reply) = steps.pop_front().unwrap();
                        assert_eq!(value, expected);
                        reply
                    };
                    let (ty, body) = match reply {
                        Ok(reply) => (
                            subc_protocol::FrameType::Response,
                            serde_json::to_vec(&reply),
                        ),
                        Err(error) => (subc_protocol::FrameType::Error, serde_json::to_vec(&error)),
                    };
                    let frame = subc_protocol::Frame::build_with_version(
                        request.header.ver,
                        ty,
                        request.header.flags,
                        0,
                        0,
                        request.header.corr,
                        body.unwrap(),
                    )
                    .unwrap();
                    subc_transport::write_frame(&mut stream, &frame)
                        .await
                        .unwrap();
                    if look || steps.is_empty() {
                        break;
                    }
                }
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_full_install_answers_search_speech_and_safety() {
    full_install(speech_models::Pick::Default, false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_full_install_leaves_safety_unanswered_after_timeout() {
    full_install(speech_models::Pick::Default, true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_reports_releases_published_during_the_install_without_using_them() {
    full_install(speech_models::Pick::Default, false, true).await;
}

/// `timed_out`: nobody answers the question about the safety level.
async fn full_install(pick: speech_models::Pick, timed_out: bool, newer: bool) {
    let fixture = SetupFixture::fresh("setup-stream-install");
    let index = serve_signed_index_switch(
        Duration::ZERO,
        |base| {
            let ((index, assets), fresh) = {
                let (index, assets) = speech_models::index(base, &fixture);
                let mut fresh = index.clone();
                if newer {
                    for (name, binary) in
                        [("colliculus", "ck-colliculus"), ("striatum", "ck-striatum")]
                    {
                        let part = &mut fresh["components"][name];
                        part["release"] = json!(format!("{name}-v0.2.0"));
                        part["version"] = json!("0.2.0");
                        part["assets"][host_target()][binary]["url"] =
                            json!(format!("{base}/new.zip"));
                    }
                }
                ((index, assets), fresh)
            };
            ((index, assets), Some(fresh))
        },
        |_| {},
        Some("/ck-striatum.zip"),
    );
    let model = "qwen3-embedding-0.6b";
    let devices = json!({"hub":null,"self":{"fingerprint":"local"},"devices":[]});
    let mut daemon = ScriptedDaemon::start_concurrent_sessions("setup-stream-install", vec![
        // Whether the vault is open, before the step with the recovery key.
        vec![health_ok("claustrum")],
        vec![
            setup_hub_call("callosum", "callosum.devices_read", json!({}), Ok(devices)),
            setup_hub_call("callosum", "callosum.hub_set", json!({"self":true,"only_if_lone":true}),
                Err(subc_protocol::ErrorBody::new("fed_operator_confirmation_refused", "fixture decline"))),
        ],
        vec![
            health_ok("synapse"),
            setup_call("setup-model", "synapse", "models.catalog", json!({"runnable_here":true}),
                Ok(json!({"models":[{"id":model,"name":"Qwen3 Embedding 0.6B","task":"embed","download_bytes":1203010848,"install_state":"not_installed","backends":[{"runnable":true}]}]}))),
            setup_call("setup-model", "synapse", "models.download", json!({"catalog_id":model}),
                Ok(json!({"job_id":"test-job","state":"downloading","bytes_done":600000000,"bytes_total":1203010848}))),
            setup_call("setup-model", "synapse", "model.status", json!({"job_id":"test-job"}), Ok(json!({"state":"committed"}))),
        ],
        speech_models::module_calls(pick),
    ]).await;
    let safety_view = safety_plan("aft", "/github/shim", json!(false), json!(true));
    let mut local = vec![vec![no_module_approval()]
        .into_iter()
        .map(|(request, reply)| (request, Ok(reply)))
        .collect()];
    local.extend(speech_models::setting_calls(pick));
    let mut safety_steps: Vec<LocalStep> = vec![
        (json!({"op":"config.safety_levels"}), json!({
            "op":"config.safety_levels", "stamped":true, "matches":null,
            "nearest":"balanced", "differs":[], "entries":[
                {
                    "module_id":"daemon", "display_name":"CortexKit service", "path":"/settings_changes",
                    "current":"prompt_loosening", "matched_levels":["balanced"],
                    "levels":{
                        "open":{"value":"no_prompt", "line":"Settings changes apply without asking"},
                        "balanced":{"value":"prompt_loosening", "line":"A settings change that loosens a rule asks you"},
                        "careful":{"value":"prompt_always", "line":"Every settings change asks you"},
                        "locked":{"value":"prompt_always", "line":"Every settings change asks you"},
                    },
                },
                {
                    "module_id":"aft", "display_name":"Agent Foundational Toolkit", "path":"/github/shim",
                    "current":false, "matched_levels":["open"],
                    "levels":{
                        "open":{"value":false, "line":"GitHub access stays off"},
                        "balanced":{"value":true, "line":"GitHub access uses the credential helper"},
                        "careful":{"value":true, "line":"GitHub access uses the credential helper"},
                        "locked":{"value":true, "line":"GitHub access uses the credential helper"},
                    },
                },
            ],
        })),
        (json!({"op":"server.describe"}), json!({"op":"server.describe","subc_ops":[
            "config.safety_question", "config.safety_asked"
        ]})),
        (json!({"op":"config.safety_question"}), json!({
            "op":"config.safety_question", "asked":false, "texts":{
                "open":{
                    "sentence":"You watch your Fonsos yourself and want almost no questions.",
                    "nutshell":["Settings changes apply at once."], "headline":[],
                },
                "balanced":{
                    "sentence":"Fonsos work freely in their own projects. Anything that widens what they can do asks you.",
                    "nutshell":[
                        "Fonsos work freely inside their own projects.",
                        "No Fonso can read your passwords and keys.",
                        "Anything that widens what they can do asks you first, in the Alfonso app.",
                    ],
                    "headline":[
                        {"module_id":"daemon", "path":"/settings_changes"},
                        {"module_id":"aft", "path":"/github/shim"},
                    ],
                },
                "careful":{
                    "sentence":"You approve more of what Fonsos start.",
                    "nutshell":["Every settings change asks you."], "headline":[],
                },
                "locked":{
                    "sentence":"Fonsos stay inside the project folder. Almost every change asks you.",
                    "nutshell":["Almost every change asks you, even routine ones in the Alfonso app."],
                    "headline":[],
                },
            },
        })),
        (json!({"op":"config.plan_level_all","level":"balanced"}), json!({
            "op":"config.plan_level_all", "plans":[safety_view.clone()]
        })),
    ].into_iter().map(|(request, reply)| (request, Ok(reply))).collect();
    safety_steps.push((
        json!({"op":"config.apply","digest":safety_view["digest"]}),
        if timed_out {
            Err(subc_protocol::ErrorBody::new(
                "approval_declined",
                "Nobody answered before the question ended.",
            )
            .with_detail(json!({"reason":"timeout"})))
        } else {
            Ok(json!({"op":"config.apply", "generation":1}))
        },
    ));
    if timed_out {
        safety_steps.push((
            json!({"op":"config.plan_discard","digest":safety_view["digest"]}),
            Ok(json!({"op":"config.plan_discard"})),
        ));
    } else {
        safety_steps.push((
            json!({"op":"config.safety_asked"}),
            Ok(json!({"op":"config.safety_asked","asked":true})),
        ));
    }
    local.push(safety_steps);
    let safety = script_local_with_errors(&daemon, local, false).await;
    let mut command = stream_command(
        &fixture,
        &index,
        &[
            "setup",
            "--stream",
            "--with",
            "claustrum,synapse,colliculus",
        ],
    );
    command
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS");
    let mut run = SetupRun::new(&mut command);
    let plan = run.event("plan");
    assert_eq!(plan["parts"][0]["version"], "0.17.10");
    let mut safety_question = None;
    for (kind, choice) in [
        ("confirm_plan", 0),
        ("computer", 0),
        ("search_models", 0),
        ("speech_models", pick.index()),
        ("safety_level", 1),
    ] {
        let question = run.question(kind);
        if kind == "speech_models" {
            speech_models::check_question(&question);
            assert!(
                !run.captured
                    .iter()
                    .any(|line| line.contains("\"state\":\"model_download\"")),
                "Setup started downloading search models before asking about speech models"
            );
        }
        if kind == "safety_level" {
            safety_question = Some(question.clone());
        }
        run.answer(&question, Some(choice));
    }
    let safety_question = safety_question.unwrap();
    let levels = safety_question["choices"].as_array().unwrap();
    assert_eq!(levels.len(), 4);
    assert_eq!(
        levels
            .iter()
            .map(|level| level["detail"][0].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "You watch your Fonsos yourself and want almost no questions.",
            "Fonsos work freely in their own projects. Anything that widens what they can do asks you.",
            "You approve more of what Fonsos start.",
            "Fonsos stay inside the project folder. Almost every change asks you.",
        ]
    );
    assert_eq!(levels[1]["recommended"], true);
    assert!(levels.iter().all(|level| level["now"].is_null()));
    assert_eq!(safety_question["leave"], "Decide later");
    assert_eq!(
        safety_question["body"][1],
        "Nothing is chosen yet. You can change this later in Settings."
    );
    assert_eq!(
        levels[1]["detail"][1],
        "Applying Balanced changes 1 setting here."
    );
    assert_eq!(levels[1]["points"].as_array().unwrap().len(), 2);
    assert!(levels[1]["every_setting"]
        .to_string()
        .contains("/settings_changes"));
    assert!(levels[1]["every_setting"]
        .to_string()
        .contains("/github/shim"));
    let lines = run.finish(
        0,
        match pick {
            _ if timed_out => Some("safety-timeout"),
            _ if newer => Some("newer-parts-available"),
            speech_models::Pick::Default => Some("full-install"),
            _ => None,
        },
    );
    let newer_notes: Vec<_> = lines
        .iter()
        .filter(|row| row["kind"] == "newer_parts_available")
        .collect();
    if newer {
        assert_eq!(newer_notes.len(), 1, "{lines:?}");
        assert_eq!(
            newer_notes[0]["text"],
            "2 parts got a newer version meanwhile. Update them in Alfonso."
        );
        let requests = index.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|path| *path == "/index.json")
                .count(),
            3,
            "{requests:?}"
        );
        assert!(
            !requests.iter().any(|path| path == "/new.zip"),
            "{requests:?}"
        );
    } else {
        assert!(newer_notes.is_empty(), "{newer_notes:?}");
    }
    speech_models::check_outcome(pick, &lines);
    let safety_note = lines
        .iter()
        .find(|value| value["type"] == "summary_note" && value["kind"] == "safety_level")
        .expect("a summary note for the safety level");
    if timed_out {
        assert_eq!(
            safety_note["text"],
            "Nobody answered before the question ended. You can choose one later in Settings."
        );
        assert!(safety_note.get("lines").is_none());
    } else {
        assert_eq!(
            safety_note["text"],
            "Safety level: Balanced. You can change it later in Settings."
        );
        assert_eq!(safety_note["lines"].as_array().unwrap().len(), 3);
    }
    assert_one_recovery_follow_up(
        &lines,
        "Recovery key: not set up yet. In Alfonso, open Sign-ins & keys to make one, or to use the one from your other computer.",
    );
    assert!(lines.iter().any(|value| value["state"] == "limited"
        && value["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("Try setting up the main computer again later."))));
    assert!(lines
        .iter()
        .any(|value| value["state"] == "model_download" && value["done_bytes"] == 600000000));
    assert!(lines.iter().any(|value| value["state"] == "working"
        && value["done_bytes"].as_u64().is_some_and(|n| n > 0)
        && value["done_bytes"] == value["total_bytes"]));
    daemon.assert_complete().await;
    tokio::time::timeout(TIMEOUT, safety)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn setup_stream_search_unavailable_and_join_are_follow_ups() {
    let fixture = SetupFixture::fresh("setup-stream-search-unavailable");
    let index = serve_signed_index(|base| synapse_index(base, &fixture, false));
    let mut run = SetupRun::new(&mut stream_command(
        &fixture,
        &index,
        &["setup", "--stream", "--with", "claustrum,synapse"],
    ));
    for (kind, choice) in [
        ("confirm_plan", 0),
        ("computer", 1),
        ("search_unavailable", 0),
    ] {
        let question = run.question(kind);
        run.answer(&question, Some(choice));
    }
    let lines = run.finish(0, Some("search-unavailable"));
    assert_one_recovery_follow_up(
        &lines,
        "Recovery key: not set up yet. In Alfonso, open Sign-ins & keys to make one, or to use the one from your other computer.",
    );
    assert!(lines
        .iter()
        .any(|value| value["type"] == "summary_note" && value["kind"] == "join_computers"));
    assert!(lines.iter().all(|value| value["type"] != "secret_needed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_imports_recovery_words_only_on_child_stdin() {
    recovery_word_fixture(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_stop_during_import_restarts_the_vault_before_end() {
    recovery_word_fixture(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stream_pending_recovery_import_reports_the_unfinished_change() {
    recovery_word_fixture(false, true).await;
}

pub(super) fn no_module_approval() -> (Value, Value) {
    (
        json!({"op":"supervisor.authorize_module_control"}),
        json!({"op":"supervisor.authorize_module_control","required":false}),
    )
}

async fn recovery_word_fixture(stop_during_import: bool, pending_import: bool) {
    let fixture = installed("setup-stream-secret");
    let index = serve_signed_index(|base| setup_index(base, None));
    let key_id = "12".repeat(16);
    let status = json!({"recovery_key_id":null,"recovery_change_pending":false,
        "fleet_recovery_key_id":key_id,"fleet_recovery_key_conflict":false,
        "recovery_transfer_supported":true});
    let auth = fixture.data_home.join("cortexkit/bin/ck-auth");
    let fallback = fixture.tools.join("fixture-vault-auth");
    fs::rename(&auth, &fallback).unwrap();
    write_executable(
        &auth,
        &format!(
            r#"#!/bin/sh
case "$1" in
  --ck-domain) echo 'Recovery fixture' ;;
  --version) echo 'ck-auth {VAULT_VERSION}' ;;
  status) echo '{status}' ;;
  recovery-key)
    test "$#" = 5 && test "$2" = import && test "$3" = --expect-id && test "$4" = '{key_id}' && test "$5" = --words-stdin || exit 91
    words=$(cat)
    printf '%s\n' "$words"
    printf '%s\n' "$words" >&2
    if [ "$words" = "$CK_TEST_IMPORT_WORDS" ]; then
        : > "$CK_TEST_IMPORT_RECEIVED"
        if [ "$CK_TEST_BLOCK_IMPORT" = 1 ]; then exec sleep 60; fi
        if [ "$CK_TEST_PENDING_IMPORT" = 1 ]; then exit 26; fi
    else
        exit 15
    fi ;;
  *) exec "$CK_TEST_VAULT_FALLBACK" "$@" ;;
esac
"#
        ),
    );
    let attempts = if stop_during_import || pending_import {
        1
    } else {
        2
    };
    let mut daemon = ScriptedDaemon::start_sessions_without_modules(
        "setup-stream-secret",
        (0..=attempts + 2)
            .map(|_| vec![health_ok("claustrum")])
            .collect(),
        &["synapse", "callosum"],
    )
    .await;
    let mut local = vec![no_module_approval()];
    let list = || {
        (
            json!({"op":"supervisor.list"}),
            json!({"op":"supervisor.list","modules":[]}),
        )
    };
    for enabled in (0..attempts).flat_map(|_| [false, true]) {
        local.extend([
            list(),
            (
                json!({"op":"supervisor.set_enabled","module_id":"claustrum","enabled":enabled}),
                json!({"op":"supervisor.ack","module_id":"claustrum","applied":true}),
            ),
            list(),
        ]);
    }
    let control = script_local_with_opening_reads(&daemon, vec![local], true).await;
    let words = ["fixture-word"; 24].join(" ");
    let wrong = ["fixture-mismatch"; 24].join(" ");
    let marker = fixture._root.path().join("fake-import-received");
    let mut command = stream_command(
        &fixture,
        &index,
        &["setup", "claustrum", "--stream", "--add-computer"],
    );
    command
        .env("SUBC_CONNECTION_FILE", &daemon.connection_file_path)
        .env_remove("CK_TEST_SERVICE_WAIT_MS")
        .env("CK_TEST_VAULT_FALLBACK", &fallback)
        .env(
            "CK_TEST_BLOCK_IMPORT",
            if stop_during_import { "1" } else { "0" },
        )
        .env(
            "CK_TEST_PENDING_IMPORT",
            if pending_import { "1" } else { "0" },
        )
        .env("CK_TEST_IMPORT_WORDS", &words)
        .env("CK_TEST_IMPORT_RECEIVED", &marker);
    let mut run = SetupRun::new(&mut command);
    let start = run.next();
    let mut event =
        run.until(|value| matches!(value["type"].as_str(), Some("question" | "secret_needed")));
    if event["type"] == "question" {
        assert_eq!(event["kind"], "confirm_plan");
        run.answer(&event, Some(0));
        event = run.event("secret_needed");
    }
    assert_eq!(event["word_count"], 24);
    if !stop_during_import && !pending_import {
        run.send(json!({"type":"secret", "id":event["id"], "words":wrong}));
        let retry = run.event("secret_needed");
        assert_ne!(retry["id"], event["id"]);
        event = retry;
    }
    run.send(json!({"type":"secret", "id":event["id"], "words":words}));
    let lines = if stop_during_import {
        let deadline = std::time::Instant::now() + TIMEOUT;
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "import did not read its input"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        run.send(json!({"type":"stop"}));
        run.event("stopping");
        run.finish(130, Some("stopped-recovery"))
    } else {
        let lines = run.finish(
            0,
            if pending_import {
                None
            } else {
                Some("recovery-words")
            },
        );
        assert!(lines.iter().any(|value| value["kind"] == "join_computers"));
        if pending_import {
            let notes = lines
                .iter()
                .filter(|value| value["type"] == "summary_note" && value["kind"] == "recovery_key")
                .collect::<Vec<_>>();
            assert_eq!(notes.len(), 1, "{lines:?}");
            assert_eq!(
                notes[0]["text"],
                "A recovery key change isn't finished yet. Open Sign-ins & keys in Alfonso to see it."
            );
            assert!(lines
                .iter()
                .all(|value| !value.to_string().contains("ck auth status")));
        } else {
            assert!(lines.iter().any(|value| value["type"] == "summary_note"
                && value["kind"] == "text"
                && value["text"] == "Recovery key: imported"));
        }
        lines
    };
    assert!(marker.exists());
    let log = fs::read_to_string(start["log_path"].as_str().unwrap()).unwrap();
    if pending_import {
        assert!(log.contains("Recovery key: not set up"), "{log}");
        assert!(!log.contains("Recovery key: kept already"), "{log}");
        assert!(log.contains("unfinished recovery key change"), "{log}");
    }
    for phrase in ["fixture-word", "fixture-mismatch"] {
        assert!(!log.contains(phrase));
        assert!(lines
            .iter()
            .all(|value| !value.to_string().contains(phrase)));
    }
    assert!(lines.iter().all(|value| !value
        .to_string()
        .contains("Get it from your other computer")));
    daemon.assert_complete().await;
    tokio::time::timeout(TIMEOUT, control)
        .await
        .unwrap()
        .unwrap();
}
