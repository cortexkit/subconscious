# SubcClient Swift package

> [!WARNING]
> **Alpha.** SubcClient Swift package is in early development and is not yet released for general use.
> Breaking changes will happen between versions, including changes to its settings,
> stored data and interfaces. Pin an exact version if you depend on it.

Native client libraries for macOS 13+ and iOS 16+: `SubcClient` implements the
outer wire protocol, `SubcFed` implements fed sessions, and
`SubcChatAskSupport` provides shared surface models.

## Local-only connections and deadlines (`SubcClient`)

```swift
let client = try SubcClient.connect(
    connectionFilePath: path,
    options: .init(requireLocalEndpoint: true, timeout: .seconds(5))
)
defer { client.close() }
```

`requireLocalEndpoint` checks the first endpoint from the same connection file
read that supplies the handshake key. It accepts numeric loopback addresses
(`127.0.0.0/8`, `::1`, and IPv4-mapped loopback addresses). Host names, including
`localhost`, and non-loopback addresses throw `LocalEndpointError`; there is
no DNS lookup and no fallback to another endpoint. The direct Swift client
does not dial Unix sockets from a connection file.

`timeout` gives each socket connection (including authentication and capability
discovery), route open, and unary RPC its own budget for writes and replies. The
connection file read, long-lived stream reads, and standalone `cancel` and
`closeRoute` writes are not covered. Expiry closes the connection and invalidates
its routes. `SubcTimeoutError.callNotSent` means no request bytes were sent;
`.callOutcomeUnknown` means the daemon may have acted. Verify the result before
retrying a call with an unknown outcome. Reconnect before using the client again.
Both options are off by default; `connect(connectionFilePath:)` is unchanged.

## Sharing a durable fed store with an app extension

Use one `FedSQLiteStateStore(directoryURL:)` in an App Group container for a
local identity. Within a process, pass **the same store actor** to all
`SubcFedClient` instances (for example, one client per paired computer). Do not
give each client or process its own independent store directory. Each new
database starts a new incarnation: a fresh numbering for the device's
mutations. The computer keeps a record of every mutation it receives until
the device confirms it saw the outcome, and those records count against a
limit per device key. A store that is thrown away never confirms its records,
so they pile up until that limit refuses the device's mutations. Successive
processes create their own actors over the same directory, only after the
previous owner has closed its actor.

`open(localPublicKey:)` acquires an exclusive, non-blocking `flock` on
`fed-state.lock` beside `fed-state.sqlite`, before opening, creating, cleaning
up, migrating or reading SQLite state. The lock file is created with mode 0600
and opened with `O_CLOEXEC | O_NOFOLLOW`. It remains locked until `close()` or
deinitialization. Do not delete or replace the lock file, even after close:
all participants must lock the same inode. SQLite transactions are short-lived,
but the store's ownership lock intentionally lasts across network awaits.

A second opener, including one in the same process, immediately throws the
public `FedStateStoreInUse` error. This is not a new `FedFailure` case. An
extension needing an ordinary session should ask the app to relinquish ownership,
then retry after the app has closed its store. It must not spin, wait while
holding an open store of its own, delete the lock/database, or mint a
replacement store and incarnation to work around contention.

### Shutdown order

Before giving another process ownership, or before iOS suspends the app:

1. Stop accepting new operations and end/finish or cancel active sessions and
   calls for **every** client sharing the store.
2. `await client.disconnect()` on **each** client, and stop all caller-owned
   tasks that could call those clients or the store again. Disconnect cancels
   that client's receive/subscription/background work, tells the computer that
   the app left on purpose, and closes its transport; it does **not** close a
   shared store. Merely dropping a client is not a
   substitute for disconnect. Tear down every client sharing this store; do not
   reuse those clients when ownership returns.
3. `try await store.close()`. It closes SQLite first, discards transient sent
   markers, then releases the ownership lock and closes its descriptor. A
   successful close leaves no store-owned descriptor in the directory. It is
   idempotent; if SQLite close throws, ownership is retained, not handed off.

`disconnect()` and `suspend()` end an established session with a goodbye (`bye`
with the code `fed_shutdown`), so the computer does not treat it as a lost
connection. Frames whose write has already started go out first and nothing is
sent after the goodbye. Pending calls are answered at once, with the same errors
as before. The goodbye takes at most 500 ms; then the transport is closed, even
if the computer isn't reading. Both calls return only after the transport is
closed, so keep the app's background time until then. Cancelling the task that
called them doesn't leave the transport open. A session that was lost, or that
wasn't ready yet, gets no goodbye.

Do not rely on `deinit` before suspension: clients strongly retain the store,
and iOS can terminate an App Group owner suspended with a file lock
(`0xdead10cc`). Explicit close does not require deallocating the actor.

Close is **terminal for that actor**. Every later open, read or write through
it throws `FedStateStoreClosed` without touching SQLite or the lock, even if a
different actor or process now owns the directory. Reads/writes before the
initial open also fail; they never implicitly open SQLite.

On return, create a **new store actor and new clients** for the same directory
and identity. The new actor reloads disk state, including the same incarnation,
sequence reservations, and destinations written by the other process. There is
no process-wide path cache. Clients cache their initial enrollment decision and
session state, so carrying an old client across a handoff is not supported.

If the shutdown order is violated, client operations check the SQLite store's
lifetime and throw `FedStateStoreClosed`, including cached catalog lookups and
new subscriptions. A pending management reply that cannot be persisted because
the store was closed also fails with that typed error, not a successful reply
or a network retry. On detecting closure the client disconnects, stops its
background work, and publishes idle; there is no new public connection-state
or `FedFailure` enum case. Nonthrowing status access and `disconnect()` remain
available for teardown. This is a fail-closed backstop, not coordination for
closing beneath active calls: an interrupted mutation still needs ledger
reconciliation by the next owner, never blind replay.

## Checking a management call just before sending

All `callManagement` and `callManagementTracked` forms, including calls with a
payload, accept an optional `preSendCheck: (@Sendable () -> Bool)? = nil`.
Use it to recheck a short-lived authorization, a deadline or app state after a
call has waited for admission. The check runs synchronously on the session's
executor, after admission and any wait for the frame writer, immediately before
handing the request bytes to the transport. It must not block or await. It runs
once per write attempt, including any attempt to resend the same prepared call;
returning `true` leaves the wire bytes unchanged. Returning `false` before the
first write throws `FedPreSendVetoed` and settles a mutation as not sent, so
recovery never sends it. If an earlier write may have arrived, a veto instead
settles the mutation as uncertain and throws `FedFailure.indeterminateMutation`,
without another write. Tracked calls wrap these errors in `FedTrackedCallError`;
`settledOutcome(of:)` reports a first-write veto as
`FedFailure.mutationNotSent(code: "fed_pre_send_vetoed", message: nil, detail: nil)`
and an uncertain veto as `FedFailure.indeterminateMutation`. The library does
not automatically resend mutations; reconnect recovery queries their outcomes.
Omitting the check preserves existing behavior.

## Recovering a mutation whose reply was lost

A mutation whose request may have reached the computer but whose answer is lost
or inconclusive waits for one automatic recovery. The library replaces the
session or joins its existing reconnect and asks the computer's ledger about
the effect. Retryable dial failures and interrupted status queries can be retried
within the same recovery deadline. It never resends the mutation. This applies to
both `callManagement` and `callManagementTracked`.

- A recorded answer returns the original body or throws the original module error.
- Proof that the mutation never executed throws
  `FedFailure.mutationNotSent(code: "fed_recovery_not_executed", message: nil, detail: nil)`.
  Only then is it safe to send the mutation again as a new call.
- If recovery cannot determine or retrieve the outcome, including when its
  wait expires, the call throws `FedFailure.indeterminateMutation`. Do not
  treat that as a safe-to-retry network error.

New management calls wait within their own deadline while the replacement is
not ready. Once it is ready, queries can run, but writes still wait for
reconciliation. If an earlier effect is still unresolved, a new write refused
by the local fence throws
`FedFailure.mutationNotSent(code: "fenced_by_unknown_effect")` with no effect id:
the new write never went out. If this session hasn't asked the computer about
that earlier effect yet, the refusal also starts the recovery described above,
so a later write can go through. An explicit `disconnect()` ends the recovery
wait with an indeterminate outcome.

### Cancelling a mutation

Cancelling the calling task throws `CancellationError` at once and doesn't
replace the session. What happens to the mutation depends on its request:

- Not handed to the transport yet: it is never sent and is settled as not sent.
  `settledOutcome(of:)` reports `mutationNotSent(code: "fed_pre_send_vetoed")`.
- Handed to the transport: the computer may still run it. The client keeps
  waiting for the answer without a caller and records it when it arrives. Until
  then later mutations wait their turn, as behind any mutation still running.
  If no answer arrives by the call's deadline, the usual recovery starts.

So `CancellationError` doesn't say whether the mutation ran. Use a tracked call
and `settledOutcome(of:)` if the app needs to know.

### Keep the recovering client

When deciding whether to discard a cached client, read `await client.connection`
on each `states()` update. It contains `state` and `recovery` from the same actor
turn. If `recovery` is non-nil, keep the client even when `state` is not `.ready`.
Reading the properties separately can straddle a transition. The state enum is
unchanged.

Recovery is set before the first non-ready state is published, and stays visible
until the replacement is ready **and** its status queries finish, the recovery
deadline expires, or the client is explicitly stopped. `recovery` reports the
number of effects awaiting an outcome and its deadline on the same monotonic
clock as `.reconnectWaiting`. `recoveryUpdates()` yields the current value
(including `nil`) first and then each change. A new session ID alone does not
mean reconciliation has finished.

If the session drops before the request reached the transport, the call fails with
`FedFailure.mutationNotSent(code: "session_lost_before_write", message: nil, detail: nil)`:
it provably never left the device and is safe to send again as a new call. These
codes are local to this library and never appear on the wire. If recording that
not-sent outcome fails, the call throws the store's error instead, and the
mutation stays undecided until reconciliation. To look up an outcome later,
send the mutation with `callManagementTracked` and keep its effect id:

```swift
let target = try FedManagementTarget(moduleID: "example-module")
do {
    let result = try await client.callManagementTracked(
        target: target, method: "item.update", params: params)
    show(result.body)
} catch let error as FedTrackedCallError {
    guard let effect = error.effect else { throw error.underlying } // nothing was recorded
    saveDurably(effect.persistentString)   // before telling the user "couldn't confirm"
    // Later, in this launch or (with FedSQLiteStateStore) after a relaunch:
    let body = try await client.settledOutcome(of: effect, timeout: .seconds(60))
}
```

- Without `requireCatalog`, `callManagementTracked` takes the same arguments
  as `callManagement` and behaves the same way (admission, retries, which
  `FedFailure` each outcome maps to). It returns `FedTrackedCallResult` (the
  body plus the effect id, which is nil for a successful read-only query) and throws
  `FedTrackedCallError`, which carries the unchanged error (`underlying`, or
  `failure` when it is a `FedFailure`) and the effect id. `effect` is nil for
  a read-only query and for a call refused before an effect id was assigned;
  such a call left nothing to recover.
- To require the catalog you validated an operation against, call
  `let catalog = try await client.appliedCatalog()`, look up the operation
  with `catalog.lookupOperation(moduleID:method:)`, and pass
  `requireCatalog: catalog.stamp` to the tracked call. Every accepted snapshot
  (including one with identical operations) and every new session invalidates
  the old stamp. The SDK checks it at preparation and again just before the
  write, before invoking `preSendCheck`. An underlying `FedCatalogChanged`
  error means no request bytes were written and the SDK did not retry. A query
  or a mutation refused at preparation has no effect id or stored outcome; a
  mutation refused at its first write attempt has an effect id and
  `settledOutcome(of:)` reports `mutationNotSent(code: "fed_catalog_changed")`.
  If an earlier write attempt may already have reached the transport, the
  outcome is instead indeterminate. This is a point-in-time check: an update
  applied after the final check while the frame is being written is not caught.
- `settledOutcome(of:)` reads the retained disposition and outcome:
  the body for a result the module recorded, `FedFailure.moduleError` with the
  module's code, message and detail for a refusal the module recorded (only
  the code when the refusal body was over 64 KiB, so the message and detail
  may be missing), `FedFailure.mutationNotSent` when reconciliation proved the
  call never reached the module, and `FedFailure.indeterminateMutation` when
  reconciliation could only conclude that it may have arrived. If the mutation
  has not settled yet, it waits until reconciliation settles it, on a later
  session too. The wait honours task cancellation, and an optional `timeout`
  throws `FedSettledOutcomeError.timedOut`; neither decides anything.
- **A recovered result or refusal is the one the module recorded; "not sent"
  and "may have arrived" are conclusions from reconciliation or a local pre-send
  veto.** Do not call the module again for the same intent: sending the same
  mutation again is a second mutation. For a recovered outcome, only
  `mutationNotSent` means the call is safe to send again, as a new call.
- The outcome is read from the state store, never from the computer, so it can
  be read any number of times and works before `connect()`. It survives a
  relaunch only with `FedSQLiteStateStore` (a new store over the same
  directory); `FedMemoryStateStore` keeps it for the life of the process.
  Save the id as `effect.persistentString` (rebuild it with
  `FedEffectID(persistentString:)` or pass the text to
  `settledOutcome(ofPersistentString:)`) or as the `Codable` `FedEffectID`.
- The store keeps tracked outcomes only, for at most seven days after they
  settle, and a result body only up to 64 KiB. Whenever more than 256 rows are
  kept, expired rows are removed first and then the oldest settled ones, so an
  outcome can go sooner than seven days. Rows still waiting for their mutation
  to settle are never removed and can keep the total above 256 until they
  settle; there are few, since the phone sends a computer a new mutation only
  after the earlier ones to it have settled. Ordinary `callManagement` mutations keep nothing.
  Errors about the lookup itself are `FedSettledOutcomeError`, a separate enum
  rather than new `FedFailure` cases: `unknownEffect` (never tracked,
  malformed saved text, or removed by those limits), `resultNotRetained` (the
  result was over 64 KiB), `storeClosed` and `timedOut`.
- A custom `FedStateStore` gets default implementations of the two new
  requirements that keep nothing, so its outcomes always read as
  `unknownEffect`.

### Supply fresh candidates for relay reconnects

Pass `dialCandidates:` to supply a fresh candidate list for each dial cycle,
including ordinary reconnect and lost-answer recovery. The provider gets the
trusted profile. Use its pinned responder key to look up current rendezvous
candidates with `candidates(forPubkey:)`. A failed or empty lookup backs off
before retrying. Without `dialCandidates:`, the client uses the profile's
candidates.

Pass `relayCandidate:` to request a grant only after all direct candidates in
that cycle fail with errors that allow trying another candidate, such as a
dropped handshake. A successful direct connection, an account authentication or
pairing refusal, or an earlier relay attempt does not invoke this provider. The
client calls it at most once per cycle; return `nil` if no relay is available. For a
relay-only peer or a dial with no direct candidates, `dialCandidates:` can still
supply a relay up front. In either provider, request a fresh grant: do not return
`lastRelayGrant` or a token from the cached profile.

For the initiating side, this example assumes an already connected
`FedRendezvousClient` and the app's established account ID, token version,
account signing key and key ID. `nowMs` reads the same wall-clock time the app
uses to validate grants. The client skips reused pipes even if their candidate
IDs change.

```swift
let relayCandidate: SubcFedClient.RelayCandidateProvider = { trusted in
    let peer = trusted.responderStaticPublicKey.map { String(format: "%02x", $0) }.joined()
    let nonce = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
    let grant = try await rendezvous.openRelayAndAwaitGrant(to: peer, nonce: nonce)
    let now = nowMs()
    guard let url = URL(string: grant.relayURL) else {
        throw FedFailure.invalidProfile(field: "relayURL")
    }
    let candidate = try FedRelayCandidate(
        candidateID: "relay", relayURL: url, pipeToken: Data(grant.pipeToken.utf8),
        accountID: accountID, pipeID: grant.pipeID, side: grant.side,
        tokenVersion: tokenVersion, accountSigningPublicKey: accountSigningPublicKey,
        accountKeyID: accountKeyID, peerBarrierTimeout: grant.barrierTimeout(nowMs: now),
        peerBarrierDeadlineEpochMs: UInt64(grant.expiresAtMs))
    try await rendezvous.redeemRelayGrant(grant, nowMs: now)
    return .relay(try await rendezvous.bindRelay(candidate))
}
// Supply relayCandidate to the initializer, along with FedNetworkDialFactory().
```

Only the initiating side opens the relay. If your app redeems a grant opened by
the remote peer instead, use the new grant delivered to that side for the
current dial. You can include direct candidates alongside relay candidates; a
reused relay pipe does not block the direct candidates. Each provider gets a
carrier-connect budget starting when it is called, capped by any earlier
recovery deadline. When the dial ends, the client stops waiting and cancels the
provider's task; as with any Swift task, the provider stops only where it checks
for cancellation.

Set `FedDialPolicy(relayConnect: .seconds(10))` and pass it as `dialPolicy:`
if your network needs more time to open a relay pipe. The WebSocket upgrade and
the relay challenge/proof exchange each get a fresh budget (`3` seconds each
by default). This leaves `carrierConnect` unchanged, so dead direct addresses
still fall back on the same schedule. The `relay_ready` wait is separate and
uses the grant's remaining lifetime when supplied (otherwise up to `60` seconds).

A relay-only profile with no fresh grant source cannot reconnect after its one
grant is spent.

## Logging management call timings

Read `lastMutationTimings` or `lastPureCallTimings` on `SubcFedClient` to split
the latest call in that category into admission, round trip, queueing, and
terminal handling time. Each property stays nil until a terminal reply frame
has been handled for a call in its category.

`FedCallTimings.reply` reports the frame's wire kind (`response` on a typical
success, `error` on an error or when the handler has no `k`), its error code if
present, whether it contained no body bytes, and its body size in bytes. It
does not include the error message, error detail, or the body itself.

## Logging session establishment timings

Read `FedConnectionSnapshot.establishmentTimings` on `await client.connection`
for the latest ready session's `FedSessionEstablishmentTimings`, even if the app
has made no management calls. It is nil until the first `.ready` snapshot and
keeps the previous session's measurements during recovery until a new session
is ready.

The timestamps use the same monotonic clock as `FedCallTimings`. Subtract two
timestamps from the same session to get the elapsed time in milliseconds:

| Field | When measured |
| --- | --- |
| `transportReadyAtMs` | The transport became ready and FED establishment began. |
| `peerHelloReceivedAtMs` | The client received the peer's FED hello, just before it sent its own. |
| `appAttestReturnedAtMs` | The App Attest provider completed (returned or threw); nil if it was not called. |
| `localCatalogSentAtMs` | The client finished sending its initial catalog. |
| `peerCatalogAppliedAtMs` | The client finished applying the peer's initial catalog. |
| `readyPublishedAtMs` | The client published the `.ready` snapshot. |

`localCatalogBytes` and `peerCatalogBytes` count the entire encoded initial
catalog body in each direction, including bytes sent in multiple transport
pieces. They exclude frame headers and transport overhead.

## Telling a computer the app's version

`FedHelloPolicy.appVersion` puts the app's version and build number into the
hello of ordinary sessions, so that a person can see on their computer which
build a device runs. Set it from the bundle:

```swift
var policy = try FedHelloPolicy()
policy.appVersion = FedAppVersion(version: "1.1", build: "553")
```

It's only what the app says about itself, and a computer decides nothing by it.
A computer that doesn't know it ignores it, and share sessions never send it.

## The hellos and the quantum-safe exchange

A session starts with a hello from each side. The computer sends its hello right
behind the handshake. SubcFed reads it completely before it sends its own, and
then sends its first frame without waiting for anything more. SubcFed always
dials: in no session does it accept a hello as the side that was called.

If the computer's hello offers the quantum-safe exchange, SubcFed answers it in
its own hello. Both sides then replace the keys of the session with keys that
come from the handshake (X25519) and from a second key exchange (ML-KEM-768).
Somebody who records the connection has to break both to read what follows the
hellos. This applies to ordinary, relayed and share sessions, not to pairing.
The app has to do nothing for it, and the relay doesn't notice it.

- `await client.hasQuantumSafeLink` says whether the current session has the
  exchange. `FedShareSessionReport` and `FedShareUploadReport` have the same
  property for share sessions. The log (subsystem `io.cortexkit.subcfed`,
  category `session`) has a line for each hello that says it too, with the
  reason if a session goes on without.
- The exchange needs iOS 26 or macOS 26, and a build with Swift 6.2 or later. On
  an older system, and with a computer that doesn't offer it, sessions work as
  before.
- `FedHelloPolicy.quantumSafeLink` switches it off for an app. It is on by default.
- If the computer has offered and the exchange fails, the connection fails with
  `FedFailure.protocolViolation`. SubcFed never goes on, or dials again, without
  the exchange for that reason.

### Measuring what it costs

```swift
#if DEBUG
await client.setConnectTimeHandler { time in
    print(time.hasQuantumSafeLink, time.candidateClass, time.failedCandidates,
          time.dialToReady, time.dialToFirstAnswer)
}
#endif
```

The handler gets one `FedConnectTime` for each connection, when the first call is
answered. Both durations start when the first carrier is opened. To compare, make
many connections with `quantumSafeLink` on and off in turn, make the same call as
soon as the client is ready, and compare the medians for one `candidateClass`.
Leave out connections whose `failedCandidates` isn't 0, because the failed
attempts are in their time. Nothing is measured until a handler is set.

## Share sessions beside the app's session

Use `FedShareClient` for share-extension sends to a paired computer advertising
`share-v1`. It has its own Noise IK connection and never opens the origin SQLite
store, arbitrates an ordinary session, or opens a rendezvous control socket.
It dials **LAN, then public direct candidates only**, never relay. The app may
keep its ordinary session open. Refresh the snapshot below when the app learns
new authenticated feature facts or candidates, or changes its origin identity.
If the snapshot does not advertise `share-v1`, `send` returns
`report.notSupportedByComputer == true` ("not supported by this computer")
without dialing or sending a hello. This is distinct from a failed connection;
per-call outcomes still honor any earlier durable marks.

Adopt two library-owned files in the same App Group directory in both targets.
Read `share-v1` from `SubcFedClient.peerAdvertisedFeatures`, the computer's
own hello list, not from `negotiatedFeatures`: the phone's ordinary hello never
offers `share-v1`, so the negotiated intersection never contains it.

```swift
let directory = FedShareDirectory(directoryURL: appGroupURL)
let ledger = FedShareLedger(directoryURL: appGroupURL)

// In the app, using its already-open shared FedStateStore and its ready
// SubcFedClient (`fedClient`) for this computer:
try await directory.update(
    computers: [FedShareComputer(
        publicKey: pairedComputerKey,
        lanCandidates: learnedLAN,
        publicCandidates: learnedPublic,
        advertisedShareV1: fedClient.peerAdvertisedFeatures.contains("share-v1"))],
    ownPublicKey: phonePublicKey,
    stateStore: store)

// In the extension, using the same Keychain identity as the app:
let computer = try directory.entry(forComputerKey: pairedComputerKey)!
let client = FedShareClient(keyStore: keys, ledger: ledger,
                           helloPolicy: try FedHelloPolicy(deviceName: "Phone"))
let request = try FedShareRequest(module: "messages", body: managementRequestJSON)
// Persist request.shareID, module and exact body bytes before calling send.
let report = try await client.send([request], to: computer)
```

The directory owns its JSON format and writer; the app passes explicit paired
computers, not JSON. It atomically replaces the whole snapshot, skipping the
write if unchanged. Its `originIncarnation` and `originLedgerEpoch` are read
from `stateStore.snapshot().global.localIncarnation/localLedgerEpoch`: the
**phone's persisted origin values**, exactly those its ordinary hello sends.
The extension carries them in its hello with `session_kind: "share"` and no
`connection_attempt_id`. By contrast, the epoch pinned in each ledger mark is
the **computer's `ledger_epoch` from the authenticated share-session hello**.
Never substitute the directory's origin epoch for that serving epoch.

The shared wire fixtures live in `vectors/fed-share-v1/`, pinned to the
`share-v1-vectors-v1.0` release. Share tests check every hello, frame, code and
disposition row, plus the release's SHA-256 digests. An illegal `never_ran`
proof is reported as `fed_protocol_violation` with an unknown outcome, never
as permission to move a marked id to the outbox.

`send` waits for `share_ready`, sends one call at a time, and closes with
`fed_share_done`. With bilateral `share-v2` it has a 64-call, 88,080,384-declared-byte,
300-second budget; otherwise the unchanged v1 budget is eight calls and 60 seconds.
An outstanding call may finish after the lifetime. Excess/unattempted calls
return outbox only if unmarked. Results use new share-only types: sent (including
module errors and withheld outcomes), refused with `neverRan`, unknown (may
have run), discarded (superseded claim or moved), or outbox. Raw bye codes are
preserved on the report; none alone licenses fallback for a marked id.

Before any call bytes are written, the ledger durably syncs the claim and the
immutable mark (share transport, computer key, own key, request digest,
computer epoch). A standalone unframed share mark stores only the SHA-256 `requestDigest` of the exact
encoded `share_call` bytes, not the request itself. A different mark throws
`FedShareError.markConflict` from the
ledger API; the session maps binding changes to unknown and **never resends**.
An already-marked id stays share-only after silent closes or stale discovery.
Only the newest claim's answer is recorded; old answers return discarded.
Keep the ledger across launches, upgrades, key changes and computer re-pairing;
do not delete it to retry an unknown id, and never mint a new id for that retry.

For standalone calls, the ledger stores only outcome metadata (`disposition`, `kind`, `code`,
`neverRan`), never response bodies; the full body is returned in the session
report. Keep the exact pending request in the app's own pending record for
resends. Each ledger entry's `createdAtMs` comes from its UUIDv7 share id, not
from when a retry happens. Every writing transaction prunes entries more than
30 days old. Exactly 30 days is still retained.

**A pending share older than 30 days can only be shown as unknown (Edit or
Delete).** It must not travel as a share or move to the outbox, even if its id
has no ledger entry: absence may mean its mark was pruned, not that it never
ran. `FedShareClient` returns unknown without dialing for these ids; the raw
ledger `claim` and `markIfAbsent` APIs throw `FedShareExpiredID`, and its outbox
check refuses them. Editing creates a deliberately new operation and id, not
an automatic retry of the old operation.

### Photo uploads through share-v2

The app publishes each operation's authenticated ordinary-catalog payload limit
as `FedSharePayloadDeclaration(module:method:maxBytes:)` in
`FedShareComputer(..., payloadDeclarations:)`. The extension needs no catalog or
ordinary session. It creates `try await ledger.createUpload(memberCount:)`, saves
the returned upload `id`, and calls `client.sendUpload(id:to:member:)`. The app can
resume that same upload through this API after an extension exit. Never pass its
member ids to `send`, to an ordinary call, or to the outbox.

The synchronous `member` builder returns `FedShareUploadCall(module:head:payload:)`
for each ordered slot: begin, chunks, then the last, **visible** call (finish or
the message that makes the photo appear). It can read begin's retained reply
from `record.members[0].outcomeBody` to get the module upload id. Supply routes
and file data from the app's saved share context, not from network reads in the
builder. The builder runs on the dedicated file-I/O Dispatch queue under the
ledger lock; it must not call back into the ledger. It is never called again for
a marked slot: the library replays its saved head and immutable, SHA-256-named
App Group payload instead. Payload length is checked against the declaration,
and the whole body against the peer's receive cap and 8,454,148-byte framed cap,
before minting or marking. Framed ids are withheld on v1 sessions.

`sendUpload` rolls to a fresh session at a budget boundary, only after the last
answer. A drop returns pending work; calling it again replays the outstanding
id first. An `in_progress` reply sets the slot's `retryAfterMilliseconds` and
blocks replay for at least 40 seconds. All prerequisites must have newest outcome
exactly `sent` before the visible slot is marked. `report.upload.visibleSent`
also includes an unknown visible call: show it as sent and never restart it.

To give up, use `try await ledger.abandonUpload(id:)`. It atomically fences all
minted ids and leaves unfilled slots unminted, and refuses if a marked visible
call has no newest `never_ran` proof. Only after successful abandonment may the
app start a whole new upload under new ids. Payload refusals abandon automatically.
Upload replies (at most 4 KiB each) are retained for recovery; standalone replies
are not. Payload files survive unknown attempts and are deleted on resolution
or after the 24-hour resend horizon; `pruneUploadPayloads()` also runs cleanup
without a send. Metadata and upload fences retain the existing 30-day horizon.
All async upload/ledger transactions stay on the file-I/O queue, never occupying
a cooperative executor while waiting for a file lock.

The ledger uses one compact version-1 format. Missing required fields,
unexpected fields and unsupported versions are storage errors; no alternate
format is converted or treated as an empty ledger.

For an outbox move, obtain a fresh share answer **outside the lock**. Then
recheck and perform the synchronous outbox file write and move under the same
ledger lock (using the returned call's id and claim):

```swift
let moved = try ledger.withLedgerLock { transaction -> Bool in
    guard try transaction.mayMoveToOutbox(result.shareID, claim: result.claim) else {
        return false
    }
    try writeOutboxEntrySynchronouslyAndDurably(result.shareID)
    try transaction.markMoved(result.shareID, claim: result.claim)
    return true
}
```

For a marked id this requires `never_ran: true` on the newest claim; a new
claim immediately revokes old permission. A moved id cannot be claimed again.
Make the outbox insertion idempotent by share id and recover an interrupted
outbox move before scheduling more share attempts: the outbox file and ledger
are separate durable commits. Never enqueue an unknown or discarded result.
`withLedgerLock<T>` is synchronous and returns its closure's value. Do not
retain the transaction or reenter the ledger from its closure. Every critical
section must be file I/O only: **no network calls, async closures or awaits**.
Use it only while the app/extension is active or holds a background task
assertion; iOS may kill a suspended App Group lock holder (`0xdead10cc`). The
per-transaction `flock` releases on process death. Never unlink or replace the
permanent `fed-share-ledger.lock` inode. Corrupt or unavailable files fail
closed; do not replace the ledger with an empty one to work around an error.

## Phone device approval (SubcFed)

`SubcFed` supplies the byte and cryptography layer for device approval, not
networking, notices or approval UI. It also builds the HTTP request bytes and
decodes success/refusal replies; the app owns HTTPS, auth and renewal.
Phone-approval signing domains are separate from enrollment dual proofs, renewal
and relay authentication.

- Decode response **bytes** with `ActionChallenge(json:)`,
  `RemovalChallenge(json:)`, `MergeChallenge(json:)`,
  `RegistrationChallenge(json:)` or `PossessionChallenge(json:)`. These are closed
  objects: unknown, missing and duplicate members refuse. Generations, versions
  and times must be canonical decimal **JSON strings**, never JSON numbers.
  Machine targets omit `x25519_pubkey_hex`; rendezvous targets require it and its
  value must equal the target device id. Predecessors are null or exactly the
  three-member retirement tuple. Scalar validators are also available through
  `DeviceApprovalGrammar`.
- Each decoder reconstructs the exact UTF-8 pipe string, without normalization
  or a trailing separator. Any returned `transcript` must match byte for byte.
  Actions/purposes select their own domains; there is no caller-selected action,
  tag or algorithm on the signing API. Registration exposes `deviceTranscript`
  and `enclaveTranscript`; the other challenges expose `transcript`.
- `challenge.target.fingerprint.comparisonCode` is computed locally from the
  target keys. `DeviceApprovalFingerprint(roster:ed25519Hex:x25519Hex:)` also
  computes it independently for a displayed card. It uses integer arithmetic
  and displays twelve decimal digits as `dddd-dddd-dddd`. Never display a
  server-supplied code. A challenge's claimed fingerprint must match the keys.

Ed25519 public keys undergo full compressed-point decoding and weak-point
rejection, including machine targets; CryptoKit's raw-key initializer alone is
not a point validator. Rendezvous X25519 targets must match their device id and
fingerprint. They reject exactly libsodium's seven `has_small_order` encodings
after clearing bit 255 for comparison (fourteen encodings including aliases).
No Diffie-Hellman probe or wider point-order test is applied to an X25519 target.

`DeviceApprovalRequests` owns the HTTP shapes, so the app need not construct or
parse JSON. `enrollmentStatus`, `approvals`, `removals` and `mergeStatus` return
GET requests with no body and closed, typed `decodeReply` results. List cursors
are opaque strings or null, never numbers; outbound cursor query values are
percent-encoded without changing their bytes. `retry_after_s` alone is a JSON
integer, exposed as `UInt64`.

`DeviceApprovalRequests.mergeList()` returns the bodiless GET for
`/v1/device/merges`, the held account merges involving the device's account, so
the app can show pending merges without having recorded their ids. Its
`decodeReply(_:statusCode:)` returns `DeviceApprovalMergeList` with `merges`
(each the same closed `DeviceApprovalMergeView` that `mergeStatus` returns) and
`cursor` (an opaque string or null; the service sends null until it defines
paging). The reply object and every merge are closed: unknown, missing and
duplicate members refuse. Ids are canonical ULIDs; generations, `state_version`,
`created_at_ms` and `execute_after_ms` are decimal strings at most 2^53 − 1, never
JSON numbers; `state` is `pending|cancelled|closing|merged` and `automatic_hold`
is null or one of the four defined holds, with any other value refused. Any
status other than 200, or a malformed body, throws `DeviceApprovalMergeListError`
and never yields an empty list. Its `refusal` holds the typed
`DeviceApprovalServerRefusal` when a non-200 body is one of the route's closed
refusals, and `reason` holds the `DeviceApprovalError` for a malformed body.
Computers read the same shape from `/v1/machine/merges`; the account service's
replies for both routes are pinned byte for byte in
`vectors/device-approval-merge-list-replies-v1`.

From those typed views, use `approvalChallenge`, `removalChallenge`,
`selfRevokeChallenge`, `mergeChallenge`, `registrationChallenge` or
`possessionChallenge` to obtain the challenge route's `method`, `path` and
`body`. Send those bytes through the app's account client. The returned request's
`decodeReply(_:statusCode:)` parses the whole route reply (these challenge routes
return standalone challenge objects, not wrappers), checks immutable context
against the requested card and returns a typed challenge or server refusal.

Then call `DeviceApprovalRequests.sign(_:credentials:reason:)` with a
`DeviceApprovalDecision` containing that challenge. It returns a
`DeviceApprovalDecisionRequest` with every signature already applied, a fixed
JSON member order and no extra whitespace. Actions and purposes still come from
the challenge, not a separate caller action. The separate `.selfRevoke` decision
requires an authorize/revoke challenge whose target and actor generations match.
Registration uses both the companion and enclave credentials. The app sends the
returned bytes unchanged, then calls the request's `decodeReply` with the raw
decision reply and HTTP status. Typed success variants contain the complete
closed enrollment/removal/merge view, registration, collection or refresh result.
Refusal decoding checks the status/code set for that exact route and returns
`DeviceApprovalServerRefusal`, including a numeric retry delay when applicable.

When a page's one answer needs several signatures, such as registering the key
and approving the first request, or a signature by another key of the app, give
them one `DeviceApprovalCheck` and call
`DeviceApprovalRequests.sign(_:credentials:check:)`. The person is asked once,
with the first signature. Use a new check for each page and end it after the last
signature.

`DeviceAdds` is the account service's part in adding a computer with one scan. Each
function returns a `DeviceAddCall` with the method, path and body to send with the
device's token; hand the answer to its `decodeReply`. A `.refused` answer changed
nothing. If `decodeReply` throws or no answer comes, the call may have counted: send
the same bytes again. The exchange between the two devices is
`cortexkit-add-computer`'s.

Collect uses `decodeCollectReply(_:trust:)` (or the overload with HTTP status),
with an explicit `DeviceApprovalCollectTrust` and **no default**:

- `.pinned(storedPin)` requires both the same account signing `key_id` and the
  same Ed25519 key bytes. A mismatch refuses with `account_key_mismatch`, the
  existing lockout condition; never silently replace the stored pin.
- `.firstEnrollment` accepts the delivered key for an account with no stored pin;
  the app must fetch the reply over authenticated HTTPS and choose this policy
  only when no pin is stored. SubcFed fully validates the
  delivered Ed25519 key, verifies the snapshot, and returns `accountSigningKey`
  for the app to store only after successful decoding. Verification failure
  returns no pin.

The HTTP snapshot's closed payload deliberately has no WebSocket `server_seq`.
SubcFed reuses `RdvSignedEnvelopeVerifier` on its raw payload before typed row
projection; it does not create another verifier. The generic decision decoder
refuses collect success without an explicit trust policy rather than guessing
whether a stored pin exists.

For example, after fetching a challenge and validating its context against the
card the person actually reviewed:

```swift
let challenge = try ActionChallenge(json: responseBytes)
// Compare account, enrollment/version, target keys, predecessor retirement effect,
// lifecycle and actor/key generation with the immutable card and installed identity.
let codeToDisplay = challenge.target.fingerprint.comparisonCode
let signatureHex = try DeviceApprovalActionSigner.sign(
    challenge, keyData: retainedActionKeyData, reason: "Confirm device access")
```

The app must own card/context comparison, eligibility, expiry/refresh, fixed
reason text, user confirmation and proof submission. Parsing does not establish
server authority or make an expired challenge current. Never sign from push
content, a device name or a transcript alone. The app must also check the
registration account/device/approval tuple against its installed identity and
retain the action-key id/public-key mapping for subsequent actions.

### Two separate keys, no storage side effects

`SecureEnclaveP256Signer` is the shared raw-byte primitive. `createKey()` returns
`SecureEnclaveP256Key` with an opaque `dataRepresentation` and
`x963PublicKeyHex`. `sign(_:keyData:reason:)` signs the exact bytes with SHA-256
once and returns `SecureEnclaveP256Signature.raw` (64-byte P1363) and `.der`
(ASN.1 DER), both derived from the same low-S-normalized signature. Each call
uses a fresh `LAContext`, zero authentication reuse and a nonempty fixed app
reason, and invalidates the context afterwards. It never stores a key and
refuses unsupported hardware or the simulator without a software fallback.

**Use one key per purpose.** Vault agent-secret approvals may use this primitive
with their own separate key and envelope bytes. Apps must never pass their
device-approval key directly to the raw-byte primitive: use
`DeviceApprovalActionSigner` so approval signs only checked, reconstructed
transcripts. The approval signer delegates internally to the shared primitive;
its public checked-challenge API is unchanged.

`DeviceApprovalActionSigner.createKey()` creates only a Secure Enclave P-256
key with `.privateKeyUsage` and `.userPresence`, accessible
`WhenUnlockedThisDeviceOnly`. It returns `DeviceApprovalActionKey` containing
`dataRepresentation` (an opaque enclave reference) and `p256PublicKeyHex` for
registration. The **app** must save `dataRepresentation` in its own device-only
Keychain **before registering**, and remove it on reset/unpair. On relaunch, load
the saved data with `try DeviceApprovalActionKey(dataRepresentation: savedData)`,
then repeat registration with the **same key**: request a fresh registration
challenge using `DeviceApprovalRequests.registrationChallenge(for: restoredKey)`
and submit both proofs again. Do not generate a replacement key just because the
previous registration's reply was lost. When the Secure Enclave is available,
a corrupt reference that cannot be restored throws `DeviceApprovalError` with
code `key_restoration_failed` and field `action_key`. The library never persists the reference. Unavailable Secure
Enclave hardware, including the simulator, refuses with
`secure_enclave_unavailable`; production never substitutes a software key.

The P-256 signer accepts only decoded A/D/M/R challenges, creates a new
`LAContext` for each signature with zero authentication reuse, and invalidates
it afterwards. Supply a fixed, localized app reason; do not interpolate device
names or server text. CryptoKit hashes transcript bytes once with SHA-256. Wire
signatures are 64-byte P1363 `r || s`, normalized to low-S and encoded as 128
lowercase hex digits, never DER. Registration verifies that the supplied key
reference matches the challenge's new P-256 public key before signing.

`DeviceApprovalCompanionSigner(keyStore:)` reads the existing retained Ed25519
key via `FedPrivateKeyStore.companionSigningPrivateKey()`, the same app-owned
source used for relay companion proofs. Its async `sign` overloads accept R
(the device line) and P (collect/refresh/withdraw for a rendezvous phone). They
sign raw transcript bytes without an extra hash. A missing companion key refuses;
no new key is created or stored. P also checks the key against the target's
Ed25519 public key. Register with **both** the companion R proof and the
enclave R proof; companion possession cannot approve a device or remove one.

`DeviceApprovalVerifier.verifyP256(signatureHex:transcript:publicKeyHex:)` and
`verifyEd25519` are public self-checks, throwing on invalid signatures. The
P-256 verifier rejects wrong-length/DER signatures, out-of-range scalars and
high-S twins instead of normalizing received signatures. All new refusals are
`DeviceApprovalError` with an extensible `Code` string struct and a `field`;
no cases were added to existing public enums.

### Software signing in tests only

Add the separate `SubcFedTestSupport` library product to your **test target only**.
The product uses `@testable import SubcFed` internally. A release build that
depends on it fails to compile because `SubcFed` is not built with testing
enabled. `SubcFed` itself has no public software-key path. In your tests, use
ordinary `import SubcFed` and `import SubcFedTestSupport`.
`SoftwareDeviceApprovalSigner()` creates a software P-256
key on the simulator or host. `init(rawRepresentation:)` accepts a deterministic
test key. Its `actionKey` can be passed to
`DeviceApprovalRequests.registrationChallenge(for:)` to build registration
challenges, and
`try await signer.sign(decision, companionKeyStore: store)` builds signed decision
requests through the same request builder and low-S encoder as production.
The companion key store is required only for registration and possession proofs.
The action key's data is software-key material for tests, **not** an enclave
reference; do not pass it to the production restore/sign APIs. Never link
`SubcFedTestSupport` into an app product. Its cross-target hooks use Swift 5.9
`package` access, not public software-key overloads or SPI on `SubcFed`.

### Account deletion and sign-out

`FedRendezvousClient.state == .accountDeleted` means the service has started
erasing the account. This is terminal for that enrolled client, not the
changed-key `.lockout`. Show a neutral signed-out state and keep all local
stores and pairings. `Configuration.onAccountDeleted` fires once, including
when a bound relay is the first to receive WebSocket close code `4011`. A new
sign-in supplies a new enrollment/device pass and signing pin: create a new
`FedRendezvousClient`, instead of refreshing the deleted one.

The app owns HTTP. Before sending a push-service request for an enrolled
account, call `try await rendezvous.requireActiveAccount()`. Then call
`await rendezvous.handlePushServiceReply(statusCode:body:)` before decoding the
route or deciding to retry. Do this for enroll, pair, token renew, enrollment
reads and collect, capability updates, all authenticated device approval,
removal, merge and action-key routes, and deletion read/cancel. Before a
client exists, use `FedPushServiceRefusal.classify(statusCode:body:)`. Do not
retry `.accountDeleted`; `.accountDeletionPending` ends only the current
enroll or pair attempt. Neither is an ordinary connection failure.

SubcFed handles the control WebSocket itself. URLSession does not expose a
failed upgrade's body, so only on HTTP 403 SubcFed makes one authenticated
`GET /v1/device/deletion` to confirm `account_deleted`. Other failures and
other replies never cause sign-out. Use `bindRelay(_:)` for app-built relay
candidates or standalone relay material; unbound relays throw the typed
refusal on 4011 but cannot share an enrollment's terminal state. SubcFed binds
remote-pairing relays itself.

Use `FedAccountDeletionRequest.read` and `.cancel` for device-pass request
metadata and reply decoding. A read returns an optional `FedAccountDeletionView`.
Cancel returns the cancelled view or `404 deletion_not_found` if no deletion is
pending. Devices waiting for approval have no pass for these routes; they get
`device_pending` when collecting their credential instead. Cancellation does not
use an action key or challenge.

To receive signed pending and cancelled notices, set `Configuration.accountDeletionNotice`
and advertise `account-deletion-v1` with `DeviceCapabilitiesUpdate.accountDeletion(enabled:current:)`.
The handler should accept the notice before returning, handle replay idempotently
by `noticeID`, and throw if it cannot accept the notice. SubcFed sends only a
receipt, not approval of any action. Read the current view before drawing a card;
the pending notice contains the original view, not necessarily the latest one.

`Configuration.computerAddedNotice` works the same way for computers that somebody adds to the account with
one scan: advertise `computer-added-v1` with `DeviceCapabilitiesUpdate.computerAdded(enabled:current:)`. The
second notice for one computer says that the adding was taken back. `DeviceAdds.list()` has the current state.

#### Replace the device Noise identity before enrolling again

Account deletion does not silently rotate keys or erase the phone's local
stores. To enroll into a new account without reusing the old Noise identity:

1. Stop and discard the old `SubcFedClient` and `FedRendezvousClient` instances
   and close their SQLite store. Keep clients and share operations stopped
   until the reset and new enrollment are complete.
2. Before enrolling again, call
   `try await FedIdentityReset.replaceNoiseKey(keyStore: keyStore, stateStore: freshStore)`.
   Pass a new, unopened `FedSQLiteStateStore` for the same directory. Reset
   takes the store's exclusive lock itself; do not hold it around the call.
   The return value is the new X25519 public key. Reset updates the Noise
   Keychain item in place, clears the SQLite recovery store and old remote-pair
   receipts, and does not touch the app's Ed25519 companion key.
3. Clear app-owned paired-computer pins and rendezvous credentials (including
   old device passes and the signing-key pin). For an App Group share setup,
   pass its `FedShareDirectory` and `FedShareLedger` to
   `try await FedIdentityReset.eraseShareState(directory: shareDirectory, ledger: shareLedger)`
   to remove the old snapshot, ledger and staged payloads before enrolling again.

Use the reset store directory for the new client; its empty database is already
bound to the new key. The client does not require the reenrollment
acknowledgment it would normally require if its database went missing. If
reset throws or is interrupted, keep the old clients stopped and retry before
enrolling: Keychain and disk do not share a transaction.

### Signed approval control notices and opt-in

Approvals are off by default. First open the identity-bound `FedSQLiteStateStore`
and set `FedRendezvousClient.Configuration.deviceApprovals` to a
`DeviceApprovalNoticeHandling(store:present:)`. The synchronous presentation sink
must emit the reviewed card/outcome before returning: the store then commits its
seen mark, and only then does the rendezvous client send a receipt-only ack.
A commit failure closes the connection without an ack. Reconnect replay is the
retry; there is no client ack outbox. `FedMemoryStateStore` implements the same
ordering for tests, but is not durable and must not be used for phone opt-in.

The app then sends `DeviceCapabilitiesUpdate.approvals(enabled:current:)` using
its `method`, `path`, and canonical `body`, authenticated with the device token.
Use the current self-row's capabilities; the builder preserves unknown valid
tokens, including `fed-serve`, while adding/removing only `device-approval-v1`.
The app owns this HTTP call. Constructing a client does not advertise the token.
On opt-out, send the removal update before disconnecting the approval reader.
If a notice arrives without configured handling, the client advances its cursor
but neither records nor acknowledges it, keeping discovery live and allowing
replay in a later configured session. `unhandledDeviceApprovalNoticeCount` counts
these deliveries; a diagnostic is logged once per session.

The client verifies the pinned account signature before decoding each notice;
`DeviceApprovalNotice.verify(_:pin:)` also supports fetched envelopes. Pending
views validate the full target keys and derive fingerprints and comparison codes
locally. The sink should remove the pending card when a resolved outcome arrives.
Seen marks retain only receipt metadata, not signed envelopes. Resolved outcomes
drop pending marks atomically; local pending deadlines and a seven-day maximum
bound retention. Pruning runs on connect and delivery; the app should also call
`pruneDeviceApprovalNotices(nowMS:)` on resume or periodic maintenance when no
connection is active. Expiry controls presentation only, never authorization.

Before signing an `ActionChallenge`, pass the **exact view the app showed** to
`DeviceApprovalActionSigner.sign(_:presentedView:keyData:reason:)`, or call
`requirePresentedView(_:)` before the original signing overload. A changed
predecessor refuses as `predecessor_mismatch` before user presence is requested.
The check also binds the account, operation, version and target keys.

`DeviceApprovalPush(json:)` parses only the fixed-alert APNs wake-up hint
and returns its kind and notice id. Fetch and verify the signed notice before
showing any action. Never approve from push bytes.

The rendezvous server's published notice set is pinned byte for byte in
`vectors/rdv-device-approval-notices-v1`; its checksum is checked by Swift tests.

Shared vectors live in `vectors/device-approval-rendezvous-v1` and
`vectors/device-approval-phone-v1` at the repository root. The first set is pinned
byte for byte; the second has a deterministic RFC 6979 generator. Swift tests
reconstruct all transcripts and verify the published signatures. Signing tests use
an internal software-key seam. A separate test calls production key creation only
to check refusal when the enclave is unavailable. Hardware user-presence behavior
still needs app integration tests on supported devices.

## Confirm-marked operations

Some management operations need an operator confirmation on the serving side.
The catalog marks those with `"confirm": true`, and `FedCatalogOperation`
exposes the mark as `confirm`, beside `payload?.maxBytes` and through
`lookupOperation(moduleID:method:)`. The app reads the mark to ask its own
user before sending; the serving module still enforces the check.

Absent means `false`. Any value other than the boolean `true` drops that one
operation, the same way a malformed `delivery` does, so a malformed mark can
never widen access. The change is additive: the initializer defaults the new
member to `false`, so existing construction and matching keep compiling, and
no public enum gains a case.

## App Attest elevation

When the app supplies a `FedAppAttestProvider`, SubcFed asks it for App Attest
material and sends it to the computer: an attestation when pairing, and an
assertion at the start of every ordinary session. The computer verifies that
material; SubcFed itself proves nothing about the build and performs no
operator check. It never calls DeviceCheck and never stores the key, and the
provider is optional:

```swift
let client = SubcFedClient(profile: profile, keyStore: keys, stateStore: store,
    observedNetwork: { snapshot }, appAttestProvider: provider)
```

The provider implements two calls over client-data hashes SubcFed derives
from the Noise handshake hash `h` of that session or pairing:

- pairing: `SHA-256(label || h)`, then `SHA-256` of that challenge;
- each ordinary session: the same double hash with its own session label.

SubcFed asks the provider to attest the pairing key once, right after the
pairing handshake and before the confirmation words are shown, and to assert
the stored key on every ordinary session as the first frame after hello.
Share sessions never carry an assertion. A missing provider, or a provider
that throws or returns empty material, sends nothing: the pairing still
completes and the session still becomes ready, only without the
corresponding App Attest frame. Nothing else is sent before an assertion on a
session that sends one.

Tests use a fake provider and pin the challenge bytes and exact frame bytes
from the wire description.

## One-step pairing

Construct the phone's `SubcFedClient` with `pairingPins`, a synchronous,
non-I/O closure returning the app's saved 32-byte computer public keys for the
current account. Include pins saved from earlier batch grants. Without this
provider, the batch APIs refuse rather than risk pairing an already pinned key.

While foregrounded, open `pairingOffers(rendezvous:)` on a verified session to
a paired computer. Read `FedPairingBatch` snapshots from the returned watch.
Call `acceptPairingOffer(_:rendezvous:)` on Pair or `declinePairingOffer(_:)` on
Not now. An acceptance attempts every eligible target in parallel; the sheet
does not ask for individual choices or six-digit codes. Save each `.paired`
grant as a pin in the app. A computer's `name` comes from the signed account
list; `offeredName`, when present on `.keyDisagrees`, is only the paired
computer's claim and must be shown as such alongside `shortFingerprint`.

Call `finishPairingBatch(_:)` from the background expiration handler to stop
waiting and return the final snapshot. For a `.resultUnknown` target, offer
Check again with `remotePairingStatus(target:rendezvous:)`; it reads that
target's receipt and never restarts pairing. A watch doesn't reopen on reconnect.

## Remote pairing relaunch tests

In a test target that imports `SubcFedTestSupport`, use
`RemotePairingTestSupport().seedMatchedReceipt(for:accountID:devicePublicKey:)`
with a test account and device. This writes to the same Keychain store that a
fresh `SubcFedClient` reads. Create a `statusDialFactory(for:accountID:devicePublicKey:reply:)`
for the test target's Noise key pair, then pass the factory as the new client's
`pairingDialFactory`. The target needs a signed rendezvous row with an eligible
direct candidate; the factory answers in memory without opening a socket.

Call the public `hasRemotePairingReceipt(rendezvous:)` and
`remotePairingStatus(rendezvous:)` methods on the new client. `.granted` and
`.notGranted` consume the receipt. `.statusUnreachable` makes the status call
throw `.statusUnavailable` and keep the receipt. `.checkStatus` is an outcome of
the original ceremony, not the status lookup.

On an unsigned SwiftPM host without Keychain access, explicitly use
`RemotePairingTestSupport(fileStoreDirectory:)` and construct the client with
the helper's `makeClient`. Use a dedicated owner-only directory and reopen the
same directory to simulate relaunch. The default Keychain path never falls
back to files. This product is for test targets only; a normal release build
that depends on it cannot compile its `@testable import SubcFed`.

## Verification

On macOS with Xcode installed:

```sh
DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer swift build
DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer swift test
```

If the host already sandboxes the build and SwiftPM's nested sandbox is refused,
add `--disable-sandbox`. The cross-process store tests re-run a single XCTest
helper on macOS; the store itself also supports iOS. The package currently uses
Apple frameworks and is not a Linux package; its ownership lock uses Darwin's
`flock`, with a Glibc import branch for Linux ports.
## Synchronous transport client concurrency

`SubcClient` is a non-Sendable, single-caller synchronous client, not safe for
concurrent calls. Each request reads through its RESPONSE, ERROR or STREAM_END.
`runSessionTurn`
owns its subscription and command exchange together; these fit within the
route windows without a concurrent local admission gate. Negotiated routes
retry only daemon-origin `route_busy` refusals (25 ms to 1 s jittered backoff,
30 s ceiling), and stop backoff when the calling Task is cancelled.
