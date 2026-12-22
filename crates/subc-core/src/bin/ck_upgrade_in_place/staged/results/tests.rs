use std::{
    io::{self, Read},
    os::fd::AsFd,
};

use tokio::time::Instant;

use super::{pipe::Pipe, *};

const A: &str = "0123456789abcdef0123456789abcdef";
const D: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
const APPROVED: &str = concat!(
    "{\"state\":\"approved\",\"attempt_id\":\"0123456789abcdef0123456789abcdef\",",
    "\"executable_sha256\":\"abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789\"}\n"
);

fn approval() -> DaemonPrepareUpgradeReply {
    DaemonPrepareUpgradeReply::new(A, D, 300_000_000_001).unwrap()
}

async fn emit(pipe: &Pipe, result: Final) -> i32 {
    result
        .emit_with(async |line| pipe.write_line(&line, Instant::now() + OUTPUT_WAIT).await)
        .await
}

async fn assert_output(result: Final, approval_line: Option<&str>, expected: &str, exit: i32) {
    let (mut reader, writer) = io::pipe().unwrap();
    let pipe = Pipe::new(writer.as_fd()).unwrap();
    drop(writer);
    if let Some(line) = approval_line {
        assert!(
            pipe.write_line(line.as_bytes(), Instant::now() + OUTPUT_WAIT)
                .await
        );
    }
    assert_eq!(emit(&pipe, result).await, exit);
    drop(pipe);
    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();
    assert_eq!(
        output,
        format!("{}{expected}\n", approval_line.unwrap_or(""))
    );
}

#[tokio::test]
async fn staged_results_before_approval_emit_only_final_with_no_id() {
    for (final_line, reason, outcome, exit) in [
        (
            Final::refused("invalid_connection_file"),
            "invalid_connection_file",
            "refused",
            3,
        ),
        (
            Final::prepare_failed(Failure::Refused {
                code: "operator_denied".into(),
                detail: None,
            }),
            "operator_denied",
            "refused",
            3,
        ),
        (
            Final::prepare_failed(Failure::Unknown("invalid_prepare_lifetime")),
            "invalid_prepare_lifetime",
            "unknown",
            5,
        ),
        (
            Final::prepare_failed(Failure::Unknown("control_request_timed_out")),
            "control_request_timed_out",
            "unknown",
            5,
        ),
    ] {
        assert_output(
            final_line,
            None,
            &format!(r#"{{"state":"final","phase":"prepare","outcome":"{outcome}","attempt_id":null,"reason":"{reason}","detail":null,"serving":"unknown"}}"#),
            exit,
        )
        .await;
    }
}

#[tokio::test]
async fn staged_results_after_approval_keep_the_approved_id_in_every_row() {
    let prepared = approval();
    let reconcile = |completion| Signalled::after_approved_line(&prepared).reconciled(completion);
    for (final_line, phase, outcome, reason, exit) in [
        (
            Signalled::after_approved_line(&prepared).not_sent("stdin_closed"),
            "placement",
            "not_sent",
            r#""stdin_closed""#,
            6,
        ),
        (
            reconcile(Completion::Rejected {
                code: "upgrade_executable_mismatch".into(),
                detail: None,
            }),
            "commit",
            "rejected",
            r#""upgrade_executable_mismatch""#,
            7,
        ),
        (
            reconcile(Completion::HandoverFailed("exec".into())),
            "handover",
            "failed",
            r#""exec""#,
            4,
        ),
        (
            reconcile(Completion::HandoverFailed("daemon_restarted_cold".into())),
            "handover",
            "failed",
            r#""daemon_restarted_cold""#,
            4,
        ),
        (
            reconcile(Completion::HealthFailed("cohort_blocked")),
            "health",
            "failed",
            r#""cohort_blocked""#,
            4,
        ),
        (
            reconcile(Completion::Unknown("no_matching_upgrade_evidence")),
            "commit",
            "unknown",
            r#""no_matching_upgrade_evidence""#,
            5,
        ),
        (
            reconcile(Completion::Upgraded),
            "health",
            "upgraded",
            "null",
            0,
        ),
    ] {
        // The pipe contains the driver's approval line followed by the final line.
        // This tests output only; no request is sent to a daemon.
        assert_output(
            final_line,
            Some(APPROVED),
            &format!(
                r#"{{"state":"final","phase":"{phase}","outcome":"{outcome}","attempt_id":"{A}","reason":{reason},"detail":null,"serving":{}}}"#,
                if exit == 0 { "null" } else { r#""unknown""# },
            ),
            exit,
        )
        .await;
    }
}

#[tokio::test]
async fn staged_results_closed_output_after_possible_dispatch_returns_unknown() {
    let (mut reader, writer) = io::pipe().unwrap();
    let pipe = Pipe::new(writer.as_fd()).unwrap();
    assert!(
        pipe.write_line(APPROVED.as_bytes(), Instant::now() + OUTPUT_WAIT)
            .await
    );
    let mut observed = vec![0; APPROVED.len()];
    reader.read_exact(&mut observed).unwrap();
    assert_eq!(observed, APPROVED.as_bytes());
    drop(reader);
    let result = Signalled::after_approved_line(&approval()).reconciled(Completion::Upgraded);
    assert_eq!(emit(&pipe, result).await, 5);
}

#[tokio::test(start_paused = true)]
async fn staged_results_full_output_pipe_returns_unknown_without_a_partial_line() {
    let (mut reader, writer) = io::pipe().unwrap();
    let pipe = Pipe::new(writer.as_fd()).unwrap();
    let filler = [b'x'; MAX_LINE_BYTES];
    let mut filled = 0;
    loop {
        match rustix::io::write(&writer, &filler) {
            Ok(n) => filled += n,
            Err(rustix::io::Errno::AGAIN) => break,
            Err(error) => panic!("could not fill test pipe: {error}"),
        }
    }
    let started = Instant::now();
    assert_eq!(
        emit(&pipe, Final::refused("invalid_connection_file")).await,
        5
    );
    assert!(started.elapsed() >= OUTPUT_WAIT);
    drop((writer, pipe));
    let mut observed = Vec::new();
    reader.read_to_end(&mut observed).unwrap();
    assert_eq!(observed, vec![b'x'; filled]);
}

#[tokio::test]
async fn a_busy_refusal_names_its_cause_before_and_after_approval() {
    assert_output(
        Final::prepare_failed(Failure::Refused {
            code: "upgrade_busy".into(),
            detail: Some("module_lifecycle".into()),
        })
        .with_serving(Serving::Original),
        None,
        r#"{"state":"final","phase":"prepare","outcome":"refused","attempt_id":null,"reason":"upgrade_busy","detail":"module_lifecycle","serving":"original"}"#,
        3,
    )
    .await;
    assert_output(
        Signalled::after_approved_line(&approval())
            .reconciled(Completion::Rejected {
                code: "upgrade_busy".into(),
                detail: Some("settings".into()),
            })
            .with_serving(Serving::Original),
        Some(APPROVED),
        &format!(r#"{{"state":"final","phase":"commit","outcome":"rejected","attempt_id":"{A}","reason":"upgrade_busy","detail":"settings","serving":"original"}}"#),
        7,
    )
    .await;
}

#[tokio::test]
async fn a_changed_connection_is_not_sent_only_while_the_original_program_serves() {
    use Serving::*;
    for (reason, may_have_changed) in [
        (CONNECTION_LOST, true),
        (CONNECTION_FILE_CHANGED, true),
        ("staged_approval_expired", false),
        ("staged_input_eof", false),
    ] {
        for (serving, name) in [
            (Original, "original"),
            (Candidate, "candidate"),
            (Other, "other"),
            (Unknown, "unknown"),
        ] {
            let (outcome, exit) = if may_have_changed && serving != Original {
                ("unknown", 5)
            } else {
                ("not_sent", 6)
            };
            assert_output(
                Signalled::after_approved_line(&approval())
                    .not_sent(reason)
                    .with_serving(serving),
                Some(APPROVED),
                &format!(r#"{{"state":"final","phase":"placement","outcome":"{outcome}","attempt_id":"{A}","reason":"{reason}","detail":null,"serving":"{name}"}}"#),
                exit,
            )
            .await;
        }
    }
}
