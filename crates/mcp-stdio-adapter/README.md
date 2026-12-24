# mcp-stdio-adapter

Runs the MCP servers a person has configured, as child processes of a CortexKit
module. The full contract is in [docs/mcp-stdio-adapter.md](../../docs/mcp-stdio-adapter.md).
`ck setup` installs it with Service Connections.

## Servers with limited Access

A server whose `access` is `folders_internet` or `folders_offline` starts through
`ck-sandbox-launch`, which must be in the same folder as the adapter. This crate
builds it, and `ck setup` installs both on macOS and Linux. If the
sandbox can't be set up, the server doesn't start and the refusal's `detail`
says why.

- On Linux, a limited server can't list a folder that directly contains a private
  one, such as the home folder, and can't read a file created directly in such a
  folder until the server restarts.
- Linux needs bubblewrap 0.8.0 or newer at `/usr/bin/bwrap` and unprivileged user namespaces.
- Windows refuses both choices.

## Testing the real sandbox

`tests/confined_server.rs` confines real processes. Where the computer can't do
that, the tests print why and pass. To make that a failure instead:

```sh
CORTEXKIT_REQUIRE_SANDBOX=1 cargo test --locked -p mcp-stdio-adapter --test confined_server
```
