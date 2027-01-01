# Changelog

## Unreleased

- The client reads every removal that the account service sends (`tombstone`, with its optional `supersession_generation` and `self`), and a removal no longer takes away a device that has joined again since. It refused the first one as unknown, and when something readable followed it, it opened sessions again and again without a pause. A session that ends soon after it began is now followed by a growing pause, up to a minute.
- A request that crosses the route's `GOODBYE` can now end with the daemon's own code proving it never reached the module. Before, the outcome was unknown; with that proof the caller can open another route and repeat the request.
- A phone can add a new computer to the account with one scan. `DeviceAdds` has the account service's calls for it: taking the computer's request up by its four digits, carrying the messages of `cortexkit-add-computer`, approving with the phone's approval key, and taking an approval back. The library puts the text to sign together itself and refuses one that says anything else than the person was shown.
- A device can hear when a computer was added to its account, and when that was taken back: set `Configuration.computerAddedNotice` of the rendezvous client, then advertise `DeviceCapabilitiesUpdate.computerAdded(enabled:current:)`. `DeviceApprovalPush` reads the alert for it.
- One look at the owner can cover several signatures for one answer. Give them the same `DeviceApprovalCheck`: `DeviceApprovalRequests.sign(_:credentials:check:)` signs under it, and the app's other keys can use its `LAContext`, too. Before, every account signature asked for Face ID by itself, so a phone that approved something for the first time asked twice.
- The person's answer to a question of the computer reaches it also when all calls that the computer takes at once are in use. While `callosum.phone_introduce` is open, one `callosum.presence_answer` may go beyond the limit of the computer's hello. Before, a computer with a limit of 1 never got the answer: the introduction waited for it, and the answer waited for the introduction's place.
- A phone that joins an account can check that the account's signing key really comes from CortexKit. `FedAccountKeyCheck` reads the certificate that the account service adds when the request has the header `CK-Account-Key: 1`; the app gives it the active `account-key` keys of its verified list. Use `DeviceApprovalCollectTrust.proven(_:)` for an approved enrollment, and `provenKey(inReply:)` for a joining without approval. New codes: `accountKeyUnproven`, and `accountKeyIssuerUnknown`, after which the app fetches the newest list once and tries again.
- `SubcError.detail` is new. It holds the service's complete JSON error detail, including causes that an app can translate for the person.
- `JSONKeyNormalizer.camelize` leaves everything below a member named `causes` as it came. A cause says why something went wrong, and its values have names such as `other_count` that the sentence for it looks up. Before, they were respelled, and the sentence couldn't find them. The same goes for a member named `words`, which a notice or an approval card brings along so that an app can say its text in another language.
- `FedHostRefusalHint.HostReason.restoring` says that a call was refused because the computer is being brought back from a backup, beside `HostRefusal.targetUnavailable`. Before, the reason was dropped, and it looked as if the module had gone. `HostReason` has a new case, so a `switch` without `default` needs it.
- When a connection ended while a request was being written, the client could take the write's own cancelling for the reason. Its state was then `disconnected(reason: .cancelled)`, and it didn't connect again by itself. It now counts as a lost connection.
- An app hears at once that a computer has taken its access away while they were connected: the client's state is `disconnected(reason: .protocolViolation(byeCode: "fed_tombstoned"))`, and it doesn't try again by itself. Before, the state said only `disconnected`, as after any lost connection, although the computer says it just this once.
- `FedCatalogModule.provides` and `FedAppliedCatalog.provides(moduleID:)` tell what a computer's module says it can do, for example `secret-delete-elsewhere/v1`, so an app can hide a button that an older module can't serve. Empty when the computer doesn't send it.
- A relay or account connection that opens only after its time is over is closed at once. Before, each failed try on a slow mobile network could leave an open socket behind. The library also frees the `URLSession` that it makes for each of these connections; a session that the app passes in stays valid.
- `FedRendezvousClient` keeps one connection to the account service however often `connect()` and `refresh()` are called. Before, two network changes within seconds could leave it waiting forever, or without a working connection. Overlapping `connect()` calls share one try, and a `refresh()` starts over for all of them. `disconnect()` also ends a connection that is just being made, and a try that fails closes its socket and sets the state to `failed`. A `connect()` while connected now closes the old connection before it opens the new one.
- `FedRendezvousClient` no longer stops working for good when `disconnect()` or `refresh()` is called right after `connect()` or `refresh()`. In rare cases both calls waited for each other, and the app couldn't connect to the account service again until it was restarted.
- An app that calls `SubcFedClient.connect()` itself after a failed try keeps its connection. In rare cases the automatic retry reported `reconnectWaiting` after the app's own connection was ready; calls to the computer then failed as `disconnected` until the next reconnect.
- Sending photos with the share functions of `SubcFed` takes less processor time for uploads with many parts: the check of the saved state looks each part up instead of searching for it.
- `SubcClient.runSessionTurn` throws a `SubcError` when the session's event stream ends before the run has finished. Before, it returned as if the answer were complete. A prompt that is sent again with its `sendId` while its run is still going now also returns when the event that ends the run has no run id, as in older histories.
- `SubcClient.runSessionTurn` returns at the end of the run that answers its prompt. Before, it could return at the end of an older run or of another client's, and the app showed that answer as the new one. `SessionEvent.runId` is now also set on `run_finished`.
- `SubcClient` calls with a timeout switch the socket between blocking and nonblocking once per call instead of for every read and write.
- `SubcError.routeOpenMayRetry` is now `false` when the service says that the target won't come back, for example because a module doesn't offer what was asked for. The new `SubcError.expectedBack` has the service's own verdict, or nil when it gave none.
- The SQLite state store keeps text with a NUL character inside as it is. Before, it stored only the part before the NUL, for example of an identifier given to `acknowledgeReenrollment(enrollmentID:)`.
- Connections to the computer are now also protected against somebody who records them today and breaks today's key exchange with a quantum computer later. If the computer offers it, both sides do a second key exchange (ML-KEM-768) inside the encrypted session and mix it into the keys. It applies to ordinary, relayed and share sessions. It needs iOS 26 or macOS 26, a build with Swift 6.2 or later, and a computer that offers it; otherwise sessions work as before. Apps don't have to change anything. New members: `SubcFedClient.hasQuantumSafeLink` (also on `FedSessionEngine`, `FedShareSessionReport` and `FedShareUploadReport`) says whether a session has it, `FedHelloPolicy.quantumSafeLink` switches it off (on by default), and `SubcFedClient.setConnectTimeHandler(_:)` reports how long each connection takes until its first answered call, as `FedConnectTime`.
- The library now sends its hello only after it has read the computer's completely. Before, both were sent at once. Computers already send theirs without waiting, so this costs no round trip. If the library can't read the computer's hello, or doesn't accept something in it, the computer now gets a `bye` with the reason. A share session with a computer that takes no shares closes without sending anything.
- An app hears why the computer refused it also when the refusal comes while the session is being opened. Before, a `bye` in the place of the computer's hello or catalog was reported as `protocolViolation(byeCode: "fed_bad_frame")`, so a phone whose access had been taken away spoke of a protocol error. Now it's the computer's own code, for example `fed_tombstoned`, and `noCommonVersion(older: .unknown)` for `fed_version_unsupported`. If the computer restarts at that moment (`fed_shutdown`) or wants new keys, the client connects again by itself, as after any lost connection. `fed_duplicate_session` means that another connection of the same app to that computer stays; show nothing for it. `fed_tombstoned` comes only when the access is taken away while a session is open or being opened. A phone that dials afterwards gets no byte from the computer, which looks like any lost connection (`.transport(.eof)`), so an app can't conclude from silence that it was removed; the account service can tell it.
- `lookupOperation(moduleID:method:)` and `appliedCatalog()` wait while the client replaces its session after a lost answer, as `callManagement` does for a query, and answer from the new session's catalog. Before, they threw `disconnected` for the whole replacement, so an app that looks an operation up before it calls it couldn't do anything in that time. Without a replacement they still throw `disconnected` at once.
- `AskAttachment` reads `earlier` as `earlierArtifactIDs`: the artifacts that stood in the file's place before the asker replaced it, oldest first. An app needs it to say that somebody's notes are on an earlier version. It is empty for a file that was never replaced and from older producers.
- Pairing by code also works when the phone can't reach the computer's own addresses: a rented server, mobile data, or Wi-Fi that keeps devices apart. Pass the account's control client, `pair(qr:rendezvous:)`, and the library also tries a relay pipe between the two devices, 1 second after the first address or at once when none is left. It needs a `rendezvous` client that is ready and a phone whose public key sorts lower than the computer's; otherwise only the addresses are tried, as before. The words to compare, the `FedPairingGrant` that the app gets and the errors stay the same, but `.pairingNotAccepted(reason: .noAnswer)` can now take up to about a minute longer, because the pipe waits for the computer. Without the new argument nothing changes, except that `cancelPairing()`, a newer pairing or a cancelled task now ends a pairing that is still connecting at once instead of at its next step.

- An app can end a pairing that it has no proof for. When `FedAppAttestProvider.attestPairing` throws the new `FedPairingProofUnavailable`, the pairing stops before its words are shown: `pair(qr:)` and the remote pairing throw that error, and a target of a pairing batch ends as `FedPairingTargetState.proofUnavailable`, a new case that a `switch` without `default` needs. Any other error still lets the pairing go on without a proof. A computer offers a phone without a proof none of its modules' operations, so such a pairing left people with an empty app.
- An app or a computer that is too old is now told apart from other failures. `FedFailure.noCommonVersion(older:)` replaces `protocolViolation(byeCode: "fed_version_unsupported")` when an app and a computer share no version: `us` means that the app has to be updated, `them` the computer, and `unknown` that the computer refused first without naming its versions. `FedWebSocketError.upgradeRequired` reports an HTTP 426 on a WebSocket upgrade, next to `upgradeForbidden` for a 403. Both enums have a new case, so a `switch` without `default` needs it.
- Cancelling a change no longer blocks every later one. Before, if the task that called `callManagement` or `callManagementTracked` was cancelled while a mutation was on its way (a screen that closes, for example), the client dropped the mutation's answer, and every later mutation failed with `fenced_by_unknown_effect` until the connection was replaced. Now the caller still gets `CancellationError` at once, but the client goes on waiting for the answer and records it; mutations started in the meantime wait for it instead of failing. If the answer never comes, the usual recovery starts at the call's deadline. A mutation cancelled before its request was handed to the transport is never sent and is recorded as not sent. If a mutation is still refused with `fenced_by_unknown_effect` because of a change that this session hasn't asked the computer about, the client now starts that recovery itself, so an app no longer has to reconnect to get out. Read-only calls, signatures and error codes are unchanged.
- A notice for people that this version can't read (a device approval, removal or merge, or the deletion of the account, with a member that a newer service added) costs only itself: it isn't shown and gets no receipt, but it counts in the account's sequence. Before, the next message of any kind looked like a gap, and the phone reconnected for every later message as long as the notice waited. The same goes for a notice about deleting the account in an app that hasn't configured it. An unreadable change of the device list still leads to a fresh snapshot.
- `BoardLaneWait` reads `refEnd`: how the thing that an item waits on ended. `removed` means that it was taken off its board without being done; delegated work says `settled`, `delivered` or `cancelled`. It is nil while the reference is open and from older producers.
- `SubcFedClient.suspend()` and `disconnect()` now say goodbye. They send `bye` with the code `fed_shutdown` as the last frame of an established session and then close the transport. Before, they only closed it, so the computer took an app that left on purpose for a lost connection and could alert the person. Both calls can take up to 500 ms longer when the computer doesn't read; after that the transport is closed without a goodbye. The connection state changes and pending calls get their answers without waiting for the goodbye, and those answers are the same as before. A session that was lost, broke the protocol, was replaced or wasn't ready yet gets no goodbye. No public signature changes.
- Device approval reads three more answers of the account service. A replaced or expired device token (`revoked`, `device_token_expired`) is a normal refusal now on every route that sends one, and the text that the service adds to some refusals no longer makes them unreadable. `DeviceApprovalServerRefusal` says what the app may conclude from the codes that are easily misread, and `DeviceApprovalRequests.sign` says how to repeat a request without an answer. It also reads what the lists answer when this device may no longer decide (`approver_removed`, `approver_changed`), an approval for an account without room for another device (`activation_pending`), and `device_approval_required` when a device removes itself.
- A phone's new key always lets it open the relay. Only the side with the lower key may open one, and this library doesn't wait for a relay from the other side, so a phone with a higher key than its computer couldn't connect away from home. `FedKeychainPrivateKeyStore` and `FedIdentityReset` now take a key whose public part starts with a zero byte; computers never take one. A key that exists already stays as it is.
- Add `SubcClient.catalogSnapshot(moduleId:)`, which returns the module list with its `generation` and `catalogComplete`. For a module that isn't listed, `true` means that it isn't set up on this computer, `false` that the service is still adding or removing modules, so ask again after the next `catalogWatch` event, and `nil` that an older service doesn't say. `catalogList` is unchanged.
- Add opt-in loopback-only dialing and deadlines for connecting, opening routes, and unary calls in `SubcClient`. A timeout closes the connection; call timeouts distinguish a request that was not sent from one whose outcome is unknown.
- Add `SecureEnclaveP256Signer.sign(_:keyData:context:)`, which signs with a caller-owned `LAContext` so the app can call `invalidate()` to dismiss an open Face ID or Touch ID prompt when the request it answers expires. The caller sets `localizedReason` to fixed app text (an empty reason is refused); reuse of an earlier authentication stays off, and the context is left for the caller to invalidate. The existing `sign(_:keyData:reason:)` is unchanged.
- Add `appliedCatalog()` and an opt-in `requireCatalog` stamp on tracked management calls. A stale stamp refuses the request before writing, without running the app's pre-send check; a mutation refused at its first write attempt retains `fed_catalog_changed` as a not-sent outcome.
- Show the first 12 hexadecimal digits of the target key when a registry name is unsafe to display in a pairing batch.

- Reject present null or non-positive ask revision fields and null or negative update timestamps; omitted fields remain nil.

- User-facing text says Fonso for the partner (Alfonso stays the app name).

- Make `FedKeychainPrivateKeyStore.existingNoisePublicKey() async throws -> Data?` public, so the app can check for this device's Noise key without creating one. It returns nil when no key is stored; a Keychain read failure, an invalid stored item, or a configuration whose Noise query could select the companion item throws. It never writes to the Keychain and doesn't change `noiseKeyProvenance()`. `staticPublicKey()` is unchanged and still creates the key on first load.

- Read optional `configured_enabled` on `CatalogEntry` and `FedCatalogModule`. It distinguishes settings-disabled modules from runtime stops; absence remains unknown for older peers and unconfigured rows.

- Breaking: `FedAppAttestProvider.attestPairing(clientDataHash:target:)` replaces
  `attestPairing(clientDataHash:)`. The target is the computer's 32-byte static
  public key, including for remote and pair-all requests. Providers must also
  implement `pairingAttestationSettled(target:outcome:)` and keep the attested
  key only when that target grants the pairing.

- Decode optional `kept_for_later` marks on ask rows and `root` details on board lane waits in `SubcChatAskSupport`. New root kinds are preserved as strings.

- Read optional lifecycle `state` and expose `isRunning` on `CatalogEntry`
  and `FedCatalogModule`. Unknown states are retained and are not running;
  older peers omit `state` and list only connected modules, including those still warming.

- Handle push-service account deletion as terminal `FedRendezvousState.accountDeleted`,
  distinct from changed-key lockout. Stop cloud dials, leave local data in place,
  show signed out via `Configuration.onAccountDeleted`, and create a fresh
  rendezvous client only after a new enrollment/device pass is available.
- Phone integration: the app sends HTTP, so call `requireActiveAccount()` before
  sending and feed each reply to `handlePushServiceReply(statusCode:body:)` before
  decoding or retrying. This covers enroll, pair, token renew, enrollment reads
  and collect, capabilities, device approvals/removals/merges/action keys, and
  deletion read/cancel. Use `FedPushServiceRefusal.classify` before enrollment.
  `accountDeletionPending` is final for an enroll or pair attempt, not sign-out.
  Bind app-built relay candidates or material with `rendezvous.bindRelay(_:)`;
  unbound relays surface the typed 4011 refusal without sharing the enrolled
  client's terminal account-deleted state.
- Add device-pass read/cancel request codecs and opt-in `account-deletion-v1`
  signed notices with receipt-only acknowledgements.
- Replay the recorded rendezvous deletion replies, signed notices and receipt
  against SubcFed, and verify that the contract's `4011` close signs out without
  clearing local data.
- Add `FedIdentityReset.replaceNoiseKey` for explicit post-deletion Noise
  rotation. It replaces the Keychain item in place, resets the SQLite state
  store and removes old remote-pair receipts without touching the companion key.
  `FedIdentityReset.eraseShareState` clears separately configured App Group
  share files before a new enrollment.

- Read the App Attest session assertion outcome on
  `FedSessionEstablishmentTimings.appAttest`. Provider failures leave the
  session unproven and report a kind and optional code without error text.
  `appAttestReturnedAtMs` is present only when the assertion was sent.

- Bound FED session establishment to `FedDialPolicy.fedNegotiation` (ten
  seconds by default), including App Attest. A stalled hello or catalog now
  closes the candidate and reports a negotiation timeout instead of leaving
  `connect()` pending. If no other candidate succeeds, the client schedules an
  automatic reconnect. Direct TCP streams also cancel on connection failures
  reported after readiness, unblocking reads and allowing normal reconnect.

- Read and approve a computer joining with one approval: a `pair` target
  carries the vault's machine key (`DeviceApprovalTarget.machine`) beside its
  Connected Devices keys, and its 12-digit code covers all three. Views and
  approve or cancel challenges refuse a pair without the machine key, with a
  predecessor, or as an approver; a pair is never removed as one.

- Name the terminal, module-only reason as `RouteCloseReason.daemonShutdown`.
  The client route close reason declaration is unchanged.

- Add one-step phone pairing from a verified computer: watch an offer, accept
  all eligible targets or decline, and receive per-target results without
  comparing codes. Per-target match receipts support Check again after a lost
  result; the existing single-pairing receipt format is unchanged.

- Read a module's own name on `CatalogEntry.moduleName` when present.

- Read a module's optional Lucide icon name on `CatalogEntry`.

- Read management operation titles, groups, and dependencies on `CatalogEntry`
  when the daemon includes them.

- An optional `relayCandidate` provider can open a fresh relay in the same
  dial cycle after direct candidates fail, including during lost-answer recovery.
  A successful direct connection does not request a relay grant.

- `FedCallTimings.reply` exposes the terminal frame kind, error code, and body
  size or omission for logging, without including the body, error message, or
  error detail. Direct calls to the `FedCallTimings` initializer now require
  reply facts.

- Recover a possibly delivered mutation across replacement sessions, without
  resending it. Both management call forms wait for the recorded result or
  refusal, `mutationNotSent` with `fed_recovery_not_executed` when the peer
  proves non-execution, or `indeterminateMutation` if recovery cannot decide.
  During recovery, new writes wait within their deadline; queries skip the fence.
  A local fence refusal now reports `mutationNotSent` with `fenced_by_unknown_effect`.

- Expose lost-answer recovery through `connection`, `recovery` and
  `recoveryUpdates()` so apps can keep a recovering client even when it isn't
  ready. Retry replacement dials and interrupted status queries within one
  recovery deadline. An optional `dialCandidates` provider can supply a fresh
  grant for each dial; a relay pipe is never tried twice by the same client.

- Cancelling a mutation waiting for the ordered lane removes it from the queue
  without sending it. Session teardown refuses that session's queued mutations
  as not sent, without interrupting the replacement session's queue.

- Release the ordered mutation lane when a reply cannot settle the mutation
  or recording the outcome fails. The unresolved effect still fences new
  mutations locally until reconciliation; queries can continue. Ignore replies
  whose effect incarnation does not match the pending call.

- Match each ordinary relay grant to the open it answers. A dial deadline now
  cancels the wait, so a late grant cannot interfere with the next dial.
  **Breaking:** callers of `FedRendezvousClient.relayOpen(to:nonce:)` and
  `awaitRelayGrant(fromPeer:)` should use `openRelayAndAwaitGrant(to:nonce:)`
  instead. `FedDialLadder.establishRelayGrant` is unchanged.

- Use current private subnets to filter direct share and upload addresses. The
  main session and shares stagger TCP connects by 250 ms, then run Noise and
  hello only on the winning socket. A failed Noise handshake or a connection
  lost during hello can fall through to the remaining addresses; authenticated
  refusals still stop the dial. Shares never use relay.

- Accept the optional `machine_id` on granted remote pairing results, including
  status lookups. `FedPairingGrant.computerMachineID` exposes it alongside the
  authenticated key and is `nil` when the result does not include it.

- Add remote-pairing relaunch fixtures to `SubcFedTestSupport`. The product now requires `SubcFed` to be built with testing enabled and cannot be linked into a normal release build. The public `SubcFed` API is unchanged.

- Add SubcFed remote pairing from the signed account device list. The SDK runs
  both Noise roles, derives the code independently, and offers a pin only after
  a local match and a grant for the authenticated computer key. A lost result
  can be looked up separately using the device's saved receipt; starting over
  discards the old receipt and never retries the previous ceremony.

- Bound every `SubcFed` session transport write to ten seconds by default
  (configurable through `FedSessionEngine.Dependencies.transportWriteTimeout`).
  A timed-out write closes the session, fails queued writers, and cannot update
  session state if the carrier completes later. Mutations keep the existing
  possibly-sent versus provably-not-sent distinction for recovery. Management
  calls, plain and tracked, also stop waiting at their wire `deadline_ms` plus
  five seconds without closing an otherwise healthy session: mutations report
  `indeterminateMutation` and remain recoverable through `settledOutcome`.
  **Breaking:** pure queries can now throw the new public
  `FedFailure.callTimedOut` case; exhaustive switches must handle it. The new
  case round-trips through `Codable`.

- Add `SubcFedClient.catalogUpdates()` with client-local generations for applied
  session catalog snapshots, including unchanged contents. Late subscribers
  receive the latest generation immediately; the stream and counter survive
  disconnect/connect, and the stream finishes when the client is deinitialized.
- Add optional Noise and relay companion keychain access groups to
  `FedKeychainPrivateKeyStore`. This is additive: the new initializer parameters
  default to nil, existing call sites and public protocol method signatures stay
  unchanged, and no public enum gains a case. An explicitly configured companion
  group with no key throws `FedCompanionKeyNotFoundError`, carrying the group to
  which the app must move its existing companion; no companion is created. With
  nil groups, existing behavior is unchanged.
- Read optional catalog authority metadata and provider declarations, expose
  `catalogWatch` generation updates, and retain `route.open` target metadata on
  `RouteHandle`. Missing or incomplete targets are unmarked; unknown origins
  become `other`, and unknown target kinds cannot retain spawn authority.
  Authority integers above 2^53−1 are malformed. Discovery metadata is never
  authorization evidence. Swift remains a consumer client, with no API for
  accepting requests on behalf of a supervised module.
- Decode `authority_changed` as reopenable and expose refusal codes, including
  retryable `stale_authority_epoch`, without automatically retrying route opens.
  On connection, best-effort `server.describe` caches capability support with a
  two-second I/O budget, after which ordinary reads remain blocking as before.
  Swift has no route deadline to intersect with this connect-time budget.
  `accepts_close_reasons` is sent on every open only when `route-close-reasons/v1`
  is present. Describe refusal or failure keeps the connection usable without
  the field. Existing public enum case lists and public initializer signatures
  are unchanged.
- Read optional `BoardLaneItem.etaSource` (`eta_source` on the wire): `wait` when the
  board module derived the ETA from what the item waits on. Kept as an open string;
  absent stays nil.
- Federated scope management replies preserve optional `agent_name` and `flow_name` for display only. They arrive already validated by the daemon; generic dictionary decoding remains unchanged, with no new typed scope API.
- Mirror optional operation_deferral catalog metadata as CatalogEntry.operationDeferral.

- Read optional `CatalogEntry.displayName` from `catalog.list`; absent names
  remain nil so apps can fall back to the bare `moduleId`.

- Tag session subscriptions only when the route negotiated credit windows;
  older daemons keep the original subscription frame flags.
- Opt in to route credit refusals. Only trusted
  daemon-origin `route_busy` refusals retry, with a cancellable 30-second ceiling.
  Older daemons keep their existing behaviour. No public enum gains a case.
  The non-Sendable synchronous client supports one caller, not concurrent calls;
  it reads each request through RESPONSE, ERROR or STREAM_END and therefore
  needs no concurrent local admission gate.

- `AskThreadEntry` reads the optional `deliveredMs`: the epoch-millisecond time at which a person-authored clarification was confirmed in the asking Alfonso's chat. Absent stays nil (agent entries never carry it), and encoding omits it when nil. The producer's `ask-thread-delivered-v1` samples are vendored byte for byte with their digest, and a test decodes every sample.

- `AskRequest` and `AskThreadEntry` read the photos a person attaches to an ask's answer or to a clarification. `AskRequest` gains `answerArtifactIds` and `answerAttachments`, and `AskThreadEntry` gains `artifactIds` and `attachments`, beside its existing `attachmentIndexes`. Each pointer is the existing `AskAttachment` (`artifactId`, `title`, `mime`, `byteCount`, `kind`, `sealed`), listed in the order the photos were sent. `AskRequest` also gains `answerPhotos`, the producer's flag for whether the ask accepts photos with its answer; nil means the producer did not say, and a client should then not offer photos. All five fields are optional, so asks without photos decode as before. `AskThreadEntry`'s initializer gains the two fields as defaulted parameters, so existing call sites compile unchanged. A test decodes the producer's `ask-attachments-v1` sample, copied byte for byte and checked against its digest.

- `AskRequest` reads two optional fields core now puts on every pending ask: `askerAgentID`, the agent of the session that filed the ask, present even when that agent has no running session, and `deliver`, where the producer routes the ask's notification (`phone`, `desktop` or `none`). `deliver` stays the producer's string, so a value added later still decodes. Both are display data and confer no authority. Asks without them decode as before.

- Test-only: vendor the share-v2 release vectors (`share-v2-vectors-v1.1`, which uses only invented module names) under `Tests/SubcFedTests/Fixtures/share-v2/` and pin their manifest digest. The share-v2 vector tests now run on every build, and a missing file fails them instead of skipping.

- Add share-v2 photo uploads without disturbing the app's ordinary session. The share hello offers v2, framed share calls carry an unchanged payload, and sessions obey the 64-call, 84 MiB declared-body and five-minute budgets. The app can publish operation payload limits with each share target; oversized or undeclared first attempts fail before an id is minted or marked. New upload APIs keep ordered slots, begin replies, immutable payload files and per-id marks in the App Group ledger. Unknown members replay their saved bytes before later members, and the visible call waits for every prerequisite's newest outcome to be exactly sent. Abandonment fences all member ids atomically; none can move to the ordinary outbox. Payload refusals abandon, unknown visible calls are shown as sent, and framed ids never travel on v1 sessions. Ledger version 2 still reads version 1. Existing public enum cases and call signatures are unchanged.

- Share sends no longer block a Swift concurrency thread. `FedShareClient.send` and `FedShareDirectory.update` are async, but each ran its share-ledger or directory transaction synchronously, including an exclusive `flock` that waits as long as another process holds it, and a durable `fsync`. On a device with few cores, a few such waits could occupy every thread Swift concurrency had, stalling unrelated async work. Each transaction now runs whole on a dedicated Dispatch queue, and the call resumes once the lock is released and any durable write has finished. The durable mark is still written before the request is sent, and lock waits are still unbounded, now on that queue. The synchronous `FedShareLedger` API is unchanged; its documentation now tells async callers to do the same. No public signature changes.

- A mutating `callManagement` or `callManagementTracked` call whose session ends before any answer arrives no longer throws `FedFailure.disconnected`, whatever ended the session (a reset, `suspend()` or `disconnect()`). An app reads that as "nothing happened" and may tell the person it is safe to send again, when the computer may already have received and run the change. If the request reached the transport, even when the write failed partway, the call now throws `FedFailure.indeterminateMutation` and is left for the next session to ask the computer about, as before. If the library can prove the request never left the device, the call throws `FedFailure.mutationNotSent(code: "session_lost_before_write")`, is settled not sent on the device at once, and is safe to send again. Proof means it was still waiting to write when the session was disconnected, or an earlier write on that transport had failed. `session_lost_before_write` is a code local to this library and never appears on the wire. Tracked calls still carry the effect id on both paths, and `settledOutcome(of:)` returns the same answer later. After a write on a session's transport fails, that session writes nothing more: the failed write may have left part of a frame, which would garble anything sent after it. Read-only calls still throw `FedFailure.disconnected` (or `.suspended` after `suspend()`), and a store that closes under the calls still throws `FedStateStoreClosed`. The README's lost-reply section is corrected to match. No public enum gains a case and no public signature changes.

- Add optional `preSendCheck` to every `callManagement` and `callManagementTracked` form, including payload calls. It runs synchronously on the session executor after admission and the frame-writer wait, immediately before each request write attempt. A first-write veto writes nothing, durably settles a mutation as not sent and throws the new standalone `FedPreSendVetoed`; a veto after a possibly delivered write settles uncertain and throws `FedFailure.indeterminateMutation`, without writing again. Tracked calls wrap the same errors and retain the settlement for `settledOutcome(of:)` (`mutationNotSent` with code `fed_pre_send_vetoed` for a first-write veto). No existing public enum gains a case; omitting the check preserves existing behavior and an accepting check leaves the wire bytes unchanged.

- Add confirm-marked fed operations and the App Attest provider for operator elevation. `FedCatalogOperation` gains `confirm` (default `false`), parsed from `"confirm": true` and exposed through `lookupOperation` beside `payload?.maxBytes`; absent means `false` and any other value drops that operation, as a malformed `delivery` does. No public enum gains a case and existing construction keeps compiling. Add `FedAppAttestProvider` (pairing attestation plus per-session assertion over double-SHA-256 client-data hashes), sent once after the pairing handshake and as the first frame after hello on ordinary sessions only; share sessions never carry one. A missing or failing provider sends nothing and never fails the pairing or session. New tests pin the challenge bytes and exact frame bytes.

- Add `SubcFedClient.callManagementTracked(...)` (same three forms and behaviour as `callManagement`) and `SubcFedClient.settledOutcome(of:timeout:)`, so the app can recover the outcome of a module mutation whose reply was lost instead of reporting "couldn't confirm" or calling the module again. A tracked call returns `FedTrackedCallResult` (body plus an optional effect id, nil for a successful read-only query) and throws `FedTrackedCallError` (the unchanged `callManagement` error plus the effect id, nil for read-only queries and calls refused before an id was assigned). `settledOutcome` returns the settled outcome exactly as the call would have: the body or `moduleError` for a result or refusal the module recorded, and `mutationNotSent` or `indeterminateMutation` for what reconciliation concluded. It waits for reconciliation when the mutation is still unsettled, honours cancellation and an optional timeout, and can be read repeatedly. Tracked outcomes are kept in the state store apart from the send log: a new `retained_outcome` table in `FedSQLiteStateStore` (created on open, no schema-version bump; survives a relaunch over the same directory) and the same in `FedMemoryStateStore` (process lifetime only), written in the same transactions as the intent and the terminal commit. A settled outcome is kept for at most 7 days; whenever more than 256 rows are kept, expired rows and then the oldest settled rows are removed, while pending rows are never removed and can keep the total above 256 until they settle. Result bodies are kept up to 64 KiB; a larger result throws `resultNotRetained`, and a larger refusal keeps only its code, so its `moduleError` may lack message and detail. Untracked mutations keep today's send-log pruning. `FedEffectID` gains `persistentString` and `init?(persistentString:)` (it was already `Codable`; every library-minted id round-trips) so a saved id resolves after a relaunch with `FedSQLiteStateStore`; `settledOutcome(ofPersistentString:)` throws `unknownEffect` for malformed text. `FedStateStore` gains two requirements (`reserveEffectSequenceAndCommitIntent(...retainingOutcome:)`, `retainedOutcome(of:)`) with default implementations that keep nothing, plus the public `FedRetainedOutcome` row type. Lookup failures use the new `FedSettledOutcomeError` enum (`unknownEffect`, `resultNotRetained`, `storeClosed`, `timedOut`). No existing public enum gains a case or changes associated values.

- Add `DeviceApprovalRequests.mergeList()` for `GET /v1/device/merges`, with a strict decoder returning `DeviceApprovalMergeList` (closed `DeviceApprovalMergeView` elements and an opaque string-or-null cursor) so the app can list pending account merges without tracking merge ids. Unknown, missing and duplicate members refuse; counters, versions and times must be decimal strings at most 2^53 − 1; ids must be canonical ULIDs; `state` and `automatic_hold` accept only their defined values. Any non-200 status or malformed body throws `DeviceApprovalMergeListError` (carrying the typed route refusal when there is one), never an empty list. Pin the account service's six reply vectors for both the device and machine routes and verify their vendored checksum in tests and CI. No existing public enum gains a case.

- **Breaking:** Add `FedFailure.mutationNotSent(code:message:detail:)` to the public enum. Exhaustive switches must handle the new case; the iOS app adds it in lockstep. A mutating `callManagement` settled `not_sent` (for example by `fed_busy`) now throws this case, not `moduleError`: the call provably never reached the module and is safe to send again as a new call. The settling code, message and detail are preserved for diagnostics and must not be treated as a module refusal. The new case round-trips through `Codable`.

- Mutating calls now throw module refusals like queries do. A module that refuses a mutating `callManagement` call (for example an upload chunk refused with `offset_gap`) previously returned its error envelope (`{"code":…,"message":…,"detail":…}`) as a successful body; it now throws `FedFailure.moduleError` with the module's code, message and detail, after the refusal has settled durably. What the caller receives follows the settled send-log row: a recorded outcome of kind `error` throws `moduleError`; a `not_sent` settlement throws `mutationNotSent`; an `ambiguous` settlement (for example `fed_seq_fenced`), where the module may already have received the call, throws `FedFailure.indeterminateMutation` so it is never mistaken for a retry-safe outcome. Each of these used to return the error body as success. Any other recorded outcome still returns its body. Settlement, the send-log row and permit release are unchanged, and the mutating path still carries no host-refusal hint. Pure queries still throw `moduleError` for error envelopes.
- Add a strict `DeviceCapabilitiesUpdate` reply decoder: only a `{"ok":true}` body with no additional members at HTTP 200 succeeds. Route-specific refusals retain typed codes (including unknown codes) without matching display text; malformed replies and unexpected statuses throw transport faults for the app to retry later. Pin the account service's 16 real reply vectors and verify their vendored checksum in tests and CI. No existing public enum gains a case.
- Restore saved device-approval Secure Enclave keys with `DeviceApprovalActionKey(dataRepresentation:)`, preserving the public key so registration can be repeated after relaunch with a fresh challenge. Save key data before registration; invalid references refuse with `key_restoration_failed`, and unsupported hardware/simulators still refuse with `secure_enclave_unavailable`. Fresh user presence and low-S signing are unchanged.

- Add a separate `SubcFedTestSupport` library product and `SoftwareDeviceApprovalSigner` for simulator/app tests to construct action keys and signed decision requests without `@testable import SubcFed`. Shared construction/signing seams use Swift 5.9 `package` access, not public software-key APIs or SPI in `SubcFed`; keep this product out of production app targets.

- Keep the rendezvous session and contiguous cursor alive when approval handling is not configured: discard notice presentation without persisting or acknowledging it, count unhandled deliveries, and log once per session so a later configured session can replay them.

- Refuse rendezvous control-session `seq` and `server_seq` values above 2^53 - 1 (9007199254740991), uniformly for ordinary frames and device-approval notices/acks. Other decimal-string fields keep their existing validation.

- Read all six signed device-approval/removal/merge rendezvous notice types with the account-key pin, strict closed JSON, locally recomputed comparison fingerprints/codes, contiguous cursor participation and receipt-only acknowledgements. Opt-in handling presents a card before committing its seen mark to the fed state store, then acknowledges every delivery; resolved, deadline and seven-day pruning suppress obsolete or repeated cards without an ack outbox. Add canonical capability update bodies for app-owned opt-in/out HTTP calls, a predecessor-bound signing overload with `predecessor_mismatch`, and a closed APNs wake-up hint parser that never authorizes an action. Pin and verify the rendezvous server's published notice set. No existing public enum gains a case.

- Expose `SecureEnclaveP256Signer` for purpose-separated keys and raw-byte signing, returning P1363 and DER encodings of the same low-S signature. Device-approval signing retains its checked-challenge API and delegates to this shared implementation for key creation, fresh per-signature user presence and normalization. Apps must use a separate key for vault agent-secret approvals and must never use the raw-byte primitive directly with their device-approval key.

- Decode Ed25519 points explicitly and reject weak encodings for both rosters. Apply exactly libsodium's seven-entry X25519 low-order blocklist with bit 255 masked, refusing all fourteen encodings in fingerprints and phone approval/removal challenges without a broader DH test. Pin all fourteen F/A/D refusals, weak/non-point Ed25519 keys (including machine targets), and X25519 device-id mismatch cases in shared phone vectors; keep the published rendezvous file unchanged.

- Add the complete phone approval HTTP boundary without networking: typed GET card/status/list decoders, challenge-issuance request builders and closed challenge replies, signed fixed-order decision bodies, and route-specific success/refusal decoders for approve/cancel, removal/self-revoke, merge veto, registration and possession. Treat cursors as opaque strings or null and retry delays as JSON integers. Collection reuses the existing rendezvous envelope verifier with explicit `.pinned(storedPin)` or `.firstEnrollment` trust (the app uses the latter only when no pin is stored and only for a reply fetched over authenticated HTTPS); mismatches refuse as `account_key_mismatch`, and a new pin is returned only after verification. Pin request bytes and reply cases in generated shared vectors.

- Add phone device-approval byte primitives: closed A/D/M/R/P challenge decoders, strict decimal-string and key grammars, local SHA-256 fingerprints and integer-only comparison codes, exact transcript reconstruction, a user-presence Secure Enclave P-256 signer with low-S P1363 encoding, retained-companion Ed25519 proofs, and public signature self-checks. Introduce standalone `DeviceApprovalError` with extensible string codes; no existing public enum gains a case. Add pinned rendezvous vectors, deterministic phone vectors and rejection tests, including refusal of JSON numbers in decimal-string fields. Apps retain key storage, card/context comparison, UI and networking ownership.

- Isolate malformed remote catalog entries instead of disconnecting the session: drop every copy of duplicate module IDs and modules with duplicate operation names, retain the first 64 usable management modules, and log only identifiers and drop reasons. Validate only entry fields used to build the remote catalog; ignore all other entry members, including unrestricted JSON numbers in schemas, role declarations and future fields, without weakening strict fed JSON elsewhere. No public signatures or enum cases change.
- Serialize Noise record I/O independently in each direction across carrier suspension points, keeping nonces ordered and multi-record frames contiguous. Close replaced, failed and abandoned sessions before cleanup; stop their receive/timer drivers and reject writes after closure. Deadline changes now wake one timer driver without cancelling an in-flight poll. Session-loss diagnostics name payload-free error cases and, for sessions on a Noise transport, include the next Noise send/receive nonce counters, without logging associated values, keys, addresses or frame contents. No public signatures or enum cases change.
- Drive established ordinary-session keepalive, inbound-staleness, assembly and rekey-drain timers with the injected monotonic clock. Receive-only watches now keep the connection alive, and silent peers lose their watches and reconnect. Share sessions also send idle keepalives while awaiting a result and report a silent peer's outstanding share as unknown, never refused. Cancel drivers on session teardown/replacement and log ordinary-session loss causes without frame contents, keys or addresses. The wait for a subscription's `open` remains unbounded.
- `AskRequest` decodes and encodes the optional `review`: the id of the review an ask was filed for, present only on asks filed through prefrontal-core's review tool. Every other ask decodes it as `nil`. No error cases change.
- Add optional `CatalogEntry.roleDeclarations` as a raw JSON value, preserving opaque role-owned objects from `catalog.list` without interpreting their schemas. Legacy entries leave it absent; the permissive projection and public enums are unchanged.
- Add `SubcFedClient.peerAdvertisedFeatures`: every feature the computer listed in the current session's authenticated hello, sorted, before intersecting with the phone's own list. Like `negotiatedFeatures`, it is empty until a session is ready and cleared on disconnect. Use it to decide whether a computer serves share sessions (`advertisedShareV1` in `FedShareDirectory.update`); the README previously suggested `negotiatedFeatures`, which can never contain `share-v1` because the phone's ordinary hello does not offer it, so the share extension never dialed. The negotiated set and the ordinary session's frame checks are unchanged. `FedNegotiatedSession` and `FedSessionEngine` gain the same list; no public enum changes.
- **Breaking:** `FedFailure.moduleError` gains a fourth associated value, `detail: FedJSONValue? = nil`, preserving the module's JSON error context from terminal call frames (absent or JSON null detail becomes nil). Labelled constructions remain source-compatible. Update positional matches from `.moduleError(let code, let message, let hostRefusal)` to `.moduleError(let code, let message, let hostRefusal, let detail)` (or use `_` for the fourth value if unused). Persisted failures without the detail key still decode.

- Advertise and negotiate `framed-calls-v1`, parse operation-local `payload.max_bytes` in negotiated catalogs, and add `SubcFedClient.callManagement(target:method:params:payload:)`. Unsupported sessions, undeclared payloads and oversized payloads fail locally before admission or writes. Add standalone `FedFramedCallError`, `FedFramedBodyError`, `FedOperationPayload`, and `FedFramedBodyCodec`, plus `FedCatalogOperation.payload`; no existing public enum gains cases. The codec shares `vectors/framed-body-v1` with Rust.
- Bound share-ledger retention to 30 days of UUIDv7 creation times. Persist SHA-256 request digests and outcome metadata without payload bodies; return full result bodies only to the caller. Old pending ids fail closed as unknown even after pruning, never becoming fresh share or outbox work. Use one compact version-1 file format and document the app's Edit/Delete treatment of expired shares.
- Add direct-only `FedShareClient` sessions alongside the app's ordinary session, with share-only result types, closed share frame shapes, a durable per-transaction App Group `FedShareLedger` (claims, immutable bindings, newest-answer fencing and synchronous outbox moves), and a library-written atomic `FedShareDirectory` snapshot. Preserve existing public enum cases. Cover every disposition, binding changes, serial/eight-call/lifetime limits and bye codes, plus real-process contention and killed-holder lock release.
- Give `FedSQLiteStateStore` exclusive, non-blocking ownership from open to explicit `close()` (with a deinit backstop), including across app/extension processes. A competing opener throws the new public `FedStateStoreInUse` error without accessing SQLite. Close is terminal for the actor: later opens, reads and writes throw `FedStateStoreClosed`, as do clients retaining it; use a new store and new clients for the next ownership period over the same disk state. No existing public enum gains a case. Document shared-client shutdown and App Group handoff, with same-process, cross-process and close/handoff coverage.
- Add optional `richUi` catalog descriptor metadata and `nonceVerified`; catalog decoding remains a permissive JSON projection, and legacy entries leave both fields absent.
- Add `MAX_DELIVERED_FRAME_LEN` (4,194,304 bytes, header included), mirroring subc-protocol 0.32.9: the largest frame the daemon delivers from a module to a client. A larger module frame is never forwarded. `ProtocolConstantsTests` checks it against the Rust fixture.
- Decode the optional registry-row `capabilities` list only when it contains at most eight unique, byte-sorted tokens matching `^[a-z][a-z0-9-]{0,31}$`; expose the list on `RdvRegistryRow`. `servesFed` is true when the list contains `fed-serve`, meaning the computer says it accepts direct connections from paired devices. It is a routing hint only: it does not authenticate a peer or grant access, and a device still connects only to computers it has paired with.

- Add coverage verifying that two live clients for different peers can share one SQLite store without mixing peer state, and that concurrent callers sharing the actor assign unique, durable sequence numbers to every mutation. Separate same-path store instances must hand off exclusive ownership.

- `BoardLaneWait` decodes the optional `lastIdleTransitionMs`, accepting `lastIdleTransitionMs` or `last_idle_transition_ms`: the board owner's most recent idle transition, repeated on each wait and absent when the owner has no turn anchor. A held board uses it to age a wait's `rotten` verdict while the server answers `unchanged`. It is encoded only when present, and the memberwise initializer gains a defaulted parameter, so existing call sites compile unchanged.
- `AskRequest` decodes the optional `headAgentId` (spelled with a lowercase d, exactly as the producer writes it): the lead agent of a worker's ask, resolved by the producer from the verified scope chain. A head's own ask has no such key and decodes as `nil`. It is for placing the ask under its lead agent and confers no approval authority. No error cases change.
- Add `ScopeBindProofCodes.required` and `.mismatch`, the daemon's two refusal codes for a scoped route open that is missing its scope's bind proof or carries the wrong one. Callers receive them as `FedFailure.moduleError` with a readable message, the same case other terminal refusals use, so no public SubcFed enum gains a case and existing exhaustive switches keep compiling. Both codes are terminal (`crates/subc-protocol/tests/golden/decision_tables.json`): never retry the open.

- `BoardLaneItem` decodes four optional fields: `etaMs`, `changedAtMs`, `followUp` and `noteRef`. Each accepts the snake_case wire spelling or the camelCase spelling after key normalization, like the other lane types. Items without them decode as before.
- Expose module-declared bus events on `CatalogEntry`, preserving the manifest declaration shape returned by `catalog.list`.
- Add golden-reply regressions for `scope.describe` so run deadlines (`scope.expires_at_ms`) and future stamp fields stay readable through `callManagement`, while legacy replies without a deadline remain supported. The client already returns reply dictionaries without restricting their keys.
- The new `call_mode` field identifies classic, codemode or flow calls on provider-side `route.bind` messages. This package opens routes as a client rather than accepting provider binds, so there is no Swift bind decoder to update.
- **Breaking:** `BoardState` reads the board service's native v3 replies, which omit `roomId`, `sessionId` and `lanes` and key boards by agent instead. `roomId` and `sessionId` are now `String?` (absent stays nil, and encoding omits them rather than inventing keys), and an absent `lanes` reads as `[]` with the per-element tolerance for non-string entries unchanged. The initializer defaults the three to nil/nil/`[]`, so existing constructions compile unchanged, but reads of `roomId`/`sessionId` must now handle nil. The v3 samples are vendored byte for byte under `Tests/SubcClientTests/Fixtures/board-versions-v3` with their producer manifest and a digest test.
