use super::*;
use serde_json::{json, Value};
use subc_protocol::manifest::ModuleManifest;

const EXPECTED_TOOLS: [&str; 7] = [
    "aft_ast_replace",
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
fn only_the_named_apps_hide_tools_that_duplicate_their_own() {
    let mut entry = tagged_catalog_entry();
    for harness in [
        "claude-code",
        "mcp:claude-code",
        "codex",
        "mcp:codex",
        "cursor",
        "mcp:cursor",
    ] {
        assert_eq!(
            exposed_names(&entry, &policy(harness, None, None)),
            EXPECTED_TOOLS,
            "{harness}"
        );
    }
    for harness in ["", DEFAULT_HARNESS, "mcp:opencode", "codex-preview"] {
        assert_eq!(
            exposed_names(&entry, &policy(harness, None, None)).len(),
            21,
            "{harness}"
        );
    }
    entry.tool_tags.get_mut("read").unwrap()[1] = "example-2:stands_in.file.read/v12".into();
    entry
        .tool_tags
        .insert("zoom".into(), vec!["example-2:host_basics.extra/v2".into()]);
    assert_eq!(
        exposed_names(&entry, &policy("claude-code", None, None)),
        EXPECTED_TOOLS
    );
    entry.tool_tags.clear();
    assert_eq!(
        exposed_names(&entry, &policy("claude-code", None, None)).len(),
        21
    );
}

#[test]
fn global_choices_override_host_tags_but_project_choices_only_narrow() {
    let entry = tagged_catalog_entry();
    let resolved = |user, project| exposed_names(&entry, &policy("mcp:claude-code", user, project));
    let project_grants = r#"{
      "providers":{"aft":{"tools":{"defaultEnabled":true,"overrides":{"read":true}}}},
      "harness":{"claude-code":{"providers":{"aft":{"tools":{"overrides":{"bash":true,"zoom":false}}}}}}
    }"#;
    assert_eq!(resolved(None, Some(project_grants)), EXPECTED_TOOLS[..6]);
    let global_override = r#"{"harness":{"claude-code":{"providers":{"aft":{"tools":{"overrides":{"read":true}}}}}}}"#;
    let mut expected = EXPECTED_TOOLS.to_vec();
    expected.insert(5, "aft_read");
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
