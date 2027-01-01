# Operational affordances a subc client must carry

This document describes shipped SDK behaviour. The code is
authoritative — `crates/subc-client-rs/src/consumer.rs` for Rust,
`clients/subc-client/src/client.ts` for TypeScript. Where the two SDKs differ,
this document says so rather than averaging them.)

Audience: authors of hand-rolled clients, whose direct wire implementations do not execute SDK recovery code.

This is a list of CONCERNS, not constants. The constants are readable in the
SDKs and are situational — a consumer may deliberately run a shorter call
timeout than the SDK default because its own outer loop carries the retry
budget. The VALUE differs; the CONCERN is identical. A hand-rolled client does
not know what it is missing, which is why the list is worth more than the code.

For each item: what the SDKs do, and what breaks without it.

## 1. Route-open retry is deadline-bounded, and the failure must name the target

The retryable code set for `route.open`, identical in both SDKs (Rust
`is_retryable_route_open_code`, TS `isRetryableRouteOpenCode`), both executed
against the shared record `crates/subc-protocol/tests/golden/decision_tables.json`
(`route_open_retryable`):

    module_reloading · module_warming · target_unavailable · module_timeout ·
    scope_not_synced · scope_changed

Both SDKs delegate to `subc_protocol::error_codes::is_retryable_route_open`
(`crates/subc-protocol/src/lib.rs`); the TypeScript copy also refuses
`capability_forbidden`, `target_flow_unsupported`, `target_federated_unsupported`,
`target_agent_run_unsupported` and the two `scope_bind_proof_*` codes
explicitly. An unknown code is terminal.

`unknown_module` is terminal (subc-protocol 0.24.0, issue #116). It means "no
module of this id is registered or supervised here": a typo, or a peer not
deployed on this host. The daemon answers a configured-but-late module with
`module_warming` or `target_unavailable` instead, so an in-place retry of
`unknown_module` could only ever help an unsupervised module whose HELLO lands
inside the caller's window, and that caller owns its own retry.

Everything else (`bad_consumer_identity`, `invalid_project_root`, …) is
permanent and fails immediately. Retries stop at a deadline — TS
`ROUTE_OPEN_RETRY_DEADLINE_MS` = 90s inside managed `call()`, or the call's
`timeoutMs` when that comes first; Rust's `route_retry_deadline` defaults to
90s and is configurable per call, and the call's own `timeout` ends the retries
when it comes first. Scope note: the retry loop
lives in the MANAGED call path in both SDKs; TS `routeOpen()` called directly
performs one RPC and does not retry.

Without the bound: a retryable code that can also mean "never coming back"
(for example `target_unavailable` on a role mismatch) turns a misconfiguration
into an eternal quiet retry, with the caller waiting forever while every gauge
reads healthy. The same reasoning is why `unknown_module` left the set.

On the naming half, the precise failure mode: THE DAEMON'S REJECTION PAYLOAD
ALREADY NAMES THE MODULE ID. A client that WRAPS the daemon's message inherits
the naming for free and is compliant; the failure mode is specifically a
client that BUILDS ITS OWN TERMINAL MESSAGE and drops the payload. Testable
by asking whether the daemon's own bytes survive to the caller. Rust's deadline expiry today reports
`"retry deadline elapsed"` without re-stating the id at the outermost layer —
if you substitute messages anywhere, re-attach the target.


## 2. unknown_channel means evict-and-reopen-once, not retry and not fail

The daemon emits `unknown_channel` only PRE-DELIVERY (the frame never reached
the module), so re-issuing the request is always safe — but the route is gone.
Both SDKs' MANAGED call paths: evict the cached channel, re-open the route,
retry the request ONCE in place. (Low-level single-shot request APIs do not do
this; if you hand-roll at that layer, the recovery is yours.) Retrying without
re-opening loops on the same dead channel; failing without re-opening turns
every daemon-side route release into a caller-visible error.

An inbound route `GOODBYE` closes the route immediately; an unanswered request
can still receive its terminal frame for up to 250 ms, within its own deadline.
The daemon also relays a module's `GOODBYE`, unmarked, so neither kind proves
non-delivery. A matching daemon-origin `unknown_channel`, `stale_route_epoch`,
or `module_reloading` still proves non-delivery for that channel, epoch and
correlation id, and follows the same resend rule as on an open route.

## 3. A mid-request GOODBYE alone leaves the outcome unknown

"Mid-request" precisely: the request bytes were accepted by the local socket
writer, and no terminal frame for its corr has arrived. From that point a
route teardown (GOODBYE, or connection loss) without a terminal leaves the outcome unknowable —
queued-to-socket does not prove the daemon received it, and daemon-received
does not prove the module ran it, so the classification is conservative in
the caller's direction. Three terminal classes, which hand-rolled clients
must keep distinct:

    not_sent          — provably never reached the module (safe to retry
                        ANYTHING, including mutations)
    outcome_unknown   — accepted by the writer, no terminal frame observed
                        (retry only idempotent operations; a mutation retry
                        may double-apply)
    failed            — a terminal Error frame arrived, or the request was
                        refused before send for a permanent reason (the
                        outcome is KNOWN)

Collapsing outcome_unknown into failure invites blind retry of mutations —
the false-failure class: a terminal that under-reports success is worse than
one that under-reports failure, because failure invites investigation while
false-failure invites the retry that double-applies.

## 4. Every pre-send wait carries a deadline

Route flow-control credits, route-open single-flight, reconnect waits, writer
capacity: the Rust SDK bounds ALL of them and aborts expired requests as
`not_sent`. A missing bound on any one converts module backpressure into an
unbounded caller hang — and the hang reports as the CALLER's unresponsiveness,
one component away from the cause.

After a connection is lost, the TypeScript SDK gives each managed call that
hasn't sent its request up to 60 seconds to reconnect. Its own deadline or
cancellation can end that wait sooner without affecting other calls. Waiting
calls share the attempts, and each attempt reads the connection file again. A
custom reconnect backoff supplies its own schedule and limit. First connect
and background-only reconnects do not get the 60-second wait.

The Rust SDK has the same limit for managed calls, subscriptions and
`open_route`: up to 60 seconds without a connection, also for a request that
already had its route when the connection was lost. In Rust the timeout is never
absent, and it stays the deadline of the whole call. So the wait is the shorter
of 60 seconds and `CallOptions::timeout` (`SubscribeOptions::route_open_timeout`
for a subscription). Both are 30 seconds by default, so a caller that wants the
full minute sets a longer one. `route_retry_deadline` still limits the whole
route open. A request that ends this way is `NotSent`, `never_forwarded()` tells
whether an earlier attempt may have reached the module, and the message says that
CortexKit doesn't answer. What may be sent again is unchanged: a request whose
outcome is unknown is never repeated. With a `reconnect_backoff` other than the
default, the 60-second limit does not apply. Requests to the
service itself on channel 0, such as `describe_connection`, don't get the wait
either.

## 5. Reconnects preserve identity and treat auth failure as transient

Both SDKs drop their cached routes when the connection ends and re-open each one
LAZILY, on the next managed call that needs it. A reconnect alone brings back
neither routes nor subscriptions. A client that re-opens its routes right after
reconnecting is valid too.

What must hold in either shape: the re-open carries the ORIGINAL
`consumer_identity` (a route re-opened without it downgrades the module's view
of the caller from the spawn-attested `Reserved{module_id}` principal to
`Direct` — providers enforcing caller-type security then refuse, and the
refusal reads as their bug). TS additionally preserves declared
`consumer_capabilities` on the session; if your client declares capabilities,
re-declare them on re-open. Auth failures during reconnect are TRANSIENT (the
daemon may be mid-key-rotation; re-read the connection file on the next
attempt). Reconnect attempts are generation-fenced in both SDKs so a stale
reconnect task cannot replace a newer connection.

The daemon decides who a connection belongs to when the connection is made, so a
change such as trusting the desktop app takes a new connection to show. The Rust
SDK's `SubcConsumer::reconnect` replaces the connection under the same consumer.
Everyone sharing that consumer sees a lost and restored connection and does the
same as after a real one: subscribe again, get new route handles, and check calls
that ended as `outcome_unknown` before repeating them.

## 6. Deadline expiry under load is arbitrated, not acted on

(TS managed `call()` path.) When a request deadline expires, the event loop
itself may be the late party. The SDK yields a check phase and a bounded grace
window — granted when the socket has buffered bytes or reads are in flight —
and only if no terminal arrives does it settle, as outcome_unknown with
`deadline_exceeded_no_drop_observed`, KEEPING the connection. Tearing down the
socket on a timer that the event loop starved converts CPU pressure into a
reconnect storm. Single-threaded hand-rolled clients (and any runtime that can
starve its own timers) need this arbitration; a multi-threaded Rust client
generally does not.

## 7. Frame-dispatch drops must be observable

A client's reader loop drops frames in several classes when correct: frames
for an epoch it no longer holds, and terminal frames whose (channel, epoch,
corr) matches no pending entry. The drops are right; their INVISIBILITY is
the defect. The SDKs are only partway there themselves — TS counts
stale-epoch ingress (`ingressEpochDropCount`) but only debug-logs unmatched
terminals; neither SDK counts every class. Hand-rolled clients should count
BOTH classes: a drop class that only increments a debug log is invisible
until someone asks, and "delivered zero frames" is otherwise indistinguishable
from "peer sent nothing" — two states, one output, and the confusion
reliably sends an investigation to the wrong component.

Count the two classes SEPARATELY: folding them into one number lets a
burst of the ordinary kind (replies racing a reconnect — expected during a
daemon restart) hide the kind that is never expected. Keep them cumulative
across reconnects, since a reconnect is exactly the event whose evidence
you want afterwards. And PUBLISHING IS THE HALF THAT IS EASY TO SKIP: a
counter no surface exposes is the same invisibility this item exists to
fix; the requirement is counted AND readable from outside the process.

Field-shape rule when surfacing the counters (in a health payload or
anywhere): EMIT ZERO WHEN ZERO IS A STATE; OMIT WHEN ZERO IS A LIE. A COUNT
has a meaningful zero ("no drops occurred"), and emitting it always makes
closure a positive observation — an absent field then unambiguously means
the instrument is gone rather than idle. An AGE has no meaningful zero
(`vault_ok_age_s: 0` reads "succeeded just now", the opposite of "never
succeeded") and must be omitted until it has a value. Copying one
convention across both field kinds gets one of them wrong, silently, in
both directions.

## 8. Consumer identity comes from the environment, not from configuration

`SUBC_MODULE_ID` and `SUBC_LAUNCH_NONCE` are injected by the supervisor at
spawn; SDKs attach them automatically to `route.open`. A hand-rolled client
that hardcodes its OWN identity (rather than reading `SUBC_MODULE_ID`) breaks
on a daemon-side module rename — the supervisor's env override is what lets a
module be renamed in `subc.jsonc` without a rebuild — and one that omits the
nonce silently downgrades itself to an unattested `Direct` principal.

## 9. Strict integer parsing at the wire boundary

Channel and epoch values are validated as integers in range; out-of-range JSON
bytes are REJECTED rather than coerced (silent modulo truncation aliases one
route onto another; an aliased channel is not an error you observe — it is a
frame delivered to the wrong route). The Rust connection-file parser enforces
integer types and port range; the TS parser is looser today (it accepts any JS
number for the port). Hand-rolled clients should hold the strict line at both
boundaries rather than copying the weaker of the two.

## 10. Route handles are connection-scoped

The SDKs bind every route handle to a private per-connection token; a handle
minted on connection N cannot act on connection N+1 even when the daemon
reuses the same channel and epoch numbers. Hand-rolled equivalent: on ANY
reconnect, invalidate every held route handle and re-open. Reusing a numeric
(channel, epoch) across connections eventually delivers frames onto an
unrelated route — the failure is rare, delayed, and looks like data
corruption.

## 11. Bind-root identity is canonicalized, and a directory rename silently re-partitions it

Route binding canonicalizes the project root (realpath at the daemon), and
anything a client DERIVES from that root — storage keys, WAL hashes, session
identity — is keyed by the canonical path, not the spelled one. Two traps:

- A compatibility symlink does NOT preserve derived identity: canonicalization
  is precisely the step that follows the symlink, so a folder rename
  re-partitions every path-derived key even when the old path still resolves.
  The failure has NO signal: valid root, successful bind, empty history —
   indistinguishable from a genuinely new session.
- When computing any path-derived key, resolve the root the way the daemon
  will FIRST (realpath, then derive) — `/tmp` is a symlink on macOS, and a
  path that looks canonical to a human is not necessarily canonical to the
  resolver.

Discovery predicate for the stranded case: compare `realpath(embedded_root)`
against the embedded root in stored records — valid ONLY while the old path
still resolves, so the audit window closes when someone tidies the symlink.
Recovery is a journaled re-key (see `docs/renaming-a-module.md`, third
store class).

## 12. Evidence sinks under one config root count as one evidence leg

The fleet convention co-locates a module's durable state under
`~/.local/share/cortexkit/<module>/` — correct for custody, and it silently
sets every module's forensic redundancy to ONE: a wrong state root (bad env,
bad config, wrong HOME) silences every sink under it simultaneously, so three
file legs plus a database under one root are one evidence leg with four views.
Independence is counted in distinct CONFIG ROOTS and distinct FAILURE MODES,
not distinct sinks. Nobody chooses this correlation structure; it falls out of
path resolution, and the instinctive fix (add another sink under the same
root) buys nothing.

Not a mandate for a second root — the failure is rare and the cost real. The
rule is cheaper: when adding a durable evidence sink, ask whether it shares a
root with the existing ones, and if a wrong-root failure would take the whole
set, prefer a sink whose failure differs IN KIND (a database that fails loud
and atomically beats a fourth file that fails silent and partial). And if a
startup root assertion exists, it must verify the SERVING path: the marker
must be written by the same writer that writes the evidence — a marker written
by the check proves only that the checking code can reach the path, and an
existence check passes against a perfectly good directory nothing reads.

## 13. Half-open sockets: the question every hand-rolled client must answer

A socket killed without FIN or RST (host sleep and wake, peer power loss) says
nothing: writes vanish, the reader stays blocked, and the only symptom is
request timeouts. If the timeout path returns a transient error while leaving
the connection installed, every later call reuses the dead connection and the
module is dark until restart. After a request reaches its reply deadline, the
SDKs probe the control channel (channel 0) with `PING`, treat any inbound frame
as evidence of a live connection, and treat silence as a reason to tear the
connection down through the normal drop path so the next call reconnects.

Self-audit question: after a request times out with no socket error, what
happens to the connection object? "Nothing" is the defect. A test that proves
the fix stubs a peer that accepts, routes, then never answers, and asserts that
the second call does not reuse the first call's connection. Such a test checks
connection identity, not the error message: reusing a dead connection and
opening a fresh one can both return timeouts.

## 14. When the SDK ships a safety fix

Clients using `subc-client-rs` or `@cortexkit/subc-client` receive a safety fix
by updating their SDK dependency. Clients implementing their own connection
loop with `subc-transport` and `subc-protocol` must port the fix, because they
do not execute SDK code. Each client-side safety-fix announcement therefore
states which clients receive it through an SDK update, and names the change a
hand-rolled loop must make.

## 15. The route-bind session is a channel label, never a caller identity

- Caller identity is request-scoped; the bind is channel-scoped. A shared
  client carries many logical callers over one bind by design, so there is no
  single real caller to put in the bind. Per-request caller identity rides
  request parameters, stamped at the transport seam.
- A transport channel that must present a session string presents one that
  cannot be mistaken for a real session (for example `__transport-channel__`),
  so a wrong read fails loudly at first contact.
- The only caller fact a module can trust is the daemon-stamped `Principal` on
  the bind relay ([`principal.md`](principal.md)). The `BindIdentity` fields
  beside it are caller-supplied and are never an authorization input.

## The checklist form

A hand-rolled client audits itself by answering these; every "no" is a latent
incident with the failure mode attached above.

1. Is route-open retry bounded, on exactly the six retryable codes of section 1, and does
   the terminal failure name the module id?
2. Does unknown_channel evict + reopen + retry once?
3. Are not_sent / outcome_unknown / failed distinct terminals — with automatic
   mutation retry permitted on not_sent (and pre-delivery unknown_channel),
   and NEVER on outcome_unknown?
4. Does every pre-send wait carry a deadline?
5. Do re-opens after reconnect carry identity (and any declared capabilities),
   with auth failure treated as transient?
6. Is deadline expiry arbitrated against runtime starvation before the
   connection is torn down?
7. Are both silent drop classes (stale-epoch, unmatched-terminal) counted
   somewhere a human will read?
8. Do the client's own module id + launch nonce come from the environment?
9. Are channel/epoch (and the connection file) parsed strictly as in-range
   integers?
10. Are route handles invalidated across reconnects?
11. Are path-derived keys computed from the realpath'd root, and is there a
    plan for what a project-root rename does to them?
12. If the module keeps more than one durable evidence sink, does at least one
    differ from the others in config root or failure mode — and does any
    startup root check verify the path the real writer serves, not merely one
    the checker can reach?
13. After a reply deadline with no socket error, does the client probe the
    connection and drop it on silence?
