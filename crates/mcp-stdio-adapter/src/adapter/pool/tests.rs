use std::{collections::BTreeMap, time::Duration};
#[cfg(unix)]
use std::{path::Path, sync::Arc};

use serde_json::json;

use super::{CacheBytes, ConfiguredServer, ForwardedResponse};
use crate::{
    adapter::PayloadKind,
    constants::{SERVER_TOOLS_CACHE_BYTES, TOOLS_CACHE_BYTES},
    registry::{Access, ServerConfig},
};
#[cfg(unix)]
use crate::{
    adapter::{AdapterHandler, LifecycleSettings, RejectingCredentialResolver},
    registry::parse_document,
};
#[cfg(unix)]
use subc_client_rs::HandlerOutcome;

fn config(cache_tools_list: bool) -> ServerConfig {
    ServerConfig {
        command: "server".into(),
        args: Vec::new(),
        cwd: None,
        access: Access::Full,
        folders: Vec::new(),
        env: BTreeMap::new(),
        idle_ttl_ms: 60_000,
        disabled: false,
        deadline_ms: 30_000,
        frame_ceiling_bytes: 1024,
        cache_tools_list,
    }
}

/// A page of a tools list with `bytes` of text in it.
fn page(bytes: usize) -> ForwardedResponse {
    ForwardedResponse {
        kind: PayloadKind::Result,
        payload: json!({"tools": [], "text": "x".repeat(bytes)}),
        observed_at_ms: 1,
        spawn_elapsed_ms: None,
        tools_revision: 0,
    }
}

#[test]
fn a_servers_pages_are_kept_as_long_as_they_fit() {
    const PAGE: usize = SERVER_TOOLS_CACHE_BYTES / 4;
    let all = CacheBytes::default();
    let server = ConfiguredServer::new("fixture", config(true));
    let keep = |cursor: &str, bytes| {
        server.keep_tools(Some(cursor.into()), &page(bytes), &all, Duration::ZERO)
    };

    assert!(!keep("alone too large", SERVER_TOOLS_CACHE_BYTES));
    // The text around a page takes some room, too.
    for cursor in ["1", "2", "3"] {
        assert!(keep(cursor, PAGE));
    }
    assert!(!keep("4", PAGE));
    assert!(keep("small", 10), "it still fits");
    assert!(keep("2", PAGE), "it takes the place of the older one");
    assert_eq!(server.tools().len(), 4);

    // The page has grown. What was kept of it is out of date.
    assert!(keep("2", PAGE * 2));
    assert!(server.tools().get(&Some("2".into())).is_none());
    assert!(keep("4", PAGE), "there is room again");

    for page in 0.. {
        if !keep(&format!("tiny {page}"), 0) {
            break;
        }
        assert!(
            page < SERVER_TOOLS_CACHE_BYTES / 100,
            "tiny pages have no end"
        );
    }
}

#[test]
fn the_pages_of_all_servers_share_one_limit() {
    const PAGE: usize = SERVER_TOOLS_CACHE_BYTES - 4096;
    let all = CacheBytes::default();
    let servers = (0..TOOLS_CACHE_BYTES / SERVER_TOOLS_CACHE_BYTES)
        .map(|_| ConfiguredServer::new("fixture", config(true)))
        .collect::<Vec<_>>();
    for server in &servers {
        assert!(server.keep_tools(None, &page(PAGE), &all, Duration::ZERO));
    }
    let next = ConfiguredServer::new("fixture", config(true));
    assert!(!next.keep_tools(None, &page(PAGE), &all, Duration::ZERO));
    assert_eq!(next.tools().len(), 0);
    // Changed settings replace a server's entry, and its pages go with it.
    drop(servers);
    assert!(next.keep_tools(None, &page(PAGE), &all, Duration::ZERO));
}

/// Requests go through the handler to a server that answers every page.
#[cfg(unix)]
#[tokio::test]
async fn pages_of_the_tools_list_are_kept_only_if_the_cache_is_on() {
    const SERVER: &str = r#"while read -r line; do
        id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
        [ -n "$id" ] || continue
        printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{},"tools":[]}}\n' "$id"
    done"#;
    for (cache_tools_list, kept) in [(false, 0), (true, 3)] {
        let document = json!({"servers": {"fixture": {
            "command": "/bin/sh",
            "args": ["-c", SERVER],
            "cache_tools_list": cache_tools_list,
        }}});
        let (registry, _) =
            parse_document(Path::new("registry.jsonc"), &document.to_string()).unwrap();
        let data = cortexkit_test_support::ScratchDir::new("tools-cache");
        let handler = AdapterHandler::with_resolver_in_data_dir(
            registry,
            Arc::new(RejectingCredentialResolver),
            LifecycleSettings::default(),
            data.join("adapter"),
        );
        for cursor in ["a", "b", "c", "a"] {
            let request = json!({"server": "fixture", "op": "tools/list", "payload": {
                "method": "tools/list", "params": {"cursor": cursor},
            }});
            let answer = handler.route_outcome(request.to_string().as_bytes()).await;
            assert!(matches!(answer, HandlerOutcome::Response(_)), "{answer:?}");
        }
        let server = handler.registry.read().unwrap()["fixture"].clone();
        assert_eq!(server.tools().len(), kept);
        let served = handler.metrics().snapshot()["cache_served_total"].clone();
        assert_eq!(served, u64::from(cache_tools_list));
    }
}
