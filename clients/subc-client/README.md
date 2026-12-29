# @cortexkit/subc-client

> [!WARNING]
> **Alpha.** @cortexkit/subc-client is in early development and is not yet released for general use.
> Breaking changes will happen between versions, including changes to its settings,
> stored data and interfaces. Pin an exact version if you depend on it.

TypeScript client for the [subc](../../README.md) daemon. It speaks the same
loopback-TCP transport by default, with an opt-in same-user local socket or pipe,
wire-compatible **byte-for-byte** with `subc-transport` (the HMAC-SHA256
handshake) and `subc-protocol` (the 21-byte v2 envelope and channel-0 control RPCs).

Use it when a TypeScript/JavaScript process needs to reach a subc-routed module
(e.g. a provider module exposing a tool surface or a management surface).

## Install

It ships as source (no build step) and runs on Bun or Node ≥ 18 — the only
imports are `node:net`, `node:crypto`, and `node:fs`.

```jsonc
// from the subconscious monorepo
"dependencies": { "@cortexkit/subc-client": "workspace:*" }
```

## Usage

A consumer authenticates, optionally lists the catalog, opens a route to a
target module, then issues requests using the returned immutable route handle. There is no
client `HELLO` — `HELLO` is module-registration only.

```ts
import { SubcClient } from "@cortexkit/subc-client";

const client = await SubcClient.connect({});

// Optional: discover what is registered.
const modules = await client.catalogList();

// Open a route to a management-surface module and call it.
const route = await client.routeOpen(
  { kind: "management_surface", module_id: "ai-provider-quota" },
  { project_root: process.cwd(), harness: "my-harness", session: "session-1" },
);

// request() resolves to the module's full Response body (the parsed JSON),
// NOT an unwrapped field. A module decides its own response envelope; this one
// wraps its array under `result`, so read `body.result`.
const body = await client.request(route, { method: "usage.get", params: {} });
const usage = body.result; // ProviderUsage[] for the ai-provider-quota module

await client.closeRoute(route);
client.close();
```

Pass `{ connectionFile }` to connect by a known path, without discovery. If you
only need the path, call `discoverConnectionFile()` from `@cortexkit/subc-client`.
It honors `SUBC_CONNECTION_FILE`; `discoverConnectionFile({ explicitPath })`
searches only the supplied path. `ConnectionFileDiscoveryError` names each
attempted path and its reason in `tried`. Its `code` is
`CONNECTION_FILE_NOT_FOUND` if all candidates were absent, or
`CONNECTION_FILE_UNUSABLE` if any candidate could not be used or the optional
`timeoutMs` deadline expired.

Windows exception: Rust checks the ACL of the open handle, which Node and Bun
cannot do. Discovery only accepts regular files inside the user's profile with
no detected link or reparse point. Other users cannot write into another user's
profile without administrator rights by default; the client proves the file's
key in both directions. An explicit path passed to `SubcClient.connect` retains
the existing Windows behavior instead.

To use the daemon's Unix socket (macOS/Linux) or named pipe (Windows), opt in
when connecting:

```ts
const client = await SubcClient.connect({ transport: "local" });
```

Every connection attempt, including each reconnect, reads `local_endpoint` from
the current owner-checked connection file. An absent key gives
`local_endpoint_absent`; a failed local connect preserves its error (as the
`cause` of `DaemonUnavailableError` for connection-unavailable failures). Local
mode never falls back to TCP. Both transports use the same handshake and frames.
Providers registering modules still use TCP.

### v2 route-handle migration

Route identity is now an immutable `RouteHandle { channel, epoch }` bound to the
connection that opened it. `routeOpen()` returns a handle, and `request()`,
`subscribe()`, `routePoll()`, `cancel()`, `closeRoute()`, and
`closeRouteChannel()` all require that handle. A handle retained across reconnect
fails locally with `StaleRouteHandleError` and emits no frame. The former
`closeRoute(target, identity)` managed-cache operation is now
`closeManagedRoute(target, identity)`; no public operation accepts a bare channel.

`connect()` runs the full handshake before resolving: `ClientHello` →
verify the server's proof **and** the daemon id from the connection file →
`ClientAuth`. A wrong key, an impostor daemon, or a tampered connection file
fails loud with an `AuthError` rather than connecting insecurely.

### Routing notes

- **Correlation, not order.** Every request carries a correlation id; replies are
  matched by `(channel, epoch, corr)`, never by arrival order. subc may interleave a
  control reply ahead of another exchange's response on the same connection.
- **Priority.** Channel-0 control RPCs and data-plane requests are sent
  `Interactive`. `request()` accepts `{ priority, admissionClass, timeoutMs, onProgress }`;
  `onProgress` receives interim `Push`/`StreamData` frame bodies before the
  terminal reply.
- **Errors.** A module that returns a `FrameType::Error` frame surfaces as a
  thrown `SubcError` carrying the canonical `{ code, message }`.
- **Connection-file security.** On unix the file must be owner-only (`0600`); a
  group/world-readable file is rejected, because the key has effectively leaked.

### Unavailable daemon

First connect still makes one attempt. After a lost connection, a managed call
that hasn't sent its request waits up to 60 seconds for CortexKit to answer, or
until its own `timeoutMs` deadline or cancellation, whichever comes first.
Waiting calls share attempts, and each attempt reads the connection file again.
A custom `reconnectBackoff` replaces the default schedule and 60-second limit.
Background reconnects without a waiting call still use the short schedule.
`outcome_unknown` still means an already-sent request may have executed; the
client doesn't send it again when the connection drops.

If the connection file is missing, the first connection is refused, or retrying
doesn't restore the connection, the client can report `DaemonUnavailableError`
with `kind: "not_sent"`. Its message says the call was not sent, suggests trying
once more later, and points to `ck doctor` if CortexKit still doesn't answer.
The `recovery: "user_action_required"` field is unchanged for compatibility.
`code` is the underlying error code when present, and `cause` is the underlying
error. A caller's own deadline while waiting is reported as `request_deadline`.

### Scoped routes

Use a daemon advertising `scopes/v1` and pass a selector to `routeOpen()` or to
managed `call()` / `callBinary()` options:

```ts
const scope = {
  owner: { kind: "reserved", module_id: "session-owner" } as const,
  ref: "session-1",
  scopeEpoch: 1,
};
const route = await client.routeOpen(target, identity, { scope });
await client.call("provider", "echo", {}, { scope });
// Close only this scoped managed route, not the unscoped or another scope's route.
await client.closeManagedRoute(target, identity, { scope });
```

The daemon checks who the caller is from its own connection record, not from the request: the caller must be the module that registered the scope (its owner), or a module the owner listed as a carrier on that scope record.
Passing `scope` does not grant that authority: use the supervised caller's
`consumerIdentity` (or its default environment identity) as usual. `owner` uses
the existing `Principal` type; the reserved form above is the normal case, and
the daemon refuses other owner kinds.

The exact wire selector is
`scope: { owner: { kind: "reserved", module_id: "session-owner" }, ref: "session-1", scope_epoch: 1 }`.
With no selector, there is no `scope` key. A reserved owner's module id and the
ref must be non-empty strings, and `scopeEpoch` must be present and a safe
non-negative integer (zero is valid); invalid selectors fail locally before I/O.

Managed routes are cached separately by target, bind and consumer identities,
reverse-request registry, and the whole scope selector (owner, ref, epoch). Scoped
and unscoped calls never share a route, nor do different scopes or daemon
incarnations. A reconnect opens no routes: the next managed call opens a fresh
one under its selector. Handles from `routeOpen()` and subscriptions end with the
connection, so open those again yourself.
`scope_not_synced` and `scope_changed` refusals retain the managed path's retries
within the caller's deadline. A scope-revocation close (such as `scope_ended` or
`scope_carrier_removed`) is terminal: no later managed call reopens that cache
entry, not even after a reconnect. Use a new selector for a new
session; reload and restart close reasons still permit reopens.

### Answering a provider's questions

A provider can ask the caller something during a call. Register the handlers in
a `ReverseRequestRegistry` and pass it with the call:

```ts
import { ReverseRequestRegistry } from "@cortexkit/subc-client";

const reverseRequests = new ReverseRequestRegistry();
reverseRequests.onRequest("elicitation", (body, { signal }) => askThePerson(body, signal));
await client.call("provider", "deploy", {}, { reverseRequests });
await client.closeManagedRoute(target, identity, { reverseRequests });
```

`signal` aborts when the module takes its question back, for example because it
waited too long, or when the route ends. Close the question on the screen then:
the module no longer gets the answer.

Managed calls share a route only when they carry the same registry object, so a
question always reaches the handlers of its own call. Calls without handlers go
on sharing one route. Use one registry for all calls that share a route, and
don't make a new one for each call: every registry keeps a route open until you
close it. When you're done with a registry, close its route with
`closeManagedRoute()`. If you pass a registry that no call has carried, all
routes with the same method families and otherwise matching options are closed.

A call's `timeoutMs` covers opening the route and the one resend after a refusal
too. When the time has run out before the request is sent, the call ends with
kind `not_sent`. Decide by the kind, not by the code: the code is
`request_deadline`, or that of the last refusal such as `module_reloading`, or
absent when the call was still waiting for a free place to open its route.

### Tool provider calls

Managed `call()` always sends a management envelope (`{ method, params }`).
To invoke a tool on a `tool_provider` route, use `callTool()` instead — it
sends the `ToolCallRequest` body the provider decodes (`{ name, arguments }`,
plus only the optional members you supply):

```ts
const reply = await client.callTool("grep-provider", "grep", { q: "x" }, {
  tool_call_id: "wal-intent-42",
});
```

`callTool()` opens and caches a `tool_provider` route on the same managed
route path `call()` uses, returns the provider's reply the same way, and
inherits `call()`'s retry and eviction behaviour. `call()` with
`targetKind: "tool_provider"` — per call or as the client's default —
refuses locally with code `tool_provider_requires_call_tool` before opening a
route.

### Writing a tool provider

A module that serves agent tools declares two things: the `tool_provider` role,
which lists its tools, and `tool-provider/v1` in `capabilities.provides`, which
is how other modules find it. `onBind` then learns who opened each route:

```ts
import { PROTOCOL_VERSION, SubcProvider, type RouteHandle } from "@cortexkit/subc-client";

const callers = new Map<RouteHandle, string>();

const provider = await SubcProvider.connect({
  connectionFile: process.env.SUBC_CONNECTION_FILE!,
  manifest: {
    module_id: process.env.SUBC_MODULE_ID ?? "greeter",
    module_version: "1.0.0",
    protocol_ver: PROTOCOL_VERSION,
    trust_tier: "reviewed",
    capabilities: { provides: ["tool-provider/v1"] },
    provides: [{
      role: "tool_provider",
      tools: [{
        name: "greet",
        description: "Say hello to the calling agent.",
        execution_mode: "pure",
        schema: { type: "object", properties: {} },
      }],
      identity_scope: ["session"],
      concurrency: "stateless_parallel",
      emits_push: false,
      sub_supervises: false,
    }],
    consumes: [],
    bindings: {
      storage: { kind: "sqlite", scope: "project", owns_schema: false },
      vault_grants: [],
      identity: { requires: [], optional: [] },
    },
  },
  onBind: ({ handle, scope, role_versions }) => {
    const version = role_versions?.["tool-provider"] ?? "v1";
    if (version !== "v1") return { accept: false, message: `tool-provider ${version} is not supported` };
    // No scope means that the daemon doesn't vouch for any agent on this route.
    if (!scope?.owner_authorized || !scope.attributes.agent_id) {
      return { accept: false, message: "this module serves agents only" };
    }
    callers.set(handle, `${scope.attributes.agent_id} (${scope.kind})`); // "agent-7 (worker)"
    return true;
  },
  onRouteGone: (handle) => { callers.delete(handle); },
  handler: (handle, body) => {
    const call = JSON.parse(new TextDecoder().decode(body)) as { name: string; arguments: unknown };
    if (call.name !== "greet") throw new Error(`unknown tool ${call.name}`);
    return new TextEncoder().encode(JSON.stringify(`Hello, ${callers.get(handle)}`));
  },
});
await provider.closed;
```

- `scope` comes from the daemon, never from the caller, and stays the same while
  the route is open. `scope.kind` is `head` for an agent's main session and
  `worker` for a session that works for one; `scope.parent` names the session
  it belongs to. Its members keep the daemon's names, such as `ref` and
  `scope_epoch`.
- `agent_id` says who is calling. Act on the agent's behalf only when
  `owner_authorized` and `attributes.delegates` are both true.
- When a route has no scope, `scope` is absent. Don't work one out from
  `identity`: the caller writes that itself.
- When the daemon sends a scope that this SDK can't read, the SDK refuses the
  bind with `invalid_request` before `onBind`, as the Rust SDK does.
- `role_versions` is what the caller says it speaks. It grants nothing.
- `connect()` checks `capabilities` before it connects. An unknown member, a bad
  capability name or a repeated one rejects with code `invalid_manifest`; the
  message and `detail.field` name the member, such as `capabilities.provides[0]`.
- A module that reads or changes chats declares it in `hooks`, and nothing
  happens before the person has allowed it. `connect()` refuses a wrong shape the
  same way. See
  [What a module does in chats](https://github.com/cortexkit/subconscious/blob/master/docs/module-surface.md#32-what-a-module-does-in-chats).
  To read what other modules declare, call `readCatalogHooks(entry)` on a catalog
  entry. It keeps `malformed` (say that the declaration can't be read, and leave
  the module out) apart from `undeclared`.

`onBind`, `onBound` and `onRouteGone` run beside the SDK's frame reader, so each
of them can wait for a request on the same provider, such as a settings read:

- For one route channel they run one after another: `onBind`, `onBound`, then
  `onRouteGone`, and only then the `onBind` of the channel's next route. Different
  channels don't wait for each other, so callbacks of different routes can
  overlap at every `await`. At most 16 `onBind` calls run at a time.
- A route that the daemon gives up before its `onBind` has started never reaches
  the module.
- A route's requests reach `handler` once its `onBound` has finished, so prepare
  in `onBound` what they need. Start work that lasts as long as the route without
  returning its promise.
- When a route ends, its requests are aborted at once. `onRouteGone` follows when
  the route's earlier callbacks have finished. At the end of the connection, the
  SDK waits up to two seconds for `onRouteGone` calls that are still running.
- After a reconnect or a live upgrade, the new connection doesn't wait for the old
  one's callbacks. They can overlap with new ones, also for the same channel
  number, so keep a route's state under its handle. `onRouteGone` of an old route
  still comes after its `onBind` and `onBound`.

The provider runs at most 64 requests at a time; more wait for a free slot.
`health` doesn't wait for one, so a busy module still answers its health check.
Keep `health` quick: the daemon restarts a module that doesn't answer in time.

Declare a capability only when the module does what it promises. Some of them
make the daemon send more on a bind: `scope-workdir/v1` adds `scope.workdir` and
`scope.project_id`, and `call-modes/v1` adds `scope.expires_at_ms`.

### Operator reviews

Inside a provider handler, pass its route handle to
`provider.confirmOperatorReview(review, context.handle, operation)`. The SDK uses
`review.title` as the summary and returns the confirmed `request_id` and
`review_digest`, along with the answering surface and device when supplied. Apply
only the unchanged write that was reviewed, and only once. The helper waits up
to 295 seconds; allow at least 300 seconds on the initiating consumer call.

`provider.supportsOperatorReview()` reads the current connection's advertisement.
`provider.operatorReviewReady()` reports whether Desktop and paired-device
review surfaces are ready; it is only a hint. The confirmation helper checks
support again at the time of the request. It will not retry or fall back to a
summary, and a reply without both binding fields is not an approval.
`provider.confirmOperator(summary, context.handle, operation)` is for writes
that only need legacy summary confirmation, not a fallback for reviews.

### Owning scopes

A supervised, registered provider can publish scopes for its current launch.
Configure the owner as a reserved module in the daemon and run this with Bun:

```ts
import { managementSurfaceManifest, SubcProvider } from "@cortexkit/subc-client";

const provider = await SubcProvider.connect({
  connectionFile: process.env.SUBC_CONNECTION_FILE!,
  manifest: managementSurfaceManifest({
    moduleId: process.env.SUBC_MODULE_ID!,
    operations: [],
  }),
  handler: async (_route, body) => body,
});
const reply = await provider.scopeSync(1, [{
  scope_ref: "rig-session",
  scope_epoch: 1,
  kind: "head",
  workdir: process.cwd(),
  carriers: [{ principal: { kind: "reserved", module_id: "test-client" } }],
}]);
if (reply.results.some((result) => result.outcome === "refused")) {
  throw new Error(JSON.stringify(reply.results));
}
await provider.closed;
```

Set `SUBC_CONNECTION_FILE` to the daemon's connection file in the owner's
configured environment. The daemon supplies `SUBC_MODULE_ID` and its launch nonce.

`scopeSync(generation, scopes): Promise<ScopeSyncReply>` replaces the owner's
whole set, ending omitted scopes. `scopeApply(generation, upsert, end):
Promise<ScopeApplyReply>` changes only named scopes, after a successful full
sync on the same connection. Both operations share a strictly increasing
generation sequence. After reconnect, sync the full set again before applying
deltas. To end one scope, use
`await provider.scopeApply(2, [], [{ scope_ref: "rig-session", scope_epoch: 1 }])`.

`ScopeRecord` uses Rust input names: `scope_ref` (sent as `ref`), `scope_epoch`,
`kind`, `parent`, `child_owners`, `carriers`, `expires_at_ms`, `workdir`,
`project_id`, `bind_proof_sha256`, `replace_only_if_idle`, and `attributes`.
Parents and end inputs also use `scope_ref`. Attributes include `agent_id`,
`on_behalf_of_agent`, `delegates`, the flow identity fields and `run_id`; only
owners in `scope_authority_owners` may set nonempty attribution. Unknown nested
input fields are rejected, not silently dropped. Numeric inputs must be safe
non-negative integers. Optional null values, empty default lists, false flags
and empty attributes are omitted exactly as in Rust.

Replies retain the daemon's `ref` field names. Inspect `results` for each
upsert's outcome and refusal `code`/`message`, `end_results` for explicit ends,
and `ended` for ended scopes (normalized to `[]` when absent). Whole-call
refusals throw `SubcProviderError` with the daemon's code; unsupported operations
fail locally with `not_supported`. Calls time out after ten seconds; a timeout
does not prove the mutation was unapplied. Workdirs must be absolute and are
canonicalized by the daemon. A target providing `scope-workdir/v1` receives the
directory as `workdir` in the bind's `scope`. A carrier uses the selector shown above
with its own supervised consumer identity; the selector alone grants nothing.

### In-place daemon upgrades

Set `liveUpgrade: true` on a supervised Linux or macOS provider only after it can
rebuild its connection-local state. The SDK resumes an announced upgrade over
the daemon's local socket, keeps the same provider, and leaves `provider.closed`
pending. An ordinary disconnect or a refused or expired resume still ends a
supervised provider as usual.

- Scope owners should implement `async resumeScopeSync(provider)` and return
  `{ generation, scopes }` with the full surviving set, including its persisted
  scope epochs. The SDK sends it before any other frame on the new connection.
  Do not call outbound methods from this hook; they are still fenced.
- In `onReconnected(provider, outcome)`, rebuild watches, subscriptions, routes
  and consumer connections. `outcome` is `undefined` when no sync was attempted,
  `{ ok: true, reply }` when it returned a reply (inspect the per-record results),
  or `{ ok: false, error }` on refusal or failure. Configuration refresh runs
  independently, so the hook can wait for it or make its own round trips.
- Between the announcement and resume startup, newly fenced calls fail with
  `kind: "not_sent"` and `code: "daemon_upgrade"`. A written call without a
  terminal reply may have run; do not assume it is safe to resend. Inbound data
  handlers can finish, but old routes and their replies do not resume.

### Opt-in configuration delivery

Pass `config: ModuleConfigOptions` to `SubcProvider.connect()` to list
`config.review` in HELLO `control_ops`. It does not change the manifest.
`provider.subcCapabilities` retains the current HELLO_ACK capabilities, including
`config.gate`; reconnect replaces them and sends one new declaration. A provider
without `config` keeps its existing behavior.

The callbacks separate these responsibilities:

- `declaration` supplies the schema, `user_file` and `project_dirs`.
- `review(request)` is pure: use only the supplied immutable layer snapshots and
  active `base`. Do not read files, environment, network or secrets. Return the
  normalized field changes (including sources/apply kinds) and any refusals.
- `apply(view)` installs the whole supplied view before returning `{result:"ack"}`.
  Return `{result:"nack", reasons:[...]}` only after keeping/restoring the last
  view. Apply `pending` rather than reapplying `active` when both are supplied.
  The SDK reports the exact generation, project and delivery attempt.
- `readFiles()` returns a generation-zero `unstamped` view using the old file
  reader. It runs **only** when HELLO_ACK lacks `config.gate`. A gate refusal
  never calls it. Unstamped views have no delivery attempt to ACK on the wire.

`configLayerBytes(snapshot)` verifies canonical base64 and the raw SHA-256 before
decoding bytes. Missing files return `undefined`, not empty bytes. Paths in a
snapshot are identities, never instructions to open a file. The SDK does not
compute canonical configuration or approval digests; echo daemon-provided ones.

`provider.config.state` and `onState` expose these discriminants:

| Wire status/code | `state` | Meaning |
| --- | --- | --- |
| `unstamped` | `unstamped` | Current file view, applied locally |
| `pending` | `pending` | View applied locally, outcome not yet accepted |
| `active` | `active` | Active view or accepted ACK |
| `failed` | `failed` | NACK/failure; previous view retained if present |
| `config_gated` | `config_gated` | Refusal plus `availability: "last_view"` and `view`, or `availability: "no_approved_config"` with no bytes |
| `not_delivery_target` | `not_delivery_target` | Keep the view, never mark gated; wait for a hint after cutover |
| `anchor_pending` | `anchor_pending` | Keep the view/outcome and retry on a hint or bounded backoff |
| Unknown string | `unknown` with `rawState` | Preserve the spelling; never activate it |

For view statuses other than `active`, `pending` or `unstamped`, `failed` publishes a failed state while `gated` and unknown spellings publish `unknown` with `rawState`; none is applied or acknowledged.

Refusal states include the original error in `refusal.cause`. None ends serving
or exits the process. `onError` reports unexpected transport/protocol/callback
failures without falling back to files. `config.changed` resynchronizes without
blocking the frame reader. A hint with `project_id` queues that project's refresh.
Use `provider.config.refresh(projectId)` to queue one explicitly; queued refreshes
for the same project coalesce, and a refresh requested during an in-flight get
queues one more get. The promise does not confirm activation: use
`provider.config.getState(projectId)` or `onState(state, projectId)` to observe it.
`provider.config.refresh()` and `.state` still refer to the user view; its
`onState` project ID is `undefined`.

Project refreshes are ignored if the daemon lacks `config.gate` and never fall
back to local files. They use the same refusal
routing as user refreshes: `config_gated`, `not_delivery_target` and
`anchor_pending` publish their named states; other refusal codes publish
`unknown` and call `onError`. A get reply naming a different project is a
protocol error reported through `onError`, with no view applied from that reply.

Anchor retry intervals default to 1000 ms and must be 1..30000 ms. Closing the
provider cancels retries. When the daemon lacks `config.gate`, call `refresh()`
to reread the user file after an edit.

See the paired [legacy sample](tests/fixtures/config-sample-legacy.ts) and
[adopting sample](tests/fixtures/config-sample.ts), whose line diff is checked to
stay within 60 changed lines. Run its real-daemon test on Linux after prebuilding
`cargo build --locked -p subc-core --bin ck-subc`:

```sh
RUN_SUBC_CONFIG_LIVE=1 bun test tests/live-config.test.ts
```

That test isolates HOME, the three XDG homes and the connection file. It covers
unstamped declare/get/local apply and explicit refresh, plus the unchanged
non-opted sample. Stamped N+1 delivery, review, NACK, hint handling, gate refusals,
no-approved-config availability, non-target replies and anchor retries are
deterministic wire tests using the committed Rust protocol goldens; they are not
claimed as stamped real-daemon coverage.

### Launch nonce

A module the daemon spawns proves who it is with a launch nonce. On macOS and
Linux the daemon hands it over as a pipe at descriptor 3, named by
`SUBC_LAUNCH_NONCE_FD=3:<inode>`, and during the rollout also as
`SUBC_LAUNCH_NONCE` (which any same-user process can read with `ps eww`).
`launchNonce()` is the one reader: it takes the descriptor only when it is a
pipe with the named inode that holds bytes, reads it to end of file, closes it,
and caches the value and its source (`fd` or `env`) for the life of the
process. A named descriptor that is closed, not a pipe, a different pipe, empty
or malformed throws a `LaunchNonceError` (`NotOpen`, `NotAPipe`, `WrongPipe`,
`Empty`, `Malformed`), leaves the descriptor as it was, and never falls back to
the environment copy. The environment copy is read only when
`SUBC_LAUNCH_NONCE_FD` is absent. `process.env` is never modified.

- `SubcProvider.connect()` sends the nonce in HELLO and rejects with a
  `SubcProviderError` coded `launch_nonce_unavailable` on a refusal. A declared
  `manifest.provenance` gets `launch_nonce_source` filled in when unset.
- `route.open` presents the nonce as consumer identity; a refusal means no
  identity.
- Call `launchNonce()` (or connect the provider) before spawning anything: until
  the first read, descriptor 3 is inheritable. A process spawned afterwards
  inherits the variable but not the pipe, and its accessor refuses by name.
- Every copy of this package in a JavaScript realm shares the cache. A worker
  thread is a separate realm, so read the nonce on the main thread.
- It relies on the write end of the pipe being closed before the module
  starts, as the daemon's handoff does. Node and Bun cannot count the bytes
  waiting in a pipe without reading them, so emptiness is checked with a first
  read, which returns nothing and consumes nothing at end of file; if a writer
  still held the pipe open, that read would block instead of reporting
  `Empty`. (fstat's size is no substitute: macOS reports the waiting bytes for
  an anonymous pipe, but 0 for a mkfifo pipe, and Linux reports 0 for every
  pipe.)

## Testing

```sh
bun run typecheck
bun test          # unit/mock suite; live tests are gated by RUN_SUBC_LIVE=1
RUN_SUBC_LIVE=1 bun test tests/live-scoped-open.test.ts
```

The live-handshake tests boot the real daemon binary
(`target/debug/ck-subc`) and complete the handshake against it — the
byte-identity authority for this client. They skip automatically when the binary
is not built; run `cargo build -p subc-core` first (the CI lane does this; the
package builds the `ck-subc` executable).

The scope admission test uses the same supervised `fake-aft-stub` fixture as the
Rust SDK (built by `cargo build -p subc-core --bins`) to sync an owner's scope and
observe the real provider bind. Live helpers hard-link the daemon as
`ckdev-subc` inside the scratch runtime directory before spawning it, and isolate
all three XDG homes so tests cannot reach the operator's daemon data or config.

## Layout

| File | Responsibility |
| --- | --- |
| `src/envelope.ts` | 21-byte header codec, frame types, flags, priority, admission class |
| `src/connection-file.ts` | read + validate the daemon connection file (owner-only gate) |
| `src/socket.ts` | prefix-first envelope reader and deadline-bounded buffered TCP I/O |
| `src/auth.ts` | HMAC-SHA256 handshake (`computeProof`, constant-time verify) |
| `src/route-handle.ts` | immutable connection-bound `(channel, epoch)` route identity |
| `src/client.ts` | `SubcClient`: route handles, channel-0 RPCs, epoch-aware corr-mux |
| `src/launch-nonce.ts` | the one launch-nonce reader: descriptor 3 or the environment copy, cached |
| `src/provider.ts` | provider bind publication, epoch validation, and routed serving |
| `src/scope-stamp.ts` | strict reader for the scope, role versions and call mode of a bind |
# Supervised registration channels

Modules using the registration channel declare `registration_channel: true` in
their manifest. The SDK validates and adopts the process's one inherited channel
when the provider connects (imports remain lazy), sets close-on-exec, and caches
the decision. It uses that channel for HELLO and provider traffic, never reconnects
it (even with `reconnectOnDrop: true`), and exits on its EOF. Start the provider
before opening consumer connections: one process-wide broker mints fresh,
single-use `self` claims over that registration. Minting or presenting a claim
cannot fall back to `direct`; a refused presentation closes its connection.
Per-request consumer identity overrides are refused on a claim-bound connection.
Ordinary children inherit no channel and connect as `direct`, even if its public
environment metadata was inherited. Nonce-only providers still authenticate on the TCP listener and echo their launch nonce in HELLO.

A TypeScript module running under the configuration gate ships as a
`bun build --compile` executable, not a script launched by Bun. The compiled
program embeds the SDK's native helper and automatically adopts the daemon's
private registration channel when its provider connects.

## Native code and distribution

`clients/subc-registration-native` owns the N-API v8 addon. It shares socket,
close-on-exec and Windows pipe server-PID validation with `subc-os`. A plain
client never loads the addon. When a registration channel is named, a helper
load failure throws `ClaimError` with code `registration_helper_unavailable`;
its message includes the underlying load error, also retained as `cause`.
Provider registration cannot fall back to the launch nonce in that case. A
loaded helper that answers `supervised() == false` still means the metadata is
not this process's channel: adoption returns quietly and legacy behaviour stays
unchanged. With no registration variable, the helper is not loaded.

The SDK-local `RegistrationErrorCode` type lists `registration_helper_unavailable`,
`registration_adoption_failed`, `registration_already_taken`,
`registration_owner_conflict`, `registration_not_ready`, and `registration_closed`.
These are separate from daemon-authored `ClaimRefusalCode` values;
`ClaimError.code` remains a string so unknown refusal codes retain their meaning.

The SDK ships **six** native builds, under its `native/` directory:
`subc-registration-{linux,darwin,win32}-{x64,arm64}.node`, plus the native
package's loader and declarations. Selection uses the running process's platform
and architecture (including emulation). Plain Node/Bun runs load the adjacent file;
compiled Bun programs load the embedded binary. There is no environment override,
system search, download or install-time compilation.
These binaries are loaded code and must be pinned with the SDK inside the
module's release directory, whose code the daemon verifies before launch (the
admitted bundle). Release assembly builds the six targets and collects them in
`native/`; the prepublish check refuses an incomplete six-target bundle.

For development and SDK tests, run `bun run build:native` in this package first.
It builds the new Rust crate in the normal Cargo target directory and stages the
host binary with the loader in `native/`. On Windows it builds the MSVC target
matching the Node process's architecture. Run `bun run typecheck` and
`bun test tests/claim.test.ts tests/registration-channel.test.ts tests/registration-compiled.test.ts`. In CI or remote
verification, build the addon in the same job that runs these tests. Artifacts
are not committed.

### Bundling a program that only calls the service

Import from `@cortexkit/subc-client/consumer` when your app, plugin or script opens routes but
isn't a module of its own. It has the same `SubcClient` and everything around it, without
`SubcProvider`. A bundler then finds no reference to the native helper, which the main entry
brings for modules: about 7 MB for all six systems.

A program that the service or a module starts with a registration channel or a helper claim needs
the main entry. From the client-only one it gets `registration_helper_unavailable`.

### Bundling for the script runner

Use `bun build --target=bun --format=esm --conditions=ck-script-runner --outfile=example.js entry.ts`
to create a single ESM bundle for `ck-script-runner-bun`. The condition selects a
registration helper loader that uses only the runner's provided `ck:registration`
module, without native-addon fallbacks. Without that provided module, registration
fails with `registration_helper_unavailable`. Normal Node and Bun imports retain
the package-local native helper. Check the result with
`ck-script-runner-bun --check example.js` before configuring it as a script module.

### Releasing the npm package

1. Update `package.json` and the changelog, commit the release, and wait for the
   PR or `train/**` checks. Changes to the SDK, its native helper or the npm
   workflow run the six-target build and assembly without publishing. The final
   bundle-check step runs `bun run prepublishOnly` (the TypeScript build plus
   `node scripts/check-registration-bundle.mjs`). A host-only `build:native` is
   sufficient for development, but not for a release.
2. Tag that commit as `subc-client@<version>` with the version in `package.json`,
   then push the tag. Only a matching npm tag can publish; PRs and branch pushes
   cannot. See [trusted publishing setup](../../docs/npm-trusted-publishing.md)
   for the one-time npm configuration.
3. The [npm release workflow](../../.github/workflows/release-npm.yml) builds
   Linux x64 on `ubuntu-latest` and arm64 on `ubuntu-24.04-arm`, both macOS
   architectures on `macos-latest`, and both Windows MSVC architectures on
   `windows-latest` (cross-compiling arm64). It uploads
   `subc-client-prebuild-<platform>-<arch>` artifacts, where platform is `linux`,
   `darwin` or `win32`, and arch is `x64` or `arm64`.
4. The publish job merges those artifacts into `native/`, with the loader,
   declarations and native `package.json` beside
   `subc-registration-<platform>-<arch>.node`. It runs typechecks, tests and
   `prepublishOnly`, asserts the tag version, then publishes through npm OIDC.
   Before publishing, the bundle-check jobs use the same assembled artifacts to
   test a compiled executable on Linux, macOS and Windows; PR/train builds run
   these checks too. The six-target check proves bundle completeness, not
   runtime qualification on every architecture. The main CI TypeScript jobs
   build and exercise their own host helper. Do not commit generated native
   binaries.

## Explicit helper handoff

Agent shells, tools and plugins get no claims. Only an explicitly requested
helper receives a `helper` claim, through a one-read inherited pipe (a
single-instance, PID-checked named pipe on Windows). Keep the normal
`ChildProcess` so stdio, exit events and cancellation remain available:

```ts
import { spawn } from "node:child_process";
import { once } from "node:events";
import { prepareHelperClaim } from "@cortexkit/subc-client";

const handoff = prepareHelperClaim(3);
const child = spawn(command, args, {
  env: { ...process.env, ...handoff.environment }, // public pipe metadata only
  stdio: handoff.childFd === null
    ? ["pipe", "pipe", "pipe"]
    : ["pipe", "pipe", "pipe", handoff.childFd],
});
child.once("error", () => handoff.abort());
try {
  await once(child, "spawn");
  await handoff.complete(child.pid!); // mints now, writes once to this child
} catch (error) {
  handoff.abort();
  throw error;
}
```

Keep the child alive until completion returns to prevent PID reuse. Abort on a
spawn error; abort/drop writes no claim. On Unix, only the stdio duplicate is
inheritable and completion closes the parent's copy of the child end before
writing. The helper's SDK presents the claim as the first post-handshake frame.
A helper needing another connection must request a new handoff from its owner;
there is no refresh token. Never put claims in argv, environment values or logs.
