//! How tools are described to an app, and the two tools of search mode, which find and run the others.

use subc_protocol::manifest::{ExecutionMode, Tool as ManifestTool};

use super::{settings::GatewayConfig, ExposedTool};

pub(super) const TOOLS_SEARCH_NAME: &str = "tools_search";
pub(super) const TOOLS_INVOKE_NAME: &str = "tools_invoke";

/// What an app reads about a tool: the person's own text, else the module's, else its name.
pub(super) fn tool_description(
    config: &GatewayConfig,
    module_id: &str,
    tool: &ManifestTool,
    exposed_name: &str,
) -> String {
    config
        .tool_description(module_id, &tool.name)
        .or_else(|| {
            tool.description
                .clone()
                .filter(|description| !description.trim().is_empty())
        })
        .unwrap_or_else(|| format!("CortexKit tool {exposed_name}"))
}

pub(super) fn is_reserved_meta_tool_name(name: &str) -> bool {
    matches!(name, TOOLS_SEARCH_NAME | TOOLS_INVOKE_NAME)
}

pub(super) fn search_meta_tools() -> Vec<ExposedTool> {
    vec![
        ExposedTool {
            manifest: ManifestTool {
                name: TOOLS_SEARCH_NAME.to_owned(),
                description: None,
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 0 }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            },
            description:
                "Find CortexKit tools by name or by what they do. Run one with tools_invoke."
                    .to_owned(),
            upfront: false,
        },
        ExposedTool {
            manifest: ManifestTool {
                name: TOOLS_INVOKE_NAME.to_owned(),
                description: None,
                execution_mode: ExecutionMode::Unfenceable,
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "arguments": { "type": "object" }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            },
            description: "Run a CortexKit tool by the name that tools_search shows.".to_owned(),
            upfront: false,
        },
    ]
}

pub(super) fn meta_tool(name: &str) -> Option<ExposedTool> {
    search_meta_tools()
        .into_iter()
        .find(|tool| tool.manifest.name == name)
}
