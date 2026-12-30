//! Marks tools that duplicate what an MCP app already offers.

const HOST_TOOL_POLICY: (&[&str], &str, &str) = (
    &["claude-code", "codex", "cursor"],
    "host_basics",
    "stands_in.",
);

pub(super) fn applies_to(harness: &str) -> bool {
    let harness = harness.to_ascii_lowercase();
    let name = harness.strip_prefix("mcp:").unwrap_or(&harness);
    HOST_TOOL_POLICY.0.contains(&name)
}

pub(super) fn is_host_tool(tags: &[String]) -> bool {
    let (_, exact, prefix) = HOST_TOOL_POLICY;
    tags.iter().any(|tag| {
        tag.split_once(':')
            .and_then(|(_, tag)| tag.rsplit_once("/v"))
            .is_some_and(|(name, _)| name == exact || name.starts_with(prefix))
    })
}
