# `connectors.list` and `connectors.watch` for local MCP servers, v1

These are management-route bodies of `mcp-stdio-adapter` without frame headers,
recorded from its real handler. The running server is a real process. All other
names, folders and commands are invented. The bytes are compact JSON with no
trailing newline. The operations are described in
[docs/mcp-stdio-adapter.md](../../docs/mcp-stdio-adapter.md#connectorslist-and-connectorswatch).

| File | Frame | Meaning |
| --- | --- | --- |
| `list-request.json` | REQUEST | Ask for the rows, in the form of the adapter's other operations. |
| `list-request-method.json` | REQUEST | The same request in the form Connected Devices sends for a paired phone. Both get the same reply. |
| `list.json` | RESPONSE | A computer where every Access choice works. `issue-tracker` runs, holds a vault key and has told what its tools do. `notes` is ready and may write to two folders. `old-calendar` is disabled. `scratchpad` is refused: it names a working folder but no folder it may write to. |
| `list-no-servers.json` | RESPONSE | No server is configured, and bubblewrap is missing, so only full Access is available. |
| `list-windows.json` | RESPONSE | A Windows computer, where nothing can limit a server. `notes` was saved with a limited Access: the row shows that choice, and the server is refused. |
| `caller-refused.json` | ERROR | A caller that may not read the rows. |
| `watch-request.json` | REQUEST | Open a watch. The `method` form works here too. |
| `watch-notice.json` | STREAM_DATA | The first notice, sent when the watch opens. `version` is the one in `list.json`. |

`version` is opaque. `epoch` is random for each run of the adapter; the test uses
a fixed one. `status.state`, `status.reason`, `can.highestRisk` and the `reason`
of an Access choice can get new values later, so show an unknown one neutrally.
The states the samples don't show are `starting` and `failed`; the reasons are listed in the
document above.

This set never changes in place. A new shape gets a new folder.

Regenerate from the repository root and inspect the diff:

```sh
UPDATE_GOLDEN=1 cargo test -p mcp-stdio-adapter --locked --test connectors samples
(cd vectors/connectors-local-mcp-v1 && LC_ALL=C sha256sum *.json > SHA256SUMS)
```

Without `UPDATE_GOLDEN`, the test compares every file byte for byte.
`scripts/gate.sh fast` checks `SHA256SUMS`, and Git's `-text` attribute keeps the
bytes unchanged on checkout.
