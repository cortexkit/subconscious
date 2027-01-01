use std::collections::VecDeque;
use std::future::{pending, ready};

use serde_json::json;

use super::*;

const KEY: &str = "11111111111111111111111111111111";
const REQUEST: &str = "22222222222222222222222222222222";
const OTHER: &str = "33333333333333333333333333333333";
const EXPIRES: i64 = 45_000;
const RESULTS: &str = include_str!("fixtures/cli-results.jsonl");
const STATUSES: &str = include_str!("fixtures/cli-status.jsonl");

fn status(key: Option<&str>, transfer: Value) -> TransferStatus {
    serde_json::from_value(json!({"recovery_key_id":key,"recovery_transfer":transfer})).unwrap()
}

fn transfer_in(request: &str, state: &str) -> Value {
    json!({"request_id":request,"state":state,"expires_at_ms":EXPIRES})
}

fn receipt() -> Reply {
    Reply::Receipt(Transfer {
        request_id: REQUEST.into(),
        state: State::Waiting,
        expires_at_ms: EXPIRES,
    })
}

#[test]
fn yes_no_terminal_and_the_stream_never_offer_or_start_a_transfer() {
    use super::super::super::interaction::setup_would_ask;
    use subc_core::setup::SetupRequest;

    for (yes, stdin, stdout, stream) in [
        (true, true, true, false),
        (false, false, true, false),
        (false, true, false, false),
        (false, false, false, false),
        (false, true, true, true),
    ] {
        let request = SetupRequest {
            yes,
            ..SetupRequest::install(Vec::new())
        };
        let may_ask = setup_would_ask(&request, stdin, stdout);
        let result = offer_import(
            transfer_is_offered(true, may_ask, stream),
            |question| {
                assert_eq!(
                    question.choices,
                    [
                        "Type the 24 words",
                        "Use the password-protected file",
                        "Not now"
                    ]
                );
                Ok(Some(0))
            },
            || panic!("a transfer cannot start in this mode"),
        )
        .unwrap();
        assert_eq!(result, Import::Words);
    }
    assert!(transfer_is_offered(true, true, false));
}

#[test]
fn every_recorded_command_reply_is_a_receipt_success_or_plain_refusal() {
    for (index, line) in RESULTS.lines().enumerate() {
        let record: Value = serde_json::from_str(line).unwrap();
        let case = record["case"].as_str().unwrap();
        let stdout = serde_json::to_vec(&record["stdout"]).unwrap();
        let actual = command_reply(record["exit"] == 0, &stdout);
        let expected = match case {
            "waiting" | "approved" | "committing" | "duplicate_request" => {
                Reply::Receipt(Transfer {
                    request_id: REQUEST.into(),
                    state: match case {
                        "approved" => State::Approved,
                        "committing" => State::Committing,
                        _ => State::Waiting,
                    },
                    expires_at_ms: EXPIRES,
                })
            }
            "stored" => Reply::Stored,
            "already_kept" => Reply::AlreadyKept,
            "unconfirmed_without_id" | "lost_start_reply" => Reply::Unconfirmed(None),
            "unconfirmed_with_id" => Reply::Unconfirmed(Some(REQUEST.into())),
            _ => Reply::Refused(match case {
                "no_reader_before" | "no_reader_after" => NO_APPROVER,
                "unavailable_before" | "unavailable_after" => NOT_REACHED,
                "no_computer" | "no_key" | "unusable"
                | "unknown" | "key_not_offered" => "Setup couldn't get the key from your other computer; open it or use the 24 words.",
                "declined" => "The recovery key request was declined.",
                "expired" => "The recovery key request expired.",
                "cancelled" | "cancelling" => "The recovery key request was cancelled.",
                "unfinished" => "The vault has an unfinished recovery key change; run \"ck auth status\" to see it.",
                "computer_removed" => "Your other computer was removed from Connected Devices.",
                "conflict" => "Your computers keep different recovery keys; run \"ck auth status\" on each to see which.",
                "vault_not_running" => "The Credential Vault isn't running on this computer.",
                "store_error" => "This computer couldn't save the recovery key.",
                "key_exists" => "This computer already has a recovery key.",
                "key_unreadable" => "This computer couldn't read its recovery key.",
                "receiver_busy" => "This computer is already working on a recovery key request.",
                "vault_locked_frame" => "The Credential Vault is locked on this computer.",
                "admin_refused_frame" => "Verification wasn't approved on this computer.",
                _ => panic!("unexpected case at line {}: {case}", index + 1),
            }),
        };
        assert_eq!(actual, expected, "{case}");
    }
    assert_eq!(RESULTS.lines().count(), 32);
    assert_eq!(command_reply(false, br#"{"error":{"code":"new_code"},"request_id":"private"}"#),
        Reply::Refused("Setup couldn't bring over the recovery key; use the 24 words or the password-protected file."));
}

#[tokio::test(start_paused = true)]
async fn every_recorded_status_handles_open_and_finished_requests() {
    for line in STATUSES.lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        let case = record["case"].as_str().unwrap();
        let state = status(
            (case == "stored").then_some(KEY),
            record["recovery_transfer"].clone(),
        );
        let awaiting = [
            "receipt",
            "duplicate_request",
            "lost_start_reply",
            "requesting",
            "approved",
            "committing",
        ];
        let mut reads = VecDeque::from([state, status(Some(KEY), transfer_in(REQUEST, "stored"))]);
        let mut notices = Vec::new();
        let start = Instant::now();
        let reply = if case == "lost_start_reply" {
            Reply::Unconfirmed(None)
        } else {
            receipt()
        };
        let actual = finish_reply(
            reply,
            KEY,
            Some(&status(None, Value::Null)),
            || ready(reads.pop_front()),
            pending(),
            |line| notices.push(line),
        )
        .await;
        if awaiting.contains(&case) || case == "setup_skip" {
            assert_eq!(actual, Ok(Summary::Imported), "{case}");
            assert_eq!(
                start.elapsed(),
                Duration::from_secs(if case == "lost_start_reply" { 2 } else { 4 }),
                "{case}"
            );
            assert!(reads.is_empty(), "{case}");
        } else {
            let expected = match case {
                "stored" => Ok(Summary::Imported),
                "interrupted" => Err("The recovery key request was interrupted."),
                "cancelling" => Err("The recovery key request was cancelled."),
                "expired" => Err("The recovery key request expired."),
                "declined" => Err("The recovery key request was declined."),
                "failed" => Err(MANUAL),
                "unfinished" => Err("The vault has an unfinished recovery key change; run \"ck auth status\" to see it."),
                _ => panic!("unexpected case: {case}"),
            };
            assert_eq!(actual, expected, "{case}");
            assert_eq!(reads.len(), 1, "{case}");
            assert_eq!(start.elapsed(), Duration::from_secs(2), "{case}");
        }
        assert_eq!(notices, [WAITING], "{case}");
    }
    assert_eq!(STATUSES.lines().count(), 14);
}

#[tokio::test(start_paused = true)]
async fn waiting_goes_on_after_two_minutes_without_claiming_a_key() {
    let start = Instant::now();
    let mut reads = Vec::new();
    let mut notices = Vec::new();
    let outcome = finish_reply(
        receipt(),
        KEY,
        None,
        || {
            reads.push(start.elapsed());
            ready(None)
        },
        pending(),
        |line| notices.push(line),
    )
    .await;
    assert_eq!(start.elapsed(), Duration::from_secs(120));
    assert_eq!(
        reads,
        (1..60)
            .map(|i| Duration::from_secs(2 * i))
            .collect::<Vec<_>>()
    );
    assert_eq!(notices, ["Approve it on your phone or your other computer. Setup goes on by itself after two minutes."]);
    let summary = outcome.unwrap();
    assert!(!summary.has_key());
    assert_eq!(summary.line(), "Recovery key: waiting for your yes");
    let expires = DateTime::from_timestamp_millis(EXPIRES).unwrap();
    assert_eq!(summary, Summary::WaitingForApproval(expires));
    let local = expires.with_timezone(&Local);
    assert_eq!(approval_deadline(expires, true), format!(
        "Approve it on your phone or your other computer until {}. Alfonso shows the result under Sign-ins & keys, or run \"ck auth status\".",
        local.format("%Y-%m-%d %H:%M %Z")
    ));
    assert!(
        approval_deadline(expires, false).ends_with("Run \"ck auth status\" to see the result.")
    );
}

#[tokio::test(start_paused = true)]
async fn control_c_stops_only_the_wait_and_a_restart_is_not_success() {
    let start = Instant::now();
    let result = finish_reply(
        receipt(),
        KEY,
        None,
        || ready(Some(status(Some(KEY), Value::Null))),
        async {
            time::sleep(Duration::from_secs(3)).await;
            Some(())
        },
        |_| {},
    )
    .await;
    assert_eq!(start.elapsed(), Duration::from_secs(3));
    assert_eq!(
        result,
        Ok(Summary::WaitingForApproval(
            DateTime::from_timestamp_millis(EXPIRES).unwrap()
        ))
    );
}

#[tokio::test(start_paused = true)]
async fn a_fresh_status_with_a_different_key_is_not_success() {
    for reply in [Reply::Stored, Reply::AlreadyKept, receipt()] {
        let actual = finish_reply(
            reply,
            KEY,
            None,
            || ready(Some(status(Some(OTHER), transfer_in(REQUEST, "stored")))),
            pending(),
            |_| {},
        )
        .await;
        assert_eq!(actual, Err(MANUAL));
    }
}

#[tokio::test(start_paused = true)]
async fn stored_and_already_kept_require_a_successful_fresh_status_read() {
    for (reply, want) in [
        (Reply::Stored, Summary::Imported),
        (Reply::AlreadyKept, Summary::Kept),
    ] {
        assert_eq!(
            finish_reply(
                reply,
                KEY,
                None,
                || ready(Some(status(Some(KEY), Value::Null))),
                pending(),
                |_| {}
            )
            .await,
            Ok(want)
        );
    }
    for reply in [Reply::Stored, Reply::AlreadyKept] {
        assert_eq!(
            finish_reply(reply, KEY, None, || ready(None), pending(), |_| {}).await,
            Err(MANUAL)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_requests_only_reconcile_against_new_or_matching_status() {
    let before = status(None, transfer_in(OTHER, "waiting"));
    for (request, baseline) in [(None, Some(&before)), (Some(REQUEST.into()), None)] {
        let mut reads = VecDeque::from([
            status(Some(KEY), transfer_in(OTHER, "stored")),
            status(Some(KEY), transfer_in(REQUEST, "stored")),
        ]);
        let start = Instant::now();
        let result = finish_reply(
            Reply::Unconfirmed(request),
            KEY,
            baseline,
            || ready(reads.pop_front()),
            pending(),
            |_| {},
        )
        .await;
        assert_eq!(result, Ok(Summary::Imported));
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert!(reads.is_empty());
    }
    for (request, baseline) in [
        (None, None),
        (None, Some(&before)),
        (Some(REQUEST.into()), Some(&before)),
    ] {
        let start = Instant::now();
        let result = finish_reply(
            Reply::Unconfirmed(request),
            KEY,
            baseline,
            || ready(Some(status(Some(KEY), transfer_in(OTHER, "stored")))),
            pending(),
            |_| {},
        )
        .await;
        assert_eq!(result, Err(MANUAL));
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }
}

#[tokio::test(start_paused = true)]
async fn a_decline_is_said_in_the_next_question_which_no_longer_offers_the_transfer() {
    let outcome = finish_reply(
        receipt(),
        KEY,
        None,
        || ready(Some(status(None, transfer_in(REQUEST, "declined")))),
        pending(),
        |_| {},
    )
    .await;
    assert_eq!(outcome, Err("The recovery key request was declined."));
    let mut questions = Vec::new();
    let picked = offer_import(
        true,
        |question| {
            questions.push([question.body, question.choices].concat());
            Ok(Some(0))
        },
        || outcome,
    )
    .unwrap();
    assert_eq!(picked, Import::Words);
    assert_eq!(
        questions,
        [
            vec![
                "Your other computer keeps a recovery key. Bring it to this computer now?",
                "Get it from your other computer",
                "Type the 24 words",
                "Use the password-protected file",
                "Not now"
            ],
            vec![
                "The recovery key request was declined.",
                "Type the 24 words",
                "Use the password-protected file",
                "Not now"
            ],
        ]
    );
}

/// The vault's own words are gone when the full screen comes back, so the question says
/// what to do, and the person can do it and choose the same way again.
#[test]
fn what_the_person_can_change_stands_in_the_question_with_a_second_try() {
    let mut questions = Vec::new();
    let mut tries = [Err(NO_APPROVER), Ok(Summary::Imported)].into_iter();
    let picked = offer_import(
        true,
        |question| {
            questions.push((question.body, question.choices[0].clone()));
            Ok(Some(0))
        },
        || tries.next().unwrap(),
    )
    .unwrap();
    assert_eq!(picked, Import::Done(Summary::Imported));
    assert_eq!(
        questions[1],
        (
            vec![NO_APPROVER.to_owned()],
            "Try again to get it from your other computer".to_owned()
        )
    );

    // The places in the list move by one while the first choice is there.
    let mut answers = [Some(0), Some(1)].into_iter();
    let picked = offer_import(true, |_| Ok(answers.next().unwrap()), || Err(NOT_REACHED));
    assert_eq!(picked, Ok(Import::Words));
}

#[cfg(unix)]
#[tokio::test]
async fn the_transfer_command_runs_with_the_vault_still_available() {
    let fixture = tempfile::tempdir().unwrap();
    let audit = fixture.path().join("calls");
    let script = r#"
        echo "$*" >> "$CALLS"
        case "$*" in
            'auth status --json')
                if [ -f "$IMPORTED" ]; then key='"11111111111111111111111111111111"'; else key=null; fi
                printf '{"recovery_key_id":%s}\n' "$key" ;;
            'auth recovery-key import --from-other-computer --expect-id 11111111111111111111111111111111 --json')
                if [ -n "$PROMPT_OUTPUT" ]; then
                    test "$(readlink /proc/$$/fd/2)" = "$PROMPT_OUTPUT" || exit 93
                fi
                : > "$IMPORTED"
                echo '{"state":"stored"}' ;;
            *) exit 92 ;;
        esac
    "#;
    let mut notices = Vec::new();
    let outcome = transfer_from_vault(
        || {
            let mut ck = Command::new("/bin/sh");
            ck.args(["-c", script, "ck"])
                .env("CALLS", &audit)
                .env("IMPORTED", fixture.path().join("imported"));
            #[cfg(target_os = "linux")]
            ck.env(
                "PROMPT_OUTPUT",
                std::fs::read_link("/proc/self/fd/2").unwrap(),
            );
            ck
        },
        KEY,
        pending(),
        |line| {
            assert_eq!(
                std::fs::read_to_string(&audit).unwrap(),
                "auth status --json\n"
            );
            notices.push(line);
        },
    )
    .await;
    assert_eq!(outcome, Ok(Summary::Imported));
    assert_eq!(
        notices,
        ["Confirm here first. Then approve on a device that you use with your other computer."]
    );
    assert_eq!(std::fs::read_to_string(audit).unwrap(), concat!(
        "auth status --json\n",
        "auth recovery-key import --from-other-computer --expect-id 11111111111111111111111111111111 --json\n",
        "auth status --json\n",
    ));
}
