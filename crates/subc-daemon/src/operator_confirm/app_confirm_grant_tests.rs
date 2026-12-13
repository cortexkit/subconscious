use super::*;

#[tokio::test]
async fn approve_grant_renders_each_target_form_from_vectors() {
    for (sample, targets, prompt) in [
        (
            sample!("approve-grant-this-computer-request").as_slice(),
            AppConfirmTargets::ThisComputer,
            "Approve on this computer: Add a shared workspace",
        ),
        (
            sample!("approve-grant-every-computer-request").as_slice(),
            AppConfirmTargets::EveryComputer,
            "Approve on every computer: Add a shared workspace",
        ),
        (
            sample!("approve-grant-names-request").as_slice(),
            AppConfirmTargets::Names(vec![
                COMPUTER.into(),
                "Laptop (ab12)".into(),
                "Studio PC".into(),
            ]),
            "Approve on Büro PC, Laptop (ab12) and Studio PC: Add a shared workspace",
        ),
        (
            sample!("approve-grant-count-request").as_slice(),
            AppConfirmTargets::Count { count: 7 },
            "Approve on the 7 computers listed in the app: Add a shared workspace",
        ),
    ] {
        assert_confirmed(
            request_from_sample(91, sample, grant_action(targets, SUMMARY)),
            prompt,
        )
        .await;
    }
}

#[tokio::test]
async fn approve_grant_accepts_inclusive_limits_without_truncating() {
    let name = "é".repeat(64);
    let summary = "é".repeat(200);
    for (targets, summary, prompt) in [
        (json!(["A"]), "B", "Approve on A: B".into()),
        (json!(["A", "B"]), "C", "Approve on A and B: C".into()),
        (
            json!(["A", "B", "C", "D", "E", name]),
            summary.as_str(),
            format!("Approve on A, B, C, D, E and {name}: {summary}"),
        ),
        (
            json!({"count": 64}),
            SUMMARY,
            "Approve on the 64 computers listed in the app: Add a shared workspace".into(),
        ),
    ] {
        assert_confirmed(raw_request(targets, summary), &prompt).await;
    }
}

async fn assert_confirmed(request: Frame, prompt: &str) {
    let (f, provider) = rig_with_prompt(
        ProviderResult::Approved,
        &format!("{prompt}\nRequested by: Alfonso Desktop"),
    );
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let response = reply(&f, &client, request).await;
    assert_sample::<AppConfirmReply>(&response, FrameType::Response, sample!("confirmed"));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn approve_grant_refuses_over_limits_before_presence() {
    let (f, provider) = rig(ProviderResult::Approved);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    for (request, refusal) in [
        (
            raw_request(json!(["A", "B", "C", "D", "E", "F", "G"]), SUMMARY),
            sample!("approve-grant-too-many-targets").as_slice(),
        ),
        (
            request_from_sample(
                91,
                sample!("approve-grant-count-too-large-request"),
                grant_action(AppConfirmTargets::Count { count: 65 }, SUMMARY),
            ),
            sample!("approve-grant-too-many-targets").as_slice(),
        ),
        (
            raw_request(json!(["A", "é".repeat(65)]), SUMMARY),
            sample!("approve-grant-target-too-long").as_slice(),
        ),
        (
            raw_request(json!("this_computer"), &"é".repeat(201)),
            sample!("approve-grant-summary-too-long").as_slice(),
        ),
    ] {
        let response = reply(&f, &client, request).await;
        assert_sample::<ErrorBody>(&response, FrameType::Error, refusal);
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn approve_grant_refuses_malformed_targets_and_summary_before_presence() {
    let (f, provider) = rig(ProviderResult::Approved);
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let count_six = request_from_sample(
        91,
        sample!("approve-grant-count-too-small-request"),
        grant_action(AppConfirmTargets::Count { count: 6 }, SUMMARY),
    );
    let response = reply(&f, &client, count_six).await;
    assert_sample::<ErrorBody>(&response, FrameType::Error, sample!("invalid-control-body"));
    for (targets, summary) in [
        (json!([]), SUMMARY),
        (json!([""]), SUMMARY),
        (json!(["A\nB"]), SUMMARY),
        (json!(["A\u{202e}B"]), SUMMARY),
        (json!([" A"]), SUMMARY),
        (json!([7]), SUMMARY),
        (json!({"count": 0}), SUMMARY),
        (json!({"count": -7}), SUMMARY),
        (json!({"count": 7.5}), SUMMARY),
        (json!({"count": "7"}), SUMMARY),
        (json!({"count": 7, "names": ["A"]}), SUMMARY),
        (json!({"this_computer": null}), SUMMARY),
        (json!("all"), SUMMARY),
        (json!("every_computer"), ""),
        (json!("every_computer"), "Add\tworkspace"),
        (json!("every_computer"), "Add workspace "),
        (json!("every_computer"), "Add\u{2067}workspace"),
    ] {
        let response = reply(&f, &client, raw_request(targets, summary)).await;
        assert_sample::<ErrorBody>(&response, FrameType::Error, sample!("invalid-control-body"));
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

fn raw_request(targets: serde_json::Value, summary: &str) -> Frame {
    frame(
        FrameType::Request,
        91,
        json!({"op":"app.confirm", "action":"approve_grant", "targets":targets, "summary":summary}),
    )
}
