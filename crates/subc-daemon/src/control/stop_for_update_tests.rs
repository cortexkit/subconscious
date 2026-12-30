// `supervisor.stop_for_update`: a module stopped for an update is reported as
// coming back until it is started again or its window ends.

async fn stop_for_update_reply(
    handler: &ControlHandler,
    module_id: &str,
    within_ms: Option<u64>,
) -> Value {
    let (ctx, _rx) = route_ctx(ConnectionId::new(2101));
    let body = serde_json::to_vec(&SupervisorStopForUpdateRequest::new(module_id, within_ms))
        .unwrap();
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, body).unwrap();
    // Through the channel-0 dispatch, as a client's frame arrives.
    let response = handler.handle_control_frame(&ctx, frame).await.unwrap();
    serde_json::from_slice(&response[0].body).unwrap()
}

async fn set_enabled_reply(handler: &ControlHandler, module_id: &str, enabled: bool) -> Value {
    let (ctx, _rx) = route_ctx(ConnectionId::new(2102));
    let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
    let response = handler
        .handle_client_control_request(
            &ctx,
            frame,
            ClientControlRequest::SupervisorSetEnabled {
                module_id: module_id.to_owned(),
                enabled,
            },
            &mut None,
        )
        .await
        .unwrap();
    serde_json::from_slice(&response[0].body).unwrap()
}

async fn refused_route_open(handler: &ControlHandler, module_id: &str, corr: u64) -> Value {
    let (ctx, _rx) = route_ctx(ConnectionId::new(2103));
    let response = handler
        .handle_control_frame(
            &ctx,
            route_open_frame(corr, module_id, unique_project_root(module_id)),
        )
        .await
        .unwrap();
    parse_error(&response[0])
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn update_window_warnings(capture: &EventCapture) -> Vec<CapturedEvent> {
    capture
        .events()
        .into_iter()
        .filter(|event| {
            event.level == tracing::Level::WARN
                && event
                    .fields
                    .get("message")
                    .is_some_and(|message| message.contains("stopped for an update"))
        })
        .collect()
}

#[tokio::test]
async fn route_open_stopped_for_update_is_expected_back_until_started() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "update-recovery",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        1,
    );
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);

    let before = unix_now_ms();
    let reply = stop_for_update_reply(&handler, module.module_id(), None).await;
    let after = unix_now_ms();
    assert_eq!(reply["op"], "supervisor.stop_for_update", "{reply}");
    assert_eq!(reply["applied"], true);
    let until_ms = reply["until_ms"].as_u64().expect("until_ms is a number");
    // No window in the request takes the ten-minute default.
    let default = subc_control::STOP_FOR_UPDATE_DEFAULT_WITHIN_MS;
    assert_eq!(default, 600_000);
    assert!(
        (before + default..=after + default).contains(&until_ms),
        "{until_ms} is not ten minutes after the request"
    );
    assert_eq!(module.state().unwrap(), ModuleState::Disabled);

    let error = refused_route_open(&handler, module.module_id(), 1).await;
    assert_eq!(error["code"], "target_unavailable");
    assert_eq!(error["detail"]["state"], "disabled");
    assert_eq!(error["detail"]["expected_back"], true);
    assert_eq!(error["detail"]["reason"], "updating");
    assert_eq!(error["detail"]["until_ms"], until_ms);

    // Starting the module ends the window. A later plain stop is final again.
    let started = set_enabled_reply(&handler, module.module_id(), true).await;
    assert_eq!(started["applied"], true, "{started}");
    assert_eq!(module.update_hold_until_ms(), None);
    set_enabled_reply(&handler, module.module_id(), false).await;
    assert_eq!(module.state().unwrap(), ModuleState::Disabled);
    let error = refused_route_open(&handler, module.module_id(), 2).await;
    assert_eq!(error["code"], "target_unavailable");
    assert_eq!(error["detail"]["expected_back"], false);
    assert!(error["detail"].get("reason").is_none(), "{error}");
    assert!(error["detail"].get("until_ms").is_none(), "{error}");
}

#[tokio::test]
async fn stopped_for_update_shows_its_window_in_list_and_health() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "update-listed",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        1,
    );
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    let reply = stop_for_update_reply(&handler, module.module_id(), Some(60_000)).await;
    let until_ms = reply["until_ms"].as_u64().unwrap();

    let (ctx, mut wire) = route_ctx(ConnectionId::new(2104));
    for (request, label) in [
        (ClientControlRequest::SupervisorList {}, "list"),
        (ClientControlRequest::SupervisorHealth {}, "health"),
    ] {
        let frame =
            Frame::build(FrameType::Request, control_flags(), 0, 0, 1, Vec::new()).unwrap();
        let response = handler
            .handle_client_control_request(&ctx, frame, request, &mut None)
            .await
            .unwrap();
        // `supervisor.list` answers on the connection's writer, not inline.
        let body: Value = match response.first() {
            Some(reply) => serde_json::from_slice(&reply.body).unwrap(),
            None => serde_json::from_slice(&wire.recv().await.unwrap().body).unwrap(),
        };
        assert_eq!(
            body["modules"][0]["update_hold_until_ms"], until_ms,
            "{label}: {body}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn update_window_ends_at_its_deadline_with_one_warning() {
    let capture = EventCapture::default();
    let _subscriber =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "update-expiry",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        1,
    );
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    stop_for_update_reply(&handler, module.module_id(), Some(60_000)).await;
    assert!(module.update_hold_until_ms().is_some());

    // The window is measured on the tokio clock, so pausing it lets the test
    // move past the deadline without waiting a minute.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(59_000)).await;
    assert!(module.update_hold_until_ms().is_some());
    assert!(update_window_warnings(&capture).is_empty());
    tokio::time::advance(Duration::from_millis(1_001)).await;
    // Let the expiry timer run; it must warn without anyone asking.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let warnings = update_window_warnings(&capture);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(
        warnings[0]
            .fields
            .get("module_id")
            .map(|id| id.trim_matches('"')),
        Some("update-expiry"),
        "{warnings:?}"
    );

    let error = refused_route_open(&handler, module.module_id(), 1).await;
    assert_eq!(error["detail"]["state"], "disabled");
    assert_eq!(error["detail"]["expected_back"], false);
    assert!(error["detail"].get("reason").is_none(), "{error}");
    assert!(error["detail"].get("until_ms").is_none(), "{error}");
    // The module stays stopped, and the warning is not repeated.
    assert_eq!(module.state().unwrap(), ModuleState::Disabled);
    assert_eq!(update_window_warnings(&capture).len(), 1);
}

#[tokio::test]
async fn stop_for_update_refuses_a_window_outside_its_bounds() {
    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "update-bounds",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        1,
    );
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    let max = subc_control::STOP_FOR_UPDATE_MAX_WITHIN_MS;
    assert_eq!(max, 30 * 60 * 1000);
    for within_ms in [0, max + 1] {
        let reply = stop_for_update_reply(&handler, module.module_id(), Some(within_ms)).await;
        assert_eq!(reply["code"], "invalid_params", "{within_ms}: {reply}");
        // Refused before anything stopped.
        assert!(module.status().unwrap().enabled, "{within_ms}");
        assert_eq!(module.update_hold_until_ms(), None);
    }
    let before = unix_now_ms();
    let reply = stop_for_update_reply(&handler, module.module_id(), Some(max)).await;
    assert_eq!(reply["op"], "supervisor.stop_for_update", "{reply}");
    assert!(reply["until_ms"].as_u64().unwrap() >= before + max);
}

/// Records the request and reply of `supervisor.stop_for_update` and the
/// route.open refusal it produces, as published samples. The refusal comes
/// from the real handler; only its deadline, which depends on the clock, is
/// replaced by a fixed value.
#[tokio::test]
async fn stop_for_update_v1_vectors() {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vectors/stop-for-update-v1");
    let update = std::env::var_os("UPDATE_STOP_FOR_UPDATE_VECTORS").is_some();
    let until_ms = 1_800_000_600_000;
    for (name, within_ms, end_helpers) in [("stop-for-update", None, false), ("stop-for-update-within", Some(300_000), false), ("stop-ends-helpers", None, true)] {
        let request = SupervisorStopForUpdateRequest::new("sample-reader", within_ms).with_end_helpers(end_helpers);
        let request_bytes = serde_json::to_vec(&request).unwrap();
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            1,
            request_bytes.clone(),
        )
        .unwrap();
        let reply = control_response_body_frame(
            &frame,
            &subc_control::SupervisorStopForUpdateReply::new("sample-reader", true, until_ms)
                .with_helpers(end_helpers.then_some(subc_control::StopForUpdateHelpers::Ended)),
            "stop_for_update vector",
        )
        .unwrap();
        let mut sample = request_bytes;
        sample.push(b'\n');
        sample.extend_from_slice(&reply.body);
        sample.push(b'\n');
        let path = root.join(format!("{name}.jsonl"));
        if update {
            std::fs::write(&path, &sample).unwrap();
        } else {
            assert_eq!(std::fs::read(&path).unwrap(), sample, "{}", path.display());
        }
    }

    let registry = Arc::new(Registry::default());
    let (supervisor, module) = recovery_module(
        &registry,
        "sample-reader",
        vec![("FAKE_AFT_NEVER_CONNECT".into(), "1".into())],
        1,
    );
    let handler = ControlHandler::new(registry).with_supervisor(supervisor);
    stop_for_update_reply(&handler, module.module_id(), None).await;
    let mut error = refused_route_open(&handler, module.module_id(), 1).await;
    assert!(error["detail"]["until_ms"].is_u64(), "{error}");
    error["detail"]["until_ms"] = json!(until_ms);
    crate::causes::tests::pin_route("part_busy", &error);
    // Keys are written sorted, whatever order this build's JSON map keeps.
    let mut recorded = serde_json::to_vec(&sort_json_keys(error.clone())).unwrap();
    recorded.push(b'\n');
    let path = root.join("route-open-updating.error.json");
    if update {
        std::fs::write(&path, &recorded).unwrap();
    } else {
        let committed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(committed, error, "{}", path.display());
    }
}

fn sort_json_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries = map.into_iter().collect::<Vec<_>>();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, sort_json_keys(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_json_keys).collect()),
        other => other,
    }
}
