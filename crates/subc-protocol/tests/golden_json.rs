use std::{fmt::Debug, fs, path::PathBuf};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use subc_protocol::peer::{
    encode_route_bind, ObservedPeer, ObservedPeerStatus, OperatorApp, RouteBindPeer,
    OBSERVED_PEER_CAPABILITY, OPERATOR_APP_CAPABILITY, PEER_BUILD_CAPABILITY,
};
use subc_protocol::{
    call_mode::CallMode,
    error_codes,
    manifest::{
        Bindings, CapabilityDeclarations, Concurrency, ExecutionMode, IdentityBinding,
        IdentityScope, ManagementOperation, ManagementOperationKind, ManifestProvenance,
        ModuleManifest, ObservabilityKind, ObservabilitySurface, ProviderRole, SelfSignalEffect,
        SelfSignalKind, SignalAnchor, StorageBinding, StorageKind, StorageScope, Tool, TrustTier,
    },
    scope::{
        FederatedAttributes, FederatedPeerClass, ParentState, RemoteClaim, ScopeAttributes,
        ScopeCarrier, ScopeEnd, ScopeEndOutcome, ScopeEndResult, ScopeEnded, ScopeKind,
        ScopeParent, ScopeRecord, ScopeRecordOutcome, ScopeRecordResult, ScopeStamp, ScopeStatus,
        SCOPE_FEDERATED_CAPABILITY,
    },
    session::{
        HealthStatus, ModuleControlCommand, ModuleControlPush, ModuleControlRequest,
        ModuleControlRequestFromModule, ModuleControlResponse, ModuleControlResponseToModule,
        OperatorConfirmKind, OperatorConfirmRequest,
    },
    BindIdentity, ErrorBody, ModuleHelloAckBody, ModuleHelloBody, Principal, RouteCloseReason,
    RouteTarget, BUILD_CLASS_PRODUCTION, FLAG_SUBSCRIPTION, PROTOCOL_VERSION,
};

// Drift-prevention contract: UPDATE_GOLDEN=1 rewrites the committed JSON
// when a wire-shape change is intentional and the TS mirror is updated too.
#[test]
fn protocol_wire_shapes_match_golden_json_and_round_trip() {
    assert_golden(
        "scope_selector_with_bind_proof",
        &subc_protocol::scope::ScopeSelector::new(
            Principal::Reserved {
                module_id: "prefrontal-core".into(),
            },
            "head-1",
            Some(3),
        )
        .with_bind_proof(Some("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc".into())),
    );
    assert_golden(
        "scope_record_with_bind_proof_sha256",
        &scope_head_record().with_bind_proof_sha256(Some(
            "4bb06f8e4e3a7715d201d573d0aa423762e55dabd61a2c02278fa56cc6d294e0".into(),
        )),
    );
    assert_golden("bind_identity", &bind_identity());
    assert_golden(
        "route_target_tool_provider",
        &RouteTarget::ToolProvider {
            module_id: "aft-tools".to_string(),
        },
    );
    assert_golden(
        "route_target_management_surface",
        &RouteTarget::ManagementSurface {
            module_id: "memory-mc".to_string(),
        },
    );
    assert_golden(
        "route_target_internal_service",
        &RouteTarget::InternalService {
            module_id: "llm-runner".to_string(),
            service_id: "llm".to_string(),
        },
    );
    assert_golden(
        "tool_call_request_minimal",
        &subc_protocol::tool_call::ToolCallRequest::new(
            "grep",
            serde_json::json!({ "pattern": "needle" }),
        ),
    );
    // The shape a model runner actually emits: an id, no progress token.
    // This is the vector that discriminates a reader that ignores the
    // optionals or is sensitive to field count.
    assert_golden(
        "tool_call_request_with_id",
        &subc_protocol::tool_call::ToolCallRequest {
            name: "edit".to_string(),
            arguments: serde_json::json!({ "path": "a.rs" }),
            tool_call_id: Some("wal-intent-42".to_string()),
            progress_token: None,
            call_key: None,
            schema_pin: None,
            preset: None,
            origin: None,
            output_refs: None,
        },
    );
    assert_golden(
        "tool_call_request_with_id_and_progress",
        &subc_protocol::tool_call::ToolCallRequest {
            name: "edit".to_string(),
            arguments: serde_json::json!({ "path": "a.rs" }),
            tool_call_id: Some("wal-intent-42".to_string()),
            progress_token: Some(serde_json::json!("pt-7")),
            call_key: None,
            schema_pin: None,
            preset: None,
            origin: None,
            output_refs: None,
        },
    );
    // A call relayed for another caller: the relay's own key, and the caller
    // behind it with the carrier as a tagged principal object.
    assert_golden("tool_call_request_with_origin", &relayed_tool_call(true));
    assert_golden(
        "tool_call_request_with_preset",
        &subc_protocol::tool_call::ToolCallRequest {
            preset: Some("read_only-2".to_string()),
            ..subc_protocol::tool_call::ToolCallRequest::new(
                "grep",
                serde_json::json!({ "pattern": "needle" }),
            )
        },
    );
    // A call carrying the llm-runner's output-refs descriptor beside its
    // arguments. The descriptor's members are the llm-runner contract's; this
    // crate carries them as an opaque object.
    assert_golden(
        "tool_call_request_with_output_refs",
        &subc_protocol::tool_call::ToolCallRequest {
            call_key: Some("run-7:call-3".to_string()),
            output_refs: Some(
                subc_protocol::tool_call::OutputRefs::new(serde_json::json!({
                    "set_id": "ors_01J9Z8",
                    "mid": "msg_01AbC",
                    "call_key": "run-7:call-3",
                    "dialect": "anthropic",
                    "count": 2,
                    "digest": "sha256:4bb06f8e4e3a7715d201d573d0aa4237"
                }))
                .unwrap(),
            ),
            ..subc_protocol::tool_call::ToolCallRequest::new(
                "show_ui",
                serde_json::json!({ "view": "diff" }),
            )
        },
    );
    let mut flow_bind = module_control_request_with_scope();
    if let ModuleControlRequest::RouteBind {
        scope: Some(stamp), ..
    } = &mut flow_bind
    {
        stamp.attributes.flow_id = Some("flow:run-7/step-2".to_string());
    } else {
        panic!("expected a scoped bind");
    }
    assert_golden("module_control_request_route_bind_with_flow_id", &flow_bind);
    if let ModuleControlRequest::RouteBind {
        scope: Some(stamp), ..
    } = &mut flow_bind
    {
        stamp.attributes = stamp
            .attributes
            .clone()
            .with_flow_version(Some(9_007_199_254_740_991))
            .with_flow_code_hash(Some("a".repeat(64)))
            .with_flow_install_id(Some("install:7".into()));
    }
    assert_golden(
        "module_control_request_route_bind_with_flow_identity",
        &flow_bind,
    );
    let mut flow_record = scope_head_record();
    flow_record.attributes =
        ScopeAttributes::new().with_flow_id(Some("flow:run-7/step-2".to_string()));
    assert_golden("scope_record_with_flow_id_without_agent", &flow_record);
    // The same call with no origin: the member must be absent, not null.
    assert_golden(
        "tool_call_request_without_origin",
        &relayed_tool_call(false),
    );
    let without_origin: Value = serde_json::from_str(
        &fs::read_to_string(golden_path("tool_call_request_without_origin")).unwrap(),
    )
    .unwrap();
    assert!(
        without_origin.get("origin").is_none(),
        "an absent origin is omitted: {without_origin}"
    );
    assert_golden("error_body", &error_body());
    assert_golden("error_body_with_detail", &error_body_with_detail());
    assert_golden("error_body_module_removed", &error_body_module_removed());
    assert_golden(
        "error_body_capability_forbidden",
        &error_body_capability_forbidden(),
    );
    let role_not_provided = ErrorBody::new(
        error_codes::TARGET_UNAVAILABLE,
        "module_id 'health-only' does not provide the requested target",
    )
    .with_detail(serde_json::json!({"reason": "role_not_provided", "expected_back": false}));
    assert_golden("error_body_role_not_provided", &role_not_provided);
    assert!(!error_codes::is_retryable_route_open_refusal(
        &role_not_provided
    ));
    assert_golden("principal_reserved", &principal_reserved());
    assert_golden("principal_direct", &Principal::Direct);
    assert_golden("principal_unverified", &Principal::Unverified);
    assert_golden("module_hello_body", &module_hello_body());
    assert_golden(
        "module_hello_body_with_role_declarations",
        &ModuleHelloBody {
            module_capabilities: None,
            resume_token: None,
            manifest: ModuleManifest::builder("role-test", "1.0.0")
                .role_declarations(
                    serde_json::from_value(serde_json::json!({
                        "routing/v1": {"consumers": [{"name": "chat", "default_demand": 2}]}
                    }))
                    .unwrap(),
                )
                .build(),
            protocol_ver: subc_protocol::PROTOCOL_VERSION,
            control_ops: None,
            launch_nonce: None,
        },
    );
    assert_golden(
        "module_hello_body_with_provenance",
        &module_hello_body_with_provenance(),
    );
    // Without a machine id: the reply an older daemon sends. Kept byte-identical
    // to the pre-machine-id vector, which pins that an absent id serializes to no
    // field at all rather than to null.
    assert_golden("module_hello_ack_body", &module_hello_ack_body());
    assert_golden(
        "module_hello_ack_body_with_machine_id",
        &ModuleHelloAckBody {
            machine_id: Some("0123456789abcdef0123456789abcdef".to_string()),
            ..module_hello_ack_body()
        },
    );
    assert_golden(
        "module_control_request_route_bind",
        &module_control_request(
            Some(vec!["elicitation".to_string(), "roots".to_string()]),
            Some(serde_json::json!({"schema": 1, "verified_class": "member"})),
        ),
    );
    assert_golden(
        "module_control_request_route_bind_without_consumer_capabilities",
        &module_control_request(None, None),
    );
    assert_golden(
        "module_control_request_route_bind_with_scope",
        &module_control_request_with_scope(),
    );
    assert_golden(
        "module_control_request_route_bind_with_role_versions",
        &module_control_request_role_versions(true),
    );
    assert_golden(
        "module_control_request_route_bind_without_role_versions",
        &module_control_request_role_versions(false),
    );
    assert_golden(
        "module_control_response_route_bind_ack",
        &ModuleControlResponse::RouteBindAck {},
    );
    assert_golden(
        "module_control_request_health_check",
        &ModuleControlRequest::HealthCheck {},
    );
    assert_golden(
        "module_control_command_draining",
        &ModuleControlCommand::Draining {
            reason: RouteCloseReason::Restart,
            deadline_ms: 1_725_000_030_000,
        },
    );
    assert_golden(
        "module_control_response_health_check",
        &ModuleControlResponse::HealthCheck {
            status: HealthStatus::Degraded,
            detail: Some("warming model".to_string()),
            metrics: Some(serde_json::json!({"queue_depth": 3})),
            summary: None,
        },
    );
    assert_golden(
        "module_control_response_health_check_with_summary",
        &ModuleControlResponse::HealthCheck {
            status: HealthStatus::Degraded,
            detail: Some("warming model".to_string()),
            metrics: None,
            summary: Some(
                "The model is still loading, so answers are slow. Run `ck health broca`."
                    .to_string(),
            ),
        },
    );
    assert_golden(
        "module_control_request_from_module_catalog_update",
        &ModuleControlRequestFromModule::CatalogUpdate {
            provides: provider_roles(),
            capabilities: None,
            ready: None,
        },
    );
    assert_golden(
        "module_control_request_from_module_catalog_update_capabilities",
        &ModuleControlRequestFromModule::CatalogUpdate {
            provides: provider_roles(),
            capabilities: Some(CapabilityDeclarations {
                provides: vec!["credentials-provider/v1".to_string()],
                requires: Vec::new(),
                must_never_reach: vec!["federation-transport/v1".to_string()],
            }),
            ready: Some(false),
        },
    );
    assert_golden(
        "module_control_response_to_module_catalog_update",
        &ModuleControlResponseToModule::CatalogUpdate {},
    );
    assert_golden(
        "module_control_request_from_module_live_roots",
        &ModuleControlRequestFromModule::LiveRoots {},
    );
    assert_golden(
        "module_control_response_to_module_live_roots",
        &ModuleControlResponseToModule::LiveRoots {
            roots: vec![subc_protocol::session::LiveRoot {
                project_root: std::path::PathBuf::from("/projects/a"),
                bound: 2,
                pending: 1,
            }],
            unknown_root_bindings: 1,
            total_bindings: 4,
        },
    );
    assert_golden(
        "module_control_request_from_module_scope_sync",
        &ModuleControlRequestFromModule::ScopeSync {
            generation: 7,
            scopes: vec![scope_head_record(), scope_worker_record()],
        },
    );
    assert_golden(
        "module_control_response_to_module_scope_sync",
        &ModuleControlResponseToModule::ScopeSync {
            generation: 7,
            results: vec![
                ScopeRecordResult {
                    scope_ref: "head-1".to_string(),
                    scope_epoch: 3,
                    outcome: ScopeRecordOutcome::Created,
                    code: None,
                    message: None,
                    version: Some(1),
                    parent_state: None,
                },
                ScopeRecordResult {
                    scope_ref: "worker-1".to_string(),
                    scope_epoch: 1,
                    outcome: ScopeRecordOutcome::Refused,
                    code: Some(error_codes::SCOPE_EPOCH_REGRESSED.to_string()),
                    message: Some("scope_epoch 1 is lower than the live epoch 2".to_string()),
                    version: Some(4),
                    parent_state: Some(ParentState::Pending),
                },
            ],
            ended: vec![ScopeEnded {
                scope_ref: "head-0".to_string(),
                scope_epoch: 9,
            }],
        },
    );
    assert_golden(
        "module_control_request_from_module_scope_describe",
        &ModuleControlRequestFromModule::ScopeDescribe {
            owner: principal_reserved(),
            scope_ref: "head-1".to_string(),
        },
    );
    assert_golden(
        "module_control_response_to_module_scope_describe_live",
        &ModuleControlResponseToModule::ScopeDescribe {
            status: ScopeStatus::Live,
            scope_epoch: Some(3),
            daemon_incarnation: "0123456789abcdef0123456789abcdef".to_string(),
            owner_synced: true,
            owner_configured: true,
            scope: Some(
                ScopeStamp::new(principal_reserved(), "head-1", 3, ScopeKind::Head)
                    .with_attributes(
                        ScopeAttributes::new()
                            .with_agent_id(Some("agent-7".to_string()))
                            .with_delegates(true),
                    )
                    .with_owner_authorized(true),
            ),
        },
    );
    assert_golden(
        "module_control_response_to_module_scope_describe_not_live",
        &ModuleControlResponseToModule::ScopeDescribe {
            status: ScopeStatus::NotLive,
            scope_epoch: None,
            daemon_incarnation: "0123456789abcdef0123456789abcdef".to_string(),
            owner_synced: false,
            owner_configured: true,
            scope: None,
        },
    );
    assert_golden(
        "tool_with_description",
        &Tool {
            name: "memory.write".to_string(),
            description: Some("Persist a memory item".to_string()),
            execution_mode: ExecutionMode::Mutating,
            schema: serde_json::json!({"type": "object"}),
        },
    );
    assert_golden(
        "management_surface_manifest_with_description",
        &management_surface_manifest(Some(
            "List managed records and return their identifiers and metadata.",
        )),
    );
    assert_golden(
        "management_surface_manifest_without_description",
        &management_surface_manifest(None),
    );
    assert_golden(
        "module_control_push_route_status",
        &ModuleControlPush::RouteStatus {
            route_channel: 42,
            route_epoch: 7,
            status: "indexing".to_string(),
        },
    );
    assert_golden(
        "module_manifest_diet",
        &ModuleManifest::builder("diet-module", "1.0.0").build(),
    );
}

#[test]
fn call_mode_route_binds_match_golden_json_and_round_trip() {
    let unscoped = module_control_request(None, None);
    let mut run = module_control_request_with_scope();
    let mut flow = module_control_request_with_scope();
    for (bind, attributes) in [
        (
            &mut run,
            ScopeAttributes::new()
                .with_agent_id(Some("agent-7".to_string()))
                .with_run_id(Some("run:7".to_string())),
        ),
        (
            &mut flow,
            ScopeAttributes::new()
                .with_agent_id(Some("agent-7".to_string()))
                .with_delegates(true)
                .with_flow_id(Some("flow:run-7/step-2".to_string())),
        ),
    ] {
        let ModuleControlRequest::RouteBind {
            scope: Some(stamp), ..
        } = bind
        else {
            panic!("expected a scoped bind");
        };
        stamp.attributes = attributes;
    }

    for (name, bind) in [
        (
            "module_control_request_route_bind_without_consumer_capabilities",
            &unscoped,
        ),
        ("module_control_request_route_bind_with_run_id", &run),
        ("module_control_request_route_bind_with_flow_id", &flow),
    ] {
        // Older providers must see neither new field, even on scoped routes.
        let wire = serde_json::to_value(bind).unwrap();
        assert!(wire.get("call_mode").is_none());
        assert!(wire["scope"].get("expires_at_ms").is_none());
        assert_golden(name, bind);
    }

    for (name, mut bind, mode) in [
        (
            "module_control_request_route_bind_with_call_mode_classic",
            unscoped,
            CallMode::Classic,
        ),
        (
            "module_control_request_route_bind_with_call_mode_codemode",
            run,
            CallMode::Codemode,
        ),
        (
            "module_control_request_route_bind_with_call_mode_flow",
            flow,
            CallMode::Flow,
        ),
    ] {
        let ModuleControlRequest::RouteBind {
            scope, call_mode, ..
        } = &mut bind
        else {
            panic!("expected a route.bind");
        };
        *call_mode = Some(mode);
        if let Some(stamp) = scope {
            stamp.expires_at_ms = Some(1_725_000_030_000);
        }
        assert_golden(name, &bind);
    }
}

#[test]
fn personal_scope_records_and_route_binds_match_golden_json() {
    use subc_protocol::scope::SCOPE_PERSONAL_CAPABILITY;

    assert_eq!(SCOPE_PERSONAL_CAPABILITY, "scope-personal/v1");
    let attributes = ScopeAttributes::new().with_personal(true);
    let record = ScopeRecord::new("chat", 1, ScopeKind::Head).with_attributes(attributes.clone());
    assert_golden("scope_record_personal", &record);
    let mut raw = serde_json::to_value(&record).unwrap();
    for invalid in [
        Value::Bool(false),
        Value::Null,
        Value::String("true".into()),
    ] {
        raw["attributes"]["personal"] = invalid;
        assert!(serde_json::from_value::<ScopeRecord>(raw.clone()).is_err());
    }
    raw["attributes"] = serde_json::json!({"other": true});
    assert!(serde_json::from_value::<ScopeRecord>(raw).is_err());

    let mut bind = module_control_request(None, None);
    let ModuleControlRequest::RouteBind { scope, .. } = &mut bind else {
        unreachable!();
    };
    *scope = Some(
        ScopeStamp::new(
            Principal::Reserved {
                module_id: "chat-owner".into(),
            },
            "chat",
            1,
            ScopeKind::Head,
        )
        .with_attributes(attributes),
    );
    assert_route_bind_golden(
        "module_control_request_route_bind_with_personal_scope",
        &bind,
        &RouteBindPeer::new(),
    );
}

#[test]
fn route_bind_confined_round_trips_and_absence_preserves_legacy_bytes() {
    use subc_protocol::peer::{PeerConfinement, PEER_CONFINED_CAPABILITY};
    assert_eq!(PEER_CONFINED_CAPABILITY, "peer-confined/v1");
    let bind = module_control_request(None, None);
    let absent = RouteBindPeer::new();
    assert_eq!(
        encode_route_bind(&bind, &absent).unwrap(),
        serde_json::to_vec(&bind).unwrap()
    );
    let peer = absent.with_confined(Some(PeerConfinement::Yes));
    assert_route_bind_golden(
        "module_control_request_route_bind_with_confined",
        &bind,
        &peer,
    );
    for (word, expected) in [
        ("yes", PeerConfinement::Yes),
        ("no", PeerConfinement::No),
        ("unknown", PeerConfinement::Unknown),
        (
            "future-status",
            PeerConfinement::Other("future-status".into()),
        ),
    ] {
        let body = serde_json::json!({"confined": word});
        let decoded: RouteBindPeer = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(decoded.confined.as_ref(), Some(&expected));
        assert_eq!(serde_json::to_value(decoded).unwrap(), body);
    }
    assert!(
        serde_json::from_value::<RouteBindPeer>(serde_json::json!({"confined": true})).is_err()
    );
}

#[test]
fn route_bind_peer_build_round_trips_and_absence_preserves_legacy_bytes() {
    assert_eq!(PEER_BUILD_CAPABILITY, "peer-build/v1");
    let bind = module_control_request(None, None);
    let legacy = serde_json::to_vec(&bind).unwrap();
    let absent: RouteBindPeer = serde_json::from_slice(&legacy).unwrap();
    assert!(absent.peer_build.is_none());
    assert!(absent.is_empty());
    assert_eq!(encode_route_bind(&bind, &absent).unwrap(), legacy);

    let peer = RouteBindPeer::new().with_peer_build(Some("production".into()));
    assert!(!peer.is_empty());
    let encoded = encode_route_bind(&bind, &peer).unwrap();
    let raw: Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(raw["peer_build"], "production");
    assert!(!String::from_utf8_lossy(&encoded).contains("build_class"));
    assert_eq!(
        serde_json::from_slice::<RouteBindPeer>(&encoded).unwrap(),
        peer
    );
    assert_eq!(
        serde_json::from_slice::<ModuleControlRequest>(&encoded).unwrap(),
        bind
    );

    let cleared = peer.with_peer_build(None);
    assert!(cleared.is_empty());
    assert_eq!(encode_route_bind(&bind, &cleared).unwrap(), legacy);
    assert!(serde_json::to_value(cleared)
        .unwrap()
        .get("peer_build")
        .is_none());
}

/// The four `route.bind` peer-key combinations: neither (a target declaring
/// neither capability), only `observed_peer`, only `operator_app`, and both.
/// Neither must be the exact bytes of the bind as encoded before the keys
/// existed; otherwise the keys follow the bind's own keys.
#[test]
fn route_bind_peer_keys_match_golden_json_and_round_trip() {
    let bind = module_control_request(
        Some(vec!["elicitation".to_string(), "roots".to_string()]),
        Some(serde_json::json!({"schema": 1, "verified_class": "member"})),
    );
    let legacy = serde_json::to_vec(&bind).unwrap();
    assert_eq!(
        encode_route_bind(&bind, &RouteBindPeer::new()).unwrap(),
        legacy
    );
    let legacy_golden: Value = serde_json::from_str(
        &fs::read_to_string(golden_path("module_control_request_route_bind")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        legacy_golden,
        serde_json::from_slice::<Value>(&legacy).unwrap()
    );
    let legacy_peer: RouteBindPeer = serde_json::from_slice(&legacy).unwrap();
    assert!(legacy_peer.is_empty());

    let observed = ObservedPeer::observed_uid(501)
        .with_exe(Some(
            "/Applications/Alfonso.app/Contents/MacOS/Alfonso".to_string(),
        ))
        .with_signing_id(Some("io.cortexkit.alfonso.desktop".to_string()));
    let app = OperatorApp::new("alfonso-desktop", 4242);
    for (name, peer) in [
        (
            "module_control_request_route_bind_with_observed_peer",
            RouteBindPeer::new().with_observed_peer(Some(observed.clone())),
        ),
        (
            "module_control_request_route_bind_with_operator_app",
            RouteBindPeer::new().with_operator_app(Some(app.clone())),
        ),
        (
            "module_control_request_route_bind_with_observed_peer_and_operator_app",
            RouteBindPeer::new()
                .with_observed_peer(Some(observed.clone()))
                .with_operator_app(Some(app.clone())),
        ),
    ] {
        let encoded = encode_route_bind(&bind, &peer).unwrap();
        // The bind's own keys come first, unchanged, then the peer keys.
        assert!(encoded.starts_with(&legacy[..legacy.len() - 1]), "{name}");
        let actual: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(
            actual.get("observed_peer").is_some(),
            peer.observed_peer.is_some(),
            "{name}"
        );
        assert_eq!(
            actual.get("operator_app").is_some(),
            peer.operator_app.is_some(),
            "{name}"
        );
        assert!(actual["identity"].get("build_class").is_none());
        let path = golden_path(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            fs::write(
                &path,
                format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
            )
            .unwrap();
        }
        let expected: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(actual, expected, "golden JSON drift for {name}");
        // A module decodes the same body as the bind and as the peer keys.
        assert_eq!(
            serde_json::from_value::<ModuleControlRequest>(expected.clone()).unwrap(),
            bind
        );
        assert_eq!(
            serde_json::from_value::<RouteBindPeer>(expected).unwrap(),
            peer
        );
    }

    assert!(
        encode_route_bind(&ModuleControlRequest::HealthCheck {}, &RouteBindPeer::new()).is_err()
    );
}

/// A target declaring `scope-federated/v1` receives the pairing facts in the
/// scope stamp while the daemon-verified route principal remains Callosum.
#[test]
fn federated_scope_route_binds_match_golden_json_and_round_trip() {
    assert_eq!(SCOPE_FEDERATED_CAPABILITY, "scope-federated/v1");
    for (name, claim) in [
        (
            "module_control_request_route_bind_with_federated_scope",
            None,
        ),
        (
            "module_control_request_route_bind_with_federated_scope_agent_claim",
            Some(RemoteClaim::agent("remote-agent").with_agent_name("Remote Agent")),
        ),
    ] {
        let has_claim = claim.is_some();
        let bind = module_control_request_with_federated_scope(claim);
        let actual = assert_route_bind_golden(name, &bind, &RouteBindPeer::new());
        assert_eq!(
            actual["principal"],
            serde_json::json!({"kind": "reserved", "module_id": "callosum"})
        );
        assert_eq!(actual["target"]["module_id"], "colliculus");
        assert_eq!(actual["scope"]["parent_state"], "linked");
        assert_eq!(actual["scope"]["owner_authorized"], false);
        let federated = &actual["scope"]["attributes"]["federated"];
        assert_eq!(federated["peer_class"], "phone");
        assert_eq!(federated.get("remote_claim").is_some(), has_claim);
    }
}

/// Compares the encoded bind with the golden file as JSON values, like the
/// other goldens here: object key order follows serde_json's map feature,
/// which the whole-workspace test build may switch to insertion order.
fn assert_route_bind_golden(
    name: &str,
    bind: &ModuleControlRequest,
    peer: &RouteBindPeer,
) -> Value {
    let encoded = encode_route_bind(bind, peer).unwrap();
    let actual: Value = serde_json::from_slice(&encoded).unwrap();
    let path = golden_path(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
        )
        .unwrap();
    }
    let expected: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        actual, expected,
        "golden JSON drift for {name}; rerun with UPDATE_GOLDEN=1 only after reviewing the wire change"
    );

    // A target decodes the same body as the exhaustive bind and as the extra
    // peer view. The federated facts themselves are in the bind's ScopeStamp.
    let decoded_bind: ModuleControlRequest = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(&decoded_bind, bind);
    let decoded_peer: RouteBindPeer = serde_json::from_value(expected).unwrap();
    assert_eq!(&decoded_peer, peer);
    assert_eq!(
        encode_route_bind(&decoded_bind, &decoded_peer).unwrap(),
        encoded
    );
    actual
}

#[test]
fn observed_peer_shapes_match_golden_json_and_round_trip() {
    let tcp = ObservedPeer::unobserved();
    assert_eq!(
        serde_json::to_string(&tcp).unwrap(),
        r#"{"status":"unobserved"}"#
    );
    for (name, peer) in [
        ("observed_peer_unobserved", tcp),
        (
            "observed_peer_uid_with_exe",
            ObservedPeer::observed_uid(1000).with_exe(Some("/usr/bin/alfonso".to_string())),
        ),
        (
            "observed_peer_uid_without_exe",
            ObservedPeer::observed_uid(1000),
        ),
        (
            "observed_peer_uid_with_signing_id",
            ObservedPeer::observed_uid(501)
                .with_exe(Some(
                    "/Applications/Alfonso.app/Contents/MacOS/Alfonso".to_string(),
                ))
                .with_signing_id(Some("io.cortexkit.alfonso.desktop".to_string())),
        ),
        (
            "observed_peer_sid_with_exe",
            ObservedPeer::observed_sid("S-1-5-21-1004336348-1177238915-682003330-1001")
                .with_exe(Some(r"C:\Program Files\Alfonso\Alfonso.exe".to_string())),
        ),
    ] {
        assert_golden(name, &peer);
    }
    assert_golden("operator_app", &OperatorApp::new("alfonso-desktop", 4242));

    // A status from a newer daemon keeps its spelling and is not `observed`.
    let newer: ObservedPeer =
        serde_json::from_value(serde_json::json!({"status": "attested", "uid": 7})).unwrap();
    assert_eq!(
        newer.status,
        ObservedPeerStatus::Unknown("attested".to_string())
    );
    assert_eq!(
        serde_json::to_value(&newer).unwrap(),
        serde_json::json!({"status": "attested", "uid": 7})
    );
    assert_eq!(OBSERVED_PEER_CAPABILITY, "observed-peer/v1");
    assert_eq!(OPERATOR_APP_CAPABILITY, "operator-app/v1");
}

/// `operator.confirm` with each kind (absent, `operation`, `enrollment`, and
/// one this crate does not know), each with and without `operation`.
#[test]
fn operator_confirm_kinds_match_golden_json_and_round_trip() {
    for (kind_name, kind) in [
        ("absent", None),
        ("operation", Some(OperatorConfirmKind::Operation)),
        ("enrollment", Some(OperatorConfirmKind::Enrollment)),
        (
            "unknown",
            Some(OperatorConfirmKind::Unknown("delegation".to_string())),
        ),
    ] {
        for operation in [None, Some("records.delete".to_string())] {
            let suffix = if operation.is_some() {
                "with_operation"
            } else {
                "without_operation"
            };
            let request = OperatorConfirmRequest::new("Delete 3 records", 7, 42)
                .with_kind(kind.clone())
                .with_operation(operation);
            assert_golden(
                &format!("operator_confirm_request_kind_{kind_name}_{suffix}"),
                &request,
            );
        }
    }
    // Absent kind and operation keep the bytes older modules send.
    assert_eq!(
        serde_json::to_string(&OperatorConfirmRequest::new("Delete 3 records", 7, 42)).unwrap(),
        r#"{"op":"operator.confirm","summary":"Delete 3 records","route_channel":7,"route_epoch":42}"#
    );
}

#[test]
fn bind_identity_build_class_matches_golden_json_and_older_readers_drop_it() {
    let mut identity = bind_identity();
    identity.build_class = Some(BUILD_CLASS_PRODUCTION.to_string());
    assert_golden("bind_identity_with_build_class", &identity);
    // Absent keeps the existing identity bytes.
    assert!(serde_json::to_value(bind_identity())
        .unwrap()
        .get("build_class")
        .is_none());

    // A reader predating build_class still ignores it on a legacy-shaped
    // identity. Protocol 0.34 itself is breaking: these readers require the
    // project root supplied by the daemon's transitional projection.
    #[derive(Deserialize, Debug, PartialEq)]
    struct OlderBindIdentity {
        project_root: PathBuf,
        harness: String,
        session: String,
        #[serde(default)]
        project_id: Option<String>,
    }
    let mut wire: Value = serde_json::from_str(
        &fs::read_to_string(golden_path("bind_identity_with_build_class")).unwrap(),
    )
    .unwrap();
    assert_eq!(wire["build_class"], "production");
    wire["project_root"] = serde_json::json!("/tmp/subc/project");
    let older: OlderBindIdentity = serde_json::from_value(wire).unwrap();
    assert_eq!(older.harness, "opencode");

    // Any other value still decodes; the daemon treats it as absent.
    let mut other = bind_identity();
    other.build_class = Some("development".to_string());
    let decoded: BindIdentity =
        serde_json::from_value(serde_json::to_value(&other).unwrap()).unwrap();
    assert_eq!(decoded.build_class.as_deref(), Some("development"));
}

#[test]
fn manifest_confirm_operations_match_golden_json() {
    let mut manifest = management_surface_manifest(None);
    manifest.confirm_operations = Some(vec!["records.list".to_string()]);
    assert!(manifest.validate_confirm_operations().is_ok());
    assert_golden(
        "management_surface_manifest_with_confirm_operations",
        &manifest,
    );
    // Absent: the existing vector carries no key.
    let absent: Value = serde_json::from_str(
        &fs::read_to_string(golden_path(
            "management_surface_manifest_without_description",
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(absent.get("confirm_operations").is_none());
}

fn scope_head_record() -> ScopeRecord {
    ScopeRecord::new("head-1", 3, ScopeKind::Head)
        .with_child_owners(vec![Principal::Reserved {
            module_id: "magic-context".to_string(),
        }])
        .with_carriers(vec![
            ScopeCarrier::new(Principal::Reserved {
                module_id: "broca".to_string(),
            }),
            ScopeCarrier::new(Principal::Reserved {
                module_id: "aft".to_string(),
            })
            .with_targets(Some(vec![
                "plexus".to_string(),
                "prefrontal-core".to_string(),
            ])),
        ])
        .with_attributes(
            ScopeAttributes::new()
                .with_agent_id(Some("agent-7".to_string()))
                .with_delegates(true),
        )
}

fn scope_worker_record() -> ScopeRecord {
    ScopeRecord::new("worker-1", 1, ScopeKind::Worker).with_parent(Some(ScopeParent::new(
        principal_reserved(),
        "head-1",
        3,
    )))
}

#[test]
fn scope_apply_request_and_response_match_golden_json_and_round_trip() {
    assert_golden(
        "module_control_request_from_module_scope_apply",
        &ModuleControlRequestFromModule::ScopeApply {
            generation: 8,
            upsert: vec![ScopeRecord::new("run-1", 1, ScopeKind::Ephemeral)
                .with_expires_at_ms(Some(1_725_000_030_000))
                .with_carriers(vec![ScopeCarrier::new(Principal::Direct)])
                .with_attributes(
                    ScopeAttributes::new()
                        .with_agent_id(Some("agent-7".to_string()))
                        .with_run_id(Some("run:7/step-2".to_string())),
                )],
            end: vec![ScopeEnd::new("worker-1", 1), ScopeEnd::new("worker-0", 9)],
        },
    );
    assert_golden(
        "module_control_response_to_module_scope_apply",
        &ModuleControlResponseToModule::ScopeApply {
            generation: 8,
            results: vec![ScopeRecordResult {
                scope_ref: "run-1".to_string(),
                scope_epoch: 1,
                outcome: ScopeRecordOutcome::Created,
                code: None,
                message: None,
                version: Some(1),
                parent_state: None,
            }],
            end_results: vec![
                ScopeEndResult::new("worker-1", 1, ScopeEndOutcome::Ended),
                ScopeEndResult::new("worker-0", 9, ScopeEndOutcome::NotLive),
            ],
            ended: vec![ScopeEnded {
                scope_ref: "worker-1".to_string(),
                scope_epoch: 1,
            }],
        },
    );
}

#[test]
fn legacy_scope_sync_golden_decodes_without_expiry_or_run_id() {
    let body =
        fs::read_to_string(golden_path("module_control_request_from_module_scope_sync")).unwrap();
    assert!(!body.contains("expires_at_ms"));
    assert!(!body.contains("run_id"));
    let decoded: ModuleControlRequestFromModule = serde_json::from_str(&body).unwrap();
    assert_eq!(
        decoded,
        ModuleControlRequestFromModule::ScopeSync {
            generation: 7,
            scopes: vec![scope_head_record(), scope_worker_record()],
        }
    );
    let ModuleControlRequestFromModule::ScopeSync { scopes, .. } = decoded else {
        panic!("expected scope.sync");
    };
    for record in scopes {
        assert_eq!(record.expires_at_ms, None);
        assert_eq!(record.attributes.run_id, None);
    }
}

/// A scope record field this version does not know may be one that narrows
/// what the scope grants, so dropping it silently would widen the grant. The
/// record types refuse unknown fields instead, at every level an owner writes.
#[test]
fn scope_records_refuse_unknown_fields_at_every_level() {
    let base = serde_json::to_value(scope_head_record()).unwrap();
    for (label, mutate) in [
        (
            "record",
            Box::new(|v: &mut Value| v["hook_order"] = 1.into()) as Box<dyn Fn(&mut Value)>,
        ),
        (
            "attributes",
            Box::new(|v: &mut Value| v["attributes"]["role"] = "x".into()),
        ),
        (
            "carrier",
            Box::new(|v: &mut Value| v["carriers"][0]["scope"] = "x".into()),
        ),
        (
            "carrier principal",
            Box::new(|v: &mut Value| {
                v["carriers"][0]["principal"]["targets"] = serde_json::json!(["only-this"])
            }),
        ),
        (
            "child owner",
            Box::new(|v: &mut Value| v["child_owners"][0]["extra"] = true.into()),
        ),
        (
            "parent owner",
            Box::new(|v: &mut Value| {
                v["parent"] = serde_json::json!({
                    "owner": {"kind": "direct", "extra": true}, "ref": "p", "scope_epoch": 1
                })
            }),
        ),
        (
            "parent",
            Box::new(|v: &mut Value| {
                v["parent"] = serde_json::json!({
                    "owner": {"kind": "direct"}, "ref": "p", "scope_epoch": 1, "extra": true
                })
            }),
        ),
    ] {
        let mut value = base.clone();
        mutate(&mut value);
        let error = serde_json::from_value::<ScopeRecord>(value)
            .expect_err(&format!("an unknown {label} field must refuse the record"));
        assert!(
            error.to_string().contains("unknown field"),
            "{label}: {error}"
        );
    }
    // Control: the unmutated record decodes, so the refusals above are about the
    // added field and not a record that never decoded.
    assert_eq!(
        serde_json::from_value::<ScopeRecord>(base).unwrap(),
        scope_head_record()
    );
}

#[test]
fn scope_selector_refuses_unknown_principal_fields() {
    for kind in ["reserved", "direct", "unverified"] {
        let mut owner = serde_json::json!({"kind": kind});
        if kind == "reserved" {
            owner["module_id"] = "aft".into();
        }
        let mut selector = serde_json::json!({"owner": owner, "ref": "head", "scope_epoch": 1});
        assert!(
            serde_json::from_value::<subc_protocol::scope::ScopeSelector>(selector.clone()).is_ok()
        );
        selector["owner"]["extra"] = true.into();
        let error =
            serde_json::from_value::<subc_protocol::scope::ScopeSelector>(selector).unwrap_err();
        assert!(
            error.to_string().contains("unknown field"),
            "{kind}: {error}"
        );
    }
}

#[test]
fn principal_outside_scope_records_remains_forward_compatible() {
    assert_eq!(
        serde_json::from_value::<Principal>(serde_json::json!({
            "kind": "reserved", "module_id": "aft", "future_fact": true
        }))
        .unwrap(),
        Principal::Reserved {
            module_id: "aft".into()
        }
    );
}

#[test]
fn bind_identity_golden_has_no_project_fields() {
    let value: Value = serde_json::from_str(
        &fs::read_to_string(golden_path("bind_identity")).expect("golden identity is readable"),
    )
    .expect("golden identity is JSON");
    assert!(value.get("project_id").is_none());
    assert!(value.get("project_root").is_none());

    let identity: BindIdentity =
        serde_json::from_value(value).expect("project-free identity decodes");
    assert_eq!(identity, bind_identity());
}

#[test]
fn manifest_without_provenance_preserves_the_existing_hello_wire_shape() {
    let encoded = serde_json::to_value(module_hello_body()).expect("HELLO serializes");

    assert!(encoded["manifest"].get("provenance").is_none());
    assert_eq!(
        encoded,
        serde_json::from_str::<Value>(
            &fs::read_to_string(golden_path("module_hello_body")).expect("existing HELLO golden"),
        )
        .expect("existing HELLO golden is JSON"),
        "an absent provenance declaration must preserve the existing HELLO bytes"
    );
}

#[test]
fn manifest_readiness_defaults_to_ready_and_none_omits_wire_key() {
    let without_ready: ModuleHelloBody =
        serde_json::from_value(read_manifest_vector("module_hello_body"))
            .expect("legacy HELLO fixture decodes");
    assert!(without_ready.manifest.ready.unwrap_or(true));

    let declared_not_ready: ModuleHelloBody =
        serde_json::from_value(read_manifest_vector("module_hello_body_with_provenance"))
            .expect("readiness HELLO fixture decodes");
    assert_eq!(declared_not_ready.manifest.ready, Some(false));

    let manifest = ModuleManifest::builder("ready-omission", "1.0.0").build();
    let encoded = serde_json::to_value(&manifest).expect("manifest serializes");
    assert!(encoded.get("ready").is_none());
    let decoded: ModuleManifest =
        serde_json::from_value(encoded).expect("wire manifest round-trips");
    assert_eq!(decoded.ready, None);
    assert!(decoded.ready.unwrap_or(true));
}

#[test]
fn self_signal_declaration_vectors_round_trip_and_refuse_missing_axes() {
    let with_signals_bytes = fs::read(golden_path("module_manifest_with_self_signals"))
        .expect("self-signal manifest vector is readable");
    let with_signals: Value =
        serde_json::from_slice(&with_signals_bytes).expect("self-signal manifest vector is JSON");
    let manifest: ModuleManifest =
        serde_json::from_value(with_signals.clone()).expect("self-signal manifest deserializes");
    let signals = manifest
        .self_signals
        .as_ref()
        .expect("present self_signals remain present");
    assert_eq!(signals.len(), 3);
    assert_eq!(signals[0].effect, SelfSignalEffect::Observe);
    assert_eq!(signals[1].effect, SelfSignalEffect::Mutate);
    assert_eq!(signals[2].kind, SelfSignalKind::Busy);
    assert_eq!(
        signals[2].anchored_to,
        SignalAnchor::HealthGauges {
            gauges: vec!["runs_in_flight".to_string(), "opening".to_string()]
        }
    );
    assert_eq!(
        serde_json::to_vec(&manifest).expect("self-signal manifest serializes"),
        with_signals_bytes,
        "the declaration vector must round-trip byte-for-byte"
    );

    let without_signals = read_manifest_vector("module_manifest_without_self_signals");
    let manifest: ModuleManifest = serde_json::from_value(without_signals.clone())
        .expect("legacy manifest without self_signals deserializes");
    assert!(manifest.self_signals.is_none());
    let reserialized = serde_json::to_value(manifest).expect("legacy manifest serializes");
    assert!(
        reserialized.get("self_signals").is_none(),
        "an absent self_signals block must remain absent"
    );
    assert_eq!(reserialized, without_signals);

    for (name, field) in [
        ("module_manifest_self_signal_missing_effect", "effect"),
        (
            "module_manifest_self_signal_missing_anchored_to",
            "anchored_to",
        ),
    ] {
        let error = serde_json::from_value::<ModuleManifest>(read_manifest_vector(name))
            .expect_err("missing self-signal analysis axis must refuse the manifest");
        assert!(
            error.to_string().contains(field),
            "{name} refusal must name {field}: {error}"
        );
    }

    let unknown_kind = read_manifest_vector("module_manifest_self_signal_unknown_kind");
    let manifest: ModuleManifest = serde_json::from_value(unknown_kind.clone())
        .expect("unknown self-signal kind remains skew-tolerant");
    let signals = manifest
        .self_signals
        .as_ref()
        .expect("unknown kind declaration remains present");
    assert_eq!(signals[0].effect, SelfSignalEffect::Observe);
    assert_eq!(
        signals[0].kind,
        SelfSignalKind::Other("provider_pulse".to_string())
    );
    assert_eq!(
        serde_json::to_value(manifest).expect("unknown kind reserializes"),
        unknown_kind,
        "an unknown kind must survive re-serialization unchanged"
    );
}

#[test]
fn manifest_provenance_round_trips_all_facts_through_the_real_manifest_deserializer() {
    let hello = module_hello_body_with_provenance();
    let encoded = serde_json::to_value(&hello).expect("HELLO serializes");

    assert_eq!(
        encoded["manifest"]["provenance"],
        serde_json::json!({
            "build_git_sha": "0123456789abcdef0123456789abcdef01234567-dirty",
            "build_lock_digest": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
            "wire_crate_version": "0.13.0",
            "store_schema_version": "42"
        })
    );
    let decoded: ModuleHelloBody = serde_json::from_value(encoded).expect("HELLO deserializes");
    assert_eq!(decoded, hello);
}

#[test]
fn manifest_provenance_omits_each_unavailable_fact_independently() {
    for field in [
        "build_git_sha",
        "build_lock_digest",
        "wire_crate_version",
        "store_schema_version",
    ] {
        let mut provenance = ManifestProvenance::new()
            .with_build_git_sha(Some("commit".to_string()))
            .with_build_lock_digest(Some("lock".to_string()))
            .with_wire_crate_version(Some("wire".to_string()))
            .with_store_schema_version(Some("schema".to_string()));
        match field {
            "build_git_sha" => provenance.build_git_sha = None,
            "build_lock_digest" => provenance.build_lock_digest = None,
            "wire_crate_version" => provenance.wire_crate_version = None,
            "store_schema_version" => provenance.store_schema_version = None,
            _ => unreachable!("fixed provenance field list"),
        }

        let encoded = serde_json::to_value(&provenance).expect("provenance serializes");
        assert!(
            encoded.get(field).is_none(),
            "{field} must be omitted when unavailable"
        );
        let decoded: ManifestProvenance =
            serde_json::from_value(encoded).expect("partial provenance deserializes");
        assert_eq!(decoded, provenance);
    }
}

#[test]
fn manifest_provenance_rejects_non_printable_and_overlong_values() {
    for field in [
        "build_git_sha",
        "build_lock_digest",
        "wire_crate_version",
        "store_schema_version",
    ] {
        let mut encoded =
            serde_json::to_value(module_hello_body_with_provenance()).expect("HELLO serializes");
        encoded["manifest"]["provenance"][field] = Value::String("\u{1b}[2J".to_string());
        let error = serde_json::from_value::<ModuleHelloBody>(encoded)
            .expect_err("non-printable provenance must refuse the manifest");
        assert!(error.to_string().contains(field), "error: {error}");

        let mut encoded =
            serde_json::to_value(module_hello_body_with_provenance()).expect("HELLO serializes");
        encoded["manifest"]["provenance"][field] = Value::String("x".repeat(129));
        let error = serde_json::from_value::<ModuleHelloBody>(encoded)
            .expect_err("overlong provenance must refuse the manifest");
        assert!(error.to_string().contains(field), "error: {error}");
    }
}

#[test]
fn manifest_provenance_rejects_empty_values_for_every_field() {
    for field in [
        "build_git_sha",
        "build_lock_digest",
        "wire_crate_version",
        "store_schema_version",
    ] {
        let mut encoded =
            serde_json::to_value(module_hello_body_with_provenance()).expect("HELLO serializes");
        encoded["manifest"]["provenance"][field] = Value::String(String::new());
        let error = serde_json::from_value::<ModuleHelloBody>(encoded)
            .expect_err("empty provenance must refuse the manifest");
        assert!(error.to_string().contains(field), "error: {error}");
        assert!(
            error.to_string().contains("must not be empty"),
            "error: {error}"
        );
    }
}

#[test]
fn deployed_management_surface_manifest_without_concurrency_defaults_to_module_managed() {
    let fixture = fs::read_to_string(golden_path(
        "management_surface_manifest_without_concurrency",
    ))
    .unwrap();
    let raw: Value = serde_json::from_str(&fixture).unwrap();
    assert!(raw["provides"][0].get("concurrency").is_none());

    let manifest: ModuleManifest = serde_json::from_value(raw).unwrap();
    let ProviderRole::ManagementSurface { concurrency, .. } = &manifest.provides[0] else {
        panic!("compatibility fixture must contain a management surface");
    };
    assert_eq!(*concurrency, Concurrency::ModuleManaged);

    let reserialized = serde_json::to_value(manifest).unwrap();
    assert_eq!(
        reserialized["provides"][0]["concurrency"],
        Value::String("module_managed".to_string())
    );
}

/// The wire constants are transcribed into all three client languages, and only
/// the byte-encoded ones were protected by anything.
///
/// PROTOCOL_VERSION, HEADER_LEN and FROZEN_PREFIX_LEN all APPEAR IN ENCODED
/// BYTES, so a value drifting in one language changes that language's output and
/// the committed frame vectors catch it. MAX_FRAME_BODY_LEN and
/// MAX_DELIVERED_FRAME_LEN (the daemon's module-to-client frame limit) are
/// THRESHOLDS: they appear in no byte of any frame, so no byte-parity fixture
/// can observe them.
///
/// What each language had instead was a test importing its OWN constant and
/// asserting against itself -- true by construction in every language
/// independently, and therefore silent if one of them changed. Rust referenced
/// MAX_FRAME_BODY_LEN in no test at all. A cap that drifted low would refuse frames a
/// peer considers legal; one that drifted high would accept an allocation the
/// daemon refuses, and both surface as a live wire failure rather than a build
/// one.
///
/// Publishing the values as a fixture gives the other languages something to
/// compare against that is not themselves.
#[test]
fn protocol_constants_are_published_for_cross_language_comparison() {
    let actual = serde_json::json!({
        "protocol_version": subc_protocol::PROTOCOL_VERSION,
        "min_supported_version": subc_protocol::MIN_SUPPORTED_VERSION,
        "header_len": subc_protocol::HEADER_LEN,
        "frozen_prefix_len": subc_protocol::FROZEN_PREFIX_LEN,
        "max_frame_body_len": subc_protocol::MAX_FRAME_BODY_LEN,
        "max_delivered_frame_len": subc_protocol::MAX_DELIVERED_FRAME_LEN,
        "subscription_flag": FLAG_SUBSCRIPTION,
    });
    let path = golden_path("protocol_constants");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
        )
        .unwrap();
    }
    let expected: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        actual, expected,
        "protocol constant drift; every client transcribes these, so changing one \
         here means changing it in the TypeScript and Swift clients in the same commit"
    );
}

#[test]
fn contract_fixtures_are_valid_json() {
    for fixture in ["budgets", "decision_tables"] {
        let path = golden_path(fixture);
        assert!(
            path.exists(),
            "fixture {fixture}.json missing at {}",
            path.display()
        );
        let _: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|err| panic!("fixture {fixture}.json is not valid JSON: {err}"));
    }
}

/// The exported predicate is held to the decision table row by row, in both
/// directions: every code the table calls retryable must answer true, every
/// terminal code false, and a code the table does not list must be terminal.
/// The table is the record the daemon and every SDK are tested against, so
/// the executable predicate cannot drift from it without this going red.
#[test]
fn route_open_retry_predicate_matches_the_decision_table() {
    let table: Value =
        serde_json::from_str(&fs::read_to_string(golden_path("decision_tables")).unwrap()).unwrap();
    let rows = table["route_open_retryable"]
        .as_object()
        .expect("route_open_retryable is an object");
    assert!(rows.len() >= 10, "table too small to be the real one");
    let mut retryable_seen = 0;
    for (code, verdict) in rows {
        let expected = match verdict.as_str().unwrap() {
            "retryable" => true,
            "terminal" => false,
            other => panic!("unknown verdict {other} for {code}"),
        };
        retryable_seen += usize::from(expected);
        assert_eq!(
            subc_protocol::error_codes::is_retryable_route_open(code),
            expected,
            "{code}: table says {verdict}"
        );
    }
    assert!(
        retryable_seen >= 4,
        "no retryable rows would make this vacuous"
    );
    assert!(!subc_protocol::error_codes::is_retryable_route_open(
        "a_code_nobody_declared"
    ));
}

/// A module stopped for an update (`supervisor.stop_for_update`) is refused
/// with `expected_back: true` and `reason: "updating"`, which callers must
/// wait out; once its window ends the same refusal says `expected_back: false`
/// and is final.
#[test]
fn route_open_refusal_for_a_module_stopped_for_update_is_retryable() {
    let updating: subc_protocol::ErrorBody = serde_json::from_str(
        r#"{"code":"target_unavailable","message":"module_id 'sample-reader' is not active","detail":{"expected_back":true,"reason":"updating","state":"disabled","until_ms":1800000600000}}"#,
    )
    .unwrap();
    assert!(error_codes::is_retryable_route_open_refusal(&updating));
    let gone: subc_protocol::ErrorBody = serde_json::from_str(
        r#"{"code":"target_unavailable","message":"module_id 'sample-reader' is not active","detail":{"expected_back":false,"state":"disabled"}}"#,
    )
    .unwrap();
    assert!(!error_codes::is_retryable_route_open_refusal(&gone));
}

#[test]
fn target_agent_run_unsupported_is_terminal_in_the_shared_retry_predicate() {
    assert_eq!(
        error_codes::TARGET_AGENT_RUN_UNSUPPORTED,
        "target_agent_run_unsupported"
    );
    assert!(!error_codes::is_retryable_route_open(
        "target_agent_run_unsupported"
    ));
}

#[test]
fn established_route_dead_predicate_matches_the_decision_table() {
    let table: Value =
        serde_json::from_str(&fs::read_to_string(golden_path("decision_tables")).unwrap()).unwrap();
    let route_death = &table["established_route_dead"];
    assert_eq!(route_death["daemon_origin"], "recorded_not_enforced");
    assert_eq!(
        route_death["phase_2_order"],
        "all_compatible_daemons_landed_and_deployed_before_origin_enforced"
    );
    let rows = route_death["rows"].as_array().expect("route death rows");
    assert!(rows.len() >= 14);
    for row in rows {
        let origin = row["daemon_origin"].as_bool().expect("origin bit");
        let flags = if origin {
            subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false)
                .with_daemon_origin()
        } else {
            subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false)
        };
        let code = row["code"].as_str().expect("code");
        assert_eq!(
            error_codes::is_established_route_dead(flags, code),
            row["route_dead"].as_bool().expect("route dead verdict"),
            "code={code} daemon_origin={origin}"
        );
    }
}

#[test]
fn route_busy_retry_predicate_matches_the_decision_table() {
    let table: Value =
        serde_json::from_str(&fs::read_to_string(golden_path("decision_tables")).unwrap()).unwrap();
    let rows = table["route_busy_retryable"].as_array().unwrap();
    assert_eq!(rows.len(), 12, "three codes, both origin bits and opt-ins");
    for row in rows {
        let mut flags = subc_protocol::Flags::new(false, subc_protocol::Priority::Passive, false);
        if row["daemon_origin"].as_bool().unwrap() {
            flags = flags.with_daemon_origin();
        }
        assert_eq!(
            error_codes::is_route_busy_retryable(
                flags,
                row["code"].as_str().unwrap(),
                row["route_opted_in"].as_bool().unwrap(),
            ),
            row["retryable"].as_bool().unwrap(),
            "{row}"
        );
    }
}

#[test]
fn route_busy_detail_round_trips_and_omits_absent_watch_window() {
    let detail = subc_protocol::RouteBusyDetail {
        reason: "no_credit".into(),
        request_in_flight: 32,
        watch_in_flight: 24,
        request_window: 32,
        watch_window: Some(24),
    };
    let value = serde_json::to_value(&detail).unwrap();
    assert_eq!(
        value,
        serde_json::json!({
            "reason": "no_credit", "request_in_flight": 32,
            "watch_in_flight": 24, "request_window": 32, "watch_window": 24
        })
    );
    assert_eq!(
        serde_json::from_value::<subc_protocol::RouteBusyDetail>(value).unwrap(),
        detail
    );
    let without_watch = subc_protocol::RouteBusyDetail {
        watch_window: None,
        ..detail
    };
    assert!(serde_json::to_value(without_watch)
        .unwrap()
        .get("watch_window")
        .is_none());
}

fn assert_golden<T>(name: &str, value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let actual = serde_json::to_value(value).unwrap();
    let path = golden_path(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&actual).unwrap()),
        )
        .unwrap();
    }

    let expected: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        actual, expected,
        "golden JSON drift for {name}; rerun with UPDATE_GOLDEN=1 only after updating the TS mirror"
    );
    let decoded: T = serde_json::from_value(expected).unwrap();
    assert_eq!(
        &decoded, value,
        "golden JSON no longer decodes to canonical Rust {name}"
    );
}

#[test]
fn manifest_hooks_match_golden_json_and_round_trip() {
    use subc_protocol::hooks::{HookEntry, ModuleHooks, PHASE_VALIDATE, UNAVAILABLE_PASS};
    let hooks = ModuleHooks::new(vec![
        HookEntry::pre_user(&["replace"])
            .and_then(|entry| entry.with_on_unavailable(UNAVAILABLE_PASS))
            .unwrap(),
        HookEntry::post_tool_reading_structured(&["replace", "replace_structured"])
            .and_then(|entry| entry.with_tools(&["bash"]))
            .unwrap(),
        HookEntry::pre_tool(PHASE_VALIDATE)
            .and_then(|entry| entry.with_tools(&["bash", "write"]))
            .unwrap(),
    ])
    .unwrap();
    assert_golden(
        "module_manifest_with_hooks",
        &ModuleManifest::builder("chat-notes", "1.0.0")
            .hooks(Some(hooks))
            .build(),
    );
}

fn read_manifest_vector(name: &str) -> Value {
    serde_json::from_str(
        &fs::read_to_string(golden_path(name)).expect("self-signal vector is readable"),
    )
    .expect("self-signal vector is JSON")
}

#[test]
fn hello_ack_machine_id_vectors_hold_a_valid_id_or_no_field() {
    let with_id: Value = serde_json::from_str(
        &fs::read_to_string(golden_path("module_hello_ack_body_with_machine_id")).unwrap(),
    )
    .unwrap();
    let id = with_id["machine_id"]
        .as_str()
        .expect("the with-id vector carries machine_id as a string");
    subc_protocol::MachineId::parse(id).expect("the vector's machine_id is well formed");

    // The older-daemon vector must omit the key, not carry null: a module reads
    // absence as "daemon predates the machine id".
    let without_id: Value =
        serde_json::from_str(&fs::read_to_string(golden_path("module_hello_ack_body")).unwrap())
            .unwrap();
    assert!(without_id.get("machine_id").is_none());
    let decoded: ModuleHelloAckBody = serde_json::from_value(without_id).unwrap();
    assert_eq!(decoded.machine_id, None);
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(format!("{name}.json"))
}

fn bind_identity() -> BindIdentity {
    BindIdentity::new("opencode".to_string(), "session-0001".to_string())
}

fn error_body() -> ErrorBody {
    // Deliberately detail-less: this golden pins that the absent field
    // serializes to NOTHING, keeping detail-less bodies byte-identical to the
    // pre-detail wire every deployed reader parses.
    ErrorBody {
        code: "config_divergence".to_string(),
        message: "active config differs".to_string(),
        detail: None,
    }
}

fn error_body_with_detail() -> ErrorBody {
    ErrorBody::new("spawn_failed", "child could not start").with_detail(serde_json::json!({
        "cause": "credential_resolution",
        "retry_after_ms": 60000,
    }))
}

fn error_body_module_removed() -> ErrorBody {
    ErrorBody::new(
        error_codes::MODULE_REMOVED,
        "module_id 'vault' was removed 1200 ms ago",
    )
}

fn error_body_capability_forbidden() -> ErrorBody {
    ErrorBody::new(
        "capability_forbidden",
        "module_id 'runner' must never reach capability 'credentials-provider/v1' provided by 'vault'",
    )
}

fn relayed_tool_call(with_origin: bool) -> subc_protocol::tool_call::ToolCallRequest {
    subc_protocol::tool_call::ToolCallRequest {
        name: "edit".to_string(),
        arguments: serde_json::json!({ "path": "a.rs" }),
        tool_call_id: None,
        progress_token: None,
        call_key: Some("pf:relay/991".to_string()),
        schema_pin: None,
        preset: None,
        origin: with_origin.then(|| {
            subc_protocol::tool_call::CallOrigin::new(
                Principal::Reserved {
                    module_id: "broca".to_string(),
                },
                "broca:run-7/call-3",
            )
        }),
        output_refs: None,
    }
}

fn principal_reserved() -> Principal {
    Principal::Reserved {
        module_id: "subc-mcp".to_string(),
    }
}

fn module_hello_body() -> ModuleHelloBody {
    ModuleHelloBody {
        module_capabilities: None,
        resume_token: None,
        manifest: module_manifest("aft-tools"),
        protocol_ver: PROTOCOL_VERSION,
        control_ops: Some(vec!["route.bind".to_string(), "route.status".to_string()]),
        // None + skip_serializing_if keeps the golden bytes byte-identical: an absent
        // launch_nonce serializes to no field, so existing modules and AFT are
        // unaffected by the added field.
        launch_nonce: None,
    }
}

fn module_hello_body_with_provenance() -> ModuleHelloBody {
    let mut hello = module_hello_body();
    hello.manifest.ready = Some(false);
    hello.manifest.provenance = Some(
        ManifestProvenance::new()
            .with_build_git_sha(Some(
                "0123456789abcdef0123456789abcdef01234567-dirty".to_string(),
            ))
            .with_build_lock_digest(Some(
                "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789".to_string(),
            ))
            .with_wire_crate_version(Some("0.13.0".to_string()))
            .with_store_schema_version(Some("42".to_string())),
    );
    hello
}

fn module_hello_ack_body() -> ModuleHelloAckBody {
    ModuleHelloAckBody {
        resume_token: None,
        negotiated_ver: PROTOCOL_VERSION,
        subc_ops: vec![
            "server.describe".to_string(),
            "catalog.list".to_string(),
            "route.open".to_string(),
            "route.poll".to_string(),
            "catalog.update".to_string(),
        ],
        subc_capabilities: vec!["manifest_registration_v1".to_string()],
        storage: None,
        machine_id: None,
    }
}

fn module_control_request(
    consumer_capabilities: Option<Vec<String>>,
    admission_facts: Option<Value>,
) -> ModuleControlRequest {
    ModuleControlRequest::RouteBind {
        route_channel: 42,
        epoch: 7,
        target: RouteTarget::ToolProvider {
            module_id: "aft-tools".to_string(),
        },
        identity: bind_identity(),
        principal: Some(Principal::Direct),
        consumer_capabilities,
        role_versions: None,
        admission_facts,
        scope: None,
        call_mode: None,
    }
}

/// A bind for a consumer that declared role versions, or the same bind
/// without them. The pair pins that the member travels as a plain object of
/// strings when present and is absent, not null, otherwise.
fn module_control_request_role_versions(with_role_versions: bool) -> ModuleControlRequest {
    let ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        target,
        identity,
        principal,
        ..
    } = module_control_request(None, None)
    else {
        unreachable!("the helper builds a route.bind");
    };
    ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        target,
        identity,
        principal,
        consumer_capabilities: Some(vec!["elicitation".to_string()]),
        role_versions: with_role_versions.then(|| {
            [("tool-provider".to_string(), "v1".to_string())]
                .into_iter()
                .collect()
        }),
        admission_facts: None,
        scope: None,
        call_mode: None,
    }
}

/// A bind stamped with a scope: the shape a provider receives for a route
/// opened under one. The TypeScript provider decodes this vector to prove a
/// module built before scopes accepts it.
fn module_control_request_with_scope() -> ModuleControlRequest {
    let ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        target,
        identity,
        consumer_capabilities,
        admission_facts,
        ..
    } = module_control_request(None, None)
    else {
        unreachable!("the helper builds a route.bind");
    };
    ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        target,
        identity,
        principal: Some(Principal::Reserved {
            module_id: "broca".to_string(),
        }),
        consumer_capabilities,
        role_versions: None,
        admission_facts,
        scope: Some(
            ScopeStamp::new(
                Principal::Reserved {
                    module_id: "prefrontal-core".to_string(),
                },
                "head-1",
                3,
                ScopeKind::Worker,
            )
            .with_parent(Some(ScopeParent::new(
                Principal::Reserved {
                    module_id: "prefrontal-core".to_string(),
                },
                "head-0",
                2,
            )))
            .with_parent_state(Some(ParentState::Linked))
            .with_attributes(
                ScopeAttributes::new()
                    .with_agent_id(Some("agent-7".to_string()))
                    .with_delegates(true),
            )
            .with_owner_authorized(true),
        ),
        call_mode: None,
    }
}

fn module_control_request_with_federated_scope(
    remote_claim: Option<RemoteClaim>,
) -> ModuleControlRequest {
    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef";
    const PAIRING_ID: &str = "pairing:phone-7";
    let callosum = || Principal::Reserved {
        module_id: "callosum".to_string(),
    };
    let federated = FederatedAttributes::new(
        FederatedPeerClass::Phone,
        FINGERPRINT.to_string(),
        PAIRING_ID.to_string(),
        "Example Phone".to_string(),
    )
    .with_remote_claim(remote_claim);
    federated.validate().unwrap();

    ModuleControlRequest::RouteBind {
        route_channel: 42,
        epoch: 7,
        target: RouteTarget::ToolProvider {
            module_id: "colliculus".to_string(),
        },
        identity: BindIdentity::new(format!("fed-phone:{FINGERPRINT}"), "phone-session-7"),
        principal: Some(callosum()),
        consumer_capabilities: None,
        role_versions: None,
        admission_facts: None,
        scope: Some(
            ScopeStamp::new(
                callosum(),
                format!("fed-call:{FINGERPRINT}:{PAIRING_ID}"),
                8,
                ScopeKind::Federated,
            )
            .with_parent(Some(ScopeParent::new(
                callosum(),
                format!("fed-base:{FINGERPRINT}:{PAIRING_ID}"),
                7,
            )))
            .with_parent_state(Some(ParentState::Linked))
            .with_attributes(ScopeAttributes::new().with_federated(Some(federated)))
            .with_owner_authorized(false),
        ),
        call_mode: None,
    }
}

fn module_manifest(module_id: &str) -> ModuleManifest {
    ModuleManifest::builder(module_id, "1.2.3")
        .trust_tier(Some(TrustTier::FirstParty))
        .bindings(Some(Bindings {
            storage: StorageBinding {
                kind: StorageKind::Sqlite,
                scope: StorageScope::Project,
                owns_schema: true,
            },
            vault_grants: Vec::new(),
            identity: IdentityBinding {
                requires: vec![IdentityScope::Project],
                optional: vec![IdentityScope::Session],
            },
        }))
        .provides(provider_roles())
        .build()
}

fn management_surface_manifest(description: Option<&str>) -> ModuleManifest {
    management_surface_builder(description).build()
}

fn management_surface_builder(
    description: Option<&str>,
) -> subc_protocol::manifest::ModuleManifestBuilder {
    ModuleManifest::builder("management-surface", "1.2.3")
        .trust_tier(Some(TrustTier::FirstParty))
        .bindings(Some(Bindings {
            storage: StorageBinding {
                kind: StorageKind::Sqlite,
                scope: StorageScope::Project,
                owns_schema: false,
            },
            vault_grants: Vec::new(),
            identity: IdentityBinding {
                requires: vec![IdentityScope::Project],
                optional: Vec::new(),
            },
        }))
        .provides(vec![ProviderRole::ManagementSurface {
            operations: vec![ManagementOperation {
                name: "records.list".to_string(),
                kind: ManagementOperationKind::Query,
                description: description.map(ToOwned::to_owned),
            }],
            config_schema: serde_json::json!({"type": "object"}),
            observability: vec![ObservabilitySurface {
                name: "records.stats".to_string(),
                kind: ObservabilityKind::Snapshot,
            }],
            identity_scope: vec![IdentityScope::Project],
            concurrency: Concurrency::ModuleManaged,
        }])
}

#[test]
fn module_name_icon_and_operation_metadata_match_golden_json_and_round_trip() {
    let titled = management_surface_builder(Some("Show your saved records."))
        .module_name(Some("Records Toolkit".into()))
        .unwrap()
        .icon("file-text")
        .unwrap()
        .operation_title("records.list", "List records")
        .unwrap()
        .operation_group(
            "records_1",
            records_group("Manage records", &["records.list"]),
        )
        .unwrap()
        .operation_requires(
            "records.list",
            vec!["media-provider/upload.begin".to_string()],
        )
        .unwrap()
        .build();
    assert_eq!(titled.operation_titles["records.list"], "List records");
    let name = "management_surface_manifest_with_operation_metadata";
    assert_golden(name, &titled);
    let mut json = serde_json::to_value(&titled).unwrap();
    json.sort_all_objects();
    let canonical = serde_json::to_string_pretty(&json).unwrap();
    assert_eq!(
        format!("{canonical}\n").as_bytes(),
        fs::read(golden_path(name)).unwrap()
    );

    let legacy: ModuleManifest = serde_json::from_str(include_str!(
        "golden/management_surface_manifest_without_description.json"
    ))
    .unwrap();
    assert!(legacy.icon.is_none());
    assert!(legacy.module_name.is_none());
    assert!(legacy.operation_titles.is_empty());
    assert!(legacy.operation_groups.is_empty());
    assert!(legacy.operation_requires.is_empty());
    let legacy = serde_json::to_value(&legacy).unwrap();
    for field in [
        "icon",
        "module_name",
        "operation_titles",
        "operation_groups",
        "operation_requires",
    ] {
        assert!(legacy.get(field).is_none());
    }
}

#[test]
fn operation_titles_builder_checks_text_and_declared_management_names() {
    let builder = management_surface_builder(None);
    let unicode_boundary = "🧩".repeat(40);
    assert!(builder
        .clone()
        .operation_title("records.list", unicode_boundary)
        .is_ok());
    for invalid in [
        "".to_string(),
        "a".repeat(41),
        " List records".into(),
        "a\nb".into(),
        "a\u{202e}b".into(),
    ] {
        assert!(
            builder
                .clone()
                .operation_title("records.list", &invalid)
                .is_err(),
            "accepted {invalid:?}"
        );
    }
    assert!(builder
        .operation_title("records.missing", "List records")
        .is_err());
}

fn records_group(title: &str, operations: &[&str]) -> subc_protocol::manifest::OperationGroup {
    subc_protocol::manifest::OperationGroup::new(
        title,
        Some("Find and organize your saved records.".to_string()),
        operations.iter().map(|name| (*name).to_string()).collect(),
    )
}

#[test]
fn operation_groups_builder_checks_id_title_and_membership() {
    let builder = management_surface_builder(None);
    let group = records_group("Manage records", &["records.list"]);
    for id in [
        "".to_string(),
        "a".repeat(41),
        "Records".into(),
        "records-list".into(),
        "récords".into(),
    ] {
        assert!(
            builder.clone().operation_group(&id, group.clone()).is_err(),
            "accepted {id:?}"
        );
    }
    for invalid in [
        "".to_string(),
        "a".repeat(41),
        " Leading space".into(),
        "a\nb".into(),
        "a\u{202e}b".into(),
    ] {
        assert!(
            builder
                .clone()
                .operation_group("records", records_group(&invalid, &["records.list"]))
                .is_err(),
            "accepted {invalid:?}"
        );
    }
    for operations in [&[][..], &["records.missing"][..]] {
        assert!(builder
            .clone()
            .operation_group("records", records_group("Manage records", operations))
            .is_err());
    }
    let id = "a".repeat(40);
    let grouped = builder.operation_group(&id, group.clone()).unwrap();
    assert!(grouped
        .clone()
        .operation_group("other_group", group.clone())
        .is_err());
    assert_eq!(
        grouped
            .operation_group(&id, group.clone())
            .unwrap()
            .build()
            .operation_groups[&id],
        group
    );
}

#[test]
fn operation_requires_builder_checks_local_and_foreign_references() {
    let mut existing = management_surface_manifest(None);
    let ProviderRole::ManagementSurface { operations, .. } = &mut existing.provides[0] else {
        panic!("expected a management surface");
    };
    operations.push(ManagementOperation {
        name: "records.open".into(),
        kind: ManagementOperationKind::Query,
        description: None,
    });
    let builder = management_surface_builder(None).provides(existing.provides);
    for (name, invalid) in [
        ("records.missing", "records.list"),
        ("records.open", "records.missing"),
        ("records.open", "records.open"),
        ("records.open", "/upload.begin"),
        ("records.open", "media-provider/"),
        ("records.open", ""),
    ] {
        assert!(
            builder
                .clone()
                .operation_requires(name, vec![invalid.into()])
                .is_err(),
            "accepted {name:?} requiring {invalid:?}"
        );
    }
    let requires = vec![
        "records.list".to_string(),
        "media-provider/upload/begin".to_string(),
    ];
    let manifest = builder
        .operation_requires("records.open", requires.clone())
        .unwrap()
        .build();
    assert_eq!(manifest.operation_requires["records.open"], requires);
}

fn provider_roles() -> Vec<ProviderRole> {
    vec![ProviderRole::ToolProvider {
        tools: vec![Tool {
            name: "memory.read".to_string(),
            description: None,
            execution_mode: ExecutionMode::Pure,
            schema: serde_json::json!({"type": "object", "required": ["id"]}),
        }],
        identity_scope: vec![IdentityScope::Project, IdentityScope::Session],
        concurrency: Concurrency::ModuleManaged,
        emits_push: true,
        sub_supervises: true,
    }]
}

/// A module built before scopes decodes `route.bind` with the enum below: the
/// 0.26 shape, field for field, with no `scope` and, as then, no
/// `deny_unknown_fields`. It must accept a bind stamped with a scope, or a
/// daemon that stamps would break every provider not yet rebuilt.
#[test]
fn a_module_built_before_scopes_accepts_a_stamped_bind() {
    #[derive(Deserialize)]
    #[serde(tag = "op")]
    #[allow(dead_code, clippy::large_enum_variant)]
    enum PreScopeModuleControlRequest {
        #[serde(rename = "route.bind")]
        RouteBind {
            route_channel: u16,
            epoch: u32,
            target: RouteTarget,
            identity: BindIdentity,
            #[serde(default)]
            principal: Option<Principal>,
            #[serde(default)]
            consumer_capabilities: Option<Vec<String>>,
            #[serde(default)]
            admission_facts: Option<Value>,
        },
        #[serde(rename = "health.check")]
        HealthCheck {},
    }
    let stamped = fs::read(golden_path("module_control_request_route_bind_with_scope")).unwrap();
    assert!(
        serde_json::from_slice::<Value>(&stamped).unwrap()["scope"].is_object(),
        "the vector carries a stamp"
    );
    let decoded: PreScopeModuleControlRequest =
        serde_json::from_slice(&stamped).expect("a pre-scope module decodes a stamped bind");
    let PreScopeModuleControlRequest::RouteBind { route_channel, .. } = decoded else {
        panic!("decoded as a route.bind");
    };
    assert_eq!(route_channel, 42);
}
#[test]
fn federated_scope_requests_match_typescript_goldens() {
    use subc_protocol::scope::{
        FederatedAttributes, FederatedPeerClass, RemoteClaim, ScopeAttributes, ScopeEnd, ScopeKind,
        ScopeRecord,
    };
    use subc_protocol::session::ModuleControlRequestFromModule;
    for (claim, sync_fixture, apply_fixture) in [
        (
            Some(
                RemoteClaim::flow("flow", 9_007_199_254_740_991, "install", "b".repeat(64))
                    .with_flow_name("Remote Flow"),
            ),
            include_str!("../../../clients/subc-client/tests/golden/scope-sync-federated.json"),
            include_str!("../../../clients/subc-client/tests/golden/scope-apply-federated.json"),
        ),
        (
            Some(RemoteClaim::agent("remote-agent").with_agent_name("Remote Agent")),
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-sync-federated-agent.json"
            ),
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-apply-federated-agent.json"
            ),
        ),
        (
            Some(
                RemoteClaim::worker("worker-owner", "c".repeat(64), Some("remote-agent".into()))
                    .with_agent_name("Delegating Agent"),
            ),
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-sync-federated-worker.json"
            ),
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-apply-federated-worker.json"
            ),
        ),
        (
            Some(RemoteClaim::run("remote-agent").with_agent_name("Remote Agent")),
            include_str!("../../../clients/subc-client/tests/golden/scope-sync-federated-run.json"),
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-apply-federated-run.json"
            ),
        ),
        (
            None,
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-sync-federated-claimless.json"
            ),
            include_str!(
                "../../../clients/subc-client/tests/golden/scope-apply-federated-claimless.json"
            ),
        ),
    ] {
        let record = ScopeRecord::new("peer", 1, ScopeKind::Federated).with_attributes(
            ScopeAttributes::new().with_federated(Some(
                FederatedAttributes::new(
                    FederatedPeerClass::Computer,
                    "a".repeat(32),
                    "pair:1".into(),
                    "Peer".into(),
                )
                .with_remote_claim(claim),
            )),
        );
        for (request, fixture) in [
            (
                ModuleControlRequestFromModule::ScopeSync {
                    generation: 7,
                    scopes: vec![record.clone()],
                },
                sync_fixture,
            ),
            (
                ModuleControlRequestFromModule::ScopeApply {
                    generation: 8,
                    upsert: vec![record],
                    end: vec![ScopeEnd::new("old", 1)],
                },
                apply_fixture,
            ),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), fixture);
            assert_eq!(
                serde_json::from_str::<ModuleControlRequestFromModule>(fixture).unwrap(),
                request
            );
        }
    }
}

#[test]
fn federated_extended_scope_requests_match_typescript_goldens() {
    use subc_protocol::scope::{
        FederatedAttributes, FederatedPeerClass, FederatedProject, RemoteClaim, RootKey,
        RootKeyKind, ScopeAttributes, ScopeEnd, ScopeKind, ScopeRecord,
    };
    use subc_protocol::session::ModuleControlRequestFromModule;
    for (name, claim) in [
        ("run", RemoteClaim::run("remote-agent").with_run_id("run-1")),
        (
            "flow",
            RemoteClaim::flow("flow", 1, "install", "b".repeat(64)).with_flow_agent("remote-agent"),
        ),
    ] {
        let mut facts = FederatedAttributes::new(
            FederatedPeerClass::App,
            "a".repeat(32),
            "pair:1".into(),
            "Peer".into(),
        )
        .with_origin_principal(Some(subc_protocol::Principal::Reserved {
            module_id: "origin-module".into(),
        }))
        .with_project(Some(FederatedProject::new(
            "project",
            RootKey::new(RootKeyKind::Remote, "owner/repo"),
        )))
        .with_remote_claim(Some(claim));
        facts.peer_box_id = Some("d".repeat(32));
        facts.validate().unwrap();
        let record = ScopeRecord::new("peer", 1, ScopeKind::Federated)
            .with_attributes(ScopeAttributes::new().with_federated(Some(facts)));
        for (op, request) in [
            (
                "sync",
                ModuleControlRequestFromModule::ScopeSync {
                    generation: 7,
                    scopes: vec![record.clone()],
                },
            ),
            (
                "apply",
                ModuleControlRequestFromModule::ScopeApply {
                    generation: 8,
                    upsert: vec![record],
                    end: vec![ScopeEnd::new("old", 1)],
                },
            ),
        ] {
            let fixture = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../clients/subc-client/tests/golden/scope-{op}-federated-extended-{name}.json"))).unwrap();
            assert_eq!(serde_json::to_string(&request).unwrap(), fixture);
            assert_eq!(
                serde_json::from_str::<ModuleControlRequestFromModule>(&fixture).unwrap(),
                request
            );
        }
    }
}
