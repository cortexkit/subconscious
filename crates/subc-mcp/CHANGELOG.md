# Changelog

## 0.2.77

- Built with cortexkit-doctor 0.7.10.

## 0.2.76

- Built with subc-daemon 0.84.8. Nothing else changed.

## 0.2.75

- Settings names are clearer: "Offer to apps", "What happens when it is used" and "App tools that CortexKit replaces".

## 0.2.74

- Built with the newest `subc-control`.

## 0.2.73

- `ck-subc-mcp doctor check` reads the settings folder if `cortexkit` in the config home is a link to another folder (issue #281). Until now it ended without a report.

## 0.2.72

- Outside apps do not get tools marked as file, command or search tools by default. User settings can replace groups or show single tools. Project settings cannot show more tools.
- A forwarded tool call tells its provider which of its tools the gateway did not offer to the session.

## 0.2.71

- `--help` or `--manifest` whose reader stops early ends with one plain sentence instead of a crash report.

## 0.2.70

- No change in behaviour: its dependencies are newer.

## 0.2.69

- Asks for subc-daemon 0.82.0 in its tests.

## 0.2.68

- Asks for subc-protocol 0.40.24.

## 0.2.67

- Its tests use the service library 0.81. The program itself is unchanged.

## 0.2.66

- Refresh the service and client library requirements for the restore protocol changes. The program itself is unchanged.

## 0.2.65

- Takes subc-daemon 0.79 for its tests. The program is the same.

## 0.2.64

- Tests use the service library 0.78.0. Nothing else changed.

## 0.2.63

- Built with cortexkit-doctor 0.7.7.

## 0.2.61

- A tool call has one minute to get past a restart, starting when the app's shim reads the request. Time spent waiting for the gateway and retrying an attempt that did not reach its module now comes out of the same minute. If time runs out, the caller hears that CortexKit hasn't answered and that the tool call was not sent. Calls already sent are not timed out or repeated by this limit.
- Opening a tool's route for a new conversation uses the remaining time for the call. A module that responds within the service's 12-second bind allowance is no longer cut off by a separate 10-second gateway limit.
- A tool the app already knew no longer becomes “unknown” simply because its module is restarting. The call waits for that module within the same minute and is never sent to another provider. A removed, stopped or disabled module is not treated as restarting.

## 0.2.60

- An app stays connected when CortexKit or its gateway restarts. Before, the app lost all of CortexKit's tools until you connected it again. Now the program that the app starts opens a new connection by itself, and the app reads its tools again. A call that was running gets an error that says that CortexKit restarted and that the call may have run; it isn't repeated. Questions and tasks that were open end. The helper that the app starts does this, so an app that is open while this version is installed still has to reconnect once by itself; after that it no longer has to.
- A tool call that hasn't been sent waits up to a minute while CortexKit restarts, and then says that CortexKit doesn't answer, and what to do. Before, it gave up after 10 seconds and told the agent to stop using CortexKit's tools until somebody starts it.
- Right after a restart, a call to a tool whose module is still starting waits for it, too, within the same minute. It no longer fails as an unknown tool.
- An app that starts while CortexKit restarts is told to try again once later. It is told to stop only if the gateway hasn't run on this computer since it started.
- On Windows, the gateway protects its threads from other programs of the same account, as the CortexKit service does.
- A memory or note is no longer lost after an app reconnects. With a launcher that names the conversation, such as `ck-claude`, the first memory or note written after a reconnect could count as a repeat of an earlier one and wasn't saved. Two connections of one launch also no longer close each other's tools and questions.
- Cancelling one tool call no longer takes back the questions that other tool calls of the same module are asking.
- A module that takes back one of its questions no longer ends an unrelated tool call that happens to have the same number, or takes its other questions along.
- When a module stops while it asks something, the question leaves the screen.
- An answer that is too large to pass on now ends the question with an error. Before, the module went on waiting.
- A long session can start any number of subagents. After 32 of them, the tools that belong to a conversation refused every new one until the app reconnected. Now the conversation that has been idle longest makes room.
- The gateway notices when its connection to the service is dead although nothing closed it, for example after the computer slept, and connects again. Before, calls could go on failing until the gateway was restarted, while it reported itself as healthy.
- An app with many modules gets its tools sooner, at its start and after a restart of the service: the gateway connects it to four modules at a time.
- Searching for a tool takes less memory when many tools are installed, and connecting many sessions at once takes less work.
- A tool call no longer hangs when its module closes the connection just as the call goes out. It ends with an error that says it was not sent, and a retry uses a new connection.
- When a tool call ends, the questions that its module asked you for it leave the screen. Some stayed when several calls were cancelled at once, when the call ended without a cancel, or when a question arrived just after its call was cancelled.
- The gateway also notices a dead connection to the service while it has something to send itself, and it no longer takes a busy service for a dead one.
- An app that doesn't read its messages no longer holds up the tool calls of the other apps when a module asks it something.
- When a module takes back a question that it asked during a task, the task goes on and the module can ask the next one. Before, the next question was refused until somebody answered the old one. An app that already shows the old question can't take it off the screen, but its answer no longer counts for the next one.
- A module that takes long to start no longer keeps the tool calls to other modules from getting a connection.
- Many small messages, such as the progress of a tool call, cost the gateway less processor time.
- When a module restarts while many apps are connected, the gateway no longer copies the list of tools of every app for each connection that closes.
- An answer or a cancel that an app sends only after it has reconnected no longer reaches a call of the new connection. Before, the first question and the first task of every connection had the same names, so an approval could count for another action.
- When a module takes a question back and then asks another one, an answer to the first never counts for the second. That could happen if the module used the same number for both.
- A tool call whose result is already there no longer comes back with a question that its module asked just before. The result could get lost when nobody answered that question.
- A tool call that takes long no longer waits for good when the connection to the service has died without a sign. While a call is open, the gateway checks a quiet connection every 30 seconds, and a dead one ends the call with an error that says that it may have run. A call that takes long on a working connection isn't touched.
- One module that takes more than 10 seconds to connect no longer costs a new session all its tools. The session starts with the tools of the other modules, and those of the slow one follow once it is there.
- A module that restarts just while an app connects no longer leaves the app with tools that fail on every call.
- Cancelling a task, or answering its question, takes effect at once even while the service takes nothing from the gateway. Before, the task could go on showing as running for good.
- A service that takes nothing any more can't make the gateway use more and more memory: the gateway ends such a connection and opens a new one. The calls on it end with an error that says that they may have run.

## 0.2.59

- The gateway starts where Settings protection is on. It insisted on a launch secret that the service no longer hands out there, and ended at once, so apps such as Claude Code or Cursor got none of CortexKit's tools. It now signs in over the channel that the service gives it, and proves its connection for tool calls the same way.

## 0.2.58

- The gateway rests while nothing changes, which saves battery. It asked the service for the list of all tools twice a second, from the first connected app on and also after the last one had closed. Now the service tells it when the list has changed, and it fetches the list only then. While no app is connected, it asks for nothing.
- An app hears of new or removed tools sooner, mostly at once. When many modules start together, the list is fetched at most every half second.
- With an older service that can't tell it of changes, the gateway asks every two seconds, and only while an app is connected.
- An app's session no longer wakes twice a second to look for changed settings. It takes a change over at once.
- After a restart of the service, or when a module didn't answer in time, a session tries again by itself to bring its tools up to date. Before, that could wait for the next tool call or the next change.
- Tools answer up to 40 ms sooner: the gateway and its connections to the apps no longer hold small messages back.

## 0.2.57

- The name and icon that Windows shows for the program come from the shared library `cortexkit-windows-program-info`. Nothing changes for a person.

## 0.2.56

- Tested with `subc-daemon` 0.73.0. Nothing else changes.

## 0.2.55

- Built with cortexkit-doctor 0.7.0. Nothing else changes.
- Windows shows this program as "MCP Gateway", with CortexKit's icon, in Task Manager and in firewall questions. It showed the file name.

## 0.2.52

- No change in behaviour: its dependencies are newer.

## 0.2.51

- Built with subc-config 0.2.15. Nothing else changes.

## 0.2.50

- The manifest says that this module runs no code of others (`hosts_third_party_code: false`). A CortexKit release of it is now recognised as such, as the other modules are.

## 0.2.49

- When the CortexKit service can't be reached, the refusal for the model says "The CortexKit service is not running" instead of "CortexKit's daemon", and asks the person to start it with `ck setup`.

## 0.2.48

- On Linux and macOS, everything the MCP Gateway creates in the data folder is closed to other accounts. On Ubuntu the group could read it, but only through a folder that was closed already.
- A test compares the documentation page with the settings schema. No runtime change.

## 0.2.47

- An app sees each tool's own description from its module. Before, it saw only "subc tool" and the name, so a model had to guess what a tool does, and `tools_search` found tools by name only. A description that a person sets still comes first.
- Settings for one app may stand under its plain name, for example `harness.claude-code`. Before, only `mcp:claude-code` counted, and the plain name was ignored without a word.

## 0.2.46

- `ck doctor` explains when two settings files keep apps from connecting to the MCP Gateway.

## 0.2.45

- Test against `subc-daemon` 0.68.1.

## 0.2.44

- Build tests against `subc-daemon` 0.68. No runtime change.

## 0.2.43

- Build against the control and client 0.52 release lines and the matching daemon test dependency.

## 0.2.42

- Tests build against subc-daemon 0.66.0. No runtime change.

## 0.2.41

- Build against the control and client 0.51 release lines and the matching daemon test dependency.

## 0.2.40

- Update the daemon test dependency to 0.64.0.

## 0.2.39

- Test against subc-daemon 0.63.0.

## 0.2.38

- Use the client and control releases that support confirmation before approving a request from another computer, and test against the matching daemon release.

## 0.2.37

- Test against subc-daemon 0.61.0.

## 0.2.36

- Test against subc-daemon 0.60.0.

## 0.2.35

- On Windows, store data under `%LOCALAPPDATA%\cortexkit`, like the daemon (cortexkit-store-types 0.2.3). Before this it went under `%APPDATA%` (Roaming), so files the daemon or setup pointed at in `AppData\Local` weren't there.

## 0.2.34

- Update the daemon client and control dependencies to the versions that support
  daemon safety levels.

## 0.2.33

- Build against subc-control and subc-client-rs 0.48.

## 0.2.32

- Test builds use subc-daemon 0.57.

## 0.2.31

- Declare `ck-subc-mcp` as the module's own name alongside `MCP Gateway`.

## 0.2.30

- Declare the `plug` icon for MCP Gateway.

## 0.2.29

- Declare the `MCP Gateway` display name in the supervised MCP gateway HELLO manifest.

## 0.2.28

- Use `subc-client-rs` 0.47.0 and `subc-transport` 0.19.0, with
  `subc-daemon` 0.56.0 in test builds.

## 0.2.27

- Update workspace dependencies for the new protocol and control wire releases.

## 0.2.26

- Update workspace dependencies for the new protocol and control wire releases.

## 0.2.25

- Require subc-client-rs 0.45.0.

## 0.2.24

- Test against subc-daemon 0.54.21.

## 0.2.23

- Require subc-control 0.45.0 and subc-client-rs 0.44.5.

## 0.2.22

- Require subc-control 0.44.0 and subc-client-rs 0.44.4.

## 0.2.21

- Require subc-client-rs 0.44.0.

## 0.2.20

- Require subc-daemon 0.54.4 for tests.

## 0.2.19

- Require subc-daemon 0.54.0 for narrow flow-scope authority.

## 0.2.18

- Require subc-client-rs 0.43.0.

## 0.2.17

- Raise the dependency floors for the accepting-drain release.

## 0.2.16

- Require subc-daemon 0.52.0.

## 0.2.15

- Require subc-daemon 0.51.0.

## 0.2.14

- Give every gateway setting a short title, so Settings shows labels instead of raw keys.
  The schema's top-level title, "MCP Gateway", names the settings page.

## 0.2.13

- End the tool call's outage wait without a retry hint when the daemon reports
  `detail.expected_back: false`. Require subc-protocol 0.37.7 and subc-client-rs 0.41.11.

## 0.2.12

- Use daemon-managed user and project settings. Project overlays cannot widen access; ignored overrides are listed under `settings.project_notes` in the gateway module's `ck health` metrics. `refresh: on_attach` pins settings for the session; `refresh: immediate` applies daemon-delivered changes to attached hosts.
- Convert the legacy user file to `subc-mcp.jsonc` and keep a private backup. Existing project files are never rewritten. If legacy project settings need migration, user conversion fails, or the daemon lacks project settings support, refuse the shim connection rather than serve a potentially wider tool surface.

## 0.2.11

- Limit MCP gateway timing environment overrides to debug builds. Move file-backed settings into a dedicated module without changing the legacy paths or allowing projects to expand tool access.

## 0.2.10

- Require subc-client-rs 0.41.2, subc-control 0.42.0 and subc-daemon 0.50.0 for the settings release.

## 0.2.9

- Require Rust client 0.41.0 for the public registration-channel adoption API.
- Raise the daemon requirement to 0.49.0 for opt-in phone build facts on route
  binds, and align the co-bumped protocol and Rust client requirements.
- Raise subc-control to 0.41 and subc-daemon to 0.49 for scope lifecycle watches, with matching minimum dependency versions for the Rust SDK and sibling crates; no direct behavior changes.

## 0.2.8

- Raise the test-only subc-daemon requirement to 0.48.0 for typed script entries.

## 0.2.7

- Raise the Rust client requirement to 0.40.2 for process-local module re-exports.

## 0.2.6

- Raise the Rust client requirement to 0.40.1 for additive module control hooks.

## 0.2.5

- Update daemon launch fixtures and dependency requirements for script-aware
  module specifications. Existing compiled-module behavior is unchanged.

## 0.2.4

- Dependency-only upgrade to client/control 0.40 and daemon 0.46; the gateway
  binary uses these types internally and MCP behavior is unchanged.

## 0.2.3

- Raise requirements to client/control 0.39, protocol 0.37, transport 0.18
  and daemon 0.45 test helpers. This binary-only dependency update keeps gateway
  behavior unchanged and does not enable stamping.

## 0.2.2

- Require subc-client-rs 0.38.0 for scoped managed calls and watches. This dependency-only patch keeps wire behavior unchanged.

## 0.2.1

- Refresh daemon/control and Rust-client requirements for the extensible supervisor resource API. MCP behavior is unchanged.

## 0.2.0

- Adopt the coordinated protocol 0.36 scope-type dependency family. **Rust migration:** add a wildcard arm to any `ScopeKind` match; `ScopeKind` is now non-exhaustive and includes `Federated`. Existing wire traffic to non-declaring providers is unchanged.

## 0.1.59

- Raise dependency floors for the resource-accounting wire release.

## 0.1.58

- Move the subc-daemon dev-dependency requirement to 0.40.0; no behavior change for the binary.

## 0.1.57

- Adopt the updated route-open types without changing route behavior.

## 0.1.56

- Reword the size-limit replacements. The model now reads that the tool returned N bytes of model-visible output over the limit, that whatever the call did has already happened so it shouldn't repeat it to see the output, and to ask for less output or a file next time. An oversized error message is described as an error's message, with its code kept.

## 0.1.55

- Apply tool-provider 0.15.0's model-visible size limit (65,536 bytes, inclusive) to every final provider reply before Claude Code sees it: immediate replies, replies after a held call resumes, and task results. Questions to the person are unchanged. An oversized reply becomes an `isError: true` result saying the output was discarded, and a task carrying it still completes. It is never cut short, and size never triggers a retry. For a route error, only the provider's message is measured: an oversized one is replaced and the error code kept. Warnings are rate-limited per provider and tool and include a running count.
- The accounting is implemented locally for native MCP replies, checked against tool-provider 0.15.0's copied size samples, and uses `ryu-js` for ECMAScript number formatting without enabling further serde_json features.

## 0.1.54

- Tool override objects accept `upfront` in user and project MCP config. Enabled upfront tools carry `_meta["anthropic/alwaysLoad"]: true` for Claude Code, preserving other metadata, and appear directly beside the search meta tools in search mode while remaining searchable and invokable through them. Magic Context's `ctx_reduce`, `ctx_expand`, `ctx_search`, `ctx_memory` and `ctx_note` default to upfront; an explicit `false` opts out. Upfront never enables a disabled provider or tool.

## 0.1.53

- Upgrade to project-free protocol 0.34 route identities. Keep the shim folder separately for gateway configuration, and keep project attribution in the local session scope's selected workdir.
- During reconciliation, pass the available local session selector to every desired tool provider opened there, regardless of `scope-workdir/v1`. The daemon fills compatibility identity fields from the selected session workdir for targets without `bind-no-project/v1`. Independently, targets without `scope-workdir/v1` do not receive stamp `workdir` or `project_id` members.
- After local attribution fails, warn once when reconciling a nonempty provider set, including the reason, session ID and sorted currently desired provider IDs before opening their routes. Later-discovered providers do not trigger another warning. These project-free routes remain unscoped with no internal project root; targets without `bind-no-project/v1` receive `/` as the compatibility identity root fallback.

## 0.1.52

- Log the module and daemon code when a tool call starts waiting out a refusal
  that proves the call was not delivered; no request content is logged.
- Outage integration tests wait for that classification before releasing a held
  drain or cancelling the call, rather than assuming a quiet period means the
  first refusal has arrived. A delayed-call regression covers that distinction.

## 0.1.51

- Use subc-client-rs 0.32.17's shared non-delivery proof before retrying a data-plane refusal or reporting `nothing was sent`. The refusal must carry `DAEMON_ORIGIN` from a daemon at least 0.37.15. Retain the version from the connection info passed to the successful handshake: authentication checks the daemon ID against that file, but its HMAC does not cover the version. Module-origin errors, absent labels and older or unknown daemon versions may have run and are never replayed or described as unsent. A locally refused route open still proves that no tool request was sent.
- Do not copy `detail.send_outcome` from a module's error into host-facing send-outcome metadata. A module may send an error after executing the call, so its claim of non-delivery cannot make a host retry safe.
- Integration tests share a loaded-runner registration budget and include the child process's stderr when registration fails, so slow starts are waited for and failed starts show their cause.

## 0.1.50

- Builds against subc-daemon 0.38.0. No change to the gateway itself.

## 0.1.49

- MCP tasks for 2026-07-28 hosts (the `io.modelcontextprotocol/tasks` extension). When a tools/call's request declares the extension in its `_meta` client capabilities and the module has not answered within 5 seconds (`SUBC_MCP_TASK_PROMOTION_DELAY_MS`), the tools/call is answered with a task handle (`resultType: "task"`) and the module call goes on. A module question turns the call into a task at once. Either needs a free task slot (see below). Quicker calls are answered inline as before. The host polls `tasks/get` (`pollIntervalMs` is 1000) for `working`, `input_required` (the module's question in `inputRequests`, under the same `in_reply_to` rules as a question returned in a tool call's answer (MRTR, multi-round-trip requests)), `completed` (the module's result, or the shared outage block) or `failed` (the JSON-RPC error the call would have returned, including a route that closed under the call). `tasks/update` passes the host's answer to the module, and an unanswered question is declined to the module after the reverse-relay TTL while the task keeps running. `tasks/cancel` cancels the module call exactly as cancelling the tools/call does. A task never sends the call again. A finished task is kept for 5 minutes (`SUBC_MCP_TASK_RESULT_TTL_MS`, reported in `ttlMs`; a running task reports `null`), and a session keeps at most 32 tasks: the oldest finished task makes room early, and when all 32 are running a further call stays inline. `tasks/*` on the exact id of a task the session handed out but no longer keeps is refused as expired (invalid params), and on any other id as unknown. Tasks end with the host's session, which cancels their module calls. Hosts that send `initialize` are not offered tasks: their `initialize` answer and their "method not found" for `tasks/*` are unchanged.
- Task status isn't pushed on `subscriptions/listen` yet; the host learns it by polling. rmcp 3.8 can't serve the push: its `SubscriptionFilter` has no `taskIds`, its acknowledgement can't list accepted task ids, and its subscription sink refuses task notifications.

## 0.1.48

- Serves MCP 2026-07-28. A host on that revision sends no `initialize`, so the gateway starts the session (scope record, project resolve, provider routes, catalog lifecycle) on the host's first request, once per session; a failed scope registration still logs one warning and falls back to unscoped routes. The scope's workdir is the shim's project root, because `roots/list` is a server-to-client request. Hosts that send `initialize` (2025-11-25 and older) keep their exact behaviour, and a host that sends `initialize` naming 2026-07-28 is still answered with 2025-11-25.
- A 2026-07-28 host is never sent a server-to-client request. When a module asks `elicitation/create` during a tools/call, that tools/call is answered in the MRTR form (`resultType: "input_required"`, `inputRequests`, `requestState`), the module's call stays open, and the host's follow-up call with `inputResponses` hands the module its answer and returns the module's result. One question per call at a time; a host that does not come back within the reverse-relay TTL (10 minutes, `SUBC_MCP_REVERSE_RELAY_TTL_MS`) is answered to the module as a decline. Sampling and roots requests from a module are refused for these hosts.
- A reverse request may name the forward call it belongs to in an optional top-level `in_reply_to` field (docs/reverse-requests.md §5.1). A 2026-07-28 host gets the question under exactly that call; without the field the question is accepted only when one call is waiting on the route, and refused when several are. Older hosts are unaffected.
- List changes reach 2026-07-28 hosts on `subscriptions/listen`. That revision forbids unsolicited notifications, so the gateway sends a host on it `notifications/tools/list_changed` and `notifications/prompts/list_changed` only on a stream the host opened, and only the types that stream asked for (`toolsListChanged`, `promptsListChanged`); other filter fields are not accepted. The stream is fed by the same catalog poller, provider-goodbye, reconnect and config-refresh events that send `initialize` hosts their notifications, so both revisions see the same changes. Opening a stream starts the session if it is the host's first request. A 2026-07-28 host with no stream open is sent nothing and sees changes on its next list. Progress notifications for a call are sent as before.

## 0.1.47

- The outage block's `detail` line lists object keys in sorted order on every
  build. serde_json's map order depends on a build feature, so a workspace
  build and a package build rendered the same detail differently.
- Tests no longer depend on `cortexkit-role-llm-runner`. Its `serde_jcs`
  dependency turned on serde_json's `float_roundtrip` for every crate in a
  workspace test run, which broke another crate's test. The crate's published
  outage samples are copied into `test-vectors/tool-outage-v1/` instead.

## 0.1.46

- A tool call whose provider module is restarting or down no longer fails as a JSON-RPC error when the daemon proves the call never reached the module: the daemon refused the route.open the call needed (a conversation route, or the provider's route reopened while the call waits), or answered the request itself with `module_reloading`, which it only does before forwarding. If the daemon's code is retryable (`module_reloading`, `module_warming`, `target_unavailable` and the others `is_retryable_route_open` lists), the gateway sends the call again with backoff for up to 90 seconds; a call that then succeeds returns its normal result. The host cancelling the call ends the wait. A terminal code, or a refusal still standing after 90 seconds, returns a normal tool result with `isError: true` and one text block in the outage format every CortexKit runner uses (`cortexkit-role-llm-runner` 0.7.9, CONTRACT §4.4 and §11.4): the message, then `module:`, `code:` (the daemon's code verbatim), `detail:` (when the daemon sent one, as one line), `nothing was sent`, and for a retryable code a `retry:` hint. A member that would break the format's rules is left out, never cut. Every other failure is unchanged and never retried: timeouts, lost replies, outcome-unknown, protocol and provider errors, including a `target_unavailable` Error answering the request. `SUBC_MCP_OUTAGE_WAIT_MS` overrides the 90-second wait (used by the tests).
- The block's rendering is a copy of the shared crate's `render` and member rules, because depending on the crate would add five packages the gateway does not otherwise build. The crate is a dev-dependency, and a test checks the copy renders every sample in its `valid-error-outputs.json` exactly as the crate does.

## 0.1.45

- Moves the gateway to rmcp 3.8 (from 1.7), which needs Rust 1.88 or later. No behaviour change for current hosts. A host that asks for 2025-11-25, 2025-06-18, 2025-03-26 or 2024-11-05 in `initialize` still gets that version back, and results carry no `resultType` field. Reverse elicitation requests and progress notifications work as before. A host asking for 2026-07-28 is answered with 2025-11-25, because the gateway does not serve 2026-07-28 yet. A request that names 2026-07-28 in its own `_meta` without `initialize` is refused as an unsupported version. Host messages still have no size limit; rmcp 3 would otherwise drop any line over 16 MiB. A provider's `"structuredContent": null` is still left out of the result, as rmcp 1.7 did.

## 0.1.44

- Tests only: removed a duplicate manifest unit test; the executable manifest test still checks `runtime_computed`. No behaviour change.

## 0.1.43

- Takes subc-protocol 0.33 and the matching daemon, control and transport releases. The gateway sends no `output_refs`: only an llm-runner resolves an agent's references to earlier tool output. No behavior change.

## 0.1.42

- The session record's working folder, and the root sent to Entorhinal's `resolve`, use the canonical spelling the daemon stores. On Windows, `std::fs::canonicalize` returned the verbatim `\\?\C:\` form, so Entorhinal was asked to resolve a root string no project was registered under.

## 0.1.41

- Own a minimal session scope for MCP connections without a valid `CK_INSTANCE_TOKEN`. After initialization, request the client's roots and normalize the first root to its enclosing git checkout or worktree. With no roots capability or an empty roots list, use the shim's project root and log the fallback; invalid/non-local roots, roots errors and timeouts also fall back to that root with a warning. Resolve the folder once through Entorhinal before registering the record; implicit, refused and unavailable answers leave `project_id` unset. The folder and project remain fixed for the session, and disconnect ends the record. Attribution uses current supervised-launch scope authority, independent of `reserved`, and is attempted only when `server.describe` advertises workdir support. Unsupported daemons, scope refusals and attribution failures leave routes unscoped without losing tools or stopping catalog refresh. Startup route-attestation requirements are unchanged.
- Open local provider routes under that record only when the provider declares `scope-workdir/v1`; legacy bind bytes and `BindIdentity.project_root` remain unchanged. Gateway-hosted sessions never acquire a local record, even when the gateway fails. Log the selected owner at attach. An optional `scope` selector in a per-call gateway `session.resolve` answer is forwarded to the conversation route, with a separate cached route for each selector and epoch.

- Honor daemon GOODBYE immediately even while a scope sync/apply RPC is pending: fail the unfinished change explicitly and end supervision instead of treating the stop as a recoverable attribution refusal. A scope timeout remains nonfatal, and a subsequent GOODBYE still stops the module without waiting for socket EOF.

## 0.1.40

- Bind each Claude Code tool call to the conversation that made it, for tool providers that declare `mcp-conversation-binding/v1` in their manifest's `capabilities.provides`. Claude Code's lead agent and its subagents share one MCP connection, whose routes are bound to the launch's instance token, so a subagent's call to a conversation-scoped tool (Magic Context's `ctx_reduce`) acted on the lead agent's conversation. Now, when a call to an opted-in provider carries `_meta["claudecode/toolUseId"]` and the shim has an instance token, the gateway's `session.resolve` (`{instance_token, tool_use_id}`, waited on for up to 8 s) decides the route by the shape of its answer. `{session}` sends the call on a route to the provider bound to exactly that session: every other bind field (project root, harness) copied from the attach route, opened on first use, reused afterwards, at most 32 per MCP connection, and closed with GOODBYE when the connection ends. An answer with neither `session` nor `unresolved` comes from a gateway that predates per-call resolution (`{session_id, last_traffic_ms}` or `{session_id: null}`) and keeps the call on the attach route, unchanged. An `unresolved` answer, a gateway error, a timeout, a malformed answer (for example a non-string or empty `session`), a malformed tool-use id, or the route cap returns a tool error naming the reason and sends nothing to the provider; none of these falls back to the attach route. Providers that do not declare the capability, calls without the `_meta` key, and shims without an instance token are unchanged.

## 0.1.39

- When the daemon connection stays down for the existing 10-second replacement window, tell the host to stop CortexKit tool calls and ask the user to run `ck setup` or restart the CortexKit service. MCP error data adds `recovery: "user_action_required"`; hosts should pause new calls until the user confirms service is restored. `send_outcome: "not_sent"` and `request_dispatched: false` are unchanged. Stale routes and brief connection races retain neutral not-sent diagnostics without the recovery field; already-sent requests retain their unknown-outcome warning.
- Print a plain stderr diagnostic when the shim's gateway connection file is missing or its port refuses connections, identifying the gateway as unreachable without claiming the daemon is down.

## 0.1.38

- Move to subc-control 0.32 and subc-client-rs 0.30. No behavior change.

## 0.1.37

- Upgrade scope wire dependencies to subc-protocol 0.32 and subc-daemon 0.36.

## 0.1.36

- Require `subc-daemon` 0.35, whose public config types gained the `privileged_operator_prompt` setting. The MCP gateway's behaviour is unchanged.

## 0.1.35

- Test-only: verify the `--ck-domain` probe exits successfully with startup
  prerequisites deliberately unavailable, without asserting a wall-clock
  duration.

## 0.1.34

- Update the internal MCP gateway to `subc-protocol` 0.31, `subc-control` 0.30 and `subc-transport` 0.12 for the call-mode release. MCP clients need no request changes: the daemon derives mode from scope, not payloads. Providers handling calls opt into `call-modes/v1` separately; legacy non-delegating run and flow routing remains supported.

## 0.1.33

- Keep response and error events in one waiter in the initialize-boundary reverse-request test, so a provider response arriving before the raw client's stdio write completion cannot be discarded by an error-only waiter. Add a deterministic response-first regression; MCP runtime behavior and timeout budgets are unchanged.

## 0.1.32

- Expect the shared accessor's named-pipe nonce source in supervised Windows provenance tests; Unix still expects the descriptor source.

## 0.1.31

- `ck-subc-mcp --ck-domain` prints a one-line description and exits. `ck` runs
  that check on a `ck-<name>` program before treating it as `ck <name>`, so the
  gateway can now be configured as `ck subc-mcp shim --harness <name>`, and new
  installs no longer need the gateway on PATH. It answers before logging starts
  and before the supervised-launch check, which would otherwise refuse a run
  outside the daemon.

## 0.1.30

- Moves to `subc-protocol` 0.30, `subc-control` 0.29 and `subc-daemon` 0.33. No behaviour change.

## 0.1.29

- Test-only: configure the `ck-subc` daemon executable to give each supervised test module a separate macOS privacy identity.

## 0.1.28

- Test-only: the tests' helpers (temporary directories, process-liveness checks, and copies of test programs under `ckdev-` names) now come from the published `cortexkit-test-support` crate, which other CortexKit repositories also use, instead of a private copy in this repository. No runtime change.

## 0.1.27

- Build time only: the build script watches the workspace `Cargo.lock` only when it exists. Built from a registry or vendored copy there is no workspace lock two levels up, and cargo treats a missing watched path as always changed, so every consumer rebuilt this crate on every build.

## 0.1.26

- Build time only, no runtime change: the build script, which stamps the git commit into the binary, no longer recompiles the crate on every cargo run in a git worktree. It watched `.git/HEAD` and `.git/refs` paths that don't exist when `.git` is a worktree's file, and cargo treats a missing watched path as always changed. It now resolves paths with `git rev-parse --git-path` and watches only the existing HEAD, current branch ref, `packed-refs` and index, so a rebuild happens only when the checked-out commit or the index changes.

## 0.1.25

- Update the test daemon dependency to subc-daemon 0.32 whose macOS launches give each supervised module its own privacy identity.

## 0.1.24

- Updates the daemon and wire dependency cascade for subc-protocol 0.29.0 (`ToolCallRequest.preset` and `ScopeAttributes.flow_id`), a release breaking for Rust struct literals. The gateway sends no preset because its MCP host supplies none; providers must decide explicitly what an absent preset gets.

## 0.1.23

- Preserve outcome-unknown metadata when a provider closes a dispatched request.
- Keep attached sessions alive across transient shim accept failures.
- Release completed prompt relay routes and omit combined tool names exceeding 64 characters.

## 0.1.19 — 2026-10-01

- Takes `subc-protocol` 0.28.0 and `subc-daemon` 0.27.0. The gateway sends no `origin` on the tool calls it routes, because those calls come from the host it serves rather than being relayed for another caller, and it declares no `role_versions` on the routes it opens. No behavior change.
