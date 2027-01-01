use super::*;

use std::collections::VecDeque;
use std::ffi::OsString;

use serde_json::json;

const FLEET: &str = "fedcba9876543210fedcba9876543210";
const SAMPLE: &str = r#"{"recovery_key_id":null,"recovery_change_pending":false,"fleet_recovery_key_id":"fedcba9876543210fedcba9876543210","fleet_recovery_key_conflict":false,"new_field":7}"#;

#[test]
fn status_json_requires_all_four_fields_but_allows_new_members() {
    let status: Status = serde_json::from_str(SAMPLE).unwrap();
    assert_eq!(status.recovery_key_id.0, None);
    assert!(!status.recovery_change_pending);
    assert_eq!(status.fleet_recovery_key_id.0.as_deref(), Some(FLEET));
    assert!(!status.fleet_recovery_key_conflict);

    let sample: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
    for field in [
        "recovery_key_id",
        "recovery_change_pending",
        "fleet_recovery_key_id",
        "fleet_recovery_key_conflict",
    ] {
        let mut old = sample.clone();
        old.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<Status>(old).is_err(),
            "missing {field}"
        );
    }
    assert!(serde_json::from_str::<Status>(
        &SAMPLE.replace(FLEET, "gggggggggggggggggggggggggggggggg")
    )
    .is_err());
}

fn status(kept: bool, pending: bool, fleet: bool, conflict: bool) -> Status {
    serde_json::from_value(json!({
        "recovery_key_id": kept.then_some("0123456789abcdef0123456789abcdef"),
        "recovery_change_pending": pending,
        "fleet_recovery_key_id": fleet.then_some(FLEET),
        "fleet_recovery_key_conflict": conflict,
    }))
    .unwrap()
}

/// An older vault, and nothing here that could tell yet whether there are other
/// computers.
#[test]
fn the_answer_first_computer_offers_a_new_key_over_an_older_vault() {
    use SetupComputer::{Additional, First};
    let no_key = status(false, false, false, false);
    let unknown = membership(None, true);
    let decision = |answer| decide(Some(&no_key), true, with_answer(unknown, answer));
    assert_eq!(decision(Some(First)), Decision::Create);
    assert_eq!(decision(Some(Additional)), Decision::Unheard);
    assert_eq!(decision(None), Decision::CreateLater);
    let fleet = with_answer(Membership::Fleet, Some(First));
    assert_eq!(decide(Some(&no_key), true, fleet), Decision::Unheard);
}

#[test]
fn a_reinstalled_kept_vault_does_not_offer_to_create_a_key_without_membership() {
    let no_key = status(false, false, false, false);
    let existing = super::super::vault_existed_for_recovery(false, true, false);
    assert_eq!(
        decide(Some(&no_key), true, membership(None, existing)),
        Decision::CreateLater
    );
    let replaced = super::super::vault_existed_for_recovery(false, true, true);
    assert_eq!(
        decide(Some(&no_key), true, membership(None, replaced)),
        Decision::Create
    );
}

#[test]
fn recovery_decisions_cover_first_joined_joining_and_skipped_runs() {
    use Membership::{First, Fleet};

    for (status, account, expected) in [
        (
            Some(status(true, false, false, false)),
            First,
            Decision::Kept,
        ),
        (
            Some(status(false, true, true, false)),
            Fleet,
            Decision::Pending { kept: false },
        ),
        (
            Some(status(true, true, true, false)),
            Fleet,
            Decision::Pending { kept: true },
        ),
        (
            Some(status(false, false, true, false)),
            First,
            Decision::Import(FLEET),
        ),
        (
            Some(status(false, false, true, false)),
            Fleet,
            Decision::Import(FLEET),
        ),
        (
            Some(status(false, false, true, true)),
            Fleet,
            Decision::Conflict,
        ),
        (None, First, Decision::CreateLater),
        (None, Fleet, Decision::ImportLater),
    ] {
        assert_eq!(decide(status.as_ref(), true, account), expected);
    }
    let only_this = json!({"result": {"hub": null, "devices": []}});
    let remote_hub = json!({"hub": {"source": "peer"}, "devices": []});
    let other_computer =
        json!({"hub": {"source": "self"}, "devices": [{"device_class": "computer"}]});
    let remote_unpaired =
        json!({"hub": null, "devices": [], "unpaired_hub": {"fingerprint": "other-computer"}});
    let malformed = json!({"hub": null, "devices": null});
    let no_key = status(false, false, false, false);
    for (devices, existing, account, expected) in [
        (None, false, First, Decision::Create),
        (Some(&only_this), true, First, Decision::Create),
        (Some(&remote_hub), true, Fleet, Decision::Unheard),
        (Some(&other_computer), true, Fleet, Decision::Unheard),
        (Some(&remote_unpaired), true, Fleet, Decision::Unheard),
        (
            Some(&malformed),
            true,
            Membership::Unknown,
            Decision::CreateLater,
        ),
        (None, true, Membership::Unknown, Decision::CreateLater),
    ] {
        let actual = membership(devices, existing);
        assert_eq!(actual, account);
        assert_eq!(decide(Some(&no_key), true, actual), expected);
    }
    // Another computer may keep a key; nothing on this one says so yet.
    assert_eq!(decide(Some(&no_key), true, Fleet), Decision::Unheard);
    let nobody = nobody_has_a_key();
    assert_eq!(decide(Some(&nobody), true, Fleet), Decision::Create);
    assert_eq!(decide(Some(&nobody), false, Fleet), Decision::CreateLater);
    let mut request = subc_core::setup::SetupRequest::install(Vec::new());
    for (stdin, stdout, yes) in [
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        request.yes = yes;
        let may_ask = super::super::setup_would_ask(&request, stdin, stdout);
        assert_eq!(decide(Some(&no_key), may_ask, First), Decision::CreateLater);
        assert_eq!(decide(Some(&no_key), may_ask, Fleet), Decision::Unheard);
        let elsewhere = status(false, false, true, false);
        assert_eq!(
            decide(Some(&elsewhere), may_ask, Fleet),
            Decision::ImportLater
        );
        let kept = status(true, false, false, false);
        assert_eq!(decide(Some(&kept), may_ask, First), Decision::Kept);
    }
}

#[test]
fn retries_fleet_status_with_one_waiting_notice_and_never_creates_on_timeout() {
    let mut retries = Vec::new();
    let resolved = retry_fleet_status(status(false, false, false, false), |waiting_notice| {
        retries.push(waiting_notice);
        if retries.len() < 3 {
            None
        } else {
            Some(status(false, false, true, false))
        }
    });
    assert_eq!(retries, [true, false, false]);
    assert_eq!(
        decide(Some(&resolved), true, Membership::Fleet),
        Decision::Import(FLEET)
    );

    let mut retries = Vec::new();
    let unresolved = retry_fleet_status(status(false, false, false, false), |waiting_notice| {
        retries.push(waiting_notice);
        Some(status(false, false, false, false))
    });
    assert_eq!(retries, [true, false, false, false, false]);
    assert_eq!(
        decide(Some(&unresolved), true, Membership::Fleet),
        Decision::Unheard
    );

    // Once every computer has said that it keeps none, there's nothing to wait for.
    let mut retries = 0;
    let told = retry_fleet_status(nobody_has_a_key(), |_| {
        retries += 1;
        None
    });
    assert_eq!(retries, 0);
    assert_eq!(
        decide(Some(&told), true, Membership::Fleet),
        Decision::Create
    );
}

/// On a new Linux server Setup looked once, while the other parts were still
/// starting, and left the recovery key out.
#[test]
fn a_vault_that_is_still_starting_gets_its_recovery_key_all_the_same() {
    const WAITS: usize = 5;
    let ask = |answers: &[Option<&str>]| {
        let (mut looks, mut waits) = (0, 0);
        let takes = vault_takes_a_key(
            || {
                looks += 1;
                Ok(answers[(looks - 1).min(answers.len() - 1)].map(str::to_owned))
            },
            || {
                waits += 1;
                waits <= WAITS
            },
        );
        (takes.unwrap(), looks)
    };
    assert_eq!(ask(&[Some("ok")]), (true, 1));
    assert_eq!(ask(&[Some("degraded"), None, Some("ok")]), (true, 3));
    assert_eq!(ask(&[Some("degraded")]), (true, WAITS + 1));
    assert_eq!(ask(&[Some("unhealthy")]), (false, WAITS + 1));
    assert_eq!(ask(&[None]), (false, WAITS + 1));
}

/// One login that needs signing in again leaves the vault "degraded" for good.
#[test]
fn an_open_vault_with_a_problem_is_back_and_a_locked_one_is_not() {
    let back =
        |report: serde_json::Value| works(open_vault_health(&report).ok().flatten().as_deref());
    assert!(back(json!({"status": "ok", "metrics": {}})));
    assert!(back(
        json!({"status": "degraded", "summary": "Sign in again.", "metrics": {"expired": 1}})
    ));
    assert!(!back(
        json!({"status": "degraded", "metrics": {"locked": "password_needed"}})
    ));
    for status in ["failing", "unresponsive", "unknown"] {
        assert!(!back(json!({"status": status})), "{status}");
    }
    assert!(!back(json!({"error": "not running"})));
}

/// A vault with one login that must be renewed says "degraded" for good. Setup
/// ended there after the recovery key, with most parts not installed.
#[test]
fn a_vault_whose_problem_stays_lets_setup_go_on_and_a_locked_one_does_not() {
    let seconds = |answers: &[serde_json::Value]| {
        let (clock, looks) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let works = works_again(
            || {
                let look = looks.replace(looks.get() + 1).min(answers.len() - 1);
                open_vault_health(&answers[look])
            },
            || Duration::from_secs(clock.get()),
            || clock.set(clock.get() + 1),
        );
        (works, clock.get())
    };
    let [ok, degraded, starting] =
        ["ok", "degraded", "unknown"].map(|word| json!({"status": word}));
    let locked = json!({"status": "degraded", "metrics": {"locked": "password_needed"}});
    assert_eq!(
        seconds(&[starting.clone(), locked.clone(), degraded.clone(), ok]),
        (Ok(true), 3)
    );
    assert_eq!(seconds(&[degraded]), (Ok(true), PROBLEM_STAYS.as_secs()));
    let closed = Err(subc_core::setup::left_over::VAULT_LOCKED.into());
    assert_eq!(seconds(&[locked]), (closed, PROBLEM_STAYS.as_secs()));
    assert_eq!(seconds(&[starting]), (Ok(false), HEALTH_TIMEOUT.as_secs()));
}

#[test]
fn a_closed_vault_skips_recovery_without_waiting_and_keeps_its_summary() {
    for reason in ["key_missing", "key_store_unavailable", "other_lock"] {
        let report = json!({
            "status": "degraded", "metrics": {"locked": reason},
            "summary": "The system key is unavailable."
        });
        let ready = vault_takes_a_key(
            || open_vault_health(&report),
            || panic!("a closed vault must not be mistaken for one that is starting"),
        );
        assert_eq!(ready.unwrap_err(), "The system key is unavailable.");
    }
}

fn nobody_has_a_key() -> Status {
    Status {
        fleet_recovery_key_known: true,
        ..status(false, false, false, false)
    }
}

/// Only a key that exists can be brought here, so only then the command is named.
#[test]
fn without_word_from_the_other_computer_no_command_is_named_that_cannot_work() {
    assert!(!UNHEARD.contains("import"));
    assert!(!UNHEARD.contains("<id>"));
    assert!(!WAITING.contains("ID"));
}

/// A person with one computer has nothing to bring a key from, and a small
/// installation has no Connected Devices that could say so.
#[test]
fn a_single_computer_is_told_to_make_a_key_and_never_to_import_one() {
    let no_key = status(false, false, false, false);
    let alone = membership(None, true);
    for may_ask in [false, true] {
        for status in [Some(&no_key), None] {
            let decision = decide(status, may_ask, alone);
            assert_eq!(how_later(&decision, false), LATER);
        }
    }
    assert_eq!(later_line(alone), LATER);
    assert!(LATER.contains("ck auth recovery-key create") && !LATER.contains("import"));

    // `ck stack status` still says only what it knows.
    assert_eq!(left_over(&no_key, alone), Some(RecoveryKey::Unheard));

    let elsewhere = status(false, false, true, false);
    let decision = decide(Some(&elsewhere), false, alone);
    assert_eq!(how_later(&decision, false), IMPORT_LATER);
    assert_eq!(later_line(Membership::Fleet), IMPORT_LATER);
}

#[test]
fn without_alfonso_nothing_about_the_recovery_key_sends_the_person_there() {
    assert_eq!(how_later(&Decision::Unheard, true), UNHEARD);
    for line in [
        how_later(&Decision::Unheard, false),
        how_later(&Decision::CreateLater, false),
        how_later(&Decision::ImportLater, false),
        FILE_LATER_IN_A_TERMINAL,
    ] {
        assert!(!line.contains("Alfonso"), "{line}");
        assert!(line.contains("ck auth "), "{line}");
    }
    let mut runner = Fake {
        exits: [Ok(Exit::Refused(22))].into(),
        without_alfonso: true,
        ..Fake::default()
    };
    execute(&mut runner, Action::CreateFile(Path::new("/synthetic/key")));
    assert!(runner
        .calls
        .contains(&Call::Notice(FILE_LATER_IN_A_TERMINAL.into())));
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    SetRunning(bool),
    Health,
    ClearWords,
    Command(Vec<OsString>),
    Acknowledge,
    Notice(String),
}

#[derive(Default)]
struct Fake {
    calls: Vec<Call>,
    exits: VecDeque<io::Result<Exit>>,
    acknowledge: Option<io::Result<Exit>>,
    stop: Option<Result<(), String>>,
    start: Option<Result<(), String>>,
    health: Option<Result<(), String>>,
    interrupted: bool,
    panic_in_command: bool,
    start_may_ask: bool,
    without_alfonso: bool,
}

impl Runner for Fake {
    fn alfonso(&self) -> bool {
        !self.without_alfonso
    }

    fn set_running(&mut self, running: bool) -> Result<(), String> {
        self.calls.push(Call::SetRunning(running));
        if running {
            self.start.take()
        } else {
            self.stop.take()
        }
        .unwrap_or(Ok(()))
    }

    fn start_may_ask(&mut self) -> bool {
        self.start_may_ask
    }

    fn wait_healthy(&mut self) -> Result<(), String> {
        self.calls.push(Call::Health);
        self.health.take().unwrap_or(Ok(()))
    }

    fn clear_words(&mut self) -> io::Result<()> {
        self.calls.push(Call::ClearWords);
        Ok(())
    }

    fn command(&mut self, args: &[&OsStr]) -> io::Result<Exit> {
        self.calls.push(Call::Command(
            args.iter().map(|arg| arg.to_os_string()).collect(),
        ));
        assert!(
            !self.panic_in_command,
            "forced panic during terminal command"
        );
        self.exits.pop_front().expect("unexpected vault command")
    }

    fn acknowledge(&mut self) -> io::Result<Exit> {
        self.calls.push(Call::Acknowledge);
        self.acknowledge.take().unwrap_or(Ok(Exit::Success))
    }

    fn interrupted(&mut self) -> bool {
        self.interrupted
    }

    fn notice(&mut self, line: &str) {
        self.calls.push(Call::Notice(line.into()));
    }
}

const NEW_FILE: &str = "/home/ada/my key.ckrecovery";

fn command(args: &[&str]) -> Call {
    Call::Command(args.iter().map(OsString::from).collect())
}

fn answer_first_computer(input: &str, runner: &mut Fake) -> (Option<Attempt>, Vec<String>) {
    let mut input = input.as_bytes();
    let mut transcript = Vec::new();
    let result = offer_create(
        false,
        false,
        |question| {
            let mut out = Vec::new();
            let choice =
                presentation::ask_paragraph_question(&question, 100, &mut input, &mut out)?;
            assert_eq!(out.pop(), Some(b' '), "space after the answer prompt");
            transcript.push(String::from_utf8(out).unwrap());
            Ok::<_, io::Error>(choice)
        },
        |kind| {
            Ok(match kind {
                NewKey::Words => execute(runner, Action::Create),
                NewKey::File => execute(runner, Action::CreateFile(Path::new(NEW_FILE))),
            })
        },
    )
    .unwrap();
    (result, transcript)
}

#[test]
fn show_clears_the_screen_before_create_then_restarts_and_acknowledges_without_export() {
    let mut runner = Fake {
        exits: [Ok(Exit::Success)].into(),
        ..Fake::default()
    };
    let result = answer_first_computer("1\n1\n", &mut runner).0.unwrap();
    assert_eq!(
        runner.calls,
        [
            Call::SetRunning(false),
            Call::ClearWords,
            command(&["recovery-key", "create"]),
            Call::SetRunning(true),
            Call::Acknowledge,
            Call::Health,
        ]
    );
    assert_eq!(result.summary, Summary::Created);
    assert!(!result.interrupted);
    assert_eq!(result.restart_error, None);
}

/// The vault makes the key, saves the file and asks for the password twice. No words
/// appear, so the screen stays and nobody has to write anything down.
#[test]
fn a_protected_file_is_made_by_the_vault_and_shows_no_words() {
    let create = || command(&["recovery-key", "create", "--to", NEW_FILE]);
    let run = |exits: Vec<Exit>| {
        let mut runner = Fake {
            exits: exits.into_iter().map(Ok).collect(),
            ..Fake::default()
        };
        let result = answer_first_computer("1\n2\n", &mut runner).0.unwrap();
        assert_eq!(runner.calls[0], Call::SetRunning(false));
        assert_eq!(runner.calls[1], Call::Notice(CHOOSE_PASSWORD.into()));
        assert!(runner
            .calls
            .ends_with(&[Call::SetRunning(true), Call::Health]));
        let end = runner.calls.len() - 2;
        (result.summary, runner.calls[2..end].to_vec())
    };
    assert_eq!(run(vec![Exit::Success]), (Summary::Saved, vec![create()]));

    // A mistyped password is asked for again, but not forever.
    let mistyped = || Exit::Refused(PASSWORD_REFUSED);
    let said = || Call::Notice(refusal_message(PASSWORD_REFUSED).unwrap().into());
    assert_eq!(
        run(vec![mistyped(), Exit::Success]),
        (Summary::Saved, vec![create(), said(), create()])
    );
    let later = || Call::Notice(FILE_LATER.into());
    assert_eq!(
        run(vec![mistyped(), mistyped(), mistyped()]),
        (
            Summary::NotSetUp,
            vec![
                create(),
                said(),
                create(),
                said(),
                create(),
                said(),
                later()
            ]
        )
    );

    // Somebody else was quicker with a file of this name. Theirs stays.
    let exists = Call::Notice(refusal_message(22).unwrap().into());
    assert_eq!(
        run(vec![Exit::Refused(22)]),
        (Summary::NotSetUp, vec![create(), exists, later()])
    );
    // Whether there is a key now, only the vault knows.
    assert_eq!(
        run(vec![Exit::Refused(1)]),
        (Summary::NotSetUp, vec![create()])
    );
}

#[test]
fn the_place_for_the_protected_file_is_always_a_new_one() {
    let home = cortexkit_test_support::ScratchDir::new("recovery-file-place");
    let ask = |answers: &str| {
        let mut output = Vec::new();
        let path = read_new_path(Some(home.path()), &mut answers.as_bytes(), &mut output).unwrap();
        (path, String::from_utf8(output).unwrap())
    };
    let usual = home.path().join(FILE_NAME);
    let (path, said) = ask("\n");
    assert_eq!(path.as_ref(), Some(&usual));
    assert_eq!(
        said,
        format!("Save the protected file as [{}]: ", usual.display())
    );

    std::fs::write(&usual, "mine").unwrap();
    let (path, said) = ask("\n~/missing/key\n~/new key\n");
    assert_eq!(path, Some(home.path().join("new key")));
    assert!(
        said.contains("is there already. Choose another name."),
        "{said}"
    );
    assert!(
        said.contains("isn't there. Choose another place."),
        "{said}"
    );
    assert_eq!(std::fs::read_to_string(&usual).unwrap(), "mine");

    let documents = home.path().join("Documents");
    std::fs::create_dir(&documents).unwrap();
    let expected = if cfg!(target_os = "macos") {
        // `usual` is taken, so the answer that follows counts.
        home.path().join("other")
    } else {
        documents.join(FILE_NAME)
    };
    assert_eq!(ask("\n~/other\n").0, Some(expected));
    assert_eq!(ask("").0, None, "the input ended without an answer");
}

#[test]
fn skip_or_dismiss_never_runs_create() {
    let mut runner = Fake::default();
    for answers in ["1\n3\n", "1\n", "1\n4\n3\n"] {
        assert!(answer_first_computer(answers, &mut runner).0.is_none());
    }
    let (attempt, transcript) = answer_first_computer("", &mut runner);
    assert!(attempt.is_none());
    assert_eq!(
        transcript.len(),
        1,
        "dismissal stops at the vault introduction"
    );
    assert!(runner.calls.is_empty());
}

#[test]
fn first_computer_plain_transcripts_match_golden() {
    let (_, transcript) = answer_first_computer("1\n3\n", &mut Fake::default());
    assert_eq!(transcript.len(), 2);
    let recovery = if cfg!(target_os = "macos") {
        "recovery-key-plain"
    } else {
        "recovery-key-plain-other-systems"
    };
    for (name, text) in ["vault-intro-plain", recovery].iter().zip(transcript) {
        check_golden(name, &(text + "\n"));
    }
}

#[test]
fn first_computer_frames_match_golden() {
    use ck_ui::screens::setup::{paragraph_question_fits, render};
    use ck_ui::setup::{Mark, Row, SetupView};
    use ratatui::{buffer::Buffer, layout::Rect};
    use subc_core::setup::vault_password::{before_a_fresh_start, what_helps};

    // After a wrong password for a vault that holds something.
    let (seen, asked) = std::sync::mpsc::channel();
    let ask: subc_core::setup::vault_password::QuestionPrompt = std::sync::Arc::new(move |page| {
        seen.send(page).unwrap();
        None
    });
    what_helps(&ask, || unreachable!("nobody chose it"));
    let forgotten = asked.recv().unwrap();
    let fresh_start = before_a_fresh_start(
        Path::new("/home/ada/.local/share/cortexkit.before-20261225-182233"),
        None,
    );
    let with_account = before_a_fresh_start(
        Path::new("/home/ada/.local/share/cortexkit.before-20261225-182233"),
        Some(Path::new(
            "/home/ada/.local/state/cortexkit/account.before-20261225-182233",
        )),
    );

    for (name, question, sizes) in [
        (
            "vault-intro",
            vault_intro(false),
            &[(100, 30), (160, 40)][..],
        ),
        (
            "recovery-key",
            recovery_question(true, false, false),
            &[(80, 24), (100, 30), (160, 40)],
        ),
        (
            "recovery-key-password",
            recovery_question(false, true, false),
            &[(80, 24), (100, 30)],
        ),
        ("vault-forgotten", forgotten, &[(80, 24)]),
        ("fresh-start", fresh_start, &[(80, 24), (100, 30)]),
        ("fresh-start-account", with_account, &[(80, 24)]),
    ] {
        assert!(!paragraph_question_fits(&question, 40, 16));
        let view = SetupView {
            header: "Installing CortexKit Stack".into(),
            rows: vec![Row {
                name: "Credential Vault".into(),
                mark: Mark::Done,
                text: "ready".into(),
            }],
            question: Some(question),
            ..Default::default()
        };
        for &(columns, rows) in sizes {
            assert!(paragraph_question_fits(
                view.question.as_ref().unwrap(),
                columns,
                rows
            ));
            let mut frame = Buffer::empty(Rect::new(0, 0, columns, rows));
            render(&mut frame, &view, ck_ui::Theme::dark());
            let mut rendered = String::new();
            for row in frame.content.chunks_exact(usize::from(columns)) {
                let row: String = row.iter().map(|cell| cell.symbol()).collect();
                rendered.push_str(row.trim_end());
                rendered.push('\n');
            }
            check_golden(&format!("{name}-{columns}x{rows}"), &rendered);
        }
    }
}

/// With a password, nothing but the recovery key helps somebody who forgets it.
/// Where a keyring or the system keeps the vault's key, there is no password.
#[test]
fn only_a_vault_with_a_password_warns_beside_the_choice_to_skip() {
    const WARNING: &str =
        "If you forget your password, everything saved in CortexKit on this computer is lost.";
    for passkeys in [false, true] {
        let with = recovery_question(passkeys, true, false);
        assert_eq!(with.body.last().unwrap(), WARNING);
        assert_eq!(with.choices[2], "Skip for now");
        let without = recovery_question(passkeys, false, false);
        assert!(!without.body.contains(&WARNING.to_owned()), "{without:?}");
    }
    let mut transcript = Vec::new();
    let asked = offer_create(
        true,
        false,
        |question| {
            transcript.push(question.body.join("\n"));
            Ok::<_, io::Error>(Some(2 * (transcript.len() - 1)))
        },
        |_| Ok(()),
    );
    assert_eq!(asked.unwrap(), None, "the second page was left with a skip");
    assert!(!transcript[0].contains(WARNING), "{transcript:?}");
    assert!(transcript[1].ends_with(WARNING), "{transcript:?}");

    let (terminal, stream) = with_warning(Summary::NotNow);
    assert_eq!(
        terminal,
        SetupEvent::SummaryNote {
            line: format!("Recovery key: not now. {WARNING}")
        }
    );
    let SetupEvent::StreamNote { kind, line, .. } = stream else {
        panic!("{stream:?}");
    };
    assert_eq!(kind, "recovery_key");
    assert_eq!(line, format!("Recovery key: not set up yet. In Alfonso, open Sign-ins & keys to make one, or to use the one from your other computer. {WARNING}"));
    let without: Vec<_> = [
        Summary::Created,
        Summary::Saved,
        Summary::Imported,
        Summary::Kept,
        Summary::NotNow,
        Summary::NotSetUp,
        Summary::Pending { kept: true },
        Summary::Pending { kept: false },
        Summary::Conflict,
    ]
    .into_iter()
    .filter(|summary| !summary.has_key())
    .collect();
    assert_eq!(
        without,
        [
            Summary::NotNow,
            Summary::NotSetUp,
            Summary::Pending { kept: false },
            Summary::Conflict
        ]
    );
}

fn check_golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/setup")
        .join(format!("{name}.txt"));
    assert_eq!(actual, std::fs::read_to_string(path).unwrap(), "{name}");
}

#[test]
fn import_binds_words_or_file_to_the_fleet_id() {
    for file in [None, Some(PathBuf::from("backup file"))] {
        let mut runner = Fake {
            exits: [Ok(Exit::Success)].into(),
            ..Fake::default()
        };
        let mut args = vec!["recovery-key", "import", "--expect-id", FLEET];
        if file.is_some() {
            args.extend(["--recovery-file", "backup file"]);
        }
        let result = execute(&mut runner, Action::Import(FLEET, file));
        assert_eq!(
            runner.calls,
            [
                Call::SetRunning(false),
                command(&args),
                Call::SetRunning(true),
                Call::Health
            ]
        );
        assert_eq!(result.summary, Summary::Imported);
    }
}

#[test]
fn restart_runs_after_refusal_failure_and_interruption() {
    for (exit, summary, interrupted) in [
        (Ok(Exit::Refused(10)), Summary::NotSetUp, false),
        (Ok(Exit::Refused(11)), Summary::Kept, false),
        (Ok(Exit::Refused(26)), Summary::NotSetUp, false),
        (Ok(Exit::Refused(99)), Summary::NotSetUp, false),
        (
            Err(io::Error::other("command could not start")),
            Summary::NotSetUp,
            false,
        ),
        (Ok(Exit::Interrupted), Summary::NotSetUp, true),
    ] {
        let mut runner = Fake {
            exits: [exit].into(),
            ..Fake::default()
        };
        let result = execute(&mut runner, Action::Create);
        assert_eq!(runner.calls.first(), Some(&Call::SetRunning(false)));
        assert!(runner
            .calls
            .ends_with(&[Call::SetRunning(true), Call::Health]));
        assert!(!runner.calls.contains(&Call::Acknowledge));
        assert_eq!(result.summary, summary);
        assert_eq!(result.interrupted, interrupted);
    }

    let mut runner = Fake {
        exits: [Ok(Exit::Success)].into(),
        acknowledge: Some(Ok(Exit::Interrupted)),
        ..Fake::default()
    };
    let result = execute(&mut runner, Action::Create);
    assert_eq!(
        runner.calls,
        [
            Call::SetRunning(false),
            Call::ClearWords,
            command(&["recovery-key", "create"]),
            Call::SetRunning(true),
            Call::Acknowledge,
            Call::Health
        ]
    );
    assert_eq!(result.summary, Summary::Created);
    assert!(result.interrupted);
}

/// Whoever closes the window at the words ends this program at once.
#[test]
fn the_vault_starts_before_the_confirmation_and_says_nothing_between_the_words() {
    let failed = "Could not start the Credential Vault again: refused. Run \"ck module start claustrum\" to try again.";
    let run = |start_may_ask, start| {
        let mut runner = Fake {
            exits: [Ok(Exit::Success)].into(),
            start,
            start_may_ask,
            ..Fake::default()
        };
        let result = execute(&mut runner, Action::Create);
        assert_eq!(result.summary, Summary::Created);
        (runner.calls.split_off(3), result.restart_error)
    };
    assert_eq!(
        run(false, None),
        (
            vec![Call::SetRunning(true), Call::Acknowledge, Call::Health],
            None
        )
    );
    // Nothing is said and nothing is tried again before the words are gone.
    assert_eq!(
        run(false, Some(Err("refused".into()))),
        (
            vec![Call::SetRunning(true), Call::Acknowledge],
            Some(failed.into())
        )
    );
    // A question to the person would land between the words.
    assert_eq!(
        run(true, None),
        (
            vec![Call::Acknowledge, Call::SetRunning(true), Call::Health],
            None
        )
    );
}

/// A backup doesn't open the vault on another computer.
#[test]
fn the_page_promises_only_what_the_recovery_key_does_today() {
    for (password, reasons) in [
        (false, "If that key is lost, your"),
        (
            true,
            "If that key is lost or you forget your password, your",
        ),
    ] {
        let page = recovery_question(false, password, false).body.join(" ");
        assert!(page.contains(reasons), "{page}");
        for promise in ["backup", "new computer", "replaced"] {
            assert!(!page.contains(promise), "{promise}: {page}");
        }
    }
}

#[test]
fn restart_handles_ambiguous_stop_and_reports_unhealthy_restart() {
    let mut runner = Fake {
        stop: Some(Err("lost stop reply".into())),
        health: Some(Err("health timed out".into())),
        ..Fake::default()
    };
    let result = execute(&mut runner, Action::Import(FLEET, None));
    assert_eq!(
        runner.calls,
        [
            Call::SetRunning(false),
            Call::Notice("Could not stop the Credential Vault: lost stop reply".into()),
            Call::SetRunning(true),
            Call::Health
        ]
    );
    assert_eq!(result.summary, Summary::NotSetUp);
    assert_eq!(result.restart_error.as_deref(), Some("health timed out"));
}

#[test]
fn restart_guard_runs_when_execution_unwinds() {
    let mut runner = Fake {
        panic_in_command: true,
        ..Fake::default()
    };
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(
            &mut runner,
            Action::Create
        )))
        .is_err()
    );
    assert!(runner
        .calls
        .ends_with(&[Call::SetRunning(true), Call::Health]));
}

#[test]
fn summary_is_one_plain_line_per_outcome() {
    assert_eq!(
        [
            Summary::Created,
            Summary::Saved,
            Summary::Imported,
            Summary::Kept,
            Summary::NotNow,
            Summary::NotSetUp,
            Summary::Pending { kept: true },
            Summary::Pending { kept: false },
            Summary::Conflict,
        ]
        .map(Summary::line)
        .join("\n"),
        "Recovery key: created\nRecovery key: saved in a protected file\nRecovery key: imported\nRecovery key: kept already\nRecovery key: not now\nRecovery key: not set up\nRecovery key: kept already\nRecovery key: not set up\nRecovery key: not set up",
    );
}

#[test]
fn stream_summary_is_one_actionable_recovery_note() {
    const NOT_SET_UP: &str = "Recovery key: not set up yet. In Alfonso, open Sign-ins & keys to make one, or to use the one from your other computer.";
    const PENDING: &str =
        "A recovery key change isn't finished yet. Open Sign-ins & keys in Alfonso to see it.";
    const CONFLICT: &str =
        "Your computers keep different recovery keys. Open Sign-ins & keys in Alfonso to see which.";
    for (summary, kind, text) in [
        (Summary::Created, "text", "Recovery key: created"),
        (
            Summary::Saved,
            "text",
            "Recovery key: saved in a protected file",
        ),
        (Summary::Imported, "text", "Recovery key: imported"),
        (Summary::Kept, "text", "Recovery key: kept already"),
        (Summary::NotNow, "recovery_key", NOT_SET_UP),
        (Summary::NotSetUp, "recovery_key", NOT_SET_UP),
        (Summary::Pending { kept: true }, "recovery_key", PENDING),
        (Summary::Pending { kept: false }, "recovery_key", PENDING),
        (Summary::Conflict, "recovery_key", CONFLICT),
    ] {
        assert_eq!(
            summary.stream_note(),
            SetupEvent::StreamNote {
                kind,
                line: text.into(),
                lines: Vec::new(),
            }
        );
    }
}

#[test]
fn import_question_screen_golden() {
    use ratatui::{buffer::Buffer, layout::Rect};

    let panel = |status: &Status| {
        let view = ck_ui::setup::SetupView {
            question: Some(import_question(status.recovery_transfer_supported, None)),
            ..Default::default()
        };
        let mut frame = Buffer::empty(Rect::new(0, 0, 136, 24));
        ck_ui::screens::setup::render(&mut frame, &view, ck_ui::Theme::dark());
        let rows: Vec<String> = frame
            .content
            .as_chunks::<136>()
            .0
            .iter()
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        assert!(rows.iter().any(|row| row.contains(" Recovery key ")));
        rows.iter()
            .filter_map(|row| row.trim().strip_prefix('│')?.strip_suffix('│'))
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let unchanged = concat!(
        "Your other computer keeps a recovery key. Bring it to this computer now?\n",
        "❯ Type the 24 words\nUse the password-protected file\nNot now",
    );
    assert_eq!(panel(&serde_json::from_str(SAMPLE).unwrap()), unchanged);
    let mut sample: Value = serde_json::from_str(SAMPLE).unwrap();
    sample["recovery_transfer_supported"] = json!(false);
    assert_eq!(
        panel(&serde_json::from_value(sample.clone()).unwrap()),
        unchanged
    );
    sample["recovery_transfer_supported"] = json!(true);
    assert_eq!(
        panel(&serde_json::from_value(sample).unwrap()),
        concat!(
            "Your other computer keeps a recovery key. Bring it to this computer now?\n",
            "❯ Get it from your other computer\nType the 24 words\nUse the password-protected file\nNot now",
        ),
    );
}
