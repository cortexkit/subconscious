use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use serde_json::{json, Value};
use subc_client_rs::{
    async_trait,
    config::{ConfigStatus, ConfigView},
    HandlerOutcome, ModuleHandler, RouteBindRequest, RouteHandle,
};
use subc_protocol::{BindIdentity, ErrorBody, Principal, RouteTarget};
use tokio_util::sync::CancellationToken;

use crate::{
    adapter::{
        AdapterHandler, CredentialResolutionError, CredentialResolver, ForwardedResponse,
        LifecycleSettings, PayloadKind,
    },
    registry::{parse_document, ServerRegistry},
    settings::MODULE_ID,
};

fn plexus() -> Principal {
    Principal::Reserved {
        module_id: "plexus".to_string(),
    }
}

async fn bind(handler: &AdapterHandler, route: RouteHandle, principal: Option<Principal>) {
    let mut request = RouteBindRequest::new(
        route,
        RouteTarget::ManagementSurface {
            module_id: MODULE_ID.to_string(),
        },
        // All the callers claim the same untrusted identity, including those refused.
        BindIdentity::new("plexus", "server-entry-test"),
    );
    request.principal = principal;
    handler.on_bind(&request).await;
}

fn request(server: &str) -> Value {
    json!({"op":"mcp.server_entry", "server":server})
}

async fn call(handler: &AdapterHandler, route: RouteHandle, request: Value) -> HandlerOutcome {
    call_bytes(handler, route, &serde_json::to_vec(&request).unwrap()).await
}

async fn call_bytes(handler: &AdapterHandler, route: RouteHandle, body: &[u8]) -> HandlerOutcome {
    handler
        .dispatch_route(Some(route), body, CancellationToken::new())
        .await
}

fn success(outcome: HandlerOutcome) -> Value {
    let HandlerOutcome::Response(body) = outcome else {
        panic!("expected a Response frame, got {outcome:?}");
    };
    serde_json::from_slice(&body).unwrap()
}

async fn apply(handler: &AdapterHandler, settings: &str) {
    handler
        .config_apply(ConfigView::new(
            1,
            serde_json::from_str(settings).unwrap(),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        ))
        .await
        .unwrap();
}

impl AdapterHandler {
    pub(crate) async fn server_entry_for_test(&self, server: &str) -> Value {
        let route = RouteHandle::detached(1, 1);
        bind(self, route, Some(plexus())).await;
        let outcome = call(self, route, request(server)).await;
        self.on_route_gone(&route).await;
        success(outcome)
    }
}

const SAMPLE_SETTINGS: &str = r#"{"servers":{
    "no-cwd":{"command":"mcp-example"},
    "credential-ref":{"command":"mcp-example","args":["--stdio"],"env":{"TOKEN":{"credential_ref":{"vault_ref":"example-token"}}}},
    "plain-value":{"command":"mcp-example","cwd":"/example/project","env":{"MODE":{"value":"preview"}}}
}}"#;

fn check_vector(name: &str, body: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/mcp-server-entry-v1")
        .join(format!("{name}.json"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, body).unwrap();
    } else {
        assert_eq!(body, fs::read(&path).unwrap(), "bytes changed: {name}");
    }
}

#[tokio::test]
async fn server_entry_vectors_match_handler_bytes() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    apply(&handler, SAMPLE_SETTINGS).await;
    let admitted = RouteHandle::detached(1, 1);
    let refused = RouteHandle::detached(2, 1);
    bind(&handler, admitted, Some(plexus())).await;
    bind(&handler, refused, Some(Principal::Direct)).await;
    for (name, route, server) in [
        ("no-cwd", admitted, "no-cwd"),
        ("credential-ref", admitted, "credential-ref"),
        ("plain-value", admitted, "plain-value"),
        ("server-not-configured", admitted, "missing"),
        ("caller-refused", refused, "credential-ref"),
    ] {
        let body = match call(&handler, route, request(server)).await {
            HandlerOutcome::Response(body) => body,
            HandlerOutcome::Error { code, message } => {
                serde_json::to_vec(&ErrorBody::new(code, message)).unwrap()
            }
            outcome => panic!("unexpected outcome for {name}: {outcome:?}"),
        };
        check_vector(name, &body);
    }
}

fn server_list_settings() -> String {
    let mut settings: Value = serde_json::from_str(SAMPLE_SETTINGS).unwrap();
    settings["servers"]
        .as_object_mut()
        .unwrap()
        .remove("no-cwd");
    settings["servers"]["credential-ref"]["disabled"] = json!(true);
    settings.to_string()
}

#[tokio::test]
async fn server_list_vectors_match_handler_bytes() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    let admitted = RouteHandle::detached(1, 1);
    let refused = RouteHandle::detached(2, 1);
    bind(&handler, admitted, Some(plexus())).await;
    bind(&handler, refused, Some(Principal::Direct)).await;

    let list = br#"{"op":"mcp.server_list"}"#;
    let extra_field = br#"{"op":"mcp.server_list","server":"plain-value"}"#;
    check_vector("server-list-request", list);
    check_vector("server-list-extra-field-request", extra_field);

    let empty = call_bytes(&handler, admitted, list).await;
    apply(&handler, &server_list_settings()).await;
    let populated = call_bytes(&handler, admitted, list).await;
    for (name, outcome) in [("server-list-empty", empty), ("server-list", populated)] {
        let HandlerOutcome::Response(body) = outcome else {
            panic!("expected a Response frame for {name}, got {outcome:?}");
        };
        check_vector(name, &body);
    }

    let outcome = call_bytes(&handler, admitted, extra_field).await;
    let HandlerOutcome::ErrorWithDetail {
        code,
        message,
        detail,
    } = outcome
    else {
        panic!("expected an Error frame with detail, got {outcome:?}");
    };
    let error = ErrorBody {
        code,
        message,
        detail: Some(detail),
    };
    check_vector(
        "server-list-extra-field",
        &serde_json::to_vec(&error).unwrap(),
    );

    let outcome = call_bytes(&handler, refused, list).await;
    let HandlerOutcome::Error { code, message } = outcome else {
        panic!("expected an Error frame, got {outcome:?}");
    };
    let error = ErrorBody::new(code, message);
    check_vector(
        "server-list-caller-refused",
        &serde_json::to_vec(&error).unwrap(),
    );
}

#[tokio::test]
async fn server_entry_digest_ignores_access_and_folders() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    apply(&handler, r#"{"servers":{"demo":{"command":"mcp-example","access":"folders_internet","folders":["/home/demo/a","/home/demo/b"]}}}"#).await;
    let before = handler.server_entry_for_test("demo").await;
    apply(&handler, r#"{"servers":{"demo":{"command":"mcp-example","access":"folders_offline","folders":["/home/demo/a","/home/demo/b"]}}}"#).await;
    let narrower_access = handler.server_entry_for_test("demo").await;
    assert_eq!(
        narrower_access["server_digest"], before["server_digest"],
        "narrowing Access must not change the digest"
    );
    apply(&handler, r#"{"servers":{"demo":{"command":"mcp-example","access":"folders_offline","folders":["/home/demo/a"]}}}"#).await;
    let fewer_folders = handler.server_entry_for_test("demo").await;
    assert_eq!(
        fewer_folders["server_digest"], before["server_digest"],
        "removing a folder must not change the digest"
    );
    assert_eq!(
        fewer_folders["entry"],
        json!({"command":"mcp-example","args":[],"env":{}})
    );
}

#[tokio::test]
async fn server_entry_digest_is_canonical_and_omits_unset_cwd() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    apply(&handler, r#"{"servers":{"demo":{"env":{"Z":{"value":"two"},"A":{"value":"one"}},"command":"mcp-example","args":["--stdio","demo"]}}}"#).await;
    let first = handler.server_entry_for_test("demo").await;
    assert_eq!(
        first["server_digest"],
        "173c3d5fd426217005292b31b5b474d2682d4d74eb8a8e4e8aa5c486f560d6bc"
    );
    assert!(first["entry"].get("cwd").is_none());

    apply(&handler, r#"{"servers":{"demo":{"args":["--stdio","demo"],"command":"mcp-example","env":{"A":{"value":"one"},"Z":{"value":"two"}}}}}"#).await;
    assert_eq!(handler.server_entry_for_test("demo").await, first);

    apply(&handler, r#"{"servers":{"demo":{"args":["--stdio","demo"],"command":"mcp-example","cwd":"/example/project","env":{"A":{"value":"one"},"Z":{"value":"two"}}}}}"#).await;
    let with_cwd = handler.server_entry_for_test("demo").await;
    assert_eq!(with_cwd["entry"]["cwd"], "/example/project");
    assert_ne!(with_cwd["server_digest"], first["server_digest"]);
}

#[tokio::test]
async fn server_entry_admits_only_the_attested_principal_for_the_live_route() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    apply(&handler, SAMPLE_SETTINGS).await;
    let admitted = RouteHandle::detached(1, 1);
    bind(&handler, admitted, Some(plexus())).await;
    assert!(matches!(
        call(&handler, admitted, request("no-cwd")).await,
        HandlerOutcome::Response(_)
    ));

    for (index, principal) in [
        None,
        Some(Principal::Direct),
        Some(Principal::Unverified),
        Some(Principal::Reserved {
            module_id: "different-module".to_string(),
        }),
    ]
    .into_iter()
    .enumerate()
    {
        // Reusing the channel must not inherit admission from its previous route binding.
        let route = RouteHandle::detached(1, 2 + index as u32);
        bind(&handler, route, principal).await;
        let claimed = json!({"op":"mcp.server_entry", "server":"no-cwd", "principal":{"kind":"reserved", "module_id":"plexus"}});
        assert!(
            matches!(call(&handler, route, claimed).await, HandlerOutcome::Error { code, .. } if code == "not admitted")
        );
    }
    handler.on_route_gone(&admitted).await;
    assert!(
        matches!(call(&handler, admitted, request("no-cwd")).await, HandlerOutcome::Error { code, .. } if code == "not admitted")
    );
}

#[tokio::test]
async fn server_entry_refusals_name_the_bad_field_or_missing_server() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    let route = RouteHandle::detached(1, 1);
    bind(&handler, route, Some(plexus())).await;
    for (body, field) in [
        (json!({"op":"mcp.server_entry"}), "server"),
        (json!({"op":"mcp.server_entry", "server":42}), "server"),
        (request(""), "server"),
        (request("../other"), "server"),
        (request(&"a".repeat(65)), "server"),
        (
            json!({"op":"mcp.server_entry", "server":"missing", "command":"not-used"}),
            "params",
        ),
    ] {
        let outcome = call(&handler, route, body).await;
        assert!(
            matches!(outcome, HandlerOutcome::ErrorWithDetail { code, detail, .. } if code == "invalid_params" && detail == json!({"field":field}))
        );
    }
    assert!(
        matches!(call(&handler, route, request("missing")).await, HandlerOutcome::Error { code, .. } if code == "server_not_configured")
    );
}

const SECRET: &str = "secret-returned-only-by-the-resolver";

#[derive(Default)]
struct TestResolver(AtomicUsize);

#[async_trait]
impl CredentialResolver for TestResolver {
    async fn resolve(&self, _: &str) -> Result<String, CredentialResolutionError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(SECRET.to_string())
    }
}

#[tokio::test]
async fn server_entry_returns_the_reference_without_resolving_or_spawning() {
    let resolver = Arc::new(TestResolver::default());
    let (registry, warnings) = parse_document(Path::new("fixture.jsonc"), SAMPLE_SETTINGS).unwrap();
    assert!(warnings.is_empty());
    let handler = AdapterHandler::with_resolver_in_data_dir(
        registry,
        resolver.clone(),
        LifecycleSettings::default(),
        PathBuf::new(),
    );
    let reply = handler.server_entry_for_test("credential-ref").await;
    assert!(!reply.to_string().contains(SECRET));
    assert_eq!(
        reply["entry"]["env"],
        json!({"TOKEN":{"credential_ref":{"vault_ref":"example-token"}}})
    );
    assert_eq!(resolver.0.load(Ordering::Relaxed), 0);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}

#[tokio::test]
async fn server_list_is_sorted_and_uses_server_entry_digests() {
    let resolver = Arc::new(TestResolver::default());
    let (registry, warnings) =
        parse_document(Path::new("fixture.jsonc"), &server_list_settings()).unwrap();
    assert!(warnings.is_empty());
    let handler = AdapterHandler::with_resolver_in_data_dir(
        registry,
        resolver.clone(),
        LifecycleSettings::default(),
        PathBuf::new(),
    );
    let route = RouteHandle::detached(2, 1);
    bind(&handler, route, Some(plexus())).await;
    let listed = success(call(&handler, route, json!({"op":"mcp.server_list"})).await);
    let disabled = handler.server_entry_for_test("credential-ref").await;
    let enabled = handler.server_entry_for_test("plain-value").await;
    assert_eq!(
        listed,
        json!({"servers":[
            {"server":"credential-ref", "server_digest":disabled["server_digest"], "disabled":true},
            {"server":"plain-value", "server_digest":enabled["server_digest"], "disabled":false},
        ]})
    );
    assert_eq!(resolver.0.load(Ordering::Relaxed), 0);
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}

#[tokio::test]
async fn server_list_accepts_only_op_on_attested_routes() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    let route = RouteHandle::detached(1, 1);
    bind(&handler, route, Some(plexus())).await;
    let claimed =
        json!({"op":"mcp.server_list", "principal":{"kind":"reserved", "module_id":"plexus"}});
    assert!(matches!(
        call(&handler, route, claimed.clone()).await,
        HandlerOutcome::ErrorWithDetail { code, detail, .. }
            if code == "invalid_params" && detail == json!({"field":"params"})
    ));

    for (index, principal) in [
        None,
        Some(Principal::Direct),
        Some(Principal::Reserved {
            module_id: "different-module".to_string(),
        }),
    ]
    .into_iter()
    .enumerate()
    {
        let other = RouteHandle::detached(1, 2 + index as u32);
        bind(&handler, other, principal).await;
        assert!(matches!(
            call(&handler, other, claimed.clone()).await,
            HandlerOutcome::Error { code, message }
                if code == "not admitted" && message == "mcp.server_list answers only reserved:plexus"
        ));
    }
}

/// Success envelopes have no fixed key order, so compare them as JSON values. The
/// sample file holds the RFC 8785 canonical bytes.
fn check_json_vector(name: &str, body: &[u8]) {
    let reply: Value = serde_json::from_slice(body).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../vectors/mcp-server-entry-v1")
        .join(format!("{name}.json"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        fs::write(&path, serde_jcs::to_vec(&reply).unwrap()).unwrap();
    } else {
        let sample: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(reply, sample, "reply changed: {name}");
    }
}

fn error_bytes(name: &str, outcome: HandlerOutcome) -> Vec<u8> {
    let HandlerOutcome::ErrorWithDetail {
        code,
        message,
        detail,
    } = outcome
    else {
        panic!("expected an Error frame with detail for {name}, got {outcome:?}");
    };
    serde_json::to_vec(&ErrorBody {
        code,
        message,
        detail: Some(detail),
    })
    .unwrap()
}

#[tokio::test]
async fn expect_digest_vectors_match_handler_bytes() {
    let handler = AdapterHandler::new(ServerRegistry::default());
    apply(&handler, SAMPLE_SETTINGS).await;
    let reviewed = handler.server_entry_for_test("plain-value").await["server_digest"]
        .as_str()
        .unwrap()
        .to_string();
    // A seeded discovery cache gives the accepted request a reply that needs no child.
    let server = handler.registry.read().unwrap()["plain-value"].clone();
    let answer = ForwardedResponse {
        kind: PayloadKind::Result,
        payload: json!({"tools":[{"name":"example"}]}),
        observed_at_ms: 1_700_000_000_000,
        spawn_elapsed_ms: None,
        tools_revision: 0,
    };
    assert!(server.keep_tools(None, &answer, &handler.cache_bytes, (handler.tools_clock)()));
    let route = RouteHandle::detached(1, 1);
    // Spelled out so the sample bytes keep one key order whatever serde_json features
    // the workspace enables.
    let guarded = |digest: &str| {
        format!(r#"{{"expect_digest":"{digest}","op":"tools/list","payload":{{"method":"tools/list"}},"server":"plain-value"}}"#)
            .into_bytes()
    };
    let request = guarded(&reviewed);
    let malformed = guarded(&reviewed.to_ascii_uppercase());
    check_vector("expect-digest-request", &request);
    check_vector("expect-digest-malformed-request", &malformed);

    let HandlerOutcome::Response(accepted) = call_bytes(&handler, route, &request).await else {
        panic!("the reviewed digest must be accepted");
    };
    check_json_vector("expect-digest-accepted", &accepted);
    let refused = call_bytes(&handler, route, &malformed).await;
    check_vector(
        "expect-digest-malformed",
        &error_bytes("malformed", refused),
    );

    // The same request after the reviewed entry's plain value changes.
    let mut changed: Value = serde_json::from_str(SAMPLE_SETTINGS).unwrap();
    changed["servers"]["plain-value"]["env"]["MODE"]["value"] = json!("release");
    apply(&handler, &changed.to_string()).await;
    let refused = call_bytes(&handler, route, &request).await;
    check_vector("expect-digest-stale", &error_bytes("stale", refused));
    assert_eq!(handler.metrics().snapshot()["spawns_total"], 0);
}
