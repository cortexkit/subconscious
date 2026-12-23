//! Setup's last part: "Verify it's you" on Linux. The test CLI pretends the
//! computer's state and what the administrator's password window did.

use super::*;

/// Run a full setup that has nothing else to do. Every other question is left
/// as it is. Returns the lines from the last part's question or first state on.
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
