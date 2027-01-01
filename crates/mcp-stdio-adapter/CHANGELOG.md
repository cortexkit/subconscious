# Changelog

## 0.12.19

- A local MCP server that takes a key from the Credential Vault (`vault_ref` in its `env`) now starts. The adapter read the key as text, but the vault sends it as bytes. (#321)

## 0.12.18

- Built with subc-daemon 0.84.8. Nothing else changed.

## 0.12.17

- Settings names are clearer: "Folders it may write to", "Stop when idle for (milliseconds)" and "Time limit for a request (milliseconds)".

## 0.12.16

- On macOS, a local MCP server with limited Access can no longer receive pipes of CortexKit or of another server that starts at the same moment.

## 0.12.15

- Built with the newest `subc-control`.

## 0.12.14

- No change in behaviour: its dependencies are newer.

## 0.12.13

- No change in behaviour: its dependencies are newer.

## 0.12.12

- `--help` or `--manifest` whose reader stops early ends with one plain sentence instead of a crash report.

## 0.12.11

- No change in behaviour: its dependencies are newer.

## 0.12.10

- Asks for subc-daemon 0.82.0.

## 0.12.9

- Asks for subc-protocol 0.40.24.

## 0.12.8

- Its tests use the service library 0.81. The program itself is unchanged.

## 0.12.7

- Refresh the service and client library requirements for the restore protocol changes. The program itself is unchanged.

## 0.12.6

- Takes subc-daemon 0.79 for its tests. The program is the same.

## 0.12.5

- Tests use the service library 0.78.0. Nothing else changed.

## 0.12.4

- It is called Local MCP Servers in Alfonso and in `ck`, no longer `mcp-stdio-adapter`.
- **A changed local MCP server shows its new tools.** The adapter forgets the old list when a new copy starts or the server says its tools changed, and never serves a saved list more than 24 hours old. Opening a server's page can ask for its current tools without interrupting a call, and it drops the saved pages of the old list.

## 0.12.3

- **On Linux with bubblewrap, a server with limited Access starts for a person who is signed in.** It ended with `sandbox_failed` (`deny_check_failed`), because the launcher wanted to check a closed folder that the sandbox had already taken away: the person's own folder in `/run/user`.

## 0.12.2

- On Windows, the adapter protects its threads from other programs of the same account, as the CortexKit service does.
- With `cache_tools_list` off, the adapter no longer keeps the pages of a server's tools list. Before, a server that names new pages on each listing made it use more and more memory.
- Large answers of a local server cost less processor time, and small answers behind them come sooner.
- A call that is cancelled before the server got it frees its memory at once. Before, its request stayed in memory as long as the server read nothing.
- The cached tools lists of the local servers have a limit: 8 MiB for each server and 32 MiB together, counted as JSON text with a small allowance for each part of a list. In memory a list takes more than its text, most of all if it has many small entries. The adapter asks the server again for a part of a list that doesn't fit. Before, a server that splits its list into very many pages could make the adapter use more and more memory.
- Calls and answers with much content cost less memory and processor time.

## 0.12.1

- No change in behaviour: its dependencies are newer.

## 0.12.0

- Several calls to one local MCP server run at the same time. They ran one after the other, so six calls of one second took six seconds.
- Cancelling a call, or running into its time limit, no longer ends the server. The server is told that the call was cancelled, its other calls go on, and the next call doesn't wait for a restart. Only a server that then sends nothing for 5 seconds is replaced.
- For a short time two copies of one server can run: the old one finishes its running calls while new calls go to a new one. This happens when a server is stuck or when its settings change. A change of settings no longer waits for running calls.
- A call whose time ran out says so if the server never got it: `child_unresponsive` then carries `"sent": false`.
- Calls that wait for the same start share its outcome. A server that can't start is no longer tried again for each of them.
- Linux: a local MCP server with limited access can't read keys from the system's key memory any more (`cortexkit-sandbox` 0.3.10). On a computer where the vault has a password, the key of an open vault lies there.

## 0.11.8

- The name and icon that Windows shows for the program come from the shared library `cortexkit-windows-program-info`. Nothing changes for a person.

## 0.11.7

- Tested with `subc-daemon` 0.73.0. Nothing else changes.

## 0.11.6

- Windows shows this program as "Local MCP servers", with CortexKit's icon, in Task Manager and in firewall questions. It showed the file name.

## 0.11.5

- Linux: if bubblewrap is older than 0.8.0 (Ubuntu 22.04, for example), limited
  Access now says so (`bubblewrap_too_old`). It named blocked user namespaces
  before, or no reason at all.
- Linux: a server with limited Access also starts on kernels from 5.13 to 6.1,
  no longer fails when a file is replaced at that moment, and can move files
  between its folders on Linux 6.12 and newer (`cortexkit-sandbox` 0.3.9).

## 0.11.3

- No change in behaviour: its dependencies are newer.

## 0.11.2

- Its tests run against the service library 0.70. The adapter itself is unchanged.

## 0.11.1

- Tested with `subc-daemon` 0.69.0. The program is the same.

## 0.11.0

- Add `connectors.list` and `connectors.watch`: the configured servers as rows of the app's Connectors page, with each server's status, Access, settings location and vault ids, plus the Access choices this computer can enforce. Reading never starts a server. Rows never carry a command, an argument or an environment value.
- Only the desktop app, a paired phone and `reserved:cingulate` can read them. The build feature `dev-connectors-direct` (off by default) also admits plain local programs.
- A server that ends by itself between calls is noticed at once instead of at the next call or idle stop. How such an exit counts toward the start attempt budget is unchanged.
- A server with limited Access can't ask the system to start another program for it: apps, links and Apple events on macOS, the session bus and the user's systemd on Linux. Such a program would run without the limits.
- The CortexKit release and `ck setup` install the adapter with Service Connections. On macOS and Linux they also install `ck-sandbox-launch` beside it, so servers with limited Access start without extra steps. This crate now builds that program.

## 0.10.0

- A server whose Access is "write to selected folders", with or without internet, starts confined. It can write only to its folders, a private temporary folder and the package caches. It can't read keys, browser and password-manager data, sign-ins of common tools, or CortexKit's own data and settings, and it can't connect to the ssh agent, the gpg agent or the daemon's local socket. `folders_offline` also turns the network off. If any of this can't be set up, the server doesn't start and the refusal says why in `detail`.
- This needs the program `ck-sandbox-launch` beside the adapter. Setup and releases don't install it yet, so until they do these servers still refuse with `launcher_missing`.
- On Linux both limited choices need bubblewrap and user namespaces. A limited server there can't list a folder that directly contains a private one, such as the home folder, and can't read a file created directly in such a folder until the server restarts. Windows refuses both choices with `access_unavailable`.
- Health metrics gain `access_choices`: which Access choices this computer can use, and why not.
- A limited server whose settings set a variable that changes how programs load code, such as `LD_PRELOAD`, refuses to start.

## 0.9.0

- Every successful tool reply carries `payload_kind`: `"result"` when `payload` is the MCP server's JSON-RPC result, `"error"` when it is the server's JSON-RPC error object. Replies served from the `tools/list` cache say `"result"`, since errors are never cached. Clients can rely on the field from this version on.

## 0.8.38

- Tool routes accept an optional `expect_digest`. When it no longer matches the installed server entry, the adapter refuses with `server_changed` without starting the server or sending it anything. The manifest advertises `mcp-expect-digest/v1`.

## 0.8.37

- Let Service Connections discover installed MCP servers not yet added as connections, without revealing entry contents or starting a server.

## 0.8.36

- Let Service Connections check the adapter's installed server entry and its digest without starting the server or resolving credentials.

## 0.8.35

- Test against `subc-daemon` 0.68.1.

## 0.8.34

- Build tests against `subc-daemon` 0.68. No runtime change.

## 0.8.33

- Tests use subc-daemon 0.67.4.

## 0.8.32

- Build against the client 0.52 release line and the daemon 0.67 test dependency.

## 0.8.31

- Add per-server `access` and `folders` settings with directional review bounds and live restart.
- Validate restricted working folders and prepare a private, empty `TMPDIR`; until the sandbox launcher ships, restricted starts refuse closed without executing the server.

## 0.8.30

- Tests build against subc-daemon 0.66.0. No runtime change.

## 0.8.29

- Build against the client 0.51 release line and daemon 0.65 test dependency.

## 0.8.28

- Update the daemon test dependency to 0.64.0.

## 0.8.27

- Test against subc-daemon 0.63.0.

## 0.8.26

- Use the client release that supports confirmation before approving a request from another computer, and test against the matching daemon release.

## 0.8.25

- Test against subc-daemon 0.61.0.

## 0.8.24

- Test against subc-daemon 0.60.0.

## 0.8.23

- On Windows, store data under `%LOCALAPPDATA%\cortexkit`, like the daemon (cortexkit-store-types 0.2.3). Before this it went under `%APPDATA%` (Roaming), so files the daemon or setup pointed at in `AppData\Local` weren't there.

## 0.8.22

- Update the adapter's client and protocol dependencies and the daemon used by
  its integration tests.

## 0.8.21

- Build against subc-control and subc-client-rs 0.48.

## 0.8.20

- Test builds use subc-daemon 0.57.

## 0.8.19

- Use `subc-client-rs` 0.47.0 and update test builds to `subc-daemon` 0.56.0
  and `subc-transport` 0.19.0.

## 0.8.18

- Update workspace dependencies for the new protocol and control wire releases.

## 0.8.17

- Update workspace dependencies for the new protocol and control wire releases.

## 0.8.16

- Require subc-client-rs 0.45.0.

## 0.8.15

- Require subc-client-rs 0.44.0.

## 0.8.14

- Require subc-daemon 0.54.4 for tests.

## 0.8.13

- Require subc-daemon 0.54.0 for narrow flow-scope authority.

## 0.8.12

- Require subc-client-rs 0.43.0.

## 0.8.11

- Raise the dependency floors for the accepting-drain release.

## 0.8.10

- Require subc-daemon 0.52.0.

## 0.8.9

- Require subc-daemon 0.51.0.

## 0.8.8

- Give every server setting a short title, so Settings shows labels instead of raw keys.
  The schema's top-level title, "MCP Servers", names the settings page.

## 0.8.7

- Return a retryable `module_warming` error until the adapter has applied its first settings, instead of reporting a configured server as unknown during startup.
- Put server settings under daemon management in the user layer. Convert the old settings file and its vault credential identifiers after daemon registration, preserving comments and keeping a private backup.
- Stop or restart only live children whose settings changed; leave cold servers to start on demand.
- If conversion fails where the daemon does not approve settings (an older daemon without the settings gate, or an unstamped install with no new settings file yet), keep the validated legacy settings in effect and report the error on the adapter's settings status. A stamped install, where the daemon approves every settings change, uses only daemon-approved settings and never reads the old file.

## 0.8.6

- Require subc-client-rs 0.41.2 and subc-daemon 0.50.0 for the settings release.

## 0.8.5

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise the daemon requirement to 0.49.0 for opt-in phone build facts on route
  binds, and align the co-bumped protocol and Rust client requirements.
- Raise subc-daemon to 0.49 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.8.4

- Raise the test-only subc-daemon requirement to 0.48.0 for typed script entries.

## 0.8.3

- Raise the Rust client requirement to 0.40.2 for process-local module re-exports.

## 0.8.2

- Raise the Rust client requirement to 0.40.1 for additive module control hooks.

## 0.8.1

- Raise the daemon test dependency for the script-aware launch specification API.

## 0.8.0

- Declare that the MCP adapter hosts third-party code so its origin evidence
  cannot qualify the code it hosts for the first-party mark.
- Breaking dependency upgrade to client 0.40; the public credential resolver,
  module handler and attestation errors expose SDK types. Require daemon 0.46
  for tests and upgrade direct SDK dependencies together.

## 0.7.1

- Use SDK self-attestation for vault credential reads instead of an explicit
  legacy identity that conflicts with registration-channel claims. Keep the
  credential-resolver constructor's identity argument for source compatibility.
- Require client 0.39.1 and test channel-bound credential resolution with the
  current daemon's test-support feature.

## 0.7.0

- Adopt client 0.39 and protocol 0.37. This is a breaking Rust dependency
  upgrade because the public adapter API exposes client types; update direct
  SDK dependencies together. Route-close reasons now include `AuthorityChanged`
  and are non-exhaustive. MCP framing and adapter behavior are unchanged.

## 0.6.0

- Adopt subc-client-rs 0.38.0 for scoped managed calls and watches. This is a breaking Rust dependency upgrade because the public API exposes SDK types; downstream users must upgrade their SDK dependency too. No wire behavior changes.

## 0.5.0

- Adopt Rust client 0.37 and its control 0.38 type family. Public credential-resolver construction accepts the new `ConsumerIdentity`, and handler methods/trait implementations expose the new SDK types, so this is a breaking Rust dependency release. Adapter wire behavior is unchanged.

## 0.4.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.3.0

- Raise dependency floors for the resource-accounting wire release; the public dependency types require a breaking minor version.

## 0.2.1

- Adopt compatible dependency requirements for the updated route-open control types; no behavior change.

## 0.2.0

- Breaking: upgrade public resolver and module handler types to Rust client 0.33 and protocol 0.34. Credential routes no longer claim the current directory as a project; this resolver's credential request uses the credential handle, not a project.

## 0.1.18

- Tests only: removed a duplicate manifest unit test; the executable manifest test still checks `runtime_computed`. No behaviour change.

## 0.1.17

- Take subc-client-rs 0.32: handler panics now fail serving for supervisor recovery. After the module handshake completes, daemon disconnects still exit cleanly on every OS, with EOF/reset reported through the connection-end hook; handshake disconnects remain errors.

## 0.1.16

- Move to subc-protocol 0.33 and subc-client-rs 0.31. No behavior change.

## 0.1.15

- Move to subc-control 0.32 and subc-client-rs 0.30. No behavior change.

## 0.1.14

- Upgrade the SDK and scope wire dependencies for per-scope bind proofs.

## 0.1.13

- Update the internal adapter to `subc-protocol` 0.31 and `subc-client-rs` 0.28. MCP stdio clients need no request changes; this dependency update does not declare `call-modes/v1` or implement provider mode handling.

## 0.1.12

- Moves to `subc-protocol` 0.30 and `subc-client-rs` 0.27. No behaviour change.

## 0.1.11

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.1.10

- Updates the SDK and wire dependency cascade for subc-protocol 0.29.0 (`ToolCallRequest.preset` and `ScopeAttributes.flow_id`), a release breaking for Rust struct literals. No other behavior change.
