//! Setup's last part: "Verify it's you" on Linux. The test CLI pretends the
//! computer's state and what the administrator's password window did.

use super::*;

/// Run a full setup that has nothing else to do. Every other question is left
/// as it is.
fn run(
    fixture: &SetupFixture,
    state: &str,
    window: &str,
    choice: Option<usize>,
    sample: Option<&str>,
) -> Vec<Value> {
    let index = serve_signed_index(|base| setup_index(base, None));
    let mut command = stream_command(fixture, &index, &["setup", "--stream", "--first-computer"]);
    command
        .env("CK_TEST_OPERATOR_PROMPT", state)
        .env("CK_TEST_OPERATOR_PROMPT_INSTALL", window);
    follow(command, choice, sample)
}

fn follow(mut command: Command, choice: Option<usize>, sample: Option<&str>) -> Vec<Value> {
    let mut run = SetupRun::new(&mut command);
    loop {
        let event = run.next();
        match (event["type"].as_str().unwrap(), event["kind"].as_str()) {
            ("question", Some("confirm_plan")) => run.answer(&event, Some(0)),
            ("question", Some("operator_prompt")) => run.answer(&event, choice),
            ("question", _) => run.answer(&event, None),
            ("secret_needed", _) => {
                run.send(json!({"type":"secret", "id":event["id"], "words":null}));
            }
            ("summary", _) => break,
            ("end", _) => panic!("ended early: {:?}", run.captured),
            _ => {}
        }
    }
    // Nothing is downloaded here, so every byte can be compared.
    let compare = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    run.finish_recording(0, sample, compare)
}

fn last_part(lines: &[Value]) -> Vec<(String, String)> {
    lines
        .iter()
        .filter(|line| line["type"] == "part" && line["component"] == "operator_prompt")
        .map(|line| {
            (
                line["state"].as_str().unwrap().to_owned(),
                line["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn states(lines: &[Value]) -> Vec<String> {
    last_part(lines)
        .into_iter()
        .map(|(state, _)| state)
        .collect()
}

fn planned(lines: &[Value]) -> Vec<&Value> {
    lines.iter().find(|line| line["type"] == "plan").unwrap()["parts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|part| part["component"] == "operator_prompt")
        .collect()
}

fn asked(lines: &[Value]) -> Vec<&Value> {
    lines
        .iter()
        .filter(|line| line["kind"] == "operator_prompt")
        .collect()
}

#[test]
fn setup_stream_asks_for_verify_its_you_last_and_waits_for_the_window() {
    let fixture = installed("setup-stream-operator-prompt");
    let lines = run(
        &fixture,
        "rule",
        "ok",
        Some(0),
        Some("operator-prompt-done"),
    );
    let planned = planned(&lines);
    assert_eq!(
        planned.len(),
        1,
        "an app drops a part that the plan didn't name"
    );
    assert_eq!(planned[0]["action"], "configure");
    let question = asked(&lines)[0];
    assert_eq!(question["leave"], "Not now");
    assert_eq!(question["choices"].as_array().unwrap().len(), 1);
    assert_eq!(question["body"].as_array().unwrap().len(), 3);
    assert_eq!(states(&lines), ["working", "done"]);
    let kinds: Vec<_> = lines
        .iter()
        .skip_while(|line| line["kind"] != "operator_prompt")
        .map(|line| line["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "question",
            "part",
            "prompt",
            "prompt_end",
            "part",
            "summary",
            "end"
        ]
    );
}

#[test]
fn setup_stream_not_now_and_a_closed_window_end_as_finished() {
    let fixture = installed("setup-stream-operator-prompt-not-now");
    let left = run(
        &fixture,
        "rule",
        "ok",
        None,
        Some("operator-prompt-not-now"),
    );
    assert_eq!(states(&left), ["not_now"]);
    assert!(left.iter().all(|line| line["type"] != "prompt"));
    let closed = run(
        &fixture,
        "old-rule",
        "closed",
        Some(0),
        Some("operator-prompt-closed-window"),
    );
    assert_eq!(states(&closed), ["working", "not_now"]);
}

#[test]
fn setup_stream_a_refused_administrator_or_a_missing_password_is_a_limit() {
    let fixture = installed("setup-stream-operator-prompt-limited");
    let refused = run(
        &fixture,
        "rule",
        "pkexec failed (exit status: 127)",
        Some(0),
        Some("operator-prompt-refused"),
    );
    assert_eq!(states(&refused), ["working", "limited"]);
    // Not the bare number: a path or an address in another line may contain it.
    assert!(refused
        .iter()
        .all(|line| !line.to_string().contains("status: 127")));
    let no_password = run(
        &fixture,
        "rule+password",
        "ok",
        Some(0),
        Some("operator-prompt-no-password"),
    );
    assert_eq!(states(&no_password), ["working", "limited"]);
    assert!(last_part(&no_password)[1].1.contains("has no password"));
    // With the rule in place there is nothing to ask, only something to say.
    for (state, word) in [("password", "has no password"), ("polkit", "polkit")] {
        let lines = run(&fixture, state, "ok", None, None);
        assert!(asked(&lines).is_empty());
        assert_eq!(planned(&lines).len(), 1);
        assert_eq!(states(&lines), ["limited"]);
        assert!(last_part(&lines)[0].1.contains(word));
    }
}

#[test]
fn setup_stream_says_nothing_when_the_check_is_ready() {
    let fixture = installed("setup-stream-operator-prompt-ready");
    let lines = run(&fixture, "ready", "ok", None, None);
    assert!(planned(&lines).is_empty() && asked(&lines).is_empty());
    assert!(states(&lines).is_empty());
}

#[test]
fn setup_yes_neither_asks_nor_installs_the_rule_but_says_how() {
    let fixture = installed("setup-yes-operator-prompt");
    let index = serve_signed_index(|base| setup_index(base, None));
    let output = stream_command(&fixture, &index, &["setup", "--yes"])
        .env("CK_TEST_OPERATOR_PROMPT", "rule")
        .env("CK_TEST_OPERATOR_PROMPT_INSTALL", "must not run")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(
        text.contains(
            "Verify it's you: not set up yet. Do it later with `ck setup operator-prompt`."
        ),
        "{text}"
    );
    assert!(!text.contains("must not run"));
}

/// `ck setup operator-prompt --stream`: this part without the rest of a setup.
#[cfg(target_os = "linux")]
mod alone {
    use super::super::{
        protection,
        unfinished::{Answers, Service},
    };
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    const ARGS: [&str; 3] = ["setup", "operator-prompt", "--stream"];

    /// A service that says `setup_required` for the first `old` looks, as one does
    /// that keeps what it read a moment ago. Settings protection isn't on yet.
    async fn service(name: &str, old: usize) -> Service {
        let looks = AtomicUsize::new(0);
        let answers: Answers = Arc::new(move |op, _| {
            if op == "server.describe" {
                let old = looks.fetch_add(1, Ordering::SeqCst) < old;
                let state = if old { "setup_required" } else { "ready" };
                return Some(
                    json!({"op": op, "operator_prompt": {"state": state, "message": "."}}),
                );
            }
            Some(protection::answer(op, Ok(()))).filter(|answer| answer.get("code").is_none())
        });
        Service::start(name, answers).await
    }

    fn command(fixture: &SetupFixture, service: &Service, state: &str, window: &str) -> Command {
        let index = serve_signed_index(|base| setup_index(base, None));
        let mut command = stream_command(fixture, &index, &ARGS);
        command
            .env("SUBC_CONNECTION_FILE", &service.connection)
            .env_remove("CK_TEST_SERVICE_WAIT_MS")
            .env("CK_TEST_OPERATOR_PROMPT", state)
            .env("CK_TEST_OPERATOR_PROMPT_INSTALL", window);
        command
    }

    fn kinds(lines: &[Value]) -> Vec<&str> {
        lines
            .iter()
            .map(|line| line["type"].as_str().unwrap())
            .collect()
    }

    fn only_row(lines: &[Value]) -> &Value {
        let plan = lines.iter().find(|line| line["type"] == "plan").unwrap();
        let rows = plan["parts"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{plan}");
        assert_eq!(rows[0]["component"], "operator_prompt");
        assert_eq!(plan["total_download_bytes"], 0);
        &rows[0]
    }

    fn protected(lines: &[Value]) -> &Value {
        let summary = lines.iter().find(|line| line["type"] == "summary");
        &summary.unwrap()["settings_protection"]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn it_ends_when_the_service_knows_and_protection_is_on() {
        let fixture = installed("operator-prompt-alone-done");
        let service = service("alone-done", 3).await;
        let lines = follow(
            command(&fixture, &service, "rule", "ok"),
            Some(0),
            Some("operator-prompt-alone-done"),
        );
        assert_eq!(
            kinds(&lines),
            [
                "start",
                "plan",
                "question",
                "part",
                "prompt",
                "prompt_end",
                "part",
                "summary",
                "end"
            ]
        );
        assert_eq!(lines[0]["mode"], "operator_prompt");
        assert_eq!(only_row(&lines)["action"], "configure");
        assert_eq!(states(&lines), ["working", "done"]);
        assert_eq!(protected(&lines), &json!({"state": "on"}));
        let asked = service.asked();
        let count = |name: &str| asked.iter().filter(|op| *op == name).count();
        assert_eq!(count("config.apply"), 1, "{asked:?}");
        // Three old answers, and the new one that the app would get next.
        assert_eq!(count("server.describe"), 4, "{asked:?}");
    }

    /// The question itself doesn't use the kept answer, so a service that is slow to
    /// look again changes nothing about the result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_service_that_does_not_look_again_holds_nobody_up() {
        let fixture = installed("operator-prompt-alone-slow");
        let service = service("alone-slow", usize::MAX).await;
        let started = std::time::Instant::now();
        let lines = follow(command(&fixture, &service, "rule", "ok"), Some(0), None);
        assert_eq!(states(&lines), ["working", "done"]);
        let took = started.elapsed();
        assert!(took >= Duration::from_secs(4), "it took {took:?}");
        assert!(took < Duration::from_secs(30), "it took {took:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn not_now_asks_for_no_password_and_ends_well() {
        let fixture = installed("operator-prompt-alone-not-now");
        let service = service("alone-not-now", 0).await;
        let lines = follow(
            command(&fixture, &service, "rule", "must not run"),
            None,
            Some("operator-prompt-alone-not-now"),
        );
        assert_eq!(
            kinds(&lines),
            ["start", "plan", "question", "part", "summary", "end"]
        );
        assert_eq!(states(&lines), ["not_now"]);
        assert_eq!(protected(&lines)["state"], "off");
        let asked = service.asked();
        assert!(!asked.iter().any(|op| op == "config.apply"), "{asked:?}");
        // The state is the old one, so there is nothing to wait for.
        assert!(!asked.iter().any(|op| op == "server.describe"), "{asked:?}");
    }

    /// The three ways in which it doesn't work differ in what the person can do next.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_account_that_is_no_administrator_gets_the_command_for_one() {
        let fixture = installed("operator-prompt-alone-not-admin");
        let service = service("alone-not-admin", 0).await;
        let refused = "pkexec failed (exit status: 127)";
        let lines = follow(
            command(&fixture, &service, "rule+not-admin", refused),
            Some(0),
            Some("operator-prompt-alone-needs-administrator"),
        );
        assert_eq!(states(&lines), ["working", "limited"]);
        let is_part = |line: &&Value| line["type"] == "part";
        let part = lines.iter().rfind(is_part).unwrap();
        assert_eq!(part["reason"], "needs_administrator");
        assert_eq!(
            part["text"],
            "Only an administrator of this computer can allow this. Ask one to do it."
        );
        let wanted = part["command"].as_str().unwrap();
        assert!(wanted.starts_with("sudo /bin/sh -c '\n"), "{wanted}");
        assert!(wanted.ends_with("computer now.\"\n'"), "{wanted}");

        // Somebody else could have typed a password into the window, so closing it is
        // "Not now". An administrator who mistyped can try again.
        for (state, window, end) in [
            ("rule+not-admin", "closed", "not_now"),
            ("rule", "closed", "not_now"),
            ("rule", refused, "limited"),
        ] {
            let lines = follow(command(&fixture, &service, state, window), Some(0), None);
            let part = lines.iter().rfind(is_part).unwrap();
            assert_eq!(part["state"], end, "{state}, {window}");
            assert!(part.get("command").is_none() && part.get("reason").is_none());
        }
    }

    /// `follow` expects the exit code 0.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_limit_is_no_error() {
        let fixture = installed("operator-prompt-alone-limited");
        let service = service("alone-limited", 0).await;
        let lines = follow(
            command(&fixture, &service, "rule", "pkexec failed"),
            Some(0),
            Some("operator-prompt-alone-limited"),
        );
        assert_eq!(states(&lines), ["working", "limited"]);
        assert!(!kinds(&lines).contains(&"error"));
        // Nothing that an administrator could allow helps an account without a password.
        let lines = follow(
            command(&fixture, &service, "password", "must not run"),
            None,
            None,
        );
        assert_eq!(only_row(&lines)["action"], "configure");
        assert!(asked(&lines).is_empty());
        assert_eq!(states(&lines), ["limited"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_asked_when_nothing_is_missing() {
        let fixture = installed("operator-prompt-alone-nothing");
        let service = service("alone-nothing", 0).await;
        let lines = follow(
            command(&fixture, &service, "ready", "must not run"),
            Some(0),
            Some("operator-prompt-alone-nothing-missing"),
        );
        assert_eq!(kinds(&lines), ["start", "plan", "part", "summary", "end"]);
        assert_eq!(only_row(&lines)["action"], "keep");
        assert_eq!(
            last_part(&lines),
            [(
                "done".to_owned(),
                "Everything is set up here already.".to_owned()
            )]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_setup_that_has_not_finished_comes_first() {
        let service = service("alone-unfinished", 0).await;
        let refused = |fixture: &SetupFixture| {
            let mut command = command(fixture, &service, "rule", "must not run");
            let lines = SetupRun::new(&mut command).finish(1, None);
            assert_eq!(kinds(&lines), ["start", "error", "end"]);
            assert_eq!(lines[0]["mode"], "operator_prompt");
            assert_eq!(lines[1]["code"], "not_installed");
            assert_eq!(lines[1]["retry"], false);
            assert_eq!(
                app_text_problem(lines[1]["sentence"].as_str().unwrap()),
                None
            );
        };
        refused(&SetupFixture::fresh("operator-prompt-alone-fresh"));

        let without_vault = installed("operator-prompt-alone-no-vault");
        fs::remove_file(without_vault.data_home.join("cortexkit/bin/ck-auth")).unwrap();
        refused(&without_vault);

        let cut_off = installed("operator-prompt-alone-cut-off");
        let archive = stored_zip(&[
            ("ck-mc", b"#!/bin/sh\necho 'ck-mc ck-mc-alpha.22464bf2'\n"),
            ("THIRD-PARTY-NOTICES.md", b"A license notice."),
        ]);
        let index = serve_signed_index(|base| setup_index(base, Some(&archive)));
        let point = "program-placed-before-notices";
        install_crashes::kill_at(
            cut_off.command(&index, &["setup", "mc"]),
            &cut_off._root.path().join(point),
            point,
        );
        refused(&cut_off);
        assert_eq!(service.asked(), [] as [String; 0]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_ends_it_at_the_question() {
        let fixture = installed("operator-prompt-alone-stop");
        let service = service("alone-stop", 0).await;
        let mut run = SetupRun::new(&mut command(&fixture, &service, "rule", "must not run"));
        run.question("operator_prompt");
        run.send(json!({"type": "stop"}));
        let lines = run.finish(130, None);
        assert_eq!(
            kinds(&lines),
            ["start", "plan", "question", "stopping", "end"]
        );
    }
}

/// Alfonso and the setting it needs, on a computer that is only a folder.
#[cfg(target_os = "linux")]
mod alfonso {
    use super::*;
    use setup_desktop_app::{app_index, APP};

    const VALUE: &str = "proc/sys/kernel/yama/ptrace_scope";
    const FILE: &str = "etc/sysctl.d/60-cortexkit.conf";

    struct Computer {
        fixture: SetupFixture,
        index: SignedIndex,
    }

    impl Computer {
        /// `value` is what the kernel says; `None` has no such setting.
        fn new(name: &str, value: Option<&str>) -> Self {
            let computer = Self {
                fixture: installed(name),
                index: app_index(),
            };
            fs::create_dir_all(computer.path("etc/sysctl.d")).unwrap();
            if let Some(value) = value {
                computer.write(VALUE, value);
            }
            computer
        }

        /// Alfonso was installed by a setup that nobody answered.
        fn with_app(name: &str, value: Option<&str>) -> (Self, String) {
            let computer = Self::new(name, value);
            let output = computer
                .command("ready", "must not run", &["setup", APP, "--yes"])
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            assert_eq!(output.status.code(), Some(0), "{text}");
            assert!(!computer.path(FILE).exists());
            (computer, text)
        }

        fn path(&self, path: &str) -> PathBuf {
            self.fixture._root.path().join("system").join(path)
        }

        fn write(&self, path: &str, text: &str) {
            fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
            fs::write(self.path(path), text).unwrap();
        }

        fn value(&self) -> String {
            fs::read_to_string(self.path(VALUE)).unwrap()
        }

        fn command(&self, state: &str, window: &str, args: &[&str]) -> Command {
            let mut command = stream_command(&self.fixture, &self.index, args);
            command
                .env("CK_TEST_SYSTEM_ROOT", self.path(""))
                .env("CK_TEST_OPERATOR_PROMPT", state)
                .env("CK_TEST_OPERATOR_PROMPT_INSTALL", window);
            command
        }

        fn stream(
            &self,
            state: &str,
            window: &str,
            choice: Option<usize>,
            sample: Option<&str>,
        ) -> Vec<Value> {
            let command = self.command(state, window, &["setup", "--stream", "--first-computer"]);
            follow(command, choice, sample)
        }
    }

    fn text_of(question: &Value) -> String {
        question["body"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn one_password_allows_the_rule_and_alfonsos_setting() {
        let (computer, _) = Computer::with_app("setup-stream-alfonso-both", Some("0\n"));
        computer.write("etc/sysctl.d/50-other.conf", "kernel.sysrq = 0\n");
        let lines = computer.stream("rule", "ok", Some(0), Some("operator-prompt-with-alfonso"));
        let asked = asked(&lines);
        assert_eq!(asked.len(), 1);
        let text = text_of(asked[0]);
        assert!(text.contains("pairing a phone"));
        assert!(text.contains("saved keys") && text.contains("window stays empty"));
        // The page is only about what the person gets. What changes besides stands in
        // the result.
        assert!(last_part(&lines)[1]
            .1
            .contains("A debugger now needs administrator rights"));
        assert_eq!(
            lines.iter().filter(|line| line["type"] == "prompt").count(),
            1
        );
        assert_eq!(states(&lines), ["working", "done"]);
        assert_eq!(computer.value(), "1\n");
        let file = fs::read_to_string(computer.path(FILE)).unwrap();
        assert!(file.starts_with("# Written by CortexKit"));
        assert!(file.ends_with("\nkernel.yama.ptrace_scope = 1\n"));
        let other = fs::read_to_string(computer.path("etc/sysctl.d/50-other.conf")).unwrap();
        assert_eq!(other, "kernel.sysrq = 0\n");
        // The next run finds nothing to do.
        assert!(planned(&computer.stream("ready", "must not run", None, None)).is_empty());
    }

    #[test]
    fn not_now_leaves_the_setting_and_says_what_that_means() {
        let (computer, _) = Computer::with_app("setup-stream-alfonso-not-now", Some("0\n"));
        let lines = computer.stream(
            "ready",
            "must not run",
            None,
            Some("operator-prompt-alfonso-not-now"),
        );
        assert!(!text_of(asked(&lines)[0]).contains("pairing a phone"));
        assert_eq!(states(&lines), ["not_now"]);
        assert_eq!(
            last_part(&lines)[0].1,
            "Not set up yet. Your Fonsos' commands can't use your saved keys, and Alfonso's window stays empty."
        );
        assert_eq!(computer.value(), "0\n");
        assert!(!computer.path(FILE).exists());
    }

    #[test]
    fn a_change_that_does_not_last_is_no_success() {
        let (computer, _) = Computer::with_app("setup-stream-alfonso-limited", Some("0\n"));
        let kept_off = computer.stream("ready", "setting-has-no-effect", Some(0), None);
        assert_eq!(states(&kept_off), ["working", "limited"]);
        assert!(last_part(&kept_off)[1].1.contains("didn't keep the change"));
        let refused = computer.stream("ready", "pkexec failed", Some(0), None);
        assert!(last_part(&refused)[1].1.contains("didn't allow the change"));
        computer.write(
            "etc/sysctl.d/99-debug.conf",
            "kernel.yama.ptrace_scope = 0\n",
        );
        let reset = computer.stream("ready", "ok", Some(0), None);
        assert_eq!(states(&reset), ["working", "limited"]);
        assert!(last_part(&reset)[1]
            .1
            .contains("until this computer restarts"));
    }

    /// Installing only Alfonso asks as well, because it couldn't work otherwise.
    #[test]
    fn installing_alfonso_alone_asks_for_its_setting() {
        let computer = Computer::new("setup-stream-alfonso-alone", Some("0\n"));
        let command = computer.command("ready", "ok", &["setup", "--stream", APP]);
        let lines = follow(command, Some(0), None);
        assert_eq!(planned(&lines).len(), 1);
        assert_eq!(states(&lines), ["working", "done"]);
        assert_eq!(computer.value(), "1\n");
    }

    #[test]
    fn nobody_is_asked_without_a_reason_or_without_a_way() {
        // The setting is on already.
        let (computer, text) = Computer::with_app("setup-stream-alfonso-on", Some("1\n"));
        assert!(!text.contains("operator-prompt"), "{text}");
        assert!(planned(&computer.stream("ready", "must not run", None, None)).is_empty());
        // A kernel without the setting, on a computer without Alfonso.
        let computer = Computer::new("setup-stream-server-no-yama", None);
        assert!(planned(&computer.stream("ready", "must not run", None, None)).is_empty());
        let output = computer
            .command("ready", "must not run", &["setup", "operator-prompt"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Alfonso"));
        // The same kernel with Alfonso: the person reads that Alfonso can't be
        // recognized, and isn't asked anything.
        let (computer, text) = Computer::with_app("setup-stream-alfonso-no-yama", None);
        assert!(text.contains("can't recognize Alfonso"), "{text}");
        let lines = computer.stream("ready", "must not run", None, None);
        assert!(asked(&lines).is_empty());
        assert_eq!(states(&lines), ["limited"]);
        assert!(last_part(&lines)[0].1.contains("can't recognize Alfonso"));
    }

    /// A server: nobody has Alfonso there, and commands need the setting all the same.
    #[test]
    fn without_alfonso_the_setting_is_offered_for_saved_keys() {
        let computer = Computer::new("setup-stream-server", Some("0\n"));
        let left = computer.stream(
            "ready",
            "must not run",
            None,
            Some("operator-prompt-saved-keys-not-now"),
        );
        assert_eq!(planned(&left).len(), 1);
        let page = text_of(asked(&left)[0]);
        assert!(page.contains("Let commands use your saved keys"), "{page}");
        assert_eq!(
            last_part(&left)[0].1,
            "Not set up yet. Your Fonsos' commands can't use your saved keys."
        );
        let refused = computer.stream("ready", "pkexec failed", Some(0), None);
        assert_eq!(states(&refused), ["working", "limited"]);
        let done = computer.stream("ready", "ok", Some(0), Some("operator-prompt-saved-keys"));
        assert_eq!(states(&done), ["working", "done"]);
        assert_eq!(computer.value(), "1\n");
        // Alfonso isn't there, so nothing speaks of it.
        for line in left.iter().chain(&refused).chain(&done) {
            let about = line["component"] == "operator_prompt"
                || line["kind"] == "operator_prompt"
                || line["type"] == "prompt";
            assert!(!about || !line.to_string().contains("Alfonso"), "{line}");
        }
        assert!(planned(&computer.stream("ready", "must not run", None, None)).is_empty());
    }

    /// The same on the command line, without a terminal.
    #[test]
    fn a_server_without_a_terminal_reads_the_command_and_why() {
        let computer = Computer::new("setup-yes-server", Some("0\n"));
        let run = |args: &[&str]| {
            let output = computer
                .command("ready", "must not run", args)
                .output()
                .unwrap();
            let words = |bytes: &[u8]| {
                let text = String::from_utf8_lossy(bytes);
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            };
            let said = [words(&output.stdout), words(&output.stderr)];
            (output.status.code(), said)
        };
        let (code, [text, _]) = run(&["setup", "--yes"]);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("Saved keys: Your Fonsos' commands can't use your saved keys. Do it later with `ck setup operator-prompt`."), "{text}");
        let (code, [text, why]) = run(&["setup", "operator-prompt"]);
        assert_eq!(code, Some(1), "{text}");
        assert!(why.contains("Other programs on this computer may look into a running one. Until that's off, your Fonsos' commands can't use your saved keys."), "{why}");
        assert!(text.starts_with("sudo /bin/sh -c '"), "{text}");
        assert!(text.contains("/etc/sysctl.d/60-cortexkit.conf\""), "{text}");
        assert_eq!(computer.value(), "0\n");
    }

    #[test]
    fn without_a_terminal_setup_names_the_command_and_changes_nothing() {
        let (computer, text) = Computer::with_app("setup-yes-alfonso", Some("0\n"));
        assert!(
            text.contains("Alfonso and saved keys: Your Fonsos' commands can't use your saved keys, and Alfonso's window stays empty. Do it later with `ck setup operator-prompt`."),
            "{text}"
        );
        assert_eq!(computer.value(), "0\n");
        let output = computer
            .command("ready", "must not run", &["setup", "operator-prompt"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains("/etc/sysctl.d/60-cortexkit.conf\""), "{text}");
        let why = String::from_utf8_lossy(&output.stderr);
        assert!(why.contains("Afterwards a debugger needs `sudo`"), "{why}");
        assert!(!computer.path(FILE).exists());
    }

    #[test]
    fn removing_cortexkit_names_the_file_that_stays() {
        let (computer, _) = Computer::with_app("setup-uninstall-alfonso", Some("1\n"));
        let uninstall = |computer: &Computer| {
            let output = computer
                .command("ready", "must not run", &["setup", "--uninstall", "--yes"])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(0));
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        computer.write(FILE, "kernel.yama.ptrace_scope = 1\n");
        let text = uninstall(&computer);
        assert!(
            text.contains("Run: sudo rm /etc/sysctl.d/60-cortexkit.conf"),
            "{text}"
        );
        assert!(computer.path(FILE).exists());
        fs::remove_file(computer.path(FILE)).unwrap();
        assert!(!uninstall(&computer).contains("sudo rm"));
    }

    /// The setting counts for the whole computer. Without it, the other account's
    /// commands get no saved keys after the next restart.
    #[test]
    fn the_setting_stays_while_another_account_uses_cortexkit() {
        const KEPT: &str = "Kept, because another account on this computer uses CortexKit, too: /etc/sysctl.d/60-cortexkit.conf.";
        let actions = "usr/share/polkit-1/actions";
        let computer = Computer::new("setup-two-accounts", Some("1\n"));
        computer.write(FILE, "kernel.yama.ptrace_scope = 1\n");
        let said = |args: &[&str]| {
            let output = computer
                .command("ready", "must not run", args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let uid = rustix::process::getuid().as_raw();
        fs::create_dir_all(computer.path(actions)).unwrap();
        // Neither this account's own rule nor another program's file speaks for others.
        computer.write(
            &format!("{actions}/io.cortexkit.subc.elevate.u{uid}.policy"),
            "",
        );
        computer.write(&format!("{actions}/org.example.policy"), "");
        let remove = ["setup", "operator-prompt", "--uninstall"];
        let alone = said(&remove);
        assert!(alone.contains("60-cortexkit.conf'\n"), "{alone}");
        assert!(!alone.contains("Kept"), "{alone}");

        let other = format!("{actions}/io.cortexkit.subc.elevate.u{}.policy", uid + 1);
        computer.write(&other, "");
        assert_eq!(said(&remove), format!("# {KEPT}\n"));
        let text = said(&["setup", "--uninstall", "--yes"]);
        assert!(text.contains(KEPT), "{text}");
        let command = text.split("Run: sudo rm").nth(1).unwrap_or_default();
        assert!(!command.contains("60-cortexkit.conf"), "{text}");
        assert!(computer.path(FILE).exists());
    }
}

/// The packages that a module's doctor asks for. The computer is a folder of the
/// test: its `/etc/os-release`, stand-ins for the package tools, and a stand-in for
/// the module that looks whether the program and its rule are there.
#[cfg(target_os = "linux")]
mod packages {
    use super::*;

    const UBUNTU: &str = "NAME=\"Ubuntu\"\nID=ubuntu\nID_LIKE=debian\nVERSION_ID=\"24.04\"\n";
    const DEBIAN: &str = "NAME=\"Debian GNU/Linux\"\nID=debian\nVERSION_ID=\"12\"\n";
    const RULE: &str = "etc/apparmor.d/bwrap-userns-restrict";
    const STEP: &str = r#"{"id":"aft.bubblewrap"}"#;
    const INSTALLS: &str = "case $* in *download*) exit 0 ;; esac
echo x >\"$root/usr/bin/bwrap\"
mkdir -p \"$root/usr/share/apparmor/extra-profiles\"
echo rule >\"$root/usr/share/apparmor/extra-profiles/bwrap-userns-restrict\"";

    struct Computer {
        fixture: SetupFixture,
        index: SignedIndex,
    }

    impl Computer {
        fn new(name: &str, os_release: &str, step: &str) -> Self {
            Self::with_index(
                name,
                os_release,
                step,
                serve_signed_index(|base| setup_index(base, None)),
            )
        }

        fn with_index(name: &str, os_release: &str, step: &str, index: SignedIndex) -> Self {
            let computer = Self {
                fixture: installed(name),
                index,
            };
            computer.write("etc/os-release", os_release);
            fs::create_dir_all(computer.path("etc/apparmor.d")).unwrap();
            computer.write("proc/sys/kernel/yama/ptrace_scope", "1\n");
            computer.program("usr/bin/apt-get", INSTALLS);
            computer.program("usr/sbin/apparmor_parser", "touch \"$root/loaded\"");
            computer.module(step, "[ -e \"$root/usr/bin/bwrap\" ] && { [ -e \"$root/loaded\" ] || ! grep -q ubuntu \"$root/etc/os-release\"; }");
            computer
        }

        fn path(&self, path: &str) -> PathBuf {
            self.fixture._root.path().join("system").join(path)
        }

        fn write(&self, path: &str, text: &str) {
            fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
            fs::write(self.path(path), text).unwrap();
        }

        /// Shell text that finds this computer in `$root`.
        fn program(&self, path: &str, does: &str) {
            let root = self.path("");
            let name = path.rsplit('/').next().unwrap();
            fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
            write_executable(
                &self.path(path),
                &format!(
                    "#!/bin/sh\nroot='{}'\necho \"{name} $*\" >>\"$root/log\"\n{does}\n",
                    root.display()
                ),
            );
        }

        /// The module reports its finding until `works` succeeds.
        fn module(&self, step: &str, works: &str) {
            let member = if step.is_empty() {
                String::new()
            } else {
                format!(r#","setup_step":{step}"#)
            };
            let path = self.fixture.data_home.join("cortexkit/bin/ck-aft");
            write_executable(
                &path,
                &format!(
                    "#!/bin/sh
root='{}'
[ \"$1 $2\" = 'doctor check' ] || exit 2
finding='{{\"id\":\"sandbox.bubblewrap_unavailable\",\"severity\":\"warning\",\"summary\":\"Commands are not kept within their limits\",\"evidence\":[],\"fix\":{{\"class\":\"none\",\"needs_stop\":false}}{member}}}'
if {works}; then finding=; fi
printf '{{\"schema\":\"ck.doctor-check/v1\",\"findings\":[%s]}}\\n' \"$finding\"
",
                    self.path("").display()
                ),
            );
        }

        fn command(&self, state: &str, window: &str, args: &[&str]) -> Command {
            let mut command = stream_command(&self.fixture, &self.index, args);
            command
                .env("CK_TEST_SYSTEM_ROOT", self.path(""))
                .env("CK_TEST_PACKAGE_PATIENCE", "1")
                .env("CK_TEST_OPERATOR_PROMPT", state)
                .env("CK_TEST_OPERATOR_PROMPT_INSTALL", window);
            command
        }

        fn stream(&self, state: &str, choice: Option<usize>, sample: Option<&str>) -> Vec<Value> {
            follow(
                self.command(state, "ok", &["setup", "--stream", "--first-computer"]),
                choice,
                sample,
            )
        }

        fn run(&self, args: &[&str]) -> (Option<i32>, String) {
            let output = self
                .command("ready", "must not run", args)
                .output()
                .unwrap();
            (
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            )
        }

        /// What ran as administrator.
        fn log(&self) -> String {
            fs::read_to_string(self.path("log")).unwrap_or_default()
        }
    }

    fn body(lines: &[Value]) -> Vec<String> {
        asked(lines)[0]["body"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn only_bubblewrap_is_missing_and_the_app_sees_it_being_installed() {
        let computer = Computer::new("setup-stream-packages", UBUNTU, STEP);
        let lines = computer.stream("ready", Some(0), Some("operator-prompt-packages"));
        assert_eq!(planned(&lines).len(), 1);
        assert_eq!(
            asked(&lines)[0]["title"],
            "One thing that only an administrator can allow"
        );
        assert_eq!(body(&lines).len(), 3);
        let parts = last_part(&lines);
        assert_eq!(states(&lines), ["working", "working", "done"]);
        assert!(parts[1].1.starts_with("Installing bubblewrap."));
        // The password window is gone before the installation goes on.
        let place = |kind: &str, text: &str| {
            lines
                .iter()
                .position(|line| line["type"] == kind && line.to_string().contains(text))
                .unwrap()
        };
        assert!(place("prompt_end", "") < place("part", "Installing bubblewrap"));
        assert_eq!(fs::read_to_string(computer.path(RULE)).unwrap(), "rule\n");
        // The next run finds nothing to do.
        let again = computer.stream("ready", None, None);
        assert!(planned(&again).is_empty() && asked(&again).is_empty());
    }

    #[test]
    fn all_three_stand_on_one_page_with_one_password() {
        use setup_desktop_app::{app_index, APP};
        let computer = Computer::with_index("setup-stream-all-three", UBUNTU, STEP, app_index());
        assert_eq!(computer.run(&["setup", APP, "--yes"]).0, Some(0));
        computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
        let lines = computer.stream("rule", Some(0), Some("operator-prompt-all-three"));
        assert_eq!(
            asked(&lines)[0]["title"],
            "Three things that only an administrator can allow"
        );
        let body = body(&lines);
        assert_eq!(body.len(), 7);
        assert_eq!(body[5], "3. Keep commands within their limits");
        let prompts = lines.iter().filter(|line| line["type"] == "prompt");
        assert_eq!(prompts.count(), 1);
        assert_eq!(states(&lines), ["working", "working", "done"]);
        let value = fs::read_to_string(computer.path("proc/sys/kernel/yama/ptrace_scope"));
        assert_eq!(value.unwrap(), "1\n");
        assert!(computer.path("usr/bin/bwrap").exists());
    }

    /// Without the rest of a setup, the page is the same.
    #[test]
    fn everything_that_is_missing_stands_on_the_page_that_an_app_opens_alone() {
        let computer = Computer::new("operator-prompt-alone-packages", UBUNTU, STEP);
        computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
        let args = ["setup", "operator-prompt", "--stream"];
        let lines = follow(computer.command("rule", "ok", &args), Some(0), None);
        assert_eq!(
            asked(&lines)[0]["title"],
            "Three things that only an administrator can allow"
        );
        assert_eq!(states(&lines), ["working", "working", "done"]);
        let value = fs::read_to_string(computer.path("proc/sys/kernel/yama/ptrace_scope"));
        assert_eq!(value.unwrap(), "1\n");
        assert!(computer.path("usr/bin/bwrap").exists());
    }

    #[test]
    fn not_now_installs_nothing_and_the_page_comes_again() {
        let computer = Computer::new("setup-stream-packages-not-now", UBUNTU, STEP);
        for sample in [Some("operator-prompt-packages-not-now"), None] {
            let lines = computer.stream("ready", None, sample);
            assert_eq!(states(&lines), ["not_now"]);
            assert!(last_part(&lines)[0]
                .1
                .contains("can still use your SSH keys"));
        }
        assert_eq!(computer.log(), "");
        assert!(!computer.path(RULE).exists());
    }

    /// An administrator runs what the person got, under another account and without any
    /// file of this one. Then nothing is missing any more.
    #[test]
    fn the_printed_command_does_everything_that_is_missing() {
        let computer = Computer::new("operator-prompt-for-an-administrator", UBUNTU, STEP);
        computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
        fs::create_dir_all(computer.path("usr/share/polkit-1/actions")).unwrap();
        let state = "rule+not-admin";
        let args = ["setup", "operator-prompt"];
        let output = computer
            .command(state, "must not run", &args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        // Only the command is on stdout, so that nothing else is copied with it.
        let printed = String::from_utf8(output.stdout).unwrap();
        assert!(printed.starts_with("sudo /bin/sh -c '\n"), "{printed}");
        assert!(printed.ends_with("computer now.\"\n'\n"), "{printed}");

        // The stream and the terminal have the same one.
        let stream = follow(
            computer.command(state, "failed", &["setup", "operator-prompt", "--stream"]),
            Some(0),
            None,
        );
        let part = stream.iter().rfind(|line| line["type"] == "part").unwrap();
        assert_eq!(part["command"], printed.trim_end());
        let (code, shown) = vault_password::in_terminal(
            &computer.command(state, "failed", &args),
            &[("Choose an answer [1]:", "1\n")],
        );
        assert_eq!(code, 1, "{shown}");
        let shown = shown.replace('\r', "");
        assert!(
            shown.contains(&format!(
                "\nOnly an administrator of this computer can allow this. Ask one to run this command:\n\n{printed}\n"
            )),
            "{shown}"
        );
        assert!(!shown.contains("Do it later"), "{shown}");

        computer.program("administrator/sudo", "exec \"$@\"");
        let output = Command::new("bash")
            .args(["-c", &printed])
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", computer.path("administrator").display()),
            )
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            text(&output.stdout),
            "Done. CortexKit can ask on this computer now.\n"
        );
        let output = computer
            .command(state, "must not run", &args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(text(&output.stdout).contains("is already set up"));
        let next = follow(
            computer.command(
                state,
                "must not run",
                &["setup", "operator-prompt", "--stream"],
            ),
            None,
            None,
        );
        assert_eq!(planned(&next)[0]["action"], "keep");
        assert!(asked(&next).is_empty());
    }

    /// In a terminal, a wrong password leaves the way open.
    #[test]
    fn an_administrator_who_mistypes_can_do_it_later() {
        let computer = Computer::new("operator-prompt-mistyped", DEBIAN, "");
        let (code, shown) = vault_password::in_terminal(
            &computer.command(
                "rule",
                "sudo failed (exit status: 1)",
                &["setup", "operator-prompt"],
            ),
            &[("Choose an answer [1]:", "1\n")],
        );
        assert_eq!(code, 1, "{shown}");
        let words = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("Verify it's you: not set up, because Linux didn't allow it. Do it later with `ck setup operator-prompt`."),
            "{shown}"
        );
        assert!(!words.contains("Only an administrator of this"), "{shown}");
    }

    /// The package manager says that everything went well. The module's doctor
    /// doesn't, and only that counts.
    #[test]
    fn a_finding_that_stays_is_no_success() {
        let computer = Computer::new("setup-stream-packages-stays", DEBIAN, STEP);
        computer.module(STEP, "false");
        let lines = computer.stream("ready", Some(0), Some("operator-prompt-packages-limited"));
        assert!(computer.path("usr/bin/bwrap").exists());
        assert_eq!(states(&lines), ["working", "working", "limited"]);
        let text = &last_part(&lines)[2].1;
        assert!(
            text.contains("still don't keep within their limits"),
            "{text}"
        );
        assert!(text.contains("CortexKit's doctor says more"), "{text}");
    }

    /// The other two are done, and one sentence says what didn't work.
    #[test]
    fn a_failed_installation_leaves_the_rest_done() {
        for (name, says, sentence) in [
            (
                "offline",
                "Temporary failure resolving 'deb.debian.org'",
                "couldn't download",
            ),
            ("full", "No space left on device", "The disk is full"),
            (
                "locked",
                "E: Could not get lock /var/lib/dpkg/lock-frontend",
                "the whole time",
            ),
        ] {
            let computer = Computer::new(&format!("setup-stream-packages-{name}"), DEBIAN, STEP);
            computer.program("usr/bin/apt-get", &format!("echo \"{says}\"; exit 100"));
            let lines = computer.stream("rule", Some(0), None);
            let parts = last_part(&lines);
            assert_eq!(parts.last().unwrap().0, "limited");
            let text = &parts.last().unwrap().1;
            assert!(text.contains(sentence), "{text}");
            assert!(!text.contains("nobody can confirm"), "{text}");
            let log = fs::read_to_string(lines[0]["log_path"].as_str().unwrap()).unwrap();
            assert!(log.contains(says), "{log}");
        }
    }

    #[test]
    fn nothing_is_offered_without_a_known_step_on_a_known_system() {
        for (name, os_release, step) in [
            ("unknown-system", "ID=arch\n", STEP),
            ("no-step", UBUNTU, ""),
            ("unknown-id", UBUNTU, r#"{"id":"aft.something_else"}"#),
        ] {
            let computer = Computer::new(&format!("setup-stream-{name}"), os_release, step);
            let lines = computer.stream("ready", Some(0), None);
            assert!(
                planned(&lines).is_empty() && asked(&lines).is_empty(),
                "{name}"
            );
            assert_eq!(computer.log(), "", "{name}");
        }
    }

    #[test]
    fn a_dry_run_and_a_missing_module_offer_nothing() {
        let computer = Computer::new("setup-stream-packages-dry", UBUNTU, STEP);
        let mut run = SetupRun::new(&mut computer.command(
            "ready",
            "must not run",
            &["setup", "--stream", "--dry-run"],
        ));
        assert!(planned(&[run.event("plan")]).is_empty());
        run.finish(0, None);
        // `ck setup operator-prompt` doesn't install the module first.
        let config = computer.fixture.config_home.join("cortexkit/subc.jsonc");
        let mut settings: Value =
            serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
        settings["modules"].as_object_mut().unwrap().remove("aft");
        fs::write(&config, settings.to_string()).unwrap();
        let (code, text) = computer.run(&["setup", "operator-prompt"]);
        assert_eq!(code, Some(0), "{text}");
        assert!(!text.contains("bubblewrap"), "{text}");
    }

    #[test]
    fn without_a_terminal_it_only_says_how() {
        let computer = Computer::new("setup-yes-packages", UBUNTU, STEP);
        let (code, text) = computer.run(&["setup", "--yes"]);
        assert_eq!(code, Some(0), "{text}");
        let unwrapped = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            unwrapped.contains("Limits for commands: not set up yet. Without bubblewrap,"),
            "{text}"
        );
        assert!(unwrapped.contains("Do it later with `ck setup operator-prompt`."));
        let (code, text) = computer.run(&["setup", "operator-prompt"]);
        assert_eq!(code, Some(1), "{text}");
        for part in [
            "usr/bin/apt-get\"\n",
            "install -y --no-remove bubblewrap apparmor-profiles ",
            "usr/share/apparmor/extra-profiles/bwrap-userns-restrict\" \"$limits\"\n",
            "usr/sbin/apparmor_parser\" -r \"$limits\"\n",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert_eq!(computer.log(), "");
    }

    /// `ck setup operator-prompt` shows the page as often as somebody wants it.
    #[test]
    fn the_command_shows_the_page_in_a_terminal() {
        let computer = Computer::new("operator-prompt-terminal", UBUNTU, STEP);
        let answer = |answer: &str| {
            let command = computer.command("ready", "ok", &["setup", "operator-prompt"]);
            let (code, text) =
                vault_password::in_terminal(&command, &[("Choose an answer [1]:", answer)]);
            (code, text.split_whitespace().collect::<Vec<_>>().join(" "))
        };
        let (code, text) = answer("2\n");
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("One thing that only an administrator can allow"),
            "{text}"
        );
        assert!(text.contains("Limits for commands: not set up."), "{text}");
        assert_eq!(computer.log(), "");

        let (code, text) = answer("1\n");
        assert_eq!(code, 0, "{text}");
        assert!(
            text.contains("Installing bubblewrap. This can take a few minutes."),
            "{text}"
        );
        assert!(text.contains("Limits for commands: set up"), "{text}");
        assert!(computer.path(RULE).exists());

        // The package manager is content, and the module isn't.
        computer.module(STEP, "false");
        let (code, text) = answer("1\n");
        assert_eq!(code, 1, "{text}");
        assert!(
            text.contains("commands still don't keep within their limits. `ck doctor` says more."),
            "{text}"
        );
    }

    /// Only what Setup installed itself is named, and nobody is told to remove it.
    #[test]
    fn removing_cortexkit_leaves_bubblewrap_and_says_so() {
        let uninstall = ["setup", "--uninstall", "--yes"];
        let computer = Computer::new("setup-uninstall-packages", UBUNTU, STEP);
        computer.stream("ready", Some(0), None);
        let (code, text) = computer.run(&uninstall);
        assert_eq!(code, Some(0), "{text}");
        let unwrapped = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            unwrapped.contains("Kept, because other programs may use it: the program bubblewrap and its rule /etc/apparmor.d/bwrap-userns-restrict"),
            "{text}"
        );
        assert!(computer.path("usr/bin/bwrap").exists() && computer.path(RULE).exists());

        let other = Computer::new("setup-uninstall-packages-not-ours", UBUNTU, STEP);
        other.write("usr/bin/bwrap", "somebody else's");
        assert!(!other.run(&uninstall).1.contains("bubblewrap"));
    }

    fn doctor(computer: &Computer) -> String {
        // With another service named, `ck doctor` asks no module of this computer.
        // The empty folder keeps it from finding a developer's own service.
        let output = computer
            .command("ready", "must not run", &["doctor"])
            .env_remove("SUBC_CONNECTION_FILE")
            .env("TMPDIR", computer.path(""))
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// The setting is a fault of the computer, and the Agent Foundational Toolkit reports it, too.
    #[test]
    fn ck_doctor_says_once_that_programs_may_look_into_each_other() {
        const MODULES: &str = "Commands get no saved keys here";
        let computer = Computer::new("doctor-saved-keys", UBUNTU, "");
        let finding = |step: &str| {
            format!(
                r#"{{"schema":"ck.doctor-check/v1","findings":[{{"id":"sandbox.saved_keys_closed","severity":"warning","summary":"{MODULES}","evidence":[],"fix":{{"class":"none","needs_stop":false}},"setup_step":{{"id":"{step}"}}}}]}}"#
            )
        };
        let answers = |step: &str| {
            write_executable(
                &computer.fixture.data_home.join("cortexkit/bin/ck-aft"),
                &format!("#!/bin/sh\ncat <<'E'\n{}\nE\n", finding(step)),
            );
        };
        answers("aft.saved_keys");
        computer.write("proc/sys/kernel/yama/ptrace_scope", "0\n");
        let text = doctor(&computer);
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("Until that's off, your Fonsos' commands can't use your saved keys"),
            "{text}"
        );
        assert!(!text.contains(MODULES), "{text}");
        assert_eq!(
            text.matches("ck setup operator-prompt").count(),
            1,
            "{text}"
        );

        // A finding with an unknown step stays in the report and names no command.
        answers("aft.something_else");
        let text = doctor(&computer);
        assert!(text.contains(MODULES), "{text}");
        assert_eq!(
            text.matches("ck setup operator-prompt").count(),
            1,
            "{text}"
        );

        // The setting is right, so `ck` has nothing to say, and the module's finding stays.
        answers("aft.saved_keys");
        computer.write("proc/sys/kernel/yama/ptrace_scope", "1\n");
        let text = doctor(&computer);
        assert!(text.contains(MODULES), "{text}");
        assert!(!text.contains("ck setup operator-prompt"), "{text}");
    }

    #[test]
    fn ck_doctor_names_the_command() {
        let text = doctor(&Computer::new("doctor-packages", UBUNTU, STEP));
        assert!(
            text.contains("Commands are not kept within their limits"),
            "{text}"
        );
        assert!(text.contains("Run: ck setup operator-prompt"), "{text}");
        // Setup can't do it here, so the finding only informs.
        let text = doctor(&Computer::new("doctor-packages-other", "ID=arch\n", STEP));
        assert!(
            text.contains("Commands are not kept within their limits"),
            "{text}"
        );
        assert!(!text.contains("ck setup operator-prompt"), "{text}");
    }

    /// PowerShell 7 on Windows. `CK_TEST_WINGET` names a stand-in for winget and with
    /// it says that this computer is a Windows.
    mod powershell {
        use super::*;

        const STEP: &str = r#"{"id":"aft.powershell"}"#;
        const SHELL: &str = "Microsoft/WindowsApps/pwsh.exe";
        const INSTALLS: &str = "mkdir -p \"$LOCALAPPDATA/Microsoft/WindowsApps\"
touch \"$LOCALAPPDATA/Microsoft/WindowsApps/pwsh.exe\"
echo 'Successfully installed'";
        const COMMAND: &str = "install --id Microsoft.PowerShell --exact --source winget --accept-source-agreements --accept-package-agreements --disable-interactivity";
        const PROBLEM: &str = "Fonsos can't run commands on this computer.";

        struct Windows(Computer);

        impl Windows {
            fn new(name: &str, step: &str) -> Self {
                let computer = Computer::new(name, UBUNTU, step);
                let shell = computer.fixture.data_home.join(SHELL);
                computer.module(step, &format!("[ -e '{}' ]", shell.display()));
                computer.program("winget", INSTALLS);
                Self(computer)
            }

            fn command(&self, args: &[&str]) -> Command {
                let mut command = self.0.command("ready", "must not run", args);
                command
                    .env("CK_TEST_WINGET", self.0.path("winget"))
                    .env("CK_TEST_PACKAGE_PATIENCE", "60")
                    .env_remove("ProgramFiles");
                command
            }

            fn stream(&self, choice: Option<usize>, sample: Option<&str>) -> Vec<Value> {
                let command = self.command(&["setup", "--stream", "--first-computer"]);
                follow(command, choice, sample)
            }

            fn run(&self, args: &[&str]) -> (Option<i32>, String, String) {
                let output = self.command(args).output().unwrap();
                (
                    output.status.code(),
                    text(&output.stdout),
                    text(&output.stderr),
                )
            }

            /// `ck setup operator-prompt` in a terminal, with this answer.
            fn terminal(&self, answer: &str) -> (u32, String) {
                let command = self.command(&["setup", "operator-prompt"]);
                let answers = [("Choose an answer [1]:", answer)];
                let (code, text) = vault_password::in_terminal(&command, &answers);
                (code, words(&text))
            }
        }

        fn words(text: &str) -> String {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        }

        fn no_prompt(lines: &[Value]) {
            let prompts = lines
                .iter()
                .filter(|line| ["prompt", "prompt_end"].contains(&line["type"].as_str().unwrap()));
            assert_eq!(prompts.count(), 0, "{lines:?}");
        }

        #[test]
        fn setup_installs_it_with_one_command_and_asks_the_module_again() {
            let computer = Windows::new("setup-stream-powershell", STEP);
            let lines = computer.stream(Some(0), Some("operator-prompt-powershell"));
            assert_eq!(planned(&lines).len(), 1);
            assert_eq!(planned(&lines)[0]["name"], "PowerShell 7");
            assert_eq!(
                last_part(&lines),
                [
                    (
                        "working".to_owned(),
                        "Installing PowerShell 7. This can take a few minutes.".to_owned()
                    ),
                    ("done".to_owned(), PROBLEM.replace("can't", "can")),
                ]
            );
            no_prompt(&lines);
            assert_eq!(computer.0.log(), format!("winget {COMMAND}\n"));
            let log = fs::read_to_string(lines[0]["log_path"].as_str().unwrap()).unwrap();
            assert!(log.contains("Successfully installed"), "{log}");
            // The next run finds nothing to do.
            assert!(planned(&computer.stream(None, None)).is_empty());

            let (code, text, _) = computer.run(&["setup", "--uninstall", "--yes"]);
            assert_eq!(code, Some(0), "{text}");
            assert!(
                words(&text).contains("Kept, because other programs may use it: PowerShell 7"),
                "{text}"
            );
        }

        #[test]
        fn a_powershell_that_was_there_before_is_not_called_setups_own() {
            let computer = Windows::new("setup-uninstall-powershell-not-ours", STEP);
            let shell = computer.0.fixture.data_home.join(SHELL);
            fs::create_dir_all(shell.parent().unwrap()).unwrap();
            fs::write(shell, "").unwrap();
            computer.0.module(STEP, "false");
            computer.stream(Some(0), None);
            assert_eq!(computer.0.log(), format!("winget {COMMAND}\n"));
            let (_, text, _) = computer.run(&["setup", "--uninstall", "--yes"]);
            assert!(!text.contains("PowerShell"), "{text}");
        }

        #[test]
        fn not_now_installs_nothing_and_the_page_comes_again() {
            let computer = Windows::new("setup-stream-powershell-not-now", STEP);
            for sample in [Some("operator-prompt-powershell-not-now"), None] {
                let lines = computer.stream(None, sample);
                assert_eq!(
                    last_part(&lines),
                    [("not_now".to_owned(), format!("Not set up yet. {PROBLEM}"))]
                );
            }
            assert_eq!(computer.0.log(), "");
        }

        /// winget succeeded, and the module still reports its finding.
        #[test]
        fn a_finding_that_stays_is_no_success() {
            let computer = Windows::new("setup-stream-powershell-stays", STEP);
            computer.0.module(STEP, "false");
            let lines = computer.stream(Some(0), Some("operator-prompt-powershell-limited"));
            assert_eq!(states(&lines), ["working", "limited"]);
            assert!(last_part(&lines)[1].1.contains("still can't run commands"));
            no_prompt(&lines);
        }

        #[test]
        fn a_failure_is_a_limit_and_the_log_has_what_winget_said() {
            let computer = Windows::new("setup-stream-powershell-fails", STEP);
            computer
                .0
                .program("winget", "echo 'the reason of winget'; exit 7");
            let lines = computer.stream(Some(0), None);
            assert_eq!(states(&lines), ["working", "limited"]);
            assert_eq!(
                last_part(&lines)[1].1,
                "PowerShell 7 couldn't be installed. Setup's log says why. To try again, run Setup again."
            );
            let log = fs::read_to_string(lines[0]["log_path"].as_str().unwrap()).unwrap();
            assert!(log.contains("the reason of winget"), "{log}");
        }

        #[test]
        fn a_winget_that_never_ends_is_ended() {
            let computer = Windows::new("setup-stream-powershell-hangs", STEP);
            computer
                .0
                .program("winget", "echo $$ >\"$root/number\"; exec sleep 600");
            let mut command = computer.command(&["setup", "operator-prompt", "--stream"]);
            command.env("CK_TEST_PACKAGE_PATIENCE", "2");
            let started = std::time::Instant::now();
            let lines = follow(command, Some(0), None);
            assert!(started.elapsed() < Duration::from_secs(50));
            assert_eq!(states(&lines), ["working", "limited"]);
            assert!(last_part(&lines)[1].1.contains("after 15 minutes"));
            let number = fs::read_to_string(computer.0.path("number")).unwrap();
            let there = Path::new("/proc").join(number.trim()).exists();
            assert!(!there, "winget still runs");
        }

        /// Without the rest of a setup, the page is the same.
        #[test]
        fn an_app_opens_the_page_alone() {
            let computer = Windows::new("operator-prompt-alone-powershell", STEP);
            let args = ["setup", "operator-prompt", "--stream"];
            let lines = follow(computer.command(&args), Some(0), None);
            assert_eq!(planned(&lines)[0]["action"], "configure");
            assert_eq!(states(&lines), ["working", "done"]);
            no_prompt(&lines);
            let next = follow(computer.command(&args), None, None);
            assert_eq!(planned(&next)[0]["action"], "keep");
            assert!(asked(&next).is_empty());
        }

        #[test]
        fn nothing_runs_without_winget_or_for_another_id_or_on_linux() {
            let ids = [
                STEP,
                r#"{"id":"aft.something_else"}"#,
                r#"{"id":"aft.bubblewrap"}"#,
            ];
            for (name, step, winget) in [
                ("no-winget", ids[0], Some("not-there")),
                ("unknown-id", ids[1], Some("winget")),
                ("other-id", ids[2], Some("winget")),
                ("on-linux", ids[0], None),
            ] {
                let computer = Windows::new(&format!("setup-stream-powershell-{name}"), step);
                for args in [
                    ["setup", "--stream", "--first-computer"],
                    ["setup", "operator-prompt", "--stream"],
                ] {
                    let mut command = computer.command(&args);
                    match winget {
                        Some(program) => command.env("CK_TEST_WINGET", computer.0.path(program)),
                        None => command.env_remove("CK_TEST_WINGET"),
                    };
                    let lines = follow(command, Some(0), None);
                    assert!(asked(&lines).is_empty(), "{name}: {lines:?}");
                }
                assert_eq!(computer.0.log(), "", "{name}");
            }
        }

        #[test]
        fn without_a_terminal_it_only_says_how() {
            let computer = Windows::new("setup-yes-powershell", STEP);
            let (code, text, _) = computer.run(&["setup", "--yes"]);
            assert_eq!(code, Some(0), "{text}");
            assert!(
                words(&text).contains(&format!("PowerShell 7: not set up yet. {PROBLEM} Do it later with `ck setup operator-prompt`.")),
                "{text}"
            );
            let (code, text, why) = computer.run(&["setup", "operator-prompt"]);
            assert_eq!(code, Some(1), "{text}");
            assert_eq!(text, format!("winget {COMMAND}\n"));
            assert!(why.contains(PROBLEM), "{why}");
            assert_eq!(computer.0.log(), "");
        }

        #[test]
        fn the_command_shows_the_page_in_a_terminal() {
            let computer = Windows::new("operator-prompt-terminal-powershell", STEP);
            let (code, text) = computer.terminal("2\n");
            assert_eq!(code, 0, "{text}");
            assert!(
                text.contains("One thing that Fonsos need on Windows"),
                "{text}"
            );
            assert!(text.contains("PowerShell 7: not set up."), "{text}");
            assert_eq!(computer.0.log(), "");

            computer.0.program("winget", "exit 7");
            let (code, text) = computer.terminal("1\n");
            assert_eq!(code, 1, "{text}");
            assert!(
                text.contains("winget ended with the code 0x00000007. To try again, run `ck setup operator-prompt`."),
                "{text}"
            );

            computer.0.program("winget", INSTALLS);
            let (code, text) = computer.terminal("1\n");
            assert_eq!(code, 0, "{text}");
            assert!(text.contains("Installing PowerShell 7."), "{text}");
            assert!(
                text.contains("PowerShell 7: Fonsos can run commands on this computer."),
                "{text}"
            );
        }

        #[test]
        fn status_and_doctor_name_it_until_it_is_there() {
            let computer = Windows::new("status-powershell", STEP);
            let status = || {
                let (code, report, _) = computer.run(&["stack", "status", "--json"]);
                assert_eq!(code, Some(0), "{report}");
                let mut left = serde_json::from_str::<Value>(&report).unwrap()["unfinished"].take();
                for row in left.as_array_mut().into_iter().flatten() {
                    row.as_object_mut().unwrap().remove("causes");
                }
                left
            };
            let entry = json!({
                "component": "operator_prompt", "name": "PowerShell 7",
                "text": PROBLEM, "in_setup": true,
            });
            let left = status();
            assert!(left.as_array().unwrap().contains(&entry), "{left}");
            let doctor = || {
                let output = computer
                    .command(&["doctor"])
                    .env_remove("SUBC_CONNECTION_FILE")
                    .env("TMPDIR", computer.0.path(""))
                    .output()
                    .unwrap();
                text(&output.stdout)
            };
            let said = doctor();
            assert!(said.contains("Run: ck setup operator-prompt"), "{said}");
            computer.stream(Some(0), None);
            let left = status();
            assert!(!left.to_string().contains("PowerShell"), "{left}");
            assert!(!doctor().contains("ck setup operator-prompt"));
        }
    }
}
