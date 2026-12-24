// What a module declares that it does in chats: `hooks`, from HELLO or a probe
// to `catalog.list` and `catalog.watch`.

/// Holds a name and a member that this service doesn't know.
fn declared_hooks() -> Value {
    json!([
        {"hook":"pre_user","ops":["replace"],"on_unavailable":"pass"},
        {"hook":"post_tool","ops":[],"tools":["bash"],"reads_structured":true},
        {"hook":"post_tool","ops":["append"],"reads_structured":false},
        {"hook":"pre_tool","phase":"validate","tools":["bash","write"]},
        {"hook":"pre_compact","ops":["summarize"],"limits":{"bytes":1024}}
    ])
}

const BROKEN_HOOKS_REASON: &str = "hooks[0].phase is required on pre_tool";

fn broken_hooks() -> Value {
    json!([{"hook":"pre_tool","tools":["bash"]}])
}

/// The HELLO of module `declaring`, with the raw `hooks` value in its manifest.
fn hooks_frame(hooks: Option<Value>) -> Frame {
    let mut hello: Value =
        serde_json::from_slice(&hello_frame("declaring", PROTOCOL_VERSION, 1).body).unwrap();
    if let Some(hooks) = hooks {
        hello["manifest"]["hooks"] = hooks;
    }
    let body = serde_json::to_vec(&hello).unwrap();
    Frame::build(FrameType::Hello, control_flags(), 0, 0, 1, body).unwrap()
}

fn hello_hooks(handler: &ControlHandler, connection: u64, hooks: Option<Value>) {
    let replies = handler
        .handle_control(ConnectionId::new(connection), hooks_frame(hooks))
        .unwrap();
    assert_eq!(replies[0].header.ty, FrameType::HelloAck);
}

/// The entry's `hooks` member in the full and in the filtered reply.
fn served_hooks(handler: &ControlHandler) -> Option<Value> {
    let [full, filtered] = [None, Some("declaring")].map(|module| {
        let (reply, _) = catalog(handler, module);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let entries = body["modules"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].get("hooks").cloned()
    });
    assert_eq!(full, filtered);
    full
}

#[tokio::test]
async fn catalog_hooks_of_a_running_module_are_served_as_declared() {
    for hooks in [Some(declared_hooks()), Some(json!([])), None] {
        let handler = ControlHandler::new(Arc::new(Registry::default()));
        let (ctx, mut rx) = route_ctx(ConnectionId::new(1));
        hello_via_sink(&handler, &ctx, &mut rx, hooks_frame(hooks.clone())).await;
        assert_eq!(served_hooks(&handler), hooks);

        // An update of the module's operations leaves the list as it is.
        let provides = handler
            .registry
            .get_module_by_connection(ctx.connection_id)
            .unwrap()
            .unwrap()
            .manifest
            .provides;
        assert_operation_catalog_updated(&handler, &ctx, &provides).await;
        assert_eq!(served_hooks(&handler), hooks);
    }
}

#[test]
fn catalog_hooks_that_cannot_be_read_keep_the_module_and_are_logged() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let logs = crate::test_logs::capture("subc_daemon::control::module_operations", || {
        hello_hooks(&handler, 1, Some(broken_hooks()));
    });
    assert_eq!(
        served_hooks(&handler),
        Some(json!({ "malformed": BROKEN_HOOKS_REASON }))
    );
    let warned: Vec<_> = logs
        .iter()
        .filter(|(level, _)| *level == tracing::Level::WARN)
        .collect();
    assert_eq!(warned.len(), 1, "{logs:?}");
    assert_eq!(warned[0].1["module_id"], "declaring");
    assert_eq!(warned[0].1["reason"], BROKEN_HOOKS_REASON);
}

#[tokio::test]
async fn catalog_hooks_that_change_are_reported_by_the_watch() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    let mut last = generation(&mut rx).await;

    hello_hooks(&handler, 1, Some(json!([{"hook":"pre_user","ops":[]}])));
    // A replacement that starts beside the running one shows only once it has
    // taken over.
    let mut next = manifest("declaring", PROTOCOL_VERSION);
    next.hooks = Some(serde_json::from_value(declared_hooks()).unwrap());
    let current = generation(&mut rx).await;
    assert!(current > last);
    last = current;
    registry
        .register_candidate_with_control_ops(next, PROTOCOL_VERSION, ConnectionId::new(2), vec![])
        .unwrap();
    assert_eq!(
        served_hooks(&handler),
        Some(json!([{"hook":"pre_user","ops":[]}]))
    );
    registry.promote_candidate("declaring").unwrap();
    let current = generation(&mut rx).await;
    assert!(current > last);
    last = current;
    assert_eq!(served_hooks(&handler), Some(declared_hooks()));

    // A module that ends and registers again with another list.
    handler.cleanup_connection(ConnectionId::new(1)).unwrap();
    handler.cleanup_connection(ConnectionId::new(2)).unwrap();
    hello_hooks(&handler, 3, Some(broken_hooks()));
    let mut current = generation(&mut rx).await;
    while current < registry.catalog_generation().unwrap() {
        current = generation(&mut rx).await;
    }
    assert!(current > last);
    assert_eq!(
        served_hooks(&handler),
        Some(json!({ "malformed": BROKEN_HOOKS_REASON }))
    );
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

/// The digests cover provider-owned entries that a grant is checked against. A
/// module's part in chats is allowed elsewhere and must not change them.
#[test]
fn catalog_hooks_are_in_no_declaration_digest() {
    let digests = |hooks| {
        let handler = ControlHandler::new(Arc::new(Registry::default()));
        hello_hooks(&handler, 1, hooks);
        let (_, entries) = catalog(&handler, Some("declaring"));
        [
            entries[0].requested_declarations_digest.clone().unwrap(),
            entries[0].approved_declarations_digest.clone().unwrap(),
        ]
    };
    // SHA-256 of `{}`, the canonical form of a module without provider entries.
    let empty = "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
    for hooks in [None, Some(declared_hooks()), Some(broken_hooks())] {
        assert_eq!(digests(hooks), [empty, empty]);
    }
}
