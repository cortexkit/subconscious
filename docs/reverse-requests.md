# Reverse requests: module-initiated requests on a route

A module may send a request to the client on a route the client opened, for
example to ask the person for input through MCP elicitation. The router
forwards these like any other frame. Tests:

- `reverse_request_forwards_and_route_back_response_rewrites_channel` (`crates/subc-core/tests/reverse_request.rs`)
- `reverse_request_does_not_consume_or_release_serial_forward_credit` (`crates/subc-core/tests/reverse_request.rs`)
- `late_reverse_response_after_route_goodbye_is_dropped_and_sibling_route_survives` (`crates/subc-core/tests/reverse_request.rs`)
- `equal_corr_forward_and_reverse_requests_do_not_cross_contaminate` (`crates/subc-core/tests/reverse_request.rs`)

## 1. Contract

1. A module MAY send a `Request` frame on a bound route channel (module→client
   direction). The daemon forwards it like any data frame: channel-rewrite,
   best-effort delivery with zero body inspection. If the client's queue is full,
   an atomic backlog age older than 250 ms closes the whole client connection
   immediately; otherwise delivery awaits room for at most 250 ms minus that
   backlog's age (250 ms if no age is recorded), closing on expiry. The marker
   follows the writer's current frame, or the frame that made the queue non-empty;
   it can be one frame older than the true head between writes. A draining burst
   can therefore survive, but delivery is not guaranteed. See
   [client connection limits](concurrency-and-time-limits.md#12-client-connections)
   for the shared byte/frame bounds and oversized-frame rule.
2. Corr namespaces are **per-originator**: each endpoint mints corrs for its own
   requests and matches incoming `Response` frames against its own outstanding
   table. Direction is disambiguated by frame TYPE (an incoming `Request` means
   "the peer is asking me"), so numerically-equal corrs across directions never
   collide.
3. The consumer answers with a `Response` (or `Error`) frame on the same
   channel + the module's corr.
4. **Flow-control:** reverse Requests take NO credit (credit is acquired only on
   client→module `Request`). The forward tool-call's credit stays held for the
   full duration including any mid-call ask — a Serial module mid-elicitation is
   correctly "busy", never deadlocked.
5. **Reliability floor (normative, module-side):** the lane is best-effort.
   A module awaiting a reverse answer MUST run a timeout and **fail closed**
   (deny the pending operation) on: no answer, undeliverable send, consumer
   disconnect, or route teardown. This floor is mandatory regardless of any
   future reliable sub-lane — guaranteed delivery never guarantees a human
   answers.
6. **Settlement:** a `Cancel` for the enclosing forward call, or a route
   `GOODBYE`/teardown, settles any outstanding reverse request — the module
   resolves it as cancelled/denied and never hangs. Released-channel behavior is
   direction-split (standing router behavior, empirically pinned): a frame sent
   by the MODULE to a released channel is dropped silently; a CLIENT frame on a
   released/unknown channel is answered with `Error{unknown_channel}` (useful
   client diagnostics; our TS closeRoute path relies on it). A late client
   answer to a torn-down reverse request therefore yields a client-visible
   `unknown_channel` Error carrying the module's corr — benign under rule 2's
   per-originator matching (it matches nothing in the client's outstanding
   table). Either way the module receives nothing and resolves via rule 5.
7. A consumer that does not support reverse requests SHOULD answer with an
   `Error` frame (fast fail-closed); one that silently drops still resolves via
   the module's timeout (rule 5).
8. Body bytes are opaque to subc (thin-core). The elicitation JSON shape is a
   module↔consumer contract; for the MCP gateway it is the MCP
   `elicitation/create` / `sampling/createMessage` / `roots/list` passthrough.
9. A module takes back a question with a `Cancel` that carries the question's
   own corr. The consumer withdraws that question only and answers it with an
   `Error`. By rule 2 the corr never names a request of the consumer, even if
   one with the same number is running: a module ends a forward call with its
   terminal frame, not with a `Cancel`. The TypeScript client's
   `SubcProvider.request` sends it when its time is over. As consumers, the
   TypeScript and Rust clients tell the handler with an `AbortSignal` or a
   `CancellationToken` and send the `Error`; an answer that comes later is dropped.

## 2. What subc-core does NOT add

No reliable reverse sub-lane, no anti-flood window, no reverse-request tracking
in the router. Those are phase-2 LIVENESS upgrades (fewer spurious denials), not
correctness requirements — the module-side floor (rule 5) is the correctness
mechanism. The router stays a dumb splice.

## 3. Conformance tests (subc-core, lock the emergent behavior)

- module→client `Request` on a bound route forwards with the channel rewritten;
  client `Response` (same corr) routes back to the module.
- No credit interaction: a Serial (window=1) module with its forward request
  in-flight can send a reverse `Request` and receive the answer (no deadlock);
  the forward credit releases only on the module's terminal.
- Teardown: after route `GOODBYE`, a late consumer `Response` to the released
  channel is dropped silently; nothing crashes or misroutes.
- Interleave: reverse `Request` and forward traffic on other channels do not
  cross-contaminate (corr per-originator, frame-type disambiguation).

## 4. Degrade model (unified, for the gateway + AFT)

RESTRICT = floor, ELICITATION-PROMPT = ceiling; a capability handshake picks
which. Upstream host lacks elicitation → the gateway fails the reverse request
cleanly (module fail-closes per rule 5) → AFT falls back to forced-restrict /
deny-out-of-root (today's behavior). Same fallback path everywhere.

## 5. Gateway body convention

### 5.1 Body contract: MCP passthrough

The reverse-Request body IS an MCP request in miniature:
`{"method": "elicitation/create" | "sampling/createMessage" | "roots/list",
"params": {…}}` — the MCP shapes verbatim (rule 8: opaque to subc, a
module↔consumer contract). The gateway does zero translation of `params`; it
only wraps the method into a JSON-RPC server→client request on the shim's
stdio session. This keeps the gateway dumb, and it means the SAME body shape
works for Mode-2 plugin consumers (opencode/pi plugins answer it in-process,
no MCP host involved) — one asking convention across both fronts.

One optional top-level field links a question to the call it belongs to:
`"in_reply_to": <corr>`, the corr of the module's in-flight forward request
on the same route (the daemon rewrites only channel and epoch, so this is the
corr the consumer sent). It is absent when the module does not send it, and
consumers that ignore it are unaffected. The daemon forwards it unread like
the rest of the body.

### 5.1.1 Hosts on MCP 2026-07-28 and later

Those hosts start without `initialize` and refuse server→client requests,
so the gateway never sends them one. When a module asks `elicitation/create`
during a tools/call, the gateway answers that tools/call with the question in
the MRTR form (`resultType: "input_required"`, `inputRequests`, and an opaque
`requestState`) and keeps the module's forward request open. The host repeats
the tools/call with `inputResponses` and the same `requestState`; the gateway
answers the module's reverse request with the host's result, under the
module's corr as always, and the module's eventual result answers the
repeated call. The module sees no difference.

- With `in_reply_to`, the question goes to exactly that tools/call. If it
  names no call waiting on the route, or one whose request did not declare
  elicitation in its `_meta` client capabilities, the module gets an Error
  frame; the question never goes to another call.
- Without it, the question goes to the one tools/call waiting on the route.
  When several are waiting, the module gets an Error frame: a question shown
  under the wrong tool call could be answered as though it were about another
  action.
- One question per call at a time; a second while the first is outstanding
  is answered with an Error frame.
- A question that the module withdraws with a `Cancel` (section 1, rule 9)
  makes room for its next one.
  If the host has it already, it can't be taken back there; the host's answer
  then goes nowhere. Each question of a call has its own key in
  `inputRequests`, so a late answer is never taken for another question's.
- A host that never comes back within the relay TTL
  (`SUBC_MCP_REVERSE_RELAY_TTL_MS`, 10 minutes by default) is treated as a
  decline: the module receives `{"action": "decline"}`.
- `sampling/createMessage` and `roots/list` are answered with an Error frame
  for these hosts.

When the tools/call's request also declares the MCP tasks extension
(`io.modelcontextprotocol/tasks`), the call becomes a task instead (once the
module has run past the gateway's promotion delay, or at once when it asks a
question), unless the session's 32 task slots all hold running tasks, in
which case it stays in the flow above. The question then appears as the task's `input_required` status,
with the same `inputRequests` and the same `in_reply_to` rules, and the host
answers it with `tasks/update`. The module sees no difference here either.
An unanswered question is declined to the module after the relay TTL, and
the task keeps running.

Hosts that sent `initialize` (2025-11-25 and older) keep the server→client
relay above. For them `in_reply_to` decides which questions go when a
tools/call ends, whether it was answered or cancelled: the ones that name it.
If the call it names has already ended, the module gets an Error frame. A
question that names no call is withdrawn once no call is waiting on the route
any more. If none was waiting when the module asked, it stays open.

### 5.2 Fail-closed relay boundary

Before the MCP host completes `initialize`, or when it has not declared the requested elicitation, sampling or roots capability, the gateway returns an Error frame to the requesting module immediately without prompting the host. It also returns Error when the route no longer maps to a live shim session.

### 5.4 Conformance (gateway build gate)

- capability-declared host: aft reverse ask → host prompt → answer → aft
  receives it under its corr (end-to-end through real shim stdio).
- capability-absent host (and the attach→initialize window): aft receives a
  fast Error, never waits its timeout.
- CORR COLLISION/INTERLEAVE: with a forward tool
  call outstanding on a route, the provider sends a reverse Request whose corr
  NUMERICALLY EQUALS the forward call's corr — the type-first dispatch routes
  it to the relay, the forward call completes unpoisoned, and the reverse
  answer returns under the module's corr.
- duplicate reverse Request (same route+corr) while pending: ignored, no
  second host prompt, the original resolves normally.
- shim death mid-ask: pending relay settles as Error; aft resolves; no leak.
- Cancel of the enclosing forward call mid-ask: entry removed, host prompt
  cancelled, module receives Error. Questions of other calls stay open.
- bounded pending: the N+1th concurrent ask on one session answers Error.
- TTL expiry: an unanswered entry past TTL is dropped + rmcp request
  cancelled, without disturbing other pending relays.
