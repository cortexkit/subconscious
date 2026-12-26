//! The search of `tools_search`: which tools match a query, best match first.

use super::*;

/// The first `limit` matches among `tools`, by rank and then by name. They are
/// only borrowed, so that a schema, which can be large, is copied for no other
/// tool than the ones in the answer.
fn search<'a>(
    tools: &'a [ExposedTool],
    query: &str,
    limit: Option<usize>,
) -> impl Iterator<Item = &'a ExposedTool> {
    let query = query.trim().to_ascii_lowercase();
    let tokens = query.split_whitespace().collect::<Vec<_>>();
    let mut matches = tools
        .iter()
        .filter_map(|tool| lexical_search_rank(tool, &query, &tokens).map(|rank| (rank, tool)))
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.manifest.name.cmp(&right.1.manifest.name))
    });
    let limit = limit.unwrap_or(matches.len());
    matches.into_iter().take(limit).map(|(_, tool)| tool)
}

/// How well `tool` matches, 0 best, or `None`. `query` is trimmed and in
/// lowercase, and `tokens` are its words.
fn lexical_search_rank(tool: &ExposedTool, query: &str, tokens: &[&str]) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }

    let name = tool.manifest.name.to_ascii_lowercase();
    let description = tool.description.to_ascii_lowercase();
    if name == query {
        Some(0)
    } else if name.contains(query) {
        Some(1)
    } else if description.contains(query) {
        Some(2)
    } else {
        tokens
            .iter()
            .all(|token| name.contains(token) || description.contains(token))
            .then_some(3)
    }
}

impl SessionState {
    pub(super) fn search_tools(&self, query: &str, limit: Option<usize>) -> Vec<ToolsSearchMatch> {
        search(&self.read_inner().tools, query, limit)
            .map(|tool| ToolsSearchMatch {
                name: tool.manifest.name.clone(),
                description: tool.description.clone(),
                input_schema: schema_value_to_object(&tool.manifest.schema),
                execution_mode: tool.manifest.execution_mode,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> ExposedTool {
        ExposedTool {
            manifest: ManifestTool {
                name: name.to_owned(),
                description: None,
                execution_mode: ExecutionMode::Pure,
                schema: serde_json::json!({ "type": "object" }),
            },
            description: description.to_owned(),
            upfront: false,
        }
    }

    #[test]
    fn a_search_takes_only_the_best_matches_out_of_the_catalog() {
        let tools = [
            tool("aft_words", "Finds a note and reads it"),
            tool("mc_text", "Reads note files"),
            tool("mc_read_note", "Shows one"),
            tool("bee_other", "Something else"),
            tool("Read_Note", "Shows one"),
            tool("aft_read_note", "Shows one"),
        ];
        let found = |query: &str, limit| {
            search(&tools, query, limit)
                .map(|found| {
                    tools
                        .iter()
                        .position(|tool| std::ptr::eq(tool, found))
                        .expect("a match is not a copy")
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(found(" READ_note ", None), [4, 5, 2]);
        assert_eq!(found("READ_note", Some(2)), [4, 5]);
        assert_eq!(found("note reads", None), [0, 1]);
        assert!(found("read", Some(0)).is_empty());
        assert_eq!(found("  ", None), [4, 5, 0, 3, 2, 1]);
        assert!(found("absent", None).is_empty());
    }
}
