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
        assert!(text.contains("pairing a phone") && text.contains("its window stays empty"));
        assert!(text.contains("Afterwards a debugger needs administrator rights"));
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
        assert!(last_part(&lines)[0]
            .1
            .contains("Alfonso won't work on this computer"));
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
        // No Alfonso that would need it.
        let computer = Computer::new("setup-stream-alfonso-none", Some("0\n"));
        assert!(planned(&computer.stream("ready", "must not run", None, None)).is_empty());
        // A kernel that can't: the person learns it, and has nothing to answer.
        let (computer, text) = Computer::with_app("setup-stream-alfonso-no-yama", None);
        assert!(text.contains("can't recognize Alfonso"), "{text}");
        let lines = computer.stream("ready", "must not run", None, None);
        assert!(asked(&lines).is_empty());
        assert_eq!(states(&lines), ["limited"]);
        assert!(last_part(&lines)[0].1.contains("can't recognize Alfonso"));
    }

    #[test]
    fn without_a_terminal_setup_names_the_command_and_changes_nothing() {
        let (computer, text) = Computer::with_app("setup-yes-alfonso", Some("0\n"));
        assert!(
            text.contains("its window stays empty. Do it later with `ck setup operator-prompt`."),
            "{text}"
        );
        assert_eq!(computer.value(), "0\n");
        let output = computer
            .command("ready", "must not run", &["setup", "operator-prompt"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains("| sudo tee /etc/sysctl.d/60-cortexkit.conf && sudo sysctl -p /etc/sysctl.d/60-cortexkit.conf\n"), "{text}");
        assert!(
            text.contains("# Afterwards a debugger needs `sudo`"),
            "{text}"
        );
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
}
