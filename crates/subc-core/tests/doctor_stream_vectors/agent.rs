use std::{
    collections::BTreeSet,
    env, fs,
    io::{BufRead, BufReader, Read},
    process::{Command as Process, Stdio},
};

use cortexkit_test_support::ScratchDir;
use subc_core::doctor::rescue::{TALK_EVENTS_FILE, TALK_TOKEN_ENV};

use super::super::super::vector_support::Suite;
use super::*;

const FIX: &str = "ck doctor --fix --json --stream --only vault/fixture@sha256:1111111111111111111111111111111111111111111111111111111111111111";
const CONSENT: &str =
    "A sanitized diagnostic summary\nCommands read later also go to the provider.\n";
const SENTINEL: &str = "fixture-key-do-not-write-to-stdout";
const PI_FIXTURE: &str = "CK_TEST_DOCTOR_VECTOR_PI";
const TIMEOUT: Duration = Duration::from_secs(15);

struct AppInput {
    records: Receiver<Vec<u8>>,
    current: Cursor<Vec<u8>>,
}

impl Read for AppInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.current.read(buf)?;
        if count > 0 {
            return Ok(count);
        }
        match self.records.recv() {
            Ok(bytes) => {
                self.current = Cursor::new(bytes);
                self.current.read(buf)
            }
            Err(_) => Ok(0),
        }
    }
}

struct Output {
    bytes: Vec<u8>,
    lines: mpsc::Sender<Vec<u8>>,
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.lines
            .send(std::mem::take(&mut self.bytes))
            .map_err(io::Error::other)
    }
}

/// Writes an app line with sorted keys, so the stdin sample has the same
/// bytes whether or not the build enables serde_json's `preserve_order`.
fn app_record(value: &Value) -> Vec<u8> {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                Value::Object(entries.into_iter().map(|(k, v)| (k.clone(), sorted(v))).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let mut bytes = serde_json::to_vec(&sorted(value)).unwrap();
    bytes.push(b'\n');
    bytes
}

struct App {
    tx: mpsc::Sender<Vec<u8>>,
    rx: Receiver<Vec<u8>>,
    stdin: Vec<u8>,
    stdout: Vec<u8>,
}

impl App {
    fn send(&mut self, mut command: Value) {
        self.tx.send(app_record(&command)).unwrap();
        if command["type"] == "api_key" {
            command["key"] = json!("<redacted>");
        }
        self.stdin.extend(app_record(&command));
    }

    fn expect(&mut self, kind: &str) -> Value {
        let record = self.receive(kind);
        assert_eq!(record["type"], kind, "{record}");
        record
    }

    fn receive(&mut self, waiting_for: &str) -> Value {
        let line = self
            .rx
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|e| panic!("waiting for {waiting_for}: {e}"));
        assert!(
            !line
                .windows(SENTINEL.len())
                .any(|bytes| bytes == SENTINEL.as_bytes()),
            "API key reached stdout"
        );
        let record: Value = serde_json::from_slice(&line).unwrap();
        if record["type"] == "consent_needed" {
            assert_eq!(
                fs::read(record["text_path"].as_str().unwrap()).unwrap(),
                CONSENT.as_bytes()
            );
            // Splice only the path's JSON value; do not reserialize the line.
            let split = line
                .windows(b"\"text_path\":".len())
                .position(|b| b == b"\"text_path\":")
                .unwrap()
                + b"\"text_path\":".len();
            let mut path =
                serde_json::Deserializer::from_slice(&line[split..]).into_iter::<String>();
            assert_eq!(path.next().unwrap().unwrap(), record["text_path"]);
            self.stdout.extend(&line[..split]);
            self.stdout.extend(b"\"<text_path>\"");
            self.stdout.extend(&line[split + path.byte_offset()..]);
        } else {
            self.stdout.extend(line);
        }
        record
    }
}

fn await_file(path: &Path) {
    let deadline = Instant::now() + TIMEOUT;
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "fixture waited for {}",
            path.display()
        );
        thread::sleep(nested::POLL);
    }
}

fn reply(text: &str) -> Value {
    json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":text}})
}

fn tool_start(id: &str, command: &str) -> Value {
    json!({"type":"tool_execution_start","toolCallId":id,"toolName":"bash","args":{"command":command}})
}

fn tool_end(id: &str, code: i32) -> Value {
    json!({"type":"tool_execution_end","toolCallId":id,"result":{"structuredContent":{"exit_code":code}}})
}

#[test]
fn doctor_vector_pi_subprocess() {
    let Ok(scenario) = env::var(PI_FIXTURE) else {
        return;
    };
    let mut stdin = io::stdin().lock();
    let mut next = || {
        let mut line = String::new();
        (stdin.read_line(&mut line).unwrap() != 0)
            .then(|| serde_json::from_str::<Value>(&line).unwrap())
    };
    let mut stdout = io::stdout().lock();
    let mut emit = |line| {
        stdout.write_all(&app_record(&line)).unwrap();
        stdout.flush().unwrap();
    };
    assert_eq!(next().unwrap()["type"], "get_state");
    emit(
        json!({"id":"get_state","type":"response","command":"get_state","success":true,"data":{"model":{"provider":"openai","id":"fixture-model"}}}),
    );
    let Some(question) = next() else { return };
    assert_eq!(question["type"], "prompt");
    assert!(question["message"]
        .as_str()
        .unwrap()
        .starts_with(&format!("{CONSENT}{}", prompt::QUESTION_SEPARATOR)));
    let mut aborted = false;
    match scenario.as_str() {
        "api-key" => {
            emit(reply("The fixture echoed "));
            let (first, second) = SENTINEL.split_at(13);
            emit(reply(first));
            emit(reply(second));
        }
        "question" => {
            emit(reply("The local check is complete."));
            emit(tool_start("status-1", "ck module status vault"));
            emit(tool_end("status-1", 0));
            emit(tool_start("repair-1", FIX));
            await_file(Path::new("start-relay"));
            let argv: Vec<_> = FIX
                .split_ascii_whitespace()
                .map(std::ffi::OsString::from)
                .collect();
            let relay =
                nested::Relay::prepare(&env::current_dir().unwrap().join(TALK_EVENTS_FILE), &argv)
                    .unwrap();
            let code = relay.stream(io::sink()).unwrap();
            assert_eq!(code, 0);
            emit(tool_end("repair-1", code));
        }
        "stop-late" => {
            emit(reply("Checking…"));
            assert_eq!(next().unwrap()["type"], "abort");
            emit(reply(" A final note after stop."));
            aborted = true;
        }
        "busy" => {
            emit(reply("Still checking…"));
            await_file(Path::new("finish-answer"));
        }
        "signin-refused" | "provider-error" => {
            let error = if scenario == "signin-refused" {
                "401 invalid API key"
            } else {
                "429 rate limit"
            };
            emit(
                json!({"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":error}}),
            );
        }
        _ => panic!("unexpected Pi fixture question for {scenario}"),
    }
    emit(json!({"type":"agent_settled","aborted":aborted}));
    assert!(next().is_none());
}

fn launch(
    scenario: &'static str,
    folder: &Path,
    path: &Path,
    tx: &SyncSender<Input>,
    rx: &Receiver<Input>,
    events: &mut Events<Output>,
) -> TalkResult<()> {
    if scenario == "setup" && install(events, rx, || Ok::<_, ()>(()))?.is_none() {
        return Ok(());
    }
    let mut talk = Talk::default();
    let provider = if scenario == "api-key" {
        let mut attempts = 0;
        let Some(provider) = sign_in(events, rx, &mut talk.secrets, None, |provider, key| {
            assert_eq!(provider, "openai");
            assert!(key == SENTINEL);
            attempts += 1;
            Ok::<_, ()>(attempts == 2)
        })?
        else {
            panic!("fixture did not sign in")
        };
        provider
    } else {
        "openai"
    };
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut command = Process::new(env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("{module}::doctor_vector_pi_subprocess"),
            "--quiet",
            "--nocapture",
        ])
        .current_dir(folder)
        .env(PI_FIXTURE, scenario)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut broker = if scenario == "question" {
        let mut broker = nested::Broker::new(TalkFiles::open(folder)?, Some(42))?;
        broker.sample_worker();
        command.env(TALK_TOKEN_ENV, broker.token());
        Some(broker)
    } else {
        None
    };
    let mut child = Pi::spawn(command, 1, tx)?;
    let model = read_model(events, rx, &mut child, provider)?.expect("fixture returned a model");
    if consent(events, rx, &mut child, &model, CONSENT.len(), path)? {
        events.emit("ready", json!({}))?;
        let ending = talk.dialogue(events, rx, &mut child, CONSENT, broker.as_mut())?;
        if ending == Ending::SignIn {
            sign_in(
                events,
                rx,
                &mut talk.secrets,
                Some("The provider refused the rescue sign-in."),
                |_, _| Ok::<_, ()>(false),
            )?;
        }
    }
    child.shutdown();
    fs::remove_file(path)?;
    Ok(())
}

fn agent(suite: &mut Suite, scenario: &'static str) {
    let scratch = ScratchDir::new("doctor-agent-samples");
    let folder = fs::canonicalize(scratch.path()).unwrap().join("talk");
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&folder).unwrap();
    }
    #[cfg(windows)]
    subc_os::create_private_directory_exclusive(&folder).unwrap();
    TalkFiles::open(&folder)
        .unwrap()
        .create("consent.txt")
        .unwrap()
        .write_all(CONSENT.as_bytes())
        .unwrap();
    let path = folder.join("consent.txt");
    let (to_input, input) = mpsc::sync_channel(32);
    let (to_app, from_talk) = mpsc::channel();
    let (to_talk, from_app) = mpsc::channel();
    let stdin = to_input.clone();
    let read_app = thread::spawn(move || {
        input::read_app(
            BufReader::new(AppInput {
                records: from_app,
                current: Cursor::default(),
            }),
            &stdin,
        )
    });
    let worker_folder = folder.clone();
    let worker_path = path.clone();
    let talk = thread::spawn(move || {
        let mut events = Events::new(Output {
            bytes: Vec::new(),
            lines: to_app,
        });
        events
            .emit("start", json!({"mode":"agent","from":null}))
            .unwrap();
        finish(&mut events, |events| {
            launch(
                scenario,
                &worker_folder,
                &worker_path,
                &to_input,
                &input,
                events,
            )
        })
        .unwrap()
    });
    let mut app = App {
        tx: to_talk,
        rx: from_talk,
        stdin: Vec::new(),
        stdout: Vec::new(),
    };
    drive(&mut app, scenario, &folder);
    let App {
        tx,
        rx,
        stdin,
        mut stdout,
    } = app;
    drop(tx);
    read_app.join().unwrap();
    let end = rx.recv_timeout(TIMEOUT).unwrap();
    assert!(!end
        .windows(SENTINEL.len())
        .any(|b| b == SENTINEL.as_bytes()));
    stdout.extend(end);
    let code = talk.join().unwrap();
    assert!(rx.try_iter().next().is_none());
    assert_eq!(code, 0, "{scenario}");
    assert!(!path.exists());
    suite.stream(scenario, stdout, stdin, code);
}

fn drive(app: &mut App, scenario: &str, folder: &Path) {
    app.expect("start");
    if scenario == "setup" {
        app.expect("setup_needed");
        app.send(json!({"type":"setup"}));
        app.expect("setup_progress");
        app.expect("setup_done");
    }
    if scenario == "api-key" {
        for outcome in ["signin_failed", "signin_done"] {
            app.expect("signin_needed");
            app.send(json!({"type":"api_key","provider":"openai","key":SENTINEL}));
            app.expect(outcome);
        }
    }
    app.expect("consent_needed");
    let accept = scenario != "consent-declined";
    app.send(json!({"type":"consent","accept":accept}));
    if !accept {
        return;
    }
    app.expect("ready");
    if scenario == "setup" {
        return;
    }
    app.send(json!({"type":"ask","text":"What does the check say?"}));
    match scenario {
        "api-key" => {
            app.expect("reply_delta");
            assert_eq!(app.expect("reply_delta")["text"], "[redacted]");
            app.expect("reply_end");
        }
        "question" => {
            app.expect("reply_delta");
            app.expect("reply_end");
            assert_eq!(app.expect("command_start")["is_fix"], false);
            app.expect("command_end");
            assert_eq!(app.expect("command_start")["is_fix"], true);
            for mark in ["approve", "release-fix", "start-relay"] {
                fs::write(folder.join(mark), b"").unwrap();
            }
            for event in [
                "plan",
                "confirm_wait",
                "confirm_result",
                "fix_started",
                "fix_result",
            ] {
                assert_eq!(app.expect(event)["command_id"], "repair-1");
            }
            let mut kinds = BTreeSet::new();
            loop {
                let record = app.receive("check after the nested fix or command_end");
                let kind = record["type"].as_str().unwrap();
                if kind == "command_end" {
                    assert_eq!(record["id"], "repair-1");
                    break;
                }
                assert_eq!(record["phase"], "after", "{record}");
                assert_eq!(record["command_id"], "repair-1", "{record}");
                kinds.insert(kind.to_owned());
            }
            assert_eq!(
                kinds,
                ["group_start", "finding", "summary", "group_end"]
                    .map(str::to_owned)
                    .into()
            );
        }
        "stop-late" => {
            app.expect("reply_delta");
            app.send(json!({"type":"stop"}));
            assert_eq!(app.expect("reply_delta")["answer_id"], 1);
            app.expect("reply_end");
        }
        "busy" => {
            app.expect("reply_delta");
            app.send(json!({"type":"ask","text":"Are you still checking?"}));
            assert_eq!(app.expect("error")["code"], "busy");
            fs::write(folder.join("finish-answer"), b"").unwrap();
            app.expect("reply_end");
        }
        "signin-refused" | "provider-error" => (),
        _ => panic!("unknown agent sample {scenario}"),
    }
    assert_eq!(app.expect("idle")["answer_id"], 1);
    if scenario == "signin-refused" {
        app.expect("signin_needed");
    }
    if scenario == "provider-error" {
        assert_eq!(app.expect("error")["retry"], true);
        app.expect("ready");
    }
}

#[test]
fn doctor_stream_vectors_agent() {
    let mut suite = Suite::new("agent");
    for scenario in [
        "setup",
        "api-key",
        "consent-declined",
        "question",
        "stop-late",
        "busy",
        "signin-refused",
        "provider-error",
    ] {
        agent(&mut suite, scenario);
    }
    suite.finish(&[]);
}
