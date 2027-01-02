use super::*;

mod samples;
use cortexkit_test_support::ScratchDir;
use std::io::BufRead as _;

/// A process that another test is just starting holds a copy of every lock of
/// this one until it runs its own program, so a finished run can look alive for
/// a moment.
fn started(root: &Path) -> UpdateRun {
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match UpdateRun::begin(root).unwrap() {
            Begin::Started(run) => return run,
            Begin::Running(_) if std::time::Instant::now() < limit => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Begin::Running(seen) => panic!("{seen:?} runs"),
        }
    }
}

fn lines(root: &Path, id: &str) -> Vec<Value> {
    fs::read(records::file(root, id))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect()
}

fn time(text: &str) -> DateTime<Utc> {
    NaiveDateTime::parse_from_str(text, STAMP)
        .unwrap()
        .and_utc()
}

#[test]
fn unattended_starters_for_one_intent_create_only_one_run() {
    let root = ScratchDir::new("unattended-starts");
    let id = "20270101T001000Z-0010";
    let plan = "ab".repeat(32);
    let device = "cd".repeat(16);
    let go = std::sync::Barrier::new(2);
    let own = || {
        go.wait();
        UpdateRun::begin_unattended(root.path(), id, None)
            .unwrap()
            .inspect(|run| {
                assert!(run.start_unattended(&plan, &device, "1798762200000"));
            })
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(own);
        let b = own();
        (a.join().unwrap(), b)
    });
    assert_ne!(a.is_some(), b.is_some());
    let run = a.or(b).unwrap();
    assert_eq!(records::ids(root.path()).unwrap(), [id]);
    let first = &lines(root.path(), run.id())[0];
    assert_eq!(first["plan_digest"], plan);
    assert_eq!(first["by"], device);
    assert_eq!(first["issued_at_ms"], "1798762200000");
}

#[test]
fn unattended_intent_resumes_before_first_line_but_not_after_it() {
    let root = ScratchDir::new("unattended-restart");
    let id = "20270101T001000Z-0011";
    fs::create_dir(records::folder(root.path())).unwrap();
    stopping::initialize(root.path(), id, true).unwrap();
    // At first only the daemon's intent exists. Simulate a worker lost before
    // its first journal line by leaving the reservation's empty file behind.
    drop(
        UpdateRun::begin_unattended(root.path(), id, None)
            .unwrap()
            .unwrap(),
    );
    let next = UpdateRun::begin_unattended(root.path(), id, None)
        .unwrap()
        .unwrap();
    assert!(next.start_unattended(&"ab".repeat(32), &"cd".repeat(16), "1798762200000"));
    drop(next);
    // Once there is a start line, the daemon returns this run even when the
    // answer was lost. A stale launch request must not execute it again.
    assert!(UpdateRun::begin_unattended(root.path(), id, None)
        .unwrap()
        .is_none());
    assert_eq!(records::ids(root.path()).unwrap(), [id]);
    assert_eq!(lines(root.path(), id).len(), 1);
}

#[test]
fn unattended_run_records_an_unanswered_prompt_without_changing_anything() {
    let root = ScratchDir::new("unattended-prompt");
    let id = "20270101T001000Z-0012";
    let run = UpdateRun::begin_unattended(root.path(), id, None)
        .unwrap()
        .unwrap();
    assert!(run.start_unattended(&"ab".repeat(32), &"cd".repeat(16), "1798762200000"));
    run.prompt_watcher()(PromptEvent::NotApproved, None);
    run.stop_unfinished(Some("the service asked and nobody answered"));
    let seen = records::read(root.path(), id).unwrap().unwrap();
    assert_eq!(seen.run.state, UpdateRunState::Failed);
    assert_eq!(seen.run.result, Some(UpdateRunResult::NothingChanged));
    assert_eq!(seen.run.error.unwrap().code, "not_approved");
}

#[test]
fn unattended_run_with_an_old_plan_says_that_nothing_changed() {
    use crate::setup::Recovered;
    for (number, recovered, result) in [
        ("0013", None, UpdateRunResult::NothingChanged),
        ("0014", Some(Recovered::PutBack), UpdateRunResult::Failed),
    ] {
        let root = ScratchDir::new("unattended-stale");
        let id = format!("20270101T001000Z-{number}");
        let run = UpdateRun::begin_unattended(root.path(), &id, None)
            .unwrap()
            .unwrap();
        assert!(run.start_unattended(&"ab".repeat(32), &"cd".repeat(16), "1798762200000"));
        run.stop_stale(recovered);
        let seen = records::read(root.path(), &id).unwrap().unwrap().run;
        assert_eq!(seen.state, UpdateRunState::Failed);
        assert_eq!(seen.result, Some(result));
        assert_eq!(seen.error.unwrap().code, "plan_stale");
    }
}

#[test]
fn only_an_unattended_refusal_before_the_start_ends_as_nothing_changed() {
    let offline = |run: &UpdateRun| run.stop_unplanned("offline", "no connection");
    let not_started = |run: &UpdateRun| run.stop_unfinished(Some("could not start"));
    let cannot_ask = |run: &UpdateRun| {
        run.prompt_watcher()(PromptEvent::CouldNotAsk, None);
        run.stop_unfinished(Some("nobody could be asked"));
    };
    let recovering = |run: &UpdateRun| {
        run.set_recovering(true);
        cannot_ask(run);
    };
    type Refusal<'a> = &'a dyn Fn(&UpdateRun);
    let refusals: [(Refusal<'_>, UpdateRunResult); 4] = [
        (&offline, UpdateRunResult::NothingChanged),
        (&not_started, UpdateRunResult::NothingChanged),
        (&cannot_ask, UpdateRunResult::NothingChanged),
        (&recovering, UpdateRunResult::Failed),
    ];
    for (refuse, result) in refusals {
        let root = ScratchDir::new("unattended-refusal");
        let id = "20270101T001000Z-0015";
        let run = UpdateRun::begin_unattended(root.path(), id, None)
            .unwrap()
            .unwrap();
        assert!(run.start_unattended(&"ab".repeat(32), &"cd".repeat(16), "1798762200000"));
        refuse(&run);
        let seen = records::read(root.path(), id).unwrap().unwrap().run;
        assert_eq!(seen.state, UpdateRunState::Failed);
        assert_eq!(seen.result, Some(result));
        assert!(seen.error.is_some());

        // A person who started it here reads the error itself.
        let root = ScratchDir::new("attended-refusal");
        let run = started(root.path());
        run.start(None, None);
        refuse(&run);
        let seen = records::newest(root.path()).unwrap().unwrap().run;
        assert_eq!(seen.result, Some(UpdateRunResult::Failed));
    }
}

#[test]
fn drain_wait_stream_reports_changes_and_ten_second_heartbeats_then_ends_once() {
    use crate::setup::restart_wait::WaitStream;
    use subc_control::SupervisorDrain;
    use subc_protocol::session::DrainWaitingWork;
    let root = ScratchDir::new("upgrade-drain-report");
    let run = started(root.path());
    run.start(None, None);
    let module = "example-runner";
    let at = std::time::Instant::now();
    UpdateRun::with_log(Some(&run), || {
        let mut stream = WaitStream::new(module, module);
        let report = |elapsed: u64| {
            SupervisorDrain::new(420_000 + elapsed, 180_000 - elapsed).with_report(
                vec![DrainWaitingWork::new("consultation", 542_000 + elapsed).with_phase("answer")],
                None,
            )
        };
        stream.observe(at, &report(0));
        stream.observe(at + Duration::from_secs(9), &report(9_000));
        stream.observe(at + Duration::from_secs(10), &report(10_000));
        stream.end();
        stream.end();
        run.done(module, "updated");
    });
    let recorded = lines(root.path(), run.id());
    assert_eq!(recorded.len(), 5);
    let sample = include_str!("../../../../../vectors/drain-wait-v1/upgrade-wait.jsonl");
    for (got, example) in recorded[1..].iter().zip(sample.lines()) {
        let mut expected: Value = serde_json::from_str(example).unwrap();
        // The shared drain fixture omits the update-run fields.
        expected["can_stop"] = json!(false);
        expected["seq"] = got["seq"].clone();
        assert_eq!(*got, expected);
    }
}

#[test]
fn a_download_that_does_not_fit_says_so() {
    for detail in [
        "curl: (23) Failure writing output to destination, passed 5792 returned 2966",
        "could not write the archive: No space left on device (os error 28)",
        "There is not enough space on the disk.",
    ] {
        let (cause, sentence) = recorder::why_no_download(detail);
        assert_eq!(cause.code, "disk_too_full", "{detail}");
        assert!(
            sentence.contains("isn't enough room on the disk"),
            "{sentence}"
        );
    }
    let (cause, sentence) = recorder::why_no_download("curl: (56) Recv failure");
    assert_eq!(cause.code, "download_failed");
    assert!(sentence.contains("network connection"), "{sentence}");
}

#[test]
fn clock_failure_in_an_upgrade_download_has_the_clock_cause_and_local_time() {
    let detail = "curl: (60) SSL certificate problem: certificate has expired";
    let (cause, sentence) = recorder::why_no_download(detail);
    let envelope = crate::causes::one(cause).add_to_object(None);
    crate::causes::tests::pin(&envelope, "network_clock_wrong");
    assert!(super::super::download_clock::ClockWrong::from_sentence(&sentence).is_some());
    assert!(!sentence.contains(detail));
}

#[test]
fn clock_failure_in_the_upgrade_terminal_keeps_the_raw_error_in_the_log() {
    let root = ScratchDir::new("upgrade-clock-failure");
    let run = started(root.path());
    let raw = "curl: (60) SSL certificate problem: certificate has expired";
    let (cause, sentence) = recorder::why_no_download(raw);
    run.log(raw);
    run.error(
        "download_failed",
        &sentence,
        true,
        Some(raw),
        &causes::one(cause),
    );
    let normal = run.failure_for_terminal(raw, false).unwrap();
    assert!(normal.starts_with(&sentence));
    assert!(!normal.contains(raw));
    assert!(run.failure_for_terminal(raw, true).unwrap().contains(raw));
}

#[test]
fn a_run_id_is_greater_than_the_last_one_after_the_clock_was_set_back() {
    let now = time("20261222T160000Z");
    let id = records::next_id(None, now).unwrap();
    assert!(records::is_run_id(&id) && id.starts_with("20261222T160000Z-"));
    let after = records::next_id(Some("20270101T000059Z-ffff"), now).unwrap();
    assert!(after.starts_with("20270101T000100Z-"), "{after}");
    let same = records::next_id(Some(&id), now).unwrap();
    assert!(same.starts_with("20261222T160001Z-"), "{same}");
}

#[test]
fn only_one_run_goes_on_and_the_five_newest_files_stay() {
    let root = ScratchDir::new("update-run-one");
    let mut ids = Vec::new();
    for _ in 0..7 {
        let run = started(&root);
        let Begin::Running(seen) = UpdateRun::begin(&root).unwrap() else {
            panic!("two runs at once");
        };
        assert_eq!(seen.run.run_id, run.id());
        run.start(Some("ab"), None);
        ids.push(run.id().to_owned());
        // The lock ends with the last clone, however the run ended.
    }
    assert_eq!(records::ids(&root).unwrap(), ids[2..]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&records::folder(&root)), 0o700);
        assert_eq!(mode(&records::file(&root, &ids[6])), 0o600);
    }
    // A run that ended before its first line leaves nothing behind.
    let empty = started(&root).id().to_owned();
    drop(started(&root));
    assert!(!records::ids(&root).unwrap().contains(&empty));
}

/// A start gives up after a while and takes its request back. The process that it
/// started may get its turn later; an update that nobody expects must not begin.
#[test]
fn a_start_that_was_given_up_begins_no_update() {
    let root = ScratchDir::new("update-run-given-up");
    file_modes::create_private_directory(&records::folder(&root)).unwrap();
    assert!(answer_starter(&root, "1-2").is_none());
    assert!(records::ids(&root).unwrap().is_empty());

    let request = records::folder(&root).join(".start-1-2");
    create_private(&request).unwrap();
    let run = answer_starter(&root, "1-2").expect("this start still waits");
    let answer: Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    assert_eq!(answer["run_id"], run.id());
}

#[test]
fn every_text_for_the_person_is_one_short_line_and_causes_stand_apart() {
    let root = ScratchDir::new("update-run-text");
    let run = started(&root);
    let long = format!("two\nlines\u{7} {}", "x".repeat(400));
    run.start(Some("ab"), Some("0.26.0"));
    run.working("core", &long, Some((1, 2)));
    run.notice(&long);
    run.error(
        "update_failed",
        &long,
        true,
        Some("GET https://user:secret@example.test/a.zip?token=hidden failed"),
        &causes::one(causes::new(words::UPDATE_FAILED)),
    );
    run.up_to_date(None);
    run.notice("after the end");
    let lines = lines(&root, run.id());
    for (at, line) in lines.iter().enumerate() {
        assert_eq!(line["seq"], at as u64 + 1);
        assert_eq!(line["schema"], "ck.setup.event/v1");
        for key in ["text", "sentence"] {
            if let Some(text) = line[key].as_str() {
                assert!(text.chars().count() <= 300, "{text}");
                assert!(!text.chars().any(char::is_control), "{text}");
            }
        }
    }
    let detail = lines[3]["detail"].as_str().unwrap();
    assert!(detail.contains("example.test/a.zip"), "{detail}");
    assert!(!detail.contains("secret") && !detail.contains("hidden"));
    let cause = crate::causes::tests::pin(&lines[3], "update_failed");
    assert!(cause.values.is_empty());
    let kinds: Vec<_> = lines.iter().map(|line| &line["type"]).collect();
    assert_eq!(
        kinds,
        [
            "start",
            "part",
            "notice",
            "error",
            "nothing_changed",
            "summary",
            "end"
        ]
    );
}

#[test]
fn a_no_is_no_error_and_a_prompt_that_never_came_is_one() {
    let root = ScratchDir::new("update-run-prompt");
    for (event, kinds) in [
        (
            PromptEvent::NotApproved,
            &[
                "start",
                "prompt",
                "prompt_end",
                "nothing_changed",
                "summary",
                "end",
            ][..],
        ),
        (
            PromptEvent::CouldNotAsk,
            &["start", "prompt", "prompt_end", "error", "summary", "end"],
        ),
    ] {
        let run = started(&root);
        let watcher = run.prompt_watcher();
        watcher(PromptEvent::Asking { again: false }, None);
        let origin = Causes::from_object(&json!({"causes": [
            {"code": "verify_declined", "group": "permission"}
        ]}));
        watcher(event, origin);
        run.stop_unfinished(Some("declined"));
        let lines = lines(&root, run.id());
        let found: Vec<_> = lines.iter().map(|line| &line["type"]).collect();
        assert_eq!(found, kinds);
        let code = if event == PromptEvent::NotApproved {
            "not_approved"
        } else {
            "cannot_verify"
        };
        crate::causes::tests::pin(&lines[3], code);
        assert_eq!(lines[3]["causes"][1]["module"], "subc");
        assert_eq!(lines[3]["causes"][1]["code"], "verify_declined");
    }
}

#[test]
fn following_a_run_ends_with_its_last_line_or_with_its_process() {
    let root = ScratchDir::new("update-run-follow");
    let run = started(&root);
    let id = run.id().to_owned();
    run.start(Some("ab"), None);
    let follower = thread::spawn({
        let (root, id) = (root.path().to_owned(), id.clone());
        move || {
            let mut out = Vec::new();
            let code = follow(&root, &id, &mut out).unwrap();
            (code, out)
        }
    });
    run.phase(Phase::Install);
    run.end(&Outcome::new(1, UpdateRunResult::Partly));
    let (code, out) = follower.join().unwrap();
    assert_eq!(code, Some(1));
    assert_eq!(out, fs::read(records::file(&root, &id)).unwrap());
    drop(run);

    let run = started(&root);
    let id = run.id().to_owned();
    run.start(Some("ab"), None);
    drop(run);
    let mut out = Vec::new();
    assert_eq!(follow(&root, &id, &mut out).unwrap(), Some(1));
    let said: Vec<Value> = out
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    assert_eq!(said[1]["code"], "interrupted");
    assert_eq!(said[2]["type"], "end");
    assert_eq!(said[2]["seq"], 3);
    assert_eq!(said[2]["upgrade"], Value::Null);
    // The file stays as the run left it.
    assert_eq!(lines(&root, &id).len(), 1);
    assert_eq!(
        follow(&root, "20201222T160000Z-4f9a", &mut Vec::new()).unwrap(),
        None
    );
}

/// The computer can lose its power while the first program is exchanged.
#[test]
fn the_first_line_is_on_the_disk_before_anything_else_is_said() {
    let root = ScratchDir::new("update-run-synced");
    let run = started(&root);
    run.start(Some("ab"), None);
    let first = fs::metadata(records::file(&root, run.id())).unwrap().len();
    assert!(first > 0);
    assert_eq!(run.state().synced, first);

    // The first line comes by itself, too.
    drop(run);
    let run = started(&root);
    run.phase(Phase::Install);
    assert!(run.state().synced > 0);
}

/// On a full disk a line can be cut off in the middle.
#[test]
fn a_line_that_was_not_written_completely_damages_no_other() {
    let root = ScratchDir::new("update-run-half");
    let run = started(&root);
    run.start(Some("ab"), None);
    {
        let mut state = run.state();
        state.file.write_all(b"{\"type\":\"pha").unwrap();
        let written = state.written;
        state.file.set_len(written).unwrap();
        state.file.seek(SeekFrom::Start(written)).unwrap();
    }
    run.phase(Phase::Check);
    assert_eq!(lines(&root, run.id())[1]["phase"], "check");
}
