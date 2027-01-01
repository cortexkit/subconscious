use std::{collections::BTreeMap, fmt::Debug, fs, path::PathBuf};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use subc_control::{
    AppOpenReply, AppOpenRequest, BusyGaugeReading, CatalogEntry, ChildMemoryKind,
    ChildResourceReading, ChildResourceUnavailableReason, ChildResourceUsage, ClientControlPush,
    ClientControlRequest, ClientControlResponse, ConsumerIdentity, DaemonBuildProvenance,
    DaemonObservedProcess, LaunchSpecAgreement, LaunchSpecUnavailableReason, LiveSpawn,
    ModuleDeclaredProvenance, ModuleProtocol, NotReadyReason, PendingReloadVerdict, PollKind,
    ReloadPathAgreement, ReloadPathUnavailableReason, RescanExpect, RescanModuleAction,
    RescanModuleActionKind, RouteCloseReason, RunningImageAgreement, RunningImageEvidence,
    RunningImageUnavailableReason, SpawnCursor, SpawnEvent, SpawnEventKind, SpawnSnapshot,
    StagedGeneration, StderrCaptureState, StderrTail, StderrTailEntry, SupervisorDaemonProvenance,
    SupervisorEntry, SupervisorHealthEntry, SupervisorHealthStatus, SupervisorLiveChange,
    SupervisorModuleProvenance, SupervisorObservedProcess, SupervisorRescanResult, SupervisorRoute,
    SupervisorRouteConsumer, SupervisorRouteModule, SupervisorRouteOpener,
    SupervisorRouteTransport, SupervisorStopForUpdateReply, SupervisorStopForUpdateRequest,
    APP_ENDED_AT_START, APP_NOT_INSTALLED, APP_NO_DESKTOP, APP_OPEN_DISABLED, APP_OPEN_ERROR_CODES,
    APP_OPEN_NOT_USED, APP_UNKNOWN, APP_UPDATING, APP_VERIFICATION_FAILED,
};
use subc_protocol::{
    manifest::{
        CapabilityDeclarations, CapabilityNeed, CapabilityRequirement, Concurrency, ExecutionMode,
        IdentityScope, InternalTransport, ManagementOperation, ManagementOperationKind,
        ManifestProvenance, ObservabilityKind, ObservabilitySurface, OperationDelivery,
        PipelineAppliesTo, PipelineStageKind, ProviderRole, SelfSignalDeclaration,
        SelfSignalEffect, SelfSignalKind, SignalAnchor, SignalCadence, Tool,
    },
    session::HealthStatus,
    BindIdentity, ErrorBody, RouteTarget, PROTOCOL_VERSION,
};

#[test]
fn supervisor_list_versions_round_trip_and_are_omitted_when_unknown() {
    let example: Value = serde_json::from_slice(include_bytes!(
        "../../../vectors/supervisor-reads-v1/versions.json"
    ))
    .unwrap();
    let body = &example["body"];
    let response: ClientControlResponse = serde_json::from_value(body.clone()).unwrap();
    let ClientControlResponse::SupervisorList {
        modules, daemon, ..
    } = &response
    else {
        panic!("expected a supervisor.list response");
    };
    assert_eq!(modules[0].version.as_deref(), Some("0.86.0"));
    assert_eq!(modules[1].comes_with.as_deref(), Some("core"));
    assert_eq!(modules[2].installed_version.as_deref(), Some("0.2.75"));
    assert_eq!(modules[3].version, None);
    assert_eq!(daemon.as_ref().unwrap().release.as_deref(), Some("0.25.79"));
    assert_eq!(&serde_json::to_value(response).unwrap(), body);
}

#[test]
fn module_name_icon_and_operation_metadata_match_golden_json_and_round_trip() {
    let mut entry = catalog_entry_without_operation_description();
    entry.module_id = "records-provider".to_string();
    let entry = entry
        .with_module_name(Some("Records Toolkit".into()))
        .with_icon(Some("file-text".into()))
        .with_operation_titles(BTreeMap::from([(
            "records.list".into(),
            "List records".into(),
        )]))
        .with_operation_groups(BTreeMap::from([(
            "records_1".into(),
            subc_protocol::manifest::OperationGroup::new(
                "Manage records",
                Some("Find and organize your saved records.".into()),
                vec!["records.list".into()],
            ),
        )]))
        .with_operation_requires(BTreeMap::from([(
            "records.list".into(),
            vec!["media-provider/upload.begin".into()],
        )]));
    let name = "catalog_entry_with_operation_metadata";
    assert_golden(name, &entry);
    let mut json = serde_json::to_value(&entry).unwrap();
    json.sort_all_objects();
    let canonical = serde_json::to_string_pretty(&json).unwrap();
    assert_eq!(
        format!("{canonical}\n").as_bytes(),
        fs::read(golden_path(name)).unwrap()
    );

    let legacy: CatalogEntry = serde_json::from_str(include_str!(
        "golden/catalog_entry_without_operation_description.json"
    ))
    .unwrap();
    assert!(legacy.icon.is_none());
    assert!(legacy.module_name.is_none());
    let legacy = serde_json::to_value(legacy).unwrap();
    assert!(legacy.get("icon").is_none());
    assert!(legacy.get("module_name").is_none());
}

// Drift-prevention contract: UPDATE_GOLDEN=1 rewrites the committed JSON
// when a wire-shape change is intentional and the TS mirror is updated too.
#[test]
fn control_wire_shapes_match_golden_json_and_round_trip() {
    for (name, request) in client_control_requests() {
        assert_golden(name, &request);
    }
    for (name, response) in client_control_responses() {
        assert_golden(name, &response);
    }
    for (name, push) in client_control_pushes() {
        assert_golden(name, &push);
    }
    for name in [
        "client_control_push_route_closing_legacy",
        "client_control_push_route_closed_legacy",
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(format!("{name}.json"));
        let wire: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(wire.get("channels").is_none());
        let decoded: ClientControlPush = serde_json::from_value(wire).unwrap();
        match &decoded {
            ClientControlPush::RouteClosing { channels, .. }
            | ClientControlPush::RouteClosed { channels, .. } => assert!(channels.is_empty()),
        }
        assert_eq!(
            serde_json::to_value(decoded).unwrap()["channels"],
            serde_json::json!([])
        );
    }
    assert_golden("catalog_entry", &catalog_entry());
    let mut entry = CatalogEntry::new("phone-provider", vec![], vec![]).with_nonce_verified(true);
    entry.hosts_third_party_code = Some(false);
    entry.effective_declarations_digest = Some("effective".into());
    entry.effective_declarations = Some(
        serde_json::from_value(serde_json::json!({"provider": {"phone_operations": ["read"]}}))
            .unwrap(),
    );
    assert_golden("catalog_entry_with_effective_declarations", &entry);
    assert_golden(
        "catalog_entry_display_name",
        &CatalogEntry::new("named-provider", vec![], vec![])
            .with_display_name(Some("Routing".to_string())),
    );
    assert_golden(
        "catalog_entry_with_role_declarations",
        &CatalogEntry::new("role-test", vec![], vec![]).with_role_declarations(
            serde_json::from_value(serde_json::json!({
                "routing/v1": {"consumers": [{"name": "chat", "default_demand": 2}]}
            }))
            .unwrap(),
        ),
    );
    assert_golden(
        "catalog_entry_with_self_signals",
        &catalog_entry_with_self_signals(),
    );
    assert_golden(
        "catalog_entry_without_operation_description",
        &catalog_entry_without_operation_description(),
    );
    assert_golden(
        "catalog_entry_required_capability_unprovided",
        &catalog_entry_without_capabilities()
            .with_ready(false)
            .with_not_ready(Some(NotReadyReason {
                reason: NotReadyReason::REQUIRED_CAPABILITY_UNPROVIDED.to_string(),
                capability: Some("project-identity/v1".to_string()),
            })),
    );
    assert_golden(
        "client_control_response_catalog_list_without_capabilities",
        &ClientControlResponse::CatalogList {
            generation: 8,
            modules: vec![catalog_entry_without_capabilities()],
            subc_ops: thin_core_ops(),
        },
    );
    assert_golden(
        "client_control_response_catalog_list_without_operation_description",
        &ClientControlResponse::CatalogList {
            generation: 9,
            modules: vec![catalog_entry_without_operation_description()],
            subc_ops: thin_core_ops(),
        },
    );
    assert_golden("supervisor_entry", &supervisor_entry());
    assert_golden(
        "supervisor_entry_with_next_retry",
        &SupervisorEntry::new(
            "nats-server",
            "failed",
            true,
            false,
            SupervisorHealthStatus::Failing,
        )
        .with_next_retry_at_ms(Some(1_700_000_000_123)),
    );
    let evidence = |digest: &str| RunningImageEvidence::LinuxProcSha256 {
        digest: digest.to_string(),
    };
    let verdicts = [
        PendingReloadVerdict::new(
            ReloadPathAgreement::Mismatch {
                configured: "/bin/new".into(),
                spawned_from: "/bin/old".into(),
            },
            RunningImageAgreement::Match {
                evidence: evidence("old"),
            },
        )
        .with_spec(Some(LaunchSpecAgreement::Mismatch)),
        PendingReloadVerdict::new(
            ReloadPathAgreement::Match,
            RunningImageAgreement::Mismatch {
                running: evidence("old"),
                disk: evidence("new"),
            },
        )
        .with_spec(Some(LaunchSpecAgreement::Match)),
        PendingReloadVerdict::new(
            ReloadPathAgreement::Unavailable {
                reason: ReloadPathUnavailableReason::NotRunning,
            },
            RunningImageAgreement::Unavailable {
                reason: RunningImageUnavailableReason::NotRunning,
            },
        )
        .with_spec(Some(LaunchSpecAgreement::Unavailable {
            reason: LaunchSpecUnavailableReason::NotRunning,
        })),
        PendingReloadVerdict::new(
            ReloadPathAgreement::Match,
            RunningImageAgreement::Match {
                evidence: evidence("same"),
            },
        )
        .with_spec(None),
    ];
    assert_golden(
        "supervisor_entry_reload_verdict_states",
        &verdicts
            .into_iter()
            .map(|verdict| supervisor_entry().with_pending_reload(Some(verdict)))
            .collect::<Vec<_>>(),
    );
    assert_golden(
        "supervisor_spawn_event",
        &SpawnEvent {
            cursor: spawn_cursor(12),
            kind: SpawnEventKind::Exited,
            module_id: "nats".to_string(),
            spawn_generation: 3,
            pid: 4242,
            exit_code: None,
            exit_signal: Some(9),
        },
    );
    assert_golden(
        "supervisor_entry_with_restart_window",
        &supervisor_entry_with_restart_window(),
    );
    assert_golden(
        "supervisor_entry_resource_states",
        &[
            ChildResourceUsage::Measured(
                ChildResourceReading::new(
                    431_222_784,
                    ChildMemoryKind::PhysFootprint,
                    83_417,
                    12_905,
                )
                .with_swap_bytes(None),
            ),
            ChildResourceUsage::Measured(
                ChildResourceReading::new(212_992_000, ChildMemoryKind::ResidentSet, 1_250, 310)
                    .with_swap_bytes(Some(4_096)),
            ),
            ChildResourceUsage::Unavailable {
                reason: ChildResourceUnavailableReason::NotRunning,
            },
        ]
        .into_iter()
        .map(|resources| supervisor_entry().with_resources(Some(resources)))
        .collect::<Vec<_>>(),
    );
    assert_golden("poll_kind_status", &PollKind::Status);
    assert_golden("poll_kind_liveness", &PollKind::Liveness);
}

#[test]
fn catalog_empty_operation_delivery_preserves_existing_reply_goldens() {
    let mut checked = 0;
    for (name, mut response) in client_control_responses() {
        if let ClientControlResponse::CatalogList { modules, .. } = &mut response {
            assert!(!modules.is_empty());
            for entry in modules {
                *entry = entry.clone().with_operation_delivery(BTreeMap::new());
            }
            assert_golden(name, &response);
            checked += 1;
        }
    }
    assert!(checked > 0, "catalog reply goldens must be exercised");
}

#[test]
fn catalog_operation_delivery_round_trips_open_strings() {
    let delivery = BTreeMap::from([
        ("status".to_string(), OperationDelivery::WATCH),
        (
            "future".to_string(),
            OperationDelivery::Other("stream-v2".to_string()),
        ),
    ]);
    let entry = catalog_entry().with_operation_delivery(delivery.clone());
    let mut encoded = serde_json::to_value(&entry).unwrap();
    assert_eq!(
        encoded["operation_delivery"],
        serde_json::json!({"status": "watch", "future": "stream-v2"})
    );
    encoded["future_catalog_field"] = serde_json::json!({"unknown": true});
    let decoded: CatalogEntry = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, entry);
    assert!(decoded
        .with_operation_delivery(BTreeMap::new())
        .operation_delivery
        .is_empty());
}

/// `route.open` whose bind identity carries the opener's `build_class`, and
/// the same open without it, which keeps the existing request bytes.
#[test]
fn route_open_build_class_matches_golden_json_and_round_trip() {
    let without = route_open_role_versions(false);
    let ClientControlRequest::RouteOpen { identity, .. } = &without else {
        unreachable!("the helper builds a route.open");
    };
    assert!(identity.build_class.is_none());
    assert_golden(
        "client_control_request_route_open_without_role_versions",
        &without,
    );

    let mut with = without.clone();
    let ClientControlRequest::RouteOpen { identity, .. } = &mut with else {
        unreachable!("the helper builds a route.open");
    };
    identity.build_class = Some(subc_protocol::BUILD_CLASS_PRODUCTION.to_string());
    assert_golden("client_control_request_route_open_with_build_class", &with);
    let wire = serde_json::to_value(&with).unwrap();
    assert_eq!(wire["identity"]["build_class"], "production");
    assert!(wire.get("build_class").is_none());
}

#[test]
fn catalog_confirm_operations_match_golden_json_and_absence_keeps_bytes() {
    assert_golden("catalog_entry", &catalog_entry());
    let absent = serde_json::to_value(catalog_entry()).unwrap();
    assert!(absent.get("confirm_operations").is_none());
    assert_golden(
        "catalog_entry_with_confirm_operations",
        &catalog_entry().with_confirm_operations(Some(vec!["reset".to_string()])),
    );
}

#[test]
fn catalog_entry_hooks_match_golden_json_and_round_trip() {
    use subc_protocol::hooks::ModuleHooks;
    for (name, hooks) in [
        (
            "catalog_entry_with_hooks",
            serde_json::json!([
                {"hook":"pre_user","ops":["replace"],"on_unavailable":"pass"},
                {"hook":"post_tool","ops":["replace","replace_structured"],"tools":["bash"],"reads_structured":true},
                {"hook":"pre_tool","phase":"validate","tools":["bash","write"]},
                {"hook":"pre_compact","ops":["summarize"],"limits":{"bytes":1024}}
            ]),
        ),
        (
            "catalog_entry_with_malformed_hooks",
            serde_json::json!([
                {"hook":"pre_user","ops":["replace"]},
                {"hook":"pre_tool","phase":"validate","tools":[]}
            ]),
        ),
    ] {
        assert_golden(
            name,
            &catalog_entry().with_hooks(Some(ModuleHooks::from_value(hooks))),
        );
    }
}

#[test]
fn app_open_shapes_match_golden_json_and_round_trip() {
    assert_eq!(subc_control::ops::APP_OPEN, "app.open");
    assert_golden(
        "client_control_request_app_open",
        &AppOpenRequest::new("alfonso-desktop"),
    );
    assert_golden(
        "client_control_response_app_open_launched",
        &AppOpenReply::launched(4242),
    );
    assert_golden(
        "client_control_response_app_open_already_running",
        &AppOpenReply::already_running(4242),
    );
    assert_eq!(
        serde_json::to_string(&AppOpenReply::already_running(7)).unwrap(),
        r#"{"op":"app.open","status":"already_running","pid":7}"#
    );
    for (code, spelling) in [
        (APP_OPEN_NOT_USED, "app_open_not_used"),
        (APP_OPEN_DISABLED, "app_open_disabled"),
        (APP_UNKNOWN, "app_unknown"),
        (APP_UPDATING, "app_updating"),
        (APP_NOT_INSTALLED, "app_not_installed"),
        (APP_VERIFICATION_FAILED, "app_verification_failed"),
        (APP_NO_DESKTOP, "app_no_desktop"),
        (APP_ENDED_AT_START, "app_ended_at_start"),
    ] {
        assert_eq!(code, spelling);
        assert!(APP_OPEN_ERROR_CODES.contains(&code));
        assert_golden(
            &format!("client_control_error_{code}"),
            &ErrorBody::new(code, format!("app.open refused: {code}")),
        );
    }
    assert_eq!(APP_OPEN_ERROR_CODES.len(), 8);
}

#[test]
fn stop_for_update_shapes_match_golden_json_and_round_trip() {
    assert_eq!(
        SupervisorStopForUpdateRequest::OP,
        "supervisor.stop_for_update"
    );
    assert_golden(
        "client_control_request_supervisor_stop_for_update",
        &SupervisorStopForUpdateRequest::new("aft-tools", None),
    );
    assert_golden(
        "client_control_request_supervisor_stop_for_update_within",
        &SupervisorStopForUpdateRequest::new("aft-tools", Some(300_000)),
    );
    assert_golden(
        "client_control_response_supervisor_stop_for_update",
        &SupervisorStopForUpdateReply::new("aft-tools", true, 1_800_000_600_000),
    );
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

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join(format!("{name}.json"))
}

fn route_open_role_versions(with_role_versions: bool) -> ClientControlRequest {
    ClientControlRequest::RouteOpen {
        busy_refusals: None,
        target: RouteTarget::ToolProvider {
            module_id: "aft".to_string(),
        },
        identity: bind_identity(),
        consumer_identity: None,
        consumer_capabilities: None,
        role_versions: with_role_versions.then(|| {
            [("tool-provider".to_string(), "v1".to_string())]
                .into_iter()
                .collect()
        }),
        admission_facts: None,
        scope: None,
    }
}

#[test]
fn route_open_busy_refusals_optional_fields_round_trip_with_older_peers() {
    let mut request = route_open_role_versions(false);
    let ClientControlRequest::RouteOpen { busy_refusals, .. } = &mut request else {
        unreachable!()
    };
    *busy_refusals = Some(true);
    assert_golden(
        "client_control_request_route_open_with_busy_refusals",
        &request,
    );
    let response = ClientControlResponse::RouteOpen {
        route_channel: 42,
        route_epoch: 7,
        request_window: Some(32),
        watch_window: Some(24),
    };
    assert_golden(
        "client_control_response_route_open_with_busy_refusals",
        &response,
    );
    assert_golden(
        "client_control_response_route_open_without_watch_window",
        &ClientControlResponse::RouteOpen {
            route_channel: 42,
            route_epoch: 7,
            request_window: Some(1),
            watch_window: None,
        },
    );

    #[derive(serde::Deserialize)]
    struct OlderRequest {
        target: RouteTarget,
        identity: BindIdentity,
    }
    let older: OlderRequest =
        serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
    assert_eq!(
        older.target,
        RouteTarget::ToolProvider {
            module_id: "aft".into()
        }
    );
    assert_eq!(older.identity, bind_identity());
    #[derive(serde::Deserialize)]
    struct OlderResponse {
        route_channel: u16,
        route_epoch: u32,
    }
    let older: OlderResponse =
        serde_json::from_value(serde_json::to_value(response).unwrap()).unwrap();
    assert_eq!((older.route_channel, older.route_epoch), (42, 7));

    let old_response =
        serde_json::json!({ "op": "route.open", "route_channel": 42, "route_epoch": 7 });
    assert!(matches!(
        serde_json::from_value::<ClientControlResponse>(old_response).unwrap(),
        ClientControlResponse::RouteOpen {
            request_window: None,
            watch_window: None,
            ..
        }
    ));
    let old_request: ClientControlRequest = serde_json::from_str(
        &fs::read_to_string(golden_path(
            "client_control_request_route_open_without_role_versions",
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        old_request,
        ClientControlRequest::RouteOpen {
            busy_refusals: None,
            ..
        }
    ));
}

fn client_control_requests() -> Vec<(&'static str, ClientControlRequest)> {
    vec![
        (
            "client_control_request_server_describe",
            ClientControlRequest::ServerDescribe {},
        ),
        (
            "client_control_request_catalog_list",
            ClientControlRequest::CatalogList {
                module_id: Some("aft-tools".to_string()),
            },
        ),
        (
            "client_control_request_route_open",
            ClientControlRequest::RouteOpen {
                target: RouteTarget::InternalService {
                    module_id: "llm-runner".to_string(),
                    service_id: "llm".to_string(),
                },
                identity: bind_identity(),
                consumer_identity: Some(ConsumerIdentity {
                    module_id: "subc-mcp".to_string(),
                    launch_nonce: "0123456789abcdef".to_string(),
                }),
                consumer_capabilities: Some(vec!["elicitation".to_string(), "roots".to_string()]),
                role_versions: None,
                admission_facts: Some(
                    serde_json::json!({"schema": 1, "verified_class": "service"}),
                ),
                scope: None,
                busy_refusals: None,
            },
        ),
        (
            "client_control_request_route_open_without_consumer_capabilities",
            ClientControlRequest::RouteOpen {
                target: RouteTarget::InternalService {
                    module_id: "llm-runner".to_string(),
                    service_id: "llm".to_string(),
                },
                identity: bind_identity(),
                consumer_identity: Some(ConsumerIdentity {
                    module_id: "subc-mcp".to_string(),
                    launch_nonce: "0123456789abcdef".to_string(),
                }),
                consumer_capabilities: None,
                role_versions: None,
                admission_facts: None,
                scope: None,
                busy_refusals: None,
            },
        ),
        // A consumer declaring the role versions it speaks, and the same open
        // without them: the member is a plain object of strings when present
        // and absent, not null, otherwise.
        (
            "client_control_request_route_open_with_role_versions",
            route_open_role_versions(true),
        ),
        (
            "client_control_request_route_open_without_role_versions",
            route_open_role_versions(false),
        ),
        (
            "client_control_request_route_open_with_scope",
            ClientControlRequest::RouteOpen {
                target: RouteTarget::ToolProvider {
                    module_id: "plexus".to_string(),
                },
                identity: bind_identity(),
                consumer_identity: Some(ConsumerIdentity {
                    module_id: "aft".to_string(),
                    launch_nonce: "0123456789abcdef".to_string(),
                }),
                consumer_capabilities: None,
                role_versions: None,
                admission_facts: None,
                scope: Some(subc_protocol::scope::ScopeSelector::new(
                    subc_protocol::Principal::Reserved {
                        module_id: "prefrontal-core".to_string(),
                    },
                    "head-1",
                    Some(3),
                )),
                busy_refusals: None,
            },
        ),
        (
            "client_control_request_route_poll",
            ClientControlRequest::RoutePoll {
                route_channel: 42,
                route_epoch: 7,
                kind: PollKind::Status,
            },
        ),
        (
            "client_control_request_supervisor_list",
            ClientControlRequest::SupervisorList {},
        ),
        (
            "client_control_request_supervisor_spawn_snapshot",
            ClientControlRequest::SupervisorSpawnSnapshot {},
        ),
        (
            "client_control_request_supervisor_spawn_subscribe",
            ClientControlRequest::SupervisorSpawnSubscribe {
                since: Some(spawn_cursor(11)),
            },
        ),
        (
            "client_control_request_supervisor_spawn_subscribe_from_now",
            ClientControlRequest::SupervisorSpawnSubscribe { since: None },
        ),
        (
            // drain_timeout_ms: None is skipped on the wire, so this vector's
            // bytes are unchanged by the field's addition -- an old client's
            // restart request and a new flag-less one are byte-identical.
            "client_control_request_supervisor_restart",
            ClientControlRequest::SupervisorRestart {
                module_id: "aft-tools".to_string(),
                drain_timeout_ms: None,
            },
        ),
        (
            // The wedge-bounce form: an explicit 0 must SERIALIZE (it is the
            // override, not the default), so it gets its own golden.
            "client_control_request_supervisor_restart_drain_now",
            ClientControlRequest::SupervisorRestart {
                module_id: "aft-tools".to_string(),
                drain_timeout_ms: Some(0),
            },
        ),
        (
            "client_control_request_supervisor_swap",
            ClientControlRequest::SupervisorSwap {
                module_id: "aft-tools".to_string(),
                ready_timeout_ms: None,
            },
        ),
        (
            "client_control_request_supervisor_swap_ready_timeout",
            ClientControlRequest::SupervisorSwap {
                module_id: "aft-tools".to_string(),
                ready_timeout_ms: Some(90_000),
            },
        ),
        (
            "client_control_request_supervisor_reload",
            ClientControlRequest::SupervisorReload {
                module_id: "aft-tools".to_string(),
            },
        ),
        (
            // preview:false is the default and is skipped on the wire, so this
            // vector's bytes are unchanged by the field's addition -- which is the
            // property that lets an existing client keep sending `{}`.
            "client_control_request_supervisor_rescan",
            ClientControlRequest::SupervisorRescan { preview: false },
        ),
        (
            "client_control_request_supervisor_rescan_preview",
            ClientControlRequest::SupervisorRescan { preview: true },
        ),
        (
            "client_control_request_supervisor_rescan_checked_preview",
            ClientControlRequest::SupervisorRescanChecked {
                preview: true,
                candidate: Some("{\"version\":1,\"modules\":{}}\n".to_string()),
                expect: None,
            },
        ),
        (
            "client_control_request_supervisor_rescan_checked_apply",
            ClientControlRequest::SupervisorRescanChecked {
                preview: false,
                candidate: None,
                expect: Some(RescanExpect {
                    config_sha256:
                        "5f2b9c8e0d1a7f3e4b6c2d9a8e7f1b0c3d5e6f7a8b9c0d1e2f3a4b5c6d7e8f90"
                            .to_string(),
                    staged_generation: StagedGeneration {
                        incarnation: "0123456789abcdef0123456789abcdef".to_string(),
                        counter: 4,
                    },
                }),
            },
        ),
        (
            "client_control_request_supervisor_release_reserved",
            ClientControlRequest::SupervisorReleaseReserved {
                module_id: "vault".to_string(),
            },
        ),
        (
            "client_control_request_supervisor_set_enabled",
            ClientControlRequest::SupervisorSetEnabled {
                module_id: "aft-tools".to_string(),
                enabled: false,
            },
        ),
        (
            "client_control_request_supervisor_health_probe",
            ClientControlRequest::SupervisorHealthProbe {
                module_id: "aft-tools".to_string(),
            },
        ),
        (
            "client_control_request_supervisor_health",
            ClientControlRequest::SupervisorHealth {},
        ),
        (
            "client_control_request_supervisor_provenance_filtered",
            ClientControlRequest::SupervisorProvenance {
                module_id: Some("aft".to_string()),
            },
        ),
    ]
}

fn client_control_responses() -> Vec<(&'static str, ClientControlResponse)> {
    vec![
        (
            "client_control_response_server_describe",
            ClientControlResponse::ServerDescribe {
                protocol_ver: PROTOCOL_VERSION,
                subc_ops: thin_core_ops(),
                capabilities: vec!["manifest_registration_v1".to_string()],
                connected_clients: 2,
                counters: None,
                // Absent in this fixture: pins that a daemon predating the
                // provenance fields serializes no key at all, which is what
                // lets a newer client distinguish "old daemon" from a match.
                build_git_sha: None,
                build_lock_digest: None,
                capability_requirements: Vec::new(),
                // Absent for the same reason: a daemon predating the machine
                // id sends no key.
                machine_id: None,
                // Absent for the same reason: a daemon predating the config
                // path sends no key.
                config_path: None,
                pid: None,
                uptime_ms: None,
                disk: None,
            },
        ),
        (
            "client_control_response_server_describe_with_counters",
            ClientControlResponse::ServerDescribe {
                protocol_ver: PROTOCOL_VERSION,
                subc_ops: thin_core_ops(),
                capabilities: vec!["manifest_registration_v1".to_string()],
                connected_clients: 2,
                counters: Some(serde_json::json!({
                    "module_frames_dropped_no_route": 3,
                    "module_frames_dropped_no_route_by_module": { "vault": 3 },
                    "module_frames_dropped_no_route_last_10m": 3,
                    "module_frames_dropped_no_route_nonzero_minutes_last_10m": 3,
                    "client_frames_dropped_stale_route": 2,
                    "client_egress_close_delivery_failed": 1,
                    "goodbye_relay_client_failed": 4,
                    "goodbye_relay_module_dropped": 5,
                    "goodbye_relay_module_dropped_by_module": { "vault": 5 },
                    "route_released_epoch_fenced": 6,
                    "route_release_stale_skipped": 7,
                    "drains_with_undeclared_gauge": 8,
                })),
                // Distinct values, real shapes: a 40-hex commit and a 64-hex
                // digest, so the pin would catch the two fields transposed.
                build_git_sha: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
                build_lock_digest: Some(
                    "9d2c0d69cd82f2151bbb2b32ab9ac9d861063ffde2f8582afe767ec7e1f2145c".to_string(),
                ),
                capability_requirements: Vec::new(),
                machine_id: Some("fedcba9876543210fedcba9876543210".to_string()),
                config_path: None,
                pid: Some(4242),
                uptime_ms: Some(90_123),
                disk: None,
            },
        ),
        (
            "client_control_response_server_describe_with_config_path",
            ClientControlResponse::ServerDescribe {
                protocol_ver: PROTOCOL_VERSION,
                subc_ops: thin_core_ops(),
                capabilities: vec![
                    "manifest_registration_v1".to_string(),
                    subc_control::RESCAN_CANDIDATE_PREVIEW_CAPABILITY.to_string(),
                ],
                connected_clients: 1,
                counters: None,
                build_git_sha: None,
                build_lock_digest: None,
                capability_requirements: Vec::new(),
                machine_id: None,
                config_path: Some("/Users/alex/.config/cortexkit/subc.jsonc".into()),
                pid: None,
                uptime_ms: None,
                disk: None,
            },
        ),
        (
            "client_control_response_catalog_list",
            ClientControlResponse::CatalogList {
                generation: 7,
                modules: vec![catalog_entry()],
                subc_ops: thin_core_ops(),
            },
        ),
        (
            "client_control_response_route_open",
            ClientControlResponse::RouteOpen {
                route_channel: 42,
                route_epoch: 7,
                request_window: None,
                watch_window: None,
            },
        ),
        (
            "client_control_response_route_poll",
            ClientControlResponse::RoutePoll {
                route_channel: 42,
                route_epoch: 7,
                status: Some("indexing".to_string()),
                live: None,
            },
        ),
        (
            "client_control_response_supervisor_list",
            ClientControlResponse::SupervisorList {
                generation: 7,
                modules: vec![supervisor_entry()],
                daemon: None,
                agent_commands: None,
            },
        ),
        (
            "client_control_response_supervisor_spawn_snapshot",
            ClientControlResponse::SupervisorSpawnSnapshot {
                snapshot: SpawnSnapshot {
                    cursor: spawn_cursor(11),
                    ring_bound: 4096,
                    live: vec![LiveSpawn {
                        module_id: "nats".to_string(),
                        spawn_generation: 3,
                        pid: 4242,
                        spawned_at_ms: 1_700_000_000_000,
                    }],
                },
            },
        ),
        (
            "client_control_response_supervisor_ack",
            ClientControlResponse::SupervisorAck {
                module_id: "aft-tools".to_string(),
                applied: true,
            },
        ),
        (
            "client_control_response_supervisor_rescan",
            ClientControlResponse::SupervisorRescan {
                result: SupervisorRescanResult {
                    added: vec!["new-tools".to_string()],
                    removed: vec!["old-tools".to_string()],
                    changed_pending_reload: vec!["aft-tools".to_string()],
                    changed_pending: vec![],
                    changed_live: vec![SupervisorLiveChange {
                        module_id: "live-tools".to_string(),
                        fields: vec!["drain_timeout_ms".to_string()],
                    }],
                    enabled_changes: vec!["paused-tools".to_string()],
                    unchanged: 3,
                    preview: false,
                    restart_required: vec!["storage".to_string()],
                    capability_warnings: Vec::new(),
                    module_actions: Vec::new(),
                    earlier_pending: Vec::new(),
                    expect: None,
                },
            },
        ),
        (
            // A candidate preview: every field the plain rescan leaves out is
            // filled, so this pins their names and shapes.
            "client_control_response_supervisor_rescan_candidate_preview",
            ClientControlResponse::SupervisorRescan {
                result: SupervisorRescanResult {
                    added: vec!["new-tools".to_string()],
                    removed: Vec::new(),
                    changed_pending_reload: vec!["aft-tools".to_string()],
                    changed_pending: vec![],
                    changed_live: vec![
                        SupervisorLiveChange {
                            module_id: "aft-tools".to_string(),
                            fields: vec!["health".to_string(), "drain_timeout_ms".to_string()],
                        },
                        SupervisorLiveChange {
                            module_id: "probe-tools".to_string(),
                            fields: vec!["health".to_string()],
                        },
                    ],
                    enabled_changes: vec!["paused-tools".to_string()],
                    unchanged: 2,
                    preview: true,
                    restart_required: vec!["port".to_string()],
                    capability_warnings: vec![
                        "disabling vault leaves aft-tools requires:credentials-provider/v1 unprovided"
                            .to_string(),
                    ],
                    module_actions: vec![
                        RescanModuleAction {
                            module_id: "aft-tools".to_string(),
                            action: RescanModuleActionKind::Restart,
                            changed: vec![
                                "environment".to_string(),
                                "health".to_string(),
                                "drain_timeout_ms".to_string(),
                            ],
                            drain_timeout_ms: Some(30_000),
                            busy_gauges: vec![
                                BusyGaugeReading {
                                    gauge: "in_flight".to_string(),
                                    value: Some(serde_json::json!(2)),
                                },
                                BusyGaugeReading {
                                    gauge: "queued".to_string(),
                                    value: None,
                                },
                            ],
                        },
                        RescanModuleAction {
                            module_id: "new-tools".to_string(),
                            action: RescanModuleActionKind::Start,
                            changed: Vec::new(),
                            drain_timeout_ms: None,
                            busy_gauges: Vec::new(),
                        },
                        RescanModuleAction {
                            module_id: "paused-tools".to_string(),
                            action: RescanModuleActionKind::Stop,
                            changed: Vec::new(),
                            drain_timeout_ms: Some(0),
                            busy_gauges: Vec::new(),
                        },
                        RescanModuleAction {
                            module_id: "probe-tools".to_string(),
                            action: RescanModuleActionKind::Reload,
                            changed: vec!["health".to_string()],
                            drain_timeout_ms: None,
                            busy_gauges: Vec::new(),
                        },
                    ],
                    earlier_pending: vec!["vault".to_string()],
                    expect: Some(RescanExpect {
                        config_sha256:
                            "5f2b9c8e0d1a7f3e4b6c2d9a8e7f1b0c3d5e6f7a8b9c0d1e2f3a4b5c6d7e8f90"
                                .to_string(),
                        staged_generation: StagedGeneration {
                            incarnation: "0123456789abcdef0123456789abcdef".to_string(),
                            counter: 4,
                        },
                    }),
                },
            },
        ),
        (
            "client_control_response_supervisor_health_probe",
            ClientControlResponse::SupervisorHealthProbe {
                module_id: "aft-tools".to_string(),
                status: HealthStatus::Degraded,
                detail: Some("warming model".to_string()),
                metrics: Some(serde_json::json!({"queue_depth": 3})),
                summary: None,
            },
        ),
        (
            "client_control_response_supervisor_health_probe_with_summary",
            ClientControlResponse::SupervisorHealthProbe {
                module_id: "aft-tools".to_string(),
                status: HealthStatus::Degraded,
                detail: Some("warming model".to_string()),
                metrics: None,
                summary: Some(health_summary()),
            },
        ),
        (
            "client_control_response_supervisor_health",
            ClientControlResponse::SupervisorHealth {
                generation: 7,
                modules: vec![supervisor_health_entry()],
            },
        ),
        (
            "client_control_response_supervisor_health_with_summary",
            ClientControlResponse::SupervisorHealth {
                generation: 7,
                modules: vec![SupervisorHealthEntry {
                    summary: Some(health_summary()),
                    ..supervisor_health_entry()
                }],
            },
        ),
        (
            "client_control_response_supervisor_routes",
            ClientControlResponse::SupervisorRoutes {
                modules: vec![SupervisorRouteModule {
                    module_id: "target".to_string(),
                    routes: vec![
                        // Match the daemon control handler's route census
                        // test, which checks the same golden against a live reply.
                        SupervisorRoute {
                            consumer: SupervisorRouteConsumer::Direct { connection_id: 102 },
                            age_ms: 0,
                            draining: true,
                            drain_reason: Some(RouteCloseReason::Reload),
                            opener: Some(SupervisorRouteOpener {
                                connection_id: 102,
                                transport: SupervisorRouteTransport::Tcp,
                                pid: None,
                                command: None,
                            }),
                        },
                        SupervisorRoute {
                            consumer: SupervisorRouteConsumer::Reserved {
                                module_id: "fed".to_string(),
                            },
                            age_ms: 0,
                            draining: true,
                            drain_reason: Some(RouteCloseReason::Reload),
                            opener: Some(SupervisorRouteOpener {
                                connection_id: 103,
                                transport: SupervisorRouteTransport::Tcp,
                                pid: None,
                                command: None,
                            }),
                        },
                    ],
                }],
            },
        ),
        (
            "client_control_response_supervisor_provenance_reported",
            ClientControlResponse::SupervisorProvenance {
                daemon: SupervisorDaemonProvenance {
                    daemon_build: DaemonBuildProvenance {
                        build_git_sha: Some(
                            "0123456789abcdef0123456789abcdef01234567-dirty".to_string(),
                        ),
                        build_lock_digest: Some(
                            "9d2c0d69cd82f2151bbb2b32ab9ac9d861063ffde2f8582afe767ec7e1f2145c"
                                .to_string(),
                        ),
                    },
                    daemon_observed: DaemonObservedProcess {
                        pid: Some(4200),
                        started_at_ms: Some(1_725_000_000_001),
                        running_image: RunningImageAgreement::Match {
                            evidence: RunningImageEvidence::LinuxProcSha256 {
                                digest: "1111111111111111111111111111111111111111111111111111111111111111"
                                    .to_string(),
                            },
                        },
                    },
                },
                modules: vec![SupervisorModuleProvenance {
                    module_id: "aft".to_string(),
                    module_declared: ModuleDeclaredProvenance::Reported {
                        build: ManifestProvenance::new()
                            .with_build_git_sha(Some(
                                "0123456789abcdef0123456789abcdef01234567".to_string(),
                            ))
                            .with_build_lock_digest(Some(
                                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                                    .to_string(),
                            ))
                            .with_wire_crate_version(Some("0.13.0".to_string()))
                            .with_store_schema_version(Some("2".to_string())),
                    },
                    daemon_observed: SupervisorObservedProcess {
                        launch_nonce_source: None,
                        pid: Some(4201),
                        spawned_at_ms: Some(1_725_000_000_002),
                        spawned_from: Some(PathBuf::from("/opt/subc/bin/aft")),
                        running_image: RunningImageAgreement::Match {
                            evidence: RunningImageEvidence::LinuxProcSha256 {
                                digest: "2222222222222222222222222222222222222222222222222222222222222222"
                                    .to_string(),
                            },
                        },
                    },
                }],
            },
        ),
        (
            "client_control_response_supervisor_provenance_unverifiable",
            ClientControlResponse::SupervisorProvenance {
                daemon: SupervisorDaemonProvenance {
                    daemon_build: DaemonBuildProvenance {
                        build_git_sha: None,
                        build_lock_digest: None,
                    },
                    daemon_observed: DaemonObservedProcess {
                        pid: Some(4300),
                        started_at_ms: Some(1_725_000_000_003),
                        running_image: RunningImageAgreement::Match {
                            evidence: RunningImageEvidence::MacosSpawnInode {
                                device: 2_049,
                                inode: 99_001,
                            },
                        },
                    },
                },
                modules: vec![SupervisorModuleProvenance {
                    module_id: "vault".to_string(),
                    module_declared: ModuleDeclaredProvenance::Unverifiable,
                    daemon_observed: SupervisorObservedProcess {
                        launch_nonce_source: None,
                        pid: Some(4301),
                        spawned_at_ms: Some(1_725_000_000_004),
                        spawned_from: Some(PathBuf::from("/opt/subc/bin/vault")),
                        running_image: RunningImageAgreement::Match {
                            evidence: RunningImageEvidence::MacosSpawnInode {
                                device: 2_049,
                                inode: 99_002,
                            },
                        },
                    },
                }],
            },
        ),
        (
            "client_control_response_supervisor_provenance_mismatch",
            ClientControlResponse::SupervisorProvenance {
                daemon: SupervisorDaemonProvenance {
                    daemon_build: DaemonBuildProvenance {
                        build_git_sha: Some(
                            "fedcba9876543210fedcba9876543210fedcba98".to_string(),
                        ),
                        build_lock_digest: Some(
                            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                                .to_string(),
                        ),
                    },
                    daemon_observed: DaemonObservedProcess {
                        pid: Some(4400),
                        started_at_ms: Some(1_725_000_000_005),
                        running_image: RunningImageAgreement::Match {
                            evidence: RunningImageEvidence::LinuxProcSha256 {
                                digest: "3333333333333333333333333333333333333333333333333333333333333333"
                                    .to_string(),
                            },
                        },
                    },
                },
                modules: vec![SupervisorModuleProvenance {
                    module_id: "mcp".to_string(),
                    module_declared: ModuleDeclaredProvenance::Reported {
                        build: ManifestProvenance::new()
                            .with_build_git_sha(Some(
                                "fedcba9876543210fedcba9876543210fedcba98-dirty".to_string(),
                            ))
                            .with_build_lock_digest(Some(
                                "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
                                    .to_string(),
                            ))
                            .with_wire_crate_version(Some("0.13.0".to_string()))
                            .with_store_schema_version(Some("3".to_string())),
                    },
                    daemon_observed: SupervisorObservedProcess {
                        launch_nonce_source: None,
                        pid: Some(4401),
                        spawned_at_ms: Some(1_725_000_000_006),
                        spawned_from: Some(PathBuf::from("/opt/subc/bin/mcp")),
                        running_image: RunningImageAgreement::Mismatch {
                            running: RunningImageEvidence::LinuxProcSha256 {
                                digest: "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"
                                    .to_string(),
                            },
                            disk: RunningImageEvidence::LinuxProcSha256 {
                                digest: "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
                                    .to_string(),
                            },
                        },
                    },
                }],
            },
        ),
        (
            "client_control_response_supervisor_stderr_tail",
            ClientControlResponse::SupervisorStderrTail {
                module_id: "aft-tools".to_string(),
                tail: StderrTail {
                    capture: StderrCaptureState::Captured,
                    entries: vec![
                        // One line without a capture time, as an older daemon
                        // sends it, and one with, so both shapes stay pinned.
                        StderrTailEntry::Line {
                            text: "config error: missing top-level `storage`".to_string(),
                            truncated: false,
                            at_ms: None,
                        },
                        StderrTailEntry::ProcessStart,
                        StderrTailEntry::Line {
                            text: "config error: missing top-level `stor".to_string(),
                            truncated: true,
                            at_ms: Some(1_789_801_440_685),
                        },
                    ],
                    dropped_lines: 12,
                },
            },
        ),
        (
            // Pinned separately because it is the state the empty-tail convention
            // could not express, and a fixture is the only thing that keeps the
            // distinction from being collapsed back into an empty list later.
            "client_control_response_supervisor_stderr_tail_not_captured",
            ClientControlResponse::SupervisorStderrTail {
                module_id: "aft-tools".to_string(),
                tail: StderrTail {
                    capture: StderrCaptureState::NotCaptured {
                        reason: "stderr pipe was not available on spawn".to_string(),
                    },
                    entries: Vec::new(),
                    dropped_lines: 0,
                },
            },
        ),
        (
            "client_control_response_supervisor_stderr_tail_incomplete",
            ClientControlResponse::SupervisorStderrTail {
                module_id: "aft-tools".to_string(),
                tail: StderrTail {
                    capture: StderrCaptureState::Incomplete {
                        reason: "stderr read failed: reader failed".to_string(),
                    },
                    entries: vec![StderrTailEntry::Line {
                        text: "config error: missing top-level `storage`".to_string(),
                        truncated: false,
                        at_ms: None,
                    }],
                    dropped_lines: 0,
                },
            },
        ),
    ]
}

fn client_control_pushes() -> Vec<(&'static str, ClientControlPush)> {
    vec![
        (
            "client_control_push_route_closing",
            ClientControlPush::RouteClosing {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Reload,
            },
        ),
        (
            // Disable pinned on RouteClosing so the reason enum's full range is
            // covered without a fifth combination of drained/abandoned.
            "client_control_push_route_closing_disable",
            ClientControlPush::RouteClosing {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Disable,
            },
        ),
        (
            "client_control_push_route_closed_drained",
            ClientControlPush::RouteClosed {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Restart,
                drained: true,
                abandoned: 0,
                excluded_subscriptions: 2,
                terminal: Some(false),
            },
        ),
        (
            // The forced-teardown case: a planned drain (reload) that timed out
            // with binds abandoned. drained:false with a non-zero abandoned count
            // is the combination carrying the most semantic weight, since
            // drained:true must never appear over abandoned routes.
            "client_control_push_route_closed_abandoned",
            ClientControlPush::RouteClosed {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Reload,
                drained: false,
                abandoned: 3,
                excluded_subscriptions: 0,
                terminal: Some(false),
            },
        ),
        (
            // Planned disable closures also come from begin_forwarding_drain_with,
            // but only this reason leaves the module down until operator action.
            "client_control_push_route_closed_disable",
            ClientControlPush::RouteClosed {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Disable,
                drained: true,
                abandoned: 0,
                excluded_subscriptions: 0,
                terminal: Some(true),
            },
        ),
        (
            // A capability census closes just the violating route immediately;
            // it does not wait for a module drain or leave the target terminal.
            "client_control_push_route_closed_capability_denied",
            ClientControlPush::RouteClosed {
                module_id: "credentials-provider".to_string(),
                channels: vec![7],
                reason: RouteCloseReason::CapabilityDenied,
                drained: false,
                abandoned: 0,
                excluded_subscriptions: 0,
                terminal: Some(false),
            },
        ),
        (
            // Matches cleanup_connection's crash-teardown shape exactly: a crash
            // has no drain, so abandoned is always 0 -- unlike the planned-drain
            // reasons above, crash + abandoned>0 is unreachable on the wire.
            "client_control_push_route_closed_crash",
            ClientControlPush::RouteClosed {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Crash,
                drained: false,
                abandoned: 0,
                excluded_subscriptions: 0,
                terminal: Some(false),
            },
        ),
        (
            // cleanup_connection emits the same reachable crash shape when the
            // supervisor has exhausted its restart budget.
            "client_control_push_route_closed_crash_terminal",
            ClientControlPush::RouteClosed {
                module_id: "aft-tools".to_string(),
                channels: vec![7, 9],
                reason: RouteCloseReason::Crash,
                drained: false,
                abandoned: 0,
                excluded_subscriptions: 0,
                terminal: Some(true),
            },
        ),
    ]
}

fn thin_core_ops() -> Vec<String> {
    vec![
        "server.describe".to_string(),
        "catalog.list".to_string(),
        "route.open".to_string(),
        "route.poll".to_string(),
        "route.closing".to_string(),
        "route.closed".to_string(),
        "supervisor.list".to_string(),
        "supervisor.restart".to_string(),
        "supervisor.reload".to_string(),
        "supervisor.rescan".to_string(),
        "supervisor.release_reserved".to_string(),
        "supervisor.set_enabled".to_string(),
        "supervisor.health_probe".to_string(),
        "supervisor.health".to_string(),
        "supervisor.stderr_tail".to_string(),
        "supervisor.terminals".to_string(),
        "supervisor.routes".to_string(),
        "supervisor.provenance".to_string(),
    ]
}

fn bind_identity() -> BindIdentity {
    BindIdentity::new("opencode".to_string(), "session-0001".to_string())
}

fn catalog_entry() -> CatalogEntry {
    CatalogEntry::new(
        "aft-tools",
        provider_roles(),
        vec!["route.bind".to_string(), "route.status".to_string()],
    )
    .with_module_version(Some("0.9.3".to_string()))
    .with_capabilities(Some(CapabilityDeclarations {
        provides: vec!["credentials-provider/v1".to_string()],
        requires: vec![CapabilityRequirement {
            capability: "context-transform/v1".to_string(),
            need: CapabilityNeed::Optional,
        }],
        must_never_reach: vec!["federation-transport/v1".to_string()],
    }))
}

fn catalog_entry_with_self_signals() -> CatalogEntry {
    CatalogEntry::new(
        "signal-tools",
        Vec::new(),
        vec!["route.bind".to_string(), "route.status".to_string()],
    )
    .with_module_version(Some("0.10.0".to_string()))
    .with_self_signals(Some(vec![
        SelfSignalDeclaration {
            name: "provider_usage_poller".to_string(),
            kind: SelfSignalKind::Poller,
            effect: SelfSignalEffect::Observe,
            anchored_to: SignalAnchor::FixedInterval,
            cadence: Some(SignalCadence::Literal {
                interval_ms: 300_000,
            }),
            domain: Some("provider-usage".to_string()),
            note: None,
        },
        SelfSignalDeclaration {
            name: "claude_keepalive".to_string(),
            kind: SelfSignalKind::Keepalive,
            effect: SelfSignalEffect::Mutate,
            anchored_to: SignalAnchor::Event {
                event: "window_expiry".to_string(),
            },
            cadence: Some(SignalCadence::Derived {
                source: "capacity_runtime.effective_cadence_ms".to_string(),
            }),
            domain: Some("provider-usage".to_string()),
            note: Some("Keeps the provider session alive at the window boundary.".to_string()),
        },
    ]))
}

fn catalog_entry_without_capabilities() -> CatalogEntry {
    CatalogEntry::new(
        "legacy-tools",
        Vec::new(),
        vec!["route.bind".to_string(), "route.status".to_string()],
    )
    .with_module_version(Some("0.8.0".to_string()))
}

fn catalog_entry_without_operation_description() -> CatalogEntry {
    CatalogEntry::new(
        "legacy-management",
        vec![ProviderRole::ManagementSurface {
            operations: vec![ManagementOperation {
                name: "records.list".to_string(),
                kind: ManagementOperationKind::Query,
                description: None,
            }],
            config_schema: serde_json::json!({"type": "object"}),
            observability: Vec::new(),
            identity_scope: vec![IdentityScope::Project],
            concurrency: Concurrency::ModuleManaged,
        }],
        Vec::new(),
    )
    .with_module_version(Some("0.7.0".to_string()))
}

fn spawn_cursor(seq: u64) -> SpawnCursor {
    SpawnCursor {
        daemon_incarnation: "0123456789abcdef0123456789abcdef".to_string(),
        seq,
    }
}

fn supervisor_entry() -> SupervisorEntry {
    SupervisorEntry::new(
        "aft-tools",
        "running",
        true,
        true,
        SupervisorHealthStatus::Degraded,
    )
    .with_last_probe_ms(Some(1_700_000_000_000))
    .with_last_exit_ms(Some(1_700_000_000_123))
    // Non-equal and non-zero so the pin would catch the two fields being
    // swapped, which equal values or a zeroed count could not.
    .with_restart_count(Some(2))
    .with_max_restarts(Some(3))
    // The pre-window shape: a daemon that never had a window omits the key,
    // and this golden is what pins that omission.
    .with_restart_window_secs(None)
    // This golden represents an older daemon and must keep all additive
    // policy fields absent.
    .with_drain_timeout_ms(None)
    .with_restart_backoff_ms(None)
    .with_restart_max_backoff_ms(None)
}

#[test]
fn supervisor_entry_without_reload_verdict_is_unknown_not_clear() {
    let entry: SupervisorEntry = serde_json::from_str(
        r#"{"module_id":"legacy","state":"running","enabled":true,"live":true,"health":"unknown"}"#,
    )
    .expect("old daemon supervisor entry decodes");
    assert_eq!(entry.pending_reload, None);
}

#[test]
fn reload_path_unknown_variant_and_reason_preserve_forward_wire() {
    let future = serde_json::json!({
        "path": {"status": "future_path", "detail": {"x": 1}},
        "image": {"status": "unavailable", "reason": "future_probe"}
    });
    let decoded: PendingReloadVerdict = serde_json::from_value(future.clone()).unwrap();
    assert!(
        matches!(decoded.path, ReloadPathAgreement::Unknown { ref tag, .. } if tag == "future_path")
    );
    assert!(
        matches!(decoded.image, RunningImageAgreement::Unavailable { reason: RunningImageUnavailableReason::Unknown(ref reason) } if reason == "future_probe")
    );
    assert_eq!(serde_json::to_value(decoded).unwrap(), future);
}

/// The windowed budget on the wire: the same count and cap, plus the span they
/// are counted over. Pinned as its own case because the two shapes mean
/// different things -- "2 of 3 crashes ever" vs "2 of 3 in the last ten
/// minutes" -- and a reader that cannot see which one it has will read a
/// recovered module as a nearly-dead one.
fn supervisor_entry_with_restart_window() -> SupervisorEntry {
    supervisor_entry()
        .with_restart_window_secs(Some(600))
        // Deliberately unlike the built-in 30_000/100/30_000 policy so this
        // golden cannot be satisfied by reporting defaults instead of the
        // parsed policy the supervisor is running.
        .with_drain_timeout_ms(Some(4_321))
        .with_restart_backoff_ms(Some(257))
        .with_restart_max_backoff_ms(Some(9_876))
}

/// A lifetime count is an additive fact: new peers preserve it exactly, while
/// an old payload keeps its honest "unknown" state rather than asserting zero.
#[test]
fn supervisor_entry_lifetime_restarts_round_trips_and_old_wire_stays_unknown() {
    let mut entry = supervisor_entry();
    entry.lifetime_restarts = Some(5);

    let encoded = serde_json::to_value(&entry).expect("supervisor entry serializes");
    assert_eq!(encoded["lifetime_restarts"], 5);
    let decoded: SupervisorEntry = serde_json::from_value(encoded).expect("new wire decodes");
    assert_eq!(decoded.lifetime_restarts, Some(5));

    let old_wire = r#"{
        "module_id":"aft-tools",
        "state":"running",
        "enabled":true,
        "live":true,
        "health":"degraded"
    }"#;
    let old_entry: SupervisorEntry = serde_json::from_str(old_wire).expect("old wire decodes");
    assert_eq!(old_entry.lifetime_restarts, None);
}

/// Effective timing policy is additive: new peers preserve each value, while
/// an older payload keeps all three values honestly unknown and omits their keys.
#[test]
fn supervisor_entry_policy_fields_round_trip_and_old_wire_stays_unknown() {
    let entry = supervisor_entry_with_restart_window();

    let encoded = serde_json::to_value(&entry).expect("supervisor entry serializes");
    assert_eq!(encoded["drain_timeout_ms"], 4_321);
    assert_eq!(encoded["restart_backoff_ms"], 257);
    assert_eq!(encoded["restart_max_backoff_ms"], 9_876);
    let decoded: SupervisorEntry = serde_json::from_value(encoded).expect("new wire decodes");
    assert_eq!(decoded.drain_timeout_ms, Some(4_321));
    assert_eq!(decoded.restart_backoff_ms, Some(257));
    assert_eq!(decoded.restart_max_backoff_ms, Some(9_876));

    let old_wire = serde_json::to_value(supervisor_entry()).expect("old wire serializes");
    for field in [
        "drain_timeout_ms",
        "restart_backoff_ms",
        "restart_max_backoff_ms",
    ] {
        assert!(
            old_wire.get(field).is_none(),
            "older-daemon shape must omit {field}: {old_wire}"
        );
    }
    let decoded: SupervisorEntry = serde_json::from_value(old_wire).expect("old wire decodes");
    assert_eq!(decoded.drain_timeout_ms, None);
    assert_eq!(decoded.restart_backoff_ms, None);
    assert_eq!(decoded.restart_max_backoff_ms, None);
}

#[test]
fn supervisor_entry_retry_is_optional_and_preserves_old_bytes() {
    let old_wire = include_str!("golden/supervisor_entry.json");
    let entry: SupervisorEntry = serde_json::from_str(old_wire).unwrap();
    assert_eq!(entry.next_retry_at_ms, None);
    let old_value: serde_json::Value = serde_json::from_str(old_wire).unwrap();
    assert_eq!(serde_json::to_value(&entry).unwrap(), old_value);
    let new_entry = entry.with_next_retry_at_ms(Some(1_700_000_000_123));
    let new_wire = serde_json::to_string(&new_entry).unwrap();
    let decoded: SupervisorEntry = serde_json::from_str(&new_wire).unwrap();
    assert_eq!(decoded.next_retry_at_ms, Some(1_700_000_000_123));
}

/// A payload with no `protocol` key comes from a daemon that had only one kind
/// of module, and `subc` is exactly what it meant. The default is what keeps
/// every already-deployed reader and every already-written payload valid; without
/// it, the first daemon to grow this field would make every older `supervisor.list`
/// response undecodable.
#[test]
fn supervisor_entry_without_a_protocol_key_decodes_as_a_subc_module() {
    let without_protocol = r#"{
        "module_id":"aft-tools",
        "state":"running",
        "enabled":true,
        "live":true,
        "health":"degraded"
    }"#;

    let decoded: SupervisorEntry =
        serde_json::from_str(without_protocol).expect("a payload with no protocol key decodes");

    assert_eq!(decoded.protocol, ModuleProtocol::Subc);
}

/// The two protocols must be distinguishable ON THE WIRE, not just in Rust: a
/// reader deciding whether `live: true` means "serving requests" or only "the
/// process is up" has nothing else to read.
#[test]
fn supervisor_entry_carries_the_declared_protocol_verbatim() {
    let subc = serde_json::to_value(supervisor_entry()).expect("entry serializes");
    assert_eq!(subc["protocol"], "subc");

    let none_entry = supervisor_entry().with_protocol(ModuleProtocol::None);
    let encoded = serde_json::to_value(&none_entry).expect("entry serializes");
    assert_eq!(encoded["protocol"], "none");

    let decoded: SupervisorEntry = serde_json::from_value(encoded).expect("round trip decodes");
    assert_eq!(decoded.protocol, ModuleProtocol::None);
}

/// A daemon that predates the windowed budget must stay decodable, and its
/// missing window must read as unknown rather than as some invented span. A
/// defaulted `0` would claim "no window", which is the one value that means an
/// unlimited budget -- the opposite of what an old daemon actually did.
#[test]
fn supervisor_entry_restart_window_round_trips_and_old_wire_stays_unknown() {
    let entry = supervisor_entry_with_restart_window();

    let encoded = serde_json::to_value(&entry).expect("supervisor entry serializes");
    assert_eq!(encoded["restart_window_secs"], 600);
    let decoded: SupervisorEntry = serde_json::from_value(encoded).expect("new wire decodes");
    assert_eq!(decoded.restart_window_secs, Some(600));

    let windowless = serde_json::to_value(supervisor_entry()).expect("supervisor entry serializes");
    assert!(
        windowless.get("restart_window_secs").is_none(),
        "an absent window must not be serialized: {windowless}"
    );
    let decoded: SupervisorEntry = serde_json::from_value(windowless).expect("old shape decodes");
    assert_eq!(decoded.restart_window_secs, None);
}

/// Resource readings are additive: a daemon that predates them sends no key,
/// and that must decode as "not reported", never as a reading of zero bytes
/// and zero CPU time, which would claim an idle module.
#[test]
fn supervisor_entry_without_resources_decodes_as_absent_not_zero() {
    let old_wire = serde_json::to_value(supervisor_entry()).expect("old wire serializes");
    assert!(
        old_wire.get("resources").is_none(),
        "older-daemon shape must omit resources: {old_wire}"
    );
    let decoded: SupervisorEntry = serde_json::from_value(old_wire).expect("old wire decodes");
    assert_eq!(decoded.resources, None);

    let unavailable = supervisor_entry().with_resources(Some(ChildResourceUsage::Unavailable {
        reason: ChildResourceUnavailableReason::Unreadable,
    }));
    let encoded = serde_json::to_value(&unavailable).expect("entry serializes");
    assert_eq!(
        encoded["resources"],
        serde_json::json!({"status": "unavailable", "reason": "unreadable"})
    );
    let decoded: SupervisorEntry = serde_json::from_value(encoded).expect("round trip decodes");
    assert_eq!(decoded.resources, unavailable.resources);
}

fn supervisor_health_entry() -> SupervisorHealthEntry {
    SupervisorHealthEntry {
        module_id: "aft-tools".to_string(),
        status: SupervisorHealthStatus::Degraded,
        detail: Some("warming model".to_string()),
        summary: None,
        metrics: Some(serde_json::json!({"queue_depth": 3})),
        consecutive_failures: 0,
        late_answer_count: 2,
        last_late_answer_latency_ms: Some(8_000),
        last_action: Some("report".to_string()),
        last_action_ms: Some(1_700_000_000_100),
        last_probe_ms: Some(1_700_000_000_050),
    }
}

fn health_summary() -> String {
    "Tools are still starting, so the first call may be slow. Run `ck health aft-tools`."
        .to_string()
}

fn provider_roles() -> Vec<ProviderRole> {
    vec![
        ProviderRole::ToolProvider {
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
        },
        ProviderRole::PipelineStage {
            stage: PipelineStageKind::Transform,
            applies_to: PipelineAppliesTo {
                provider: "anthropic".to_string(),
                model: "claude".to_string(),
            },
            interface: "proxy-transform-v1".to_string(),
            declares_frozen_floor: true,
            needs_signals: vec!["route.status".to_string()],
            conformance_class: "lossless".to_string(),
        },
        ProviderRole::ManagementSurface {
            operations: vec![ManagementOperation {
                name: "memory.list".to_string(),
                kind: ManagementOperationKind::Query,
                description: Some(
                    "List stored memory items and return their identifiers and metadata."
                        .to_string(),
                ),
            }],
            config_schema: serde_json::json!({"type": "object"}),
            observability: vec![ObservabilitySurface {
                name: "memory.stats".to_string(),
                kind: ObservabilityKind::Snapshot,
            }],
            identity_scope: vec![IdentityScope::Project],
            concurrency: Concurrency::ModuleManaged,
        },
        ProviderRole::InternalService {
            service_id: "llm".to_string(),
            transport: InternalTransport::Bulk,
            agent_facing: true,
            operations: vec!["llm.complete".to_string()],
        },
    ]
}

/// The pre-reason census wire stays decodable: an older daemon omits
/// `drain_reason` entirely, and the field resolves to None rather than failing
/// the row. Pinned as a JSON literal because the shared golden file mirrors the
/// NEW handler's output — this is the arm that file can no longer carry.
#[test]
fn a_census_route_without_a_drain_reason_still_decodes() {
    let old_wire =
        r#"{"consumer":{"kind":"direct","connection_id":7},"age_ms":12,"draining":true}"#;
    let route: SupervisorRoute = serde_json::from_str(old_wire).expect("old census wire decodes");
    assert!(route.draining);
    assert_eq!(route.drain_reason, None);
    assert_eq!(route.opener, None);
    // And absence round-trips: a None reason must not appear on the wire, so a
    // new consumer relaying an old daemon's census cannot invent the field.
    let reserialized = serde_json::to_string(&route).expect("serializes");
    assert!(
        !reserialized.contains("drain_reason"),
        "absent reason must stay absent: {reserialized}"
    );
    assert!(!reserialized.contains("opener"));

    let mut future_wire: serde_json::Value = serde_json::from_str(old_wire).unwrap();
    future_wire["future_field"] = serde_json::json!(true);
    assert_eq!(
        serde_json::from_value::<SupervisorRoute>(future_wire).unwrap(),
        route
    );
}

#[test]
fn supervisor_spawn_event_forward_skew_ignores_unknown_fields() {
    let event: SpawnEvent = serde_json::from_value(serde_json::json!({
        "cursor": {
            "daemon_incarnation": "0123456789abcdef0123456789abcdef",
            "seq": 12
        },
        "kind": "exited",
        "module_id": "nats",
        "spawn_generation": 3,
        "pid": 4242,
        "exit_signal": 9,
        "future_fact": { "schema": 2 }
    }))
    .expect("unknown event fields are forward compatible");

    assert_eq!(event.cursor, spawn_cursor(12));
    assert_eq!(event.kind, SpawnEventKind::Exited);
    assert_eq!(event.exit_code, None);
    assert_eq!(event.exit_signal, Some(9));
}

#[test]
fn registration_declaration_provenance_golden_preserves_optional_companion_keys() {
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "golden/supervisor_registration_declaration.json"
    ))
    .unwrap();
    let legacy: subc_control::SupervisorModuleProvenance =
        serde_json::from_value(golden.clone()).unwrap();
    let extension = subc_control::SupervisorModuleProvenanceExt::read_from(&golden).unwrap();
    let mut written = serde_json::to_value(legacy).unwrap();
    extension.write_to(&mut written).unwrap();
    assert_eq!(written, golden);
}
