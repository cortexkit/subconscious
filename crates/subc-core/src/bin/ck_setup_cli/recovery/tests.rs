use super::*;

use std::collections::VecDeque;
use std::ffi::OsString;

use cortexkit_test_support::ScratchDir;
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
        (Some(&remote_hub), true, Fleet, Decision::ImportLater),
        (Some(&other_computer), true, Fleet, Decision::ImportLater),
        (Some(&remote_unpaired), true, Fleet, Decision::ImportLater),
        (
            Some(&malformed),
            true,
            Membership::Unknown,
            Decision::ImportLater,
        ),
        (None, true, Membership::Unknown, Decision::ImportLater),
    ] {
        let actual = membership(devices, existing);
        assert_eq!(actual, account);
        assert_eq!(decide(Some(&no_key), true, actual), expected);
    }
    assert_eq!(decide(Some(&no_key), true, Fleet), Decision::ImportLater);
    let mut request = subc_core::setup::SetupRequest::install(Vec::new());
    for (stdin, stdout, yes) in [
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        request.yes = yes;
        let may_ask = super::super::setup_would_ask(&request, stdin, stdout);
        assert_eq!(decide(Some(&no_key), may_ask, First), Decision::CreateLater);
        assert_eq!(decide(Some(&no_key), may_ask, Fleet), Decision::ImportLater);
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
        Decision::ImportLater
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Call {
    SetRunning(bool),
    Health,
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
}

impl Runner for Fake {
    fn set_running(&mut self, running: bool) -> Result<(), String> {
        self.calls.push(Call::SetRunning(running));
        if running {
            self.start.take()
        } else {
            self.stop.take()
        }
        .unwrap_or(Ok(()))
    }

    fn wait_healthy(&mut self) -> Result<(), String> {
        self.calls.push(Call::Health);
        self.health.take().unwrap_or(Ok(()))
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

fn command(args: &[&str]) -> Call {
    Call::Command(args.iter().map(OsString::from).collect())
}

#[test]
fn create_acknowledges_words_before_export_and_restores_health() {
    let mut runner = Fake {
        exits: [Ok(Exit::Success), Ok(Exit::Refused(22))].into(),
        ..Fake::default()
    };
    let result = execute(&mut runner, Action::Create(Some("backup file".into())));
    assert_eq!(
        runner.calls,
        [
            Call::SetRunning(false),
            command(&["recovery-key", "create"]),
            Call::Acknowledge,
            command(&["recovery-key", "export", "--to", "backup file"]),
            Call::Notice("That file already exists. Pick another path.".into()),
            Call::SetRunning(true),
            Call::Health,
        ]
    );
    assert_eq!(result.summary, Summary::Created);
    assert!(!result.interrupted);
    assert_eq!(result.restart_error, None);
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
        let result = execute(&mut runner, Action::Create(None));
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
    let result = execute(&mut runner, Action::Create(Some("backup file".into())));
    assert_eq!(
        runner.calls,
        [
            Call::SetRunning(false),
            command(&["recovery-key", "create"]),
            Call::Acknowledge,
            Call::SetRunning(true),
            Call::Health
        ]
    );
    assert_eq!(result.summary, Summary::Created);
    assert!(result.interrupted);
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
            Action::Create(None)
        )))
        .is_err()
    );
    assert!(runner
        .calls
        .ends_with(&[Call::SetRunning(true), Call::Health]));
}

#[test]
fn export_refuses_an_existing_file_and_asks_for_another_path() {
    let temp = ScratchDir::new("recovery-export-path");
    let existing = temp.path().join("already saved.ckrecovery");
    let new = temp.path().join("new copy.ckrecovery");
    std::fs::write(&existing, "do not replace this file").unwrap();
    let answers = format!("{}\n{}\n", existing.display(), new.display());
    let mut out = Vec::new();
    assert_eq!(
        read_path(true, &mut answers.as_bytes(), &mut out)
            .unwrap()
            .as_deref(),
        Some(new.as_path())
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("That file already exists. Pick another path."));
    assert_eq!(text.matches("Save the recovery file to").count(), 2);
    assert_eq!(
        std::fs::read_to_string(&existing).unwrap(),
        "do not replace this file"
    );
    assert!(!new.exists());
}

#[test]
fn summary_is_one_plain_line_per_outcome() {
    assert_eq!(
        [Summary::Created, Summary::Imported, Summary::Kept, Summary::NotNow, Summary::NotSetUp].map(Summary::line).join("\n"),
        "Recovery key: created\nRecovery key: imported\nRecovery key: kept already\nRecovery key: not now\nRecovery key: not set up",
    );
}

#[test]
fn recovery_question_screen_golden() {
    use ratatui::{buffer::Buffer, layout::Rect};

    let panel = |joining| {
        let view = ck_ui::setup::SetupView {
            question: Some(question(joining)),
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
    assert_eq!(panel(false), concat!(
        "Create a recovery key now? It's the only way to get your passwords and keys back if this computer's key store is lost.\n",
        "❯ Write down 24 words\nWrite down 24 words and save a password-protected file\nNot now",
    ));
    assert_eq!(
        panel(true),
        concat!(
            "Your other computer keeps a recovery key. Bring it to this computer now?\n",
            "❯ Type the 24 words\nUse the password-protected file\nNot now",
        )
    );
}
