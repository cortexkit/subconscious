# ck-mcp-stdio-adapter — resident subc module for third-party stdio MCP servers


## Intent

One resident subc-supervised module owns the child-process lifecycle of third-party stdio MCP
servers (npm/uvx/binary), so plexus can dispatch to local MCP servers by module id over the route
plane without spawning processes itself. Process lifecycle stays out of plexus (the
credential-holding process must never gain a way to place arbitrary npm packages beside its binding
key) and out of the daemon (subc stays a stateless router/supervisor). The adapter is the
single place where untrusted third-party server processes are spawned, bounded, idle-shed, and torn
down.

## Module identity and attestation

- Crate `crates/mcp-stdio-adapter/`, binary `ck-mcp-stdio-adapter`, module id `mcp-stdio-adapter`
  (singleton; a second instance's HELLO is refused by the daemon as `DuplicateModuleId` and the
  adapter treats that as FATAL — exit, no retry; the supervisor owns resurrection).
- Registers as **`ManagementSurface`** with declared concurrency **`ModuleManaged`** (the adapter
  multiplexes many callers over per-server children and owns its own queueing; the daemon
  dispatcher acts on this field, and a registration slice must not infer it). The health
  capability is advertised and `ModuleHandler::health()` is explicitly OVERRIDDEN — the default
  asserts health on behalf of a module that measured nothing. Route-reachable by module id, no
  facade-advertised tools.
  This is representable in the frozen manifest vocabulary today (no protocol change), and it is the
  same shape plexus already consumes for claustrum. Discovery rule: bind by well-known module
  id `mcp-stdio-adapter`; server names come from the operator registry, out of band. The facade
  (subc-mcp) never sees child tools directly; exposure to agents is plexus's connector surface,
  governed by plexus per `docs/mcp-router.md`.
- `reserved: true` in `subc.jsonc`. Attestation is ACTIVE: at startup the adapter requires
  `SUBC_MODULE_ID` and `SUBC_LAUNCH_NONCE` in its own environment and exits nonzero with a one-line
  stderr reason when absent (same behavior as subc-mcp's `require_spawn_attestation`). A
  hand-launched adapter refuses to serve rather than binding as a `direct` principal.
- `ck setup` installs the adapter with Service Connections and writes the entry with
  `reserved: true` and `registration_channel: true`. It has no servers until a person adds one.
  An entry that already exists is left as it is. See
  [local MCP servers](setup-and-upgrade-contract.md#local-mcp-servers) in the setup contract.

## Route surface (field-level)

Tool request envelope: `{"server": "<configured-name>", "op": "tools/list" | "tools/call", "payload": <MCP-shaped request>, "expect_digest": "<hex>", "fresh": true}`.
Both `expect_digest` and `fresh` are optional; `fresh` is only allowed on `tools/list`.

`expect_digest` binds the request to a reviewed server entry. Its value is the `server_digest`
that `mcp.server_entry` or `mcp.server_list` reported: exactly 64 lowercase hexadecimal
characters. Any other value, including `null`, is refused with `invalid_params` and
`detail.field` set to `expect_digest`. When the field is present, the adapter compares it with
the digest of the installed entry before it serves from the cache, starts or reuses a child, or
writes to one. If they differ, the request is refused with `server_changed`,
`detail: {"server": "<name>"}`. Nothing is started and the child reads nothing. The comparison is
made against the entry the request will run under: a child belongs to the entry it was started
from, and a settings change brings a new entry with its own child. A request that was not written
when its entry changed is compared again, with the new entry. A request that was already written
finishes on the child of the entry it was compared with. So a child never receives a request that
was compared with a different entry. Without `expect_digest`, requests behave as before. The adapter
advertises support with the `mcp-expect-digest/v1` token in its manifest's
`capabilities.provides`; send the field only to an adapter that declares it. Byte samples are in
[mcp-server-entry-v1](../vectors/mcp-server-entry-v1/).

Use `"fresh": true` when opening a server's page to ask the program for its tools now. The
adapter never serves that request from the cache. It replaces an idle child first, since that child
may still be running the old program. If a call is running, the adapter asks that child instead and
does not interrupt the call. Concurrent fresh requests share one start. Use `fresh` on the first page
and follow any `nextCursor` without it to avoid restarting the child again. `false` is the same as
omitting it. Older adapters ignore unknown members on tool envelopes, so they ignore `fresh` and
may still answer from their cache. Sample bytes are in [mcp-server-entry-v1](../vectors/mcp-server-entry-v1/).

Child stderr is discarded (connected to `/dev/null`), so no refusal ever carries a child's stderr.

Response envelope: `{"served_from": "live" | "cache", "observed_at_ms": <u64>, "payload_kind": "result" | "error", "payload": <the child's MCP-shaped result or error>}`,
plus `spawn_elapsed_ms` (u64, OPTIONAL) present exactly when THIS call paid a child spawn+initialize
(the lazy-spawn first call after a shed). Callers running vendor-health accounting subtract it:
cold-start cost is the adapter's scheduling artifact, not vendor latency, and without the field a
breaker learns the shed schedule instead of vendor health (the 19-backend reviewer's seam A on
plexus#4, resolved as attribution-in-the-envelope rather than a warming refusal — one round trip,
no new caller-facing error code, deadline semantics unchanged: the call stays bounded end-to-end
by `deadline_ms`, which at its 120s default dwarfs the 30s spawn budget).
`served_from`/`observed_at_ms`/`payload_kind` are ALWAYS present (a live serve
says `"live"` with the serve time), so consumers never branch on field absence. `observed_at_ms`
is epoch milliseconds wall clock (the domain plexus computes staleness in). `payload_kind` names
the member of the child's JSON-RPC response that `payload` holds: `"result"` for its `result`,
`"error"` for its `error` object (`{code, message, data?}`). A JSON-RPC error from the child is a
successful route reply, not a refusal, so clients read `payload_kind` instead of guessing from the
payload's shape. A cache serve is always `"result"`: error answers are never cached. Clients may
require the field; adapters from 0.9.0 send it. The child payload is
CONTENT-PRESERVED: parsed and re-emitted with no field added, removed, or rewritten (embedding
JSON in JSON makes byte identity unclaimable; key order is not guaranteed, content is).
Sample replies for each case (live, cached, JSON-RPC error, tool call) are in
[mcp-server-entry-v1](../vectors/mcp-server-entry-v1/).

JSON-RPC authority on the child pipe is the ADAPTER'S: the adapter constructs every child-side
frame, owns the JSON-RPC `id` space (mapping child ids to route correlation — caller-supplied ids
from concurrent routes multiplexed onto one stdio would collide and cross-deliver replies; an id is
used once in a child's life, and an answer whose id no call waits for is dropped), and
validates that `payload.method` agrees with `op` (mismatch ⇒ `bad_request`; `op` drives cache and
lifecycle routing, so a disagreeing method would be a route-reachable way to make the child execute
something the envelope did not declare).

Tool refusals are route-plane ERROR frames with body `{"code": "<table code>", "message":
"<human line>", "detail": {<machine-parsable, fields named per code>}}` — the standard subc
ErrorBody shape, so plexus discriminates success from refusal by FRAME TYPE, never by sniffing
body fields (the always-present provenance fields exist only on success envelopes). `detail` is a
stable machine surface: `child_framing_error` carries `observed_bytes`/`ceiling_bytes`;
credential failures carry `server`/`env_var`. The vocabulary is CLOSED and COMPLETE — one code per
caller-branchable outcome:

| code | meaning | caller posture |
|---|---|---|
| `bad_request` | envelope invalid: unknown/unsupported `op`, missing/non-string `server`, non-object `payload`, `payload.method` disagreeing with `op`, request over size ceiling, or spawn/command/argv-shaped fields anywhere in the request (the no-wire-spawn boundary's carrier) | fix the request; terminal |
| `server_unknown` | name not in registry (reply never enumerates the registry) | terminal |
| `invalid_params` | `expect_digest` is not 64 lowercase hexadecimal characters, or `fresh` is not a boolean or is present on `tools/call`; `detail.field` names the field | fix the request; terminal |
| `server_changed` | `expect_digest` differs from the installed entry's digest; nothing was started or sent; `detail.server` names the server | review the entry again before retrying |
| `server_disabled` | configured but disabled | terminal |
| `spawn_failed` | child could not start within the spawn budget (below); `detail.cause` names the category (`exec`, `initialize_timeout`, `credential_resolution`) so the operator remedy is addressable; while the cooldown is armed, `detail.retry_after_ms` carries the remaining cooldown so callers wait it out by number rather than hardcoding the adapter's constant | terminal for THIS call; the adapter self-recovers via the cooldown probe, so callers must NOT circuit-break on spawn_failed streaks (caller-side suspension stacks a second breaker on the adapter's own and converts self-healing outages into permanent ones) — back off to `retry_after_ms` cadence instead |
| `initialize_failed` | child started, MCP initialize failed/stalled, or the call's deadline elapsed while it waited for a start, also one that another call began; NO tool request was written (provably not-sent) | terminal for this call |
| `child_framing_error` | child bytes violated JSON-RPC framing or the frame ceiling; child torn down, and every call that ran on it gets this refusal; detail NAMES observed size and configured ceiling | terminal for this call |
| `call_outcome_unknown` | child died after a `tools/call` was written, before a reply; every such call on that child gets it | outcome-unknown; never auto-retried |

Discovery is the one internally-retried op: `tools/list` is read-only by MCP contract, so a child
dying after a `tools/list` was written is retried ONCE internally against a fresh child before any
refusal surfaces — callers never see an outcome-unknown for discovery; a second death surfaces as
`child_unresponsive`. Framing violations DURING
initialize surface as `initialize_failed` (the provably-not-sent posture), never
`child_framing_error`.
| `child_unresponsive` | per-server deadline elapsed, or the caller cancelled; the call is abandoned and the child told so. `detail.sent` is `false` when not one byte of the request was written, for example because the child doesn't read its input. The member is absent otherwise, never `true` | outcome-unknown semantics, except with `"sent": false`: the server never got the request |
| `child_capacity` | global cap reached and every live child busy, or the deadline elapsed while the call waited for a place to become free; NO tool request was written | transient |

There is deliberately NO `child_idle_evicted` code: idle eviction is invisible on the route plane
(a call after eviction lazy-respawns and serves normally); eviction is observable only as a health
counter. A refusal code with no request-visible trigger is dead vocabulary.

General callers cannot enumerate configured servers over the route plane, and unknown-server
replies disclose nothing. Only a route the daemon attests as `reserved:plexus` can list them
through `mcp.server_list`, and only the readers of the Connectors page through `connectors.list`.

### `mcp.server_entry`

Send `{"op":"mcp.server_entry","server":"<slug>"}` on the management route. Only a route
the daemon attests as `reserved:plexus` can call it. The response is `{server, entry, server_digest}`
for the entry installed in the adapter, including when its settings came from a file fallback.
The query does not start the server or resolve credentials, and can read a disabled server's entry.

`entry` contains `command`, `args`, `env`, and `cwd` if set. Each `env` binding is either
`{"credential_ref":{"vault_ref":"<id>"}}` or `{"value":"<plain value>"}`. `server_digest` is the
lowercase SHA-256 hex of the RFC 8785 canonical JSON bytes of `entry`. It excludes `access` and
`folders`: those are reviewed separately, so narrowing them does not invalidate the reviewed
program. Byte samples are in [mcp-server-entry-v1](../vectors/mcp-server-entry-v1/).

An unadmitted caller receives `not admitted`. An invalid request receives `invalid_params`, with
`detail.field` set to `server` for an invalid slug or `params` for extra fields. A valid slug with
no installed entry receives `server_not_configured`.

### `mcp.server_list`

Send `{"op":"mcp.server_list"}` on the management route. Only a route the daemon attests as
`reserved:plexus` can call it. The response is `{"servers":[{"server":"<slug>","server_digest":"<hex>","disabled":false}]}`,
with every installed server (including from the settings file fallback), sorted by slug. An empty
registry returns `{"servers":[]}`.

Each `server_digest` is the same as in `mcp.server_entry`. The list includes no entry contents or
access settings, and does not start a server or resolve credentials. Byte samples are in
[mcp-server-entry-v1](../vectors/mcp-server-entry-v1/).

An unadmitted caller receives `not admitted`. Extra request fields receive `invalid_params`, with
`detail.field` set to `params`.

### `connectors.list` and `connectors.watch`

The configured servers as rows of the app's Connectors page. Byte samples are in
[connectors-local-mcp-v1](../vectors/connectors-local-mcp-v1/).

**Request.** `{"op":"connectors.list"}`, or `{"method":"connectors.list","params":{}}`, which is the
only form a paired phone's request can have. `connectors.watch` takes the same two forms. Any other
member receives `invalid_params`, with `detail.field` set to `params`.

**Callers.** Exactly three, and only on a route without a scope stamp:

- the desktop app, by the daemon's `operator_app` stamp for `alfonso-desktop`. The manifest declares
  `operator-app/v1` to receive it. The build feature `dev-connectors-direct`, off by default, also
  admits a plain `direct` caller, for daemons that don't recognise the app yet;
- a paired phone: `reserved:callosum` with the harness `fed-phone:` and the device's 32 lowercase hex
  digits. `fed-sim:` is refused;
- `reserved:cingulate`.

Everyone else receives `not admitted`.

**The adapter must not declare `scope-federated/v1`.** Once a module declares it, Connected Devices
opens every paired device's route to that module under a federated scope, the phone's included, and
these operations refuse stamped routes. The phone would be locked out. Without the declaration the
phone's route arrives unstamped, and nothing else can look like it: Connected Devices refuses a call
that a program makes through a phone, and a paired computer's harness is `fed-computer:`.

**Reply.** `{version, watch: true, rows, access_choices?}`. `version` is opaque. It changes when a
row or an Access choice changes, and the same facts have the same version after a restart.
`access_choices` lists each Access with `available` and, if not, a `reason`. The first check of the
computer can take seconds. The reply waits for it at most two seconds, then leaves the member out,
which means "not known yet", and a watcher hears when it is known.

The reasons are `windows_runs_as_you` (Windows can't limit a server), `bubblewrap_missing`,
`bubblewrap_too_old` (before 0.8.0, as on Ubuntu 22.04), `user_namespaces_blocked` (this computer's
settings don't let bubblewrap work), `landlock_unavailable`, `launcher_missing` and
`network_off_unenforceable`. New ones can be added, so show an unknown one neutrally.

There is one row per configured server, whether or not it runs:

| Member | Meaning |
|---|---|
| `id` | `mcp:<slug>`, so it survives restarts and edits |
| `kind`, `transport`, `category` | always `mcp_server`, `local` and `other` |
| `name` | the slug |
| `status` | `{state, reason?}`, below |
| `can` | `{reads, writes, highestRisk?}`, counted from the server's complete cached tools list. Absent unless every tool in it has a `readOnlyHint`. `highestRisk` is `read`, `write` or `destructive`, and absent when a writing tool has no `destructiveHint` and no other tool is destructive |
| `credentials` | the vault ids its environment refers to. Absent if there are none |
| `settings` | `{module, path}`: this module and the JSON pointer of the server's entry |
| `access` | `{effective, folders, working_folder?}` as saved, on every system. `working_folder` is `cwd` or, with limited Access, the first folder. It is absent if neither is set |

| State | Reasons |
|---|---|
| `running` | |
| `starting` | |
| `ready` | configured, and starts when needed |
| `disabled` | |
| `refused` | `cwd_outside_folders`, `access_unavailable`, `launcher_missing`, `sandbox_failed` |
| `failed` | `exec`, `initialize_timeout`, `credential_resolution`, `early_exit`: the `detail.cause` of `spawn_failed`, or a server that ended within ten seconds of its start |

A refusal is shown before any start if settings and the Access choices already settle it. Otherwise
the row shows how the last start went. On Windows a server with limited Access is always refused
with `access_unavailable`.

Reading starts no server, resolves no credential and never looks at the person's folders. A row never
carries the command, its arguments, an environment variable's name or value, or anything the server
printed.

**Watch.** A held request that sends `{"epoch":"…","kind":"changed","seq":1,"version":"…"}`. The first
notice comes at once, so open the watch, then read. Later ones come only when `version` changed: a
settings change, a server's state, its tools list, or the Access choices. Changes within 250 ms cause
one notice. Notices carry no rows and are only a hint to read again. `epoch` changes when the adapter
restarts, and the watch ends when the adapter stops.

## Server registry (config)

The daemon-managed user file is `$XDG_CONFIG_HOME/cortexkit/mcp-stdio-adapter.jsonc`. The adapter
migrates the legacy `mcp-servers.jsonc` file into it. Approved changes apply live: changing a
server restarts only that server when it has a live child, while cold servers start on demand. An
idle child is ended first, and its replacement takes over its place. A child with running calls is
retired: they finish under the old settings, within their own deadlines, and new calls get the new
settings at once. That also holds when a server is removed, disabled or gets less Access. Its
replacement starts at once if a place is free, otherwise with the next call, so that no other server
is ended for it.

Per server: `command`, `args`, `access`, `folders`, `cwd`, `env` (map, below), `idle_ttl_ms` (absent/0 = 300000),
`disabled`, `deadline_ms` (default 120000), `frame_ceiling_bytes` (default 4 MiB), `cache_tools_list`
(default true).

- **Access and folders:** `access` is `full` (the backward-compatible default), `folders_internet`
  or `folders_offline`. `folders` is a duplicate-free list of absolute folder paths and defaults to
  `[]`. Moving Access toward `folders_offline` or removing a folder tightens the setting and needs
  no review; widening Access or adding a folder requires settings review. Safety-level presets do
  not set a server's Access; each server's Access is chosen per server. Changes to `access`,
  `folders` or `cwd` restart that server.
- **Restricted starts go through the launcher:** a server with limited Access starts through
  `ck-sandbox-launch`, which must be in the adapter's own folder (setup installs it there on macOS
  and Linux) and confines the server before its
  program runs. It can write only to its folders, its private temporary folder and the package
  caches, and `folders_offline` also turns the network off. If the launcher is not there, the start
  refuses with `launcher_missing`; if this computer can't enforce the choice, with
  `access_unavailable`, which is always so on Windows; if the sandbox could not be set up, with
  `sandbox_failed`. The program is never spawned unconfined instead. With selected folders, `cwd` must canonicalize to one
  of those folders or a descendant; without an explicit `cwd`, the first folder is used. With no
  selected folders, `cwd` must be unset and the working folder is the private temporary folder.
  A bad `cwd` refuses with `cwd_outside_folders`.
- **Private temporary folder:** restricted starts use `<adapter data>/servers/<slug>/tmp`, created
  owner-only (`0700`) and emptied at each start, unless another copy of the server still runs and
  uses it. It is the child's `TMPDIR`; with no selected
  folders it is also the working folder.
- **Env map:** explicit per-variable tagged map — `{"VAR": {"credential_ref": {"vault_ref": "<id>"}}}`
  for vault-resolved secrets, `{"VAR": {"value": "<literal>"}}` for non-secret literals. Exactly one
  tag per variable. A `value` whose content pattern-matches the handle namespace is REFUSED at parse
  time (fail loud on ambiguity). Validation errors name server and variable, never echo values.
  Bare-name lists are rejected: a resolution convention living in the adapter's head instead of the
  file is the implicit-default class this map exists to kill.
- **No wire-supplied spawn specs, permanently:** a route request carrying command/argv/spawn-shaped
  fields is refused with a typed error and no process side effect.
- **TTL parse rule:** `idle_ttl_ms < 10000` parses with a warning naming the server (spawn cost is
  unknowable at parse; 10s is a fixed floor, not a cost model). Runtime: if measured
  spawn+initialize exceeds the TTL, warn once per process lifetime per server.
- **Deadline coherence (ruled):** the 120s default matches the route plane's own forwarded-call
  budget. The config key's doc comment states: raising `deadline_ms` beyond the caller's route
  budget converts child completions into orphaned results the caller will never read — permitted,
  but the tradeoff is named at the key.
- **Frame ceiling (ruled):** 4 MiB per line default — base64 image content is a mainstream MCP
  class and 1 MiB truncates a ~750KB PNG after inflation; a default a known-legitimate class always
  overrides is a wrong default. Per-server override for genuinely huge results. Never auto-raised,
  never auto-retried: legitimate-oversize and runaway are indistinguishable at the framing layer,
  so resolution is operator config only.

## Standing state across sheds (ruled)

v1 supports STATELESS backends only: any state a child holds (subscriptions, session objects,
in-child caches) dies with the shed, and no component re-establishes it. This is a stated contract
line, not a discovered behavior — a backend requiring standing state is DECLARED UNSUPPORTED at
registry review rather than failing mysteriously at the first 300s boundary. If a stateful backend
ever matters, re-establishment needs a named owner and its own design round; the v1 answer is
refusal at review time.

## Child lifecycle

- **Calls run at the same time.** The adapter writes each call to the server's child as it comes and
  gives each answer to the call with its id, so calls to one server don't wait for each other. Each
  line is written whole, so two requests never mix. A server that can only do one thing at a time
  queues them itself. A call's `deadline_ms` starts when the adapter gets it, so the wait for a start
  or a free place counts.
- **A call that is given up** (cancelled, or past its deadline) ends for its caller at once. If its
  request was written, the child gets `notifications/cancelled` with its id and then a `ping`. The
  child and its other calls go on. If NOTHING comes from the child within
  `PING_ANSWER_BUDGET_MS = 5_000` after the ping, the child is stuck and is retired. Any line counts
  as a sign of life, also an error answer to the ping.
- **Retired children.** A retired child gets no new call: the next one goes to a fresh child at once.
  Requests that were not written yet go there too. Calls that were written may finish on the old
  child within their own deadlines. Then it is ended as in idle eviction, in the background.
  So TWO COPIES OF ONE SERVER CAN EXIST for a short time: until the last such call has ended, plus
  the grace. Both count against `max_children`. This matters to a server that locks a file or a
  port: its new copy can fail to start until the old one is gone.
- **A child that ends or sends something unreadable** ends every call that runs on it, each with the
  outcome a single call gets. No `tools/call` is ever sent twice. A child that dies is also ended in
  the background, so callers don't wait for its clean-up.
- Lazy spawn on first call needing a child; MCP `initialize` completes before any tool request is
  written; concurrent first-calls single-flight the spawn (N callers, one child, proven by counter).
  They share its failure too, which counts as one attempt. The start goes on as long as one of them
  still waits, and is undone when the last one leaves.
- **Spawn budget (named constants):** `SPAWN_INITIALIZE_BUDGET_MS = 30_000` wall per attempt,
  `SPAWN_ATTEMPT_BUDGET = 3` consecutive failed attempts per server; the counter resets on a
  successful initialize or adapter restart. Budget exhaustion surfaces `spawn_failed` — but the
  latch is time-bounded, not permanent: after `SPAWN_RETRY_COOLDOWN_MS = 60_000` the next call is
  admitted as ONE probe attempt (success resets the budget; failure re-arms the cooldown). Without
  this, exhaustion suppresses attempts while the only reset requires an attempt — a permanently
  dead server until adapter restart even after the operator fixes an external cause (reinstalled
  package, repaired vault entry). An acceptance arm proves recovery WITHOUT restart. A child that
  exits within `CHILD_EARLY_EXIT_MS = 10_000` of a successful initialize also counts toward the
  attempt budget (bounds respawn churn from initialize-then-die children). These are the spawn machinery's internals, not caller-facing timeouts — the closed
  caller-facing set remains exactly two (spawn/initialize path collapsed into `spawn_failed` /
  `initialize_failed`; forwarded-call `deadline_ms`), and a slice adding a third timeout stops and
  reports.
- **Child environment is CONSTRUCTED, never inherited:** built from the resolved `env` map plus a
  frozen per-platform base constant — Unix/macOS: `PATH`, `HOME`, `TMPDIR`, `LANG`;
  Windows: `Path`, `SystemRoot`, `SystemDrive`, `TEMP`, `TMP`, `USERPROFILE`, `APPDATA`,
  `LOCALAPPDATA`, `PATHEXT`, `ComSpec`. Base VALUES pass through from the adapter's env by NAME
  (passthrough-by-name, never by-default); the key list is a code constant changed only by a commit
  that touches its test; a per-server env entry may shadow a base key (override wins; the shadowing
  arm is tested). The adapter's own attestation env (`SUBC_LAUNCH_NONCE`, `SUBC_MODULE_ID`) and
  everything else are structurally absent from every child.
- **Credential custody (ruled on the plexus#4 operational record):** resolution happens AT EVERY
  SPAWN and resolved secret VALUES never outlive the child generation they were rendered for — no
  cross-generation cache, because the 300s shed cycle is the rotation-propagation path and a cached
  secret silently converts bounded staleness into unbounded. Resolve failure is fail-loud
  `spawn_failed` (`credential_resolution`); there is NO fallback arm to a previous or shared value
  by construction — a child running on a stale secret is the confusing failure class (healthy,
  authenticated-looking, wrong identity) and this spec refuses to make it constructable. Handles in
  the env map are minted scoped to THIS adapter's module identity (claustrum-side grant scoping),
  so one compromised server definition cannot resolve a sibling adapter's secrets.
- An unresolvable required credential handle fails the spawn with `spawn_failed`; the route error names the server and environment variable, never the handle ID or value.
- Idle eviction after per-server TTL: stdin close, `EVICTION_GRACE_MS = 5_000`, then process-TREE
  kill (orphan prevention, not confinement; Windows via job objects, cfg-split like supervise.rs).
  Invisible to callers — and the state machine that makes the invisibility TRUE rather than
  asserted: a child with in-flight calls is NEVER idle-eligible (the idle timer starts when
  in-flight reaches 0, not at spawn — so a TTL below spawn+initialize cannot evict a child before
  its first serve); entering eviction is TERMINAL for that child (a call arriving mid-grace is
  never written to the closing stdin — it queues behind a fresh respawn and serves normally); the
  cap slot stays RESERVED for the full grace (a dying child counts against `max_children` until
  reaped, as does an initializing one — the census property is over spawned-and-unreaped, so the
  cap test cannot be satisfied by miscounting either edge state). A start that finds no free place
  waits for a child that is being ended before it ends an idle one.
- Crash respawn on next call (not eagerly), within the spawn budget above.
- Concurrency: `max_children` global cap (default 8). At cap: the least-recently-used IDLE child
  may be evicted to make room, and make-room is ATOMIC with the replacement spawn (the freed slot
  is claimed by the waiting spawn before any other request can take it — two-slot races refuse
  rather than overshoot); all-busy ⇒ `child_capacity`. Spawned-and-unreaped children never exceed
  the cap (property test over eviction, initialization, and steady arms). No cross-server fairness
  is claimed in v1 (a hot server can monopolize slots; stated honestly rather than implied away).

## Capability cache (ruled)

- Keeps successful `tools/list` pages in memory by server entry and request cursor. Changing the
  server's settings discards its cache. A new child discards the old pages once it has initialized;
  a failed start does not. A running child's `notifications/tools/list_changed` also discards its
  pages. A reply to a request sent before the notification still reaches its caller, but is not kept.
- Cache-warm `tools/list` spawns nothing and serves `served_from: "cache"` with the capture's
  `observed_at_ms`, even when no child is running. `cache_tools_list: false` turns off the cache for
  that server. A page is kept for less than 24 hours, measured by a monotonic clock that counts
  host sleep. Reading the cache or a Connectors row drops expired pages. Dropping pages can remove
  a row's counts, and changing the cached list can change those counts; `connectors.watch` reports
  the resulting changes to the row.
- The cached `tools/list` pages take at most `SERVER_TOOLS_CACHE_BYTES = 8 MiB` for one server and
  `TOOLS_CACHE_BYTES = 32 MiB` for all servers together, counted as JSON. A page that doesn't fit is
  not kept: the next request for it goes to the child, which may have to be started for it. The pages
  that are cached stay, so the first pages of a long list keep being served from the cache. The
  `connectors.list` row shows no tool counts for a server whose list is not cached completely.
- The cache is a latency optimization for discovery, NEVER an authority on what the child serves:
  a `tools/call` for a cache-advertised tool the respawned child no longer serves returns the
  CHILD's own MCP error verbatim. (This sentence appears in the module docs.)

## Robustness, isolation, and disclosure boundaries

- Constructed environments prevent propagation of daemon material but do not provide secrecy from a hostile same-UID child with `full` Access; only limited Access confines a child. The adapter scrubs `SUBC_LAUNCH_NONCE` after startup, keeps daemon connection descriptors CLOEXEC, refuses `SUBC_*` child environment keys, and recommends absolute commands, logging the resolved absolute path for bare names at spawn.
- Server names match `[a-z0-9-]{1,64}` (pinned charset: case-sensitive matching over a
  case-insensitive-filesystem OS invites Windows case-folding ambiguity, so the charset simply has
  no case).

- One child's garbage stdout never wedges the adapter: framing violations produce
  `child_framing_error` for that server only; other servers serve concurrently; the adapter never
  exits for a child's bytes. Child stdout/stderr noise lands in a bounded per-child ring.
- One child's stuck or slow call never holds up another call, to the same server or a different one.
- At-most-once forwarding: a written `tools/call` is never re-sent.
- Credential values appear in no adapter-authored logs, error bodies, or health output; child noise and forwarded results remain verbatim child-authored bytes, which the adapter neither scans nor redacts even if a child echoes its secrets.
- Health-Path-Rule v3: `health.check` replies from in-memory atomics. Stable health-detail keys:
  `children_live`, `children_max`, `spawns_total`,
  `spawn_failures_total`, `idle_evictions_total`, `calls_in_flight`, `oldest_in_flight_ms`,
  `cache_served_total`. Every gauge has at least one increment site compiled into the release
  profile (`nm`-checked; the test-gated-gauge rule).
- Cross-platform: macOS and Windows CI on the full matrix, including process-lifecycle and
  tree-termination tests.

## Acceptance (all house rules: effect-not-verdict, mutation-proved fences, capable fixtures)

- END TO END: configured fake stdio MCP fixture through a real daemon — adapter registers,
  `tools/list` serves `served_from:"live"`, `tools/call` returns the child result byte-preserved.
- ATTESTATION REFUSAL: binary without attestation env exits nonzero pre-HELLO (exit code + absence
  of daemon-side registration).
- LAZY SPAWN + INVISIBLE EVICTION: no child before first need (census); one after; gone after TTL;
  post-eviction call SUCCEEDS with a fresh pid, no refusal reaching the caller. Cache split:
  cache-warm `tools/list` spawns nothing; cache-disabled `tools/list` spawns.
- CACHE PINS: provenance fields present and correct on both arms (mutation: drop the field, named
  test reddens); restart-with-edited-config re-enumerates live (fixture-side initialize count);
  vanished-tool call returns the child's error content-matched.
- BAD-REQUEST ARMS: unknown op, missing server, non-object payload, method/op mismatch, and
  spawn-shaped fields each refuse `bad_request` with census unchanged (the spawn-shaped arm is the
  mutation-proved no-wire-spawn fence, now carried by a nameable code).
- SPAWN-BUDGET RECOVERY: after exhaustion, a call within the cooldown refuses `spawn_failed`
  WITHOUT a spawn attempt; a call after the cooldown makes exactly one probe attempt; a fixed
  fixture then serves — recovery proven WITHOUT adapter restart.
- FD/SCRUB FENCES: fixture child enumerates its open descriptors — no daemon socket, no connection
  file (CLOEXEC proven by effect); adapter's own /proc environ (or platform equivalent) carries no
  SUBC_LAUNCH_NONCE after startup while route identity still serves.
- MID-GRACE CALL: a call arriving during an eviction grace serves normally from a fresh child
  (never touches the dying child's stdin; asserted via fixture frame log) — the invisibility
  premise proven at its hardest arm.
- DISCOVERY RETRY: child killed after a tools/list write → caller still receives a successful
  list (one internal retry, fixture spawn count = 2, no refusal surfaced).
- HANDSHAKE ORDERING: stalled/failed initialize ⇒ `initialize_failed` AND the fixture's
  received-frame log proves no tool request was written.
- ADDRESSING: unknown ⇒ `server_unknown`, disabled ⇒ `server_disabled`, census unchanged, replies
  carry no other server's name (byte assertion).
- ENV FENCE (mutation-proved): fixture dumps its full env; dump equals EXACTLY resolved-map ∪
  base-constant (set equality — an extra key fails even if harmless-looking); specifically no
  `SUBC_LAUNCH_NONCE`/`SUBC_MODULE_ID` (mutation: construction→inheritance reddens on nonce
  presence); shadowing arm covered (server env overrides a base key). Credential values absent from
  adapter-authored surfaces while the child proves it can read them (fixture echoes presence, not
  value).
- SPAWN-SPEC REFUSAL (mutation-proved): spawn-shaped route fields refuse with census unchanged.
- PARSE REFUSALS: handle-shaped `value` refused naming server+var without echoing; unparseable
  registry exits loudly naming the file; sub-10s TTL warns naming the server.
- MID-CALL DEATH: kill-after-write settles exactly `call_outcome_unknown`; other servers serve
  throughout (asserted during); adapter stays up; counters move. DEADLINE: never-replying fixture
  ⇒ `child_unresponsive` at the per-server deadline, child gone after the unanswered ping.
- PARALLEL CALLS (scripted child, no sleeps): six calls are with the child before the first answer,
  and answers in reverse order reach their callers; a cancelled call's late answer reaches nobody;
  a stuck child is replaced while its other call finishes; equal ids on two servers and two routes
  never mix; many calls beside starts, cancels and deaths, with a fixed seed, all end right.
- FRAMING: garbage and over-ceiling lines ⇒ `child_framing_error` naming observed size and ceiling;
  second server serves concurrently throughout.
- SINGLE-FLIGHT: N concurrent first-calls, one spawn (counter). CAPACITY: all-busy at cap refuses
  `child_capacity`; idle-at-cap evicts and spawns; census never exceeds cap (property test over
  both arms).
- SPAWN BUDGET: a fixture failing initialize 3 times surfaces `spawn_failed` on the 4th call
  WITHOUT a 4th spawn attempt (census/counter), and a successful initialize resets the counter.
- OPERATOR SURFACE: module visible in `ck module list`/`ck health`; every named health key present
  and moving under load.
- Windows CI green on the full matrix.

## Non-goals

- No HTTP/SSE MCP transport (stdio only; remote MCP is plexus's connector domain).
- No wire-supplied server definitions — permanent boundary.
- No route-visible keep-warm. Fresh discovery can replace an idle child but cannot keep one resident.
- No tool-surface policy and no facade exposure of child tools (plexus governs; subc-mcp never
  advertises adapter children).
- No authorization decisions of its own (route-plane identity and reserved-module gating trusted).
- No output DLP on child-authored bytes (results, noise ring) — see disclosure boundary.
- No sandbox for a server with `full` Access, which runs as the person. Stopping a server ends its
  whole process tree, which only prevents leftover processes.
- No hot reload / no `reload` op in v1.
- No result caching, no replay/dedup/retry of forwarded calls.
- No multi-instance adapters (singleton; recorded as assumption-adopted-as-boundary;
  `DuplicateModuleId` is fatal).
- No persistence (no store.db; stateless across restarts).
