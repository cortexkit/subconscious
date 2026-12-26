# CortexKit concurrency and time limits

This reference defines common admission and timeout rules in §0 and daemon/SDK limits in §1; module maintainers document their own limits against those rules. It states how much work the fleet admits, how long callers wait, and which refusals they must handle.
Values are quoted from source; each names the constant, so a change to the code shows up as a
difference from this page.

## 0. Rules that hold everywhere

1. **No retry outlives its caller.** Every retry loop stops at the earlier of its own deadline
   and the deadline of the call that started it. A retry that would end after the caller gave up
   does work nobody is waiting for. Owned background work is a separate class (rule 6).
2. **Retryable means no effect.** A retryable refusal is only issued when the request had no
   effect: it never reached the module, or it was rejected before doing anything (for example an
   upstream 400 or 422 on a rewritten body). So retrying it cannot run anything twice. A refusal
   that could follow a partial effect is not retryable.
3. **An unknown refusal code is never treated as retryable.** The component that received it
   does not retry the call, immediately or on a backoff, and never re-sends a mutation because of
   it, so a newer producer cannot turn an old reader into a retry loop. The refusal ends that
   attempt. A later attempt the caller makes on its own (a harness re-sending a turn, a periodic
   read on its fixed schedule) is not a retry by the component and is allowed, as long as the
   refusal itself causes no extra or faster attempts.
4. **Admission limits are per connection or per target, never global,** so one busy client or
   one slow module cannot starve the rest. A process-wide limit that protects a shared machine
   resource (CPU, disk, memory across projects) is allowed, provided it is stated in the owner's
   section, refuses or queues by name, and is never the only thing standing between one busy
   caller and everyone else.
5. **Every refusal names its reason.** A caller, a log reader and an operator must be able to
   tell "at capacity" from "restarting" from "not allowed" without reading source.
6. **Owned background work has its own bound.** Work a module starts for itself after answering a
   request (delivering a deferred command, a reduce, a late result) may outlive that request by
   design. It must be durable or deduplicated so a repeat does nothing twice, bounded by a stated
   budget, and listed in the module's section 3 with that budget.

## 1. Daemon (subc) and SDKs

### 1.1 Opening routes

| Limit | Value | Source |
|---|---|---|
| Pending `route.open` per client connection | 8 | `MAX_PENDING_ROUTE_OPENS_PER_CONNECTION`, subc-daemon server.rs:53 |
| Pending binds per target module | 16 (2 x 8) | `MAX_PENDING_ROUTE_BINDS_PER_TARGET`, server.rs:57 |
| Bind relay timeout (module must answer `route.bind`) | 12 s | `DEFAULT_ROUTE_BIND_RELAY_TIMEOUT`, control.rs:115 |
| Bind breaker: timeouts before it opens | 3 | `DEFAULT_ROUTE_BIND_BREAKER_THRESHOLD`, control.rs:131 |
| Bind breaker cooldown | 20 s | `DEFAULT_ROUTE_BIND_BREAKER_COOLDOWN`, control.rs:150 |
| Required capability settle deadline | 120 s | `CAPABILITY_SETTLE_DEADLINE`, capability_requirements.rs:16 |

A refusal at either open limit is the retryable `target_unavailable`; the per-module one is
logged with reason `target_binds_full`.

**Retryable `route.open` codes:** `module_reloading`, `module_warming`, `target_unavailable`,
`module_timeout` (`is_retryable_route_open`, subc-protocol lib.rs:105-109). Every other code,
including any the reader doesn't know, is terminal. The golden table is
subc-protocol tests/golden/decision_tables.json.

### 1.2 Client connections

| Limit | Value | Source |
|---|---|---|
| Egress bytes queued per client connection | 4 MiB | `CONNECTION_EGRESS_BYTE_BUDGET`, server.rs:38 |
| Egress frame-count backstop | 32,768 frames | `CONNECTION_EGRESS_FRAME_CAP`, server.rs |
| Full module→client queue: oldest-frame grace | 250 ms | `CONNECTION_EGRESS_STALL_GRACE`, server.rs |
| Handshake slots for connections over TCP | 256 | `DEFAULT_MAX_UNAUTHENTICATED_CONNECTIONS`, server.rs |
| Handshake slots for connections over the local endpoint | 256 | the same constant, a second pool |
| Wait for a handshake slot | 2 s | `DEFAULT_AUTH_DEADLINE`, server.rs |
| Handshake deadline, from the moment a connection has its slot | 2 s | `DEFAULT_AUTH_DEADLINE`, server.rs |
| Time a connection keeps its slot while others wait | 500 ms | `EVICTABLE_AFTER`, server/handshake_slots.rs |

A connection holds a handshake slot until it has proven the connection key. Connections over TCP
share one pool. Connections over the local endpoint (the Unix socket, or the named pipe on Windows)
share the other, so neither kind can use up the other's slots. A supervised module's own
registration channel takes no slot.

When a pool is full, new connections wait in line, first come, first served. While someone waits, a
connection that has held its slot for at least 500 ms without completing the handshake is closed,
the oldest first, one for each connection in line. A younger one is never closed for this, and while
nobody waits every connection keeps its whole deadline. The closed peer sees a closed connection, as
at the deadline. The log shows it at INFO with reason `slot_given_to_newer_connection`, at most one
line per second for each pool, with the number of lines left out.

A flood of new connections over TCP can therefore still slow down clients that connect over TCP: each
256 silent connections ahead of a client cost it about half a second, and after 2 s in line it is
refused. The flood does not take slots from the local endpoint.

When a module→client frame fits the byte budget on its own but cannot enter the connection's
queue (byte budget or frame-count backstop), the daemon checks its atomic backlog age: time since
enqueue of the frame the writer most recently took, or the frame that made the queue non-empty
if none has been taken. A blocked writer makes that age the stopped-reader signal. Between
frames the marker may be one frame older than the true head; that approximation avoids a lock
per frame and is acceptable for the bounded grace. If that age is **older than 250 ms**, the client
is closed immediately. Otherwise the daemon awaits room for at most **250 ms minus that backlog age**
(250 ms if no age is recorded). Delivery within that remaining grace keeps the connection;
expiry closes it. This applies to ordinary forwarded frames, module GOODBYE, and replacement
ERRORs for oversized replies or streams. A failed GOODBYE closes with
`route_goodbye_delivery_failed`; ordinary frames and replacement ERRORs close with
`module_to_client_delivery_failed`.

The queue is shared by every route on the connection, so a close ends all of them. The WARN
names the connection, principals, module and client channel, queue bytes/frames and oldest age,
refused frame type and flags, and whether the backlog was already too old or the remaining grace
expired. It never includes body bytes.
Clients must keep reading; a fresh fanout burst is not by itself evidence of a stopped reader.

No forwarding-table or route-table lock is held while awaiting room; egress accounting is lock-free.
A client reader's exit wakes the wait even if its socket writer is still draining; loss of the
writer also wakes it.
Module connection teardown or a daemon close request drops the in-progress route future cleanly.
One module frame reader is never parked on a client enqueue for more than 250 ms, and the byte
budget and frame-count backstop remain bounded during the wait.

A module→client frame whose header plus body alone exceeds that connection's egress byte
budget is refused before enqueue, even when the queue is empty. Replies (including stream
data and stream ends) become a daemon-origin `ERROR` with code `frame_too_large` on the
same channel, epoch and correlation; the request ends, but the route and other routes on
the connection remain usable. Rust and TypeScript do not reopen or retry on this code,
and Swift throws without retrying. Retrying unchanged can repeat module side effects and
produce the same oversized reply. An oversized reverse Request is answered with that
ERROR on the module's channel, without reaching the client or closing the route. An
oversized Push still closes the client connection: deployed Rust clients cannot decode
a new `route.closed` reason, so route-local Push recovery needs a decoder-first rollout.
A frame that would fit an empty queue but meets a full one is a different case: it receives the
bounded burst grace above, as does a replacement ERROR. Frames that can never fit are not left
waiting for impossible room.


### 1.3 Modules

| Limit | Value | Source |
|---|---|---|
| Drain wait for in-flight requests (restart, reload, stop) | 30 s default, per module config | `DEFAULT_DRAIN_TIMEOUT`, supervise/drain.rs |
| Accepting drain (restart or reload of a registered module that declares `accepting-drain/v1`) | 10 min default, per module config; ends as soon as the module says it is ready | `DEFAULT_ACCEPTING_DRAIN_TIMEOUT`, supervise/drain.rs |
| Graceful Unix daemon shutdown, tool-call wait for opted-in primaries | 20 s shared cap; other modules keep serving | `DAEMON_SHUTDOWN_TOOL_CALL_BUDGET`, supervise/drain.rs |
| Graceful Unix daemon shutdown, from start of drain to signalling stragglers | 29 s total budget | `DAEMON_SHUTDOWN_SIGNAL_BUDGET`, supervise/drain.rs |
| Daemon shutdown, child exit after forwarding drain | 25 s per module cap, shortened to fit the total budget | `CHILD_SHUTDOWN_CAP`, child_roster.rs |
| Restart budget | 3 in 10 min | `DEFAULT_MAX_RESTARTS`, `DEFAULT_RESTART_WINDOW`, supervise.rs:62-68 |
| Restart backoff | 100 ms to 30 s | `DEFAULT_BACKOFF`, `DEFAULT_MAX_BACKOFF`, supervise.rs:63-64 |
| First HELLO, ordinary supervised subc spawn | 120 s default; per-module `register_timeout_s` from 10 to 3600 s | `DEFAULT_REGISTER_TIMEOUT`, supervise.rs |
| Health probe deadline | 5 s | `DEFAULT_HEALTH_DEADLINE`, supervise.rs:530 |
| Health failures before a module is faulted | 3 | `DEFAULT_HEALTH_FAILURE_THRESHOLD`, supervise.rs:531 |
| Swap candidate ready timeout | 100 s | `DEFAULT_SWAP_READY_TIMEOUT`, supervise.rs:407 |
| Spawn event ring (`supervisor.spawn_subscribe`) | 4096 events | `SPAWN_EVENT_RING_CAPACITY`, supervise.rs:105 |

The daemon holds `no-answer` health restarts during host overload: either at least
`max(3, ceil(running subc modules / 4))` distinct modules have timed out or answered late
within 60 s, or its fixed 1 s scheduler tick has fired more than 2 s late within that
window. Held probes still report degraded health with `host overloaded`, but do not
accumulate restart failures. Counting starts afresh when the signal clears; a dead
control lane, process exit, and the crash budget retain their normal behavior.

The [daemon shutdown sequence](module-surface.md#daemon-shutdown) waits for
v2 primaries before the ordinary drain. After GOODBYE and EOF, the daemon caps
each child's wait at 25 s or the time remaining in the shared 29 s budget,
whichever is shorter. The cap itself never drops below 1 s. Pending carried-container
fence writes share the same cap. With no tool-call wait, the normal 25 s cap fits.
The subsequent TERM-to-KILL grace, reaping, pipe drain and terminal journal
flush can take up to 4.75 s, for a budgeted total of 33.75 s under the 35 s
stop timeout installed for launchd and systemd.

The daemon also waits for the last write of `live-children.json` before it
ends. A stop that finished early may use what is left of the 29 s. Otherwise,
and after a second SIGTERM, the write shares the 2 s of the terminal journal
flush, so the total stays the same. If the write is still stuck then, the
daemon logs one warning and ends.

What a module must do:
- **Exit on EOF of its daemon connection** within its shutdown budget, and re-raise a caught stop
  signal instead of exiting 0.
- **Answer `route.bind` within 12 s.** Slow warm-up belongs behind `ready: false`, which callers
  see as the retryable `module_warming`, not inside `on_bind`.
- **Answer health within 5 s** without disk, locks or subprocesses on the health path. That
  includes any lock a working job can hold, and anything that signals or waits on a job (a
  cancellation, say): read job state from atomics or a lock-free snapshot. A health path that can
  block on a stuck job fails exactly when it is needed: a health report that waits on a lock held
  by a deadlocked job cannot report the deadlock.
- **Never block the task that reads the daemon connection on module work.** That task also
  answers health, accepts `route.bind`, and reads the stop notice; if it blocks, the module refuses
  every new route, ignores its own stop and is killed at the end of the drain window.
- **Finish or give up on in-flight work within its drain window;** long work should detach or
  checkpoint rather than hold the drain.

### 1.4 SDKs

| Setting | Rust (`subc-client-rs`) | TypeScript (`@cortexkit/subc-client`) |
|---|---|---|
| Route-open retry deadline | 90 s, `DEFAULT_ROUTE_RETRY_DEADLINE`, consumer.rs:52 | 90 s, `ROUTE_OPEN_RETRY_DEADLINE_MS`, client.ts:86 |
| Time without a connection to the service, for a call that wasn't sent | 60 s, `SERVICE_WAIT`, consumer/service_wait.rs | 60 s, `MANAGED_RECONNECT_WAIT_MS`, client.ts |
| Opens in flight per connection | 8, `MAX_ROUTE_OPENS_IN_FLIGHT`, consumer.rs:59 | 8, `MAX_ROUTE_OPENS_IN_FLIGHT`, client.ts:93 |
| Default call timeout | 30 s, `DEFAULT_CALL_TIMEOUT`, consumer.rs:44 | 30 s, `DEFAULT_REQUEST_TIMEOUT_MS`, client.ts:51, for the response wait only |

The 90 s retry deadline covers a full module restart (drain up to 30 s, stop, start, register),
which was measured at 62.5 s once. Both SDKs stop route-open retries at the call's own
deadline when it comes first (rule 0.1). Rust takes `(now + route_retry_deadline).min(call_deadline)`
(consumer.rs:2718), pinned by
`a_call_timeout_shorter_than_the_retry_deadline_ends_the_retries_at_the_call_timeout` (`crates/subc-client-rs/src/consumer.rs`). So its
30 s default call timeout caps the retries, and a caller that wants to ride out a restart raises
both. TypeScript takes the minimum of the retry deadline and `timeoutMs` when the call sets one
(client.ts:1339-1343). A call without `timeoutMs` has no overall deadline: it may retry the open
for the full 90 s (60 s if there is no connection), and the 30 s default then bounds only the wait for the response. That is
consistent with rule 0.1, since the caller set no deadline, but it differs from Rust. A TypeScript
caller that needs a bound sets `timeoutMs`. Retry delays are jittered so routes
refused together do not retry in step. The in-flight limit matches the daemon's per-connection
limit, so the SDK queues opens locally instead of having the daemon refuse them.

A caller that chooses its own reconnect backoff gets that instead of the 60 s.

The MCP gateway gives a tool call 60 s in total until it is sent (`SERVICE_WAIT`,
`crates/subc-mcp/src/restart_wait.rs`), counted from when the call reaches the gateway. Waiting
for the connection, for a tool whose module isn't listed yet, and for further attempts all take
from it. Only a refusal by the provider over a live connection starts another wait, of 90 s
(`DEFAULT_OUTAGE_WAIT`, main.rs). The helper that an AI app starts has 60 s of its own
(`crates/subc-mcp/src/app_pipe.rs`): a call that waited there for the gateway gets the gateway's
60 s on top.


## 2. Where timeouts must nest

From the outside in, each layer's limit must be larger than the one it waits on, or a retry
at an outer layer repeats work an inner layer is still doing:

- the phone app (outermost client): SubcFed call deadline 300 s, relay authentication
  15 s, polls every 5 s in the foreground and 30 s after two minutes idle, each awaiting its own
  calls so none stack, and busy-session reads every 350 ms (transcript) and 300 ms (display)
  that stop once the session is idle
- Claude Code (outermost, through the Thalamus gateway): retries a 503 about 12 times over
  about 180 s (measured); its own per-request timeout is unmeasured beyond tolerating a 125 s
  stall. The gateway's worst case to first byte is 30 s body read + 120 s transform + 120 s
  upstream headers = 270 s, or 1,650 s with the 1,500 s emergency transform budget. Open: if
  Claude Code gives up before that, the transform keeps running for nobody. The Thalamus maintainer must establish Claude Code's timeout.
- caller's call timeout. A call into Cerebellum that should wait for the user's consent in-call
  needs a timeout above Cerebellum's 120 s consent park, which is longer than the SDKs' 30 s
  default. The park never holds a drain.
  - SDK route-open retry deadline (capped by the caller's timeout)
    - daemon bind relay timeout (12 s)
      - module `on_bind` work
- module drain window (30 s; an accepting drain keeps admitting requests and has its own 10 min limit)
  - the longest request a module admits
- daemon shutdown, 29 s to signal stragglers, including the per-module exit wait (up to 25 s)
  - each module's own shutdown budget (Cerebellum 20 s shared, Broca 20 s ceiling)
