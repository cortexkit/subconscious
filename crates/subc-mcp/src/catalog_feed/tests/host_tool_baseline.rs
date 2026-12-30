use super::*;
use serde_json::{json, Value};
use subc_protocol::manifest::ModuleManifest;

const EXPECTED_TOOLS: [&str; 6] = [
    "aft_ast_search",
    "aft_callgraph",
    "aft_inspect",
    "aft_outline",
    "aft_search",
    "aft_zoom",
];

fn tagged_catalog_entry() -> CatalogEntry {
    let manifest: ModuleManifest =
        serde_json::from_str(include_str!("tagged-tool-manifest.json")).unwrap();
    CatalogEntry::new(manifest.module_id, manifest.provides, vec![])
        .with_tool_tags(manifest.tool_tags)
}

fn policy(harness: &str, user: Option<&str>, project: Option<&str>) -> GatewayConfig {
    let parse = |doc| parse_managed_config(doc, Path::new("test.jsonc")).unwrap();
    compose_gateway_config(user.map(parse), project.map(parse), harness).0
}

fn exposed_names(entry: &CatalogEntry, config: &GatewayConfig) -> Vec<String> {
    let desired = desired_session_from_catalog(config, std::slice::from_ref(entry)).unwrap();
    let mut names: Vec<_> = desired
        .providers
        .into_iter()
        .flat_map(|provider| {
            provider
                .tools
                .into_iter()
                .map(|tool| tool.exposed_tool.manifest.name)
        })
        .collect();
    names.sort();
    names
}

#[test]
fn outside_apps_hide_groups_even_without_a_known_app_name() {
    let mut entry = tagged_catalog_entry();
    for harness in [
        "claude-code",
        "mcp:claude-code",
        "codex",
        "mcp:codex",
        "cursor",
        "mcp:cursor",
        DEFAULT_HARNESS,
        "mcp:unlisted-test-app",
    ] {
        assert_eq!(
            exposed_names(&entry, &policy(harness, None, None)),
            EXPECTED_TOOLS,
            "{harness}"
        );
    }
    entry
        .tool_tags
        .insert("zoom".into(), vec!["example-2:host_group.future/v2".into()]);
    entry.module_id = "other-provider".into();
    assert_eq!(
        exposed_names(&entry, &policy("claude-code", None, None)).len(),
        5
    );
    entry.tool_tags.clear();
    assert_eq!(
        exposed_names(&entry, &policy("claude-code", None, None)).len(),
        21
    );
}

#[tokio::test(start_paused = true)]
async fn managed_claude_keeps_all_tools_in_its_launcher_scope() {
    let service = FakeService::default();
    replace_catalog(&service, tagged_catalog_entry());
    let (subc, _connection) = connect(&service);
    let config = ConfigSnapshot {
        project_id: None,
        effective: policy("mcp:claude-code", None, None),
    };
    let hello = ShimHello {
        schema: SHIM_SCHEMA_VERSION,
        operation: ShimOperation::default(),
        project_root: std::env::current_dir().unwrap(),
        harness: "mcp:claude-code".into(),
        shim_session_id: "mcp-test-connection".into(),
        instance_token: Some("managed-mcp-test-instance".into()),
    };
    let session = attach_session(&subc, &hello, config).await.unwrap();
    assert_eq!(session.state.exposed_tools().len(), 21);
}

#[test]
fn group_replacement_uses_the_apps_read_group_and_only_user_settings() {
    let entry = tagged_catalog_entry();
    let groups = r#"{"harness":{
      "claude-code":{"replace_groups":["files"]},
      "codex":{"replace_groups":["commands","search","files"]},
      "cursor":{"replace_groups":["files"]}
    }}"#;
    let available = |app, user, project| exposed_names(&entry, &policy(app, user, project));
    let claude = available("mcp:claude-code", Some(groups), None);
    assert!(claude.contains(&"aft_read".into()));
    assert!(claude.contains(&"aft_patch".into()));
    assert!(!claude.contains(&"aft_grep".into()));
    let codex = available("mcp:codex", Some(groups), None);
    assert!(codex.contains(&"aft_read".into()));
    assert!(codex.contains(&"aft_grep".into()));
    assert!(!codex.contains(&"aft_patch".into()));
    assert_eq!(available("mcp:cursor", Some(groups), None), EXPECTED_TOOLS);
    assert_eq!(
        available("mcp:claude-code", None, Some(groups)),
        EXPECTED_TOOLS
    );
    let project = parse_managed_config(groups, Path::new("test.jsonc")).unwrap();
    let (_, notes) = compose_gateway_config(None, Some(project), "mcp:claude-code");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].field, "replace_groups");
}

#[test]
fn global_choices_override_host_tags_but_project_choices_only_narrow() {
    let entry = tagged_catalog_entry();
    let resolved = |user, project| exposed_names(&entry, &policy("mcp:claude-code", user, project));
    let project_grants = r#"{
      "providers":{"aft":{"tools":{"defaultEnabled":true,"overrides":{"read":true}}}},
      "harness":{"claude-code":{"providers":{"aft":{"tools":{"overrides":{"bash":true,"zoom":false}}}}}}
    }"#;
    assert_eq!(resolved(None, Some(project_grants)), EXPECTED_TOOLS[..5]);
    let global_override = r#"{"harness":{"claude-code":{"providers":{"aft":{"tools":{"overrides":{"read":true}}}}}}}"#;
    let mut expected = EXPECTED_TOOLS.to_vec();
    expected.insert(4, "aft_read");
    assert_eq!(resolved(Some(global_override), None), expected);
    let project_deny = r#"{"providers":{"aft":{"tools":{"overrides":{"read":false}}}}}"#;
    assert_eq!(
        resolved(Some(global_override), Some(project_deny)),
        EXPECTED_TOOLS
    );

    for user in [
        r#"{"providers":{"aft":{"tools":{"defaultEnabled":true,"overrides":{"read":false}}}}}"#,
        r#"{"harness":{"claude-code":{"providers":{"aft":{"tools":{"defaultEnabled":true,"overrides":{"read":false}}}}}}}"#,
    ] {
        let names = resolved(Some(user), None);
        assert_eq!(names.len(), 20);
        assert!(names.iter().any(|name| name == "aft_bash"));
        assert!(!names.iter().any(|name| name == "aft_read"));
    }
    let reset = r#"{
      "providers":{"aft":{"tools":{"defaultEnabled":true,"overrides":{"read":true}}}},
      "harness":{"claude-code":{"providers":{"aft":{"enabled":true,"tools":{"defaultEnabled":null,"overrides":{"read":null}}}}}}
    }"#;
    assert_eq!(resolved(Some(reset), None), EXPECTED_TOOLS);
}

fn replace_catalog(service: &FakeService, entry: CatalogEntry) {
    let mut state = service.state();
    state.modules = vec![entry];
    FakeService::publish_catalog_change(&mut state);
}

#[tokio::test(start_paused = true)]
async fn tools_not_offered_are_sorted_omitted_when_empty_and_follow_the_live_catalog() {
    let service = FakeService::default();
    let tagged = tagged_catalog_entry();
    replace_catalog(&service, tagged.clone());
    let (subc, _connection) = connect(&service);
    let session = claude_session(&subc, None).await;
    session.call("aft_inspect", "withheld", false).await;
    let first = service.state().calls[0].1.clone();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../vectors/mcp-tools-not-offered-v1/request.json"
    ))
    .unwrap();
    assert_eq!(first, fixture);
    assert_eq!(
        serde_json::from_value::<ToolCallRequest>(first)
            .unwrap()
            .name,
        "inspect"
    );

    // This no longer hides any tools, but does not require opening a new
    // route or changing the settings of the attached session.
    time::sleep(HOUR).await;
    let mut untagged = tagged;
    untagged.tool_tags.clear();
    replace_catalog(&service, untagged);
    settle().await;
    session.call("aft_inspect", "nothing-withheld", false).await;
    let state = service.state();
    assert_eq!(state.calls[0].0, state.calls[1].0);
    assert!(state.calls[1].1.get("tools_not_offered").is_none());
}

async fn claude_session(subc: &SubcClient, user: Option<&str>) -> HostSession {
    let harness = "mcp:claude-code";
    HostSession::open_configured(
        subc,
        policy(harness, user, None),
        harness,
        None,
        Host::default(),
        ClientLifecycleMode::Initialize,
    )
    .await
}

fn assert_unknown(error: ServiceError, name: &str) {
    match error {
        ServiceError::McpError(error) => {
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert_eq!(error.message, format!("unknown tool '{name}'"));
        }
        other => panic!("expected unknown tool for {name}, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_host_duplicate_cannot_be_called_or_found_by_search() {
    let service = FakeService::default();
    replace_catalog(&service, tagged_catalog_entry());
    let (subc, _connection) = connect(&service);
    let full = claude_session(&subc, None).await;
    assert_eq!(full.tools().await, EXPECTED_TOOLS);
    for name in ["aft_read", "aft_does_not_exist"] {
        assert_unknown(
            full.client
                .peer()
                .call_tool(CallToolRequestParams::new(name))
                .await
                .unwrap_err(),
            name,
        );
    }

    let search = claude_session(&subc, Some(r#"{"surfaceMode":"search"}"#)).await;
    assert_eq!(search.tools().await, ["tools_invoke", "tools_search"]);
    let peer = search.client.peer();
    let query = serde_json::from_value(json!({"query": "aft_", "limit": 21})).unwrap();
    let found = peer
        .call_tool(CallToolRequestParams::new("tools_search").with_arguments(query))
        .await
        .unwrap();
    let text = &found.content[0].as_text().unwrap().text;
    let found: Vec<Value> = serde_json::from_str(text).unwrap();
    let mut names: Vec<_> = found
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, EXPECTED_TOOLS);
    for name in ["aft_read", "aft_does_not_exist"] {
        let args = serde_json::from_value(json!({"name": name})).unwrap();
        assert_unknown(
            peer.call_tool(CallToolRequestParams::new("tools_invoke").with_arguments(args))
                .await
                .unwrap_err(),
            name,
        );
    }
    assert!(service.state().calls.is_empty());
}

#[tokio::test(start_paused = true)]
async fn live_tags_are_reapplied_to_frozen_settings_without_spurious_notices() {
    let service = FakeService::default();
    let tagged = tagged_catalog_entry();
    let mut entry = tagged.clone();
    entry.tool_tags.remove("read");
    entry.tool_tags.remove("conflicts");
    replace_catalog(&service, entry.clone());
    let (subc, _connection) = connect(&service);
    let session = claude_session(
        &subc,
        Some(r#"{"providers":{"aft":{"tools":{"overrides":{"conflicts":{"mode":"ack_only"}}}}}}"#),
    )
    .await;
    let allowed = claude_session(
        &subc,
        Some(r#"{"providers":{"aft":{"tools":{"overrides":{"read":true,"conflicts":true}}}}}"#),
    )
    .await;
    let initial = session.tools().await;
    assert_eq!(initial, allowed.tools().await);
    assert!(initial.iter().any(|name| name == "aft_read"));
    assert!(initial.iter().any(|name| name == "aft_conflicts"));
    session.call("aft_conflicts", "before-tag", false).await;
    assert!(
        service.state().calls.is_empty(),
        "the acknowledged call did not go to the provider"
    );

    time::sleep(HOUR).await;
    entry
        .tool_tags
        .insert("zoom".into(), vec!["example:detail/v1".into()]);
    let before = service.lists();
    replace_catalog(&service, entry);
    settle().await;
    assert_eq!(service.lists(), before + 1);
    assert_eq!(session.tool_changes(), 0);
    assert_eq!(allowed.tool_changes(), 0);

    time::sleep(HOUR).await;
    replace_catalog(&service, tagged);
    settle().await;
    assert_eq!(session.tools().await, EXPECTED_TOOLS);
    assert_eq!(session.tool_changes(), 1);
    assert_eq!(allowed.tools().await, initial);
    assert_eq!(allowed.tool_changes(), 0);
    for name in ["aft_read", "aft_conflicts"] {
        assert_unknown(
            session
                .client
                .peer()
                .call_tool(CallToolRequestParams::new(name))
                .await
                .unwrap_err(),
            name,
        );
    }
}
