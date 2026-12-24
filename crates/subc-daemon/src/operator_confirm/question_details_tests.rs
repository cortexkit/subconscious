//! What the live `question_details` setting changes in the service's own
//! questions, and what stays in the audit without it.
use super::*;
use crate::{caller_identity::CallerIdentity, config_gate::ApprovalChallenge};
use serde_json::json;
use subc_os::socket_peer::SocketPeer;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const PID: u32 = 55005;

fn caller() -> CallerIdentity {
    CallerIdentity::from_lookup_result(Some(SocketPeer {
        pid: PID,
        executable: "/opt/tools/ck".into(),
    }))
}

fn asked_by_caller(f: &mut Fixture) {
    f.handler = Arc::new(
        (*f.handler)
            .clone()
            .with_caller_lookup_for_test(|_| caller()),
    );
}

fn upgrade(corr: u64) -> Frame {
    frame(
        FrameType::Request,
        corr,
        json!({"op":"daemon.upgrade_in_place", "executable_sha256":DIGEST}),
    )
}

/// Sends `request`, declines the question and returns its text.
async fn shown(
    f: &Fixture,
    provider: &Stepped,
    events: &mut mpsc::UnboundedReceiver<Event>,
    connection: u64,
    request: Frame,
) -> String {
    let (client, _rx) = ctx_fn(connection);
    let handler = f.handler.clone();
    let task = tokio::spawn(async move {
        handler
            .handle_control_frame(&client, request)
            .await
            .unwrap()
    });
    let Event::Shown(text) = event(events).await else {
        panic!("the request must ask")
    };
    // An unavailable prompt starts no cooldown for the next question.
    provider.answer(ProviderResult::Unavailable);
    assert_eq!(event(events).await, Event::Returned);
    decision(task).await;
    text
}

#[tokio::test]
async fn a_change_of_question_details_counts_for_the_next_question() {
    let (provider, mut events) = Stepped::new();
    let mut f = privileged_fixture(Arc::new(provider.clone()), OperatorLimits::default());
    let (root, owner) = settings_fixture_with_owner(&mut f, &json!({}));
    asked_by_caller(&mut f);
    let plain = (
        "Update the CortexKit service without a restart — requested by /opt/tools/ck".to_owned(),
        "Restart module held-target — requested by /opt/tools/ck".to_owned(),
    );
    let detailed = (
        format!("Upgrade the CortexKit service in place to the program with SHA-256 {DIGEST} — requested by process {PID} (/opt/tools/ck)"),
        format!("Restart module held-target — requested by process {PID} (/opt/tools/ck)"),
    );
    let mut connection = 1500;
    for (setting, expected) in [
        (None, &plain),
        (Some(true), &detailed),
        (Some(false), &plain),
    ] {
        if let Some(on) = setting {
            std::fs::write(
                root.join("cortexkit/daemon.jsonc"),
                json!({"question_details":on}).to_string(),
            )
            .unwrap();
            owner.pending_settings_fingerprints().await.unwrap();
        }
        connection += 2;
        let update = shown(&f, &provider, &mut events, connection, upgrade(1)).await;
        let restart = shown(&f, &provider, &mut events, connection + 1, restart(2)).await;
        assert_eq!((update, restart), *expected, "{setting:?}");
    }
}

#[tokio::test]
async fn the_audit_keeps_checksum_and_process_number_of_a_plain_question() {
    let mut f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Declined)),
        OperatorLimits::default(),
    );
    asked_by_caller(&mut f);
    let audits = |logs: &str| -> Vec<String> {
        logs.lines()
            .filter(|line| line.contains("operator_confirm_audit"))
            .map(str::to_owned)
            .collect()
    };
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    let challenge = ApprovalChallenge::Desktop {
        attempt: 1,
        prompt: "Approve the settings change — requested by /opt/tools/ck".into(),
        record: format!(
            "Approve config plan sha256:{DIGEST} — requested by process {PID} (/opt/tools/ck)"
        ),
    };
    let (client, _rx) = ctx_fn(1600);
    f.handler
        .confirm_config_gate_presence(&client, &restart(1), &challenge)
        .await;
    let lines = audits(&crate::router::test_log::captured_logs(&logs));
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains(DIGEST), "{}", lines[0]);
    assert!(lines[0].contains(&format!("process {PID}")), "{}", lines[0]);

    // Two more declines start the cooldown, which refuses an update at once.
    for _ in 0..2 {
        f.handler
            .confirm_config_gate_presence(&client, &restart(1), &challenge)
            .await;
    }
    let refused = f
        .handler
        .handle_control_frame(&client, upgrade(4))
        .await
        .unwrap();
    assert_reason(&refused[0], "backoff");
    let lines = audits(&crate::router::test_log::captured_logs(&logs));
    assert_eq!(lines.len(), 4);
    let refused = &lines[3];
    assert!(refused.contains("daemon.upgrade_in_place"), "{refused}");
    assert!(refused.contains(DIGEST), "{refused}");
    assert!(refused.contains(&format!("pid {PID}")), "{refused}");
}

#[tokio::test]
async fn the_log_without_a_prompt_keeps_checksum_and_process_number() {
    let mut f = Fixture::new(
        Arc::new(Immediate(ProviderResult::Declined)),
        OperatorLimits::default(),
    );
    asked_by_caller(&mut f);
    let (client, _rx) = ctx_fn(1610);
    let (logs, _guard) = crate::router::test_log::log_capture(tracing::Level::INFO);
    f.handler
        .handle_control_frame(&client, restart(1))
        .await
        .unwrap();
    let logs = crate::router::test_log::captured_logs(&logs);
    assert!(
        logs.contains(&format!("requested by process {PID} (/opt/tools/ck)")),
        "{logs}"
    );
}

#[test]
fn the_facts_that_a_person_compares_stay_without_the_setting() {
    use crate::policy_root::{ledger::Ledger, Key, Move};
    // The fingerprint of a trust root's key. The question about it takes no
    // `question_details`, and the check code of a paired review is pinned by
    // `operator_review_app_confirm_maps_provider_results_without_backoff`.
    let public_key_hex = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    let raw = subc_protocol::policy_root::decode_public_key(public_key_hex).unwrap();
    let change = Move::Set(Key {
        key_id: subc_protocol::policy_root::key_id(&raw),
        public_key_hex: public_key_hex.into(),
    })
    .check(None, &Ledger::default())
    .unwrap();
    assert_eq!(
        change.review,
        format!(
            "Set the Fonso policy trust root: {}",
            subc_protocol::policy_root::fingerprint(&raw)
        )
    );
}
