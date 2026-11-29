use std::{
    io::Cursor,
    sync::mpsc::{self, SyncSender},
};

use super::*;

// The agent sample generator drives the talk with a scripted Pi RPC subprocess.
mod vectors {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/doctor_stream_vectors/agent.rs"
    ));
}

fn records(bytes: &[u8]) -> Vec<Value> {
    bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

fn app(tx: &SyncSender<Input>, command: Command) {
    tx.send(Input::App(Some(command))).unwrap();
}

#[test]
fn doctor_agent_talk_matches_exactly_one_running_command() {
    let mut answer = Answer::new(1);
    let secrets = Secrets::default();
    let mut events = Events::new(io::sink());
    let command = "ck doctor --fix --json --stream --only vault/id@sha256:digest";
    for id in ["first", "second"] {
        answer.event(&json!({"type":"tool_execution_start","toolName":"bash","toolCallId":id,"args":{"command":command}}), &secrets, &mut events).unwrap();
        assert_eq!(
            answer.command_id(command),
            (id == "first").then_some("first")
        );
        assert_eq!(answer.command_id(&format!("{command} ")), None);
    }
    answer
        .event(
            &json!({"type":"tool_execution_end","toolCallId":"first"}),
            &secrets,
            &mut events,
        )
        .unwrap();
    assert_eq!(answer.command_id(command), Some("second"));
}

#[test]
fn doctor_agent_talk_rejects_oversized_and_malformed_input_then_recovers() {
    let mut bytes = vec![b'x'; 64 * 1024 + 1];
    bytes.extend_from_slice(b"\n{\"type\":\"ask\",\"text\":1}\n{\"type\":\"unknown\"}\n{\"type\":\"stop\"}\n{\"type\":\"setup\"}");
    let (tx, rx) = mpsc::sync_channel(8);
    input::read_app(Cursor::new(bytes), &tx);
    for _ in 0..3 {
        assert!(matches!(rx.try_recv(), Ok(Input::App(None))));
    }
    assert!(matches!(rx.try_recv(), Ok(Input::App(Some(Command::Stop)))));
    assert!(matches!(rx.try_recv(), Ok(Input::App(None))));
    assert!(matches!(rx.try_recv(), Ok(Input::Eof)));
}

#[test]
fn doctor_agent_talk_setup_and_key_signin_only_accept_in_state_commands() {
    let (tx, rx) = mpsc::sync_channel(8);
    app(&tx, Command::Stop);
    app(&tx, Command::Setup);
    app(
        &tx,
        Command::ApiKey {
            provider: "github-copilot".into(),
            key: "wrong-provider".into(),
        },
    );
    app(
        &tx,
        Command::ApiKey {
            provider: "openai".into(),
            key: "rejected-key".into(),
        },
    );
    app(
        &tx,
        Command::ApiKey {
            provider: "anthropic".into(),
            key: "accepted-key".into(),
        },
    );
    let mut bytes = Vec::new();
    let mut out = Events::new(&mut bytes);
    let mut secrets = Secrets::default();
    assert!(matches!(
        install(&mut out, &rx, || Ok::<_, ()>(23)),
        Ok(Some(23))
    ));
    let mut seen = Vec::new();
    let found = sign_in(&mut out, &rx, &mut secrets, None, |provider, key| {
        seen.push((provider.to_owned(), key.to_owned()));
        Ok::<_, ()>(provider == "anthropic")
    });
    assert!(matches!(found, Ok(Some("anthropic"))));
    assert_eq!(
        seen,
        [
            ("openai".into(), "rejected-key".into()),
            ("anthropic".into(), "accepted-key".into())
        ]
    );
    assert_eq!(secrets.redact("accepted-key"), "[redacted]");
    let events = records(&bytes);
    let types: Vec<_> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "setup_needed",
            "error",
            "setup_progress",
            "setup_done",
            "signin_needed",
            "error",
            "signin_failed",
            "signin_needed",
            "signin_done"
        ]
    );
    assert_eq!(events[0].get("download_bytes"), Some(&Value::Null));
    assert_eq!(events[2].get("done_bytes"), Some(&Value::Null));
    assert_eq!(events[2].get("total_bytes"), Some(&Value::Null));
    assert_eq!(
        events[4]["api_key_providers"],
        json!(["anthropic", "openai"])
    );
    assert_eq!(events[1]["code"], "bad_command");
    assert_eq!(events[5]["code"], "bad_command");
    let output = String::from_utf8(bytes).unwrap();
    assert!(!output.contains("accepted-key"));
    assert!(!output.contains("rejected-key"));
}

#[cfg(unix)]
mod rpc {
    use std::{
        fs,
        process::{Command as Process, Stdio},
        thread,
    };

    use cortexkit_test_support::ScratchDir;

    use super::*;

    const MODEL: &str = r#"{"id":"get_state","type":"response","command":"get_state","success":true,"data":{"model":{"provider":"openai","id":"model-a"}}}"#;
    const SENTINEL: &str = "sentinel-key-never-on-output";
    const CONSENT: &str = "A sanitized diagnostic summary\nContains Unicode μ\n";

    struct Output {
        buffer: Vec<u8>,
        tx: mpsc::Sender<Value>,
    }

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.buffer.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            for event in records(&std::mem::take(&mut self.buffer)) {
                self.tx.send(event).map_err(io::Error::other)?;
            }
            Ok(())
        }
    }

    struct Fixture {
        app: SyncSender<Input>,
        out: Receiver<Value>,
        worker: thread::JoinHandle<i32>,
    }

    impl Fixture {
        fn start(scratch: &Path, after_model: &str) -> Self {
            Self::start_with_model(scratch, MODEL, after_model)
        }

        fn start_with_model(scratch: &Path, initial_model: &str, after_model: &str) -> Self {
            let path = scratch.join("consent.txt");
            fs::write(&path, CONSENT).unwrap();
            let (app, rx) = mpsc::sync_channel(32);
            let (tx, out) = mpsc::channel();
            let mut command = Process::new("/bin/sh");
            command
                .args([
                    "-c",
                    &format!(
                        "IFS= read -r state || exit 70\nprintf '%s\\n' '{initial_model}'\n{after_model}"
                    ),
                ])
                .current_dir(scratch)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let inbox = app.clone();
            let worker = thread::spawn(move || {
                let mut events = Events::new(Output {
                    buffer: Vec::new(),
                    tx,
                });
                events.emit("start", json!({"mode":"agent"})).unwrap();
                finish(&mut events, |events| {
                    let mut pi = Pi::spawn(command, 1, &inbox).unwrap();
                    let model = read_model(events, &rx, &mut pi, "openai")?
                        .expect("fixture reads the signed-in model");
                    if consent(events, &rx, &mut pi, &model, CONSENT.len(), &path)? {
                        events.emit("ready", json!({}))?;
                        let mut talk = Talk::default();
                        talk.secrets.add(SENTINEL.into());
                        if talk.dialogue(events, &rx, &mut pi, CONSENT, None)? == Ending::SignIn {
                            // The launch loop emits a fresh sign-in event after
                            // the current answer has produced idle.
                            sign_in(
                                events,
                                &rx,
                                &mut talk.secrets,
                                Some("Sign in again."),
                                |_, _| Ok::<_, ()>(false),
                            )?;
                        }
                    }
                    pi.shutdown();
                    fs::remove_file(path).unwrap();
                    Ok(())
                })
                .unwrap()
            });
            Self { app, out, worker }
        }

        fn expect(&self, kind: &str) -> Value {
            let event = self.out.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(event["type"], kind, "unexpected fixture event {event}");
            assert!(!event.to_string().contains(SENTINEL));
            event
        }

        fn ready(&self) {
            self.expect("start");
            let evidence = self.expect("consent_needed");
            assert_eq!(evidence["provider"], "openai");
            assert_eq!(evidence["model"], "model-a");
            assert_eq!(evidence["bytes"], CONSENT.len());
            app(&self.app, Command::Consent { accept: true });
            self.expect("ready");
        }

        fn ask(&self, text: &str) {
            app(&self.app, Command::Ask { text: text.into() });
        }

        fn end(self, code: i32) {
            assert_eq!(self.expect("end")["exit_code"], code);
            assert_eq!(self.worker.join().unwrap(), code);
        }
    }

    #[test]
    fn doctor_agent_talk_consent_decline_sends_no_prompt() {
        let scratch = ScratchDir::new("doctor-agent-decline");
        let fixture = Fixture::start(
            scratch.path(),
            "if IFS= read -r prompt; then printf '%s' \"$prompt\" > prompt.json; fi",
        );
        fixture.expect("start");
        let shown = fixture.expect("consent_needed");
        let path = Path::new(shown["text_path"].as_str().unwrap());
        assert_eq!(fs::read(path).unwrap(), CONSENT.as_bytes());
        app(&fixture.app, Command::Consent { accept: false });
        fixture.end(0);
        assert!(!scratch.join("prompt.json").exists());
        assert!(!path.exists());
    }

    #[test]
    fn doctor_agent_talk_consent_uses_verified_model_from_selected_provider() {
        let scratch = ScratchDir::new("doctor-agent-model");
        let fixture = Fixture::start_with_model(
            scratch.path(),
            &MODEL.replace("openai", "anthropic"),
            r#"
IFS= read -r catalog || exit 70
printf '%s\n' '{"type":"response","id":"get_available_models","command":"get_available_models","success":true,"data":{"models":[{"provider":"anthropic","id":"other-model"},{"provider":"openai","id":"model-a"},{"provider":"openai","id":"model-b"}]}}'
IFS= read -r model || exit 80
printf '%s' "$model" > chosen.json
printf '%s\n' '{"type":"response","id":"set_model","command":"set_model","success":true,"data":{"provider":"openai","id":"model-a"}}'
IFS= read -r ignored
"#,
        );
        fixture.ready();
        let chosen: Value =
            serde_json::from_slice(&fs::read(scratch.join("chosen.json")).unwrap()).unwrap();
        assert_eq!(
            chosen,
            json!({"type":"set_model","id":"set_model","provider":"openai","modelId":"model-a"})
        );
        fixture.app.send(Input::Eof).unwrap();
        fixture.end(0);
    }

    #[test]
    fn doctor_agent_talk_rpc_busy_stop_late_delta_and_eof() {
        let scratch = ScratchDir::new("doctor-agent-rpc");
        let fixture = Fixture::start(
            scratch.path(),
            r#"
IFS= read -r prompt || exit 71
printf '%s' "$prompt" > first.json
printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Hello sentinel-key-"}}'
IFS= read -r abort || exit 72
printf '%s' "$abort" > abort.json
while [ ! -f release-abort ]; do sleep .02; done
printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"never-on-output"}}'
printf '%s\n' '{"type":"agent_settled","aborted":true}'
IFS= read -r prompt || exit 73
printf '%s' "$prompt" > second.json
printf '%s\n' '{"type":"tool_execution_start","toolCallId":"call-1","toolName":"bash","args":{"command":"ck doctor --fix --json --stream"}}'
printf '%s\n' '{"type":"tool_execution_end","toolCallId":"call-1","toolName":"bash","result":{"structuredContent":{"exit_code":2}}}'
IFS= read -r abort || exit 74
printf '%s\n' '{"type":"agent_settled","aborted":true}'
IFS= read -r ignored
"#,
        );
        fixture.ready();
        let approved = fs::read(scratch.join("consent.txt")).unwrap();
        fixture.ask("first question");
        assert_eq!(fixture.expect("reply_delta")["text"], "Hello ");
        fixture.ask("busy question");
        assert_eq!(fixture.expect("error")["code"], "busy");
        app(&fixture.app, Command::Stop);
        fixture.ask("still busy after stop");
        assert_eq!(fixture.expect("error")["code"], "busy");
        fs::write(scratch.join("release-abort"), b"").unwrap();
        let first = fixture.expect("reply_delta");
        assert_eq!(first["text"], "[redacted]");
        assert_eq!(first["answer_id"], 1);
        fixture.expect("reply_end");
        assert_eq!(fixture.expect("idle")["answer_id"], 1);
        fixture.ask("second question");
        let command = fixture.expect("command_start");
        assert_eq!(command["answer_id"], 2);
        assert_eq!(command["is_fix"], true);
        assert_eq!(fixture.expect("command_end")["exit_code"], 2);
        fixture.app.send(Input::Eof).unwrap();
        assert_eq!(fixture.expect("idle")["answer_id"], 2);
        fixture.end(0);

        let first: Value =
            serde_json::from_slice(&fs::read(scratch.join("first.json")).unwrap()).unwrap();
        let message = first["message"].as_str().unwrap().as_bytes();
        let (prefix, rest) = message.split_at(approved.len());
        assert_eq!(prefix, approved);
        assert_eq!(
            rest,
            format!("{}first question", prompt::QUESTION_SEPARATOR).as_bytes()
        );
        let abort: Value =
            serde_json::from_slice(&fs::read(scratch.join("abort.json")).unwrap()).unwrap();
        assert_eq!(abort, json!({"type":"abort"}));
        let second: Value =
            serde_json::from_slice(&fs::read(scratch.join("second.json")).unwrap()).unwrap();
        assert_eq!(second["message"], "second question");
    }

    #[test]
    fn doctor_agent_talk_rpc_refusal_and_crash_endings() {
        let scratch = ScratchDir::new("doctor-agent-refusal");
        let fixture = Fixture::start(
            scratch.path(),
            r#"
IFS= read -r prompt || exit 75
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"429 rate limit"}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
IFS= read -r prompt || exit 76
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"401 invalid API key sentinel-key-never-on-output"}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
IFS= read -r ignored
"#,
        );
        fixture.ready();
        fixture.ask("will rate limit");
        assert_eq!(fixture.expect("idle")["answer_id"], 1);
        assert_eq!(fixture.expect("error")["retry"], true);
        fixture.expect("ready");
        fixture.ask("will refuse auth");
        assert_eq!(fixture.expect("idle")["answer_id"], 2);
        fixture.expect("signin_needed");
        fixture.app.send(Input::Eof).unwrap();
        fixture.end(0);

        let crash = Fixture::start(scratch.path(), "IFS= read -r prompt || exit 77\nexit 91");
        crash.ready();
        crash.ask("will crash");
        assert_eq!(crash.expect("error")["sentence"], PI_EXITED);
        crash.end(1);
    }
}
