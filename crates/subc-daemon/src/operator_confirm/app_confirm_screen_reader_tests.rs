use super::*;

const SCREEN_READER_SUMMARY: &str = "Send a message to SUBC";
const SINGLE_PROMPT: &str = "Send a message to SUBC\nRequested by: Alfonso Desktop";
const WINDOW_PROMPT: &str = "Send a message to SUBC, and allow screen-reader actions in Alfonso Desktop for 15 minutes\nRequested by: Alfonso Desktop";

pub(super) fn screen_reader_request(reuse: bool) -> Frame {
    let sample = if reuse {
        sample!("screen-reader-reuse-request").as_slice()
    } else {
        sample!("screen-reader-request").as_slice()
    };
    request_from_sample(
        91,
        sample,
        AppConfirmAction::ScreenReader {
            summary: SCREEN_READER_SUMMARY.into(),
            reuse,
        },
    )
}

#[tokio::test]
async fn screen_reader_window_requires_reuse_and_permissive_settings() {
    for (setting, reuse, prompt, sample, window_ms) in [
        (
            "one_check_per_window",
            true,
            WINDOW_PROMPT,
            sample!("screen-reader-window-confirmed").as_slice(),
            900_000,
        ),
        (
            "one_check_per_window",
            false,
            SINGLE_PROMPT,
            sample!("screen-reader-single-confirmed").as_slice(),
            0,
        ),
        (
            "check_each_action",
            true,
            SINGLE_PROMPT,
            sample!("screen-reader-single-confirmed").as_slice(),
            0,
        ),
        (
            "check_each_action",
            false,
            SINGLE_PROMPT,
            sample!("screen-reader-single-confirmed").as_slice(),
            0,
        ),
    ] {
        let (mut f, provider) = rig_with_prompt(ProviderResult::Approved, prompt);
        let _dir = settings_fixture(&mut f, &json!({"screen_reader_actions": setting}));
        let (client, _rx) = ctx_fn(101);
        mark(&f, client.connection_id);
        let response = reply(&f, &client, screen_reader_request(reuse)).await;
        assert_sample::<AppConfirmReply>(&response, FrameType::Response, sample);
        assert_eq!(super::body(&response)["window_ms"], window_ms);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn screen_reader_does_not_grant_an_offered_window_after_tightening() {
    let (provider, mut events) = Stepped::new();
    let mut f = Fixture::new(Arc::new(provider.clone()), OperatorLimits::default());
    let (root, owner) = settings_fixture_with_owner(&mut f, &json!({}));
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let response =
        tokio::spawn(async move { reply(&f, &client, screen_reader_request(true)).await });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap(),
        Some(Event::Shown(WINDOW_PROMPT.into()))
    );

    std::fs::write(
        root.join("cortexkit/daemon.jsonc"),
        br#"{"screen_reader_actions":"check_each_action"}"#,
    )
    .unwrap();
    owner.pending_settings_fingerprints().await.unwrap();
    assert_eq!(
        owner.active_screen_reader_actions(),
        crate::daemon_config::ScreenReaderActions::CheckEachAction
    );

    provider.answer(ProviderResult::Approved);
    let response = response.await.unwrap();
    assert_eq!(super::body(&response)["window_ms"], 0);
    assert_sample::<AppConfirmReply>(
        &response,
        FrameType::Response,
        sample!("screen-reader-single-confirmed"),
    );
}

#[tokio::test]
async fn screen_reader_summary_has_the_grant_limit_and_refusal() {
    let max = "é".repeat(200);
    let (f, provider) = rig_with_prompt(
        ProviderResult::Approved,
        &format!("{max}\nRequested by: Alfonso Desktop"),
    );
    let (client, _rx) = ctx_fn(101);
    mark(&f, client.connection_id);
    let request = |body| frame(FrameType::Request, 91, body);
    for malformed in [
        json!({"op":"app.confirm", "action":"screen_reader"}),
        json!({"op":"app.confirm", "action":"screen_reader", "summary":""}),
        json!({"op":"app.confirm", "action":"screen_reader", "summary":"tw\no"}),
        json!({"op":"app.confirm", "action":"screen_reader", "summary":SCREEN_READER_SUMMARY, "reuse":"true"}),
    ] {
        let response = reply(&f, &client, request(malformed)).await;
        assert_sample::<ErrorBody>(&response, FrameType::Error, sample!("invalid-control-body"));
    }
    let too_long =
        request(json!({"op":"app.confirm", "action":"screen_reader", "summary":format!("{max}é")}));
    let response = reply(&f, &client, too_long).await;
    assert_sample::<ErrorBody>(
        &response,
        FrameType::Error,
        sample!("screen-reader-summary-too-long"),
    );
    assert_eq!(
        response.body,
        serde_json::to_vec(
            &serde_json::from_slice::<ErrorBody>(sample!("approve-grant-summary-too-long"))
                .unwrap()
        )
        .unwrap()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    let at_limit = request(
        json!({"op":"app.confirm", "action":"screen_reader", "summary":max, "reuse":false}),
    );
    let response = reply(&f, &client, at_limit).await;
    assert_sample::<AppConfirmReply>(
        &response,
        FrameType::Response,
        sample!("screen-reader-single-confirmed"),
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn screen_reader_reuses_the_existing_presence_refusals() {
    for (result, sample) in [
        (
            ProviderResult::Declined,
            sample!("operator-declined").as_slice(),
        ),
        (
            ProviderResult::NoPresence,
            sample!("no-presence").as_slice(),
        ),
    ] {
        let (f, provider) = rig_with_prompt(result, WINDOW_PROMPT);
        let (client, _rx) = ctx_fn(101);
        mark(&f, client.connection_id);
        let response = reply(&f, &client, screen_reader_request(true)).await;
        assert_sample::<ErrorBody>(&response, FrameType::Error, sample);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}
