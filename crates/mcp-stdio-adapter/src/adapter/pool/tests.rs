use std::collections::BTreeMap;

use serde_json::json;

use super::{ConfiguredServer, ForwardedResponse};
use crate::{
    adapter::PayloadKind,
    registry::{Access, ServerConfig},
};

fn server(cache_tools_list: bool) -> ServerConfig {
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

#[test]
fn pages_of_the_tools_list_are_kept_only_if_the_cache_is_on() {
    for (cache_tools_list, kept) in [(false, 0), (true, 3)] {
        let server = ConfiguredServer::new("fixture", server(cache_tools_list));
        for cursor in ["a", "b", "c"] {
            let page = ForwardedResponse {
                kind: PayloadKind::Result,
                payload: json!({"tools": [], "nextCursor": cursor}),
                observed_at_ms: 1,
                spawn_elapsed_ms: None,
            };
            assert_eq!(
                server.keep_tools(Some(cursor.into()), &page),
                cache_tools_list
            );
        }
        assert_eq!(server.tools().len(), kept);
    }
}
