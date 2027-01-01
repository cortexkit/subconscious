//! `unfinished` of `ck stack status`: what a setup left undone, looked up at a later
//! time, and what another `ck setup --stream` does about it. The computer is a folder
//! of the test, and one stand-in for the service answers both commands.

use super::*;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Answers a request by its name, as often and in whatever order it comes.
pub(super) type Answers = Arc<dyn Fn(&str, &Value) -> Option<Value> + Send + Sync>;

pub(super) struct Service {
    pub(super) connection: PathBuf,
    asked: Arc<Mutex<Vec<String>>>,
    _folder: TempDir,
}

impl Service {
    pub(super) async fn start(name: &str, answers: Answers) -> Self {
        use subc_transport::connection_file;
        let folder = TempDir::new(name);
        let connection = folder.join("subc-conn.json");
        let tcp = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let info = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: Some(PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: std::net::Ipv4Addr::LOCALHOST.to_string(),
                port: tcp.local_addr().unwrap().port(),
            }],
            key: generate_key().unwrap(),
            daemon_id: generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "stand-in".into(),
        };
        // Settings are read over the socket that only this account reaches.
        let socket = folder.join("s.sock");
        let unix = tokio::net::UnixListener::bind(&socket).unwrap();
        connection_file::write_atomic_with_local_endpoint(
            &connection,
            &info,
            Some(&connection_file::LocalEndpoint::Unix { path: socket }),
        )
        .unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let service = (info, answers, Arc::clone(&asked));
        tokio::spawn({
            let service = service.clone();
            async move {
                while let Ok((stream, _)) = tcp.accept().await {
                    tokio::spawn(serve(stream, service.clone()));
                }
            }
        });
        tokio::spawn(async move {
            while let Ok((stream, _)) = unix.accept().await {
                tokio::spawn(serve(stream, service.clone()));
            }
        });
        Self {
            connection,
            asked,
            _folder: folder,
        }
    }

    pub(super) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin + Send,
    (info, answers, asked): (ConnectionInfo, Answers, Arc<Mutex<Vec<String>>>),
) {
    let known = subc_transport::authenticate_server(
        &mut stream,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        TIMEOUT,
    )
    .await;
    if known.is_err() {
        return;
    }
    while let Ok(Some(request)) = subc_transport::read_frame(&mut stream).await {
        if request.header.ty != FrameType::Request {
            continue;
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let name = body["op"].as_str().or(body["method"].as_str()).unwrap();
        asked.lock().unwrap().push(name.to_owned());
        let answer = if name == "route.open" {
            Some(json!({"op": "route.open", "route_channel": 42, "route_epoch": 7}))
        } else {
            answers(name, &body)
        };
        let (kind, answer) = match answer {
            // The service is there and never answers.
            Some(Value::Null) => continue,
            Some(answer) if answer.get("refuses").is_some() => {
                (FrameType::Error, answer["refuses"].clone())
            }
            Some(answer) => (FrameType::Response, answer),
            None => (
                FrameType::Error,
                json!({"code": "unknown_control_op", "message": "not in this test"}),
            ),
        };
        let frame = Frame::build_with_version(
            request.header.ver,
            kind,
            request.header.flags,
            request.header.channel,
            request.header.epoch,
            request.header.corr,
            serde_json::to_vec(&answer).unwrap(),
        )
        .unwrap();
        if subc_transport::write_frame(&mut stream, &frame)
            .await
            .is_err()
        {
            return;
        }
    }
}

/// How the parts of the computer are that the service knows.
#[derive(Clone, Copy)]
struct State {
    locked: bool,
    level: Option<&'static str>,
    /// Somebody was asked for a safety level.
    asked: bool,
    /// The search models are on this computer.
    models: bool,
}

const GOOD: State = State {
    locked: false,
    level: Some("balanced"),
    asked: true,
    models: true,
};

fn answers(state: State) -> Answers {
    Arc::new(move |name, body| {
        Some(match name {
            "supervisor.list" => json!({"op": name, "generation": 1, "modules": []}),
            "restore.status" => json!({"op": name, "recent": []}),
            "supervisor.authorize_module_control" => json!({"op": name, "required": false}),
            "supervisor.health_probe" => {
                let mut report =
                    json!({"op": name, "module_id": body["module_id"], "status": "ok"});
                if state.locked && body["module_id"] == "claustrum" {
                    report["status"] = json!("degraded");
                    report["metrics"] = json!({"locked": "password_needed"});
                }
                report
            }
            "server.describe" => json!({"op": name, "subc_ops": [
                "config.safety_question", "config.safety_asked",
            ]}),
            "config.safety_levels" => json!({
                "op": name, "stamped": false, "matches": state.level, "nearest": "open",
                "differs": [], "entries": [{
                    "module_id": "daemon", "display_name": "CortexKit service",
                    "path": "/settings_changes", "current": "no_prompt",
                    "matched_levels": ["open"], "levels": {},
                }],
            }),
            "config.safety_question" => json!({"op": name, "asked": state.asked, "texts": {}}),
            "config.safety_asked" => json!({"op": name, "asked": true}),
            "config.status" => protection_status(true, Some(1)),
            "callosum.devices_read" => {
                json!({"hub": null, "self": {"fingerprint": "local"}, "devices": []})
            }
            "models.catalog" => json!({"models": [{
                "id": "qwen3-embedding-0.6b", "name": "Qwen3 Embedding 0.6B", "task": "embed",
                "download_bytes": 1203010848,
                "install_state": if state.models { "installed" } else { "not_installed" },
                "backends": [{"runnable": true}],
            }]}),
            _ => return None,
        })
    })
}

fn protection_status(on: bool, since_ms: Option<u64>) -> Value {
    json!({"op": "config.status", "status": {
        "state": if on { "stamped" } else { "unstamped" },
        "approval": {"on": on, "since_ms": since_ms},
    }})
}

fn protection_answers(turned_off: bool, standard: bool) -> Answers {
    const DIGEST: &str = "sha256:0a139b1c92dc2f20e91d7bc0dcc2db023c72729474779ca63472774518e6e3a1";
    let on = AtomicBool::new(false);
    let other = answers(GOOD);
    Arc::new(move |name, body| {
        Some(match name {
            "config.status" => {
                let on = on.load(Ordering::Relaxed);
                protection_status(on, (on || turned_off).then_some(1))
            }
            "config.stamp" => json!({"op": name, "view": {
                "digest": DIGEST,
                "standard": standard,
                "not_standard": if standard { json!([]) } else { json!([{
                    "code": "entry_differs", "message": "A settings file differs from what setup writes."
                }]) },
            }}),
            "config.plan_discard" => {
                assert_eq!(body["digest"], DIGEST);
                json!({"op": name})
            }
            "config.apply" => {
                assert_eq!(body["digest"], DIGEST);
                assert!(standard && !turned_off);
                on.store(true, Ordering::Relaxed);
                json!({"op": name, "generation": 1})
            }
            _ => return other(name, body),
        })
    })
}

struct Computer {
    fixture: SetupFixture,
    index: SignedIndex,
}

impl Computer {
    /// An installed computer where setup can add Local AI Engine.
    fn new(name: &str) -> Self {
        Self::with_index(name, |fixture| {
            serve_signed_index(|base| synapse_index(base, fixture, true))
        })
    }

    fn with_index(name: &str, index: impl FnOnce(&SetupFixture) -> SignedIndex) -> Self {
        let fixture = installed(name);
        let index = index(&fixture);
        let computer = Self { fixture, index };
        computer.write(
            "etc/os-release",
            "NAME=\"Debian GNU/Linux\"\nID=debian\nVERSION_ID=\"12\"\n",
        );
        computer.write("proc/sys/kernel/yama/ptrace_scope", "1\n");
        computer.recovery_key(r#""recovery_key_id":"0123456789abcdef0123456789abcdef""#);
        computer.code_tools("printf '{\"schema\":\"ck.doctor-check/v1\",\"findings\":[]}\\n'");
        computer
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.fixture._root.path().join("system").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn program(&self, name: &str) -> PathBuf {
        self.fixture.data_home.join("cortexkit/bin").join(name)
    }

    /// The vault's program, which notes each look at its status. `differs` replaces
    /// members of an answer that otherwise says that there is no key anywhere.
    fn recovery_key(&self, differs: &str) {
        self.vault_status(differs, "secret-service");
    }

    fn vault_status(&self, differs: &str, key_source: &str) {
        let mut status = json!({
            "recovery_key_id": null, "recovery_change_pending": false,
            "fleet_recovery_key_id": null, "fleet_recovery_key_conflict": false,
        });
        let differs: Value = serde_json::from_str(&format!("{{{differs}}}")).unwrap();
        for (name, value) in differs.as_object().unwrap() {
            status[name] = value.clone();
        }
        write_executable(
            &self.program("ck-auth"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = status ]; then echo x >>'{}'; echo '{status}'; exit 0; fi\nif [ \"$1 $2\" = 'key status' ]; then echo '{{\"key_source\":\"{key_source}\",\"open\":true}}'; exit 0; fi\nif [ \"$1 $3\" = 'grant reserved:aft' ] && [ -f '{}' ]; then rm '{}'; echo granted; exit 0; fi\nexec '{}' \"$@\"\n",
                self.status_looks().display(),
                self.grant_missing().display(),
                self.grant_missing().display(),
                env!("CARGO_BIN_EXE_vault-cli-fixture"),
            ),
        );
    }

    fn status_looks(&self) -> PathBuf {
        self.fixture._root.path().join("status-looks")
    }

    fn grant_missing(&self) -> PathBuf {
        self.fixture._root.path().join("grant-missing")
    }

    fn code_tools(&self, check: &str) {
        write_executable(
            &self.program("ck-aft"),
            &format!("#!/bin/sh\n[ \"$1 $2\" = 'doctor check' ] || exit 2\n{check}\n"),
        );
    }

    fn bubblewrap_is_missing(&self) {
        self.code_tools(
            r#"printf '{"schema":"ck.doctor-check/v1","findings":[{"id":"sandbox.bubblewrap_unavailable","severity":"warning","summary":"Commands are not kept within their limits","evidence":[],"fix":{"class":"none","needs_stop":false},"setup_step":{"id":"aft.bubblewrap"}}]}\n'"#,
        );
    }

    fn command(&self, prompt: &str, service: Option<&Service>, args: &[&str]) -> Command {
        let mut command = stream_command(&self.fixture, &self.index, args);
        command
            .env(
                "CK_TEST_SYSTEM_ROOT",
                self.fixture._root.path().join("system"),
            )
            .env("CK_TEST_OPERATOR_PROMPT", prompt)
            .env("CK_TEST_OPERATOR_PROMPT_INSTALL", "must not run");
        if let Some(service) = service {
            command
                .env("SUBC_CONNECTION_FILE", &service.connection)
                .env_remove("CK_TEST_SERVICE_WAIT_MS");
        }
        command
    }

    fn status(&self, prompt: &str, service: Option<&Service>) -> Vec<Value> {
        let unfinished = self.unfinished(prompt, service);
        unfinished
            .as_array()
            .unwrap_or_else(|| panic!("no list: {unfinished}"))
            .clone()
    }

    /// The list, or null when `ck` can't say whether anything is missing.
    fn unfinished(&self, prompt: &str, service: Option<&Service>) -> Value {
        let output = self
            .command(prompt, service, &["stack", "status", "--json"])
            .output()
            .unwrap();
        assert_exit(&output, 0);
        let mut report: Value = serde_json::from_slice(&output.stdout).unwrap();
        report["unfinished"].take()
    }

    /// Another run, as the app starts it, in which nobody answers anything but
    /// the opening question.
    fn stream(&self, prompt: &str, service: Option<&Service>) -> Vec<Value> {
        self.stream_with(prompt, service, &["setup", "--stream", "--first-computer"])
    }

    fn stream_with(&self, prompt: &str, service: Option<&Service>, args: &[&str]) -> Vec<Value> {
        self.recorded_stream(prompt, service, args, None)
    }

    fn recorded_stream(
        &self,
        prompt: &str,
        service: Option<&Service>,
        args: &[&str],
        sample: Option<&str>,
    ) -> Vec<Value> {
        let mut run = SetupRun::new(&mut self.command(prompt, service, args));
        loop {
            let event = run.next();
            match (event["type"].as_str().unwrap(), event["kind"].as_str()) {
                ("question", Some("confirm_plan")) => run.answer(&event, Some(0)),
                ("question", _) => run.answer(&event, None),
                ("secret_needed", _) => {
                    run.send(json!({"type":"secret", "id":event["id"], "words":null}));
                }
                ("summary", _) => return run.finish(0, sample),
                ("end", _) => panic!("ended early: {:?}\n{}", run.captured, run.log()),
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_run_opens_with_its_administrator_points() {
    let computer = Computer::with_index("setup-open-points", |_| {
        serve_signed_index(|base| setup_index(base, None))
    });
    let service = Service::start("setup-open", answers(GOOD)).await;
    computer.stream("ready", Some(&service));
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    computer.vault_status(
        r#""recovery_key_id":"0123456789abcdef0123456789abcdef""#,
        "password",
    );
    let left = computer.status("rule", Some(&service));
    assert_eq!(
        rows(&left),
        [
            ("operator_prompt", "Verify it's you", true),
            ("operator_prompt", "Saved keys", true),
        ]
    );

    let events = computer.recorded_stream(
        "rule",
        Some(&service),
        &["setup", "--stream", "--first-computer"],
        Some("resume-open-points"),
    );
    let plan = events.iter().find(|line| line["type"] == "plan").unwrap();
    assert_eq!(
        plan["opening"],
        json!([
            "CortexKit is installed. Still open:",
            "- Verify it's you",
            "- Saved keys",
        ]),
        "{plan:#?}"
    );
    let question = events
        .iter()
        .find(|line| line["type"] == "question")
        .unwrap();
    assert_eq!(question["kind"], "confirm_plan");
    assert_eq!(question["title"], "CortexKit is installed. Still open:");
    assert_eq!(question["choices"][0]["label"], "Continue");
    let summary = events
        .iter()
        .find(|line| line["type"] == "summary")
        .unwrap();
    assert_eq!(summary["unlock_after_restart"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_opens_with_the_administrator_points_before_asking_anything_else() {
    use super::super::vault_password::in_terminal;

    let computer = Computer::with_index("setup-open-terminal", |_| {
        serve_signed_index(|base| setup_index(base, None))
    });
    let service = Service::start("setup-page", answers(GOOD)).await;
    // Nothing is left to change, so only the open points need an answer.
    computer.stream("ready", Some(&service));
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    let command = computer.command("rule", Some(&service), &["setup", "--first-computer"]);
    let (code, shown) = in_terminal(&command, &[("Continue? [y/N]", "n\n")]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(
        confirmation_text(&shown),
        [
            STILL_OPEN,
            "- Verify it's you",
            "- Saved keys",
            "The other 5 parts are up to date.",
        ]
    );
    assert!(shown.contains("Nothing was changed."), "{shown}");
}

const STILL_OPEN: &str = "CortexKit is installed. Still open:";

fn confirmation_text(shown: &str) -> Vec<&str> {
    let (_, page) = shown.split_once("CortexKit setup").unwrap();
    let (page, _) = page.split_once("Continue? [y/N]").unwrap();
    page.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

/// The points that stand directly under the heading, before anything else.
fn open_points(page: &str) -> Vec<&str> {
    let (_, under) = page
        .split_once(STILL_OPEN)
        .unwrap_or_else(|| panic!("no heading: {page}"));
    under
        .lines()
        .skip(1)
        .map(str::trim)
        .take_while(|line| line.starts_with("- ") && !line.contains("  "))
        .collect()
}

/// Every page that the full screen showed, until it gave the terminal back.
fn pages(shown: &str) -> Vec<String> {
    let (on_screen, _) = shown
        .rsplit_once("\x1b[?1049l")
        .expect("the full screen closed");
    let mut terminal = vt100::Parser::new(40, 200, 0);
    on_screen
        .split_inclusive("\x1b[?25l")
        .map(|frame| {
            terminal.process(frame.as_bytes());
            terminal.screen().contents()
        })
        .collect()
}

/// An installed computer with two open points and a part that setup repairs.
fn with_open_points(name: &str) -> Computer {
    let computer =
        Computer::with_index(name, |_| serve_signed_index(|base| setup_index(base, None)));
    loosen_setup_binary_mode(&computer.fixture);
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    computer
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_run_in_a_terminal_asks_once_under_the_open_points() {
    use super::super::vault_password::in_terminal;

    let service = Service::start("setup-once", answers(GOOD)).await;
    let points = ["- Verify it's you", "- Saved keys"];

    let computer = with_open_points("setup-once-plain");
    let command = computer.command("rule", Some(&service), &["setup", "--first-computer"]);
    // Another question about the plan would never get its answer.
    let answers = [("Continue? [y/N]", "y\n"), ("Choose an answer [1]:", "2\n")];
    let (code, shown) = in_terminal(&command, &answers);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown.matches("Continue").count(), 1, "{shown}");
    assert_eq!(shown.matches(STILL_OPEN).count(), 1, "{shown}");
    let opening = [
        STILL_OPEN,
        points[0],
        points[1],
        "Setup will also change:",
        "- CortexKit: will repair",
        "The other 4 parts are up to date.",
    ];
    assert_eq!(confirmation_text(&shown), opening);

    let computer = with_open_points("setup-once-screen");
    let mut command = computer.command("rule", Some(&service), &["setup", "--first-computer"]);
    command.env("TERM", "xterm-256color");
    let answers = [
        ("Continue setup?", "\r"),
        ("that only an administrator can allow", "\x1b"),
        ("Press Enter to close", "\r"),
    ];
    let (code, shown) = in_terminal(&command, &answers);
    assert_eq!(code, 0, "{shown}");
    let pages = pages(&shown);
    let asks: Vec<_> = pages
        .iter()
        .filter(|page| page.contains("❯ Continue"))
        .collect();
    assert!(!asks.is_empty(), "{shown}");
    for page in &asks {
        assert!(page.contains("Continue setup?"), "{page}");
        for line in opening {
            assert!(page.contains(line), "{page}");
        }
        assert!(
            !page.contains("already current") && !page.contains("will configure"),
            "{page}"
        );
    }
    for page in pages.iter().filter(|page| page.contains(STILL_OPEN)) {
        assert_eq!(open_points(page), points, "{page}");
    }
}

/// The password comes before the plan is known, so the points stand above it
/// without a question of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_vault_asks_for_its_password_under_the_open_points() {
    use super::super::vault_password::in_terminal;

    for (name, screen) in [("plain", false), ("screen", true)] {
        let vault = TempDir::new(&format!("setup-locked-points-{name}-vault"));
        fs::write(vault.join("chosen"), "correct horse battery\n").unwrap();
        let open = vault.join("open");
        let service = Service::start(
            &format!("locked-{name}"),
            Arc::new(move |name, body| {
                answers(State {
                    locked: !open.exists(),
                    ..GOOD
                })(name, body)
            }),
        )
        .await;
        let computer = with_open_points(&format!("setup-locked-points-{name}"));
        let mut command = computer.command("rule", Some(&service), &["setup", "--first-computer"]);
        command.env("CK_TEST_VAULT_PASSWORD", vault.path());
        let mut steps = vec![("Password:", "correct horse battery\r")];
        if screen {
            command.env("TERM", "xterm-256color");
            steps.extend([("Continue setup?", "\x1b"), ("Press Enter to close", "\r")]);
        } else {
            steps.push(("Continue? [y/N]", "n\n"));
        }
        let (code, shown) = in_terminal(&command, &steps);
        assert_eq!(code, 0, "{shown}");
        let (before, after) = if screen {
            let pages = pages(&shown);
            let first = |text: &str| {
                let page = pages.iter().find(|page| page.contains(text));
                page.unwrap_or_else(|| panic!("{text}: {shown}")).clone()
            };
            (first("Password:"), first("Continue setup?"))
        } else {
            let (before, after) = shown.split_once("Password: ").unwrap();
            (before.to_owned(), after.to_owned())
        };
        assert_eq!(
            open_points(&before),
            [
                "- Your vault is locked since this computer started.",
                "- Verify it's you",
                "- Saved keys"
            ],
            "{shown}"
        );
        assert!(!before.contains("Continue"), "{before}");
        assert_eq!(open_points(&after), ["- Verify it's you", "- Saved keys"]);
    }
}

#[test]
fn the_app_question_stands_under_the_open_points() {
    use super::super::{setup_desktop_app::app_index, vault_password::in_terminal};

    let computer = Computer::with_index("setup-points-app", |_| app_index());
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    let mut command = computer.command("rule", None, &["setup", "--first-computer"]);
    command.env("CK_TEST_DESKTOP_COMPUTER", "present");
    let answers = [("Choose an answer [1]:", "2\n"), ("Continue? [y/N]", "n\n")];
    let (code, shown) = in_terminal(&command, &answers);
    assert_eq!(code, 0, "{shown}");
    let (before, after) = shown.split_once("Install the Alfonso app, too?").unwrap();
    let points = [
        "- Alfonso isn't installed.",
        "- Verify it's you",
        "- Saved keys",
    ];
    assert_eq!(open_points(before), points, "{shown}");
    assert!(!before.contains("Continue"), "{shown}");
    assert_eq!(open_points(after), points, "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_up_to_date_setup_opens_without_an_install_or_a_confirmation() {
    use super::super::vault_password::in_terminal;

    let computer = Computer::with_index("setup-open-current", |_| {
        serve_signed_index(|base| setup_index(base, None))
    });
    let service = Service::start("setup-current", answers(GOOD)).await;
    computer.stream("ready", Some(&service));
    let events = computer.stream("ready", Some(&service));
    let plan = events.iter().find(|line| line["type"] == "plan").unwrap();
    assert_eq!(
        plan["opening"],
        json!(["Everything is installed and up to date. Setup only checks it."]),
        "{plan:#?}\n{}",
        events[0]["log_path"]
            .as_str()
            .and_then(|path| fs::read_to_string(path).ok())
            .unwrap_or_default(),
    );
    assert!(events.iter().all(|line| line["kind"] != "confirm_plan"));
    let command = computer.command("ready", Some(&service), &["setup", "--first-computer"]);
    let (code, shown) = in_terminal(&command, &[]);
    assert_eq!(code, 0, "{shown}");
    assert!(
        shown.contains("Everything is installed and up to date. Setup only checks it.")
            && !shown.contains("Continue?")
            && !shown.contains("The other "),
        "{shown}"
    );
    let output = computer
        .command(
            "ready",
            Some(&service),
            &["setup", "--yes", "--first-computer"],
        )
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("Everything is installed and up to date. Setup only checks it.")
            && !stdout.contains("This installs"),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_says_at_its_end_that_nobody_is_signed_in() {
    const SIGN_IN: &str = "Nobody is signed in to a CortexKit account here. Your phone and your other computers need one: `ck account login --pair`";
    let computer = Computer::with_index("setup-signed-out", |_| {
        serve_signed_index(|base| setup_index(base, None))
    });
    // One that can't say it gets no advice.
    for (state, says) in [
        ("not_enrolled", true),
        ("connected", false),
        ("offline", false),
    ] {
        let good = answers(GOOD);
        let service = Service::start(
            "setup-account",
            Arc::new(move |name, body| match name {
                "callosum.devices_read" => Some(json!({
                    "hub": "self", "devices": [],
                    "self": {"fingerprint": "local", "rendezvous": state},
                })),
                _ => good(name, body),
            }),
        )
        .await;
        let args = ["setup", "--yes", "--first-computer"];
        let output = computer
            .command("ready", Some(&service), &args)
            .output()
            .unwrap();
        let shown = text(&output.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(shown.contains(SIGN_IN), says, "{state}: {shown}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_reports_a_permission_that_its_checks_restore() {
    let computer = Computer::with_index("setup-open-restored", |_| {
        serve_signed_index(|base| setup_index(base, None))
    });
    let service = Service::start("setup-restored", answers(GOOD)).await;
    computer.stream("ready", Some(&service));
    fs::write(computer.grant_missing(), "").unwrap();
    let events = computer.recorded_stream(
        "ready",
        Some(&service),
        &["setup", "--stream", "--first-computer"],
        Some("resume-check-restored-grant"),
    );
    assert!(!computer.grant_missing().exists());
    assert!(events.iter().all(|line| line["kind"] != "confirm_plan"));
    let summary = events
        .iter()
        .find(|line| line["type"] == "summary")
        .unwrap();
    assert_eq!(
        summary["repairs_found"],
        "Setup restored permissions to use the vault."
    );
}

/// `component`, `name` and `in_setup` of each entry.
fn rows(left: &[Value]) -> Vec<(&str, &str, bool)> {
    left.iter()
        .map(|row| {
            assert_eq!(row.as_object().unwrap().len(), 5, "{row}");
            let causes =
                cortexkit_causes::Causes::from_object(row).expect("unfinished row has causes");
            assert_eq!(causes.first().module.as_deref(), Some("ck"), "{row}");
            assert!(row["text"].as_str().unwrap().ends_with('.'), "{row}");
            (
                row["component"].as_str().unwrap(),
                row["name"].as_str().unwrap(),
                row["in_setup"].as_bool().unwrap(),
            )
        })
        .collect()
}

/// Whether the run says something about `component` that a person can act on: a row
/// that it works on, or a question.
fn takes_up(run: &[Value], component: &str) -> bool {
    let question = match component {
        "synapse" => "search_models",
        other => other,
    };
    let planned = run.iter().find(|line| line["type"] == "plan").unwrap()["parts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|part| part["component"] == component && part["action"] != "keep");
    planned || run.iter().any(|line| line["kind"] == question)
}

/// The rule behind `in_setup`: a second run takes up each entry that has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_run_takes_up_everything_that_has_in_setup() {
    let computer = Computer::new("unfinished-all");
    let state = State {
        level: None,
        asked: false,
        models: false,
        ..GOOD
    };
    let service = Service::start("unf-all", answers(state)).await;
    // The first run installs Local AI Engine, and the person leaves every question.
    computer.stream("ready", Some(&service));

    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    computer.bubblewrap_is_missing();
    let left = computer.status("rule", Some(&service));
    assert_eq!(
        rows(&left),
        [
            ("operator_prompt", "Verify it's you", true),
            ("operator_prompt", "Saved keys", true),
            ("operator_prompt", "Limits for commands", true),
            ("safety_level", "Safety level", true),
            ("synapse", "Local AI Engine", true),
        ],
        "{left:#?}"
    );
    let again = computer.stream("rule", Some(&service));
    for (component, name, _) in rows(&left) {
        assert!(takes_up(&again, component), "{name}: {again:#?}");
    }
    let page = again
        .iter()
        .find(|line| line["kind"] == "operator_prompt")
        .unwrap();
    assert_eq!(
        page["title"],
        "Three things that only an administrator can allow"
    );
    // Setup's last word about the page is made of the same sentences.
    let not_now = again
        .iter()
        .find(|line| line["state"] == "not_now")
        .unwrap();
    for text in [&left[1]["text"], &left[2]["text"]] {
        assert!(
            not_now["text"]
                .as_str()
                .unwrap()
                .contains(text.as_str().unwrap()),
            "{text} isn't in {not_now}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfinished_settings_protection_is_reported_and_setup_stream_turns_it_on() {
    let computer = Computer::with_index("unfinished-settings-protection", |_| {
        serve_signed_index(|base| setup_index(base, None))
    });
    let service = Service::start("unf-protection", protection_answers(false, true)).await;
    let left = computer.status("ready", Some(&service));
    assert_eq!(
        rows(&left),
        [("settings_protection", "Settings protection", true)]
    );
    assert_eq!(left[0]["text"], "Settings protection isn't on yet.");
    assert_eq!(
        left[0]["causes"][0]["code"],
        "unfinished_settings_protection"
    );
    let asked = service.asked();
    assert!(
        asked.iter().any(|op| op == "config.plan_discard"),
        "{asked:?}"
    );
    assert!(!asked.iter().any(|op| op == "config.apply"), "{asked:?}");

    let again = computer.stream_with("ready", Some(&service), &["setup", "--stream"]);
    let plan = again.iter().find(|line| line["type"] == "plan").unwrap();
    assert!(plan["opening"]
        .as_array()
        .unwrap()
        .contains(&json!("- Settings protection isn't on yet.")));
    let summary = again.iter().find(|line| line["type"] == "summary").unwrap();
    assert_eq!(
        summary["settings_protection"],
        json!({"state": "on"}),
        "requests: {:?}\n{}",
        service.asked(),
        summary["log_path"]
            .as_str()
            .and_then(|path| fs::read_to_string(path).ok())
            .unwrap_or_default(),
    );
    assert!(computer.status("ready", Some(&service)).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfinished_settings_protection_does_not_report_when_somebody_turned_it_off() {
    let computer = Computer::new("unfinished-protection-off");
    let service = Service::start("unf-prot-off", protection_answers(true, true)).await;
    assert!(computer.status("ready", Some(&service)).is_empty());
    let asked = service.asked();
    assert!(asked.iter().any(|op| op == "config.status"), "{asked:?}");
    assert!(!asked.iter().any(|op| op == "config.stamp"), "{asked:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfinished_settings_protection_does_not_report_a_nonstandard_installation() {
    let computer = Computer::new("unfinished-protection-nonstandard");
    let service = Service::start("unf-prot-custom", protection_answers(false, false)).await;
    assert!(computer.status("ready", Some(&service)).is_empty());
    let asked = service.asked();
    assert!(asked.iter().any(|op| op == "config.stamp"), "{asked:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfinished_settings_protection_does_not_report_when_nobody_can_be_asked() {
    let computer = Computer::new("unfinished-protection-no-prompt");
    let service = Service::start("unf-prot-prompt", protection_answers(false, true)).await;
    let left = computer.status("password", Some(&service));
    assert_eq!(rows(&left), [("operator_prompt", "Verify it's you", false)]);
    let asked = service.asked();
    assert!(asked.iter().any(|op| op == "config.status"), "{asked:?}");
    assert!(!asked.iter().any(|op| op == "config.stamp"), "{asked:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_left_where_everything_is_set_up_or_was_declined() {
    let computer = Computer::new("unfinished-none");
    let service = Service::start("unf-none", answers(GOOD)).await;
    assert_eq!(computer.status("ready", Some(&service)), [] as [Value; 0]);
    let asked = service.asked();
    assert!(asked.iter().any(|op| op == "config.status"), "{asked:?}");
    assert!(!asked.iter().any(|op| op == "config.stamp"), "{asked:?}");
    // Somebody was asked for a level and chose none.
    let declined = State {
        level: None,
        ..GOOD
    };
    let service = Service::start("unf-declined", answers(declined)).await;
    assert_eq!(computer.status("ready", Some(&service)), [] as [Value; 0]);
    // Nothing that setup does changes these two.
    let without = computer.fixture._root.path().join("system/proc");
    fs::remove_dir_all(without).unwrap();
    assert_eq!(computer.status("ready", Some(&service)), [] as [Value; 0]);
    let output = computer
        .command("ready", Some(&service), &["stack", "status"])
        .output()
        .unwrap();
    assert!(!text(&output.stdout).contains("Not finished yet"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_vaults_own_matters_are_done_elsewhere() {
    let computer = Computer::new("unfinished-vault");
    let service = Service::start("unf-vault", answers(GOOD)).await;
    for (differs, starts, command) in [
        (
            "",
            "This computer has no recovery key yet",
            "ck auth recovery-key create",
        ),
        (
            r#""fleet_recovery_key_id":"fedcba9876543210fedcba9876543210""#,
            "This computer has no recovery key yet",
            "ck auth recovery-key import --expect-id fedcba9876543210fedcba9876543210",
        ),
        (
            r#""recovery_change_pending":true"#,
            "A recovery key change isn't finished yet.",
            "ck auth status",
        ),
        (
            r#""fleet_recovery_key_conflict":true"#,
            "Your computers keep different recovery keys.",
            "ck auth status",
        ),
    ] {
        computer.recovery_key(differs);
        let left = computer.status("ready", Some(&service));
        assert_eq!(rows(&left), [("recovery_key", "Recovery key", false)]);
        let said = left[0]["text"].as_str().unwrap();
        assert!(said.starts_with(starts), "{said}");
        assert!(said.contains("Sign-ins & keys"), "{said}");
        let output = computer
            .command("ready", Some(&service), &["stack", "status"])
            .output()
            .unwrap();
        let shown = text(&output.stdout);
        let block = shown.split_once("Not finished yet:\n").unwrap().1;
        assert!(block.contains(&format!("Run `{command}`.")), "{shown}");
        assert!(!block.contains("ck setup"), "{shown}");
    }
    // The stream says where, and doesn't ask: the app makes the key itself.
    computer.recovery_key("");
    let run = computer.stream("ready", Some(&service));
    assert!(run
        .iter()
        .any(|line| line["type"] == "summary_note" && line["kind"] == "recovery_key"));
    assert!(run.iter().all(|line| line["type"] != "secret_needed"));

    // While it's locked, only that counts, and the stream can't open it.
    let locked = State {
        locked: true,
        ..GOOD
    };
    let service = Service::start("unf-locked", answers(locked)).await;
    let left = computer.status("ready", Some(&service));
    assert_eq!(rows(&left), [("claustrum", "Credential Vault", false)]);
    let args = ["setup", "--stream", "--first-computer"];
    let run = SetupRun::new(&mut computer.command("ready", Some(&service), &args));
    let run = run.finish(1, None);
    assert!(run.iter().any(|line| line["code"] == "vault_locked"));
}

/// Without a running service, the vault's program would look for the vault's key
/// itself, and the system could open a window for that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_service_the_vaults_program_is_not_started() {
    let computer = Computer::new("unfinished-offline");
    computer.recovery_key("");
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    let output = computer
        .command("rule", None, &["stack", "status", "--json"])
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        rows(report["unfinished"].as_array().unwrap()),
        [
            ("operator_prompt", "Verify it's you", true),
            ("operator_prompt", "Saved keys", true),
        ]
    );
    assert_eq!(
        report["unfinished"][0]["causes"][0]["code"],
        "unfinished_confirm_not_set_up"
    );
    assert_eq!(
        report["unfinished"][1]["causes"][0]["code"],
        "unfinished_vault_protection"
    );
    assert!(!computer.status_looks().exists());
    stack_vectors::sample("status-unfinished", output, 0, |stdout| stdout);
}

#[test]
fn a_quick_status_does_not_look_and_starts_no_module_program() {
    let computer = Computer::new("unfinished-quick");
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    let started = computer.fixture._root.path().join("started");
    computer.code_tools(&format!("echo x >'{}'", started.display()));
    for (arguments, looks) in [
        (&["stack", "status", "--quick", "--json"][..], false),
        (&["stack", "status", "--json"], true),
    ] {
        let output = computer.command("rule", None, arguments).output().unwrap();
        assert_exit(&output, 0);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        // Without a look nobody knows, and that is no "nothing is missing".
        assert_eq!(report["unfinished"].is_null(), !looks, "{report}");
        assert_eq!(started.exists(), looks);
    }
}

/// What is slow is left out, and the rest comes in time. Nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_look_ends_in_time_and_writes_nothing() {
    let computer = Computer::new("unfinished-slow");
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    let ended = computer.fixture._root.path().join("ended");
    computer.code_tools(&format!("sleep 20; echo x >'{}'", ended.display()));
    let service = Service::start(
        "unf-slow",
        Arc::new(|name, _| match name {
            "supervisor.list" => Some(json!({"op": name, "generation": 1, "modules": []})),
            _ => Some(Value::Null),
        }),
    )
    .await;
    let files = |root: &Path| vault_password::files(root);
    let before = (
        files(&computer.fixture.home),
        files(&computer.fixture.tools),
    );
    let started = Instant::now();
    let output = computer
        .command(
            "rule",
            Some(&service),
            &["stack", "status", "--json", "--timeout", "3"],
        )
        .output()
        .unwrap();
    let took = started.elapsed();
    assert_exit(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        rows(report["unfinished"].as_array().unwrap()),
        [
            ("operator_prompt", "Verify it's you", true),
            ("operator_prompt", "Saved keys", true),
        ]
    );
    // Three seconds for the look, and the rest for a slow computer. Neither the
    // module's 20 seconds nor a request's own limit would fit.
    assert!(took < Duration::from_secs(9), "it took {took:?}");
    assert_eq!(
        before,
        (
            files(&computer.fixture.home),
            files(&computer.fixture.tools)
        )
    );
    // It asked, and no request changes anything.
    let asked = service.asked();
    assert!(
        asked.contains(&"config.safety_levels".to_owned()),
        "{asked:?}"
    );
    for name in &asked {
        assert!(
            [
                "supervisor.list",
                "supervisor.health_probe",
                "config.safety_levels",
                "config.status",
            ]
            .contains(&name.as_str()),
            "{name}"
        );
    }
}

#[test]
fn a_setup_that_was_cut_off_is_finished_by_the_next_run() {
    let computer = Computer::new("unfinished-cut-off");
    let archive = stored_zip(&[
        ("ck-mc", b"#!/bin/sh\necho 'ck-mc ck-mc-alpha.22464bf2'\n"),
        ("THIRD-PARTY-NOTICES.md", b"A license notice."),
    ]);
    let index = serve_signed_index(|base| setup_index(base, Some(&archive)));
    let point = "program-placed-before-notices";
    install_crashes::kill_at(
        computer.fixture.command(&index, &["setup", "mc"]),
        &computer.fixture._root.path().join(point),
        point,
    );
    let left = computer.status("ready", None);
    assert_eq!(rows(&left), [("core", "CortexKit", true)], "{left:?}");

    // The app's button starts setup without naming a part.
    let mut run = SetupRun::new(&mut stream_command(
        &computer.fixture,
        &index,
        &["setup", "--stream", "--first-computer"],
    ));
    let plan = run.event("plan");
    assert!(plan["parts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|part| part["component"] == "core"));
    let question = run.question("confirm_plan");
    run.answer(&question, Some(0));
    loop {
        let event = run.next();
        match event["type"].as_str().unwrap() {
            "question" => run.answer(&event, None),
            "summary" => break,
            "end" => panic!("ended early: {:?}\n{}", run.captured, run.log()),
            _ => {}
        }
    }
    run.finish(0, None);
    // Without a service nobody can say more than that nothing is left of the
    // setup that was cut off.
    assert_eq!(computer.unfinished("ready", None), Value::Null);
    assert!(computer.program("ck-mc").is_file());
}

#[test]
fn a_vault_that_is_not_installed_is_in_the_next_plan() {
    let computer = Computer::new("unfinished-no-vault");
    for program in ["ck-auth", "ck-claustrum"] {
        fs::remove_file(computer.program(program)).unwrap();
    }
    let left = computer.status("ready", None);
    assert_eq!(rows(&left), [("claustrum", "Credential Vault", true)]);
    let args = ["setup", "--stream", "--first-computer"];
    let mut run = SetupRun::new(&mut computer.command("ready", None, &args));
    let plan = run.event("plan");
    assert!(takes_up(&[plan], "claustrum"));
}

/// The block at the end of the command, word by word.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_says_the_same_in_one_block() {
    let computer = Computer::new("unfinished-terminal");
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    let state = State {
        level: None,
        asked: false,
        locked: true,
        ..GOOD
    };
    let service = Service::start("unf-terminal", answers(state)).await;
    let output = computer
        .command("rule", Some(&service), &["stack", "status"])
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let shown = text(&output.stdout);
    assert!(
        shown.ends_with(
            "
Not finished yet:
- Credential Vault: Your vault is locked since this computer started. Run `ck auth unlock`.
- Verify it's you: CortexKit can't ask whether it's you on this computer, so nobody can confirm anything here.
- Saved keys: Your Fonsos' commands can't use your saved keys.
- Safety level: No safety level is chosen yet, so only each module's own settings limit what your Fonsos do.
To finish the rest, run `ck setup`.
"
        ),
        "{shown}"
    );
}

/// `ck stack status` before anything was set up.
#[test]
fn a_computer_without_an_installation_has_no_list_of_what_is_unfinished() {
    let computer = Computer {
        fixture: SetupFixture::fresh("unfinished-fresh"),
        index: serve_signed_index(|base| setup_index(base, None)),
    };
    computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
    assert_eq!(computer.unfinished("rule", None), Value::Null);
}
