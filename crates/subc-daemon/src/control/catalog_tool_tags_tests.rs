fn hello_tool_tags(handler: &ControlHandler, raw: Value) {
    let mut hello: Value =
        serde_json::from_slice(&hello_frame("tagging", PROTOCOL_VERSION, 1).body).unwrap();
    hello["manifest"]["tool_tags"] = raw;
    let frame = Frame::build(
        FrameType::Hello, control_flags(), 0, 0, 1, serde_json::to_vec(&hello).unwrap(),
    ).unwrap();
    let replies = handler.handle_control(ConnectionId::new(1), frame).unwrap();
    assert_eq!(replies[0].header.ty, FrameType::HelloAck);
}

#[test]
fn catalog_tool_tags_keep_the_good_entry_and_log_only_the_rejection() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let logs = crate::test_logs::capture("subc_daemon::control::module_operations", || {
        hello_tool_tags(&handler, json!({
            "read": ["sample:stands_in.read/v1"],
            "unknown": ["sample:do_not_log/v1"]
        }));
    });
    let warnings: Vec<_> = logs.iter().filter(|(level, _)| *level == tracing::Level::WARN).collect();
    assert_eq!(warnings.len(), 1, "{logs:?}");
    let fields = &warnings[0].1;
    assert_eq!(fields["module_id"], "tagging");
    assert_eq!(fields["tool_name"], "unknown");
    assert_eq!(fields["reason"], "tool is not declared in the manifest");
    assert!(!format!("{logs:?}").contains("do_not_log"));
    for filter in [None, Some("tagging")] {
        let (reply, entries) = catalog(&handler, filter);
        assert_eq!(entries.len(), 1);
        let wire: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(wire["modules"][0]["tool_tags"], json!({"read": ["sample:stands_in.read/v1"]}));
    }
}

#[tokio::test]
async fn catalog_tool_tags_only_change_advances_catalog_watch() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    hello_tool_tags(&handler, json!({"read": ["code.read/v1"]}));
    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    let before = generation(&mut rx).await;
    let mut next = registry.get_module("tagging").unwrap().unwrap().manifest;
    next.tool_tags.insert("read".into(), vec!["sample:host_basics/v1".into()]);
    registry.register_candidate_with_control_ops(next, PROTOCOL_VERSION, ConnectionId::new(2), vec![]).unwrap();
    let (_, entries) = catalog(&handler, Some("tagging"));
    assert_eq!(entries[0].tool_tags["read"], ["code.read/v1"]);

    registry.promote_candidate("tagging").unwrap();
    assert!(generation(&mut rx).await > before);
    let (_, entries) = catalog(&handler, Some("tagging"));
    assert_eq!(entries[0].tool_tags["read"], ["sample:host_basics/v1"]);
    handler.cleanup_connection(ctx.connection_id).unwrap();
}
