# Tools not offered

`request.json` is the body the MCP gateway sends to a provider for `inspect`
when an outside app uses the default tool groups. The gateway omits the
`tools_not_offered` member when there are no withheld tools. The list uses
bare names from that provider, sorted by name.

The gateway test `tools_not_offered_are_sorted_omitted_when_empty_and_follow_the_live_catalog`
compares the provider's received body with this file.
