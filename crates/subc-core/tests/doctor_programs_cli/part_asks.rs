//! A part's own repair asks "Verify it's you" itself. On a computer without a
//! desktop, the question appears in the terminal of `ck doctor --fix`, with a stand-in
//! for polkit's terminal agent.

use super::*;

const PASSWORD: &str = "Password for the repair: ";

/// The stand-in for `pkttyagent`. Like the real one, it says that it is registered by
/// closing a descriptor, and reads the password from the terminal without showing it.
/// It takes its time to register, as on a slow computer.
fn agent(rig: &Rig) -> PathBuf {
    let path = rig.root.join("agent");
    let data = rig.root.join("data");
    fs::write(
        &path,
        format!(
            r#"#!/bin/bash
echo "$$ $*" >> '{log}'
/bin/sleep 0.3
served='{data}/agents/'"$2"
/bin/mkdir -p "$served"
while [ $# -gt 0 ]; do
  if [ "$1" = --notify-fd ]; then eval "exec $2>&-"; fi
  shift
done
while [ ! -e "$served/question" ]; do /bin/sleep 0.02; done
read -r -s -p '{PASSWORD}' typed < /dev/tty 2> /dev/tty
echo "$typed" > "$served/typed"
/bin/mv "$served/typed" "$served/answer"
while :; do /bin/sleep 0.02; done
"#,
            log = rig.root.join("agents.log").display(),
            data = data.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn agents(rig: &Rig) -> Vec<String> {
    fs::read_to_string(rig.root.join("agents.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn agent_ended(line: &str) -> bool {
    let pid = line.split_whitespace().next().unwrap().parse().unwrap();
    process_gone(pid)
}

fn doctor(rig: &Rig, arguments: &[&str]) -> Command {
    let agent = agent(rig);
    let mut command = rig.command(arguments);
    command.env("CK_TEST_PKTTYAGENT", agent);
    command
}

#[test]
fn a_parts_question_is_asked_once_in_this_terminal_and_its_agent_ends_with_the_repair() {
    let mut rig = Rig::new();
    let scenario = json!({"fix": "asks"});
    let first = rig.program("first", scenario.clone());
    let second = rig.program("second", scenario);
    let mut tty = Tty::start(&doctor(&rig, &["doctor", "--fix"]));

    tty.expect(FIX_PROMPT, 1);
    assert!(agents(&rig).is_empty(), "nobody has agreed yet");
    tty.send("y\n");
    tty.expect(PASSWORD, 1);
    let part = rig.process(&first, "fix.started");
    tty.send("the password\n");

    // `ck` still runs and asks about the next repair. The first one's agent is gone.
    tty.expect(FIX_PROMPT, 2);
    let started = agents(&rig);
    assert_eq!(started.len(), 1, "{started:?}");
    assert!(
        started[0].contains(&format!("--process {},{} ", part.pid, part.start_time)),
        "polkit asks about the part's program, not about ck: {started:?}"
    );
    assert!(
        !started[0].contains("--fallback"),
        "without a desktop, the terminal asks: {started:?}"
    );
    assert!(agent_ended(&started[0]), "{started:?}");

    tty.send("y\n");
    tty.expect(PASSWORD, 2);
    tty.send("a wrong one\n");
    let (stdout, dialogue) = tty.finish(1);
    assert!(stdout.contains("\nfirst: The repair worked.\n"), "{stdout}");
    assert!(
        stdout.contains(
            "\nsecond: The repair didn't start: it wasn't confirmed that it's you. Run `ck doctor --fix` again to be asked once more.\n"
        ),
        "{stdout}"
    );
    assert_eq!(dialogue.matches(PASSWORD).count(), 2, "{dialogue}");
    for typed in ["the password", "a wrong one"] {
        assert!(!dialogue.contains(typed), "{dialogue}");
    }
    let started = agents(&rig);
    assert_eq!(started.len(), 2, "{started:?}");
    assert!(started.iter().all(|line| agent_ended(line)), "{started:?}");
    assert!(rig.stage(&second, "fix.finished").exists());
}

#[test]
fn ctrl_c_at_a_parts_question_ends_the_agent_and_shows_typing_again() {
    let mut rig = Rig::new();
    rig.program("safe", json!({"fix": "asks"}));
    let mut tty = Tty::start(&doctor(&rig, &["doctor", "--fix"]));
    tty.expect(FIX_PROMPT, 1);
    tty.send("y\n");
    tty.expect(PASSWORD, 1);
    assert!(!tty.shows_typing());
    tty.send("half a pass\x03");
    until(|| tty.shows_typing().then_some(()));
    let (_, dialogue) = tty.finish(130);
    assert!(!dialogue.contains("half a pass"), "{dialogue}");
    assert!(agents(&rig).iter().all(|line| agent_ended(line)));
}

/// An app reads `--json`. What it started must not ask in a terminal that happens to
/// be there.
#[test]
fn a_parts_question_is_never_asked_for_a_program_that_reads_the_answer() {
    let mut rig = Rig::new();
    rig.program("safe", json!({"fix": "asks"}));
    let mut tty = Tty::start(&doctor(&rig, &["doctor", "--fix", "--json"]));
    tty.expect(FIX_PROMPT, 1);
    tty.send("y\n");
    let (stdout, dialogue) = tty.finish(1);
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        result["fix"]["module_fixes"][0]["result"]["code"],
        "no_presence_prompt"
    );
    assert!(!dialogue.contains(PASSWORD), "{dialogue}");
    assert_eq!(agents(&rig), Vec::<String>::new());

    let agent = agent(&rig);
    let output = rig
        .command_as(
            Path::new("/usr/bin/setsid"),
            &["--wait", CK, "doctor", "--fix"],
        )
        .env("CK_TEST_PKTTYAGENT", agent)
        .output()
        .unwrap();
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains(
            "safe: The repair didn't start: it asks you first, and there is no terminal here to answer in. Run `ck doctor --fix` in a terminal on this computer."
        ),
        "{stdout}"
    );
    assert_eq!(agents(&rig), Vec::<String>::new());
}

/// Without polkit's agent, the repair still runs and says what happened.
#[test]
fn a_missing_agent_leaves_the_part_running_and_refused() {
    let mut rig = Rig::new();
    rig.program("safe", json!({"fix": "asks"}));
    let mut command = rig.command(&["doctor", "--fix"]);
    command.env("CK_TEST_PKTTYAGENT", rig.root.join("not-installed"));
    let mut tty = Tty::start(&command);
    tty.expect(FIX_PROMPT, 1);
    tty.send("y\n");
    let (stdout, _) = tty.finish(1);
    assert!(
        stdout
            .contains("safe: The repair didn't start: nobody could confirm it on this computer. "),
        "{stdout}"
    );
}
