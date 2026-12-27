use std::{path::Path, time::Duration};

use serde_json::{json, Value};

use super::{capabilities_of, is_absolute, watch_request, Capabilities};
use crate::{
    adapter::{AdapterHandler, ForwardedResponse, PayloadKind},
    registry::parse_document,
};

fn capabilities(annotations: &[Value]) -> Option<Capabilities> {
    let tools: Vec<_> = annotations
        .iter()
        .map(|hints| json!({"name": "tool", "annotations": hints}))
        .collect();
    capabilities_of(&tools.iter().collect::<Vec<_>>())
}

#[test]
fn the_highest_risk_is_named_only_when_every_tool_settles_it() {
    let read = json!({"readOnlyHint": true});
    let write = json!({"readOnlyHint": false, "destructiveHint": false});
    let destructive = json!({"readOnlyHint": false, "destructiveHint": true});
    let vague = json!({"readOnlyHint": false});
    for (tools, reads, writes, highest_risk) in [
        (vec![], 0, 0, None),
        (vec![&read], 1, 0, Some("read")),
        (vec![&read, &write], 1, 1, Some("write")),
        (vec![&write, &destructive], 0, 2, Some("destructive")),
        (vec![&write, &vague], 0, 2, None),
        (vec![&vague, &destructive], 0, 2, Some("destructive")),
    ] {
        let tools: Vec<_> = tools.into_iter().cloned().collect();
        let expected = Capabilities {
            reads,
            writes,
            highest_risk,
        };
        assert_eq!(capabilities(&tools), Some(expected), "{tools:?}");
    }
    // One tool that doesn't say whether it only reads makes both counts wrong.
    assert_eq!(capabilities(&[read, json!({"title": "Tool"})]), None);
}

#[test]
fn a_working_folder_is_absolute_on_either_system() {
    for absolute in ["/srv", r"C:\work", "c:/work", r"\\server\share"] {
        assert!(is_absolute(absolute), "{absolute}");
    }
    for relative in ["", "work", "./work", "C:work", "~/work"] {
        assert!(!is_absolute(relative), "{relative}");
    }
}

#[test]
fn only_a_request_for_a_watch_is_taken_for_one() {
    for watch in [
        r#"{"op":"connectors.watch"}"#,
        r#"{"method":"connectors.watch","params":{}}"#,
    ] {
        assert!(watch_request(watch.as_bytes()).is_some(), "{watch}");
    }
    for other in [
        r#"{"op":"connectors.list"}"#,
        r#"{"op":"tools/call","payload":{"method":"connectors.watch"}}"#,
        r#""connectors.watch""#,
        "connectors.watch",
    ] {
        assert!(watch_request(other.as_bytes()).is_none(), "{other}");
    }
}

#[test]
fn reading_an_expired_row_only_notifies_once() {
    let (registry, _) = parse_document(
        Path::new("registry.jsonc"),
        r#"{"servers":{"fixture":{"command":"fixture"}}}"#,
    )
    .unwrap();
    let day = Duration::from_secs(86_400);
    let handler = AdapterHandler::new(registry).with_tools_cache_clock(move || day);
    let server = handler.registry.read().unwrap()["fixture"].clone();
    let answer = ForwardedResponse {
        kind: PayloadKind::Result,
        payload: json!({"tools":[{"name":"example", "annotations":{"readOnlyHint":true}}]}),
        observed_at_ms: 0,
        spawn_elapsed_ms: None,
        tools_revision: 0,
    };
    assert!(server.keep_tools(None, &answer, &handler.cache_bytes, Duration::ZERO));
    let mut changes = handler.changes.subscribe();
    assert!(handler.connectors().rows[0].can.is_none());
    assert!(
        changes.has_changed().unwrap(),
        "dropping a counted page wakes the watcher"
    );
    changes.mark_unchanged();
    assert!(handler.connectors().rows[0].can.is_none());
    assert!(
        !changes.has_changed().unwrap(),
        "reading the expired row again must not wake the watcher"
    );
}
