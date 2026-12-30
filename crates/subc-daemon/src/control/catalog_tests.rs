use super::*;
use subc_control::{CatalogWatchRequest, CatalogWatchResponse};

include!("catalog_tool_tags_tests.rs");

#[cfg(target_os = "linux")]
#[path = "catalog_bench.rs"]
mod perf;

#[tokio::test]
async fn control_usage_records_direct_and_registered_requests_in_server_counters() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    handler
        .handle_control(ConnectionId::new(1), hello_declarations(json!({})))
        .unwrap();
    for connection in [1, 2] {
        let (ctx, _rx) = route_ctx(ConnectionId::new(connection));
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            11,
            br#"{"op":"catalog.list"}"#.to_vec(),
        )
        .unwrap();
        handler.handle_control_frame(&ctx, frame).await.unwrap();
    }
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        12,
        br#"{"op":"server.describe"}"#.to_vec(),
    )
    .unwrap();
    let reply = handler.handle_server_describe(request).unwrap();
    let value: Value = serde_json::from_slice(&reply[0].body).unwrap();
    let usage = &value["counters"]["control_usage"];
    assert_eq!(usage["requests"], 2);
    let top = usage["top"].as_array().unwrap();
    assert!(top.iter().any(|row| row["op"] == "catalog.list"
        && row["principal"] == "reserved:declaring"
        && row["requests"] == 1));
    assert!(top.iter().any(|row| row["op"] == "catalog.list"
        && row["principal"] == "direct"
        && row["requests"] == 1));
}

fn assert_cached_catalog_matches(handler: &ControlHandler) {
    for module in [None, Some("declaring"), Some("missing")] {
        let (reply, _) = catalog(handler, module);
        let expected =
            serde_json::to_vec(&handler.uncached_catalog_list(2, module).unwrap()).unwrap();
        assert_eq!(reply.body, expected, "variant {module:?}");
    }
}

#[test]
fn catalog_cache_reuses_serialized_replies_and_invalidates_every_catalog_change() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 1);
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 1);

    handler
        .handle_control(
            ConnectionId::new(1),
            hello_declarations(json!({"provider": {"read": true}})),
        )
        .unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 2);
    let current = registry.get_module("declaring").unwrap().unwrap();
    registry
        .replace_catalog_for_connection(
            ConnectionId::new(1),
            current.manifest.provides.clone(),
            None,
            Some(false),
        )
        .unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 3);
    registry
        .replace_catalog_for_connection(ConnectionId::new(1), Vec::new(), None, Some(true))
        .unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 4);
    registry
        .replace_role_declarations_for_connection(
            ConnectionId::new(1),
            BTreeMap::from([(
                "provider".into(),
                serde_json::from_value(json!({"revision": 2})).unwrap(),
            )]),
        )
        .unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 5);

    let authority = crate::spawn_authority::SpawnAuthorityRecord::new("cache-test", 1, "declaring");
    handler
        .forwarding
        .bind_target_authority(ConnectionId::new(1), authority.clone(), None)
        .unwrap();
    registry.catalog_authority_changed().unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 6);
    authority.activate(|_| Ok::<(), ()>(())).unwrap();
    registry.catalog_authority_changed().unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(catalog(&handler, None).1[0].first_party, Some(true));
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 7);
    authority.set_approved_for_test(
        serde_json::from_value(json!({"provider": {"read": true}})).unwrap(),
    );
    registry.catalog_authority_changed().unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 8);
    registry
        .deregister_connection(ConnectionId::new(1))
        .unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 9);

    registry
        .register_unpublished_verified_with_control_ops(
            manifest("declaring", PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            ConnectionId::new(2),
            vec![],
            true,
        )
        .unwrap();
    assert_cached_catalog_matches(&handler);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 9);
    registry.publish_registration(ConnectionId::new(2)).unwrap();
    assert_cached_catalog_matches(&handler);
    assert!(catalog(&handler, None).1[0].nonce_verified);
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, 10);
}

#[test]
fn catalog_cache_readiness_revision_invalidates_without_registry_generation_change() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let mut consumer = manifest("declaring", PROTOCOL_VERSION);
    consumer.capabilities = Some(CapabilityDeclarations {
        requires: vec![subc_protocol::manifest::CapabilityRequirement {
            capability: "cache-provider/v1".into(),
            need: CapabilityNeed::Required,
        }],
        provides: vec![],
        must_never_reach: vec![],
    });
    let consumer_capabilities = consumer.capabilities.clone();
    registry
        .register_with_control_ops(consumer, PROTOCOL_VERSION, ConnectionId::new(1), vec![])
        .unwrap();
    let mut provider = manifest("provider", PROTOCOL_VERSION);
    provider.capabilities = Some(CapabilityDeclarations {
        provides: vec!["cache-provider/v1".into()],
        requires: vec![],
        must_never_reach: vec![],
    });
    registry
        .register_with_control_ops(provider, PROTOCOL_VERSION, ConnectionId::new(2), vec![])
        .unwrap();
    // Model the interval between registry publication and its verdict refresh.
    handler.capability_evaluator.evaluate_at_ms(
        0,
        &[],
        &[RegisteredModule {
            module_id: "declaring".into(),
            module_version: "0.1.0".into(),
            capabilities: consumer_capabilities,
        }],
    );
    assert_cached_catalog_matches(&handler);
    assert!(!catalog(&handler, None).1[0].ready);
    let generation = registry.generation().unwrap();
    let revision = handler
        .catalog_readiness_revision
        .load(std::sync::atomic::Ordering::Acquire);
    handler.refresh_capability_requirements();
    assert!(
        handler
            .catalog_readiness_revision
            .load(std::sync::atomic::Ordering::Acquire)
            > revision
    );
    assert_eq!(registry.generation().unwrap(), generation);
    assert_cached_catalog_matches(&handler);
    assert!(catalog(&handler, None).1[0].ready);
}

#[test]
fn catalog_cache_tracks_configured_enabled_without_registry_generation_change() {
    let registry = Arc::new(Registry::default());
    registry
        .register_with_control_ops(
            manifest("declaring", PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            ConnectionId::new(1),
            vec![],
        )
        .unwrap();
    let handler = ControlHandler::new(registry.clone()).with_capability_config(
        [("declaring".to_owned(), true)],
        BTreeMap::new(),
    );
    assert_eq!(catalog(&handler, None).1[0].configured_enabled, Some(true));
    let generation = registry.catalog_generation().unwrap();
    let builds = handler.catalog_cache.lock().unwrap().builds;

    handler.capability_evaluator.configure(
        [("declaring".to_owned(), false)],
        BTreeMap::new(),
    );

    assert_eq!(registry.catalog_generation().unwrap(), generation);
    assert_eq!(catalog(&handler, None).1[0].configured_enabled, Some(false));
    assert_eq!(handler.catalog_cache.lock().unwrap().builds, builds + 1);
}

fn hello_declarations(entries: Value) -> Frame {
    let mut hello: Value =
        serde_json::from_slice(&hello_frame("declaring", PROTOCOL_VERSION, 1).body).unwrap();
    hello["manifest"]["provider_declarations"] = entries;
    Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&hello).unwrap(),
    )
    .unwrap()
}

fn refused(entries: Value) {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let reply = handler
        .handle_control(ConnectionId::new(1), hello_declarations(entries))
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::Error);
    let error = parse_error(&reply[0]);
    assert_eq!(error["code"], error_codes::INVALID_PROVIDER_DECLARATIONS);
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("provider_declarations"));
    assert!(registry.list_modules().unwrap().1.is_empty());
}

#[test]
fn hello_provider_declarations_refuses_non_object_field() {
    refused(json!([]));
}

#[test]
fn hello_provider_declarations_refuses_more_than_16_entries() {
    refused(Value::Object(
        (0..17)
            .map(|i| (format!("provider-{i}"), json!({})))
            .collect(),
    ));
}

#[test]
fn hello_provider_declarations_refuses_bad_module_key() {
    refused(json!({"../provider": {}}));
}

#[test]
fn hello_provider_declarations_refuses_non_object_value() {
    refused(json!({"provider": []}));
}

#[test]
fn hello_provider_declarations_refuses_oversized_entry() {
    // Multibyte text distinguishes compact byte length from character count.
    refused(json!({"provider": {"text": "é".repeat(8192)}}));
}

#[test]
fn hello_provider_declarations_refuses_oversized_field_with_bounded_entries() {
    let entry = json!({"text": "x".repeat(13 * 1024)});
    assert!(serde_json::to_vec(&entry).unwrap().len() < 16 * 1024);
    refused(json!({"provider-a": entry.clone(), "provider-b": entry}));
}

#[test]
fn hello_provider_declarations_canonical_number_rules_and_safe_boundary() {
    for number in [
        json!(9_007_199_254_740_992_u64),
        json!(-9_007_199_254_740_992_i64),
        json!(9_007_199_254_740_992.0_f64),
    ] {
        let handler = ControlHandler::new(Arc::new(Registry::default()));
        let reply = handler
            .handle_control(
                ConnectionId::new(1),
                hello_declarations(json!({"provider": {"nested": [number]}})),
            )
            .unwrap();
        let error = parse_error(&reply[0]);
        assert_eq!(error["code"], error_codes::INVALID_PROVIDER_DECLARATIONS);
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("provider_declarations key \"provider\""));
        assert!(message.contains("exactly representable range"));
    }
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let reply = handler
        .handle_control(
            ConnectionId::new(1),
            hello_declarations(json!({"provider": {
                "max": 9_007_199_254_740_991_u64, "min": -9_007_199_254_740_991_i64, "fraction": 0.5
            }})),
        )
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::HelloAck);
    catalog(&handler, Some("declaring"));
}

fn catalog(handler: &ControlHandler, module: Option<&str>) -> (Frame, Vec<CatalogEntry>) {
    let module_id = module.map(str::to_owned);
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        2,
        serde_json::to_vec(&ClientControlRequest::CatalogList {
            module_id: module_id.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    let reply = handler
        .handle_catalog_list(request, module_id)
        .unwrap()
        .remove(0);
    let ClientControlResponse::CatalogList { modules, .. } =
        serde_json::from_slice(&reply.body).unwrap()
    else {
        panic!("expected catalog");
    };
    (reply, modules)
}

#[test]
fn catalog_provider_declarations_relay_unknown_keys_filtered_only_mark_false() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let requested =
        json!({"provider": {"future": {"nested": ["opaque", 1]}, "version": "provider-owned"}});
    handler
        .handle_control(ConnectionId::new(1), hello_declarations(requested.clone()))
        .unwrap();
    let (wire, unfiltered) = catalog(&handler, None);
    let entry = &unfiltered[0];
    assert_eq!(entry.first_party, Some(false));
    assert_eq!(entry.origin, Some(subc_control::CatalogOrigin::Other));
    assert!(entry.requested_declarations.is_none());
    assert!(entry.approved_declarations.is_none());
    let raw: Value = serde_json::from_slice(&wire.body).unwrap();
    assert!(raw["modules"][0].get("requested_declarations").is_none());
    assert!(raw["modules"][0].get("approved_declarations").is_none());
    let (_, filtered) = catalog(&handler, Some("declaring"));
    assert_eq!(
        serde_json::to_value(&filtered[0].requested_declarations).unwrap(),
        requested
    );
    assert_eq!(filtered[0].approved_declarations, Some(Default::default()));
    assert_eq!(
        filtered[0].requested_declarations_digest,
        entry.requested_declarations_digest
    );
    assert_eq!(
        entry.approved_declarations_digest.as_deref(),
        Some("44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a")
    );
    assert_ne!(
        entry.requested_declarations_digest,
        entry.approved_declarations_digest
    );
}

#[test]
fn catalog_provider_declarations_digest_uses_jcs_entry_then_set() {
    // Independent known bytes pin UTF-16 key ordering and ECMAScript numbers.
    let entry = json!({"\u{e000}": 1e-7, "\u{10000}": -0.0});
    let declarations = serde_json::from_value(json!({"provider": entry})).unwrap();
    let entry_bytes = "{\"entry\":{\"𐀀\":0,\"\":1e-7},\"provider\":\"provider\"}";
    use sha2::{Digest, Sha256};
    let entry_digest = format!("{:x}", Sha256::digest(entry_bytes.as_bytes()));
    let set_bytes = format!("{{\"provider\":\"{entry_digest}\"}}");
    let expected = format!("{:x}", Sha256::digest(set_bytes.as_bytes()));
    assert_eq!(
        super::super::catalog::declarations_digest(&declarations).unwrap(),
        expected
    );
}

#[tokio::test]
async fn catalog_update_provider_declarations_frozen_on_raw_frame() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let (ctx, mut rx) = route_ctx(ConnectionId::new(1));
    hello_via_sink(
        &handler,
        &ctx,
        &mut rx,
        hello_declarations(json!({"provider": {"immutable": true}})),
    )
    .await;
    for body in [
        br#"{"op":"catalog.update","provider_declarations":null}"#.as_slice(),
        br#"{"op":"catalog.update","provides":"not-decodable","provider_declarations":{}}"#,
    ] {
        let request =
            Frame::build(FrameType::Request, control_flags(), 0, 0, 3, body.to_vec()).unwrap();
        let reply = handler.handle_control_frame(&ctx, request).await.unwrap();
        assert_eq!(
            parse_error(&reply[0])["code"],
            error_codes::CATALOG_UPDATE_FROZEN_DECLARATIONS
        );
    }
    let (_, entries) = catalog(&handler, Some("declaring"));
    assert_eq!(
        serde_json::to_value(&entries[0].requested_declarations).unwrap(),
        json!({"provider": {"immutable": true}})
    );
}

async fn operation_catalog() -> (ControlHandler, RouteCtx, Vec<ProviderRole>) {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let (ctx, mut rx) = route_ctx(ConnectionId::new(1));
    let mut initial = manifest("declaring", PROTOCOL_VERSION);
    initial.provides.push(ProviderRole::ManagementSurface {
        operations: vec![ManagementOperation {
            name: "inspect".into(),
            kind: ManagementOperationKind::Query,
            description: None,
        }],
        config_schema: json!({}),
        observability: vec![],
        identity_scope: vec![],
        concurrency: Concurrency::default(),
    });
    let provides = initial.provides.clone();
    hello_via_sink(
        &handler,
        &ctx,
        &mut rx,
        hello_frame_with_manifest(initial, 1),
    )
    .await;
    (handler, ctx, provides)
}

fn management_operations(provides: &mut [ProviderRole]) -> &mut Vec<ManagementOperation> {
    let ProviderRole::ManagementSurface { operations, .. } = &mut provides[1] else {
        panic!("expected a management surface");
    };
    operations
}

fn catalog_tools(provides: &mut [ProviderRole]) -> &mut Vec<Tool> {
    let ProviderRole::ToolProvider { tools, .. } = &mut provides[0] else {
        panic!("expected a tool provider");
    };
    tools
}

async fn update_operation_catalog(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    provides: &[ProviderRole],
    ready: Option<bool>,
) -> Frame {
    let body = ModuleControlRequestFromModule::CatalogUpdate {
        provides: provides.to_vec(),
        capabilities: None,
        ready,
    };
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        2,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    let mut replies = handler.handle_control_frame(ctx, request).await.unwrap();
    assert_eq!(replies.len(), 1);
    replies.pop().unwrap()
}

async fn assert_operation_kind_refused(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    provides: &[ProviderRole],
    name: &str,
) {
    let before = handler
        .registry
        .get_module_by_connection(ctx.connection_id)
        .unwrap()
        .unwrap();
    let generation = handler.registry.generation().unwrap();
    let reply = update_operation_catalog(handler, ctx, provides, Some(false)).await;
    assert_eq!(
        reply.header.ty,
        FrameType::Error,
        "live kind change must be refused"
    );
    let error = parse_error(&reply);
    assert_eq!(error["code"], "catalog_update_frozen_field");
    assert_eq!(
        error["message"],
        format!("operation {name:?} has a fixed read/mutate kind; restart the module (send a new HELLO) to change it")
    );
    assert_eq!(
        handler
            .registry
            .get_module_by_connection(ctx.connection_id)
            .unwrap(),
        Some(before)
    );
    assert_eq!(handler.registry.generation().unwrap(), generation);
}

async fn assert_operation_catalog_updated(
    handler: &ControlHandler,
    ctx: &RouteCtx,
    provides: &[ProviderRole],
) {
    let generation = handler.registry.generation().unwrap();
    let reply = update_operation_catalog(handler, ctx, provides, None).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(
        handler
            .registry
            .get_module_by_connection(ctx.connection_id)
            .unwrap()
            .unwrap()
            .manifest
            .provides,
        provides
    );
    assert_eq!(handler.registry.generation().unwrap(), generation + 1);
}

#[tokio::test]
async fn catalog_update_operation_kind_refuses_management_flip() {
    let (handler, ctx, mut provides) = operation_catalog().await;
    management_operations(&mut provides)[0].kind = ManagementOperationKind::Mutate;
    assert_operation_kind_refused(&handler, &ctx, &provides, "inspect").await;
}

#[tokio::test]
async fn catalog_update_operation_kind_refuses_tool_flip() {
    let (handler, ctx, mut provides) = operation_catalog().await;
    catalog_tools(&mut provides)[0].execution_mode = ExecutionMode::Mutating;
    assert_operation_kind_refused(&handler, &ctx, &provides, "read").await;
}

#[tokio::test]
async fn catalog_update_operation_kind_allows_addition_and_removal() {
    let (handler, ctx, mut provides) = operation_catalog().await;
    // The existing tool named "read" is in a different role.
    management_operations(&mut provides).push(ManagementOperation {
        name: "read".into(),
        kind: ManagementOperationKind::Mutate,
        description: None,
    });
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;

    management_operations(&mut provides).remove(0);
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;
}

#[tokio::test]
async fn catalog_update_operation_kind_allows_metadata_changes() {
    let (handler, ctx, mut provides) = operation_catalog().await;
    management_operations(&mut provides)[0].description = Some("Inspect the status".into());
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;

    catalog_tools(&mut provides)[0].schema =
        json!({"type": "object", "description": "Read status"});
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;
}

#[tokio::test]
async fn catalog_update_operation_kind_survives_removal() {
    let (handler, ctx, mut provides) = operation_catalog().await;
    catalog_tools(&mut provides).push(Tool {
        name: "write".into(),
        description: None,
        execution_mode: ExecutionMode::Mutating,
        schema: json!({"type": "object"}),
    });
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;

    let mut tool = catalog_tools(&mut provides).remove(1);
    let mut operation = management_operations(&mut provides).remove(0);
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;

    operation.kind = ManagementOperationKind::Mutate;
    management_operations(&mut provides).push(operation);
    assert_operation_kind_refused(&handler, &ctx, &provides, "inspect").await;

    management_operations(&mut provides)[0].kind = ManagementOperationKind::Query;
    tool.execution_mode = ExecutionMode::Unfenceable;
    catalog_tools(&mut provides).push(tool);
    assert_operation_kind_refused(&handler, &ctx, &provides, "write").await;

    catalog_tools(&mut provides)[1].execution_mode = ExecutionMode::Mutating;
    assert_operation_catalog_updated(&handler, &ctx, &provides).await;
}

async fn watch(handler: &ControlHandler, ctx: &RouteCtx) {
    let request = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        77,
        serde_json::to_vec(&CatalogWatchRequest::new()).unwrap(),
    )
    .unwrap();
    assert!(handler
        .handle_control_frame(ctx, request)
        .await
        .unwrap()
        .is_empty());
}

async fn generation(rx: &mut mpsc::Receiver<crate::router::OutboundFrame>) -> u64 {
    let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.header.ty, FrameType::StreamData);
    assert_eq!(frame.header.channel, 0);
    assert_eq!(frame.header.corr, 77);
    assert!(!frame.header.flags.is_last());
    serde_json::from_slice::<CatalogWatchResponse>(&frame.body)
        .unwrap()
        .generation
}

#[tokio::test]
async fn relay_seams_catalog_watch_advances_for_authority_without_routes_or_egress_space() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let record = crate::spawn_authority::SpawnAuthorityRecord::new("watch", 1, "watched");
    let (tx, mut rx) = mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(90),
        egress: crate::FrameSink::new(tx),
    };
    watch(&handler, &ctx).await;
    assert_eq!(generation(&mut rx).await, 0);
    ctx.egress
        .try_send(Frame::build(FrameType::Pong, control_flags(), 0, 0, 0, vec![]).unwrap())
        .unwrap();
    for _ in 0..20 {
        handler.change_spawn_authority(&record, false);
    }
    assert_eq!(record.epoch_for_test(), 20);
    assert_eq!(handler.registry.generation().unwrap(), 20);
    assert!(handler
        .forwarding
        .module_endpoint_for_connection(ctx.connection_id)
        .unwrap()
        .is_none());
    assert_eq!(rx.recv().await.unwrap().header.ty, FrameType::Pong);
    assert_eq!(generation(&mut rx).await, 20);
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn catalog_watch_current_appear_leave_promote_and_authority_changes() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    assert_eq!(generation(&mut rx).await, 0);
    handler
        .handle_control(
            ConnectionId::new(1),
            hello_frame("one", PROTOCOL_VERSION, 1),
        )
        .unwrap();
    assert_eq!(generation(&mut rx).await, 1);
    registry
        .register_candidate_with_control_ops(
            manifest("one", PROTOCOL_VERSION),
            PROTOCOL_VERSION,
            ConnectionId::new(2),
            vec![],
        )
        .unwrap();
    assert!(
        rx.try_recv().is_err(),
        "a hidden candidate does not advance discovery"
    );
    registry.promote_candidate("one").unwrap();
    assert_eq!(generation(&mut rx).await, 2);
    // The authority owner calls the same trigger for an approved-set change,
    // first-party mark activation or lowering once those transitions exist.
    registry.catalog_authority_changed().unwrap();
    assert_eq!(generation(&mut rx).await, 3);
    handler.cleanup_connection(ConnectionId::new(2)).unwrap();
    assert_eq!(generation(&mut rx).await, 4);
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn catalog_watch_publishes_effective_declarations_on_reconnect_and_respawn() {
    use crate::spawn_authority::{SpawnAuthorityRecord, declarations_digest};

    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    let mut previous_generation = generation(&mut rx).await;
    let approved: ProviderDeclarations =
        serde_json::from_value(json!({"provider": {"operation": "read"}})).unwrap();
    let mut previous_connection = None;
    let mut observed = Vec::new();

    for (index, (spawn, verified, hosts, revision, effective_is_requested)) in [
        (1, true, Some(false), 1, true),
        (1, true, Some(true), 1, false),
        (1, true, None, 1, false),
        (2, true, Some(false), 1, true),
        (3, true, Some(false), 2, true),
        (4, false, Some(false), 2, false),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(previous) = previous_connection {
            registry.deregister_connection(previous).unwrap();
            previous_generation = generation(&mut rx).await;
        }
        let connection = ConnectionId::new(index as u64 + 1);
        let mut manifest = manifest("declaring", PROTOCOL_VERSION);
        let requested: ProviderDeclarations = serde_json::from_value(json!({
            "provider": {"operation": "write", "revision": revision},
            "another-provider": {"nested": ["opaque", 1]}
        }))
        .unwrap();
        manifest.hosts_third_party_code = hosts;
        manifest.provider_declarations = Some(requested.clone());
        registry
            .register_unpublished_verified_with_control_ops(
                manifest, PROTOCOL_VERSION, connection, vec![], verified,
            )
            .unwrap();
        let record = SpawnAuthorityRecord::new("effective-test", spawn, "declaring");
        record.set_approved_for_test(approved.clone());
        handler.forwarding.bind_target_authority(connection, record, None).unwrap();
        assert!(registry.publish_registration(connection).unwrap());
        let published_generation = generation(&mut rx).await;
        assert!(published_generation > previous_generation);

        let (reply, filtered) = catalog(&handler, Some("declaring"));
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["generation"], published_generation);
        let entry = &filtered[0];
        let expected = if effective_is_requested { &requested } else { &approved };
        assert_eq!(entry.spawn, Some(spawn));
        assert_eq!(entry.nonce_verified, verified);
        assert_eq!(entry.hosts_third_party_code, hosts);
        assert_eq!(entry.effective_declarations.as_ref(), Some(expected));
        let digest = verified.then(|| declarations_digest(expected).unwrap());
        assert_eq!(entry.effective_declarations_digest, digest);
        let (reply, unfiltered) = catalog(&handler, None);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(body["modules"][0].get("effective_declarations").is_none());
        assert_eq!(unfiltered[0].effective_declarations_digest, digest);
        observed.push(digest);
        previous_generation = published_generation;
        previous_connection = Some(connection);
    }
    assert_ne!(observed[0], observed[1], "hosting status changes the effective set");
    assert_eq!(observed[0], observed[3], "same set on another spawn");
    assert_ne!(observed[3], observed[4], "different set on another spawn");
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn catalog_watch_coalesces_behind_backpressure_without_blocking_registry_or_forwarding() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    let (tx, mut rx) = mpsc::channel(1);
    let ctx = RouteCtx {
        connection_id: ConnectionId::new(90),
        egress: crate::FrameSink::new(tx),
    };
    ctx.egress
        .try_send(Frame::build(FrameType::Pong, control_flags(), 0, 0, 0, vec![]).unwrap())
        .unwrap();
    watch(&handler, &ctx).await;
    for _ in 0..20 {
        registry.catalog_authority_changed().unwrap();
    }
    assert_eq!(handler.registry.generation().unwrap(), 20);
    assert!(handler
        .forwarding
        .module_endpoint_for_connection(ctx.connection_id)
        .unwrap()
        .is_none());
    assert_eq!(rx.recv().await.unwrap().header.ty, FrameType::Pong);
    assert_eq!(
        generation(&mut rx).await,
        0,
        "first push is the captured current generation"
    );
    assert_eq!(
        generation(&mut rx).await,
        20,
        "intermediate advances are not replayed"
    );
    assert!(rx.try_recv().is_err());
    handler.cleanup_connection(ctx.connection_id).unwrap();
}

#[tokio::test]
async fn catalog_watch_advertised_and_cancelled_on_channel_zero() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let (wire, _) = catalog(&handler, None);
    let ClientControlResponse::CatalogList { subc_ops, .. } =
        serde_json::from_slice(&wire.body).unwrap()
    else {
        panic!("expected catalog");
    };
    assert!(subc_ops.iter().any(|op| op == ops::CATALOG_WATCH));
    let (ctx, mut rx) = route_ctx(ConnectionId::new(90));
    watch(&handler, &ctx).await;
    assert_eq!(generation(&mut rx).await, 0);
    let cancel = Frame::build(FrameType::Cancel, control_flags(), 0, 0, 77, vec![]).unwrap();
    assert!(handler
        .handle_control_frame(&ctx, cancel)
        .await
        .unwrap()
        .is_empty());
    assert!(handler.catalog_streams.lock().unwrap().is_empty());
    watch(&handler, &ctx).await;
    assert_eq!(generation(&mut rx).await, 0);
    handler.cleanup_connection(ctx.connection_id).unwrap();
    assert!(handler.catalog_streams.lock().unwrap().is_empty());
}

fn hello_event_body_schema(schema: Value) -> Frame {
    let mut hello: Value =
        serde_json::from_slice(&hello_frame("publisher", PROTOCOL_VERSION, 1).body).unwrap();
    hello["manifest"]["events"] = json!([
        {"name": "task.completed", "version": 2, "headers": [], "body_schema": schema},
        {"name": "task.failed", "version": 1, "headers": []},
    ]);
    Frame::build(
        FrameType::Hello,
        control_flags(),
        0,
        0,
        1,
        serde_json::to_vec(&hello).unwrap(),
    )
    .unwrap()
}

#[test]
fn event_body_schema_survives_hello_and_catalog_read() {
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let schema = json!({
        "type": "object",
        "properties": {"task_id": {"type": "string"}},
        "x-publisher-data": [null, true, {"revision": 3}],
    });
    let reply = handler
        .handle_control(
            ConnectionId::new(1),
            hello_event_body_schema(schema.clone()),
        )
        .unwrap();
    assert_eq!(reply[0].header.ty, FrameType::HelloAck);

    for filter in [None, Some("publisher")] {
        let (reply, _) = catalog(&handler, filter);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        let events = &body["modules"][0]["events"];
        assert_eq!(events[0]["body_schema"], schema);
        assert_eq!(events[1]["name"], "task.failed");
        assert!(events[1].get("body_schema").is_none());
    }
}

#[test]
fn event_body_schema_refuses_invalid_hello() {
    let registry = Arc::new(Registry::default());
    let handler = ControlHandler::new(registry.clone());
    for (schema, reason) in [
        (json!([]), "must be an object"),
        (
            json!({"description": "x".repeat(8175)}),
            "8192 compact JSON bytes",
        ),
    ] {
        let reply = handler
            .handle_control(ConnectionId::new(1), hello_event_body_schema(schema))
            .unwrap();
        assert_eq!(reply[0].header.ty, FrameType::Error);
        let error = parse_error(&reply[0]);
        assert_eq!(error["code"], "invalid_event_declaration");
        let message = error["message"].as_str().unwrap();
        for detail in ["events[0].body_schema", "task.completed", reason] {
            assert!(message.contains(detail), "{detail} missing from {message}");
        }
        assert_eq!(registry.active_registration_count().unwrap(), 0);
    }
}

/// The bounded declaration, event, display and operation-list fields are full.
/// Legacy role schemas, operation names/descriptions, self-signal strings/counts,
/// capability counts, control-op lists and provenance strings have no universal
/// size cap. They are representative here; bounding them is a separate policy.
/// Every module takes the same room, so four show what 64 take.
#[test]
fn catalog_provider_declarations_64_module_unfiltered_size_pin() {
    const REGISTERED: usize = 4;
    let handler = ControlHandler::new(Arc::new(Registry::default()));
    let mut declarations: serde_json::Map<String, Value> = (0..16)
        .map(|i| (format!("provider-{i:02}"), json!({})))
        .collect();
    declarations.insert(
        "provider-00".into(),
        json!({"text": "x".repeat(16 * 1024 - 11)}),
    );
    declarations.insert("provider-01".into(), json!({"text": ""}));
    let remaining = 24 * 1024 - serde_json::to_vec(&declarations).unwrap().len();
    declarations.insert("provider-01".into(), json!({"text": "x".repeat(remaining)}));
    assert_eq!(serde_json::to_vec(&declarations).unwrap().len(), 24 * 1024);
    let mut roles = json!({"management/v1": {"text": ""}});
    let remaining = 16 * 1024 - serde_json::to_vec(&roles).unwrap().len();
    roles["management/v1"]["text"] = json!("x".repeat(remaining));
    let event_name = vec!["a".repeat(63); 4].join(".");
    let body_schema = json!({"description": "x".repeat(8174)});
    assert_eq!(serde_json::to_vec(&body_schema).unwrap().len(), 8192);
    let events: Vec<_> = (0..64).map(|i| json!({
        "name": event_name, "version": u32::MAX - i,
        "headers": (0..16).map(|i| format!("h{i:02}{}", "h".repeat(29))).collect::<Vec<_>>(),
        "summary": "😀".repeat(200), "body_schema": body_schema
    })).collect();
    let operations: Vec<_> = (0..256)
        .map(|i| format!("op{i:03}{}", "x".repeat(250)))
        .collect();
    for i in 0..REGISTERED as u64 {
        let module = format!("{i:02}{}", "m".repeat(253));
        let manifest = json!({
            "module_id": module, "module_version": "0.1.0", "protocol_ver": PROTOCOL_VERSION,
            "display_name": "😀".repeat(40),
            "provides": [{"role": "management_surface", "operations": operations.iter().map(|name| json!({
                "name": name, "kind": "query", "description": "representative legacy description"
            })).collect::<Vec<_>>(), "config_schema": {}, "observability": [], "identity_scope": []}],
            "capabilities": {"provides": ["flow-scopes/v1"], "requires": [], "must_never_reach": []},
            "flow_operations": operations, "confirm_operations": operations,
            "operation_delivery": operations.iter().map(|name| (name.clone(), json!("watch"))).collect::<serde_json::Map<_,_>>(),
            "operation_deferral": operations.iter().map(|name| (format!("management:{name}"), json!(true))).collect::<serde_json::Map<_,_>>(),
            "events": events, "role_declarations": roles,
            "rich_ui": {"schema": "s".repeat(64), "manifest_digest": format!("sha256:{}", "f".repeat(64)), "bytes": 16_777_216, "chunks": 1024},
            "provider_declarations": declarations
        });
        let hello = json!({"manifest": manifest, "protocol_ver": PROTOCOL_VERSION});
        let frame = Frame::build(
            FrameType::Hello,
            control_flags(),
            0,
            0,
            i + 1,
            serde_json::to_vec(&hello).unwrap(),
        )
        .unwrap();
        let reply = handler
            .handle_control(ConnectionId::new(i + 1), frame)
            .unwrap();
        assert_eq!(
            reply[0].header.ty,
            FrameType::HelloAck,
            "{}",
            String::from_utf8_lossy(&reply[0].body)
        );
    }
    let (frame, modules) = catalog(&handler, None);
    assert_eq!(modules.len(), REGISTERED);
    for module in &modules {
        assert_eq!(module.first_party, Some(false));
        assert!(module.requested_declarations.is_none());
        assert!(module.approved_declarations.is_none());
        for digest in [
            &module.requested_declarations_digest,
            &module.approved_declarations_digest,
        ] {
            let digest = digest.as_ref().expect("fixed-size digest in every entry");
            assert_eq!(digest.len(), 64);
            assert!(digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        }
        let events = module.events.as_ref().unwrap();
        assert_eq!(events.len(), 64);
        assert!(events
            .iter()
            .all(|event| event.body_schema.as_ref() == Some(&body_schema)));
        assert_eq!(module.flow_operations.as_ref().unwrap().len(), 256);
        assert_eq!(module.confirm_operations.as_ref().unwrap().len(), 256);
    }
    let bytes = frame.body.len() / REGISTERED * 64;
    println!("64-module unfiltered catalog bytes: {bytes}");
    assert!(bytes < 64 * 1024 * 1024);
}
