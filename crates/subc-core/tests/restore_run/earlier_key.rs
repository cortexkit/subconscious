//! The vault's own step can need an earlier recovery key than the account's. The
//! stand-in answers with what the real vault's command printed.

use super::*;

const WITH_ID: &str = "earlier_with_id";
const NEEDS_IN_TERMINAL: &str = "The sign-ins and keys in this backup open with an earlier recovery key (ID aec4dddd678f50f442f2948f835c09d8). Run ck restore --continue in a terminal to type it, or to go on without it.";

fn recorded(name: &str) -> Value {
    let cases: Vec<Value> = serde_json::from_str(include_str!(
        "../fixtures/restore-key-earlier-v1/cases.json"
    ))
    .unwrap();
    let case = cases.iter().find(|case| case["case"] == name).unwrap();
    serde_json::from_str(case["stdout"].as_str().unwrap()).unwrap()
}

/// Begin a restore whose vault part refuses with this recorded answer.
async fn begin(refusal: &str, parked: bool) -> (Rig, String) {
    let mut rig = Rig::install_with_vault(true);
    let path = rig.root.join("config/cortexkit/subc.jsonc");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings["modules"]["claustrum"]["env"] =
        json!({"FIXTURE_VAULT_ENV": "from the service settings"});
    fs::write(path, settings.to_string()).unwrap();
    rig.flag("earlier-key-claustrum", refusal);
    if parked {
        rig.flag("park-check-claustrum", "");
    }
    rig.start_service().await;
    let plan = rig.plan_with_vault();
    rig.backup_vault_without_recovery();
    let begun = rig
        .service()
        .await
        .restore_begin(&RestoreBeginRequest::new(plan))
        .await
        .unwrap();
    (rig, begun.run)
}

#[tokio::test]
async fn earlier_key_without_a_terminal_is_named_and_never_asked_for() {
    let (rig, run) = begin(WITH_ID, true).await;
    // Another program may show the restore while it runs. It ends with the reason.
    let mut shown = rig.show(&["--continue", &run]);
    rig.wait_for_fixture_output("ck.log", "The restore goes on.")
        .await;
    rig.unflag("park-check-claustrum");
    let deadline = Instant::now() + LIMIT;
    while !shown.ended() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(shown.0.try_wait().unwrap().unwrap().code(), Some(1));
    let output = fs::read_to_string(rig.root.join("ck.log")).unwrap();
    assert!(output.contains(NEEDS_IN_TERMINAL), "{output}");

    let output = rig.ck(&["--continue", &run]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).trim(),
        NEEDS_IN_TERMINAL
    );

    let output = rig.ck(&["--status", &run]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(NEEDS_IN_TERMINAL), "{text}");
    assert!(text.contains(&format!("To go on with it: ck restore --continue {run}")));

    let output = rig.ck(&["--status", &run, "--json"]);
    assert!(output.status.success());
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    let modules = status["run"]["modules"].as_array().unwrap();
    let vault = modules.iter().find(|row| row["module"] == "claustrum");
    let mut causes = recorded(WITH_ID)["causes"].clone();
    causes[0]["module"] = "claustrum".into();
    assert_eq!(vault.unwrap()["causes"], causes);

    // Nothing of this answered for the person, and the run didn't go on.
    assert_eq!(rig.recovery_log(), ["check:needs_key"]);
    assert_eq!(rig.status().await.state, RestoreStatusState::Partial);
}

#[tokio::test]
async fn restore_key_cli_accepts_an_answer_without_resuming_the_run() {
    let (rig, run) = begin(WITH_ID, false).await;
    let deadline = Instant::now() + LIMIT;
    while rig.status().await.state == RestoreStatusState::Running {
        assert!(
            Instant::now() < deadline,
            "the restore never paused for the key"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(rig.status().await.state, RestoreStatusState::Partial);

    let output = app_keys::pipe(&rig, &["--without-key", "--run", &run], b"").await;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        output.stdout,
        b"{\"schema\":\"ck.restore-key/v1\",\"result\":\"accepted\"}\n"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        rig.recovery_log(),
        ["check:needs_key", "earlier_skip:accepted"]
    );
    let status = rig.status().await;
    assert_eq!(status.run, run);
    assert_eq!(status.state, RestoreStatusState::Partial);
}

#[cfg(unix)]
mod terminal {
    use super::*;

    const ID: &str = "aec4dddd678f50f442f2948f835c09d8";
    const NEEDS: &str = "The sign-ins and keys in this backup open with an earlier recovery key (ID aec4dddd678f50f442f2948f835c09d8).";
    const WORDS: &str = include_str!("../fixtures/restore-words.txt");
    const ASKS: &str = "Type the 24 words of that key, or press Enter to go on without them. They aren't shown while you type.";
    const OTHER: &str = "These words belong to another recovery key. Keep them, and look for the key with the ID aec4dddd678f50f442f2948f835c09d8.";
    const UNREADABLE: &str = "That isn't a recovery key. Check the 24 words and try again.";
    const CONFIRM: &str =
        "Go on without the sign-ins and keys? You sign in again afterwards. [y/N]";
    const STOPPED: &str =
        "The restore stays stopped. Continue it when you have that key, or to go on without it.";
    const AGAIN: &str = "CortexKit tries that part again and then asks once more.";
    const DIDNT_OPEN: &str = "Those words didn't open them.";
    const GOES_ON: &str = "The restore goes on.";

    /// Begin a restore and wait until only the vault's part is missing.
    async fn stopped(refusal: &str) -> (Rig, String) {
        let (rig, run) = begin(refusal, false).await;
        let started = Instant::now();
        while rig.status().await.state == RestoreStatusState::Running {
            assert!(started.elapsed() < LIMIT, "it never stopped");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(rig.status().await.state, RestoreStatusState::Partial);
        assert_eq!(rig.recovery_log(), ["check:needs_key"]);
        (rig, run)
    }

    fn other_words() -> String {
        WORDS.replacen("Amber", "acorn", 1)
    }

    /// The words never show, and only the question for the earlier key was asked.
    fn assert_hidden(stdout: &str, dialogue: &str) {
        for text in [stdout, dialogue] {
            assert!(!text.contains("beech"), "{text}");
            assert!(!text.contains("fixture vault output"), "{text}");
            assert!(!text.contains(RECOVERY_QUESTION), "{text}");
            assert!(!text.contains("your account's recovery key"), "{text}");
        }
        let mut modes = dialogue.split(|ch: char| !ch.is_ascii_alphabetic() && ch != '-');
        assert!(!modes.clone().any(|mode| mode == "-echo"), "{dialogue}");
        assert!(modes.any(|mode| mode == "echo"), "{dialogue}");
    }

    #[tokio::test]
    async fn earlier_key_is_asked_for_again_until_the_right_words_come() {
        let (rig, run) = stopped(WITH_ID).await;
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        tty.expect(ASKS, 1);
        tty.send(&other_words());
        tty.expect(OTHER, 1);
        tty.expect(ASKS, 2);
        tty.send(&WORDS.replacen("Amber", "incorrect", 1));
        tty.expect(UNREADABLE, 1);
        tty.expect(ASKS, 3);
        tty.send(WORDS);
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden(&stdout, &dialogue);
        assert_eq!(dialogue.matches(NEEDS).count(), 3);
        assert_eq!(stdout.matches(GOES_ON).count(), 1);
        assert!(stdout.contains("Your backup is back."));
        assert_eq!(
            rig.recovery_log(),
            [
                "check:needs_key",
                "earlier_key:other",
                "earlier_key:wrong",
                "earlier_key:accepted",
                "check:has_key",
                "place:has_key"
            ]
        );
        assert_eq!(rig.status().await.state, RestoreStatusState::Done);
    }

    /// Without an ID the vault takes any words, and only its step can say whether they fit.
    #[tokio::test]
    async fn earlier_key_without_an_id_is_asked_for_while_the_run_is_followed() {
        let (rig, run) = begin("earlier_without_id", true).await;
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        rig.wait_for_fixture_output("stdout", GOES_ON).await;
        rig.unflag("park-check-claustrum");
        tty.expect(ASKS, 1);
        tty.send(&other_words());
        tty.expect(DIDNT_OPEN, 1);
        tty.expect(ASKS, 2);
        tty.send(WORDS);
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden(&stdout, &dialogue);
        assert!(!dialogue.contains("(ID"));
        assert_eq!(
            dialogue
                .matches("The sign-ins and keys in this backup open with an earlier recovery key.")
                .count(),
            2
        );
        assert_eq!(stdout.matches(GOES_ON).count(), 3);
        assert_eq!(
            rig.recovery_log(),
            [
                "check:needs_key",
                "earlier_key:accepted",
                "check:needs_key",
                "earlier_key:accepted",
                "check:has_key",
                "place:has_key"
            ]
        );
        assert_eq!(rig.status().await.state, RestoreStatusState::Done);
    }

    #[tokio::test]
    async fn earlier_key_question_stops_after_three_other_keys_and_skips_nothing() {
        let (rig, run) = stopped(WITH_ID).await;
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        for count in 1..=3 {
            tty.expect(ASKS, count);
            tty.send(&other_words());
        }
        let (stdout, dialogue) = tty.finish(1);
        assert_hidden(&stdout, &dialogue);
        assert_eq!(dialogue.matches(ASKS).count(), 3);
        assert_eq!(dialogue.matches(OTHER).count(), 3);
        assert!(dialogue.contains(STOPPED));
        assert!(!stdout.contains(GOES_ON));
        assert_eq!(
            rig.recovery_log(),
            [
                "check:needs_key",
                "earlier_key:other",
                "earlier_key:other",
                "earlier_key:other"
            ]
        );
        assert_eq!(rig.status().await.state, RestoreStatusState::Partial);
    }

    #[tokio::test]
    async fn earlier_key_is_only_skipped_after_a_yes() {
        let (rig, run) = stopped(WITH_ID).await;
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        // The last one is a recovery word typed at the wrong question: it must not show either.
        for (count, no) in ["\n", "n\n", "yess\n", "beech\n"].into_iter().enumerate() {
            tty.expect(ASKS, count + 1);
            tty.send("\n");
            tty.expect(CONFIRM, count + 1);
            // Neither the empty line nor a refusal has told the vault anything.
            assert_eq!(rig.recovery_log(), ["check:needs_key"]);
            tty.send(no);
        }
        tty.expect(ASKS, 5);
        assert_eq!(rig.recovery_log(), ["check:needs_key"]);
        tty.send("\n");
        tty.expect(CONFIRM, 5);
        tty.send("y\n");
        let (stdout, dialogue) = tty.finish(0);
        assert_hidden(&stdout, &dialogue);
        assert_eq!(
            rig.recovery_log(),
            [
                "check:needs_key",
                "earlier_skip:accepted",
                "check:skipped",
                "place:skipped"
            ]
        );

        let nothing = recorded("nothing_after_skip");
        let sentence = nothing["sentence"].as_str().unwrap();
        assert!(stdout.contains("Your backup is back."));
        assert!(stdout.contains(sentence), "{stdout}");
        assert!(stdout.contains("What you still need to do:"), "{stdout}");
        assert!(!stdout.contains("Credential Vault is back."));
        let status = serde_json::to_value(rig.try_status().await.unwrap()).unwrap();
        assert_eq!(status["run"]["state"], "done");
        let todo = status["todo"]["rows"].as_array().unwrap();
        let todo: Vec<_> = todo
            .iter()
            .filter(|row| row["module"] == "claustrum")
            .collect();
        assert_eq!(todo.len(), 1);
        for member in ["code", "group", "values"] {
            assert_eq!(todo[0][member], nothing["todo"][0][member]);
        }
        assert_eq!(todo[0]["values"]["needs_key_id"]["id"], ID);
        let output = rig.ck(&["--status", &run]);
        assert!(String::from_utf8_lossy(&output.stdout).contains(sentence));
    }

    #[tokio::test]
    async fn stopping_the_earlier_key_question_skips_nothing() {
        let (rig, run) = stopped(WITH_ID).await;
        for confirming in [false, true] {
            for stop in ["\x03", "\x04", "\x1a", "signal"] {
                let mut tty = rig.recovery_tty(&["--continue", &run]);
                tty.expect(ASKS, 1);
                if confirming {
                    tty.send("\n");
                    tty.expect(CONFIRM, 1);
                    // Not even a yes counts before Enter.
                    tty.send("y");
                }
                if stop == "signal" {
                    use rustix::process::{kill_process_group, Pid, Signal};
                    let group =
                        Pid::from_raw(tty.foreground().unwrap().try_into().unwrap()).unwrap();
                    kill_process_group(group, Signal::TERM).unwrap();
                } else {
                    tty.send(stop);
                }
                let (stdout, dialogue) = tty.finish(1);
                assert_hidden(&stdout, &dialogue);
                assert!(dialogue.contains(STOPPED), "{dialogue}");
                assert!(!stdout.contains(GOES_ON));
                assert_eq!(rig.recovery_log(), ["check:needs_key"]);
                assert_eq!(rig.status().await.state, RestoreStatusState::Partial);
            }
        }
    }

    #[tokio::test]
    async fn stopping_the_earlier_key_question_of_a_followed_run_shows_how_to_go_on() {
        let (rig, run) = begin(WITH_ID, true).await;
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        rig.wait_for_fixture_output("stdout", GOES_ON).await;
        rig.unflag("park-check-claustrum");
        tty.expect(ASKS, 1);
        tty.send("\x03");
        let (stdout, dialogue) = tty.finish(1);
        assert_hidden(&stdout, &dialogue);
        assert!(dialogue.contains(STOPPED));
        assert_eq!(dialogue.matches(ASKS).count(), 1);
        assert!(stdout.contains(NEEDS_IN_TERMINAL));
        assert!(stdout.contains(&format!("To go on with it: ck restore --continue {run}")));
        assert_eq!(rig.recovery_log(), ["check:needs_key"]);
    }

    #[tokio::test]
    async fn a_restarted_vault_gets_its_step_once_more_before_the_question() {
        for skip in [false, true] {
            let (rig, run) = stopped(WITH_ID).await;
            rig.unflag("vault-asks");
            let mut tty = rig.recovery_tty(&["--continue", &run]);
            for count in 1..=2 {
                tty.expect(ASKS, count);
                if skip {
                    tty.send("\n");
                    tty.expect(CONFIRM, count);
                    tty.send("yes\n");
                } else {
                    tty.send(WORDS);
                }
                tty.expect(AGAIN, 1);
            }
            let (stdout, dialogue) = tty.finish(0);
            assert_hidden(&stdout, &dialogue);
            assert_eq!(dialogue.matches(ASKS).count(), 2);
            assert_eq!(dialogue.matches(AGAIN).count(), 1);
            assert_eq!(stdout.matches(GOES_ON).count(), 2);
            let (what, then) = if skip {
                ("earlier_skip", "skipped")
            } else {
                ("earlier_key", "has_key")
            };
            assert_eq!(
                rig.recovery_log(),
                [
                    "check:needs_key".to_owned(),
                    format!("{what}:forgot"),
                    "check:needs_key".into(),
                    format!("{what}:accepted"),
                    format!("check:{then}"),
                    format!("place:{then}")
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_vault_that_always_forgets_ends_the_question_after_one_more_step() {
        let (rig, run) = stopped(WITH_ID).await;
        rig.flag("forgetful-vault", "");
        rig.unflag("vault-asks");
        let mut tty = rig.recovery_tty(&["--continue", &run]);
        for count in 1..=2 {
            tty.expect(ASKS, count);
            tty.send(WORDS);
        }
        let (stdout, dialogue) = tty.finish(1);
        assert_hidden(&stdout, &dialogue);
        assert_eq!(dialogue.matches(ASKS).count(), 2);
        assert!(dialogue.contains("The vault couldn't check the key now. Try again later."));
        assert_eq!(stdout.matches(GOES_ON).count(), 1);
        assert_eq!(
            rig.recovery_log(),
            [
                "check:needs_key",
                "earlier_key:forgot",
                "check:needs_key",
                "earlier_key:forgot"
            ]
        );
        assert_eq!(rig.status().await.state, RestoreStatusState::Partial);
    }
}
